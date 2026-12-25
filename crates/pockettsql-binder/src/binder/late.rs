//! Columns that a query computes after it has sorted its rows. SQL Server sorts
//! by the plain columns first, and TOP takes its rows from there. `1/n` gives
//! no error for a row that TOP leaves out. SQLite computes all columns of a row
//! before it sorts, so these columns move to a query around the sorted one.
use std::collections::{BTreeMap, BTreeSet};

use pockettsql_parser::{Expr, JoinType, OrderByExpr, QuerySpec, SelectItem, TableFactor, TableRef};
use pockettsql_types::collation::Name;
use pockettsql_types::{ColumnMeta, sqlite_ident};

use super::{ScopeColumn, grouping};

/// Around the number of a column of the sorted query.
const SLOT: char = '\u{e003}';
pub(super) const INPUT: &str = "__k";
/// Marks a deferred single-row scalar-aggregate APPLY subquery that can move
/// past outer ORDER BY / TOP.
pub(super) const LATE_SUB: &str = "/*\u{e004}*/";

/// The select list of a query around the sorted one.
#[derive(Clone)]
pub(super) struct Late {
    /// The columns, with a mark at those that the sorted query has not computed.
    items: Vec<(String, bool)>,
    /// The first column that the sorted query has only for the outer one.
    first: usize,
    pub width: usize,
    /// Which of those columns are known not to be a text.
    plain: Vec<bool>,
}

impl Late {
    /// `slot` names column `n` of the sorted query.
    pub fn list(&self, slot: impl Fn(usize) -> String) -> String {
        let mut list = self.items.iter().map(|(sql, _)| sql.as_str()).collect::<Vec<_>>().join(", ");
        self.fill(&mut list, slot);
        list
    }

    fn fill(&self, sql: &mut String, slot: impl Fn(usize) -> String) {
        for at in 0..self.width {
            *sql = sql.replace(&format!("{SLOT}{at}{SLOT}"), &slot(self.first + at));
        }
    }

    /// The columns that are not computed, with their data from `source`.
    pub fn expressions(&self, source: &str) -> impl Iterator<Item = Option<String>> {
        self.items.iter().map(move |(sql, moved)| moved.then(|| {
            let mut sql = format!("({sql})");
            self.fill(&mut sql, |at| format!("{source}.\"{INPUT}{at}\""));
            if !sql.contains(INPUT) {
                // It reads no column, but a row without a match must not have it.
                sql = format!("(CASE WHEN {source}.\"{INPUT}\" IS NOT NULL THEN {sql} END)");
            }
            sql
        }))
    }

    /// The names of those columns in `source`, and whether they are known not to be a text.
    pub fn slots(&self, source: &str) -> impl Iterator<Item = (String, bool)> {
        self.plain.iter().enumerate().map(move |(at, plain)| (format!("{source}.\"{INPUT}{}\"", self.first + at), *plain))
    }

    /// The columns that the sorted query has only for the outer one.
    pub fn inputs(&self) -> Vec<String> {
        (0..self.width).map(|at| format!("{INPUT}{}", self.first + at)).chain([INPUT.to_owned()]).collect()
    }

    /// As `expressions`, for an APPLY that gives its columns through JSON.
    /// `read` names one of them.
    pub fn unpacked(&self, read: impl Fn(usize) -> String) -> Vec<Option<String>> {
        let matched = read(self.width);
        self.items.iter().map(|(sql, moved)| moved.then(|| {
            let mut sql = sql.clone();
            for at in 0..self.width {
                sql = sql.replace(&format!("{SLOT}{at}{SLOT}"), &read(at));
            }
            format!("({WAITS}{matched} IS NOT NULL THEN ({sql}) END)")
        })).collect()
    }

    /// Mark the columns, so that one that nothing reads can go.
    pub fn mark(&mut self, source: &str, names: &[ColumnMeta]) {
        for (at, (item, _)) in self.items.iter_mut().enumerate() {
            let suffix = format!(" AS {}", sqlite_ident(&shown(names, at)));
            if let Some(value) = item.strip_suffix(&suffix) {
                *item = format!("{}{suffix}", super::unread::value(source, at, value));
            }
        }
    }

