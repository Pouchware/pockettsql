//! Variables of a batch. The server resolves them in text order before it
//! runs the first statement, so the errors do not depend on control flow.
use pockettsql_types::collation::Name;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use pockettsql_types::SqlError;

use crate::lexer::{Token, TokenKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// Declares a scalar for the statements that follow.
    Scalar,
    /// Declares a table for the statements that follow.
    Table,
    /// Declares a variable of a user type or a cursor.
    Other,
    /// Declares a parameter, which is visible at once.
    Parameter,
    /// Assignment in UPDATE.
    Assign,
    /// Assignment in SET or SELECT, which is resolved after its value.
    Target,
    /// The end of the value of a `Target`, with the error state of the server.
    Resolve { state: u8 },
    /// Table source or target.
    Source,
    /// Name of a parameter of the called procedure.
    Name,
}

/// What the parser notes about positions in the token list.
#[derive(Debug, Default)]
pub(crate) struct Marks {
    pub roles: BTreeMap<usize, Role>,
    pub statements: BTreeSet<usize>,
    /// Positions after which the server can report another error.
    pub resumes: BTreeSet<usize>,
    /// Targets by the position after their value.
    pub targets: BTreeMap<usize, (usize, u8)>,
    /// Tokens between a syntax error and the place where the parser went on.
    pub skipped: Vec<(usize, usize)>,
}

#[derive(Debug, Clone, PartialEq)]
struct Use {
    name: String,
    line: i32,
    /// `None` reads the value.
    role: Option<Role>,
    statement: usize,
    segment: usize,
    position: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Variables {
    uses: Vec<Use>,
    module: Option<Arc<str>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Scalar,
    Table,
    Other,
}

fn scalar_error(name: &str, severity: u8, state: u8, line: i32) -> SqlError {
    SqlError::new(137, severity, state, format!("Must declare the scalar variable \"@{name}\".")).with_line(line)
}

fn table_error(name: &str, severity: u8, state: u8, line: i32) -> SqlError {
    SqlError::new(1087, severity, state, format!("Must declare the table variable \"@{name}\".")).with_line(line)
}

impl Variables {
    pub(crate) fn collect(tokens: &[Token], first: usize, marks: &Marks, module: Option<Arc<str>>) -> Self {
        let mut uses = Vec::new();
        let (mut statement, mut segment) = (first, first);
        let mut targets = marks.targets.range(first + 1..).peekable();
        let mut resolve = |uses: &mut Vec<Use>, pos: usize| {
            while let Some((&end, &(target, state))) = targets.next_if(|(end, _)| **end <= pos) {
                let Some(at) = uses.iter().rposition(|u| u.position == target) else { continue };
                uses.push(Use { role: Some(Role::Resolve { state }), position: end - 1, ..uses[at].clone() });
            }
        };
        for (pos, token) in tokens.iter().enumerate().skip(first) {
            resolve(&mut uses, pos);
            if marks.skipped.iter().any(|&(from, to)| (from..to).contains(&pos)) {
                continue;
            }
            if marks.statements.contains(&pos) {
                (statement, segment) = (pos, pos);
            }
            match &token.kind {
                TokenKind::Ident(word) if word.eq_ignore_ascii_case("SELECT") => segment = pos,
                TokenKind::Var(name) => {
                    if marks.resumes.contains(&pos) {
                        segment = pos;
                    }
                    let role = marks.roles.get(&pos).copied();
                    if role != Some(Role::Name) {
                        uses.push(Use { name: name.clone(), line: token.span.line, role, statement, segment, position: pos });
                    }
                }
                _ => {}
            }
        }
        resolve(&mut uses, tokens.len());
        Self { uses, module }
    }

    /// The compile errors of the batch as one chain. `parameters` are
    /// declared outside the text.
    pub fn check<'a>(&self, parameters: impl IntoIterator<Item = &'a str>) -> Result<(), SqlError> {
        self.check_with_tables(parameters.into_iter().map(|name| (name, false)))
    }

