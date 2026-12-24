//! Which pairs of types an operation accepts. The table is a measurement of
//! SQL Server 2022: for each operation it has one row per left type with one
//! letter per right type, which stands for the text of the error.
use crate::{SqlError, SqlType};
use std::collections::HashMap;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation<'a> {
    /// The name as in the error, such as `equal to`.
    Compare(&'a str),
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
    /// The symbol of the operator.
    Bitwise(char),
    /// The branches of CASE and COALESCE, and the queries of UNION.
    Branch,
    IsNull,
    /// The target is on the left.
    Assign,
    /// The target is on the left.
    Cast,
}

struct Table {
    /// The place of a type in the rows and columns.
    places: HashMap<&'static str, usize>,
    operations: HashMap<&'static str, Vec<&'static [u8]>>,
}

static TABLE: LazyLock<Table> = LazyLock::new(|| {
    let mut lines = include_str!("type_pairs.tsv").lines().filter_map(|line| line.split_once('\t'));
    let places = lines.next().map(|(_, names)| names.split(' ').enumerate().map(|(i, name)| (name, i)).collect());
    let operations = lines.map(|(operation, rows)| (operation, rows.split(' ').map(str::as_bytes).collect())).collect();
    Table { places: places.unwrap_or_default(), operations }
});

/// The name of a type in an error, where a type without a length has `(max)`.
pub fn shown(ty: &SqlType) -> &'static str {
    match ty {
        SqlType::VarChar(None) => "varchar(max)",
        SqlType::NVarChar(None) => "nvarchar(max)",
        SqlType::VarBinary(None) => "varbinary(max)",
        _ => ty.sql_server_name(),
    }
}

/// The name in the error of an explicit conversion.
fn full(ty: &SqlType) -> String {
    match ty {
        SqlType::HierarchyId | SqlType::Geometry | SqlType::Geography => format!("master.sys.{}", shown(ty)),
        _ => shown(ty).to_owned(),
    }
}

/// The error of an operator that a CLR type does not have.
pub fn no_operator(ty: &SqlType, operator: &str) -> SqlError {
    SqlError::new(403, 16, 1, format!("Invalid operator for data type. Operator equals {operator}, type equals {}.", shown(ty)))
}

/// Whether the table has the type.
pub fn knows(ty: &SqlType) -> bool {
    TABLE.places.contains_key(shown(ty))
}

/// The error of an operation on two types, whatever their values are. Types
/// that the table does not have, and an untyped NULL, pass.
pub fn check(operation: Operation<'_>, left: &SqlType, right: &SqlType) -> Result<(), SqlError> {
    let (key, name) = match operation {
        Operation::Compare(name) => ("compare", name.to_owned()),
        Operation::Add => ("add", "add".to_owned()),
        Operation::Subtract => ("subtract", "subtract".to_owned()),
        Operation::Multiply => ("multiply", "multiply".to_owned()),
        Operation::Divide => ("multiply", "divide".to_owned()),
        Operation::Modulo => ("modulo", "modulo".to_owned()),
        Operation::Bitwise(symbol) => ("bitwise", format!("'{symbol}'")),
        Operation::Branch => ("branch", String::new()),
        Operation::IsNull => ("isnull", String::new()),
        Operation::Assign => ("assign", String::new()),
        Operation::Cast => ("cast", String::new()),
    };
    if [left, right].iter().any(|ty| matches!(ty, SqlType::Null | SqlType::UserDefined(_))) {
        // A CLR type has no operators, whatever the other operand is.
        let clr = [left, right].into_iter().find(|ty| match ty {
            SqlType::Geometry | SqlType::Geography => true,
            SqlType::HierarchyId => key != "compare",
            _ => false,
        });
        return match clr {
            Some(ty) if !name.is_empty() => Err(no_operator(ty, &name)),
            _ => Ok(()),
        };
    }
    let (l, r) = (shown(left), shown(right));
    let place = |name: &str| TABLE.places.get(name).copied();
    let Some(letter) = TABLE.operations.get(key).zip(place(l).zip(place(r)))
        .and_then(|(rows, (l, r))| rows.get(l)?.get(r)) else { return Ok(()) };
    let clash = |a: &str, b: &str| SqlError::new(206, 16, 2, format!("Operand type clash: {a} is incompatible with {b}"));
    let implicit = |from: &str, to: &str| SqlError::new(257, 16, 3, format!(
        "Implicit conversion from data type {from} to {to} is not allowed. Use the CONVERT function to run this query."));
    let invalid = |ty: &str| SqlError::new(8117, 16, 1, format!("Operand data type {ty} is invalid for {name} operator."));
    Err(match letter {
        b'a' => clash(l, r),
        b'b' => clash(r, l),
        b'c' => SqlError::new(402, 16, 1, format!("The data types {l} and {r} are incompatible in the {name} operator.")),
        b'd' => implicit(l, r),
        b'e' => implicit(r, l),
        b'f' => invalid(l),
        b'g' => invalid(r),
        b'h' => SqlError::new(529, 16, 1, format!(
            "Explicit conversion from data type {} to {} is not allowed.", full(right), full(left))),
        b'i' => no_operator(left, &name),
        b'j' => no_operator(right, &name),
        b'x' => SqlError::new(305, 16, 1,
            "The XML data type cannot be compared or sorted, except when using the IS NULL operator."),
        _ => return Ok(()),
    })
}
