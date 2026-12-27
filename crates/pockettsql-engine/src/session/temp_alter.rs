//! ALTER TABLE and constraint diagnostics for local temporary tables, which
//! have no rows in the system catalog.
use pockettsql_types::collation::Name;
use super::*;

use super::security_ddl::DuplicateKey;
use std::collections::BTreeMap;
use pockettsql_binder::{ScanIndex, TempSource, temp_copy_sql, temp_expression_sql};
use pockettsql_parser::{AlterTableAction, AlterTableStmt, CreateIndexStmt, IndexKind};

/// The declaration that produced the storage of a temporary table.
#[derive(Clone, Default)]
pub(super) struct TempDefinition {
    pub columns: Vec<ColumnDef>,
    pub constraints: Vec<TableConstraint>,
    /// Every index ever created. Only those that still exist are used.
    pub indexes: Vec<CreateIndexStmt>,
    /// Constraints that NOCHECK or DISABLE took out of storage.
    pub disabled: Vec<TableConstraint>,
    pub disabled_indexes: Vec<CreateIndexStmt>,
}

type CopyRows<'a> = &'a dyn Fn(&Session, &TableMeta) -> Result<(), SqlError>;

pub(super) enum InitialRows<'a> {
    /// The rows already contain generated values.
    Generated,
    Copied(&'a [Vec<SqlValue>]),
    Rebuilt(CopyRows<'a>),
}

/// SQL Server pads the name of a temporary table with a unique suffix.
pub(super) fn temp_full_name(table: &TableMeta) -> String {
    let name = &table.table_name;
    if name.starts_with('#') { format!("tempdb.dbo.{}", padded_name(table)) } else { name.clone() }
}

fn padded_name(table: &TableMeta) -> String {
    pockettsql_catalog::schema::temp_internal_name(&table.table_name, table.object_id)
}

/// The name in the catalog of tempdb. A table variable has a hexadecimal one.
fn catalog_name(name: &str, object_id: i64) -> String {
    if name.starts_with('@') {
        format!("#{:08X}", object_id.unsigned_abs())
    } else {
        pockettsql_catalog::schema::temp_internal_name(name, object_id)
    }
}

fn generated_name(kind: &str, table: &TableMeta) -> String {
    pockettsql_binder::ddl::generated_name(
        kind, &catalog_name(&table.table_name, table.object_id), None, table.object_id.unsigned_abs())
}

fn generated_column_name(kind: &str, table: &str, column: &str, object_id: i64, ordinal: usize) -> String {
    pockettsql_binder::ddl::generated_name(kind, table, Some(column), (object_id.unsigned_abs() << 8) + ordinal as u64)
}

impl TempDefinition {
    /// Give a name to every constraint that a statement can report.
    pub(super) fn named(table: &str, object_id: i64, columns: &[ColumnDef], constraints: &[TableConstraint]) -> Self {
        let table = catalog_name(table, object_id);
        let mut definition = Self { columns: columns.to_vec(), constraints: constraints.to_vec(), ..Self::default() };
        definition.constraints.retain(|constraint| match constraint {
            TableConstraint::Index(inline) => {
                definition.indexes.push(inline.on(ObjectName::single(table.as_str())));
                false
            }
            _ => true,
        });
        for (i, c) in definition.columns.iter_mut().enumerate() {
            if c.check_expr.is_some() && c.check_constraint_name.is_none() {
                c.check_constraint_name = Some(generated_column_name("CK", &table, &c.name, object_id, i));
            }
            if let Some(default) = &mut c.default_metadata && default.name.is_none() {
                default.name = Some(generated_column_name("DF", &table, &c.name, object_id, i));
            }
        }
        let count = definition.columns.len();
        for (i, constraint) in definition.constraints.iter_mut().enumerate() {
            if let TableConstraint::Check { name: name @ None, .. } = constraint {
                let short: String = table.chars().take(16).collect();
                *name = Some(format!("CK__{short}__{:08X}", (object_id.unsigned_abs() << 8) + (count + i) as u64));
            }
        }
        definition
    }
}

fn same(a: &str, b: &str) -> bool {
    a.same_name(b)
}

fn missing(action: &str, column: &str, table: &TableMeta) -> SqlError {
    SqlError::new(4924, 16, 1, format!(
        "ALTER TABLE {action} COLUMN failed because column '{column}' does not exist in table '{}'.", padded_name(table)))
}

fn chain(errors: Vec<SqlError>) -> Option<SqlError> {
    errors.into_iter().rev().reduce(|next, mut error| {
        error.trailing_info = Some(Box::new(next));
        error
    })
}

/// A change of type that keeps every value and every dependent key valid.
fn widens(old: &SqlType, new: &SqlType) -> bool {
    use SqlType::{NVarChar, VarBinary, VarChar};
    let grows = |a: &Option<_>, b: &Option<_>| a == b || a.zip(*b).is_some_and(|(a, b)| a <= b);
    match (old, new) {
        (VarChar(a), VarChar(b)) | (NVarChar(a), NVarChar(b)) | (VarBinary(a), VarBinary(b)) => grows(a, b),
        _ => old == new,
    }
}

#[derive(Clone, Copy)]
enum Dependent {
    Key,
    /// A default or CHECK constraint.
    Value,
    Computed,
}

struct Edit {
    definition: TempDefinition,
    /// The old column that fills each new column.
    origins: Vec<Option<String>>,
    /// CHECK expressions that the existing rows must satisfy.
    checks: Vec<(String, Expr)>,
}

impl Edit {
    fn position(&self, name: &str) -> Option<usize> {
        self.definition.columns.iter().position(|c| same(&c.name, name))
    }

    /// Objects that use a column, in the order in which the server names them.
    fn dependents(&self, session: &Session, column: &str) -> Vec<(Dependent, String)> {
        let columns = &self.definition.columns;
        let others: Vec<ColumnDef> = columns.iter().filter(|c| !same(&c.name, column)).cloned().collect();
        let uses = |expr: &Expr| temp_expression_sql(expr, &others, &session.conn).is_err()
            && temp_expression_sql(expr, columns, &session.conn).is_ok();
        let mut found = Vec::new();
        for index in self.definition.indexes.iter().chain(&self.definition.disabled_indexes) {
            let keyed = index.columns.iter().any(|c| match &c.expr {
                Expr::Ident(name) | Expr::QuotedIdent(name) => same(name, column),
                Expr::CompoundIdent(parts) => parts.last().is_some_and(|name| same(name, column)),
                _ => false,
            });
            if keyed || index.included_columns.iter().any(|c| same(c, column)) || index.where_clause.as_ref().is_some_and(uses) {
                found.push((Dependent::Key, format!("The index '{}' is dependent on column '{column}'.", index.name)));
            }
        }
        let object = |name: &Option<String>| format!(
            "The object '{}' is dependent on column '{column}'.", name.as_deref().unwrap_or_default());
        for c in columns {
            let own = same(&c.name, column);
            if own && c.is_primary_key { found.push((Dependent::Key, object(&c.pk_constraint_name))); }
            if own && c.is_unique { found.push((Dependent::Key, object(&c.uq_constraint_name))); }
            if own && c.default.is_some() {
                found.push((Dependent::Value, object(&c.default_metadata.as_ref().and_then(|d| d.name.clone()))));
            }
            if c.check_expr.as_ref().is_some_and(uses) { found.push((Dependent::Value, object(&c.check_constraint_name))); }
        }
        for constraint in self.definition.constraints.iter().chain(&self.definition.disabled) {
            match constraint {
                TableConstraint::PrimaryKey { name, columns, .. } | TableConstraint::Unique { name, columns, .. }
                    if columns.iter().any(|c| same(c, column)) => found.push((Dependent::Key, object(name))),
                TableConstraint::Check { name, expr } if uses(expr) => found.push((Dependent::Value, object(name))),
                _ => {}
            }
        }
        for c in columns {
            if c.computed_expr.as_ref().is_some_and(uses) {
                found.push((Dependent::Computed, format!("The column '{}' is dependent on column '{column}'.", c.name)));
            }
        }
        found
    }

    fn require_independent(
        &self, session: &Session, action: &str, column: &str, blocks: impl Fn(Dependent) -> bool,
    ) -> Result<(), SqlError> {
        let dependents = self.dependents(session, column);
        if !dependents.iter().any(|(kind, _)| blocks(*kind)) {
            return Ok(());
        }
        let mut errors: Vec<_> = dependents.into_iter()
            .map(|(_, message)| SqlError::new(5074, 16, 1, message)).collect();
        errors.push(SqlError::new(4922, 16, 9, format!(
            "ALTER TABLE {action} COLUMN {column} failed because one or more objects access this column.")));
        chain(errors).map_or(Ok(()), Err)
    }

    fn add_column(&mut self, column: &ColumnDef, table: &TableMeta, populated: bool) -> Result<(), SqlError> {
        if self.position(&column.name).is_some() {
            return Err(SqlError::new(2705, 16, 4, format!(
                "Column names in each table must be unique. Column name '{}' in table '{}' is specified more than once.",
                column.name, table.table_name)));
        }
        let filled = column.default.is_some() || column.identity.is_some() || column.computed_expr.is_some()
            || column.sql_type == SqlType::RowVersion;
        if populated && column.nullable == Some(false) && !filled {
            return Err(SqlError::new(4901, 16, 1, format!(
                "ALTER TABLE only allows columns to be added that can contain nulls, or have a DEFAULT definition specified, or the column being added is an identity or timestamp column, or alternatively if none of the previous conditions are satisfied the table must be empty to allow addition of this column. Column '{}' cannot be added to non-empty table '{}' because it does not satisfy these conditions.",
                column.name, table.table_name)));
        }
        if column.is_primary_key {
            self.require_no_primary_key(table)?;
        }
        if let Some(expr) = &column.check_expr {
            self.checks.push((column.check_constraint_name.clone().unwrap_or_default(), expr.clone()));
        }
        self.definition.columns.push(column.clone());
        self.origins.push(None);
        Ok(())
    }

    fn require_no_primary_key(&self, table: &TableMeta) -> Result<(), SqlError> {
        let exists = self.definition.columns.iter().any(|c| c.is_primary_key)
            || self.definition.constraints.iter().any(|c| matches!(c, TableConstraint::PrimaryKey { .. }));
        if exists {
            return Err(SqlError::constraint_creation(1779, 0, format!(
                "Table '{}' already has a primary key defined on it.", table.table_name)));
        }
        Ok(())
    }

    fn add_constraint(&mut self, constraint: &TableConstraint, check: bool, table: &TableMeta) -> Result<(), SqlError> {
        match constraint {
            TableConstraint::Index(_) => return Err(pockettsql_binder::ddl::index_not_allowed()),
            TableConstraint::PrimaryKey { columns, .. } => {
                self.require_no_primary_key(table)?;
                for name in columns {
                    if let Some(i) = self.position(name)
                        && !(self.definition.columns[i].nullable == Some(false) || self.definition.columns[i].identity.is_some())
                    {
                        return Err(SqlError::constraint_creation(8111, 1, format!(
                            "Cannot define PRIMARY KEY constraint on nullable column in table '{}'.", table.table_name)));
                    }
                }
            }
            TableConstraint::Check { name, expr } if check =>
                self.checks.push((name.clone().unwrap_or_default(), expr.clone())),
            TableConstraint::Default { name, definition, column, expr } => {
                let i = self.position(column).ok_or_else(|| SqlError::invalid_column(column))?;
                let target = &mut self.definition.columns[i];
                if target.default.is_some() {
                    return Err(SqlError::constraint_creation(1781, 1, "Column already has a DEFAULT bound to it."));
                }
                target.default = Some(expr.clone());
                target.default_metadata = Some(Box::new(pockettsql_parser::DefaultMetadata {
                    with_values: false, repeated: false, name: name.clone(), definition: definition.clone(),
                }));
                return Ok(());
            }
            _ => {}
        }
        self.definition.constraints.push(constraint.clone());
        Ok(())
    }

    fn drop_constraint(&mut self, name: &str) -> bool {
        let named = |n: &Option<String>| n.as_deref().is_some_and(|n| same(n, name));
        let held = |c: &TableConstraint| match c {
            TableConstraint::PrimaryKey { name, .. } | TableConstraint::Unique { name, .. }
            | TableConstraint::ForeignKey { name, .. } | TableConstraint::Check { name, .. }
            | TableConstraint::Default { name, .. } => !named(name),
            TableConstraint::Index(_) => true,
        };
        for list in [&mut self.definition.constraints, &mut self.definition.disabled] {
            let before = list.len();
            list.retain(held);
            if list.len() != before {
                return true;
            }
        }
        for c in &mut self.definition.columns {
            if c.is_primary_key && named(&c.pk_constraint_name) {
                c.is_primary_key = false;
                // The column keeps the NOT NULL that the key implied.
                c.nullable = Some(false);
            } else if c.is_unique && named(&c.uq_constraint_name) {
                c.is_unique = false;
            } else if c.check_expr.is_some() && named(&c.check_constraint_name) {
                c.check_expr = None;
            } else if c.default_metadata.as_ref().is_some_and(|d| named(&d.name)) {
                c.default = None;
                c.default_metadata = None;
            } else if c.references.is_some() && named(&c.fk_constraint_name) {
                c.references = None;
            } else {
                continue;
            }
            return true;
        }
        false
    }

    /// ALTER TABLE NOCHECK and CHECK CONSTRAINT.
    fn toggle(&mut self, only: Option<&str>, enable: bool, validate: bool) -> Result<(), SqlError> {
        let chosen = |name: &Option<String>| only.is_none_or(|only| name.as_deref().is_some_and(|n| same(n, only)));
        let definition = &mut self.definition;
        let mut checks: Vec<TableConstraint> = Vec::new();
        for column in &mut definition.columns {
            if column.check_expr.is_some() && chosen(&column.check_constraint_name) {
                checks.extend(column.check_expr.take().map(|expr| TableConstraint::Check { name: column.check_constraint_name.take(), expr }));
            }
        }
        for list in [&mut definition.constraints, &mut definition.disabled] {
            let (found, kept) = std::mem::take(list).into_iter()
                .partition(|c| matches!(c, TableConstraint::Check { name, .. } if chosen(name)));
            *list = kept;
            let found: Vec<TableConstraint> = found;
            checks.extend(found);
        }
        if let Some(name) = only.filter(|_| checks.is_empty()) {
            let known = definition.columns.iter()
                .flat_map(|c| [c.pk_constraint_name.as_ref(), c.uq_constraint_name.as_ref(), c.default_metadata.as_ref().and_then(|d| d.name.as_ref())])
                .chain(definition.constraints.iter().chain(&definition.disabled).map(|c| match c {
                    TableConstraint::PrimaryKey { name, .. } | TableConstraint::Unique { name, .. } | TableConstraint::Default { name, .. } => name.as_ref(),
                    _ => None,
                })).flatten().any(|n| same(n, name));
            let error = if known {
                SqlError::new(11415, 16, 1, format!(
                    "Object '{name}' cannot be disabled or enabled. This action applies only to foreign key and check constraints."))
            } else {
                SqlError::new(4917, 16, 0, format!("Constraint '{name}' does not exist."))
            };
            return Err(error.followed_by(SqlError::new(4916, 16, 0, "Could not enable or disable the constraint. See previous errors.")));
        }
        if enable && validate {
            self.checks.extend(checks.iter().filter_map(|c| match c {
                TableConstraint::Check { name, expr } => Some((name.clone().unwrap_or_default(), expr.clone())),
                _ => None,
            }));
        }
        if enable { &mut definition.constraints } else { &mut definition.disabled }.extend(checks);
        Ok(())
    }

    /// ALTER INDEX DISABLE. Return false if a clustered index is among them.
    fn disable_indexes(&mut self, only: Option<&str>) -> bool {
        let chosen = |name: Option<&str>| only.is_none_or(|only| name.is_some_and(|n| same(n, only)));
        let definition = &mut self.definition;
        for column in &mut definition.columns {
            if column.is_primary_key && chosen(column.pk_constraint_name.as_deref()) {
                if column.pk_clustered != Some(false) {
                    return false;
                }
                column.is_primary_key = false;
                column.nullable = Some(false);
                definition.disabled.push(TableConstraint::PrimaryKey {
                    name: column.pk_constraint_name.take(), columns: vec![column.name.clone()], clustered: Some(false),
                    descending: vec![false], ignore_dup_key: column.ignore_dup_key, data_space: None,
                });
            } else if column.is_unique && chosen(column.uq_constraint_name.as_deref()) {
                if column.uq_clustered {
                    return false;
                }
                column.is_unique = false;
                definition.disabled.push(TableConstraint::Unique {
                    name: column.uq_constraint_name.take(), columns: vec![column.name.clone()], clustered: Some(false),
                    descending: vec![false], ignore_dup_key: column.ignore_dup_key, data_space: None,
                });
            }
        }
        for constraint in std::mem::take(&mut definition.constraints) {
            let clustered = match &constraint {
                TableConstraint::PrimaryKey { name, clustered, .. } if chosen(name.as_deref()) => *clustered != Some(false),
                TableConstraint::Unique { name, clustered, .. } if chosen(name.as_deref()) => *clustered == Some(true),
                _ => {
                    definition.constraints.push(constraint);
                    continue;
                }
            };
            if clustered {
                return false;
            }
            definition.disabled.push(constraint);
        }
        for index in std::mem::take(&mut definition.indexes) {
            if !chosen(Some(&index.name)) {
                definition.indexes.push(index);
            } else if index.clustered {
                return false;
            } else {
                definition.disabled_indexes.push(index);
            }
        }
        true
    }

    /// ALTER INDEX REBUILD.
    fn enable_indexes(&mut self, only: Option<&str>) {
        let chosen = |name: Option<&str>| only.is_none_or(|only| name.is_some_and(|n| same(n, only)));
        let definition = &mut self.definition;
        for constraint in std::mem::take(&mut definition.disabled) {
            let back = matches!(&constraint, TableConstraint::PrimaryKey { name, .. } | TableConstraint::Unique { name, .. } if chosen(name.as_deref()));
            if back { &mut definition.constraints } else { &mut definition.disabled }.push(constraint);
        }
        for index in std::mem::take(&mut definition.disabled_indexes) {
            if chosen(Some(&index.name)) { &mut definition.indexes } else { &mut definition.disabled_indexes }.push(index);
        }
    }

    fn apply(&mut self, session: &Session, action: &AlterTableAction, table: &TableMeta, populated: bool) -> Result<(), SqlError> {
        match action {
            AlterTableAction::AddColumn(column) => self.add_column(column, table, populated),
            AlterTableAction::DropColumn { name, if_exists } => {
                let Some(i) = self.position(name) else {
                    return if *if_exists { Ok(()) } else { Err(missing("DROP", name, table)) };
                };
                self.require_independent(session, "DROP", name, |_| true)?;
                self.definition.columns.remove(i);
                self.origins.remove(i);
                Ok(())
            }
            AlterTableAction::AlterColumn(column) => {
                let i = self.position(&column.name).ok_or_else(|| missing("ALTER", &column.name, table))?;
                let (new_type, _) = resolve_sql_type_alias(&session.conn, &column.sql_type)?;
                let (old_type, _) = resolve_sql_type_alias(&session.conn, &self.definition.columns[i].sql_type)?;
                let widens = widens(&old_type, &new_type);
                let rejects_null = column.nullable == Some(false) && self.definition.columns[i].nullable != Some(false);
                self.require_independent(session, "ALTER", &column.name, |kind| match kind {
                    Dependent::Key => !widens || rejects_null,
                    Dependent::Value => !widens,
                    Dependent::Computed => true,
                })?;
                let target = &mut self.definition.columns[i];
                target.sql_type = column.sql_type.clone();
                target.nullable = column.nullable.or(Some(target.nullable != Some(false)));
                if column.collation.is_some() {
                    target.collation.clone_from(&column.collation);
                }
                let stored: Vec<SqlType> = self.definition.columns.iter()
                    .filter(|c| c.computed_expr.is_none() && !c.is_sparse)
                    .map(|c| resolve_sql_type_alias(&session.conn, &c.sql_type).map_or_else(|_| c.sql_type.clone(), |(t, _)| t))
                    .collect();
                pockettsql_binder::ddl::check_row_size(&table.table_name, stored.iter())?;
                Ok(())
            }
            AlterTableAction::AddConstraint(constraint) => self.add_constraint(constraint, true, table),
            AlterTableAction::AddConstraintWithCheck { constraint, with_check } =>
                self.add_constraint(constraint, *with_check, table),
            AlterTableAction::DropConstraint { name, if_exists } => {
                if self.drop_constraint(name) || *if_exists {
                    return Ok(());
                }
                chain(vec![
                    SqlError::new(3728, 16, 1, format!("'{name}' is not a constraint.")),
                    SqlError::new(3727, 16, 0, "Could not drop constraint. See previous errors."),
                ]).map_or(Ok(()), Err)
            }
            AlterTableAction::ToggleConstraint { with_check, enable, constraint } =>
                self.toggle(constraint.as_deref(), *enable, *with_check == Some(true)),
            // The new storage is the rebuilt table.
            AlterTableAction::Rebuild { .. } => Ok(()),
            _ => Err(SqlError::internal("This ALTER TABLE action is unsupported for a temporary table.")),
        }
    }
}

impl Session {
    /// The keys and indexes that ALTER INDEX and CREATE STATISTICS can name.
    fn temp_index_names(&self, table: &TableMeta) -> Result<Vec<String>, SqlError> {
        let Some(definition) = self.cold().temp_definitions.get(&table.physical_name) else { return Ok(Vec::new()) };
        let mut names = Vec::new();
        for c in &definition.columns {
            if c.is_primary_key {
                names.push(self.temp_key(table, c.pk_constraint_name.as_ref(), true, vec![c.name.clone()]).name);
            }
            if c.is_unique {
                names.push(self.temp_key(table, c.uq_constraint_name.as_ref(), false, vec![c.name.clone()]).name);
            }
        }
        for c in definition.constraints.iter().chain(&definition.disabled) {
            match c {
                TableConstraint::PrimaryKey { name, columns, .. } => {
                    names.push(self.temp_key(table, name.as_ref(), true, columns.clone()).name);
                }
                TableConstraint::Unique { name, columns, .. } => {
                    names.push(self.temp_key(table, name.as_ref(), false, columns.clone()).name);
                }
                _ => {}
            }
        }
        let indexes = self.live_temp_indexes(table, &definition.indexes)?;
        names.extend(indexes.into_iter().map(|i| i.name));
        names.extend(definition.disabled_indexes.iter().map(|i| i.name.clone()));
        Ok(names)
    }

    fn ensure_temp_index_opts_table(&self) -> Result<(), SqlError> {
        self.conn
            .execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS __pql_temp_index_opts (
                    physical TEXT NOT NULL,
                    index_name TEXT NOT NULL COLLATE NOCASE,
                    ignore_dup_key INTEGER NOT NULL,
                    PRIMARY KEY (physical, index_name)
                )",
            )
            .map_err(|e| self.map_sqlite_err(e))
    }

    fn temp_index_ignore_overrides(&self, physical: &str) -> Result<HashMap<String, bool>, SqlError> {
        let has_tbl: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type='table' AND name='__pql_temp_index_opts')",
                [],
                |r| r.get(0),
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        if !has_tbl {
            return Ok(HashMap::new());
        }
        let mut stmt = self
            .conn
            .prepare_cached("SELECT index_name, ignore_dup_key FROM temp.__pql_temp_index_opts WHERE physical = ?1")
            .map_err(|e| self.map_sqlite_err(e))?;
        let mut out = HashMap::new();
        let rows = stmt
            .query_map(params![physical], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
            })
            .map_err(|e| self.map_sqlite_err(e))?;
        for row in rows {
            let (name, val) = row.map_err(|e| self.map_sqlite_err(e))?;
            out.insert(name.to_ascii_lowercase(), val);
        }
        Ok(out)
    }

    /// SQLite keeps its indexes in order, so that only a disabled one is built again.
    pub(super) fn alter_temp_index(
        &mut self, table: &TableMeta, index: Option<&str>, action: AlterIndexAction, ignore_dup_key: Option<bool>,
    ) -> Result<(), SqlError> {
        if let Some(name) = index
            && !self.temp_index_names(table)?.iter().any(|known| same(known, name))
        {
            return Err(SqlError::new(2727, 11, 1, format!("Cannot find index '{name}'.")));
        }
        let unsupported = || SqlError::internal("This ALTER INDEX action is unsupported for a temporary table.");
        let mut edit = self.temp_edit(table)?;
        if let Some(ignore) = ignore_dup_key {
            let chosen = |name: Option<&str>| index.is_none_or(|only| name.is_some_and(|n| same(n, only)));
            for idx in &edit.definition.disabled_indexes {
                if chosen(Some(&idx.name)) {
                    return Err(SqlError::new(
                        1973,
                        16,
                        1,
                        format!(
                            "Cannot perform the specified operation on disabled index '{}' on table '{}'.",
                            idx.name, table.table_name
                        ),
                    ));
                }
            }
            for c in &edit.definition.columns {
                if c.is_primary_key {
                    let nm = self.temp_key(table, c.pk_constraint_name.as_ref(), true, vec![c.name.clone()]).name;
                    if chosen(Some(&nm)) {
                        return Err(SqlError::new(
                            1979,
                            16,
                            1,
                            format!(
                                "Cannot use index option ignore_dup_key to alter index '{nm}' as it enforces a primary or unique constraint."
                            ),
                        ));
                    }
                }
                if c.is_unique {
                    let nm = self.temp_key(table, c.uq_constraint_name.as_ref(), false, vec![c.name.clone()]).name;
                    if chosen(Some(&nm)) {
                        return Err(SqlError::new(
                            1979,
                            16,
                            1,
                            format!(
                                "Cannot use index option ignore_dup_key to alter index '{nm}' as it enforces a primary or unique constraint."
                            ),
                        ));
                    }
                }
            }
            for c in &edit.definition.constraints {
                let (name, primary, cols) = match c {
                    TableConstraint::PrimaryKey { name, columns, .. } => (name.as_ref(), true, columns),
                    TableConstraint::Unique { name, columns, .. } => (name.as_ref(), false, columns),
                    _ => continue,
                };
                let cname = self.temp_key(table, name, primary, cols.clone()).name;
                if chosen(Some(&cname)) {
                    return Err(SqlError::new(
                        1979,
                        16,
                        1,
                        format!(
                            "Cannot use index option ignore_dup_key to alter index '{cname}' as it enforces a primary or unique constraint."
                        ),
                    ));
                }
            }
            let mut updated = Vec::new();
            for idx in &edit.definition.indexes {
                if chosen(Some(&idx.name)) {
                    if ignore && !idx.unique {
                        return Err(SqlError::new(
                            1915,
                            16,
                            1,
                            format!(
                                "Cannot alter a non-unique index with ignore_dup_key index option. Index '{}' is non-unique.",
                                idx.name
                            ),
                        ));
                    }
                    if idx.ignore_dup_key != ignore {
                        updated.push(idx.name.clone());
                    }
                }
            }
            if !updated.is_empty() {
                self.ensure_temp_index_opts_table()?;
                for idx_name in &updated {
                    self.conn
                        .execute(
                            "INSERT OR REPLACE INTO temp.__pql_temp_index_opts (physical, index_name, ignore_dup_key) VALUES (?1, ?2, ?3)",
                            params![table.physical_name, idx_name, i64::from(ignore)],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                }
                self.refresh_temp_ignored_keys(table)?;
            }
            return Ok(());
        }
        let held = edit.definition.disabled.len() + edit.definition.disabled_indexes.len();
        match action {
            AlterIndexAction::Disable => if !edit.disable_indexes(index) {
                return Err(unsupported());
            },
            AlterIndexAction::Rebuild => edit.enable_indexes(index),
            _ => return Ok(()),
        }
        if held == edit.definition.disabled.len() + edit.definition.disabled_indexes.len() {
            return Ok(());
        }
        self.replace_temp_table(table.clone(), &edit).map_err(|error| if error.number == 1505 {
            let message = error.message.replacen(&format!("'tempdb.{}'", table.table_name), &format!("'dbo.{}'", padded_name(table)), 1);
            SqlError::new(1505, 16, 1, message).with_origin(pockettsql_types::error::ErrorOrigin::ColumnRewrite)
        } else {
            error
        })
    }

    pub(super) fn ensure_temp_stats_table(&self) -> Result<(), SqlError> {
        self.conn
            .execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS __pql_temp_stats (
                    physical TEXT NOT NULL,
                    name TEXT NOT NULL COLLATE NOCASE,
                    PRIMARY KEY (physical, name)
                )",
            )
            .map_err(|e| self.map_sqlite_err(e))
    }

    fn temp_stat_exists(&self, physical: &str, name: &str) -> Result<bool, SqlError> {
        let has_tbl: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type='table' AND name='__pql_temp_stats')",
                [],
                |r| r.get(0),
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        if !has_tbl {
            return Ok(false);
        }
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM temp.__pql_temp_stats WHERE physical = ?1 AND name = ?2 COLLATE NOCASE)",
                params![physical, name],
                |r| r.get(0),
            )
            .map_err(|e| self.map_sqlite_err(e))
    }

    /// Return false when the table is not a temporary one.
    pub(super) fn create_temp_statistics(&mut self, name: &str, target: &ObjectName, columns: &[String]) -> Result<bool, SqlError> {
        if !target.table_name().starts_with('#') {
            return Ok(false);
        }
        let missing = || SqlError::missing_ddl_target(&target.display(), 12);
        let table = self.cold().temp_tables.get(&target.table_name().name_key()).cloned().ok_or_else(missing)?;
        let indexed = self.temp_index_names(&table)?;
        if indexed.iter().any(|known| same(known, name)) || self.temp_stat_exists(&table.physical_name, name)? {
            return Err(SqlError::statistics_exist(&padded_name(&table), name));
        }
        if let Some(column) = columns.iter().find(|c| !table.columns.iter().any(|known| same(&known.name, c))) {
            return Err(SqlError::missing_key_column(column));
        }
        self.ensure_temp_stats_table()?;
        self.conn
            .execute(
                "INSERT INTO temp.__pql_temp_stats (physical, name) VALUES (?1, ?2)",
                params![table.physical_name, name],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok(true)
    }

    /// Return false when the table is not a temporary one.
    pub(super) fn drop_temp_statistics(&mut self, target: &ObjectName, name: &str) -> Result<bool, SqlError> {
        if !target.table_name().starts_with('#') {
            return Ok(false);
        }
        let missing = |state| SqlError::missing_statistics(&target.display(), name, state);
        let physical = self
            .cold()
            .temp_tables
            .get(&target.table_name().name_key())
            .ok_or_else(|| missing(6))?
            .physical_name
            .clone();
        if !self.temp_stat_exists(&physical, name)? {
            return Err(missing(7));
        }
        self.conn
            .execute(
                "DELETE FROM temp.__pql_temp_stats WHERE physical = ?1 AND name = ?2 COLLATE NOCASE",
                params![physical, name],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok(true)
    }

    pub(super) fn temp_table_by_storage(&self, physical: &str) -> Option<&TableMeta> {
        self.cold().temp_tables.values().find(|t| t.physical_name == physical)
    }

    /// The indexes that hold every row, with id 1 for the clustered one.
    pub(super) fn temp_scan_indexes(&self, table: &TableMeta) -> Result<Option<BTreeMap<i64, ScanIndex>>, SqlError> {
        let Some(definition) = self.cold().temp_definitions.get(&table.physical_name) else { return Ok(None) };
        let mut found: Vec<(Option<bool>, bool, ScanIndex)> = Vec::new();
        let ascending = |name: &String| vec![(name.clone(), true)];
        for column in &definition.columns {
            if column.is_primary_key {
                found.push((column.pk_clustered, true, ScanIndex { key: ascending(&column.name), included: Vec::new(), unique: true }));
            }
            if column.is_unique {
                found.push((column.uq_clustered.then_some(true), false, ScanIndex { key: ascending(&column.name), included: Vec::new(), unique: true }));
            }
        }
        for constraint in &definition.constraints {
            let (columns, clustered, descending, primary) = match constraint {
                TableConstraint::PrimaryKey { columns, clustered, descending, .. } => (columns, clustered, descending, true),
                TableConstraint::Unique { columns, clustered, descending, .. } => (columns, clustered, descending, false),
                _ => continue,
            };
            let key = columns.iter().enumerate()
                .map(|(i, name)| (name.clone(), !descending.get(i).copied().unwrap_or(false))).collect();
            found.push((*clustered, primary, ScanIndex { key, included: Vec::new(), unique: true }));
        }
        if !definition.indexes.is_empty() {
            for index in self.live_temp_indexes(table, &definition.indexes)? {
                if index.where_clause.is_some() || index.kind != IndexKind::Rows {
                    continue;
                }
                let key = index_columns(&index).into_iter().zip(index.columns.iter().map(|c| c.asc)).collect();
                found.push((Some(index.clustered), false, ScanIndex { key, included: index.included_columns, unique: index.unique }));
            }
        }
        // A primary key is clustered unless it or another index says otherwise.
        let clustered = found.iter().position(|(clustered, ..)| *clustered == Some(true))
            .or_else(|| found.iter().position(|(clustered, primary, _)| *primary && clustered.is_none()));
        let mut id = 1;
        Ok(Some(found.into_iter().enumerate().map(|(at, (.., index))| {
            if Some(at) == clustered {
                return (1, index);
            }
            id += 1;
            (id, index)
        }).collect()))
    }

    /// The rows of `sys.indexes` for one table.
    pub(super) fn index_rows(&self, table: &TableMeta) -> Vec<serde_json::Value> {
        struct Found { name: String, clustered: Option<bool>, primary: bool, constraint: bool, unique: bool, ignores: bool, filter: bool }
        let Some(definition) = self.cold().temp_definitions.get(&table.physical_name) else { return Vec::new() };
        let mut found = Vec::new();
        let named = |given: Option<&String>, primary: bool, columns: Vec<String>| self.temp_key(table, given, primary, columns).name;
        for c in &definition.columns {
            let key = |given: Option<&String>, primary| named(given, primary, vec![c.name.clone()]);
            if c.is_primary_key {
                found.push(Found { name: key(c.pk_constraint_name.as_ref(), true), clustered: c.pk_clustered, primary: true, constraint: false, unique: true, ignores: false, filter: false });
            }
            if c.is_unique {
                found.push(Found { name: key(c.uq_constraint_name.as_ref(), false), clustered: c.uq_clustered.then_some(true), primary: false, constraint: true, unique: true, ignores: false, filter: false });
            }
        }
        for constraint in &definition.constraints {
            let (TableConstraint::PrimaryKey { name, columns, clustered, ignore_dup_key, .. }
                | TableConstraint::Unique { name, columns, clustered, ignore_dup_key, .. }) = constraint else { continue };
            let primary = matches!(constraint, TableConstraint::PrimaryKey { .. });
            found.push(Found { name: named(name.as_ref(), primary, columns.clone()), clustered: *clustered, primary, constraint: !primary,
                unique: true, ignores: *ignore_dup_key, filter: false });
        }
        for index in self.live_temp_indexes(table, &definition.indexes).unwrap_or_default() {
            found.push(Found { clustered: Some(index.clustered), primary: false, constraint: false, unique: index.unique,
                ignores: index.ignore_dup_key, filter: index.where_clause.is_some(), name: index.name });
        }
        let clustered = found.iter().position(|f| f.clustered == Some(true))
            .or_else(|| found.iter().position(|f| f.primary && f.clustered.is_none()));
        let row = |id: i32, kind: i32, text: &str, found: Option<&Found>| {
            let is = |test: fn(&Found) -> bool| i32::from(found.is_some_and(test));
            serde_json::json!({
                "object_id": table.object_id, "name": found.map(|f| &f.name), "index_id": id, "type": kind, "type_desc": text,
                "is_unique": is(|f| f.unique), "data_space_id": 1, "ignore_dup_key": is(|f| f.ignores), "is_primary_key": is(|f| f.primary),
                "is_unique_constraint": is(|f| f.constraint), "allow_row_locks": 1, "allow_page_locks": 1, "has_filter": is(|f| f.filter),
            })
        };
        let mut id = 1;
        let mut rows = match clustered { None => vec![row(0, 0, "HEAP", None)], Some(_) => Vec::new() };
        for (at, index) in found.iter().enumerate() {
            if Some(at) == clustered {
                rows.push(row(1, 1, "CLUSTERED", Some(index)));
            } else {
                id += 1;
                rows.push(row(id, 2, "NONCLUSTERED", Some(index)));
            }
        }
        rows
    }

    pub(super) fn temp_clustered_key(&self, table: &TableMeta) -> Vec<String> {
        let Some(definition) = self.cold().temp_definitions.get(&table.physical_name) else {
            return Vec::new();
        };
        if let Some(index) = definition.indexes.iter().rev().find(|i| i.clustered) {
            return index_columns(index);
        }
        let explicit = definition.columns.iter().find(|c| c.uq_clustered).map(|c| vec![c.name.clone()])
            .or_else(|| definition.constraints.iter().find_map(|c| match c {
                TableConstraint::Unique { columns, clustered: Some(true), .. } => Some(columns.clone()),
                _ => None,
            }));
        explicit.or_else(|| {
            definition.columns.iter().find(|c| c.is_primary_key && c.pk_clustered != Some(false)).map(|c| vec![c.name.clone()])
        }).or_else(|| definition.constraints.iter().find_map(|c| match c {
            TableConstraint::PrimaryKey { columns, clustered, .. } if *clustered != Some(false) => Some(columns.clone()),
            _ => None,
        })).unwrap_or_default()
    }

    /// Columns of unique keys, and whether a filter belongs to one of the keys.
    pub(super) fn temp_key_columns(&self, table: &TableMeta) -> (Vec<String>, bool) {
        let Some(definition) = self.cold().temp_definitions.get(&table.physical_name) else {
            return (Vec::new(), false);
        };
        let mut names: Vec<String> = definition.columns.iter()
            .filter(|c| c.is_primary_key || c.is_unique).map(|c| c.name.clone()).collect();
        for constraint in &definition.constraints {
            if let TableConstraint::PrimaryKey { columns, .. } | TableConstraint::Unique { columns, .. } = constraint {
                names.extend(columns.iter().cloned());
            }
        }
        let unique = || definition.indexes.iter().filter(|i| i.unique);
        names.extend(unique().flat_map(index_columns));
        (names, unique().any(|i| i.where_clause.is_some()))
    }

    fn temp_key(&self, table: &TableMeta, name: Option<&String>, primary: bool, columns: Vec<String>) -> DuplicateKey {
        DuplicateKey {
            oid: table.object_id,
            schema: "dbo".into(),
            table: table.table_name.clone(),
            name: name.cloned().unwrap_or_else(|| generated_name(if primary { "PK" } else { "UQ" }, table)),
            primary,
            constraint: true,
            columns,
        }
    }

    pub(super) fn temp_duplicate_key(&self, physical: &str, columns: &[String]) -> Option<DuplicateKey> {
        let table = self.temp_table_by_storage(physical)?;
        let definition = self.cold().temp_definitions.get(physical)?;
        let matches = |names: &[String]| names.len() == columns.len()
            && names.iter().zip(columns).all(|(a, b)| same(a, b));
        for c in &definition.columns {
            if matches(std::slice::from_ref(&c.name)) && (c.is_primary_key || c.is_unique) {
                let name = if c.is_primary_key { &c.pk_constraint_name } else { &c.uq_constraint_name };
                return Some(self.temp_key(table, name.as_ref(), c.is_primary_key, columns.to_vec()));
            }
        }
        for constraint in &definition.constraints {
            match constraint {
                TableConstraint::PrimaryKey { name, columns: keys, .. } if matches(keys) =>
                    return Some(self.temp_key(table, name.as_ref(), true, columns.to_vec())),
                TableConstraint::Unique { name, columns: keys, .. } if matches(keys) =>
                    return Some(self.temp_key(table, name.as_ref(), false, columns.to_vec())),
                _ => {}
            }
        }
        definition.indexes.iter().rev().find_map(|index| {
            let keys = index_columns(index);
            (index.unique && matches(&keys)).then(|| DuplicateKey {
                constraint: false, name: index.name.clone(), ..self.temp_key(table, None, false, keys)
            })
        })
    }

    /// Resolve the guard index that enforces a key with NULL values.
    pub(super) fn temp_guard_key(&self, oid: i64, guard: &str, constraint: bool) -> Option<DuplicateKey> {
        let table = self.cold().temp_tables.values().find(|t| t.object_id == oid)?;
        let definition = self.cold().temp_definitions.get(&table.physical_name)?;
        if !constraint {
            let index = definition.indexes.iter().rev().find(|i| same(&i.name, guard))?;
            return self.temp_duplicate_key(&table.physical_name, &index_columns(index));
        }
        let position = |prefix: &str| guard.strip_prefix(prefix).and_then(|n| n.parse::<usize>().ok());
        if let Some(column) = position("col_").and_then(|i| definition.columns.get(i)) {
            let name = if column.is_primary_key { &column.pk_constraint_name } else { &column.uq_constraint_name };
            return Some(self.temp_key(table, name.as_ref(), column.is_primary_key, vec![column.name.clone()]));
        }
        match definition.constraints.get(position("key_")?)? {
            TableConstraint::Unique { name, columns, .. } =>
                Some(self.temp_key(table, name.as_ref(), false, columns.clone())),
            TableConstraint::PrimaryKey { name, columns, .. } =>
                Some(self.temp_key(table, name.as_ref(), true, columns.clone())),
            _ => None,
        }
    }

    pub(super) fn temp_check_violation(&self, name: &str, verb: &str) -> Option<SqlError> {
        let target = self.cold().current_dml_target_oid;
        let mut tables: Vec<_> = self.cold().temp_tables.values()
            .filter(|t| target.is_none_or(|oid| oid == t.object_id)).collect();
        tables.sort_by_key(|t| t.object_id);
        tables.into_iter().find_map(|table| {
            let definition = self.cold().temp_definitions.get(&table.physical_name)?;
            let column = definition.columns.iter().find(|c| c.check_expr.is_some()
                && c.check_constraint_name.as_deref().is_some_and(|n| same(n, name)));
            let expr = match column {
                Some(column) => column.check_expr.as_ref(),
                None => definition.constraints.iter().find_map(|c| match c {
                    TableConstraint::Check { name: Some(n), expr } if same(n, name) => Some(expr),
                    _ => None,
                }),
            }?;
            Some(self.check_violation(verb, name, table, &definition.columns, expr))
        })
    }

    /// The message names a column only when the expression uses exactly one.
    fn check_violation(&self, verb: &str, name: &str, table: &TableMeta, columns: &[ColumnDef], expr: &Expr) -> SqlError {
        let used: Vec<_> = columns.iter().filter(|c| {
            let others: Vec<ColumnDef> = columns.iter().filter(|o| o.name != c.name).cloned().collect();
            temp_expression_sql(expr, &others, &self.conn).is_err()
        }).collect();
        let column = match used.as_slice() {
            [one] if table.table_name.starts_with('#') => format!(", column '{}'", one.name),
            _ => String::new(),
        };
        SqlError::new(547, 16, 0, format!(
            "The {verb} statement conflicted with the CHECK constraint \"{name}\". The conflict occurred in database \"tempdb\", table \"{}{}\"{column}.",
            if table.table_name.starts_with("##") { "dbo." } else { "" }, table.table_name))
    }

    pub(super) fn alter_temp_table(&mut self, stmt: &AlterTableStmt) -> Result<(), SqlError> {
        let key = stmt.name.table_name().name_key();
        let old = self.cold().temp_tables.get(&key).cloned().ok_or_else(|| SqlError::new(4902, 16, 1, format!(
            "Cannot find the object \"{}\" because it does not exist or you do not have permissions.", stmt.name.table_name())))?;
        let populated: bool = self.conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM temp.{})", sqlite_ident(&old.physical_name)), [], |r| r.get(0),
        ).map_err(|e| self.map_sqlite_err(e))?;
        let mut edit = self.temp_edit(&old)?;
        for action in &stmt.actions {
            edit.apply(self, action, &old, populated)?;
        }
        self.replace_temp_table(old, &edit)
    }

    pub(super) fn temp_declaration(&self, table: &TableMeta) -> Result<TempDefinition, SqlError> {
        Ok(self.temp_edit(table)?.definition)
    }

    /// The present declaration of a table, to be changed.
    fn temp_edit(&self, table: &TableMeta) -> Result<Edit, SqlError> {
        let mut definition = self.cold().temp_definitions.get(&table.physical_name).cloned()
            .ok_or_else(|| SqlError::internal("Missing temporary table definition."))?;
        definition.indexes = self.live_temp_indexes(table, &definition.indexes)?;
        Ok(Edit {
            origins: definition.columns.iter().map(|c| Some(c.name.clone())).collect(),
            definition,
            checks: Vec::new(),
        })
    }

    fn replace_temp_table(&mut self, old: TableMeta, edit: &Edit) -> Result<(), SqlError> {
        let key = old.table_name.name_key();
        self.conn.execute_batch("SAVEPOINT __pql_temp_alter").map_err(|e| self.map_sqlite_err(e))?;
        self.cold_mut().temp_tables.remove(&key);
        let result = self.rebuild_temp_table(&old, edit);
        let end = if result.is_ok() { "RELEASE __pql_temp_alter" }
            else { "ROLLBACK TO __pql_temp_alter; RELEASE __pql_temp_alter" };
        let ended = self.conn.execute_batch(end).map_err(|e| self.map_sqlite_err(e));
        if let Err(error) = result.and(ended) {
            if let Some(failed) = self.cold_mut().temp_tables.remove(&key) {
                self.cold_mut().temp_definitions.remove(&failed.physical_name);
            }
            self.runtime.write().temp_object_ids.insert(key.clone(),
                i32::try_from(old.object_id).map_err(|_| SqlError::arithmetic_overflow("temporary object id"))?);
            self.cold_mut().temp_tables.insert(key, old);
            return Err(error);
        }
        if self.transaction.storage_active() {
            self.cold_mut().dropped_temps.insert(old.physical_name.clone(), old);
        } else {
            self.cold_mut().temp_definitions.remove(&old.physical_name);
        }
        Ok(())
    }

    pub(super) fn refresh_temp_ignored_keys(&self, table: &TableMeta) -> Result<(), SqlError> {
        let Some(definition) = self.cold().temp_definitions.get(&table.physical_name) else {
            return Ok(());
        };
        let indexes = self.live_temp_indexes(table, &definition.indexes)?;
        // Prune any transactional ignore_dup_key overrides for indexes that were dropped.
        let overrides = self.temp_index_ignore_overrides(&table.physical_name)?;
        if !overrides.is_empty() {
            for idx_name in overrides.keys() {
                if !indexes.iter().any(|i| same(&i.name, idx_name)) {
                    self.conn
                        .execute(
                            "DELETE FROM temp.__pql_temp_index_opts WHERE physical = ?1 AND index_name = ?2 COLLATE NOCASE",
                            params![table.physical_name, idx_name],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                }
            }
        }
        let keys = pockettsql_binder::ddl::declared_ignored_keys(&definition.columns, &definition.constraints, &indexes);
        pockettsql_binder::ddl::install_ignored_keys(&self.conn, table, &keys)
    }

    fn live_temp_indexes(&self, table: &TableMeta, indexes: &[CreateIndexStmt]) -> Result<Vec<CreateIndexStmt>, SqlError> {
        let overrides = self.temp_index_ignore_overrides(&table.physical_name)?;
        let mut live: Vec<CreateIndexStmt> = Vec::new();
        for index in indexes.iter().rev() {
            let physical = format!("{}__{}", table.physical_name, index.name.to_ascii_lowercase());
            let exists: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type='index' AND name=?1)", [physical], |r| r.get(0),
            ).map_err(|e| self.map_sqlite_err(e))?;
            if (exists || index.kind != IndexKind::Rows) && !live.iter().any(|i| same(&i.name, &index.name)) {
                let mut effective = index.clone();
                if let Some(&ov) = overrides.get(&effective.name.to_ascii_lowercase()) {
                    effective.ignore_dup_key = ov;
                }
                live.push(effective);
            }
        }
        live.reverse();
        Ok(live)
    }

    fn rebuild_temp_table(&mut self, old: &TableMeta, edit: &Edit) -> Result<(), SqlError> {
        let definition = &edit.definition;
        let copy = |session: &Session, new: &TableMeta| session.copy_temp_rows(old, new, edit);
        let new = self.create_temp_storage(&old.table_name, &definition.columns, &definition.constraints, InitialRows::Rebuilt(&copy))?;
        for index in &definition.indexes {
            execute_create_index_on_meta(&self.conn, &new, index, false)?;
        }
        if let Some(stored) = self.cold_mut().temp_definitions.get_mut(&new.physical_name) {
            stored.indexes.clone_from(&definition.indexes);
            stored.disabled.clone_from(&definition.disabled);
            stored.disabled_indexes.clone_from(&definition.disabled_indexes);
        }
        for temp_meta_tbl in ["__pql_temp_stats", "__pql_temp_index_opts"] {
            let exists: bool = self
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type='table' AND name=?1)",
                    params![temp_meta_tbl],
                    |r| r.get(0),
                )
                .map_err(|e| self.map_sqlite_err(e))?;
            if exists {
                self.conn
                    .execute(
                        &format!("UPDATE temp.{temp_meta_tbl} SET physical = ?1 WHERE physical = ?2"),
                        params![new.physical_name, old.physical_name],
                    )
                    .map_err(|e| self.map_sqlite_err(e))?;
            }
        }
        self.refresh_temp_ignored_keys(&new)?;
        let table = sqlite_ident(&new.physical_name);
        for (column, origin) in definition.columns.iter().zip(&edit.origins) {
            if origin.is_none() && column.sql_type == SqlType::RowVersion {
                // The update trigger assigns one stamp to each existing row.
                let name = sqlite_ident(&column.name);
                self.conn.execute(&format!("UPDATE temp.{table} SET {name}={name}"), [])
                    .map_err(|e| self.map_sqlite_err(e))?;
            }
        }
        for (name, expr) in &edit.checks {
            let sql = temp_expression_sql(expr, &definition.columns, &self.conn)?;
            let violated: bool = self.conn.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM temp.{table} WHERE NOT ({sql}))"), [], |r| r.get(0),
            ).map_err(|e| self.map_sqlite_err(e))?;
            if violated {
                return Err(self.check_violation("ALTER TABLE", name, old, &definition.columns, expr));
            }
        }
        if new.columns.iter().any(|c| c.is_identity) && old.columns.iter().any(|c| c.is_identity) {
            // Deleted rows still count, so the largest copied value is not enough.
            self.conn.execute(
                "UPDATE temp.__pql_temp_identity_state SET last_value=
                    (SELECT last_value FROM temp.__pql_temp_identity_state WHERE object_id=?1) WHERE object_id=?2",
                params![old.object_id, new.object_id],
            ).map_err(|e| self.map_sqlite_err(e))?;
        }
        self.conn.execute_batch(&format!("DROP TABLE temp.{}", sqlite_ident(&old.physical_name)))
            .map_err(|e| self.map_sqlite_err(e))
    }

    fn copy_temp_rows(&self, old: &TableMeta, new: &TableMeta, edit: &Edit) -> Result<(), SqlError> {
        let mut sources = Vec::with_capacity(new.columns.len());
        for (i, (column, origin)) in edit.definition.columns.iter().zip(&edit.origins).enumerate() {
            if column.computed_expr.is_some() {
                continue;
            }
            let source = if let Some(name) = origin {
                let from = old.columns.iter().find(|c| same(&c.name, name))
                    .ok_or_else(|| SqlError::invalid_column(name))?;
                if from.nullable && !new.columns[i].nullable {
                    self.require_no_nulls(old, from)?;
                }
                TempSource::Column(from)
            } else if let Some((seed, increment)) = column.identity {
                TempSource::Identity { seed, increment }
            } else if column.default.is_some()
                && (column.nullable == Some(false) || column.default_metadata.as_ref().is_some_and(|d| d.with_values))
            {
                TempSource::Default
            } else if column.default.is_some() {
                TempSource::Null
            } else {
                continue;
            };
            sources.push((i, source));
        }
        if sources.is_empty() {
            return Ok(());
        }
        let (sql, params) = temp_copy_sql(&self.conn, old, new, &sources)?;
        // An untrusted constraint accepts the existing rows. The new ones are
        // validated after the copy.
        let checks = |ignore: bool| self.conn
            .execute_batch(&format!("PRAGMA ignore_check_constraints={}", u8::from(ignore)))
            .map_err(|e| self.map_sqlite_err(e));
        checks(true)?;
        let copied = self.conn.execute(&sql, rusqlite::params_from_iter(params.iter().map(sql_value_to_sqlite_param)));
        checks(false)?;
        match copied {
            Ok(_) => Ok(()),
            Err(e) if e.to_string().contains("UNIQUE constraint failed") => Err(self.duplicate_existing_key(old, edit)),
            Err(e) => {
                let mut error = self.map_sqlite_err(e).with_origin(pockettsql_types::error::ErrorOrigin::ColumnRewrite);
                // A column change does not report the value.
                if error.number == 2628 && let Some(end) = error.message.find("Truncated value: '") {
                    error.message.truncate(end);
                    error.message.push_str("Truncated value: ''.");
                }
                Err(error)
            }
        }
    }

    fn require_no_nulls(&self, table: &TableMeta, column: &ColumnCatalogMeta) -> Result<(), SqlError> {
        let found: bool = self.conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM temp.{} WHERE {} IS NULL)",
                sqlite_ident(&table.physical_name), sqlite_ident(&column.name)), [], |r| r.get(0),
        ).map_err(|e| self.map_sqlite_err(e))?;
        if !found {
            return Ok(());
        }
        Err(SqlError::new(515, 16, 2, format!(
            "Cannot insert the value NULL into column '{}', table '{}'; column does not allow nulls. UPDATE fails.",
            column.name, temp_full_name(table)))
            .with_origin(pockettsql_types::error::ErrorOrigin::ColumnRewrite))
    }

    /// Name the first key of the new declaration that the existing rows break.
    fn duplicate_existing_key(&self, old: &TableMeta, edit: &Edit) -> SqlError {
        let inline = edit.definition.columns.iter().filter(|c| c.is_primary_key || c.is_unique).map(|c| {
            let name = if c.is_primary_key { &c.pk_constraint_name } else { &c.uq_constraint_name };
            (name.clone(), c.is_primary_key, vec![c.name.clone()])
        });
        let declared = edit.definition.constraints.iter().filter_map(|c| match c {
            TableConstraint::PrimaryKey { name, columns, .. } => Some((name.clone(), true, columns.clone())),
            TableConstraint::Unique { name, columns, .. } => Some((name.clone(), false, columns.clone())),
            _ => None,
        });
        for (name, primary, columns) in inline.chain(declared) {
            let Some(types) = columns.iter().map(|k| old.columns.iter().find(|c| same(&c.name, k)).map(|c| &c.sql_type))
                .collect::<Option<Vec<_>>>() else { continue };
            let list = columns.iter().map(|c| sqlite_ident(c)).collect::<Vec<_>>().join(", ");
            let value = self.conn.query_row(
                &format!("SELECT {list} FROM temp.{} GROUP BY {list} HAVING COUNT(*) > 1 ORDER BY {list} LIMIT 1",
                    sqlite_ident(&old.physical_name)), [],
                |row| {
                    let mut parts = Vec::with_capacity(types.len());
                    for (i, ty) in types.iter().enumerate() {
                        let value = sqlite_value_to_sql_value(row.get_ref(i)?, ty).unwrap_or(SqlValue::Null);
                        parts.push(value.key_text());
                    }
                    Ok(parts.join(", "))
                },
            ).optional();
            if let Ok(Some(value)) = value {
                let name = name.unwrap_or_else(|| generated_name(if primary { "PK" } else { "UQ" }, old));
                return SqlError::constraint_creation(1505, 1, format!(
                    "The CREATE UNIQUE INDEX statement terminated because a duplicate key was found for the object name 'dbo.{}' and the index name '{name}'. The duplicate key value is ({value}).",
                    padded_name(old)));
            }
        }
        SqlError::constraint_creation(1505, 1, "The CREATE UNIQUE INDEX statement terminated because a duplicate key was found.")
    }
}

fn index_columns(index: &CreateIndexStmt) -> Vec<String> {
    index.columns.iter().filter_map(|c| match &c.expr {
        Expr::Ident(name) | Expr::QuotedIdent(name) => Some(name.clone()),
        Expr::CompoundIdent(parts) => parts.last().cloned(),
        _ => None,
    }).collect()
}