    /// Like `check`. The flag tells that a parameter is a table.
    pub fn check_with_tables<'a>(&self, parameters: impl IntoIterator<Item = (&'a str, bool)>) -> Result<(), SqlError> {
        self.undeclared(parameters, false).into_iter().map(|(_, error)| error).rev()
            .reduce(|next, error| error.followed_by(next))
            .map_or(Ok(()), |error| Err(error.in_module(self.module.clone())))
    }

    /// The compile errors with the token that each belongs to. After a syntax
    /// error the server does not check the kinds of variables.
    pub(crate) fn undeclared<'a>(
        &self, parameters: impl IntoIterator<Item = (&'a str, bool)>, failed: bool,
    ) -> Vec<(usize, SqlError)> {
        if self.uses.is_empty() {
            return Vec::new();
        }
        let mut declared: HashMap<String, Kind> = parameters.into_iter()
            .map(|(name, table)| {
                (name.trim_start_matches('@').name_key(), if table { Kind::Other } else { Kind::Scalar })
            }).collect();
        let mut errors: Vec<(usize, SqlError)> = Vec::new();
        let mut mismatch = None;
        let mut failed_segment = None;
        for statement in self.uses.chunk_by(|a, b| a.statement == b.statement) {
            let before = errors.len();
            let mut pending: Vec<(String, Kind)> = Vec::new();
            let mut opened = before;
            for item in statement {
                let key = item.name.name_key();
                let kind = match item.role {
                    Some(Role::Scalar) => Some(Kind::Scalar),
                    Some(Role::Table) => Some(Kind::Table),
                    Some(Role::Other | Role::Parameter) => Some(Kind::Other),
                    _ => None,
                };
                if let Some(kind) = kind {
                    if declared.contains_key(&key) || pending.iter().any(|(name, _)| *name == key) {
                        errors.push((item.position, SqlError::new(134, 15, 1, format!(
                            "The variable name '@{}' has already been declared. Variable names must be unique within a query batch or stored procedure.",
                            item.name)).with_line(item.line)));
                    } else if item.role == Some(Role::Parameter) {
                        declared.insert(key, kind);
                    } else {
                        pending.push((key, kind));
                    }
                    continue;
                }
                if item.role == Some(Role::Target) {
                    opened = errors.len();
                    continue;
                }
                // An error in the value hides the target.
                if matches!(item.role, Some(Role::Resolve { .. })) && errors.len() > opened {
                    continue;
                }
                let table = item.role == Some(Role::Source);
                match declared.get(&key) {
                    Some(Kind::Scalar) if table =>
                        drop(mismatch.get_or_insert_with(|| (item.position, table_error(&item.name, 16, 1, item.line)))),
                    Some(Kind::Table) if !table =>
                        drop(mismatch.get_or_insert_with(|| (item.position, scalar_error(&item.name, 16, 1, item.line)))),
                    Some(_) => {}
                    None if failed_segment == Some(item.segment) => {}
                    None => {
                        failed_segment = Some(item.segment);
                        errors.push((item.position, if table {
                            table_error(&item.name, 15, 2, item.line)
                        } else {
                            scalar_error(&item.name, 15, match item.role {
                                Some(Role::Assign) => 1,
                                Some(Role::Resolve { state }) => state,
                                _ => 2,
                            }, item.line)
                        }));
                    }
                }
            }
            // A declaration with an unresolved initial value declares nothing.
            if !errors[before..].iter().any(|(_, e)| e.number != 134) {
                declared.extend(pending);
            }
        }
        // The kind of a variable is checked only when every name resolves.
        if errors.is_empty() && !failed {
            errors.extend(mismatch);
        }
        errors
    }
}

#[cfg(test)]
mod tests {
    use crate::parser::{batch_errors, parse_batches};

    fn errors(sql: &str, parameters: &[&str]) -> Vec<(i32, u8, String)> {
        let mut next = match parse_batches(sql) {
            Ok(mut batches) => batches.remove(0).variables.check(parameters.iter().copied()).err(),
            Err(_) => batch_errors(sql, true, parameters.iter().map(|name| (*name, false))),
        };
        std::iter::from_fn(|| {
            let mut error = next.take()?;
            next = error.trailing_info.take().map(|e| *e);
            let name = error.message.split(['"', '\'']).nth(1).unwrap_or_default().to_owned();
            Some((error.number, error.state, name))
        }).collect()
    }

