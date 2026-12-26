//! sp_rename.
use pockettsql_types::collation::Name;
use super::format_mstvf::find_param;
use super::*;
use pockettsql_binder::ddl::{self, ColumnUse};
use rusqlite::OptionalExtension;

/// The lines that raise the messages in SQL Server 2022 and 2025.
#[derive(Clone, Copy)]
struct Line(i32, i32);

const CAUTION: Line = Line(639, 801);
const DEPENDENCY: Line = Line(612, 774);
const REJECTED: Line = Line(739, 905);

enum Target {
    Table(TableMeta),
    Column(TableMeta, String),
    Index(TableMeta, String),
    /// The type in sys.objects and the current name.
    Constraint(TableMeta, String, String),
    /// A catalog table and the id of the row.
    Row { catalog: &'static str, key: &'static str, id: i64, schema: i64 },
}

impl Session {
    pub(super) fn run_sp_rename(&mut self, params: &[RpcParam], outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let latest = self.instance.sql_version() == pockettsql_types::SqlServerVersion::Sql2025;
        let error = |number: i32, severity: u8, state: u8, line: Line, text: String| {
            let mut error = SqlError::new(number, severity, state, text).with_line(if latest { line.1 } else { line.0 });
            error.procedure = Some("sp_rename".into());
            error
        };
        let text = |name: &str, position: usize| -> Result<Option<String>, SqlError> {
            let Some(param) = find_param(params, name, position) else {
                return Err(SqlError::new(201, 16, 4, format!(
                    "Procedure or function 'sp_rename' expects parameter '@{name}', which was not supplied.")));
            };
            Ok((!param.value.is_null()).then(|| param.value.to_display_string()))
        };
        let (written, new) = (text("objname", 0)?, text("newname", 1)?);
        let kind = find_param(params, "objtype", 2).filter(|p| !p.value.is_null()).map(|p| p.value.to_display_string());
        let class = kind.as_deref().map(|k| k.trim_end().to_ascii_uppercase());
        if let Some(class) = &class && !matches!(class.as_str(),
            "COLUMN" | "INDEX" | "STATISTICS" | "OBJECT" | "DATABASE" | "USERDATATYPE")
        {
            return Err(error(15249, 11, 1, Line(87, 90), format!(
                "Error: Explicit @objtype '{}' is unrecognized.", kind.unwrap_or_default())));
        }
        let missing = |state, line, name: &str| error(15223, 11, state, line, format!(
            "Error: The input parameter '{name}' is not allowed to be null."));
        let new = new.ok_or_else(|| missing(11, Line(93, 96), "NewName"))?;
        let written = written.ok_or_else(|| missing(1, Line(98, 101), "OldName"))?;
        if new.is_empty() {
            let mut first = SqlError::new(15004, 16, 1, "Name cannot be NULL.").with_line(17);
            first.procedure = Some("sp_validname".into());
            return Err(first.followed_by(error(15224, 11, 15, Line(106, 109),
                "Error: The value for the @newname parameter contains invalid characters or violates a basic restriction ().".into())));
        }
        if class.as_deref() == Some("DATABASE") {
            return self.run_sp_renamedb(&params[..params.len().min(2)], outputs);
        }
        if self.transaction.doomed() {
            return Err(error(
                3930,
                16,
                1,
                Line(173, 173),
                "The current transaction cannot be committed and cannot support operations that write to the log file. Roll back the transaction.".into(),
            ));
        }
        let name = pockettsql_parser::parse_object_name(&written).map_err(|_| error(15253, 11, 1, Line(117, 120),
            format!("Syntax error parsing SQL identifier '{written}'.")))?;
        let target = self.rename_target(&name, class.as_deref())?;
        let target = if let Some(t) = target {
            if !self.is_current_principal_sysadmin() {
                let target_oid = match &t {
                    Target::Table(m) | Target::Column(m, _) | Target::Index(m, _) | Target::Constraint(m, _, _) => Some(m.object_id),
                    Target::Row { catalog, id, .. } if *catalog != "__sys_alias_types" => Some(*id),
                    _ => None,
                };
                let allowed = match target_oid {
                    Some(oid) => crate::security::check_object_permission_with_chain(
                        &self.conn, &self.current_db(), self.current_user_name(), oid, "ALTER", None,
                    ).is_ok(),
                    None => crate::security::check_ddl_permission(
                        &self.conn, &self.current_db(), self.current_user_name(), Some("ALTER"), None,
                    ).is_ok(),
                };
                if allowed { Some(t) } else { None }
            } else {
                Some(t)
            }
        } else {
            None
        };
        let Some(target) = target else {
            return Err(match class.as_deref() {
                None => error(15225, 11, 1, Line(485, 637), format!(
                    "No item by the name of '{written}' could be found in the current database '{}', given that @itemtype was input as '(null)'.",
                    self.current_db())),
                Some(class) => {
                    let line = match class { "COLUMN" => Line(253, 269), "INDEX" => Line(367, 450), _ => Line(468, 620) };
                    error(15248, 11, 1, line, format!(
                        "Either the parameter @objname is ambiguous or the claimed @objtype ({class}) is wrong."))
                }
            });
        };
        if self.rename_conflicts(&target, &new)? {
            let shown = match (&class, &target) {
                (Some(class), _) => class.as_str(),
                (None, Target::Column(..)) => "COLUMN",
                (None, Target::Index(..)) => "INDEX",
                _ => "object",
            };
            return Err(error(15335, 11, 1, Line(576, 738), format!(
                "Error: The new name '{new}' is already in use as a {shown} name and would cause a duplicate that is not permitted.")));
        }
        let column_use = match &target {
            Target::Column(meta, column) => ddl::column_use(&self.conn, meta, column)?,
            _ => None,
        };
        let bound = match &target {
            Target::Column(meta, column) => self.schema_bound(meta, Some(column))?
                || pockettsql_catalog::change_capture::captures(&self.conn, Some(meta.object_id))?.iter()
                    .any(|capture| capture.columns.iter().any(|c| c.name.same_name(column))),
            Target::Table(meta) => self.schema_bound(meta, None)?,
            Target::Row { catalog: "__sys_modules", id, .. } => {
                let (schema, name): (String, String) = self.conn.query_row(
                    "SELECT s.name, m.name FROM __sys_modules m JOIN __sys_schemas s ON s.schema_id=m.schema_id WHERE m.object_id=?1",
                    [id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| self.map_sqlite_err(e))?;
                self.definition_calling(&schema, &name)?.is_some()
                    || self.bound_module(&ObjectName::from(vec![schema, name]))?.is_some()
            }
            _ => false,
        };
        let line = if matches!(target, Target::Table(_) | Target::Row { .. }) { Line(632, 794) } else { DEPENDENCY };
        if bound || matches!(column_use, Some(ColumnUse::Expression)) {
            return Err(error(15336, 16, 1, line, format!(
                "Object '{written}' cannot be renamed because the object participates in enforced dependencies.")));
        }
        if let Target::Column(meta, _) = &target && meta.versioning == Versioning::History {
            let database = self.current_db();
            let database = if latest { format!("[{database}]") } else { database };
            return Err(error(13759, 16, 1, Line(300, 355), format!(
                "Renaming a column failed on history table '{database}.[{}].[{}]' because it is not a supported operation on system-versioned tables. Consider setting SYSTEM_VERSIONING to OFF and trying again.",
                meta.schema_name, meta.table_name)));
        }
        outputs.push(ExecOutput::Message(Box::new(error(15477, 0, 1, CAUTION,
            "Caution: Changing any part of an object name could break scripts and stored procedures.".into()))));
        match target {
            Target::Column(meta, column) => {
                if meta.columns.iter().any(|c| c.is_computed && c.name == column) {
                    return Err(error(4928, 16, 1, REJECTED, format!("Cannot alter column '{column}' because it is 'COMPUTED'.")));
                }
                if let Some(ColumnUse::Filter(index)) = column_use {
                    return Err(error(5074, 16, 1, REJECTED, format!("The index '{index}' is dependent on column '{column}'."))
                        .followed_by(error(4922, 16, 9, REJECTED, format!(
                            "RENAME COLUMN {column} failed because one or more objects access this column."))));
                }
                ddl::rename_column(&self.conn, &meta, &column, &new)
            }
            Target::Table(meta) => ddl::rename_table(&self.conn, &meta, &new),
            Target::Index(meta, index) => ddl::rename_index(&self.conn, &meta, &index, &new),
            Target::Constraint(meta, kind, old) => ddl::rename_constraint(&self.conn, &meta, &kind, &old, &new),
            Target::Row { catalog, key, id, .. } => {
                self.conn.execute(&format!("UPDATE {catalog} SET name=?2 WHERE {key}=?1"), params![id, new])
                    .map_err(|e| self.map_sqlite_err(e))?;
                if catalog == "__sys_sequences" {
                    self.instance.rename_sequence(
                        &self.current_db(), name.schema_name().unwrap_or("dbo"), name.table_name(), &new);
                }
                Ok(())
            }
        }
    }

    fn rename_target(&self, name: &ObjectName, class: Option<&str>) -> Result<Option<Target>, SqlError> {
        let own = |database: Option<&str>| database.is_none_or(|d| d.same_name(&self.current_db()));
        let default_schema = self.cold().user_schema.as_ref().map_or("dbo", |(s, _)| s.as_ref());
        if matches!(class, None | Some("OBJECT")) && own(name.db_name()) {
            let primary = name.schema_name().unwrap_or(default_schema);
            if let Some(target) = self.rename_object(primary, name.table_name())? {
                return Ok(Some(target));
            }
            if name.schema_name().is_none() && !primary.eq_ignore_ascii_case("dbo")
                && let Some(target) = self.rename_object("dbo", name.table_name())?
            {
                return Ok(Some(target));
            }
        }
        if class == Some("USERDATATYPE") {
            let primary = name.schema_name().unwrap_or(default_schema);
            if let Some(target) = self.rename_row("__sys_alias_types", "user_type_id", primary, name.table_name())? {
                return Ok(Some(target));
            }
            if name.schema_name().is_none() && !primary.eq_ignore_ascii_case("dbo") {
                return self.rename_row("__sys_alias_types", "user_type_id", "dbo", name.table_name());
            }
            return Ok(None);
        }
        if matches!(class, Some("OBJECT" | "STATISTICS")) {
            return Ok(None);
        }
        let parts: Vec<&str> = name.parts.iter().map(|p| p.as_str()).collect();
        let (schema, fallback_dbo, table, item) = match parts.as_slice() {
            [table, item] => (default_schema, !default_schema.eq_ignore_ascii_case("dbo"), *table, *item),
            [schema, table, item] => (*schema, false, *table, *item),
            [database, schema, table, item] if own(Some(database)) => (*schema, false, *table, *item),
            _ => return Ok(None),
        };
        let meta = match find_table(&self.conn, schema, table)? {
            Some(m) => Some(m),
            None if fallback_dbo => find_table(&self.conn, "dbo", table)?,
            None => None,
        };
        let Some(meta) = meta else { return Ok(None) };
        if class != Some("INDEX") && let Some(column) = meta.columns.iter().find(|c| c.name.same_name(item)) {
            let column = column.name.clone();
            return Ok(Some(Target::Column(meta, column)));
        }
        if class == Some("COLUMN") {
            return Ok(None);
        }
        let index: Option<String> = self.conn.query_row(
            "SELECT name FROM __sys_indexes WHERE object_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![meta.object_id, item], |r| r.get(0)).optional().map_err(|e| self.map_sqlite_err(e))?;
        Ok(index.map(|index| Target::Index(meta, index)))
    }

    fn rename_object(&self, schema: &str, name: &str) -> Result<Option<Target>, SqlError> {
        if let Some(meta) = find_table(&self.conn, schema, name)? {
            return Ok(Some(Target::Table(meta)));
        }
        let constraint: Option<(String, String, String)> = self.conn.query_row(
            "SELECT trim(o.type), o.name, t.name FROM __view_sys_objects o JOIN __sys_tables t ON t.object_id=o.parent_object_id
             JOIN __sys_schemas s ON s.schema_id=t.schema_id
             WHERE s.name=?1 COLLATE SQL_Latin1_General_CP1_CI_AS AND o.name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS
               AND trim(o.type) IN ('PK','UQ','C','F','D')",
            params![schema, name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().map_err(|e| self.map_sqlite_err(e))?;
        if let Some((kind, old, table)) = constraint && let Some(meta) = find_table(&self.conn, schema, &table)? {
            return Ok(Some(Target::Constraint(meta, kind, old)));
        }
        for catalog in ["__sys_modules", "__sys_sequences", "__sys_synonyms"] {
            if let Some(target) = self.rename_row(catalog, "object_id", schema, name)? {
                return Ok(Some(target));
            }
        }
        Ok(None)
    }

    fn rename_row(&self, catalog: &'static str, key: &'static str, schema: &str, name: &str) -> Result<Option<Target>, SqlError> {
        self.conn.query_row(
            &format!("SELECT c.{key}, c.schema_id FROM {catalog} c JOIN __sys_schemas s ON s.schema_id=c.schema_id
                      WHERE s.name=?1 COLLATE SQL_Latin1_General_CP1_CI_AS AND c.name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS"),
            params![schema, name], |r| Ok(Target::Row { catalog, key, id: r.get(0)?, schema: r.get(1)? }),
        ).optional().map_err(|e| self.map_sqlite_err(e))
    }

    /// Whether a module WITH SCHEMABINDING names the table and the column.
    fn schema_bound(&self, meta: &TableMeta, column: Option<&str>) -> Result<bool, SqlError> {
        use pockettsql_parser::{TokenKind, tokenize};
        let definitions = self.conn.prepare("SELECT definition FROM __sys_modules WHERE definition LIKE '%SCHEMABINDING%'")
            .and_then(|mut s| s.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>())
            .map_err(|e| self.map_sqlite_err(e))?;
        for definition in definitions {
            let tokens = tokenize(&definition)?;
            let names = |name: &str| tokens.iter().any(|t| matches!(&t.kind,
                TokenKind::Ident(id) | TokenKind::QuotedIdent(id) | TokenKind::BracketIdent(id) if id.same_name(name)));
            if names("SCHEMABINDING") && names(&meta.table_name) && column.is_none_or(names) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether another item has the new name. A change of case is no conflict.
    fn rename_conflicts(&self, target: &Target, new: &str) -> Result<bool, SqlError> {
        let exists = |sql: &str, args: &[&dyn rusqlite::ToSql]| self.conn
            .query_row(&format!("SELECT EXISTS({sql})"), args, |r| r.get::<_, bool>(0)).map_err(|e| self.map_sqlite_err(e));
        const OBJECT: &str = "SELECT 1 FROM __view_sys_objects WHERE schema_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS AND object_id<>?3";
        match target {
            Target::Column(meta, old) => Ok(!old.same_name(new)
                && meta.columns.iter().any(|c| c.name.same_name(new))),
            Target::Index(meta, old) => Ok(!old.same_name(new) && exists(
                "SELECT 1 FROM __sys_indexes WHERE object_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                &[&meta.object_id, &new])?),
            Target::Table(meta) => exists(OBJECT, &[&meta.schema_id, &new, &meta.object_id]),
            Target::Constraint(meta, _, old) => Ok(!old.same_name(new)
                && exists(OBJECT, &[&meta.schema_id, &new, &-1i64])?),
            Target::Row { catalog: "__sys_alias_types", schema, id, .. } => exists(
                "SELECT 1 FROM __sys_alias_types WHERE schema_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS AND user_type_id<>?3",
                &[schema, &new, id]),
            Target::Row { schema, id, .. } => exists(OBJECT, &[schema, &new, id]),
        }
    }
}
