//! Errors that the server finds when it compiles a batch. It resolves the
//! columns of every table that exists before the first statement runs, also in
//! branches that do not run. A statement on a missing table waits until then.
use super::object_names::Kind;
use super::*;
use pockettsql_parser::{AlterTableAction, CreateFunctionStmt, CreateProcedureStmt, InsertSource, Join, JoinType, MergeMatchedAction, MergeStmt, MergeWhen, ProcParam, SelectAssignStmt, StmtList};
use pockettsql_types::collation::Name;

/// The errors of a name, a type, an aggregate or a number of columns. Every
/// other error can come from the state of the session, which the batch can
/// still change.
const COMPILE_ERRORS: &[i32] = &[
    107, 108, 109, 110, 116, 120, 121, 130, 144, 145, 147, 155, 157, 158, 162, 174, 189, 195, 205, 206, 207, 209, 213, 243, 257,
    264, 271, 306, 313, 330, 331, 332, 333, 334, 354, 355, 356, 402, 421, 425, 426, 529, 1013, 1015, 1033, 4104, 4418, 4420, 4421, 4108, 4109, 4187, 8101, 8102, 8116, 8117, 8120,
    8121, 8127, 8144, 8155, 8156, 8158, 8159, 1002, 1060, 6506, 10743, 10760, 16948,
    // A JSON text or path that is a constant.
    13607, 13608, 13609, 13623, 13624, 13625,
    // The columns of OPENJSON.
    2715, 13614, 13616, 13618,
    // A name of ISJSON.
    1023,
];

/// Errors of the plan of a statement. The server makes no plan where a name or
/// a type is wrong, nor for a module that it only creates.
const PLAN_ERRORS: &[i32] = &[4403, 4405, 4406, 4426, 4436, 4442, 8710, 8711];

/// Errors after which the server does not read the rest of the batch.
const LAST_ERRORS: &[i32] = &[334, 425, 426, 4187, 4403, 4405, 4406, 4426, 4436, 4442, 8710, 8711];

/// The server also names a variable whose type is not there.
fn of_variable(name: &str, error: SqlError) -> SqlError {
    if error.number != 2715 {
        return error;
    }
    error.followed_by(SqlError::new(2724, 0, 2, format!("Parameter or variable '{}{name}' has an invalid data type.", if name.is_empty() { "" } else { "@" })))
}

/// What the check of one batch or module knows and finds out.
pub(super) struct Compiled {
    /// The module is only created and does not run.
    created: bool,
    variables: HashMap<String, SqlType>,
    /// Parameters and variables so far.
    declared: usize,
    /// The schema of the module that is checked.
    schema: Option<Arc<str>>,
    /// A module that runs again can make its own temporary tables.
    temps: bool,
    /// The result depends on tables that only this session has.
    private: std::cell::Cell<bool>,
}

/// The texts without a compile error, for one state of the catalog.
#[derive(Default)]
pub(super) struct KnownTexts {
    epoch: u64,
    keys: HashSet<u64>,
}

/// Brings the variables of an outer check back.
struct Scope<'a>(&'a RefCell<Option<Compiled>>, Option<Compiled>);

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        *self.0.borrow_mut() = self.1.take();
    }
}

/// The procedures that EXEC names, also in branches that do not run.
fn called_procedures<'a>(statements: &'a StmtList, calls: &mut Vec<&'a pockettsql_parser::ObjectName>) {
    for stmt in statements.iter() {
        match stmt {
            Stmt::Exec(call) if !call.dynamic && call.name_variable.is_none() && call.at_server.is_none() => calls.push(&call.proc_name),
            Stmt::If { then_branch, else_branch, .. } => {
                called_procedures(then_branch, calls);
                if let Some(branch) = else_branch {
                    called_procedures(branch, calls);
                }
            }
            Stmt::While { body, .. } | Stmt::BeginEnd(body) => called_procedures(body, calls),
            Stmt::TryCatch { try_body, catch_body } => {
                called_procedures(try_body, calls);
                called_procedures(catch_body, calls);
            }
            _ => {}
        }
    }
}

