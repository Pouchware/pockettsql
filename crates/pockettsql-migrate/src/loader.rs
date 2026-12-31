use pockettsql_engine::{Engine, Session};
use pockettsql_parser::parse_batches;
use pockettsql_types::{ExecOutput, ResultSet, SqlError, SqlValue};

use crate::ddl_emit::{
    bracket_ident, emit_add_fk, emit_create_index, emit_create_sequence, emit_create_synonym,
    emit_create_table, emit_create_table_type, escape_sql_str, format_sql_literal, qualified_name,
    sql_type_ddl,
};
use crate::model::{
    ColumnDef, DatabaseMigrationResult, MigratedDatabase, MigrationWarning, TableDef,
    TableMigrationSummary,
};

pub(crate) fn identity_integer(value: &SqlValue) -> Result<i64, SqlError> {
    match value {
        SqlValue::TinyInt(n) => Some(i64::from(*n)),
        SqlValue::SmallInt(n) => Some(i64::from(*n)),
        SqlValue::Int(n) => Some(i64::from(*n)),
        SqlValue::BigInt(n) => Some(*n),
        SqlValue::Decimal(d) if d.scale == 0 => i64::try_from(d.unscaled).ok(),
        _ => None,
    }.ok_or_else(|| SqlError::internal("Expected an exact identity value within BIGINT range."))
}

pub fn first_rs(outputs: &[ExecOutput]) -> Option<&ResultSet> {
    outputs.iter().find_map(|o| match o {
        ExecOutput::ResultSet(rs) => Some(rs),
        _ => None,
    })
}

pub fn validate_dry_run(db: &MigratedDatabase) -> DatabaseMigrationResult {
    let mut warnings = db.warnings.clone();
    for tt in &db.table_types {
        if let Err(e) = emit_create_table_type(tt).and_then(|ddl| parse_batches(&ddl)) {
            warnings.push(MigrationWarning {
                category: "table_type_syntax".to_string(),
                object_name: format!("{}.{}", tt.schema, tt.name),
                message: e.message,
            });
        }
    }
    for seq in &db.sequences {
        if let Err(e) = parse_batches(&emit_create_sequence(seq)) {
            warnings.push(MigrationWarning {
                category: "sequence_syntax".to_string(),
                object_name: format!("{}.{}", seq.schema, seq.name),
                message: e.message,
            });
        }
    }
    for t in &db.tables {
        if let Err(e) = emit_create_table(t).and_then(|ddl| parse_batches(&ddl)) {
            warnings.push(MigrationWarning {
                category: "table_ddl".to_string(),
                object_name: format!("{}.{}", t.schema, t.name),
                message: e.message,
            });
        }
        for idx in &t.indexes {
            if !idx.is_primary_key
                && !idx.is_unique_constraint
                && let Err(e) = parse_batches(&emit_create_index(&t.schema, &t.name, idx))
            {
                warnings.push(MigrationWarning {
                    category: "index_ddl".to_string(),
                    object_name: format!("{}.{}.{}", t.schema, t.name, idx.name),
                    message: e.message,
                });
            }
        }
        for fk in &t.foreign_keys {
            if let Err(e) = parse_batches(&emit_add_fk(&t.schema, &t.name, fk)) {
                warnings.push(MigrationWarning {
                    category: "fk_ddl".to_string(),
                    object_name: format!("{}.{}.{}", t.schema, t.name, fk.name),
                    message: e.message,
                });
            }
        }
    }
    for m in &db.modules {
        if let Err(e) = parse_batches(&m.definition) {
            warnings.push(MigrationWarning {
                category: "module_syntax".to_string(),
                object_name: format!("{}.{}", m.schema, m.name),
                message: e.message,
            });
        }
    }

    let tables = db
        .tables
        .iter()
        .map(|t| TableMigrationSummary {
            schema: t.schema.clone(),
            name: t.name.clone(),
            rows_loaded: 0,
            verification: None,
        })
        .collect();

    DatabaseMigrationResult {
        database: db.name.clone(),
        tables,
        modules_applied: 0,
        warnings,
    }
}

