//! JSON_OBJECT, JSON_ARRAY and their aggregates.
use super::*;

impl Parser<'_> {
    /// The call behind its opening parenthesis, or None for another function.
    pub(super) fn parse_json_constructor(&mut self, name: &str, called_at: usize) -> Result<Option<Expr>, SqlError> {
        let is = |known: &str| name.eq_ignore_ascii_case(known);
        let call = if is("JSON_OBJECT") {
            let mut pairs = Vec::new();
            if !self.check_tok(&TokenKind::RParen) && !self.at_null_clause() {
                loop {
                    pairs.push(self.parse_json_pair(called_at)?);
                    if !self.eat_tok(&TokenKind::Comma) { break }
                }
            }
            Expr::JsonObject { pairs, absent_on_null: self.parse_null_clause(false)? }
        } else if is("JSON_ARRAY") {
            let mut items = Vec::new();
            if !self.check_tok(&TokenKind::RParen) && !self.at_null_clause() {
                loop {
                    items.push(self.parse_expr()?);
                    if !self.eat_tok(&TokenKind::Comma) { break }
                }
            }
            Expr::JsonArray { items, absent_on_null: self.parse_null_clause(true)? }
        } else if is("JSON_OBJECTAGG") {
            let (key, value) = self.parse_json_pair(called_at)?;
            Expr::JsonObjectAgg { key: Box::new(key), value: Box::new(value), absent_on_null: self.parse_null_clause(false)? }
        } else if is("JSON_ARRAYAGG") {
            let value = Box::new(self.parse_expr()?);
            let order_by = if self.eat_kw("ORDER") {
                self.expect_kw("BY")?;
                self.parse_order_by_list()?
            } else {
                Vec::new()
            };
            Expr::JsonArrayAgg { value, order_by, absent_on_null: self.parse_null_clause(true)? }
        } else {
            return Ok(None);
        };
        if self.eat_tok(&TokenKind::RParen) {
            return Ok(Some(call));
        }
        Err(self.after_json_arguments())
    }

    /// The server reads a word behind the arguments, and stops at what follows it.
    pub(super) fn after_json_arguments(&mut self) -> SqlError {
        if self.check_kw("AS") {
            return SqlError { state: 10, ..self.unexpected() };
        }
        if matches!(self.peek(), Some(Token { kind: TokenKind::Ident(word), .. }) if !is_reserved_word(word)) {
            self.advance();
        }
        self.unexpected()
    }

    fn parse_json_pair(&mut self, called_at: usize) -> Result<(Expr, Expr), SqlError> {
        let key = self.parse_expr()?;
        if self.eat_tok(&TokenKind::Colon) {
            return Ok((key, self.parse_expr()?));
        }
        if matches!(key, Expr::BinaryOp { op: BinaryOp::Eq, .. }) {
            return Err(self.unexpected());
        }
        // Without a colon it is the call of a function that does not exist.
        if self.check_tok(&TokenKind::Comma) || self.check_tok(&TokenKind::RParen) {
            self.pos = called_at;
            return Err(SqlError { state: 10, ..self.unexpected() });
        }
        Err(self.after_json_arguments())
    }

    fn at_null_clause(&self) -> bool {
        (self.check_kw("NULL") || self.check_kw("ABSENT")) && self.check_kw_at(1, "ON")
    }

    /// `NULL ON NULL` or `ABSENT ON NULL`.
    fn parse_null_clause(&mut self, absent: bool) -> Result<bool, SqlError> {
        if !self.at_null_clause() {
            return Ok(absent);
        }
        let absent = self.check_kw("ABSENT");
        self.advance();
        self.advance();
        self.expect_kw("NULL")?;
        Ok(absent)
    }
}
