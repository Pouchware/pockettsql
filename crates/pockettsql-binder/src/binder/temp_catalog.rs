//! The temporary tables of the session live outside the catalog of tempdb.
//! `tempdb.sys.tables`, `objects` and `columns` list them beside its own rows.
use super::*;

/// A source that gives the rows of `view` and those of the temporary tables,
/// or `None` for a view that does not list tables.
pub(super) fn with_temp_tables(view: &str, name: &str, columns: &[ColumnCatalogMeta], vars: &dyn SessionVarsView, tables: &[TableMeta]) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if lower == "stats" {
        return Some(with_temp_stats(view, columns, vars, tables));
    }
    let rows: Vec<serde_json::Value> = match lower.as_str() {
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

fn with_temp_stats(view: &str, columns: &[ColumnCatalogMeta], vars: &dyn SessionVarsView, tables: &[TableMeta]) -> String {
    let list = columns.iter().map(|c| sqlite_ident(&c.name)).collect::<Vec<_>>().join(", ");
    // Index-backed statistics for local #temp tables (exclude HEAP index_id = 0).
    let index_stats: Vec<serde_json::Value> = vars
        .temp_index_rows()
        .into_iter()
        .filter(|row| row.get("index_id").and_then(serde_json::Value::as_i64).unwrap_or(0) > 0)
        .map(|row| {
            serde_json::json!({
                "object_id": row.get("object_id").cloned().unwrap_or(serde_json::Value::from(0)),
                "name": row.get("name").cloned().unwrap_or(serde_json::Value::Null),
                "stats_id": row.get("index_id").cloned().unwrap_or(serde_json::Value::from(0)),
                "auto_created": 0,
                "user_created": 0,
                "no_recompute": 0,
                "has_filter": row.get("has_filter").cloned().unwrap_or(serde_json::Value::from(0)),
                "filter_definition": serde_json::Value::Null,
                "is_temporary": 0,
                "is_incremental": 0,
                "has_persisted_sample": 0,
                "stats_generation_method": 0,
                "stats_generation_method_desc": "NO_METHOD",
                "auto_drop": serde_json::Value::Null,
            })
        })
        .collect();
    let idx_values = columns
        .iter()
        .map(|c| {
            let ident = sqlite_ident(&c.name);
            let value = format!("value ->> '$.{}'", c.name);
            if c.nullable && c.sql_type != SqlType::Bit {
                format!("{value} AS {ident}")
            } else {
                format!("COALESCE({value}, 0) AS {ident}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let idx_rows = serde_json::Value::Array(index_stats).to_string().replace('\'', "''");

    // User-created statistics stored transactionally in temp.__pql_temp_stats.
    let table_map: Vec<serde_json::Value> = tables
        .iter()
        .map(|t| serde_json::json!({ "physical": t.physical_name, "object_id": t.object_id }))
        .collect();
    let table_map_json = serde_json::Value::Array(table_map).to_string().replace('\'', "''");
    let user_values = columns
        .iter()
        .map(|c| {
            let ident = sqlite_ident(&c.name);
            let expr = match c.name.as_str() {
                "object_id" => "CAST(t.value ->> '$.object_id' AS INTEGER)",
                "name" => "s.name",
                "stats_id" => "(1000 + s.rowid)",
                "user_created" => "1",
                "stats_generation_method_desc" => "'NO_METHOD'",
                "filter_definition" => "CAST(NULL AS TEXT)",
                "auto_drop" => "CAST(NULL AS INTEGER)",
                _ => "0",
            };
            format!("{expr} AS {ident}")
        })
        .collect::<Vec<_>>()
        .join(", ");

    format!(
        "(SELECT {list} FROM {view} \
         UNION ALL SELECT {idx_values} FROM json_each('{idx_rows}') \
         UNION ALL SELECT {user_values} FROM temp.__pql_temp_stats s \
         JOIN json_each('{table_map_json}') t ON t.value ->> '$.physical' = s.physical)"
    )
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
