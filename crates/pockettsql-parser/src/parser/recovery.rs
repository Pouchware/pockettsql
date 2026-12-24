//! What the server reports after a syntax error. It goes on at the next word
//! that can begin a statement and reads the rest as if nothing had happened.
//! It reports a further syntax error only after it accepted three tokens.
use super::*;

/// An error that ended a statement.
struct Failure {
    at: usize,
    /// Where the parser goes on.
    resume: usize,
    error: SqlError,
}

/// The errors of a batch by their position in its text.
#[derive(Default)]
pub(super) struct Errors {
    failures: Vec<Failure>,
    /// Errors of statements that the parser accepts, and whether a syntax
    /// error soon after it is hidden.
    noted: Vec<(usize, SqlError, bool)>,
    /// The end of the text that the lexer accepts, with its error.
    pub(super) lexer: Option<(usize, SqlError)>,
}

/// Errors that come from the text alone. The others are limits of the parser.
fn can_resume(error: &SqlError) -> bool {
    error.severity == 15 || is_type_size_error(error)
}

/// A word that can only begin a statement.
fn begins_statement(word: &str) -> bool {
    const OTHER: [&str; 8] = ["BACKUP", "RESTORE", "KILL", "SHUTDOWN", "RECONFIGURE", "READTEXT", "WRITETEXT", "UPDATETEXT"];
    is_stmt_start_kw(word) && !["THROW", "SEND", "RECEIVE", "WITH"].iter().any(|name| word.eq_ignore_ascii_case(name))
        || OTHER.iter().any(|name| word.eq_ignore_ascii_case(name))
}

