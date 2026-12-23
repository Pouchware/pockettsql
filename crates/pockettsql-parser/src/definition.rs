//! The T-SQL text that the server stores for defaults, checks, computed
//! columns and index filters. It is built from the parsed expression, never
//! from storage SQL.

use crate::ast::{BinaryOp, Expr, FunctionArg, ObjectName, UnaryOp};
use crate::{TokenKind, tokenize};
use pockettsql_types::SqlType;

/// The text of a default, check or computed column, or `None` for an
/// expression without a known form.
pub fn definition(expr: &Expr) -> Option<String> {
    Some(format!("({})", Writer { filter: false }.expr(expr)?))
}

/// Index filters keep IN as it was written.
pub fn filter_definition(expr: &Expr) -> Option<String> {
    Some(format!("({})", Writer { filter: true }.expr(expr)?))
}

struct Writer {
    filter: bool,
}

fn quoted(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

fn object(name: &ObjectName) -> String {
    name.parts.iter().map(|p| quoted(p)).collect::<Vec<_>>().join(".")
}

/// The unary plus has no trace in the stored text.
fn bare(mut expr: &Expr) -> &Expr {
    while let Expr::Unary { op: UnaryOp::Plus, expr: inner } = expr {
        expr = inner;
    }
    expr
}

fn is_literal(expr: &Expr) -> bool {
    matches!(expr, Expr::Int(_) | Expr::Float(_) | Expr::Money(_))
}

fn is_additive(expr: &Expr) -> bool {
    matches!(expr, Expr::BinaryOp { op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::BitAnd
        | BinaryOp::BitOr | BinaryOp::BitXor | BinaryOp::Concat, .. })
}

fn is_product(expr: &Expr) -> bool {
    matches!(expr, Expr::BinaryOp { op: BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod, .. })
}

fn is_negation(expr: &Expr) -> bool {
    matches!(expr, Expr::Unary { op: UnaryOp::Minus, expr } if !is_literal(bare(expr)))
}

fn number(text: &str) -> Option<String> {
    if text.contains(['e', 'E']) {
        let value = text.parse::<f64>().ok()?;
        let (digits, exponent) = format!("{value:.16e}").split_once('e')
            .map(|(d, e)| (d.to_owned(), e.parse::<i32>()))?;
        let exponent = exponent.ok()?;
        let sign = if exponent < 0 { '-' } else { '+' };
        return Some(format!("{digits}e{sign}{:03}", exponent.abs()));
    }
    let digits = text.trim_start_matches('0');
    Some(match digits.chars().next() {
        None | Some('.') => format!("0{digits}"),
        _ => digits.to_owned(),
    })
}

fn literal(expr: &Expr, sign: &str) -> Option<String> {
    Some(match expr {
        // A larger number is a decimal, which has a point.
        Expr::Int(n) if n.parse::<i32>().is_err() => format!("({sign}{}.)", number(n)?),
        Expr::Int(n) | Expr::Float(n) => format!("({sign}{})", number(n)?),
        Expr::Money(n) => format!("(${sign}{n})"),
        _ => return None,
    })
}

fn date_part(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "yy" | "yyyy" => "year",
        "qq" | "q" => "quarter",
        "mm" | "m" => "month",
        "dy" | "y" => "dayofyear",
        "dd" | "d" => "day",
        "wk" | "ww" => "week",
        "dw" | "w" => "weekday",
        "hh" => "hour",
        "mi" | "n" => "minute",
        "ss" | "s" => "second",
        "ms" => "millisecond",
        "mcs" => "microsecond",
        "ns" => "nanosecond",
        "tz" => "tzoffset",
        "isowk" | "isoww" => "iso_week",
        other => return other.to_owned(),
    }.to_owned()
}

fn type_name(ty: &SqlType) -> String {
    let spec = match ty {
        SqlType::UserDefined(name) => return name.split('.').map(quoted).collect::<Vec<_>>().join("."),
        SqlType::Time(7) => "time".into(),
        SqlType::DateTime2(7) => "datetime2".into(),
        SqlType::DateTimeOffset(7) => "datetimeoffset".into(),
        _ => ty.serialize_spec().to_ascii_lowercase(),
    };
    match spec.split_once('(') {
        Some((name, size)) => format!("[{name}]({size}"),
        None => format!("[{spec}]"),
    }
}

impl Writer {
    fn wrapped(&self, expr: &Expr, wrap: bool) -> Option<String> {
        let text = self.expr(expr)?;
        Some(if wrap { format!("({text})") } else { text })
    }

    /// An operand of a comparison.
    fn operand(&self, expr: &Expr) -> Option<String> {
        let expr = bare(expr);
        self.wrapped(expr, is_additive(expr) || is_negation(expr))
    }

