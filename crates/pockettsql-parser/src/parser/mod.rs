use std::sync::Arc;

use pockettsql_types::{SqlError, SqlType};

use crate::ast::*;
use crate::lexer::{Token, TokenKind, tokenize, tokenize_with_options};
use crate::variables::{Marks, Role, Variables};


mod body_rules;
use body_rules::{TypePlace, is_type_size_error};
mod nested_write;
mod odbc;
mod alter_database;
mod alter_tsql;
mod ddl;
mod dml;
mod expr;
mod indexes;
mod json;
mod recovery;
mod select;
mod statement_end;
mod table_hints;
use table_hints::HintedTable;
pub use recovery::batch_errors;

fn invalid_module_option(kind: &str, state: u8) -> SqlError {
    SqlError::new(487, 16, state, format!("An invalid option was specified for the statement \"CREATE/ALTER {kind}\"."))
}

/// Parse a dynamic SQL signature with the same direction and type syntax
/// as a procedure. Never interpret it as a batch of local declarations.
pub fn parse_parameter_list(input: &str) -> Result<Vec<ProcParam>, SqlError> {
    let mut parser = Parser::new(input, tokenize(input)?);
    let declarations = parser.parse_formal_parameters_inner(true)?;
    parser.skip_semicolons();
    if !parser.is_eof() {
        return Err(parser.unexpected());
    }
    Ok(declarations)
}

/// Parse a standalone T-SQL expression (e.g., a DEFAULT or RULE body) with no trailing tokens.
pub fn parse_expr_str(input: &str) -> Result<Expr, SqlError> {
    let mut parser = Parser::new(input, tokenize(input)?);
    let expr = parser.parse_expr()?;
    parser.skip_semicolons();
    if !parser.is_eof() {
        return Err(parser.unexpected());
    }
    Ok(expr)
}

pub fn parse_batches(input: &str) -> Result<Vec<Batch>, SqlError> {
    parse_batches_with_options(input, true)
}

pub fn parse_batches_with_options(input: &str, quoted_identifier: bool) -> Result<Vec<Batch>, SqlError> {
    let tokens = tokenize_with_options(input, quoted_identifier)?;
    let mut p = Parser::new(input, tokens);
    p.parse_batches().map_err(|error| error.in_module(p.module))
}

/// Recover independently executable statement sources for one parsed batch.
/// Check against the cached AST before any statement can commit.
pub fn statement_sources<'a>(input: &'a str, quoted: bool, expected: &[Stmt]) -> Result<Vec<&'a str>, SqlError> {
    let mut p = Parser::new(input, tokenize_with_options(input, quoted)?);
    let mut result = Vec::with_capacity(expected.len());
    for stmt in expected {
        p.skip_semicolons();
        let before = p.pos;
        p.place = Place::First;
        if p.is_eof() || &p.parse_stmt()? != stmt || p.pos <= before {
            return Err(SqlError::internal("Archive statement differs from parsed batch"));
        }
        let start = p.tokens[before].span.start;
        // A MERGE is not valid without its semicolon.
        let last = if p.check_tok(&TokenKind::Semicolon) { p.pos } else { p.pos - 1 };
        let end = p.tokens[last].span.end;
        result.push(input.get(start..end).ok_or_else(|| SqlError::internal("Invalid statement span"))?);
    }
    Ok(result)
}

/// Locate a top-level boundary using the original grammar, including GO,
/// comments, quoted strings and compound statements. Only used on failure.
pub fn statement_start(input: &str, quoted_identifier: bool, index: usize) -> Result<usize, SqlError> {
    let mut p = Parser::new(input, tokenize_with_options(input, quoted_identifier)?);
    let mut remaining = index;
    loop {
        p.skip_semicolons();
        if p.check_kw("GO") {
            p.advance();
            if matches!(p.peek(), Some(Token { kind: TokenKind::IntLit(_), .. })) {
                p.advance();
            }
            continue;
        }
        if p.is_eof() {
            return Err(p.unexpected());
        }
        if remaining == 0 {
            return Ok(p.tokens[p.pos].span.start);
        }
        let before = p.pos;
        p.place = Place::First;
        p.parse_stmt()?;
        if p.pos == before {
            return Err(p.unexpected());
        }
        remaining -= 1;
    }
}

/// Consume a complete catalog identifier using the same rules as SQL text.
pub fn parse_object_name(input: &str) -> Result<ObjectName, SqlError> {
    let mut parser = Parser::new(input, tokenize(input)?);
    parser.keeps_place = true;
    let name = parser.parse_object_name()?;
    if !parser.is_eof() || name.parts.len() > 4 {
        return Err(parser.unexpected());
    }
    Ok(name)
}

pub fn parse_batch(input: &str) -> Result<Batch, SqlError> {
    let tokens = tokenize(input)?;
    let mut p = Parser::new(input, tokens);
    p.batch_list = true;
    let stmts = {
        let parsed = p.parse_stmt_list(false);
        p.finish(parsed)
    }.map_err(|error| error.in_module(p.module.clone()))?;
    Ok(Batch {
        statements: stmts,
        variables: Variables::collect(&p.tokens, 0, &p.marks, p.module),
        parse_only: p.parse_only,
        ignored_databases: p.ignored_databases,
    })
}

type ParsedGroupBy = (Vec<Expr>, Option<Vec<Vec<Expr>>>);
type QueueActivationOpts = (Option<bool>, Option<ObjectName>, Option<i32>);

/// Where a statement stands. Definitions of modules must open their batch.
#[derive(Clone, Copy, Default, PartialEq)]
enum Place {
    #[default]
    Nested,
    First,
    Later,
    /// In CREATE SCHEMA, where more statements can follow.
    Element,
}

