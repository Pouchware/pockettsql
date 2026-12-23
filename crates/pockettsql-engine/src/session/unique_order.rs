//! The server checks unique keys when all rows of a statement are written.
//! SQLite checks every row, so `UPDATE t SET id = id + 1` can fail there.
//! After such an error the rows are written again in an order in which each
//! key is free. A row that waits for itself gets a unique value in between.
use std::collections::HashMap;

use super::*;
use super::row_writes::Images;
use super::security_ddl::DuplicateKey;
use pockettsql_binder::BoundWrite;
use rusqlite::types::Value;

/// How to write the rows of an UPDATE.
pub(crate) struct WriteOrder {
    /// The old keys of the rows.
    pub rows: Vec<i64>,
    /// Rows that have to free their keys before the first write.
    pub parked: Vec<i64>,
    /// The changed columns of the unique keys, without a row key.
    columns: Vec<String>,
    /// A changed column that holds the row key.
    row_key: Option<String>,
}

fn storage_name(table: &TableMeta) -> (&str, &str) {
    table.physical_name.split_once('.').unwrap_or((if table.object_id < 0 { "temp" } else { "main" }, &table.physical_name))
}

pub(crate) fn is_repeated_key(error: &SqlError) -> bool {
    matches!(error.number, 2601 | 2627)
}

