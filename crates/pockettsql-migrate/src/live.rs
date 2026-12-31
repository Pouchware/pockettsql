use crate::verification::{build_select_projection, mismatch};
use std::collections::{HashMap, HashSet};

use pockettsql_catalog::Instance;
use pockettsql_engine::Session;
#[cfg(test)]
use pockettsql_engine::Engine;
use pockettsql_tds::{TdsClient, TdsClientConfig, TdsEncryptMode};
use pockettsql_types::{ResultSet, SqlError, SqlValue};

use crate::ddl_emit::{bracket_ident, escape_sql_str, format_sql_literal, qualified_name};
use crate::loader::{
    checked_count, finalize_target_database, first_rs, load_table_rows_batch,
    query_target_table_count, validate_dry_run,
};
use crate::model::{
    CheckConstraintDef, ColumnDef, DatabaseMigrationResult, ForeignKeyDef, IndexColumnDef,
    IndexDef, MigratedDatabase, MigrationReport, MigrationWarning, ModuleDef, ModuleKind,
    PrimaryKeyDef, SequenceDef, SynonymDef, TableDef, TableMigrationSummary, TableTypeDef,
    UniqueConstraintDef, VerifyTableResult,
};

#[derive(Debug, Clone, Default)]
pub struct LiveMigrateOptions {
    pub source: String,
    pub databases: Vec<String>,
    pub all_user_dbs: bool,
    pub data_dir: std::path::PathBuf,
    pub replace: bool,
    pub dry_run: bool,
    pub verify: bool,
    pub encrypt: Option<TdsEncryptMode>,
    pub trust_server_certificate: Option<bool>,
    pub batch_size: usize,
    pub strict_modules: bool,
    pub rename_dbs: HashMap<String, String>,
    pub exclude_table_data: Vec<String>,
}

fn resolve_target_db_name(rename_dbs: &HashMap<String, String>, src_name: &str) -> Option<String> {
    rename_dbs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(src_name))
        .map(|(_, v)| v.clone())
}

