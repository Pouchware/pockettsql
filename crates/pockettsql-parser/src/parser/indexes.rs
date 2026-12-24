//! CREATE and DROP INDEX for the kinds of index that keep no rows of their
//! own here: columnstore and XML indexes.

use super::*;

fn refused(number: i32, message: &str, line: i32) -> SqlError {
    SqlError::new(number, 15, 1, message).with_line(line)
}

/// Whether each comparison of a filter has a column on its left and a constant
/// on its right.
pub(super) fn is_index_filter(expr: &Expr) -> bool {
    fn constant(expr: &Expr) -> bool {
        match expr {
            Expr::Cast { expr, .. } | Expr::Convert { expr, .. } | Expr::Unary { expr, .. } => constant(expr),
            Expr::Ident(_) | Expr::CompoundIdent(_) | Expr::FunctionCall { .. } | Expr::BinaryOp { .. } | Expr::Subquery(_) => false,
            _ => true,
        }
    }
    let column = |expr: &Expr| matches!(expr, Expr::Ident(_) | Expr::CompoundIdent(_));
    match expr {
        Expr::BinaryOp { op: BinaryOp::And, left, right } => is_index_filter(left) && is_index_filter(right),
        Expr::BinaryOp { left, right, .. } => column(left) && constant(right),
        Expr::IsNull { expr, .. } => column(expr),
        Expr::InList { expr, list, .. } => column(expr) && list.iter().all(constant),
        _ => true,
    }
}

