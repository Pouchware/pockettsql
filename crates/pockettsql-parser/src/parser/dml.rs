use pockettsql_types::collation::Name;
use super::*;

impl<'a> Parser<'a> {
    pub(super) fn parse_insert(&mut self) -> Result<InsertStmt, SqlError> {
        self.expect_kw("INSERT")?;
        if self.check_kw("TOP") && !matches!(self.peek_n(1), Some(Token { kind: TokenKind::LParen, .. })) {
            self.advance();
            return Err(self.unexpected());
        }
        let top = self.parse_top_clause()?;
        let _ = self.eat_kw("INTO");
        // A list of columns can follow the name, which is no function.
        let table = if matches!(self.peek(), Some(Token { kind: TokenKind::Var(_), .. })) {
            self.parse_object_name_or_var()?
        } else {
            self.parse_object_name()?
        };
        let hints = self.parse_table_hints(HintedTable::InsertTarget)?;

        let columns = if self.check_tok(&TokenKind::LParen)
            && !self.check_kw_at(1, "SELECT")
            && !self.check_kw_at(1, "WITH")
        {
            self.advance();
            let cols = self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            cols
        } else {
            Vec::new()
        };

        let output = self.parse_output_clause()?;

        let mut written = None;
        let source = if self.eat_kw("VALUES") {
            let mut rows = Vec::new();
            loop {
                self.expect_tok(&TokenKind::LParen)?;
                let mut row = Vec::new();
                loop {
                    if self.eat_kw("DEFAULT") {
                        row.push(Expr::Default);
                    } else {
                        row.push(self.parse_expr()?);
                    }
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                rows.push(row);
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            InsertSource::Values(rows)
        } else if self.eat_kw("DEFAULT") {
            self.expect_kw("VALUES")?;
            InsertSource::DefaultValues
        } else if self.check_kw("EXEC") || self.check_kw("EXECUTE") {
            let start = self.pos;
            let exec = self.parse_exec()?;
            if exec.result_sets.is_some()
                && let Some(sets) = self.tokens[start..self.pos].iter().rfind(|t| matches!(&t.kind, TokenKind::Ident(word) if word.eq_ignore_ascii_case("SETS")))
            {
                return Err(SqlError::syntax(format!("Incorrect syntax near '{}'.", sets.lexeme), sets.span.line));
            }
            InsertSource::Exec(exec)
        } else {
            let start = self.pos;
            if columns.is_empty() && self.eat_tok(&TokenKind::LParen) {
                // Only names of columns can stand there.
                return Err(self.unexpected());
            }
            let query = self.parse_select()?;
            super::select::refuse_document(&query, "INSERT")?;
            written = self.take_nested_write(&query, top.is_some(), output.as_ref(), start)?;
            InsertSource::Select(Box::new(query))
        };

        Ok(InsertStmt {
            written,
            hints,
            ctes: Vec::new(),
            table,
            top,
            columns,
            output,
            source,
        })
    }

    pub(super) fn parse_insert_bulk(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("INSERT")?;
        self.expect_kw("BULK")?;
        let table = self.parse_object_name()?;
        let mut columns = Vec::new();
        if self.eat_tok(&TokenKind::LParen) {
            if !self.check_tok(&TokenKind::RParen) {
                loop {
                    let col_name = self.parse_new_name()?;
                    let sql_type = self.parse_sql_type_or_alias()?;
                let _ = self.eat_kw("VARYING");
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                } else {
                    let _ = self.eat_kw("NULL");
                }
                    if self.eat_kw("COLLATE") {
                        let _ = self.parse_identifier()?;
                    }
                    if self.eat_kw("NOT") {
                        self.expect_kw("NULL")?;
                    } else {
                        let _ = self.eat_kw("NULL");
                    }
                    columns.push((col_name, sql_type));
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            self.expect_tok(&TokenKind::RParen)?;
        }
        let mut keep_identity = false;
        let mut check_constraints = false;
        let mut keep_nulls = false;
        let mut fire_triggers = false;
        if self.eat_kw("WITH") && self.eat_tok(&TokenKind::LParen) {
            while !self.is_eof() && !self.check_tok(&TokenKind::RParen) {
                if self.check_kw("KEEP_IDENTITY") {
                    keep_identity = true;
                } else if self.check_kw("CHECK_CONSTRAINTS") {
                    check_constraints = true;
                } else if self.check_kw("KEEP_NULLS") {
                    keep_nulls = true;
                } else if self.check_kw("FIRE_TRIGGERS") {
                    fire_triggers = true;
                }
                if self.eat_tok(&TokenKind::Comma) {
                    continue;
                }
                self.advance();
                if self.eat_tok(&TokenKind::Eq) && !self.is_eof() && !self.check_tok(&TokenKind::RParen) {
                    self.advance();
                }
            }
            self.expect_tok(&TokenKind::RParen)?;
        }
        Ok(Stmt::InsertBulk {
            table,
            columns,
            keep_identity,
            check_constraints,
            keep_nulls,
            fire_triggers,
        })
    }

    /// The operator and value that follow a column in a SET list.
    fn parse_column_value(&mut self, current: Expr) -> Result<Expr, SqlError> {
        let op = self.parse_assign_op()?;
        let value = if op.is_none() && self.eat_kw("DEFAULT") { Expr::Default } else { self.parse_expr()? };
        Ok(Self::assigned_value(op, current, value))
    }

    /// The column in `@name = column = value`. A comparison is not a value in
    /// T-SQL, so an operator after the first name decides.
    fn eat_assigned_column(&mut self) -> Result<Option<(Option<String>, String)>, SqlError> {
        let start = self.pos;
        if !matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Ident(_) | TokenKind::QuotedIdent(_))) {
            return Ok(None);
        }
        let mut column = (None, self.parse_identifier()?);
        if self.eat_tok(&TokenKind::Dot) {
            let Ok(name) = self.parse_identifier() else {
                self.pos = start;
                return Ok(None);
            };
            column = (Some(column.1), name);
        }
        let operator = self.pos;
        let assigns = self.parse_assign_op().is_ok();
        self.pos = if assigns { operator } else { start };
        Ok(assigns.then_some(column))
    }

    /// `UPDATE s.t SET s.t.c = 1` names the target with its schema.
    /// The parts before the column that SET assigns, as in `SET dbo.t.a = 1`.
    /// Returns the whole name when they do not name the target.
    fn skip_qualifier(&mut self, target: &ObjectName) -> Option<Vec<String>> {
        let mut parts = Vec::new();
        let assigned = loop {
            let at = parts.len() * 2;
            match self.peek_n(at).map(|t| &t.kind) {
                Some(TokenKind::Ident(s) | TokenKind::BracketIdent(s) | TokenKind::QuotedIdent(s)) => parts.push(s.clone()),
                _ => break false,
            }
            match self.peek_n(at + 1).map(|t| &t.kind) {
                Some(TokenKind::Dot) => {}
                next => break !matches!(next, Some(TokenKind::LParen)),
            }
        };
        let [qualifier @ .., _] = parts.as_slice() else { return None };
        let [schema @ .., table] = qualifier else { return None };
        if !assigned {
            return None;
        }
        let names_target = table.same_name(target.table_name())
            && schema.last().zip(target.schema_name()).is_none_or(|(schema, own)| schema.is_empty() || schema.same_name(own));
        self.pos += qualifier.len() * 2;
        (!names_target && !target.table_name().starts_with('@')).then_some(parts)
    }

    pub(super) fn parse_update(&mut self) -> Result<UpdateStmt, SqlError> {
        self.expect_kw("UPDATE")?;
        if self.check_kw("TOP") && !matches!(self.peek_n(1), Some(Token { kind: TokenKind::LParen, .. })) {
            self.advance();
            return Err(self.unexpected());
        }
        let top = self.parse_top_clause()?;
        let target = self.parse_object_name_or_var()?;
        let hints = self.parse_table_hints(HintedTable::Target)?;
        self.expect_kw("SET")?;

        let mut assignments = Vec::new();
        let mut var_assignments = Vec::new();
        let mut xml_modifies = Vec::new();
        let mut unbound_column = None;
        loop {
            if let Some(Token {
                kind: TokenKind::Var(v),
                ..
            }) = self.peek().cloned()
            {
                self.advance();
                self.mark_variable(Role::Assign);
                if var_assignments.is_empty() {
                    self.marks.resumes.insert(self.pos - 1);
                }
                let mark = self.pos;
                let op = self.parse_assign_op()?;
                if let Some((prefix, column)) = self.eat_assigned_column()? {
                    if op.is_some() {
                        self.pos = mark;
                        return Err(self.unexpected());
                    }
                    let value = self.parse_column_value(Expr::Ident(column.clone()))?;
                    assignments.push((column.clone(), value.clone()));
                    var_assignments.push(VarAssignment { name: v, column: Some(column), prefix, value });
                } else {
                    let val = self.parse_expr()?;
                    let value = Self::assigned_value(op, Expr::Var(v.clone()), val);
                    var_assignments.push(VarAssignment { name: v, column: None, prefix: None, value });
                }
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
                continue;
            }
            let unbound = self.skip_qualifier(&target);
            if let Some([column, _]) = unbound.as_deref() {
                // No table has the name of a target, so it is a property of a column.
                let column = column.clone();
                let property = self.parse_name_part()?;
                let value = self.parse_column_value(Expr::CompoundIdent(vec![column.clone(), property.clone()]))?;
                assignments.push((column.clone(), Self::changed_value(Expr::Ident(column), property, Some(value))));
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
                continue;
            }
            unbound_column = unbound_column.or(unbound.map(|parts| parts.join(".")));
            // Optional qualifier e.g. `u.Col = ...` or `Col.modify('...')` or `u.Col.modify('...')`
            let mut col = self.parse_new_name()?;
            if self.eat_tok(&TokenKind::Dot) {
                let next = self.parse_name_part()?;
                if next.eq_ignore_ascii_case("modify") && self.check_tok(&TokenKind::LParen) {
                    self.expect_tok(&TokenKind::LParen)?;
                    let dml = self.parse_ident_or_string()?;
                    self.expect_tok(&TokenKind::RParen)?;
                    xml_modifies.push((col, dml));
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                    continue;
                }
                if next.eq_ignore_ascii_case("WRITE") && self.check_tok(&TokenKind::LParen) {
                    self.expect_tok(&TokenKind::LParen)?;
                    let expr_val = self.parse_expr()?;
                    self.expect_tok(&TokenKind::Comma)?;
                    let offset_val = self.parse_expr()?;
                    self.expect_tok(&TokenKind::Comma)?;
                    let len_val = self.parse_expr()?;
                    self.expect_tok(&TokenKind::RParen)?;
                    let desugared = Self::desugar_col_write(&col, expr_val, offset_val, len_val);
                    assignments.push((col, desugared));
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                    continue;
                }
                col = next;
                if self.eat_tok(&TokenKind::Dot) {
                    let m = self.parse_identifier()?;
                    if m.eq_ignore_ascii_case("modify") && self.check_tok(&TokenKind::LParen) {
                        self.expect_tok(&TokenKind::LParen)?;
                        let dml = self.parse_ident_or_string()?;
                        self.expect_tok(&TokenKind::RParen)?;
                        xml_modifies.push((col, dml));
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                        continue;
                    }
                    if m.eq_ignore_ascii_case("WRITE") && self.check_tok(&TokenKind::LParen) {
                        self.expect_tok(&TokenKind::LParen)?;
                        let expr_val = self.parse_expr()?;
                        self.expect_tok(&TokenKind::Comma)?;
                        let offset_val = self.parse_expr()?;
                        self.expect_tok(&TokenKind::Comma)?;
                        let len_val = self.parse_expr()?;
                        self.expect_tok(&TokenKind::RParen)?;
                        let desugared = Self::desugar_col_write(&col, expr_val, offset_val, len_val);
                        assignments.push((col, desugared));
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                        continue;
                    }
                }
            }
            let val = self.parse_column_value(Expr::Ident(col.clone()))?;
            assignments.push((col, val));
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }

        let output = self.parse_output_clause()?;
        let from = if self.eat_kw("FROM") {
            self.parse_from_list()?
        } else {
            Vec::new()
        };
        let where_clause = if self.eat_kw("WHERE") {
            Some(match self.parse_current_of()? {
                Some(position) => position,
                None => self.parse_condition()?,
            })
        } else {
            None
        };
        let (max_recursion, _) = self.parse_query_options()?;

        Ok(UpdateStmt {
            hints,
            ctes: Vec::new(),
            top,
            target,
            alias: None,
            assignments,
            var_assignments,
            xml_modifies,
            unbound_column,
            output,
            from,
            where_clause,
            max_recursion,
        })
    }

    pub(super) fn parse_delete(&mut self) -> Result<DeleteStmt, SqlError> {
        self.expect_kw("DELETE")?;
        if self.check_kw("TOP") && !matches!(self.peek_n(1), Some(Token { kind: TokenKind::LParen, .. })) {
            self.advance();
            return Err(self.unexpected());
        }
        let top = self.parse_top_clause()?;
        let _ = self.eat_kw("FROM");
        let target = self.parse_object_name_or_var()?;
        let mut hints = self.parse_table_hints(HintedTable::Target)?;
        let alias = self.parse_optional_alias(false)?;
        hints.extend(self.parse_table_hints(HintedTable::Target)?);
        let output = self.parse_output_clause()?;
        let from = if self.eat_kw("FROM") {
            self.parse_from_list()?
        } else {
            Vec::new()
        };
        let where_clause = if self.eat_kw("WHERE") {
            Some(match self.parse_current_of()? {
                Some(position) => position,
                None => self.parse_condition()?,
            })
        } else {
            None
        };
        let (max_recursion, _) = self.parse_query_options()?;

        Ok(DeleteStmt {
            hints,
            ctes: Vec::new(),
            top,
            target,
            alias,
            output,
            from,
            where_clause,
            max_recursion,
        })
    }

    pub(super) fn parse_merge(&mut self) -> Result<MergeStmt, SqlError> {
        self.expect_kw("MERGE")?;
        if self.check_kw("TOP") && !matches!(self.peek_n(1), Some(Token { kind: TokenKind::LParen, .. })) {
            self.advance();
            return Err(self.unexpected());
        }
        let top = self.parse_top_clause()?;
        let _ = self.eat_kw("INTO");
        let target = self.parse_object_name_or_var()?;
        let mut hints = self.parse_table_hints(HintedTable::Target)?;
        let target_alias = self.parse_optional_alias(false)?;
        hints.extend(self.parse_table_hints(HintedTable::Target)?);
        self.expect_kw("USING")?;
        let source = self.parse_table_factor()?;
        self.expect_kw("ON")?;
        let on = self.parse_condition()?;

        let line = self.current_line();
        let mut when_clauses = Vec::new();
        let (mut actions, mut ended, mut misplaced) = (Vec::new(), Vec::new(), None);
        while self.eat_kw("WHEN") {
            let not_matched = self.eat_kw("NOT");
            self.expect_kw("MATCHED")?;
            let clause;
            let conditional;
            if not_matched {
                let by_source = if self.eat_kw("BY") {
                    if self.eat_kw("SOURCE") {
                        true
                    } else {
                        self.expect_kw("TARGET")?;
                        false
                    }
                } else {
                    false
                };
                let condition = if self.eat_kw("AND") {
                    Some(self.parse_condition()?)
                } else {
                    None
                };
                self.expect_kw("THEN")?;
                clause = if by_source { "WHEN NOT MATCHED BY SOURCE" } else { "WHEN NOT MATCHED" };
                conditional = condition.is_some();
                self.check_merge_action(clause, &mut actions)?;
                if by_source {
                    let action = self.parse_merge_matched_action(target_alias.as_deref().unwrap_or(target.table_name()))?;
                    when_clauses.push(MergeWhen::NotMatchedBySource { condition, action });
                } else {
                    self.expect_kw("INSERT")?;
                    let columns = if self.eat_tok(&TokenKind::LParen) {
                        let cols = self.parse_ident_list()?;
                        self.expect_tok(&TokenKind::RParen)?;
                        cols
                    } else {
                        Vec::new()
                    };
                    self.expect_kw("VALUES")?;
                    self.expect_tok(&TokenKind::LParen)?;
                    let mut values = Vec::new();
                    if !self.check_tok(&TokenKind::RParen) {
                        loop {
                            values.push(if self.eat_kw("DEFAULT") { Expr::Default } else { self.parse_expr()? });
                            if !self.eat_tok(&TokenKind::Comma) {
                                break;
                            }
                        }
                    }
                    self.expect_tok(&TokenKind::RParen)?;
                    when_clauses.push(MergeWhen::NotMatchedByTarget {
                        condition,
                        columns,
                        values,
                    });
                }
            } else {
                let condition = if self.eat_kw("AND") {
                    Some(self.parse_condition()?)
                } else {
                    None
                };
                self.expect_kw("THEN")?;
                clause = "WHEN MATCHED";
                conditional = condition.is_some();
                self.check_merge_action(clause, &mut actions)?;
                let action = self.parse_merge_matched_action(target_alias.as_deref().unwrap_or(target.table_name()))?;
                when_clauses.push(MergeWhen::Matched { condition, action });
            }
            if ended.contains(&clause) {
                misplaced.get_or_insert_with(|| SqlError::new(5324, 16, 1, format!(
                    "In a MERGE statement, a '{clause}' clause with a search condition cannot appear after a '{clause}' clause with no search condition."))
                    .with_line(line));
            } else if !conditional {
                ended.push(clause);
            }
        }

        if when_clauses.is_empty() {
            return Err(self.syntax_err("MERGE requires at least one WHEN clause."));
        }

        if let Some(error) = misplaced {
            return Err(error);
        }

        let output = self.parse_output_clause()?;
        let (max_recursion, _) = self.parse_query_options()?;
        Ok(MergeStmt {
            hints,
            ctes: Vec::new(),
            top,
            target,
            target_alias,
            source,
            on,
            when_clauses,
            output,
            max_recursion,
        })
    }

    /// Unlike other statements, a MERGE needs its semicolon.
    pub(super) fn parse_merge_statement(&mut self) -> Result<MergeStmt, SqlError> {
        let merge = self.parse_merge()?;
        match self.peek() {
            Some(token) if token.kind == TokenKind::Semicolon => Ok(merge),
            Some(token) if !super::is_reserved_word(&token.lexeme) && !self.check_kw("GO") => Err(self.unexpected()),
            _ => Err(SqlError::new(10713, 15, 1, "A MERGE statement must be terminated by a semi-colon (;).").with_line(self.current_line())),
        }
    }

    /// Each action can appear once for each kind of WHEN clause.
    fn check_merge_action(
        &self, clause: &'static str, seen: &mut Vec<(&'static str, &'static str)>,
    ) -> Result<(), SqlError> {
        let Some(action) = ["INSERT", "UPDATE", "DELETE"].into_iter().find(|kw| self.check_kw(kw)) else { return Ok(()) };
        let refuse = |number, text| Err(SqlError::new(number, 15, 1, text).with_line(self.current_line()));
        if (action == "INSERT") != (clause == "WHEN NOT MATCHED") {
            return refuse(if action == "INSERT" { 10711 } else { 10710 }, format!(
                "An action of type '{action}' is not allowed in the '{clause}' clause of a MERGE statement."));
        }
        if seen.contains(&(clause, action)) {
            return refuse(10714, format!(
                "An action of type '{clause}' cannot appear more than once in a '{action}' clause of a MERGE statement."));
        }
        seen.push((clause, action));
        Ok(())
    }

    pub(super) fn parse_merge_matched_action(&mut self, target: &str) -> Result<MergeMatchedAction, SqlError> {
        if self.eat_kw("DELETE") {
            return Ok(MergeMatchedAction::Delete);
        }
        self.expect_kw("UPDATE")?;
        self.expect_kw("SET")?;
        let mut sets = Vec::new();
        loop {
            let mut col = self.parse_new_name()?;
            if self.eat_tok(&TokenKind::Dot) {
                col = self.parse_name_part()?;
            }
            // The source can have a column with the same name.
            let current = Expr::CompoundIdent(vec![target.to_owned(), col.clone()]);
            let val = self.parse_column_value(current)?;
            sets.push((col, val));
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        Ok(MergeMatchedAction::Update(sets))
    }

    // ---- DDL ----


    pub(super) fn parse_bulk_insert(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("BULK")?;
        self.expect_kw("INSERT")?;
        let table = self.parse_object_name()?;
        self.expect_kw("FROM")?;
        let path = match self.advance() {
            Some(Token {
                kind: TokenKind::StringLit { value, .. },
                ..
            }) => value.clone(),
            _ => return Err(self.syntax_err("BULK INSERT expects string file path.")),
        };
        let mut field_terminator = "\t".to_string();
        let mut row_terminator = "\n".to_string();
        let mut first_row = 1usize;
        let mut last_row = None;
        let mut keep_nulls = false;
        let mut fire_triggers = false;
        if self.eat_kw("WITH") && self.eat_tok(&TokenKind::LParen) {
            while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                let opt = self.parse_identifier()?.to_ascii_uppercase();
                match opt.as_str() {
                    "FIELDTERMINATOR" => {
                        self.expect_tok(&TokenKind::Eq)?;
                        if let Some(Token {
                            kind: TokenKind::StringLit { value, .. },
                            ..
                        }) = self.advance()
                        {
                            field_terminator = value.replace("\\t", "\t").replace("\\n", "\n");
                        }
                    }
                    "ROWTERMINATOR" => {
                        self.expect_tok(&TokenKind::Eq)?;
                        if let Some(Token {
                            kind: TokenKind::StringLit { value, .. },
                            ..
                        }) = self.advance()
                        {
                            row_terminator = value
                                .replace("\\r", "\r")
                                .replace("\\n", "\n")
                                .replace("\\t", "\t");
                        }
                    }
                    "FIRSTROW" => {
                        self.expect_tok(&TokenKind::Eq)?;
                        first_row = self.parse_i64_lit()?.max(1) as usize;
                    }
                    "LASTROW" => {
                        self.expect_tok(&TokenKind::Eq)?;
                        last_row = Some(self.parse_i64_lit()?.max(1) as usize);
                    }
                    "KEEPNULLS" => {
                        keep_nulls = true;
                    }
                    "FIRE_TRIGGERS" => {
                        fire_triggers = true;
                    }
                    _ => {
                        if self.eat_tok(&TokenKind::Eq) {
                            let _ = self.advance();
                        }
                    }
                }
                let _ = self.eat_tok(&TokenKind::Comma);
            }
            self.expect_tok(&TokenKind::RParen)?;
        }
        Ok(Stmt::BulkInsert {
            table,
            path,
            field_terminator,
            row_terminator,
            first_row,
            last_row,
            keep_nulls,
            fire_triggers,
        })
    }

    /// `SET column.WRITE(value, offset, length)`. The function name cannot be
    /// written in a statement.
    /// The value after `SET value.property = x`, or after a call of a method.
    pub(super) fn changed_value(target: Expr, member: String, value: Option<Expr>) -> Expr {
        let member = Expr::String { value: member, is_unicode: false };
        Expr::FunctionCall {
            name: ObjectName::from(vec![".SET".into()]),
            distinct: false,
            args: [target, member].into_iter().chain(value).map(FunctionArg::Expr).collect(),
            over: None,
            within_group: None,
            ignore_nulls: false,
        }
    }

    fn desugar_col_write(col: &str, value: Expr, offset: Expr, length: Expr) -> Expr {
        Expr::FunctionCall {
            name: ObjectName::from(vec![".WRITE".into()]),
            distinct: false,
            args: [Expr::Ident(col.to_string()), value, offset, length].map(FunctionArg::Expr).into(),
            over: None,
            within_group: None,
            ignore_nulls: false,
        }
    }
}
