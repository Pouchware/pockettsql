//! Shared FOR JSON rendering. Numeric tokens are never reparsed as binary64.
//! Only validated JSON fragments and typed scalar values enter the writer.
use super::json_vector::base64_encode_bytes;
use pockettsql_types::{SqlDecimal, SqlError, SqlType, SqlValue};
use std::collections::BTreeMap;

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
            SqlValue::Binary(bytes) => Self(quoted(&base64_encode_bytes(bytes, false))),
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

fn quoted(value: &str) -> String {
    serde_json::Value::String(value.to_owned()).to_string()
}

#[derive(Default)]
pub struct Row {
    auto: Vec<(String, Cell)>,
    fields: BTreeMap<String, Field>,
}

enum Field {
    Leaf(Cell),
    Object(Row),
}

impl Row {
    pub fn insert(&mut self, key: &str, cell: Cell, auto: bool) -> Result<(), SqlError> {
        if auto {
            self.auto.push((key.to_owned(), cell));
            return Ok(());
        }
        let conflict = || {
            SqlError::new(
                13601,
                16,
                1,
                format!("Property '{key}' conflicts with another property in FOR JSON."),
            )
        };
        let mut fields = &mut self.fields;
        let mut parts = key.split('.').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                if fields.contains_key(part) {
                    return Err(conflict());
                }
                fields.insert(part.to_owned(), Field::Leaf(cell));
                return Ok(());
            }
            match fields
                .entry(part.to_owned())
                .or_insert_with(|| Field::Object(Row::default()))
            {
                Field::Object(row) => fields = &mut row.fields,
                Field::Leaf(_) => return Err(conflict()),
            }
        }
        Ok(())
    }

    pub fn render(&self) -> String {
        let mut out = String::from("{");
        for (i, (key, value)) in self.auto.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&quoted(key));
            out.push(':');
            out.push_str(&value.0);
        }
        for (i, (key, value)) in self.fields.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&quoted(key));
            out.push(':');
            match value {
                Field::Leaf(cell) => out.push_str(&cell.0),
                Field::Object(row) => out.push_str(&row.render()),
            }
        }
        out.push('}');
        out
    }
}