impl Parser<'_> {
    pub(super) fn has_failed(&self) -> bool {
        !self.found.failures.is_empty()
    }

    /// Goes on after an error in the statement that began at `start`. Inside a
    /// block that already has a statement its END still belongs to it.
    pub(super) fn recover(&mut self, start: usize, error: SqlError, in_block: bool) -> Result<(), SqlError> {
        if !can_resume(&error) {
            return Err(error);
        }
        let at = self.pos.clamp(start, self.tokens.len());
        // What a failed statement declares does not exist.
        // DECLARE ends only with a token that can follow it.
        let ends = at > 0 && !matches!(self.tokens[at - 1].kind, TokenKind::Semicolon) && !self.tokens[at - 1].lexeme.eq_ignore_ascii_case("END");
        let statement = self.marks.statements.range(..at + usize::from(!ends)).next_back().copied().unwrap_or(start);
        for (_, role) in self.marks.roles.range_mut(statement..at.max(statement)) {
            if matches!(role, Role::Scalar | Role::Table) {
                *role = Role::Name;
            }
        }
        let stuck = at == start && matches!(self.peek(), Some(Token { kind: TokenKind::Ident(_), .. }));
        let mut resume = at + usize::from(stuck);
        while resume < self.tokens.len() && !self.can_resume_at(resume, in_block) {
            resume += 1;
        }
        self.pos = resume;
        if self.check_kw("WITH") {
            self.note(resume, SqlError::new(319, 15, 1, "Incorrect syntax near the keyword 'with'. If this statement is a common table expression, an xmlnamespaces clause or a change tracking context clause, the previous statement must be terminated with a semicolon."));
        }
        self.marks.skipped.push((at, resume));
        self.found.failures.push(Failure { at, resume, error });
        self.place = Place::Nested;
        self.open_cases = 0;
        self.sequences_used = false;
        self.nested = Default::default();
        Ok(())
    }

    fn can_resume_at(&self, at: usize, in_block: bool) -> bool {
        let next = self.tokens.get(at + 1);
        let next_is = |word: &str| next.is_some_and(|token| token.lexeme.eq_ignore_ascii_case(word));
        match &self.tokens[at].kind {
            TokenKind::Semicolon => true,
            TokenKind::LParen => next_is("SELECT"),
            TokenKind::Ident(word) => begins_statement(word)
                || word.eq_ignore_ascii_case("GO")
                || in_block && word.eq_ignore_ascii_case("END")
                || word.eq_ignore_ascii_case("WITH")
                    && matches!(next, Some(Token { kind: TokenKind::Ident(_), .. }))
                    && self.tokens.get(at + 2).is_some_and(|token| token.lexeme == "(" || token.lexeme.eq_ignore_ascii_case("AS"))
                || !is_reserved_word(word) && next.is_some_and(|token| token.kind == TokenKind::Colon),
            _ => false,
        }
    }

    /// An END or ELSE that belongs to no statement of the batch.
    pub(super) fn stray_word(&mut self) -> SqlError {
        match self.peek() {
            // END could begin END CONVERSATION, so the next word is wrong.
            Some(token) if token.lexeme.eq_ignore_ascii_case("END") => {
                let (near, line) = (token.lexeme.clone(), token.span.line);
                self.pos += 1;
                if self.is_eof() {
                    return SqlError::syntax(format!("Incorrect syntax near '{near}'."), line);
                }
                self.unexpected()
            }
            _ => self.unexpected(),
        }
    }

    /// The result of a batch, with the errors that did not stop the parser.
    pub(super) fn finish(&mut self, parsed: Result<StmtList, SqlError>) -> Result<StmtList, SqlError> {
        self.collect_noted(parsed.is_ok() && !self.has_failed());
        let stmts = match parsed {
            Ok(stmts) => stmts,
            Err(error) => {
                let at = self.pos.min(self.tokens.len());
                self.found.failures.push(Failure { at, resume: self.tokens.len(), error });
                StmtList::default()
            }
        };
        self.report(Vec::new()).map_or(Ok(stmts), Err)
    }

    pub(super) fn add_noted(&mut self, at: usize, error: SqlError) {
        // The server leaves a statement at its first unknown function.
        let leaves = super::body_rules::leaves_statement(error.number);
        self.found.noted.push((at, error, leaves));
    }

    /// All errors as one chain, together with undeclared variables.
    pub(super) fn report(&self, undeclared: Vec<(usize, SqlError)>) -> Option<SqlError> {
        enum Event<'e> {
            Always(&'e SqlError, Option<usize>),
            Syntax(&'e SqlError, usize),
        }
        let next = |at: usize| (at + 1..self.tokens.len())
            .find(|&i| self.tokens[i].kind != TokenKind::Semicolon && self.can_resume_at(i, true)).unwrap_or(self.tokens.len());
        let mut events: Vec<(usize, Event)> = Vec::new();
        if let Some((end, error)) = &self.found.lexer {
            events.push((*end, Event::Always(error, None)));
        }
        // The server sees the token after a variable first.
        events.extend(undeclared.iter().map(|(at, error)| (at + 1, Event::Always(error, Some(next(*at))))));
        for (at, error, leaves) in &self.found.noted {
            let resume = leaves.then(|| next(*at));
            events.push((*at, if error.number == 111 { Event::Syntax(error, *at) } else { Event::Always(error, resume) }));
        }
        events.extend(self.found.failures.iter().map(|failure| (failure.at, if matches!(failure.error.number, 102 | 156) {
            Event::Syntax(&failure.error, failure.resume)
        } else {
            Event::Always(&failure.error, Some(failure.resume))
        })));
        events.sort_by_key(|(at, _)| *at);
        let mut accepted_from = None;
        let mut left_until = 0;
        let mut shown = Vec::new();
        for (at, event) in events {
            match event {
                Event::Always(error, resume) => {
                    if super::body_rules::leaves_statement(error.number) {
                        if at < left_until {
                            continue;
                        }
                        left_until = resume.unwrap_or(left_until);
                    }
                    shown.push(error.clone());
                    accepted_from = resume.or(accepted_from);
                }
                Event::Syntax(error, resume) => {
                    if accepted_from.is_none_or(|from| at >= from + 3) {
                        shown.push(error.clone());
                    }
                    accepted_from = Some(resume);
                }
            }
        }
        shown.into_iter().rev().reduce(|next, error| error.followed_by(next))
    }
}

/// Every error of a text that does not parse. An undeclared variable has its
/// place between the syntax errors. The flag tells that a parameter is a table.
pub fn batch_errors<'a>(
    input: &str, quoted_identifier: bool, parameters: impl IntoIterator<Item = (&'a str, bool)>,
) -> Option<SqlError> {
    let (tokens, lexer) = crate::lexer::tokens_before_error(input, quoted_identifier);
    let mut p = Parser::new(input, tokens);
    let end = p.tokens.len();
    let mut unclosed_text = None;
    if let Some(mut error) = lexer {
        unclosed_text = match error.number {
            105 => Some(error.trailing_info.take()),
            113 => None,
            // A sign that begins no token.
            _ => Some(Some(Box::new(error.clone()))),
        };
        if matches!(error.number, 105 | 113) {
            p.found.lexer = Some((end, error));
        }
    }
    let parsed = p.parse_batches();
    if parsed.is_ok() && p.found.lexer.is_none() && unclosed_text.is_none() {
        return None;
    }
    if let Some(near) = unclosed_text {
        // The text is a value, so the end of the tokens is no error.
        p.found.failures.retain(|failure| failure.at < end);
        if let Some(error) = near {
            p.found.failures.push(Failure { at: end, resume: end, error: *error });
        }
    }
    let end = p.pos.min(end);
    let variables = Variables::collect(&p.tokens[..end], p.batch_start, &p.marks, None);
    let undeclared = variables.undeclared(parameters, p.has_failed());
    p.report(undeclared).map(|error| error.in_module(p.module.clone()))
}
