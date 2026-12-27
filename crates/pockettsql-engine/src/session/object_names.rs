//! The names in a DDL statement, checked before it changes anything.
//!
//! Tables, modules, synonyms and sequences share one namespace in a schema.
//! The numbers, states and spellings are measurements of SQL Server 2022: some
//! errors repeat the name as written, others only its last part.
use pockettsql_types::collation::Name;
use super::*;
use pockettsql_binder::ddl::is_columnstore;
use pockettsql_parser::{AlterTableAction, IndexKind, ModuleWrite};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Table,
    View,
    Procedure,
    Function,
    Trigger,
    Synonym,
    Sequence,
    Default,
    Rule,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Kind::Table => "table",
            Kind::View => "view",
            Kind::Procedure => "procedure",
            Kind::Function => "function",
            Kind::Trigger => "trigger",
            Kind::Synonym => "synonym",
            Kind::Sequence => "sequence",
            Kind::Default => "default",
            Kind::Rule => "rule",
        }
    }
}

fn missing(number: i32, state: u8, name: &str) -> SqlError {
    SqlError::new(number, 16, state, format!(
        "Cannot find the object \"{name}\" because it does not exist or you do not have permissions."))
}

fn cannot_drop(state: u8, word: &str, name: &str) -> SqlError {
    SqlError::new(3701, 11, state, format!(
        "Cannot drop the {word} '{name}', because it does not exist or you do not have permission."))
}

fn unique_columns<'a>(names: impl Iterator<Item = &'a str>, table: &str) -> Result<(), SqlError> {
    let mut seen = HashSet::new();
    for name in names {
        if !seen.insert(name.name_key()) {
            return Err(duplicate_column(3, name, table));
        }
    }
    Ok(())
}

fn duplicate_column(state: u8, column: &str, table: &str) -> SqlError {
    SqlError::new(2705, 16, state, format!(
        "Column names in each table must be unique. Column name '{column}' in table '{table}' is specified more than once."))
}

impl Session {
    pub(super) fn object_kind(&self, name: &ObjectName) -> Result<Option<Kind>, SqlError> {
        let found: Option<String> = self.conn.prepare_cached(
            "SELECT o.kind FROM (
                 SELECT 'U' AS kind, schema_id, name FROM __sys_tables
                 UNION ALL SELECT object_type, schema_id, name FROM __sys_modules
                 UNION ALL SELECT 'SN', schema_id, name FROM __sys_synonyms
                 UNION ALL SELECT 'SO', schema_id, name FROM __sys_sequences) o
             JOIN __sys_schemas s ON s.schema_id = o.schema_id
             WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
               AND o.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1")
            .and_then(|mut stmt| stmt.query_row(
                params![name.schema_name().filter(|schema| !schema.is_empty()).unwrap_or("dbo"), name.table_name()], |row| row.get(0)).optional())
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok(found.map(|kind| match kind.trim() {
            "U" => Kind::Table,
            "V" => Kind::View,
            "P" => Kind::Procedure,
            "TR" => Kind::Trigger,
            "SN" => Kind::Synonym,
            "SO" => Kind::Sequence,
            "D" => Kind::Default,
            "R" => Kind::Rule,
            _ => Kind::Function,
        }))
    }

    pub(crate) fn object_exists(&self, name: &ObjectName) -> Result<bool, SqlError> {
        Ok(self.object_kind(name)?.is_some())
    }

    /// Why EXEC cannot run a name that is no procedure.
    pub(super) fn uncallable(&self, called: &str) -> Result<Option<SqlError>, SqlError> {
        let name = ObjectName::from(called.split('.').map(|part| part.trim_matches(['[', ']']).to_owned()).collect::<Vec<_>>());
        if let Some(db) = name.db_name().filter(|db| !db.is_empty())
            && !self.instance.list_databases()?.iter().any(|(_, known, ..)| known.same_name(db))
        {
            return Ok(Some(SqlError::new(911, 16, 4, format!(
                "Database '{db}' does not exist. Make sure that the name is entered correctly."))));
        }
        Ok(match self.object_kind(&name)? {
            None | Some(Kind::Procedure) => None,
            Some(Kind::Synonym) => {
                let target = self.resolve_synonym_obj(&name)?.map_or_else(|| name.display(), |target| target.display());
                Some(SqlError::new(2812, 16, 62, format!("Could not find stored procedure '{target}'.")))
            }
            Some(kind) => {
                let bare = name.table_name();
                let word = if kind == Kind::Function { "table valued function" } else { kind.word() };
                Some(SqlError::new(2809, 16, 1, format!(
                    "The request for procedure '{bare}' failed because '{bare}' is a {word} object.")))
            }
        })
    }

