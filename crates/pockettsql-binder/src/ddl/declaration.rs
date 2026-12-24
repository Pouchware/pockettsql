//! Errors that a declaration contains on its own. The server finds them when
//! it compiles the batch, so no statement of the batch runs.
use pockettsql_types::collation::Name;
use super::*;
use pockettsql_parser::{CreateFunctionStmt, Expr, InlineIndex, FunctionKind, InsertSource, InsertStmt, MergeWhen, SelectItem, SetExpr, Stmt, StmtList, VarDecl};
use pockettsql_types::message;

/// Tells whether a table exists. The server compiles a statement on a missing
/// table only when it runs.
pub type Exists<'a> = &'a dyn Fn(&ObjectName) -> bool;

/// Check every statement, also in branches that do not run.
pub fn check_batch(statements: &StmtList, exists: Exists<'_>) -> Result<(), SqlError> {
    check_list(statements, exists, &mut Vec::new())
}

/// A variable that RAISERROR cannot print. `at` counts its values from zero.
pub fn refused_substitution(ty: &SqlType, at: usize) -> SqlError {
    let name = match ty {
        SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale } =>
            format!("{}({precision},{scale})", ty.sql_server_name()),
        _ => ty.sql_server_name().to_owned(),
    };
    // The message, severity and state come first.
    message::refused_type(&name, at + 4)
}

fn check_list<'a>(statements: &'a StmtList, exists: Exists<'_>, refused: &mut Vec<&'a VarDecl>) -> Result<(), SqlError> {
    for (i, stmt) in statements.iter().enumerate() {
        match stmt {
            Stmt::If { then_branch, else_branch, .. } => {
                check_list(then_branch, exists, refused)?;
                if let Some(branch) = else_branch {
                    check_list(branch, exists, refused)?;
                }
            }
            Stmt::While { body, .. } | Stmt::BeginEnd(body) => check_list(body, exists, refused)?,
            Stmt::TryCatch { try_body, catch_body } => {
                check_list(try_body, exists, refused)?;
                check_list(catch_body, exists, refused)?;
            }
            _ => check_variables(stmt, refused).and_then(|()| check_statement(stmt, exists)).map_err(|mut error| {
                if let Some(line) = statements.line(i) {
                    error.locate(line, None);
                }
                error
            })?,
        }
    }
    Ok(())
}

