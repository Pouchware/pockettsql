//! Change data capture. Triggers of the storage write each changed row to the
//! log of its table. When the transaction ends, `flush` moves the log to the
//! change tables, and all rows of the transaction get one LSN.
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use pockettsql_types::{SqlError, sqlite_ident};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use crate::schema::{TableMeta, find_table};

fn storage_error(e: rusqlite::Error) -> SqlError {
    SqlError::internal(e.to_string())
}

/// How the server changes the rows of a statement. This decides whether an
/// UPDATE of a row is one change, or a DELETE and an INSERT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    /// Row by row. Only a new clustered key replaces the row.
    InPlace = 0,
    /// First the DELETEs and then the INSERTs, both in the order of the clustered key.
    Sorted = 1,
    /// Every row is replaced, but it stays in its place.
    Replaced = 2,
    /// A MERGE that writes row by row.
    Merged = 3,
}

/// What the triggers have to know about the statement that runs.
#[derive(Debug, Default)]
pub struct CaptureStatement {
    number: AtomicI64,
    table: AtomicI64,
    mode: AtomicI64,
    /// Whether a row went to a log since the last `flush`.
    logged: AtomicBool,
}

impl CaptureStatement {
    pub fn begin(&self) {
        self.number.fetch_add(1, Ordering::Relaxed);
        self.table.store(0, Ordering::Relaxed);
    }

    pub fn writes(&self, table: i64, mode: WriteMode) {
        self.table.store(table, Ordering::Relaxed);
        self.mode.store(mode as i64, Ordering::Relaxed);
    }

    pub fn take_logged(&self) -> bool {
        self.logged.swap(false, Ordering::Relaxed)
    }
}

/// The LSN with this number.
pub fn encode_lsn(number: i64) -> Vec<u8> {
    let mut bytes = vec![0; 2];
    bytes.extend(number.max(0).to_be_bytes());
    bytes
}

/// An LSN as `binary(10)`.
fn ten_bytes(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.resize(10, 0);
    bytes
}

fn neighbour(lsn: Vec<u8>, up: bool) -> Vec<u8> {
    let mut bytes = ten_bytes(lsn);
    for byte in bytes.iter_mut().rev() {
        let (next, carry) = if up { byte.overflowing_add(1) } else { byte.overflowing_sub(1) };
        *byte = next;
        if !carry {
            break;
        }
    }
    bytes
}

fn bit_is_set(position: i64, mask: &[u8]) -> bool {
    let Ok(position) = usize::try_from(position - 1) else { return false };
    mask.iter().rev().nth(position / 8).is_some_and(|byte| byte >> (position % 8) & 1 == 1)
}

/// The mask with the bits of a text like '0110'. The first digit is the first column.
fn mask_of(digits: &str) -> Option<Vec<u8>> {
    let mut mask = vec![0u8; digits.len().div_ceil(8)];
    let last = mask.len();
    for (at, _) in digits.bytes().enumerate().filter(|(_, digit)| *digit == b'1') {
        mask[last - 1 - at / 8] |= 1 << (at % 8);
    }
    mask.iter().any(|byte| *byte != 0).then_some(mask)
}

