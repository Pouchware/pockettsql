//! Partition functions and schemes, and the tables and indexes on them. The
//! rows stay in one SQLite table. An expression of the function tells the
//! partition of a row.

use std::cmp::Ordering;

use pockettsql_types::collation::Collation;
use rusqlite::OptionalExtension;

use super::alter_index::storage_error;
use super::*;
use pockettsql_parser::{BinaryOp, DataSpace};

/// The name of the partitioned value in the expression of a function.
pub const PARTITION_KEY: &str = "__partition_key";

struct Function {
    id: i64,
    name: String,
    sql_type: SqlType,
    right: bool,
}

/// The partitions of a table or an index.
#[derive(Debug, Clone, PartialEq)]
pub struct Partitioning {
    pub scheme: i64,
    pub function: i64,
    pub function_name: String,
    pub column: String,
    pub fanout: i64,
    expression: String,
}

impl Partitioning {
    /// The partition number of the rows in `source`, as SQL.
    pub fn number_sql(&self) -> String {
        in_expression(&self.expression, &sqlite_ident(&self.column))
    }
}

fn in_expression(expression: &str, value: &str) -> String {
    format!("(SELECT {expression} FROM (SELECT {value} AS {PARTITION_KEY}))")
}

fn missing(verb: &str, kind: &str, name: &str) -> SqlError {
    SqlError::new(15151, 16, 1, format!(
        "Cannot {verb} the partition {kind} '{name}', because it does not exist or you do not have permission."))
}

fn taken(name: &str) -> SqlError {
    SqlError::new(2714, 16, 58, format!("There is already an object named '{name}' in the database."))
}

fn shown_type(ty: &SqlType) -> String {
    ty.serialize_spec().to_ascii_lowercase()
}

fn find_function(conn: &Connection, name: &str) -> Result<Option<Function>, SqlError> {
    read_function(conn, "name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS", &name)
}