/// Only the declarations of the batch tell the types before it runs.
fn check_variables<'a>(stmt: &'a Stmt, refused: &mut Vec<&'a VarDecl>) -> Result<(), SqlError> {
    match stmt {
        Stmt::Declare(variables) => refused.extend(variables.iter()
            .filter(|v| v.table_type.is_none() && !message::accepts(&v.sql_type))),
        Stmt::RaisError { args, .. } if !refused.is_empty() => {
            for (at, arg) in args.iter().enumerate() {
                if let Expr::Var(name) = arg
                    && let Some(variable) = refused.iter().find(|v| v.name.same_name(name))
                {
                    return Err(refused_substitution(&variable.sql_type, at));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn check_statement(stmt: &Stmt, exists: Exists<'_>) -> Result<(), SqlError> {
    match stmt {
        Stmt::CreateTable(table) => check_table(table),
        Stmt::DeclareTable { name, columns, constraints } => {
            let table = format!("@{}", name.trim_start_matches('@'));
            check_columns_size(&table, columns)?;
            check_own_columns(&table, columns)?;
            check_indexes(&ObjectName::single(name.as_str()), columns, constraints)
        }
        Stmt::CreateTypeTable { name, columns, .. } => {
            check_columns_size(name.table_name(), columns)?;
            check_own_columns(name.table_name(), columns)
        }
        Stmt::CreateFunction(CreateFunctionStmt { kind: FunctionKind::MultiStatementTable { return_var, columns, .. }, .. }) => {
            let table = format!("@{}", return_var.trim_start_matches('@'));
            check_columns_size(&table, columns)?;
            check_own_columns(&table, columns)
        }
        Stmt::Declare(variables) if variables.iter().any(|v| matches!(v.sql_type, SqlType::Text | SqlType::NText | SqlType::Image)) =>
            Err(SqlError::new(2739, 16, 1, "The text, ntext, and image data types are invalid for local variables.")),
        Stmt::CreateIndex(index) => check_index(index),
        Stmt::Insert(insert) => check_insert(insert, exists),
        Stmt::Merge(merge) => merge.when_clauses.iter().try_for_each(|clause| match clause {
            MergeWhen::NotMatchedByTarget { columns, values, .. } => check_values(columns, values.len(), &|| exists(&merge.target)),
            _ => Ok(()),
        }),
        Stmt::AlterTable(table) => table.actions.iter().try_for_each(|action| {
            let (columns, target) = match action {
                AlterTableAction::AddColumn(column) => match &column.references {
                    Some(target) => (std::slice::from_ref(&column.name), target),
                    None => return Ok(()),
                },
                AlterTableAction::AddConstraint(constraint)
                | AlterTableAction::AddConstraintWithCheck { constraint, .. } => match constraint {
                    TableConstraint::ForeignKey { columns, references, .. } => (columns.as_slice(), references),
                    _ => return Ok(()),
                },
                _ => return Ok(()),
            };
            foreign_keys::check_column_count(&foreign_keys::Declaration { name: "", table: &table.name, columns, target })
        }),
        _ => Ok(()),
    }
}

/// Without a column list only the table tells how many values there must be.
fn check_values(columns: &[String], count: usize, exists: &dyn Fn() -> bool) -> Result<(), SqlError> {
    let (number, kind) = match columns.len().cmp(&count) {
        _ if columns.is_empty() => return Ok(()),
        std::cmp::Ordering::Equal => return Ok(()),
        std::cmp::Ordering::Greater => (109, "more"),
        std::cmp::Ordering::Less => (110, "fewer"),
    };
    if !exists() {
        return Ok(());
    }
    Err(SqlError::new(number, 15, 1, format!(
        "There are {kind} columns in the INSERT statement than values specified in the VALUES clause. The number of values in the VALUES clause must match the number of columns specified in the INSERT statement.")))
}

fn check_insert(insert: &InsertStmt, exists: Exists<'_>) -> Result<(), SqlError> {
    match &insert.source {
        InsertSource::Values(rows) => {
            let Some(first) = rows.first() else { return Ok(()) };
            if rows.iter().any(|row| row.len() != first.len()) && exists(&insert.table) {
                return Err(SqlError::new(10709, 16, 1,
                    "The number of columns for each row in a table value constructor must be the same."));
            }
            check_values(&insert.columns, first.len(), &|| exists(&insert.table))
        }
        InsertSource::Select(select) => {
            let mut body = &select.body;
            let items = loop {
                match body {
                    SetExpr::Query(query) => break &query.projection,
                    SetExpr::SetOp { left, .. } => body = left,
                    SetExpr::Parenthesized(inner) => body = &inner.body,
                }
            };
            let expands = items.iter().any(|item| !matches!(item, SelectItem::Expr { .. }));
            let (number, kind) = match insert.columns.len().cmp(&items.len()) {
                _ if expands || insert.columns.is_empty() => return Ok(()),
                std::cmp::Ordering::Equal => return Ok(()),
                std::cmp::Ordering::Greater => (120, "fewer"),
                std::cmp::Ordering::Less => (121, "more"),
            };
            Err(SqlError::new(number, 15, 1, format!(
                "The select list for the INSERT statement contains {kind} items than the insert list. The number of SELECT values must match the number of INSERT columns.")))
        }
        InsertSource::Exec(_) | InsertSource::DefaultValues => Ok(()),
    }
}

fn key_names(index: &CreateIndexStmt) -> impl Iterator<Item = &String> {
    index.columns.iter().filter_map(|key| match &key.expr {
        Expr::Ident(name) | Expr::QuotedIdent(name) => Some(name),
        Expr::CompoundIdent(parts) => parts.last(),
        _ => None,
    })
}

fn check_index(index: &CreateIndexStmt) -> Result<(), SqlError> {
    let mut seen = std::collections::HashSet::new();
    for (name, state) in key_names(index).map(|name| (name, 1)).chain(index.included_columns.iter().map(|name| (name, 2))) {
        if !seen.insert(name.name_key()) {
            return Err(SqlError::new(1909, 16, state, format!(
                "Cannot use duplicate column names in index. Column name '{name}' listed more than once.")));
        }
    }
    Ok(())
}

/// The type of a computed column is not known before its expression is bound.
fn declared_type(column: &ColumnDef) -> SqlType {
    if column.computed_expr.is_some() { SqlType::Int } else { column.sql_type.clone() }
}

pub(super) fn inline_indexes(constraints: &[TableConstraint]) -> impl DoubleEndedIterator<Item = &InlineIndex> {
    constraints.iter().filter_map(|c| match c {
        TableConstraint::Index(index) => Some(index.as_ref()),
        _ => None,
    })
}

/// Check the indexes that a table declares together with its columns.
pub fn check_indexes(
    table: &ObjectName, columns: &[ColumnDef], constraints: &[TableConstraint],
) -> Result<(), SqlError> {
    let clustered = columns.iter().filter(|c| c.uq_clustered || c.pk_clustered == Some(true)).count()
        + constraints.iter().filter(|c| match c {
            TableConstraint::Unique { clustered, .. } | TableConstraint::PrimaryKey { clustered, .. } => *clustered == Some(true),
            TableConstraint::Index(inline) => inline.index.clustered,
            _ => false,
        }).count();
    if clustered > 1 {
        return Err(SqlError::new(8112, 16, 0, format!(
            "Cannot add more than one clustered index for constraints on table '{}'.", table.display())));
    }
    let find = |name: &str| columns.iter().find(|c| c.name.same_name(name));
    let mut names = std::collections::HashSet::new();
    for InlineIndex { index, column, .. } in inline_indexes(constraints) {
        if column.as_deref().and_then(find).is_some_and(|c| c.is_unique || c.is_primary_key) {
            return Err(SqlError::new(10793, 16, 0, format!(
                "Both an index and a PRIMARY KEY constraint have been defined inline, with the definition of column '{}', table '{}'. Defining both an index and a PRIMARY KEY constraint inline with the column definition is not allowed.",
                column.as_deref().unwrap_or_default(), table.display())));
        }
        if !names.insert(index.name.name_key()) {
            return Err(SqlError::new(8168, 16, 1, format!(
                "Cannot create, drop, enable, or disable more than one constraint, column, index, or trigger named '{}' in this context. Duplicate names are not allowed.",
                index.name)));
        }
        let keys = key_names(index).cloned().collect::<Vec<_>>();
        keys::check_key_columns(table.table_name(), &keys, false, |name| find(name).map(|c| (declared_type(c), false)))?;
        if let Some(name) = index.included_columns.iter().find(|name| find(name).is_none()) {
            return Err(SqlError::constraint_creation(1911, 1, format!(
                "Column name '{name}' does not exist in the target table or view.")));
        }
        check_index(index)?;
    }
    Ok(())
}

/// The CHECK of a column reads no other column.
pub fn check_own_columns(table: &str, columns: &[ColumnDef]) -> Result<(), SqlError> {
    for column in columns {
        let names = column.check_expr.as_ref().map(Expr::columns).unwrap_or_default();
        if names.iter().filter_map(|parts| parts.last()).any(|name| !column.name.same_name(name) && columns.iter().any(|other| other.name.same_name(name))) {
            return Err(SqlError::constraint_creation(8141, 0, format!(
                "Column CHECK constraint for column '{}' references another column, table '{table}'.", column.name)));
        }
    }
    Ok(())
}

pub(super) fn check_columns_size(table: &str, columns: &[ColumnDef]) -> Result<(), SqlError> {
    super::check_row_size(table, columns.iter().filter(|c| c.computed_expr.is_none() && !c.is_sparse).map(|c| &c.sql_type))
}

pub(super) fn check_table(stmt: &CreateTableStmt) -> Result<(), SqlError> {
    let table = stmt.name.table_name();
    let mut seen = std::collections::HashSet::new();
    for column in &stmt.columns {
        if !seen.insert(column.name.name_key()) {
            return Err(SqlError::new(2705, 16, 3, format!(
                "Column names in each table must be unique. Column name '{}' in table '{table}' is specified more than once.",
                column.name)));
        }
    }
    validate_identity_count(table, stmt.columns.iter().filter(|c| c.identity.is_some()).count())?;
    let (key, _) = primary_key(&stmt.name, &stmt.columns, &stmt.constraints)?;
    check_indexes(&stmt.name, &stmt.columns, &stmt.constraints)?;
    let inline = stmt.columns.iter().filter_map(|c| Some((std::slice::from_ref(&c.name), c.references.as_ref()?)));
    for (columns, target) in inline.chain(stmt.constraints.iter().filter_map(|c| match c {
        TableConstraint::ForeignKey { columns, references, .. } => Some((columns.as_slice(), references)),
        _ => None,
    })) {
        foreign_keys::check_column_count(&foreign_keys::Declaration { name: "", table: &stmt.name, columns, target })?;
    }
    let find = |name: &str| stmt.columns.iter().find(|c| c.name.same_name(name))
        .map(|c| (declared_type(c), c.nullable == Some(true) && c.computed_expr.is_none()));
    keys::check_key_columns(table, &key, true, find)?;
    for constraint in &stmt.constraints {
        if let TableConstraint::Unique { columns, .. } = constraint {
            keys::check_key_columns(table, columns, false, find)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_that_does_not_run_is_checked_too() {
        let check = |sql: &str| {
            let batch = pockettsql_parser::parse_batch(sql).unwrap();
            check_batch(&batch.statements, &|_| true).map_err(|e| (e.number, e.line))
        };
        assert_eq!(check("SELECT 1;\nIF 1 = 0\nCREATE TABLE t (a INT PRIMARY KEY, b INT PRIMARY KEY)"), Err((8110, 3)));
        assert_eq!(check("BEGIN TRY CREATE INDEX i ON t (a) INCLUDE (a) END TRY BEGIN CATCH SELECT 1 END CATCH"), Err((1909, 1)));
        assert_eq!(check("CREATE TABLE t (a INT NULL, PRIMARY KEY (a))"), Err((8111, 1)));
        assert_eq!(check("CREATE TABLE t (a INT PRIMARY KEY, b INT UNIQUE CLUSTERED)"), Ok(()));
        assert_eq!(check("CREATE PROCEDURE p AS CREATE TABLE t (a INT, a INT)"), Ok(()));
    }
}