pub(crate) fn register_functions(conn: &Connection, runtime: crate::functions::RuntimeSlot) -> rusqlite::Result<()> {
    use crate::functions::{reg_det, reg_fn};
    let rt_num = runtime.clone();
    reg_fn(conn, "tsql_cdc_statement", 0, move |_| {
        rt_num.with_read(|rt| {
            rt.capture.logged.store(true, Ordering::Relaxed);
            Ok(rt.capture.number.load(Ordering::Relaxed))
        })
    })?;
    reg_fn(conn, "tsql_cdc_mode", 1, move |ctx| {
        let tid = ctx.get::<i64>(0)?;
        Ok(runtime.with_read(|rt| {
            let written = rt.capture.table.load(Ordering::Relaxed) == tid;
            if written { rt.capture.mode.load(Ordering::Relaxed) } else { 0 }
        }))
    })?;
    reg_det(conn, "tsql_cdc_mask", 1, |ctx| Ok(mask_of(&ctx.get::<String>(0)?)))?;
    reg_det(conn, "tsql_cdc_lsn_step", 2, |ctx| {
        let up = ctx.get::<i64>(1)? > 0;
        Ok(ctx.get::<Option<Vec<u8>>>(0)?.map(|lsn| neighbour(lsn, up)))
    })?;
    reg_det(conn, "tsql_cdc_bit", 2, |ctx| {
        let Some(position) = ctx.get::<Option<i64>>(0)? else {
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_6569:'fn_cdc_is_bit_set' failed because parameter 1 is not allowed to be null.".into()));
        };
        Ok(ctx.get::<Option<Vec<u8>>>(1)?.is_some_and(|mask| bit_is_set(position, &mask)))
    })?;
    // The range and the option of a query function: from, to, min, max, option, net.
    reg_fn(conn, "tsql_cdc_check", 6, |ctx| {
        let lsn = |at: usize| ctx.get::<Option<Vec<u8>>>(at).map(|lsn| lsn.map(ten_bytes));
        let net = ctx.get::<i64>(5)? != 0;
        let option = ctx.get::<Option<String>>(4)?.unwrap_or_default();
        let known: &[&str] = if net { &["all", "all with mask", "all with merge"] } else { &["all", "all update old"] };
        let inside = match (lsn(0)?, lsn(1)?, lsn(2)?, lsn(3)?) {
            (Some(from), Some(to), Some(min), Some(max)) => min <= from && from <= to && to <= max,
            _ => false,
        };
        if inside && known.contains(&option.as_str()) {
            return Ok(1);
        }
        Err(rusqlite::Error::UserFunctionError(format!(
            "TSQL_ERR_313_16_3:An insufficient number of arguments were supplied for the procedure or function cdc.fn_cdc_get_{}_changes_ ... .",
            if net { "net" } else { "all" }).into()))
    })
}

/// A column of a change table.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CapturedColumn {
    pub name: String,
    /// The id in the source table. A column that is gone, or that is computed, has none.
    pub source: Option<i32>,
    /// The old value of a large type is only known when it changes.
    pub large: bool,
}

/// A capture instance.
#[derive(Debug, Clone)]
pub struct Capture {
    /// The id of the change table.
    pub object_id: i64,
    pub source_id: i64,
    pub instance: String,
    /// The index that identifies the rows.
    pub index: Option<String>,
    pub columns: Vec<CapturedColumn>,
}

fn table_by_id(conn: &Connection, object_id: i64) -> Result<Option<TableMeta>, SqlError> {
    let names: Option<(String, String)> = conn.query_row(
        "SELECT s.name, t.name FROM main.__sys_tables t JOIN main.__sys_schemas s ON s.schema_id = t.schema_id WHERE t.object_id = ?1",
        [object_id], |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(storage_error)?;
    names.map_or(Ok(None), |(schema, name)| find_table(conn, &schema, &name))
}

/// The capture instances of a table, or of all tables.
pub fn captures(conn: &Connection, source: Option<i64>) -> Result<Vec<Capture>, SqlError> {
    conn.prepare_cached(
        "SELECT object_id, source_object_id, capture_instance, index_name, columns FROM main.__sys_captures
         WHERE ?1 IS NULL OR source_object_id = ?1 ORDER BY source_object_id, object_id")
        .and_then(|mut stmt| stmt.query_map([source], |r| Ok(Capture {
            object_id: r.get(0)?, source_id: r.get(1)?, instance: r.get(2)?, index: r.get(3)?,
            columns: serde_json::from_str(&r.get::<_, String>(4)?).map_err(|_| rusqlite::Error::InvalidQuery)?,
        }))?.collect()).map_err(storage_error)
}

pub fn is_captured(conn: &Connection, object_id: i64) -> Result<bool, SqlError> {
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM main.__sys_captures WHERE source_object_id = ?1)")
        .and_then(|mut stmt| stmt.query_row([object_id], |r| r.get(0))).map_err(storage_error)
}

pub fn is_change_table(conn: &Connection, object_id: i64) -> Result<bool, SqlError> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM main.__sys_captures WHERE object_id = ?1)", [object_id], |r| r.get(0)).map_err(storage_error)
}