impl Session {
    /// Check a text of the client. One statement reports the same error itself.
    pub(super) fn check_text(
        &self, sql: &str, statements: &StmtList, parameters: impl IntoIterator<Item = (String, SqlType)>,
    ) -> Result<(), SqlError> {
        let names_a_type = statements.iter().any(|stmt| matches!(stmt, Stmt::Declare(variables)
            if variables.iter().any(|v| v.table_type.is_some() || matches!(v.sql_type, SqlType::UserDefined(_)))));
        if !(has_several_statements(statements) || names_a_type) || self.parseonly || self.fmtonly {
            return Ok(());
        }
        self.check_once(sql, statements, parameters, true, None)
    }

    /// Check a procedure before its first statement. Its tables can have
    /// changed since its creation.
    pub(super) fn check_procedure(&self, definition: &str, procedure: &CreateProcedureStmt, called: &str) -> Result<(), SqlError> {
        self.check_once(definition, &procedure.body, parameter_types(&procedure.params), false, procedure.name.schema_name())
            .map_err(|error| error.within_module(&called.into()))
    }

    /// Check the body of a module that a statement creates.
    pub(super) fn check_new_module(&self, stmt: &Stmt) -> Result<(), SqlError> {
        let (name, body, parameters) = match stmt {
            Stmt::CreateProcedure(procedure) => (&procedure.name, &procedure.body, procedure.params.as_slice()),
            Stmt::CreateTrigger(trigger) => (&trigger.name, &trigger.body, [].as_slice()),
            Stmt::CreateFunction(function) => match &function.kind {
                FunctionKind::Scalar { body, .. } | FunctionKind::MultiStatementTable { body, .. } =>
                    (&function.name, body, function.params.as_slice()),
                FunctionKind::InlineTable { .. } => return Ok(()),
            },
            _ => return Ok(()),
        };
        let schema = match stmt {
            Stmt::CreateTrigger(trigger) => trigger.name.schema_name().or(trigger.table.schema_name()),
            _ => name.schema_name(),
        };
        let result = match stmt {
            Stmt::CreateFunction(CreateFunctionStmt { kind: FunctionKind::Scalar { return_type, .. }, .. }) => Some((0, return_type, None)),
            _ => None,
        };
        let unknown = parameters.iter().enumerate()
            .filter_map(|(i, p)| self.check_type_name(i + 1, &p.sql_type, p.table_type.as_ref()).map(|error| of_variable(&p.name, error)));
        // Nothing after an unknown type of the result is read.
        let result = result.and_then(|(at, ty, table)| self.check_type_name(at, ty, table)).map(|error| of_variable("", error));
        if let Some(error) = result.or_else(|| unknown.reduce(SqlError::followed_by)) {
            return Err(error.in_module(Some(name.table_name().into())));
        }
        if let Stmt::CreateFunction(CreateFunctionStmt { kind: FunctionKind::MultiStatementTable { return_var, columns, .. }, .. }) = stmt {
            let mut seen = std::collections::HashSet::new();
            for (i, column) in columns.iter().enumerate() {
                let error = if seen.insert(column.name.name_key()) {
                    self.check_type_name(i + 1, &column.sql_type, None).map(|error| SqlError { state: 6, ..error })
                } else {
                    Some(SqlError::new(2705, 16, 3, format!(
                        "Column names in each table must be unique. Column name '{}' in table '@{}' is specified more than once.",
                        column.name, return_var.trim_start_matches('@'))))
                };
                if let Some(error) = error {
                    return Err(error.in_module(Some(name.table_name().into())));
                }
            }
        }
        self.check_compiled(body, parameter_types(parameters), true, schema, true).map(drop)
            .map_err(|error| error.in_module(Some(name.table_name().into())))
    }

