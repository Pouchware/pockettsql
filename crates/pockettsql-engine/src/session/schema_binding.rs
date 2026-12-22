//! Modules WITH SCHEMABINDING and the indexes of views. The catalog keeps
//! what a bound module needs, so that no statement can take it away.

use pockettsql_binder::binder::IndexedView;
use pockettsql_parser::{AlterIndexAction, CreateIndexStmt, CreateViewStmt, Reads, definition::has_option};

use super::object_names::Kind;
use super::*;

/// The objects that a bound module uses. Column 0 is the object itself.
pub(super) type Dependencies = Vec<(i64, i64)>;

struct ViewIndex {
    view: i64,
    name: String,
}

impl Session {
    /// Check a new module and list what it depends on. A module without
    /// SCHEMABINDING depends on nothing.
    pub(super) fn bind_to_schema(&self, stmt: &Stmt) -> Result<Dependencies, SqlError> {
        let (name, text, kind) = match stmt {
            Stmt::CreateView(view) => (&view.name, &view.raw_sql, "view"),
            Stmt::CreateFunction(function) => (&function.name, &function.raw_sql, match function.kind {
                FunctionKind::Scalar { .. } => "function",
                _ => "table valued function",
            }),
            _ => return Ok(Vec::new()),
        };
        if !has_option(text, "SCHEMABINDING") {
            return Ok(Vec::new());
        }
        let blocks = stmt.module_reads();
        if let Some(qualified) = blocks.iter().find_map(|reads| reads.wildcards.first()) {
            return Err(SqlError::new(1054, 15, if *qualified { 7 } else { 6 }, "Syntax '*' is not allowed in schema-bound objects."));
        }
        let shown = format!("{}.{}", name.schema_name().unwrap_or("dbo"), name.table_name());
        let mut found = Dependencies::new();
        for reads in &blocks {
            self.bind_reads(reads, kind, &shown, &mut found)?;
        }
        found.sort_unstable();
        found.dedup();
        Ok(found)
    }

    fn bind_reads(&self, reads: &Reads<'_>, kind: &str, shown: &str, found: &mut Dependencies) -> Result<(), SqlError> {
        let invalid = |name: &ObjectName| SqlError::new(4512, 16, 3, format!(
            "Cannot schema bind {kind} '{shown}' because name '{}' is invalid for schema binding. Names must be in two-part format and an object cannot reference itself.",
            name.display()));
        let unbound = |name: &ObjectName| SqlError::new(4513, 16, 2, format!(
            "Cannot schema bind {kind} '{shown}'. '{}' is not schema bound.", name.display()));
        for table in reads.scopes.iter().flat_map(|scope| &scope.tables) {
            let name = table.name;
            if name.table_name().starts_with('@') || ["inserted", "deleted"].iter().any(|t| name.parts.len() == 1 && t.same_name(name.table_name())) {
                continue;
            }
            if name.parts.len() != 2 {
                return Err(invalid(name));
            }
            if name.schema_name().is_some_and(|s| s.eq_ignore_ascii_case("sys") || s.eq_ignore_ascii_case("INFORMATION_SCHEMA")) {
                return Err(SqlError::new(2720, 16, 1, format!(
                    "Cannot schema bind {kind} '{shown}' because it references system object '{}'.", name.display())));
            }
            if self.resolve_synonym_obj(name)?.is_some() {
                return Err(SqlError::new(2788, 16, 1, "Synonyms are invalid in a schemabound object or a constraint expression."));
            }
            if let Some(view) = self.find_module_cached(name.schema_name().unwrap_or("dbo"), name.table_name(), Some("V"))?
                && !has_option(&view.definition, "SCHEMABINDING")
            {
                return Err(unbound(name));
            }
        }
        for (name, _) in &reads.calls {
            let schema = name.schema_name().unwrap_or("dbo");
            let Some(function) = self.find_module_cached(schema, name.table_name(), None)? else { continue };
            if name.parts.len() != 2 {
                return Err(invalid(name));
            }
            if !has_option(&function.definition, "SCHEMABINDING") {
                return Err(unbound(name));
            }
            found.push((function.object_id, 0));
        }
        for object in self.read_objects(reads)? {
            found.push((object.id, 0));
            found.extend(object.columns.iter().map(|column| (object.id, *column)));
        }
        Ok(())
    }