pub fn is_enabled(conn: &Connection) -> Result<bool, SqlError> {
    conn.query_row("SELECT COALESCE((SELECT enabled FROM main.__sys_cdc_state WHERE id = 1), 0)", [], |r| r.get(0)).map_err(storage_error)
}

/// Reserves LSNs and returns the number of the first one.
pub fn next_lsn(conn: &Connection, count: i64) -> Result<i64, SqlError> {
    conn.query_row("UPDATE main.__sys_cdc_state SET lsn_seq = lsn_seq + ?1 WHERE id = 1 RETURNING lsn_seq - ?1 + 1", [count], |r| r.get(0))
        .map_err(storage_error)
}

fn log_name(source: i64) -> String {
    format!("__cdc_log_{source}")
}

fn drop_triggers(conn: &Connection, source: i64) -> Result<(), SqlError> {
    conn.execute_batch(&["ai", "au", "ad"].map(|kind| format!("DROP TRIGGER IF EXISTS main.\"__cdc_tr_{kind}_{source}\";")).concat())
        .map_err(storage_error)
}

/// The storage cannot drop a column that a trigger names.
pub fn suspend(conn: &Connection, source: i64) -> Result<(), SqlError> {
    drop_triggers(conn, source)
}

/// Creates the log of a table and its triggers. Rows that already wait in the
/// log stay there.
pub fn install(conn: &Connection, table: &TableMeta) -> Result<(), SqlError> {
    let oid = table.object_id;
    drop_triggers(conn, oid)?;
    let log = log_name(oid);
    let log = sqlite_ident(&log);
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS main.{log}(n INTEGER PRIMARY KEY, stmt INTEGER, mode INTEGER, op TEXT, was INTEGER, rid INTEGER);"))
        .map_err(storage_error)?;
    let present: Vec<String> = conn.prepare("SELECT name FROM pragma_table_info(?1, 'main')")
        .and_then(|mut stmt| stmt.query_map([log_name(oid)], |r| r.get(0))?.collect()).map_err(storage_error)?;
    let list = |prefix: char| table.columns.iter().map(|c| format!("{prefix}{}", c.column_id)).collect::<Vec<_>>();
    let (old, new) = (list('o'), list('n'));
    for column in old.iter().chain(&new).filter(|column| !present.contains(column)) {
        conn.execute_batch(&format!("ALTER TABLE main.{log} ADD COLUMN {column}")).map_err(storage_error)?;
    }
    let key = table.storage_rowid()?;
    let row = |row: &str| table.columns.iter().map(|c| format!(", {row}.{}", sqlite_ident(&c.name))).collect::<String>();
    let write = |op: &str, was: &str, rid: &str, columns: &[&[String]], values: &str| format!(
        "BEGIN INSERT INTO {log}(stmt, mode, op, was, rid{}) VALUES (tsql_cdc_statement(), tsql_cdc_mode({oid}), {op}, {was}, {rid}{values}); END;",
        columns.concat().iter().map(|c| format!(", {c}")).collect::<String>());
    let (was, rid) = (format!("OLD.{key}"), format!("NEW.{key}"));
    // The UPDATE that stores a stamp belongs to the write before or after it.
    let update = table.columns.iter().find(|c| c.sql_type == pockettsql_types::SqlType::RowVersion).map_or_else(|| "'U'".to_owned(), |c| {
        let name = sqlite_ident(&c.name);
        format!("CASE WHEN OLD.{name} IS NEW.{name} THEN 'U' ELSE 'R' END")
    });
    let target = sqlite_ident(&table.physical_name);
    conn.execute_batch(&format!(
        "CREATE TRIGGER main.\"__cdc_tr_ai_{oid}\" AFTER INSERT ON {target} {}
         CREATE TRIGGER main.\"__cdc_tr_au_{oid}\" AFTER UPDATE ON {target} {}
         CREATE TRIGGER main.\"__cdc_tr_ad_{oid}\" AFTER DELETE ON {target} {}",
        write("'I'", "NULL", &rid, &[&new], &row("NEW")),
        write(&update, &was, &rid, &[&old, &new], &(row("OLD") + &row("NEW"))),
        write("'D'", &was, "NULL", &[&old], &row("OLD")))).map_err(storage_error)
}