fn read_function(conn: &Connection, filter: &str, value: &dyn rusqlite::ToSql) -> Result<Option<Function>, SqlError> {
    conn.query_row(
        &format!("SELECT function_id, name, COALESCE(type_spec, type_name), boundary_value_on_right
                  FROM __sys_partition_functions WHERE {filter}"),
        [value],
        |r| Ok(Function {
            id: r.get(0)?,
            name: r.get(1)?,
            sql_type: SqlType::deserialize_spec(&r.get::<_, String>(2)?).unwrap_or(SqlType::Int),
            right: r.get(3)?,
        }),
    ).optional().map_err(storage_error)
}

fn scheme_id(conn: &Connection, name: &str) -> Result<Option<i64>, SqlError> {
    conn.query_row(
        "SELECT data_space_id FROM __sys_partition_schemes WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
        [name], |r| r.get(0),
    ).optional().map_err(storage_error)
}

fn boundaries(conn: &Connection, function: i64) -> Result<Vec<String>, SqlError> {
    conn.prepare("SELECT value_text FROM __sys_partition_range_values WHERE function_id = ?1 ORDER BY boundary_id")
        .and_then(|mut st| st.query_map([function], |r| r.get(0))?.collect())
        .map_err(storage_error)
}

/// A boundary value of the type of its function.
fn boundary(value: &str, ty: &SqlType) -> Expr {
    let bytes = match ty {
        SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::RowVersion => value.strip_prefix("0x").and_then(|hex| {
            (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect()
        }),
        _ => None,
    };
    Expr::Cast {
        expr: Box::new(match bytes {
            Some(bytes) => Expr::Binary(bytes),
            None => Expr::String { value: value.to_owned(), is_unicode: true },
        }),
        sql_type: ty.clone(),
        is_try: false,
    }
}

/// The order of two boundary values, which have the type of the function.
fn compare(a: &SqlValue, b: &SqlValue) -> Ordering {
    match (a, b) {
        (SqlValue::Null, SqlValue::Null) => Ordering::Equal,
        (SqlValue::Null, _) => Ordering::Less,
        (_, SqlValue::Null) => Ordering::Greater,
        (SqlValue::String(a), SqlValue::String(b)) => Collation::of_database().compare(a, b),
        (SqlValue::Decimal(a), SqlValue::Decimal(b)) => a.exact_cmp(b),
        (SqlValue::DateTimeOffset { dt: a, offset_minutes: x }, SqlValue::DateTimeOffset { dt: b, offset_minutes: y }) =>
            (*a - chrono::Duration::minutes(i64::from(*x))).cmp(&(*b - chrono::Duration::minutes(i64::from(*y)))),
        _ => {
            let (a, b) = (a.to_display_string(), b.to_display_string());
            match (a.parse::<i64>(), b.parse::<i64>()) {
                (Ok(a), Ok(b)) => a.cmp(&b),
                _ => match (a.parse::<f64>(), b.parse::<f64>()) {
                    (Ok(a), Ok(b)) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
                    _ => a.cmp(&b),
                },
            }
        }
    }
}

/// Write the boundaries and the expression that numbers the partitions.
fn store_boundaries(conn: &Connection, function: &Function, values: &[String]) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_partition_range_values WHERE function_id = ?1", [function.id]).map_err(storage_error)?;
    let mut insert = conn.prepare(
        "INSERT INTO __sys_partition_range_values (function_id, boundary_id, value_num, value_text) VALUES (?1, ?2, ?3, ?4)")
        .map_err(storage_error)?;
    for (i, value) in values.iter().enumerate() {
        insert.execute(params![function.id, i as i64 + 1, value.parse::<f64>().ok(), value]).map_err(storage_error)?;
    }
    conn.execute(
        "UPDATE __sys_partition_functions SET fanout = ?2, expression = ?3 WHERE function_id = ?1",
        params![function.id, values.len() as i64 + 1, expression_sql(conn, function, values)?],
    ).map_err(storage_error)?;
    Ok(())
}

fn expression_sql(conn: &Connection, function: &Function, values: &[String]) -> Result<String, SqlError> {
    let key = || Box::new(Expr::Ident(PARTITION_KEY.into()));
    let number = |n: usize| Expr::Int(n.to_string());
    let mut when_clauses = vec![(Expr::IsNull { expr: key(), negated: false }, number(1))];
    let op = if function.right { BinaryOp::Lt } else { BinaryOp::Le };
    for (i, value) in values.iter().enumerate() {
        let below = Expr::BinaryOp { op, left: key(), right: Box::new(boundary(value, &function.sql_type)) };
        when_clauses.push((below, number(i + 1)));
    }
    let choice = Expr::Case { operand: None, when_clauses, else_clause: Some(Box::new(number(values.len() + 1))) };
    let column = ColumnDef::new(PARTITION_KEY.into(), function.sql_type.clone());
    lower_ddl_expr(&choice, conn, &DdlScope::definitions(&[column], conn))
}

/// The expression of a function. Older databases do not have it yet.
fn expression(conn: &Connection, function: &Function) -> Result<String, SqlError> {
    let stored: Option<String> = conn.query_row(
        "SELECT expression FROM __sys_partition_functions WHERE function_id = ?1", [function.id], |r| r.get(0))
        .map_err(storage_error)?;
    match stored {
        Some(sql) => Ok(sql),
        None => expression_sql(conn, function, &boundaries(conn, function.id)?),
    }
}

/// The type of a partition function, and its call on an SQL value of this type.
pub fn partition_call(conn: &Connection, name: &str) -> Result<(SqlType, impl Fn(&str) -> String + use<>), SqlError> {
    let function = find_function(conn, name)?.ok_or_else(||
        SqlError::new(208, 16, 80, format!("Invalid object name '$partition.{name}'.")))?;
    let expression = expression(conn, &function)?;
    Ok((function.sql_type, move |value: &str| in_expression(&expression, value)))
}

pub fn check_function_type(ty: &SqlType) -> Result<(), SqlError> {
    let large = matches!(ty, SqlType::VarChar(None) | SqlType::NVarChar(None) | SqlType::VarBinary(None)
        | SqlType::Text | SqlType::NText | SqlType::Image | SqlType::Xml | SqlType::RowVersion | SqlType::UserDefined(_));
    if !large {
        return Ok(());
    }
    let name = match ty {
        SqlType::VarChar(None) => "varchar(max)".into(),
        SqlType::NVarChar(None) => "nvarchar(max)".into(),
        SqlType::VarBinary(None) => "varbinary(max)".into(),
        _ => shown_type(ty),
    };
    Err(SqlError::new(7704, 16, 1, format!("The type '{name}' is not valid for this operation.")))
}

/// Create a function from values of its type. Return whether they were sorted.
pub fn create_partition_function(
    conn: &Connection, name: &str, ty: &SqlType, right: bool, values: Vec<SqlValue>,
) -> Result<bool, SqlError> {
    if find_function(conn, name)?.is_some() {
        return Err(taken(name));
    }
    let mut sorted: Vec<(usize, SqlValue)> = values.into_iter().enumerate().collect();
    sorted.sort_by(|a, b| compare(&a.1, &b.1));
    if let Some(pair) = sorted.windows(2).find(|w| compare(&w[0].1, &w[1].1).is_eq()) {
        return Err(SqlError::new(7708, 16, 1, format!(
            "Duplicate range boundary values are not allowed in partition function boundary values list. Partition boundary values at ordinal {} and {} are equal.",
            pair[0].0 + 1, pair[1].0 + 1)));
    }
    let in_order = sorted.windows(2).all(|w| w[0].0 < w[1].0);
    let values: Vec<String> = sorted.iter().map(|(_, v)| v.to_display_string()).collect();
    atomic_ddl(conn, || {
        conn.execute(
            "INSERT INTO __sys_partition_functions (name, type_name, type_spec, boundary_value_on_right, fanout) VALUES (?1, ?2, ?3, ?4, 1)",
            params![name, ty.sql_server_name(), ty.serialize_spec(), right],
        ).map_err(storage_error)?;
        let function = Function { id: conn.last_insert_rowid(), name: name.to_owned(), sql_type: ty.clone(), right };
        store_boundaries(conn, &function, &values)
    })?;
    Ok(in_order)
}

pub fn drop_partition_function(conn: &Connection, name: &str) -> Result<(), SqlError> {
    let function = find_function(conn, name)?.ok_or_else(|| missing("drop", "function", name))?;
    let used: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM __sys_partition_schemes WHERE function_id = ?1)", [function.id], |r| r.get(0))
        .map_err(storage_error)?;
    if used {
        return Err(SqlError::new(7706, 16, 1, format!(
            "Partition function '{name}' is being used by one or more partition schemes.")));
    }
    conn.execute("DELETE FROM __sys_partition_range_values WHERE function_id = ?1", [function.id]).map_err(storage_error)?;
    conn.execute("DELETE FROM __sys_partition_functions WHERE function_id = ?1", [function.id]).map_err(storage_error)?;
    Ok(())
}

