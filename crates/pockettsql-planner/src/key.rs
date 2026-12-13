use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

use chrono::{Datelike, NaiveDateTime};
use pockettsql_types::SqlValue;
use serde::{Deserialize, Serialize};

/// Normalized, comparable, hashable key for join keys, GROUP BY keys, ORDER BY keys,
/// MCV frequency maps, and histogram bounds.
///
/// Key invariants:
/// 1. Integral numerics (`Bit`, `TinyInt`, `SmallInt`, `Int`, `BigInt`, integral `Decimal`,
///    and exact integral `Float` within 2^53) normalize to `SqlKey::Int(i128)` so `5 = 5.00 = 5.0`
///    hash and compare identically.
/// 2. Fractional `Decimal` strips trailing decimal zeros (`1.50` == `1.5`).
/// 3. `Float` canonicalizes `-0.0` to `+0.0` and NaN to a single bit pattern.
/// 4. Under `CI_AS` collations, strings trim trailing ASCII spaces (SQL Server ANSI comparison)
///    and lowercase; under `CS`/`BIN2`, case and trailing whitespace are preserved.
/// 5. `Date`, `DateTime2`, and UTC `DateTimeOffset` normalize into `TimestampMicros(i128)` so
///    date/datetime joins and comparisons agree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SqlKey {
    Null,
    Int(i128),
    Decimal { unscaled: i128, scale: u8 },
    Float(u64),
    Text(String),
    Bytes(Vec<u8>),
    TimestampMicros(i128),
    Guid([u8; 16]),
}

const UNIX_EPOCH_CE_DAYS: i64 = 719_163; // NaiveDate::from_ymd_opt(1970, 1, 1).num_days_from_ce()

fn pow10_i128(exp: u8) -> Option<i128> {
    10i128.checked_pow(exp as u32)
}

fn normalize_decimal(mut unscaled: i128, mut scale: u8) -> SqlKey {
    if unscaled == 0 {
        return SqlKey::Int(0);
    }
    while scale > 0 && unscaled % 10 == 0 {
        unscaled /= 10;
        scale -= 1;
    }
    if scale == 0 {
        SqlKey::Int(unscaled)
    } else {
        SqlKey::Decimal { unscaled, scale }
    }
}

fn normalize_float(f: f64) -> SqlKey {
    if f.is_nan() {
        return SqlKey::Float(f64::NAN.to_bits());
    }
    let f = if f == 0.0 { 0.0 } else { f };
    if f.is_finite() && f.fract() == 0.0 && (-9_007_199_254_740_991.0..=9_007_199_254_740_991.0).contains(&f)
    {
        return SqlKey::Int(f as i128);
    }
    SqlKey::Float(f.to_bits())
}

fn naive_dt_to_micros(dt: NaiveDateTime) -> i128 {
    let days = dt.date().num_days_from_ce() as i64 - UNIX_EPOCH_CE_DAYS;
    let time = dt.time();
    use chrono::Timelike;
    let secs = (time.hour() as i64) * 3600 + (time.minute() as i64) * 60 + (time.second() as i64);
    let total_secs = days as i128 * 86_400 + secs as i128;
    total_secs * 1_000_000 + (time.nanosecond() as i128 / 1_000)
}