/// A new definition of the table. A column that is gone never comes back.
pub fn refresh(conn: &Connection, table: &TableMeta) -> Result<(), SqlError> {
    for mut capture in captures(conn, Some(table.object_id))? {
        for column in &mut capture.columns {
            let same = |id: i32| table.columns.iter().any(|c| c.column_id == id && c.name == column.name);
            column.source = column.source.filter(|id| same(*id));
        }
        store_columns(conn, &capture)?;
    }
    install(conn, table)
}

fn store_columns(conn: &Connection, capture: &Capture) -> Result<(), SqlError> {
    let columns = serde_json::to_string(&capture.columns).map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute("UPDATE main.__sys_captures SET columns = ?2 WHERE object_id = ?1", params![capture.object_id, columns])
        .map(drop).map_err(storage_error)
}

pub fn add_capture(conn: &Connection, capture: &Capture) -> Result<(), SqlError> {
    conn.execute("INSERT INTO main.__sys_captures(object_id, source_object_id, capture_instance, index_name, columns) VALUES (?1, ?2, ?3, ?4, '')",
        params![capture.object_id, capture.source_id, capture.instance, capture.index]).map_err(storage_error)?;
    store_columns(conn, capture)
}

pub fn forget_capture(conn: &Connection, capture: &Capture) -> Result<(), SqlError> {
    conn.execute("DELETE FROM main.__sys_captures WHERE object_id = ?1", [capture.object_id]).map_err(storage_error)?;
    if !is_captured(conn, capture.source_id)? {
        drop_triggers(conn, capture.source_id)?;
        conn.execute_batch(&format!("DROP TABLE IF EXISTS main.{}", sqlite_ident(&log_name(capture.source_id)))).map_err(storage_error)?;
    }
    Ok(())
}

/// An UPDATE that swaps keys writes a row twice, first with a value in between.
/// The last row of the log before that, and the last one with such a value.
pub fn last_logged(conn: &Connection, source: i64) -> Result<i64, SqlError> {
    conn.query_row(&format!("SELECT COALESCE(MAX(n), 0) FROM main.{}", sqlite_ident(&log_name(source))), [], |r| r.get(0)).map_err(storage_error)
}

/// Joins both writes of these rows to one.
pub fn join_writes(conn: &Connection, table: &TableMeta, first: i64, last: i64) -> Result<(), SqlError> {
    let log = log_name(table.object_id);
    let log = sqlite_ident(&log);
    let columns = table.columns.iter().map(|c| format!("o{}", c.column_id)).collect::<Vec<_>>().join(", ");
    let parked = format!("FROM main.{log} p WHERE p.n > ?1 AND p.n <= ?2 AND p.op = 'U' AND p.rid = l.was");
    conn.execute(&format!(
        "UPDATE main.{log} AS l SET (was, {columns}) = (SELECT p.was, {} {parked}) WHERE l.n > ?2 AND l.op = 'U' AND EXISTS(SELECT 1 {parked})",
        columns.split(", ").map(|c| format!("p.{c}")).collect::<Vec<_>>().join(", ")), [first, last]).map_err(storage_error)?;
    conn.execute(&format!("DELETE FROM main.{log} WHERE n > ?1 AND n <= ?2"), [first, last]).map(drop).map_err(storage_error)
}

/// The clustered index of a table.
struct Key {
    /// The ids of the columns and how they compare.
    columns: Vec<(i32, String)>,
    unique: bool,
}

