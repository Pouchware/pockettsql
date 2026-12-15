use pockettsql_types::{SqlError, SqlType};

use crate::ast::*;
use crate::lexer::{Token, TokenKind, tokenize, tokenize_with_options};

pub fn parse_batches(input: &str) -> Result<Vec<Batch>, SqlError> {
    parse_batches_with_options(input, true)
}

pub fn parse_batches_with_options(input: &str, quoted_identifier: bool) -> Result<Vec<Batch>, SqlError> {
    let tokens = tokenize_with_options(input, quoted_identifier)?;
    let mut p = Parser::new(input, tokens);
    p.parse_batches()
}

pub fn parse_batch(input: &str) -> Result<Batch, SqlError> {
    let tokens = tokenize(input)?;
    let mut p = Parser::new(input, tokens);
    let stmts = p.parse_stmt_list(false)?;
    Ok(Batch { statements: stmts })
}

type ParsedGroupBy = (Vec<Expr>, Option<Vec<Vec<Expr>>>);
type QueueActivationOpts = (Option<bool>, Option<ObjectName>, Option<i32>);

struct Parser<'a> {
    input: &'a str,
    tokens: Vec<Token>,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str, tokens: Vec<Token>) -> Self {
        Self {
            input,
            tokens,
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.tokens.len()
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_n(&self, n: usize) -> Option<&Token> {
        self.tokens.get(self.pos + n)
    }

    fn current_line(&self) -> i32 {
        self.peek()
            .map(|t| t.span.line)
            .or_else(|| self.tokens.last().map(|t| t.span.line))
            .unwrap_or(1)
    }

    fn slice_raw(&self, start_idx: usize, end_idx: usize) -> String {
        let start = self
            .tokens
            .get(start_idx)
            .map(|t| t.span.start)
            .unwrap_or(0);
        let end = if end_idx > start_idx {
            self.tokens
                .get(end_idx - 1)
                .map(|t| t.span.end)
                .unwrap_or(self.input.len())
        } else {
            start
        };
        self.input.get(start..end).unwrap_or("").to_string()
    }

    fn advance(&mut self) -> Option<&Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn syntax_err(&self, msg: impl Into<String>) -> SqlError {
        SqlError::syntax(msg, self.current_line())
    }

    fn unexpected(&self) -> SqlError {
        match self.peek() {
            Some(t) => {
                if is_reserved_tsql_keyword(&t.lexeme) {
                    SqlError::new(
                        156,
                        15,
                        1,
                        format!("Incorrect syntax near the keyword '{}'.", t.lexeme),
                    )
                    .with_line(t.span.line)
                } else {
                    SqlError::syntax(format!("Incorrect syntax near '{}'.", t.lexeme), t.span.line)
                }
            }
            None => {
                let last_lex = self.tokens.last().map(|t| t.lexeme.as_str()).unwrap_or("");
                SqlError::syntax(
                    format!("Incorrect syntax near '{last_lex}'."),
                    self.current_line(),
                )
            }
        }
    }

    fn check_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Token { kind: TokenKind::Ident(s), .. }) if s.eq_ignore_ascii_case(kw))
    }

    fn check_kw_at(&self, offset: usize, kw: &str) -> bool {
        matches!(self.peek_n(offset), Some(Token { kind: TokenKind::Ident(s), .. }) if s.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.check_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<(), SqlError> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    fn check_tok(&self, kind: &TokenKind) -> bool {
        self.peek().map(|t| &t.kind == kind).unwrap_or(false)
    }

    fn check_tok_at(&self, offset: usize, kind: &TokenKind) -> bool {
        self.peek_n(offset).map(|t| &t.kind == kind).unwrap_or(false)
    }

    fn eat_tok(&mut self, kind: &TokenKind) -> bool {
        if self.check_tok(kind) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_tok(&mut self, kind: &TokenKind) -> Result<(), SqlError> {
        if self.eat_tok(kind) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    fn skip_semicolons(&mut self) {
        while self.eat_tok(&TokenKind::Semicolon) {}
    }

    fn parse_batches(&mut self) -> Result<Vec<Batch>, SqlError> {
        let mut batches = Vec::new();
        loop {
            self.skip_semicolons();
            if self.is_eof() {
                break;
            }
            if self.check_kw("GO") {
                self.advance();
                if matches!(self.peek(), Some(Token { kind: TokenKind::IntLit(_), .. })) {
                    self.advance();
                }
                continue;
            }
            let before = self.pos;
            let stmts = self.parse_stmt_list(true)?;
            if stmts.is_empty() && self.pos == before && !self.is_eof() && !self.check_kw("GO") {
                return Err(self.unexpected());
            }
            if !stmts.is_empty() {
                batches.push(Batch { statements: stmts });
            }
            if self.check_kw("GO") {
                self.advance();
                if matches!(self.peek(), Some(Token { kind: TokenKind::IntLit(_), .. })) {
                    self.advance();
                }
            }
        }
        Ok(batches)
    }

    fn parse_stmt_list(&mut self, stop_on_go: bool) -> Result<Vec<Stmt>, SqlError> {
        let mut stmts = Vec::new();
        loop {
            self.skip_semicolons();
            if self.is_eof() {
                break;
            }
            if stop_on_go && self.check_kw("GO") {
                break;
            }
            if self.check_kw("END") && !self.check_kw_at(1, "CONVERSATION")
                || self.check_kw("CATCH")
                || self.check_kw("ELSE")
            {
                break;
            }
            let before = self.pos;
            stmts.push(self.parse_stmt()?);
            if self.pos == before {
                return Err(self.unexpected());
            }
        }
        Ok(stmts)
    }

    fn parse_stmt(&mut self) -> Result<Stmt, SqlError> {
        self.skip_semicolons();
        if self.is_eof() {
            return Err(self.unexpected());
        }

        if self.check_kw("WITH") {
            let (xml_namespaces, ctes) = {
                self.expect_kw("WITH")?;
                self.parse_with_prefix()?
            };
            if xml_namespaces.is_empty() {
                if self.check_kw("INSERT") {
                    let mut ins = self.parse_insert()?;
                    if let InsertSource::Select(ref mut sel) = ins.source {
                        let mut combined = ctes;
                        combined.append(&mut sel.ctes);
                        sel.ctes = combined;
                    }
                    return Ok(Stmt::Insert(ins));
                }
                if self.check_kw("UPDATE") {
                    let mut upd = self.parse_update()?;
                    upd.ctes = ctes;
                    return Ok(Stmt::Update(upd));
                }
                if self.check_kw("DELETE") {
                    let mut del = self.parse_delete()?;
                    del.ctes = ctes;
                    return Ok(Stmt::Delete(del));
                }
                if self.check_kw("SELECT") {
                    return self.parse_select_or_assign_with_ctes(ctes);
                }
            }
            return Ok(Stmt::Select(
                self.parse_select_with_ctes_and_ns(ctes, xml_namespaces)?,
            ));
        }
        if self.check_kw("SELECT") {
            return self.parse_select_or_assign_with_ctes(Vec::new());
        }
        if self.check_tok(&TokenKind::LParen) {
            return Ok(Stmt::Select(self.parse_select()?));
        }
        if self.check_kw("INSERT") {
            if self.check_kw_at(1, "BULK") {
                return self.parse_insert_bulk();
            }
            return Ok(Stmt::Insert(self.parse_insert()?));
        }
        if self.check_kw("UPDATE") {
            if self.check_kw_at(1, "STATISTICS") {
                return self.parse_update_statistics();
            }
            return Ok(Stmt::Update(self.parse_update()?));
        }
        if self.check_kw("DELETE") {
            return Ok(Stmt::Delete(self.parse_delete()?));
        }
        if self.check_kw("MERGE") {
            return Ok(Stmt::Merge(self.parse_merge()?));
        }
        if self.check_kw("CREATE") {
            return self.parse_create();
        }
        if self.check_kw("DROP") {
            return self.parse_drop();
        }
        if self.check_kw("ALTER") {
            return self.parse_alter();
        }
        if self.check_kw("USE") {
            self.advance();
            let name = self.parse_identifier()?;
            return Ok(Stmt::UseDatabase { name });
        }
        if self.check_kw("DECLARE") {
            return self.parse_declare();
        }
        if self.check_kw("SET") {
            return self.parse_set();
        }
        if self.check_kw("IF") {
            return self.parse_if();
        }
        if self.check_kw("WHILE") {
            return self.parse_while();
        }
        if self.eat_kw("BREAK") {
            return Ok(Stmt::Break);
        }
        if self.eat_kw("CONTINUE") {
            return Ok(Stmt::Continue);
        }
        if self.check_kw("BEGIN") {
            return self.parse_begin();
        }
        if self.check_kw("COMMIT") {
            return self.parse_commit();
        }
        if self.check_kw("ROLLBACK") {
            return self.parse_rollback();
        }
        if self.check_kw("SAVE") {
            return self.parse_save_tran();
        }
        if self.check_kw("GRANT") || self.check_kw("DENY") || self.check_kw("REVOKE") {
            return self.parse_permission_stmt();
        }
        if self.eat_kw("REVERT") {
            return Ok(Stmt::Revert);
        }
        if self.eat_kw("CHECKPOINT") {
            if !self.is_stmt_end() {
                let _ = self.parse_expr()?;
            }
            return Ok(Stmt::Checkpoint);
        }
        if self.check_kw("EXECUTE") && self.check_kw_at(1, "AS") {
            self.advance(); // EXECUTE
            self.advance(); // AS
            if self.eat_kw("CALLER") || self.eat_kw("SELF") || self.eat_kw("OWNER") {
                return Ok(Stmt::ExecuteAsUser(String::new()));
            }
            if self.eat_kw("LOGIN") {
                self.expect_tok(&TokenKind::Eq)?;
                let uname = self.parse_ident_or_string()?;
                return Ok(Stmt::ExecuteAsUser(uname));
            }
            self.expect_kw("USER")?;
            self.expect_tok(&TokenKind::Eq)?;
            let uname = self.parse_ident_or_string()?;
            return Ok(Stmt::ExecuteAsUser(uname));
        }
        if self.check_kw("EXEC") || self.check_kw("EXECUTE") {
            return Ok(Stmt::Exec(self.parse_exec()?));
        }
        if self.eat_kw("OPEN") {
            if self.eat_kw("SYMMETRIC") {
                self.expect_kw("KEY")?;
                let name = self.parse_identifier()?;
                self.expect_kw("DECRYPTION")?;
                self.expect_kw("BY")?;
                let mut decryptor_cert = None;
                let mut password = None;
                if self.eat_kw("CERTIFICATE") {
                    decryptor_cert = Some(self.parse_identifier()?);
                    if self.eat_kw("WITH") {
                        self.expect_kw("PASSWORD")?;
                        self.expect_tok(&TokenKind::Eq)?;
                        password = Some(self.parse_ident_or_string()?);
                    }
                } else if self.eat_kw("PASSWORD") {
                    self.expect_tok(&TokenKind::Eq)?;
                    password = Some(self.parse_ident_or_string()?);
                } else if self.eat_kw("ASYMMETRIC") || self.eat_kw("SYMMETRIC") {
                    self.expect_kw("KEY")?;
                    let _ = self.parse_identifier()?;
                    if self.eat_kw("WITH") {
                        self.expect_kw("PASSWORD")?;
                        self.expect_tok(&TokenKind::Eq)?;
                        password = Some(self.parse_ident_or_string()?);
                    }
                } else {
                    return Err(self.unexpected());
                }
                return Ok(Stmt::OpenSymmetricKey {
                    name,
                    decryptor_cert,
                    password,
                });
            }
            let (name, is_global, is_var) = self.parse_cursor_target()?;
            return Ok(Stmt::OpenCursor {
                name,
                is_global,
                is_var,
            });
        }
        if self.eat_kw("CLOSE") {
            if self.eat_kw("SYMMETRIC") {
                self.expect_kw("KEY")?;
                let name = self.parse_identifier()?;
                return Ok(Stmt::CloseSymmetricKey { name: Some(name) });
            }
            if self.eat_kw("ALL") {
                self.expect_kw("SYMMETRIC")?;
                self.expect_kw("KEYS")?;
                return Ok(Stmt::CloseSymmetricKey { name: None });
            }
            let (name, is_global, is_var) = self.parse_cursor_target()?;
            return Ok(Stmt::CloseCursor {
                name,
                is_global,
                is_var,
            });
        }
        if self.eat_kw("DEALLOCATE") {
            let (name, is_global, is_var) = self.parse_cursor_target()?;
            return Ok(Stmt::DeallocateCursor {
                name,
                is_global,
                is_var,
            });
        }
        if self.eat_kw("FETCH") {
            let orientation = if self.eat_kw("NEXT") {
                FetchOrientation::Next
            } else if self.eat_kw("PRIOR") {
                FetchOrientation::Prior
            } else if self.eat_kw("FIRST") {
                FetchOrientation::First
            } else if self.eat_kw("LAST") {
                FetchOrientation::Last
            } else if self.eat_kw("ABSOLUTE") {
                FetchOrientation::Absolute(Box::new(self.parse_expr()?))
            } else if self.eat_kw("RELATIVE") {
                FetchOrientation::Relative(Box::new(self.parse_expr()?))
            } else {
                FetchOrientation::Next
            };
            let _ = self.eat_kw("FROM");
            let (name, is_global, is_var) = self.parse_cursor_target()?;
            let mut into_vars = Vec::new();
            if self.eat_kw("INTO") {
                loop {
                    match self.advance() {
                        Some(Token {
                            kind: TokenKind::Var(v),
                            ..
                        }) => into_vars.push(v.clone()),
                        _ => return Err(self.unexpected()),
                    }
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            return Ok(Stmt::FetchCursor {
                orientation,
                name,
                is_global,
                is_var,
                into_vars,
            });
        }
        if self.eat_kw("BACKUP") {
            let is_log = if self.eat_kw("LOG") {
                true
            } else {
                self.expect_kw("DATABASE")?;
                false
            };
            let name = self.parse_identifier()?;
            self.expect_kw("TO")?;
            self.expect_kw("DISK")?;
            self.expect_tok(&TokenKind::Eq)?;
            let disk_path = match self.advance() {
                Some(Token {
                    kind: TokenKind::StringLit { value, .. },
                    ..
                }) => value.clone(),
                _ => return Err(self.unexpected()),
            };
            while self.eat_kw("WITH") || self.eat_tok(&TokenKind::Comma) {
                while !self.is_stmt_end() && !self.is_eof() {
                    self.advance();
                }
            }
            return Ok(if is_log {
                Stmt::BackupLog { name, disk_path }
            } else {
                Stmt::BackupDatabase { name, disk_path }
            });
        }
        if self.eat_kw("RESTORE") {
            let is_log = if self.eat_kw("LOG") {
                true
            } else {
                self.expect_kw("DATABASE")?;
                false
            };
            let name = self.parse_identifier()?;
            let disk_path = if self.eat_kw("FROM") {
                self.expect_kw("DISK")?;
                self.expect_tok(&TokenKind::Eq)?;
                match self.advance() {
                    Some(Token {
                        kind: TokenKind::StringLit { value, .. },
                        ..
                    }) => value.clone(),
                    _ => return Err(self.unexpected()),
                }
            } else {
                String::new()
            };
            let mut replace = false;
            let mut stop_at = None;
            let mut recovery = true;
            if self.eat_kw("WITH") {
                while !self.is_stmt_end() && !self.is_eof() {
                    if self.eat_kw("REPLACE") {
                        replace = true;
                        let _ = self.eat_tok(&TokenKind::Comma);
                        continue;
                    }
                    if self.eat_kw("NORECOVERY") {
                        recovery = false;
                        let _ = self.eat_tok(&TokenKind::Comma);
                        continue;
                    }
                    if self.eat_kw("RECOVERY") {
                        recovery = true;
                        let _ = self.eat_tok(&TokenKind::Comma);
                        continue;
                    }
                    if self.eat_kw("STOPAT") {
                        self.expect_tok(&TokenKind::Eq)?;
                        let val = match self.advance() {
                            Some(Token {
                                kind: TokenKind::StringLit { value, .. },
                                ..
                            }) => value.clone(),
                            _ => return Err(self.unexpected()),
                        };
                        stop_at = Some(val);
                        let _ = self.eat_tok(&TokenKind::Comma);
                        continue;
                    }
                    self.advance();
                }
            }
            return Ok(if is_log {
                Stmt::RestoreLog {
                    name,
                    disk_path,
                    stop_at,
                    recovery,
                }
            } else {
                Stmt::RestoreDatabase {
                    name,
                    disk_path,
                    replace,
                    stop_at,
                    recovery,
                }
            });
        }
        if self.eat_kw("RETURN") {
            let expr = if self.is_stmt_end() {
                None
            } else {
                Some(self.parse_expr()?)
            };
            return Ok(Stmt::Return(expr));
        }
        if self.eat_kw("PRINT") {
            return Ok(Stmt::Print(self.parse_expr()?));
        }
        if self.eat_kw("THROW") {
            if self.is_stmt_end() {
                return Ok(Stmt::Throw(None));
            }
            let num = self.parse_expr()?;
            self.expect_tok(&TokenKind::Comma)?;
            let msg = self.parse_expr()?;
            self.expect_tok(&TokenKind::Comma)?;
            let state = self.parse_expr()?;
            return Ok(Stmt::Throw(Some((num, msg, state))));
        }
        if self.eat_kw("RAISERROR") {
            self.expect_tok(&TokenKind::LParen)?;
            let message = self.parse_expr()?;
            self.expect_tok(&TokenKind::Comma)?;
            let severity = self.parse_expr()?;
            self.expect_tok(&TokenKind::Comma)?;
            let state = self.parse_expr()?;
            let mut args = Vec::new();
            while self.eat_tok(&TokenKind::Comma) {
                args.push(self.parse_expr()?);
            }
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(Stmt::RaisError {
                message,
                severity,
                state,
                args,
            });
        }
        if self.eat_kw("TRUNCATE") {
            self.expect_kw("TABLE")?;
            let name = self.parse_object_name()?;
            return Ok(Stmt::TruncateTable { name });
        }
        if (self.check_kw("ENABLE") || self.check_kw("DISABLE")) && self.check_kw_at(1, "TRIGGER") {
            let enable = self.eat_kw("ENABLE");
            if !enable {
                self.advance();
            }
            self.expect_kw("TRIGGER")?;
            let triggers = if self.eat_kw("ALL") {
                None
            } else {
                let mut list = vec![self.parse_object_name()?];
                while self.eat_tok(&TokenKind::Comma) {
                    list.push(self.parse_object_name()?);
                }
                Some(list)
            };
            self.expect_kw("ON")?;
            let scope = self.parse_trigger_scope()?;
            return Ok(Stmt::ToggleTrigger {
                enable,
                triggers,
                scope,
            });
        }
        if self.eat_kw("DBCC") {
            return self.parse_dbcc();
        }
        if self.eat_kw("GOTO") {
            let label = self.parse_identifier()?;
            return Ok(Stmt::Goto(label));
        }
        if self.eat_kw("WAITFOR") {
            if self.eat_kw("DELAY") {
                let expr = self.parse_expr()?;
                return Ok(Stmt::WaitForDelay(expr));
            }
            if self.eat_kw("TIME") {
                let expr = self.parse_expr()?;
                return Ok(Stmt::WaitForTime(expr));
            }
            if self.eat_tok(&TokenKind::LParen) {
                let mut stmt = self.parse_receive()?;
                self.expect_tok(&TokenKind::RParen)?;
                if self.eat_tok(&TokenKind::Comma) && self.eat_kw("TIMEOUT") {
                    let t_expr = self.parse_expr()?;
                    if let Stmt::ReceiveFromQueue { ref mut timeout_ms, .. } = stmt {
                        *timeout_ms = Some(t_expr);
                    }
                }
                return Ok(stmt);
            }
            return Err(self.unexpected());
        }
        if self.check_kw("BULK") && self.check_kw_at(1, "INSERT") {
            return self.parse_bulk_insert();
        }
        if self.eat_kw("SEND") {
            self.expect_kw("ON")?;
            self.expect_kw("CONVERSATION")?;
            let handle = self.parse_expr()?;
            let message_type = if self.eat_kw("MESSAGE") {
                self.expect_kw("TYPE")?;
                Some(self.parse_ident_or_string()?)
            } else {
                None
            };
            let body = if self.eat_tok(&TokenKind::LParen) {
                let b = self.parse_expr()?;
                self.expect_tok(&TokenKind::RParen)?;
                Some(b)
            } else {
                None
            };
            return Ok(Stmt::SendOnConversation {
                handle,
                message_type,
                body,
            });
        }
        if self.check_kw("RECEIVE") {
            return self.parse_receive();
        }
        if self.check_kw("END") && self.check_kw_at(1, "CONVERSATION") {
            self.advance(); // END
            self.advance(); // CONVERSATION
            let handle = self.parse_expr()?;
            return Ok(Stmt::EndConversation { handle });
        }
        if matches!(
            self.peek(),
            Some(Token {
                kind: TokenKind::Ident(_) | TokenKind::BracketIdent(_),
                ..
            })
        ) && matches!(
            self.peek_n(1),
            Some(Token {
                kind: TokenKind::Colon,
                ..
            })
        )
        {
            let label = self.parse_identifier()?;
            self.advance(); // consume ':'
            return Ok(Stmt::Label(label));
        }

        if let Some(Token {
            kind:
                TokenKind::Ident(s)
                | TokenKind::BracketIdent(s)
                | TokenKind::QuotedIdent(s),
            ..
        }) = self.peek().cloned()
        {
            let up = s.to_ascii_uppercase();
            let is_reserved_non_proc = is_stmt_start_kw(&up)
                || matches!(
                    up.as_str(),
                    "END"
                        | "ELSE"
                        | "CATCH"
                        | "WHEN"
                        | "THEN"
                        | "GO"
                        | "FROM"
                        | "WHERE"
                        | "GROUP"
                        | "ORDER"
                        | "HAVING"
                        | "UNION"
                        | "INTERSECT"
                        | "EXCEPT"
                        | "JOIN"
                        | "INNER"
                        | "LEFT"
                        | "RIGHT"
                        | "FULL"
                        | "CROSS"
                        | "ON"
                        | "AS"
                        | "AND"
                        | "OR"
                        | "NOT"
                        | "NULL"
                        | "INTO"
                        | "VALUES"
                        | "OUTPUT"
                );
            if !is_reserved_non_proc {
                let saved = self.pos;
                if let Ok(exec_stmt) = self.parse_exec_body(true)
                    && self.is_stmt_end()
                {
                    return Ok(Stmt::Exec(exec_stmt));
                }
                self.pos = saved;
            }
        }

        Err(self.unexpected())
    }

    fn is_standalone_go(&self) -> bool {
        let Some(cur) = self.peek() else {
            return false;
        };
        if !matches!(&cur.kind, TokenKind::Ident(s) if s.eq_ignore_ascii_case("GO")) {
            return false;
        }
        let line_start = self.pos == 0 || self.tokens[self.pos - 1].span.line < cur.span.line;
        if !line_start {
            return false;
        }
        let after_idx = if matches!(
            self.peek_n(1),
            Some(Token {
                kind: TokenKind::IntLit(_),
                span,
                ..
            }) if span.line == cur.span.line
        ) {
            2
        } else {
            1
        };
        match self.peek_n(after_idx) {
            None => true,
            Some(next) => next.span.line > cur.span.line || matches!(next.kind, TokenKind::Semicolon),
        }
    }

    fn is_block_begin(&self) -> bool {
        self.check_kw("BEGIN")
            && !self.check_kw_at(1, "TRAN")
            && !self.check_kw_at(1, "TRANSACTION")
            && !self.check_kw_at(1, "TRY")
            && !self.check_kw_at(1, "DIALOG")
    }

    fn skip_module_with_options(&mut self) {
        if !self.eat_kw("WITH") {
            return;
        }
        while !self.is_eof() {
            if self.eat_kw("EXECUTE") {
                if self.eat_kw("AS") && !self.is_eof() {
                    self.advance(); // CALLER | SELF | OWNER | 'user' | N'user'
                }
            } else if self.eat_kw("RETURNS") {
                if self.eat_kw("NULL") && self.eat_kw("ON") && self.eat_kw("NULL") {
                    let _ = self.eat_kw("INPUT");
                }
            } else if self.eat_kw("CALLED") {
                if self.eat_kw("ON") && self.eat_kw("NULL") {
                    let _ = self.eat_kw("INPUT");
                }
            } else if self.eat_kw("INLINE") {
                if self.eat_tok(&TokenKind::Eq) && !self.is_eof() {
                    self.advance();
                }
            } else if self.eat_kw("RECOMPILE")
                || self.eat_kw("ENCRYPTION")
                || self.eat_kw("SCHEMABINDING")
                || self.eat_kw("NATIVE_COMPILATION")
            {
            } else {
                break;
            }
            if !self.eat_tok(&TokenKind::Comma) {
                break;
            }
        }
    }

    fn is_stmt_end(&self) -> bool {
        if self.is_eof()
            || self.check_tok(&TokenKind::Semicolon)
            || self.check_kw("GO")
            || (self.check_kw("END") && !self.check_kw_at(1, "CONVERSATION"))
            || self.check_kw("ELSE")
            || self.check_kw("CATCH")
        {
            return true;
        }
        if (self.check_kw("ENABLE") || self.check_kw("DISABLE")) && self.check_kw_at(1, "TRIGGER")
        {
            return true;
        }
        matches!(
            self.peek(),
            Some(Token { kind: TokenKind::Ident(s), .. }) if is_stmt_start_kw(s)
        )
    }

    fn parse_identifier(&mut self) -> Result<String, SqlError> {
        match self.advance() {
            Some(Token {
                kind:
                    TokenKind::Ident(s)
                    | TokenKind::BracketIdent(s)
                    | TokenKind::QuotedIdent(s)
                    | TokenKind::TempTable(s)
                    | TokenKind::GlobalTempTable(s),
                ..
            }) => Ok(s.clone()),
            _ => Err(self.unexpected()),
        }
    }

    fn parse_object_name_or_var(&mut self) -> Result<ObjectName, SqlError> {
        if let Some(Token {
            kind: TokenKind::Var(v),
            ..
        }) = self.peek().cloned()
        {
            self.advance();
            return Ok(ObjectName::single(format!("@{v}")));
        }
        self.parse_object_name()
    }

    fn parse_object_name(&mut self) -> Result<ObjectName, SqlError> {
        while self.eat_tok(&TokenKind::Dot) {}
        let mut parts = vec![self.parse_identifier()?];
        while self.eat_tok(&TokenKind::Dot) {
            if self.check_tok(&TokenKind::Dot) {
                // `db..Table` omits schema -> treat missing middle part as "dbo"
                parts.push("dbo".to_string());
                self.advance();
                parts.push(self.parse_identifier()?);
            } else {
                parts.push(self.parse_identifier()?);
            }
        }
        Ok(ObjectName { parts })
    }

    fn parse_sql_type(&mut self) -> Result<SqlType, SqlError> {
        self.parse_sql_type_with_default_len(1)
    }

    fn parse_sql_type_or_alias(&mut self) -> Result<SqlType, SqlError> {
        self.parse_sql_type_or_alias_with_default_len(1)
    }

    fn parse_sql_type_or_alias_with_default_len(
        &mut self,
        default_len: u16,
    ) -> Result<SqlType, SqlError> {
        if self.check_tok_at(1, &TokenKind::Dot) && !self.check_kw("SYS") {
            let obj = self.parse_object_name()?;
            return Ok(SqlType::UserDefined(obj.display()));
        }
        let saved = self.pos;
        match self.parse_sql_type_with_default_len(default_len) {
            Ok(ty) => Ok(ty),
            Err(orig_err) => {
                self.pos = saved;
                if let Ok(obj) = self.parse_object_name()
                    && !self.check_tok(&TokenKind::LParen)
                {
                    return Ok(SqlType::UserDefined(obj.display()));
                }
                self.pos = saved;
                Err(orig_err)
            }
        }
    }

    fn parse_sql_type_with_default_len(&mut self, default_len: u16) -> Result<SqlType, SqlError> {
        let mut name = self.parse_identifier()?;
        if name.eq_ignore_ascii_case("SYS") && self.eat_tok(&TokenKind::Dot) {
            name = self.parse_identifier()?;
        }
        let mut upper = name.to_ascii_uppercase();
        if upper == "DOUBLE" {
            let _ = self.eat_kw("PRECISION");
            upper = "FLOAT".to_string();
        } else if upper == "DEC" {
            upper = "DECIMAL".to_string();
        } else if upper == "NATIONAL" {
            let next = self.parse_identifier()?.to_ascii_uppercase();
            if next == "CHARACTER" || next == "CHAR" {
                upper = if self.eat_kw("VARYING") {
                    "NVARCHAR".to_string()
                } else {
                    "NCHAR".to_string()
                };
            } else if next == "TEXT" {
                upper = "NTEXT".to_string();
            } else {
                return Err(self.syntax_err(format!("Unsupported type 'NATIONAL {next}'.")));
            }
        } else if (upper == "CHARACTER" || upper == "CHAR") && self.eat_kw("VARYING") {
            upper = "VARCHAR".to_string();
        } else if upper == "CHARACTER" {
            upper = "CHAR".to_string();
        } else if upper == "BINARY" && self.eat_kw("VARYING") {
            upper = "VARBINARY".to_string();
        }

        if self.eat_tok(&TokenKind::LParen) {
            let ty = match upper.as_str() {
                "DECIMAL" | "NUMERIC" => {
                    let p = self.parse_u8()?;
                    let s = if self.eat_tok(&TokenKind::Comma) {
                        self.parse_u8()?
                    } else {
                        0
                    };
                    SqlType::Decimal {
                        precision: p,
                        scale: s,
                    }
                }
                "CHAR" => SqlType::Char(self.parse_bounded_len("char", 8000)?),
                "VARCHAR" => {
                    if self.eat_kw("MAX") {
                        SqlType::VarChar(None)
                    } else {
                        SqlType::VarChar(Some(self.parse_bounded_len("varchar", 8000)?))
                    }
                }
                "NCHAR" => SqlType::NChar(self.parse_bounded_len("nchar", 4000)?),
                "NVARCHAR" => {
                    if self.eat_kw("MAX") {
                        SqlType::NVarChar(None)
                    } else {
                        SqlType::NVarChar(Some(self.parse_bounded_len("nvarchar", 4000)?))
                    }
                }
                "BINARY" => SqlType::Binary(self.parse_bounded_len("binary", 8000)?),
                "VARBINARY" => {
                    if self.eat_kw("MAX") {
                        SqlType::VarBinary(None)
                    } else {
                        SqlType::VarBinary(Some(self.parse_bounded_len("varbinary", 8000)?))
                    }
                }
                "TIME" => SqlType::Time(self.parse_u8()?),
                "DATETIME2" => SqlType::DateTime2(self.parse_u8()?),
                "DATETIMEOFFSET" => SqlType::DateTimeOffset(self.parse_u8()?),
                "FLOAT" => {
                    let _bits = self.parse_u16()?;
                    SqlType::Float
                }
                "VECTOR" => {
                    let dims = self.parse_u16()?;
                    if dims == 0 || dims > 1998 {
                        return Err(self.syntax_err("VECTOR dimensions must be between 1 and 1998."));
                    }
                    SqlType::Vector(dims)
                }
                "XML" => {
                    let _ = self.eat_kw("CONTENT") || self.eat_kw("DOCUMENT");
                    let _schema = self.parse_object_name()?;
                    SqlType::Xml
                }
                _ => return Err(self.syntax_err(format!("Unsupported type '{name}'."))),
            };
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(ty);
        }

        Ok(match upper.as_str() {
            "BIT" => SqlType::Bit,
            "TINYINT" => SqlType::TinyInt,
            "SMALLINT" => SqlType::SmallInt,
            "INT" | "INTEGER" => SqlType::Int,
            "BIGINT" => SqlType::BigInt,
            "REAL" => SqlType::Real,
            "FLOAT" => SqlType::Float,
            "DECIMAL" | "NUMERIC" => SqlType::Decimal {
                precision: 18,
                scale: 0,
            },
            "MONEY" => SqlType::Money,
            "SMALLMONEY" => SqlType::SmallMoney,
            "CHAR" => SqlType::Char(default_len),
            "VARCHAR" => SqlType::VarChar(Some(default_len)),
            "TEXT" => SqlType::VarChar(None),
            "NCHAR" => SqlType::NChar(default_len),
            "NVARCHAR" => SqlType::NVarChar(Some(default_len)),
            "NTEXT" => SqlType::NVarChar(None),
            "XML" => SqlType::Xml,
            "JSON" => SqlType::Json,
            "HIERARCHYID" => SqlType::HierarchyId,
            "SQL_VARIANT" => SqlType::SqlVariant,
            "GEOMETRY" => SqlType::Geometry,
            "GEOGRAPHY" => SqlType::Geography,
            "BINARY" => SqlType::Binary(default_len),
            "VARBINARY" => {
                if default_len == 1 {
                    SqlType::VarBinary(None)
                } else {
                    SqlType::VarBinary(Some(default_len))
                }
            }
            "IMAGE" => SqlType::VarBinary(None),
            "UNIQUEIDENTIFIER" => SqlType::UniqueIdentifier,
            "DATE" => SqlType::Date,
            "TIME" => SqlType::Time(7),
            "DATETIME" => SqlType::DateTime,
            "SMALLDATETIME" => SqlType::SmallDateTime,
            "DATETIME2" => SqlType::DateTime2(7),
            "DATETIMEOFFSET" => SqlType::DateTimeOffset(7),
            "ROWVERSION" | "TIMESTAMP" => SqlType::RowVersion,
            "SYSNAME" => SqlType::NVarChar(Some(128)),
            _ => return Err(self.syntax_err(format!("Unknown data type '{name}'."))),
        })
    }

    fn parse_u8(&mut self) -> Result<u8, SqlError> {
        match self.advance() {
            Some(Token {
                kind: TokenKind::IntLit(s),
                span,
                ..
            }) => s
                .parse::<u8>()
                .map_err(|_| SqlError::syntax("Invalid numeric length/scale.", span.line)),
            _ => Err(self.unexpected()),
        }
    }

    fn parse_bounded_len(&mut self, ty_name: &str, max_len: u64) -> Result<u16, SqlError> {
        match self.advance() {
            Some(Token {
                kind: TokenKind::IntLit(s),
                ..
            }) => {
                let n = s.parse::<u64>().unwrap_or(u64::MAX);
                if n == 0 || n > max_len {
                    return Err(SqlError::new(
                        131,
                        15,
                        2,
                        format!(
                            "The size ({n}) given to the type '{ty_name}' exceeds the maximum allowed for any data type ({max_len})."
                        ),
                    ));
                }
                Ok(n as u16)
            }
            _ => Err(self.unexpected()),
        }
    }

    fn parse_u16(&mut self) -> Result<u16, SqlError> {
        match self.advance() {
            Some(Token {
                kind: TokenKind::IntLit(s),
                span,
                ..
            }) => s
                .parse::<u16>()
                .map_err(|_| SqlError::syntax("Invalid numeric length.", span.line)),
            _ => Err(self.unexpected()),
        }
    }

    fn parse_i64_lit(&mut self) -> Result<i64, SqlError> {
        let neg = self.eat_tok(&TokenKind::Minus);
        match self.advance() {
            Some(Token {
                kind: TokenKind::IntLit(s),
                span,
                ..
            }) => {
                if neg && s == "9223372036854775808" {
                    return Ok(i64::MIN);
                }
                let v = s
                    .parse::<i64>()
                    .map_err(|_| SqlError::syntax("Invalid integer literal.", span.line))?;
                Ok(if neg { -v } else { v })
            }
            _ => Err(self.unexpected()),
        }
    }

    // ---- Statements ----

    fn parse_select_or_assign_with_ctes(&mut self, ctes: Vec<Cte>) -> Result<Stmt, SqlError> {
        let saved_pos = self.pos;
        if self.eat_kw("SELECT") {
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
                    kind:
                        TokenKind::Eq
                        | TokenKind::PlusEq
                        | TokenKind::MinusEq
                        | TokenKind::StarEq
                        | TokenKind::SlashEq
                        | TokenKind::PercentEq,
                    ..
                })
            ) {
                let mut assignments = Vec::new();
                loop {
                    let var_name = match self.advance() {
                        Some(Token {
                            kind: TokenKind::Var(v),
                            ..
                        }) => v.clone(),
                        _ => return Err(self.unexpected()),
                    };
                    let op = self.parse_assign_op()?;
                    let expr = self.parse_expr()?;
                    assignments.push((var_name, op, expr));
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
                let (offset, fetch) = if self.eat_kw("OFFSET") {
                    let off = self.parse_expr()?;
                    if !self.eat_kw("ROW") {
                        self.expect_kw("ROWS")?;
                    }
                    let fet = if self.eat_kw("FETCH") {
                        if !self.eat_kw("NEXT") {
                            self.expect_kw("FIRST")?;
                        }
                        let f = self.parse_expr()?;
                        if !self.eat_kw("ROW") {
                            self.expect_kw("ROWS")?;
                        }
                        self.expect_kw("ONLY")?;
                        Some(f)
                    } else {
                        None
                    };
                    (Some(off), fet)
                } else {
                    (None, None)
                };
                if self.check_kw("UNION") || self.check_kw("INTERSECT") || self.check_kw("EXCEPT") {
                    return Err(SqlError::new(
                        10734,
                        15,
                        1,
                        "Variable assignment is not allowed in a statement containing a top level UNION, INTERSECT or EXCEPT operator.",
                    ));
                }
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
                }));
            }
        }
        self.pos = saved_pos;
        Ok(Stmt::Select(self.parse_select_with_ctes(ctes)?))
    }

    fn parse_assign_op(&mut self) -> Result<AssignOp, SqlError> {
        let op = match self.advance().map(|t| &t.kind) {
            Some(TokenKind::Eq) => AssignOp::Assign,
            Some(TokenKind::PlusEq) => AssignOp::AddAssign,
            Some(TokenKind::MinusEq) => AssignOp::SubAssign,
            Some(TokenKind::StarEq) => AssignOp::MulAssign,
            Some(TokenKind::SlashEq) => AssignOp::DivAssign,
            Some(TokenKind::PercentEq) => AssignOp::ModAssign,
            _ => return Err(self.unexpected()),
        };
        Ok(op)
    }

    fn parse_select(&mut self) -> Result<SelectStmt, SqlError> {
        let (xml_namespaces, ctes) = if self.eat_kw("WITH") {
            self.parse_with_prefix()?
        } else {
            (Vec::new(), Vec::new())
        };
        self.parse_select_with_ctes_and_ns(ctes, xml_namespaces)
    }

    fn parse_select_with_ctes(&mut self, ctes: Vec<Cte>) -> Result<SelectStmt, SqlError> {
        self.parse_select_with_ctes_and_ns(ctes, Vec::new())
    }

    fn parse_select_with_ctes_and_ns(
        &mut self,
        ctes: Vec<Cte>,
        xml_namespaces: Vec<(Option<String>, String)>,
    ) -> Result<SelectStmt, SqlError> {

        let body = self.parse_set_expr()?;
        let order_by = if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            self.parse_order_by_list()?
        } else {
            Vec::new()
        };

        let (offset, fetch) = if self.eat_kw("OFFSET") {
            let off = self.parse_expr()?;
            if !self.eat_kw("ROW") {
                self.expect_kw("ROWS")?;
            }
            let fet = if self.eat_kw("FETCH") {
                if !self.eat_kw("NEXT") {
                    self.expect_kw("FIRST")?;
                }
                let f = self.parse_expr()?;
                if !self.eat_kw("ROW") {
                    self.expect_kw("ROWS")?;
                }
                self.expect_kw("ONLY")?;
                Some(f)
            } else {
                None
            };
            (Some(off), fet)
        } else {
            (None, None)
        };

        let mut for_json = None;
        let mut for_xml = None;
        if self.check_kw("FOR") && (self.check_kw_at(1, "JSON") || self.check_kw_at(1, "XML")) {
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
                            if let Expr::String { value, .. } = self.parse_expr()? {
                                root = Some(value);
                            }
                            self.expect_tok(&TokenKind::RParen)?;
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
                        let s = if !self.check_tok(&TokenKind::RParen)
                            && let Expr::String { value, .. } = self.parse_expr()?
                        {
                            Some(value)
                        } else {
                            None
                        };
                        self.expect_tok(&TokenKind::RParen)?;
                        s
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
                        let s = if !self.check_tok(&TokenKind::RParen)
                            && let Expr::String { value, .. } = self.parse_expr()?
                        {
                            Some(value)
                        } else {
                            None
                        };
                        self.expect_tok(&TokenKind::RParen)?;
                        s
                    } else {
                        None
                    };
                    ForXmlMode::Path(row_name)
                };
                let mut root = None;
                let mut elements = false;
                let mut elements_xsinil = false;
                let mut type_directive = false;
                while self.eat_tok(&TokenKind::Comma) {
                    if self.eat_kw("TYPE") {
                        type_directive = true;
                    } else if self.eat_kw("ELEMENTS") {
                        elements = true;
                        if self.eat_kw("XSINIL") {
                            elements_xsinil = true;
                        }
                    } else if self.eat_kw("ROOT") {
                        if self.eat_tok(&TokenKind::LParen) {
                            if !self.check_tok(&TokenKind::RParen)
                                && let Expr::String { value, .. } = self.parse_expr()?
                            {
                                root = Some(value);
                            }
                            self.expect_tok(&TokenKind::RParen)?;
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
                });
            } else {
                return Err(self.unexpected());
            }
        }

        let mut query_hints = QueryHints::default();
        let max_recursion = if self.eat_kw("OPTION") {
            self.expect_tok(&TokenKind::LParen)?;
            let mut max_rec = None;
            while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                if self.eat_kw("MAXRECURSION") {
                    if let Some(Token {
                        kind: TokenKind::IntLit(s),
                        ..
                    }) = self.peek().cloned()
                    {
                        self.advance();
                        max_rec = s.parse::<u32>().ok();
                    }
                } else if self.eat_kw("MAXDOP") {
                    if let Some(Token {
                        kind: TokenKind::IntLit(s),
                        ..
                    }) = self.peek().cloned()
                    {
                        self.advance();
                        query_hints.maxdop = s.parse::<u32>().ok();
                    }
                } else if self.check_kw("FORCE") && self.check_kw_at(1, "ORDER") {
                    self.advance();
                    self.advance();
                    query_hints.force_order = true;
                } else if self.check_kw("HASH") && self.check_kw_at(1, "JOIN") {
                    self.advance();
                    self.advance();
                    query_hints.join_hint = Some(JoinHint::Hash);
                } else if self.check_kw("MERGE") && self.check_kw_at(1, "JOIN") {
                    self.advance();
                    self.advance();
                    query_hints.join_hint = Some(JoinHint::Merge);
                } else if self.check_kw("LOOP") && self.check_kw_at(1, "JOIN") {
                    self.advance();
                    self.advance();
                    query_hints.join_hint = Some(JoinHint::Loop);
                } else {
                    self.advance();
                }
                let _ = self.eat_tok(&TokenKind::Comma);
            }
            self.expect_tok(&TokenKind::RParen)?;
            max_rec
        } else {
            None
        };

        Ok(SelectStmt {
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
        })
    }

    #[allow(clippy::type_complexity)]
    fn parse_with_prefix(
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
            if self.eat_tok(&TokenKind::Comma) {
                ctes = self.parse_cte_list()?;
            }
        } else {
            ctes = self.parse_cte_list()?;
        }
        Ok((xml_ns, ctes))
    }

    fn parse_cte_list(&mut self) -> Result<Vec<Cte>, SqlError> {
        let mut ctes = Vec::new();
        loop {
            let name = self.parse_identifier()?;
            let columns = if self.eat_tok(&TokenKind::LParen) {
                let cols = self.parse_ident_list()?;
                self.expect_tok(&TokenKind::RParen)?;
                cols
            } else {
                Vec::new()
            };
            self.expect_kw("AS")?;
            self.expect_tok(&TokenKind::LParen)?;
            let query = Box::new(self.parse_select()?);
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

    fn parse_set_expr(&mut self) -> Result<SetExpr, SqlError> {
        let mut left = self.parse_set_factor()?;
        loop {
            let op = if self.eat_kw("UNION") {
                SetOp::Union
            } else if self.eat_kw("INTERSECT") {
                SetOp::Intersect
            } else if self.eat_kw("EXCEPT") {
                SetOp::Except
            } else {
                break;
            };
            let all = self.eat_kw("ALL");
            let right = self.parse_set_factor()?;
            left = SetExpr::SetOp {
                op,
                all,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_set_factor(&mut self) -> Result<SetExpr, SqlError> {
        if self.eat_tok(&TokenKind::LParen) {
            let inner = self.parse_select()?;
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(SetExpr::Parenthesized(Box::new(inner)));
        }
        Ok(SetExpr::Query(self.parse_query_spec()?))
    }

    fn parse_top_clause(&mut self) -> Result<Option<TopClause>, SqlError> {
        if !self.eat_kw("TOP") {
            return Ok(None);
        }
        let expr = if self.eat_tok(&TokenKind::LParen) {
            let e = if self.check_kw("SELECT") || self.check_kw("WITH") {
                Expr::Subquery(Box::new(self.parse_select()?))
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

    fn parse_query_spec(&mut self) -> Result<QuerySpec, SqlError> {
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
                    | TokenKind::PercentEq,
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
            Some(self.parse_expr()?)
        } else {
            None
        };

        let (group_by, group_by_sets) = if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            self.parse_group_by()?
        } else {
            (Vec::new(), None)
        };

        let having = if self.eat_kw("HAVING") {
            Some(self.parse_expr()?)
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

        Ok(QuerySpec {
            distinct,
            top,
            projection,
            into,
            from,
            where_clause,
            group_by,
            group_by_sets,
            having,
            window_defs,
        })
    }

    fn parse_group_by(&mut self) -> Result<ParsedGroupBy, SqlError> {
        if self.eat_kw("ROLLUP") {
            self.expect_tok(&TokenKind::LParen)?;
            let items = self.parse_expr_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            let mut sets = Vec::with_capacity(items.len() + 1);
            for len in (0..=items.len()).rev() {
                sets.push(items[..len].to_vec());
            }
            return Ok((items, Some(sets)));
        }
        if self.eat_kw("CUBE") {
            self.expect_tok(&TokenKind::LParen)?;
            let items = self.parse_expr_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            let n = items.len().min(6);
            let mut sets = Vec::new();
            for mask in (0..(1usize << n)).rev() {
                let mut subset = Vec::new();
                for (i, item) in items[..n].iter().enumerate() {
                    if (mask & (1 << i)) != 0 {
                        subset.push(item.clone());
                    }
                }
                sets.push(subset);
            }
            sets.sort_by_key(|s| std::cmp::Reverse(s.len()));
            return Ok((items, Some(sets)));
        }
        if self.eat_kw("GROUPING") && self.eat_kw("SETS") {
            self.expect_tok(&TokenKind::LParen)?;
            let mut sets = Vec::new();
            let mut all_exprs = Vec::new();
            loop {
                if self.eat_tok(&TokenKind::LParen) {
                    if self.eat_tok(&TokenKind::RParen) {
                        sets.push(Vec::new());
                    } else {
                        let subset = self.parse_expr_list()?;
                        self.expect_tok(&TokenKind::RParen)?;
                        for e in &subset {
                            if !all_exprs.contains(e) {
                                all_exprs.push(e.clone());
                            }
                        }
                        sets.push(subset);
                    }
                } else {
                    let e = self.parse_expr()?;
                    if !all_exprs.contains(&e) {
                        all_exprs.push(e.clone());
                    }
                    sets.push(vec![e]);
                }
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect_tok(&TokenKind::RParen)?;
            return Ok((all_exprs, Some(sets)));
        }
        let exprs = self.parse_expr_list()?;
        Ok((exprs, None))
    }

    fn parse_expr_list(&mut self) -> Result<Vec<Expr>, SqlError> {
        let mut exprs = Vec::new();
        loop {
            exprs.push(self.parse_expr()?);
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        Ok(exprs)
    }

    fn parse_select_item(&mut self) -> Result<SelectItem, SqlError> {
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
                    self.advance();
                    value
                }
                _ => self.parse_identifier()?,
            };
            self.advance(); // =
            let expr = self.parse_expr()?;
            return Ok(SelectItem::Expr {
                expr,
                alias: Some(alias),
            });
        }

        // Check `tbl.*` or `schema.tbl.*`
        let checkpoint = self.pos;
        if let Ok(first) = self.parse_identifier() {
            let mut parts = vec![first];
            while self.check_tok(&TokenKind::Dot) {
                if matches!(self.peek_n(1), Some(Token { kind: TokenKind::Star, .. })) {
                    self.advance(); // .
                    self.advance(); // *
                    return Ok(SelectItem::QualifiedWildcard(ObjectName { parts }));
                }
                self.advance(); // .
                if let Ok(seg) = self.parse_identifier() {
                    parts.push(seg);
                } else {
                    break;
                }
            }
        }
        self.pos = checkpoint;

        let expr = self.parse_expr()?;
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

    fn parse_optional_alias(&mut self, allow_string_alias: bool) -> Result<Option<String>, SqlError> {
        if self.eat_kw("AS") {
            if allow_string_alias
                && let Some(Token {
                    kind: TokenKind::StringLit { value, .. },
                    ..
                }) = self.peek().cloned()
            {
                self.advance();
                return Ok(Some(value));
            }
            return Ok(Some(self.parse_identifier()?));
        }

        match self.peek() {
            Some(Token {
                kind: TokenKind::BracketIdent(s) | TokenKind::QuotedIdent(s),
                ..
            }) => {
                let s = s.clone();
                self.advance();
                Ok(Some(s))
            }
            Some(Token {
                kind: TokenKind::StringLit { value, .. },
                ..
            }) if allow_string_alias => {
                let v = value.clone();
                self.advance();
                Ok(Some(v))
            }
            Some(Token {
                kind: TokenKind::Ident(s),
                ..
            }) if !(is_clause_boundary_kw(s)
                || (s.eq_ignore_ascii_case("GO") && self.is_standalone_go())) =>
            {
                let s = s.clone();
                self.advance();
                Ok(Some(s))
            }
            _ => Ok(None),
        }
    }

    fn parse_join_hint(&mut self) -> Option<JoinHint> {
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

    fn parse_update_statistics(&mut self) -> Result<Stmt, SqlError> {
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
            && !self.starts_new_stmt_keyword()
        {
            self.advance();
        }
        if self.eat_kw("WITH") {
            while !self.is_eof()
                && !self.check_tok(&TokenKind::Semicolon)
                && !self.check_kw("GO")
                && !self.starts_new_stmt_keyword()
            {
                self.advance();
            }
        }
        Ok(Stmt::UpdateStatistics { target })
    }

    fn starts_new_stmt_keyword(&self) -> bool {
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

    fn parse_from_list(&mut self) -> Result<Vec<TableRef>, SqlError> {
        let mut refs = Vec::new();
        loop {
            let factor = self.parse_table_factor()?;
            let mut joins = Vec::new();
            loop {
                let (join_type, hint) = if self.eat_kw("INNER") {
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
                    break;
                };

                let right = self.parse_table_factor()?;
                let on = match join_type {
                    JoinType::Cross | JoinType::CrossApply | JoinType::OuterApply => None,
                    _ => {
                        self.expect_kw("ON")?;
                        Some(self.parse_expr()?)
                    }
                };
                joins.push(Join {
                    join_type,
                    hint,
                    right,
                    on,
                });
            }
            refs.push(TableRef { factor, joins });
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        Ok(refs)
    }

    fn parse_table_factor(&mut self) -> Result<TableFactor, SqlError> {
        let mut tf = self.parse_table_factor_inner()?;
        while self.check_kw("PIVOT") || self.check_kw("UNPIVOT") {
            if self.eat_kw("PIVOT") {
                self.expect_tok(&TokenKind::LParen)?;
                let agg_func = self.parse_identifier()?;
                self.expect_tok(&TokenKind::LParen)?;
                let agg_col = self.parse_expr()?;
                self.expect_tok(&TokenKind::RParen)?;
                self.expect_kw("FOR")?;
                let for_col = self.parse_identifier()?;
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
                let alias = self.parse_optional_alias(false)?;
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
                let val_col = self.parse_identifier()?;
                self.expect_kw("FOR")?;
                let for_col = self.parse_identifier()?;
                self.expect_kw("IN")?;
                self.expect_tok(&TokenKind::LParen)?;
                let in_cols = self.parse_ident_list()?;
                self.expect_tok(&TokenKind::RParen)?;
                self.expect_tok(&TokenKind::RParen)?;
                let alias = self.parse_optional_alias(false)?;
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

    fn parse_table_factor_inner(&mut self) -> Result<TableFactor, SqlError> {
        if self.eat_tok(&TokenKind::LParen) {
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
                    .ok_or_else(|| self.syntax_err("VALUES table requires an alias."))?;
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
            let query = Box::new(self.parse_select()?);
            self.expect_tok(&TokenKind::RParen)?;
            let alias = self
                .parse_optional_alias(false)?
                .ok_or_else(|| self.syntax_err("Derived table requires an alias."))?;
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

        let (name, force_tvf) = if self.eat_tok(&TokenKind::ColonColon) {
            let fn_name = self.parse_identifier()?;
            (
                ObjectName {
                    parts: vec!["sys".to_string(), fn_name],
                },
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
                    let c = self.parse_identifier()?;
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
        if self.eat_tok(&TokenKind::LParen) {
            // Check if table-valued function or bare table hint `(NOLOCK)`
            if self.is_table_hint_kw_at(0) {
                let mut hints = self.collect_paren_hints()?;
                hints.extend(self.parse_table_hints()?);
                return Ok(TableFactor::Table {
                    name,
                    system_time: None,
                    tablesample: None,
                    hints,
                    alias: None,
                });
            }
            let fn_up = name.table_name().to_ascii_uppercase();
            let mut args = Vec::new();
            if !self.check_tok(&TokenKind::RParen) {
                if fn_up == "CHANGETABLE" && self.eat_kw("CHANGES") {
                    let target = self.parse_object_name()?;
                    self.expect_tok(&TokenKind::Comma)?;
                    let ver_expr = self.parse_expr()?;
                    args.push(Expr::String {
                        value: target.display(),
                        is_unicode: true,
                    });
                    args.push(ver_expr);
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
                    let c = self.parse_identifier()?;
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
                if !self.check_tok(&TokenKind::RParen) {
                    loop {
                        let col_name = self.parse_identifier()?;
                        let sql_type = self.parse_sql_type_or_alias()?;
                let _ = self.eat_kw("VARYING");
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                } else {
                    let _ = self.eat_kw("NULL");
                }
                        let path = if let Some(Token {
                            kind: TokenKind::StringLit { value, .. },
                            ..
                        }) = self.peek().cloned()
                        {
                            self.advance();
                            Some(value)
                        } else {
                            None
                        };
                        let as_json = if self.eat_kw("AS") {
                            self.expect_kw("JSON")?;
                            true
                        } else {
                            false
                        };
                        cols.push(TableFuncCol {
                            name: col_name,
                            sql_type,
                            path,
                            as_json,
                        });
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                cols
            } else {
                Vec::new()
            };
            let alias = self.parse_optional_alias(false)?;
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
        let hints = self.parse_table_hints()?;
        Ok(TableFactor::Table {
            name,
            system_time,
            tablesample,
            hints,
            alias,
        })
    }

    fn parse_optional_tablesample(&mut self) -> Result<Option<Box<TableSample>>, SqlError> {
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

    fn parse_optional_system_time(&mut self) -> Result<Option<SystemTimeClause>, SqlError> {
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

    fn parse_expr_no_and(&mut self) -> Result<Expr, SqlError> {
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

    fn skip_table_hints(&mut self) -> Result<(), SqlError> {
        let _ = self.parse_table_hints()?;
        Ok(())
    }

    fn is_table_hint_kw_at(&self, offset: usize) -> bool {
        matches!(
            self.peek_n(offset),
            Some(Token { kind: TokenKind::Ident(s), .. }) if is_table_hint_kw(s)
        )
    }

    fn parse_table_hints(&mut self) -> Result<Vec<String>, SqlError> {
        if self.check_kw("WITH") && matches!(self.peek_n(1), Some(Token { kind: TokenKind::LParen, .. })) {
            self.advance(); // WITH
            self.advance(); // (
            return self.collect_paren_hints();
        } else if self.check_tok(&TokenKind::LParen) && self.is_table_hint_kw_at(1) {
            self.advance(); // (
            return self.collect_paren_hints();
        }
        Ok(Vec::new())
    }

    fn collect_paren_hints(&mut self) -> Result<Vec<String>, SqlError> {
        let mut hints = Vec::new();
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
                Some(Token {
                    kind: TokenKind::Ident(id),
                    ..
                }) if depth == 1 => hints.push(id.to_ascii_uppercase()),
                None => return Err(self.syntax_err("Unterminated table hint list.")),
                _ => {}
            }
        }
        Ok(hints)
    }

    fn skip_paren_contents(&mut self) -> Result<(), SqlError> {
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

    fn parse_order_by_list(&mut self) -> Result<Vec<OrderByExpr>, SqlError> {
        let mut items = Vec::new();
        loop {
            let expr = self.parse_expr()?;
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

    fn parse_output_clause(&mut self) -> Result<Option<OutputClause>, SqlError> {
        if !self.eat_kw("OUTPUT") {
            return Ok(None);
        }
        let mut items = Vec::new();
        loop {
            items.push(self.parse_select_item()?);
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
        Ok(Some(OutputClause { items, into_table }))
    }

    fn parse_insert(&mut self) -> Result<InsertStmt, SqlError> {
        self.expect_kw("INSERT")?;
        let top = self.parse_top_clause()?;
        let _ = self.eat_kw("INTO");
        let table = self.parse_object_name_or_var()?;
        self.skip_table_hints()?;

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

        let source = if self.eat_kw("VALUES") {
            let mut rows = Vec::new();
            loop {
                self.expect_tok(&TokenKind::LParen)?;
                let mut row = Vec::new();
                if !self.check_tok(&TokenKind::RParen) {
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
            InsertSource::Exec(self.parse_exec()?)
        } else {
            InsertSource::Select(Box::new(self.parse_select()?))
        };

        Ok(InsertStmt {
            table,
            top,
            columns,
            output,
            source,
        })
    }

    fn parse_insert_bulk(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("INSERT")?;
        self.expect_kw("BULK")?;
        let table = self.parse_object_name()?;
        let mut columns = Vec::new();
        if self.eat_tok(&TokenKind::LParen) {
            if !self.check_tok(&TokenKind::RParen) {
                loop {
                    let col_name = self.parse_identifier()?;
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
        if self.eat_kw("WITH") && self.eat_tok(&TokenKind::LParen) {
            while !self.is_eof() && !self.check_tok(&TokenKind::RParen) {
                if self.check_kw("KEEP_IDENTITY") {
                    keep_identity = true;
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
        })
    }

    fn parse_update(&mut self) -> Result<UpdateStmt, SqlError> {
        self.expect_kw("UPDATE")?;
        let top = self.parse_top_clause()?;
        let target = self.parse_object_name_or_var()?;
        self.skip_table_hints()?;
        self.expect_kw("SET")?;

        let mut assignments = Vec::new();
        let mut var_assignments = Vec::new();
        let mut xml_modifies = Vec::new();
        loop {
            if let Some(Token {
                kind: TokenKind::Var(v),
                ..
            }) = self.peek().cloned()
            {
                self.advance();
                self.expect_tok(&TokenKind::Eq)?;
                let val = self.parse_expr()?;
                var_assignments.push((v, val));
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
                continue;
            }
            // Optional qualifier e.g. `u.Col = ...` or `Col.modify('...')` or `u.Col.modify('...')`
            let mut col = self.parse_identifier()?;
            if self.eat_tok(&TokenKind::Dot) {
                let next = self.parse_identifier()?;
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
                }
            }
            self.expect_tok(&TokenKind::Eq)?;
            let val = self.parse_expr()?;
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
            Some(self.parse_expr()?)
        } else {
            None
        };

        Ok(UpdateStmt {
            ctes: Vec::new(),
            top,
            target,
            alias: None,
            assignments,
            var_assignments,
            xml_modifies,
            output,
            from,
            where_clause,
        })
    }

    fn parse_delete(&mut self) -> Result<DeleteStmt, SqlError> {
        self.expect_kw("DELETE")?;
        let top = self.parse_top_clause()?;
        let _ = self.eat_kw("FROM");
        let target = self.parse_object_name_or_var()?;
        self.skip_table_hints()?;
        let alias = self.parse_optional_alias(false)?;
        self.skip_table_hints()?;
        let output = self.parse_output_clause()?;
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

        Ok(DeleteStmt {
            ctes: Vec::new(),
            top,
            target,
            alias,
            output,
            from,
            where_clause,
        })
    }

    fn parse_merge(&mut self) -> Result<MergeStmt, SqlError> {
        self.expect_kw("MERGE")?;
        let _ = self.eat_kw("INTO");
        let target = self.parse_object_name_or_var()?;
        self.skip_table_hints()?;
        let target_alias = self.parse_optional_alias(false)?;
        self.skip_table_hints()?;
        self.expect_kw("USING")?;
        let source = self.parse_table_factor()?;
        self.expect_kw("ON")?;
        let on = self.parse_expr()?;

        let mut when_clauses = Vec::new();
        while self.eat_kw("WHEN") {
            let not_matched = self.eat_kw("NOT");
            self.expect_kw("MATCHED")?;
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
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                self.expect_kw("THEN")?;
                if by_source {
                    let action = self.parse_merge_matched_action()?;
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
                            values.push(self.parse_expr()?);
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
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                self.expect_kw("THEN")?;
                let action = self.parse_merge_matched_action()?;
                when_clauses.push(MergeWhen::Matched { condition, action });
            }
        }

        if when_clauses.is_empty() {
            return Err(self.syntax_err("MERGE requires at least one WHEN clause."));
        }

        let output = self.parse_output_clause()?;
        Ok(MergeStmt {
            target,
            target_alias,
            source,
            on,
            when_clauses,
            output,
        })
    }

    fn parse_merge_matched_action(&mut self) -> Result<MergeMatchedAction, SqlError> {
        if self.eat_kw("DELETE") {
            return Ok(MergeMatchedAction::Delete);
        }
        self.expect_kw("UPDATE")?;
        self.expect_kw("SET")?;
        let mut sets = Vec::new();
        loop {
            let mut col = self.parse_identifier()?;
            if self.eat_tok(&TokenKind::Dot) {
                col = self.parse_identifier()?;
            }
            self.expect_tok(&TokenKind::Eq)?;
            let val = self.parse_expr()?;
            sets.push((col, val));
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        Ok(MergeMatchedAction::Update(sets))
    }

    // ---- DDL ----

    fn parse_create(&mut self) -> Result<Stmt, SqlError> {
        let start_tok_idx = self.pos;
        self.expect_kw("CREATE")?;
        let or_alter = if self.eat_kw("OR") {
            self.expect_kw("ALTER")?;
            true
        } else {
            false
        };
        if !or_alter && self.eat_kw("DATABASE") {
            if self.eat_kw("ENCRYPTION") {
                self.expect_kw("KEY")?;
                self.expect_kw("WITH")?;
                self.expect_kw("ALGORITHM")?;
                self.expect_tok(&TokenKind::Eq)?;
                let algorithm = self.parse_ident_or_string()?;
                self.expect_kw("ENCRYPTION")?;
                self.expect_kw("BY")?;
                self.expect_kw("SERVER")?;
                self.expect_kw("CERTIFICATE")?;
                let encryptor_cert = self.parse_identifier()?;
                return Ok(Stmt::CreateDatabaseEncryptionKey {
                    algorithm,
                    encryptor_cert,
                });
            }
            let name = self.parse_identifier()?;
            loop {
                if self.eat_kw("CONTAINMENT") {
                    if self.eat_tok(&TokenKind::Eq) {
                        let _ = self.parse_identifier()?;
                    }
                } else if self.eat_kw("COLLATE") {
                    let _ = self.parse_identifier()?;
                } else if self.eat_kw("ON") {
                    let _ = self.eat_kw("PRIMARY");
                    loop {
                        if self.eat_kw("FILEGROUP") {
                            let _ = self.parse_identifier()?;
                            while self.eat_kw("CONTAINS") {
                                let _ = self.parse_identifier()?;
                            }
                            let _ = self.eat_kw("DEFAULT");
                        }
                        if self.eat_tok(&TokenKind::LParen) {
                            self.skip_paren_contents()?;
                        }
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                } else if self.eat_kw("LOG") {
                    if self.eat_kw("ON") {
                        loop {
                            if self.eat_kw("FILEGROUP") {
                                let _ = self.parse_identifier()?;
                            }
                            if self.eat_tok(&TokenKind::LParen) {
                                self.skip_paren_contents()?;
                            }
                            if !self.eat_tok(&TokenKind::Comma) {
                                break;
                            }
                        }
                    }
                } else if self.eat_kw("WITH") {
                    loop {
                        let _ = self.parse_identifier()?;
                        if self.eat_tok(&TokenKind::Eq) {
                            let _ = self.parse_ident_or_string()?;
                        } else {
                            let _ = self.eat_kw("ON") || self.eat_kw("OFF");
                        }
                        if self.eat_tok(&TokenKind::LParen) {
                            self.skip_paren_contents()?;
                        }
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                } else {
                    break;
                }
            }
            return Ok(Stmt::CreateDatabase { name });
        }
        if !or_alter && self.eat_kw("SCHEMA") {
            let name = if self.eat_kw("AUTHORIZATION") {
                self.parse_identifier()?
            } else {
                let sch = self.parse_identifier()?;
                if self.eat_kw("AUTHORIZATION") {
                    let _owner = self.parse_identifier()?;
                }
                sch
            };
            return Ok(Stmt::CreateSchema { name });
        }
        if !or_alter && self.eat_kw("LOGIN") {
            let name = self.parse_identifier()?;
            let mut password = String::new();
            if self.eat_kw("FROM") {
                if self.eat_kw("WINDOWS") {
                    // optional WITH options handled below
                } else if self.eat_kw("CERTIFICATE") {
                    let _ = self.parse_identifier()?;
                } else if self.eat_kw("ASYMMETRIC") {
                    self.expect_kw("KEY")?;
                    let _ = self.parse_identifier()?;
                } else {
                    return Err(self.unexpected());
                }
            }
            if self.eat_kw("WITH") {
                loop {
                    if self.eat_kw("PASSWORD") {
                        self.expect_tok(&TokenKind::Eq)?;
                        password = match self.advance() {
                            Some(Token {
                                kind: TokenKind::StringLit { value, .. },
                                ..
                            }) => value.clone(),
                            Some(Token {
                                kind: TokenKind::HexLit(bytes),
                                ..
                            }) => format!("0x{}", bytes.iter().map(|b| format!("{b:02X}")).collect::<String>()),
                            _ => return Err(self.unexpected()),
                        };
                        while self.eat_kw("HASHED") || self.eat_kw("MUST_CHANGE") {}
                    } else if self.eat_kw("SID") {
                        self.expect_tok(&TokenKind::Eq)?;
                        match self.advance() {
                            Some(Token {
                                kind: TokenKind::HexLit(_) | TokenKind::StringLit { .. } | TokenKind::Ident(_),
                                ..
                            }) => {}
                            _ => return Err(self.unexpected()),
                        }
                    } else if self.eat_kw("MUST_CHANGE")
                        || self.eat_kw("HASHED")
                        || self.eat_kw("NO_CREDENTIAL")
                    {
                        // flag option without `= val`
                    } else {
                        let _opt = self.parse_identifier()?;
                        if self.eat_tok(&TokenKind::Eq) && !self.is_stmt_end() {
                            self.advance();
                        }
                    }
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            return Ok(Stmt::CreateLogin { name, password });
        }
        if !or_alter && self.eat_kw("MASTER") {
            self.expect_kw("KEY")?;
            self.expect_kw("ENCRYPTION")?;
            self.expect_kw("BY")?;
            self.expect_kw("PASSWORD")?;
            self.expect_tok(&TokenKind::Eq)?;
            let password = self.parse_ident_or_string()?;
            return Ok(Stmt::CreateMasterKey { password });
        }
        if !or_alter && self.eat_kw("CERTIFICATE") {
            let name = self.parse_identifier()?;
            let mut subject = String::new();
            if self.eat_kw("WITH") {
                self.expect_kw("SUBJECT")?;
                self.expect_tok(&TokenKind::Eq)?;
                subject = self.parse_ident_or_string()?;
            }
            return Ok(Stmt::CreateCertificate { name, subject });
        }
        if !or_alter && self.eat_kw("SYMMETRIC") {
            self.expect_kw("KEY")?;
            let name = self.parse_identifier()?;
            if self.eat_kw("AUTHORIZATION") {
                let _ = self.parse_identifier()?;
            }
            let mut algorithm = "AES_256".to_string();
            let mut encryptor_cert = None;
            let mut password = None;
            if self.eat_kw("FROM") {
                let _ = self.eat_kw("PROVIDER");
                let _ = self.parse_identifier();
            }
            if self.eat_kw("WITH") {
                while !self.is_stmt_end() {
                    if self.eat_kw("ALGORITHM") {
                        self.expect_tok(&TokenKind::Eq)?;
                        algorithm = self.parse_identifier()?;
                    } else if self.eat_kw("KEY_SOURCE") || self.eat_kw("IDENTITY_VALUE") {
                        self.expect_tok(&TokenKind::Eq)?;
                        let _ = self.parse_ident_or_string()?;
                    } else {
                        break;
                    }
                    let _ = self.eat_tok(&TokenKind::Comma);
                }
            }
            if self.eat_kw("ENCRYPTION") {
                self.expect_kw("BY")?;
                loop {
                    if self.eat_kw("CERTIFICATE") {
                        encryptor_cert = Some(self.parse_identifier()?);
                    } else if self.eat_kw("PASSWORD") {
                        self.expect_tok(&TokenKind::Eq)?;
                        password = Some(self.parse_ident_or_string()?);
                    } else if self.eat_kw("ASYMMETRIC") || self.eat_kw("SYMMETRIC") {
                        self.expect_kw("KEY")?;
                        let _ = self.parse_identifier()?;
                    } else {
                        break;
                    }
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            return Ok(Stmt::CreateSymmetricKey {
                name,
                algorithm,
                encryptor_cert,
                password,
            });
        }
        if !or_alter && self.eat_kw("ASYMMETRIC") {
            self.expect_kw("KEY")?;
            let name = self.parse_identifier()?;
            if self.eat_kw("AUTHORIZATION") {
                let _ = self.parse_identifier()?;
            }
            if self.eat_kw("FROM") {
                if self.eat_kw("FILE") || self.eat_kw("EXECUTABLE") || self.eat_kw("ASSEMBLY") {
                    let _ = self.eat_kw("FILE");
                    let _ = self.eat_tok(&TokenKind::Eq);
                    let _ = self.parse_ident_or_string();
                } else {
                    let _ = self.parse_identifier();
                }
            }
            let mut algorithm = "RSA_2048".to_string();
            let mut password = None;
            if self.eat_kw("WITH") {
                while !self.is_stmt_end() {
                    if self.eat_kw("ALGORITHM") {
                        self.expect_tok(&TokenKind::Eq)?;
                        algorithm = self.parse_identifier()?;
                    } else if self.eat_kw("PROVIDER_KEY_NAME") || self.eat_kw("CREATION_DISPOSITION") {
                        self.expect_tok(&TokenKind::Eq)?;
                        let _ = self.parse_ident_or_string()?;
                    } else {
                        break;
                    }
                    let _ = self.eat_tok(&TokenKind::Comma);
                }
            }
            if self.eat_kw("ENCRYPTION") {
                self.expect_kw("BY")?;
                self.expect_kw("PASSWORD")?;
                self.expect_tok(&TokenKind::Eq)?;
                password = Some(self.parse_ident_or_string()?);
            }
            return Ok(Stmt::CreateAsymmetricKey {
                name,
                algorithm,
                password,
            });
        }
        if !or_alter && self.eat_kw("COLUMN") {
            if self.eat_kw("MASTER") {
                self.expect_kw("KEY")?;
                let name = self.parse_identifier()?;
                self.expect_kw("WITH")?;
                self.expect_tok(&TokenKind::LParen)?;
                let mut provider = String::new();
                let mut key_path = String::new();
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    if self.eat_kw("KEY_STORE_PROVIDER_NAME") {
                        self.expect_tok(&TokenKind::Eq)?;
                        provider = self.parse_ident_or_string()?;
                    } else if self.eat_kw("KEY_PATH") {
                        self.expect_tok(&TokenKind::Eq)?;
                        key_path = self.parse_ident_or_string()?;
                    } else {
                        self.advance();
                    }
                    let _ = self.eat_tok(&TokenKind::Comma);
                }
                self.expect_tok(&TokenKind::RParen)?;
                return Ok(Stmt::CreateColumnMasterKey {
                    name,
                    provider,
                    key_path,
                });
            }
            self.expect_kw("ENCRYPTION")?;
            self.expect_kw("KEY")?;
            let name = self.parse_identifier()?;
            self.expect_kw("WITH")?;
            self.expect_kw("VALUES")?;
            self.expect_tok(&TokenKind::LParen)?;
            let mut cmk_name = String::new();
            let mut algorithm = String::new();
            let mut encrypted_value = Vec::new();
            while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                if self.eat_kw("COLUMN_MASTER_KEY") {
                    self.expect_tok(&TokenKind::Eq)?;
                    cmk_name = self.parse_identifier()?;
                } else if self.eat_kw("ALGORITHM") {
                    self.expect_tok(&TokenKind::Eq)?;
                    algorithm = self.parse_ident_or_string()?;
                } else if self.eat_kw("ENCRYPTED_VALUE") {
                    self.expect_tok(&TokenKind::Eq)?;
                    encrypted_value = match self.advance() {
                        Some(Token {
                            kind: TokenKind::HexLit(bytes),
                            ..
                        }) => bytes.clone(),
                        Some(Token {
                            kind: TokenKind::StringLit { value, .. },
                            ..
                        }) => value.as_bytes().to_vec(),
                        _ => return Err(self.unexpected()),
                    };
                } else {
                    self.advance();
                }
                let _ = self.eat_tok(&TokenKind::Comma);
            }
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(Stmt::CreateColumnEncryptionKey {
                name,
                cmk_name,
                algorithm,
                encrypted_value,
            });
        }
        if !or_alter && self.eat_kw("TABLE") {
            return Ok(Stmt::CreateTable(self.parse_create_table()?));
        }
        if self.eat_kw("VIEW") {
            return self.parse_view_def(start_tok_idx, or_alter);
        }
        if !or_alter && self.eat_kw("TYPE") {
            let name = self.parse_object_name()?;
            if self.eat_kw("FROM") {
                let base_type = self.parse_sql_type_or_alias()?;
                let nullable = if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                    false
                } else {
                    let _ = self.eat_kw("NULL");
                    true
                };
                return Ok(Stmt::CreateTypeAlias {
                    name,
                    base_type,
                    nullable,
                });
            }
            self.expect_kw("AS")?;
            self.expect_kw("TABLE")?;
            let (columns, constraints, _) = self.parse_table_body()?;
            return Ok(Stmt::CreateTypeTable {
                name,
                columns,
                constraints,
            });
        }
        if !or_alter && self.eat_kw("PARTITION") {
            if self.eat_kw("FUNCTION") {
                let name = self.parse_identifier()?;
                self.expect_tok(&TokenKind::LParen)?;
                let input_type = self.parse_sql_type_or_alias()?;
                self.expect_tok(&TokenKind::RParen)?;
                self.expect_kw("AS")?;
                self.expect_kw("RANGE")?;
                let range_right = if self.eat_kw("RIGHT") {
                    true
                } else {
                    let _ = self.eat_kw("LEFT");
                    false
                };
                self.expect_kw("FOR")?;
                self.expect_kw("VALUES")?;
                self.expect_tok(&TokenKind::LParen)?;
                let mut values = Vec::new();
                if !self.check_tok(&TokenKind::RParen) {
                    loop {
                        values.push(self.parse_expr()?);
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                return Ok(Stmt::CreatePartitionFunction {
                    name,
                    input_type,
                    range_right,
                    values,
                });
            }
            if self.eat_kw("SCHEME") {
                let name = self.parse_identifier()?;
                self.expect_kw("AS")?;
                self.expect_kw("PARTITION")?;
                let function_name = self.parse_identifier()?;
                let _all = self.eat_kw("ALL");
                self.expect_kw("TO")?;
                self.expect_tok(&TokenKind::LParen)?;
                let mut filegroups = Vec::new();
                if !self.check_tok(&TokenKind::RParen) {
                    loop {
                        filegroups.push(self.parse_identifier()?);
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                return Ok(Stmt::CreatePartitionScheme {
                    name,
                    function_name,
                    filegroups,
                });
            }
            return Err(self.unexpected());
        }
        if !or_alter && self.eat_kw("SYNONYM") {
            let name = self.parse_object_name()?;
            self.expect_kw("FOR")?;
            let target = self.parse_object_name()?;
            return Ok(Stmt::CreateSynonym { name, target });
        }
        if self.eat_kw("PROCEDURE") || self.eat_kw("PROC") {
            return self.parse_procedure_def(start_tok_idx, or_alter);
        }
        if self.eat_kw("FUNCTION") {
            return self.parse_function_def(start_tok_idx, or_alter);
        }
        if self.eat_kw("TRIGGER") {
            return self.parse_trigger_def(start_tok_idx, or_alter);
        }

        if !or_alter && self.eat_kw("SEQUENCE") {
            let name = self.parse_object_name()?;
            let mut start_with: Option<i64> = None;
            let mut increment_by: i64 = 1;
            let mut min_value: Option<i64> = None;
            let mut max_value: Option<i64> = None;
            let mut cycle = false;
            let mut cache: Option<i64> = None;
            loop {
                if self.eat_kw("AS") {
                    let _ = self.parse_sql_type()?;
                } else if self.eat_kw("START") {
                    self.expect_kw("WITH")?;
                    start_with = Some(self.parse_i64_lit()?);
                } else if self.eat_kw("INCREMENT") {
                    self.expect_kw("BY")?;
                    increment_by = self.parse_i64_lit()?;
                } else if self.eat_kw("MINVALUE") {
                    min_value = Some(self.parse_i64_lit()?);
                } else if self.eat_kw("MAXVALUE") {
                    max_value = Some(self.parse_i64_lit()?);
                } else if self.eat_kw("CYCLE") {
                    cycle = true;
                } else if self.eat_kw("CACHE") {
                    if matches!(
                        self.peek().map(|t| &t.kind),
                        Some(TokenKind::IntLit(_) | TokenKind::Minus)
                    ) {
                        cache = Some(self.parse_i64_lit()?);
                    } else {
                        cache = None;
                    }
                } else if self.eat_kw("NO") {
                    if self.eat_kw("CYCLE") {
                        cycle = false;
                    } else if self.eat_kw("MINVALUE") {
                        min_value = None;
                    } else if self.eat_kw("MAXVALUE") {
                        max_value = None;
                    } else if self.eat_kw("CACHE") {
                        cache = None;
                    } else {
                        self.advance();
                    }
                } else {
                    break;
                }
            }
            return Ok(Stmt::CreateSequence {
                name,
                start_with,
                increment_by,
                min_value,
                max_value,
                cycle,
                cache,
            });
        }

        if !or_alter && self.eat_kw("SPATIAL") {
            self.expect_kw("INDEX")?;
            let name = self.parse_identifier()?;
            self.expect_kw("ON")?;
            let table = self.parse_object_name()?;
            self.expect_tok(&TokenKind::LParen)?;
            let column = self.parse_identifier()?;
            self.expect_tok(&TokenKind::RParen)?;
            if self.eat_kw("USING") {
                let _ = self.parse_identifier()?;
            }
            if self.eat_kw("WITH") && self.eat_tok(&TokenKind::LParen) {
                self.skip_paren_contents()?;
            }
            return Ok(Stmt::CreateSpatialIndex {
                name,
                table,
                column,
            });
        }
        if !or_alter && self.eat_kw("MESSAGE") {
            self.expect_kw("TYPE")?;
            let name = self.parse_ident_or_string()?;
            let mut validation = "NONE".to_string();
            if self.eat_kw("VALIDATION") {
                self.expect_tok(&TokenKind::Eq)?;
                validation = self.parse_identifier()?.to_ascii_uppercase();
                if self.eat_kw("WITH") {
                    let _ = self.parse_identifier()?;
                    if self.eat_tok(&TokenKind::RParen) {
                        // noop
                    }
                }
                if self.eat_tok(&TokenKind::LParen) {
                    self.skip_paren_contents()?;
                }
            }
            return Ok(Stmt::CreateMessageType { name, validation });
        }
        if !or_alter && self.eat_kw("CONTRACT") {
            let name = self.parse_ident_or_string()?;
            self.expect_tok(&TokenKind::LParen)?;
            let mut usages = Vec::new();
            while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                let mt = self.parse_ident_or_string()?;
                self.expect_kw("SENT")?;
                self.expect_kw("BY")?;
                let by = self.parse_identifier()?.to_ascii_uppercase();
                usages.push((mt, by));
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(Stmt::CreateContract { name, usages });
        }
        if !or_alter && self.eat_kw("QUEUE") {
            let name = self.parse_object_name()?;
            let (act_st, activation_proc, max_rd) = self.parse_queue_with_activation()?;
            return Ok(Stmt::CreateQueue {
                name,
                activation_status: act_st.unwrap_or(false),
                activation_proc,
                max_readers: max_rd.unwrap_or(1),
            });
        }
        if !or_alter && self.eat_kw("SERVICE") {
            let name = self.parse_ident_or_string()?;
            self.expect_kw("ON")?;
            self.expect_kw("QUEUE")?;
            let queue = self.parse_object_name()?;
            let mut contracts = Vec::new();
            if self.eat_tok(&TokenKind::LParen) {
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    contracts.push(self.parse_ident_or_string()?);
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
            }
            return Ok(Stmt::CreateService {
                name,
                queue,
                contracts,
            });
        }
        if !or_alter && self.eat_kw("FULLTEXT") {
            if self.eat_kw("CATALOG") {
                let name = self.parse_identifier()?;
                let mut is_default = false;
                if self.eat_kw("AS") {
                    self.expect_kw("DEFAULT")?;
                    is_default = true;
                }
                while self.eat_kw("WITH") {
                    let _ = self.parse_identifier()?;
                    if self.eat_tok(&TokenKind::Eq) && !self.is_stmt_end() {
                        self.advance();
                    }
                }
                return Ok(Stmt::CreateFullTextCatalog { name, is_default });
            }
            if self.eat_kw("INDEX") {
                self.expect_kw("ON")?;
                let table = self.parse_object_name()?;
                let mut columns = Vec::new();
                if self.eat_tok(&TokenKind::LParen) {
                    while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                        let col = self.parse_identifier()?;
                        if self.eat_kw("LANGUAGE") && !self.is_eof() {
                            self.advance();
                        }
                        columns.push(col);
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect_tok(&TokenKind::RParen)?;
                }
                let key_index = if self.eat_kw("KEY") {
                    self.expect_kw("INDEX")?;
                    Some(self.parse_identifier()?)
                } else {
                    None
                };
                let catalog = if self.eat_kw("ON") {
                    Some(self.parse_identifier()?)
                } else {
                    None
                };
                if self.eat_kw("WITH") {
                    if self.eat_tok(&TokenKind::LParen) {
                        self.skip_paren_contents()?;
                    } else {
                        while !self.is_stmt_end() {
                            self.advance();
                        }
                    }
                }
                return Ok(Stmt::CreateFullTextIndex {
                    table,
                    columns,
                    key_index,
                    catalog,
                });
            }
            return Err(self.unexpected());
        }

        if !or_alter && self.eat_kw("USER") {
            let name = self.parse_identifier()?;
            let mut login = None;
            if self.eat_kw("FOR") {
                self.expect_kw("LOGIN")?;
                login = Some(self.parse_identifier()?);
            } else if self.eat_kw("WITHOUT") {
                self.expect_kw("LOGIN")?;
            }
            while self.eat_kw("WITH") {
                while !self.is_stmt_end() {
                    self.advance();
                }
            }
            return Ok(Stmt::CreateUser { name, login });
        }
        if !or_alter && self.eat_kw("APPLICATION") {
            self.expect_kw("ROLE")?;
            let name = self.parse_identifier()?;
            self.expect_kw("WITH")?;
            let mut password = String::new();
            let mut default_schema = None;
            loop {
                if self.eat_kw("PASSWORD") {
                    self.expect_tok(&TokenKind::Eq)?;
                    password = self.parse_ident_or_string()?;
                } else if self.eat_kw("DEFAULT_SCHEMA") {
                    self.expect_tok(&TokenKind::Eq)?;
                    default_schema = Some(self.parse_identifier()?);
                } else {
                    return Err(self.unexpected());
                }
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            return Ok(Stmt::CreateApplicationRole {
                name,
                password,
                default_schema,
            });
        }
        if !or_alter && self.eat_kw("ROLE") {
            let name = self.parse_identifier()?;
            if self.eat_kw("AUTHORIZATION") {
                let _ = self.parse_identifier()?;
            }
            return Ok(Stmt::CreateRole { name });
        }
        if !or_alter && self.eat_kw("SERVER") && self.eat_kw("ROLE") {
            let name = self.parse_identifier()?;
            let authorization = if self.eat_kw("AUTHORIZATION") {
                Some(self.parse_identifier()?)
            } else {
                None
            };
            return Ok(Stmt::CreateServerRole {
                name,
                authorization,
            });
        }
        if !or_alter && self.eat_kw("SECURITY") {
            self.expect_kw("POLICY")?;
            let name = self.parse_object_name()?;
            self.expect_kw("ADD")?;
            self.expect_kw("FILTER")?;
            self.expect_kw("PREDICATE")?;
            let predicate_func = self.parse_object_name()?;
            self.expect_tok(&TokenKind::LParen)?;
            let predicate_arg_col = self.parse_identifier()?;
            self.expect_tok(&TokenKind::RParen)?;
            self.expect_kw("ON")?;
            let target = self.parse_object_name()?;
            let mut enabled = true;
            if self.eat_kw("WITH") && self.eat_tok(&TokenKind::LParen) {
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    if self.eat_kw("STATE") {
                        self.expect_tok(&TokenKind::Eq)?;
                        enabled = self.eat_kw("ON");
                        if !enabled {
                            let _ = self.eat_kw("OFF");
                        }
                    } else {
                        self.advance();
                    }
                    let _ = self.eat_tok(&TokenKind::Comma);
                }
                self.expect_tok(&TokenKind::RParen)?;
            }
            return Ok(Stmt::CreateSecurityPolicy {
                name,
                predicate_func,
                predicate_arg_col,
                target,
                enabled,
            });
        }

        let unique = self.eat_kw("UNIQUE");
        let _ = self.eat_kw("CLUSTERED") || self.eat_kw("NONCLUSTERED");
        if self.eat_kw("STATISTICS") {
            let name = self.parse_identifier()?;
            self.expect_kw("ON")?;
            let table = self.parse_object_name()?;
            self.expect_tok(&TokenKind::LParen)?;
            let columns = self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            let where_clause = if self.eat_kw("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            if self.eat_kw("WITH") {
                while !self.is_stmt_end() {
                    self.advance();
                }
            }
            return Ok(Stmt::CreateStatistics {
                name,
                table,
                columns,
                where_clause,
            });
        }
        if self.eat_kw("INDEX") {
            let name = self.parse_identifier()?;
            self.expect_kw("ON")?;
            let table = self.parse_object_name()?;
            self.expect_tok(&TokenKind::LParen)?;
            let columns = self.parse_order_by_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            let mut included_columns = Vec::new();
            if self.eat_kw("INCLUDE") {
                self.expect_tok(&TokenKind::LParen)?;
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    included_columns.push(self.parse_identifier()?);
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
            }
            let where_clause = if self.eat_kw("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            if self.eat_kw("WITH") {
                if self.eat_tok(&TokenKind::LParen) {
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
                    loop {
                        let _ = self.parse_identifier()?;
                        if self.eat_tok(&TokenKind::Eq) {
                            let _ = self.parse_primary()?;
                        }
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
            }
            if self.eat_kw("ON") {
                let _ = self.parse_identifier()?;
            }
            return Ok(Stmt::CreateIndex(CreateIndexStmt {
                name,
                table,
                unique,
                columns,
                included_columns,
                where_clause,
            }));
        }

        Err(self.unexpected())
    }

    #[allow(clippy::type_complexity)]
    fn parse_table_body(
        &mut self,
    ) -> Result<(Vec<ColumnDef>, Vec<TableConstraint>, Option<(String, String)>), SqlError> {
        self.expect_tok(&TokenKind::LParen)?;
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        let mut period_system_time = None;

        loop {
            if self.check_tok(&TokenKind::RParen) {
                break;
            }
            if self.check_kw("PERIOD") && self.check_kw_at(1, "FOR") && self.check_kw_at(2, "SYSTEM_TIME") {
                self.advance(); // PERIOD
                self.advance(); // FOR
                self.advance(); // SYSTEM_TIME
                self.expect_tok(&TokenKind::LParen)?;
                let start_col = self.parse_identifier()?;
                self.expect_tok(&TokenKind::Comma)?;
                let end_col = self.parse_identifier()?;
                self.expect_tok(&TokenKind::RParen)?;
                period_system_time = Some((start_col, end_col));
            } else if self.check_kw("CONSTRAINT")
                || self.check_kw("PRIMARY")
                || self.check_kw("UNIQUE")
                || self.check_kw("FOREIGN")
                || self.check_kw("CHECK")
            {
                constraints.push(self.parse_table_constraint()?);
            } else {
                columns.push(self.parse_column_def()?);
            }
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        self.expect_tok(&TokenKind::RParen)?;
        Ok((columns, constraints, period_system_time))
    }

    fn parse_system_versioning_with(&mut self) -> Result<(bool, Option<ObjectName>), SqlError> {
        let mut enabled = false;
        let mut history_table = None;
        if self.eat_kw("WITH") && self.eat_tok(&TokenKind::LParen) {
            while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                if self.eat_kw("SYSTEM_VERSIONING") {
                    self.expect_tok(&TokenKind::Eq)?;
                    enabled = self.eat_kw("ON");
                    if !enabled {
                        let _ = self.eat_kw("OFF");
                    }
                    if self.eat_tok(&TokenKind::LParen) {
                        while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                            if self.eat_kw("HISTORY_TABLE") {
                                self.expect_tok(&TokenKind::Eq)?;
                                history_table = Some(self.parse_object_name()?);
                            } else {
                                self.advance();
                            }
                        }
                        self.expect_tok(&TokenKind::RParen)?;
                    }
                } else {
                    self.advance();
                }
                let _ = self.eat_tok(&TokenKind::Comma);
            }
            self.expect_tok(&TokenKind::RParen)?;
        }
        Ok((enabled, history_table))
    }

    fn parse_create_table(&mut self) -> Result<CreateTableStmt, SqlError> {
        let name = self.parse_object_name()?;
        let (columns, constraints, period_system_time) = self.parse_table_body()?;
        let (system_versioning, history_table) = self.parse_system_versioning_with()?;
        let mut filegroup = None;
        loop {
            if self.eat_kw("ON") {
                filegroup = Some(self.parse_identifier()?);
            } else if self.eat_kw("TEXTIMAGE_ON") || self.eat_kw("FILESTREAM_ON") {
                let _ = self.parse_ident_or_string()?;
            } else {
                break;
            }
        }

        Ok(CreateTableStmt {
            name,
            columns,
            constraints,
            period_system_time,
            system_versioning,
            history_table,
            filegroup,
        })
    }

    fn parse_column_def(&mut self) -> Result<ColumnDef, SqlError> {
        let name = self.parse_identifier()?;
        if self.eat_kw("AS") {
            let computed = if self.eat_tok(&TokenKind::LParen) {
                let expr = self.parse_expr()?;
                self.expect_tok(&TokenKind::RParen)?;
                expr
            } else {
                self.parse_expr()?
            };
            let persisted = self.eat_kw("PERSISTED");
            let nullable = if self.eat_kw("NOT") {
                self.expect_kw("NULL")?;
                Some(false)
            } else if self.eat_kw("NULL") {
                Some(true)
            } else {
                None
            };
            return Ok(ColumnDef {
                name,
                sql_type: SqlType::NVarChar(None),
                nullable,
                identity: None,
                default: None,
                is_primary_key: false,
                is_unique: false,
                references: None,
                collation: None,
                computed_expr: Some(computed),
                persisted,
                check_expr: None,
                is_row_start: false,
                is_row_end: false,
                masking_function: None,
                encrypted_with: None,
                fk_constraint_name: None,
                check_constraint_name: None,
            });
        }
        let sql_type = self.parse_sql_type_or_alias()?;
        let mut col = ColumnDef {
            name,
            sql_type,
            nullable: None,
            identity: None,
            default: None,
            is_primary_key: false,
            is_unique: false,
            references: None,
            collation: None,
            computed_expr: None,
            persisted: false,
            check_expr: None,
            is_row_start: false,
            is_row_end: false,
            masking_function: None,
            encrypted_with: None,
            fk_constraint_name: None,
            check_constraint_name: None,
        };

        loop {
            if self.eat_kw("MASKED") {
                self.expect_kw("WITH")?;
                self.expect_tok(&TokenKind::LParen)?;
                self.expect_kw("FUNCTION")?;
                self.expect_tok(&TokenKind::Eq)?;
                col.masking_function = Some(self.parse_ident_or_string()?);
                self.expect_tok(&TokenKind::RParen)?;
            } else if self.eat_kw("ENCRYPTED") {
                self.expect_kw("WITH")?;
                self.expect_tok(&TokenKind::LParen)?;
                let mut cek = String::new();
                let mut etype = String::from("DETERMINISTIC");
                let mut alg = String::from("AEAD_AES_256_CBC_HMAC_SHA_256");
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    if self.eat_kw("COLUMN_ENCRYPTION_KEY") {
                        self.expect_tok(&TokenKind::Eq)?;
                        cek = self.parse_identifier()?;
                    } else if self.eat_kw("ENCRYPTION_TYPE") {
                        self.expect_tok(&TokenKind::Eq)?;
                        etype = self.parse_ident_or_string()?.to_ascii_uppercase();
                    } else if self.eat_kw("ALGORITHM") {
                        self.expect_tok(&TokenKind::Eq)?;
                        alg = self.parse_ident_or_string()?;
                    } else {
                        self.advance();
                    }
                    let _ = self.eat_tok(&TokenKind::Comma);
                }
                self.expect_tok(&TokenKind::RParen)?;
                col.encrypted_with = Some((cek, etype, alg));
            } else if self.eat_kw("COLLATE") {
                col.collation = Some(self.parse_identifier()?);
            } else if self.eat_kw("NOT") {
                self.expect_kw("NULL")?;
                col.nullable = Some(false);
            } else if self.eat_kw("NULL") {
                col.nullable = Some(true);
            } else if self.eat_kw("IDENTITY") {
                if self.eat_tok(&TokenKind::LParen) {
                    let seed = self.parse_i64_lit()?;
                    self.expect_tok(&TokenKind::Comma)?;
                    let inc = self.parse_i64_lit()?;
                    self.expect_tok(&TokenKind::RParen)?;
                    col.identity = Some((seed, inc));
                } else {
                    col.identity = Some((1, 1));
                }
                let _ = self.eat_not_for_replication();
            } else if self.check_kw("CONSTRAINT") {
                let saved = self.pos;
                self.advance(); // CONSTRAINT
                let cname = self.parse_identifier()?;
                if self.eat_kw("PRIMARY") {
                    self.expect_kw("KEY")?;
                    let _ = self.eat_kw("CLUSTERED") || self.eat_kw("NONCLUSTERED");
                    if self.check_tok(&TokenKind::LParen) {
                        self.pos = saved;
                        break;
                    }
                    col.is_primary_key = true;
                    self.skip_index_constraint_tail()?;
                } else if self.eat_kw("UNIQUE") {
                    let _ = self.eat_kw("CLUSTERED") || self.eat_kw("NONCLUSTERED");
                    if self.check_tok(&TokenKind::LParen) {
                        self.pos = saved;
                        break;
                    }
                    col.is_unique = true;
                    self.skip_index_constraint_tail()?;
                } else if self.eat_kw("FOREIGN") {
                    self.expect_kw("KEY")?;
                    if self.check_tok(&TokenKind::LParen) {
                        self.pos = saved;
                        break;
                    }
                    self.expect_kw("REFERENCES")?;
                    col.references = Some(self.parse_fk_ref()?);
                    col.fk_constraint_name = Some(cname);
                    let _ = self.eat_not_for_replication();
                } else if self.eat_kw("DEFAULT") {
                    col.default = Some(self.parse_default_expr()?);
                } else if self.eat_kw("CHECK") {
                    let _ = self.eat_not_for_replication();
                    self.expect_tok(&TokenKind::LParen)?;
                    col.check_expr = Some(self.parse_expr()?);
                    col.check_constraint_name = Some(cname);
                    self.expect_tok(&TokenKind::RParen)?;
                } else if self.eat_kw("REFERENCES") {
                    col.references = Some(self.parse_fk_ref()?);
                    col.fk_constraint_name = Some(cname);
                    let _ = self.eat_not_for_replication();
                } else {
                    return Err(self.unexpected());
                }
            } else if self.eat_kw("DEFAULT") {
                col.default = Some(self.parse_default_expr()?);
            } else if self.eat_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                let _ = self.eat_kw("CLUSTERED") || self.eat_kw("NONCLUSTERED");
                col.is_primary_key = true;
                self.skip_index_constraint_tail()?;
            } else if self.eat_kw("UNIQUE") {
                let _ = self.eat_kw("CLUSTERED") || self.eat_kw("NONCLUSTERED");
                col.is_unique = true;
                self.skip_index_constraint_tail()?;
            } else if self.eat_kw("CHECK") {
                let _ = self.eat_not_for_replication();
                self.expect_tok(&TokenKind::LParen)?;
                col.check_expr = Some(self.parse_expr()?);
                self.expect_tok(&TokenKind::RParen)?;
            } else if self.eat_kw("FOREIGN") {
                self.expect_kw("KEY")?;
                self.expect_kw("REFERENCES")?;
                col.references = Some(self.parse_fk_ref()?);
                let _ = self.eat_not_for_replication();
            } else if self.eat_kw("REFERENCES") {
                col.references = Some(self.parse_fk_ref()?);
                let _ = self.eat_not_for_replication();
            } else if self.eat_kw("GENERATED") {
                self.expect_kw("ALWAYS")?;
                self.expect_kw("AS")?;
                self.expect_kw("ROW")?;
                if self.eat_kw("START") {
                    col.is_row_start = true;
                } else {
                    self.expect_kw("END")?;
                    col.is_row_end = true;
                }
                let _ = self.eat_kw("HIDDEN");
            } else {
                break;
            }
        }

        Ok(col)
    }

    fn parse_default_expr(&mut self) -> Result<Expr, SqlError> {
        if self.eat_tok(&TokenKind::LParen) {
            let e = self.parse_expr()?;
            self.expect_tok(&TokenKind::RParen)?;
            Ok(e)
        } else {
            self.parse_primary()
        }
    }

    fn parse_fk_ref(&mut self) -> Result<ForeignKeyRef, SqlError> {
        let table = self.parse_object_name()?;
        let columns = if self.eat_tok(&TokenKind::LParen) {
            let cols = self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            cols
        } else {
            Vec::new()
        };
        let mut on_delete = None;
        let mut on_update = None;
        while self.eat_kw("ON") {
            if self.eat_kw("DELETE") {
                on_delete = Some(self.parse_ref_action()?);
            } else if self.eat_kw("UPDATE") {
                on_update = Some(self.parse_ref_action()?);
            } else {
                return Err(self.unexpected());
            }
        }
        Ok(ForeignKeyRef {
            table,
            columns,
            on_delete,
            on_update,
        })
    }

    fn parse_ref_action(&mut self) -> Result<ReferentialAction, SqlError> {
        if self.eat_kw("CASCADE") {
            Ok(ReferentialAction::Cascade)
        } else if self.eat_kw("SET") {
            if self.eat_kw("NULL") {
                Ok(ReferentialAction::SetNull)
            } else if self.eat_kw("DEFAULT") {
                Ok(ReferentialAction::SetDefault)
            } else {
                Err(self.unexpected())
            }
        } else if self.eat_kw("NO") {
            self.expect_kw("ACTION")?;
            Ok(ReferentialAction::NoAction)
        } else {
            Err(self.unexpected())
        }
    }

    fn parse_table_constraint(&mut self) -> Result<TableConstraint, SqlError> {
        let name = if self.eat_kw("CONSTRAINT") {
            Some(self.parse_identifier()?)
        } else {
            None
        };

        if self.eat_kw("PRIMARY") {
            self.expect_kw("KEY")?;
            let _ = self.eat_kw("CLUSTERED") || self.eat_kw("NONCLUSTERED");
            self.expect_tok(&TokenKind::LParen)?;
            let columns = self.parse_index_col_names()?;
            self.expect_tok(&TokenKind::RParen)?;
            self.skip_index_constraint_tail()?;
            Ok(TableConstraint::PrimaryKey { name, columns })
        } else if self.eat_kw("UNIQUE") {
            let _ = self.eat_kw("CLUSTERED") || self.eat_kw("NONCLUSTERED");
            self.expect_tok(&TokenKind::LParen)?;
            let columns = self.parse_index_col_names()?;
            self.expect_tok(&TokenKind::RParen)?;
            self.skip_index_constraint_tail()?;
            Ok(TableConstraint::Unique { name, columns })
        } else if self.eat_kw("FOREIGN") {
            self.expect_kw("KEY")?;
            self.expect_tok(&TokenKind::LParen)?;
            let columns = self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            self.expect_kw("REFERENCES")?;
            let references = self.parse_fk_ref()?;
            let _ = self.eat_not_for_replication();
            Ok(TableConstraint::ForeignKey {
                name,
                columns,
                references,
            })
        } else if self.eat_kw("CHECK") {
            let _ = self.eat_not_for_replication();
            self.expect_tok(&TokenKind::LParen)?;
            let expr = self.parse_expr()?;
            self.expect_tok(&TokenKind::RParen)?;
            Ok(TableConstraint::Check { name, expr })
        } else if self.eat_kw("DEFAULT") {
            let expr = self.parse_default_expr()?;
            self.expect_kw("FOR")?;
            let column = self.parse_identifier()?;
            Ok(TableConstraint::Default { name, column, expr })
        } else {
            Err(self.unexpected())
        }
    }

    fn skip_index_constraint_tail(&mut self) -> Result<(), SqlError> {
        if self.eat_kw("WITH") {
            if self.eat_tok(&TokenKind::LParen) {
                self.skip_paren_contents()?;
            } else if self.eat_kw("FILLFACTOR") {
                self.expect_tok(&TokenKind::Eq)?;
                let _ = self.advance();
            }
        }
        if self.eat_kw("ON") {
            let _ = self.parse_ident_or_string()?;
            if self.eat_tok(&TokenKind::LParen) {
                self.skip_paren_contents()?;
            }
        }
        if self.eat_kw("FILESTREAM_ON") {
            let _ = self.parse_ident_or_string()?;
        }
        Ok(())
    }

    fn parse_index_col_names(&mut self) -> Result<Vec<String>, SqlError> {
        let mut cols = Vec::new();
        loop {
            cols.push(self.parse_identifier()?);
            let _ = self.eat_kw("ASC") || self.eat_kw("DESC");
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        Ok(cols)
    }

    fn parse_ident_list(&mut self) -> Result<Vec<String>, SqlError> {
        let mut cols = Vec::new();
        loop {
            cols.push(self.parse_identifier()?);
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        Ok(cols)
    }

    fn parse_drop(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("DROP")?;
        if self.eat_kw("DATABASE") {
            if self.eat_kw("ENCRYPTION") {
                self.expect_kw("KEY")?;
                return Ok(Stmt::DropDatabaseEncryptionKey);
            }
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            return Ok(Stmt::DropDatabase { name, if_exists });
        }
        if self.eat_kw("COLUMN") {
            if self.eat_kw("MASTER") {
                self.expect_kw("KEY")?;
                let name = self.parse_identifier()?;
                return Ok(Stmt::DropColumnMasterKey { name });
            }
            self.expect_kw("ENCRYPTION")?;
            self.expect_kw("KEY")?;
            let name = self.parse_identifier()?;
            return Ok(Stmt::DropColumnEncryptionKey { name });
        }
        if self.eat_kw("SCHEMA") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            return Ok(Stmt::DropSchema { name, if_exists });
        }
        if self.eat_kw("LOGIN") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            return Ok(Stmt::DropLogin { name, if_exists });
        }
        if self.eat_kw("TABLE") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_object_name()?];
            while self.eat_tok(&TokenKind::Comma) {
                names.push(self.parse_object_name()?);
            }
            if names.len() == 1 {
                return Ok(Stmt::DropTable {
                    name: names.pop().expect("len 1"),
                    if_exists,
                });
            }
            return Ok(Stmt::DropTables { names, if_exists });
        }
        if self.eat_kw("VIEW") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_object_name()?];
            while self.eat_tok(&TokenKind::Comma) {
                names.push(self.parse_object_name()?);
            }
            if names.len() == 1 {
                return Ok(Stmt::DropView {
                    name: names.pop().expect("len 1"),
                    if_exists,
                });
            }
            return Ok(Stmt::BeginEnd(
                names
                    .into_iter()
                    .map(|name| Stmt::DropView { name, if_exists })
                    .collect(),
            ));
        }
        if self.eat_kw("PROCEDURE") || self.eat_kw("PROC") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_object_name()?];
            while self.eat_tok(&TokenKind::Comma) {
                names.push(self.parse_object_name()?);
            }
            if names.len() == 1 {
                return Ok(Stmt::DropProcedure {
                    name: names.pop().expect("len 1"),
                    if_exists,
                });
            }
            return Ok(Stmt::BeginEnd(
                names
                    .into_iter()
                    .map(|name| Stmt::DropProcedure { name, if_exists })
                    .collect(),
            ));
        }
        if self.eat_kw("FUNCTION") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![{
                let obj = self.parse_object_name()?;
                if self.eat_tok(&TokenKind::LParen) {
                    self.expect_tok(&TokenKind::RParen)?;
                }
                obj
            }];
            while self.eat_tok(&TokenKind::Comma) {
                let obj = self.parse_object_name()?;
                if self.eat_tok(&TokenKind::LParen) {
                    self.expect_tok(&TokenKind::RParen)?;
                }
                names.push(obj);
            }
            if names.len() == 1 {
                return Ok(Stmt::DropFunction {
                    name: names.pop().expect("len 1"),
                    if_exists,
                });
            }
            return Ok(Stmt::BeginEnd(
                names
                    .into_iter()
                    .map(|name| Stmt::DropFunction { name, if_exists })
                    .collect(),
            ));
        }
        if self.eat_kw("TRIGGER") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_object_name()?];
            while self.eat_tok(&TokenKind::Comma) {
                names.push(self.parse_object_name()?);
            }
            let scope = if self.eat_kw("ON") {
                Some(self.parse_trigger_scope()?)
            } else {
                None
            };
            if names.len() == 1 {
                return Ok(Stmt::DropTrigger {
                    name: names.pop().expect("len 1"),
                    if_exists,
                    scope,
                });
            }
            return Ok(Stmt::BeginEnd(
                names
                    .into_iter()
                    .map(|name| Stmt::DropTrigger {
                        name,
                        if_exists,
                        scope: scope.clone(),
                    })
                    .collect(),
            ));
        }
        if self.eat_kw("SEQUENCE") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_object_name()?;
            return Ok(Stmt::DropSequence { name, if_exists });
        }
        if self.eat_kw("TYPE") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_object_name()?;
            return Ok(Stmt::DropType { name, if_exists });
        }
        if self.eat_kw("PARTITION") {
            if self.eat_kw("FUNCTION") {
                let name = self.parse_identifier()?;
                return Ok(Stmt::DropPartitionFunction { name });
            }
            if self.eat_kw("SCHEME") {
                let name = self.parse_identifier()?;
                return Ok(Stmt::DropPartitionScheme { name });
            }
            return Err(self.unexpected());
        }
        if self.eat_kw("SYNONYM") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_object_name()?;
            return Ok(Stmt::DropSynonym { name, if_exists });
        }
        if self.eat_kw("MESSAGE") {
            self.expect_kw("TYPE")?;
            let name = self.parse_ident_or_string()?;
            return Ok(Stmt::DropMessageType { name });
        }
        if self.eat_kw("CONTRACT") {
            let name = self.parse_ident_or_string()?;
            return Ok(Stmt::DropContract { name });
        }
        if self.eat_kw("QUEUE") {
            let name = self.parse_object_name()?;
            return Ok(Stmt::DropQueue { name });
        }
        if self.eat_kw("SERVICE") {
            let name = self.parse_ident_or_string()?;
            return Ok(Stmt::DropService { name });
        }
        if self.eat_kw("USER") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            return Ok(Stmt::DropUser { name, if_exists });
        }
        if self.eat_kw("SYMMETRIC") {
            self.expect_kw("KEY")?;
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            let _ = self.eat_kw("REMOVE") && self.eat_kw("PROVIDER") && self.eat_kw("KEY");
            return Ok(Stmt::DropSymmetricKey { name, if_exists });
        }
        if self.eat_kw("ASYMMETRIC") {
            self.expect_kw("KEY")?;
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            let _ = self.eat_kw("REMOVE") && self.eat_kw("PROVIDER") && self.eat_kw("KEY");
            return Ok(Stmt::DropAsymmetricKey { name, if_exists });
        }
        if self.eat_kw("APPLICATION") {
            self.expect_kw("ROLE")?;
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            return Ok(Stmt::DropApplicationRole { name, if_exists });
        }
        if self.eat_kw("ROLE") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            return Ok(Stmt::DropRole { name, if_exists });
        }
        if self.eat_kw("SERVER") && self.eat_kw("ROLE") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            return Ok(Stmt::DropServerRole { name, if_exists });
        }
        if self.eat_kw("SECURITY") {
            self.expect_kw("POLICY")?;
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_object_name()?;
            return Ok(Stmt::DropSecurityPolicy { name, if_exists });
        }
        if self.eat_kw("FULLTEXT") {
            if self.eat_kw("CATALOG") {
                let name = self.parse_identifier()?;
                return Ok(Stmt::DropFullTextCatalog { name });
            }
            if self.eat_kw("INDEX") {
                self.expect_kw("ON")?;
                let table = self.parse_object_name()?;
                return Ok(Stmt::DropFullTextIndex { table });
            }
            return Err(self.unexpected());
        }
        if self.eat_kw("STATISTICS") {
            let mut targets = Vec::new();
            loop {
                let mut obj = self.parse_object_name()?;
                if obj.parts.len() < 2 {
                    return Err(SqlError::syntax(
                        "DROP STATISTICS requires <table>.<statistics_name>.",
                        1,
                    ));
                }
                let stat_name = obj.parts.pop().unwrap_or_default();
                targets.push((obj, stat_name));
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            return Ok(Stmt::DropStatistics { targets });
        }
        if self.eat_kw("INDEX") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            let table = if self.eat_kw("ON") {
                Some(self.parse_object_name()?)
            } else {
                None
            };
            return Ok(Stmt::DropIndex {
                name,
                table,
                if_exists,
            });
        }
        Err(self.unexpected())
    }

    fn parse_if_exists(&mut self) -> Result<bool, SqlError> {
        if self.eat_kw("IF") {
            self.expect_kw("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_view_def(&mut self, start_tok_idx: usize, or_alter: bool) -> Result<Stmt, SqlError> {
        let name = self.parse_object_name()?;
        let columns = if self.eat_tok(&TokenKind::LParen) {
            let cols = self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            cols
        } else {
            Vec::new()
        };
        if self.eat_kw("WITH") {
            loop {
                let _ = self.parse_identifier()?;
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect_kw("AS")?;
        let query = if self.eat_kw("WITH") {
            let ctes = self.parse_cte_list()?;
            let mut q = self.parse_select()?;
            if q.ctes.is_empty() {
                q.ctes = ctes;
            }
            Box::new(q)
        } else {
            Box::new(self.parse_select()?)
        };
        if self.check_kw("WITH") && self.check_kw_at(1, "CHECK") {
            self.advance();
            self.expect_kw("CHECK")?;
            self.expect_kw("OPTION")?;
        }
        let raw_sql = self.slice_raw(start_tok_idx, self.pos);
        Ok(Stmt::CreateView(CreateViewStmt {
            name,
            or_alter,
            columns,
            query,
            raw_sql,
        }))
    }

    fn parse_procedure_def(&mut self, start_tok_idx: usize, or_alter: bool) -> Result<Stmt, SqlError> {
        let name = self.parse_object_name()?;
        let has_parens = self.eat_tok(&TokenKind::LParen);
        let mut params = Vec::new();
        if has_parens || matches!(self.peek(), Some(Token { kind: TokenKind::Var(_), .. })) {
            if !(has_parens && self.check_tok(&TokenKind::RParen)) {
                loop {
                    let pname = match self.advance() {
                        Some(Token {
                            kind: TokenKind::Var(v),
                            ..
                        }) => v.clone(),
                        _ => return Err(self.unexpected()),
                    };
                    let _ = self.eat_kw("AS");
                    let mut is_cursor = false;
                    let (sql_type, table_type) = if self.eat_kw("CURSOR") {
                        is_cursor = true;
                        let _ = self.eat_kw("VARYING");
                        (SqlType::NVarChar(None), None)
                    } else {
                        let saved = self.pos;
                        match self.parse_sql_type() {
                            Ok(ty) => (ty, None),
                            Err(_) => {
                                self.pos = saved;
                                (SqlType::NVarChar(None), Some(self.parse_object_name()?))
                            }
                        }
                    };
                    if !is_cursor {
                        let _ = self.eat_kw("VARYING");
                        if self.eat_kw("NOT") {
                            self.expect_kw("NULL")?;
                        } else {
                            let _ = self.eat_kw("NULL");
                        }
                    }
                    let default = if !is_cursor && self.eat_tok(&TokenKind::Eq) {
                        Some(self.parse_expr()?)
                    } else {
                        None
                    };
                    let mut is_output = self.eat_kw("OUTPUT") || self.eat_kw("OUT");
                    let is_readonly = self.eat_kw("READONLY");
                    if !is_output {
                        is_output = self.eat_kw("OUTPUT") || self.eat_kw("OUT");
                    }
                    params.push(ProcParam {
                        name: pname,
                        sql_type,
                        default,
                        is_output,
                        table_type,
                        is_readonly,
                        is_cursor,
                    });
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            if has_parens {
                self.expect_tok(&TokenKind::RParen)?;
            }
        }
        self.skip_module_with_options();
        self.expect_kw("AS")?;
        let body = if self.is_block_begin() {
            vec![self.parse_begin()?]
        } else {
            self.parse_stmt_list(true)?
        };
        let raw_sql = self.slice_raw(start_tok_idx, self.pos);
        Ok(Stmt::CreateProcedure(CreateProcedureStmt {
            name,
            or_alter,
            params,
            body,
            raw_sql,
        }))
    }

    fn parse_function_def(&mut self, start_tok_idx: usize, or_alter: bool) -> Result<Stmt, SqlError> {
        let name = self.parse_object_name()?;
        self.expect_tok(&TokenKind::LParen)?;
        let mut params = Vec::new();
        if !self.check_tok(&TokenKind::RParen) {
            loop {
                let pname = match self.advance() {
                    Some(Token {
                        kind: TokenKind::Var(v),
                        ..
                    }) => v.clone(),
                    _ => return Err(self.unexpected()),
                };
                let _ = self.eat_kw("AS");
                let sql_type = self.parse_sql_type_or_alias()?;
                let _ = self.eat_kw("VARYING");
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                } else {
                    let _ = self.eat_kw("NULL");
                }
                let default = if self.eat_tok(&TokenKind::Eq) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                let is_readonly = self.eat_kw("READONLY");
                params.push(ProcParam {
                    name: pname,
                    sql_type,
                    default,
                    is_output: false,
                    table_type: None,
                    is_readonly,
                    is_cursor: false,
                });
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect_tok(&TokenKind::RParen)?;
        self.expect_kw("RETURNS")?;
        let kind = if self.eat_kw("TABLE") {
            self.skip_module_with_options();
            self.expect_kw("AS")?;
            self.expect_kw("RETURN")?;
            let query = if self.eat_tok(&TokenKind::LParen) {
                let q = Box::new(self.parse_select()?);
                self.expect_tok(&TokenKind::RParen)?;
                q
            } else {
                Box::new(self.parse_select()?)
            };
            FunctionKind::InlineTable { query }
        } else if matches!(self.peek(), Some(Token { kind: TokenKind::Var(_), .. })) {
            let return_var = match self.advance() {
                Some(Token {
                    kind: TokenKind::Var(v),
                    ..
                }) => v.clone(),
                _ => unreachable!(),
            };
            self.expect_kw("TABLE")?;
            let (columns, constraints, _) = self.parse_table_body()?;
            self.skip_module_with_options();
            let _ = self.eat_kw("AS");
            let body = if self.is_block_begin() {
                vec![self.parse_begin()?]
            } else {
                self.parse_stmt_list(true)?
            };
            FunctionKind::MultiStatementTable {
                return_var,
                columns,
                constraints,
                body,
            }
        } else {
            let return_type = self.parse_sql_type_or_alias()?;
            self.skip_module_with_options();
            let _ = self.eat_kw("AS");
            let body = if self.is_block_begin() {
                vec![self.parse_begin()?]
            } else {
                self.parse_stmt_list(true)?
            };
            FunctionKind::Scalar { return_type, body }
        };
        let raw_sql = self.slice_raw(start_tok_idx, self.pos);
        Ok(Stmt::CreateFunction(CreateFunctionStmt {
            name,
            or_alter,
            params,
            kind,
            raw_sql,
        }))
    }

    fn parse_trigger_scope(&mut self) -> Result<TriggerScope, SqlError> {
        if self.eat_kw("DATABASE") {
            Ok(TriggerScope::Database)
        } else if self.eat_kw("ALL") {
            self.expect_kw("SERVER")?;
            Ok(TriggerScope::AllServer)
        } else {
            Ok(TriggerScope::Table(self.parse_object_name()?))
        }
    }

    fn parse_trigger_def(&mut self, start_tok_idx: usize, or_alter: bool) -> Result<Stmt, SqlError> {
        let name = self.parse_object_name()?;
        self.expect_kw("ON")?;
        let scope = self.parse_trigger_scope()?;
        let table = match &scope {
            TriggerScope::Table(t) => t.clone(),
            TriggerScope::Database => ObjectName::single("DATABASE"),
            TriggerScope::AllServer => ObjectName::single("ALL SERVER"),
        };
        let mut is_instead_of = false;
        if self.eat_kw("AFTER") || self.eat_kw("FOR") {
            // accepted
        } else if self.eat_kw("INSTEAD") {
            self.expect_kw("OF")?;
            is_instead_of = true;
        } else {
            return Err(self.unexpected());
        }
        let mut events = Vec::new();
        let mut ddl_events = Vec::new();
        let mut seen_ins = false;
        let mut seen_upd = false;
        let mut seen_del = false;
        loop {
            if matches!(scope, TriggerScope::Table(_)) {
                if self.eat_kw("INSERT") {
                    if seen_ins {
                        return Err(SqlError::new(
                            1034,
                            15,
                            1,
                            "Syntax error: Duplicate specification of the action \"INSERT\" in the trigger declaration.",
                        ));
                    }
                    seen_ins = true;
                    events.push(TriggerEvent::Insert);
                } else if self.eat_kw("UPDATE") {
                    if seen_upd {
                        return Err(SqlError::new(
                            1034,
                            15,
                            1,
                            "Syntax error: Duplicate specification of the action \"UPDATE\" in the trigger declaration.",
                        ));
                    }
                    seen_upd = true;
                    events.push(TriggerEvent::Update);
                } else if self.eat_kw("DELETE") {
                    if seen_del {
                        return Err(SqlError::new(
                            1034,
                            15,
                            1,
                            "Syntax error: Duplicate specification of the action \"DELETE\" in the trigger declaration.",
                        ));
                    }
                    seen_del = true;
                    events.push(TriggerEvent::Delete);
                } else {
                    return Err(self.unexpected());
                }
            } else {
                let ev_name = self.parse_identifier()?.to_ascii_uppercase();
                ddl_events.push(ev_name);
            }
            if !self.eat_tok(&TokenKind::Comma) {
                break;
            }
        }
        let _ = self.eat_not_for_replication();
        self.skip_module_with_options();
        self.expect_kw("AS")?;
        let body = if self.is_block_begin() {
            vec![self.parse_begin()?]
        } else {
            self.parse_stmt_list(true)?
        };
        let raw_sql = self.slice_raw(start_tok_idx, self.pos);
        Ok(Stmt::CreateTrigger(CreateTriggerStmt {
            name,
            or_alter,
            table,
            scope,
            events,
            ddl_events,
            is_instead_of,
            body,
            raw_sql,
        }))
    }

    fn parse_alter(&mut self) -> Result<Stmt, SqlError> {
        let start_tok_idx = self.pos;
        self.expect_kw("ALTER")?;
        if self.eat_kw("VIEW") {
            return self.parse_view_def(start_tok_idx, true);
        }
        if self.eat_kw("PROCEDURE") || self.eat_kw("PROC") {
            return self.parse_procedure_def(start_tok_idx, true);
        }
        if self.eat_kw("FUNCTION") {
            return self.parse_function_def(start_tok_idx, true);
        }
        if self.eat_kw("TRIGGER") {
            return self.parse_trigger_def(start_tok_idx, true);
        }
        if self.eat_kw("SEQUENCE") {
            let name = self.parse_object_name()?;
            let mut restart_with = None;
            let mut increment_by = None;
            let mut min_value = None;
            let mut max_value = None;
            let mut cycle = None;
            while !self.is_stmt_end() {
                if self.eat_kw("RESTART") {
                    if self.eat_kw("WITH") {
                        restart_with = Some(Some(self.parse_i64_lit()?));
                    } else {
                        restart_with = Some(None);
                    }
                } else if self.eat_kw("INCREMENT") {
                    self.expect_kw("BY")?;
                    increment_by = Some(self.parse_i64_lit()?);
                } else if self.eat_kw("MINVALUE") {
                    min_value = Some(Some(self.parse_i64_lit()?));
                } else if self.eat_kw("MAXVALUE") {
                    max_value = Some(Some(self.parse_i64_lit()?));
                } else if self.eat_kw("CYCLE") {
                    cycle = Some(true);
                } else if self.eat_kw("NO") {
                    if self.eat_kw("MINVALUE") {
                        min_value = Some(None);
                    } else if self.eat_kw("MAXVALUE") {
                        max_value = Some(None);
                    } else if self.eat_kw("CYCLE") {
                        cycle = Some(false);
                    } else {
                        return Err(self.unexpected());
                    }
                } else if self.eat_kw("CACHE") || self.eat_kw("START") {
                    let _ = self.eat_kw("WITH");
                    if !self.is_stmt_end() {
                        let _ = self.parse_i64_lit();
                    }
                } else {
                    break;
                }
            }
            return Ok(Stmt::AlterSequence {
                name,
                restart_with,
                increment_by,
                min_value,
                max_value,
                cycle,
            });
        }
        if self.eat_kw("SCHEMA") {
            let target_schema = self.parse_identifier()?;
            self.expect_kw("TRANSFER")?;
            if (self.check_kw("OBJECT")
                || self.check_kw("TYPE")
                || self.check_kw("XML"))
                && matches!(
                    self.peek_n(1),
                    Some(Token {
                        kind: TokenKind::ColonColon,
                        ..
                    })
                )
            {
                self.advance();
                self.advance();
            }
            let object = self.parse_object_name()?;
            return Ok(Stmt::AlterSchemaTransfer {
                target_schema,
                object,
            });
        }
        if self.eat_kw("USER") {
            let name = self.parse_identifier()?;
            self.expect_kw("WITH")?;
            let mut new_name = None;
            let mut default_schema = None;
            loop {
                if self.eat_kw("NAME") {
                    self.expect_tok(&TokenKind::Eq)?;
                    new_name = Some(self.parse_identifier()?);
                } else if self.eat_kw("DEFAULT_SCHEMA") {
                    self.expect_tok(&TokenKind::Eq)?;
                    if self.eat_kw("NULL") {
                        default_schema = Some(None);
                    } else {
                        default_schema = Some(Some(self.parse_identifier()?));
                    }
                } else if self.eat_kw("LOGIN") {
                    self.expect_tok(&TokenKind::Eq)?;
                    let _ = self.parse_identifier()?;
                } else {
                    return Err(self.unexpected());
                }
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            return Ok(Stmt::AlterUser {
                name,
                new_name,
                default_schema,
            });
        }
        if self.eat_kw("INDEX") {
            let index_name = if self.eat_kw("ALL") {
                None
            } else {
                Some(self.parse_identifier()?)
            };
            self.expect_kw("ON")?;
            let table = self.parse_object_name()?;
            let action = if self.eat_kw("REBUILD") {
                AlterIndexAction::Rebuild
            } else if self.eat_kw("REORGANIZE") {
                AlterIndexAction::Reorganize
            } else if self.eat_kw("DISABLE") {
                AlterIndexAction::Disable
            } else {
                return Err(self.unexpected());
            };
            if self.eat_kw("WITH") && self.eat_tok(&TokenKind::LParen) {
                let mut depth = 1usize;
                while depth > 0 && self.peek().is_some() {
                    if self.eat_tok(&TokenKind::LParen) {
                        depth += 1;
                    } else if self.eat_tok(&TokenKind::RParen) {
                        depth -= 1;
                    } else {
                        self.advance();
                    }
                }
            }
            return Ok(Stmt::AlterIndex {
                index_name,
                table,
                action,
            });
        }
        if self.eat_kw("PARTITION") {
            if self.eat_kw("FUNCTION") {
                let name = self.parse_identifier()?;
                if self.eat_tok(&TokenKind::LParen) {
                    self.expect_tok(&TokenKind::RParen)?;
                }
                let mut split_value = None;
                let mut merge_value = None;
                if self.eat_kw("SPLIT") {
                    self.expect_kw("RANGE")?;
                    self.expect_tok(&TokenKind::LParen)?;
                    split_value = Some(self.parse_expr()?);
                    self.expect_tok(&TokenKind::RParen)?;
                } else if self.eat_kw("MERGE") {
                    self.expect_kw("RANGE")?;
                    self.expect_tok(&TokenKind::LParen)?;
                    merge_value = Some(self.parse_expr()?);
                    self.expect_tok(&TokenKind::RParen)?;
                } else {
                    return Err(self.unexpected());
                }
                return Ok(Stmt::AlterPartitionFunction {
                    name,
                    split_value,
                    merge_value,
                });
            }
            if self.eat_kw("SCHEME") {
                let name = self.parse_identifier()?;
                self.expect_kw("NEXT")?;
                self.expect_kw("USED")?;
                let next_used = if self.is_stmt_end() {
                    None
                } else {
                    Some(self.parse_identifier()?)
                };
                return Ok(Stmt::AlterPartitionScheme { name, next_used });
            }
            return Err(self.unexpected());
        }
        if self.eat_kw("LOGIN") {
            let name = self.parse_identifier()?;
            let mut password = None;
            let mut enable = None;
            let mut default_database = None;
            if self.eat_kw("WITH") {
                loop {
                    if self.eat_kw("PASSWORD") {
                        self.expect_tok(&TokenKind::Eq)?;
                        password = match self.advance() {
                            Some(Token {
                                kind: TokenKind::StringLit { value, .. },
                                ..
                            }) => Some(value.clone()),
                            Some(Token {
                                kind: TokenKind::HexLit(bytes),
                                ..
                            }) => Some(format!(
                                "0x{}",
                                bytes.iter().map(|b| format!("{b:02X}")).collect::<String>()
                            )),
                            _ => return Err(self.unexpected()),
                        };
                        while self.eat_kw("HASHED") || self.eat_kw("MUST_CHANGE") || self.eat_kw("UNLOCK") {
                        }
                    } else if self.eat_kw("DEFAULT_DATABASE") {
                        self.expect_tok(&TokenKind::Eq)?;
                        default_database = Some(self.parse_ident_or_string()?);
                    } else if self.eat_kw("NO") && self.eat_kw("CREDENTIAL") {
                        // NO CREDENTIAL flag
                    } else if self.eat_kw("MUST_CHANGE")
                        || self.eat_kw("HASHED")
                        || self.eat_kw("UNLOCK")
                    {
                        // standalone flag
                    } else if !self.is_stmt_end() {
                        let _key = self.parse_identifier()?;
                        if self.eat_tok(&TokenKind::Eq) && !self.is_stmt_end() {
                            let _ = self.advance();
                        }
                    }
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            } else if self.eat_kw("ENABLE") {
                enable = Some(true);
            } else if self.eat_kw("DISABLE") {
                enable = Some(false);
            }
            return Ok(Stmt::AlterLogin {
                name,
                password,
                enable,
                default_database,
            });
        }
        if self.eat_kw("AUTHORIZATION") {
            self.expect_kw("ON")?;
            if (self.check_kw("DATABASE")
                || self.check_kw("SCHEMA")
                || self.check_kw("OBJECT")
                || self.check_kw("LOGIN")
                || self.check_kw("ROLE")
                || self.check_kw("TYPE"))
                && matches!(
                    self.peek_n(1),
                    Some(Token {
                        kind: TokenKind::ColonColon | TokenKind::Colon,
                        ..
                    })
                )
            {
                self.advance();
                if !self.eat_tok(&TokenKind::ColonColon) {
                    self.advance();
                    let _ = self.eat_tok(&TokenKind::Colon);
                }
            }
            let target = self.parse_object_name()?.display();
            self.expect_kw("TO")?;
            let principal = self.parse_identifier()?;
            return Ok(Stmt::AlterAuthorization { target, principal });
        }
        if self.eat_kw("DATABASE") {
            let name = self.parse_identifier()?;
            let mut compatibility_level = None;
            let mut allow_snapshot_isolation = None;
            let mut read_committed_snapshot = None;
            let mut change_tracking: Option<bool> = None;
            let mut change_tracking_retention_minutes: Option<i64> = None;
            let mut change_tracking_auto_cleanup: Option<bool> = None;
            let mut encryption: Option<bool> = None;
            while !self.is_eof()
                && !self.check_tok(&TokenKind::Semicolon)
                && !self.check_kw("GO")
                && !self.check_kw("END")
                && !self.check_kw("ELSE")
                && !self.check_kw("CATCH")
            {
                if self.eat_kw("COMPATIBILITY_LEVEL") {
                    let _ = self.eat_tok(&TokenKind::Eq);
                    if let Ok(lvl) = self.parse_i64_lit() {
                        compatibility_level = Some(lvl as i32);
                    }
                } else if self.eat_kw("ALLOW_SNAPSHOT_ISOLATION") {
                    allow_snapshot_isolation = Some(self.eat_kw("ON"));
                    if allow_snapshot_isolation == Some(false) {
                        let _ = self.eat_kw("OFF");
                    }
                } else if self.eat_kw("READ_COMMITTED_SNAPSHOT") {
                    read_committed_snapshot = Some(self.eat_kw("ON"));
                    if read_committed_snapshot == Some(false) {
                        let _ = self.eat_kw("OFF");
                    }
                } else if self.eat_kw("CHANGE_TRACKING") {
                    let _ = self.eat_tok(&TokenKind::Eq);
                    let on = self.eat_kw("ON");
                    if !on {
                        let _ = self.eat_kw("OFF");
                    }
                    change_tracking = Some(on);
                    if self.eat_tok(&TokenKind::LParen) {
                        while !self.eat_tok(&TokenKind::RParen) && !self.is_eof() {
                            if self.eat_kw("CHANGE_RETENTION") {
                                let _ = self.eat_tok(&TokenKind::Eq);
                                let num = self.parse_i64_lit().unwrap_or(48);
                                let unit = self.parse_identifier().unwrap_or_else(|_| "HOURS".into());
                                let mins = if unit.eq_ignore_ascii_case("DAYS") || unit.eq_ignore_ascii_case("DAY") {
                                    num * 24 * 60
                                } else if unit.eq_ignore_ascii_case("HOURS") || unit.eq_ignore_ascii_case("HOUR") {
                                    num * 60
                                } else {
                                    num
                                };
                                change_tracking_retention_minutes = Some(mins.max(0));
                            } else if self.eat_kw("AUTO_CLEANUP") {
                                let _ = self.eat_tok(&TokenKind::Eq);
                                let ac = self.eat_kw("ON");
                                if !ac {
                                    let _ = self.eat_kw("OFF");
                                }
                                change_tracking_auto_cleanup = Some(ac);
                            } else {
                                self.advance();
                            }
                            let _ = self.eat_tok(&TokenKind::Comma);
                        }
                    }
                } else if self.eat_kw("ENCRYPTION") {
                    let on = self.eat_kw("ON");
                    if !on {
                        let _ = self.eat_kw("OFF");
                    }
                    encryption = Some(on);
                } else {
                    self.advance();
                }
            }
            if compatibility_level.is_some()
                || allow_snapshot_isolation.is_some()
                || read_committed_snapshot.is_some()
                || change_tracking.is_some()
                || encryption.is_some()
            {
                return Ok(Stmt::AlterDatabase {
                    name,
                    compatibility_level,
                    allow_snapshot_isolation,
                    read_committed_snapshot,
                    change_tracking,
                    change_tracking_retention_minutes,
                    change_tracking_auto_cleanup,
                    encryption,
                });
            }
            return Ok(Stmt::NoOp);
        }
        if self.eat_kw("APPLICATION") {
            self.expect_kw("ROLE")?;
            let name = self.parse_identifier()?;
            self.expect_kw("WITH")?;
            let mut new_name = None;
            let mut password = None;
            let mut default_schema = None;
            loop {
                if self.eat_kw("NAME") {
                    self.expect_tok(&TokenKind::Eq)?;
                    new_name = Some(self.parse_identifier()?);
                } else if self.eat_kw("PASSWORD") {
                    self.expect_tok(&TokenKind::Eq)?;
                    password = Some(self.parse_ident_or_string()?);
                } else if self.eat_kw("DEFAULT_SCHEMA") {
                    self.expect_tok(&TokenKind::Eq)?;
                    default_schema = Some(self.parse_identifier()?);
                } else {
                    return Err(self.unexpected());
                }
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            return Ok(Stmt::AlterApplicationRole {
                name,
                new_name,
                password,
                default_schema,
            });
        }
        if self.eat_kw("ROLE") {
            let role = self.parse_identifier()?;
            let add = if self.eat_kw("ADD") {
                true
            } else {
                self.expect_kw("DROP")?;
                false
            };
            self.expect_kw("MEMBER")?;
            let member = self.parse_identifier()?;
            return Ok(Stmt::AlterRole { role, add, member });
        }
        if self.eat_kw("SERVER") && self.eat_kw("ROLE") {
            let role = self.parse_identifier()?;
            let add = if self.eat_kw("ADD") {
                true
            } else {
                self.expect_kw("DROP")?;
                false
            };
            self.expect_kw("MEMBER")?;
            let member = self.parse_identifier()?;
            return Ok(Stmt::AlterServerRole { role, add, member });
        }
        if self.eat_kw("QUEUE") {
            let name = self.parse_object_name()?;
            let (activation_status, activation_proc, max_readers) =
                self.parse_queue_with_activation()?;
            return Ok(Stmt::AlterQueue {
                name,
                activation_status,
                activation_proc,
                max_readers,
            });
        }
        self.expect_kw("TABLE")?;
        let name = self.parse_object_name()?;
        let mut actions = Vec::new();
        let with_check = if self.eat_kw("WITH") {
            if self.eat_kw("CHECK") {
                Some(true)
            } else {
                self.expect_kw("NOCHECK")?;
                Some(false)
            }
        } else {
            None
        };
        if self.eat_kw("CHECK") {
            self.expect_kw("CONSTRAINT")?;
            let constraint = if self.eat_kw("ALL") {
                None
            } else {
                Some(self.parse_identifier()?)
            };
            actions.push(AlterTableAction::ToggleConstraint {
                with_check,
                enable: true,
                constraint,
            });
        } else if self.eat_kw("NOCHECK") {
            self.expect_kw("CONSTRAINT")?;
            let constraint = if self.eat_kw("ALL") {
                None
            } else {
                Some(self.parse_identifier()?)
            };
            actions.push(AlterTableAction::ToggleConstraint {
                with_check,
                enable: false,
                constraint,
            });
        } else if self.eat_kw("ADD") {
            if self.check_kw("CONSTRAINT")
                || self.check_kw("PRIMARY")
                || self.check_kw("UNIQUE")
                || self.check_kw("FOREIGN")
                || self.check_kw("CHECK")
                || self.check_kw("DEFAULT")
            {
                let c = self.parse_table_constraint()?;
                if let Some(wc) = with_check {
                    actions.push(AlterTableAction::AddConstraintWithCheck {
                        constraint: c,
                        with_check: wc,
                    });
                } else {
                    actions.push(AlterTableAction::AddConstraint(c));
                }
            } else {
                loop {
                    actions.push(AlterTableAction::AddColumn(self.parse_column_def()?));
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            }
        } else if self.eat_kw("ALTER") {
            self.expect_kw("COLUMN")?;
            let col_name = self.parse_identifier()?;
            if self.eat_kw("ADD") && self.eat_kw("MASKED") {
                self.expect_kw("WITH")?;
                self.expect_tok(&TokenKind::LParen)?;
                self.expect_kw("FUNCTION")?;
                self.expect_tok(&TokenKind::Eq)?;
                let mf = self.parse_ident_or_string()?;
                self.expect_tok(&TokenKind::RParen)?;
                actions.push(AlterTableAction::AlterColumnMask {
                    column: col_name,
                    masking_function: Some(mf),
                });
            } else if self.eat_kw("DROP") && self.eat_kw("MASKED") {
                actions.push(AlterTableAction::AlterColumnMask {
                    column: col_name,
                    masking_function: None,
                });
            } else {
                // Re-parse full column def after putting back? Parse rest directly:
                let mut col = ColumnDef {
                    name: col_name,
                    sql_type: self.parse_sql_type_or_alias()?,
                    nullable: None,
                    identity: None,
                    default: None,
                    is_primary_key: false,
                    is_unique: false,
                    references: None,
                    collation: None,
                    computed_expr: None,
                    persisted: false,
                    check_expr: None,
                    is_row_start: false,
                    is_row_end: false,
                    masking_function: None,
                    encrypted_with: None,
                    fk_constraint_name: None,
                    check_constraint_name: None,
                };
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                    col.nullable = Some(false);
                } else if self.eat_kw("NULL") {
                    col.nullable = Some(true);
                }
                actions.push(AlterTableAction::AlterColumn(col));
            }
        } else if self.eat_kw("DROP") {
            if self.eat_kw("COLUMN") {
                loop {
                    actions.push(AlterTableAction::DropColumn(self.parse_identifier()?));
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            } else if self.eat_kw("CONSTRAINT") {
                actions.push(AlterTableAction::DropConstraint(self.parse_identifier()?));
            } else {
                return Err(self.unexpected());
            }
        } else if self.eat_kw("SET") {
            self.expect_tok(&TokenKind::LParen)?;
            self.expect_kw("SYSTEM_VERSIONING")?;
            self.expect_tok(&TokenKind::Eq)?;
            let enabled = self.eat_kw("ON");
            if !enabled {
                self.expect_kw("OFF")?;
            }
            let mut history_table = None;
            if self.eat_tok(&TokenKind::LParen) {
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    if self.eat_kw("HISTORY_TABLE") {
                        self.expect_tok(&TokenKind::Eq)?;
                        history_table = Some(self.parse_object_name()?);
                    } else {
                        self.advance();
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
            }
            self.expect_tok(&TokenKind::RParen)?;
            actions.push(AlterTableAction::SetSystemVersioning {
                enabled,
                history_table,
            });
        } else if self.eat_kw("ENABLE") {
            if self.eat_kw("TRIGGER") {
                let triggers = if self.eat_kw("ALL") {
                    None
                } else {
                    let mut list = vec![self.parse_object_name()?];
                    while self.eat_tok(&TokenKind::Comma) {
                        list.push(self.parse_object_name()?);
                    }
                    Some(list)
                };
                return Ok(Stmt::ToggleTrigger {
                    enable: true,
                    triggers,
                    scope: TriggerScope::Table(name),
                });
            }
            self.expect_kw("CHANGE_TRACKING")?;
            let mut track_columns_updated = false;
            if self.eat_kw("WITH") {
                self.expect_tok(&TokenKind::LParen)?;
                if self.eat_kw("TRACK_COLUMNS_UPDATED") {
                    self.expect_tok(&TokenKind::Eq)?;
                    track_columns_updated = self.eat_kw("ON");
                    if !track_columns_updated {
                        self.expect_kw("OFF")?;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
            }
            actions.push(AlterTableAction::EnableChangeTracking {
                track_columns_updated,
            });
        } else if self.eat_kw("DISABLE") {
            if self.eat_kw("TRIGGER") {
                let triggers = if self.eat_kw("ALL") {
                    None
                } else {
                    let mut list = vec![self.parse_object_name()?];
                    while self.eat_tok(&TokenKind::Comma) {
                        list.push(self.parse_object_name()?);
                    }
                    Some(list)
                };
                return Ok(Stmt::ToggleTrigger {
                    enable: false,
                    triggers,
                    scope: TriggerScope::Table(name),
                });
            }
            self.expect_kw("CHANGE_TRACKING")?;
            actions.push(AlterTableAction::DisableChangeTracking);
        } else {
            return Err(self.unexpected());
        }
        Ok(Stmt::AlterTable(AlterTableStmt { name, actions }))
    }

    // ---- Procedural ----

    fn parse_cursor_target(&mut self) -> Result<(String, bool, bool), SqlError> {
        let is_global = self.eat_kw("GLOBAL");
        if let Some(Token {
            kind: TokenKind::Var(v),
            ..
        }) = self.peek().cloned()
        {
            self.advance();
            return Ok((v, false, true));
        }
        let name = self.parse_identifier()?;
        Ok((name, is_global, false))
    }

    fn parse_cursor_options_and_query(&mut self, pre_scroll: bool, default_global: bool) -> Result<(bool, bool, Box<SelectStmt>), SqlError> {
        let mut is_global = default_global;
        let mut scrollable: Option<bool> = if pre_scroll { Some(true) } else { None };
        let mut static_or_keyset = false;
        while !self.is_eof() && !self.check_kw("FOR") {
            let opt = self.parse_identifier()?.to_ascii_uppercase();
            match opt.as_str() {
                "LOCAL" => is_global = false,
                "GLOBAL" => is_global = true,
                "SCROLL" => scrollable = Some(true),
                "FORWARD_ONLY" | "FAST_FORWARD" => scrollable = Some(false),
                "STATIC" | "KEYSET" => static_or_keyset = true,
                _ => {}
            }
        }
        self.expect_kw("FOR")?;
        let query = Box::new(self.parse_select()?);
        if self.eat_kw("FOR") {
            if self.eat_kw("READ") {
                self.expect_kw("ONLY")?;
            } else if self.eat_kw("UPDATE") {
                if self.eat_kw("OF") {
                    let _ = self.parse_ident_list()?;
                }
            } else {
                return Err(self.unexpected());
            }
        }
        let _ = static_or_keyset;
        let is_scrollable = scrollable.unwrap_or(true);
        Ok((is_global, is_scrollable, query))
    }

    fn parse_declare(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("DECLARE")?;
        if matches!(
            self.peek(),
            Some(Token {
                kind: TokenKind::Ident(_) | TokenKind::BracketIdent(_) | TokenKind::QuotedIdent(_),
                ..
            })
        ) && (self.check_kw_at(1, "CURSOR")
            || self.check_kw_at(1, "INSENSITIVE")
            || self.check_kw_at(1, "SCROLL"))
        {
            let name = self.parse_identifier()?;
            let mut pre_scroll = false;
            while !self.is_eof() && !self.check_kw("CURSOR") {
                let kw = self.parse_identifier()?;
                if kw.eq_ignore_ascii_case("SCROLL") {
                    pre_scroll = true;
                }
            }
            self.expect_kw("CURSOR")?;
            let (is_global, scrollable, query) =
                self.parse_cursor_options_and_query(pre_scroll, true)?;
            return Ok(Stmt::DeclareCursor {
                name,
                is_global,
                scrollable,
                query,
            });
        }
        if matches!(self.peek(), Some(Token { kind: TokenKind::Var(_), .. }))
            && (self.check_kw_at(1, "TABLE")
                || (self.check_kw_at(1, "AS") && self.check_kw_at(2, "TABLE")))
        {
            let name = match self.advance() {
                Some(Token {
                    kind: TokenKind::Var(v),
                    ..
                }) => v.clone(),
                _ => unreachable!(),
            };
            let _ = self.eat_kw("AS");
            self.expect_kw("TABLE")?;
            let (columns, constraints, _) = self.parse_table_body()?;
            return Ok(Stmt::DeclareTable {
                name,
                columns,
                constraints,
            });
        }
        let mut decls = Vec::new();
        let mut cursor_vars = Vec::new();
        loop {
            let name = match self.advance() {
                Some(Token {
                    kind: TokenKind::Var(v),
                    ..
                }) => v.clone(),
                _ => return Err(self.unexpected()),
            };
            let _ = self.eat_kw("AS");
            if self.eat_kw("CURSOR") {
                cursor_vars.push(name);
            } else {
                let saved = self.pos;
                let (sql_type, table_type) = match self.parse_sql_type() {
                    Ok(ty) => (ty, None),
                    Err(_) => {
                        self.pos = saved;
                        (SqlType::NVarChar(None), Some(self.parse_object_name()?))
                    }
                };
                let _ = self.eat_kw("OUTPUT") || self.eat_kw("OUT");
                let init = if self.eat_tok(&TokenKind::Eq) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                decls.push(VarDecl {
                    name,
                    sql_type,
                    init,
                    table_type,
                });
            }
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        if cursor_vars.is_empty() {
            Ok(Stmt::Declare(decls))
        } else if decls.is_empty() && cursor_vars.len() == 1 {
            Ok(Stmt::DeclareCursorVar(cursor_vars.into_iter().next().unwrap()))
        } else {
            let mut stmts: Vec<Stmt> = cursor_vars.into_iter().map(Stmt::DeclareCursorVar).collect();
            if !decls.is_empty() {
                stmts.push(Stmt::Declare(decls));
            }
            Ok(Stmt::BeginEnd(stmts))
        }
    }

    fn parse_set(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("SET")?;
        if let Some(Token {
            kind: TokenKind::Var(v),
            ..
        }) = self.peek().cloned()
        {
            self.advance();
            if self.eat_tok(&TokenKind::Dot) {
                let m = self.parse_identifier()?;
                if m.eq_ignore_ascii_case("modify") {
                    self.expect_tok(&TokenKind::LParen)?;
                    let dml = self.parse_ident_or_string()?;
                    self.expect_tok(&TokenKind::RParen)?;
                    return Ok(Stmt::XmlModifyVar { var: v, dml });
                }
                return Err(self.syntax_err(format!("Unsupported variable method '.{m}'.")));
            }
            let op = self.parse_assign_op()?;
            if matches!(op, AssignOp::Assign) && self.eat_kw("CURSOR") {
                let (is_global, scrollable, query) =
                    self.parse_cursor_options_and_query(false, false)?;
                return Ok(Stmt::SetCursorVar {
                    var: v,
                    is_global,
                    scrollable,
                    query,
                });
            }
            let value = self.parse_expr()?;
            return Ok(Stmt::SetVar {
                name: v,
                op,
                value,
            });
        }

        // Session options: SET NOCOUNT ON, SET TRANSACTION ISOLATION LEVEL ..., etc.
        let option = self.parse_identifier()?;
        if option.eq_ignore_ascii_case("IDENTITY_INSERT") {
            let tbl = self.parse_object_name()?;
            let val = self.parse_identifier()?;
            return Ok(Stmt::SetOption(SetOptionStmt {
                option: "IDENTITY_INSERT".into(),
                value: val,
                value_expr: None,
                target_table: Some(tbl),
            }));
        }
        if option.eq_ignore_ascii_case("STATISTICS") {
            let kind = self.parse_identifier()?;
            let val = self.parse_identifier()?;
            return Ok(Stmt::SetOption(SetOptionStmt {
                option: format!("STATISTICS {}", kind.to_ascii_uppercase()),
                value: val,
                value_expr: None,
                target_table: None,
            }));
        }
        if option.eq_ignore_ascii_case("TRANSACTION") {
            self.expect_kw("ISOLATION")?;
            self.expect_kw("LEVEL")?;
            let mut parts = Vec::new();
            while !self.is_stmt_end() {
                parts.push(self.parse_identifier()?);
            }
            return Ok(Stmt::SetOption(SetOptionStmt {
                option: "TRANSACTION ISOLATION LEVEL".into(),
                value: parts.join(" "),
                value_expr: None,
                target_table: None,
            }));
        }
        if option.eq_ignore_ascii_case("LOCK_TIMEOUT")
            || option.eq_ignore_ascii_case("ROWCOUNT")
            || option.eq_ignore_ascii_case("DATEFIRST")
            || option.eq_ignore_ascii_case("CONTEXT_INFO")
            || option.eq_ignore_ascii_case("TEXTSIZE")
            || option.eq_ignore_ascii_case("DEADLOCK_PRIORITY")
        {
            let expr = self.parse_expr()?;
            let value = match &expr {
                Expr::Int(n) => n.clone(),
                Expr::Ident(s) => s.clone(),
                Expr::Unary {
                    op: UnaryOp::Minus,
                    expr: inner,
                } => match inner.as_ref() {
                    Expr::Int(n) => format!("-{n}"),
                    _ => String::new(),
                },
                Expr::Var(v) => format!("@{v}"),
                Expr::String { value, .. } => value.clone(),
                _ => String::new(),
            };
            return Ok(Stmt::SetOption(SetOptionStmt {
                option,
                value,
                value_expr: Some(expr),
                target_table: None,
            }));
        }

        // Support comma-separated SET options, e.g. SET ANSI_NULLS, QUOTED_IDENTIFIER ON
        let mut options = vec![option];
        while self.eat_tok(&TokenKind::Comma) {
            options.push(self.parse_identifier()?);
        }

        let value = match self.peek() {
            Some(Token {
                kind: TokenKind::IntLit(n),
                ..
            }) => {
                let n = n.clone();
                self.advance();
                n
            }
            Some(Token {
                kind: TokenKind::StringLit { value, .. },
                ..
            }) => {
                let v = value.clone();
                self.advance();
                v
            }
            Some(Token {
                kind: TokenKind::Ident(_),
                ..
            }) => self.parse_identifier()?,
            Some(Token {
                kind: TokenKind::Var(v),
                ..
            }) => {
                let v = format!("@{v}");
                self.advance();
                v
            }
            _ => String::new(),
        };

        if options.len() == 1 {
            Ok(Stmt::SetOption(SetOptionStmt {
                option: options.into_iter().next().unwrap(),
                value,
                value_expr: None,
                target_table: None,
            }))
        } else {
            Ok(Stmt::BeginEnd(
                options
                    .into_iter()
                    .map(|opt| {
                        Stmt::SetOption(SetOptionStmt {
                            option: opt,
                            value: value.clone(),
                            value_expr: None,
                            target_table: None,
                        })
                    })
                    .collect(),
            ))
        }
    }

    fn parse_dbcc_string_or_obj(&mut self) -> Result<ObjectName, SqlError> {
        if let Some(Token {
            kind: TokenKind::StringLit { value, .. },
            ..
        }) = self.peek().cloned()
        {
            self.advance();
            let parts: Vec<String> = value
                .split('.')
                .map(|p| {
                    let t = p.trim();
                    if t.starts_with('[') && t.ends_with(']') && t.len() >= 2 {
                        t[1..t.len() - 1].to_string()
                    } else {
                        t.to_string()
                    }
                })
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                return Err(self.syntax_err("Invalid object name in DBCC statement."));
            }
            Ok(ObjectName { parts })
        } else {
            self.parse_object_name()
        }
    }

    fn parse_dbcc(&mut self) -> Result<Stmt, SqlError> {
        let cmd = self.parse_identifier()?.to_ascii_uppercase();
        match cmd.as_str() {
            "CHECKIDENT" => {
                self.expect_tok(&TokenKind::LParen)?;
                let table = self.parse_dbcc_string_or_obj()?;
                let mut noreseed = false;
                let mut reseed = None;
                if self.eat_tok(&TokenKind::Comma) {
                    if self.eat_kw("NORESEED") {
                        noreseed = true;
                    } else {
                        self.expect_kw("RESEED")?;
                        if self.eat_tok(&TokenKind::Comma) {
                            reseed = Some(self.parse_i64_lit()?);
                        }
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                if self.eat_kw("WITH") {
                    let _ = self.parse_identifier()?;
                }
                Ok(Stmt::DbccCheckIdent {
                    table,
                    reseed,
                    noreseed,
                })
            }
            "FREEPROCCACHE" => {
                if self.eat_tok(&TokenKind::LParen) {
                    while !self.eat_tok(&TokenKind::RParen) && self.peek().is_some() {
                        self.advance();
                    }
                }
                let mut no_infomsgs = false;
                if self.eat_kw("WITH") {
                    no_infomsgs = self.parse_identifier()?.eq_ignore_ascii_case("NO_INFOMSGS");
                }
                Ok(Stmt::Dbcc(DbccStmt::FreeProcCache { no_infomsgs }))
            }
            "DROPCLEANBUFFERS" => {
                let mut no_infomsgs = false;
                if self.eat_kw("WITH") {
                    no_infomsgs = self.parse_identifier()?.eq_ignore_ascii_case("NO_INFOMSGS");
                }
                Ok(Stmt::Dbcc(DbccStmt::DropCleanBuffers { no_infomsgs }))
            }
            "USEROPTIONS" => Ok(Stmt::Dbcc(DbccStmt::UserOptions)),
            "SHOW_STATISTICS" => {
                self.expect_tok(&TokenKind::LParen)?;
                let table = self.parse_dbcc_string_or_obj()?;
                self.expect_tok(&TokenKind::Comma)?;
                let target = match self.peek().cloned() {
                    Some(Token {
                        kind: TokenKind::StringLit { value, .. },
                        ..
                    }) => {
                        self.advance();
                        value
                    }
                    _ => self.parse_identifier()?,
                };
                self.expect_tok(&TokenKind::RParen)?;
                let mut option = None;
                if self.eat_kw("WITH") {
                    option = Some(self.parse_identifier()?.to_ascii_uppercase());
                }
                Ok(Stmt::Dbcc(DbccStmt::ShowStatistics {
                    table,
                    target,
                    option,
                }))
            }
            "OPENTRAN" => {
                let mut database = None;
                if self.eat_tok(&TokenKind::LParen) {
                    if !self.check_tok(&TokenKind::RParen) {
                        database = Some(match self.peek().cloned() {
                            Some(Token {
                                kind: TokenKind::StringLit { value, .. },
                                ..
                            }) => {
                                self.advance();
                                value
                            }
                            _ => self.parse_identifier()?,
                        });
                    }
                    self.expect_tok(&TokenKind::RParen)?;
                }
                let mut table_results = false;
                let mut no_infomsgs = false;
                if self.eat_kw("WITH") {
                    loop {
                        let w = self.parse_identifier()?;
                        if w.eq_ignore_ascii_case("TABLERESULTS") {
                            table_results = true;
                        } else if w.eq_ignore_ascii_case("NO_INFOMSGS") {
                            no_infomsgs = true;
                        }
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
                Ok(Stmt::Dbcc(DbccStmt::OpenTran {
                    database,
                    table_results,
                    no_infomsgs,
                }))
            }
            "INPUTBUFFER" => {
                self.expect_tok(&TokenKind::LParen)?;
                let spid = self.parse_i64_lit()?;
                self.expect_tok(&TokenKind::RParen)?;
                if self.eat_kw("WITH") {
                    let _ = self.parse_identifier()?;
                }
                Ok(Stmt::Dbcc(DbccStmt::InputBuffer { spid }))
            }
            "SHRINKDATABASE" => {
                self.expect_tok(&TokenKind::LParen)?;
                let database = match self.peek().cloned() {
                    Some(Token {
                        kind: TokenKind::StringLit { value, .. },
                        ..
                    }) => {
                        self.advance();
                        value
                    }
                    _ => self.parse_identifier()?,
                };
                let target_percent = if self.eat_tok(&TokenKind::Comma) {
                    Some(self.parse_i64_lit()?)
                } else {
                    None
                };
                if self.eat_tok(&TokenKind::Comma) {
                    let _ = self.parse_identifier()?;
                }
                self.expect_tok(&TokenKind::RParen)?;
                Ok(Stmt::Dbcc(DbccStmt::ShrinkDatabase {
                    database,
                    target_percent,
                }))
            }
            "SHRINKFILE" => {
                self.expect_tok(&TokenKind::LParen)?;
                let file = match self.peek().cloned() {
                    Some(Token {
                        kind: TokenKind::StringLit { value, .. },
                        ..
                    }) => {
                        self.advance();
                        value
                    }
                    Some(Token {
                        kind: TokenKind::IntLit(n),
                        ..
                    }) => {
                        self.advance();
                        n
                    }
                    _ => self.parse_identifier()?,
                };
                let target_size = if self.eat_tok(&TokenKind::Comma) {
                    Some(self.parse_i64_lit()?)
                } else {
                    None
                };
                if self.eat_tok(&TokenKind::Comma) {
                    let _ = self.parse_identifier()?;
                }
                self.expect_tok(&TokenKind::RParen)?;
                Ok(Stmt::Dbcc(DbccStmt::ShrinkFile { file, target_size }))
            }
            _ => Err(self.syntax_err(format!("Unsupported DBCC command: DBCC {cmd}"))),
        }
    }

    fn parse_if(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("IF")?;
        let condition = self.parse_expr()?;
        let then_branch = Box::new(self.parse_stmt()?);
        self.skip_semicolons();
        let else_branch = if self.eat_kw("ELSE") {
            Some(Box::new(self.parse_stmt()?))
        } else {
            None
        };
        Ok(Stmt::If {
            condition,
            then_branch,
            else_branch,
        })
    }

    fn parse_while(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("WHILE")?;
        let condition = self.parse_expr()?;
        let body = Box::new(self.parse_stmt()?);
        Ok(Stmt::While { condition, body })
    }

    fn parse_begin(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("BEGIN")?;
        if self.eat_kw("TRAN") || self.eat_kw("TRANSACTION") {
            let name = if !self.is_stmt_end() && !self.check_kw("WITH") {
                Some(self.parse_identifier()?)
            } else {
                None
            };
            return Ok(Stmt::BeginTran { name });
        }
        if self.eat_kw("DIALOG") {
            let _ = self.eat_kw("CONVERSATION");
            let handle_var = match self.advance() {
                Some(Token {
                    kind: TokenKind::Var(v),
                    ..
                }) => v.clone(),
                _ => return Err(self.unexpected()),
            };
            self.expect_kw("FROM")?;
            self.expect_kw("SERVICE")?;
            let from_service = self.parse_ident_or_string()?;
            self.expect_kw("TO")?;
            self.expect_kw("SERVICE")?;
            let to_service = self.parse_expr()?;
            if self.eat_tok(&TokenKind::Comma) {
                let _broker_inst = self.parse_expr()?;
            }
            let contract = if self.eat_kw("ON") {
                self.expect_kw("CONTRACT")?;
                Some(self.parse_ident_or_string()?)
            } else {
                None
            };
            if self.eat_kw("WITH") {
                while !self.is_stmt_end() {
                    if self.eat_tok(&TokenKind::Semicolon) {
                        break;
                    }
                    self.advance();
                }
            }
            return Ok(Stmt::BeginDialog {
                handle_var,
                from_service,
                to_service,
                contract,
            });
        }
        if self.eat_kw("TRY") {
            let try_body = self.parse_stmt_list(true)?;
            self.expect_kw("END")?;
            self.expect_kw("TRY")?;
            self.expect_kw("BEGIN")?;
            self.expect_kw("CATCH")?;
            let catch_body = self.parse_stmt_list(true)?;
            self.expect_kw("END")?;
            self.expect_kw("CATCH")?;
            return Ok(Stmt::TryCatch {
                try_body,
                catch_body,
            });
        }
        let body = self.parse_stmt_list(true)?;
        self.expect_kw("END")?;
        Ok(Stmt::BeginEnd(body))
    }

    fn parse_commit(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("COMMIT")?;
        let had_tran = self.eat_kw("TRAN") || self.eat_kw("TRANSACTION");
        if !had_tran && self.eat_kw("WORK") {
            return Ok(Stmt::CommitTran { name: None });
        }
        let name = if !self.is_stmt_end() {
            Some(self.parse_identifier()?)
        } else {
            None
        };
        Ok(Stmt::CommitTran { name })
    }

    fn parse_rollback(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("ROLLBACK")?;
        let had_tran = self.eat_kw("TRAN") || self.eat_kw("TRANSACTION");
        if !had_tran && self.eat_kw("WORK") {
            return Ok(Stmt::RollbackTran { name: None });
        }
        let name = if !self.is_stmt_end() {
            Some(self.parse_identifier()?)
        } else {
            None
        };
        Ok(Stmt::RollbackTran { name })
    }

    fn parse_save_tran(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("SAVE")?;
        let _ = self.eat_kw("TRAN") || self.eat_kw("TRANSACTION");
        let name = self.parse_identifier()?;
        Ok(Stmt::SaveTran { name })
    }

    fn eat_not_for_replication(&mut self) -> bool {
        if self.check_kw("NOT")
            && self.check_kw_at(1, "FOR")
            && self.check_kw_at(2, "REPLICATION")
        {
            self.advance();
            self.advance();
            self.advance();
            true
        } else {
            false
        }
    }

    fn parse_exec(&mut self) -> Result<ExecStmt, SqlError> {
        self.advance(); // EXEC / EXECUTE
        if self.eat_tok(&TokenKind::LParen) {
            let mut args = Vec::new();
            let sql_expr = self.parse_expr()?;
            args.push(ExecArg {
                name: None,
                value: sql_expr,
                is_output: false,
            });
            while self.eat_tok(&TokenKind::Comma) {
                let val = self.parse_expr()?;
                let is_output = self.eat_kw("OUTPUT") || self.eat_kw("OUT");
                args.push(ExecArg {
                    name: None,
                    value: val,
                    is_output,
                });
            }
            self.expect_tok(&TokenKind::RParen)?;
            let at_server = if self.eat_kw("AT") {
                Some(self.parse_identifier()?)
            } else {
                None
            };
            let result_sets = self.parse_optional_result_sets()?;
            return Ok(ExecStmt {
                proc_name: ObjectName::single("sp_executesql"),
                return_var: None,
                args,
                result_sets,
                at_server,
            });
        }
        self.parse_exec_body(false)
    }

    fn parse_exec_body(&mut self, implicit: bool) -> Result<ExecStmt, SqlError> {
        let mut return_var = None;
        if let Some(Token {
            kind: TokenKind::Var(v),
            ..
        }) = self.peek().cloned()
            && matches!(self.peek_n(1), Some(Token { kind: TokenKind::Eq, .. }))
        {
            self.advance();
            self.advance();
            return_var = Some(v);
        }

        let proc_name = self.parse_object_name()?;
        if implicit
            && matches!(
                self.peek().map(|t| &t.kind),
                Some(TokenKind::Eq | TokenKind::LParen | TokenKind::Star)
            )
        {
            return Err(self.unexpected());
        }
        let mut args = Vec::new();
        if !(self.is_stmt_end() || (self.check_kw("WITH") && self.check_kw_at(1, "RESULT"))) {
            loop {
                let name = if let Some(Token {
                    kind: TokenKind::Var(v),
                    ..
                }) = self.peek().cloned()
                    && matches!(self.peek_n(1), Some(Token { kind: TokenKind::Eq, .. }))
                {
                    self.advance();
                    self.advance();
                    Some(v)
                } else {
                    None
                };
                let bare_ident = match (
                    self.peek().map(|t| &t.kind),
                    self.peek_n(1).map(|t| &t.kind),
                ) {
                    (Some(TokenKind::QuotedIdent(s)), next_kind)
                        if match next_kind {
                            None
                            | Some(TokenKind::Comma | TokenKind::Semicolon | TokenKind::RParen) => true,
                            Some(TokenKind::Ident(nxt)) => {
                                matches!(
                                    nxt.to_ascii_uppercase().as_str(),
                                    "GO" | "END" | "ELSE" | "CATCH" | "OUTPUT" | "OUT"
                                ) || is_stmt_start_kw(nxt)
                            }
                            _ => false,
                        } =>
                    {
                        Some(s.clone())
                    }
                    (Some(TokenKind::Ident(ident)), next_kind)
                        if !matches!(
                            ident.to_ascii_uppercase().as_str(),
                            "NULL"
                                | "TRUE"
                                | "FALSE"
                                | "DEFAULT"
                                | "NOT"
                                | "CASE"
                                | "CAST"
                                | "CONVERT"
                                | "COALESCE"
                                | "NULLIF"
                                | "IIF"
                                | "CURRENT_TIMESTAMP"
                                | "CURRENT_USER"
                                | "SESSION_USER"
                                | "SYSTEM_USER"
                                | "USER"
                        ) && !is_stmt_start_kw(ident)
                            && match next_kind {
                                None
                                | Some(TokenKind::Comma | TokenKind::Semicolon | TokenKind::RParen) => true,
                                Some(TokenKind::Ident(nxt)) => {
                                    matches!(
                                        nxt.to_ascii_uppercase().as_str(),
                                        "GO" | "END" | "ELSE" | "CATCH" | "OUTPUT" | "OUT"
                                    ) || is_stmt_start_kw(nxt)
                                }
                                _ => false,
                            } =>
                    {
                        Some(ident.clone())
                    }
                    _ => None,
                };
                let value = if let Some(ident) = bare_ident {
                    self.advance();
                    Expr::String {
                        value: ident,
                        is_unicode: false,
                    }
                } else {
                    self.parse_expr()?
                };
                let is_output = self.eat_kw("OUTPUT") || self.eat_kw("OUT");
                args.push(ExecArg {
                    name,
                    value,
                    is_output,
                });
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let result_sets = self.parse_optional_result_sets()?;

        Ok(ExecStmt {
            proc_name,
            return_var,
            args,
            result_sets,
            at_server: None,
        })
    }

    fn parse_optional_result_sets(&mut self) -> Result<Option<ResultSetsSpec>, SqlError> {
        if !(self.check_kw("WITH") && self.check_kw_at(1, "RESULT")) {
            return Ok(None);
        }
        self.advance(); // WITH
        self.expect_kw("RESULT")?;
        self.expect_kw("SETS")?;
        if self.eat_kw("NONE") {
            return Ok(Some(ResultSetsSpec::None));
        }
        if self.eat_kw("UNDEFINED") {
            return Ok(Some(ResultSetsSpec::Undefined));
        }
        self.expect_tok(&TokenKind::LParen)?;
        let mut defs = Vec::new();
        if !self.check_tok(&TokenKind::RParen) {
            loop {
                self.expect_tok(&TokenKind::LParen)?;
                let mut cols = Vec::new();
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    let col_name = self.parse_identifier()?;
                    let col_ty = self.parse_sql_type_or_alias()?;
                    let nullable = if self.eat_kw("NOT") {
                        self.expect_kw("NULL")?;
                        false
                    } else {
                        let _ = self.eat_kw("NULL");
                        true
                    };
                    let _ = self.eat_kw("COLLATE") && {
                        let _ = self.parse_identifier()?;
                        true
                    };
                    cols.push((col_name, col_ty, nullable));
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                defs.push(cols);
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect_tok(&TokenKind::RParen)?;
        Ok(Some(ResultSetsSpec::Definitions(defs)))
    }

    // ---- Expressions (Pratt parser) ----

    pub fn parse_expr(&mut self) -> Result<Expr, SqlError> {
        self.parse_expr_bp(0)
    }

    fn parse_expr_bp(&mut self, min_bp: u8) -> Result<Expr, SqlError> {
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

            let Some((op, l_bp, r_bp)) = self.peek_infix_op() else {
                break;
            };
            if l_bp < min_bp {
                break;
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
                let subquery = Box::new(self.parse_select()?);
                self.expect_tok(&TokenKind::RParen)?;
                lhs = Expr::QuantifiedCompare {
                    left: Box::new(lhs),
                    op,
                    quantifier: q,
                    subquery,
                };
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

    fn parse_sql_predicate(&mut self, lhs: Expr, negated: bool) -> Result<Expr, SqlError> {
        if self.eat_kw("IN") {
            self.expect_tok(&TokenKind::LParen)?;
            if self.check_kw("SELECT") || self.check_kw("WITH") {
                let subquery = Box::new(self.parse_select()?);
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

    fn peek_infix_op(&self) -> Option<(BinaryOp, u8, u8)> {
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
            TokenKind::Le => Some((BinaryOp::Le, 30, 31)),
            TokenKind::Gt => Some((BinaryOp::Gt, 30, 31)),
            TokenKind::Ge => Some((BinaryOp::Ge, 30, 31)),
            TokenKind::Pipe => Some((BinaryOp::BitOr, 40, 41)),
            TokenKind::PipePipe => Some((BinaryOp::Concat, 50, 51)),
            TokenKind::Caret => Some((BinaryOp::BitXor, 42, 43)),
            TokenKind::Amp => Some((BinaryOp::BitAnd, 44, 45)),
            TokenKind::Plus => Some((BinaryOp::Add, 50, 51)),
            TokenKind::Minus => Some((BinaryOp::Sub, 50, 51)),
            TokenKind::Star => Some((BinaryOp::Mul, 60, 61)),
            TokenKind::Slash => Some((BinaryOp::Div, 60, 61)),
            TokenKind::Percent => Some((BinaryOp::Mod, 60, 61)),
            _ => None,
        }
    }

    fn parse_prefix(&mut self) -> Result<Expr, SqlError> {
        if self.eat_tok(&TokenKind::Plus) {
            return Ok(Expr::Unary {
                op: UnaryOp::Plus,
                expr: Box::new(self.parse_expr_bp(70)?),
            });
        }
        if self.eat_tok(&TokenKind::Minus) {
            return Ok(Expr::Unary {
                op: UnaryOp::Minus,
                expr: Box::new(self.parse_expr_bp(70)?),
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
                let subquery = Box::new(self.parse_select()?);
                self.expect_tok(&TokenKind::RParen)?;
                return Ok(Expr::Exists {
                    subquery,
                    negated: true,
                });
            }
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(self.parse_expr_bp(25)?),
            });
        }
        self.parse_primary()
    }

    fn parse_paren_expr_list(&mut self) -> Result<Vec<Expr>, SqlError> {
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

    fn parse_primary(&mut self) -> Result<Expr, SqlError> {
        let mut expr = self.parse_primary_atom()?;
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
                let method = self.parse_identifier()?;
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

    fn parse_primary_atom(&mut self) -> Result<Expr, SqlError> {
        if self.eat_kw("NULL") {
            return Ok(Expr::Null);
        }
        if self.eat_kw("TRUE") {
            return Ok(Expr::Bool(true));
        }
        if self.eat_kw("FALSE") {
            return Ok(Expr::Bool(false));
        }
        if self.eat_kw("EXISTS") {
            self.expect_tok(&TokenKind::LParen)?;
            let subquery = Box::new(self.parse_select()?);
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
        if self.check_kw("CAST") || self.check_kw("TRY_CAST") || self.check_kw("TRY_PARSE") {
            let is_try_parse = self.check_kw("TRY_PARSE");
            let is_try = self.check_kw("TRY_CAST") || is_try_parse;
            self.advance();
            self.expect_tok(&TokenKind::LParen)?;
            let expr = Box::new(self.parse_expr()?);
            self.expect_kw("AS")?;
            let sql_type = self.parse_sql_type_or_alias_with_default_len(30)?;
            if is_try_parse && self.eat_kw("USING") {
                let _ = self.parse_expr()?;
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
            return Ok(Expr::NextValueFor(seq));
        }
        if self.eat_tok(&TokenKind::LParen) {
            if self.check_kw("SELECT") || self.check_kw("WITH") {
                let sq = Box::new(self.parse_select()?);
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
                } else {
                    Err(SqlError::syntax(
                        format!("Unsupported special identifier '{d}'."),
                        span.line,
                    ))
                }
            }
            Some(Token {
                kind:
                    TokenKind::Ident(s)
                    | TokenKind::TempTable(s)
                    | TokenKind::GlobalTempTable(s),
                ..
            }) if !is_reserved_expr_kw(&s) => {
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
                    let distinct = self.eat_kw("DISTINCT");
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
                                args.push(FunctionArg::Expr(self.parse_expr()?));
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
                    let distinct = self.eat_kw("DISTINCT");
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
                                args.push(FunctionArg::Expr(self.parse_expr()?));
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
                    return Ok(Expr::FunctionCall {
                        name: obj,
                        distinct,
                        args,
                        within_group: None,
                        over: None,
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

    fn parse_parenthesized_window_spec(&mut self) -> Result<WindowSpec, SqlError> {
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

    fn parse_ident_or_string(&mut self) -> Result<String, SqlError> {
        if let Some(Token {
            kind: TokenKind::StringLit { value, .. },
            ..
        }) = self.peek().cloned()
        {
            self.advance();
            return Ok(value);
        }
        self.parse_identifier()
    }

    fn parse_receive(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("RECEIVE")?;
        let top = self.parse_top_clause()?.map(|t| *t.expr);
        let mut items = Vec::new();
        if !self.check_kw("FROM") {
            loop {
                items.push(self.parse_select_item()?);
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect_kw("FROM")?;
        let queue = self.parse_object_name()?;
        let into_table = if self.eat_kw("INTO") {
            Some(self.parse_object_name_or_var()?.display())
        } else {
            None
        };
        if self.eat_kw("WHERE") {
            let _ = self.parse_expr()?;
        }
        Ok(Stmt::ReceiveFromQueue {
            top,
            items,
            queue,
            into_table,
            timeout_ms: None,
        })
    }

    fn parse_permission_stmt(&mut self) -> Result<Stmt, SqlError> {
        let kind = if self.eat_kw("GRANT") {
            PermKind::Grant
        } else if self.eat_kw("DENY") {
            PermKind::Deny
        } else {
            self.expect_kw("REVOKE")?;
            PermKind::Revoke
        };
        let mut permissions = Vec::new();
        loop {
            let mut words = Vec::new();
            let first = self.parse_identifier()?;
            words.push(first.to_ascii_uppercase());
            while !self.is_stmt_end()
                && !self.check_tok(&TokenKind::Comma)
                && !self.check_kw("ON")
                && !self.check_kw("TO")
                && !self.check_kw("FROM")
                && !self.check_kw("AS")
                && !self.check_kw("WITH")
                && !self.check_kw("CASCADE")
            {
                if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Ident(_))) {
                    words.push(self.parse_identifier()?.to_ascii_uppercase());
                } else {
                    break;
                }
            }
            permissions.push(words.join(" "));
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        let target = if self.eat_kw("ON") {
            if (self.check_kw("OBJECT")
                || self.check_kw("SCHEMA")
                || self.check_kw("DATABASE")
                || self.check_kw("LOGIN")
                || self.check_kw("SERVER"))
                && matches!(
                    self.peek_n(1),
                    Some(Token {
                        kind: TokenKind::ColonColon | TokenKind::Colon,
                        ..
                    })
                )
            {
                self.advance();
                if !self.eat_tok(&TokenKind::ColonColon) {
                    self.advance();
                    let _ = self.eat_tok(&TokenKind::Colon);
                }
            }
            Some(self.parse_object_name()?)
        } else {
            None
        };
        if kind == PermKind::Revoke {
            let _ = self.eat_kw("FROM") || self.eat_kw("TO");
        } else {
            self.expect_kw("TO")?;
        }
        let principal = self.parse_identifier()?;
        loop {
            if self.eat_kw("WITH") {
                if self.eat_kw("GRANT") {
                    let _ = self.eat_kw("OPTION");
                }
            } else if self.eat_kw("CASCADE") {
                // accepted
            } else if self.eat_kw("AS") {
                let _ = self.parse_identifier()?;
            } else {
                break;
            }
        }
        Ok(Stmt::PermissionStmt {
            kind,
            permissions,
            target,
            principal,
        })
    }

    fn parse_queue_with_activation(&mut self) -> Result<QueueActivationOpts, SqlError> {
        let mut status = None;
        let mut proc_name = None;
        let mut max_readers = None;
        if self.eat_kw("WITH") {
            loop {
                if self.eat_kw("STATUS") || self.eat_kw("RETENTION") {
                    self.expect_tok(&TokenKind::Eq)?;
                    let _ = self.parse_identifier()?;
                } else if self.eat_kw("ACTIVATION") {
                    self.expect_tok(&TokenKind::LParen)?;
                    while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                        if self.eat_kw("STATUS") {
                            self.expect_tok(&TokenKind::Eq)?;
                            let st = self.eat_kw("ON");
                            if !st {
                                let _ = self.eat_kw("OFF");
                            }
                            status = Some(st);
                        } else if self.eat_kw("PROCEDURE_NAME") {
                            self.expect_tok(&TokenKind::Eq)?;
                            proc_name = Some(self.parse_object_name()?);
                        } else if self.eat_kw("MAX_QUEUE_READERS") {
                            self.expect_tok(&TokenKind::Eq)?;
                            max_readers = Some(self.parse_i64_lit()? as i32);
                        } else if self.eat_kw("EXECUTE") {
                            let _ = self.eat_kw("AS");
                            let _ = self.parse_ident_or_string()?;
                        } else {
                            self.advance();
                        }
                        let _ = self.eat_tok(&TokenKind::Comma);
                    }
                    self.expect_tok(&TokenKind::RParen)?;
                } else if self.eat_tok(&TokenKind::LParen) {
                    self.skip_paren_contents()?;
                } else {
                    break;
                }
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        }
        Ok((status, proc_name, max_readers))
    }

    fn parse_bulk_insert(&mut self) -> Result<Stmt, SqlError> {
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
        })
    }

    fn parse_case(&mut self) -> Result<Expr, SqlError> {
        let operand = if self.check_kw("WHEN") {
            None
        } else {
            Some(Box::new(self.parse_expr()?))
        };
        let mut when_clauses = Vec::new();
        while self.eat_kw("WHEN") {
            let cond = self.parse_expr()?;
            self.expect_kw("THEN")?;
            let res = self.parse_expr()?;
            when_clauses.push((cond, res));
        }
        let else_clause = if self.eat_kw("ELSE") {
            Some(Box::new(self.parse_expr()?))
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

fn is_stmt_start_kw(s: &str) -> bool {
    matches!(
        s.to_ascii_uppercase().as_str(),
        "SELECT"
            | "INSERT"
            | "UPDATE"
            | "DELETE"
            | "MERGE"
            | "CREATE"
            | "DROP"
            | "ALTER"
            | "USE"
            | "DECLARE"
            | "SET"
            | "IF"
            | "WHILE"
            | "BREAK"
            | "CONTINUE"
            | "BEGIN"
            | "COMMIT"
            | "ROLLBACK"
            | "SAVE"
            | "EXEC"
            | "EXECUTE"
            | "RETURN"
            | "PRINT"
            | "THROW"
            | "RAISERROR"
            | "TRUNCATE"
            | "DBCC"
            | "GOTO"
            | "WAITFOR"
            | "SEND"
            | "RECEIVE"
            | "BULK"
            | "GRANT"
            | "DENY"
            | "REVOKE"
            | "REVERT"
            | "CHECKPOINT"
            | "WITH"
            | "OPEN"
            | "CLOSE"
            | "DEALLOCATE"
            | "FETCH"
    )
}

fn is_reserved_expr_kw(s: &str) -> bool {
    matches!(
        s.to_ascii_uppercase().as_str(),
        "FROM"
            | "WHERE"
            | "GROUP"
            | "HAVING"
            | "WINDOW"
            | "ORDER"
            | "SELECT"
            | "INSERT"
            | "UPDATE"
            | "DELETE"
            | "MERGE"
            | "USING"
            | "MATCHED"
            | "CREATE"
            | "DROP"
            | "ALTER"
            | "BEGIN"
            | "END"
            | "ELSE"
            | "WHEN"
            | "THEN"
            | "AND"
            | "OR"
            | "NOT"
            | "IN"
            | "BETWEEN"
            | "LIKE"
            | "IS"
            | "AS"
            | "ON"
            | "JOIN"
            | "INNER"
            | "OUTER"
            | "CROSS"
            | "FULL"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "INTO"
            | "VALUES"
            | "SET"
            | "DECLARE"
            | "IF"
            | "WHILE"
            | "RETURN"
            | "EXEC"
            | "EXECUTE"
            | "CATCH"
            | "TRY"
            | "THROW"
            | "PRINT"
            | "WITH"
            | "DISTINCT"
            | "TOP"
            | "BY"
            | "ASC"
            | "DESC"
    )
}

fn is_clause_boundary_kw(s: &str) -> bool {
    matches!(
        s.to_ascii_uppercase().as_str(),
        "FROM"
            | "WHERE"
            | "GROUP"
            | "HAVING"
            | "WINDOW"
            | "ORDER"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "INTO"
            | "SET"
            | "VALUES"
            | "OUTPUT"
            | "END"
            | "ELSE"
            | "CATCH"
            | "WHEN"
            | "THEN"
            | "ON"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "CROSS"
            | "OUTER"
            | "JOIN"
            | "APPLY"
            | "FETCH"
            | "FOR"
            | "OPTION"
            | "WITH"
            | "PIVOT"
            | "UNPIVOT"
            | "TABLESAMPLE"
            | "REPEATABLE"
            | "BEGIN"
            | "COMMIT"
            | "ROLLBACK"
            | "DECLARE"
            | "IF"
            | "WHILE"
            | "RETURN"
            | "EXEC"
            | "EXECUTE"
            | "PRINT"
            | "THROW"
            | "RAISERROR"
            | "SELECT"
            | "INSERT"
            | "UPDATE"
            | "DELETE"
            | "MERGE"
            | "USING"
            | "MATCHED"
            | "CREATE"
            | "DROP"
            | "ALTER"
            | "USE"
            | "OPEN"
            | "CLOSE"
            | "DEALLOCATE"
            | "BREAK"
            | "CONTINUE"
            | "WAITFOR"
            | "SAVE"
            | "REVERT"
            | "CHECKPOINT"
            | "TRUNCATE"
            | "DBCC"
            | "GOTO"
    )
}

fn is_table_hint_kw(s: &str) -> bool {
    matches!(
        s.to_ascii_uppercase().as_str(),
        "NOLOCK"
            | "READUNCOMMITTED"
            | "ROWLOCK"
            | "UPDLOCK"
            | "HOLDLOCK"
            | "XLOCK"
            | "READPAST"
            | "PAGLOCK"
            | "TABLOCK"
            | "TABLOCKX"
            | "READCOMMITTED"
            | "READCOMMITTEDLOCK"
            | "REPEATABLEREAD"
            | "SERIALIZABLE"
            | "SNAPSHOT"
            | "NOWAIT"
            | "NOEXPAND"
            | "KEEPIDENTITY"
            | "KEEPDEFAULTS"
            | "IGNORE_CONSTRAINTS"
            | "IGNORE_TRIGGERS"
    )
}

fn is_reserved_tsql_keyword(s: &str) -> bool {
    is_reserved_expr_kw(s)
        || matches!(
            s.to_ascii_uppercase().as_str(),
            "TABLE"
                | "INTO"
                | "VALUES"
                | "SET"
                | "BY"
                | "OR"
                | "AND"
                | "IN"
                | "IS"
                | "NULL"
                | "NOT"
                | "DEFAULT"
                | "PRIMARY"
                | "KEY"
                | "FOREIGN"
                | "REFERENCES"
                | "CONSTRAINT"
                | "CHECK"
                | "UNIQUE"
                | "INDEX"
                | "VIEW"
                | "PROCEDURE"
                | "FUNCTION"
                | "TRIGGER"
                | "DATABASE"
                | "SCHEMA"
                | "CASE"
                | "WHEN"
                | "THEN"
                | "TOP"
                | "DISTINCT"
                | "ASC"
                | "DESC"
                | "BETWEEN"
                | "LIKE"
                | "EXISTS"
                | "OUTPUT"
        )
}