impl SqlKey {
    pub fn from_sql_value(val: &SqlValue, ci_as: bool) -> Self {
        match val {
            SqlValue::Null => SqlKey::Null,
            SqlValue::Bit(b) => SqlKey::Int(if *b { 1 } else { 0 }),
            SqlValue::TinyInt(v) => SqlKey::Int(*v as i128),
            SqlValue::SmallInt(v) => SqlKey::Int(*v as i128),
            SqlValue::Int(v) => SqlKey::Int(*v as i128),
            SqlValue::BigInt(v) => SqlKey::Int(*v as i128),
            SqlValue::Real(v) => normalize_float(*v as f64),
            SqlValue::Float(v) => normalize_float(*v),
            SqlValue::Decimal(d) => normalize_decimal(d.unscaled, d.scale),
            SqlValue::String(s) => {
                if ci_as {
                    SqlKey::Text(s.trim_end_matches(' ').to_lowercase())
                } else {
                    SqlKey::Text(s.clone())
                }
            }
            SqlValue::Binary(b) => SqlKey::Bytes(b.clone()),
            SqlValue::Guid(g) => SqlKey::Guid(*g),
            SqlValue::Date(d) => {
                let dt = d.and_hms_opt(0, 0, 0).unwrap_or_default();
                SqlKey::TimestampMicros(naive_dt_to_micros(dt))
            }
            SqlValue::DateTime2(dt) => SqlKey::TimestampMicros(naive_dt_to_micros(*dt)),
            SqlValue::DateTimeOffset { dt, offset_minutes } => {
                let local_micros = naive_dt_to_micros(*dt);
                let utc_micros = local_micros - (*offset_minutes as i128) * 60 * 1_000_000;
                SqlKey::TimestampMicros(utc_micros)
            }
            SqlValue::Variant { value, .. } => Self::from_sql_value(value, ci_as),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, SqlKey::Null)
    }

    pub fn variant_rank(&self) -> u8 {
        match self {
            SqlKey::Null => 0,
            SqlKey::Int(_) | SqlKey::Decimal { .. } | SqlKey::Float(_) => 1,
            SqlKey::Text(_) => 2,
            SqlKey::Bytes(_) => 3,
            SqlKey::TimestampMicros(_) => 4,
            SqlKey::Guid(_) => 5,
        }
    }

    /// Approximate f64 value for numeric keys (used for total ordering across Float/Decimal
    /// and histogram interpolation).
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            SqlKey::Int(v) => Some(*v as f64),
            SqlKey::Decimal { unscaled, scale } => {
                Some((*unscaled as f64) / 10f64.powi(*scale as i32))
            }
            SqlKey::Float(bits) => Some(f64::from_bits(*bits)),
            SqlKey::TimestampMicros(m) => Some(*m as f64),
            _ => None,
        }
    }

    fn numeric_subtype_rank(&self) -> u8 {
        match self {
            SqlKey::Int(_) => 0,
            SqlKey::Decimal { .. } => 1,
            SqlKey::Float(_) => 2,
            _ => 3,
        }
    }

    fn cmp_int_decimal(i: i128, u: i128, s: u8) -> Ordering {
        if let Some(p) = pow10_i128(s)
            && let Some(scaled_i) = i.checked_mul(p)
        {
            return scaled_i.cmp(&u);
        }
        // Fallback by splitting into integer + remainder so huge scales never misorder.
        let p = pow10_i128(s);
        if let Some(p) = p {
            let u_int = u.div_euclid(p);
            let u_rem = u.rem_euclid(p);
            match i.cmp(&u_int) {
                Ordering::Equal => {
                    // u_rem > 0 (since fractional Decimal always has scale > 0 & rem != 0)
                    if u_rem == 0 { Ordering::Equal } else { Ordering::Less }
                }
                ord => ord,
            }
        } else {
            // scale >= 39: |u / 10^s| < 1 because i128 < 1.7e38 < 10^39
            if i == 0 {
                if u > 0 { Ordering::Less } else if u < 0 { Ordering::Greater } else { Ordering::Equal }
            } else if i > 0 {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
    }

    fn cmp_decimal_decimal(ua: i128, sa: u8, ub: i128, sb: u8) -> Ordering {
        if sa == sb {
            return ua.cmp(&ub);
        }
        if sa < sb {
            let diff = sb - sa;
            if let Some(p) = pow10_i128(diff)
                && let Some(scaled_a) = ua.checked_mul(p)
            {
                return scaled_a.cmp(&ub);
            }
        } else {
            let diff = sa - sb;
            if let Some(p) = pow10_i128(diff)
                && let Some(scaled_b) = ub.checked_mul(p)
            {
                return ua.cmp(&scaled_b);
            }
        }
        let fa = (ua as f64) / 10f64.powi(sa as i32);
        let fb = (ub as f64) / 10f64.powi(sb as i32);
        fa.total_cmp(&fb)
    }

    fn cmp_numeric(&self, other: &Self) -> Ordering {
        match (self, other) {
            (SqlKey::Int(a), SqlKey::Int(b)) => a.cmp(b),
            (SqlKey::Int(a), SqlKey::Decimal { unscaled, scale }) => {
                Self::cmp_int_decimal(*a, *unscaled, *scale)
            }
            (SqlKey::Decimal { unscaled, scale }, SqlKey::Int(b)) => {
                Self::cmp_int_decimal(*b, *unscaled, *scale).reverse()
            }
            (
                SqlKey::Decimal {
                    unscaled: ua,
                    scale: sa,
                },
                SqlKey::Decimal {
                    unscaled: ub,
                    scale: sb,
                },
            ) => Self::cmp_decimal_decimal(*ua, *sa, *ub, *sb),
            (SqlKey::Float(ba), SqlKey::Float(bb)) => {
                f64::from_bits(*ba).total_cmp(&f64::from_bits(*bb))
            }
            // Mixed Int/Decimal vs Float: lexicographic (f64::total_cmp, subtype_rank)
            // keeps strict transitivity AND avoids Eq/Ord mismatch on unrepresentable literals.
            (a, b) => {
                let fa = a.as_f64().unwrap_or(0.0);
                let fb = b.as_f64().unwrap_or(0.0);
                fa.total_cmp(&fb)
                    .then_with(|| a.numeric_subtype_rank().cmp(&b.numeric_subtype_rank()))
            }
        }
    }
}

impl PartialEq for SqlKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for SqlKey {}

impl PartialOrd for SqlKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SqlKey {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.variant_rank().cmp(&other.variant_rank()) {
            Ordering::Equal => match (self, other) {
                (SqlKey::Null, SqlKey::Null) => Ordering::Equal,
                (
                    SqlKey::Int(_) | SqlKey::Decimal { .. } | SqlKey::Float(_),
                    SqlKey::Int(_) | SqlKey::Decimal { .. } | SqlKey::Float(_),
                ) => self.cmp_numeric(other),
                (SqlKey::Text(a), SqlKey::Text(b)) => a.cmp(b),
                (SqlKey::Bytes(a), SqlKey::Bytes(b)) => a.cmp(b),
                (SqlKey::TimestampMicros(a), SqlKey::TimestampMicros(b)) => a.cmp(b),
                (SqlKey::Guid(a), SqlKey::Guid(b)) => a.cmp(b),
                _ => Ordering::Equal,
            },
            ord => ord,
        }
    }
}