// ALTER adds physical constraints by rebuilding the referencing table.
// Finish every parent's outgoing keys before any child can reference it.
pub(crate) fn foreign_key_order(db: &MigratedDatabase) -> Result<Vec<&TableDef>, SqlError> {
    let key = |schema: &str, name: &str| (schema.to_ascii_lowercase(), name.to_ascii_lowercase());
    let mut ids = std::collections::HashMap::new();
    for (i, t) in db.tables.iter().enumerate() {
        if ids.insert(key(&t.schema, &t.name), i).is_some() {
            return Err(SqlError::internal("Ambiguous target table identity."));
        }
    }
    let mut children = vec![Vec::new(); db.tables.len()];
    let mut pending = vec![0usize; db.tables.len()];
    let mut ready = std::collections::VecDeque::new();
    for (i, t) in db.tables.iter().enumerate() {
        for fk in &t.foreign_keys {
            let parent = ids.get(&key(&fk.ref_schema, &fk.ref_table))
                .ok_or_else(|| SqlError::internal(format!("Missing referenced table for '{}'.", fk.name)))?;
            children[*parent].push(i);
            pending[i] += 1;
        }
        if pending[i] == 0 {
            ready.push_back(i);
        }
    }
    let mut order = Vec::with_capacity(db.tables.len());
    while let Some(i) = ready.pop_front() {
        order.push(&db.tables[i]);
        for &child in &children[i] {
            pending[child] -= 1;
            if pending[child] == 0 {
                ready.push_back(child);
            }
        }
    }
    if order.len() != db.tables.len() {
        return Err(SqlError::internal("Cyclic foreign key migration requires a coordinated table rebuild and is unsupported."));
    }
    Ok(order)
}

/// Publish a schema only. Full imports defer publication until data and modules are complete.
pub fn create_target_database(
    engine: &Engine,
    db: &MigratedDatabase,
    replace: bool,
) -> Result<Session, SqlError> {
    let target = engine.instance();
    let (import, session) = crate::staging::Import::begin(&std::env::temp_dir(), target, db, replace)?;
    import.publish(target, session, &[])?;
    engine.open_session(&db.name, "sa")
}

pub(crate) fn install_schema(
    engine: &Engine,
    db: &MigratedDatabase,
) -> Result<Session, SqlError> {
    foreign_key_order(db)?;
    let type_ddl = db.table_types.iter().map(emit_create_table_type).collect::<Result<Vec<_>, _>>()?;
    let table_ddl = db.tables.iter().map(emit_create_table).collect::<Result<Vec<_>, _>>()?;
    for ddl in type_ddl.iter().chain(&table_ddl) {
        parse_batches(ddl)?;
    }
    let mut master = engine.open_session("master", "sa")?;
    let db_b = bracket_ident(&db.name);
    master.execute_batch(&format!("CREATE DATABASE {db_b};"))?;
    // A database of a later version gets the last level that this version has.
    let compat_level = db.compatibility_level.clamp(100, engine.instance().last_compat_level()) / 10 * 10;
    master.execute_batch(&format!(
        "ALTER DATABASE {db_b} SET COMPATIBILITY_LEVEL = {compat_level};"
    ))?;

    let mut sess = engine.open_session(&db.name, "sa")?;
    // 1. Schemas
    for schema in &db.schemas {
        let low = schema.to_ascii_lowercase();
        if matches!(
            low.as_str(),
            "dbo" | "sys" | "information_schema" | "guest" | "db_owner" | "db_accessadmin"
                | "db_securityadmin" | "db_ddladmin" | "db_backupoperator" | "db_datareader"
                | "db_datawriter" | "db_denydatareader" | "db_denydatawriter"
        ) {
            continue;
        }
        sess.execute_batch(&format!("CREATE SCHEMA {};", bracket_ident(schema)))?;
    }

    // 2. Table types, sequences, synonyms
    for ddl in &type_ddl {
        sess.execute_batch(ddl)?;
    }
    for seq in &db.sequences {
        sess.execute_batch(&emit_create_sequence(seq))?;
    }
    for syn in &db.synonyms {
        sess.execute_batch(&emit_create_synonym(syn))?;
    }

    // 3. Base tables (without non-PK indexes or FKs)
    for ddl in &table_ddl {
        sess.execute_batch(ddl)?;
    }

    Ok(sess)
}