    /// Like [`mark`], for a CTE or derived table read by column name.
    pub fn mark_named(&mut self, prefix: &str, exposed: &[String], names: &[ColumnMeta]) {
        for (at, (item, _)) in self.items.iter_mut().enumerate() {
            let col = shown(names, at);
            let suffix = format!(" AS {}", sqlite_ident(&col));
            if let Some(value) = item.strip_suffix(&suffix) {
                let target = exposed.get(at).map(String::as_str).unwrap_or(&col);
                let needle = format!("{prefix}.{}", sqlite_ident(target));
                *item = format!("{}{suffix}", super::unread::column_value(&needle, value, false));
            }
        }
    }

    pub fn around(&self, sorted: &str) -> String {
        // SQLite keeps two queries apart only if both have a limit.
        format!("SELECT {} FROM ({sorted}) AS __late LIMIT -1", self.list(|at| format!("__late.\"{INPUT}{at}\"")))
    }
}

/// The start of a column that an APPLY has not computed.
const WAITS: &str = "CASE WHEN ";
const READ: &str = "tsql_apply_unpack(json_extract(";

/// What a column of an APPLY reads from its JSON.
fn cells(sql: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(start) = sql[at..].find(READ).map(|i| at + i) {
        let Some(end) = sql[start..].find(".\"value\", '$.c").and_then(|i| sql[start + i..].find("'))").map(|j| start + i + j + 3)) else { break };
        found.push(&sql[start..end]);
        at = end;
    }
    found
}

fn shown(columns: &[ColumnMeta], at: usize) -> String {
    if columns[at].name.is_empty() { format!("column_{}", at + 1) } else { columns[at].name.clone() }
}

/// The parts of a text of SQL that name a column of one of the sources, or of any.
fn references(sql: &str, sources: Option<&BTreeSet<String>>) -> Option<Vec<std::ops::Range<usize>>> {
    let bytes = sql.as_bytes();
    let quoted = |start: usize, mark: u8| {
        let mut at = start + 1;
        loop {
            match bytes.get(at)? {
                b if *b == mark && bytes.get(at + 1) == Some(&mark) => at += 2,
                b if *b == mark => return Some(at + 1),
                _ => at += 1,
            }
        }
    };
    let (mut found, mut at) = (Vec::new(), 0);
    while at < bytes.len() {
        match bytes[at] {
            b'\'' => at = quoted(at, b'\'')?,
            b'"' => {
                let end = quoted(at, b'"')?;
                if bytes.get(end) != Some(&b'.') {
                    if !sql[..at].ends_with(" AS ")
                        && !sql[..at].ends_with(" FROM ")
                        && !sql[..at].ends_with(" JOIN ")
                    {
                        // A column without its table can be one of any source.
                        return None;
                    }
                    at = end;
                    continue;
                }
                let last = if bytes.get(end + 1) == Some(&b'"') { quoted(end + 1, b'"')? } else { return None };
                if sources.is_none_or(|sources| sources.contains(&sql[at..end])) {
                    found.push(at..last);
                }
                at = last;
            }
            _ => at += 1,
        }
    }
    Some(found)
}

/// The outer query can read an input more than once.
const VOLATILE: [&str; 3] = ["tsql_newid", "tsql_rand", "tsql_crypt_gen"];

/// Whether the expression can stop the statement and can move.
fn movable(sql: &str, as_inputs: bool) -> bool {
    if !as_inputs && sql.contains(LATE_SUB) {
        return !sql.contains("tsql_next_seq") && !sql.replace(LATE_SUB, "").replace("/*udf*/", "").contains("/*");
    }
    sql.contains('(') && !sql.contains(" FROM ") && !sql.contains(" OVER ") && !sql.replace("/*udf*/", "").contains("/*") && !sql.contains("tsql_next_seq")
}

