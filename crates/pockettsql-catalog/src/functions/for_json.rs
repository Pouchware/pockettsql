//! Shared FOR JSON rendering. Numeric tokens are never reparsed as binary64.
//! Only validated JSON fragments and typed scalar values enter the writer.
use super::json_vector::base64_encode_bytes;
use pockettsql_types::{ColumnMeta, SqlDecimal, SqlError, SqlType, SqlValue};
use std::collections::HashSet;

// Validate the projection even for an empty result or suppressed NULLs.
// Use the same path state machine for schema checks and rendering.
pub fn validate_projection(columns: &[ColumnMeta], auto: bool) -> Result<(), SqlError> {
    let mut schema = Row::default();
    for col in columns {
        if !auto && col.name.is_empty() {
            return Err(unnamed_column());
        }
        if matches!(
            col.sql_type,
            SqlType::Geography | SqlType::Geometry
        ) {
            return Err(SqlError::new(
                13604,
                16,
                1,
                "FOR JSON cannot serialize CLR objects. Cast CLR types explicitly into one of the supported types in FOR JSON queries.",
            ));
        }
        if auto {
            continue;
        }
        if col.name.split('.').any(str::is_empty) {
            return Err(SqlError::new(
                13603,
                16,
                1,
                format!(
                    "Property '{}' contains an empty JSON path component.",
                    col.name
                ),
            ));
        }
        schema.insert(&col.name, "")?;
    }
    Ok(())
}

pub fn unnamed_column() -> SqlError {
    SqlError::new(13605, 16, 1,
        "Column expressions and data sources without names or aliases cannot be formatted as JSON text using FOR JSON clause. Add alias to the unnamed column or table.")
}

#[derive(PartialEq)]
pub struct Cell(String);

/// The rows of a FOR JSON query.
pub struct Document<'a> {
    pub names: Vec<&'a str>,
    /// The table of every column in AUTO mode, with its place, and empty in PATH mode.
    pub tables: Vec<(String, usize)>,
    pub include_nulls: bool,
}

impl Document<'_> {
    /// One JSON object for every row, or for every row of the first table.
    pub fn objects(&self, rows: &[Vec<Option<Cell>>]) -> Result<Vec<String>, SqlError> {
        if !self.tables.is_empty() {
            let groups = crate::for_xml::auto_groups(self.tables.iter().map(|(name, place)| (name.as_str(), *place)));
            return Ok(self.level(&groups, &rows.iter().collect::<Vec<_>>()));
        }
        rows.iter().map(|row| {
            let mut object = Row::default();
            for (name, cell) in self.names.iter().zip(row) {
                if let Some(cell) = self.shown(cell.as_ref()) {
                    object.insert(name, cell)?;
                }
            }
            Ok(object.render())
        }).collect()
    }

    fn shown<'c>(&self, cell: Option<&'c Cell>) -> Option<&'c str> {
        cell.map(|cell| cell.0.as_str()).or(self.include_nulls.then_some("null"))
    }

    /// Consecutive rows with the same values of a table share its object.
    fn level(&self, groups: &[(&str, Vec<usize>)], rows: &[&Vec<Option<Cell>>]) -> Vec<String> {
        let Some(((_, columns), nested)) = groups.split_first() else { return Vec::new() };
        let same = |a: &&Vec<Option<Cell>>, b: &&Vec<Option<Cell>>| {
            !nested.is_empty() && columns.iter().all(|&c| a[c] == b[c])
        };
        rows.chunk_by(same).map(|rows| {
            let mut fields: Vec<String> = columns.iter().filter_map(|&c| {
                let cell = self.shown(rows[0][c].as_ref())?;
                Some(format!("{}:{cell}", quoted(self.names[c])))
            }).collect();
            if let Some((table, _)) = nested.first() {
                fields.push(format!("{}:[{}]", quoted(table), self.level(nested, rows).join(",")));
            }
            format!("{{{}}}", fields.join(","))
        }).collect()
    }
}

impl Cell {
    pub(super) fn into_text(self) -> String {
        self.0
    }

