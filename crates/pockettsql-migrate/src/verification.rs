use crate::ddl_emit::bracket_ident;
use crate::model::ColumnDef;
use pockettsql_types::{SqlError, SqlValue};
use std::collections::HashMap;

pub(crate) fn build_select_projection(loadable_cols: &[&ColumnDef]) -> String {
    loadable_cols
        .iter()
        .map(|c| {
            let b = bracket_ident(&c.name);
            match c.type_name.to_ascii_lowercase().as_str() {
                "hierarchyid" => format!("{b}.ToString() AS {b}"),
                "geometry" | "geography" => format!("{b}.STAsText() AS {b}"),
                "xml" => format!("CAST({b} AS NVARCHAR(MAX)) AS {b}"),
                _ => b,
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn parse_naive_dt_str(s: &str) -> Option<chrono::NaiveDateTime> {
    let t = s.trim();
    chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%.f"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S"))
        .ok()
}

fn parse_naive_time_str(s: &str) -> Option<chrono::NaiveTime> {
    let t = s.trim();
    chrono::NaiveTime::parse_from_str(t, "%H:%M:%S%.f")
        .or_else(|_| chrono::NaiveTime::parse_from_str(t, "%H:%M:%S"))
        .ok()
        .or_else(|| parse_naive_dt_str(t).map(|dt| dt.time()))
}

fn clock_value(v: &SqlValue) -> Option<chrono::NaiveTime> {
    match v {
        SqlValue::DateTime2(dt) => Some(dt.time()),
        SqlValue::String(text) => parse_naive_time_str(text),
        _ => None,
    }
}

fn trim_decimal_str(s: &str) -> String {
    let t = s.trim();
    if let Some((int_part, frac)) = t.split_once('.') {
        let trimmed_frac = frac.trim_end_matches('0');
        if trimmed_frac.is_empty() {
            int_part.to_string()
        } else {
            format!("{int_part}.{trimmed_frac}")
        }
    } else {
        t.to_string()
    }
}

// Typed keys keep hash equality identical to ordered comparison. Borrow LOBs
// so verification never has to stringify or duplicate the payload.
#[derive(PartialEq, Eq, Hash)]
enum Cell<'a> {
    Null,
    Bit(bool),
    Tiny(u8),
    Small(i16),
    Int(i32),
    Big(i64),
    Real(u32),
    Float(u64),
    Decimal(String),
    Text(&'a str),
    Binary(&'a [u8]),
    Guid([u8; 16]),
    Date(chrono::NaiveDate),
    Time(chrono::NaiveTime),
    Stamp(chrono::NaiveDateTime),
    Offset(chrono::NaiveDateTime, i16),
    Variant(&'a pockettsql_types::SqlType, Box<Cell<'a>>),
}

fn cell<'a>(ty: &str, v: &'a SqlValue) -> Option<Cell<'a>> {
    use SqlValue::*;
    if v.is_null() {
        return Some(Cell::Null);
    }
    if ty == "time" {
        return clock_value(v).map(Cell::Time);
    }
    Some(match v {
        Null => Cell::Null,
        Bit(x) => Cell::Bit(*x),
        TinyInt(x) => Cell::Tiny(*x),
        SmallInt(x) => Cell::Small(*x),
        Int(x) => Cell::Int(*x),
        BigInt(x) => Cell::Big(*x),
        Real(x) => Cell::Real(x.to_bits()),
        Float(x) => Cell::Float(x.to_bits()),
        Decimal(x) => Cell::Decimal(trim_decimal_str(&x.to_string())),
        Binary(x) => Cell::Binary(x),
        Guid(x) => Cell::Guid(*x),
        Date(x) => Cell::Date(*x),
        DateTime2(x) => Cell::Stamp(*x),
        DateTimeOffset { dt, offset_minutes } => Cell::Offset(*dt, *offset_minutes),
        Variant { base_type, value } => Cell::Variant(base_type, Box::new(cell("", value)?)),
        String(s) => match ty {
            "decimal" | "numeric" | "money" | "smallmoney" => Cell::Decimal(trim_decimal_str(s)),
            "datetime" | "datetime2" | "smalldatetime" => Cell::Stamp(parse_naive_dt_str(s)?),
            "date" => Cell::Date(chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok()?),
            "datetimeoffset" => {
                let dto = chrono::DateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S%.f %:z")
                    .or_else(|_| {
                        chrono::DateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S%.f %z")
                    })
                    .ok()?;
                Cell::Offset(
                    dto.naive_local(),
                    i16::try_from(dto.offset().local_minus_utc() / 60).ok()?,
                )
            }
            _ => Cell::Text(s),
        },
    })
}

fn values_equivalent(ty: &str, a: &SqlValue, b: &SqlValue) -> bool {
    cell(ty, a).zip(cell(ty, b)).is_some_and(|(x, y)| x == y)
}

fn row_key<'a>(types: &[String], row: &'a [SqlValue]) -> Result<Vec<Cell<'a>>, SqlError> {
    types
        .iter()
        .zip(row)
        .map(|(ty, v)| {
            cell(ty, v).ok_or_else(|| {
                SqlError::internal(format!("Invalid {ty} in migration verification."))
            })
        })
        .collect()
}

