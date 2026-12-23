//! LEFT_SHIFT, RIGHT_SHIFT, GET_BIT, SET_BIT and BIT_COUNT. They work on the
//! bits of the declared type, or on the bytes of a binary value.
use super::*;

/// The bits of a value, the last byte first.
enum Bits {
    Number { bits: u64, width: u32 },
    Bytes(Vec<u8>),
}

impl Bits {
    /// The width is the number of bits of the integer type.
    fn read(raw: ValueRef<'_>, width: u32) -> Option<Self> {
        match raw {
            ValueRef::Integer(n) => Some(Self::Number { bits: n.cast_unsigned() & mask(width), width }),
            ValueRef::Blob(bytes) => Some(Self::Bytes(bytes.to_vec())),
            _ => None,
        }
    }

    fn len(&self) -> i64 {
        match self {
            Self::Number { width, .. } => i64::from(*width),
            Self::Bytes(bytes) => i64::try_from(bytes.len()).unwrap_or(i64::MAX / 8) * 8,
        }
    }

    fn get(&self, at: i64) -> bool {
        match self {
            Self::Number { bits, .. } => bits >> at & 1 != 0,
            Self::Bytes(bytes) => at_byte(bytes.len(), at).is_some_and(|i| bytes[i] >> (at % 8) & 1 != 0),
        }
    }

    fn set(&mut self, at: i64, on: bool) {
        match self {
            Self::Number { bits, .. } => *bits = *bits & !(1 << at) | u64::from(on) << at,
            Self::Bytes(bytes) => if let Some(i) = at_byte(bytes.len(), at) {
                bytes[i] = bytes[i] & !(1 << (at % 8)) | u8::from(on) << (at % 8);
            }
        }
    }

    /// A positive count moves to the left. The new bits are zero.
    fn shifted(self, count: i64) -> Self {
        let len = self.len();
        match self {
            Self::Number { bits, width } => {
                let bits = match u32::try_from(count.unsigned_abs()) {
                    Ok(n) if n < width => if count < 0 { bits >> n } else { bits << n & mask(width) },
                    _ => 0,
                };
                Self::Number { bits, width }
            }
            Self::Bytes(ref bytes) => {
                let mut out = Self::Bytes(vec![0; bytes.len()]);
                if count.unsigned_abs() < len.unsigned_abs() {
                    for at in (0..len).filter(|at| self.get(*at)) {
                        out.set_inside(at + count, len);
                    }
                }
                out
            }
        }
    }

    fn set_inside(&mut self, at: i64, len: i64) {
        if (0..len).contains(&at) {
            self.set(at, true);
        }
    }

    fn ones(&self) -> u32 {
        match self {
            Self::Number { bits, .. } => bits.count_ones(),
            Self::Bytes(bytes) => bytes.iter().map(|b| b.count_ones()).sum(),
        }
    }

    /// The top bit is the sign, except for tinyint.
    fn value(self) -> Value {
        match self {
            Self::Number { bits, width: 8 } => Value::Integer(bits.cast_signed()),
            Self::Number { bits, width } => Value::Integer((bits << (64 - width)).cast_signed() >> (64 - width)),
            Self::Bytes(bytes) => Value::Blob(bytes),
        }
    }
}

fn mask(width: u32) -> u64 {
    u64::MAX >> (64 - width.clamp(1, 64))
}

fn at_byte(len: usize, at: i64) -> Option<usize> {
    len.checked_sub(usize::try_from(at / 8).ok()? + 1)
}

fn position(ctx: &FnContext<'_>, bits: &Bits, function: &str, state: u8) -> rusqlite::Result<i64> {
    let at: i64 = ctx.get(1)?;
    let last = bits.len() - 1;
    if (0..=last).contains(&at) {
        return Ok(at);
    }
    let state = state + u8::from(matches!(bits, Bits::Bytes(_)));
    Err(tsql_udf_err(9838, 16, state, format!("Parameter 2 in function '{function}' is out of range 0 to {last}.")))
}

/// The last argument of each function is the width of the integer type.
pub(super) fn register(conn: &Connection) -> rusqlite::Result<()> {
    let has_null = |ctx: &FnContext<'_>| (0..ctx.len()).any(|i| matches!(ctx.get_raw(i), ValueRef::Null));
    for (name, sign) in [("tsql_left_shift", 1), ("tsql_right_shift", -1)] {
        reg_det(conn, name, 3, move |ctx| {
            if has_null(ctx) { return Ok(Value::Null); }
            let count = ctx.get::<i64>(1)?.saturating_mul(sign);
            Ok(Bits::read(ctx.get_raw(0), ctx.get(2)?).map_or(Value::Null, |bits| bits.shifted(count).value()))
        })?;
    }
    reg_det(conn, "tsql_get_bit", 3, move |ctx| {
        if has_null(ctx) { return Ok(Value::Null); }
        let Some(bits) = Bits::read(ctx.get_raw(0), ctx.get(2)?) else { return Ok(Value::Null) };
        let at = position(ctx, &bits, "get_bit", 0)?;
        Ok(Value::Integer(i64::from(bits.get(at))))
    })?;
    reg_det(conn, "tsql_set_bit", 4, move |ctx| {
        if has_null(ctx) { return Ok(Value::Null); }
        let Some(mut bits) = Bits::read(ctx.get_raw(0), ctx.get(3)?) else { return Ok(Value::Null) };
        let at = position(ctx, &bits, "set_bit", 2)?;
        let on: i64 = ctx.get(2)?;
        if matches!(bits, Bits::Number { .. }) && !(0..=1).contains(&on) {
            return Err(tsql_udf_err(9839, 16, 0, "Parameter 3 in function 'set_bit' must be 0 or 1."));
        }
        bits.set(at, on != 0);
        Ok(bits.value())
    })?;
    reg_det(conn, "tsql_bit_count", 2, |ctx| {
        Ok(Bits::read(ctx.get_raw(0), ctx.get(1)?).map_or(Value::Null, |bits| Value::Integer(bits.ones().into())))
    })
}