fn clustered_key(conn: &Connection, table: &TableMeta) -> Result<Option<Key>, SqlError> {
    let found: Option<(String, bool)> = conn.query_row(
        "SELECT columns_json, is_unique FROM main.__sys_indexes WHERE object_id = ?1 AND COALESCE(is_clustered, is_primary_key) = 1",
        [table.object_id], |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(storage_error)?;
    Ok(found.map(|(names, unique)| Key {
        columns: names.split(',').filter_map(|name| table.columns.iter().find(|c| c.name.eq_ignore_ascii_case(name.trim()))).map(|c| {
            let collation = c.sql_type.storage_key_collation().or(c.collation_name.as_deref());
            (c.column_id, collation.map_or_else(String::new, |name| format!(" COLLATE {}", sqlite_ident(name))))
        }).collect(),
        unique,
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Delete,
    Insert,
    Update,
}

/// A change that goes to the change tables.
struct Event {
    /// The row of the log.
    row: i64,
    change: Change,
    /// Changes with the same number have the same `__$seqval`.
    sequence: i64,
}

struct Log<'a> {
    conn: &'a Connection,
    name: String,
    key: Option<Key>,
}

impl Log<'_> {
    /// The rows of one statement.
    fn statement(&self, (first, last): (i64, i64), mode: i64, sequence: &mut i64, events: &mut Vec<Event>) -> Result<(), SqlError> {
        if mode == WriteMode::Sorted as i64 && let Some(key) = &self.key {
            return self.sorted(key, (first, last), sequence, events);
        }
        let keys = self.key.as_ref().map_or(&[][..], |key| &key.columns);
        let order: String = keys.iter().map(|(id, collation)| format!(
            "CASE op WHEN 'I' THEN CASE WHEN mode <> 0 THEN n{id} END ELSE o{id} END{collation}, ")).collect();
        let moved = keys.iter().map(|(id, collation)| format!("NOT (o{id}{collation} IS n{id})")).collect::<Vec<_>>().join(" OR ");
        let rows: Vec<(i64, String, bool)> = self.read(&format!(
            "SELECT n, op, {} FROM {} WHERE n BETWEEN ?1 AND ?2 ORDER BY {order}n", if moved.is_empty() { "0" } else { &moved }, self.name),
            (first, last), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let mut inserted = Vec::new();
        for (row, op, moved) in rows {
            *sequence += 1;
            let mut add = |change| events.push(Event { row, change, sequence: *sequence });
            match op.as_str() {
                "I" => add(Change::Insert),
                "D" => add(Change::Delete),
                _ if mode == WriteMode::Replaced as i64 || mode == WriteMode::Sorted as i64 => {
                    add(Change::Delete);
                    inserted.push(Event { row, change: Change::Insert, sequence: *sequence });
                }
                _ if moved => {
                    add(Change::Delete);
                    add(Change::Insert);
                }
                _ => add(Change::Update),
            }
        }
        events.append(&mut inserted);
        Ok(())
    }

    fn sorted(&self, key: &Key, range: (i64, i64), sequence: &mut i64, events: &mut Vec<Event>) -> Result<(), SqlError> {
        let side = |prefix: char| key.columns.iter().enumerate().map(|(i, (id, _))| format!(", {prefix}{id} AS k{i}")).collect::<String>();
        let order = key.columns.iter().enumerate().map(|(i, (_, collation))| format!("k{i}{collation}")).collect::<Vec<_>>().join(", ");
        // A key that is deleted and inserted again is one row.
        let number = if key.unique { "DENSE_RANK() OVER" } else { "ROW_NUMBER() OVER" };
        let order_of_rows = if key.unique { order.clone() } else { format!("{order}, inserted, n") };
        let rows: Vec<(i64, bool, i64)> = self.read(&format!(
            "SELECT n, inserted, {number}(ORDER BY {order_of_rows}) FROM (
                SELECT n, 0 AS inserted{} FROM {name} WHERE n BETWEEN ?1 AND ?2 AND op <> 'I'
                UNION ALL SELECT n, 1{} FROM {name} WHERE n BETWEEN ?1 AND ?2 AND op <> 'D')
             ORDER BY inserted, 3, n", side('o'), side('n'), name = self.name), range, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let last = rows.iter().map(|row| row.2).max().unwrap_or(0);
        events.extend(rows.into_iter().map(|(row, inserted, place)| Event {
            row, change: if inserted { Change::Insert } else { Change::Delete }, sequence: *sequence + place,
        }));
        *sequence += last;
        Ok(())
    }

    fn read<T>(&self, sql: &str, range: (i64, i64), row: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>) -> Result<Vec<T>, SqlError> {
        self.conn.prepare_cached(sql).and_then(|mut stmt| stmt.query_map([range.0, range.1], row)?.collect()).map_err(storage_error)
    }

    fn events(&self, table: &TableMeta, sequence: &mut i64) -> Result<Vec<Event>, SqlError> {
        let name = &self.name;
        if let Some(stamp) = table.columns.iter().find(|c| c.sql_type == pockettsql_types::SqlType::RowVersion).map(|c| c.column_id) {
            self.conn.execute(&format!(
                "UPDATE {name} AS l SET n{stamp} = COALESCE((SELECT s.n{stamp} FROM {name} s
                    WHERE s.op = 'R' AND s.rid = l.rid AND s.n IN (l.n - 1, l.n + 1)), n{stamp}) WHERE op IN ('I', 'U')"), []).map_err(storage_error)?;
            self.conn.execute(&format!("DELETE FROM {name} WHERE op = 'R'"), []).map_err(storage_error)?;
        }
        let rows: Vec<(i64, i64, i64)> = self.read(&format!("SELECT n, stmt, mode FROM {name} WHERE n BETWEEN ?1 AND ?2 ORDER BY n"),
            (i64::MIN, i64::MAX), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let mut events = Vec::with_capacity(rows.len());
        for part in rows.chunk_by(|a, b| (a.1, a.2) == (b.1, b.2)) {
            self.statement((part[0].0, part[part.len() - 1].0), part[0].2, sequence, &mut events)?;
        }
        Ok(events)
    }
}

/// The statements that write a change to a change table.
struct Writer<'a> {
    delete: rusqlite::CachedStatement<'a>,
    insert: rusqlite::CachedStatement<'a>,
    before: rusqlite::CachedStatement<'a>,
    after: rusqlite::CachedStatement<'a>,
}

impl<'a> Writer<'a> {
    fn new(conn: &'a Connection, log: &str, capture: &Capture) -> Result<Option<Self>, SqlError> {
        let physical: Option<String> = conn.query_row("SELECT physical_name FROM main.__sys_tables WHERE object_id = ?1",
            [capture.object_id], |r| r.get(0)).optional().map_err(storage_error)?;
        let Some(physical) = physical else { return Ok(None) };
        let names: String = capture.columns.iter().map(|c| format!(", {}", sqlite_ident(&c.name))).collect();
        let head = format!("INSERT INTO main.{}(\"__$start_lsn\", \"__$seqval\", \"__$operation\", \"__$update_mask\"{names}, \"__$command_id\")",
            sqlite_ident(&physical));
        let values = |prefix: char, before: bool| capture.columns.iter().map(|c| match c.source {
            None => ", NULL".to_owned(),
            Some(id) if before && c.large => format!(", CASE WHEN o{id} IS NOT n{id} THEN o{id} END"),
            Some(id) => format!(", {prefix}{id}"),
        }).collect::<String>();
        let all = mask_of(&"1".repeat(capture.columns.len())).unwrap_or_default();
        let all: String = all.iter().map(|byte| format!("{byte:02X}")).collect();
        let whole = |operation: u8, prefix: char| format!(
            "{head} SELECT ?1, ?2, {operation}, X'{all}'{}, ?3 FROM {log} WHERE n = ?4", values(prefix, false));
        // A long chain of || is too deep for one expression.
        let digits = capture.columns.chunks(100).map(|part| format!("({})", part.iter().map(|c| match c.source {
            Some(id) => format!("(o{id} IS NOT n{id})"),
            None => "'0'".to_owned(),
        }).collect::<Vec<_>>().join(" || "))).collect::<Vec<_>>().join(" || ");
        let changed = |operation: u8, prefix: char| format!(
            "{head} SELECT ?1, ?2, {operation}, mask{}, ?3 FROM (SELECT *, tsql_cdc_mask({digits} || '') AS mask FROM {log} WHERE n = ?4) WHERE mask IS NOT NULL",
            values(prefix, operation == 3));
        let prepare = |sql: String| conn.prepare_cached(&sql).map_err(storage_error);
        Ok(Some(Self {
            delete: prepare(whole(1, 'o'))?, insert: prepare(whole(2, 'n'))?,
            before: prepare(changed(3, 'o'))?, after: prepare(changed(4, 'n'))?,
        }))
    }

    /// Whether the change belongs to this change table.
    fn write(&mut self, event: &Event, start: &[u8], first: i64, command: i64) -> Result<bool, SqlError> {
        let values = params_from_iter([Value::Blob(start.to_vec()), Value::Blob(encode_lsn(first + event.sequence - 1)),
            Value::Integer(command), Value::Integer(event.row)]);
        let statements: &mut [_] = match event.change {
            Change::Delete => &mut [&mut self.delete],
            Change::Insert => &mut [&mut self.insert],
            Change::Update => &mut [&mut self.before, &mut self.after],
        };
        let mut written = 0;
        for stmt in statements {
            written += stmt.execute(values.clone()).map_err(storage_error)?;
        }
        Ok(written > 0)
    }
}

/// Moves the logs to the change tables. All changes get the same LSN.
pub fn flush(conn: &Connection) -> Result<(), SqlError> {
    let all = captures(conn, None)?;
    let mut sequence = 0;
    let mut logged = Vec::new();
    for tables in all.chunk_by(|a, b| a.source_id == b.source_id) {
        let source = tables[0].source_id;
        let name = format!("main.{}", sqlite_ident(&log_name(source)));
        let waiting: bool = conn.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {name})"), [], |r| r.get(0)).map_err(storage_error)?;
        let Some(table) = waiting.then(|| table_by_id(conn, source)).transpose()?.flatten() else { continue };
        let log = Log { conn, name, key: clustered_key(conn, &table)? };
        let events = log.events(&table, &mut sequence)?;
        logged.push((log, tables, events));
    }
    if logged.is_empty() {
        return Ok(());
    }
    let first = next_lsn(conn, sequence + 1)?;
    let start = encode_lsn(first + sequence);
    let mut command = 0;
    for (log, tables, events) in &logged {
        let mut writers = Vec::new();
        for capture in *tables {
            writers.extend(Writer::new(conn, &log.name, capture)?);
        }
        for event in events {
            for writer in &mut writers {
                command += i64::from(writer.write(event, &start, first, command + 1)?);
            }
        }
        conn.execute(&format!("DELETE FROM {}", log.name), []).map_err(storage_error)?;
    }
    if command > 0 { map_time(conn, &start, first) } else { Ok(()) }
}

/// Stores the time of an LSN.
pub fn map_time(conn: &Connection, start: &[u8], transaction: i64) -> Result<(), SqlError> {
    let Some(times) = find_table(conn, "cdc", "lsn_time_mapping")? else { return Ok(()) };
    conn.execute(&format!(
        "INSERT OR IGNORE INTO main.{}(start_lsn, tran_begin_time, tran_end_time, tran_id, tran_begin_lsn)
         VALUES (?1, tsql_getdate(), tsql_getdate(), ?2, ?3)", sqlite_ident(&times.physical_name)),
        params![start, &transaction.to_be_bytes()[2..], encode_lsn(transaction)]).map(drop).map_err(storage_error)
}

/// Deletes the changes before an LSN. This is the new start of the capture instance.
fn delete_before(conn: &Connection, capture: &Capture, start: &[u8]) -> Result<usize, SqlError> {
    let (Some(changes), Some(tables)) = (table_by_id(conn, capture.object_id)?, find_table(conn, "cdc", "change_tables")?)
        else { return Ok(0) };
    conn.execute(&format!("UPDATE main.{} SET start_lsn = ?1 WHERE object_id = ?2 AND start_lsn < ?1", sqlite_ident(&tables.physical_name)),
        params![start, capture.object_id]).map_err(storage_error)?;
    conn.execute(&format!("DELETE FROM main.{} WHERE \"__$start_lsn\" < ?1", sqlite_ident(&changes.physical_name)), [start]).map_err(storage_error)
}

/// Deletes the changes that are older than the retention of the cleanup job.
/// The last transaction before that time stays, so that there is always a
/// largest LSN. This is the number of deleted changes.
fn delete_expired(conn: &Connection, now_utc_ms: i64) -> Result<usize, SqlError> {
    let Some(times) = is_enabled(conn)?.then(|| find_table(conn, "cdc", "lsn_time_mapping")).transpose()?.flatten() else { return Ok(0) };
    let times = sqlite_ident(&times.physical_name);
    let later = (now_utc_ms - chrono::Utc::now().timestamp_millis()) as f64 / 86_400_000.0;
    let start: Option<Vec<u8>> = conn.query_row(&format!(
        "SELECT MAX(start_lsn) FROM main.{times} WHERE julianday(tran_end_time) <= julianday(tsql_getdate()) + ?1
            - (SELECT retention_minutes FROM main.__sys_cdc_state WHERE id = 1) / 1440.0"), [later], |r| r.get(0)).map_err(storage_error)?;
    let Some(start) = start else { return Ok(0) };
    let mut deleted = 0;
    for capture in captures(conn, None)? {
        deleted += delete_before(conn, &capture, &start)?;
    }
    conn.execute(&format!("DELETE FROM main.{times} WHERE start_lsn < ?1"), [start]).map_err(storage_error)?;
    Ok(deleted)
}

/// Deletes the rows of change tracking and change data capture that are older
/// than their retention. These are the numbers of deleted rows.
pub fn prune_expired_retention(conn: &Connection, now_utc_ms: i64) -> Result<(usize, usize), SqlError> {
    Ok((crate::change_tracking::delete_expired(conn, now_utc_ms)?, delete_expired(conn, now_utc_ms)?))
}

/// sp_cdc_cleanup_change_table.
pub fn cleanup_change_table(conn: &Connection, instance: &str, start: Option<Vec<u8>>) -> Result<(), SqlError> {
    let Some(start) = start.map(ten_bytes) else { return Ok(()) };
    for capture in captures(conn, None)?.iter().filter(|capture| pockettsql_types::collation::Name::same_name(capture.instance.as_str(), instance)) {
        delete_before(conn, capture, &start)?;
    }
    Ok(())
}

/// Older versions logged each write in a table with other columns. Those tables
/// stay as `X_CT_old`, and the user enables the capture again.
pub(crate) fn upgrade(conn: &Connection) -> Result<(), SqlError> {
    let old = conn.prepare("SELECT source_object_id, ct_object_id FROM __sys_cdc_tables")
        .and_then(|mut stmt| stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<Result<Vec<_>, _>>()).map_err(storage_error)?;
    if old.is_empty() { return Ok(()) }
    for (source, table) in old {
        for event in ["ai", "au", "ad"] {
            conn.execute_batch(&format!("DROP TRIGGER IF EXISTS main.__cdc_tr_{event}_{source}")).map_err(storage_error)?;
        }
        conn.execute("UPDATE __sys_tables SET name = name || '_old' WHERE object_id = ?1", [table]).map_err(storage_error)?;
    }
    conn.execute_batch("DELETE FROM __sys_cdc_tables; UPDATE __sys_cdc_state SET enabled = 0").map_err(storage_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mask_starts_with_the_last_byte() {
        assert_eq!(mask_of("1111"), Some(vec![0x0F]));
        assert_eq!(mask_of(&"1".repeat(20)), Some(vec![0x0F, 0xFF, 0xFF]));
        assert_eq!(mask_of("00000000100"), Some(vec![0x01, 0x00]));
        assert_eq!(mask_of("000"), None);
        assert!(bit_is_set(9, &[0x01, 0x00]) && !bit_is_set(1, &[0x01, 0x00]));
        assert!(!bit_is_set(0, &[0xFF]) && !bit_is_set(99, &[0xFF]) && !bit_is_set(-1, &[0xFF]));
    }

    #[test]
    fn an_lsn_has_neighbours_across_bytes() {
        let lsn = |tail: &[u8]| [vec![0; 10 - tail.len()], tail.to_vec()].concat();
        assert_eq!(neighbour(lsn(&[0xFF]), true), lsn(&[1, 0]));
        assert_eq!(neighbour(lsn(&[]), false), vec![0xFF; 10]);
        assert_eq!(neighbour(vec![0xFF; 10], true), lsn(&[]));
    }
}