fn columns_of(expr: &Expr) -> BTreeSet<String> {
    fn collect(e: &mut Expr, into: &mut BTreeSet<String>) {
        match e {
            Expr::Ident(name) | Expr::QuotedIdent(name) => { into.insert(name.name_key()); }
            Expr::CompoundIdent(parts) => into.extend(parts.last().map(|name| name.name_key())),
            _ => grouping::parts(e).into_iter().for_each(|part| collect(part, into)),
        }
    }
    let mut found = BTreeSet::new();
    collect(&mut expr.clone(), &mut found);
    found
}

pub(super) fn joins_fully(source: &TableRef) -> bool {
    let nested = |factor: &TableFactor| matches!(factor, TableFactor::Nested(inner) if joins_fully(inner));
    nested(&source.factor) || source.joins.iter().any(|j| matches!(j.join_type, JoinType::Full) || nested(&j.right))
}

/// Where the query stands.
pub(super) struct Place<'a> {
    pub scope: &'a [ScopeColumn],
    pub outer: &'a [ScopeColumn],
    /// The data of columns that a source has not computed: false for a text.
    pub known: &'a BTreeMap<String, bool>,
    /// Whether the query around this one computes the columns.
    pub as_inputs: bool,
    /// Whether the data goes there through JSON.
    pub packed: bool,
}

