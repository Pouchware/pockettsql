//! A module and a dynamic batch have their own table variables, and the local
//! temporary tables that they create end with them.
use super::helpers::render_tsql_literal;
use super::*;

pub(super) struct TableScope {
    variables: Vec<(String, TableMeta)>,
    temporary: HashSet<String>,
}

fn is_local_temp(name: &str) -> bool {
    name.starts_with('#') && !name.starts_with("##")
}

impl Session {
    /// Hide the table variables of the caller. `leave_table_scope` must follow
    /// on every path.
    pub(super) fn enter_table_scope(&mut self) -> TableScope {
        let names: Vec<String> = self.cold().temp_tables.keys().filter(|k| k.starts_with('@')).cloned().collect();
        TableScope {
            variables: names.into_iter().filter_map(|name| self.cold_mut().temp_tables.remove_entry(&name)).collect(),
            temporary: self.cold().temp_tables.keys().filter(|k| is_local_temp(k)).cloned().collect(),
        }
    }

    pub(super) fn leave_table_scope(&mut self, scope: TableScope) {
        self.cleanup_table_vars();
        let created: Vec<String> = self.cold().temp_tables.keys()
            .filter(|k| is_local_temp(k) && !scope.temporary.contains(*k)).cloned().collect();
        for name in created {
            let _ = self.drop_temp_table(&name, true);
        }
        self.cold_mut().temp_tables.extend(scope.variables);
    }

    /// Create a table-valued parameter and fill it with the rows of the caller.
    pub(super) fn bind_table_parameter(
        &mut self, name: &str, table_type: &ObjectName, argument: Option<&RpcParam>,
    ) -> Result<(), SqlError> {
        let meta = self.create_var_from_table_type(name, table_type)?;
        let Some(rows) = argument.and_then(|a| a.tvp_rows.as_ref()) else { return Ok(()) };
        let columns = &self.table_type_declaration(table_type)?.columns;
        let (names, mut rows) = pick_columns(columns, rows, |c| c.computed_expr.is_none());
        // A client sends no value for an identity column.
        let kept = columns.iter().filter(|c| c.computed_expr.is_none());
        for (at, (seed, increment)) in kept.enumerate().filter_map(|(at, c)| Some((at, c.identity?))) {
            for (row, position) in rows.iter_mut().zip(0i64..) {
                if row[at].is_null() {
                    row[at] = SqlValue::BigInt(seed + increment * position);
                }
            }
        }
        self.insert_rows_into_physical(&meta.physical_name, &names, &rows)
    }

    /// The statements that recreate a table-valued parameter in a replayed batch.
    pub(super) fn table_parameter_sql(
        &self, name: &str, table_type: &ObjectName, argument: Option<&RpcParam>,
    ) -> Result<String, SqlError> {
        let name = name.trim_start_matches('@');
        let mut sql = format!("DECLARE @{name} {};", table_type.display());
        let Some(rows) = argument.and_then(|a| a.tvp_rows.as_ref()) else { return Ok(sql) };
        let columns = &self.table_type_declaration(table_type)?.columns;
        let (names, values) = pick_columns(columns, rows, |c| {
            c.computed_expr.is_none() && c.identity.is_none() && c.sql_type != SqlType::RowVersion
        });
        if names.is_empty() {
            for _ in rows {
                sql.push_str(&format!(" INSERT @{name} DEFAULT VALUES;"));
            }
            return Ok(sql);
        }
        let names = names.iter().map(|n| format!("[{}]", n.replace(']', "]]"))).collect::<Vec<_>>().join(", ");
        // One table value constructor accepts at most 1000 rows.
        for part in values.chunks(1000) {
            let part = part.iter()
                .map(|row| format!("({})", row.iter().map(render_tsql_literal).collect::<Vec<_>>().join(", ")))
                .collect::<Vec<_>>().join(", ");
            sql.push_str(&format!(" INSERT @{name} ({names}) VALUES {part};"));
        }
        Ok(sql)
    }
}

/// Table-valued parameters match the columns of their type by position.
fn pick_columns(
    columns: &[ColumnDef], rows: &[Vec<SqlValue>], keep: impl Fn(&ColumnDef) -> bool,
) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let kept: Vec<usize> = columns.iter().enumerate().filter(|(_, c)| keep(c)).map(|(i, _)| i).collect();
    let names = kept.iter().map(|&i| columns[i].name.clone()).collect();
    let rows = rows.iter()
        .map(|row| kept.iter().map(|&i| row.get(i).cloned().unwrap_or(SqlValue::Null)).collect())
        .collect();
    (names, rows)
}
