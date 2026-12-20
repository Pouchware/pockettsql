use std::collections::{HashMap, HashSet};

use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_tds::{TdsClient, TdsClientConfig, TdsEncryptMode};
use pockettsql_types::{ResultSet, SqlError, SqlValue};

use crate::ddl_emit::{bracket_ident, escape_sql_str, qualified_name};
use crate::loader::{
    checked_count, create_target_database, finalize_target_database, first_rs, load_table_rows_batch,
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

    if opts.dry_run {
        let mut results = Vec::with_capacity(target_dbs.len());
        for db_name in &target_dbs {
            let mut extracted = extract_live_database(&mut client, db_name).await?;
            if let Some(target_name) = resolve_target_db_name(&opts.rename_dbs, db_name) {
                extracted.name = target_name;
            }
            results.push(validate_dry_run(&extracted));
        }
        return Ok(MigrationReport {
            mode: "live".to_string(),
            dry_run: true,
            databases: results,
        });
    }

    let inst = Instance::open_dir(&opts.data_dir)?;
    let engine = Engine::new(inst);
    let mut results = Vec::with_capacity(target_dbs.len());
    let batch_sz = opts.batch_size.max(1);

    for db_name in &target_dbs {
        let mut extracted = extract_live_database(&mut client, db_name).await?;
        if let Some(target_name) = resolve_target_db_name(&opts.rename_dbs, db_name) {
            extracted.name = target_name;
        }
        let mut sess = create_target_database(&engine, &extracted, opts.replace)?;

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
    if let Some(tt_rs) = try_query(
        client,
        "SELECT s.name, tt.name, c.name, tp.name, c.max_length, c.precision, c.scale, c.is_nullable
         FROM sys.table_types tt
         JOIN sys.schemas s ON s.schema_id = tt.schema_id
         JOIN sys.columns c ON c.object_id = tt.type_table_object_id
         JOIN sys.types tp ON tp.user_type_id = c.user_type_id
         ORDER BY s.name, tt.name, c.column_id;",
    )
    .await
    {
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
    if let Some(seq_rs) = try_query(
        client,
        "SELECT s.name, q.name, CAST(q.start_value AS BIGINT), CAST(q.increment AS BIGINT), CAST(q.current_value AS BIGINT)
         FROM sys.sequences q
         JOIN sys.schemas s ON s.schema_id = q.schema_id
         ORDER BY s.name, q.name;",
    )
    .await
    {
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
    if let Some(syn_rs) = try_query(
        client,
        "SELECT s.name, sy.name, sy.base_object_name
         FROM sys.synonyms sy
         JOIN sys.schemas s ON s.schema_id = sy.schema_id
         ORDER BY s.name, sy.name;",
    )
    .await
    {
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
        tables[ti].columns.push(ColumnDef {
            name: col_name,
            type_name,
            max_length: char_len,
            precision: r.get(5).and_then(val_as_i64).unwrap_or(18) as u8,
            scale: r.get(6).and_then(val_as_i64).unwrap_or(0) as u8,
            is_max,
            nullable: r.get(8).is_some_and(val_as_bool),
            is_identity: r.get(9).is_some_and(val_as_bool),
            is_computed: r.get(10).is_some_and(val_as_bool),
            identity_seed: r.get(11).and_then(val_as_i64).unwrap_or(1),
            identity_increment: r.get(12).and_then(val_as_i64).unwrap_or(1),
            identity_last_value: r.get(13).and_then(val_as_i64),
            computed_definition: r.get(14).and_then(val_as_opt_str),
            is_persisted: r.get(15).is_some_and(val_as_bool),
            default_name: r.get(16).and_then(val_as_opt_str),
            default_definition: r.get(17).and_then(val_as_opt_str),
            collation_name: r.get(7).and_then(val_as_opt_str),
            masking_function: None,
        });
    }

    // Check constraints
    if let Some(ck_rs) = try_query(
        client,
        "SELECT parent_object_id, name, definition FROM sys.check_constraints;",
    )
    .await
    {
        for r in ck_rs.rows {
            if let Some(oid) = r.first().and_then(val_as_i64)
                && let Some(&ti) = tbl_by_oid.get(&oid)
            {
                tables[ti].check_constraints.push(CheckConstraintDef {
                    name: val_as_str(&r[1]),
                    definition: val_as_str(&r[2]),
                });
            }
        }
    }

    // Indexes + Index Columns (with optional filter_definition & is_included_column on full SQL Server)
    let full_idx_rs = try_query(
        client,
        "SELECT i.object_id, i.index_id, i.name, i.type, i.is_unique, i.is_primary_key, i.is_unique_constraint, i.filter_definition
         FROM sys.indexes i
         JOIN sys.tables t ON t.object_id = i.object_id
         WHERE t.is_ms_shipped = 0 AND i.index_id > 0 AND i.name IS NOT NULL
         ORDER BY i.object_id, i.index_id;",
    )
    .await;
    let idx_rs = match full_idx_rs {
        Some(rs) => rs,
        None => {
            client
                .query(
                    "SELECT i.object_id, i.index_id, i.name, i.type, i.is_unique, i.is_primary_key, i.is_unique_constraint, NULL
                     FROM sys.indexes i
                     JOIN sys.tables t ON t.object_id = i.object_id
                     WHERE t.is_ms_shipped = 0 AND i.index_id > 0 AND i.name IS NOT NULL
                     ORDER BY i.object_id, i.index_id;",
                )
                .await?
        }
    };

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
        let (cols, inc) = ic_map.remove(&(oid, iid)).unwrap_or_default();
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
                    fk.delete_referential_action, fk.update_referential_action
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
        }
    }
    for r in fk_rs.rows {
        let Some(fk_oid) = r.first().and_then(val_as_i64) else {
            continue;
        };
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
            let (columns, ref_columns) = fk_cols_map.remove(&fk_oid).unwrap_or_default();
            tables[pi].foreign_keys.push(ForeignKeyDef {
                name: fk_name,
                columns,
                ref_schema,
                ref_table,
                ref_columns,
                delete_action: del_act,
                update_action: upd_act,
            });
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

fn build_select_projection(loadable_cols: &[&ColumnDef]) -> String {
    loadable_cols
        .iter()
        .map(|c| {
            let b = bracket_ident(&c.name);
            match c.type_name.to_ascii_lowercase().as_str() {
                "hierarchyid" => format!("{b}.ToString() AS {b}"),
                "geometry" | "geography" => format!("{b}.STAsText() AS {b}"),
                "xml" => format!("CAST({b} AS NVARCHAR(MAX)) AS {b}"),
                _ => b,
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

struct TableScan {
    select: String,
    order: Option<String>,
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

impl TableScan {
    fn new(table: &TableDef, projection: &str, total: usize, batch: usize) -> Self {
        // OFFSET across ties can skip or multiply rows. Only a unique key
        // permits paging. Read an unkeyed relation in a single statement.
        let order = table.primary_key.as_ref().filter(|pk| !pk.columns.is_empty())
            .map(|pk| pk.columns.iter().map(|c| bracket_ident(&c.name)).collect::<Vec<_>>().join(", "));
        let select = format!("SELECT {projection} FROM {}", qualified_name(&table.schema, &table.name));
        Self { select, order, offset: 0, total, batch: batch.max(1) }
    }
}

impl Iterator for TableScan {
    type Item = Page;
    fn next(&mut self) -> Option<Page> {
        let offset = self.offset;
        if offset >= self.total { return None; }
        let (sql, expected) = match &self.order {
            Some(key) if self.total > self.batch => {
                let n = self.batch.min(self.total - offset);
                (format!("{} ORDER BY {key} OFFSET {offset} ROWS FETCH NEXT {n} ROWS ONLY;", self.select), n)
            }
            Some(key) => (format!("{} ORDER BY {key};", self.select), self.total),
            None => (format!("{};", self.select), self.total),
        };
        self.offset += expected;
        Some(Page { sql, offset, expected })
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
    let projection = build_select_projection(loadable_cols);
    let scan = TableScan::new(table, &projection, total, batch_size);
    for page in scan {
        let rs = client.query(&page.sql).await?;
        page.validate(&rs, loadable_cols.len())?;
        for chunk in rs.rows.chunks(batch_size) {
            load_table_rows_batch(sess, table, loadable_cols, chunk, max_identity)?;
        }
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
        let scan = TableScan::new(table, &build_select_projection(&cols), current, batch);
        let ordered = scan.order.is_some();
        for page in scan {
            let src = client.query(&page.sql).await?;
            let out = sess.execute_batch(&page.sql)?;
            let dst = first_rs(&out).ok_or_else(|| SqlError::internal("Missing verification result set."))?;
            page.validate(&src, cols.len())?;
            page.validate(dst, cols.len())?;
            if let Some(i) = mismatch(&types, &src.rows, &dst.rows, ordered)? {
                sample_mismatch = Some(format!("Value or multiplicity mismatch at target row {}", page.offset + i + 1));
                break;
            }
        }
    }

    Ok(VerifyTableResult {
        source_rows: expected_source_rows,
        target_rows,
        rows_matched: target_rows == expected_source_rows && sample_mismatch.is_none(),
        sample_mismatch,
    })
}

fn parse_naive_dt_str(s: &str) -> Option<chrono::NaiveDateTime> {
    let t = s.trim();
    chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%.f"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S"))
        .ok()
}

fn parse_naive_time_str(s: &str) -> Option<chrono::NaiveTime> {
    let t = s.trim();
    chrono::NaiveTime::parse_from_str(t, "%H:%M:%S%.f")
        .or_else(|_| chrono::NaiveTime::parse_from_str(t, "%H:%M:%S"))
        .ok()
        .or_else(|| parse_naive_dt_str(t).map(|dt| dt.time()))
}

fn clock_value(v: &SqlValue) -> Option<chrono::NaiveTime> {
    match v {
        SqlValue::DateTime2(dt) => Some(dt.time()),
        SqlValue::String(text) => parse_naive_time_str(text),
        _ => None,
    }
}

fn trim_decimal_str(s: &str) -> String {
    let t = s.trim();
    if let Some((int_part, frac)) = t.split_once('.') {
        let trimmed_frac = frac.trim_end_matches('0');
        if trimmed_frac.is_empty() {
            int_part.to_string()
        } else {
            format!("{int_part}.{trimmed_frac}")
        }
    } else {
        t.to_string()
    }
}

// Typed keys keep hash equality identical to ordered comparison. Borrow LOBs
// so verification never has to stringify or duplicate the payload.
#[derive(PartialEq, Eq, Hash)]
enum Cell<'a> {
    Null, Bit(bool), Tiny(u8), Small(i16), Int(i32), Big(i64), Real(u32), Float(u64),
    Decimal(String), Text(&'a str), Binary(&'a [u8]), Guid([u8; 16]),
    Date(chrono::NaiveDate), Time(chrono::NaiveTime), Stamp(chrono::NaiveDateTime),
    Offset(chrono::NaiveDateTime, i16),
    Variant(&'a pockettsql_types::SqlType, Box<Cell<'a>>),
}

fn cell<'a>(ty: &str, v: &'a SqlValue) -> Option<Cell<'a>> {
    use SqlValue::*;
    if v.is_null() { return Some(Cell::Null); }
    if ty == "time" { return clock_value(v).map(Cell::Time); }
    Some(match v {
        Null => Cell::Null,
        Bit(x) => Cell::Bit(*x),
        TinyInt(x) => Cell::Tiny(*x),
        SmallInt(x) => Cell::Small(*x),
        Int(x) => Cell::Int(*x),
        BigInt(x) => Cell::Big(*x),
        Real(x) => Cell::Real(x.to_bits()),
        Float(x) => Cell::Float(x.to_bits()),
        Decimal(x) => Cell::Decimal(trim_decimal_str(&x.to_string())),
        Binary(x) => Cell::Binary(x),
        Guid(x) => Cell::Guid(*x),
        Date(x) => Cell::Date(*x),
        DateTime2(x) => Cell::Stamp(*x),
        DateTimeOffset {dt,offset_minutes} => Cell::Offset(*dt,*offset_minutes),
        Variant {base_type,value} => Cell::Variant(base_type, Box::new(cell("",value)?)),
        String(s) => match ty {
            "decimal" | "numeric" | "money" | "smallmoney" => Cell::Decimal(trim_decimal_str(s)),
            "datetime" | "datetime2" | "smalldatetime" => Cell::Stamp(parse_naive_dt_str(s)?),
            "date" => Cell::Date(chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok()?),
            "datetimeoffset" => {
                let dto = chrono::DateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S%.f %:z")
                    .or_else(|_| chrono::DateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S%.f %z")).ok()?;
                Cell::Offset(dto.naive_local(), i16::try_from(dto.offset().local_minus_utc()/60).ok()?)
            }
            _ => Cell::Text(s),
        }
    })
}

fn values_equivalent(ty: &str, a: &SqlValue, b: &SqlValue) -> bool {
    cell(ty,a).zip(cell(ty,b)).is_some_and(|(x,y)| x == y)
}

fn row_key<'a>(types: &[String], row: &'a [SqlValue]) -> Result<Vec<Cell<'a>>, SqlError> {
    types.iter().zip(row).map(|(ty,v)| cell(ty,v)
        .ok_or_else(|| SqlError::internal(format!("Invalid {ty} in migration verification.")))).collect()
}

// Page::validate has already checked both cardinalities and all row widths.
fn mismatch(types: &[String], src: &[Vec<SqlValue>], dst: &[Vec<SqlValue>], ordered: bool)
    -> Result<Option<usize>, SqlError> {
    if ordered {
        return Ok(src.iter().zip(dst).position(|(a,b)| types.iter().zip(a.iter().zip(b))
            .any(|(ty,(x,y))| !values_equivalent(ty,x,y))));
    }
    let mut counts = HashMap::new();
    for row in src {
        *counts.entry(row_key(types,row)?).or_insert(0usize) += 1;
    }
    for (i,row) in dst.iter().enumerate() {
        let Some(n) = counts.get_mut(&row_key(types,row)?).filter(|n| **n > 0) else {
            return Ok(Some(i));
        };
        *n -= 1;
    }
    Ok(None)
}

#[cfg(test)]
mod verification_tests {
    use super::*;

    #[test]
    fn verification_checks_tail_and_duplicate_counts() {
        let types = ["int".to_owned()];
        let rows: Vec<_> = (0..2003).map(|i| vec![SqlValue::Int(i/2)]).collect();
        let mut copy = rows.clone();
        copy.reverse();
        assert_eq!(mismatch(&types,&rows,&copy,false).unwrap(), None);
        copy.reverse();
        copy[2002] = copy[2000].clone();
        for ordered in [true,false] {
            assert_eq!(mismatch(&types,&rows,&copy,ordered).unwrap(), Some(2002));
        }
    }

    #[test]
    fn time_carriers_do_not_mask_date_precision_text_or_null_differences() {
        let dt = chrono::NaiveDate::from_ymd_opt(1900,1,1).unwrap().and_hms_nano_opt(1,2,3,100).unwrap();
        let v = SqlValue::DateTime2(dt);
        let t = SqlValue::String("01:02:03.0000001".into());
        assert!(values_equivalent("time", &v, &t));
        assert!(!values_equivalent("datetime2", &v, &t));
        assert!(!values_equivalent("time", &v, &SqlValue::String("01:02:03".into())));
        assert!(!values_equivalent("varchar", &t, &SqlValue::String("01:02:03.0000001 ".into())));
        assert!(!values_equivalent("varchar", &SqlValue::Null, &SqlValue::String("NULL".into())));
    }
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
