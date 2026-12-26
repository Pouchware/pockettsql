//! Transact-SQL cursors. A row keeps the storage keys of its tables, so that
//! a later FETCH sees what happened to it and `WHERE CURRENT OF` finds it.
use std::collections::HashSet;
use pockettsql_binder::{CursorSource, cursor_shape};
use pockettsql_parser::{BinaryOp, CursorDefinition, CursorKind, OrderByExpr, SelectItem};
use pockettsql_types::collation::Name;
use pockettsql_types::error::ErrorOrigin;
use super::format_mstvf::*;
use super::*;

/// Up to this size a changed cursor reads all its rows again and keeps their
/// exact order. A larger one reads the next row, and looks for new rows at its end.
const REREAD_LIMIT: usize = 100;

const ROW_KEY: &str = "__pockettsql_tgt_rowid";

/// The writes of this connection, of the others, and the transaction depth,
/// because a rollback does not count as a write.
type Changes = (i64, i64, i32);

/// The place of a row in the tables and in the order of the cursor. A row that
/// moves in the order is another row for the cursor, as it is for a scan.
#[derive(Debug, Clone, Default)]
struct RowKey {
    /// `None` for the empty side of an outer join.
    rowids: Vec<Option<i64>>,
    /// The key columns of all sources.
    columns: Vec<SqlValue>,
    identity: String,
}

