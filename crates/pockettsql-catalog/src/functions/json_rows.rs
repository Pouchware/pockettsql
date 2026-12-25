//! The rows of OPENJSON: `tsql_openjson(text, path, columns)`.
//! A virtual table, so that the rows before a damage of the text reach the client.
use std::borrow::Cow;
use std::ffi::{CStr, CString, c_int};
use std::sync::Arc;

use rusqlite::types::{Value, ValueRef};
use rusqlite::vtab::{
    Context, Filters, IndexConstraintOp, IndexInfo, Module, VTab, VTabConfig, VTabConnection, VTabCursor,
};
use rusqlite::{Connection, Error, Result, ffi};

use parking_lot::RwLock;

use super::json_path::{PathGrammar, Row, Rows, WHOLE, Wanted, parse, read};
use super::json_vector::openjson_binary;
use super::string_convert::convert_from;
use super::{SessionRuntimeInfo, tsql_udf_err, value_ref_to_string};

const FIELD: char = '\u{1}';
const COLUMN: char = '\u{2}';
const ARGUMENTS: usize = 3;
const FIRST_ARGUMENT: c_int = 3;
/// The columns of WITH are `c0`, `c1`, … behind the arguments.
const FIRST_COLUMN: usize = 6;
const MOST_COLUMNS: usize = 1024;

/// A column of the WITH clause.
pub struct JsonColumn {
    pub path: String,
    /// `json`, `binary` with its size, or nothing.
    pub form: String,
    /// The type, and how to convert to it.
    pub target: String,
    pub source: String,
}

impl JsonColumn {
    fn read(text: &str) -> Option<Self> {
        let mut parts = text.split(FIELD).map(str::to_owned);
        Some(Self { path: parts.next()?, form: parts.next()?, target: parts.next()?, source: parts.next()? })
    }
}

/// The third argument of `tsql_openjson`.
pub fn json_columns(columns: &[JsonColumn]) -> String {
    let texts: Vec<_> = columns.iter()
        .map(|c| [&*c.path, &*c.form, &*c.target, &*c.source].join(&FIELD.to_string())).collect();
    texts.join(&COLUMN.to_string())
}

#[derive(Clone)]
struct Settings {
    grammar: PathGrammar,
    runtime: Arc<RwLock<SessionRuntimeInfo>>,
}
// The lock of `parking_lot` has no poisoned state.
impl std::panic::RefUnwindSafe for Settings {}

pub(super) fn register(conn: &Connection, grammar: PathGrammar, runtime: Arc<RwLock<SessionRuntimeInfo>>) -> Result<()> {
    const MODULE: Module<Table> = Module::eponymous_only_module();
    conn.create_module(c"tsql_openjson", &MODULE, Some(Settings { grammar, runtime }))
}

#[repr(C)]
struct Table {
    /// SQLite requires it to be first.
    base: ffi::sqlite3_vtab,
    settings: Settings,
}
// SAFETY: the base holds no state of its own, and SQLite serialises its use.
unsafe impl Send for Table {}

// SAFETY: `base` is the first field of a `repr(C)` struct.
unsafe impl VTab for Table {
    type Aux = Settings;
    type Cursor<'a> = Cursor;

    fn connect(
        db: &mut VTabConnection, aux: Option<&Self::Aux>, _module: &str, _database: &str, _table: &str, _args: &[&str],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        db.config(VTabConfig::Innocuous)?;
        let settings = aux.cloned().ok_or_else(|| Error::ModuleError("tsql_openjson has no settings".into()))?;
        let mut schema = "CREATE TABLE x(key TEXT, value TEXT, type INTEGER, json HIDDEN, path HIDDEN, columns HIDDEN".to_owned();
        for at in 0..MOST_COLUMNS {
            schema.push_str(&format!(", c{at}"));
        }
        schema.push(')');
        let schema = CString::new(schema).map_err(|e| Error::ModuleError(e.to_string()))?;
        Ok((Cow::Owned(schema), Self { base: ffi::sqlite3_vtab::default(), settings }))
    }

    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut arguments = [None; ARGUMENTS];
        for (i, constraint) in info.constraints().enumerate() {
            let Some(at) = usize::try_from(constraint.column() - FIRST_ARGUMENT).ok().filter(|at| *at < ARGUMENTS) else {
                continue;
            };
            if constraint.operator() != IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ {
                continue;
            }
            // Another join order knows the argument.
            if !constraint.is_usable() {
                return Ok(false);
            }
            arguments[at] = Some(i);
        }
        for (at, i) in (1..).zip(arguments.into_iter().flatten()) {
            let mut usage = info.constraint_usage(i);
            usage.set_argv_index(at);
            usage.set_omit(true);
        }
        info.set_estimated_cost(100.0);
        info.set_estimated_rows(50);
        Ok(true)
    }

    fn open(&self) -> Result<Cursor> {
        Ok(Cursor { base: ffi::sqlite3_vtab_cursor::default(), settings: self.settings.clone(),
            rows: None, row: None, columns: Vec::new(), values: Vec::new(), number: 0 })
    }
}