impl Hash for SqlKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            SqlKey::Null => {}
            SqlKey::Int(v) => v.hash(state),
            SqlKey::Decimal { unscaled, scale } => {
                unscaled.hash(state);
                scale.hash(state);
            }
            SqlKey::Float(bits) => bits.hash(state),
            SqlKey::Text(s) => s.hash(state),
            SqlKey::Bytes(b) => b.hash(state),
            SqlKey::TimestampMicros(m) => m.hash(state),
            SqlKey::Guid(g) => g.hash(state),
        }
    }
}

/// Display helper for SHOWPLAN and diagnostics.
impl std::fmt::Display for SqlKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SqlKey::Null => write!(f, "NULL"),
            SqlKey::Int(v) => write!(f, "{v}"),
            SqlKey::Decimal { unscaled, scale } => {
                let div = 10i128.pow(*scale as u32);
                let int_p = unscaled / div;
                let frac_p = (unscaled % div).abs();
                write!(f, "{int_p}.{frac_p:0width$}", width = *scale as usize)
            }
            SqlKey::Float(bits) => write!(f, "{}", f64::from_bits(*bits)),
            SqlKey::Text(s) => write!(f, "'{s}'"),
            SqlKey::Bytes(b) => write!(f, "0x{}B", b.len()),
            SqlKey::TimestampMicros(m) => write!(f, "ts:{m}"),
            SqlKey::Guid(g) => write!(f, "guid:{:02x}{:02x}", g[0], g[1]),
        }
    }
}
