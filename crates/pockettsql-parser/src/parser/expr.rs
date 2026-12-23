use super::*;

impl<'a> Parser<'a> {
    /// ALL in an aggregate says what holds without it. The result is false,
    /// because the values are not DISTINCT.
    fn eat_all(&mut self, function: &str) -> bool {
        if ["COUNT", "COUNT_BIG", "SUM", "AVG", "MIN", "MAX", "STDEV", "STDEVP", "VAR", "VARP", "CHECKSUM_AGG"]
            .iter().any(|name| function.eq_ignore_ascii_case(name))
        {
            self.eat_kw("ALL");
        }
        false
    }

    pub fn parse_expr(&mut self) -> Result<Expr, SqlError> {
        self.parse_expr_bp(0)
    }

    /// The expression of WHERE, ON, IF and other places that need a condition.
    pub(super) fn parse_condition(&mut self) -> Result<Expr, SqlError> {
        let condition = self.parse_expr()?;
        self.require_condition(&condition)?;
        Ok(condition)
    }

    /// The expression of a select list or an argument: no condition.
    pub(super) fn parse_value(&mut self) -> Result<Expr, SqlError> {
        if self.check_kw("NOT") || self.check_kw("EXISTS") {
            return Err(self.unexpected());
        }
        self.parse_expr_bp(31)
    }

    /// AND and OR are associative. A generated condition can have thousands of
    /// terms, so a long one becomes a balanced tree and not a deep one.
    fn join_conditions(op: BinaryOp, mut terms: Vec<Expr>) -> Expr {
        let join = |left: Expr, right: Expr| Expr::BinaryOp { op, left: Box::new(left), right: Box::new(right) };
        while terms.len() > 32 {
            let mut pairs = Vec::with_capacity(terms.len().div_ceil(2));
            let mut rest = terms.into_iter();
            while let Some(left) = rest.next() {
                pairs.push(match rest.next() {
                    Some(right) => join(left, right),
                    None => left,
                });
            }
            terms = pairs;
        }
        let mut terms = terms.into_iter();
        let first = terms.next().expect("a condition has terms");
        terms.fold(first, join)
    }

    fn is_condition(e: &Expr) -> bool {
        match e {
            Expr::BinaryOp { op, .. } => matches!(op, BinaryOp::Eq | BinaryOp::Neq | BinaryOp::Lt | BinaryOp::Le
                | BinaryOp::Gt | BinaryOp::Ge | BinaryOp::And | BinaryOp::Or),
            Expr::Unary { op, .. } => *op == UnaryOp::Not,
            Expr::IsNull { .. } | Expr::IsDistinctFrom { .. } | Expr::Between { .. } | Expr::Like { .. } | Expr::InList { .. }
            | Expr::InSubquery { .. } | Expr::Exists { .. } | Expr::QuantifiedCompare { .. } => true,
            Expr::FunctionCall { name, .. } => ["UPDATE", "CONTAINS", "FREETEXT", "REGEXP_LIKE"].iter()
                .any(|f| name.table_name().eq_ignore_ascii_case(f)),
            _ => false,
        }
    }

    fn require_condition(&self, e: &Expr) -> Result<(), SqlError> {
        if Self::is_condition(e) || matches!(e, Expr::Bool(_)) {
            return Ok(());
        }
        // The token after the value, or the last one of the batch.
        Err(self.not_a_condition(self.peek().or_else(|| self.tokens.last())))
    }

    fn not_a_condition(&self, near: Option<&Token>) -> SqlError {
        let (text, line) = near.map_or(("", 1), |t| (match &t.kind {
            TokenKind::StringLit { value, .. } => value.as_str(),
            TokenKind::BracketIdent(name) | TokenKind::QuotedIdent(name) => name.as_str(),
            _ => t.lexeme.as_str(),
        }, t.span.line));
        SqlError::new(4145, 15, 1, format!(
            "An expression of non-boolean type specified in a context where a condition is expected, near '{text}'.")).with_line(line)
    }