/// Create a scheme. Return the filegroup that the next new partition uses.
pub fn create_partition_scheme(
    conn: &Connection, name: &str, function: &str, all: bool, filegroups: &[String],
) -> Result<Option<String>, SqlError> {
    let found = find_function(conn, function)?.ok_or_else(||
        SqlError::new(208, 16, 58, format!("Invalid object name '{function}'.")))?;
    if scheme_id(conn, name)?.is_some() {
        return Err(taken(name));
    }
    if all && filegroups.len() > 1 {
        return Err(SqlError::new(7723, 16, 1,
            "Only a single filegroup can be specified while creating partition scheme using option ALL to specify all the filegroups."));
    }
    let fanout = boundaries(conn, found.id)?.len() + 1;
    let groups = if all { vec![filegroups[0].clone(); fanout + 1] } else { filegroups.to_vec() };
    if groups.len() < fanout {
        return Err(SqlError::new(7707, 16, 1, format!(
            "The associated partition function '{}' generates more partitions than there are file groups mentioned in the scheme '{name}'.",
            found.name)));
    }
    conn.execute(
        "INSERT INTO __sys_partition_schemes (name, function_id, filegroups_json) VALUES (?1, ?2, ?3)",
        params![name, found.id, groups_json(&groups)],
    ).map_err(storage_error)?;
    Ok(groups.get(fanout).cloned())
}

fn groups_json(groups: &[String]) -> String {
    serde_json::to_string(groups).unwrap_or_else(|_| "[]".into())
}

pub fn drop_partition_scheme(conn: &Connection, name: &str) -> Result<(), SqlError> {
    let id = scheme_id(conn, name)?.ok_or_else(|| missing("drop", "scheme", name))?;
    let used: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM __sys_tables WHERE partition_scheme = ?1)
             OR EXISTS(SELECT 1 FROM __sys_indexes WHERE partition_scheme = ?1)", [id], |r| r.get(0))
        .map_err(storage_error)?;
    if used {
        return Err(SqlError::new(7717, 16, 1, format!(
            "The partition scheme \"{name}\" is currently being used to partition one or more tables.")));
    }
    conn.execute("DELETE FROM __sys_partition_schemes WHERE data_space_id = ?1", [id]).map_err(storage_error)?;
    Ok(())
}

