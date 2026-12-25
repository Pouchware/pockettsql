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

/// The tables that record the old rows of a table see a parked row twice: with
/// its real values, and then with the values in between.
#[derive(Default)]
pub(crate) struct Parking {
    /// The new row keys of the parked rows.
    pub moved: HashMap<i64, i64>,
    columns: Vec<String>,
    row_key: Option<String>,
    /// The last change of change tracking before the rows were parked.
    changes: i64,
    tracked: Vec<String>,
    /// The history table, and its last row before the rows were parked.
    history: Option<(String, i64)>,
    /// The tables of change data capture with their last rows before and after.
    captures: Vec<(String, i64, i64)>,
}

fn last_row(conn: &Connection, table: &str) -> Result<i64, SqlError> {
    conn.query_row(&format!("SELECT COALESCE(MAX(rowid), 0) FROM {}", sqlite_ident(table)), [], |r| r.get(0))
        .map_err(|e| SqlError::internal(e.to_string()))
}

impl Parking {
    fn before(conn: &Connection, table: &TableMeta) -> Result<Self, SqlError> {
        let mut parking = Self { changes: pockettsql_catalog::change_tracking::last_change(conn)?, ..Self::default() };
        if table.object_id <= 0 || table.physical_name.contains('.') {
            return Ok(parking);
        }
        if let Some(link) = pockettsql_catalog::find_temporal_meta(conn, table.object_id)?.filter(|link| link.enabled) {
            let last = last_row(conn, &link.history_physical_name)?;
            parking.history = Some((link.history_physical_name, last));
        }
        let captures: Vec<String> = conn.prepare("SELECT ct_table_phys FROM main.__sys_cdc_tables WHERE source_object_id = ?1")
            .and_then(|mut stmt| stmt.query_map([table.object_id], |r| r.get(0))?.collect())
            .map_err(|e| SqlError::internal(e.to_string()))?;
        for name in captures {
            let last = last_row(conn, &name)?;
            parking.captures.push((name, last, last));
        }
        Ok(parking)
    }

    fn after(&mut self, conn: &Connection, table: &TableMeta) -> Result<(), SqlError> {
        self.tracked = pockettsql_catalog::change_tracking::take_new_keys(conn, table.object_id, self.changes)?;
        for (name, _, last) in &mut self.captures {
            *last = last_row(conn, name)?;
        }
        Ok(())
    }