    /// A message for each EXEC of a new module whose procedure is not there.
    pub(super) fn missing_procedures(&self, stmt: &Stmt) -> Result<Vec<SqlError>, SqlError> {
        let (module, body) = match stmt {
            Stmt::CreateProcedure(procedure) => (&procedure.name, &procedure.body),
            Stmt::CreateTrigger(trigger) => (&trigger.name, &trigger.body),
            Stmt::CreateFunction(CreateFunctionStmt { name, kind: FunctionKind::Scalar { body, .. } | FunctionKind::MultiStatementTable { body, .. }, .. }) => (name, body),
            _ => return Ok(Vec::new()),
        };
        let mut calls = Vec::new();
        called_procedures(body, &mut calls);
        let mut messages = Vec::new();
        for name in calls {
            let called = name.table_name();
            let own = called.same_name(module.table_name())
                && name.schema_name().unwrap_or("dbo").same_name(module.schema_name().unwrap_or("dbo"));
            // The names of the system procedures are not in the catalog.
            let system = called.starts_with('#') || ["sp_", "xp_"].iter().any(|prefix| called.name_key().starts_with(prefix));
            if own || system || name.parts.len() > 3 {
                continue;
            }
            let there = match name.db_name().filter(|db| !db.is_empty() && !db.same_name(&self.current_db_cached)) {
                Some(database) => self.instance.resolve_database_name(database)?.is_some(),
                None => matches!(self.object_kind(name)?, Some(Kind::Procedure | Kind::Function | Kind::Synonym)),
            };
            if !there {
                messages.push(SqlError::new(2007, 0, 1, format!(
                    "The module '{}' depends on the missing object '{}'. The module will still be created; however, it cannot run successfully until the object exists.",
                    module.table_name(), name.parts.join("."))));
            }
        }
        Ok(messages)
    }