pub fn load_table_rows_batch(
    sess: &mut Session,
    table: &TableDef,
    loadable_cols: &[&ColumnDef],
    rows: &[Vec<SqlValue>],
    max_identity: &mut Option<i64>,
) -> Result<(), SqlError> {
    if rows.is_empty() {
        return Ok(());
    }
    if loadable_cols.is_empty() || rows.iter().any(|r| r.len() != loadable_cols.len()) {
        return Err(SqlError::internal("Migration row width does not match the target projection."));
    }
    let mut next_identity = *max_identity;
    let has_identity = loadable_cols.iter().any(|c| c.is_identity);
    let id_col_idx = loadable_cols.iter().position(|c| c.is_identity);

    if let Some(idx) = id_col_idx {
        let descending = loadable_cols[idx].identity_increment < 0;
        for row in rows {
            let value = identity_integer(&row[idx])?;
            next_identity = Some(next_identity.map_or(value, |prev| {
                if descending { prev.min(value) } else { prev.max(value) }
            }));
        }
    }

    if sess.trancount() != 0 {
        return Err(SqlError::internal("Migration batch requires an idle target session."));
    }
    if loadable_cols.iter().any(|c| {
        c.is_clr_spatial_or_hierarchy().is_some()
            || ["sql_variant", "datetimeoffset"].iter().any(|ty| c.type_name.eq_ignore_ascii_case(ty))
    }) {
        insert_literal_rows(sess, table, loadable_cols, rows, has_identity)?;
    } else {
        insert_bulk_rows(sess, table, loadable_cols, rows)?;
    }
    *max_identity = next_identity;
    Ok(())
}

/// Binds the rows as parameters of one prepared INSERT. The load is a single
/// statement, so a rejected row leaves none of the batch behind.
fn insert_bulk_rows(
    sess: &mut Session,
    table: &TableDef,
    loadable_cols: &[&ColumnDef],
    rows: &[Vec<SqlValue>],
) -> Result<(), SqlError> {
    let tname = qualified_name(&table.schema, &table.name);
    let col_list = loadable_cols
        .iter()
        .map(|c| format!("{} {}", bracket_ident(&c.name), sql_type_ddl(c)))
        .collect::<Vec<_>>()
        .join(", ");
    sess.execute_batch(&format!(
        "INSERT BULK {tname} ({col_list}) WITH (KEEP_IDENTITY, KEEP_NULLS, CHECK_CONSTRAINTS);"
    ))?;
    let mut rows = rows.to_vec();
    for (at, col) in loadable_cols.iter().enumerate() {
        if col.type_name.eq_ignore_ascii_case("time") {
            for row in &mut rows {
                store_clock_time(&mut row[at], usize::from(col.scale));
            }
        }
    }
    let count = rows.len();
    let loaded = sess.execute_bulk_rows(&[], rows)?;
    if loaded != count as u64 {
        return Err(SqlError::internal(format!(
            "Migration loaded {loaded} of {count} rows into {tname}."
        )));
    }
    Ok(())
}

/// The readers return TIME as a timestamp on 1900-01-01. A bulk load stores the
/// value as it is, so write the text that a conversion to TIME stores.
fn store_clock_time(value: &mut SqlValue, scale: usize) {
    if let SqlValue::DateTime2(dt) = value {
        let frac7 = format!("{:07}", dt.and_utc().timestamp_subsec_nanos() / 100);
        let text = format!("{}.{}", dt.format("%H:%M:%S"), &frac7[..scale.min(7)]);
        *value = SqlValue::String(text.trim_end_matches('.').to_owned());
    }
}