impl RowKey {
    fn new(rowids: Vec<Option<i64>>, columns: Vec<SqlValue>) -> Self {
        let identity = format!("{rowids:?}{columns:?}");
        Self { rowids, columns, identity }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Model {
    /// The rows as they were at OPEN.
    #[default]
    Static,
    /// The same, but the server does not know the number of rows.
    Stream,
    /// The rows of OPEN with their present values.
    Keyset,
    /// The present rows.
    Dynamic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FindBy {
    Key,
    Row,
    RowAndFilter,
}

#[derive(Debug, Clone, Default)]
struct CursorRow {
    key: RowKey,
    values: Vec<SqlValue>,
}

struct CursorRows {
    columns: Vec<ColumnMeta>,
    key_types: Vec<SqlType>,
    rows: Vec<CursorRow>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct CursorState {
    definition: Option<Arc<CursorDefinition>>,
    /// DECLARE takes the values of the variables.
    vars: HashMap<String, (SqlType, SqlValue)>,
    database: String,
    model: Model,
    sources: Vec<CursorSource>,
    /// The types of the key columns of all sources.
    key_types: Vec<SqlType>,
    pub(super) columns: Vec<ColumnMeta>,
    rows: Vec<CursorRow>,
    pos: isize,
    /// The row at `pos` is the one before the position, not the current one.
    between: bool,
    passed: HashSet<String>,
    seen: Changes,
    /// The last row of each table, which a new row changes.
    last_rows: Vec<Option<i64>>,
    current: Option<CursorRow>,
    current_seen: Changes,
    pub(super) is_open: bool,
}

type CursorVariables = HashMap<String, Option<CursorState>>;

/// The local cursors of the code that calls a module or runs a text.
pub(super) struct CursorScope {
    cursors: HashMap<String, CursorState>,
    variables: CursorVariables,
}

enum Fetched {
    Row(Vec<SqlValue>),
    /// The row of a keyset was deleted.
    Missing(Vec<SqlValue>),
    End,
}

impl CursorState {
    fn new(definition: &CursorDefinition, session: &Session) -> Self {
        Self {
            definition: Some(Arc::new(definition.clone())),
            vars: session.cold().vars.clone(),
            pos: -1,
            ..Self::default()
        }
    }

    /// The value of @@CURSOR_ROWS. A cursor that follows its table has no count.
    pub(super) fn row_count(&self) -> i32 {
        match self.model {
            Model::Static | Model::Keyset => self.rows.len() as i32,
            Model::Stream | Model::Dynamic => -1,
        }
    }

    /// The value of CURSOR_STATUS.
    pub(super) fn status(&self) -> i32 {
        match self.is_open {
            false => -1,
            true if self.rows.is_empty() && matches!(self.model, Model::Static | Model::Keyset) => 0,
            true => 1,
        }
    }

    fn scrollable(&self) -> bool {
        self.definition.as_ref().is_some_and(|d| !d.forward_only && (d.scroll
            || matches!(d.kind, Some(CursorKind::Static | CursorKind::Keyset | CursorKind::Dynamic))))
    }

    fn read_only(&self) -> bool {
        matches!(self.model, Model::Static | Model::Stream) || self.definition.as_ref().is_some_and(|d| reads_only(d))
    }

    fn end(&mut self, pos: isize) -> Fetched {
        self.pos = pos;
        self.between = false;
        self.current = None;
        Fetched::End
    }

    fn stop_at(&mut self, idx: usize, seen: Changes) -> Fetched {
        let row = self.rows[idx].clone();
        self.pos = idx as isize;
        self.between = false;
        self.current_seen = seen;
        let values = row.values.clone();
        self.current = Some(row);
        Fetched::Row(values)
    }

    /// Take the present rows and find the position between them.
    fn replace_rows(&mut self, rows: Vec<CursorRow>, seen: Changes) {
        let next = usize::try_from(self.pos + 1).unwrap_or(0).min(self.rows.len());
        let (before, after) = self.rows.split_at(next);
        let index: HashMap<&str, usize> = rows.iter().enumerate().map(|(i, row)| (row.key.identity.as_str(), i)).collect();
        let known: HashSet<&str> = self.rows.iter().map(|row| row.key.identity.as_str()).collect();
        let mut start = match after.iter().find_map(|row| index.get(row.key.identity.as_str())) {
            Some(&found) => {
                // New rows before the next known row come first.
                let mut first = found;
                while first > 0 && !known.contains(rows[first - 1].key.identity.as_str()) {
                    first -= 1;
                }
                first
            }
            None => before.iter().rev().find_map(|row| index.get(row.key.identity.as_str())).map_or(0, |at| at + 1),
        };
        start = start.min(rows.len());
        self.between = start == 0
            || self.current.as_ref().is_none_or(|current| current.key.identity != rows[start - 1].key.identity);
        self.passed.extend(before.iter().map(|row| row.key.identity.clone()));
        self.pos = start as isize - 1;
        self.rows = rows;
        self.seen = seen;
    }
}

fn reads_only(definition: &CursorDefinition) -> bool {
    definition.read_only || definition.kind == Some(CursorKind::FastForward)
}

fn error(number: i32, state: u8, message: impl Into<String>) -> SqlError {
    SqlError::new(number, 16, state, message)
}

/// An error that ends the statement, not the batch.
fn write_error(number: i32, state: u8, message: &str) -> SqlError {
    error(number, state, message).with_origin(ErrorOrigin::Dml)
}

fn column(source: &CursorSource, name: &str) -> Expr {
    Expr::CompoundIdent(vec![source.qualifier.clone(), name.to_owned()])
}

/// The hidden columns after the storage keys: first the key of a table, then its order.
fn key_columns(source: &CursorSource) -> impl Iterator<Item = &String> {
    source.key.iter().chain(source.order.iter().map(|(name, _)| name).filter(|name| !source.key.contains(name)))
}

/// The query with the keys of its tables after its own columns.
fn keyed(query: &SelectStmt, sources: &[CursorSource]) -> SelectStmt {
    let mut query = query.clone();
    if let SetExpr::Query(spec) = &mut query.body {
        let keys = sources.iter().map(|source| column(source, ROW_KEY))
            .chain(sources.iter().flat_map(|source| key_columns(source).map(|name| column(source, name))));
        spec.projection.extend(keys.enumerate().map(|(i, expr)| SelectItem::Expr {
            expr, alias: Some(format!("__cursor_key{i}")),
        }));
    }
    // A scan of one table follows its clustered index.
    if query.order_by.is_empty() && let [source] = sources {
        query.order_by.extend(source.order.iter().map(|(name, asc)| OrderByExpr { expr: column(source, name), asc: *asc }));
    }
    query
}

/// The query for one row, with the values of its key. A keyset looks for the key,
/// and keeps a row that left the WHERE clause.
fn at_row(
    query: &SelectStmt, sources: &[CursorSource], types: &[SqlType], key: &RowKey, by: FindBy,
) -> (SelectStmt, Vec<(SqlType, SqlValue)>) {
    let mut parameters = Vec::new();
    let mut query = keyed(query, sources);
    query.order_by.clear();
    query.offset = None;
    query.fetch = None;
    if let SetExpr::Query(spec) = &mut query.body {
        spec.top = None;
        let filter = spec.where_clause.take().filter(|_| by == FindBy::RowAndFilter);
        let mut terms = Vec::new();
        let mut columns = types.iter().zip(&key.columns);
        for (source, rowid) in sources.iter().zip(&key.rowids) {
            let values: Vec<_> = columns.by_ref().take(key_columns(source).count()).collect();
            match rowid {
                Some(_) if by == FindBy::Key && !source.key.is_empty() => {
                    terms.extend(source.key.iter().zip(values).map(|(name, (ty, value))| if value.is_null() {
                        is_null(column(source, name))
                    } else {
                        parameters.push((ty.clone(), value.clone()));
                        equals(column(source, name), Expr::Var(parameter_name(parameters.len())))
                    }));
                }
                Some(rowid) => {
                    parameters.push((SqlType::BigInt, SqlValue::BigInt(*rowid)));
                    terms.push(equals(column(source, ROW_KEY), Expr::Var(parameter_name(parameters.len()))));
                }
                None => terms.push(is_null(column(source, ROW_KEY))),
            }
        }
        spec.where_clause = terms.into_iter().chain(filter).reduce(|left, right| Expr::BinaryOp {
            op: BinaryOp::And, left: Box::new(left), right: Box::new(right),
        });
    }
    (query, parameters)
}

/// No variable of a batch has this name.
fn parameter_name(number: usize) -> String {
    format!(" cursor key {number}")
}

fn is_null(expr: Expr) -> Expr {
    Expr::IsNull { expr: Box::new(expr), negated: false }
}

fn equals(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp { op: BinaryOp::Eq, left: Box::new(left), right: Box::new(right) }
}

/// What FETCH gives for a deleted row.
fn empty_value(column: &ColumnMeta) -> SqlValue {
    if column.nullable {
        return SqlValue::Null;
    }
    let zero = if column.sql_type.is_string() { SqlValue::String(String::new()) } else { SqlValue::Int(0) };
    coerce_value(zero, &column.sql_type).unwrap_or(SqlValue::Null)
}

impl Session {
    fn find_cursor(&mut self, name: &str, is_global: bool, is_var: bool) -> Result<&mut CursorState, SqlError> {
        let key = name.name_key();
        if is_var {
            return self.cold_mut().cursor_vars.get_mut(&key)
                .ok_or_else(|| SqlError::undeclared_variable(&format!("@{name}")))?
                .as_mut()
                .ok_or_else(|| error(16950, 2, format!(
                    "The variable '@{name}' does not currently have a cursor allocated to it.")));
        }
        let cold = self.cold_mut();
        if !is_global && let Some(cursor) = cold.cursors.get_mut(&key) {
            return Ok(cursor);
        }
        cold.global_cursors
            .get_mut(&key)
            .ok_or_else(|| error(16916, 1, format!("A cursor with the name '{name}' does not exist.")))
    }

    /// Run with the cursor outside its registry, so that it can use the session.
    fn with_cursor<T>(
        &mut self, (name, is_global, is_var): (&str, bool, bool),
        run: impl FnOnce(&mut Self, &mut CursorState) -> Result<T, SqlError>,
    ) -> Result<T, SqlError> {
        let mut cursor = std::mem::take(self.find_cursor(name, is_global, is_var)?);
        let result = run(self, &mut cursor);
        *self.find_cursor(name, is_global, is_var)? = cursor;
        result
    }

    pub(super) fn exec_cursor_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::DeclareCursor { name, is_global, cursor } => {
                // A cursor cannot live longer than a table variable that it reads.
                let own = cursor.query.table_references().iter().any(|table| table.table_name().starts_with('@'));
                let is_global = is_global.unwrap_or_else(||
                    !self.instance.database_options.is_on(&self.current_db_cached, "is_local_cursor_default"));
                let is_global = &(is_global && !own);
                let scope = if *is_global { &self.cold().global_cursors } else { &self.cold().cursors };
                if scope.contains_key(&name.name_key()) {
                    return Err(error(16915, 1, format!("A cursor with the name '{name}' already exists.")));
                }
                // DECLARE resolves names, but the rows wait for OPEN.
                if let Err(error) = bind_select(&cursor.query, &self.conn, self)
                    && matches!(error.number, 207 | 208 | 209 | 4104 | 4121)
                {
                    return Err(error);
                }
                let state = CursorState::new(cursor, self);
                let scope = if *is_global { &mut self.cold_mut().global_cursors } else { &mut self.cold_mut().cursors };
                scope.insert(name.name_key(), state);
            }
            Stmt::DeclareCursorVar(var) => {
                self.cold_mut().cursor_vars.insert(var.name_key(), None);
            }
            Stmt::SetCursorVar { var, cursor } => {
                let key = var.name_key();
                if !self.cold().cursor_vars.contains_key(&key) {
                    return Err(SqlError::undeclared_variable(&format!("@{var}")));
                }
                let state = CursorState::new(cursor, self);
                self.cold_mut().cursor_vars.insert(key, Some(state));
            }
            Stmt::OpenCursor { name, is_global, is_var } => {
                let count = self.with_cursor((name, *is_global, *is_var), |session, cursor| {
                    if cursor.is_open {
                        return Err(error(16905, 1, "The cursor is already open."));
                    }
                    session.open_cursor(cursor)?;
                    Ok(cursor.row_count())
                })?;
                self.cold_mut().last_cursor_rows = count;
                self.runtime.write().cursor_rows = i64::from(count);
            }
            Stmt::FetchCursor { orientation, name, is_global, is_var, into_vars } => {
                return self.fetch_cursor(orientation, (name, *is_global, *is_var), into_vars, outputs);
            }
            Stmt::CloseCursor { name, is_global, is_var } => {
                let cursor = self.find_cursor(name, *is_global, *is_var)?;
                if !cursor.is_open {
                    return Err(error(16917, 1, "Cursor is not open."));
                }
                cursor.is_open = false;
                cursor.rows.clear();
                cursor.end(-1);
                self.forget_cursor_rows();
            }
            Stmt::DeallocateCursor { name, is_global, is_var } => {
                self.find_cursor(name, *is_global, *is_var)?;
                let key = name.name_key();
                if *is_var {
                    if let Some(slot) = self.cold_mut().cursor_vars.get_mut(&key) {
                        *slot = None;
                    }
                } else if *is_global || self.cold_mut().cursors.remove(&key).is_none() {
                    self.cold_mut().global_cursors.remove(&key);
                }
                self.forget_cursor_rows();
            }
            _ => unreachable!(),
        }
        self.sync_cursor_status();
        Ok(FlowSignal::None)
    }

    /// A batch, a module and a text do not see the local cursors of their caller.
    pub(super) fn enter_cursor_scope(&mut self, variables: CursorVariables) -> CursorScope {
        let outer = CursorScope {
            cursors: std::mem::take(&mut self.cold_mut().cursors),
            variables: std::mem::replace(&mut self.cold_mut().cursor_vars, variables),
        };
        if !outer.cursors.is_empty() || !outer.variables.is_empty() {
            self.sync_cursor_status();
        }
        outer
    }

    /// The end of the scope closes its cursors. The caller gets the variables in `returned`.
    pub(super) fn leave_cursor_scope(&mut self, outer: CursorScope, returned: &[String]) -> CursorVariables {
        let changed = [&self.cold().cursors, &outer.cursors].iter().any(|c| !c.is_empty())
            || [&self.cold().cursor_vars, &outer.variables].iter().any(|v| !v.is_empty());
        let mut own = std::mem::replace(&mut self.cold_mut().cursor_vars, outer.variables);
        let closed = std::mem::replace(&mut self.cold_mut().cursors, outer.cursors);
        let returned: CursorVariables = returned.iter().filter_map(|name| own.remove_entry(name)).collect();
        if closed.values().chain(own.values().flatten()).any(|cursor| cursor.is_open) {
            self.forget_cursor_rows();
        }
        if changed {
            self.sync_cursor_status();
        }
        returned
    }

    fn forget_cursor_rows(&mut self) {
        self.cold_mut().last_cursor_rows = 0;
        self.runtime.write().cursor_rows = 0;
    }

    fn changes(&self) -> Result<Changes, SqlError> {
        let read = |sql: &str| self.conn.prepare_cached(sql)
            .and_then(|mut stmt| stmt.query_row([], |row| row.get::<_, i64>(0)))
            .map_err(|e| self.map_sqlite_err(e));
        Ok((read("SELECT total_changes()")?, read("PRAGMA main.data_version")?, self.transaction.depth()))
    }

    /// Whether the tables of the cursor are the ones this session sees now.
    fn follows(&self, cursor: &CursorState) -> bool {
        matches!(cursor.model, Model::Keyset | Model::Dynamic) && self.current_db().same_name(&cursor.database)
    }

    fn open_cursor(&mut self, cursor: &mut CursorState) -> Result<(), SqlError> {
        let Some(definition) = cursor.definition.clone() else { return Err(SqlError::internal("The cursor has no query.")) };
        cursor.database = self.current_db();
        self.with_cursor_vars(cursor, |session| session.lock_reads(&definition.query.read_queries()))?;
        let shape = if definition.kind == Some(CursorKind::Static) {
            None
        } else {
            self.with_cursor_vars(cursor, |session| cursor_shape(&definition.query, &session.conn, session))?
        };
        let keyset = matches!(definition.kind, Some(CursorKind::Keyset)) || (definition.kind.is_none() && definition.scroll);
        let streams = definition.kind == Some(CursorKind::FastForward)
            || (definition.read_only && definition.kind.is_none() && !definition.scroll);
        cursor.model = match &shape {
            None if streams => Model::Stream,
            None => Model::Static,
            Some(shape) if streams => if shape.needs_all_rows { Model::Stream } else { Model::Dynamic },
            Some(shape) if keyset || shape.needs_all_rows =>
                if shape.sources.iter().all(|source| !source.key.is_empty()) { Model::Keyset } else { Model::Static },
            Some(_) => Model::Dynamic,
        };
        cursor.seen = self.changes()?;
        if let Some(shape) = shape && self.follows(cursor) {
            cursor.sources = shape.sources;
            cursor.last_rows = self.last_rows(cursor)?;
            match self.read_rows(cursor, &keyed(&definition.query, &cursor.sources)) {
                Ok(read) => {
                    cursor.key_types = read.key_types;
                    (cursor.columns, cursor.rows) = (read.columns, read.rows);
                }
                // The query itself decides whether it is wrong.
                Err(_) => cursor.model = Model::Static,
            }
        }
        if !self.follows(cursor) {
            cursor.sources.clear();
            let read = self.read_rows(cursor, &definition.query)?;
            (cursor.columns, cursor.rows) = (read.columns, read.rows);
        }
        cursor.passed.clear();
        cursor.end(-1);
        cursor.is_open = true;
        Ok(())
    }

    fn last_rows(&self, cursor: &CursorState) -> Result<Vec<Option<i64>>, SqlError> {
        cursor.sources.iter().map(|source| {
            let table = source.physical_name.replace('"', "\"\"");
            let catalog = source.attached_catalog.as_ref().map_or_else(String::new, |name| format!("\"{name}\"."));
            self.conn.prepare_cached(&format!("SELECT max(rowid) FROM {catalog}\"{table}\""))
                .and_then(|mut stmt| stmt.query_row([], |row| row.get(0)))
                .map_err(|e| self.map_sqlite_err(e))
        }).collect()
    }

    fn with_cursor_vars<T>(&mut self, cursor: &CursorState, run: impl FnOnce(&mut Self) -> T) -> T {
        let saved = std::mem::replace(&mut self.cold_mut().vars, cursor.vars.clone());
        let result = run(self);
        self.cold_mut().vars = saved;
        result
    }

    /// Run a query whose last columns are the keys of the sources.
    fn read_rows(&mut self, cursor: &CursorState, query: &SelectStmt) -> Result<CursorRows, SqlError> {
        let result = self.with_cursor_vars(cursor, |session| {
            let (rewritten, temps) = session.materialize_mstvfs_in_select(query)?;
            let result = bind_select(rewritten.as_ref().unwrap_or(query), &session.conn, session)
                .and_then(|bound| session.run_bound_query(&bound));
            session.drop_mstvf_temps(&temps);
            result
        })?;
        let mut columns = result.columns;
        let tables = cursor.sources.len();
        let visible = columns.len() - tables - cursor.sources.iter().map(|s| key_columns(s).count()).sum::<usize>();
        let key_types = columns.split_off(visible).into_iter().skip(tables).map(|column| column.sql_type).collect();
        let rows = result.rows.into_iter().map(|mut values| {
            let mut rowids = values.split_off(visible);
            let columns = rowids.split_off(tables);
            let rowids = rowids.iter().map(SqlValue::as_i64).collect::<Result<_, _>>()?;
            Ok(CursorRow { key: RowKey::new(rowids, columns), values })
        }).collect::<Result<_, SqlError>>()?;
        Ok(CursorRows { columns, key_types, rows })
    }

    fn read_row(&mut self, cursor: &mut CursorState, key: &RowKey, by: FindBy) -> Result<Option<CursorRow>, SqlError> {
        let Some(definition) = cursor.definition.clone() else { return Ok(None) };
        let (query, parameters) = at_row(&definition.query, &cursor.sources, &cursor.key_types, key, by);
        for (i, parameter) in parameters.into_iter().enumerate() {
            cursor.vars.insert(parameter_name(i + 1), parameter);
        }
        Ok(self.read_rows(cursor, &query)?.rows.into_iter().next())
    }

    fn read_again(&mut self, cursor: &mut CursorState, now: Changes) -> Result<(), SqlError> {
        let Some(definition) = cursor.definition.clone() else { return Ok(()) };
        let rows = self.read_rows(cursor, &keyed(&definition.query, &cursor.sources))?.rows;
        cursor.replace_rows(rows, now);
        cursor.last_rows = self.last_rows(cursor)?;
        Ok(())
    }

    /// The last column tells the client whether the row still exists.
    fn send_row(&mut self, mut columns: Vec<ColumnMeta>, row: Option<Vec<SqlValue>>, outputs: &mut Vec<ExecOutput>) {
        if !self.cold().feeds_insert {
            let mut state = ColumnMeta::new(ColumnMeta::ROW_STATE, SqlType::Int, false, false);
            state.hidden = true;
            columns.push(state);
        } else {
            self.cold_mut().fetch_result_indices.push(outputs.len());
        }
        let width = columns.len();
        let rows: Vec<_> = row.into_iter().map(|mut row| { row.truncate(width); row }).collect();
        let count = rows.len() as u64;
        outputs.push(ExecOutput::ResultSet(ResultSet { columns, rows }));
        if !self.nocount {
            outputs.push(ExecOutput::RowCount { count, is_select: true });
        }
    }

    fn fetch_cursor(
        &mut self, orientation: &FetchOrientation, target: (&str, bool, bool), into_vars: &[String],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        let offset = match orientation {
            FetchOrientation::Absolute(e) | FetchOrientation::Relative(e) =>
                self.eval_expr_typed(e, Some(&SqlType::BigInt))?.as_i64()?.unwrap_or(0) as isize,
            _ => 0,
        };
        if let Err(error) = self.find_cursor(target.0, target.1, target.2) {
            self.cold_mut().fetch_status = -1;
            return Err(error);
        }
        let fetched = self.with_cursor(target, |session, cursor| {
            if !cursor.is_open {
                session.cold_mut().fetch_status = -1;
                return Err(error(16917, 2, "Cursor is not open."));
            }
            if !into_vars.is_empty() && into_vars.len() != cursor.columns.len() {
                session.cold_mut().fetch_status = -1;
                return Err(error(16924, 1,
                    "Cursorfetch: The number of variables declared in the INTO list must match that of selected columns."));
            }
            check_orientation(cursor, orientation).inspect_err(|_| session.cold_mut().fetch_status = -1)?;
            let fetched = session.move_cursor(cursor, orientation, offset)?;
            Ok((fetched, if into_vars.is_empty() { cursor.columns.clone() } else { Vec::new() }))
        })?;
        let (status, values, columns) = match fetched {
            (Fetched::Row(values), columns) => (0, values, columns),
            (Fetched::Missing(values), columns) => (-2, values, columns),
            (Fetched::End, columns) => {
                self.cold_mut().fetch_status = -1;
                if into_vars.is_empty() {
                    self.send_row(columns, None, outputs);
                }
                return Ok(FlowSignal::None);
            }
        };
        if into_vars.is_empty() {
            let mut values = values;
            values.push(SqlValue::Int(if status == 0 { 1 } else { 2 }));
            self.send_row(columns, Some(values), outputs);
        } else {
            for (name, value) in into_vars.iter().zip(values) {
                let key = name.name_key();
                if let Some((ty, _)) = self.cold().vars.get(&key).cloned() {
                    let value = coerce_value(value, &ty)?;
                    self.cold_mut().vars.insert(key, (ty, value));
                }
            }
        }
        self.cold_mut().fetch_status = status;
        Ok(FlowSignal::None)
    }

    fn move_cursor(&mut self, cursor: &mut CursorState, orientation: &FetchOrientation, offset: isize) -> Result<Fetched, SqlError> {
        let now = if self.follows(cursor) { self.changes()? } else { cursor.seen };
        let forward = matches!(orientation, FetchOrientation::Next);
        if cursor.model == Model::Dynamic && now != cursor.seen {
            if forward && cursor.pos >= cursor.rows.len() as isize {
                return Ok(cursor.end(cursor.pos));
            }
            if !forward || cursor.rows.len() <= REREAD_LIMIT || self.last_rows(cursor)? != cursor.last_rows {
                self.read_again(cursor, now)?;
            }
        }
        let (len, pos) = (cursor.rows.len() as isize, cursor.pos);
        let back = |steps: isize| if cursor.between { pos + 1 - steps } else { pos - steps };
        let target = match orientation {
            FetchOrientation::Next => pos + 1,
            FetchOrientation::Prior => back(1),
            FetchOrientation::First => 0,
            FetchOrientation::Last => len - 1,
            FetchOrientation::Absolute(_) if offset > 0 => offset - 1,
            FetchOrientation::Absolute(_) if offset < 0 => len + offset,
            FetchOrientation::Absolute(_) => -1,
            FetchOrientation::Relative(_) if offset < 0 => back(-offset),
            FetchOrientation::Relative(_) => pos + offset,
        };
        if cursor.model == Model::Dynamic && forward {
            return self.next_dynamic(cursor, now);
        }
        if target < 0 || target >= len {
            return Ok(cursor.end(if target < 0 { -1 } else { len }));
        }
        let idx = target as usize;
        if cursor.model == Model::Keyset && now != cursor.seen {
            let key = cursor.rows[idx].key.clone();
            match self.read_row(cursor, &key, FindBy::Key)? {
                Some(row) => cursor.rows[idx] = row,
                None => {
                    // No state of the tables has this row.
                    cursor.stop_at(idx, (-1, -1, -1));
                    return Ok(Fetched::Missing(cursor.columns.iter().map(empty_value).collect()));
                }
            }
        }
        Ok(cursor.stop_at(idx, now))
    }

    fn next_dynamic(&mut self, cursor: &mut CursorState, now: Changes) -> Result<Fetched, SqlError> {
        loop {
            let idx = (cursor.pos + 1) as usize;
            let Some(row) = cursor.rows.get(idx) else {
                if now == cursor.seen {
                    return Ok(cursor.end(idx as isize));
                }
                self.read_again(cursor, now)?;
                continue;
            };
            if !cursor.scrollable() && cursor.passed.contains(&row.key.identity) {
                cursor.pos += 1;
                continue;
            }
            if now != cursor.seen {
                let key = row.key.clone();
                match self.read_row(cursor, &key, FindBy::RowAndFilter)? {
                    Some(row) if row.key.identity == key.identity => cursor.rows[idx] = row,
                    // The row moved, or it can have a new partner in the join.
                    found if found.is_some() || cursor.sources.len() > 1 => {
                        self.read_again(cursor, now)?;
                        continue;
                    }
                    _ => {
                        cursor.pos += 1;
                        continue;
                    }
                }
            }
            return Ok(cursor.stop_at(idx, now));
        }
    }

    /// The condition for the row under the cursor of `WHERE CURRENT OF`.
    pub(super) fn current_row_condition(
        &mut self, position: &Expr, target: Option<(&TableMeta, &str)>, assigned: &[String],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<Expr, SqlError> {
        let Expr::CurrentOf { cursor: name, is_global, is_var } = position else { return Ok(position.clone()) };
        self.with_cursor((name, *is_global, *is_var), |session, cursor| {
            if !cursor.is_open {
                return Err(write_error(16917, 3, "Cursor is not open."));
            }
            if cursor.read_only() {
                return Err(write_error(16929, 1, "The cursor is READ ONLY."));
            }
            let Some(current) = cursor.current.clone() else {
                return Err(write_error(16931, 1, "There are no rows in the current fetch buffer."));
            };
            let (key, qualifier) = target.filter(|_| session.follows(cursor))
                .and_then(|(table, name)| {
                    let at = cursor.sources.iter().position(|s| s.physical_name == table.physical_name)?;
                    Some((current.key.rowids[at]?, name))
                })
                .ok_or_else(|| write_error(16933, 1,
                    "The cursor does not include the table being modified or the table is not updatable through the cursor."))?;
            if let Some(listed) = cursor.definition.as_ref().and_then(|d| d.update_of.as_ref())
                && assigned.iter().any(|column| !listed.iter().any(|name| name.same_name(column)))
            {
                return Err(write_error(16932, 1,
                    "The cursor has a FOR UPDATE list and the requested column to be updated is not in this list."));
            }
            if session.changes()? != cursor.current_seen {
                let gone = || write_error(16947, 1, "No rows were updated or deleted.");
                let by = if cursor.model == Model::Keyset { FindBy::Key } else { FindBy::Row };
                let present = session.read_row(cursor, &current.key, by)?.ok_or_else(gone)?;
                if present.values != current.values {
                    outputs.push(ExecOutput::info(16934, 0, 1,
                        "Optimistic concurrency check failed. The row was modified outside of this cursor."));
                    return Err(gone());
                }
            }
            Ok(equals(Expr::CompoundIdent(vec![qualifier.to_owned(), ROW_KEY.into()]), Expr::Int(key.to_string())))
        })
    }

    /// A write through the cursor is not a change from outside.
    pub(super) fn current_row_written(&mut self, position: &Expr) -> Result<(), SqlError> {
        let Expr::CurrentOf { cursor: name, is_global, is_var } = position else { return Ok(()) };
        self.with_cursor((name, *is_global, *is_var), |session, cursor| {
            let Some(current) = cursor.current.clone() else { return Ok(()) };
            if let Some(row) = session.read_row(cursor, &current.key, FindBy::Row)? {
                // A keyset goes on with the new key.
                if cursor.model == Model::Keyset && !cursor.between {
                    cursor.rows[cursor.pos as usize] = row.clone();
                }
                cursor.current = Some(row);
                cursor.current_seen = session.changes()?;
            }
            Ok(())
        })
    }
}

fn check_orientation(cursor: &CursorState, orientation: &FetchOrientation) -> Result<(), SqlError> {
    let kind = match orientation {
        FetchOrientation::Next => return Ok(()),
        FetchOrientation::Absolute(_) if cursor.model == Model::Dynamic && !cursor.read_only() =>
            return Err(error(16925, 1, "The fetch type Absolute cannot be used with dynamic cursors.")),
        FetchOrientation::Prior => "prior",
        FetchOrientation::First => "first",
        FetchOrientation::Last => "last",
        FetchOrientation::Absolute(_) => "absolute",
        FetchOrientation::Relative(_) => "relative",
    };
    if cursor.scrollable() {
        return Ok(());
    }
    Err(error(16911, 1, format!("fetch: The fetch type {kind} cannot be used with forward only cursors.")))
}