fn schemes_of(conn: &Connection, function: i64) -> Result<Vec<(i64, String, Vec<String>)>, SqlError> {
    let rows: Vec<(i64, String, String)> = conn
        .prepare("SELECT data_space_id, name, filegroups_json FROM __sys_partition_schemes WHERE function_id = ?1 ORDER BY data_space_id")
        .and_then(|mut st| st.query_map([function], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
        .map_err(storage_error)?;
    Ok(rows.into_iter().map(|(id, name, json)| (id, name, serde_json::from_str(&json).unwrap_or_default())).collect())
}

fn store_groups(conn: &Connection, scheme: i64, groups: &[String]) -> Result<(), SqlError> {
    conn.execute("UPDATE __sys_partition_schemes SET filegroups_json = ?2 WHERE data_space_id = ?1",
        params![scheme, groups_json(groups)]).map_err(storage_error)?;
    Ok(())
}

pub fn set_next_used(conn: &Connection, name: &str, filegroup: Option<&str>) -> Result<(), SqlError> {
    let id = scheme_id(conn, name)?.ok_or_else(|| missing("alter", "scheme", name))?;
    let (function, json): (i64, String) = conn.query_row(
        "SELECT function_id, filegroups_json FROM __sys_partition_schemes WHERE data_space_id = ?1", [id],
        |r| Ok((r.get(0)?, r.get(1)?))).map_err(storage_error)?;
    let mut groups: Vec<String> = serde_json::from_str(&json).unwrap_or_default();
    groups.resize(boundaries(conn, function)?.len() + 1, "PRIMARY".into());
    groups.extend(filegroup.map(str::to_owned));
    store_groups(conn, id, &groups)
}

/// The type that a new boundary of a function must have.
pub fn partition_function_type(conn: &Connection, name: &str) -> Result<SqlType, SqlError> {
    Ok(find_function(conn, name)?.ok_or_else(|| missing("alter", "function", name))?.sql_type)
}

/// Add a boundary to a function, or remove one. The values come from the
/// caller because only the session evaluates expressions.
pub fn alter_partition_function(
    conn: &Connection, name: &str, value: &SqlValue, split: bool,
    evaluate: impl Fn(&Expr) -> Result<SqlValue, SqlError>,
) -> Result<(), SqlError> {
    let function = find_function(conn, name)?.ok_or_else(|| missing("alter", "function", name))?;
    let mut values = boundaries(conn, function.id)?;
    let mut place = values.len();
    let mut found = false;
    for (i, text) in values.iter().enumerate() {
        let order = compare(value, &evaluate(&boundary(text, &function.sql_type))?);
        if order.is_le() {
            (place, found) = (i, order.is_eq());
            break;
        }
    }
    if split && found {
        return Err(SqlError::new(7721, 16, 1, format!(
            "Duplicate range boundary values are not allowed in partition function boundary values list. The boundary value being added is already present at ordinal {} of the boundary value list.",
            place + 1)));
    }
    if !split && !found {
        return Err(SqlError::new(7715, 16, 1, "The specified partition range value could not be found."));
    }
    let fanout = values.len() + 1;
    let mut schemes = schemes_of(conn, function.id)?;
    for (_, scheme, groups) in &mut schemes {
        // Older databases kept one name for ALL.
        if groups.len() < fanout {
            groups.resize(fanout + 1, "PRIMARY".into());
        }
        if split {
            if groups.len() == fanout {
                return Err(SqlError::new(7710, 16, 1, format!(
                    "Warning: The partition scheme '{scheme}' does not have any next used filegroup. Partition scheme has not been changed.")));
            }
            let next = groups.remove(fanout);
            groups.truncate(fanout);
            // The new partition is on the side of the boundary that holds it.
            groups.insert(place + usize::from(function.right), next);
        } else {
            groups.remove(place + usize::from(function.right));
        }
    }
    if split {
        values.insert(place, value.to_display_string());
    } else {
        values.remove(place);
    }
    atomic_ddl(conn, || {
        store_boundaries(conn, &function, &values)?;
        schemes.iter().try_for_each(|(id, _, groups)| store_groups(conn, *id, groups))
    })
}

fn partitioning(conn: &Connection, scheme: Option<i64>, column: Option<String>) -> Result<Option<Partitioning>, SqlError> {
    let (Some(scheme), Some(column)) = (scheme, column) else { return Ok(None) };
    let function: i64 = conn.query_row(
        "SELECT function_id FROM __sys_partition_schemes WHERE data_space_id = ?1", [scheme], |r| r.get(0))
        .map_err(storage_error)?;
    let function = read_function(conn, "function_id = ?1", &function)?
        .ok_or_else(|| SqlError::internal("Missing partition function."))?;
    Ok(Some(Partitioning {
        scheme,
        function: function.id,
        column,
        fanout: boundaries(conn, function.id)?.len() as i64 + 1,
        expression: expression(conn, &function)?,
        function_name: function.name,
    }))
}

/// How a table is partitioned, if it is.
pub fn table_partitioning(conn: &Connection, object_id: i64) -> Result<Option<Partitioning>, SqlError> {
    let stored: Option<(Option<i64>, Option<String>)> = conn.query_row(
        "SELECT t.partition_scheme, c.name FROM __sys_tables t
         LEFT JOIN __sys_columns c ON c.object_id = t.object_id AND c.column_id = t.partition_column
         WHERE t.object_id = ?1", [object_id], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional().map_err(storage_error)?;
    let (scheme, column) = stored.unwrap_or_default();
    partitioning(conn, scheme, column)
}

/// The indexes of a table that do not share its partition function.
pub fn unaligned_index(conn: &Connection, object_id: i64) -> Result<Option<String>, SqlError> {
    conn.query_row(
        "SELECT i.name FROM __sys_indexes i JOIN __sys_tables t ON t.object_id = i.object_id
         WHERE i.object_id = ?1 AND (SELECT function_id FROM __sys_partition_schemes WHERE data_space_id = i.partition_scheme)
             IS NOT (SELECT function_id FROM __sys_partition_schemes WHERE data_space_id = t.partition_scheme)
         ORDER BY i.index_id LIMIT 1", [object_id], |r| r.get(0),
    ).optional().map_err(storage_error)
}

/// The scheme and the column id of a declared place. None is a filegroup.
fn resolve(conn: &Connection, table: &TableMeta, space: &DataSpace) -> Result<Option<(i64, i64)>, SqlError> {
    let scheme = scheme_id(conn, &space.name)?;
    let function = match scheme {
        Some(id) => partition_function_of(conn, id)?,
        None => None,
    };
    let Some(written) = &space.column else {
        return match function {
            Some(function) => Err(SqlError::new(2726, 16, 1, format!(
                "Partition function '{}' uses 1 columns which does not match with the number of partition columns used to partition the table or index.",
                function.name))),
            None => Ok(None),
        };
    };
    let (Some(scheme), Some(function)) = (scheme, function) else {
        let number = if space.name.same_name("PRIMARY") { 2704 } else { 1921 };
        return Err(SqlError::new(number, 16, 1, format!("Invalid partition scheme '{}' specified.", space.name)));
    };
    let column = table.columns.iter().find(|c| c.name.same_name(written)).ok_or_else(|| SqlError::new(1911, 16, 1, format!(
        "Column name '{written}' does not exist in the target table or view.")))?;
    let same = match (&column.sql_type, &function.sql_type) {
        (SqlType::Decimal { .. }, SqlType::Decimal { .. }) => column.sql_type.precision_and_scale() == function.sql_type.precision_and_scale(),
        (a, b) => a == b,
    };
    if !same {
        return Err(SqlError::new(7726, 16, 1, format!(
            "Partition column '{}' has data type {} which is different from the partition function '{}' parameter data type {}.",
            column.name, shown_type(&column.sql_type), function.name, shown_type(&function.sql_type))));
    }
    if column.collation_name.as_deref().is_some_and(|name| !name.eq_ignore_ascii_case(database_collation().name)) {
        return Err(SqlError::new(7727, 16, 1, format!(
            "Collation of partition column '{}' does not match collation of corresponding parameter in partition function '{}'.",
            column.name, function.name)));
    }
    Ok(Some((scheme, i64::from(column.column_id))))
}

fn partition_function_of(conn: &Connection, scheme: i64) -> Result<Option<Function>, SqlError> {
    read_function(conn, "function_id = (SELECT function_id FROM __sys_partition_schemes WHERE data_space_id = ?1)", &scheme)
}

fn set_table(conn: &Connection, object_id: i64, place: Option<(i64, i64)>) -> Result<(), SqlError> {
    conn.execute("UPDATE __sys_tables SET partition_scheme = ?2, partition_column = ?3 WHERE object_id = ?1",
        params![object_id, place.map(|p| p.0), place.map(|p| p.1)]).map_err(storage_error)?;
    Ok(())
}

/// Record the place of a new index. Without a declaration it follows the
/// table. A clustered index takes the table along.
pub(super) fn place_index(conn: &Connection, table: &TableMeta, index: &str, space: Option<&DataSpace>) -> Result<(), SqlError> {
    let place = match space {
        Some(space) => resolve(conn, table, space)?,
        None => conn.query_row(
            "SELECT partition_scheme, partition_column FROM __sys_tables WHERE object_id = ?1", [table.object_id],
            |r| Ok(r.get::<_, Option<i64>>(0)?.zip(r.get::<_, Option<i64>>(1)?))).map_err(storage_error)?,
    };
    let (id, unique): (i64, bool) = conn.query_row(
        "SELECT index_id, is_unique FROM __sys_indexes WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
        params![table.object_id, index], |r| Ok((r.get(0)?, r.get(1)?))).map_err(storage_error)?;
    if let Some((_, column)) = place.filter(|_| unique) {
        let in_key: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM __sys_index_columns WHERE object_id = ?1 AND index_id = ?2 AND column_id = ?3 AND key_ordinal > 0)",
            params![table.object_id, id, column], |r| r.get(0)).map_err(storage_error)?;
        if !in_key {
            let name = table.columns.iter().find(|c| i64::from(c.column_id) == column).map_or("", |c| &c.name);
            return Err(SqlError::new(1908, 16, 1, format!(
                "Column '{name}' is partitioning column of the index '{index}'. Partition columns for a unique index must be a subset of the index key.")));
        }
    }
    conn.execute("UPDATE __sys_indexes SET partition_scheme = ?3, partition_column = ?4 WHERE object_id = ?1 AND index_id = ?2",
        params![table.object_id, id, place.map(|p| p.0), place.map(|p| p.1)]).map_err(storage_error)?;
    if id == 1 {
        set_table(conn, table.object_id, place)?;
    }
    Ok(())
}

/// Record the places of a new table and of the keys that it declares.
pub(super) fn place_table(conn: &Connection, table: &TableMeta, stmt: &CreateTableStmt) -> Result<(), SqlError> {
    let mut declared: Vec<(&str, &DataSpace)> = Vec::new();
    for column in &stmt.columns {
        declared.extend(column.pk_constraint_name.as_deref().zip(column.pk_data_space.as_ref()));
        declared.extend(column.uq_constraint_name.as_deref().zip(column.uq_data_space.as_ref()));
    }
    for constraint in &stmt.constraints {
        if let TableConstraint::PrimaryKey { name, data_space, .. } | TableConstraint::Unique { name, data_space, .. } = constraint {
            declared.extend(name.as_deref().zip(data_space.as_ref()));
        }
    }
    let named = stmt.filegroup.as_ref().map(|name| DataSpace { name: name.clone(), column: None });
    let base = stmt.partitioned_on.as_ref().or(named.as_ref());
    if let Some(space) = base {
        set_table(conn, table.object_id, resolve(conn, table, space)?)?;
    }
    // A table without partitions has nothing more to record.
    if stmt.partitioned_on.is_none() && !declared.iter().any(|(_, space)| space.column.is_some()) {
        return declared.iter().try_for_each(|(_, space)| resolve(conn, table, space).map(drop));
    }
    let indexes: Vec<String> = conn
        .prepare("SELECT name FROM __sys_indexes WHERE object_id = ?1 ORDER BY index_id")
        .and_then(|mut st| st.query_map([table.object_id], |r| r.get(0))?.collect())
        .map_err(storage_error)?;
    for index in indexes {
        let own = declared.iter().find(|(name, _)| name.same_name(&index)).map(|(_, space)| *space);
        place_index(conn, table, &index, own).map_err(keys::as_constraint)?;
    }
    Ok(())
}

/// The numbers that ALTER INDEX and ALTER TABLE accept at all.
fn require_possible(kind: &str, name: &str, number: i64) -> Result<(), SqlError> {
    if (1..=15000).contains(&number) {
        return Ok(());
    }
    Err(SqlError::new(7722, 16, 1, format!(
        "Invalid partition number {number} specified for {kind} '{name}', partition number can range from 1 to 15000.")))
}

fn not_partitioned(index: &str) -> SqlError {
    SqlError::new(7729, 16, 1, format!(
        "Cannot specify partition number in the alter index statement as the index '{index}' is not partitioned."))
}

fn no_index_partition(index: &str, number: i64) -> SqlError {
    SqlError::new(7730, 16, 1, format!(
        "Alter index statement failed because partition number {number} does not exist in index '{index}'."))
}

fn table_not_partitioned(statement: &str, table: &str) -> SqlError {
    SqlError::new(7735, 16, 1, format!(
        "Cannot specify partition number in {statement} statement to rebuild or reorganize a partition of table '{table}' as table is not partitioned."))
}

/// Check the partition number of ALTER INDEX for one index or for all.
pub fn require_index_partition(conn: &Connection, table: &TableMeta, index: Option<&str>, reorganize: bool, number: i64) -> Result<(), SqlError> {
    let table_name = &table.table_name;
    // The name, the number of partitions if it has any, and whether it is clustered.
    let mut indexes: Vec<(String, Option<i64>, bool)> = Vec::new();
    let stored: Vec<(String, Option<i64>, bool)> = conn
        .prepare("SELECT name, partition_scheme, COALESCE(is_clustered, is_primary_key, 0) = 1 FROM __sys_indexes WHERE object_id = ?1 ORDER BY index_id")
        .and_then(|mut st| st.query_map([table.object_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
        .map_err(storage_error)?;
    for (name, scheme, clustered) in stored {
        let function = scheme.map(|id| partition_function_of(conn, id)).transpose()?.flatten();
        let fanout = function.map(|f| boundaries(conn, f.id)).transpose()?.map(|values| values.len() as i64 + 1);
        indexes.push((name, fanout, clustered));
    }
    let missing_number = |name: &str| match reorganize {
        true => SqlError::new(2586, 16, 1, format!("Cannot find partition number {number} for index \"{name}\", table \"{table_name}\".")),
        false => no_index_partition(name, number),
    };
    if let Some(name) = index {
        let Some((_, fanout, _)) = indexes.iter().find(|(found, ..)| found.same_name(name)) else {
            return Err(SqlError::new(2727, 11, 1, format!("Cannot find index '{name}'.")));
        };
        require_possible("index", name, number)?;
        return match fanout {
            None => Err(not_partitioned(name)),
            Some(fanout) if number > *fanout => Err(missing_number(name)),
            Some(_) => Ok(()),
        };
    }
    // REORGANIZE also works on the rows of a heap, REBUILD only on its indexes.
    if reorganize && !indexes.iter().any(|(_, _, clustered)| *clustered) {
        let place = table_partitioning(conn, table.object_id)?.ok_or_else(|| table_not_partitioned("alter index", table_name))?;
        require_possible("table", table_name, number)?;
        if number > place.fanout {
            return Err(SqlError::new(2585, 16, 1, format!("Cannot find partition number {number} for table \"{table_name}\".")));
        }
    }
    let Some((first, fanout, _)) = indexes.first() else {
        return if reorganize { Ok(()) } else {
            Err(SqlError::new(7732, 16, 1, format!(
                "Cannot specify partition number in Alter index statement along with keyword ALL to rebuild partitions of table '{table_name}' when the table does not have any regular indexes.")))
        };
    };
    let fanout = fanout.ok_or_else(|| SqlError::new(7735, 16, 1, format!(
        "Cannot specify partition number in alter index statement to rebuild or reorganize a partition of index '{first}' as index is not partitioned.")))?;
    require_possible("index", first, number)?;
    if let Some((other, ..)) = indexes.iter().find(|(_, fanout, _)| fanout.is_none()) {
        return Err(SqlError::new(7733, 16, 2, format!(
            "'ALTER INDEX' statement failed. The index '{first}' is partitioned while index '{other}' is not partitioned.")));
    }
    if number > fanout { Err(missing_number(first)) } else { Ok(()) }
}

/// Check the partition number of ALTER TABLE ... REBUILD.
pub fn require_table_partition(conn: &Connection, table: &TableMeta, number: i64) -> Result<(), SqlError> {
    let name = &table.table_name;
    let place = table_partitioning(conn, table.object_id)?;
    let clustered: Option<String> = conn.query_row(
        "SELECT name FROM __sys_indexes WHERE object_id = ?1 AND COALESCE(is_clustered, is_primary_key) = 1", [table.object_id], |r| r.get(0))
        .optional().map_err(storage_error)?;
    if place.is_none() && clustered.is_none() {
        return Err(table_not_partitioned("alter table", name));
    }
    require_possible("table", name, number)?;
    match (place, clustered) {
        (Some(place), _) if number <= place.fanout => Ok(()),
        (Some(_), Some(index)) => Err(no_index_partition(&index, number)),
        (None, Some(index)) => Err(not_partitioned(&index)),
        (_, None) => Err(SqlError::new(7730, 16, 1, format!(
            "Alter table statement failed because partition number {number} does not exist in table '{name}'."))),
    }
}

/// Empty the partitions whose numbers are in the ranges.
pub fn truncate_partitions(conn: &Connection, table: &TableMeta, written: &str, ranges: &[(i64, i64)]) -> Result<(), SqlError> {
    let name = &table.table_name;
    let place = table_partitioning(conn, table.object_id)?.ok_or_else(|| SqlError::new(7729, 16, 3, format!(
        "Cannot specify partition number in the truncate table statement as the table '{written}' is not partitioned.")))?;
    for number in ranges.iter().flat_map(|(first, last)| [*first, *last]) {
        if !(1..=place.fanout).contains(&number) {
            return Err(SqlError::new(7722, 16, 2, format!(
                "Invalid partition number {number} specified for table '{name}', partition number can range from 1 to {}.", place.fanout)));
        }
    }
    let mut numbers: Vec<i64> = ranges.iter().flat_map(|(first, last)| *first..=*last).collect();
    numbers.sort_unstable();
    if numbers.windows(2).any(|w| w[0] == w[1]) {
        return Err(SqlError::new(7711, 16, 2,
            "The PARTITIONS option was specified more than once for the table, or for at least one of its partitions if the table is partitioned."));
    }
    if let Some(index) = unaligned_index(conn, table.object_id)? {
        return Err(SqlError::new(3756, 16, 1, format!(
            "TRUNCATE TABLE statement failed. Index '{index}' is not partitioned, but table '{name}' uses partition function '{}'. Index and table must use an equivalent partition function.",
            place.function_name)));
    }
    let list = numbers.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    conn.execute(&format!("DELETE FROM {} WHERE {} IN ({list})", sqlite_table_ref(&table.physical_name), place.number_sql()), [])
        .map_err(storage_error)?;
    Ok(())
}

/// One side of ALTER TABLE ... SWITCH.
pub struct SwitchSide<'a> {
    pub table: &'a TableMeta,
    pub partition: Option<i64>,
}

fn switch_error(number: i32, state: u8, text: String) -> SqlError {
    SqlError::new(number, 16, state, format!("ALTER TABLE SWITCH statement failed{text}"))
}

/// Move the rows of a partition, or of a whole table, to an empty place.
pub fn switch_partition(conn: &Connection, database: &str, source: &SwitchSide<'_>, target: &SwitchSide<'_>) -> Result<(), SqlError> {
    let full = |side: &SwitchSide<'_>| format!("{database}.{}.{}", side.table.schema_name, side.table.table_name);
    let (from, to) = (full(source), full(target));
    if source.table.object_id == target.table.object_id {
        return Err(switch_error(4955, 1, format!(
            ". The source table '{}' and target table '{}' are same.", source.table.table_name, target.table.table_name)));
    }
    let place = |side: &SwitchSide<'_>, shown: &str, state| -> Result<Option<(Partitioning, i64)>, SqlError> {
        match (table_partitioning(conn, side.table.object_id)?, side.partition) {
            (None, _) => Ok(None),
            (Some(_), None) => Err(SqlError::new(4911, 16, state, format!(
                "Cannot specify a partitioned table without partition number in ALTER TABLE SWITCH statement. The table '{shown}' is partitioned."))),
            (Some(place), Some(number)) if (1..=place.fanout).contains(&number) => Ok(Some((place, number))),
            (Some(_), Some(number)) => Err(switch_error(4950, state, format!(
                " because partition number {number} does not exist in table '{shown}'."))),
        }
    };
    let source_place = place(source, &from, 1)?;
    let target_place = place(target, &to, 2)?;
    check_same_shape(conn, source.table, target.table, &from, &to)?;

    let foreign_key: Option<String> = conn.query_row(
        "SELECT name FROM __sys_fks WHERE referenced_object_id = ?1 AND parent_object_id != ?1 LIMIT 1",
        [source.table.object_id], |r| r.get(0)).optional().map_err(storage_error)?;
    if let Some(name) = foreign_key {
        return Err(switch_error(4967, 1, format!(
            ". SWITCH is not allowed because source table '{from}' contains primary key for constraint '{name}'.")));
    }
    let rows = |place: &Option<(Partitioning, i64)>| match place {
        Some((place, number)) => format!(" WHERE {} = {number}", place.number_sql()),
        None => String::new(),
    };
    let (source_name, target_name) = (sqlite_table_ref(&source.table.physical_name), sqlite_table_ref(&target.table.physical_name));
    let exists = |sql: &str| conn.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {sql})"), [], |r| r.get::<_, bool>(0))
        .map_err(storage_error);
    if exists(&format!("{target_name}{}", rows(&target_place)))? {
        return Err(match &target_place {
            Some((_, number)) => switch_error(4904, 1, format!(". The specified partition {number} of target table '{to}' must be empty.")),
            None => switch_error(4905, 1, format!(". The target table '{to}' must be empty.")),
        });
    }
    if let Some((place, number)) = &target_place {
        check_range(conn, source, source_place.as_ref(), place, *number, &from, &to, &rows(&source_place))?;
    }
    let columns = source.table.columns.iter().filter(|c| !c.is_computed).map(|c| sqlite_ident(&c.name)).collect::<Vec<_>>().join(", ");
    atomic_ddl(conn, || conn.execute_batch(&format!(
        "INSERT INTO {target_name} ({columns}) SELECT {columns} FROM {source_name}{0}; DELETE FROM {source_name}{0};",
        rows(&source_place))).map_err(|e| {
            if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
                switch_error(4972, 1, format!(". Check constraints or partition function of source table '{from}' allows values that are not allowed by check constraints or partition function on target table '{to}'."))
            } else {
                storage_error(e)
            }
        }))
}