impl Session {
    /// `temp.<capture>(rid, c0, ...)` has the new values of `columns`. None
    /// means that another order cannot help. Without `park` a row cannot have a
    /// value in between.
    pub(crate) fn unique_write_order(
        &self, table: &TableMeta, columns: &[String], capture: &str, park: bool,
    ) -> Result<Option<WriteOrder>, SqlError> {
        let fail = |e| self.map_sqlite_err(e);
        let (schema, name) = storage_name(table);
        let key = table.storage_rowid()?;
        let target = sqlite_table_ref(&table.physical_name);
        let mut keys: Vec<Vec<String>> = self.conn.prepare(
            "SELECT (SELECT json_group_array(name) FROM (SELECT k.name FROM pragma_index_info(i.name, ?2) k ORDER BY k.seqno))
             FROM pragma_index_list(?1, ?2) i WHERE i.[unique]")
            .and_then(|mut stmt| stmt.query_map([name, schema], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>())
            .map_err(fail)?.into_iter()
            // An expression has no name. Such an index only finds repeated NULLs.
            .filter_map(|names| serde_json::from_str::<Vec<String>>(&names).ok()).collect();
        // The table itself is the index of a column that holds the row key.
        let row_key: Option<String> = self.conn.query_row(
            "SELECT MAX(name) FROM pragma_table_xinfo(?1, ?2) WHERE pk > 0
             HAVING COUNT(*) = 1 AND NOT EXISTS(SELECT 1 FROM pragma_index_list(?1, ?2) WHERE origin = 'pk')",
            [name, schema], |r| r.get(0)).optional().map_err(fail)?.flatten();
        keys.extend(row_key.iter().map(|name| vec![name.clone()]));

        let changed = |name: &String| columns.iter().position(|c| c.same_name(name));
        let mut waits: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut parkable: Vec<String> = Vec::new();
        for names in keys.iter().filter(|names| names.iter().any(|name| changed(name).is_some())) {
            let equal: Vec<String> = names.iter().map(|name| {
                let column = sqlite_ident(name);
                match changed(name) {
                    Some(i) => format!("t.{column} IS a.c{i}"),
                    None => format!("t.{column} IS o.{column}"),
                }
            }).collect();
            let mut stmt = self.conn.prepare(&format!(
                "SELECT a.rid, t.{key} FROM temp.{capture} a CROSS JOIN {target} o ON o.{key} = a.rid
                 CROSS JOIN {target} t ON {} AND t.{key} <> a.rid
                 WHERE EXISTS(SELECT 1 FROM temp.{capture} b WHERE b.rid = t.{key})", equal.join(" AND "))).map_err(fail)?;
            let mut rows = stmt.query([]).map_err(fail)?;
            while let Some(row) = rows.next().map_err(fail)? {
                waits.entry(row.get(0).map_err(fail)?).or_default().push(row.get(1).map_err(fail)?);
            }
            parkable.extend(names.iter().filter(|name| changed(name).is_some() && Some(*name) != row_key.as_ref()).cloned());
        }
        if waits.is_empty() {
            return Ok(None);
        }
        parkable.sort_unstable();
        parkable.dedup();
        let all: Vec<i64> = self.conn.prepare(&format!("SELECT rid FROM temp.{capture} ORDER BY rid"))
            .and_then(|mut stmt| stmt.query_map([], |r| r.get(0))?.collect()).map_err(fail)?;
        let (rows, parked) = free_first(&all, &waits);
        let order = WriteOrder { rows, parked, columns: parkable, row_key: row_key.filter(|name| changed(name).is_some()) };
        if !order.parked.is_empty() {
            if !park {
                return Ok(None);
            }
            // A trigger of the storage would record the value in between.
            let recorded: bool = self.conn.query_row(&format!(
                "SELECT EXISTS(SELECT 1 FROM {}.sqlite_schema WHERE type = 'trigger' AND tbl_name = ?1 COLLATE NOCASE
                    AND sql LIKE '% UPDATE %' AND sql LIKE '%OLD.%')", sqlite_ident(schema)), [name], |r| r.get(0)).map_err(fail)?;
            if recorded {
                return Ok(None);
            }
        }
        Ok(Some(order))
    }

    /// The key that repeats after the statement. The server checks one key after
    /// the other, each in its own order. `new` gives a column of the written
    /// rows in `rows`, and `gone` the row keys that they replace.
    pub(crate) fn repeated_after(
        &self, table: &TableMeta, new: impl Fn(usize) -> Option<String>, rows: &str, gone: &str,
    ) -> Option<SqlError> {
        if table.object_id <= 0 || table.physical_name.contains('.') {
            return None;
        }
        let row_key = table.storage_rowid().ok()?;
        let target = sqlite_table_ref(&table.physical_name);
        let keys = self.conn.prepare(
            "SELECT name, is_primary_key, is_unique_constraint, columns_json FROM main.__sys_indexes
             WHERE object_id=?1 AND is_unique=1 AND is_disabled=0 AND has_filter=0 ORDER BY index_id")
            .and_then(|mut stmt| stmt.query_map([table.object_id], |r| Ok(DuplicateKey {
                oid: table.object_id, schema: table.schema_name.clone(), table: table.table_name.clone(), name: r.get(0)?,
                primary: r.get(1)?, constraint: r.get(2)?,
                columns: r.get::<_, String>(3)?.split(',').map(str::to_owned).collect(),
            }))?.collect::<rusqlite::Result<Vec<_>>>()).ok()?;
        keys.into_iter().find_map(|key| {
            let places = key.columns.iter().map(|name| table.columns.iter().position(|c| c.name.same_name(name)))
                .collect::<Option<Vec<_>>>()?;
            let held: Vec<String> = places.iter().enumerate()
                .map(|(i, at)| format!("o.{} AS k{i}", sqlite_ident(&table.columns[*at].name))).collect();
            let written = places.iter().map(|at| new(*at)).collect::<Option<Vec<_>>>()?.join(", ");
            let names = (0..places.len()).map(|i| format!("k{i}")).collect::<Vec<_>>().join(", ");
            let values: Vec<Value> = self.conn.query_row(&format!(
                "SELECT {names} FROM (SELECT {} FROM {target} o WHERE o.{row_key} NOT IN ({gone}) UNION ALL SELECT {written} FROM {rows})
                 GROUP BY {names} HAVING COUNT(*) > 1 ORDER BY {names} LIMIT 1", held.join(", ")), [],
                |r| (0..places.len()).map(|i| r.get(i)).collect()).ok()?;
            let types = places.iter().map(|at| table.columns[*at].sql_type.clone());
            Some(key.error_with(Some(values.into_iter().zip(types).collect())))
        })
    }

    /// The key that repeats after an UPDATE from the values in `capture`.
    pub(super) fn repeated_after_update(&self, table: &TableMeta, columns: &[String], capture: &str) -> Option<SqlError> {
        let new = |at: usize| {
            let name = sqlite_ident(&table.columns[at].name);
            Some(columns.iter().rposition(|c| *c == name).map_or_else(|| format!("o.{name}"), |i| format!("a.c{i}")))
        };
        self.repeated_after(table, new, &format!("temp.{capture} a CROSS JOIN {} o ON o.{} = a.rid",
            sqlite_table_ref(&table.physical_name), table.storage_rowid().ok()?), &format!("SELECT rid FROM temp.{capture}"))
    }

    /// Free the keys of the parked rows. The result has their new row keys.
    pub(crate) fn park_rows(&self, table: &TableMeta, order: &WriteOrder) -> Result<HashMap<i64, i64>, SqlError> {
        let mut moved = HashMap::new();
        if order.parked.is_empty() {
            return Ok(moved);
        }
        let fail = |e| self.map_sqlite_err(e);
        let key = table.storage_rowid()?;
        let target = sqlite_table_ref(&table.physical_name);
        let mut sets: Vec<String> = order.columns.iter()
            .map(|name| format!("{} = CAST('__pql_parked_' || ?1 AS BLOB)", sqlite_ident(name))).collect();
        sets.extend(order.row_key.iter().map(|name| format!("{} = ?2", sqlite_ident(name))));
        let lowest: i64 = self.conn.query_row(&format!("SELECT MIN(0, COALESCE(MIN({key}), 0)) FROM {target}"), [], |r| r.get(0)).map_err(fail)?;
        self.conn.pragma_update(None, "ignore_check_constraints", true).map_err(fail)?;
        let result = (|| {
            let mut stmt = self.conn.prepare(&format!(
                "UPDATE {target} SET {} WHERE {key} = ?1 AND ?2 IS NOT NULL", sets.join(", "))).map_err(fail)?;
            for (i, row) in order.parked.iter().enumerate() {
                let free = lowest.checked_sub(i as i64 + 1).ok_or_else(|| SqlError::internal("No free row key."))?;
                stmt.execute([*row, free]).map_err(fail)?;
                if order.row_key.is_some() {
                    moved.insert(*row, free);
                }
            }
            Ok(moved)
        })();
        self.conn.pragma_update(None, "ignore_check_constraints", false).map_err(fail)?;
        result
    }

    /// Write the rows of an UPDATE in an order that keeps the keys unique.
    pub(super) fn update_in_order(
        &self, table: &TableMeta, columns: &[String], capture: &str, park: bool,
    ) -> Result<Option<Images>, SqlError> {
        let names: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
        let plain: Vec<String> = columns.iter()
            .map(|column| names.iter().find(|name| sqlite_ident(name) == *column).unwrap_or(column).clone()).collect();
        let Some(order) = self.unique_write_order(table, &plain, capture, park)? else { return Ok(None) };
        let fail = |e| self.map_sqlite_err(e);
        let key = table.storage_rowid()?;
        let target = sqlite_table_ref(&table.physical_name);
        let list = names.iter().map(|name| sqlite_ident(name)).collect::<Vec<_>>().join(", ");
        let mut read = self.conn.prepare(&format!("SELECT {list} FROM {target} WHERE {key} = ?1")).map_err(fail)?;
        let mut image = |row: i64| {
            let mut rows = read.query([row]).map_err(fail)?;
            let row = rows.next().map_err(fail)?.ok_or_else(|| SqlError::internal("Missing row of an UPDATE."))?;
            table.columns.iter().enumerate()
                .map(|(i, c)| sqlite_value_to_sql_value(row.get_ref(i).map_err(fail)?, &c.sql_type)).collect::<Result<Vec<_>, _>>()
        };
        let mut keys = order.rows.clone();
        keys.sort_unstable();
        let deleted = keys.iter().map(|row| image(*row)).collect::<Result<Vec<_>, _>>()?;
        self.defer_foreign_keys(true)?;
        let written = (|| {
            let moved = self.park_rows(table, &order)?;
            let sets = columns.iter().enumerate()
                .map(|(i, column)| format!("{column} = (SELECT c{i} FROM temp.{capture} WHERE rid = ?1)")).collect::<Vec<_>>().join(", ");
            let sql = format!("UPDATE {target} SET {sets} WHERE {key} = ?2 RETURNING {key}");
            let mut stmt = self.conn.prepare(&sql).map_err(fail)?;
            let mut places = HashMap::with_capacity(order.rows.len());
            for row in &order.rows {
                self.check_attention()?;
                let at = moved.get(row).unwrap_or(row);
                let mut rows = stmt.query([row, at]).map_err(fail)?;
                let mut place: Option<Value> = None;
                while let Some(found) = rows.next().map_err(|e| self.map_sqlite_err_for_write(e, &BoundWrite {
                    sql: sql.clone(), params: vec![SqlValue::BigInt(*row), SqlValue::BigInt(*at)], ..Default::default()
                }))? {
                    place = Some(found.get(0).map_err(fail)?);
                }
                let Some(Value::Integer(place)) = place else { return Err(SqlError::internal("Missing row of an UPDATE.")) };
                places.insert(*row, place);
            }
            self.check_deferred_foreign_keys(true)?;
            Ok(places)
        })();
        self.defer_foreign_keys(false)?;
        let places = written?;
        let inserted = keys.iter().map(|row| image(places[row])).collect::<Result<Vec<_>, _>>()?;
        Ok(Some(Images { keys, inserted, deleted }))
    }
}

/// Put every row behind the rows that it waits for. A cycle parks one row.
fn free_first(all: &[i64], waits: &HashMap<i64, Vec<i64>>) -> (Vec<i64>, Vec<i64>) {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark { Open, Done }
    let mut marks: HashMap<i64, Mark> = HashMap::with_capacity(all.len());
    let (mut order, mut parked) = (Vec::with_capacity(all.len()), Vec::new());
    for start in all {
        let mut stack = vec![(*start, 0)];
        while let Some((row, next)) = stack.pop() {
            if next == 0 {
                if marks.contains_key(&row) {
                    continue;
                }
                marks.insert(row, Mark::Open);
            }
            match waits.get(&row).and_then(|rows| rows.get(next)) {
                Some(other) => {
                    stack.push((row, next + 1));
                    match marks.get(other) {
                        None => stack.push((*other, 0)),
                        // The other row waits for this one.
                        Some(Mark::Open) if !parked.contains(other) => parked.push(*other),
                        Some(_) => {}
                    }
                }
                None => {
                    marks.insert(row, Mark::Done);
                    order.push(row);
                }
            }
        }
    }
    (order, parked)
}

#[cfg(test)]
mod tests {
    use super::free_first;
    use std::collections::HashMap;

    #[test]
    fn rows_wait_for_the_rows_that_hold_their_keys() {
        let shift: HashMap<_, _> = (1..4).map(|n| (n, vec![n + 1])).collect();
        assert_eq!(free_first(&[1, 2, 3, 4], &shift), (vec![4, 3, 2, 1], vec![]));
        let turn = HashMap::from([(1, vec![2]), (2, vec![3]), (3, vec![1])]);
        assert_eq!(free_first(&[1, 2, 3], &turn), (vec![3, 2, 1], vec![1]));
        // Two keys: row 1 waits for two rows, and row 2 for row 3.
        let both = HashMap::from([(1, vec![2, 3]), (2, vec![3])]);
        assert_eq!(free_first(&[1, 2, 3], &both), (vec![3, 2, 1], vec![]));
    }
}
