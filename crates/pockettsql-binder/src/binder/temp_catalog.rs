//! The temporary tables of the session live outside the catalog of tempdb.
//! `tempdb.sys.tables`, `objects` and `columns` list them beside its own rows.
use super::*;

/// A source that gives the rows of `view` and those of the temporary tables,
/// or `None` for a view that does not list tables.
pub(super) fn with_temp_tables(view: &str, name: &str, columns: &[ColumnCatalogMeta], vars: &dyn SessionVarsView, tables: &[TableMeta]) -> Option<String> {
    let rows: Vec<serde_json::Value> = match name.to_ascii_lowercase().as_str() {
        "tables" | "objects" => tables.iter().map(table_row).collect(),
        "columns" => tables.iter().flat_map(|t| t.columns.iter().map(|c| column_row(t.object_id, c))).collect(),
        "indexes" => vars.temp_index_rows(),
        _ => return None,
    };
    let values = columns.iter().map(|c| {
        let ident = sqlite_ident(&c.name);
        if matches!(c.name.as_str(), "create_date" | "modify_date") {
            return format!("CURRENT_TIMESTAMP AS {ident}");
        }
        // Everything that a temporary table does not have is NULL or 0.
        let value = format!("value ->> '$.{}'", c.name);
        if c.nullable && c.sql_type != SqlType::Bit { format!("{value} AS {ident}") } else { format!("COALESCE({value}, 0) AS {ident}") }
    }).collect::<Vec<_>>().join(", ");
    let list = columns.iter().map(|c| sqlite_ident(&c.name)).collect::<Vec<_>>().join(", ");
    let rows = serde_json::Value::Array(rows).to_string().replace('\'', "''");
    Some(format!("(SELECT {list} FROM {view} UNION ALL SELECT {values} FROM json_each('{rows}'))"))
}

fn table_row(table: &TableMeta) -> serde_json::Value {
    // The server fills the name up to 128 characters with a number at its end.
    let name = pockettsql_catalog::schema::temp_internal_name(&table.table_name, table.object_id);
    serde_json::json!({
        "name": name, "object_id": table.object_id, "schema_id": 1, "type": "U ", "type_desc": "USER_TABLE",
        "max_column_id_used": table.columns.len(), "uses_ansi_nulls": 1,
        "lock_escalation_desc": "TABLE", "durability_desc": "SCHEMA_AND_DATA", "temporal_type_desc": "NON_TEMPORAL_TABLE",
    })
}

fn column_row(table: i64, column: &ColumnCatalogMeta) -> serde_json::Value {
    let (precision, scale) = column.sql_type.catalog_precision_scale();
    let type_id = column.sql_type.system_type_id();
    serde_json::json!({
        "object_id": table, "name": column.name, "column_id": column.column_id,
        "system_type_id": type_id, "user_type_id": type_id, "max_length": column.sql_type.max_length_bytes(),
        "precision": precision, "scale": scale, "is_nullable": i32::from(column.nullable), "is_ansi_padded": i32::from(matches!(type_id, 98 | 165 | 167 | 173 | 175 | 231 | 239)),
        "is_identity": i32::from(column.is_identity), "is_computed": i32::from(column.is_computed),
        "collation_name": column.sql_type.is_string().then(|| column.collation_name.clone()
            .unwrap_or_else(|| pockettsql_types::collation::database_collation().name.to_owned())),
        "generated_always_type": 0, "generated_always_type_desc": "NOT_APPLICABLE",
    })
}
