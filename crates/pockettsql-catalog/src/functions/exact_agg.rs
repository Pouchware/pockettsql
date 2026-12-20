use super::*;

#[derive(Clone, Copy)]
pub(super) enum ExactAggregate {
    DecimalSum,
    DecimalAverage,
    IntAverage,
    BigIntAverage,
}

pub(super) struct Accumulator {
    sum: SqlDecimal,
    count: i64,
}

fn overflow() -> rusqlite::Error {
    tsql_udf_err(8115, 16, 2, "Arithmetic overflow in aggregate.")
}

impl ExactAggregate {
    fn update(
        &self,
        ctx: &FnContext<'_>,
        state: &mut Accumulator,
        remove: bool,
    ) -> rusqlite::Result<()> {
        let raw = ctx.get_raw(0);
        if matches!(raw, ValueRef::Null) {
            return Ok(());
        }
        let value = value_ref_to_decimal(raw)?;
        let sum = if remove {
            state.sum.checked_sub(value)
        } else {
            state.sum.checked_add(value)
        }
        .map_err(|_| overflow())?;
        let fits = match self {
            Self::IntAverage => i32::try_from(sum.unscaled).is_ok(),
            Self::BigIntAverage => i64::try_from(sum.unscaled).is_ok(),
            _ => sum.unscaled.unsigned_abs() < 10_u128.pow(38),
        };
        if !fits {
            return Err(overflow());
        }
        state.sum = sum;
        state.count += if remove { -1 } else { 1 };
        Ok(())
    }

    fn result(&self, state: Option<&Accumulator>) -> rusqlite::Result<Value> {
        let Some(s) = state.filter(|s| s.count > 0) else {
            return Ok(Value::Null);
        };
        Ok(match self {
            Self::DecimalSum => Value::Text(s.sum.to_string()),
            Self::DecimalAverage => {
                let avg = s
                    .sum
                    .checked_div_to(SqlDecimal::from_i64(s.count), 38, s.sum.scale.max(6))
                    .map_err(|_| overflow())?;
                Value::Text(avg.to_string())
            }
            Self::IntAverage | Self::BigIntAverage => {
                Value::Integer(s.sum.unscaled as i64 / s.count)
            }
        })
    }
}

impl Aggregate<Accumulator, Value> for ExactAggregate {
    fn init(&self, _: &mut FnContext<'_>) -> rusqlite::Result<Accumulator> {
        Ok(Accumulator {
            sum: SqlDecimal::zero(0),
            count: 0,
        })
    }
    fn step(&self, ctx: &mut FnContext<'_>, state: &mut Accumulator) -> rusqlite::Result<()> {
        self.update(ctx, state, false)
    }
    fn finalize(
        &self,
        _: &mut FnContext<'_>,
        state: Option<Accumulator>,
    ) -> rusqlite::Result<Value> {
        self.result(state.as_ref())
    }
}

impl WindowAggregate<Accumulator, Value> for ExactAggregate {
    fn value(&self, state: Option<&mut Accumulator>) -> rusqlite::Result<Value> {
        self.result(state.as_deref())
    }
    fn inverse(&self, ctx: &mut FnContext<'_>, state: &mut Accumulator) -> rusqlite::Result<()> {
        self.update(ctx, state, true)
    }
}
