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
        if matches!(
            col.sql_type,
            SqlType::Geography | SqlType::Geometry | SqlType::HierarchyId
        ) {
            return Err(SqlError::new(
                13604,
                16,
                1,
                "FOR JSON cannot serialize CLR objects.",
            ));
        }
        if auto {
            continue;
        }
        if col.name.is_empty() {
            return Err(SqlError::new(
                13605,
                16,
                1,
                "Column expressions and data sources without names or aliases cannot be formatted as JSON text using FOR JSON clause. Add alias to the unnamed column or table.",
            ));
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
        schema.insert(&col.name, Cell(String::new()), false)?;
    }
    Ok(())
}

pub struct Cell(String);

impl Cell {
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
            SqlValue::Real(f) => Self(serde_json::json!(f).to_string()),
            SqlValue::Float(f) => Self(serde_json::json!(f).to_string()),
            SqlValue::Decimal(d) if matches!(ty, SqlType::Money | SqlType::SmallMoney) => {
                Self(quoted(&d.to_string()))
            }
            SqlValue::TinyInt(_)
            | SqlValue::SmallInt(_)
            | SqlValue::Int(_)
            | SqlValue::BigInt(_)
            | SqlValue::Decimal(_) => Self(value.to_display_string()),
            SqlValue::Binary(bytes) => {
                Self(serde_json::Value::String(base64_encode_bytes(bytes, false)).to_string())
            }
            SqlValue::String(s) if raw => Self::fragment(s),
            SqlValue::String(s) => Self(quoted(s)),
            _ => Self(quoted(&value.to_display_string())),
        })
    }

    pub(super) fn from_nested(value: serde_json::Value, kind: &str) -> Result<Self, String> {
        use serde_json::Value;
        Ok(match value {
            Value::Null => Self("null".into()),
            Value::String(s) if kind == "json" => Self::fragment(&s),
            Value::String(s) if kind == "decimal" => Self(
                SqlDecimal::parse(&s)
                    .map_err(|e| e.to_string())?
                    .to_string(),
            ),
            value if kind == "money" => match value {
                Value::String(s) => Self(quoted(&s)),
                Value::Number(n) => Self(quoted(&n.to_string())),
                _ => return Err("Invalid MONEY in FOR JSON".into()),
            },
            Value::Number(n) if kind == "bit" => match n.as_i64() {
                Some(0) => Self("false".into()),
                Some(1) => Self("true".into()),
                _ => return Err("Invalid BIT in FOR JSON".into()),
            },
            Value::String(s) if kind != "binary" => Self(quoted(&s)),
            other => Self(other.to_string()),
        })
    }

    fn fragment(s: &str) -> Self {
        if serde_json::from_str::<serde_json::Value>(s).is_ok() {
            Self(s.to_owned())
        } else {
            Self(quoted(s))
        }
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
pub struct Row {
    output: String,
    path: Vec<String>,
    seen: Vec<HashSet<String>>,
}

impl Row {
    pub fn insert(&mut self, key: &str, cell: Cell, auto: bool) -> Result<(), SqlError> {
        if self.output.is_empty() {
            self.output.push('{');
            self.seen.push(HashSet::new());
        }
        if auto {
            if !self.output.ends_with('{') {
                self.output.push(',');
            }
            self.write_field(key, &cell.0);
            return Ok(());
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
                self.write_field(part, &cell.0);
            }
        }
        Ok(())
    }

    fn write_field(&mut self, name: &str, value: &str) {
        self.output.push_str(&quoted(name));
        self.output.push(':');
        self.output.push_str(value);
    }

    pub fn render(mut self) -> String {
        if self.output.is_empty() {
            return "{}".into();
        }
        for _ in 0..=self.path.len() {
            self.output.push('}');
        }
        self.output
    }
}
