//! Private row transport through SQLite json_each. Keep JSON integer and
//! NULL values native. Tag every string so no user prefix denotes a blob.
//! NUL-containing strings and floating point bits avoid JSON conversions.
use super::{decode_hex_bytes, hex_bytes};
use rusqlite::types::{Value, ValueRef};

pub enum PackedCell {
    Null,
    Integer(i64),
    Tagged(String),
}

pub fn pack(value: ValueRef<'_>) -> Result<PackedCell, std::str::Utf8Error> {
    Ok(match value {
        ValueRef::Null => PackedCell::Null,
        ValueRef::Integer(i) => PackedCell::Integer(i),
        ValueRef::Real(f) => PackedCell::Tagged(format!("f{:016x}", f.to_bits())),
        ValueRef::Blob(b) => PackedCell::Tagged(format!("b{}", hex_bytes(b))),
        ValueRef::Text(t) => {
            let s = std::str::from_utf8(t)?;
            PackedCell::Tagged(if t.contains(&0) {
                format!("h{}", hex_bytes(t))
            } else {
                format!("s{s}")
            })
        }
    })
}

pub(super) fn encode(value: ValueRef<'_>) -> rusqlite::Result<Value> {
    Ok(match pack(value).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))? {
        PackedCell::Null => Value::Null,
        PackedCell::Integer(i) => Value::Integer(i),
        PackedCell::Tagged(s) => Value::Text(s),
    })
}

pub(super) fn decode(value: ValueRef<'_>) -> rusqlite::Result<Value> {
    let invalid = || rusqlite::Error::UserFunctionError("Invalid APPLY cell".into());
    match value {
        ValueRef::Null => Ok(Value::Null),
        ValueRef::Integer(i) => Ok(Value::Integer(i)),
        ValueRef::Text(bytes) => {
            let (tag, body) = bytes.split_first().ok_or_else(invalid)?;
            let body = std::str::from_utf8(body).map_err(|_| invalid())?;
            match tag {
                b's' => Ok(Value::Text(body.to_owned())),
                b'f' if body.len() == 16 && body.bytes().all(|b| b.is_ascii_hexdigit()) => {
                    let bits = u64::from_str_radix(body, 16).map_err(|_| invalid())?;
                    let f = f64::from_bits(bits);
                    if !f.is_finite() {
                        return Err(invalid());
                    }
                    Ok(Value::Real(f))
                }
                b'h' | b'b' if body.bytes().all(|b| b.is_ascii_hexdigit()) => {
                    let bytes = decode_hex_bytes(body).ok_or_else(invalid)?;
                    if *tag == b'b' {
                        Ok(Value::Blob(bytes))
                    } else {
                        Ok(Value::Text(String::from_utf8(bytes).map_err(|_| invalid())?))
                    }
                }
                _ => Err(invalid()),
            }
        }
        _ => Err(invalid()),
    }
}