    /// The parked rows have their final values. Forget the values in between.
    pub(crate) fn finish(&self, conn: &Connection, table: &TableMeta) -> Result<(), SqlError> {
        if self.columns.is_empty() && self.row_key.is_none() {
            return Ok(());
        }
        let fail = |e: rusqlite::Error| SqlError::internal(e.to_string());
        pockettsql_catalog::change_tracking::forget_keys(conn, table.object_id, self.changes, &self.tracked)?;
        let mut parked: Vec<String> = self.columns.iter().map(|name| {
            let name = sqlite_ident(name);
            format!("(typeof(r.{name}) = 'blob' AND substr(r.{name}, 1, 13) = CAST('__pql_parked_' AS BLOB))")
        }).collect();
        if let Some(name) = &self.row_key {
            let places = self.moved.values().map(i64::to_string).collect::<Vec<_>>().join(", ");
            parked.push(format!("r.{} IN ({places})", sqlite_ident(name)));
        }
        let parked = parked.join(" OR ");
        if let Some((name, last)) = &self.history {
            conn.execute(&format!("DELETE FROM {} AS r WHERE rowid > ?1 AND ({parked})", sqlite_ident(name)), [last]).map_err(fail)?;
        }
        for (name, first, last) in &self.captures {
            let target = sqlite_ident(name);
            let list = conn.prepare("SELECT name FROM pragma_table_info(?1) WHERE name NOT GLOB '__$*'")
                .and_then(|mut stmt| stmt.query_map([name], |r| Ok(sqlite_ident(&r.get::<_, String>(0)?)))?.collect::<Result<Vec<_>, _>>())
                .map_err(fail)?.join(", ");
            let same = self.columns.iter().chain(&self.row_key)
                .map(|name| format!("p.{0} IS r.{0}", sqlite_ident(name))).collect::<Vec<_>>().join(" AND ");
            // The row before the parked values has the real ones.
            conn.execute(&format!(
                "UPDATE {target} AS r SET ({list}) = (SELECT {list} FROM {target} o WHERE o.rowid =
                    (SELECT p.rowid - 1 FROM {target} p WHERE p.rowid > ?1 AND p.rowid <= ?2 AND p.\"__$operation\" = 4 AND {same}))
                 WHERE rowid > ?2 AND \"__$operation\" = 3 AND ({parked})"), [first, last]).map_err(fail)?;
            conn.execute(&format!("DELETE FROM {target} WHERE rowid > ?1 AND rowid <= ?2"), [first, last]).map_err(fail)?;
        }
        Ok(())
    }
}

fn storage_name(table: &TableMeta) -> (&str, &str) {
    table.physical_name.split_once('.').unwrap_or((if table.object_id < 0 { "temp" } else { "main" }, &table.physical_name))
}

pub(crate) fn is_repeated_key(error: &SqlError) -> bool {
    matches!(error.number, 2601 | 2627)
}

impl Session {
    /// `temp.<capture>(rid, c0, ...)` has the new values of `columns`. None
    /// means that another order cannot help.
    pub(crate) fn unique_write_order(
        &self, table: &TableMeta, columns: &[String], capture: &str,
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
            // A trigger of a referencing table would see the value in between.
            let recorded: bool = self.conn.query_row(&format!(
                "SELECT EXISTS(SELECT 1 FROM {}.sqlite_schema WHERE type = 'trigger' AND tbl_name = ?1 COLLATE NOCASE AND name NOT GLOB '__pql_ct_*'
                    AND name NOT GLOB '__temporal_a*' AND name NOT GLOB '__cdc_tr_a*'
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

    /// Free the keys of the parked rows.
    pub(crate) fn park_rows(&self, table: &TableMeta, order: &WriteOrder) -> Result<Parking, SqlError> {
        if order.parked.is_empty() {
            return Ok(Parking::default());
        }
        let fail = |e| self.map_sqlite_err(e);
        let mut parking = Parking::before(&self.conn, table)?;
        let moved = &mut parking.moved;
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
            Ok(())
        })();
        self.conn.pragma_update(None, "ignore_check_constraints", false).map_err(fail)?;
        result?;
        parking.columns.clone_from(&order.columns);
        parking.row_key.clone_from(&order.row_key);
        parking.after(&self.conn, table)?;
        Ok(parking)
    }

    /// Write the rows of an UPDATE in an order that keeps the keys unique.
    pub(super) fn update_in_order(
        &self, table: &TableMeta, columns: &[String], capture: &str,
    ) -> Result<Option<Images>, SqlError> {
        let names: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
        let plain: Vec<String> = columns.iter()
            .map(|column| names.iter().find(|name| sqlite_ident(name) == *column).unwrap_or(column).clone()).collect();
        let Some(order) = self.unique_write_order(table, &plain, capture)? else { return Ok(None) };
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
            let parking = self.park_rows(table, &order)?;
            let sets = columns.iter().enumerate()
                .map(|(i, column)| format!("{column} = (SELECT c{i} FROM temp.{capture} WHERE rid = ?1)")).collect::<Vec<_>>().join(", ");
            let sql = format!("UPDATE {target} SET {sets} WHERE {key} = ?2 RETURNING {key}");
            let mut stmt = self.conn.prepare(&sql).map_err(fail)?;
            let mut places = HashMap::with_capacity(order.rows.len());
            for row in &order.rows {
                self.check_attention()?;
                let at = parking.moved.get(row).unwrap_or(row);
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
            parking.finish(&self.conn, table)?;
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