    /// The server names each CAST to a type that is not a system type.
    pub(super) fn every_unknown_type(&self, stmt: &Stmt, error: SqlError) -> SqlError {
        let one_query = matches!(stmt, Stmt::Select(_) | Stmt::SelectAssign(_) | Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_));
        if error.number != 243 || error.trailing_info.is_some() || !one_query {
            return error;
        }
        stmt.reads().types.into_iter().filter_map(|ty| pockettsql_binder::unknown_cast_type(ty, &self.conn))
            .reduce(SqlError::followed_by).unwrap_or(error)
    }

    /// The server counts the columns up to the one whose type is not there.
    pub(super) fn place_unknown_type(&self, stmt: &Stmt, mut error: SqlError) -> SqlError {
        let Some((problem, rest)) = ["Cannot find data type ", "Cannot specify a column width on data type "].into_iter()
            .filter(|_| matches!(error.number, 2715 | 2716))
            .find_map(|problem| Some((problem, error.message.strip_prefix("Column, parameter, or variable: ")?.strip_prefix(problem)?)))
            else { return error };
        let wrong = |column: &ColumnDef| matches!(&column.sql_type, SqlType::UserDefined(name) if rest.strip_suffix('.') == Some(pockettsql_types::without_size(name)));
        let place = match stmt {
            Stmt::CreateTable(table) => table.columns.iter().position(wrong),
            Stmt::CreateTypeTable { columns, .. } | Stmt::DeclareTable { columns, .. } => columns.iter().position(wrong),
            Stmt::AlterTable(change) => {
                let Ok(Some(table)) = pockettsql_catalog::find_table(
                    &self.conn, change.name.schema_name().unwrap_or("dbo"), change.name.table_name()) else { return error };
                let mut added = table.columns.len();
                change.actions.iter().find_map(|action| match action {
                    AlterTableAction::AddColumn(column) => {
                        added += 1;
                        wrong(column).then_some(added - 1)
                    }
                    AlterTableAction::AlterColumn(column) if wrong(column) =>
                        table.columns.iter().position(|c| c.name.same_name(&column.name)),
                    _ => None,
                })
            }
            _ => None,
        };
        if let Some(place) = place {
            error.message = format!("Column, parameter, or variable #{}: {problem}{rest}", place + 1);
        }
        error
    }

    /// The error for a type that is not there.
    fn check_type_name(&self, at: usize, ty: &SqlType, table: Option<&ObjectName>) -> Option<SqlError> {
        let written = match (ty, table) {
            (_, Some(name)) => name.display(),
            (SqlType::UserDefined(name), None) => name.to_string(),
            _ => return None,
        };
        let sized = written.ends_with('(');
        let written = pockettsql_types::without_size(&written).to_owned();
        let ty = &SqlType::UserDefined(Box::new(written.clone()));
        let (schema, name) = match table {
            Some(name) => (name.schema_name().unwrap_or("dbo"), name.table_name()),
            None => written.split_once('.').unwrap_or(("dbo", &written)),
        };
        let known = table.is_none() && !matches!(pockettsql_catalog::schema::user_type(&self.conn, ty), Ok(None))
            || !matches!(find_alias_type(&self.conn, schema, name), Ok(None))
            || !matches!(find_table_type(&self.conn, schema, name), Ok(None));
        if known && sized {
            return Some(SqlError::new(2716, 16, 3, format!(
                "Column, parameter, or variable #{at}: Cannot specify a column width on data type {written}.")));
        }
        (!known).then(|| SqlError::new(2715, 16, 3, format!(
            "Column, parameter, or variable #{at}: Cannot find data type {written}.")))
    }

    fn check_once(
        &self, text: &str, statements: &StmtList, parameters: impl IntoIterator<Item = (String, SqlType)>, temps: bool,
        schema: Option<&str>,
    ) -> Result<(), SqlError> {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::hash::DefaultHasher::new();
        (text, self.current_db_cached.as_str(), temps).hash(&mut hasher);
        let key = hasher.finish();
        let epoch = self.parse_cache.epoch();
        {
            let mut known = self.known_texts.borrow_mut();
            if known.epoch != epoch || known.keys.len() >= 4096 {
                *known = KnownTexts { epoch, keys: HashSet::new() };
            } else if known.keys.contains(&key) {
                return Ok(());
            }
        }
        if !self.check_compiled(statements, parameters, temps, schema, false)? {
            self.known_texts.borrow_mut().keys.insert(key);
        }
        Ok(())
    }

    /// Check the names in the statements of a batch or a module. Returns true
    /// where the result depends on temporary tables.
    fn check_compiled(
        &self, statements: &StmtList, parameters: impl IntoIterator<Item = (String, SqlType)>, temps: bool,
        schema: Option<&str>, created: bool,
    ) -> Result<bool, SqlError> {
        // A log only has statements that ran.
        if self.archiving_suppressed && self.replication_suppressed {
            return Ok(false);
        }
        let mut variables = HashMap::new();
        let mut declared = 0;
        for (name, ty) in parameters {
            declared += 1;
            if let Ok((ty, _)) = resolve_sql_type_alias(&self.conn, &ty) {
                variables.insert(name.trim_start_matches('@').name_key(), ty);
            }
        }
        let compiled = Compiled { created, variables, declared, schema: schema.map(Arc::from), temps, private: std::cell::Cell::new(false) };
        let _scope = Scope(&self.compiled, self.compiled.replace(Some(compiled)));
        let mut errors = Vec::new();
        self.check_statements(statements, &mut errors);
        let mut errors = errors.into_iter().rev();
        let Some(last) = errors.next() else {
            return Ok(self.compiled.borrow().as_ref().is_some_and(|c| c.private.get()));
        };
        Err(errors.fold(last, |next, error| error.followed_by(next)))
    }

    /// Run `body` under a temporary `Compiled` scope initialized with scalar UDF
    /// parameters, for the Froid scalar UDF inlining pre-pass.
    pub(super) fn with_froid_scope<T>(
        &self,
        params: &[ProcParam],
        schema: &str,
        body: impl FnOnce() -> T,
    ) -> T {
        let mut variables = HashMap::new();
        let mut declared = 0;
        for (name, ty) in parameter_types(params) {
            declared += 1;
            if let Ok((ty, _)) = resolve_sql_type_alias(&self.conn, &ty) {
                variables.insert(name.trim_start_matches('@').name_key(), ty);
            }
        }
        let compiled = Compiled {
            created: false,
            variables,
            declared,
            schema: Some(Arc::from(schema)),
            temps: false,
            private: std::cell::Cell::new(false),
        };
        let _scope = Scope(&self.compiled, self.compiled.replace(Some(compiled)));
        body()
    }

    /// Register a local `DECLARE` variable inside the active Froid `Compiled` scope.
    pub(super) fn froid_register_var(&self, name: &str, ty: &SqlType) {
        if let Ok((resolved, _)) = resolve_sql_type_alias(&self.conn, ty)
            && let Some(compiled) = self.compiled.borrow_mut().as_mut()
        {
            compiled
                .variables
                .insert(name.trim_start_matches('@').name_key(), resolved);
        }
    }

    /// Bind a query inside a Froid scalar UDF body without swallowing missing
    /// table/column errors.
    pub(super) fn bind_query_for_froid(
        &self,
        select: &SelectStmt,
    ) -> Result<pockettsql_binder::BoundQuery, SqlError> {
        self.bind_query(select)
    }

    /// The variables of the batch that is checked have a type and no value.
    pub(super) fn compiled_variable(&self, name: &str) -> Option<Option<(SqlType, SqlValue)>> {
        self.compiled.borrow().as_ref().map(|c| c.variables.get(name).map(|ty| (ty.clone(), SqlValue::Null)))
    }

    /// Returns false where the rest of the batch uses another database.
    fn check_statements(&self, statements: &StmtList, errors: &mut Vec<SqlError>) -> bool {
        for (i, stmt) in statements.iter().enumerate() {
            let start = errors.len();
            let schema = self.compiled.borrow().as_ref().and_then(|c| c.schema.clone());
            let own = match &self.user_schema {
                // An error comes when the statement runs.
                Some((name, exists)) if schema.is_none() =>
                    pockettsql_binder::binder::user_statement(stmt, name, *exists, &self.conn, self).ok(),
                _ => pockettsql_binder::binder::module_statement(stmt, schema.as_deref(), &self.conn, self),
            };
            let stmt = own.as_ref().unwrap_or(stmt);
            let same_database = match stmt {
                Stmt::UseDatabase { .. } => return false,
                Stmt::If { condition, then_branch, else_branch } => {
                    self.check(stmt, || self.bind_scalar_expression(condition).map(drop), errors);
                    self.locate_errors(statements, i, &mut errors[start..]);
                    self.check_statements(then_branch, errors)
                        && else_branch.as_ref().is_none_or(|list| self.check_statements(list, errors))
                }
                Stmt::While { condition, body } => {
                    self.check(stmt, || self.bind_scalar_expression(condition).map(drop), errors);
                    self.locate_errors(statements, i, &mut errors[start..]);
                    self.check_statements(body, errors)
                }
                Stmt::BeginEnd(body) => self.check_statements(body, errors),
                Stmt::TryCatch { try_body, catch_body } =>
                    self.check_statements(try_body, errors) && self.check_statements(catch_body, errors),
                Stmt::Declare(variables) => {
                    for variable in variables {
                        let at = self.compiled.borrow_mut().as_mut().map_or(0, |compiled| {
                            compiled.declared += 1;
                            compiled.declared
                        });
                        errors.extend(self.check_type_name(at, &variable.sql_type, variable.table_type.as_ref())
                            .map(|error| of_variable(&variable.name, error)));
                        if let Some(value) = &variable.init {
                            self.check(stmt, || {
                                let bound = self.bind_scalar_expression(value)?;
                                match resolve_sql_type_alias(&self.conn, &variable.sql_type) {
                                    Ok((ty, _)) if variable.table_type.is_none() => bound.columns[0].sql_type.validate_assignment_pair(&ty),
                                    _ => Ok(()),
                                }
                            }, errors);
                        }
                        if variable.table_type.is_none()
                            && let Ok((ty, _)) = resolve_sql_type_alias(&self.conn, &variable.sql_type)
                            && let Some(compiled) = self.compiled.borrow_mut().as_mut()
                        {
                            compiled.variables.insert(variable.name.trim_start_matches('@').name_key(), ty);
                        }
                    }
                    true
                }
                _ => {
                    if let Stmt::Insert(InsertStmt { table, written: Some(written), .. }) = stmt {
                        self.check(&written.stmt, || self.bind_statement(&written.stmt).and_then(|()| self.check_output(&written.stmt, false)), errors);
                        if errors.len() == start && let Err(error) = self.check_nested_target(table) {
                            errors.push(error);
                        }
                    }
                    self.check(stmt, || self.bind_statement(stmt).and_then(|()| self.check_output(stmt, true)), errors);
                    true
                }
            };
            self.locate_errors(statements, i, &mut errors[start..]);
            if !same_database {
                return false;
            }
        }
        true
    }

    fn locate_errors(&self, statements: &StmtList, at: usize, errors: &mut [SqlError]) {
        if let Some(line) = statements.line(at) {
            errors.iter_mut().for_each(|error| error.locate(line, None));
        }
    }

    /// Bind a statement when all its tables exist.
    fn check(&self, stmt: &Stmt, bind: impl FnOnce() -> Result<(), SqlError>, errors: &mut Vec<SqlError>) {
        if errors.iter().any(|error| LAST_ERRORS.contains(&error.number)) {
            return;
        }
        let reads = stmt.reads();
        if reads.scopes.iter().flat_map(|scope| &scope.tables).all(|table| self.resolves(table.name))
            && let Err(mut error) = bind()
            // The columns of an UPDATE or INSERT already show that a view has two tables.
            && if PLAN_ERRORS.contains(&error.number) && (error.number != 4405 || matches!(stmt, Stmt::Delete(_))) {
                errors.is_empty() && self.compiled.borrow().as_ref().is_some_and(|compiled| !compiled.created)
            } else {
                // The number of values is only compared while nothing is wrong.
                (COMPILE_ERRORS.contains(&error.number) || error.number == 4405) && (error.number != 213 || errors.is_empty())
            }
        {
            self.adapt_to_version(&mut error);
            errors.push(self.every_unknown_type(stmt, error));
        }
    }

    /// Whether the table is there before the batch runs. Another database
    /// stays closed until a statement needs it. The catalog views here can
    /// have fewer columns than those of the server, so they wait as well.
    fn resolves(&self, name: &ObjectName) -> bool {
        let table = name.table_name();
        if table.starts_with('#') {
            let compiled = self.compiled.borrow();
            let Some(compiled) = compiled.as_ref() else { return false };
            compiled.private.set(true);
            if table.starts_with("##") && self.public_global(table).is_ok_and(|found| found.is_some()) {
                return true;
            }
            return compiled.temps && self.find_temp_table(table).is_some();
        }
        !table.starts_with('@')
            && name.db_name().is_none_or(|db| db.is_empty() || db.same_name(&self.current_db_cached))
            && matches!(self.object_kind(name), Ok(Some(Kind::Table | Kind::View | Kind::Synonym)))
    }

    /// Only the storage engine knows whether a built-in function exists.
    fn bind_query(&self, select: &SelectStmt) -> Result<pockettsql_binder::BoundQuery, SqlError> {
        let bound = bind_select(select, &self.conn, self)?;
        self.conn.prepare(&bound.sql).map(drop).map_err(|e| self.map_sqlite_err(e))?;
        Ok(bound)
    }

    fn check_assignment(&self, name: &str, source: &SqlType) -> Result<(), SqlError> {
        match self.compiled_variable(&name.trim_start_matches('@').name_key()).flatten() {
            Some((ty, _)) => source.validate_assignment_pair(&ty),
            None => Ok(()),
        }
    }

    fn bind_statement(&self, stmt: &Stmt) -> Result<(), SqlError> {
        match stmt {
            Stmt::Select(select) => self.bind_query(select).map(drop),
            Stmt::SelectAssign(assign) => {
                let bound = self.bind_query(&assigned_select(assign))?;
                assign.assignments.iter().zip(&bound.columns)
                    .try_for_each(|((name, _), column)| self.check_assignment(name, &column.sql_type))
            }
            Stmt::DeclareCursor { cursor, .. } => bind_select(&cursor.query, &self.conn, self).map(drop),
            Stmt::SetVar { name, value } => self.check_assignment(name, &self.bind_scalar_expression(value)?.columns[0].sql_type),
            Stmt::FetchCursor { name, is_var: true, .. } if self.compiled_variable(&name.name_key()).flatten().is_some() =>
                Err(SqlError::new(16948, 16, 4, format!(
                    "The variable '@{name}' is not a cursor variable, but it is used in a place where a cursor variable is expected."))),
            Stmt::Return(Some(value)) => self.bind_scalar_expression(value).map(drop),
            Stmt::Insert(insert) if !matches!(insert.source, InsertSource::Exec(_)) && self.resolves(&insert.table) => {
                if self.resolve_instead_of_target(&insert.table, TriggerEvent::Insert)?.is_some() {
                    return Ok(());
                }
                let through = self.insert_through(insert)?;
                bind_insert(through.as_ref().map_or(insert, |t| &t.stmt), &self.conn, self).map(drop)
            }
            Stmt::Update(UpdateStmt { target, .. }) if self.resolve_instead_of_target(target, TriggerEvent::Update)?.is_some() => Ok(()),
            Stmt::Delete(DeleteStmt { target, .. }) if self.resolve_instead_of_target(target, TriggerEvent::Delete)?.is_some() => Ok(()),
            Stmt::Update(update) => self.update_plan_sql(update).map(drop),
            Stmt::Delete(delete) => self.delete_plan_sql(delete).map(drop),
            Stmt::Merge(merge) => merged_rows(merge).iter()
                .try_for_each(|query| bind_select(query, &self.conn, self).map(drop)),
            _ => Ok(()),
        }
    }
}