/// Types whose stored form a bulk load does not produce go through their T-SQL literals.
fn insert_literal_rows(
    sess: &mut Session,
    table: &TableDef,
    loadable_cols: &[&ColumnDef],
    rows: &[Vec<SqlValue>],
    has_identity: bool,
) -> Result<(), SqlError> {
    let tname = qualified_name(&table.schema, &table.name);
    let col_list: String = loadable_cols
        .iter()
        .map(|c| bracket_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");

    let mut sql = String::new();

    for chunk in rows.chunks(250) {
        sql.push_str(&format!("INSERT INTO {tname} ({col_list}) VALUES\n"));
        for (ri, row) in chunk.iter().enumerate() {
            if ri > 0 {
                sql.push_str(",\n");
            }
            sql.push('(');
            for (ci, col) in loadable_cols.iter().enumerate() {
                if ci > 0 {
                    sql.push_str(", ");
                }
                let val = &row[ci];
                sql.push_str(&format_sql_literal(val, col)?);
            }
            sql.push(')');
        }
        sql.push_str(";\n");
    }

    // Do not put COMMIT in the SQL batch. A statement error may otherwise
    // allow a later statement to commit the successfully inserted prefix.
    sess.begin_tx()?;
    let result = (|| {
        if has_identity {
            sess.execute_batch(&format!("SET IDENTITY_INSERT {tname} ON;"))?;
        }
        let inserted = sess.execute_batch(&sql);
        if has_identity {
            sess.execute_batch(&format!("SET IDENTITY_INSERT {tname} OFF;"))?;
        }
        inserted?;
        sess.commit_tx()
    })();
    if let Err(error) = result {
        if sess.trancount() > 0 {
            sess.rollback_tx(None)?;
        }
        return Err(error);
    }
    Ok(())
}

pub fn finalize_target_database(
    sess: &mut Session,
    db: &MigratedDatabase,
    table_max_ids: &[Option<i64>],
    warnings: &mut Vec<MigrationWarning>,
    strict_modules: bool,
) -> Result<usize, SqlError> {
    let level = first_rs(&sess.execute_batch("SELECT compatibility_level FROM sys.databases WHERE database_id = DB_ID()")?)
        .and_then(|rs| rs.rows.first()?.first()?.to_display_string().parse::<i32>().ok());
    if let Some(level) = level.filter(|level| *level < db.compatibility_level) {
        warnings.push(MigrationWarning {
            category: "compatibility_level".to_string(),
            object_name: db.name.clone(),
            message: format!("The source has compatibility level {}. The highest level of this version is {level}.", db.compatibility_level),
        });
    }

    // 1. Align IDENTITY seeds
    for (ti, t) in db.tables.iter().enumerate() {
        if let Some(id_col) = t.columns.iter().find(|c| c.is_identity) {
            let loaded_max = table_max_ids.get(ti).copied().flatten();
            let orig_last = id_col.identity_last_value;
            // A source can have deleted rows or an intentional reseed.
            // Infer from the data only if the source did not supply a counter.
            let reseed = orig_last.or(loaded_max);
            if let Some(val) = reseed {
                let qn = format!(
                    "{}.{}",
                    escape_sql_str(&t.schema),
                    escape_sql_str(&t.name)
                );
                sess.execute_batch(&format!("DBCC CHECKIDENT ('{qn}', RESEED, {val});"))?;
            }
        }
    }

    // 2. Non-PK indexes
    for t in &db.tables {
        for idx in &t.indexes {
            if idx.is_primary_key || idx.is_unique_constraint {
                continue;
            }
            let ddl = emit_create_index(&t.schema, &t.name, idx);
            if let Err(e) = sess.execute_batch(&ddl) {
                if idx.is_unique || strict_modules {
                    return Err(e);
                }
                warnings.push(MigrationWarning {
                    category: "index_create".to_string(),
                    object_name: format!("{}.{}.{}", t.schema, t.name, idx.name),
                    message: e.message,
                });
            }
        }
    }

    // 3. Foreign keys
    for t in foreign_key_order(db)? {
        for fk in &t.foreign_keys {
            let ddl = emit_add_fk(&t.schema, &t.name, fk);
            sess.execute_batch(&ddl)?;
        }
    }

    // 4. Views, Functions, Procedures, Triggers (multi-pass dependency order)
    let mut pending: Vec<usize> = (0..db.modules.len()).collect();
    let mut modules_applied = 0usize;
    let mut last_errors: Vec<(usize, String)> = Vec::new();
    for _pass in 0..4 {
        if pending.is_empty() {
            break;
        }
        let mut next_pending = Vec::new();
        let mut progress = false;
        last_errors.clear();
        for mi in pending {
            let m = &db.modules[mi];
            let effective_def = normalize_module_header_name(&m.definition, &m.schema, &m.name);
            match sess.execute_batch(&effective_def) {
                Ok(_) => {
                    modules_applied += 1;
                    progress = true;
                }
                Err(e) => {
                    next_pending.push(mi);
                    last_errors.push((mi, e.message));
                }
            }
        }
        pending = next_pending;
        if !progress {
            break;
        }
    }
    for (mi, err_msg) in last_errors {
        let m = &db.modules[mi];
        if strict_modules {
            return Err(SqlError::internal(format!(
                "Failed creating module '{}.{}': {err_msg}",
                m.schema, m.name
            )));
        }
        warnings.push(MigrationWarning {
            category: "module_apply".to_string(),
            object_name: format!("{}.{}", m.schema, m.name),
            message: err_msg,
        });
    }

    // 5. Populate PG 19.0 CBO statistics
    for t in &db.tables {
        let tname = qualified_name(&t.schema, &t.name);
        let _ = sess.execute_batch(&format!("UPDATE STATISTICS {tname} WITH FULLSCAN;"));
    }

    Ok(modules_applied)
}

pub fn query_target_table_count(
    sess: &mut Session,
    schema: &str,
    table: &str,
) -> Result<usize, SqlError> {
    let tname = qualified_name(schema, table);
    let outs = sess.execute_batch(&format!("SELECT COUNT_BIG(*) FROM {tname};"))?;
    checked_count(first_rs(&outs).ok_or_else(|| SqlError::internal("Missing target COUNT_BIG result."))?)
}

pub(crate) fn checked_count(rs: &ResultSet) -> Result<usize, SqlError> {
    let invalid = || SqlError::internal("Expected a single nonnegative COUNT_BIG value.");
    let [row] = rs.rows.as_slice() else { return Err(invalid()); };
    let count = match row.as_slice() {
        [SqlValue::BigInt(v)] => *v,
        [SqlValue::Int(v)] => i64::from(*v),
        _ => return Err(invalid()),
    };
    usize::try_from(count).map_err(|_| invalid())
}

/// Rewrites the DDL header object identifier when SQL Server `sp_rename` renamed the
/// catalog object without updating `sys.sql_modules.definition`.
pub fn normalize_module_header_name(def: &str, schema: &str, name: &str) -> String {
    fn skip_ws_and_comments(s: &str, mut i: usize) -> usize {
        let bytes = s.as_bytes();
        loop {
            while i < bytes.len() {
                if bytes[i].is_ascii_whitespace() {
                    i += 1;
                } else if s[i..].starts_with('\u{FEFF}') || s[i..].starts_with('\u{00A0}') {
                    i += s[i..].chars().next().map_or(1, char::len_utf8);
                } else {
                    break;
                }
            }
            if s[i..].starts_with("--") {
                if let Some(nl) = s[i..].find('\n') {
                    i += nl + 1;
                } else {
                    return s.len();
                }
            } else if s[i..].starts_with("/*") {
                if let Some(end) = s[i + 2..].find("*/") {
                    i += 2 + end + 2;
                } else {
                    return s.len();
                }
            } else {
                break;
            }
        }
        i
    }

    fn read_word(s: &str, i: usize) -> Option<(&str, usize)> {
        let bytes = s.as_bytes();
        if i >= bytes.len() || !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            return None;
        }
        let mut j = i + 1;
        while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
            j += 1;
        }
        Some((&s[i..j], j))
    }

    fn read_ident_part(s: &str, i: usize) -> Option<(String, usize)> {
        let rest = &s[i..];
        if rest.starts_with('[') {
            let mut j = i + 1;
            let mut out = String::new();
            let bytes = s.as_bytes();
            while j < bytes.len() {
                if bytes[j] == b']' {
                    if j + 1 < bytes.len() && bytes[j + 1] == b']' {
                        out.push(']');
                        j += 2;
                        continue;
                    }
                    return Some((out, j + 1));
                }
                let ch = s[j..].chars().next()?;
                out.push(ch);
                j += ch.len_utf8();
            }
            None
        } else if rest.starts_with('"') {
            let mut j = i + 1;
            let mut out = String::new();
            while j < s.len() {
                let ch = s[j..].chars().next()?;
                if ch == '"' {
                    return Some((out, j + 1));
                }
                out.push(ch);
                j += ch.len_utf8();
            }
            None
        } else {
            let mut j = i;
            let mut first = true;
            for ch in rest.chars() {
                let valid = if first {
                    ch.is_alphabetic() || ch == '_' || ch == '#'
                } else {
                    ch.is_alphanumeric() || ch == '_' || ch == '$' || ch == '#'
                };
                if !valid {
                    break;
                }
                first = false;
                j += ch.len_utf8();
            }
            if j == i {
                None
            } else {
                Some((s[i..j].to_string(), j))
            }
        }
    }

    let mut idx = skip_ws_and_comments(def, 0);
    let Some((kw1, next1)) = read_word(def, idx) else {
        return def.to_string();
    };
    if !kw1.eq_ignore_ascii_case("CREATE") && !kw1.eq_ignore_ascii_case("ALTER") {
        return def.to_string();
    }
    idx = skip_ws_and_comments(def, next1);
    if let Some((kw_or, next_or)) = read_word(def, idx)
        && kw_or.eq_ignore_ascii_case("OR")
    {
        let idx2 = skip_ws_and_comments(def, next_or);
        if let Some((kw_alt, next_alt)) = read_word(def, idx2)
            && kw_alt.eq_ignore_ascii_case("ALTER")
        {
            idx = skip_ws_and_comments(def, next_alt);
        }
    }
    let Some((kind_kw, next_kind)) = read_word(def, idx) else {
        return def.to_string();
    };
    if !matches!(
        kind_kw.to_ascii_uppercase().as_str(),
        "PROCEDURE" | "PROC" | "VIEW" | "FUNCTION" | "TRIGGER"
    ) {
        return def.to_string();
    }

    let name_start = skip_ws_and_comments(def, next_kind);
    let Some((first_part, mut name_end)) = read_ident_part(def, name_start) else {
        return def.to_string();
    };
    let mut last_part = first_part;
    loop {
        let after_ws = skip_ws_and_comments(def, name_end);
        if def.as_bytes().get(after_ws) == Some(&b'.') {
            let part_start = skip_ws_and_comments(def, after_ws + 1);
            if let Some((seg, seg_end)) = read_ident_part(def, part_start) {
                last_part = seg;
                name_end = seg_end;
                continue;
            }
        }
        break;
    }

    if last_part.eq_ignore_ascii_case(name) {
        return def.to_string();
    }

    let mut out = String::with_capacity(def.len() + schema.len() + name.len() + 6);
    out.push_str(&def[..name_start]);
    out.push_str(&qualified_name(schema, name));
    out.push_str(&def[name_end..]);
    out
}

