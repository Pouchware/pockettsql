use super::*;

impl TableMeta {
    pub fn custom_identity(&self) -> Option<&ColumnCatalogMeta> {
        let id = self.columns.iter().find(|c| c.is_identity)?;
        let native = self.object_id >= 0
            && !self.counts_identity
            && id.is_primary_key
            && id.identity_seed == 1
            && id.identity_increment == 1
            && id.sql_type.is_integer()
            && self.columns.iter().filter(|c| c.is_primary_key).count() == 1;
        (!native).then_some(id)
    }
}

/// Negative object IDs belong to connection-private temporary storage.
pub fn identity_state_table(oid: i64) -> &'static str {
    if oid < 0 {
        "temp.__pql_temp_identity_state"
    } else {
        "main.__sys_identity_state"
    }
}

pub fn install_identity_state(conn: &Connection, table: &TableMeta) -> Result<(), SqlError> {
    let Some(id) = table.custom_identity() else {
        return Ok(());
    };
    if table.physical_name.contains('.') {
        return Err(SqlError::internal(
            "Custom identity on attached storage is unsupported.",
        ));
    }
    let oid = table.object_id;
    let (schema, state) = identity_state_table(oid)
        .split_once('.')
        .expect("qualified counter table");
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let col = quote(&id.name);
    let phys = quote(&table.physical_name);
    let (agg, op) = if id.identity_increment < 0 {
        ("MIN", "<")
    } else {
        ("MAX", ">")
    };
    let err = |e: rusqlite::Error| SqlError::internal(e.to_string());
    // On upgrade only surviving rows and a positive SQLite sequence can be recovered.
    let current = conn
        .query_row(
            &format!("SELECT {agg}({col}) FROM {schema}.{phys}"),
            [],
            |r| r.get::<_, rusqlite::types::Value>(0),
        )
        .map_err(err)?;
    let mut last = match current {
        rusqlite::types::Value::Null => None,
        rusqlite::types::Value::Integer(n) => Some(n),
        rusqlite::types::Value::Text(s) if id.sql_type.is_decimal() => Some(
            s.parse::<i64>()
                .map_err(|_| SqlError::internal("Decimal identity exceeds BIGINT storage."))?,
        ),
        _ => return Err(SqlError::internal("Invalid stored identity.")),
    };
    if oid >= 0 && id.identity_increment > 0 {
        let seq: Option<i64> = conn
            .query_row(
                "SELECT MAX(seq) FROM main.sqlite_sequence WHERE name=?1",
                [&table.physical_name],
                |r| r.get(0),
            )
            .map_err(err)?;
        last = last.max(seq);
    }
    if oid < 0 {
        conn.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS __pql_temp_identity_state(
            object_id INTEGER PRIMARY KEY, physical_name TEXT NOT NULL,
            last_value INTEGER CHECK(last_value IS NULL OR typeof(last_value)='integer'),
            increment INTEGER NOT NULL);
            DELETE FROM temp.__pql_temp_identity_state WHERE NOT EXISTS(
                SELECT 1 FROM temp.sqlite_master WHERE type='table' AND name=physical_name);",
        )
        .map_err(err)?;
        conn.execute(
            "INSERT INTO temp.__pql_temp_identity_state VALUES(?1,?2,?3,?4)",
            params![oid, table.physical_name, last, id.identity_increment],
        )
        .map_err(err)?;
    } else {
        conn.execute(
            "INSERT INTO main.__sys_identity_state(object_id,last_value) VALUES(?1,?2)",
            params![oid, last],
        )
        .map_err(err)?;
    }
    // Record every physical insert, including explicit identities and bulk loads.
    // Rebuilds copy rows before reinstalling triggers, preserving deleted gaps.
    conn.execute_batch(&format!(
        "CREATE TRIGGER {schema}.\"__pql_identity_{oid}\" AFTER INSERT ON {phys}
         BEGIN
            UPDATE {state} SET last_value=NEW.{col}
             WHERE object_id={oid} AND (last_value IS NULL OR NEW.{col} {op} last_value);
         END;"
    ))
    .map_err(err)
}

pub(super) fn upgrade(conn: &Connection) -> Result<(), SqlError> {
    let err = |e: rusqlite::Error| SqlError::internal(e.to_string());
    let mut stmt = conn.prepare(
        "SELECT s.name,t.name FROM __sys_tables t JOIN __sys_schemas s ON t.schema_id=s.schema_id
         JOIN __sys_columns c ON c.object_id=t.object_id AND c.is_identity=1
         WHERE t.is_user_table=1 AND instr(t.physical_name,'.')=0 AND NOT EXISTS
          (SELECT 1 FROM __sys_identity_state i WHERE i.object_id=t.object_id)
          AND (c.is_primary_key=0 OR c.identity_increment<>1 OR c.identity_seed<>1
            OR c.system_type_id IN (106,108) OR
            (SELECT COUNT(*) FROM __sys_columns k WHERE k.object_id=t.object_id AND k.is_primary_key=1)>1)"
    ).map_err(err)?;
    let names = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(err)?;
    for (schema, name) in names {
        let table =
            find_table(conn, &schema, &name)?.ok_or_else(|| SqlError::invalid_object(&name))?;
        install_identity_state(conn, &table)?;
    }
    Ok(())
}

/// The name in `sqlite_sequence` of the counter that RESEED gave to a table
/// before the table used a value. While both are equal, no value is used.
pub fn identity_start(object_id: i64) -> String {
    format!("#start{object_id}")
}