/// The rows of the source must belong to one partition of the target. The
/// server proves this from the constraints. Here a constraint on the column
/// must exist, and the rows themselves are read.
#[allow(clippy::too_many_arguments)]
fn check_range(
    conn: &Connection, source: &SwitchSide<'_>, source_place: Option<&(Partitioning, i64)>,
    target: &Partitioning, number: i64, from: &str, to: &str, rows: &str,
) -> Result<(), SqlError> {
    if source_place.is_some_and(|(place, n)| place.function == target.function && *n == number) {
        return Ok(());
    }
    let constrained = source_place.is_some() || target.fanout == 1 || {
        let definitions: Vec<String> = conn
            .prepare("SELECT definition FROM __sys_check_constraints WHERE parent_object_id = ?1 AND is_disabled = 0 AND is_not_trusted = 0")
            .and_then(|mut st| st.query_map([source.table.object_id], |r| r.get(0))?.collect())
            .map_err(storage_error)?;
        let column = sqlite_ident(&target.column).to_lowercase();
        definitions.iter().any(|sql| sql.to_lowercase().contains(&column))
    };
    let filter = if rows.is_empty() { " WHERE ".to_owned() } else { format!("{rows} AND ") };
    let outside = || conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM {}{filter}{} != {number})", sqlite_table_ref(&source.table.physical_name), target.number_sql()),
        [], |r| r.get::<_, bool>(0)).map_err(storage_error);
    if constrained && !outside()? {
        return Ok(());
    }
    Err(switch_error(4982, 1, format!(
        ". Check constraints of source table '{from}' allow values that are not allowed by range defined by partition {number} on target table '{to}'.")))
}

