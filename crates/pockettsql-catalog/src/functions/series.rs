//! The rows of GENERATE_SERIES: `tsql_series(start, stop [, step])`.
//! A virtual table, so that the arguments can come from an outer row.
use std::borrow::Cow;
use std::ffi::{CStr, c_int};

use pockettsql_types::SqlDecimal;
use rusqlite::types::{Value, ValueRef};
use rusqlite::vtab::{
    Context, Filters, IndexConstraintOp, IndexInfo, Module, VTab, VTabConfig, VTabConnection, VTabCursor,
};
use rusqlite::{Connection, Result, ffi};

use super::tsql_udf_err;

pub(super) fn register(conn: &Connection) -> Result<()> {
    const MODULE: Module<Series> = Module::eponymous_only_module();
    conn.create_module(c"tsql_series", &MODULE, None)
}

#[repr(C)]
struct Series {
    /// SQLite requires it to be first.
    base: ffi::sqlite3_vtab,
}
// SAFETY: the base holds no state of its own, and SQLite serialises its use.
unsafe impl Send for Series {}

// SAFETY: `base` is the first field of a `repr(C)` struct.
unsafe impl VTab for Series {
    type Aux = ();
    type Cursor<'a> = SeriesCursor;

    fn connect(
        db: &mut VTabConnection, _aux: Option<&()>, _module: &str, _database: &str, _table: &str, _args: &[&str],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        db.config(VTabConfig::Innocuous)?;
        Ok((
            Cow::Borrowed(c"CREATE TABLE x(value, start HIDDEN, stop HIDDEN, step HIDDEN)"),
            Self { base: ffi::sqlite3_vtab::default() },
        ))
    }

    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut arguments = [None; 3];
        for (i, constraint) in info.constraints().enumerate() {
            let Some(at) = usize::try_from(constraint.column() - 1).ok().filter(|at| *at < arguments.len()) else {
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
        info.set_estimated_cost(1000.0);
        info.set_estimated_rows(1000);
        Ok(true)
    }

    fn open(&self) -> Result<SeriesCursor> {
        Ok(SeriesCursor::default())
    }
}

/// All numbers are multiples of 10^-scale.
#[derive(Default)]
#[repr(C)]
struct SeriesCursor {
    /// SQLite requires it to be first.
    base: ffi::sqlite3_vtab_cursor,
    value: i128,
    stop: i128,
    step: i128,
    scale: u8,
    /// Decimals are text, integers are not.
    decimal: bool,
    ended: bool,
    row: i64,
}

fn number(value: ValueRef<'_>) -> Result<Option<SqlDecimal>> {
    match value {
        ValueRef::Null => Ok(None),
        ValueRef::Integer(i) => Ok(Some(SqlDecimal::from_i64(i))),
        other => {
            let text = other.as_str()?;
            SqlDecimal::parse(text).map(Some).map_err(|e| tsql_udf_err(e.number, e.severity, e.state, e.message))
        }
    }
}

// SAFETY: `base` is the first field of a `repr(C)` struct.
unsafe impl VTabCursor for SeriesCursor {
    fn filter(&mut self, _idx_num: c_int, _idx_str: Option<&CStr>, args: &Filters<'_>) -> Result<()> {
        let mut numbers = Vec::with_capacity(3);
        self.decimal = false;
        for value in args.iter() {
            self.decimal |= matches!(value, ValueRef::Text(_));
            numbers.push(number(value)?);
        }
        if numbers.get(2).copied().flatten().is_some_and(|step| step.unscaled == 0) {
            return Err(tsql_udf_err(4199, 16, 2, "Argument value 0 is invalid for argument 3 of generate_series function."));
        }
        self.row = 1;
        let given: Option<Vec<SqlDecimal>> = numbers.into_iter().collect();
        let Some(given) = given.filter(|given| given.len() >= 2) else {
            self.ended = true;
            return Ok(());
        };
        self.scale = given.iter().map(|number| number.scale).max().unwrap_or(0);
        let mut units = Vec::with_capacity(3);
        for value in given {
            units.push(value.rescale(self.scale).map_err(|e| tsql_udf_err(e.number, e.severity, e.state, e.message))?.unscaled);
        }
        [self.value, self.stop] = [units[0], units[1]];
        self.step = units.get(2).copied().unwrap_or_else(|| {
            let one = 10_i128.pow(u32::from(self.scale));
            if self.value <= self.stop { one } else { -one }
        });
        self.ended = self.is_past_stop();
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.row += 1;
        match self.value.checked_add(self.step) {
            Some(value) => {
                self.value = value;
                self.ended = self.is_past_stop();
            }
            None => self.ended = true,
        }
        Ok(())
    }

    fn eof(&self) -> bool {
        self.ended
    }

    fn column(&self, ctx: &mut Context, column: c_int) -> Result<()> {
        if column != 0 {
            return ctx.set_result(Value::Null);
        }
        if self.decimal {
            return ctx.set_result(SqlDecimal { unscaled: self.value, scale: self.scale }.to_string());
        }
        let value = i64::try_from(self.value).map_err(|_| tsql_udf_err(8115, 16, 2, "Arithmetic overflow error."))?;
        ctx.set_result(value)
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.row)
    }
}

impl SeriesCursor {
    fn is_past_stop(&self) -> bool {
        if self.step > 0 { self.value > self.stop } else { self.value < self.stop }
    }
}