    pub fn from_sql(value: &SqlValue, ty: &SqlType, raw: bool) -> Result<Self, SqlError> {
        Ok(match value {
            SqlValue::Null => Self("null".into()),
            SqlValue::Bit(b) => Self(b.to_string()),
            SqlValue::Real(f) if !f.is_finite() => {
                return Err(SqlError::arithmetic_overflow("real"));
            }
            SqlValue::Float(f) if !f.is_finite() => {
                return Err(SqlError::arithmetic_overflow("float"));
            }
            SqlValue::Real(_) | SqlValue::Float(_) => Self(pockettsql_types::text::serialized(value, ty)?),
            // The engine and the stored form of a variant give a time as text.
            SqlValue::String(s) if ty.is_datetime() => Self(quoted(s)),
            _ if ty.is_datetime() => {
                Self(quoted(&pockettsql_types::text::serialized(value, ty)?))
            }
            SqlValue::Variant { base_type, value } => Self::from_sql(value, base_type, false)?,
            SqlValue::TinyInt(_)
            | SqlValue::SmallInt(_)
            | SqlValue::Int(_)
            | SqlValue::BigInt(_)
            | SqlValue::Decimal(_) => Self(value.to_display_string()),
            SqlValue::Binary(bytes) if *ty == SqlType::HierarchyId => Self(quoted(&pockettsql_types::hierarchy::to_text(bytes)?)),
            SqlValue::Binary(bytes) => {
                Self(serde_json::Value::String(base64_encode_bytes(bytes, false)).to_string())
            }
            SqlValue::String(s) if raw => Self(s.clone()),
            SqlValue::String(s) => Self(quoted(s)),
            _ => Self(quoted(&value.to_display_string())),
        })
    }

    /// A JSON function writes the numbers of a variant as strings.
    pub(super) fn of_variant(value: &SqlValue, ty: &SqlType) -> Result<Self, SqlError> {
        let cell = Self::from_sql(value, ty, false)?;
        Ok(match value {
            SqlValue::Null => cell,
            SqlValue::Bit(b) => Self(quoted(&u8::from(*b).to_string())),
            _ if cell.0.starts_with('"') => cell,
            _ => Self(quoted(&cell.0)),
        })
    }

    pub(super) fn from_nested(value: serde_json::Value, kind: &str) -> Result<Self, String> {
        use serde_json::Value;
        Ok(match value {
            Value::Null => Self("null".into()),
            Value::String(s) if kind == "json" => Self(s),
            Value::String(s) if kind == "decimal" => Self(
                SqlDecimal::parse(&s)
                    .map_err(|e| e.to_string())?
                    .to_string(),
            ),
            // The binder has already produced the T-SQL form of the number.
            Value::String(s) if kind == "number" => Self(s),
            Value::Number(n) if kind == "bit" => match n.as_i64() {
                Some(0) => Self("false".into()),
                Some(1) => Self("true".into()),
                _ => return Err("Invalid BIT in FOR JSON".into()),
            },
            Value::String(s) if kind != "binary" => Self(quoted(&s)),
            other => Self(other.to_string()),
        })
    }
}

pub fn quoted(value: &str) -> String {
    let encoded = serde_json::Value::String(value.to_owned()).to_string();
    if encoded.contains('/') {
        encoded.replace('/', r"\/")
    } else {
        encoded
    }
}

// Write properties in SELECT order. Keep the still-open object path
// instead of recursively rebuilding or alphabetizing arbitrary user keys.
#[derive(Default)]
struct Row {
    output: String,
    path: Vec<String>,
    seen: Vec<HashSet<String>>,
}

impl Row {
    fn insert(&mut self, key: &str, cell: &str) -> Result<(), SqlError> {
        if self.output.is_empty() {
            self.output.push('{');
            self.seen.push(HashSet::new());
        }
        let mut parts = key.split('.').peekable();
        let mut shared = 0;
        while let Some(part) = parts.next() {
            let object = parts.peek().is_some();
            if object && self.path.get(shared).is_some_and(|p| p == part) {
                shared += 1;
                continue;
            }
            while self.path.len() > shared {
                self.output.push('}');
                self.path.pop();
                self.seen.pop();
            }
            let seen = &mut self.seen[shared];
            if !seen.is_empty() {
                self.output.push(',');
            }
            if !seen.insert(part.to_owned()) {
                return Err(SqlError::new(
                    13601,
                    16,
                    1,
                    format!("Property '{key}' conflicts with another property in FOR JSON."),
                ));
            }
            if object {
                self.write_field(part, "{");
                self.seen.push(HashSet::new());
                self.path.push(part.to_owned());
                shared += 1;
            } else {
                self.write_field(part, cell);
            }
        }
        Ok(())
    }

    fn write_field(&mut self, name: &str, value: &str) {
        self.output.push_str(&quoted(name));
        self.output.push(':');
        self.output.push_str(value);
    }

    fn render(mut self) -> String {
        if self.output.is_empty() {
            return "{}".into();
        }
        for _ in 0..=self.path.len() {
            self.output.push('}');
        }
        self.output
    }
}
