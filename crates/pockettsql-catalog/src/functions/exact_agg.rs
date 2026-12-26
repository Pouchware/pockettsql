use super::*;

#[derive(Clone, Copy)]
pub(super) enum ExactAggregate {
    IntSum,
    BigIntSum,
    MoneySum,
    DecimalSum,
    DecimalAverage,
    MoneyAverage,
    IntAverage,
    BigIntAverage,
}

pub(super) struct Accumulator {
    sum: SqlDecimal,
    count: i64,
    null_on_error: bool,
    overflowed: bool,
}

pub(super) struct SessionAggregate {
    kind: ExactAggregate,
    runtime: RuntimeSlot,
}

impl ExactAggregate {
    fn overflow(self) -> rusqlite::Error {
        let name = match self {
            Self::IntSum | Self::IntAverage => "int",
            Self::BigIntSum | Self::BigIntAverage => "bigint",
            Self::MoneySum | Self::MoneyAverage => "money",
            Self::DecimalSum | Self::DecimalAverage => "numeric",
        };
        tsql_udf_err(8115, 16, 2, format!("Arithmetic overflow error converting expression to data type {name}."))
    }

    pub(super) fn with_runtime(self, runtime: RuntimeSlot) -> SessionAggregate {
        SessionAggregate { kind: self, runtime }
    }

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
        .map_err(|_| self.overflow())?;
        let fits = match self {
            Self::IntSum | Self::IntAverage => i32::try_from(sum.unscaled).is_ok(),
            Self::BigIntSum | Self::BigIntAverage => i64::try_from(sum.unscaled).is_ok(),
            Self::MoneySum | Self::MoneyAverage => SqlType::Money.checked_decimal(sum).is_ok(),
            _ => sum.unscaled.unsigned_abs() < 10_u128.pow(38),
        };
        if !fits && !state.null_on_error {
            return Err(self.overflow());
        }
        // A cumulative frame stays NULL after overflow. A moving frame
        // can recover when the offending prefix leaves the frame.
        state.overflowed = !fits || (!remove && state.overflowed);
        state.sum = sum;
        state.count += if remove { -1 } else { 1 };
        Ok(())
    }

    fn result(&self, state: Option<&Accumulator>) -> rusqlite::Result<Value> {
        let Some(s) = state.filter(|s| s.count > 0 && !s.overflowed) else {
            return Ok(Value::Null);
        };
        Ok(match self {
            Self::MoneySum | Self::DecimalSum => Value::Text(s.sum.to_string()),
            Self::MoneyAverage | Self::DecimalAverage => {
                // Divide at the result scale. Converting a six-place average
                // to money later would round a quotient that must truncate.
                let domain = match self {
                    Self::MoneyAverage => SqlType::Money,
                    _ => SqlType::Decimal { precision: 38, scale: s.sum.scale },
                }.sum_or_average_type(true);
                let (precision, scale) = domain.catalog_precision_scale();
                let avg = s
                    .sum
                    .sql_quotient(SqlDecimal::from_i64(s.count), precision, scale)
                    .and_then(|d| domain.checked_decimal(d));
                match avg {
                    Ok(d) => Value::Text(d.to_string()),
                    Err(_) if s.null_on_error => Value::Null,
                    Err(_) => return Err(self.overflow()),
                }
            }
            Self::IntSum | Self::BigIntSum | Self::IntAverage | Self::BigIntAverage => {
                let sum = i64::try_from(s.sum.unscaled).map_err(|_| self.overflow())?;
                Value::Integer(if matches!(self, Self::IntAverage | Self::BigIntAverage) {
                    sum / s.count
                } else {
                    sum
                })
            }
        })
    }
}

impl SessionAggregate {
    /// An overflow that gives NULL sends a message.
    fn noted(&self, state: Option<&Accumulator>) -> rusqlite::Result<Value> {
        let value = self.kind.result(state)?;
        if value == Value::Null && state.is_some_and(|s| s.null_on_error && s.count > 0) {
            self.runtime.with_write(|rt| {
                rt.suppress_arithmetic(8115);
            });
        }
        Ok(value)
    }
}

impl Aggregate<Accumulator, Value> for SessionAggregate {
    fn init(&self, _: &mut FnContext<'_>) -> rusqlite::Result<Accumulator> {
        Ok(Accumulator {
            sum: SqlDecimal::zero(0),
            count: 0,
            null_on_error: self.runtime.with_read(|rt| rt.arithmetic_returns_null()),
            overflowed: false,
        })
    }
    fn step(&self, ctx: &mut FnContext<'_>, state: &mut Accumulator) -> rusqlite::Result<()> {
        self.kind.update(ctx, state, false)
    }
    fn finalize(
        &self,
        _: &mut FnContext<'_>,
        state: Option<Accumulator>,
    ) -> rusqlite::Result<Value> {
        self.noted(state.as_ref())
    }
}

impl WindowAggregate<Accumulator, Value> for SessionAggregate {
    fn value(&self, state: Option<&mut Accumulator>) -> rusqlite::Result<Value> {
        self.noted(state.as_deref())
    }
    fn inverse(&self, ctx: &mut FnContext<'_>, state: &mut Accumulator) -> rusqlite::Result<()> {
        self.kind.update(ctx, state, true)
    }
}
