//! ODBC escapes: `{d '…'}`, `{t '…'}`, `{ts '…'}`, `{guid '…'}` and `{fn …}`.
use super::*;

fn call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::FunctionCall {
        name: ObjectName { parts: vec![name.into()] },
        distinct: false,
        args: args.into_iter().map(FunctionArg::Expr).collect(),
        within_group: None,
        over: None,
        ignore_nulls: false,
    }
}

fn convert(sql_type: SqlType, expr: Expr, style: Option<i32>) -> Expr {
    Expr::Convert {
        sql_type,
        expr: Box::new(expr),
        style: style.map(|style| Box::new(Expr::Int(style.to_string()))),
        is_try: false,
    }
}

fn binary(op: BinaryOp, left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp { op, left: Box::new(left), right: Box::new(right) }
}

fn text(value: &str) -> Expr {
    Expr::String { value: value.into(), is_unicode: false }
}

fn int(value: usize) -> Expr {
    Expr::Int(value.to_string())
}

fn now() -> Expr {
    call("GETDATE", Vec::new())
}

fn today() -> Expr {
    convert(SqlType::VarChar(Some(10)), now(), Some(23))
}

/// The time now from a position of its canonical text, with this many digits
/// after the seconds. A datetime has three; the rest are zeros.
fn now_from(start: usize, digits: usize) -> Expr {
    let canonical = convert(SqlType::VarChar(Some(30)), now(), Some(121));
    let padded = binary(BinaryOp::Add, canonical, text(&"0".repeat(digits.saturating_sub(3))));
    let end = if digits == 0 { 19 } else { 20 + digits };
    convert(SqlType::VarChar(Some(30)), call("SUBSTRING", vec![padded, int(start), int(end + 1 - start)]), None)
}

/// The functions of `{fn …}`, the fewest and most arguments, and the function
/// of T-SQL that does the work.
const FUNCTIONS: &[(&str, usize, usize, &str)] = &[
    ("ABS", 1, 1, "ABS"), ("ACOS", 1, 1, "ACOS"), ("ASCII", 1, 1, "ASCII"), ("ASIN", 1, 1, "ASIN"),
    ("ATAN", 1, 1, "ATAN"), ("ATAN2", 2, 2, "ATN2"), ("BIT_LENGTH", 1, 1, ""), ("CEILING", 1, 1, "CEILING"),
    ("CHAR", 1, 1, "CHAR"), ("CONCAT", 2, 2, ODBC_CONCAT), ("COS", 1, 1, "COS"), ("COT", 1, 1, "COT"),
    ("CURDATE", 0, 0, ""), ("CURTIME", 0, 0, ""), ("DATABASE", 0, 0, "DB_NAME"), ("DAYNAME", 1, 1, "DATENAME weekday"),
    ("DAYOFMONTH", 1, 1, "DATEPART day"), ("DAYOFWEEK", 1, 1, "DATEPART weekday"),
    ("DAYOFYEAR", 1, 1, "DATEPART dayofyear"), ("DEGREES", 1, 1, "DEGREES"), ("DIFFERENCE", 2, 2, "DIFFERENCE"),
    ("EXP", 1, 1, "EXP"), ("FLOOR", 1, 1, "FLOOR"), ("HOUR", 1, 1, "DATEPART hour"), ("IFNULL", 2, 2, "ISNULL"),
    ("INSERT", 4, 4, "STUFF"), ("LCASE", 1, 1, "LOWER"), ("LEFT", 2, 2, "LEFT"), ("LENGTH", 1, 1, "LEN"),
    ("LOCATE", 2, 3, "CHARINDEX"), ("LOG", 1, 1, "LOG"), ("LOG10", 1, 1, "LOG10"), ("LTRIM", 1, 1, "LTRIM"),
    ("MINUTE", 1, 1, "DATEPART minute"), ("MOD", 2, 2, ""), ("MONTH", 1, 1, "MONTH"),
    ("MONTHNAME", 1, 1, "DATENAME month"), ("NOW", 0, 0, "GETDATE"), ("OCTET_LENGTH", 1, 1, "DATALENGTH"),
    ("PI", 0, 0, "PI"), ("POWER", 2, 2, "POWER"), ("QUARTER", 1, 1, "DATEPART quarter"),
    ("RADIANS", 1, 1, "RADIANS"), ("RAND", 0, 1, "RAND"), ("REPEAT", 2, 2, "REPLICATE"),
    ("REPLACE", 3, 3, "REPLACE"), ("RIGHT", 2, 2, "RIGHT"), ("ROUND", 2, 2, "ROUND"), ("RTRIM", 1, 1, "RTRIM"),
    ("SECOND", 1, 1, "DATEPART second"), ("SIGN", 1, 1, "SIGN"), ("SIN", 1, 1, "SIN"),
    ("SOUNDEX", 1, 1, "SOUNDEX"), ("SPACE", 1, 1, "SPACE"), ("SQRT", 1, 1, "SQRT"),
    ("SUBSTRING", 3, 3, "SUBSTRING"), ("TAN", 1, 1, "TAN"), ("TRUNCATE", 2, 2, ""), ("UCASE", 1, 1, "UPPER"),
    ("USER", 0, 0, "USER_NAME"), ("WEEK", 1, 1, "DATEPART week"), ("YEAR", 1, 1, "YEAR"),
];