impl Parser<'_> {
    /// The predicate of a filtered index: comparisons, IS NULL and IN, joined by AND.
    pub(super) fn parse_index_filter(&mut self) -> Result<Expr, SqlError> {
        let start = self.pos;
        for at in start..self.tokens.len() {
            let TokenKind::Ident(word) = &self.tokens[at].kind else { continue };
            let word = word.to_ascii_uppercase();
            if is_stmt_start_kw(&word) || word == "GO" {
                break;
            }
            let before = &self.tokens[at - 1].lexeme;
            if !matches!(word.as_str(), "OR" | "BETWEEN" | "LIKE" | "NOT") || word == "NOT" && before.eq_ignore_ascii_case("IS") {
                continue;
            }
            self.pos = at;
            let begins = at == start || before == "(" || before.eq_ignore_ascii_case("AND");
            return Err(if word == "NOT" && !begins {
                let token = &self.tokens[at];
                SqlError::syntax(format!("Incorrect syntax near '{}'.", token.lexeme), token.span.line)
            } else {
                self.unexpected()
            });
        }
        self.parse_condition()
    }

    /// The text of the filter of a columnstore index that begins at a token.
    pub(super) fn filter_text(&self, start: usize) -> String {
        let find = |from: usize, words: &[&str]| (from..self.pos)
            .find(|at| words.iter().any(|word| self.check_kw_at_position(*at, word)));
        let Some(at) = find(start, &["WHERE"]) else { return String::new() };
        self.slice_raw(at + 1, find(at, &["WITH", "ON"]).unwrap_or(self.pos))
    }

    fn check_kw_at_position(&self, at: usize, word: &str) -> bool {
        matches!(self.tokens.get(at), Some(Token { kind: TokenKind::Ident(s), .. }) if s.eq_ignore_ascii_case(word))
    }

    /// Whether an option list that starts here sets this option to ON.
    pub(super) fn option_is_on(&self, option: &str) -> bool {
        let mut depth = 1;
        for at in 0.. {
            let Some(token) = self.tokens.get(self.pos + at) else { return false };
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth -= 1,
                _ if self.check_kw_at(at, option) => return self.check_kw_at(at + 2, "ON"),
                _ => {}
            }
            if depth == 0 {
                return false;
            }
        }
        false
    }

    /// The rest of a columnstore index after its name and its table.
    pub(super) fn parse_columnstore(
        &mut self, unique: bool, clustered: bool, name: String, table: ObjectName,
    ) -> Result<CreateIndexStmt, SqlError> {
        let line = self.current_line();
        if unique {
            return Err(refused(35301, "The statement failed because a columnstore index cannot be unique. Create the columnstore index without the UNIQUE keyword or create a unique index without the COLUMNSTORE keyword.", line));
        }
        let mut columns = Vec::new();
        if self.eat_tok(&TokenKind::LParen) {
            if clustered {
                return Err(refused(35335, "The statement failed because specifying a key list is not allowed when creating a clustered columnstore index. Create the clustered columnstore index without specifying a key list.", line));
            }
            loop {
                columns.push(OrderByExpr { expr: Expr::Ident(self.parse_new_name()?), asc: true });
                if self.check_kw("ASC") || self.check_kw("DESC") {
                    return Err(refused(35302, "The statement failed because specifying sort order (ASC or DESC) is not allowed when creating a columnstore index. Create the columnstore index without specifying a sort order.", line));
                }
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect_tok(&TokenKind::RParen)?;
        } else if !clustered {
            return Err(refused(35336, "The statement failed because specifying key list is missing when creating an index. Create the index with specifying key list .", line));
        }
        if self.check_kw("INCLUDE") {
            return Err(refused(35311, "The statement failed because a columnstore index cannot have included columns.   Create the columnstore index on the desired columns without specifying any included columns.", line));
        }
        if self.eat_kw("ORDER") {
            self.expect_tok(&TokenKind::LParen)?;
            self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
        }
        let where_clause = if !clustered && self.eat_kw("WHERE") { Some(self.parse_index_filter()?) } else { None };
        let mut drop_existing = false;
        if self.eat_kw("WITH") {
            self.expect_tok(&TokenKind::LParen)?;
            drop_existing = self.option_is_on("DROP_EXISTING");
            self.parse_index_options()?;
        }
        let data_space = self.parse_data_space()?;
        Ok(CreateIndexStmt {
            clustered, name, table, unique, columns, included_columns: Vec::new(), where_clause,
            ignore_dup_key: false, data_space, kind: IndexKind::Columnstore, drop_existing,
        })
    }

    /// CREATE [PRIMARY] XML INDEX after the word INDEX.
    pub(super) fn parse_xml_index(&mut self, primary: bool) -> Result<Stmt, SqlError> {
        let line = self.current_line();
        let name = self.parse_new_name()?;
        self.expect_kw("ON")?;
        let table = self.parse_object_name()?;
        self.expect_tok(&TokenKind::LParen)?;
        let column = self.parse_new_name()?;
        self.expect_tok(&TokenKind::RParen)?;
        let kind = if primary {
            IndexKind::PrimaryXml
        } else if self.eat_kw("USING") {
            self.expect_kw("XML")?;
            self.expect_kw("INDEX")?;
            let using = self.parse_new_name()?;
            self.expect_kw("FOR")?;
            let purpose = match self.parse_identifier()?.to_ascii_uppercase().as_str() {
                "PATH" => XmlIndexPurpose::Path,
                "VALUE" => XmlIndexPurpose::Value,
                "PROPERTY" => XmlIndexPurpose::Property,
                _ => return Err(SqlError::new(487, 16, 1,
                    "An invalid option was specified for the statement \"CREATE XML INDEX\".").with_line(line)),
            };
            IndexKind::SecondaryXml { using, purpose }
        } else {
            return Err(refused(6343, &format!(
                "Cannot create secondary xml or secondary selective xml index '{name}' without a USING XML INDEX clause."), line));
        };
        let mut drop_existing = false;
        if self.eat_kw("WITH") {
            self.expect_tok(&TokenKind::LParen)?;
            drop_existing = self.option_is_on("DROP_EXISTING");
            self.parse_index_options()?;
        }
        Ok(Stmt::CreateIndex(CreateIndexStmt {
            clustered: false, name, table, unique: false,
            columns: vec![OrderByExpr { expr: Expr::Ident(column), asc: true }],
            included_columns: Vec::new(), where_clause: None, ignore_dup_key: false, data_space: None,
            kind, drop_existing,
        }))
    }

    /// DROP INDEX after the word INDEX. The old form names the table first.
    pub(super) fn parse_drop_index(&mut self) -> Result<Stmt, SqlError> {
        let line = self.current_line();
        let if_exists = self.parse_if_exists()?;
        let mut drops = Vec::new();
        let mut old_form = None;
        loop {
            let mut written = self.parse_object_name()?;
            let name = written.parts.pop().unwrap_or_default();
            let old = !written.parts.is_empty();
            if old_form.is_some_and(|first| first != old) {
                return Err(SqlError::new(10602, 16, 1,
                    "Mixing old and new syntax in CREATE/ALTER/DROP INDEX statement is not allowed.").with_line(line));
            }
            old_form = Some(old);
            let table = if !old {
                if !self.eat_kw("ON") {
                    return Err(SqlError::new(159, 15, 1,
                        "Must specify the table name and index name for the DROP INDEX statement.").with_line(line));
                }
                self.parse_object_name()?
            } else {
                written
            };
            if self.check_kw("WITH") && self.check_tok_at(1, &TokenKind::LParen) {
                self.pos += 2;
                self.skip_paren_contents()?;
            }
            drops.push(Stmt::DropIndex { name, table: Some(table), if_exists });
            if !self.eat_tok(&TokenKind::Comma) {
                break;
            }
        }
        Ok(if drops.len() == 1 { drops.remove(0) } else { Stmt::BeginEnd(drops.into()) })
    }
}