#[cfg(test)]
mod tests {
    use super::normalize_module_header_name;

    #[test]
    fn rewrites_sp_renamed_procedure_header() {
        let src = "CREATE PROCEDURE [dbo].[spOldName] @x INT AS BEGIN SELECT @x; END";
        let got = normalize_module_header_name(src, "dbo", "spNewName_Bak");
        assert_eq!(
            got,
            "CREATE PROCEDURE [dbo].[spNewName_Bak] @x INT AS BEGIN SELECT @x; END"
        );
    }

    #[test]
    fn leaves_matching_procedure_header_untouched() {
        let src = "CREATE PROCEDURE [dbo].[spSame] @x INT AS BEGIN SELECT @x; END";
        assert_eq!(normalize_module_header_name(src, "dbo", "spSame"), src);
    }
}

#[test]
fn missing_computed_expression_cannot_replace_an_existing_target() {
    let inst = pockettsql_catalog::Instance::in_memory().unwrap();
    let engine = Engine::new(inst.clone());
    let mut master = engine.open_session("master", "sa").unwrap();
    master.execute_batch("CREATE DATABASE ExistingTarget").unwrap();
    {
        let mut target = engine.open_session("ExistingTarget", "sa").unwrap();
        target.execute_batch("CREATE TABLE KeepMe(id INT); INSERT KeepMe VALUES (42)").unwrap();
    }
    let mut model = crate::bacpac::parse_bacpac_model("ExistingTarget", r#"
        <DataSchemaModel><Model>
          <Element Type="SqlTable" Name="[dbo].[Incoming]">
            <Relationship Name="Columns">
              <Entry><Element Type="SqlSimpleColumn" Name="[dbo].[Incoming].[x]"/></Entry>
              <Entry><Element Type="SqlComputedColumn" Name="[dbo].[Incoming].[formula]"/></Entry>
            </Relationship>
          </Element>
        </Model></DataSchemaModel>"#).unwrap();
    for definition in [None, Some("  "), Some("x +")] {
        model.tables[0].columns[1].computed_definition = definition.map(str::to_owned);
        assert!(validate_dry_run(&model).warnings.iter().any(|w| w.category == "table_ddl"));
        assert!(create_target_database(&engine, &model, true).is_err());
        let mut target = engine.open_session("ExistingTarget", "sa").unwrap();
        let out = target.execute_batch("SELECT id FROM KeepMe").unwrap();
        assert_eq!(first_rs(&out).unwrap().rows, [vec![SqlValue::Int(42)]]);
    }
    model.tables[0].columns[1].computed_definition = Some("missing + 1".into());
    assert!(create_target_database(&engine, &model, true).is_err());
    {
        let mut target = engine.open_session("ExistingTarget", "sa").unwrap();
        let out = target.execute_batch("SELECT id FROM KeepMe").unwrap();
        assert_eq!(first_rs(&out).unwrap().rows, [vec![SqlValue::Int(42)]]);
    }
    model.tables[0].columns[1].computed_definition = Some("x + 1".into());
    let (import, session) = crate::staging::Import::begin(&std::env::temp_dir(), &inst, &model, true).unwrap();
    let mismatch = TableMigrationSummary {
        schema: "dbo".into(), name: "Incoming".into(), rows_loaded: 1,
        verification: Some(crate::VerifyTableResult {
            source_rows: 1, target_rows: 1, rows_matched: false,
            sample_mismatch: Some("different value".into()),
        }),
    };
    assert!(import.publish(&inst, session, &[mismatch]).is_err());
    {
        let mut reader = engine.open_session("ExistingTarget", "sa").unwrap();
        assert!(create_target_database(&engine, &model, true).is_err());
        let out = reader.execute_batch("SELECT id FROM KeepMe").unwrap();
        assert_eq!(first_rs(&out).unwrap().rows, [vec![SqlValue::Int(42)]]);
    }
    model.compatibility_level = 140;
    let mut target = create_target_database(&engine, &model, true).unwrap();
    assert_eq!(inst.get_database_compat_level("ExistingTarget").unwrap(), 140);
    let out = target.execute_batch("INSERT Incoming(x) VALUES (2); SELECT formula FROM Incoming").unwrap();
    assert_eq!(first_rs(&out).unwrap().rows, [vec![SqlValue::Int(3)]]);
}