pub(crate) fn mismatch(
    types: &[String],
    src: &[Vec<SqlValue>],
    dst: &[Vec<SqlValue>],
    ordered: bool,
) -> Result<Option<usize>, SqlError> {
    if src.len() != dst.len() || src.iter().chain(dst).any(|r| r.len() != types.len()) {
        return Err(SqlError::internal("Verification result shape mismatch."));
    }
    if ordered {
        return Ok(src.iter().zip(dst).position(|(a, b)| {
            types
                .iter()
                .zip(a.iter().zip(b))
                .any(|(ty, (x, y))| !values_equivalent(ty, x, y))
        }));
    }
    let mut counts = HashMap::new();
    for row in src {
        *counts.entry(row_key(types, row)?).or_insert(0usize) += 1;
    }
    for (i, row) in dst.iter().enumerate() {
        let Some(n) = counts.get_mut(&row_key(types, row)?).filter(|n| **n > 0) else {
            return Ok(Some(i));
        };
        *n -= 1;
    }
    Ok(None)
}

#[cfg(test)]
mod verification_tests {
    use super::*;

    #[test]
    fn verification_checks_tail_and_duplicate_counts() {
        let types = ["int".to_owned()];
        let rows: Vec<_> = (0..2003).map(|i| vec![SqlValue::Int(i / 2)]).collect();
        let mut copy = rows.clone();
        copy.reverse();
        assert_eq!(mismatch(&types, &rows, &copy, false).unwrap(), None);
        copy.reverse();
        copy[2002] = copy[2000].clone();
        for ordered in [true, false] {
            assert_eq!(mismatch(&types, &rows, &copy, ordered).unwrap(), Some(2002));
        }
    }

    #[test]
    fn time_carriers_do_not_mask_date_precision_text_or_null_differences() {
        let dt = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
            .unwrap()
            .and_hms_nano_opt(1, 2, 3, 100)
            .unwrap();
        let v = SqlValue::DateTime2(dt);
        let t = SqlValue::String("01:02:03.0000001".into());
        assert!(values_equivalent("time", &v, &t));
        assert!(!values_equivalent("datetime2", &v, &t));
        assert!(!values_equivalent(
            "time",
            &v,
            &SqlValue::String("01:02:03".into())
        ));
        assert!(!values_equivalent(
            "varchar",
            &t,
            &SqlValue::String("01:02:03.0000001 ".into())
        ));
        assert!(!values_equivalent(
            "varchar",
            &SqlValue::Null,
            &SqlValue::String("NULL".into())
        ));
    }
}