    /// Some errors have another state or text in SQL Server 2025.
    pub(super) fn adapt_to_version(&self, error: &mut SqlError) {
        let latest = self.instance.sql_version() == pockettsql_types::SqlServerVersion::Sql2025;
        match (error.number, error.state) {
            (208, 3) if latest => error.state = 224,
            // The binder gives a missing sequence the state of the latest version.
            (208, 211) if !latest => error.state = 1,
            (1911, _) if latest => {
                error.message = error.message.replace("target table or view.", "target table, index or view.");
            }
            _ => {}
        }
    }

    /// Errors that stop a client text before its first statement.
    pub(super) fn check_batch(&self, batch: &pockettsql_parser::Batch) -> Result<(), SqlError> {
        pockettsql_binder::ddl::check_batch(&batch.statements, &|name| self.write_target_exists(name))
            .map_err(|mut error| {
                self.adapt_to_version(&mut error);
                error
            })
    }

    /// Error 208 has state 3 when the name belongs to an object without rows.
    pub(super) fn mark_wrong_kind(&self, error: &mut SqlError) {
        if (error.number, error.state) == (208, 1)
            && let Some(name) = error.message.strip_prefix("Invalid object name '").and_then(|m| m.strip_suffix("'."))
            && let Ok(name) = pockettsql_parser::parse_object_name(name)
            && let Ok(Some(kind @ (Kind::Procedure | Kind::Function | Kind::Sequence | Kind::Trigger | Kind::Default | Kind::Rule))) = self.object_kind(&name)
        {
            let function = |ty| find_module(&self.conn, name.schema_name().unwrap_or("dbo"), name.table_name(), Some(ty));
            if kind == Kind::Function && ["IF", "TF"].into_iter().any(|ty| matches!(function(ty), Ok(Some(_)))) {
                error.number = 216;
                error.state = 1;
                error.message = format!("Parameters were not supplied for the function '{}'.", name.display());
                return;
            }
            error.state = 3;
        }
    }