    pub(super) fn parse_expr_bp(&mut self, min_bp: u8) -> Result<Expr, SqlError> {
        pockettsql_types::stack::check_nesting()?;
        let mut lhs = self.parse_prefix()?;

        loop {
            // Postfix / special SQL predicates
            if self.check_kw("IS") {
                if 30 < min_bp {
                    break;
                }
                self.advance();
                let negated = self.eat_kw("NOT");
                if self.eat_kw("DISTINCT") {
                    self.expect_kw("FROM")?;
                    let rhs = self.parse_expr_bp(31)?;
                    lhs = Expr::IsDistinctFrom {
                        left: Box::new(lhs),
                        right: Box::new(rhs),
                        negated,
                    };
                    continue;
                }
                self.expect_kw("NULL")?;
                lhs = Expr::IsNull {
                    expr: Box::new(lhs),
                    negated,
                };
                continue;
            }

            if self.check_kw("NOT") && (self.check_kw_at(1, "IN") || self.check_kw_at(1, "BETWEEN") || self.check_kw_at(1, "LIKE")) {
                if 30 < min_bp {
                    break;
                }
                self.advance(); // NOT
                lhs = self.parse_sql_predicate(lhs, true)?;
                continue;
            }

            if self.check_kw("IN") || self.check_kw("BETWEEN") || self.check_kw("LIKE") {
                if 30 < min_bp {
                    break;
                }
                lhs = self.parse_sql_predicate(lhs, false)?;
                continue;
            }

            if let Some(shift) = self.peek_shift() {
                if 50 < min_bp {
                    break;
                }
                self.advance();
                self.advance();
                let count = self.parse_expr_bp(51)?;
                lhs = Expr::FunctionCall {
                    name: ObjectName::single(shift),
                    distinct: false,
                    args: vec![FunctionArg::Expr(lhs), FunctionArg::Expr(count)],
                    within_group: None,
                    over: None,
                    ignore_nulls: false,
                };
                continue;
            }

            let Some((op, l_bp, r_bp)) = self.peek_infix_op() else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            let logical = matches!(op, BinaryOp::And | BinaryOp::Or);
            if logical {
                self.require_condition(&lhs)?;
            } else if Self::is_condition(&lhs) {
                return Err(self.unexpected());
            }
            self.advance();
            if matches!(
                op,
                BinaryOp::Eq
                    | BinaryOp::Neq
                    | BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge
            ) && (self.check_kw("ALL") || self.check_kw("ANY") || self.check_kw("SOME"))
                && matches!(self.peek_n(1), Some(Token { kind: TokenKind::LParen, .. }))
            {
                let q = if self.eat_kw("ALL") {
                    Quantifier::All
                } else {
                    self.advance(); // ANY or SOME
                    Quantifier::Any
                };
                self.expect_tok(&TokenKind::LParen)?;
                let subquery = Box::new(self.parse_subquery()?);
                self.expect_tok(&TokenKind::RParen)?;
                lhs = Expr::QuantifiedCompare {
                    left: Box::new(lhs),
                    op,
                    quantifier: q,
                    subquery,
                };
                continue;
            }
            if logical {
                let mut terms = vec![lhs];
                loop {
                    let term = self.parse_expr_bp(r_bp)?;
                    self.require_condition(&term)?;
                    terms.push(term);
                    if !matches!(self.peek_infix_op(), Some((next, ..)) if next == op) {
                        break;
                    }
                    self.advance();
                }
                lhs = Self::join_conditions(op, terms);
                continue;
            }
            let rhs = self.parse_expr_bp(r_bp)?;
            lhs = Expr::BinaryOp {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }

        Ok(lhs)
    }

    pub(super) fn parse_sql_predicate(&mut self, lhs: Expr, negated: bool) -> Result<Expr, SqlError> {
        if self.eat_kw("IN") {
            self.expect_tok(&TokenKind::LParen)?;
            if self.check_kw("SELECT") || self.check_kw("WITH") {
                let subquery = Box::new(self.parse_subquery()?);
                self.expect_tok(&TokenKind::RParen)?;
                return Ok(Expr::InSubquery {
                    expr: Box::new(lhs),
                    subquery,
                    negated,
                });
            }
            let mut list = Vec::new();
            if !self.check_tok(&TokenKind::RParen) {
                loop {
                    list.push(self.parse_expr()?);
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(Expr::InList {
                expr: Box::new(lhs),
                list,
                negated,
            });
        }
        if self.eat_kw("BETWEEN") {
            let low = self.parse_expr_bp(35)?;
            self.expect_kw("AND")?;
            let high = self.parse_expr_bp(35)?;
            return Ok(Expr::Between {
                expr: Box::new(lhs),
                low: Box::new(low),
                high: Box::new(high),
                negated,
            });
        }
        if self.eat_kw("LIKE") {
            let pattern = self.parse_expr_bp(35)?;
            let escape = if self.eat_kw("ESCAPE") {
                Some(Box::new(self.parse_expr_bp(35)?))
            } else {
                None
            };
            return Ok(Expr::Like {
                expr: Box::new(lhs),
                pattern: Box::new(pattern),
                escape,
                negated,
            });
        }
        Err(self.unexpected())
    }

    /// `<<` or `>>`, written without a space. They have the precedence of + and -.
    fn peek_shift(&self) -> Option<&'static str> {
        let (first, second) = (self.peek()?, self.peek_n(1)?);
        let shift = match (&first.kind, &second.kind) {
            (TokenKind::Lt, TokenKind::Lt) => "<<",
            (TokenKind::Gt, TokenKind::Gt) => ">>",
            _ => return None,
        };
        (first.span.end == second.span.start).then_some(shift)
    }

    pub(super) fn peek_infix_op(&self) -> Option<(BinaryOp, u8, u8)> {
        if self.check_kw("OR") {
            return Some((BinaryOp::Or, 10, 11));
        }
        if self.check_kw("AND") {
            return Some((BinaryOp::And, 20, 21));
        }
        let tok = self.peek()?;
        match tok.kind {
            TokenKind::Eq => Some((BinaryOp::Eq, 30, 31)),
            TokenKind::Neq => Some((BinaryOp::Neq, 30, 31)),
            TokenKind::Lt => Some((BinaryOp::Lt, 30, 31)),
            TokenKind::Le | TokenKind::BangGt => Some((BinaryOp::Le, 30, 31)),
            TokenKind::Gt => Some((BinaryOp::Gt, 30, 31)),
            TokenKind::Ge | TokenKind::BangLt => Some((BinaryOp::Ge, 30, 31)),
            // T-SQL gives bitwise operators the precedence of + and -.
            TokenKind::Pipe => Some((BinaryOp::BitOr, 50, 51)),
            TokenKind::PipePipe => Some((BinaryOp::Concat, 50, 51)),
            TokenKind::Caret => Some((BinaryOp::BitXor, 50, 51)),
            TokenKind::Amp => Some((BinaryOp::BitAnd, 50, 51)),
            TokenKind::Plus => Some((BinaryOp::Add, 50, 51)),
            TokenKind::Minus => Some((BinaryOp::Sub, 50, 51)),
            TokenKind::Star => Some((BinaryOp::Mul, 60, 61)),
            TokenKind::Slash => Some((BinaryOp::Div, 60, 61)),
            TokenKind::Percent => Some((BinaryOp::Mod, 60, 61)),
            _ => None,
        }
    }

    pub(super) fn parse_prefix(&mut self) -> Result<Expr, SqlError> {
        if self.eat_tok(&TokenKind::Plus) {
            return Ok(Expr::Unary {
                op: UnaryOp::Plus,
                expr: Box::new(self.parse_expr_bp(70)?),
            });
        }
        if self.eat_tok(&TokenKind::Minus) {
            return Ok(Expr::Unary {
                op: UnaryOp::Minus,
                // -a * b is -(a * b).
                expr: Box::new(self.parse_expr_bp(60)?),
            });
        }
        if self.eat_tok(&TokenKind::Tilde) {
            return Ok(Expr::Unary {
                op: UnaryOp::BitNot,
                expr: Box::new(self.parse_expr_bp(70)?),
            });
        }
        if self.eat_kw("NOT") {
            if self.eat_kw("EXISTS") {
                self.expect_tok(&TokenKind::LParen)?;
                let subquery = Box::new(self.parse_subquery()?);
                self.expect_tok(&TokenKind::RParen)?;
                return Ok(Expr::Exists {
                    subquery,
                    negated: true,
                });
            }
            let expr = self.parse_expr_bp(25)?;
            self.require_condition(&expr)?;
            return Ok(Expr::Unary { op: UnaryOp::Not, expr: Box::new(expr) });
        }
        self.parse_primary()
    }

    pub(super) fn parse_paren_expr_list(&mut self) -> Result<Vec<Expr>, SqlError> {
        self.expect_tok(&TokenKind::LParen)?;
        let mut args = Vec::new();
        if !self.check_tok(&TokenKind::RParen) {
            loop {
                args.push(self.parse_expr()?);
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect_tok(&TokenKind::RParen)?;
        Ok(args)
    }

    /// The state of error 125 if the next expression is a CASE or a function
    /// that the server turns into one.
    fn case_state(&self) -> Option<u8> {
        if self.check_kw("CASE") {
            return Some(4);
        }
        if !self.check_tok_at(1, &TokenKind::LParen) {
            return None;
        }
        if self.check_kw("NULLIF") {
            return Some(1);
        }
        ["IIF", "COALESCE", "CHOOSE"].iter().any(|name| self.check_kw(name)).then_some(2)
    }

    pub(super) fn parse_primary(&mut self) -> Result<Expr, SqlError> {
        let mut expr = match self.case_state() {
            Some(state) => {
                self.open_cases += 1;
                let case = if self.open_cases > 10 {
                    Err(SqlError::new(125, 15, state, "Case expressions may only be nested to level 10.").with_line(self.current_line()))
                } else {
                    self.parse_primary_atom()
                };
                self.open_cases -= 1;
                case?
            }
            None => self.parse_primary_atom()?,
        };
        loop {
            if self.eat_tok(&TokenKind::ColonColon) {
                let method = self.parse_identifier()?;
                let args = self.parse_paren_expr_list()?;
                let type_name = match expr {
                    Expr::Ident(s) => s,
                    Expr::CompoundIdent(parts) => parts.join("."),
                    _ => return Err(self.syntax_err("Expected type name before '::'.")),
                };
                expr = Expr::StaticMethodCall {
                    type_name,
                    method,
                    args,
                };
            } else if self.eat_tok(&TokenKind::Dot) {
                let method = self.parse_name_part()?;
                if self.check_tok(&TokenKind::LParen) {
                    let args = self.parse_paren_expr_list()?;
                    expr = Expr::MethodCall {
                        target: Box::new(expr),
                        method,
                        args,
                    };
                } else {
                    expr = match expr {
                        Expr::Ident(s) => Expr::CompoundIdent(vec![s, method]),
                        Expr::CompoundIdent(mut parts) => {
                            parts.push(method);
                            Expr::CompoundIdent(parts)
                        }
                        other => Expr::MethodCall {
                            target: Box::new(other),
                            method,
                            args: Vec::new(),
                        },
                    };
                }
            } else if self.eat_kw("COLLATE") {
                let collation = self.parse_identifier()?;
                expr = Expr::Collate {
                    expr: Box::new(expr),
                    collation,
                };
            } else if self.check_kw("AT") && self.check_kw_at(1, "TIME") && self.check_kw_at(2, "ZONE")
            {
                self.advance();
                self.advance();
                self.advance();
                let tz = self.parse_primary_atom()?;
                expr = Expr::AtTimeZone {
                    expr: Box::new(expr),
                    tz: Box::new(tz),
                };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    /// ODBC escapes: `{d '…'}`, `{t '…'}`, `{ts '…'}`, `{guid '…'}` and `{fn …}`.
    fn parse_odbc_escape(&mut self) -> Result<Expr, SqlError> {
        let call = |name: &str, args: Vec<Expr>| Expr::FunctionCall {
            name: ObjectName { parts: vec![name.into()] },
            distinct: false,
            args: args.into_iter().map(FunctionArg::Expr).collect(),
            within_group: None,
            over: None,
            ignore_nulls: false,
        };
        let convert = |sql_type, expr, style: i32| Expr::Convert {
            sql_type, expr: Box::new(expr), style: Some(Box::new(Expr::Int(style.to_string()))), is_try: false,
        };
        let today = || convert(SqlType::VarChar(Some(10)), call("GETDATE", Vec::new()), 23);
        if self.eat_kw("FN") {
            let Expr::FunctionCall { mut name, distinct, mut args, within_group, over, ignore_nulls } = self.parse_primary_atom()? else {
                return Err(self.unexpected());
            };
            let native = match name.table_name().to_ascii_uppercase().as_str() {
                "NOW" => "GETDATE",
                "UCASE" => "UPPER",
                "LCASE" => "LOWER",
                "LENGTH" => "LEN",
                "IFNULL" => "ISNULL",
                "CURDATE" | "CURRENT_DATE" => return Ok(today()),
                "CURTIME" | "CURRENT_TIME" => return Ok(convert(SqlType::VarChar(Some(8)), call("GETDATE", Vec::new()), 108)),
                "MOD" if args.len() == 2 => {
                    let (Some(FunctionArg::Expr(right)), Some(FunctionArg::Expr(left))) = (args.pop(), args.pop()) else {
                        return Err(self.unexpected());
                    };
                    return Ok(Expr::BinaryOp { op: BinaryOp::Mod, left: Box::new(left), right: Box::new(right) });
                }
                part @ ("DAYOFWEEK" | "DAYOFYEAR" | "DAYOFMONTH" | "HOUR" | "MINUTE" | "SECOND" | "QUARTER" | "WEEK") => {
                    let part = match part { "DAYOFWEEK" => "weekday", "DAYOFMONTH" => "day", other => other };
                    args.insert(0, FunctionArg::Expr(Expr::Ident(part.to_ascii_lowercase())));
                    "DATEPART"
                }
                _ => "",
            };
            if !native.is_empty() {
                name = ObjectName { parts: vec![native.into()] };
            }
            return Ok(Expr::FunctionCall { name, distinct, args, within_group, over, ignore_nulls });
        }
        let kind = self.parse_identifier()?.to_ascii_lowercase();
        let Some(Token { kind: TokenKind::StringLit { value, .. }, .. }) = self.peek().cloned() else {
            return Err(self.unexpected());
        };
        self.advance();
        let text = Expr::String { value, is_unicode: false };
        let (sql_type, expr) = match kind.as_str() {
            "d" | "ts" => (SqlType::DateTime, text),
            "t" => {
                let space = Expr::String { value: " ".into(), is_unicode: false };
                let join = |left, right| Expr::BinaryOp { op: BinaryOp::Add, left: Box::new(left), right: Box::new(right) };
                (SqlType::DateTime, join(join(today(), space), text))
            }
            "guid" => (SqlType::UniqueIdentifier, text),
            _ => return Err(SqlError::new(155, 15, 1, format!(
                "'{kind}' is not a recognized ODBC date/time extension option."))),
        };
        if sql_type == SqlType::DateTime {
            // The escape has the ODBC canonical format, whatever DATEFORMAT is.
            return Ok(convert(sql_type, expr, 121));
        }
        Ok(Expr::Cast { expr: Box::new(expr), sql_type, is_try: false })
    }

    pub(super) fn parse_primary_atom(&mut self) -> Result<Expr, SqlError> {
        if self.eat_kw("NULL") {
            return Ok(Expr::Null);
        }
        if self.eat_kw("TRUE") {
            return Ok(Expr::Bool(true));
        }
        if self.eat_kw("FALSE") {
            return Ok(Expr::Bool(false));
        }
        if self.eat_tok(&TokenKind::LBrace) {
            let value = self.parse_odbc_escape()?;
            self.expect_tok(&TokenKind::RBrace)?;
            return Ok(value);
        }
        if self.eat_kw("EXISTS") {
            self.expect_tok(&TokenKind::LParen)?;
            let subquery = Box::new(self.parse_subquery()?);
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(Expr::Exists {
                subquery,
                negated: false,
            });
        }
        if self.eat_kw("CASE") {
            return self.parse_case();
        }
        if self.check_kw("UPDATE") && self.check_tok_at(1, &TokenKind::LParen) {
            self.advance();
            self.expect_tok(&TokenKind::LParen)?;
            let col_name = self.parse_identifier()?;
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(Expr::FunctionCall {
                name: ObjectName::single("UPDATE"),
                distinct: false,
                args: vec![FunctionArg::Expr(Expr::Ident(col_name))],
                within_group: None,
                over: None,
                ignore_nulls: false,
            });
        }
        if self.check_kw("CAST")
            || self.check_kw("TRY_CAST")
            || self.check_kw("PARSE")
            || self.check_kw("TRY_PARSE")
        {
            let is_parse = self.check_kw("PARSE") || self.check_kw("TRY_PARSE");
            let is_try = self.check_kw("TRY_CAST") || self.check_kw("TRY_PARSE");
            self.advance();
            self.expect_tok(&TokenKind::LParen)?;
            let expr = Box::new(self.parse_value()?);
            self.expect_kw("AS")?;
            let sql_type = self.parse_sql_type_or_alias_with_default_len(30)?;
            if is_parse {
                let ty = Expr::String { value: sql_type.serialize_spec(), is_unicode: false };
                let mut args = vec![FunctionArg::Expr(*expr), FunctionArg::Expr(ty)];
                if self.eat_kw("USING") {
                    args.push(FunctionArg::Expr(self.parse_expr()?));
                }
                self.expect_tok(&TokenKind::RParen)?;
                return Ok(Expr::FunctionCall {
                    name: ObjectName::single(if is_try { "TRY_PARSE" } else { "PARSE" }),
                    distinct: false,
                    args,
                    within_group: None,
                    over: None,
                    ignore_nulls: false,
                });
            }
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(Expr::Cast {
                expr,
                sql_type,
                is_try,
            });
        }
        if self.check_kw("CONVERT") || self.check_kw("TRY_CONVERT") {
            let is_try = self.check_kw("TRY_CONVERT");
            self.advance();
            self.expect_tok(&TokenKind::LParen)?;
            let sql_type = self.parse_sql_type_or_alias_with_default_len(30)?;
            self.expect_tok(&TokenKind::Comma)?;
            let expr = Box::new(self.parse_expr()?);
            let style = if self.eat_tok(&TokenKind::Comma) {
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(Expr::Convert {
                sql_type,
                expr,
                style,
                is_try,
            });
        }

        if self.check_kw("NEXT") && self.check_kw_at(1, "VALUE") {
            self.advance();
            self.advance();
            self.expect_kw("FOR")?;
            let seq = self.parse_object_name()?;
            let over = if self.eat_kw("OVER") { Some(self.parse_parenthesized_window_spec()?) } else { None };
            self.sequences_used = true;
            return Ok(Expr::NextValueFor { name: seq, over });
        }
        if self.eat_tok(&TokenKind::LParen) {
            if self.check_kw("SELECT") || self.check_kw("WITH") {
                let sq = Box::new(self.parse_subquery()?);
                self.expect_tok(&TokenKind::RParen)?;
                return Ok(Expr::Subquery(sq));
            }
            let e = self.parse_expr()?;
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(e);
        }

        match self.peek().cloned() {
            Some(Token {
                kind: TokenKind::IntLit(s),
                ..
            }) => {
                self.advance();
                Ok(Expr::Int(s))
            }
            Some(Token {
                kind: TokenKind::FloatLit(s),
                ..
            }) => {
                self.advance();
                Ok(Expr::Float(s))
            }
            Some(Token {
                kind: TokenKind::MoneyLit(s),
                ..
            }) => {
                self.advance();
                let value = pockettsql_types::SqlDecimal::parse_money(&s, false)
                    .map_err(|_| SqlError::new(151, 15, 1, format!("'{s}' is an invalid money value.")))?;
                Ok(Expr::Money(value))
            }
            Some(Token {
                kind: TokenKind::StringLit { value, is_unicode },
                ..
            }) => {
                self.advance();
                Ok(Expr::String { value, is_unicode })
            }
            Some(Token {
                kind: TokenKind::HexLit(bytes),
                ..
            }) => {
                self.advance();
                Ok(Expr::Binary(bytes))
            }
            Some(Token {
                kind: TokenKind::Var(v),
                ..
            }) => {
                self.advance();
                Ok(Expr::Var(v))
            }
            Some(Token {
                kind: TokenKind::SysVar(v),
                ..
            }) => {
                self.advance();
                Ok(Expr::SysVar(v))
            }
            Some(Token {
                kind: TokenKind::DollarIdent(d),
                span,
                ..
            }) => {
                if d.eq_ignore_ascii_case("$action") {
                    self.advance();
                    Ok(Expr::DollarAction)
                } else if d.eq_ignore_ascii_case("$partition") {
                    self.advance();
                    self.expect_tok(&TokenKind::Dot)?;
                    let pf = self.parse_identifier()?;
                    self.expect_tok(&TokenKind::LParen)?;
                    let arg = self.parse_expr()?;
                    self.expect_tok(&TokenKind::RParen)?;
                    Ok(Expr::FunctionCall {
                        name: ObjectName {
                            parts: vec!["$PARTITION".into(), pf],
                        },
                        distinct: false,
                        args: vec![FunctionArg::Expr(arg)],
                        within_group: None,
                        over: None,
                        ignore_nulls: false,
                    })
                } else if is_pseudocolumn(&d) {
                    self.advance();
                    Ok(Expr::Ident(d))
                } else {
                    Err(SqlError::new(126, 15, 2, format!("Invalid pseudocolumn \"{d}\".")).with_line(span.line))
                }
            }
            Some(Token {
                kind:
                    TokenKind::Ident(s)
                    | TokenKind::TempTable(s)
                    | TokenKind::GlobalTempTable(s),
                ..
            }) if !is_reserved_expr_kw(&s) => {
                let obj = if is_value_word(&s) {
                    let first = self.parse_identifier()?;
                    self.parse_name_after(first)?
                } else {
                    self.parse_callable_name()?
                };
                if self.eat_tok(&TokenKind::LParen) {
                    let fn_up = obj.table_name().to_ascii_uppercase();
                    if obj.parts.len() == 1 && fn_up == "JSON_OBJECT" {
                        let mut pairs = Vec::new();
                        let mut absent_on_null = false;
                        while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                            if self.check_kw("NULL") && self.check_kw_at(1, "ON") {
                                self.advance();
                                self.advance();
                                self.expect_kw("NULL")?;
                                absent_on_null = false;
                                break;
                            }
                            if self.check_kw("ABSENT") && self.check_kw_at(1, "ON") {
                                self.advance();
                                self.advance();
                                self.expect_kw("NULL")?;
                                absent_on_null = true;
                                break;
                            }
                            let key = self.parse_expr()?;
                            self.expect_tok(&TokenKind::Colon)?;
                            let val = self.parse_expr()?;
                            pairs.push((key, val));
                            if !self.eat_tok(&TokenKind::Comma) {
                                if self.check_kw("NULL") && self.check_kw_at(1, "ON") {
                                    self.advance();
                                    self.advance();
                                    self.expect_kw("NULL")?;
                                    absent_on_null = false;
                                } else if self.check_kw("ABSENT") && self.check_kw_at(1, "ON") {
                                    self.advance();
                                    self.advance();
                                    self.expect_kw("NULL")?;
                                    absent_on_null = true;
                                }
                                break;
                            }
                        }
                        self.expect_tok(&TokenKind::RParen)?;
                        return Ok(Expr::JsonObject {
                            pairs,
                            absent_on_null,
                        });
                    }
                    if obj.parts.len() == 1 && fn_up == "JSON_ARRAY" {
                        let mut items = Vec::new();
                        let mut absent_on_null = true;
                        while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                            if self.check_kw("NULL") && self.check_kw_at(1, "ON") {
                                self.advance();
                                self.advance();
                                self.expect_kw("NULL")?;
                                absent_on_null = false;
                                break;
                            }
                            if self.check_kw("ABSENT") && self.check_kw_at(1, "ON") {
                                self.advance();
                                self.advance();
                                self.expect_kw("NULL")?;
                                absent_on_null = true;
                                break;
                            }
                            items.push(self.parse_expr()?);
                            if !self.eat_tok(&TokenKind::Comma) {
                                if self.check_kw("NULL") && self.check_kw_at(1, "ON") {
                                    self.advance();
                                    self.advance();
                                    self.expect_kw("NULL")?;
                                    absent_on_null = false;
                                } else if self.check_kw("ABSENT") && self.check_kw_at(1, "ON") {
                                    self.advance();
                                    self.advance();
                                    self.expect_kw("NULL")?;
                                    absent_on_null = true;
                                }
                                break;
                            }
                        }
                        self.expect_tok(&TokenKind::RParen)?;
                        return Ok(Expr::JsonArray {
                            items,
                            absent_on_null,
                        });
                    }
                    if obj.parts.len() == 1 && fn_up == "JSON_OBJECTAGG" {
                        let key = Box::new(self.parse_expr()?);
                        self.expect_tok(&TokenKind::Colon)?;
                        let value = Box::new(self.parse_expr()?);
                        let mut absent_on_null = false;
                        if self.check_kw("NULL") && self.check_kw_at(1, "ON") {
                            self.advance();
                            self.advance();
                            self.expect_kw("NULL")?;
                            absent_on_null = false;
                        } else if self.check_kw("ABSENT") && self.check_kw_at(1, "ON") {
                            self.advance();
                            self.advance();
                            self.expect_kw("NULL")?;
                            absent_on_null = true;
                        }
                        self.expect_tok(&TokenKind::RParen)?;
                        return Ok(Expr::JsonObjectAgg {
                            key,
                            value,
                            absent_on_null,
                        });
                    }
                    if obj.parts.len() == 1 && fn_up == "JSON_ARRAYAGG" {
                        let value = Box::new(self.parse_expr()?);
                        let order_by = if self.eat_kw("ORDER") {
                            self.expect_kw("BY")?;
                            self.parse_order_by_list()?
                        } else {
                            Vec::new()
                        };
                        let mut absent_on_null = true;
                        if self.check_kw("NULL") && self.check_kw_at(1, "ON") {
                            self.advance();
                            self.advance();
                            self.expect_kw("NULL")?;
                            absent_on_null = false;
                        } else if self.check_kw("ABSENT") && self.check_kw_at(1, "ON") {
                            self.advance();
                            self.advance();
                            self.expect_kw("NULL")?;
                            absent_on_null = true;
                        }
                        self.expect_tok(&TokenKind::RParen)?;
                        return Ok(Expr::JsonArrayAgg {
                            value,
                            order_by,
                            absent_on_null,
                        });
                    }
                    let distinct = self.eat_kw("DISTINCT") || self.eat_all(obj.table_name());
                    let mut args = Vec::new();
                    if obj.table_name().eq_ignore_ascii_case("TRIM")
                        && !self.check_tok(&TokenKind::RParen)
                    {
                        if self.eat_kw("LEADING") || self.eat_kw("TRAILING") || self.eat_kw("BOTH") {
                            let chars_expr = if !self.check_kw("FROM") {
                                Some(self.parse_expr()?)
                            } else {
                                None
                            };
                            self.expect_kw("FROM")?;
                            let target_expr = self.parse_expr()?;
                            args.push(FunctionArg::Expr(target_expr));
                            if let Some(ce) = chars_expr {
                                args.push(FunctionArg::Expr(ce));
                            }
                        } else {
                            let first = self.parse_expr()?;
                            if self.eat_kw("FROM") {
                                let target = self.parse_expr()?;
                                args.push(FunctionArg::Expr(target));
                                args.push(FunctionArg::Expr(first));
                            } else {
                                args.push(FunctionArg::Expr(first));
                                while self.eat_tok(&TokenKind::Comma) {
                                    args.push(FunctionArg::Expr(self.parse_expr()?));
                                }
                            }
                        }
                    } else if !self.check_tok(&TokenKind::RParen) {
                        let fn_up = obj.table_name().to_ascii_uppercase();
                        loop {
                            if args.is_empty()
                                && (fn_up == "CONTAINS" || fn_up == "FREETEXT")
                                && self.eat_tok(&TokenKind::LParen)
                            {
                                let cols = self.parse_ident_list()?;
                                self.expect_tok(&TokenKind::RParen)?;
                                args.push(FunctionArg::Expr(Expr::String {
                                    value: format!("__COLS__:{}", cols.join(",")),
                                    is_unicode: false,
                                }));
                            } else if self.eat_tok(&TokenKind::Star) {
                                args.push(FunctionArg::Star);
                            } else if self.check_kw("DEFAULT")
                                && matches!(
                                    self.peek_n(1),
                                    Some(Token {
                                        kind: TokenKind::Comma | TokenKind::RParen,
                                        ..
                                    })
                                )
                            {
                                self.advance();
                                args.push(FunctionArg::Expr(Expr::Default));
                            } else {
                                let start = self.pos;
                                let test = fn_up == "IIF" && args.is_empty();
                                let arg = if test { self.parse_expr()? } else { self.parse_value()? };
                                if test && self.require_condition(&arg).is_err() {
                                    return Err(self.not_a_condition(self.tokens.get(start - 1)));
                                }
                                args.push(FunctionArg::Expr(arg));
                            }
                            if !self.eat_tok(&TokenKind::Comma) {
                                break;
                            }
                        }
                    }
                    self.expect_tok(&TokenKind::RParen)?;
                    let ignore_nulls = if self.eat_kw("IGNORE") {
                        self.expect_kw("NULLS")?;
                        true
                    } else if self.eat_kw("RESPECT") {
                        self.expect_kw("NULLS")?;
                        false
                    } else {
                        false
                    };
                    let within_group = if self.eat_kw("WITHIN") {
                        self.expect_kw("GROUP")?;
                        self.expect_tok(&TokenKind::LParen)?;
                        self.expect_kw("ORDER")?;
                        self.expect_kw("BY")?;
                        let ob = self.parse_order_by_list()?;
                        self.expect_tok(&TokenKind::RParen)?;
                        Some(ob)
                    } else {
                        None
                    };
                    let over = if self.eat_kw("OVER") {
                        if self.check_tok(&TokenKind::LParen) {
                            Some(self.parse_parenthesized_window_spec()?)
                        } else {
                            let wref = self.parse_identifier()?;
                            Some(WindowSpec {
                                window_ref: Some(wref),
                                partition_by: Vec::new(),
                                order_by: Vec::new(),
                                frame: None,
                            })
                        }
                    } else {
                        None
                    };
                    return Ok(Expr::FunctionCall {
                        name: obj,
                        distinct,
                        args,
                        within_group,
                        over,
                        ignore_nulls,
                    });
                }
                if obj.parts.len() == 1 {
                    Ok(Expr::Ident(obj.parts.into_iter().next().unwrap()))
                } else {
                    Ok(Expr::CompoundIdent(obj.parts))
                }
            }
            Some(Token {
                kind: TokenKind::BracketIdent(_) | TokenKind::QuotedIdent(_),
                ..
            }) => {
                let is_quoted_ident = matches!(
                    self.peek(),
                    Some(Token {
                        kind: TokenKind::QuotedIdent(_),
                        ..
                    })
                );
                let obj = self.parse_object_name()?;
                if self.eat_tok(&TokenKind::LParen) {
                    let fn_up = obj.table_name().to_ascii_uppercase();
                    if obj.parts.len() == 1 && fn_up == "JSON_OBJECT" {
                        let mut pairs = Vec::new();
                        let mut absent_on_null = false;
                        while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                            if self.check_kw("NULL") && self.check_kw_at(1, "ON") {
                                self.advance();
                                self.advance();
                                self.expect_kw("NULL")?;
                                absent_on_null = false;
                                break;
                            }
                            if self.check_kw("ABSENT") && self.check_kw_at(1, "ON") {
                                self.advance();
                                self.advance();
                                self.expect_kw("NULL")?;
                                absent_on_null = true;
                                break;
                            }
                            let key = self.parse_expr()?;
                            self.expect_tok(&TokenKind::Colon)?;
                            let val = self.parse_expr()?;
                            pairs.push((key, val));
                            if !self.eat_tok(&TokenKind::Comma) {
                                if self.check_kw("NULL") && self.check_kw_at(1, "ON") {
                                    self.advance();
                                    self.advance();
                                    self.expect_kw("NULL")?;
                                    absent_on_null = false;
                                } else if self.check_kw("ABSENT") && self.check_kw_at(1, "ON") {
                                    self.advance();
                                    self.advance();
                                    self.expect_kw("NULL")?;
                                    absent_on_null = true;
                                }
                                break;
                            }
                        }
                        self.expect_tok(&TokenKind::RParen)?;
                        return Ok(Expr::JsonObject {
                            pairs,
                            absent_on_null,
                        });
                    }
                    if obj.parts.len() == 1 && fn_up == "JSON_ARRAY" {
                        let mut items = Vec::new();
                        let mut absent_on_null = true;
                        while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                            if self.check_kw("NULL") && self.check_kw_at(1, "ON") {
                                self.advance();
                                self.advance();
                                self.expect_kw("NULL")?;
                                absent_on_null = false;
                                break;
                            }
                            if self.check_kw("ABSENT") && self.check_kw_at(1, "ON") {
                                self.advance();
                                self.advance();
                                self.expect_kw("NULL")?;
                                absent_on_null = true;
                                break;
                            }
                            items.push(self.parse_expr()?);
                            if !self.eat_tok(&TokenKind::Comma) {
                                if self.check_kw("NULL") && self.check_kw_at(1, "ON") {
                                    self.advance();
                                    self.advance();
                                    self.expect_kw("NULL")?;
                                    absent_on_null = false;
                                } else if self.check_kw("ABSENT") && self.check_kw_at(1, "ON") {
                                    self.advance();
                                    self.advance();
                                    self.expect_kw("NULL")?;
                                    absent_on_null = true;
                                }
                                break;
                            }
                        }
                        self.expect_tok(&TokenKind::RParen)?;
                        return Ok(Expr::JsonArray {
                            items,
                            absent_on_null,
                        });
                    }
                    if obj.parts.len() == 1 && fn_up == "JSON_OBJECTAGG" {
                        let key = Box::new(self.parse_expr()?);
                        self.expect_tok(&TokenKind::Colon)?;
                        let value = Box::new(self.parse_expr()?);
                        let mut absent_on_null = false;
                        if self.check_kw("NULL") && self.check_kw_at(1, "ON") {
                            self.advance();
                            self.advance();
                            self.expect_kw("NULL")?;
                            absent_on_null = false;
                        } else if self.check_kw("ABSENT") && self.check_kw_at(1, "ON") {
                            self.advance();
                            self.advance();
                            self.expect_kw("NULL")?;
                            absent_on_null = true;
                        }
                        self.expect_tok(&TokenKind::RParen)?;
                        return Ok(Expr::JsonObjectAgg {
                            key,
                            value,
                            absent_on_null,
                        });
                    }
                    if obj.parts.len() == 1 && fn_up == "JSON_ARRAYAGG" {
                        let value = Box::new(self.parse_expr()?);
                        let order_by = if self.eat_kw("ORDER") {
                            self.expect_kw("BY")?;
                            self.parse_order_by_list()?
                        } else {
                            Vec::new()
                        };
                        let mut absent_on_null = true;
                        if self.check_kw("NULL") && self.check_kw_at(1, "ON") {
                            self.advance();
                            self.advance();
                            self.expect_kw("NULL")?;
                            absent_on_null = false;
                        } else if self.check_kw("ABSENT") && self.check_kw_at(1, "ON") {
                            self.advance();
                            self.advance();
                            self.expect_kw("NULL")?;
                            absent_on_null = true;
                        }
                        self.expect_tok(&TokenKind::RParen)?;
                        return Ok(Expr::JsonArrayAgg {
                            value,
                            order_by,
                            absent_on_null,
                        });
                    }
                    let distinct = self.eat_kw("DISTINCT") || self.eat_all(obj.table_name());
                    let mut args = Vec::new();
                    if obj.table_name().eq_ignore_ascii_case("TRIM")
                        && !self.check_tok(&TokenKind::RParen)
                    {
                        if self.eat_kw("LEADING") || self.eat_kw("TRAILING") || self.eat_kw("BOTH") {
                            let chars_expr = if !self.check_kw("FROM") {
                                Some(self.parse_expr()?)
                            } else {
                                None
                            };
                            self.expect_kw("FROM")?;
                            let target_expr = self.parse_expr()?;
                            args.push(FunctionArg::Expr(target_expr));
                            if let Some(ce) = chars_expr {
                                args.push(FunctionArg::Expr(ce));
                            }
                        } else {
                            let first = self.parse_expr()?;
                            if self.eat_kw("FROM") {
                                let target = self.parse_expr()?;
                                args.push(FunctionArg::Expr(target));
                                args.push(FunctionArg::Expr(first));
                            } else {
                                args.push(FunctionArg::Expr(first));
                                while self.eat_tok(&TokenKind::Comma) {
                                    args.push(FunctionArg::Expr(self.parse_expr()?));
                                }
                            }
                        }
                    } else if !self.check_tok(&TokenKind::RParen) {
                        let fn_up = obj.table_name().to_ascii_uppercase();
                        loop {
                            if args.is_empty()
                                && (fn_up == "CONTAINS" || fn_up == "FREETEXT")
                                && self.eat_tok(&TokenKind::LParen)
                            {
                                let cols = self.parse_ident_list()?;
                                self.expect_tok(&TokenKind::RParen)?;
                                args.push(FunctionArg::Expr(Expr::String {
                                    value: format!("__COLS__:{}", cols.join(",")),
                                    is_unicode: false,
                                }));
                            } else if self.eat_tok(&TokenKind::Star) {
                                args.push(FunctionArg::Star);
                            } else if self.check_kw("DEFAULT")
                                && matches!(
                                    self.peek_n(1),
                                    Some(Token {
                                        kind: TokenKind::Comma | TokenKind::RParen,
                                        ..
                                    })
                                )
                            {
                                self.advance();
                                args.push(FunctionArg::Expr(Expr::Default));
                            } else {
                                let start = self.pos;
                                let test = fn_up == "IIF" && args.is_empty();
                                let arg = if test { self.parse_expr()? } else { self.parse_value()? };
                                if test && self.require_condition(&arg).is_err() {
                                    return Err(self.not_a_condition(self.tokens.get(start - 1)));
                                }
                                args.push(FunctionArg::Expr(arg));
                            }
                            if !self.eat_tok(&TokenKind::Comma) {
                                break;
                            }
                        }
                    }
                    self.expect_tok(&TokenKind::RParen)?;
                    let ignore_nulls = if self.eat_kw("IGNORE") {
                        self.expect_kw("NULLS")?;
                        true
                    } else if self.eat_kw("RESPECT") {
                        self.expect_kw("NULLS")?;
                        false
                    } else {
                        false
                    };
                    let within_group = if self.eat_kw("WITHIN") {
                        self.expect_kw("GROUP")?;
                        self.expect_tok(&TokenKind::LParen)?;
                        self.expect_kw("ORDER")?;
                        self.expect_kw("BY")?;
                        let ob = self.parse_order_by_list()?;
                        self.expect_tok(&TokenKind::RParen)?;
                        Some(ob)
                    } else {
                        None
                    };
                    let over = if self.eat_kw("OVER") {
                        if self.check_tok(&TokenKind::LParen) {
                            Some(self.parse_parenthesized_window_spec()?)
                        } else {
                            let wname = self.parse_identifier()?;
                            Some(WindowSpec {
                                window_ref: Some(wname),
                                partition_by: Vec::new(),
                                order_by: Vec::new(),
                                frame: None,
                            })
                        }
                    } else {
                        None
                    };
                    return Ok(Expr::FunctionCall {
                        name: obj,
                        distinct,
                        args,
                        within_group,
                        over,
                        ignore_nulls,
                    });
                }
                if obj.parts.len() == 1 {
                    let s = obj.parts.into_iter().next().unwrap();
                    if is_quoted_ident {
                        Ok(Expr::QuotedIdent(s))
                    } else {
                        Ok(Expr::Ident(s))
                    }
                } else {
                    Ok(Expr::CompoundIdent(obj.parts))
                }
            }
            _ => Err(self.unexpected()),
        }
    }

    pub(super) fn parse_parenthesized_window_spec(&mut self) -> Result<WindowSpec, SqlError> {
        self.expect_tok(&TokenKind::LParen)?;
        let window_ref = if !self.check_tok(&TokenKind::RParen)
            && !self.check_kw("PARTITION")
            && !self.check_kw("ORDER")
            && !self.check_kw("ROWS")
            && !self.check_kw("RANGE")
            && matches!(
                self.peek(),
                Some(Token {
                    kind: TokenKind::Ident(_)
                        | TokenKind::BracketIdent(_)
                        | TokenKind::QuotedIdent(_),
                    ..
                })
            ) {
            Some(self.parse_identifier()?)
        } else {
            None
        };
        let partition_by = if self.eat_kw("PARTITION") {
            self.expect_kw("BY")?;
            let mut p = Vec::new();
            loop {
                p.push(self.parse_expr()?);
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            p
        } else {
            Vec::new()
        };
        let order_by = if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            self.parse_order_by_list()?
        } else {
            Vec::new()
        };
        if order_by.is_empty() && window_ref.is_none() && (self.check_kw("ROWS") || self.check_kw("RANGE")) {
            return Err(self.unexpected());
        }
        let frame = if self.check_kw("ROWS") || self.check_kw("RANGE") {
            let start_f = self.pos;
            while !self.is_eof() && !self.check_tok(&TokenKind::RParen) {
                if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Minus))
                    && matches!(self.peek_n(1).map(|t| &t.kind), Some(TokenKind::IntLit(_)))
                {
                    let line = self.peek().map(|t| t.span.line).unwrap_or(1);
                    return Err(SqlError::syntax("Incorrect syntax near '-'.", line));
                }
                self.advance();
            }
            Some(self.slice_raw(start_f, self.pos))
        } else {
            None
        };
        self.expect_tok(&TokenKind::RParen)?;
        Ok(WindowSpec {
            window_ref,
            partition_by,
            order_by,
            frame,
        })
    }


    pub(super) fn parse_case(&mut self) -> Result<Expr, SqlError> {
        let operand = if self.check_kw("WHEN") {
            None
        } else {
            Some(Box::new(self.parse_expr()?))
        };
        let mut when_clauses = Vec::new();
        while self.eat_kw("WHEN") {
            let cond = if operand.is_none() { self.parse_condition()? } else { self.parse_expr()? };
            self.expect_kw("THEN")?;
            let res = self.parse_value()?;
            when_clauses.push((cond, res));
        }
        let else_clause = if self.eat_kw("ELSE") {
            Some(Box::new(self.parse_value()?))
        } else {
            None
        };
        self.expect_kw("END")?;
        Ok(Expr::Case {
            operand,
            when_clauses,
            else_clause,
        })
    }
}