/// The date part of `SQL_TSI_…`.
fn interval(option: &str) -> Option<&'static str> {
    Some(match option.to_ascii_uppercase().strip_prefix("SQL_TSI_")? {
        "FRAC_SECOND" => "millisecond",
        "SECOND" => "second",
        "MINUTE" => "minute",
        "HOUR" => "hour",
        "DAY" => "day",
        "WEEK" => "week",
        "MONTH" => "month",
        "QUARTER" => "quarter",
        "YEAR" => "year",
        _ => return None,
    })
}

/// The type of `{fn CONVERT(x, SQL_…)}`.
fn odbc_type(option: &str) -> Option<SqlType> {
    Some(match option.to_ascii_uppercase().strip_prefix("SQL_")? {
        "VARCHAR" | "LONGVARCHAR" => SqlType::VarChar(Some(8000)),
        "CHAR" => SqlType::Char(8000),
        "WVARCHAR" | "WLONGVARCHAR" => SqlType::NVarChar(Some(4000)),
        "WCHAR" => SqlType::NChar(4000),
        "BINARY" => SqlType::Binary(8000),
        "VARBINARY" => SqlType::VarBinary(Some(8000)),
        "INTEGER" => SqlType::Int,
        "SMALLINT" => SqlType::SmallInt,
        "TINYINT" => SqlType::TinyInt,
        "BIGINT" => SqlType::BigInt,
        "BIT" => SqlType::Bit,
        "DECIMAL" => SqlType::Decimal { precision: 38, scale: 4 },
        "NUMERIC" => SqlType::Numeric { precision: 38, scale: 4 },
        "REAL" => SqlType::Real,
        "FLOAT" | "DOUBLE" => SqlType::Float,
        "GUID" => SqlType::UniqueIdentifier,
        "TIMESTAMP" | "DATE" | "TIME" => SqlType::DateTime,
        _ => return None,
    })
}