#[repr(C)]
struct Cursor {
    /// SQLite requires it to be first.
    base: ffi::sqlite3_vtab_cursor,
    settings: Settings,
    rows: Option<Rows>,
    row: Option<Row>,
    columns: Vec<JsonColumn>,
    /// The columns of the row. The server converts all of them, also those that nothing reads.
    values: Vec<Value>,
    number: i64,
}

impl Cursor {
    fn value(&self, row: &Row, column: &JsonColumn) -> Result<Value> {
        let Some(text) = &row.value else { return Ok(Value::Null) };
        let as_json = column.form == "json";
        // An object that is the only row does not give itself.
        if as_json && row.kind == WHOLE && column.path.trim_end().ends_with('$') {
            return Ok(Value::Null);
        }
        let wanted = if as_json { Wanted::Container } else { Wanted::Scalar };
        let value = read(text, &column.path, wanted, self.settings.grammar, 4, true).map_err(failed)?;
        let Value::Text(text) = &value else { return Ok(value) };
        if as_json {
            return Ok(value);
        }
        if let Some(size) = column.form.strip_prefix("binary") {
            return openjson_binary(text, size).map(Value::Blob);
        }
        convert_from(&self.settings.runtime, &column.target, ValueRef::Text(text.as_bytes()), 0, false, &column.source).map_err(|error| {
            // Only here the server says `decimal`.
            let message = error.to_string();
            match message.strip_suffix("to numeric.") {
                Some(start) if column.target.starts_with("DECIMAL") => failed(format!("{start}to decimal.")),
                _ => error,
            }
        })
    }
}

fn failed(error: String) -> Error {
    Error::UserFunctionError(error.into())
}

// SAFETY: `base` is the first field of a `repr(C)` struct.
unsafe impl VTabCursor for Cursor {
    fn filter(&mut self, _idx_num: c_int, _idx_str: Option<&CStr>, args: &Filters<'_>) -> Result<()> {
        (self.rows, self.row, self.number) = (None, None, 0);
        self.columns.clear();
        let mut values = args.iter();
        let mut argument = || values.next().unwrap_or(ValueRef::Null);
        let (json, path, columns) = (argument(), argument(), argument());
        if json == ValueRef::Null {
            return Ok(());
        }
        if path == ValueRef::Null {
            return Err(tsql_udf_err(8116, 16, 9, "Argument data type NULL is invalid for argument 2 of OPENJSON function."));
        }
        let typed = columns != ValueRef::Null;
        if typed {
            self.columns.extend(value_ref_to_string(columns).split(COLUMN).filter_map(JsonColumn::read));
            // The server checks the paths of the columns also if there is no row.
            for column in &self.columns {
                parse(&column.path, self.settings.grammar, false).map_err(failed)?;
            }
        }
        self.rows = Some(Rows::open(value_ref_to_string(json), &value_ref_to_string(path), typed, self.settings.grammar).map_err(failed)?);
        self.next()
    }

    fn next(&mut self) -> Result<()> {
        self.number += 1;
        self.row = match &mut self.rows {
            Some(rows) => rows.next().map_err(failed)?,
            None => None,
        };
        self.values.clear();
        if let Some(row) = &self.row {
            for column in &self.columns {
                self.values.push(self.value(row, column)?);
            }
        }
        Ok(())
    }

    fn eof(&self) -> bool {
        self.row.is_none()
    }

    fn column(&self, ctx: &mut Context, column: c_int) -> Result<()> {
        let Some(row) = &self.row else { return ctx.set_result(Value::Null) };
        match column {
            0 => ctx.set_result(row.key.as_str()),
            1 => ctx.set_result(row.value.as_deref()),
            2 => ctx.set_result(row.kind),
            _ => ctx.set_result(usize::try_from(column).ok().and_then(|at| at.checked_sub(FIRST_COLUMN))
                .and_then(|at| self.values.get(at)).unwrap_or(&Value::Null)),
        }
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.number)
    }
}