    fn is_or(&self, expr: &Expr) -> bool {
        match expr {
            Expr::BinaryOp { op: BinaryOp::Or, .. } => true,
            Expr::InList { list, negated: false, .. } => !self.filter && list.len() > 1,
            _ => false,
        }
    }

    /// A list of several values keeps its form in the filter of an index.
    fn is_choice(&self, expr: &Expr) -> bool {
        self.filter && matches!(expr, Expr::InList { list, .. } if list.len() > 1)
    }

    fn is_and(&self, expr: &Expr) -> bool {
        matches!(expr, Expr::BinaryOp { op: BinaryOp::And, .. } | Expr::Between { negated: false, .. })
    }

    fn list<'a>(&self, items: impl IntoIterator<Item = &'a Expr>, separator: &str) -> Option<String> {
        Some(items.into_iter().map(|e| self.expr(e)).collect::<Option<Vec<_>>>()?.join(separator))
    }

    fn expr(&self, expr: &Expr) -> Option<String> {
        let expr = bare(expr);
        Some(match expr {
            Expr::Null => "NULL".into(),
            Expr::Int(_) | Expr::Float(_) | Expr::Money(_) => literal(expr, "")?,
            Expr::String { value, is_unicode } =>
                format!("{}'{}'", if *is_unicode { "N" } else { "" }, value.replace('\'', "''")),
            Expr::Binary(bytes) => {
                let digits: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
                format!("0x{digits}")
            }
            Expr::SysVar(name) => format!("@@{}", name.trim_start_matches('@').to_ascii_lowercase()),
            Expr::Ident(name) => match name.to_ascii_uppercase().as_str() {
                "CURRENT_TIMESTAMP" => "getdate()".into(),
                "USER" | "CURRENT_USER" | "SESSION_USER" => "user_name()".into(),
                "SYSTEM_USER" => "suser_sname()".into(),
                _ => quoted(name),
            },
            Expr::QuotedIdent(name) => quoted(name),
            Expr::CompoundIdent(parts) => parts.iter().map(|p| quoted(p)).collect::<Vec<_>>().join("."),
            Expr::Unary { op, expr } => {
                let inner = bare(expr);
                match op {
                    UnaryOp::Minus if is_literal(inner) => literal(inner, "-")?,
                    UnaryOp::Minus => format!(" -{}",
                        self.wrapped(inner, is_additive(inner) || is_product(inner) || is_negation(inner))?),
                    UnaryOp::BitNot => format!("~{}", self.wrapped(inner, is_additive(inner) || is_product(inner))?),
                    UnaryOp::Not => format!("NOT {}", self.wrapped(inner, self.is_or(inner) || self.is_and(inner))?),
                    UnaryOp::Plus => return self.expr(inner),
                }
            }
            Expr::BinaryOp { op, left, right } => self.binary(*op, bare(left), bare(right))?,
            Expr::IsNull { expr, negated } => {
                let inner = bare(expr);
                format!("{} IS {}NULL", self.wrapped(inner, is_additive(inner))?, if *negated { "NOT " } else { "" })
            }
            Expr::IsDistinctFrom { left, right, negated } => format!("{} IS {}DISTINCT FROM {}",
                self.operand(left)?, if *negated { "NOT " } else { "" }, self.operand(right)?),
            Expr::InList { expr, list, negated: false } if self.filter && list.len() == 1 =>
                format!("{}={}", self.operand(expr)?, self.operand(&list[0])?),
            Expr::InList { expr, list, negated } if self.filter => format!("{} {}IN ({})",
                self.operand(expr)?, if *negated { "NOT " } else { "" }, self.list(list, ", ")?),
            Expr::InList { expr, list, negated } => {
                let value = self.operand(expr)?;
                let choices = list.iter().rev().map(|item| Some(format!("{value}={}", self.operand(item)?)))
                    .collect::<Option<Vec<_>>>()?;
                let any = choices.join(" OR ");
                match (negated, choices.len()) {
                    (false, _) => any,
                    (true, 1) => format!("NOT {any}"),
                    (true, _) => format!("NOT ({any})"),
                }
            }
            Expr::Between { expr, low, high, negated } => {
                let value = self.operand(expr)?;
                let range = format!("{value}>={} AND {value}<={}", self.operand(low)?, self.operand(high)?);
                if *negated { format!("NOT ({range})") } else { range }
            }
            Expr::Like { expr, pattern, escape, negated } => {
                let mut text = format!("{}{} like {}", if *negated { "NOT " } else { "" }, self.expr(expr)?, self.expr(pattern)?);
                if let Some(escape) = escape {
                    text.push_str(&format!(" escape {} ", self.expr(escape)?));
                }
                text
            }
            Expr::Case { operand, when_clauses, else_clause } => {
                let mut text = String::from("case ");
                if let Some(operand) = operand {
                    text.push_str(&format!("{} ", self.expr(operand)?));
                }
                for (when, then) in when_clauses {
                    text.push_str(&format!("when {} then {} ", self.expr(when)?, self.expr(then)?));
                }
                if let Some(other) = else_clause {
                    text.push_str(&format!("else {}", self.expr(other)?));
                }
                text + " end"
            }
            Expr::Cast { expr, sql_type, is_try } => self.convert(sql_type, expr, None, *is_try)?,
            Expr::Convert { sql_type, expr, style, is_try } => self.convert(sql_type, expr, style.as_deref(), *is_try)?,
            Expr::FunctionCall { name, distinct: false, args, within_group: None, over: None, ignore_nulls: false } =>
                self.call(name, args)?,
            Expr::Collate { expr, collation } => format!("({}) collate {collation}", self.expr(expr)?),
            Expr::AtTimeZone { expr, tz } => format!("({} AT TIME ZONE {})", self.expr(expr)?, self.expr(tz)?),
            Expr::NextValueFor { name, over: None } => format!("NEXT VALUE FOR {}", object(name)),
            _ => return None,
        })
    }

    fn binary(&self, op: BinaryOp, left: &Expr, right: &Expr) -> Option<String> {
        let arithmetic = |symbol: &str, product: bool| {
            let wrap = |e: &Expr| is_additive(e) || is_negation(e) || product && is_product(e);
            Some(format!("{}{symbol}{}", self.wrapped(left, wrap(left))?, self.wrapped(right, wrap(right))?))
        };
        let comparison = |symbol: &str| Some(format!("{}{symbol}{}", self.operand(left)?, self.operand(right)?));
        match op {
            BinaryOp::Add => arithmetic("+", false),
            BinaryOp::Sub => arithmetic("-", false),
            BinaryOp::BitAnd => arithmetic("&", false),
            BinaryOp::BitOr => arithmetic("|", false),
            BinaryOp::BitXor => arithmetic("^", false),
            BinaryOp::Concat => arithmetic("||", false),
            BinaryOp::Mul => arithmetic("*", true),
            BinaryOp::Div => arithmetic("/", true),
            BinaryOp::Mod => arithmetic("%", true),
            BinaryOp::Eq => comparison("="),
            BinaryOp::Neq => comparison("<>"),
            BinaryOp::Lt => comparison("<"),
            BinaryOp::Le => comparison("<="),
            BinaryOp::Gt => comparison(">"),
            BinaryOp::Ge => comparison(">="),
            BinaryOp::And => Some(format!("{} AND {}", self.wrapped(left, self.is_or(left) || self.is_choice(left))?,
                self.wrapped(right, self.is_or(right) || self.is_and(right) || self.is_choice(right))?)),
            BinaryOp::Or => Some(format!("{} OR {}", self.expr(left)?, self.wrapped(right, self.is_or(right))?)),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    fn convert(&self, ty: &SqlType, expr: &Expr, style: Option<&Expr>, is_try: bool) -> Option<String> {
        let (ty, value) = (type_name(ty), self.expr(expr)?);
        Some(match (is_try, style) {
            (true, None) => format!("TRY_CAST({value} AS {ty})"),
            (false, None) => format!("CONVERT({ty},{value})"),
            (_, Some(style)) => format!("{}CONVERT({ty},{value},{})", if is_try { "TRY_" } else { "" }, self.expr(style)?),
        })
    }

    fn call(&self, name: &ObjectName, args: &[FunctionArg]) -> Option<String> {
        let args = args.iter().map(|arg| match arg {
            FunctionArg::Expr(e) => Some(e),
            FunctionArg::Star => None,
        }).collect::<Option<Vec<_>>>()?;
        if name.parts.len() > 1 {
            return Some(format!("{}({})", object(name), self.list(args, ",")?));
        }
        let function = name.table_name().to_ascii_lowercase();
        Some(match (function.as_str(), args.as_slice()) {
            ("year" | "month" | "day", [date]) => format!("datepart({function},{})", self.expr(date)?),
            ("iif", [when, then, other]) => format!("case when {} then {} else {} end",
                self.expr(when)?, self.expr(then)?, self.expr(other)?),
            ("parse" | "try_parse", [value, Expr::String { value: spec, .. }, culture @ ..]) => {
                let ty = type_name(&pockettsql_types::SqlType::deserialize_spec(spec)?);
                let culture = match culture {
                    [culture] => format!(" USING {}", self.expr(culture)?),
                    _ => String::new(),
                };
                format!("{function}({} AS {ty}{culture})", self.expr(value)?)
            }
            ("<<", args) => format!("left_shift({})", self.list(args.iter().copied(), ",")?),
            (">>", args) => format!("right_shift({})", self.list(args.iter().copied(), ",")?),
            ("trim", [text]) => format!("Trim({})", self.expr(text)?),
            ("trim", [text, characters]) => format!("Trim({} FROM {})", self.expr(characters)?, self.expr(text)?),
            ("current_timestamp", []) => "getdate()".into(),
            ("user" | "current_user" | "session_user", []) => "user_name()".into(),
            ("system_user", []) => "suser_sname()".into(),
            ("datepart" | "datename" | "dateadd" | "datediff" | "datediff_big" | "datetrunc" | "date_bucket",
                [Expr::Ident(part), rest @ ..]) =>
                format!("{function}({},{})", date_part(part), self.list(rest.iter().copied(), ",")?),
            _ => format!("{function}({})", self.list(args, ",")?),
        })
    }
}

/// The text that the server keeps for a module: an ALTER becomes a CREATE.
pub fn created_definition(text: &str) -> String {
    let Ok(tokens) = tokenize(text) else { return text.to_owned() };
    let word = |at: usize, word: &str| tokens.get(at)
        .filter(|t| matches!(&t.kind, TokenKind::Ident(w) if w.eq_ignore_ascii_case(word))).map(|t| &t.span);
    if let Some(alter) = word(0, "ALTER") {
        format!("{}CREATE{}", &text[..alter.start], &text[alter.end..])
    } else if let (Some(or), Some(alter)) = (word(1, "OR"), word(2, "ALTER")) {
        [&text[..or.start], &text[or.end..alter.start], &text[alter.end..]].concat()
    } else {
        text.to_owned()
    }
}

/// Whether the options of a module name this one.
pub fn has_option(definition: &str, option: &str) -> bool {
    let Ok(tokens) = tokenize(definition) else { return false };
    let word = |kind: Option<&TokenKind>, text: &str| matches!(kind, Some(TokenKind::Ident(w)) if w.eq_ignore_ascii_case(text));
    tokens.iter().enumerate()
        .take_while(|(_, t)| !word(Some(&t.kind), "SELECT") && !word(Some(&t.kind), "BEGIN"))
        .any(|(i, token)| {
            let before = i.checked_sub(1).map(|b| &tokens[b].kind);
            word(Some(&token.kind), option) && (word(before, "WITH") || before == Some(&TokenKind::Comma))
        })
}

/// Functions with a schema that a stored definition calls.
pub fn called_functions(definition: &str) -> Vec<(String, String)> {
    let Ok(tokens) = tokenize(definition) else { return Vec::new() };
    let name = |kind: &TokenKind| match kind {
        TokenKind::Ident(n) | TokenKind::QuotedIdent(n) | TokenKind::BracketIdent(n) => Some(n.clone()),
        _ => None,
    };
    tokens.windows(4).filter_map(|t| match (&t[1].kind, &t[3].kind) {
        (TokenKind::Dot, TokenKind::LParen) => Some((name(&t[0].kind)?, name(&t[2].kind)?)),
        _ => None,
    }).collect()
}

/// Whether a stored definition or a function body calls a built-in function
/// that can return another value for the same arguments.
pub fn calls_nondeterministic(definition: &str) -> bool {
    nondeterministic_call(definition).is_some()
}

/// The first such call.
pub fn nondeterministic_call(definition: &str) -> Option<String> {
    let tokens = tokenize(definition).ok()?;
    tokens.iter().enumerate().find(|(i, token)| {
        let next = |n: usize| tokens.get(i + n).map(|t| &t.kind);
        match &token.kind {
            TokenKind::Ident(name) => match name.to_ascii_lowercase().as_str() {
                "current_timestamp" => true,
                "getdate" | "getutcdate" | "sysdatetime" | "sysutcdatetime" | "sysdatetimeoffset" | "newid"
                | "newsequentialid" | "host_name" | "host_id" | "app_name" | "user_name" | "suser_name" | "suser_sname"
                | "original_login" | "db_name" | "db_id" | "object_name" | "object_id" | "isdate" | "format"
                | "session_context" | "context_info" | "crypt_gen_random" => next(1) == Some(&TokenKind::LParen),
                "rand" => next(1) == Some(&TokenKind::LParen) && next(2) == Some(&TokenKind::RParen),
                "datepart" => matches!(next(2), Some(TokenKind::Ident(part)) if matches!(part.as_str(), "week" | "weekday")),
                _ => false,
            },
            TokenKind::SysVar(_) => true,
            _ => false,
        }
    }).map(|(_, token)| match &token.kind {
        TokenKind::Ident(name) => name.to_ascii_lowercase(),
        TokenKind::SysVar(name) => format!("@@{name}"),
        _ => String::new(),
    })
}