fn parameter_types(parameters: &[ProcParam]) -> impl Iterator<Item = (String, SqlType)> {
    parameters.iter().filter(|p| p.table_type.is_none() && !p.is_cursor).map(|p| (p.name.clone(), p.sql_type.clone()))
}

/// Whether statements can run before one with an error, or the statement
/// itself does not look at every type before it reads rows.
fn has_several_statements(statements: &StmtList) -> bool {
    match statements.first() {
        _ if statements.len() > 1 => true,
        Some(Stmt::SelectAssign(_) | Stmt::Merge(_) | Stmt::If { .. } | Stmt::While { .. } | Stmt::BeginEnd(_) | Stmt::TryCatch { .. }) => true,
        _ => false,
    }
}

impl Session {
    /// The lists of OUTPUT. Rows cannot go to the client if the table has a trigger.
    fn check_output(&self, stmt: &Stmt, to_client: bool) -> Result<(), SqlError> {
        let (output, target, events) = match stmt {
            Stmt::Insert(i) => (&i.output, &i.table, vec![TriggerEvent::Insert]),
            Stmt::Update(u) => (&u.output, &u.target, vec![TriggerEvent::Update]),
            Stmt::Delete(d) => (&d.output, &d.target, vec![TriggerEvent::Delete]),
            Stmt::Merge(m) => (&m.output, &m.target, crate::merge::action_events(m)),
            _ => return Ok(()),
        };
        let Some(out) = output else { return Ok(()) };
        if target.table_name().starts_with(['#', '@']) || target.db_name().is_some() { return Ok(()) }
        let Some(table) = self.find_table_cached(target.schema_name().unwrap_or("dbo"), target.table_name())? else { return Ok(()) };
        let reads_target = match stmt {
            Stmt::Insert(_) => true,
            Stmt::Update(u) => u.from.is_empty() && u.ctes.is_empty(),
            Stmt::Delete(d) => d.from.is_empty() && d.ctes.is_empty(),
            _ => false,
        };
        if reads_target {
            for items in [&out.items, &out.client] {
                let list = pockettsql_parser::OutputClause { items: items.clone(), into_table: None, client: Vec::new() };
                if !items.is_empty() {
                    crate::transition_output::TransitionOutput::bind(self, &list, &table, None, events.first().copied(), None, None)?;
                }
            }
        }
        if to_client && (out.into_table.is_none() || !out.client.is_empty()) {
            let alias = match stmt { Stmt::Merge(m) => m.target_alias.clone(), _ => None };
            self.merge_trigger_events(&table, events, true, &alias.unwrap_or_else(|| target.display()))?;
        }
        Ok(())
    }
}