    /// A type stays while a column, a parameter or a result of a module has it.
    pub(super) fn check_type_is_unused(&self, dropped: &ObjectName) -> Result<(), SqlError> {
        let (schema, name) = (dropped.schema_name().unwrap_or("dbo"), dropped.table_name());
        let failed = |e: rusqlite::Error| self.map_sqlite_err(e);
        let id = find_alias_type(&self.conn, schema, name)?.map(|ty| ty.user_type_id);
        // The object with the lowest id is named.
        let mut found: Option<(i64, String)> = self.conn.query_row(
            "SELECT o.object_id, o.name FROM (
                 SELECT t.object_id, t.name FROM __sys_columns c
                 JOIN (SELECT object_id, name FROM __sys_tables UNION ALL
                       SELECT object_id, name FROM __sys_modules WHERE object_type = 'TF') t ON t.object_id = c.object_id
                 WHERE c.user_type_id = ?1
                 UNION ALL
                 SELECT sq.object_id, sq.name FROM __sys_sequences sq
                 WHERE sq.user_type_id = ?1
             ) o ORDER BY o.object_id LIMIT 1",
            [id], |row| Ok((row.get(0)?, row.get(1)?))).optional().map_err(failed)?;
        let mut modules = self.conn.prepare_cached(
            "SELECT m.object_id, m.name, m.definition FROM __sys_modules m
             WHERE m.object_type IN ('P', 'FN', 'IF', 'TF') AND instr(LOWER(m.definition), LOWER(?1)) > 0 ORDER BY m.object_id")
            .map_err(failed)?;
        let modules = modules.query_map([name], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)))
            .and_then(Iterator::collect::<Result<Vec<_>, _>>).map_err(failed)?;
        let is_type = |ty: &ObjectName| ty.table_name().same_name(name) && ty.schema_name().unwrap_or("dbo").same_name(schema);
        let is_alias = |ty: &SqlType| matches!(ty, SqlType::UserDefined(text)
            if pockettsql_parser::parse_object_name(text).is_ok_and(|ty| is_type(&ty)));
        for (id, module, definition) in modules {
            if found.as_ref().is_some_and(|(first, _)| *first < id) {
                break;
            }
            let Ok(batch) = pockettsql_parser::parse_batch(&definition) else { continue };
            let (params, result) = match batch.statements.first() {
                Some(Stmt::CreateProcedure(p)) => (&p.params, None),
                Some(Stmt::CreateFunction(f)) => (&f.params, match &f.kind {
                    pockettsql_parser::FunctionKind::Scalar { return_type, .. } => Some(return_type),
                    _ => None,
                }),
                _ => continue,
            };
            if result.is_some_and(is_alias)
                || params.iter().any(|p| p.table_type.as_ref().is_some_and(is_type) || is_alias(&p.sql_type))
            {
                found = Some((id, module));
                break;
            }
        }
        found.map_or(Ok(()), |(_, user)| Err(SqlError::new(3732, 16, 1, format!(
            "Cannot drop type '{}' because it is being referenced by object '{user}'. There may be other objects that reference this type.",
            dropped.display()))))
    }

    fn require_schema(&self, name: &ObjectName) -> Result<(), SqlError> {
        let Some(schema) = name.schema_name().filter(|schema| !schema.is_empty()) else { return Ok(()) };
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM __sys_schemas WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS)",
            params![schema], |row| row.get(0)).map_err(|e| self.map_sqlite_err(e))?;
        let system = ["sys", "information_schema"].iter().any(|s| s.same_name(schema));
        if !system && (exists || ["dbo", "guest"].iter().any(|s| s.same_name(schema))) {
            return Ok(());
        }
        Err(SqlError::new(2760, 16, 1, format!(
            "The specified schema name \"{schema}\" either does not exist or you do not have permission to use it.")))
    }

    fn require_free_name(&self, name: &ObjectName, state: u8, shown: &str) -> Result<(), SqlError> {
        self.require_schema(name)?;
        if self.object_kind(name)?.is_none() {
            return Ok(());
        }
        let mut error = SqlError::object_already_exists(shown);
        error.state = state;
        Err(error)
    }

    /// A parameter is READONLY exactly when its type is a table type.
    fn check_read_only(&self, params: &[pockettsql_parser::ProcParam]) -> Result<(), SqlError> {
        for param in params {
            let declared = match &param.table_type {
                Some(name) => find_table_type(&self.conn, name.schema_name().unwrap_or("dbo"), name.table_name())?.is_some(),
                None => false,
            };
            let is_table = declared || self.table_type_name(&param.sql_type)?.is_some();
            let name = param.name.trim_start_matches('@');
            if is_table && !param.is_readonly {
                return Err(SqlError::new(352, 15, 1, format!(
                    "The table-valued parameter \"@{name}\" must be declared with the READONLY option.")));
            }
            if param.is_readonly && !is_table && param.table_type.is_none() && !matches!(param.sql_type, SqlType::UserDefined(_)) {
                return Err(SqlError::new(346, 15, 1, format!(
                    "The parameter \"@{name}\" can not be declared READONLY since it is not a table-valued parameter.")));
            }
        }
        Ok(())
    }

    fn check_module(&self, name: &ObjectName, kind: Kind, write: ModuleWrite) -> Result<(), SqlError> {
        let state = if kind == Kind::Trigger { 2 } else { 3 };
        if write == ModuleWrite::Create {
            return self.require_free_name(name, state, name.table_name());
        }
        if write == ModuleWrite::CreateOrAlter {
            self.require_schema(name)?;
        }
        match self.object_kind(name)? {
            Some(found) if found == kind => match self.referencing(kind, name)? {
                Some(user) => Err(SqlError::new(3729, 16, 3, format!(
                    "Cannot ALTER '{}' because it is being referenced by object '{user}'.", name.display()))),
                None => Ok(()),
            },
            Some(_) => Err(SqlError::new(2010, 16, 1, format!(
                "Cannot perform alter on '{}' because it is an incompatible object type.", name.display()))),
            None if write == ModuleWrite::Alter => {
                let mut error = SqlError::invalid_object(&name.display());
                error.state = 6;
                Err(error)
            }
            None => Ok(()),
        }
    }

    /// The table or constraint whose definition calls the function.
    /// The object that keeps this one from being dropped or altered.
    fn referencing(&self, kind: Kind, name: &ObjectName) -> Result<Option<String>, SqlError> {
        match self.function_user(kind, name)? {
            Some(user) => Ok(Some(user)),
            None => self.bound_user(kind, name),
        }
    }

    fn function_user(&self, kind: Kind, name: &ObjectName) -> Result<Option<String>, SqlError> {
        if kind != Kind::Function {
            return Ok(None);
        }
        self.definition_calling(name.schema_name().unwrap_or("dbo"), name.table_name())
    }

    pub(super) fn definition_calling(&self, schema: &str, function: &str) -> Result<Option<String>, SqlError> {
        let mut statement = self.conn.prepare(
            "SELECT t.name, c.computed_definition FROM __sys_columns c JOIN __sys_tables t ON t.object_id=c.object_id
                 WHERE instr(c.computed_definition, '.')
             UNION ALL SELECT name, tsql_definition FROM __sys_check_constraints WHERE instr(tsql_definition, '.')
             UNION ALL SELECT default_constraint_name, default_definition FROM __sys_columns
                 WHERE default_constraint_name IS NOT NULL AND instr(default_definition, '.')")
            .map_err(|e| self.map_sqlite_err(e))?;
        let definitions = statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .and_then(Iterator::collect::<Result<Vec<_>, _>>).map_err(|e| self.map_sqlite_err(e))?;
        Ok(definitions.into_iter().find(|(_, definition)| {
            pockettsql_parser::definition::called_functions(definition).iter()
                .any(|(s, f)| s.same_name(schema) && f.same_name(function))
        }).map(|(user, _)| user))
    }

    pub(super) fn check_drop(&self, name: &ObjectName, kind: Kind, if_exists: bool) -> Result<(), SqlError> {
        if name.table_name().starts_with('#') {
            return Ok(());
        }
        let shown = name.display();
        match self.object_kind(name)? {
            Some(found) if found == kind => match self.referencing(kind, name)? {
                Some(user) => Err(SqlError::new(3729, 16, 1, format!(
                    "Cannot DROP {} '{shown}' because it is being referenced by object '{user}'.", kind.word().to_uppercase()))),
                None => Ok(()),
            },
            Some(found) => {
                let (wanted, found) = (kind.word(), found.word());
                Err(SqlError::new(3705, 16, 1, format!(
                    "Cannot use DROP {} with '{shown}' because '{shown}' is a {found}. Use DROP {}.",
                    wanted.to_uppercase(), found.to_uppercase())))
            }
            None if if_exists => Ok(()),
            None => Err(cannot_drop(5, kind.word(), &shown)),
        }
    }

    /// The kind of an existing target. Temporary tables have their own store.
    fn target_kind(&self, name: &ObjectName) -> Result<Option<Kind>, SqlError> {
        if name.table_name().starts_with(['#', '@']) {
            return Ok(self.resolve_user_table(name).is_ok().then_some(Kind::Table));
        }
        self.object_kind(name)
    }

    fn check_new_index(&self, index: &pockettsql_parser::CreateIndexStmt) -> Result<(), SqlError> {
        // Global temporary tables live in another database.
        if index.table.table_name().starts_with("##") {
            return Ok(());
        }
        let shown = index.table.display();
        let xml = matches!(index.kind, IndexKind::PrimaryXml | IndexKind::SecondaryXml { .. });
        match self.target_kind(&index.table)? {
            None => return Err(missing(1088, if xml { 201 } else { 12 }, &shown)),
            Some(Kind::Table) => {}
            Some(Kind::View) => {
                let view = self.find_module_cached(index.table.schema_name().unwrap_or("dbo"), index.table.table_name(), Some("V"))?;
                if view.is_some_and(|view| pockettsql_parser::definition::has_option(&view.definition, "SCHEMABINDING")) {
                    return Ok(());
                }
                return Err(SqlError::new(1939, 16, 1, format!(
                    "Cannot create index on view '{}' because the view is not schema bound.", index.table.table_name())));
            }
            Some(_) => return Err(SqlError::new(1914, 16, 2, format!(
                "Index cannot be created on object '{shown}' because the object is not a user table or view."))),
        }
        let Ok(table) = self.resolve_user_table(&index.table) else { return Ok(()) };
        let keys = index.columns.iter().filter_map(|key| match &key.expr {
            Expr::Ident(name) => Some(name.as_str()),
            Expr::CompoundIdent(parts) => parts.last().map(String::as_str),
            _ => None,
        });
        for name in keys.chain(index.included_columns.iter().map(String::as_str)) {
            if !table.columns.iter().any(|column| column.name.same_name(name)) {
                return Err(SqlError::new(1911, 16, if xml { 201 } else { 1 }, format!(
                    "Column name '{name}' does not exist in the target table or view.")));
            }
        }
        Ok(())
    }

    fn check_altered_table(&self, stmt: &pockettsql_parser::AlterTableStmt) -> Result<(), SqlError> {
        if stmt.name.table_name().starts_with("##") {
            return Ok(());
        }
        let shown = stmt.name.display();
        match self.target_kind(&stmt.name)? {
            None => return Err(missing(4902, 1, &shown)),
            Some(Kind::Table) => {}
            Some(_) => return Err(SqlError::new(4909, 16, 1, format!(
                "Cannot alter '{shown}' because it is not a table."))),
        }
        let added = || stmt.actions.iter().filter_map(|action| match action {
            AlterTableAction::AddColumn(column) => Some(column.name.as_str()),
            _ => None,
        });
        let has_added = added().next().is_some();
        let has_altered = stmt.actions.iter().any(|a| matches!(a, AlterTableAction::AlterColumn(_)));
        if !has_added && !has_altered {
            return Ok(());
        }
        let table = self.resolve_user_table(&stmt.name)?;
        if has_added {
            unique_columns(added(), stmt.name.table_name())?;
            for name in added() {
                if table.columns.iter().any(|column| column.name.same_name(name)) {
                    return Err(duplicate_column(4, name, &shown));
                }
            }
        }
        let mut stored: Vec<SqlType> = Vec::with_capacity(table.columns.len() + stmt.actions.len());
        for column in table.columns.iter().filter(|column| !column.is_computed) {
            if let Some(altered) = stmt.actions.iter().rev().find_map(|action| match action {
                AlterTableAction::AlterColumn(col) if col.name.same_name(&column.name) => Some(col),
                _ => None,
            }) {
                let (ty, _) = pockettsql_catalog::resolve_sql_type_alias(&self.conn, &altered.sql_type)
                    .unwrap_or_else(|_| (altered.sql_type.clone(), None));
                stored.push(ty);
            } else {
                stored.push(column.sql_type.clone());
            }
        }
        for action in &stmt.actions {
            if let AlterTableAction::AddColumn(column) = action
                && column.computed_expr.is_none()
                && !column.is_sparse
            {
                let (ty, _) = pockettsql_catalog::resolve_sql_type_alias(&self.conn, &column.sql_type)
                    .unwrap_or_else(|_| (column.sql_type.clone(), None));
                stored.push(ty);
            }
        }
        pockettsql_binder::ddl::check_row_size(&table.table_name, stored.iter())
    }

    pub(super) fn write_target_exists(&self, name: &ObjectName) -> bool {
        let table = name.table_name();
        if is_temp_or_var_obj(name) && (!table.starts_with("##") || self.is_own_temp(table)) {
            return table.starts_with('@') || self.cold().temp_tables.contains_key(&table.name_key());
        }
        self.resolve_user_table(name).is_ok()
    }

    pub(super) fn check_object_names(&self, stmt: &Stmt) -> Result<(), SqlError> {
        pockettsql_binder::ddl::check_statement(stmt, &|name| self.write_target_exists(name))?;
        let create_table = |name: &ObjectName| if name.table_name().starts_with('#') {
            Ok(())
        } else {
            self.require_free_name(name, 6, name.table_name())
        };
        match stmt {
            Stmt::Select(select) => select.body.into_target().map_or(Ok(()), create_table),
            Stmt::CreateTable(table) => {
                create_table(&table.name)
            }
            Stmt::DeclareTable { name, columns, .. } =>
                unique_columns(columns.iter().map(|c| c.name.as_str()), &format!("@{}", name.trim_start_matches('@'))),
            Stmt::CreateView(view) => {
                self.check_module(&view.name, Kind::View, view.write)?;
                if stmt.module_reads().iter().flat_map(|reads| &reads.scopes).flat_map(|scope| &scope.tables)
                    .any(|table| table.name.table_name().starts_with('#'))
                {
                    return Err(SqlError::new(4508, 16, 1, "Views or functions are not allowed on temporary tables. Table names that begin with '#' denote temporary tables."));
                }
                if view.check_option
                    && let Some(old) = find_module(&self.conn, view.name.schema_name().unwrap_or("dbo"), view.name.table_name(), Some("V"))?
                    && self.triggers_for_table_cached(old.object_id)?.iter().any(|trigger| trigger.is_instead_of)
                {
                    return Err(SqlError::new(4510, 16, 2, "Could not perform CREATE VIEW because WITH CHECK OPTION was specified and the view is not updatable.")
                        .in_module(Some(view.name.table_name().into())));
                }
                Ok(())
            }
            Stmt::CreateProcedure(procedure) if procedure.name.table_name().starts_with('#') => Ok(()),
            Stmt::CreateProcedure(procedure) => {
                self.check_read_only(&procedure.params)?;
                self.check_module(&procedure.name, Kind::Procedure, procedure.write)
            }
            Stmt::CreateFunction(function) => {
                self.check_read_only(&function.params)?;
                self.check_module(&function.name, Kind::Function, function.write)
            }
            Stmt::CreateTrigger(trigger) if matches!(trigger.scope, TriggerScope::Table(_)) => {
                let invalid = |state| Err(SqlError::new(8197, 16, state, format!(
                    "The object '{}' does not exist or is invalid for this operation.", trigger.table.display())));
                if self.require_schema(&trigger.name).is_err() {
                    return invalid(4);
                }
                let kind = self.object_kind(&trigger.table)?;
                if kind.is_none() {
                    return invalid(4);
                }
                let schema = |name: &ObjectName| name.schema_name().filter(|s| !s.is_empty()).unwrap_or("dbo").to_owned();
                if !schema(&trigger.name).same_name(&schema(&trigger.table)) {
                    return Err(SqlError::new(2103, 15, 1, format!(
                        "Cannot create trigger '{}' because its schema is different from the schema of the target table or view.",
                        trigger.name.display())));
                }
                self.check_module(&trigger.name, Kind::Trigger, trigger.write)?;
                match kind {
                    Some(Kind::Table) => match self.resolve_user_table(&trigger.table) {
                        Ok(table) if is_columnstore(&self.conn, table.object_id)? => Err(SqlError::new(35358, 16, 1, format!(
                            "CREATE TRIGGER on table '{}' failed because you cannot create a trigger on a table with a clustered columnstore index. Consider enforcing the logic of the trigger in some other way, or if you must use a trigger, use a heap or B-tree index instead.",
                            trigger.table.display()))),
                        _ => Ok(()),
                    },
                    Some(Kind::View) if trigger.is_instead_of => {
                        let schema = trigger.table.schema_name().unwrap_or("dbo");
                        let view = find_module(&self.conn, schema, trigger.table.table_name(), Some("V"))?;
                        let checked = view.and_then(|view| pockettsql_parser::parse_batch(&view.definition).ok())
                            .is_some_and(|batch| matches!(batch.statements.first(), Some(Stmt::CreateView(view)) if view.check_option));
                        if !checked {
                            return Ok(());
                        }
                        Err(SqlError::new(2112, 16, 1, format!(
                            "Cannot create trigger '{}' on view '{}' because the view is defined with CHECK OPTION.",
                            trigger.name.display(), trigger.table.display())))
                    }
                    Some(_) => invalid(6),
                    None => invalid(4),
                }
            }
            Stmt::CreateSequence { name, .. } | Stmt::CreateSynonym { name, .. } =>
                self.require_free_name(name, 8, &name.display()),
            Stmt::CreateDefault { name, .. } | Stmt::CreateRule { name, .. } =>
                self.require_free_name(name, 3, name.table_name()),
            Stmt::CreateTypeTable { name, .. } | Stmt::CreateTypeAlias { name, .. } => self.require_schema(name),
            Stmt::AlterTable(table) => self.check_altered_table(table),
            Stmt::CreateIndex(index) => self.check_new_index(index),
            Stmt::TruncateTable { name, .. } if !name.table_name().starts_with("##") => match self.target_kind(name)? {
                None => Err(missing(4701, 1, name.table_name())),
                Some(Kind::Table) => match self.resolve_user_table(name).ok()
                    .map_or(Ok(None), |table| self.indexed_view_of(table.object_id))?
                {
                    Some(view) => Err(SqlError::new(3729, 16, 2, format!(
                        "Cannot TRUNCATE TABLE '{}' because it is being referenced by object '{view}'.", name.display()))),
                    None => Ok(()),
                },
                Some(_) => Err(SqlError::new(4708, 16, 2, format!(
                    "Could not truncate object '{}' because it is not a table.", name.display()))),
            },
            Stmt::DropView { name, if_exists } => self.check_drop(name, Kind::View, *if_exists),
            Stmt::DropProcedure { name, if_exists } => self.check_drop(name, Kind::Procedure, *if_exists),
            Stmt::DropFunction { name, if_exists } => self.check_drop(name, Kind::Function, *if_exists),
            Stmt::DropSequence { name, if_exists } => self.check_drop(name, Kind::Sequence, *if_exists),
            Stmt::DropSynonym { name, if_exists } => self.check_drop(name, Kind::Synonym, *if_exists),
            Stmt::DropDefault { name, if_exists } => self.check_drop(name, Kind::Default, *if_exists),
            Stmt::DropRule { name, if_exists } => self.check_drop(name, Kind::Rule, *if_exists),
            Stmt::DropTrigger { name, if_exists, scope: None | Some(TriggerScope::Table(_)) } =>
                self.check_drop(name, Kind::Trigger, *if_exists),
            Stmt::DropTable { name, if_exists } => self.check_drop(name, Kind::Table, *if_exists),
            Stmt::DropType { name, if_exists: false } => {
                let exists: bool = self.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM (SELECT schema_id, name FROM __sys_alias_types
                                                  UNION ALL SELECT schema_id, name FROM __sys_table_types) t
                         JOIN __sys_schemas s ON s.schema_id = t.schema_id
                         WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                           AND t.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                    params![name.schema_name().unwrap_or("dbo"), name.table_name()], |row| row.get(0))
                    .map_err(|e| self.map_sqlite_err(e))?;
                if exists { Ok(()) } else {
                    Err(SqlError::new(218, 16, 1, format!(
                        "Could not find the type '{}'. Either it does not exist or you do not have the necessary permission.",
                        name.display())))
                }
            }
            Stmt::DropDatabase { name, if_exists: false } => {
                if self.instance.list_databases()?.iter().any(|(_, known, ..)| known.same_name(name)) {
                    return Ok(());
                }
                Err(cannot_drop(1, "database", name))
            }
            Stmt::AlterSequence { name, .. } if self.object_kind(name)? != Some(Kind::Sequence) =>
            {
                let mut error = SqlError::new(15151, 16, 1, format!(
                    "Cannot alter the sequence '{}', because it does not exist or you do not have permission.",
                    name.table_name()));
                error.aborts_batch = true;
                Err(error)
            }
            Stmt::DropIndex { name, table: Some(table), if_exists: false } if !table.table_name().starts_with("##") => {
                let shown = format!("{}.{name}", table.display());
                match self.target_kind(table)? {
                    None => Err(cannot_drop(6, "index", &shown)),
                    Some(_) => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }
}
