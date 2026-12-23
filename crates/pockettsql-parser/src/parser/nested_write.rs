//! `INSERT ... SELECT ... FROM (UPDATE ... OUTPUT ...) AS x`.
use super::*;

#[derive(Default)]
pub(super) struct Nested {
    /// The parser is inside such a write.
    open: bool,
    /// The write, and its first and last token.
    found: Option<(NestedWrite, usize, usize)>,
}

fn refused(number: i32, text: &str) -> SqlError {
    SqlError::new(number, 15, 1, text)
}

/// What the FROM clause contains, as the messages have it.
const CONTAINS: &str = "when the FROM clause contains a nested INSERT, UPDATE, DELETE, or MERGE statement.";
const WRITE: &str = "A nested INSERT, UPDATE, DELETE, or MERGE statement";
const JOINED: &str = "is not allowed on either side of a JOIN or APPLY operator.";

impl Parser<'_> {
    /// The parser is after the opening parenthesis.
    pub(super) fn parse_nested_write(&mut self) -> Result<TableFactor, SqlError> {
        let start = self.pos;
        let line = self.current_line();
        if self.nested.open {
            return Err(refused(10731, &format!("{WRITE} is not allowed inside another nested INSERT, UPDATE, DELETE, or MERGE statement.")).with_line(line));
        }
        self.nested.open = true;
        let stmt = if self.check_kw("INSERT") { self.parse_insert().map(Stmt::Insert) }
            else if self.check_kw("UPDATE") { self.parse_update().map(Stmt::Update) }
            else if self.check_kw("DELETE") { self.parse_delete().map(Stmt::Delete) }
            else { self.parse_merge().map(Stmt::Merge) };
        self.nested.open = false;
        let stmt = stmt?;
        let output = match &stmt {
            Stmt::Insert(i) => &i.output,
            Stmt::Update(u) => &u.output,
            Stmt::Delete(d) => &d.output,
            Stmt::Merge(m) => &m.output,
            _ => &None,
        };
        match output {
            Some(out) if out.into_table.is_none() => {}
            Some(out) if !out.client.is_empty() =>
                return Err(refused(10720, "An OUTPUT INTO clause is not allowed in a nested INSERT, UPDATE, DELETE, or MERGE statement.").with_line(line)),
            _ => return Err(refused(10716, &format!("{WRITE} must have an OUTPUT clause.")).with_line(line)),
        }
        self.expect_tok(&TokenKind::RParen)?;
        let end = self.pos;
        let alias = self.parse_optional_alias(false)?.ok_or_else(|| self.unexpected())?;
        let columns = if self.eat_tok(&TokenKind::LParen) {
            let columns = self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            columns
        } else {
            Vec::new()
        };
        // The parser can read the same text again.
        if self.nested.found.as_ref().is_some_and(|(_, earlier, _)| *earlier != start) {
            return Err(refused(10727, &format!("{WRITE} {JOINED}")).with_line(line));
        }
        self.nested.found = Some((NestedWrite { stmt, alias: alias.clone(), columns }, start, end));
        Ok(TableFactor::Table {
            name: ObjectName::single(NestedWrite::TABLE), system_time: None, tablesample: None, hints: Vec::new(), alias: Some(alias),
        })
    }

    /// The write that the query of an INSERT reads. The query starts at `start`.
    pub(super) fn take_nested_write(
        &mut self, select: &SelectStmt, top: bool, output: Option<&OutputClause>, start: usize,
    ) -> Result<Option<Box<NestedWrite>>, SqlError> {
        let Some((write, from, to)) = self.nested.found.take() else { return Ok(None) };
        let line = self.tokens[from].span.line;
        let refuse = |number, text: String| Err(refused(number, &text).with_line(line));
        let query = match &select.body {
            SetExpr::Query(query) => query,
            SetExpr::SetOp { .. } => return refuse(10732, format!("{WRITE} is not allowed on either side of a UNION, INTERSECT, or EXCEPT operator.")),
            SetExpr::Parenthesized(_) => return refuse(10729, elsewhere()),
        };
        let reads = |factor: &TableFactor| matches!(factor, TableFactor::Table { name, .. } if name.table_name() == NestedWrite::TABLE);
        if !query.from.iter().flat_map(TableRef::relations).any(reads) {
            let pivoted = query.from.iter().any(|t| matches!(t.factor, TableFactor::Pivot { .. } | TableFactor::Unpivot { .. }));
            return if pivoted { refuse(10728, format!("{WRITE} is not allowed as the table source of a PIVOT or UNPIVOT operator.")) }
                else { refuse(10729, elsewhere()) };
        }
        if query.from.len() > 1 || !query.from[0].joins.is_empty() || !reads(&query.from[0].factor) {
            return refuse(10727, format!("{WRITE} {JOINED}"));
        }
        for (present, clause) in [
            (output.is_some_and(|out| out.into_table.is_some()), "OUTPUT INTO"), (top || query.top.is_some() || select.offset.is_some(), "TOP or OFFSET"),
            (!select.order_by.is_empty(), "ORDER BY"), (!query.group_by.is_empty(), "GROUP BY"), (query.having.is_some(), "HAVING"),
        ] {
            if present { return refuse(10717, format!("The {clause} clause is not allowed {CONTAINS}")) }
        }
        if query.distinct {
            return refuse(10722, format!("The DISTINCT keyword is not allowed {CONTAINS}"));
        }
        for at in (start + 1..from).chain(to..self.pos) {
            let clause = if at < from { "SELECT" } else { "WHERE" };
            let word = |name: &str| self.tokens[at].lexeme.eq_ignore_ascii_case(name);
            let called = self.tokens.get(at + 1).is_some_and(|next| next.kind == TokenKind::LParen);
            if word("SELECT") {
                return refuse(5323, format!("Subqueries are not allowed in the {clause} clause {CONTAINS}"));
            }
            if word("OVER") && called {
                return refuse(5329, format!("Windowed functions are not allowed in the {clause} clause {CONTAINS}"));
            }
            let closes = || {
                let mut depth = 0;
                (at + 1..self.pos).find(|i| {
                    match self.tokens[*i].kind {
                        TokenKind::LParen => depth += 1,
                        TokenKind::RParen => depth -= 1,
                        _ => {}
                    }
                    depth == 0
                })
            };
            if called && AGGREGATES.iter().any(|name| word(name))
                && !closes().and_then(|end| self.tokens.get(end + 1)).is_some_and(|next| next.lexeme.eq_ignore_ascii_case("OVER"))
            {
                return refuse(5322, format!("An aggregate function is not allowed in the {clause} clause {CONTAINS}"));
            }
        }
        Ok(Some(Box::new(write)))
    }

    /// No other statement can read such a write.
    pub(super) fn refuse_nested_write(&mut self, stmt: &Stmt) -> Result<(), SqlError> {
        let Some((_, start, _)) = self.nested.found.take() else { return Ok(()) };
        let from = match stmt {
            Stmt::Update(u) => Some(&u.from),
            Stmt::Delete(d) => Some(&d.from),
            _ => None,
        };
        Err(match from {
            Some(from) if from.len() > 1 || from.iter().any(|t| !t.joins.is_empty()) => refused(10727, &format!("{WRITE} {JOINED}")),
            Some(_) => refused(10730, &format!("{WRITE} is not allowed in the FROM clause of an UPDATE or DELETE statement.")),
            None => refused(10729, &elsewhere()),
        }.with_line(self.tokens[start].span.line))
    }
}

const AGGREGATES: [&str; 14] = ["COUNT", "COUNT_BIG", "SUM", "AVG", "MIN", "MAX", "STDEV", "STDEVP", "VAR", "VARP", "STRING_AGG",
    "CHECKSUM_AGG", "APPROX_COUNT_DISTINCT", "GROUPING"];

fn elsewhere() -> String {
    format!("{WRITE} is not allowed in a SELECT statement that is not the immediate source of rows for an INSERT statement.")
}