/// Queries that read the columns and expressions of a MERGE. Each clause sees
/// the target, the source or both.
fn merged_rows(merge: &MergeStmt) -> [SelectStmt; 3] {
    let qualifier = merge.target_alias.clone().unwrap_or_else(|| merge.target.table_name().to_owned());
    let column = |name: &String| Expr::CompoundIdent(vec![qualifier.clone(), name.clone()]);
    let one = || Expr::Int("1".into());
    let tested = |condition: &Expr| Expr::Case {
        operand: None, when_clauses: vec![(condition.clone(), one())], else_clause: None,
    };
    let (mut both, mut of_target, mut of_source) = (vec![one()], vec![one()], vec![one()]);
    for clause in &merge.when_clauses {
        let (read, condition, action) = match clause {
            MergeWhen::Matched { condition, action } => (&mut both, condition, Some(action)),
            MergeWhen::NotMatchedBySource { condition, action } => (&mut of_target, condition, Some(action)),
            MergeWhen::NotMatchedByTarget { condition, columns, values } => {
                of_target.extend(columns.iter().map(column));
                of_source.extend(values.iter().cloned());
                (&mut of_source, condition, None)
            }
        };
        read.extend(condition.iter().map(tested));
        if let Some(MergeMatchedAction::Update(sets)) = action {
            read.extend(sets.iter().flat_map(|(name, value)| [column(name), value.clone()]));
        }
    }
    let target = TableFactor::Table {
        name: merge.target.clone(), system_time: None, tablesample: None, hints: Vec::new(), alias: merge.target_alias.clone(),
    };
    let source = Join { join_type: JoinType::Inner, hint: None, right: merge.source.clone(), on: Some(merge.on.clone()) };
    let query = |read: Vec<Expr>, factor: TableFactor, joins: Vec<Join>| assigned_select(&SelectAssignStmt {
        ctes: merge.ctes.clone(),
        distinct: false,
        top: None,
        assignments: read.into_iter().filter(|e| !matches!(e, Expr::Default)).map(|e| (String::new(), e)).collect(),
        from: vec![TableRef { factor, joins }],
        where_clause: None,
        group_by: Vec::new(),
        group_by_sets: None,
        having: None,
        order_by: Vec::new(),
        offset: None,
        fetch: None,
        max_recursion: merge.max_recursion,
    });
    [query(both, target.clone(), vec![source]), query(of_target, target, Vec::new()), query(of_source, merge.source.clone(), Vec::new())]
}

/// The query of `SELECT @a = …`.
pub(super) fn assigned_select(assign: &SelectAssignStmt) -> SelectStmt {
    SelectStmt {
        ctes: assign.ctes.clone(),
        xml_namespaces: Vec::new(),
        body: SetExpr::Query(QuerySpec {
            distinct: assign.distinct,
            top: assign.top.clone(),
            projection: assign.assignments.iter()
                .map(|(_, e)| SelectItem::Expr { expr: e.clone(), alias: None }).collect(),
            into: None,
            from: assign.from.clone(),
            where_clause: assign.where_clause.clone(),
            group_by: assign.group_by.clone(),
            group_by_sets: assign.group_by_sets.clone(),
            group_all: false,
            having: assign.having.clone(),
            window_defs: Vec::new(),
        }),
        order_by: assign.order_by.clone(),
        offset: assign.offset.clone(),
        fetch: assign.fetch.clone(),
        for_json: None,
        for_xml: None,
        max_recursion: assign.max_recursion,
        query_hints: Default::default(),
    }
}