    #[test]
    fn names_resolve_in_text_order() {
        let one = |state, name: &str| vec![(137, state, name.to_owned())];
        assert_eq!(errors("SELECT 1; IF 1 = 0 SELECT @u, @w", &[]), one(2, "@u"));
        assert_eq!(errors("SELECT @u; DECLARE @u INT; SELECT @U", &[]), one(2, "@u"));
        assert_eq!(errors("SET @u = 1", &[]), one(1, "@u"));
        assert_eq!(errors("SET @u = @w", &[]), one(2, "@w"));
        assert_eq!(errors("SELECT @u; SELECT FROM", &[]), one(2, "@u"));
        assert_eq!(errors("SELECT @u = @w, @v = 1", &[]), one(2, "@w"));
        assert_eq!(errors("SELECT @u = 1, @v = 1", &[]), one(1, "@u"));
        assert_eq!(errors("DECLARE @@z INT = 1; SELECT @@z, @@FOO, @@ROWCOUNT", &[]), one(2, "@@FOO"));
        assert_eq!(errors("DECLARE @a INT = 1, @b INT = @a; SELECT @b", &[]),
            [(137, 2, "@a".into()), (137, 2, "@b".into())]);
        assert_eq!(errors("INSERT @t SELECT @u", &[]), [(1087, 2, "@t".into()), (137, 2, "@u".into())]);
        assert_eq!(errors("UPDATE @t SET @u = a, @v = b", &[]), [(1087, 2, "@t".into()), (137, 1, "@u".into())]);
        assert_eq!(errors("DECLARE @a INT, @A INT", &[]), [(134, 1, "@A".into())]);
        assert_eq!(errors("DECLARE @p INT", &["@p"]), [(134, 1, "@p".into())]);
        assert_eq!(errors("DECLARE @t TABLE (a INT); SELECT @t", &[]), one(1, "@t"));
        for sql in ["CREATE PROC p @a INT, @b INT = 1 AS SELECT @a, @b", "EXEC p @a = 1, @b = 2",
            "DECLARE @t TABLE (a INT); INSERT @t VALUES (1); DELETE FROM @t; SELECT * FROM @t x",
            "DECLARE @x XML; SELECT 1 FROM @x.nodes('/a') t(n); SET @x.modify('delete /a')",
            "DECLARE @c CURSOR; SET @c = CURSOR FOR SELECT 1; OPEN @c", "SELECT @p"]
        {
            assert_eq!(errors(sql, &["p"]), [], "{sql}");
        }
    }

    #[test]
    fn multi_error_recovery_around_with_and_bare_rollback() {
        assert_eq!(
            errors("ALTER DATABASE CURRENT SET QUERY_STORE ON WITH NO_WAIT", &[]),
            [(156, 1, "ON".into()), (319, 1, "with".into())]
        );
        assert_eq!(
            errors("ALTER DATABASE CURRENT SET QUERY_STORE OFF WITH ROLLBACK IMMEDIATE", &[]),
            [(156, 1, "OFF".into()), (319, 1, "with".into()), (102, 1, "IMMEDIATE".into())]
        );
        assert_eq!(
            errors("ALTER DATABASE CURRENT SET ACCELERATED_DATABASE_RECOVERY OFF WITH ROLLBACK IMMEDIATE", &[]),
            [(156, 1, "OFF".into()), (319, 1, "with".into()), (102, 1, "IMMEDIATE".into())]
        );
        assert_eq!(errors("ROLLBACK mytran", &[]), [(102, 1, "mytran".into())]);
        assert_eq!(errors("COMMIT mytran", &[]), [(102, 1, "mytran".into())]);
        assert_eq!(errors("SELECT 1) ROLLBACK 1", &[]), [(102, 1, ")".into())]);
        assert_eq!(
            errors("SELECT 1) ROLLBACK IMMEDIATE SELECT 2", &[]),
            [(102, 1, ")".into()), (102, 1, "IMMEDIATE".into())]
        );
    }
}