struct Parser<'a> {
    input: &'a str,
    tokens: Vec<Token>,
    pos: usize,
    marks: Marks,
    /// The current statement contains NEXT VALUE FOR.
    sequences_used: bool,
    /// The databases that the current statement gives to temporary tables.
    ignored_databases: Vec<String>,
    keeps_place: bool,
    batch_start: usize,
    place: Place,
    /// Whether the next statement list is a whole batch.
    batch_list: bool,
    found: recovery::Errors,
    /// The last statement called a procedure without EXECUTE.
    called: bool,
    /// The module whose definition is being parsed.
    /// EXECUTE AS of the module that is being read.
    execute_as: Option<ExecuteAs>,
    module: Option<Arc<str>>,
    parse_only: Option<bool>,
    /// How many CASE expressions, and functions that stand for one, are open.
    open_cases: usize,
    /// What WITH XMLNAMESPACES declares for the statement.
    xml_namespaces: Vec<(Option<String>, String)>,
    /// Indexes of the last column definition.
    column_indexes: Vec<TableConstraint>,
    nested: nested_write::Nested,
    body: body_rules::Body,
    /// The last place where WITH would go on with a statement.
    open_with: Option<(usize, statement_end::OpenWith)>,
    /// The parser went on at a WITH and has reported it.
    after_error: bool,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str, tokens: Vec<Token>) -> Self {
        Self {
            input,
            tokens,
            pos: 0,
            marks: Marks::default(),
            sequences_used: false,
            ignored_databases: Vec::new(),
            keeps_place: false,
            batch_start: 0,
            place: Place::Nested,
            batch_list: false,
            found: Default::default(),
            called: false,
            module: None,
            execute_as: None,
            parse_only: None,
            open_cases: 0,
            column_indexes: Vec::new(),
            nested: Default::default(),
            body: Default::default(),
            xml_namespaces: Vec::new(),
            open_with: None,
            after_error: false,
        }
    }

    /// Note that the value of the target at `position` ends here.
    fn resolve_target(&mut self, position: usize, state: u8) {
        self.marks.targets.insert(self.pos, (position, state));
    }

    /// Note the role of the variable that was just consumed.
    fn mark_variable(&mut self, role: Role) {
        self.marks.roles.insert(self.pos - 1, role);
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

    /// The definition of a module. The server keeps the text of the batch
    /// before CREATE and counts the lines of the module from there.
    fn module_text(&self, start: usize) -> String {
        if start != self.batch_start {
            return self.slice_raw(start, self.pos);
        }
        let from = start.checked_sub(1).map_or(0, |separator| {
            let end = self.tokens[separator].span.end;
            self.input[end..].find('\n').map_or(end, |newline| end + newline + 1)
        });
        let from = from.min(self.tokens[start].span.start);
        self.input.get(from..self.module_end()).unwrap_or_default().to_owned()
    }

    /// The server keeps the whole batch: also the semicolon, a comment and
    /// spaces after the definition.
    fn module_end(&self) -> usize {
        let mut next = self.pos;
        while matches!(self.tokens.get(next), Some(Token { kind: TokenKind::Semicolon, .. })) {
            next += 1;
        }
        match self.tokens.get(next) {
            None => self.input.len(),
            Some(Token { kind: TokenKind::Ident(word), span, .. }) if word.eq_ignore_ascii_case("GO") => span.start,
            Some(_) => self.tokens[self.pos - 1].span.end,
        }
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
                if is_reserved_word(&t.lexeme) {
                    SqlError::new(
                        156,
                        15,
                        1,
                        format!("Incorrect syntax near the keyword '{}'.", t.lexeme),
                    )
                    .with_line(t.span.line)
                } else {
                    let near = match &t.kind {
                        TokenKind::StringLit { value, .. } | TokenKind::BracketIdent(value) | TokenKind::QuotedIdent(value) => value,
                        _ => &t.lexeme,
                    };
                    SqlError::syntax(format!("Incorrect syntax near '{near}'."), t.span.line)
                }
            }
            None => {
                let last_lex = self.tokens.last().map(|t| match &t.kind {
                    TokenKind::BracketIdent(value) | TokenKind::QuotedIdent(value) => value,
                    _ => t.lexeme.as_str(),
                }).unwrap_or("");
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
            self.batch_start = before;
            self.batch_list = true;
            self.ignored_databases.clear();
            let parsed = self.parse_stmt_list(true);
            let stmts = self.finish(parsed)?;
            if stmts.is_empty() && self.pos == before && !self.is_eof() && !self.check_kw("GO") {
                return Err(self.unexpected());
            }
            if !stmts.is_empty() {
                let variables = Variables::collect(&self.tokens[..self.pos], before, &self.marks, self.module.take());
                batches.push(Batch {
                    statements: stmts,
                    variables,
                    parse_only: self.parse_only.take(),
                    ignored_databases: std::mem::take(&mut self.ignored_databases),
                });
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

    fn parse_stmt_list(&mut self, stop_on_go: bool) -> Result<StmtList, SqlError> {
        let whole_batch = std::mem::take(&mut self.batch_list);
        let in_try = std::mem::take(&mut self.body.in_try);
        let mut stmts = StmtList::default();
        let start = self.pos;
        loop {
            self.skip_semicolons();
            if self.is_eof() {
                break;
            }
            if stop_on_go && self.check_kw("GO") {
                break;
            }
            let stray = self.check_kw("END") && !self.check_kw_at(1, "CONVERSATION")
                || self.check_kw("CATCH")
                || self.check_kw("ELSE");
            if stray && !whole_batch {
                if self.check_kw("END") && self.pos > start
                    && self.tokens[start..self.pos].iter().all(|token| token.kind == TokenKind::Semicolon)
                {
                    return Err(self.stray_word());
                }
                break;
            }
            let before = self.pos;
            let line = self.current_line();
            // Only a semicolon ends the statement in front of it.
            if !stmts.is_empty() && self.tokens[before - 1].kind != TokenKind::Semicolon && self.at_trigger_switch() {
                return Err(self.unexpected());
            }
            // The name of a procedure hides that CREATE begins a statement.
            let called = std::mem::take(&mut self.called);
            self.place = match whole_batch && !called {
                false => Place::Nested,
                true if stmts.is_empty() && !self.has_failed() => Place::First,
                true => Place::Later,
            };
            let parsed = if stray {
                Err(self.stray_word())
            } else if let Some(error) = self.unseparated_with(stmts.last()) {
                Err(error)
            } else {
                self.parse_stmt()
            };
            match parsed {
                Ok(_) if self.pos == before => return Err(self.unexpected()),
                Ok(stmt) => stmts.push(stmt, line),
                // The server knows of the block only after a first word in it.
                Err(error) if stmts.is_empty() && !whole_batch && !in_try && self.pos <= before => return Err(error),
                Err(error) => self.recover(before, error, !whole_batch)?,
            }
        }
        Ok(stmts)
    }

    /// The single statement that IF, ELSE or WHILE controls.
    fn parse_branch(&mut self) -> Result<StmtList, SqlError> {
        if self.check_tok(&TokenKind::Semicolon) {
            return Err(self.unexpected());
        }
        let line = self.current_line();
        Ok(StmtList::single(self.parse_stmt()?, line))
    }

    fn parse_stmt(&mut self) -> Result<Stmt, SqlError> {
        pockettsql_types::stack::check_nesting()?;
        self.skip_semicolons();
        if self.is_eof() {
            return Err(self.unexpected());
        }
        self.marks.statements.insert(self.pos);
        let place = std::mem::take(&mut self.place);
        // A procedure is called without EXECUTE only at the start.
        self.body.first = place == Place::First;
        self.body.at_start = place == Place::First
            || self.pos.checked_sub(1).is_some_and(|before| self.tokens[before].lexeme.eq_ignore_ascii_case("AS"));
        if let Some((offset, name)) = self.module_definition() {
            return self.parse_module_definition(place, offset, name);
        }
        let outer = std::mem::take(&mut self.sequences_used);
        let line = self.current_line();
        let stmt = self.parse_stmt_kind()?;
        self.refuse_nested_write(&stmt)?;
        if self.sequences_used {
            stmt.check_sequence_use().map_err(|error| error.with_line(line))?;
        }
        self.sequences_used |= outer;
        Ok(stmt)
    }

    /// The offset of the kind of module that a CREATE or ALTER defines, and
    /// the name that the server gives to the statement.
    fn module_definition(&self) -> Option<(usize, &'static str)> {
        let create = self.check_kw("CREATE");
        if !create && !self.check_kw("ALTER") {
            return None;
        }
        let offset = if create && self.check_kw_at(1, "OR") && self.check_kw_at(2, "ALTER") { 3 } else { 1 };
        let is = |kind| self.check_kw_at(offset, kind);
        let name = match create {
            _ if is("PROC") || is("PROCEDURE") => "CREATE/ALTER PROCEDURE",
            true if is("VIEW") => "CREATE VIEW",
            true if is("FUNCTION") => "CREATE FUNCTION",
            true if is("TRIGGER") => "CREATE TRIGGER",
            true if is("SCHEMA") => "CREATE SCHEMA",
            true if offset == 1 && is("DEFAULT") => "CREATE DEFAULT",
            true if offset == 1 && is("RULE") => "CREATE RULE",
            false if is("VIEW") => "ALTER VIEW",
            false if is("FUNCTION") => "ALTER FUNCTION",
            false if is("TRIGGER") => "ALTER TRIGGER",
            _ => return None,
        };
        Some((offset, name))
    }

    fn parse_module_definition(&mut self, place: Place, offset: usize, name: &str) -> Result<Stmt, SqlError> {
        let not_first = |name: &str, line| SqlError::new(111, 15, 1,
            format!("'{name}' must be the first statement in a query batch.")).with_line(line);
        let start = self.pos;
        match place {
            Place::Nested => {
                self.pos += if offset == 3 { 1 } else { offset };
                Err(self.unexpected())
            }
            Place::Element => self.parse_stmt_kind(),
            Place::First => {
                let saved_ignored = std::mem::take(&mut self.ignored_databases);
                let res = self.parse_stmt_kind();
                self.ignored_databases = saved_ignored;
                let stmt = res?;
                if matches!(
                    stmt,
                    Stmt::CreateView(_)
                        | Stmt::CreateFunction(_)
                        | Stmt::CreateSchema { .. }
                        | Stmt::CreateDefault { .. }
                        | Stmt::CreateRule { .. }
                ) {
                    self.skip_semicolons();
                    if !self.is_eof() && !self.check_kw("GO") {
                        return Err(self.unexpected());
                    }
                }
                Ok(stmt)
            }
            Place::Later => {
                let caller = self.module.take();
                let line = self.tokens[start].span.line;
                self.body.start = None;
                self.body.misplaced = matches!(name, "CREATE FUNCTION" | "ALTER FUNCTION");
                let stmt = self.parse_stmt_kind();
                self.body.misplaced = false;
                let end = self.pos.min(self.tokens.len());
                // Only a procedure names itself and has the error at its end.
                let line = if name == "CREATE/ALTER PROCEDURE" {
                    self.tokens[end - 1].span.line
                } else {
                    self.module = caller;
                    line
                };
                let at = match (&stmt, self.body.start.take()) {
                    (_, Some(body)) if body < end => Some(body),
                    (Ok(_), _) => Some(end - 1),
                    // The server did not get as far as the body.
                    _ => None,
                };
                if let Some(at) = at {
                    self.add_noted(at, not_first(name, line));
                }
                stmt
            }
        }
    }

    fn parse_stmt_kind(&mut self) -> Result<Stmt, SqlError> {
        let outer = std::mem::take(&mut self.xml_namespaces);
        let stmt = self.parse_kind_of_stmt();
        self.xml_namespaces = outer;
        stmt
    }

    /// The number, message, severity or state of RAISERROR and THROW. NULL is no value there.
    fn parse_message_argument(&mut self) -> Result<Expr, SqlError> {
        if self.check_kw("NULL") {
            return Err(SqlError::new(156, 15, 1, "Incorrect syntax near the keyword 'NULL'."));
        }
        self.parse_expr()
    }

    /// WITH CHANGE_TRACKING_CONTEXT (context) before an INSERT, UPDATE, DELETE or MERGE.
    fn parse_change_context(&mut self) -> Result<Stmt, SqlError> {
        let line = self.current_line();
        self.pos += 2;
        self.expect_tok(&TokenKind::LParen)?;
        if !matches!(self.peek(), Some(Token { kind: TokenKind::HexLit(_) | TokenKind::Var(_), .. })) {
            return Err(self.unexpected());
        }
        let context = self.parse_primary()?;
        self.expect_tok(&TokenKind::RParen)?;
        let more = self.eat_tok(&TokenKind::Comma);
        let stmt = if more { self.parse_after_with()? } else { self.parse_kind_of_stmt()? };
        let mut both = StmtList::single(Stmt::ChangeContext(context), line);
        both.push(stmt, line);
        Ok(Stmt::BeginEnd(both))
    }

    /// The word WITH is read.
    fn parse_after_with(&mut self) -> Result<Stmt, SqlError> {
        let (xml_namespaces, ctes) = self.parse_with_prefix()?;
        if self.check_kw("INSERT") {
            let mut ins = self.parse_insert()?;
            if ins.table.parts.len() == 1 && ctes.iter().any(|c| c.name.eq_ignore_ascii_case(ins.table.table_name())) {
                ins.ctes.clone_from(&ctes);
            }
            if let Some(written) = &mut ins.written {
                match &mut written.stmt {
                    Stmt::Insert(i) => i.ctes.clone_from(&ctes),
                    Stmt::Update(u) => u.ctes.clone_from(&ctes),
                    Stmt::Delete(d) => d.ctes.clone_from(&ctes),
                    Stmt::Merge(m) => m.ctes.clone_from(&ctes),
                    _ => {}
                }
            }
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
        if self.check_kw("MERGE") {
            let mut m = self.parse_merge_statement()?;
            m.ctes = ctes;
            return Ok(Stmt::Merge(m));
        }
        if self.check_kw("SELECT") {
            let start = self.pos;
            let has_ctes = !ctes.is_empty();
            let stmt = self.parse_select_or_assign_with_ctes(ctes)?;
            // Any other clause makes a query of the list of values.
            let clauses = ["FROM", "SELECT", "INTO", "WHERE", "TOP", "DISTINCT", "ORDER", "FOR", "OPTION"];
            if has_ctes && !self.tokens[start + 1..self.pos].iter().any(|token| matches!(&token.kind,
                TokenKind::Ident(word) if clauses.iter().any(|clause| word.eq_ignore_ascii_case(clause))))
            {
                self.note(start, SqlError::new(422, 16, 4, "Common table expression defined but not used."));
            }
            return Ok(stmt);
        }
        Ok(Stmt::Select(self.parse_select_with_ctes_and_ns(ctes, xml_namespaces)?))
    }

    fn parse_kind_of_stmt(&mut self) -> Result<Stmt, SqlError> {
        if self.check_kw("WITH") && self.check_kw_at(1, "CHANGE_TRACKING_CONTEXT") && self.check_tok_at(2, &TokenKind::LParen) {
            return self.parse_change_context();
        }
        if self.eat_kw("WITH") {
            return self.parse_after_with();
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
            return Ok(Stmt::Merge(self.parse_merge_statement()?));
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
            let name = self.parse_new_name()?;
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
        if self.check_kw("BREAK") || self.check_kw("CONTINUE") {
            self.note_loop_exit();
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
            if self.eat_kw("MASTER") {
                self.expect_kw("KEY")?;
                self.expect_kw("DECRYPTION")?;
                self.expect_kw("BY")?;
                self.expect_kw("PASSWORD")?;
                self.expect_tok(&TokenKind::Eq)?;
                let _ = self.parse_ident_or_string()?;
                return Ok(Stmt::NoOp);
            }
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
            if self.eat_kw("MASTER") {
                self.expect_kw("KEY")?;
                return Ok(Stmt::NoOp);
            }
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
                let at = self.pos - 1;
                let constant = matches!(self.peek().map(|t| &t.kind),
                    Some(TokenKind::IntLit(_) | TokenKind::StringLit { .. } | TokenKind::LParen)) || self.check_kw("NULL");
                let value = self.parse_expr()?;
                if !self.body.returns_value || self.body.misplaced && constant {
                    self.note(at, SqlError::new(178, 15, 1,
                        "A RETURN statement with a return value cannot be used in this context."));
                }
                Some(value)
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
            let num = self.parse_message_argument()?;
            self.expect_tok(&TokenKind::Comma)?;
            let msg = self.parse_message_argument()?;
            self.expect_tok(&TokenKind::Comma)?;
            let state = self.parse_message_argument()?;
            return Ok(Stmt::Throw(Some((num, msg, state))));
        }
        if self.eat_kw("RAISERROR") {
            self.expect_tok(&TokenKind::LParen)?;
            let message = self.parse_message_argument()?;
            self.expect_tok(&TokenKind::Comma)?;
            let severity = self.parse_message_argument()?;
            self.expect_tok(&TokenKind::Comma)?;
            let state = self.parse_message_argument()?;
            let mut args = Vec::new();
            while self.eat_tok(&TokenKind::Comma) {
                args.push(self.parse_expr()?);
            }
            self.expect_tok(&TokenKind::RParen)?;
            if args.len() > 20 {
                self.note(self.pos - 1, SqlError::new(2747, 16, 1,
                    "Too many substitution parameters for RAISERROR. Cannot exceed 20 substitution parameters."));
            }
            let (mut set_error, mut log) = (false, false);
            if self.eat_kw("WITH") {
                loop {
                    let option = self.parse_identifier()?;
                    match option.to_ascii_uppercase().as_str() {
                        "SETERROR" => set_error = true,
                        "LOG" => log = true,
                        "NOWAIT" => {}
                        _ => return Err(SqlError::new(195, 15, 4, format!("'{option}' is not a recognized option."))),
                    }
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            return Ok(Stmt::RaisError {
                message,
                severity,
                state,
                args,
                set_error,
                log,
            });
        }
        if self.eat_kw("RECONFIGURE") {
            if self.eat_kw("WITH") {
                let _ = self.eat_kw("OVERRIDE");
            }
            return Ok(Stmt::NoOp);
        }
        if self.eat_kw("KILL") {
            let negative = self.eat_tok(&TokenKind::Minus);
            let Some(Token { kind: TokenKind::IntLit(digits), .. }) = self.peek() else {
                return Err(self.unexpected());
            };
            let session = digits.parse::<i64>().unwrap_or(i64::MAX);
            self.advance();
            if self.eat_kw("WITH") {
                let _ = self.eat_kw("STATUSONLY");
            }
            return Ok(Stmt::Kill(if negative { -session } else { session }));
        }
        if self.eat_kw("SETUSER") {
            if let Some(Token {
                kind: TokenKind::StringLit { value, .. },
                ..
            }) = self.peek().cloned()
            {
                self.advance();
                if self.eat_kw("WITH") {
                    let _ = self.eat_kw("NORESET");
                }
                return Ok(Stmt::ExecuteAsUser(value));
            }
            return Ok(Stmt::Revert);
        }
        if self.eat_kw("TRUNCATE") {
            self.expect_kw("TABLE")?;
            let name = self.parse_object_name()?;
            let mut partitions = Vec::new();
            if self.check_kw("WITH") && self.check_tok_at(1, &TokenKind::LParen) {
                self.pos += 2;
                self.expect_kw("PARTITIONS")?;
                self.expect_tok(&TokenKind::LParen)?;
                loop {
                    let first = self.parse_expr()?;
                    let last = if self.eat_kw("TO") { Some(self.parse_expr()?) } else { None };
                    partitions.push((first, last));
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                self.expect_tok(&TokenKind::RParen)?;
            }
            return Ok(Stmt::TruncateTable { name, partitions });
        }
        if self.at_trigger_switch() {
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
                altered: false,
                triggers,
                scope,
            });
        }
        if self.eat_kw("DBCC") {
            return self.parse_dbcc();
        }
        if self.eat_kw("GOTO") {
            let at = self.pos;
            let label = self.parse_identifier()?;
            let scope = self.body.scope.clone();
            self.body.jumps.push((at, label.clone(), scope));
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
            let at = self.pos;
            let label = self.parse_identifier()?;
            self.advance(); // consume ':'
            self.note_label(at, &label);
            return Ok(Stmt::Label(label));
        }

        if let Some(Token {
            kind:
                TokenKind::Ident(s)
                | TokenKind::BracketIdent(s)
                | TokenKind::QuotedIdent(s)
                | TokenKind::TempTable(s)
                | TokenKind::GlobalTempTable(s),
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
            let callable = !is_reserved_non_proc && !self.peek().is_some_and(|t| is_reserved_word(&t.lexeme));
            if callable && self.body.first {
                let call = self.parse_exec_body(true)?;
                if !self.is_stmt_end() {
                    return Err(self.unexpected());
                }
                self.called = true;
                return Ok(Stmt::Exec(call));
            }
            if callable && self.body.at_start {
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
            && !self.check_kw_at(1, "DISTRIBUTED")
            && !self.check_kw_at(1, "TRANSACTION")
            && !self.check_kw_at(1, "TRY")
            && !self.check_kw_at(1, "DIALOG")
    }

    /// The options of a module after WITH. The kind is the word of CREATE.
    /// Returns whether they have RETURNS NULL ON NULL INPUT.
    fn module_options(&mut self, kind: &str) -> Result<bool, SqlError> {
        if !self.eat_kw("WITH") {
            return Ok(false);
        }
        let (mut bound, mut native, mut skips_null, mut seen_execute_as) = (false, false, false, false);
        loop {
            let name = self.parse_identifier()?;
            let option = name.to_ascii_uppercase();
            bound |= option == "SCHEMABINDING";
            native |= option == "NATIVE_COMPILATION";
            match option.as_str() {
                "EXECUTE" | "EXEC" if kind != "VIEW" => {
                    if seen_execute_as {
                        return Err(SqlError::new(102, 15, 1, format!("Incorrect syntax near '{name}'.")));
                    }
                    seen_execute_as = true;
                    self.expect_kw("AS")?;
                    self.execute_as = match self.peek().map(|t| &t.kind) {
                        Some(TokenKind::StringLit { value: user, .. }) => Some(ExecuteAs::User(user.clone())),
                        Some(TokenKind::Ident(word)) if word.eq_ignore_ascii_case("SELF") => Some(ExecuteAs::Creator),
                        Some(TokenKind::Ident(word)) if word.eq_ignore_ascii_case("OWNER") => Some(ExecuteAs::Owner),
                        Some(TokenKind::Ident(word)) if word.eq_ignore_ascii_case("CALLER") => None,
                        _ => return Err(self.unexpected()),
                    };
                    self.advance();
                }
                "EXECUTE" | "EXEC" => return Err(invalid_module_option(kind, 2)),
                "RETURNS" if kind == "FUNCTION" => {
                    skips_null = true;
                    self.expect_kw("NULL")?;
                    self.expect_kw("ON")?;
                    self.expect_kw("NULL")?;
                    self.expect_kw("INPUT")?;
                }
                "CALLED" if kind == "FUNCTION" => {
                    self.expect_kw("ON")?;
                    self.expect_kw("NULL")?;
                    self.expect_kw("INPUT")?;
                }
                "INLINE" if kind == "FUNCTION" => {
                    self.expect_tok(&TokenKind::Eq)?;
                    self.advance(); // ON | OFF
                }
                "ENCRYPTION" => {}
                "RECOMPILE" if kind == "PROCEDURE" => {}
                "SCHEMABINDING" if kind != "PROCEDURE" => {}
                // Only natively compiled procedures are schema bound.
                "SCHEMABINDING" | "NATIVE_COMPILATION" => {}
                "VIEW_METADATA" if kind == "VIEW" => {}
                "VIEW_METADATA" | "RECOMPILE" if kind != "FUNCTION" => {
                    return Err(invalid_module_option(kind, 1));
                }
                _ => return Err(SqlError::new(195, 15, 1, format!("'{name}' is not a recognized option."))),
            }
            if !self.eat_tok(&TokenKind::Comma) {
                if bound && !native && kind == "PROCEDURE" {
                    return Err(SqlError::new(10796, 15, 1,
                        "The SCHEMABINDING option is supported only for natively compiled modules, and is required for those modules."));
                }
                return Ok(skips_null);
            }
        }
    }

    fn at_trigger_switch(&self) -> bool {
        (self.check_kw("ENABLE") || self.check_kw("DISABLE")) && self.check_kw_at(1, "TRIGGER")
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
        if self.at_trigger_switch() {
            return true;
        }
        matches!(
            self.peek(),
            Some(Token { kind: TokenKind::Ident(s), .. }) if is_stmt_start_kw(s)
        )
    }

    fn parse_identifier(&mut self) -> Result<String, SqlError> {
        let Some(Token {
            kind:
                TokenKind::Ident(s)
                | TokenKind::BracketIdent(s)
                | TokenKind::QuotedIdent(s)
                | TokenKind::TempTable(s)
                | TokenKind::GlobalTempTable(s),
            ..
        }) = self.peek()
        else {
            return Err(self.unexpected());
        };
        let name = s.clone();
        self.note_empty_name(self.pos, &name);
        self.pos += 1;
        Ok(name)
    }

    /// The part of a name after a dot. `t.IDENTITYCOL` and `t.ROWGUIDCOL` read a column.
    fn parse_name_part(&mut self) -> Result<String, SqlError> {
        if self.check_kw("IDENTITYCOL") || self.check_kw("ROWGUIDCOL") {
            return self.parse_identifier();
        }
        if let Some(Token { kind: TokenKind::DollarIdent(name), .. }) = self.peek()
            && is_pseudocolumn(name)
        {
            let name = name.clone();
            self.pos += 1;
            return Ok(name);
        }
        self.parse_new_name()
    }

    /// The name of an object, a column or an alias.
    fn parse_new_name(&mut self) -> Result<String, SqlError> {
        if matches!(self.peek(), Some(Token { kind: TokenKind::Ident(s), .. }) if is_reserved_word(s)) {
            return Err(self.unexpected());
        }
        self.parse_identifier()
    }

    fn parse_object_name_or_var(&mut self) -> Result<ObjectName, SqlError> {
        if let Some(Token {
            kind: TokenKind::Var(v),
            ..
        }) = self.peek().cloned()
        {
            self.advance();
            // `@x.nodes()` reads a scalar.
            if !self.check_tok(&TokenKind::Dot) {
                self.mark_variable(Role::Source);
            }
            return Ok(ObjectName::single(format!("@{v}")));
        }
        self.parse_callable_name()
    }

    fn parse_object_name(&mut self) -> Result<ObjectName, SqlError> {
        while self.eat_tok(&TokenKind::Dot) {}
        let first = self.parse_new_name()?;
        self.parse_name_after(first)
    }

    /// The name of an object or of a function like `LEFT(...)`.
    fn parse_callable_name(&mut self) -> Result<ObjectName, SqlError> {
        if self.check_tok_at(1, &TokenKind::LParen) {
            return Ok(ObjectName::single(self.parse_identifier()?));
        }
        self.parse_object_name()
    }

    fn parse_name_after(&mut self, first: String) -> Result<ObjectName, SqlError> {
        let mut omits_schema = false;
        let mut parts = vec![first];
        while self.eat_tok(&TokenKind::Dot) {
            if self.check_tok(&TokenKind::Dot) {
                // `db..Table` omits schema -> treat missing middle part as "dbo"
                parts.push("dbo".to_string());
                omits_schema = true;
                self.advance();
                parts.push(self.parse_name_part()?);
            } else {
                parts.push(self.parse_name_part()?);
            }
        }
        // A temporary table has no other place than tempdb.
        if !self.keeps_place && (2..=3).contains(&parts.len()) && parts.last().is_some_and(|name| name.starts_with('#')) {
            let name = parts.pop().unwrap_or_default();
            if parts.len() == 2 {
                self.ignored_databases.push(parts.swap_remove(0));
            }
            return Ok(ObjectName::single(name));
        }
        Ok(ObjectName { parts, omits_schema })
    }

    fn parse_sql_type(&mut self) -> Result<SqlType, SqlError> {
        self.parse_sql_type_with_default_len(1)
    }

    fn parse_sql_type_or_alias(&mut self) -> Result<SqlType, SqlError> {
        self.parse_sql_type_or_alias_with_default_len(1)
    }

    /// A size after the name of a type that is not one of the system. None is another text in parentheses.
    pub(super) fn skip_type_size(&mut self) -> Option<bool> {
        if !self.check_tok(&TokenKind::LParen) {
            return Some(false);
        }
        let number = |p: &Self, at: usize| matches!(p.peek_n(at), Some(Token { kind: TokenKind::IntLit(_), .. }));
        let length = if self.check_kw_at(1, "MAX") || number(self, 1) && self.check_tok_at(2, &TokenKind::RParen) {
            3
        } else if number(self, 1) && self.check_tok_at(2, &TokenKind::Comma) && number(self, 3) {
            5
        } else {
            return None;
        };
        if !self.check_tok_at(length - 1, &TokenKind::RParen) {
            return None;
        }
        self.pos += length;
        Some(true)
    }

    fn parse_sql_type_or_alias_with_default_len(
        &mut self,
        default_len: u16,
    ) -> Result<SqlType, SqlError> {
        if self.check_tok_at(1, &TokenKind::Dot) && !self.check_kw("SYS") {
            let obj = self.parse_object_name()?;
            let sized = self.skip_type_size().unwrap_or(false);
            return Ok(SqlType::UserDefined(Box::new(obj.display() + if sized { "(" } else { "" })));
        }
        let saved = self.pos;
        match self.parse_sql_type_with_default_len(default_len) {
            Ok(ty) => Ok(ty),
            Err(error) if is_type_size_error(&error) => Err(error),
            Err(orig_err) => {
                self.pos = saved;
                if let Ok(obj) = self.parse_object_name() {
                    let sized = match self.skip_type_size() {
                        Some(sized) => sized,
                        None => {
                            self.pos = saved;
                            return Err(orig_err);
                        }
                    };
                    if sized {
                        return Ok(SqlType::UserDefined(Box::new(obj.display() + "(")));
                    }
                    return Ok(SqlType::UserDefined(Box::new(obj.display())));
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
                    let p = self.parse_type_size()?;
                    let scale = if self.eat_tok(&TokenKind::Comma) { Some(self.parse_type_scale()?) } else { None };
                    let p = self.check_precision(&upper, p, scale)?;
                    let s = scale.unwrap_or(0);
                    SqlType::fixed_decimal(p as u8, s as u8, upper == "NUMERIC")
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
                "TIME" => SqlType::Time(self.parse_time_scale()?),
                "DATETIME2" => SqlType::DateTime2(self.parse_time_scale()?),
                "DATETIMEOFFSET" => SqlType::DateTimeOffset(self.parse_time_scale()?),
                "FLOAT" => {
                    match self.parse_float_precision()? {
                        1..=24 => SqlType::Real,
                        _ => SqlType::Float,
                    }
                }
                "VECTOR" if pockettsql_types::version::has_json_type() => {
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
                _ => match plain_type(&upper, default_len) {
                    Some(ty) => {
                        self.refuse_width(&upper)?;
                        ty
                    }
                    None => return Err(self.syntax_err(format!("Unsupported type '{name}'."))),
                },
            };
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(ty);
        }

        plain_type(&upper, default_len).ok_or_else(|| self.syntax_err(format!("Unknown data type '{name}'.")))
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


}

/// The type with this name that has no size in parentheses.
fn plain_type(upper: &str, default_len: u16) -> Option<SqlType> {
    Some(match upper {
        "BIT" => SqlType::Bit,
        "TINYINT" => SqlType::TinyInt,
        "SMALLINT" => SqlType::SmallInt,
        "INT" | "INTEGER" => SqlType::Int,
        "BIGINT" => SqlType::BigInt,
        "REAL" => SqlType::Real,
        "FLOAT" => SqlType::Float,
        "DECIMAL" | "NUMERIC" => SqlType::fixed_decimal(18, 0, upper == "NUMERIC"),
        "MONEY" => SqlType::Money,
        "SMALLMONEY" => SqlType::SmallMoney,
        "CHAR" => SqlType::Char(default_len),
        "VARCHAR" => SqlType::VarChar(Some(default_len)),
        "TEXT" => SqlType::Text,
        "NCHAR" => SqlType::NChar(default_len),
        "NVARCHAR" => SqlType::NVarChar(Some(default_len)),
        "NTEXT" => SqlType::NText,
        "XML" => SqlType::Xml,
        "JSON" if pockettsql_types::version::has_json_type() => SqlType::Json,
        "HIERARCHYID" => SqlType::HierarchyId,
        "SQL_VARIANT" => SqlType::SqlVariant,
        "GEOMETRY" => SqlType::Geometry,
        "GEOGRAPHY" => SqlType::Geography,
        "BINARY" => SqlType::Binary(default_len),
        "VARBINARY" => SqlType::VarBinary(Some(default_len)),
        "IMAGE" => SqlType::Image,
        "UNIQUEIDENTIFIER" => SqlType::UniqueIdentifier,
        "DATE" => SqlType::Date,
        "TIME" => SqlType::Time(7),
        "DATETIME" => SqlType::DateTime,
        "SMALLDATETIME" => SqlType::SmallDateTime,
        "DATETIME2" => SqlType::DateTime2(7),
        "DATETIMEOFFSET" => SqlType::DateTimeOffset(7),
        "ROWVERSION" | "TIMESTAMP" => SqlType::RowVersion,
        "SYSNAME" => SqlType::NVarChar(Some(128)),
        _ => return None,
    })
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

/// Names that stand for a column with a property, or for a column of a graph table.
fn is_pseudocolumn(name: &str) -> bool {
    ["$IDENTITY", "$ROWGUID", "$NODE_ID", "$EDGE_ID", "$FROM_ID", "$TO_ID"].iter().any(|p| name.eq_ignore_ascii_case(p))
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

// Measured on SQL Server 2022 and 2025. Sorted, because the lookup is binary.
const RESERVED_WORDS: &[&str] = &[
    "ADD", "ALL", "ALTER", "AND", "ANY", "AS", "ASC", "AUTHORIZATION", "BACKUP", "BEGIN", "BETWEEN",
    "BREAK", "BROWSE", "BULK", "BY", "CASCADE", "CASE", "CHECK", "CHECKPOINT", "CLOSE", "CLUSTERED",
    "COALESCE", "COLLATE", "COLUMN", "COMMIT", "COMPUTE", "CONSTRAINT", "CONTAINS", "CONTAINSTABLE",
    "CONTINUE", "CONVERT", "CREATE", "CROSS", "CURRENT", "CURRENT_DATE", "CURRENT_TIME",
    "CURRENT_TIMESTAMP", "CURRENT_USER", "CURSOR", "DATABASE", "DBCC", "DEALLOCATE", "DECLARE",
    "DEFAULT", "DELETE", "DENY", "DESC", "DISTINCT", "DISTRIBUTED", "DOUBLE", "DROP", "ELSE", "END",
    "ERRLVL", "ESCAPE", "EXCEPT", "EXEC", "EXECUTE", "EXISTS", "EXIT", "EXTERNAL", "FETCH", "FILE",
    "FILLFACTOR", "FOR", "FOREIGN", "FREETEXT", "FREETEXTTABLE", "FROM", "FULL", "FUNCTION", "GOTO",
    "GRANT", "GROUP", "HAVING", "HOLDLOCK", "IDENTITY", "IDENTITYCOL", "IDENTITY_INSERT", "IF",
    "IN", "INDEX", "INNER", "INSERT", "INTERSECT", "INTO", "IS", "JOIN", "KEY", "KILL", "LEFT",
    "LIKE", "LINENO", "MERGE", "NATIONAL", "NOCHECK", "NONCLUSTERED", "NOT", "NULL", "NULLIF", "OF",
    "OFF", "OFFSETS", "ON", "OPEN", "OPENDATASOURCE", "OPENQUERY", "OPENROWSET", "OPENXML",
    "OPTION", "OR", "ORDER", "OUTER", "OVER", "PERCENT", "PIVOT", "PLAN", "PRIMARY", "PRINT",
    "PROC", "PROCEDURE", "PUBLIC", "RAISERROR", "READ", "READTEXT", "RECONFIGURE", "REFERENCES",
    "REPLICATION", "RESTORE", "RESTRICT", "RETURN", "REVERT", "REVOKE", "RIGHT", "ROLLBACK",
    "ROWCOUNT", "ROWGUIDCOL", "RULE", "SAVE", "SCHEMA", "SELECT", "SEMANTICKEYPHRASETABLE",
    "SEMANTICSIMILARITYDETAILSTABLE", "SEMANTICSIMILARITYTABLE",
    "SESSION_USER", "SET", "SETUSER", "SHUTDOWN", "SOME", "STATISTICS", "SYSTEM_USER", "TABLE",
    "TABLESAMPLE", "TEXTSIZE", "THEN", "TO", "TOP", "TRAN", "TRANSACTION", "TRIGGER", "TRUNCATE",
    "TRY_CONVERT", "TSEQUAL", "UNION", "UNIQUE", "UNPIVOT", "UPDATE", "UPDATETEXT", "USE", "USER",
    "VALUES", "VARYING", "VIEW", "WAITFOR", "WHEN", "WHERE", "WHILE", "WITH", "WRITETEXT",
];

/// Reserved words that are a value without an argument list.
fn is_value_word(s: &str) -> bool {
    ["CURRENT_DATE", "CURRENT_TIME", "CURRENT_TIMESTAMP", "CURRENT_USER", "IDENTITYCOL", "ROWGUIDCOL",
        "SESSION_USER", "SYSTEM_USER", "USER"].iter().any(|word| s.eq_ignore_ascii_case(word))
}

/// Words that name something only in brackets or quotes.
pub(crate) fn is_reserved_word(s: &str) -> bool {
    RESERVED_WORDS.binary_search(&s.to_ascii_uppercase().as_str()).is_ok()
}

#[cfg(test)]
mod reserved_word_tests {
    use crate::parse_batch;

    // Every error is the one of SQL Server 2022 and 2025.
    #[test]
    fn a_reserved_word_is_a_name_only_in_brackets() {
        for sql in [
            "SELECT t.Order FROM dbo.t", "SELECT * FROM dbo.User", "SELECT * FROM Plan", "EXEC dbo.Fetch",
            "INSERT INTO Rule(a) VALUES (1)", "INSERT t(Key) VALUES (1)", "UPDATE t SET Percent = 1",
            "UPDATE t SET t.Percent = 1", "CREATE TABLE Plan (a int)", "CREATE INDEX i ON t(Key)",
            "ALTER TABLE t DROP COLUMN Read", "WITH Open AS (SELECT 1 AS a) SELECT 1 AS b",
            "SELECT * FROM (VALUES (1)) v(File)", "CREATE TABLE t(a int, CONSTRAINT Check CHECK (a > 0))",
        ] {
            assert_eq!(parse_batch(sql).err().map(|e| e.number), Some(156), "{sql}");
        }
        for sql in [
            "SELECT t.[Order], \"Key\" FROM dbo.[User] t", "SELECT USER, CURRENT_TIMESTAMP, SYSTEM_USER AS s",
            "SELECT LEFT('a', 1), COALESCE(1, 2), RIGHT('b', 1)", "INSERT [Rule]([Key]) VALUES (1)",
            "SELECT t.IDENTITYCOL FROM t", "SELECT Value, Type, Name, State, Status FROM t",
        ] {
            assert!(parse_batch(sql).is_ok(), "{sql}");
        }
    }
}
