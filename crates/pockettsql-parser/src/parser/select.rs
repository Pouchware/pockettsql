use pockettsql_types::collation::Name;
use super::*;

impl<'a> Parser<'a> {
    pub(super) fn parse_select_or_assign_with_ctes(&mut self, ctes: Vec<Cte>) -> Result<Stmt, SqlError> {
        let saved_pos = self.pos;
        if self.eat_kw("SELECT") {
            let distinct = if self.eat_kw("DISTINCT") {
                true
            } else {
                let _ = self.eat_kw("ALL");
                false
            };
            let top = self.parse_top_clause()?;
            if self.starts_assignment() {
                let mut assignments = Vec::new();
                loop {
                    if !self.starts_assignment() {
                        return Err(SqlError::new(141, 15, 1,
                            "A SELECT statement that assigns a value to a variable must not be combined with data-retrieval operations.")
                            .with_line(self.current_line()));
                    }
                    let var_name = match self.advance() {
                        Some(Token {
                            kind: TokenKind::Var(v),
                            ..
                        }) => v.clone(),
                        _ => return Err(self.unexpected()),
                    };
                    self.mark_variable(Role::Target);
                    let target = self.pos - 1;
                    let op = self.parse_assign_op()?;
                    let expr = self.parse_expr()?;
                    self.resolve_target(target, 1);
                    let value = Self::assigned_value(op, Expr::Var(var_name.clone()), expr);
                    assignments.push((var_name, value));
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                let from = if self.eat_kw("FROM") {
                    self.parse_from_list()?
                } else {
                    Vec::new()
                };
                let where_clause = if self.eat_kw("WHERE") {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                let (group_by, group_by_sets) = if self.eat_kw("GROUP") {
                    self.expect_kw("BY")?;
                    if where_clause.is_some() && self.check_kw("ALL") {
                        return Err(SqlError::internal("GROUP BY ALL with a WHERE clause is unsupported in a variable assignment."));
                    }
                    self.parse_group_by()?
                } else {
                    (Vec::new(), None)
                };
                let having = if self.eat_kw("HAVING") {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                let order_by = if self.eat_kw("ORDER") {
                    self.expect_kw("BY")?;
                    self.parse_order_by_list()?
                } else {
                    Vec::new()
                };
                let (offset, fetch) = self.parse_pagination(!order_by.is_empty())?;
                if self.check_kw("UNION") || self.check_kw("INTERSECT") || self.check_kw("EXCEPT") {
                    return Err(SqlError::new(
                        10734,
                        15,
                        1,
                        "Variable assignment is not allowed in a statement containing a top level UNION, INTERSECT or EXCEPT operator.",
                    ));
                }
                if self.check_kw("FOR") && (self.check_kw_at(1, "JSON") || self.check_kw_at(1, "XML")) {
                    return Err(document_error(false, 3, "ASSIGNMENT"));
                }
                let (max_recursion, _) = self.parse_query_options()?;
                return Ok(Stmt::SelectAssign(SelectAssignStmt {
                    ctes,
                    distinct,
                    top,
                    assignments,
                    from,
                    where_clause,
                    group_by,
                    group_by_sets,
                    having,
                    order_by,
                    offset,
                    fetch,
                    max_recursion,
                }));
            }
        }
        self.pos = saved_pos;
        Ok(Stmt::Select(self.parse_select_with_ctes(ctes)?))
    }

    /// The next tokens are a variable and an assignment operator.
    fn starts_assignment(&self) -> bool {
        matches!(self.peek(), Some(Token { kind: TokenKind::Var(_), .. }))
            && matches!(self.peek_n(1), Some(Token {
                kind: TokenKind::Eq | TokenKind::PlusEq | TokenKind::MinusEq | TokenKind::StarEq | TokenKind::SlashEq
                    | TokenKind::PercentEq | TokenKind::AmpEq | TokenKind::PipeEq | TokenKind::CaretEq,
                ..
            }))
    }

    /// Operator of a compound assignment, or `None` for a plain `=`.
    pub(super) fn parse_assign_op(&mut self) -> Result<Option<BinaryOp>, SqlError> {
        let op = match self.peek().map(|t| &t.kind) {
            Some(TokenKind::Eq) => None,
            Some(TokenKind::PlusEq) => Some(BinaryOp::Add),
            Some(TokenKind::MinusEq) => Some(BinaryOp::Sub),
            Some(TokenKind::StarEq) => Some(BinaryOp::Mul),
            Some(TokenKind::SlashEq) => Some(BinaryOp::Div),
            Some(TokenKind::PercentEq) => Some(BinaryOp::Mod),
            Some(TokenKind::AmpEq) => Some(BinaryOp::BitAnd),
            Some(TokenKind::PipeEq) => Some(BinaryOp::BitOr),
            Some(TokenKind::CaretEq) => Some(BinaryOp::BitXor),
            _ => return Err(self.unexpected()),
        };
        self.advance();
        Ok(op)
    }

    /// `target op= value` has exactly the type rules of `target op value`.
    pub(super) fn assigned_value(op: Option<BinaryOp>, target: Expr, value: Expr) -> Expr {
        match op {
            Some(op) => Expr::BinaryOp { op, left: Box::new(target), right: Box::new(value) },
            None => value,
        }
    }

    pub(super) fn parse_subquery(&mut self) -> Result<SelectStmt, SqlError> {
        self.parse_select_context(true)
    }

    pub(super) fn parse_select(&mut self) -> Result<SelectStmt, SqlError> {
        self.parse_select_context(false)
    }

    fn parse_select_context(&mut self, nested: bool) -> Result<SelectStmt, SqlError> {
        pockettsql_types::stack::check_nesting()?;
        let outer = self.xml_namespaces.clone();
        let (xml_namespaces, ctes) = if self.eat_kw("WITH") {
            self.parse_with_prefix()?
        } else {
            (Vec::new(), Vec::new())
        };
        let query = self.parse_query_body(ctes, xml_namespaces, nested);
        self.xml_namespaces = outer;
        query
    }

    pub(super) fn parse_select_with_ctes(&mut self, ctes: Vec<Cte>) -> Result<SelectStmt, SqlError> {
        self.parse_select_with_ctes_and_ns(ctes, Vec::new())
    }

    pub(super) fn parse_select_with_ctes_and_ns(
        &mut self,
        ctes: Vec<Cte>,
        xml_namespaces: Vec<(Option<String>, String)>,
    ) -> Result<SelectStmt, SqlError> {

        self.parse_query_body(ctes, xml_namespaces, false)
    }

    fn parse_query_body(
        &mut self,
        ctes: Vec<Cte>,
        xml_namespaces: Vec<(Option<String>, String)>,
        nested: bool,
    ) -> Result<SelectStmt, SqlError> {
        let plain = !self.check_tok(&TokenKind::LParen);
        let body = self.parse_set_level(false, nested)?;
        // A single nested SELECT retains its usual AST shape. A compound
        // keeps each ordered operand behind its own projection boundary.
        let (body, order_by, offset, fetch) = match body {
            SetExpr::Parenthesized(inner) if nested && plain =>
                (inner.body, inner.order_by, inner.offset, inner.fetch),
            other => {
                let order = self.parse_query_order()?;
                let (offset, fetch) = self.parse_pagination(!order.is_empty())?;
                (other, order, offset, fetch)
            }
        };

        let mut for_json = None;
        let mut for_xml = None;
        if self.check_kw("FOR")
            && (self.check_kw_at(1, "JSON")
                || self.check_kw_at(1, "XML")
                || self.check_kw_at(1, "BROWSE"))
        {
            self.advance();
            if self.eat_kw("JSON") {
                let auto_mode = if self.eat_kw("AUTO") {
                    true
                } else {
                    self.expect_kw("PATH")?;
                    false
                };
                let mut without_array_wrapper = false;
                let mut include_null_values = false;
                let mut root = None;
                while self.eat_tok(&TokenKind::Comma) {
                    if self.eat_kw("WITHOUT_ARRAY_WRAPPER") {
                        without_array_wrapper = true;
                    } else if self.eat_kw("INCLUDE_NULL_VALUES") {
                        include_null_values = true;
                    } else if self.eat_kw("ROOT") {
                        if self.eat_tok(&TokenKind::LParen) {
                            root = Some(self.parse_tag_name()?);
                        } else {
                            root = Some("root".to_string());
                        }
                    } else {
                        break;
                    }
                }
                if without_array_wrapper && root.is_some() {
                    return Err(SqlError::new(
                        13620,
                        16,
                        1,
                        "ROOT option and WITHOUT_ARRAY_WRAPPER option cannot be used together in FOR JSON. Remove one of these options.",
                    ));
                }
                for_json = Some(ForJsonSpec {
                    auto_mode,
                    without_array_wrapper,
                    include_null_values,
                    root,
                });
            } else if self.eat_kw("XML") {
                let mode = if self.eat_kw("RAW") {
                    let row_name = if self.eat_tok(&TokenKind::LParen) {
                        Some(self.parse_tag_name()?)
                    } else {
                        None
                    };
                    ForXmlMode::Raw(row_name)
                } else if self.eat_kw("AUTO") {
                    ForXmlMode::Auto
                } else if self.eat_kw("EXPLICIT") {
                    ForXmlMode::Explicit
                } else {
                    self.expect_kw("PATH")?;
                    let row_name = if self.eat_tok(&TokenKind::LParen) {
                        Some(self.parse_tag_name()?)
                    } else {
                        None
                    };
                    ForXmlMode::Path(row_name)
                };
                let mut root = None;
                let mut elements = false;
                let mut elements_xsinil = false;
                let mut type_directive = false;
                let mut binary_base64 = false;
                while self.eat_tok(&TokenKind::Comma) {
                    if self.eat_kw("TYPE") {
                        type_directive = true;
                    } else if self.eat_kw("ELEMENTS") {
                        elements = true;
                        if self.eat_kw("XSINIL") {
                            elements_xsinil = true;
                        } else {
                            let _ = self.eat_kw("ABSENT");
                        }
                    } else if self.eat_kw("BINARY") {
                        self.expect_kw("BASE64")?;
                        binary_base64 = true;
                    } else if self.eat_kw("XMLDATA") {
                        // accepted legacy FOR XML directive
                    } else if self.eat_kw("XMLSCHEMA") {
                        if self.eat_tok(&TokenKind::LParen) {
                            if !self.check_tok(&TokenKind::RParen) {
                                let _ = self.parse_expr()?;
                            }
                            self.expect_tok(&TokenKind::RParen)?;
                        }
                    } else if self.eat_kw("ROOT") {
                        if self.eat_tok(&TokenKind::LParen) {
                            root = Some(self.parse_tag_name()?);
                        } else {
                            root = Some("root".into());
                        }
                    } else {
                        break;
                    }
                }
                for_xml = Some(ForXmlSpec {
                    mode,
                    root,
                    elements,
                    elements_xsinil,
                    type_directive,
                    binary_base64,
                });
            } else if self.eat_kw("BROWSE") {
                // SELECT ... FOR BROWSE accepted
            } else {
                return Err(self.unexpected());
            }
        }

        if nested && matches!(body, SetExpr::SetOp { .. }) && (for_json.is_some() || for_xml.is_some()) {
            return Err(set_operation_error());
        }
        let (max_recursion, query_hints) = self.parse_query_options()?;

        // A query inside the statement writes the same namespaces.
        let xml_namespaces = if for_xml.is_some() && xml_namespaces.is_empty() { self.xml_namespaces.clone() } else { xml_namespaces };
        let query = SelectStmt {
            ctes,
            xml_namespaces,
            body,
            order_by,
            offset,
            fetch,
            for_json,
            for_xml,
            max_recursion,
            query_hints,
        };
        if query.body.into_target().is_some() {
            refuse_document(&query, "SELECT INTO")?;
        }
        Ok(query)
    }

    /// Parse an OPTION clause, if there is one. Hints without an effect here
    /// are read and dropped.
    pub(super) fn parse_query_options(&mut self) -> Result<(Option<u32>, QueryHints), SqlError> {
        let mut hints = QueryHints::default();
        let mut max_recursion = None;
        if !self.eat_kw("OPTION") {
            return Ok((max_recursion, hints));
        }
        self.expect_tok(&TokenKind::LParen)?;
        while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
            if self.eat_kw("MAXRECURSION") {
                if let Some(value) = self.eat_hint_number() {
                    max_recursion = Some(value.parse::<u32>().ok().filter(|n| *n <= 32767).ok_or_else(|| SqlError::new(310, 15, 1, format!(
                        "The value {value} specified for the MAXRECURSION option exceeds the allowed maximum of 32767.")))?);
                }
            } else if self.eat_kw("MAXDOP") {
                if let Some(value) = self.eat_hint_number() {
                    hints.maxdop = value.parse().ok();
                }
            } else if self.check_kw("FORCE") && self.check_kw_at(1, "ORDER") {
                self.advance();
                self.advance();
                hints.force_order = true;
            } else if let Some((_, join)) = [("HASH", JoinHint::Hash), ("MERGE", JoinHint::Merge), ("LOOP", JoinHint::Loop)]
                .into_iter().find(|(name, _)| self.check_kw(name) && self.check_kw_at(1, "JOIN"))
            {
                self.advance();
                self.advance();
                hints.join_hint = Some(join);
            } else if self.eat_tok(&TokenKind::LParen) {
                let mut depth = 1usize;
                while depth > 0 && !self.is_eof() {
                    if self.check_tok(&TokenKind::LParen) {
                        depth += 1;
                    } else if self.check_tok(&TokenKind::RParen) {
                        depth -= 1;
                    }
                    self.advance();
                }
            } else {
                self.advance();
            }
            let _ = self.eat_tok(&TokenKind::Comma);
        }
        self.expect_tok(&TokenKind::RParen)?;
        Ok((max_recursion, hints))
    }

    fn eat_hint_number(&mut self) -> Option<String> {
        let Some(Token { kind: TokenKind::IntLit(value), .. }) = self.peek().cloned() else { return None };
        self.advance();
        Some(value)
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn parse_with_prefix(
        &mut self,
    ) -> Result<(Vec<(Option<String>, String)>, Vec<Cte>), SqlError> {
        let mut xml_ns = Vec::new();
        let mut ctes = Vec::new();
        if self.eat_kw("XMLNAMESPACES") {
            self.expect_tok(&TokenKind::LParen)?;
            loop {
                if self.eat_kw("DEFAULT") {
                    let uri = match self.advance().map(|t| t.kind.clone()) {
                        Some(TokenKind::StringLit { value, .. }) => value,
                        _ => {
                            return Err(self.syntax_err(
                                "WITH XMLNAMESPACES DEFAULT requires a string URI literal.",
                            ));
                        }
                    };
                    xml_ns.push((None, uri));
                } else {
                    let uri = match self.advance().map(|t| t.kind.clone()) {
                        Some(TokenKind::StringLit { value, .. }) => value,
                        _ => {
                            return Err(self.syntax_err(
                                "WITH XMLNAMESPACES requires a string URI literal.",
                            ));
                        }
                    };
                    self.expect_kw("AS")?;
                    let prefix = self.parse_identifier()?;
                    xml_ns.push((Some(prefix), uri));
                }
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect_tok(&TokenKind::RParen)?;
            check_xml_namespaces(&xml_ns)?;
            self.xml_namespaces.clone_from(&xml_ns);
            if self.eat_tok(&TokenKind::Comma) {
                ctes = self.parse_cte_list()?;
            }
        } else {
            ctes = self.parse_cte_list()?;
        }
        Ok((xml_ns, ctes))
    }

    /// The table and the version of CHANGETABLE(CHANGES table, version).
    fn parse_changes(&mut self) -> Result<Vec<Expr>, SqlError> {
        let table = self.parse_object_name()?.quoted();
        self.expect_tok(&TokenKind::Comma)?;
        let start = self.pos;
        let negative = self.eat_tok(&TokenKind::Minus);
        let number = matches!(self.peek(), Some(Token { kind: TokenKind::IntLit(_), .. }));
        if !number && (negative || !self.check_kw("NULL") && !matches!(self.peek(), Some(Token { kind: TokenKind::Var(_), .. }))) {
            return Err(self.unexpected());
        }
        self.pos = start;
        let version = if negative { self.parse_expr()? } else { self.parse_primary_atom()? };
        self.parse_seek_hint()?;
        Ok(vec![Expr::String { value: table, is_unicode: true }, version])
    }

    /// The table, the columns and the values of CHANGETABLE(VERSION table, (columns), (values)).
    fn parse_row_version(&mut self) -> Result<Vec<Expr>, SqlError> {
        let mut args = vec![Expr::String { value: self.parse_object_name()?.quoted(), is_unicode: true }];
        self.expect_tok(&TokenKind::Comma)?;
        self.expect_tok(&TokenKind::LParen)?;
        args.extend(self.parse_ident_list()?.into_iter().map(|value| Expr::String { value, is_unicode: true }));
        let columns = args.len() - 1;
        self.expect_tok(&TokenKind::RParen)?;
        self.expect_tok(&TokenKind::Comma)?;
        self.expect_tok(&TokenKind::LParen)?;
        for at in 0..columns {
            if at > 0 {
                self.expect_tok(&TokenKind::Comma)?;
            }
            args.push(self.parse_expr()?);
        }
        self.expect_tok(&TokenKind::RParen)?;
        self.parse_seek_hint()?;
        Ok(args)
    }

    fn parse_seek_hint(&mut self) -> Result<(), SqlError> {
        if self.eat_tok(&TokenKind::Comma) {
            self.expect_kw("FORCESEEK")?;
        }
        Ok(())
    }

    pub(super) fn parse_cte_list(&mut self) -> Result<Vec<Cte>, SqlError> {
        let mut ctes = Vec::new();
        loop {
            let name = self.parse_new_name()?;
            let columns = if self.eat_tok(&TokenKind::LParen) {
                let cols = self.parse_ident_list()?;
                self.expect_tok(&TokenKind::RParen)?;
                cols
            } else {
                Vec::new()
            };
            self.expect_kw("AS")?;
            self.expect_tok(&TokenKind::LParen)?;
            let query = Box::new(self.parse_subquery()?.into_relation());
            self.expect_tok(&TokenKind::RParen)?;
            ctes.push(Cte {
                name,
                columns,
                query,
            });
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        Ok(ctes)
    }

    fn parse_query_order(&mut self) -> Result<Vec<OrderByExpr>, SqlError> {
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            self.parse_order_by_list()
        } else {
            Ok(Vec::new())
        }
    }

    // INTERSECT binds more tightly than UNION and EXCEPT. Operators
    // within each level associate from left to right.
    fn parse_set_level(&mut self, intersection: bool, nested: bool) -> Result<SetExpr, SqlError> {
        let operand = |p: &mut Self| if intersection { p.parse_set_factor(nested) } else { p.parse_set_level(true, nested) };
        let mut left = operand(self)?;
        loop {
            let op = if intersection && self.eat_kw("INTERSECT") {
                SetOp::Intersect
            } else if !intersection && self.eat_kw("UNION") {
                SetOp::Union
            } else if !intersection && self.eat_kw("EXCEPT") {
                SetOp::Except
            } else {
                break;
            };
            let all = self.eat_kw("ALL");
            if all && op != SetOp::Union {
                return Err(self.syntax_err("Incorrect syntax near 'ALL'."));
            }
            let right = operand(self)?;
            if right.into_target().is_some() {
                return Err(self.syntax_err("INTO is only allowed in the first SELECT of a compound query."));
            }
            if matches!(&left, SetExpr::Query(q) if q.projection.iter().any(|item| item.new_identity().is_some())) {
                return Err(SqlError::new(1057, 15, 1, concat!(
                    "The IDENTITY function cannot be used with a SELECT INTO statement containing a ",
                    "UNION, INTERSECT or EXCEPT operator.")));
            }
            left = SetExpr::SetOp {
                op,
                all,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_set_factor(&mut self, nested: bool) -> Result<SetExpr, SqlError> {
        if self.eat_tok(&TokenKind::LParen) {
            // Only a subquery has its own ORDER BY.
            let inner = if nested {
                self.parse_subquery()?
            } else {
                let body = self.parse_set_level(false, false)?;
                SelectStmt {
                    ctes: Vec::new(), xml_namespaces: Vec::new(), body, order_by: Vec::new(), offset: None, fetch: None,
                    for_json: None, for_xml: None, max_recursion: None, query_hints: Default::default(),
                }
            };
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(SetExpr::Parenthesized(Box::new(inner)));
        }
        let query = self.parse_query_spec()?;
        // Statement ORDER BY applies after the set operation. In a
        // subquery it belongs to the individual SELECT, even before UNION.
        if nested && self.check_kw("ORDER") {
            let order_by = self.parse_query_order()?;
            let (offset, fetch) = self.parse_pagination(true)?;
            if offset.is_none() && query.top.is_none() && !self.check_kw("FOR") {
                return Err(SqlError::new(1033, 15, 1, "The ORDER BY clause is invalid in views, inline functions, derived tables, subqueries, and common table expressions, unless TOP, OFFSET or FOR XML is also specified."));
            }
            return Ok(SetExpr::Parenthesized(Box::new(SelectStmt {
                body: SetExpr::Query(query),
                order_by, offset, fetch,
                ctes: Vec::new(),
                xml_namespaces: Vec::new(),
                for_json: None,
                for_xml: None,
                max_recursion: None,
                query_hints: Default::default(),
            })));
        }
        Ok(SetExpr::Query(query))
    }

    fn parse_pagination(&mut self, ordered: bool) -> Result<(Option<Expr>, Option<Expr>), SqlError> {
        if !self.eat_kw("OFFSET") {
            return Ok((None, None));
        }
        if !ordered {
            return Err(self.syntax_err("Incorrect syntax near 'OFFSET'."));
        }
        let offset = self.parse_expr()?;
        if !self.eat_kw("ROW") {
            self.expect_kw("ROWS")?;
        }
        if !self.eat_kw("FETCH") {
            return Ok((Some(offset), None));
        }
        if !self.eat_kw("NEXT") {
            self.expect_kw("FIRST")?;
        }
        let count = self.parse_expr()?;
        if !self.eat_kw("ROW") {
            self.expect_kw("ROWS")?;
        }
        self.expect_kw("ONLY")?;
        Ok((Some(offset), Some(count)))
    }

    pub(super) fn parse_top_clause(&mut self) -> Result<Option<TopClause>, SqlError> {
        if !self.eat_kw("TOP") {
            return Ok(None);
        }
        let expr = if self.eat_tok(&TokenKind::LParen) {
            let e = if self.check_kw("SELECT") || self.check_kw("WITH") {
                Expr::Subquery(Box::new(self.parse_subquery()?))
            } else {
                self.parse_expr()?
            };
            self.expect_tok(&TokenKind::RParen)?;
            e
        } else {
            self.parse_primary()?
        };
        let percent = self.eat_kw("PERCENT");
        let with_ties = if self.eat_kw("WITH") {
            self.expect_kw("TIES")?;
            true
        } else {
            false
        };
        Ok(Some(TopClause {
            expr: Box::new(expr),
            percent,
            with_ties,
        }))
    }

    pub(super) fn parse_query_spec(&mut self) -> Result<QuerySpec, SqlError> {
        self.expect_kw("SELECT")?;
        let distinct = if self.eat_kw("DISTINCT") {
            true
        } else {
            let _ = self.eat_kw("ALL");
            false
        };

        let top = self.parse_top_clause()?;

        if matches!(
            self.peek(),
            Some(Token {
                kind: TokenKind::Var(_),
                ..
            })
        ) && matches!(
            self.peek_n(1),
            Some(Token {
                kind: TokenKind::Eq
                    | TokenKind::PlusEq
                    | TokenKind::MinusEq
                    | TokenKind::StarEq
                    | TokenKind::SlashEq
                    | TokenKind::PercentEq
                    | TokenKind::AmpEq
                    | TokenKind::PipeEq
                    | TokenKind::CaretEq,
                ..
            })
        ) {
            return Err(SqlError::new(
                10734,
                15,
                1,
                "Variable assignment is not allowed in a statement containing a top level UNION, INTERSECT or EXCEPT operator.",
            ));
        }

        let mut projection = Vec::new();
        loop {
            projection.push(self.parse_select_item()?);
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }

        let into = if self.eat_kw("INTO") {
            Some(self.parse_object_name_or_var()?)
        } else {
            None
        };

        let from = if self.eat_kw("FROM") {
            self.parse_from_list()?
        } else {
            Vec::new()
        };

        let where_clause = if self.eat_kw("WHERE") {
            Some(self.parse_condition()?)
        } else {
            None
        };

        let mut group_all = false;
        let (group_by, group_by_sets) = if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            group_all = self.check_kw("ALL");
            self.parse_group_by()?
        } else {
            (Vec::new(), None)
        };

        let having = if self.eat_kw("HAVING") {
            Some(self.parse_condition()?)
        } else {
            None
        };

        let mut window_defs = Vec::new();
        if self.eat_kw("WINDOW") {
            loop {
                let wname = self.parse_identifier()?;
                self.expect_kw("AS")?;
                let spec = self.parse_parenthesized_window_spec()?;
                window_defs.push(NamedWindow { name: wname, spec });
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        }

        if into.is_none() && projection.iter().any(|item| item.new_identity().is_some()) {
            return Err(SqlError::new(177, 15, 1,
                "The IDENTITY function can only be used when the SELECT statement has an INTO clause."));
        }

        Ok(QuerySpec {
            distinct,
            top,
            projection,
            into,
            from,
            where_clause,
            group_by,
            group_by_sets,
            group_all,
            having,
            window_defs,
        })
    }

    pub(super) fn parse_group_by(&mut self) -> Result<ParsedGroupBy, SqlError> {
        // Comma-separated grouping elements form a Cartesian product.
        // GROUPING SETS concatenates alternatives, preserving duplicates.
        let mut fixed = Vec::new();
        let mut product: Option<Vec<Vec<Expr>>> = None;
        let all = self.eat_kw("ALL");
        loop {
            let alternatives = if self.check_kw("GROUPING") && self.check_kw_at(1, "SETS") {
                self.pos += 2;
                self.expect_tok(&TokenKind::LParen)?;
                let mut sets = Vec::new();
                loop {
                    let group = if self.check_kw("ROLLUP") || self.check_kw("CUBE") {
                        self.parse_grouping_operator()?
                    } else {
                        vec![self.parse_grouping_tuple()?]
                    };
                    Self::check_group_count(sets.len() + group.len())?;
                    sets.extend(group);
                    if !self.eat_tok(&TokenKind::Comma) { break; }
                }
                self.expect_tok(&TokenKind::RParen)?;
                Some(sets)
            } else if self.check_kw("ROLLUP") || self.check_kw("CUBE") {
                Some(self.parse_grouping_operator()?)
            } else if self.check_tok(&TokenKind::LParen) && self.check_tok_at(1, &TokenKind::RParen) {
                self.pos += 2;
                Some(vec![Vec::new()])
            } else {
                fixed.push(self.parse_expr()?);
                None
            };
            if let Some(next) = alternatives {
                product = Some(if let Some(prefixes) = product {
                    let count = prefixes.len() * next.len();
                    Self::check_group_count(count)?;
                    let mut joined = Vec::with_capacity(count);
                    for prefix in &prefixes {
                        for suffix in &next {
                            Self::check_group_width(prefix.len() + suffix.len())?;
                            joined.push(prefix.iter().chain(suffix).cloned().collect());
                        }
                    }
                    joined
                } else {
                    next
                });
            }
            if !self.eat_tok(&TokenKind::Comma) { break; }
        }
        // The older form: GROUP BY a, b WITH ROLLUP.
        if self.check_kw("WITH") && (self.check_kw_at(1, "ROLLUP") || self.check_kw_at(1, "CUBE")) {
            if product.is_some() {
                return Err(SqlError::new(10702, 15, 1,
                    "The WITH CUBE and WITH ROLLUP options are not permitted with a ROLLUP, CUBE, or GROUPING SETS specification."));
            }
            let cube = self.check_kw_at(1, "CUBE");
            self.pos += 2;
            Self::check_group_width(fixed.len())?;
            let units = std::mem::take(&mut fixed).into_iter().map(|key| vec![key]).collect();
            product = Some(Self::grouping_sets(units, cube)?);
        } else {
            self.open_with = Some((self.pos, statement_end::OpenWith::Grouping));
        }
        let Some(mut sets) = product else { return Ok((fixed, None)); };
        if all {
            return Err(SqlError::new(1028, 15, 1,
                "The CUBE, ROLLUP, and GROUPING SETS constructs are not allowed in a GROUP BY ALL clause."));
        }
        Self::check_group_width(fixed.len())?;
        let mut keys = fixed.clone();
        for set in &mut sets {
            Self::check_group_width(fixed.len() + set.len())?;
            for key in set.iter() {
                if !keys.contains(key) {
                    keys.push(key.clone());
                    Self::check_group_width(keys.len())?;
                }
            }
            set.extend_from_slice(&fixed);
        }
        Ok((keys, Some(sets)))
    }

    fn check_group_width(n: usize) -> Result<(), SqlError> {
        if n > 32 {
            return Err(SqlError::new(10706, 15, 1, "Too many expressions are specified in the GROUP BY clause. The maximum number is 32 when grouping sets are supplied."));
        }
        Ok(())
    }

    fn check_group_count(n: usize) -> Result<(), SqlError> {
        if n > 4096 {
            return Err(SqlError::new(10703, 15, 1, "Too many grouping sets. The maximum number is 4096."));
        }
        Ok(())
    }

    fn parse_grouping_tuple(&mut self) -> Result<Vec<Expr>, SqlError> {
        if !self.check_tok(&TokenKind::LParen) {
            return Ok(vec![self.parse_expr()?]);
        }
        let start = self.pos;
        self.pos += 1;
        if self.eat_tok(&TokenKind::RParen) { return Ok(Vec::new()); }
        let keys = self.parse_expr_list()?;
        self.expect_tok(&TokenKind::RParen)?;
        if keys.len() == 1 {
            // Parentheses may be part of a larger arithmetic expression.
            self.pos = start;
            return Ok(vec![self.parse_expr()?]);
        }
        Ok(keys)
    }

    fn parse_grouping_operator(&mut self) -> Result<Vec<Vec<Expr>>, SqlError> {
        let cube = self.eat_kw("CUBE");
        if !cube { self.expect_kw("ROLLUP")?; }
        self.expect_tok(&TokenKind::LParen)?;
        let mut units = Vec::new();
        let mut width = 0;
        loop {
            let tuple = self.parse_grouping_tuple()?;
            if tuple.is_empty() { return Err(SqlError::syntax("Empty grouping element.", 1)); }
            width += tuple.len();
            Self::check_group_width(width)?;
            units.push(tuple);
            if !self.eat_tok(&TokenKind::Comma) { break; }
        }
        self.expect_tok(&TokenKind::RParen)?;
        Self::grouping_sets(units, cube)
    }

    fn grouping_sets(units: Vec<Vec<Expr>>, cube: bool) -> Result<Vec<Vec<Expr>>, SqlError> {
        if !cube {
            return Ok((0..=units.len()).rev()
                .map(|n| units[..n].iter().flatten().cloned().collect()).collect());
        }
        // Check before expanding or shifting, including on 32-bit targets.
        if units.len() > 12 {
            return Err(SqlError::new(10703, 15, 1, "Too many grouping sets. The maximum number is 4096."));
        }
        let mut sets = vec![Vec::new()];
        for tuple in units {
            let n = sets.len();
            for i in 0..n {
                let mut next = sets[i].clone();
                next.extend_from_slice(&tuple);
                sets.push(next);
            }
        }
        sets.reverse();
        Ok(sets)
    }

    pub(super) fn parse_expr_list(&mut self) -> Result<Vec<Expr>, SqlError> {
        let mut exprs = Vec::new();
        loop {
            exprs.push(self.parse_expr()?);
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        Ok(exprs)
    }

    pub(super) fn parse_select_item(&mut self) -> Result<SelectItem, SqlError> {
        if self.eat_tok(&TokenKind::Star) {
            return Ok(SelectItem::Wildcard);
        }

        // Check `alias = expr` or `'alias' = expr`
        if matches!(
            self.peek(),
            Some(Token {
                kind: TokenKind::Ident(_)
                    | TokenKind::BracketIdent(_)
                    | TokenKind::QuotedIdent(_)
                    | TokenKind::StringLit { .. },
                ..
            })
        ) && matches!(self.peek_n(1), Some(Token { kind: TokenKind::Eq, .. }))
        {
            let alias = match self.peek().map(|t| t.kind.clone()) {
                Some(TokenKind::StringLit { value, .. }) => {
                    self.note_empty_name(self.pos, &value);
                    self.advance();
                    value
                }
                _ => self.parse_identifier()?,
            };
            self.advance(); // =
            let expr = match self.parse_new_identity()? {
                Some(identity) => identity,
                None => self.parse_value()?,
            };
            return Ok(SelectItem::Expr {
                expr,
                alias: Some(alias),
            });
        }

        if let Some(expr) = self.parse_new_identity()? {
            return match self.parse_optional_alias(true)? {
                Some(alias) => Ok(SelectItem::Expr { expr, alias: Some(alias) }),
                None => Err(self.unexpected()),
            };
        }

        // Check `tbl.*` or `schema.tbl.*`
        let checkpoint = self.pos;
        if let Ok(first) = self.parse_identifier() {
            let mut parts = vec![first];
            while self.check_tok(&TokenKind::Dot) {
                if matches!(self.peek_n(1), Some(Token { kind: TokenKind::Star, .. })) {
                    self.advance(); // .
                    self.advance(); // *
                    return Ok(SelectItem::QualifiedWildcard(ObjectName::from(parts)));
                }
                self.advance(); // .
                if let Ok(seg) = self.parse_name_part() {
                    parts.push(seg);
                } else {
                    break;
                }
            }
        }
        self.pos = checkpoint;

        let expr = self.parse_value()?;
        if matches!(
            &expr,
            Expr::BinaryOp {
                op: BinaryOp::Eq
                    | BinaryOp::Neq
                    | BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge,
                ..
            }
        ) {
            return Err(SqlError::new(102, 15, 1, "Incorrect syntax near '='."));
        }
        let alias = self.parse_optional_alias(true)?;
        Ok(SelectItem::Expr { expr, alias })
    }

    /// `IDENTITY(type [, seed, increment])`, which only SELECT INTO has. It
    /// becomes a call with the type in a CAST of NULL.
    fn parse_new_identity(&mut self) -> Result<Option<Expr>, SqlError> {
        if !self.check_kw("IDENTITY") || !matches!(self.peek_n(1), Some(Token { kind: TokenKind::LParen, .. })) {
            return Ok(None);
        }
        self.pos += 2;
        let sql_type = self.parse_sql_type()?;
        let mut numbers = [1, 1];
        if self.eat_tok(&TokenKind::Comma) {
            numbers[0] = self.parse_i64_lit()?;
            self.expect_tok(&TokenKind::Comma)?;
            numbers[1] = self.parse_i64_lit()?;
        }
        self.expect_tok(&TokenKind::RParen)?;
        let mut args = vec![FunctionArg::Expr(Expr::Cast { expr: Box::new(Expr::Null), sql_type, is_try: false })];
        args.extend(numbers.map(|number| FunctionArg::Expr(Expr::Int(number.to_string()))));
        Ok(Some(Expr::FunctionCall {
            name: ObjectName::from(vec!["IDENTITY".into()]),
            distinct: false,
            args,
            within_group: None,
            over: None,
            ignore_nulls: false,
        }))
    }

    pub(super) fn parse_optional_alias(&mut self, allow_string_alias: bool) -> Result<Option<String>, SqlError> {
        if self.eat_kw("AS") {
            if allow_string_alias
                && let Some(Token {
                    kind: TokenKind::StringLit { value, .. },
                    ..
                }) = self.peek().cloned()
            {
                self.note_empty_name(self.pos, &value);
                self.advance();
                return Ok(Some(value));
            }
            return Ok(Some(self.parse_new_name()?));
        }

        // `SELECT 1 next: SELECT 2` has a label.
        if self.check_tok_at(1, &TokenKind::Colon) {
            return Ok(None);
        }
        match self.peek() {
            Some(Token {
                kind: TokenKind::BracketIdent(s) | TokenKind::QuotedIdent(s)
                    | TokenKind::TempTable(s) | TokenKind::GlobalTempTable(s),
                ..
            }) => {
                let s = s.clone();
                self.note_empty_name(self.pos, &s);
                self.advance();
                Ok(Some(s))
            }
            Some(Token {
                kind: TokenKind::StringLit { value, .. },
                ..
            }) if allow_string_alias => {
                let v = value.clone();
                self.note_empty_name(self.pos, &v);
                self.advance();
                Ok(Some(v))
            }
            Some(Token {
                kind: TokenKind::Ident(s),
                ..
            }) if !(is_clause_boundary_kw(s) || is_reserved_word(s)
                || (s.eq_ignore_ascii_case("GO") && self.is_standalone_go())) =>
            {
                let s = s.clone();
                self.advance();
                Ok(Some(s))
            }
            _ => Ok(None),
        }
    }

    pub(super) fn parse_join_hint(&mut self) -> Option<JoinHint> {
        if self.check_kw_at(1, "JOIN") {
            if self.eat_kw("HASH") {
                return Some(JoinHint::Hash);
            }
            if self.eat_kw("MERGE") {
                return Some(JoinHint::Merge);
            }
            if self.eat_kw("LOOP") {
                return Some(JoinHint::Loop);
            }
        }
        None
    }

    pub(super) fn parse_update_statistics(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("UPDATE")?;
        self.expect_kw("STATISTICS")?;
        let target = self.parse_object_name()?;
        if self.eat_tok(&TokenKind::LParen) {
            while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                self.advance();
            }
            let _ = self.eat_tok(&TokenKind::RParen);
        } else if !self.is_eof()
            && !self.check_tok(&TokenKind::Semicolon)
            && !self.check_kw("WITH")
            && !self.check_kw("GO")
            && !self.check_kw("END")
                && !self.starts_new_stmt_keyword()
        {
            self.advance();
        }
        if self.eat_kw("WITH") {
            while !self.is_eof()
                && !self.check_tok(&TokenKind::Semicolon)
                && !self.check_kw("GO")
                && !self.check_kw("END")
                && !self.starts_new_stmt_keyword()
            {
                self.advance();
            }
        }
        Ok(Stmt::UpdateStatistics { target })
    }

    pub(super) fn starts_new_stmt_keyword(&self) -> bool {
        matches!(
            self.peek().map(|t| &t.kind),
            Some(TokenKind::Ident(s))
                if s.eq_ignore_ascii_case("SELECT")
                    || s.eq_ignore_ascii_case("INSERT")
                    || s.eq_ignore_ascii_case("UPDATE")
                    || s.eq_ignore_ascii_case("DELETE")
                    || s.eq_ignore_ascii_case("CREATE")
                    || s.eq_ignore_ascii_case("DROP")
                    || s.eq_ignore_ascii_case("ALTER")
                    || s.eq_ignore_ascii_case("SET")
                    || s.eq_ignore_ascii_case("DECLARE")
                    || s.eq_ignore_ascii_case("BEGIN")
                    || s.eq_ignore_ascii_case("COMMIT")
                    || s.eq_ignore_ascii_case("ROLLBACK")
                    || s.eq_ignore_ascii_case("EXEC")
                    || s.eq_ignore_ascii_case("EXECUTE")
                    || s.eq_ignore_ascii_case("WITH")
                    || s.eq_ignore_ascii_case("IF")
                    || s.eq_ignore_ascii_case("WHILE")
                    || s.eq_ignore_ascii_case("RETURN")
                    || s.eq_ignore_ascii_case("PRINT")
        )
    }

    pub(super) fn parse_from_list(&mut self) -> Result<Vec<TableRef>, SqlError> {
        let mut refs = Vec::new();
        loop {
            refs.push(self.parse_table_ref()?);
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        if refs.len() > 1 || !refs[0].joins.is_empty() {
            validate_exposed_names(&refs)?;
        }
        Ok(refs)
    }

    fn parse_table_ref(&mut self) -> Result<TableRef, SqlError> {
        let factor = self.parse_table_factor()?;
        self.parse_joins(factor)
    }

    fn parse_joins(&mut self, left: TableFactor) -> Result<TableRef, SqlError> {
        let mut tree = joined(left);
        loop {
            // PIVOT takes the whole join on its left.
            if self.check_kw("PIVOT") || self.check_kw("UNPIVOT") {
                let source = if tree.joins.is_empty() { tree.factor } else { TableFactor::Nested(Box::new(tree)) };
                tree = joined(self.parse_pivots(source)?);
                continue;
            }
            let Some((join_type, hint)) = self.parse_join_type()? else { return Ok(tree) };
            let mut right = match join_type {
                JoinType::Cross | JoinType::CrossApply | JoinType::OuterApply => {
                    let factor = self.parse_table_factor_inner()?;
                    self.note_open_with(&factor);
                    factor
                }
                _ => self.parse_table_factor()?,
            };
            let on = match join_type {
                JoinType::Cross | JoinType::CrossApply | JoinType::OuterApply => None,
                _ => {
                    // `a JOIN b JOIN c ON … ON …` joins b and c first.
                    let inner = self.parse_joins(right)?;
                    right = if inner.joins.is_empty() { inner.factor } else { TableFactor::Nested(Box::new(inner)) };
                    self.expect_kw("ON")?;
                    Some(self.parse_condition()?)
                }
            };
            tree.joins.push(Join { join_type, hint, right, on });
        }
    }

    fn parse_join_type(&mut self) -> Result<Option<(JoinType, Option<JoinHint>)>, SqlError> {
        Ok(Some(if self.eat_kw("INNER") {
            let h = self.parse_join_hint();
            self.expect_kw("JOIN")?;
            (JoinType::Inner, h)
        } else if self.eat_kw("LEFT") {
            let _ = self.eat_kw("OUTER");
            let h = self.parse_join_hint();
            self.expect_kw("JOIN")?;
            (JoinType::Left, h)
        } else if self.eat_kw("RIGHT") {
            let _ = self.eat_kw("OUTER");
            let h = self.parse_join_hint();
            self.expect_kw("JOIN")?;
            (JoinType::Right, h)
        } else if self.eat_kw("FULL") {
            let _ = self.eat_kw("OUTER");
            let h = self.parse_join_hint();
            self.expect_kw("JOIN")?;
            (JoinType::Full, h)
        } else if self.eat_kw("CROSS") {
            if self.eat_kw("APPLY") {
                (JoinType::CrossApply, None)
            } else {
                self.expect_kw("JOIN")?;
                (JoinType::Cross, None)
            }
        } else if self.eat_kw("OUTER") {
            self.expect_kw("APPLY")?;
            (JoinType::OuterApply, None)
        } else if let Some(h) = self.parse_join_hint() {
            self.expect_kw("JOIN")?;
            (JoinType::Inner, Some(h))
        } else if self.eat_kw("JOIN") {
            (JoinType::Inner, None)
        } else {
            return Ok(None);
        }))
    }

    pub(super) fn parse_table_factor(&mut self) -> Result<TableFactor, SqlError> {
        let factor = self.parse_table_factor_inner()?;
        self.note_open_with(&factor);
        self.parse_pivots(factor)
    }

    fn parse_pivots(&mut self, mut tf: TableFactor) -> Result<TableFactor, SqlError> {
        while self.check_kw("PIVOT") || self.check_kw("UNPIVOT") {
            if self.eat_kw("PIVOT") {
                self.expect_tok(&TokenKind::LParen)?;
                let agg_func = self.parse_identifier()?;
                self.expect_tok(&TokenKind::LParen)?;
                let agg_col = self.parse_expr()?;
                self.expect_tok(&TokenKind::RParen)?;
                self.expect_kw("FOR")?;
                let mut for_col = self.parse_object_name()?.parts;
                let for_col = if for_col.len() == 1 { Expr::Ident(for_col.remove(0)) } else { Expr::CompoundIdent(for_col) };
                self.expect_kw("IN")?;
                self.expect_tok(&TokenKind::LParen)?;
                let mut in_values = Vec::new();
                loop {
                    let val_str = match self.peek().cloned() {
                        Some(Token {
                            kind: TokenKind::StringLit { value, .. } | TokenKind::IntLit(value),
                            ..
                        }) => {
                            self.advance();
                            value
                        }
                        _ => self.parse_identifier()?,
                    };
                    in_values.push(val_str);
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                self.expect_tok(&TokenKind::RParen)?;
                let alias = Some(self.parse_optional_alias(false)?.ok_or_else(|| self.unexpected())?);
                tf = TableFactor::Pivot {
                    source: Box::new(tf),
                    agg_func,
                    agg_col,
                    for_col,
                    in_values,
                    alias,
                };
            } else {
                self.expect_kw("UNPIVOT")?;
                self.expect_tok(&TokenKind::LParen)?;
                let val_col = self.parse_new_name()?;
                self.expect_kw("FOR")?;
                let for_col = self.parse_new_name()?;
                self.expect_kw("IN")?;
                self.expect_tok(&TokenKind::LParen)?;
                let mut in_cols = Vec::new();
                loop {
                    let mut name = self.parse_new_name()?;
                    while self.eat_tok(&TokenKind::Dot) {
                        name = self.parse_identifier()?;
                    }
                    in_cols.push(name);
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                self.expect_tok(&TokenKind::RParen)?;
                let alias = Some(self.parse_optional_alias(false)?.ok_or_else(|| self.unexpected())?);
                tf = TableFactor::Unpivot {
                    source: Box::new(tf),
                    val_col,
                    for_col,
                    in_cols,
                    alias,
                };
            }
        }
        Ok(tf)
    }

    pub(super) fn parse_table_factor_inner(&mut self) -> Result<TableFactor, SqlError> {
        // The ODBC escape for an outer join.
        if self.check_tok(&TokenKind::LBrace) && self.check_kw_at(1, "OJ") {
            self.pos += 2;
            let inner = self.parse_table_ref()?;
            self.expect_tok(&TokenKind::RBrace)?;
            return Ok(TableFactor::Nested(Box::new(inner)));
        }
        if self.eat_tok(&TokenKind::LParen) {
            if ["INSERT", "UPDATE", "DELETE", "MERGE"].iter().any(|verb| self.check_kw(verb)) {
                return self.parse_nested_write();
            }
            if self.eat_kw("VALUES") {
                let mut rows = Vec::new();
                loop {
                    self.expect_tok(&TokenKind::LParen)?;
                    let mut row = Vec::new();
                    if !self.check_tok(&TokenKind::RParen) {
                        loop {
                            row.push(self.parse_expr()?);
                            if !self.eat_tok(&TokenKind::Comma) {
                                break;
                            }
                        }
                    }
                    self.expect_tok(&TokenKind::RParen)?;
                    rows.push(row);
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                let alias = self
                    .parse_optional_alias(false)?
                    .ok_or_else(|| self.unexpected())?;
                let columns = if self.eat_tok(&TokenKind::LParen) {
                    let cols = self.parse_ident_list()?;
                    self.expect_tok(&TokenKind::RParen)?;
                    cols
                } else {
                    Vec::new()
                };
                return Ok(TableFactor::Values {
                    rows,
                    alias,
                    columns,
                });
            }
            let start = self.pos;
            let subquery = if self.check_kw("SELECT") || self.check_kw("WITH") {
                Some(self.parse_subquery()?)
            } else if self.check_tok(&TokenKind::LParen) {
                self.parse_subquery().ok().filter(|_| self.check_tok(&TokenKind::RParen))
            } else {
                None
            };
            let Some(query) = subquery.map(Box::new) else {
                self.pos = start;
                let inner = self.parse_table_ref()?;
                if inner.joins.is_empty() && !matches!(inner.factor, TableFactor::Pivot { .. } | TableFactor::Unpivot { .. }) {
                    return Err(self.unexpected());
                }
                self.expect_tok(&TokenKind::RParen)?;
                // A join has no name of its own.
                let end = self.pos;
                if self.parse_optional_alias(false)?.is_some() {
                    self.pos = end;
                    return Err(self.unexpected());
                }
                return Ok(TableFactor::Nested(Box::new(inner)));
            };
            self.expect_tok(&TokenKind::RParen)?;
            let alias = self
                .parse_optional_alias(false)?
                .ok_or_else(|| self.unexpected())?;
            let columns = if self.eat_tok(&TokenKind::LParen) {
                let cols = self.parse_ident_list()?;
                self.expect_tok(&TokenKind::RParen)?;
                cols
            } else {
                Vec::new()
            };
            return Ok(TableFactor::Derived {
                query,
                alias,
                columns,
            });
        }

        let (mut name, force_tvf) = if self.eat_tok(&TokenKind::ColonColon) {
            let fn_name = self.parse_identifier()?;
            (
                ObjectName::from(vec!["sys".to_string(), fn_name]),
                true,
            )
        } else {
            (self.parse_object_name_or_var()?, false)
        };
        if !force_tvf
            && name.parts.len() == 1
            && name.parts[0].starts_with('@')
            && self.eat_tok(&TokenKind::Dot)
        {
            let method = self.parse_identifier()?;
            self.expect_tok(&TokenKind::LParen)?;
            let xpath = self.parse_expr()?;
            self.expect_tok(&TokenKind::RParen)?;
            if method.eq_ignore_ascii_case("nodes") {
                let alias = self
                    .parse_optional_alias(false)?
                    .ok_or_else(|| self.syntax_err("XML .nodes() requires a table alias."))?;
                let col_alias = if self.eat_tok(&TokenKind::LParen) {
                    let c = self.parse_new_name()?;
                    self.expect_tok(&TokenKind::RParen)?;
                    c
                } else {
                    "c".into()
                };
                return Ok(TableFactor::XmlNodes {
                    source: Expr::Var(name.parts[0].trim_start_matches('@').to_string()),
                    xpath,
                    alias,
                    col_alias,
                });
            }
            return Err(self.syntax_err(format!("Unsupported table method '.{method}'.")));
        }
        if force_tvf {
            self.expect_tok(&TokenKind::LParen)?;
            let mut args = Vec::new();
            if !self.check_tok(&TokenKind::RParen) {
                loop {
                    if self.eat_kw("DEFAULT") {
                        args.push(Expr::Default);
                    } else {
                        args.push(self.parse_expr()?);
                    }
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            self.expect_tok(&TokenKind::RParen)?;
            let alias = self.parse_optional_alias(false)?;
            return Ok(TableFactor::TableFunction {
                name,
                args,
                with_schema: Vec::new(),
                alias,
            });
        }
        if self.is_bare_hint() {
            let hints = self.parse_table_hints(HintedTable::Source)?;
            let alias = self.parse_optional_alias(false)?;
            return Ok(TableFactor::Table { name, system_time: None, tablesample: None, hints, alias });
        }
        if self.eat_tok(&TokenKind::LParen) {
            let fn_up = name.table_name().to_ascii_uppercase();
            let mut args = Vec::new();
            if fn_up == "OPENJSON" {
                if name.parts.len() > 1 {
                    self.pos -= 2;
                    return Err(self.unexpected());
                }
                args.push(self.parse_expr()?);
                if self.eat_tok(&TokenKind::Comma) {
                    args.push(self.parse_expr()?);
                }
            } else if !self.check_tok(&TokenKind::RParen) {
                if fn_up == "CHANGETABLE" && self.eat_kw("CHANGES") {
                    args = self.parse_changes()?;
                } else if fn_up == "CHANGETABLE" && self.eat_kw("VERSION") {
                    args = self.parse_row_version()?;
                    name = ObjectName::single("CHANGETABLE_VERSION");
                } else if fn_up == "OPENROWSET" && self.eat_kw("BULK") {
                    let path_expr = self.parse_expr()?;
                    self.expect_tok(&TokenKind::Comma)?;
                    let mode_kw = self.parse_identifier()?;
                    args.push(path_expr);
                    args.push(Expr::String {
                        value: mode_kw.to_ascii_uppercase(),
                        is_unicode: false,
                    });
                } else {
                    loop {
                        if (fn_up == "CONTAINSTABLE" || fn_up == "FREETEXTTABLE") && args.len() == 1
                        {
                            if self.eat_tok(&TokenKind::Star) {
                                args.push(Expr::Ident("*".into()));
                            } else if self.eat_tok(&TokenKind::LParen) {
                                let cols = self.parse_ident_list()?;
                                self.expect_tok(&TokenKind::RParen)?;
                                args.push(Expr::String {
                                    value: format!("__COLS__:{}", cols.join(",")),
                                    is_unicode: false,
                                });
                            } else {
                                args.push(self.parse_expr()?);
                            }
                        } else if self.eat_kw("DEFAULT") {
                            args.push(Expr::Default);
                        } else {
                            args.push(self.parse_expr()?);
                        }
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
            }
            self.expect_tok(&TokenKind::RParen)?;
            if name.table_name().eq_ignore_ascii_case("nodes") && name.parts.len() >= 2 {
                let alias = self
                    .parse_optional_alias(false)?
                    .ok_or_else(|| self.syntax_err("XML .nodes() requires a table alias."))?;
                let col_alias = if self.eat_tok(&TokenKind::LParen) {
                    let c = self.parse_new_name()?;
                    self.expect_tok(&TokenKind::RParen)?;
                    c
                } else {
                    "c".into()
                };
                let src_parts = &name.parts[..name.parts.len() - 1];
                let source = if src_parts.len() == 1 {
                    Expr::Ident(src_parts[0].clone())
                } else {
                    Expr::CompoundIdent(src_parts.to_vec())
                };
                return Ok(TableFactor::XmlNodes {
                    source,
                    xpath: args.into_iter().next().unwrap_or(Expr::Null),
                    alias,
                    col_alias,
                });
            }
            let with_schema = if self.eat_kw("WITH") {
                self.expect_tok(&TokenKind::LParen)?;
                let mut cols = Vec::new();
                loop {
                    let name = self.parse_new_name()?;
                    let from = self.pos;
                    let sql_type = self.parse_sql_type_or_alias()?;
                    let nullable = sql_type != SqlType::RowVersion
                        && !(self.pos == from + 1 && self.tokens[from].lexeme.trim_matches(['[', ']', '"']).eq_ignore_ascii_case("sysname"));
                    let collation = if self.eat_kw("COLLATE") { Some(self.parse_collation()?) } else { None };
                    let path = if let Some(Token { kind: TokenKind::StringLit { value, .. }, .. }) = self.peek().cloned() {
                        self.advance();
                        Some(value)
                    } else {
                        None
                    };
                    let as_json = self.eat_kw("AS");
                    if as_json {
                        self.expect_kw("JSON")?;
                    }
                    cols.push(TableFuncCol { name, sql_type, nullable, collation, path, as_json });
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                cols
            } else {
                Vec::new()
            };
            let alias = self.parse_optional_alias(false)?;
            if name.table_name().to_ascii_uppercase().starts_with("CHANGETABLE") {
                let Some(alias) = &alias else {
                    return Err(SqlError::new(22104, 16, 1, "A table returned by the CHANGETABLE function must be aliased."));
                };
                if self.eat_tok(&TokenKind::LParen) {
                    let columns = self.parse_ident_list()?;
                    self.expect_tok(&TokenKind::RParen)?;
                    let factor = TableFactor::TableFunction { name, args, with_schema, alias: Some(alias.clone()) };
                    let query = SelectStmt::simple(vec![SelectItem::Wildcard], vec![TableRef { factor, joins: Vec::new() }]);
                    return Ok(TableFactor::Derived { query: Box::new(query), alias: alias.clone(), columns });
                }
            }
            return Ok(TableFactor::TableFunction {
                name,
                args,
                with_schema,
                alias,
            });
        }

        let system_time = self.parse_optional_system_time()?;
        let alias = self.parse_optional_alias(false)?;
        let tablesample = self.parse_optional_tablesample()?;
        let alias = if alias.is_none() {
            self.parse_optional_alias(false)?
        } else {
            alias
        };
        let hints = self.parse_table_hints(HintedTable::Source)?;
        Ok(TableFactor::Table {
            name,
            system_time,
            tablesample,
            hints,
            alias,
        })
    }

    pub(super) fn parse_optional_tablesample(&mut self) -> Result<Option<Box<TableSample>>, SqlError> {
        if !self.eat_kw("TABLESAMPLE") {
            return Ok(None);
        }
        let _ = self.eat_kw("SYSTEM");
        self.expect_tok(&TokenKind::LParen)?;
        let expr = self.parse_expr()?;
        let is_percent = if self.eat_kw("PERCENT") {
            true
        } else {
            self.expect_kw("ROWS")?;
            false
        };
        self.expect_tok(&TokenKind::RParen)?;
        let repeatable = if self.eat_kw("REPEATABLE") {
            self.expect_tok(&TokenKind::LParen)?;
            let seed = self.parse_expr()?;
            self.expect_tok(&TokenKind::RParen)?;
            Some(seed)
        } else {
            None
        };
        Ok(Some(Box::new(TableSample {
            expr,
            is_percent,
            repeatable,
        })))
    }

    pub(super) fn parse_optional_system_time(&mut self) -> Result<Option<SystemTimeClause>, SqlError> {
        if !(self.check_kw("FOR") && self.check_kw_at(1, "SYSTEM_TIME")) {
            return Ok(None);
        }
        self.advance(); // FOR
        self.advance(); // SYSTEM_TIME
        if self.eat_kw("ALL") {
            return Ok(Some(SystemTimeClause::All));
        }
        if self.eat_kw("AS") {
            self.expect_kw("OF")?;
            let expr = self.parse_expr()?;
            return Ok(Some(SystemTimeClause::AsOf(expr)));
        }
        if self.eat_kw("BETWEEN") {
            let start = self.parse_expr_no_and()?;
            self.expect_kw("AND")?;
            let end = self.parse_expr()?;
            return Ok(Some(SystemTimeClause::Between(start, end)));
        }
        if self.eat_kw("FROM") {
            let start = self.parse_expr()?;
            self.expect_kw("TO")?;
            let end = self.parse_expr()?;
            return Ok(Some(SystemTimeClause::FromTo(start, end)));
        }
        if self.eat_kw("CONTAINED") {
            self.expect_kw("IN")?;
            self.expect_tok(&TokenKind::LParen)?;
            let start = self.parse_expr()?;
            self.expect_tok(&TokenKind::Comma)?;
            let end = self.parse_expr()?;
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(Some(SystemTimeClause::ContainedIn(start, end)));
        }
        Err(self.syntax_err("Invalid FOR SYSTEM_TIME specification."))
    }

    pub(super) fn parse_expr_no_and(&mut self) -> Result<Expr, SqlError> {
        let mut lhs = self.parse_primary()?;
        loop {
            let op = match self.peek().map(|t| &t.kind) {
                Some(TokenKind::Star) => Some(BinaryOp::Mul),
                Some(TokenKind::Slash) => Some(BinaryOp::Div),
                Some(TokenKind::Percent) => Some(BinaryOp::Mod),
                Some(TokenKind::Plus) => Some(BinaryOp::Add),
                Some(TokenKind::Minus) => Some(BinaryOp::Sub),
                _ => None,
            };
            let Some(op) = op else {
                break;
            };
            self.advance();
            let rhs = self.parse_primary()?;
            lhs = Expr::BinaryOp {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    /// The text of a tag and the closing parenthesis.
    fn parse_tag_name(&mut self) -> Result<String, SqlError> {
        let Some(TokenKind::StringLit { value, .. }) = self.peek().map(|t| t.kind.clone()) else {
            return Err(self.unexpected());
        };
        self.advance();
        self.expect_tok(&TokenKind::RParen)?;
        Ok(value)
    }

    pub(super) fn skip_paren_contents(&mut self) -> Result<(), SqlError> {
        let mut depth = 1usize;
        while depth > 0 {
            match self.advance() {
                Some(Token {
                    kind: TokenKind::LParen,
                    ..
                }) => depth += 1,
                Some(Token {
                    kind: TokenKind::RParen,
                    ..
                }) => depth -= 1,
                Some(_) => {}
                None => return Err(self.syntax_err("Unclosed '(' in hint.")),
            }
        }
        Ok(())
    }

    pub(super) fn parse_order_by_list(&mut self) -> Result<Vec<OrderByExpr>, SqlError> {
        let mut items = Vec::new();
        loop {
            let expr = match self.parse_expr()? {
                Expr::Unary { op: UnaryOp::Plus, expr } if matches!(*expr, Expr::Int(_)) => *expr,
                expr => expr,
            };
            let asc = if self.eat_kw("DESC") {
                false
            } else {
                let _ = self.eat_kw("ASC");
                true
            };
            items.push(OrderByExpr { expr, asc });
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        Ok(items)
    }

    fn parse_output_item(&mut self) -> Result<SelectItem, SqlError> {
        let start = self.pos;
        if self.check_tok(&TokenKind::Star) {
            return Err(self.unexpected());
        }
        let item = self.parse_select_item()?;
        if let Some(token) = self.tokens[start..self.pos].iter()
            .find(|t| matches!(&t.kind, TokenKind::Ident(word) if word.eq_ignore_ascii_case("SELECT")) && t.lexeme.eq_ignore_ascii_case("SELECT"))
        {
            return Err(SqlError::new(10705, 15, 1, "Subqueries are not allowed in the OUTPUT clause.").with_line(token.span.line));
        }
        Ok(item)
    }

    pub(super) fn parse_output_clause(&mut self) -> Result<Option<OutputClause>, SqlError> {
        if !self.eat_kw("OUTPUT") {
            return Ok(None);
        }
        let mut items = Vec::new();
        loop {
            items.push(self.parse_output_item()?);
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        let into_table = if self.eat_kw("INTO") {
            let target = self.parse_object_name_or_var()?;
            let cols = if self.eat_tok(&TokenKind::LParen) {
                let c = self.parse_ident_list()?;
                self.expect_tok(&TokenKind::RParen)?;
                c
            } else {
                Vec::new()
            };
            Some((target, cols))
        } else {
            None
        };
        let mut client = Vec::new();
        if into_table.is_some() && self.eat_kw("OUTPUT") {
            loop {
                client.push(self.parse_output_item()?);
                if !self.eat_tok(&TokenKind::Comma) { break }
            }
        }
        Ok(Some(OutputClause { items, into_table, client }))
    }


}

// Each FROM list introduces its own namespace. A nested SELECT may shadow
// an outer alias, but a join and a comma share the same scope.
/// Joins are left-associative, so parentheses around the first one add nothing.
fn joined(factor: TableFactor) -> TableRef {
    match factor {
        TableFactor::Nested(inner) => *inner,
        factor => TableRef { factor, joins: Vec::new() },
    }
}

fn validate_exposed_names(refs: &[TableRef]) -> Result<(), SqlError> {
    let mut seen = std::collections::HashMap::new();
    for factor in refs.iter().flat_map(TableRef::relations) {
        let (name, explicit) = match factor {
            TableFactor::Table { alias: None, name, .. } => (name.table_name(), false),
            TableFactor::Table { alias: Some(a), .. }
            | TableFactor::TableFunction { alias: Some(a), .. }
            | TableFactor::Derived { alias: a, .. }
            | TableFactor::Values { alias: a, .. }
            | TableFactor::XmlNodes { alias: a, .. }
            | TableFactor::Pivot { alias: Some(a), .. }
            | TableFactor::Unpivot { alias: Some(a), .. } => (a.as_str(), true),
            _ => continue,
        };
        if let Some(previous) = seen.insert(name.name_key(), explicit) {
            let (number, message) = match (previous, explicit) {
                (true, true) => (1011, format!("The correlation name '{name}' is specified multiple times in a FROM clause.")),
                (false, false) => (1013, format!("The objects \"{name}\" and \"{name}\" in the FROM clause have the same exposed names. Use correlation names to distinguish them.")),
                _ => (1012, format!("The correlation name '{name}' has the same exposed name as table '{name}'.")),
            };
            return Err(SqlError::new(number, 16, 1, message));
        }
    }
    Ok(())
}

const XML_URI: &str = "http://www.w3.org/XML/1998/namespace";

fn check_xml_namespaces(all: &[(Option<String>, String)]) -> Result<(), SqlError> {
    for (at, (prefix, uri)) in all.iter().enumerate() {
        let Some(prefix) = prefix else { continue };
        if all[..at].iter().any(|(other, _)| other.as_ref() == Some(prefix)) {
            return Err(SqlError::new(6869, 16, 1, format!("Attempt to redefine namespace prefix '{prefix}'")));
        }
        if uri.is_empty() {
            return Err(SqlError::new(6874, 16, 1, "Empty URI is not allowed in WITH XMLNAMESPACES clause."));
        }
        if prefix == "xmlns" {
            return Err(SqlError::new(6871, 16, 1,
                "Prefix 'xmlns' used in WITH XMLNAMESPACES is reserved and cannot be used as a user-defined prefix."));
        }
        if (prefix == "xml") != (uri == XML_URI) {
            return Err(SqlError::new(6872, 16, 1, format!(
                "XML namespace prefix 'xml' can only be associated with the URI {XML_URI}. This URI cannot be used with other prefixes.")));
        }
    }
    Ok(())
}

/// FOR XML or FOR JSON after a UNION, INTERSECT or EXCEPT that is not a whole statement.
fn set_operation_error() -> SqlError {
    SqlError::new(1086, 15, 1, "The FOR XML and FOR JSON clauses are invalid in views, inline functions, derived tables, and subqueries \
        when they contain a set operator. To work around, wrap the SELECT containing a set operator using derived table or common table \
        expression or view and apply FOR XML or FOR JSON on top of it.")
}

fn document_error(json: bool, state: u8, statement: &str) -> SqlError {
    let (number, clause) = if json { (13602, "JSON") } else { (6819, "XML") };
    SqlError::new(number, 16, state, format!("The FOR {clause} clause is not allowed in a {statement} statement."))
}

/// A statement that reads rows takes no document, also not with TYPE.
pub(super) fn refuse_document(query: &SelectStmt, statement: &str) -> Result<(), SqlError> {
    if query.for_json.is_some() || query.for_xml.is_some() {
        return Err(document_error(query.for_json.is_some(), 1, statement));
    }
    Ok(())
}
