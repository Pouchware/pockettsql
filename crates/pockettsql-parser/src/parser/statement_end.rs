//! A common table expression needs a semicolon after the statement before it.
//! Without one, WITH can still belong to that statement, and the error depends
//! on what the statement could have there.
use super::*;

/// What WITH would begin at the end of a statement.
#[derive(Clone, Copy)]
pub(super) enum OpenWith {
    TableHints,
    Columns,
    Grouping,
}

pub(super) fn needs_semicolon() -> SqlError {
    SqlError::new(319, 15, 1, "Incorrect syntax near the keyword 'with'. If this statement is a common table expression, an xmlnamespaces clause or a change tracking context clause, the previous statement must be terminated with a semicolon.")
}

impl Parser<'_> {
    pub(super) fn note_open_with(&mut self, factor: &TableFactor) {
        let with = match factor {
            TableFactor::Table { name, hints, .. } if hints.is_empty() && !name.table_name().starts_with('@') => OpenWith::TableHints,
            TableFactor::TableFunction { alias: None, .. } => OpenWith::Columns,
            _ => return,
        };
        self.open_with = Some((self.pos, with));
    }

    /// The error of a WITH that follows `last` without a semicolon.
    pub(super) fn unseparated_with(&mut self, last: Option<&Stmt>) -> Option<SqlError> {
        if std::mem::take(&mut self.after_error) || !self.check_kw("WITH") {
            return None;
        }
        let last = last?;
        let before = self.pos.checked_sub(1).map(|at| &self.tokens[at])?;
        let ends_block = ["END", "CATCH"].iter().any(|word| before.lexeme.eq_ignore_ascii_case(word));
        if matches!(before.kind, TokenKind::Semicolon | TokenKind::Colon)
            || matches!(last, Stmt::Declare(variables) if variables.last().is_some_and(|variable| variable.init.is_none()))
        {
            return None;
        }
        let open = self.open_with.filter(|(at, _)| *at == self.pos).map(|(_, with)| with);
        let start = self.marks.statements.range(..self.pos).next_back().copied().unwrap_or_default();
        let is = |offset: usize, words: &[&str]| self.tokens.get(start + offset)
            .is_some_and(|token| words.iter().any(|word| token.lexeme.eq_ignore_ascii_case(word)));
        let has = |word: &str| self.tokens[start..self.pos].iter().any(|token| token.lexeme.eq_ignore_ascii_case(word));
        // These statements have options after WITH.
        let takes_names = is(0, &["KILL", "BULK", "TRUNCATE"])
            || is(0, &["EXEC", "EXECUTE"]) && !is(1, &["AS"]) && !has("WITH")
            || is(0, &["ALTER"]) && (is(1, &["INDEX"]) || is(1, &["TABLE"]) && !has("WITH") && (has("ADD") || has("COLUMN") && !has("DROP")))
            || is(0, &["DROP"]) && is(1, &["INDEX"])
            || is(0, &["CREATE"]) && is(1, &["USER", "SCHEMA"])
            || matches!(last, Stmt::Exec(_)) && !has("WITH")
            || matches!(last, Stmt::Insert(insert) if matches!(insert.source, InsertSource::Exec(_)))
            || matches!(last, Stmt::Delete(delete) if delete.from.is_empty() && delete.where_clause.is_none()
                && delete.output.is_none() && delete.hints.is_empty() && !has("OPTION"));
        let takes_values = is(0, &["DBCC", "REVERT"])
            || is(0, &["EXEC", "EXECUTE"]) && is(1, &["AS"])
            || is(0, &["UPDATE"]) && is(1, &["STATISTICS"])
            || is(0, &["CREATE"]) && !has("WITH") && (is(1, &["STATISTICS"]) || has("INDEX") && !is(1, &["TABLE"]));
        if ends_block {
            return Some(needs_semicolon());
        }
        if open.is_none() && !takes_names && !takes_values {
            return Some(needs_semicolon());
        }
        let line = self.current_line();
        self.pos += 1;
        let Some(word) = self.peek().map(|token| match &token.kind {
            TokenKind::BracketIdent(name) | TokenKind::QuotedIdent(name) => name.clone(),
            _ => token.lexeme.clone(),
        }) else {
            return Some(SqlError::syntax("Incorrect syntax near 'WITH'.", line));
        };
        Some(match open {
            Some(OpenWith::TableHints) => SqlError::new(336, 15, 1, format!("Incorrect syntax near '{word}'. If this is intended to be a common table expression, you need to explicitly terminate the previous statement with a semi-colon.")),
            Some(OpenWith::Grouping) => SqlError::new(155, 15, 1, format!("'{word}' is not a recognized GROUP BY option.")),
            Some(OpenWith::Columns) => self.unexpected(),
            None => {
                self.pos += usize::from(takes_values);
                self.unexpected()
            }
        })
    }
}