fn normalize_table_pattern(raw: &str) -> String {
    raw.trim()
        .split('.')
        .map(|part| {
            let p = part.trim();
            let p = p.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(p);
            p.to_ascii_lowercase()
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn is_table_excluded(exclude_table_data: &[String], schema: &str, name: &str) -> bool {
    let qualified = format!("{}.{}", schema.to_ascii_lowercase(), name.to_ascii_lowercase());
    let unqualified = name.to_ascii_lowercase();
    exclude_table_data.iter().any(|pat| {
        let norm = normalize_table_pattern(pat);
        norm == qualified || norm == unqualified
    })
}

pub async fn migrate_live(opts: &LiveMigrateOptions) -> Result<MigrationReport, SqlError> {
    let mut cfg = TdsClientConfig::parse(&opts.source)?;
    if let Some(enc) = opts.encrypt {
        cfg.encrypt = enc;
    }
    if let Some(trust) = opts.trust_server_certificate {
        cfg.trust_server_certificate = trust;
    }

    let mut client = TdsClient::connect(cfg.clone()).await?;
    let target_dbs = if opts.all_user_dbs || opts.databases.is_empty() {
        let dbs = list_user_databases(&mut client).await?;
        if dbs.is_empty() && !cfg.database.eq_ignore_ascii_case("master") {
            vec![cfg.database.clone()]
        } else {
            dbs
        }
    } else {
        opts.databases.clone()
    };

    if target_dbs.is_empty() {
        return Err(SqlError::internal(
            "No user databases found on source server (pass --databases <names>).",
        ));
    }

    let mut models = Vec::with_capacity(target_dbs.len());
    let mut targets = HashSet::new();
    for db_name in &target_dbs {
        let mut extracted = extract_live_database(&mut client, db_name).await?;
        if let Some(target_name) = resolve_target_db_name(&opts.rename_dbs, db_name) {
            extracted.name = target_name;
        }
        if !targets.insert(extracted.name.to_ascii_lowercase()) {
            return Err(SqlError::internal(format!("Multiple sources map to target '{}'.", extracted.name)));
        }
        crate::loader::foreign_key_order(&extracted)?;
        models.push(extracted);
    }
    if opts.dry_run {
        return Ok(MigrationReport {
            mode: "live".to_string(),
            dry_run: true,
            databases: models.iter().map(validate_dry_run).collect(),
        });
    }

    let inst = Instance::open_dir(&opts.data_dir)?;
    let mut results = Vec::with_capacity(target_dbs.len());
    let batch_sz = opts.batch_size.max(1);

    for (db_name, extracted) in target_dbs.iter().zip(models) {
        client.use_database(db_name).await?;
        let (import, mut sess) = crate::staging::Import::begin(&opts.data_dir, &inst, &extracted, opts.replace)?;

        let mut warnings = extracted.warnings.clone();
        let mut table_max_ids = Vec::with_capacity(extracted.tables.len());
        let mut table_summaries = Vec::with_capacity(extracted.tables.len());

        for t in &extracted.tables {
            if is_table_excluded(&opts.exclude_table_data, &t.schema, &t.name) {
                table_max_ids.push(None);
                table_summaries.push(TableMigrationSummary {
                    schema: t.schema.clone(),
                    name: t.name.clone(),
                    rows_loaded: 0,
                    verification: None,
                });
                warnings.push(MigrationWarning {
                    category: "data_excluded".to_string(),
                    object_name: format!("{}.{}", t.schema, t.name),
                    message: format!(
                        "Row data skipped by --exclude-table-data for '{}.{}'.",
                        t.schema, t.name
                    ),
                });
                continue;
            }

            let loadable: Vec<&ColumnDef> = t.columns.iter().filter(|c| c.is_loadable()).collect();
            let mut max_id: Option<i64> = None;
            let loaded_cnt =
                copy_live_table_data(&mut client, &mut sess, t, &loadable, batch_sz, &mut max_id)
                    .await?;
            table_max_ids.push(max_id);

            let verification = if opts.verify {
                Some(verify_live_table(&mut client, &mut sess, t, loaded_cnt, batch_sz).await?)
            } else {
                None
            };
            table_summaries.push(TableMigrationSummary {
                schema: t.schema.clone(),
                name: t.name.clone(),
                rows_loaded: loaded_cnt,
                verification,
            });
        }

        let modules_applied = finalize_target_database(
            &mut sess,
            &extracted,
            &table_max_ids,
            &mut warnings,
            opts.strict_modules,
        )?;

        import.publish(&inst, sess, &table_summaries)?;
        results.push(DatabaseMigrationResult {
            database: extracted.name,
            tables: table_summaries,
            modules_applied,
            warnings,
        });
    }

    Ok(MigrationReport {
        mode: "live".to_string(),
        dry_run: false,
        databases: results,
    })
}

pub async fn list_user_databases(client: &mut TdsClient) -> Result<Vec<String>, SqlError> {
    let rs = client
        .query("SELECT name FROM sys.databases WHERE database_id > 4 ORDER BY name;")
        .await?;
    Ok(rs
        .rows
        .into_iter()
        .filter_map(|r| r.first().and_then(val_as_opt_str))
        .filter(|n| !n.eq_ignore_ascii_case("rdsadmin"))
        .collect())
}

fn val_as_opt_str(v: &SqlValue) -> Option<String> {
    match v {
        SqlValue::Null => None,
        SqlValue::String(s) => Some(s.clone()),
        other => Some(other.to_display_string()),
    }
}

fn val_as_str(v: &SqlValue) -> String {
    val_as_opt_str(v).unwrap_or_default()
}

fn val_as_i64(v: &SqlValue) -> Option<i64> {
    match v {
        SqlValue::TinyInt(x) => Some(*x as i64),
        SqlValue::SmallInt(x) => Some(*x as i64),
        SqlValue::Int(x) => Some(*x as i64),
        SqlValue::BigInt(x) => Some(*x),
        SqlValue::Decimal(d) => {
            if d.scale == 0 {
                Some(d.unscaled as i64)
            } else {
                Some((d.unscaled / 10_i128.pow(d.scale as u32)) as i64)
            }
        }
        SqlValue::Float(f) => Some(*f as i64),
        SqlValue::Real(f) => Some(*f as i64),
        SqlValue::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn require_enforced(row: &[SqlValue], name_index: usize, range: std::ops::Range<usize>) -> Result<(), SqlError> {
    let name = row.get(name_index).ok_or_else(|| SqlError::internal("Missing constraint name."))?;
    let flags = row.get(range).ok_or_else(|| SqlError::internal("Missing enforcement metadata."))?;
    if flags.iter().any(|v| !matches!(v, SqlValue::Bit(false) | SqlValue::Int(0) | SqlValue::TinyInt(0))) {
        return Err(SqlError::internal(format!(
            "Cannot preserve disabled or untrusted metadata for '{}'.", val_as_str(name)
        )));
    }
    Ok(())
}

fn val_as_bool(v: &SqlValue) -> bool {
    match v {
        SqlValue::Bit(b) => *b,
        SqlValue::TinyInt(x) => *x != 0,
        SqlValue::SmallInt(x) => *x != 0,
        SqlValue::Int(x) => *x != 0,
        SqlValue::BigInt(x) => *x != 0,
        SqlValue::String(s) => matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true"),
        _ => false,
    }
}

async fn try_query(client: &mut TdsClient, sql: &str) -> Option<ResultSet> {
    client.query(sql).await.ok()
}

pub async fn extract_live_database(
    client: &mut TdsClient,
    db_name: &str,
) -> Result<MigratedDatabase, SqlError> {
    client.use_database(db_name).await?;

    let mut compatibility_level = 160;
    let mut collation_name = None;
    let db_meta = client
        .query(&format!(
            "SELECT compatibility_level, collation_name FROM sys.databases WHERE name = N'{}';",
            escape_sql_str(db_name)
        ))
        .await?;
    if let Some(row) = db_meta.rows.first() {
        if let Some(cl) = row.first().and_then(val_as_i64) {
            compatibility_level = cl as i32;
        }
        collation_name = row.get(1).and_then(val_as_opt_str);
    }

    // Schemas
    let sch_rs = client
        .query("SELECT schema_id, name FROM sys.schemas WHERE schema_id >= 1 ORDER BY schema_id;")
        .await?;
    let mut schema_by_id: HashMap<i64, String> = HashMap::new();
    let mut schemas = Vec::new();
    for r in &sch_rs.rows {
        if let (Some(sid), Some(sname)) = (r.first().and_then(val_as_i64), r.get(1).and_then(val_as_opt_str)) {
            schema_by_id.insert(sid, sname.clone());
            schemas.push(sname);
        }
    }

    // Types lookup (system + scalar)
    let tp_rs = client
        .query("SELECT user_type_id, system_type_id, name FROM sys.types;")
        .await?;
    let mut type_by_user_id: HashMap<i64, String> = HashMap::new();
    for r in &tp_rs.rows {
        if let (Some(utid), Some(tname)) = (r.first().and_then(val_as_i64), r.get(2).and_then(val_as_opt_str)) {
            type_by_user_id.insert(utid, tname);
        }
    }

    let mut warnings = Vec::new();

    // Check optional SQL Server unsupported features (CLR assemblies, memory-optimized tables, columnstore indexes)
    if let Some(asm_rs) = try_query(client, "SELECT name FROM sys.assemblies WHERE is_user_defined = 1;").await {
        for r in asm_rs.rows {
            if let Some(aname) = r.first().and_then(val_as_opt_str) {
                warnings.push(MigrationWarning {
                    category: "unsupported_clr".to_string(),
                    object_name: aname,
                    message: ".NET CLR assembly cannot be migrated into pockettsql.".to_string(),
                });
            }
        }
    }
    if let Some(mem_rs) = try_query(
        client,
        "SELECT s.name, t.name FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE t.is_memory_optimized = 1;",
    )
    .await
    {
        for r in mem_rs.rows {
            if let (Some(sn), Some(tn)) = (r.first().and_then(val_as_opt_str), r.get(1).and_then(val_as_opt_str)) {
                warnings.push(MigrationWarning {
                    category: "memory_optimized".to_string(),
                    object_name: format!("{sn}.{tn}"),
                    message: "MEMORY_OPTIMIZED=ON will be created as standard ACID/MVCC table in pockettsql.".to_string(),
                });
            }
        }
    }

    // Table types
    let mut table_types = Vec::new();
    {
        let tt_rs = client.query(
            "SELECT s.name, tt.name, c.name, tp.name, c.max_length, c.precision, c.scale, c.is_nullable
             FROM sys.table_types tt
             JOIN sys.schemas s ON s.schema_id = tt.schema_id
             JOIN sys.columns c ON c.object_id = tt.type_table_object_id
             JOIN sys.types tp ON tp.user_type_id = c.user_type_id
             ORDER BY s.name, tt.name, c.column_id;",
        ).await?;
        let mut tt_map: HashMap<(String, String), Vec<ColumnDef>> = HashMap::new();
        let mut tt_order: Vec<(String, String)> = Vec::new();
        for r in tt_rs.rows {
            let sname = val_as_str(&r[0]);
            let tname = val_as_str(&r[1]);
            let key = (sname.clone(), tname.clone());
            if !tt_map.contains_key(&key) {
                tt_order.push(key.clone());
            }
            let type_name = val_as_str(&r[3]).to_ascii_lowercase();
            let raw_len = r.get(4).and_then(val_as_i64).unwrap_or(0) as i32;
            let is_max = raw_len == -1;
            let char_len = if matches!(type_name.as_str(), "nchar" | "nvarchar") && raw_len > 0 {
                (raw_len / 2).max(1)
            } else {
                raw_len
            };
            tt_map.entry(key).or_default().push(ColumnDef {
                name: val_as_str(&r[2]),
                type_name,
                max_length: char_len,
                precision: r.get(5).and_then(val_as_i64).unwrap_or(18) as u8,
                scale: r.get(6).and_then(val_as_i64).unwrap_or(0) as u8,
                is_max,
                nullable: r.get(7).is_some_and(val_as_bool),
                is_identity: false,
                identity_seed: 1,
                identity_increment: 1,
                identity_last_value: None,
                is_computed: false,
                computed_definition: None,
                is_persisted: false,
                default_definition: None,
                default_name: None,
                collation_name: None,
                masking_function: None,
            });
        }
        for (sn, tn) in tt_order {
            if let Some(cols) = tt_map.remove(&(sn.clone(), tn.clone())) {
                table_types.push(TableTypeDef {
                    schema: sn,
                    name: tn,
                    columns: cols,
                });
            }
        }
    }

    // Sequences
    let mut sequences = Vec::new();
    {
        let seq_rs = client.query(
            "SELECT s.name, q.name, CAST(q.start_value AS BIGINT), CAST(q.increment AS BIGINT), CAST(q.current_value AS BIGINT)
             FROM sys.sequences q
             JOIN sys.schemas s ON s.schema_id = q.schema_id
             ORDER BY s.name, q.name;",
        ).await?;
        for r in seq_rs.rows {
            sequences.push(SequenceDef {
                schema: val_as_str(&r[0]),
                name: val_as_str(&r[1]),
                type_name: "bigint".to_string(),
                start_value: r.get(2).and_then(val_as_i64).unwrap_or(1),
                increment: r.get(3).and_then(val_as_i64).unwrap_or(1),
                current_value: r.get(4).and_then(val_as_i64),
            });
        }
    }

    // Synonyms
    let mut synonyms = Vec::new();
    {
        let syn_rs = client.query(
            "SELECT s.name, sy.name, sy.base_object_name
             FROM sys.synonyms sy
             JOIN sys.schemas s ON s.schema_id = sy.schema_id
             ORDER BY s.name, sy.name;",
        ).await?;
        for r in syn_rs.rows {
            synonyms.push(SynonymDef {
                schema: val_as_str(&r[0]),
                name: val_as_str(&r[1]),
                base_object_name: val_as_str(&r[2]),
            });
        }
    }

    // User Tables
    let tbl_rs = client
        .query(
            "SELECT t.object_id, s.name, t.name
             FROM sys.tables t
             JOIN sys.schemas s ON s.schema_id = t.schema_id
             WHERE t.is_ms_shipped = 0
             ORDER BY s.name, t.name;",
        )
        .await?;
    let mut tables: Vec<TableDef> = Vec::with_capacity(tbl_rs.rows.len());
    let mut tbl_by_oid: HashMap<i64, usize> = HashMap::new();
    let mut col_by_oid_cid: HashMap<(i64, i64), String> = HashMap::new();
    for r in tbl_rs.rows {
        if let Some(oid) = r.first().and_then(val_as_i64) {
            let schema = val_as_str(&r[1]);
            let name = val_as_str(&r[2]);
            // Skip internal temporal history tables if they look ship/system; normal user tables preserved
            let _ = &schema_by_id;
            tbl_by_oid.insert(oid, tables.len());
            tables.push(TableDef {
                schema,
                name,
                columns: Vec::new(),
                primary_key: None,
                unique_constraints: Vec::new(),
                check_constraints: Vec::new(),
                indexes: Vec::new(),
                foreign_keys: Vec::new(),
            });
        }
    }

    // Columns
    let col_rs = client
        .query(
            "SELECT c.object_id, c.column_id, c.name, c.user_type_id, c.max_length, c.precision, c.scale,
                    c.collation_name, c.is_nullable, c.is_identity, c.is_computed,
                    CAST(ic.seed_value AS BIGINT), CAST(ic.increment_value AS BIGINT), CAST(ic.last_value AS BIGINT),
                    cc.definition, cc.is_persisted, df.name, df.definition
             FROM sys.columns c
             JOIN sys.tables t ON t.object_id = c.object_id
             LEFT JOIN sys.identity_columns ic ON ic.object_id = c.object_id AND ic.column_id = c.column_id
             LEFT JOIN sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id
             LEFT JOIN sys.default_constraints df ON df.parent_object_id = c.object_id AND df.parent_column_id = c.column_id
             WHERE t.is_ms_shipped = 0
             ORDER BY c.object_id, c.column_id;",
        )
        .await?;
    for r in col_rs.rows {
        let Some(oid) = r.first().and_then(val_as_i64) else {
            continue;
        };
        let Some(&ti) = tbl_by_oid.get(&oid) else {
            continue;
        };
        let cid = r.get(1).and_then(val_as_i64).unwrap_or(0);
        let col_name = val_as_str(&r[2]);
        col_by_oid_cid.insert((oid, cid), col_name.clone());

        let utid = r.get(3).and_then(val_as_i64).unwrap_or(0);
        let type_name = type_by_user_id
            .get(&utid)
            .cloned()
            .unwrap_or_else(|| "nvarchar".to_string())
            .to_ascii_lowercase();
        let raw_len = r.get(4).and_then(val_as_i64).unwrap_or(0) as i32;
        let is_max = raw_len == -1;
        let char_len = if matches!(type_name.as_str(), "nchar" | "nvarchar") && raw_len > 0 {
            (raw_len / 2).max(1)
        } else {
            raw_len
        };
        let is_identity = r.get(9).is_some_and(val_as_bool);
        let (identity_seed, identity_increment, identity_last_value) = if is_identity {
            let fields = r.get(11..14).ok_or_else(|| SqlError::internal("Missing identity metadata."))?;
            let last = match &fields[2] {
                SqlValue::Null => None,
                v => Some(crate::loader::identity_integer(v)?),
            };
            (crate::loader::identity_integer(&fields[0])?, crate::loader::identity_integer(&fields[1])?, last)
        } else {
            (1, 1, None)
        };
        tables[ti].columns.push(ColumnDef {
            name: col_name,
            type_name,
            max_length: char_len,
            precision: r.get(5).and_then(val_as_i64).unwrap_or(18) as u8,
            scale: r.get(6).and_then(val_as_i64).unwrap_or(0) as u8,
            is_max,
            nullable: r.get(8).is_some_and(val_as_bool),
            is_identity,
            is_computed: r.get(10).is_some_and(val_as_bool),
            identity_seed,
            identity_increment,
            identity_last_value,
            computed_definition: r.get(14).and_then(val_as_opt_str),
            is_persisted: r.get(15).is_some_and(val_as_bool),
            default_name: r.get(16).and_then(val_as_opt_str),
            default_definition: r.get(17).and_then(val_as_opt_str),
            collation_name: r.get(7).and_then(val_as_opt_str),
            masking_function: None,
        });
    }

    // Check constraints
    {
        let ck_rs = client.query(
            "SELECT parent_object_id, name, definition, is_disabled, is_not_trusted FROM sys.check_constraints;",
        ).await?;
        for r in ck_rs.rows {
            if let Some(oid) = r.first().and_then(val_as_i64)
                && let Some(&ti) = tbl_by_oid.get(&oid)
            {
                require_enforced(&r, 1, 3..5)?;
                tables[ti].check_constraints.push(CheckConstraintDef {
                    name: val_as_str(&r[1]),
                    definition: val_as_str(&r[2]),
                });
            }
        }
    }

    // The tuning advisor leaves hypothetical indexes, which hold no data and serve no query.
    // A missing filter can turn a filtered unique index into a different constraint.
    let idx_rs = client.query(
        "SELECT i.object_id, i.index_id, i.name, i.type, i.is_unique, i.is_primary_key, i.is_unique_constraint, i.filter_definition, i.has_filter, i.is_disabled
         FROM sys.indexes i
         JOIN sys.tables t ON t.object_id = i.object_id
         WHERE t.is_ms_shipped = 0 AND i.index_id > 0 AND i.name IS NOT NULL AND i.is_hypothetical = 0
         ORDER BY i.object_id, i.index_id;",
    ).await?;

    let ic_rs = client
        .query(
            "SELECT ic.object_id, ic.index_id, ic.column_id, ic.key_ordinal, ic.is_descending_key, ic.is_included_column
             FROM sys.index_columns ic
             JOIN sys.tables t ON t.object_id = ic.object_id
             WHERE t.is_ms_shipped = 0
             ORDER BY ic.object_id, ic.index_id, ic.is_included_column, ic.key_ordinal, ic.index_column_id;",
        )
        .await?;
    let mut ic_map: HashMap<(i64, i64), (Vec<IndexColumnDef>, Vec<String>)> = HashMap::new();
    for r in ic_rs.rows {
        let Some(oid) = r.first().and_then(val_as_i64) else {
            continue;
        };
        let iid = r.get(1).and_then(val_as_i64).unwrap_or(0);
        let cid = r.get(2).and_then(val_as_i64).unwrap_or(0);
        let Some(cname) = col_by_oid_cid.get(&(oid, cid)) else {
            continue;
        };
        let desc = r.get(4).is_some_and(val_as_bool);
        let included = r.get(5).is_some_and(val_as_bool);
        let entry = ic_map.entry((oid, iid)).or_default();
        if included {
            entry.1.push(cname.clone());
        } else {
            entry.0.push(IndexColumnDef {
                name: cname.clone(),
                descending: desc,
            });
        }
    }

    for r in idx_rs.rows {
        let Some(oid) = r.first().and_then(val_as_i64) else {
            continue;
        };
        let Some(&ti) = tbl_by_oid.get(&oid) else {
            continue;
        };
        let iid = r.get(1).and_then(val_as_i64).unwrap_or(0);
        require_enforced(&r, 2, 9..10)?;
        let name = val_as_str(&r[2]);
        let idx_type = r.get(3).and_then(val_as_i64).unwrap_or(2);
        let is_unique = r.get(4).is_some_and(val_as_bool);
        let is_pk = r.get(5).is_some_and(val_as_bool);
        let is_uq_constraint = r.get(6).is_some_and(val_as_bool);
        let filter_definition = r.get(7).and_then(val_as_opt_str);
        if idx_type == 5 || idx_type == 6 {
            warnings.push(MigrationWarning {
                category: "columnstore_index".to_string(),
                object_name: format!("{}.{}.{}", tables[ti].schema, tables[ti].name, name),
                message: "Columnstore index skipped; standard SQLite row B-tree storage is used.".to_string(),
            });
            continue;
        }
        if r.get(8).is_some_and(val_as_bool)
            && filter_definition.as_deref().is_none_or(|s| s.trim().is_empty())
        {
            return Err(SqlError::internal(format!("Missing predicate for filtered index '{name}'.")));
        }
        let (cols, inc) = ic_map.remove(&(oid, iid))
            .filter(|(keys, _)| !keys.is_empty())
            .ok_or_else(|| SqlError::internal(format!("Missing index key for '{name}'.")))?;
        if is_pk {
            tables[ti].primary_key = Some(PrimaryKeyDef { name, columns: cols });
        } else if is_uq_constraint {
            tables[ti].unique_constraints.push(UniqueConstraintDef { name, columns: cols });
        } else {
            tables[ti].indexes.push(IndexDef {
                name,
                is_unique,
                is_primary_key: false,
                is_unique_constraint: false,
                columns: cols,
                included_columns: inc,
                filter_definition,
            });
        }
    }

    // Foreign Keys
    let fk_rs = client
        .query(
            "SELECT fk.object_id, fk.name, fk.parent_object_id, fk.referenced_object_id,
                    fk.delete_referential_action, fk.update_referential_action, fk.is_disabled, fk.is_not_trusted
             FROM sys.foreign_keys fk
             ORDER BY fk.object_id;",
        )
        .await?;
    let fkc_rs = client
        .query(
            "SELECT constraint_object_id, parent_object_id, parent_column_id, referenced_object_id, referenced_column_id
             FROM sys.foreign_key_columns
             ORDER BY constraint_object_id, constraint_column_id;",
        )
        .await?;
    let mut fk_cols_map: HashMap<i64, (Vec<String>, Vec<String>)> = HashMap::new();
    for r in fkc_rs.rows {
        let Some(fk_oid) = r.first().and_then(val_as_i64) else {
            continue;
        };
        let p_oid = r.get(1).and_then(val_as_i64).unwrap_or(0);
        let p_cid = r.get(2).and_then(val_as_i64).unwrap_or(0);
        let r_oid = r.get(3).and_then(val_as_i64).unwrap_or(0);
        let r_cid = r.get(4).and_then(val_as_i64).unwrap_or(0);
        if let (Some(pc), Some(rc)) = (
            col_by_oid_cid.get(&(p_oid, p_cid)),
            col_by_oid_cid.get(&(r_oid, r_cid)),
        ) {
            let entry = fk_cols_map.entry(fk_oid).or_default();
            entry.0.push(pc.clone());
            entry.1.push(rc.clone());
        } else if tbl_by_oid.contains_key(&p_oid) {
            return Err(SqlError::internal("Missing foreign key column metadata."));
        }
    }
    for r in fk_rs.rows {
        let Some(fk_oid) = r.first().and_then(val_as_i64) else {
            continue;
        };
        require_enforced(&r, 1, 6..8)?;
        let fk_name = val_as_str(&r[1]);
        let p_oid = r.get(2).and_then(val_as_i64).unwrap_or(0);
        let r_oid = r.get(3).and_then(val_as_i64).unwrap_or(0);
        let del_act = match r.get(4).and_then(val_as_i64).unwrap_or(0) {
            1 => "CASCADE",
            2 => "SET NULL",
            3 => "SET DEFAULT",
            _ => "NO ACTION",
        }
        .to_string();
        let upd_act = match r.get(5).and_then(val_as_i64).unwrap_or(0) {
            1 => "CASCADE",
            2 => "SET NULL",
            3 => "SET DEFAULT",
            _ => "NO ACTION",
        }
        .to_string();
        if let (Some(&pi), Some(&ri)) = (tbl_by_oid.get(&p_oid), tbl_by_oid.get(&r_oid)) {
            let ref_schema = tables[ri].schema.clone();
            let ref_table = tables[ri].name.clone();
            let (columns, ref_columns) = fk_cols_map.remove(&fk_oid)
                .ok_or_else(|| SqlError::internal(format!("Missing columns for foreign key '{fk_name}'.")))?;
            tables[pi].foreign_keys.push(ForeignKeyDef {
                name: fk_name,
                columns,
                ref_schema,
                ref_table,
                ref_columns,
                delete_action: del_act,
                update_action: upd_act,
            });
        } else if tbl_by_oid.contains_key(&p_oid) {
            return Err(SqlError::internal(format!("Missing referenced table for '{fk_name}'.")));
        }
    }

    // Modules (Views, Functions, Procedures, Triggers)
    let mut modules = Vec::new();
    let mod_rs = client
        .query(
            "SELECT s.name, o.name, o.type, sm.definition
             FROM sys.sql_modules sm
             JOIN sys.objects o ON o.object_id = sm.object_id
             JOIN sys.schemas s ON s.schema_id = o.schema_id
             WHERE o.is_ms_shipped = 0 AND sm.definition IS NOT NULL
             ORDER BY o.type, s.name, o.name;",
        )
        .await?;
    let mut seen_mods: HashSet<(String, String)> = HashSet::new();
    for r in mod_rs.rows {
        let sname = val_as_str(&r[0]);
        let oname = val_as_str(&r[1]);
        let ty = val_as_str(&r[2]).trim().to_ascii_uppercase();
        let def = val_as_str(&r[3]);
        if !seen_mods.insert((sname.to_ascii_lowercase(), oname.to_ascii_lowercase())) {
            continue;
        }
        let kind = match ty.as_str() {
            "V" => ModuleKind::View,
            "FN" | "IF" | "TF" => ModuleKind::Function,
            "P" => ModuleKind::Procedure,
            "TR" => ModuleKind::Trigger,
            _ => continue,
        };
        modules.push(ModuleDef {
            schema: sname,
            name: oname,
            kind,
            definition: def,
        });
    }

    Ok(MigratedDatabase {
        name: db_name.to_string(),
        compatibility_level,
        collation_name,
        schemas,
        table_types,
        sequences,
        synonyms,
        tables,
        modules,
        warnings,
    })
}

struct TableScan<'a> {
    select: String,
    order: Option<String>,
    seek: Vec<(usize, &'a ColumnDef)>,
    offset: usize,
    total: usize,
    batch: usize,
}

struct Page {
    sql: String,
    offset: usize,
    expected: usize,
}

impl Page {
    fn validate(&self, rs: &ResultSet, width: usize) -> Result<(), SqlError> {
        if rs.rows.len() != self.expected || rs.columns.len() != width
            || rs.rows.iter().any(|row| row.len() != width)
        {
            return Err(SqlError::internal(format!(
                "Migration scan changed at offset {}: expected {} rows with {} columns, got {} rows with {} columns.",
                self.offset, self.expected, width, rs.rows.len(), rs.columns.len()
            )));
        }
        Ok(())
    }
}

impl<'a> TableScan<'a> {
    fn new(table: &TableDef, cols: &[&'a ColumnDef], total: usize, batch: usize) -> Self {
        // OFFSET across ties can skip or multiply rows. Only a unique key
        // permits paging. Read an unkeyed relation in a single statement.
        let pk = table.primary_key.as_ref().filter(|pk| !pk.columns.is_empty());
        let order = pk
            .map(|pk| pk.columns.iter().map(|c| bracket_ident(&c.name)).collect::<Vec<_>>().join(", "));
        // Seeking past the last key keeps each page cheap, while OFFSET reads
        // all the earlier rows again. It needs a key whose literal compares
        // exactly as the stored value does, which excludes text and floats.
        let seek = pk.and_then(|pk| {
            pk.columns.iter().map(|key| {
                cols.iter().enumerate()
                    .find(|(_, c)| c.name.eq_ignore_ascii_case(&key.name))
                    .filter(|(_, c)| matches!(
                        c.type_name.to_ascii_lowercase().as_str(),
                        "tinyint" | "smallint" | "int" | "bigint" | "decimal" | "numeric" | "date"
                    ))
                    .map(|(i, c)| (i, *c))
            }).collect::<Option<Vec<_>>>()
        }).unwrap_or_default();
        let select = format!("SELECT {} FROM {}", build_select_projection(cols), qualified_name(&table.schema, &table.name));
        Self { select, order, seek, offset: 0, total, batch: batch.max(1) }
    }

    /// `(a > 1) OR (a = 1 AND b > 2)` for the key that ended the last page.
    fn after(&self, last: &[SqlValue]) -> Result<String, SqlError> {
        let keys = self.seek.iter()
            .map(|(i, c)| {
                let value = last.get(*i).ok_or_else(|| SqlError::internal("Migration page lacks its key column."))?;
                Ok((bracket_ident(&c.name), format_sql_literal(value, c)?))
            })
            .collect::<Result<Vec<_>, SqlError>>()?;
        Ok((0..keys.len()).map(|n| {
            let mut terms: Vec<_> = keys[..n].iter().map(|(name, v)| format!("{name} = {v}")).collect();
            terms.push(format!("{} > {}", keys[n].0, keys[n].1));
            format!("({})", terms.join(" AND "))
        }).collect::<Vec<_>>().join(" OR "))
    }

    /// `last` is the final row of the previous page.
    fn next_page(&mut self, last: Option<&[SqlValue]>) -> Result<Option<Page>, SqlError> {
        let offset = self.offset;
        if offset >= self.total { return Ok(None); }
        let (sql, expected) = match &self.order {
            Some(key) if self.total > self.batch => {
                let n = self.batch.min(self.total - offset);
                let sql = match last {
                    Some(row) if !self.seek.is_empty() =>
                        format!("{} WHERE {} ORDER BY {key} OFFSET 0 ROWS FETCH NEXT {n} ROWS ONLY;", self.select, self.after(row)?),
                    _ => format!("{} ORDER BY {key} OFFSET {offset} ROWS FETCH NEXT {n} ROWS ONLY;", self.select),
                };
                (sql, n)
            }
            Some(key) => (format!("{} ORDER BY {key};", self.select), self.total),
            None => (format!("{};", self.select), self.total),
        };
        self.offset += expected;
        Ok(Some(Page { sql, offset, expected }))
    }
}

async fn copy_live_table_data(
    client: &mut TdsClient,
    sess: &mut Session,
    table: &TableDef,
    loadable_cols: &[&ColumnDef],
    batch_size: usize,
    max_identity: &mut Option<i64>,
) -> Result<usize, SqlError> {
    let tname = qualified_name(&table.schema, &table.name);
    let total = checked_count(&client.query(&format!("SELECT COUNT_BIG(*) FROM {tname};")).await?)?;
    if total == 0 {
        return Ok(0);
    }
    if loadable_cols.is_empty() {
        return Err(SqlError::internal(format!("{tname} has rows but no importable columns.")));
    }
    let mut scan = TableScan::new(table, loadable_cols, total, batch_size);
    let mut last: Option<Vec<SqlValue>> = None;
    while let Some(page) = scan.next_page(last.as_deref())? {
        let rs = client.query(&page.sql).await?;
        page.validate(&rs, loadable_cols.len())?;
        for chunk in rs.rows.chunks(batch_size) {
            load_table_rows_batch(sess, table, loadable_cols, chunk, max_identity)?;
        }
        last = rs.rows.into_iter().next_back();
    }
    Ok(total)
}

async fn verify_live_table(
    client: &mut TdsClient,
    sess: &mut Session,
    table: &TableDef,
    expected_source_rows: usize,
    batch: usize,
) -> Result<VerifyTableResult, SqlError> {
    let target_rows = query_target_table_count(sess, &table.schema, &table.name)?;
    let mut sample_mismatch = if target_rows != expected_source_rows {
        Some(format!(
            "row count mismatch: source={expected_source_rows}, target={target_rows}"
        ))
    } else {
        None
    };

    let tname = qualified_name(&table.schema, &table.name);
    let current = checked_count(&client.query(&format!("SELECT COUNT_BIG(*) FROM {tname};")).await?)?;
    if current != expected_source_rows {
        return Err(SqlError::internal(format!("Source count changed during migration of {tname}.")));
    }
    if sample_mismatch.is_none() && target_rows > 0 {
        let cols: Vec<_> = table.columns.iter().filter(|c| c.is_loadable()).collect();
        let types: Vec<_> = cols.iter().map(|c| c.type_name.to_ascii_lowercase()).collect();
        let mut scan = TableScan::new(table, &cols, current, batch);
        let ordered = scan.order.is_some();
        let mut last: Option<Vec<SqlValue>> = None;
        while let Some(page) = scan.next_page(last.as_deref())? {
            let src = client.query(&page.sql).await?;
            let out = sess.execute_batch(&page.sql)?;
            let dst = first_rs(&out).ok_or_else(|| SqlError::internal("Missing verification result set."))?;
            page.validate(&src, cols.len())?;
            page.validate(dst, cols.len())?;
            if let Some(i) = mismatch(&types, &src.rows, &dst.rows, ordered)? {
                sample_mismatch = Some(format!("Value or multiplicity mismatch at target row {}", page.offset + i + 1));
                break;
            }
            last = src.rows.into_iter().next_back();
        }
    }

    Ok(VerifyTableResult {
        source_rows: expected_source_rows,
        target_rows,
        rows_matched: target_rows == expected_source_rows && sample_mismatch.is_none(),
        sample_mismatch,
    })
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    #[test]
    fn failed_second_insert_rolls_back_and_does_not_publish_identity() {
        let engine = Engine::new(Instance::in_memory().unwrap());
        let mut sess = engine.open_session("master", "sa").unwrap();
        sess.execute_batch("CREATE TABLE dbo.ids (id INT IDENTITY(1,1) PRIMARY KEY);").unwrap();
        let table = TableDef {
            schema: "dbo".into(), name: "ids".into(), columns: vec![ColumnDef {
                name: "id".into(), type_name: "int".into(), max_length: 4, precision: 10,
                scale: 0, is_max: false, nullable: false, is_identity: true, identity_seed: 1,
                identity_increment: 1, identity_last_value: None, is_computed: false,
                computed_definition: None, is_persisted: false, default_definition: None,
                default_name: None, collation_name: None, masking_function: None,
            }], primary_key: None, unique_constraints: vec![], check_constraints: vec![],
            indexes: vec![], foreign_keys: vec![],
        };
        let cols = [&table.columns[0]];
        let mut last = None;
        let mut rows: Vec<_> = (1..=250).map(|i| vec![SqlValue::Int(i)]).collect();
        rows.push(rows[0].clone());
        assert!(load_table_rows_batch(&mut sess, &table, &cols, &rows, &mut last).is_err());
        assert_eq!(sess.trancount(), 0);
        assert_eq!(last, None);
        assert_eq!(query_target_table_count(&mut sess, "dbo", "ids").unwrap(), 0);
        assert!(load_table_rows_batch(&mut sess, &table, &cols, &[vec![]], &mut last).is_err());
        load_table_rows_batch(&mut sess, &table, &cols, &rows[..1], &mut last).unwrap();
        assert_eq!(last, Some(1));
    }
}
