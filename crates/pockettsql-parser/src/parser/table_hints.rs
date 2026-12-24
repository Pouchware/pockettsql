//! The hints after a table: `WITH (UPDLOCK, INDEX (i))`.
use super::*;

/// Which part of a statement the table is.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum HintedTable {
    Source,
    /// The target of UPDATE, DELETE or MERGE.
    Target,
    InsertTarget,
}

fn isolation(hint: &str) -> Option<u8> {
    Some(match hint {
        "NOLOCK" | "READUNCOMMITTED" => 0,
        "READCOMMITTED" => 1,
        "READCOMMITTEDLOCK" => 2,
        "REPEATABLEREAD" => 3,
        "SERIALIZABLE" | "HOLDLOCK" => 4,
        "SNAPSHOT" => 5,
        _ => return None,
    })
}

const SIZES: [&str; 4] = ["ROWLOCK", "PAGLOCK", "TABLOCK", "TABLOCKX"];
const KINDS: [&str; 2] = ["UPDLOCK", "XLOCK"];

fn conflict(a: &str, b: &str) -> bool {
    let both = |group: &[&str]| a != b && group.contains(&a) && group.contains(&b);
    let dirty = |read: &str, lock: &str| isolation(read) == Some(0) && (SIZES.contains(&lock) || KINDS.contains(&lock));
    both(&SIZES) || both(&KINDS) || dirty(a, b) || dirty(b, a)
        || matches!((isolation(a), isolation(b)), (Some(x), Some(y)) if x != y)
}

fn is_hint(word: &str) -> bool {
    is_table_hint_kw(word) || word == "FORCESCAN"
}

impl Parser<'_> {
    pub(super) fn is_table_hint_kw_at(&self, offset: usize) -> bool {
        matches!(self.peek_n(offset), Some(Token { kind: TokenKind::Ident(s), .. }) if is_table_hint_kw(s))
    }

    /// A single hint can stand without WITH.
    pub(super) fn is_bare_hint(&self) -> bool {
        self.check_tok(&TokenKind::LParen) && self.is_table_hint_kw_at(1) && self.check_tok_at(2, &TokenKind::RParen)
    }

    pub(super) fn parse_table_hints(&mut self, table: HintedTable) -> Result<Vec<String>, SqlError> {
        if self.check_kw("WITH") && self.check_tok_at(1, &TokenKind::LParen) {
            self.advance();
        } else if !self.is_bare_hint() || table != HintedTable::Source {
            return Ok(Vec::new());
        }
        self.expect_tok(&TokenKind::LParen)?;
        let line = self.current_line();
        let mut hints: Vec<String> = Vec::new();
        loop {
            if let Some(hint) = self.parse_table_hint(line)? {
                if hints.iter().any(|other| conflict(other, &hint)) {
                    return Err(SqlError::new(1047, 15, 1, "Conflicting locking hints specified.").with_line(line));
                }
                hints.push(hint);
            }
            // The comma between hints is optional.
            if !self.eat_tok(&TokenKind::Comma) && self.check_tok(&TokenKind::RParen) {
                break;
            }
        }
        self.advance();
        check_target(&hints, table).map_err(|error| error.with_line(line))?;
        Ok(hints)
    }

    fn parse_table_hint(&mut self, line: i32) -> Result<Option<String>, SqlError> {
        let word = match self.peek().map(|t| &t.kind) {
            // The number of an index.
            Some(TokenKind::IntLit(_)) if self.check_kw_before("WITH") => {
                self.advance();
                return Ok(None);
            }
            Some(TokenKind::Ident(word)) if !is_reserved_word(word) || word.eq_ignore_ascii_case("INDEX") || is_hint(&word.to_ascii_uppercase()) => word.clone(),
            _ => return Err(self.unexpected()),
        };
        self.advance();
        let hint = word.to_ascii_uppercase();
        match hint.as_str() {
            "INDEX" => {
                if self.eat_tok(&TokenKind::Eq) {
                    self.parse_index_reference()?;
                } else {
                    self.expect_tok(&TokenKind::LParen)?;
                    self.parse_index_reference()?;
                    while self.eat_tok(&TokenKind::Comma) {
                        self.parse_index_reference()?;
                    }
                    self.expect_tok(&TokenKind::RParen)?;
                }
            }
            "FORCESEEK" => {
                if self.eat_tok(&TokenKind::LParen) {
                    self.parse_index_reference()?;
                    self.expect_tok(&TokenKind::LParen)?;
                    self.parse_ident_list()?;
                    self.expect_tok(&TokenKind::RParen)?;
                    self.expect_tok(&TokenKind::RParen)?;
                }
            }
            "SPATIAL_WINDOW_MAX_CELLS" => {
                self.expect_tok(&TokenKind::Eq)?;
                self.parse_type_scale()?;
            }
            _ if is_hint(&hint) => {}
            _ => return Err(SqlError::new(321, 15, 1, format!("\"{word}\" is not a recognized table hints option.")).with_line(line)),
        }
        Ok(Some(hint))
    }

    /// The parser is at the first hint of `WITH (`.
    fn check_kw_before(&self, word: &str) -> bool {
        self.pos >= 2 && self.tokens[self.pos - 2].lexeme.eq_ignore_ascii_case(word)
    }

    fn parse_index_reference(&mut self) -> Result<(), SqlError> {
        if !matches!(self.peek().map(|t| &t.kind), Some(TokenKind::IntLit(_))) {
            return self.parse_identifier().map(drop);
        }
        self.advance();
        Ok(())
    }
}

fn check_target(hints: &[String], table: HintedTable) -> Result<(), SqlError> {
    if table == HintedTable::Source {
        return Ok(());
    }
    let has = |name: &str| hints.iter().any(|hint| hint == name);
    let refused = if hints.iter().any(|hint| isolation(hint) == Some(0)) {
        (1065, "The NOLOCK and READUNCOMMITTED lock hints are not allowed for target tables of INSERT, UPDATE, DELETE or MERGE statements.")
    } else if has("FORCESEEK") {
        (10724, "The FORCESEEK hint is not allowed for target tables of INSERT, UPDATE, or DELETE statements.")
    } else if has("FORCESCAN") {
        (10745, "The FORCESCAN hint is not allowed for target tables of INSERT, UPDATE, or DELETE statements.")
    } else if table == HintedTable::InsertTarget && has("READPAST") {
        (4102, "The READPAST lock hint is only allowed on target tables of UPDATE and DELETE and on tables specified in an explicit FROM clause.")
    } else if table == HintedTable::InsertTarget && has("READCOMMITTEDLOCK") {
        (4140, "The READCOMMITTEDLOCK lock hint is not allowed on the target table of an INSERT statement.")
    } else {
        return Ok(());
    };
    Err(SqlError::new(refused.0, 15, 1, refused.1))
}