    /// Replace what the catalog knows about the module.
    pub(super) fn save_dependencies(&self, object_id: i64, found: &Dependencies) -> Result<(), SqlError> {
        self.conn.execute("DELETE FROM __sys_module_dependencies WHERE object_id = ?1", [object_id]).map_err(|e| self.map_sqlite_err(e))?;
        for (referenced, column) in found {
            self.conn.execute("INSERT INTO __sys_module_dependencies (object_id, referenced_id, column_id) VALUES (?1, ?2, ?3)",
                params![object_id, referenced, column]).map_err(|e| self.map_sqlite_err(e))?;
        }
        Ok(())
    }

    /// The first module that is bound to the object.
    pub(super) fn bound_module(&self, name: &ObjectName) -> Result<Option<String>, SqlError> {
        self.conn.prepare_cached(
            "SELECT m.name FROM __sys_module_dependencies d JOIN __sys_modules m ON m.object_id = d.object_id
             WHERE d.column_id = 0 AND d.referenced_id IN (
                 SELECT o.object_id FROM (SELECT object_id, schema_id, name FROM __sys_tables
                                          UNION ALL SELECT object_id, schema_id, name FROM __sys_modules) o
                 JOIN __sys_schemas s ON s.schema_id = o.schema_id
                 WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS AND o.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)
             ORDER BY d.object_id LIMIT 1")
            .and_then(|mut st| st.query_row(params![name.schema_name().unwrap_or("dbo"), name.table_name()], |r| r.get(0)).optional())
            .map_err(|e| self.map_sqlite_err(e))
    }

    /// The first view with an index on the table, which TRUNCATE cannot follow.
    pub(super) fn indexed_view_of(&self, table: i64) -> Result<Option<String>, SqlError> {
        self.conn.prepare_cached(
            "SELECT m.name FROM __sys_module_dependencies d JOIN __sys_modules m ON m.object_id = d.object_id
             WHERE d.referenced_id = ?1 AND d.column_id = 0 AND EXISTS(SELECT 1 FROM __sys_indexes i WHERE i.object_id = d.object_id)
             ORDER BY d.object_id LIMIT 1")
            .and_then(|mut st| st.query_row([table], |r| r.get(0)).optional())
            .map_err(|e| self.map_sqlite_err(e))
    }

    fn view_of(&self, name: &ObjectName) -> Result<Option<ModuleMeta>, SqlError> {
        if is_temp_or_var_obj(name) || self.is_foreign(name) {
            return Ok(None);
        }
        self.find_module_cached(name.schema_name().unwrap_or("dbo"), name.table_name(), Some("V"))
    }

    /// Run CREATE, ALTER and DROP INDEX on a view. False is another object.
    pub(super) fn exec_view_index(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<bool, SqlError> {
        let table = match stmt {
            Stmt::CreateIndex(index) => &index.table,
            Stmt::AlterIndex { table, .. } | Stmt::DropIndex { table: Some(table), .. } => table,
            _ => return Ok(false),
        };
        let Some(view) = self.view_of(table)? else { return Ok(false) };
        match stmt {
            Stmt::CreateIndex(index) => self.create_view_index(&view, index)?,
            Stmt::AlterIndex { index_name, action, .. } => self.alter_view_index(&view, &table.display(), index_name.as_deref(), *action, outputs)?,
            Stmt::DropIndex { name, if_exists, .. } => {
                let id = self.view_indexes(view.object_id)?.into_iter().find(|(_, known, _)| known.same_name(name)).map(|(id, ..)| id);
                match id {
                    // The other indexes need the clustered one.
                    Some(1) => self.drop_view_indexes(view.object_id, None)?,
                    Some(id) => self.drop_view_indexes(view.object_id, Some(id))?,
                    None if *if_exists => {}
                    None => return Err(SqlError::new(3701, 11, 7, format!(
                        "Cannot drop the index '{}.{name}', because it does not exist or you do not have permission.", table.display()))),
                }
            }
            _ => {}
        }
        outputs.push(ExecOutput::Done);
        Ok(true)
    }

    fn view_indexes(&self, view: i64) -> Result<Vec<(i64, String, bool)>, SqlError> {
        self.conn.prepare("SELECT index_id, name, is_disabled FROM __sys_indexes WHERE object_id = ?1 ORDER BY index_id")
            .and_then(|mut st| st.query_map([view], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
            .map_err(|e| self.map_sqlite_err(e))
    }

    pub(super) fn drop_view_indexes(&self, view: i64, index: Option<i64>) -> Result<(), SqlError> {
        for table in ["__sys_index_columns", "__sys_indexes"] {
            self.conn.execute(&format!("DELETE FROM {table} WHERE object_id = ?1 AND (?2 IS NULL OR index_id = ?2)"), params![view, index])
                .map_err(|e| self.map_sqlite_err(e))?;
        }
        Ok(())
    }

    fn alter_view_index(
        &self, view: &ModuleMeta, shown: &str, name: Option<&str>, action: AlterIndexAction, outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let indexes = self.view_indexes(view.object_id)?;
        let chosen: Vec<_> = indexes.iter().filter(|(_, known, _)| name.is_none_or(|name| known.same_name(name))).collect();
        if let Some(name) = name && chosen.is_empty() {
            return Err(SqlError::new(2727, 11, 1, format!("Cannot find index '{name}'.")));
        }
        let clustered_disabled = indexes.iter().any(|(id, _, disabled)| *id == 1 && *disabled);
        let set = |id: i64, disabled: bool| self.conn.execute(
            "UPDATE __sys_indexes SET is_disabled = ?3 WHERE object_id = ?1 AND index_id = ?2", params![view.object_id, id, disabled])
            .map(drop).map_err(|e| self.map_sqlite_err(e));
        match action {
            AlterIndexAction::Disable => for (id, _, _) in chosen {
                set(*id, true)?;
                if *id != 1 {
                    continue;
                }
                for (other, index, disabled) in indexes.iter().filter(|(other, ..)| *other != 1) {
                    set(*other, true)?;
                    if !disabled {
                        outputs.push(ExecOutput::info(3750, 0, 1, format!(
                            "Warning: Index '{index}' on view '{}' was disabled as a result of disabling the clustered index on the view.", view.name)));
                    }
                }
            },
            AlterIndexAction::Rebuild => {
                if let Some((_, index, _)) = chosen.iter().find(|(id, ..)| *id != 1).filter(|_| clustered_disabled) {
                    return Err(SqlError::new(1987, 16, 3, format!(
                        "Cannot alter nonclustered index '{index}' on view '{shown}' because its clustered index is disabled.")));
                }
                for (id, index, _) in chosen {
                    self.require_unique_keys(view, index, 1505)?;
                    set(*id, false)?;
                }
            }
            AlterIndexAction::Reorganize | AlterIndexAction::Set => {}
        }
        Ok(())
    }

    fn create_view_index(&self, view: &ModuleMeta, stmt: &CreateIndexStmt) -> Result<(), SqlError> {
        let definition = view_statement(view)?;
        let database = self.current_db();
        pockettsql_binder::ddl::atomic_ddl(&self.conn, || {
            indexed(view, &definition, &database).create_index(&self.conn, self, stmt)?;
            if stmt.unique { self.require_unique_keys(view, &stmt.name, 1505) } else { Ok(()) }
        })
    }

    /// Report the first key value that two rows of the view have.
    fn require_unique_keys(&self, view: &ModuleMeta, index: &str, number: i32) -> Result<(), SqlError> {
        let keys = self.conn.prepare_cached(
            "SELECT c.name FROM __sys_indexes i JOIN __sys_index_columns k ON k.object_id = i.object_id AND k.index_id = i.index_id AND k.key_ordinal > 0
             JOIN __sys_columns c ON c.object_id = k.object_id AND c.column_id = k.column_id
             WHERE i.object_id = ?1 AND i.name = ?2 AND i.is_unique = 1 ORDER BY k.key_ordinal")
            .and_then(|mut st| st.query_map(params![view.object_id, index], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>())
            .map_err(|e| self.map_sqlite_err(e))?;
        let definition = view_statement(view)?;
        if keys.is_empty() || indexed(view, &definition, "").proves_unique(&self.conn, &keys)? {
            return Ok(());
        }
        let quoted = |name: &str| format!("[{}]", name.replace(']', "]]"));
        let list = keys.iter().map(|key| quoted(key)).collect::<Vec<_>>().join(", ");
        let batch = parse_batch(&format!("SELECT {list} FROM {}.{} GROUP BY {list} HAVING COUNT_BIG(*) > 1 ORDER BY {list}",
            quoted(&view.schema_name), quoted(&view.name)))?;
        let Some(Stmt::Select(select)) = batch.statements.first() else { return Ok(()) };
        let bound = bind_select(select, &self.conn, self)?;
        let mut read = self.conn.prepare(&bound.sql).map_err(|e| self.map_sqlite_err(e))?;
        for (i, value) in bound.params.iter().enumerate() {
            read.raw_bind_parameter(i + 1, sql_value_to_sqlite_param(value)).map_err(|e| self.map_sqlite_err(e))?;
        }
        let mut rows = read.raw_query();
        let Some(row) = rows.next().map_err(|e| self.map_sqlite_err(e))? else { return Ok(()) };
        let mut values = Vec::with_capacity(keys.len());
        for (i, column) in bound.columns.iter().enumerate().take(keys.len()) {
            let value = row.get_ref(i).map_err(|e| self.map_sqlite_err(e))
                .and_then(|value| sqlite_value_to_sql_value(value, &column.sql_type))?;
            values.push(if value.is_null() { "<NULL>".to_owned() } else { value.to_display_string() });
        }
        let (object, value) = (format!("{}.{}", view.schema_name, view.name), values.join(", "));
        Err(if number == 1505 {
            SqlError::new(1505, 16, 1, format!(
                "The CREATE UNIQUE INDEX statement terminated because a duplicate key was found for the object name '{object}' and the index name '{index}'. The duplicate key value is ({value})."))
                .with_origin(pockettsql_types::error::ErrorOrigin::ColumnRewrite)
        } else {
            SqlError::new(2601, 14, 1, format!(
                "Cannot insert duplicate key row in object '{object}' with unique index '{index}'. The duplicate key value is ({value})."))
        })
    }

    fn unique_view_indexes(&self, table: i64) -> Result<Vec<ViewIndex>, SqlError> {
        self.conn.prepare_cached(
            "SELECT i.object_id, i.name FROM __sys_module_dependencies d JOIN __sys_indexes i ON i.object_id = d.object_id
             WHERE d.referenced_id = ?1 AND d.column_id = 0 AND i.is_unique = 1 AND i.is_disabled = 0 ORDER BY i.object_id, i.index_id")
            .and_then(|mut st| st.query_map([table], |r| Ok(ViewIndex { view: r.get(0)?, name: r.get(1)? }))?.collect())
            .map_err(|e| self.map_sqlite_err(e))
    }

    /// Whether a write to the table can break a unique index of a view.
    pub(super) fn has_unique_view_index(&self, table: i64) -> Result<bool, SqlError> {
        Ok(!self.unique_view_indexes(table)?.is_empty())
    }

    /// Check the views over the table after a write.
    pub(super) fn check_view_indexes(&self, table: i64) -> Result<(), SqlError> {
        for index in self.unique_view_indexes(table)? {
            let view = self.conn.query_row(
                "SELECT s.name, m.name, m.definition, m.schema_id FROM __sys_modules m JOIN __sys_schemas s ON s.schema_id = m.schema_id WHERE m.object_id = ?1",
                [index.view], |r| Ok(ModuleMeta {
                    object_id: index.view, schema_name: r.get(0)?, name: r.get(1)?, definition: r.get(2)?, schema_id: r.get(3)?, object_type: "V".into(),
                })).map_err(|e| self.map_sqlite_err(e))?;
            self.require_unique_keys(&view, &index.name, 2601)?;
        }
        Ok(())
    }

    /// The module that keeps the object from a change, for the kinds that
    /// SCHEMABINDING can use.
    pub(super) fn bound_user(&self, kind: Kind, name: &ObjectName) -> Result<Option<String>, SqlError> {
        if matches!(kind, Kind::Table | Kind::View | Kind::Function) { self.bound_module(name) } else { Ok(None) }
    }
}

fn view_statement(view: &ModuleMeta) -> Result<CreateViewStmt, SqlError> {
    let batch = parse_batch(&view.definition)?;
    match batch.statements.first() {
        Some(Stmt::CreateView(stmt)) => Ok(stmt.clone()),
        _ => Err(SqlError::internal("Missing definition of a view.")),
    }
}

fn indexed<'a>(view: &'a ModuleMeta, stmt: &'a CreateViewStmt, database: &'a str) -> IndexedView<'a> {
    IndexedView {
        database, object_id: view.object_id, schema: &view.schema_name, name: &view.name, columns: &stmt.columns, query: &stmt.query,
    }
}