/// The columns and the indexes of both tables must agree.
fn check_same_shape(conn: &Connection, source: &TableMeta, target: &TableMeta, from: &str, to: &str) -> Result<(), SqlError> {
    if source.columns.len() != target.columns.len() {
        return Err(switch_error(4943, 1, format!(
            " because table '{from}' has {} columns and table '{to}' has {} columns.", source.columns.len(), target.columns.len())));
    }
    for (i, (a, b)) in source.columns.iter().zip(&target.columns).enumerate() {
        if !a.name.same_name(&b.name) {
            return Err(switch_error(4942, 1, format!(
                " because column '{}' at ordinal {} in table '{from}' has a different name than the column '{}' at the same ordinal in table '{to}'.",
                a.name, i + 1, b.name)));
        }
        if a.sql_type != b.sql_type {
            return Err(switch_error(4944, 1, format!(
                " because column '{}' has data type {} in source table '{from}' which is different from its type {} in target table '{to}'.",
                a.name, shown_type(&a.sql_type), shown_type(&b.sql_type))));
        }
        if a.nullable != b.nullable {
            return Err(switch_error(4985, 1, format!(
                " because column '{}' does not have the same nullability attribute in tables '{from}' and '{to}'.", a.name)));
        }
    }
    let (ours, theirs) = (index_shapes(conn, source.object_id)?, index_shapes(conn, target.object_id)?);
    let clustered = |list: &[IndexShape]| list.iter().find(|i| i.id == 1).map(|i| i.name.clone());
    match (clustered(&ours), clustered(&theirs)) {
        (None, Some(name)) => return Err(switch_error(4913, 2, format!(
            ". The table '{to}' has clustered index '{name}' while the table '{from}' does not have clustered index."))),
        (Some(name), None) => return Err(switch_error(4913, 1, format!(
            ". The table '{from}' has clustered index '{name}' while the table '{to}' does not have clustered index."))),
        _ => {}
    }
    if let Some(index) = theirs.iter().find(|index| !ours.iter().any(|i| i.shape == index.shape)) {
        return Err(switch_error(4947, 1, format!(
            ". There is no identical index in source table '{from}' for the index '{}' in target table '{to}' .", index.name)));
    }
    Ok(())
}

struct IndexShape {
    id: i64,
    name: String,
    /// Everything that must agree, as text.
    shape: String,
}

fn index_shapes(conn: &Connection, object_id: i64) -> Result<Vec<IndexShape>, SqlError> {
    conn.prepare(
        "SELECT i.index_id, i.name, (i.index_id = 1) || ':' || i.is_unique || ':' || i.is_primary_key || ':' || COALESCE(i.filter_definition, '') || ':' ||
             COALESCE((SELECT GROUP_CONCAT(x, ',') FROM (SELECT column_id || '/' || key_ordinal || '/' || is_descending_key || '/' || is_included_column AS x
                 FROM __sys_index_columns c WHERE c.object_id = i.object_id AND c.index_id = i.index_id ORDER BY index_column_id)), '')
         FROM __sys_indexes i WHERE i.object_id = ?1 AND i.is_disabled = 0 ORDER BY i.index_id")
        .and_then(|mut st| st.query_map([object_id], |r| Ok(IndexShape { id: r.get(0)?, name: r.get(1)?, shape: r.get(2)? }))?.collect())
        .map_err(storage_error)
}