/// Take the columns that can wait out of `list`, the select list of a query
/// that sorts by `order_by`.
pub(super) fn split(
    q: &QuerySpec, order_by: &[OrderByExpr], columns: &[ColumnMeta], place: &Place<'_>, list: &mut Vec<String>,
) -> Option<Late> {
    let Place { scope, outer, known, as_inputs, packed } = *place;
    // FULL JOIN computes the columns before the rows are sorted.
    if q.from.iter().any(joins_fully) {
        return None;
    }
    // Which item gives a column is not known after a star.
    let item = |at: usize| if q.projection.len() == columns.len() { q.projection.get(at) } else { None };
    let expr = |at: usize| match item(at) { Some(SelectItem::Expr { expr, .. }) => Some(expr), _ => None };
    let plain = |e: &Expr| matches!(e, Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_));
    // The source that a key names can compute it.
    let computes = |e: &Expr| !plain(e) && !matches!(e, Expr::Int(_)) || super::named_columns(e, scope).any(|c| c.computed_sql.is_some())
        || matches!(e, Expr::Ident(name) | Expr::QuotedIdent(name) if (0..columns.len()).any(|at|
            columns[at].name.same_name(name) && expr(at).is_some_and(|e| !plain(e))));
    // With such a key, only a column that reads plain keys can wait.
    let mixed = order_by.iter().any(|o| computes(&o.expr));
    let keys: BTreeSet<String> = order_by.iter().map(|o| &o.expr).filter(|e| plain(e) && !computes(e)).flat_map(columns_of).collect();
    let sorts = |at: usize| order_by.iter().any(|o| match &o.expr {
        Expr::Int(n) => n.parse() == Ok(at + 1),
        Expr::Ident(name) | Expr::QuotedIdent(name) | Expr::String { value: name, .. } => columns[at].name.same_name(name),
        Expr::CompoundIdent(parts) => parts.last().is_some_and(|name| columns[at].name.same_name(name)),
        _ => false,
    }) || mixed && expr(at).is_none_or(|e| !columns_of(e).is_subset(&keys));
    let sources: BTreeSet<String> = scope.iter().filter_map(|c| c.qualifier.as_deref()).map(sqlite_ident).collect();
    // Around the query, the name of an outer table can be one of another table.
    let sources = (!as_inputs).then_some(&sources);
    // The server computes such a column when it reads the row.
    let (applied, stored): (Vec<&str>, Vec<&str>) = scope.iter().filter_map(|c| c.computed_sql.as_deref())
        .filter(|sql| !sql.contains(&format!(".\"{INPUT}")) && !sql.contains(LATE_SUB))
        .partition(|sql| sql.contains("tsql_apply_unpack"));
    // A text has its collation around it.
    let applied: Vec<&str> = applied.into_iter().flat_map(|sql| {
        if sql.trim_start_matches('(').starts_with(WAITS) {
            return cells(sql);
        }
        vec![sql.strip_prefix('(').and_then(|sql| sql.rsplit_once(" COLLATE ")).map_or(sql, |(sql, _)| sql)]
    }).collect();
    // A value that goes through JSON has no collation any more.
    let plain_input = |sql: &str| known.get(sql).copied().unwrap_or_else(|| scope.iter().chain(outer)
        .any(|c| !c.sql_type.is_string() && c.sql_ref() == sql));
    let passes = |sql: &str| !packed || plain_input(sql);
    let first = list.len();
    let mut items: Vec<Option<String>> = vec![None; columns.len()];
    let mut slots: Vec<String> = Vec::new();
    let mut slot = |sql: &str| {
        let at = slots.iter().position(|s| s == sql).unwrap_or_else(|| { slots.push(sql.to_owned()); slots.len() - 1 });
        format!("{SLOT}{at}{SLOT}")
    };
    for at in 0..columns.len() {
        let suffix = format!(" AS {}", sqlite_ident(&shown(columns, at)));
        let value = list[at].strip_suffix(&suffix)?;
        if sorts(at) || !movable(value, as_inputs) || as_inputs && VOLATILE.iter().any(|f| value.contains(f)) || stored.iter().any(|sql| value.contains(sql)) {
            continue;
        }
        let clean_value = if value.contains(LATE_SUB) {
            std::borrow::Cow::Owned(value.replace(LATE_SUB, ""))
        } else {
            std::borrow::Cow::Borrowed(value)
        };
        let value = clean_value.as_ref();
        let mut moved = value.to_owned();
        let read: Vec<&str> = applied.iter().copied().filter(|sql| value.contains(sql)).collect();
        for sql in &read {
            moved = moved.replace(sql, "");
        }
        if moved.contains("tsql_apply_unpack") || references(&moved, sources).is_none() {
            continue;
        }
        moved = value.to_owned();
        if !read.iter().all(|sql| passes(sql)) || !references(&moved, sources)?.into_iter().all(|range| passes(&moved[range])) {
            continue;
        }
        for sql in read {
            moved = moved.replace(sql, &slot(sql));
        }
        for range in references(&moved, sources)?.into_iter().rev() {
            let text = slot(&moved[range.clone()]);
            moved.replace_range(range, &text);
        }
        items[at] = Some(if as_inputs { moved } else { format!("{moved}{suffix}") });
    }
    if items.iter().all(Option::is_none) {
        return None;
    }
    let items = items.into_iter().enumerate().map(|(at, moved)| {
        let suffix = format!(" AS {}", sqlite_ident(&shown(columns, at)));
        match moved {
            Some(moved) => {
                list[at] = format!("NULL{suffix}");
                (moved, true)
            }
            None if as_inputs => (list[at].clone(), false),
            None => {
                let value = list[at][..list[at].len() - suffix.len()].to_owned();
                (format!("{}{suffix}", slot(&value)), false)
            }
        }
    }).collect();
    let width = slots.len();
    let plain = slots.iter().map(|sql| plain_input(sql)).collect();
    list.extend(slots.into_iter().enumerate().map(|(at, sql)| format!("{sql} AS \"{INPUT}{}\"", first + at)));
    if as_inputs {
        // An outer join has NULL here in a row without a match.
        list.push(format!("1 AS \"{INPUT}\""));
    }
    Some(Late { items, first, width, plain })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reference_has_the_name_of_a_source() {
        let sources = BTreeSet::from(["\"a\"".to_owned()]);
        let sql = "tsql_div('\"a\".\"x\"', \"a\".\"n\", \"b\".\"n\", \"a\".\"q\"\"r\")";
        let found: Vec<&str> = references(sql, Some(&sources)).unwrap().into_iter().map(|r| &sql[r]).collect();
        assert_eq!(found, ["\"a\".\"n\"", "\"a\".\"q\"\"r\""]);
        assert!(references("f(\"n\")", Some(&sources)).is_none());
    }
}