impl Parser<'_> {
    pub(super) fn parse_odbc_escape(&mut self) -> Result<Expr, SqlError> {
        if self.eat_kw("FN") {
            return self.parse_odbc_function();
        }
        let kind = self.parse_identifier()?.to_ascii_lowercase();
        let Some(Token { kind: TokenKind::StringLit { value, .. }, .. }) = self.peek().cloned() else {
            return Err(self.unexpected());
        };
        self.advance();
        // The escape has the ODBC canonical format, whatever DATEFORMAT is.
        match kind.as_str() {
            "d" | "ts" => Ok(convert(SqlType::DateTime, text(&value), Some(121))),
            "t" => {
                let moment = binary(BinaryOp::Add, binary(BinaryOp::Add, today(), text(" ")), text(&value));
                Ok(convert(SqlType::DateTime, moment, Some(121)))
            }
            "guid" => Ok(Expr::Cast { expr: Box::new(text(&value)), sql_type: SqlType::UniqueIdentifier, is_try: false }),
            _ => Err(SqlError::new(155, 15, 1, format!(
                "'{kind}' is not a recognized ODBC date/time extension option."))),
        }
    }

    /// A word that is not quoted.
    fn odbc_word(&mut self) -> Result<String, SqlError> {
        let Some(Token { kind: TokenKind::Ident(word), .. }) = self.peek() else { return Err(self.unexpected()) };
        let word = word.clone();
        self.advance();
        Ok(word)
    }

    fn parse_odbc_function(&mut self) -> Result<Expr, SqlError> {
        let start = self.pos;
        let line = self.current_line();
        let word = self.odbc_word()?;
        let name = word.to_ascii_uppercase();
        let error = |number, state, text: String| SqlError::new(number, 15, state, text).with_line(line);
        let entry = FUNCTIONS.iter().find(|(function, ..)| *function == name);
        match name.as_str() {
            "CURRENT_DATE" | "CURRENT_TIME" | "CURRENT_TIMESTAMP" => {
                let mut digits = 3;
                if name == "CURRENT_DATE" && !self.check_tok(&TokenKind::LParen) {
                    return Err(self.unexpected());
                }
                if self.eat_tok(&TokenKind::LParen) {
                    if name != "CURRENT_DATE"
                        && let Some(Token { kind: TokenKind::IntLit(value), .. }) = self.peek()
                        && let Ok(value) = value.parse::<usize>() && value < 10
                    {
                        digits = value;
                        self.advance();
                    }
                    self.expect_tok(&TokenKind::RParen)?;
                }
                return Ok(match name.as_str() {
                    "CURRENT_DATE" => today(),
                    "CURRENT_TIME" => now_from(12, digits),
                    _ => now_from(1, digits),
                });
            }
            "EXTRACT" => {
                self.expect_tok(&TokenKind::LParen)?;
                if !["YEAR", "MONTH", "DAY", "HOUR", "MINUTE", "SECOND"].iter().any(|part| self.check_kw(part)) {
                    return Err(self.unexpected());
                }
                let part = self.odbc_word()?;
                self.expect_kw("FROM")?;
                let value = self.parse_expr()?;
                self.expect_tok(&TokenKind::RParen)?;
                return Ok(call("DATEPART", vec![Expr::Ident(part), value]));
            }
            "TIMESTAMPADD" | "TIMESTAMPDIFF" => {
                self.expect_tok(&TokenKind::LParen)?;
                let option = self.odbc_word()?;
                let part = interval(&option).ok_or_else(|| error(155, 1, format!("'{option}' is not a recognized {name} option.")))?;
                self.expect_tok(&TokenKind::Comma)?;
                let first = self.parse_expr()?;
                self.expect_tok(&TokenKind::Comma)?;
                let second = self.parse_expr()?;
                self.expect_tok(&TokenKind::RParen)?;
                let native = if name == "TIMESTAMPADD" { "DATEADD" } else { "DATEDIFF" };
                return Ok(call(native, vec![Expr::Ident(part.into()), first, second]));
            }
            "CONVERT" => {
                self.expect_tok(&TokenKind::LParen)?;
                let value = self.parse_expr()?;
                self.expect_tok(&TokenKind::Comma)?;
                let option = self.odbc_word()?;
                let sql_type = odbc_type(&option).ok_or_else(|| error(155, 1, format!("'{option}' is not a recognized ODBC datatype option.")))?;
                self.expect_tok(&TokenKind::RParen)?;
                return Ok(convert(sql_type, value, None));
            }
            _ if entry.is_none() && is_reserved_word(&word) => {
                self.pos = start;
                return Err(self.unexpected());
            }
            _ => {}
        }
        let mut args = self.parse_paren_expr_list()?;
        let Some(&(_, fewest, most, native)) = entry else {
            return Err(error(195, 10, format!("'{word}' is not a recognized built-in function name.")));
        };
        if !(fewest..=most).contains(&args.len()) {
            return Err(if fewest == most {
                error(174, 1, format!("The {name} function requires {fewest} argument(s)."))
            } else {
                error(189, 1, format!("The {name} function requires {fewest} to {most} arguments."))
            });
        }
        if let Some((function, part)) = native.split_once(' ').filter(|_| native != ODBC_CONCAT) {
            args.insert(0, Expr::Ident(part.into()));
            return Ok(call(function, args));
        }
        Ok(match name.as_str() {
            "BIT_LENGTH" => binary(BinaryOp::Mul, call("DATALENGTH", args), int(8)),
            "CURDATE" => today(),
            "CURTIME" => now_from(12, 3),
            "MOD" => {
                let right = args.remove(1);
                binary(BinaryOp::Mod, args.remove(0), right)
            }
            "TRUNCATE" => {
                args.push(int(1));
                call("ROUND", args)
            }
            _ => call(native, args),
        })
    }
}
