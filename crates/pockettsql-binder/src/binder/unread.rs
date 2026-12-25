//! The columns of an APPLY that nothing reads. The rows of an APPLY pass
//! through JSON, so SQLite would compute every column. SQL Server does not
//! compute a column that the statement does not read, and gives no error for it.
use std::ops::Range;

/// Comments around the value of a column. SQLite ignores one that stays.
const OPEN: &str = "/*\u{e001}";
const CLOSE: &str = "/*\u{e002}*/";
/// What a pair of `json_object` holds.
const PACK: &str = "tsql_apply_pack(";

/// How a query reads column `at` of the source `source`.
pub(super) fn reading(source: &str, at: usize) -> String {
    format!("{source}.\"value\", '$.c{at}')")
}

/// The pair of `json_object` that holds column `at` of `source`.
pub(super) fn pair(source: &str, at: usize, value: &str) -> String {
    format!("'c{at}', {}", self::value(source, at, &format!("{PACK}{value})")))
}

/// The value that column `at` of `source` takes from a query.
pub(super) fn value(source: &str, at: usize, value: &str) -> String {
    if source.contains("*/") || source.contains(['\u{e001}', '\u{e002}']) {
        return value.to_owned();
    }
    format!("{OPEN}{source}.\"value\", '$.c{at}'*/{value}{CLOSE}")
}

struct Column {
    /// With the comments.
    whole: Range<usize>,
    value: Range<usize>,
    reading: String,
}

fn columns(sql: &str) -> Option<Vec<Column>> {
    let (mut open, mut found) = (Vec::new(), Vec::new());
    let mut at = 0;
    while let Some(next) = sql[at..].find("/*").map(|i| at + i) {
        if sql[next..].starts_with(OPEN) {
            let name = next + OPEN.len();
            let end = name + sql[name..].find("*/")?;
            open.push((next, end + 2, format!("{})", &sql[name..end])));
            at = end + 2;
        } else if sql[next..].starts_with(CLOSE) {
            let (start, value, reading) = open.pop()?;
            at = next + CLOSE.len();
            found.push(Column { whole: start..at, value: value..next, reading });
        } else {
            at = next + 2;
        }
    }
    open.is_empty().then_some(found)
}

/// Leave out the columns that the finished statement does not read.
pub(super) fn leave_out(mut sql: String) -> String {
    // A column can be read only by one that goes.
    while sql.contains(OPEN) {
        let Some(columns) = columns(&sql) else { return sql };
        let mut unread: Vec<Range<usize>> = columns.iter()
            .filter(|c| !sql.contains(&c.reading)).map(|c| c.whole.clone()).collect();
        if unread.is_empty() {
            let mut marks: Vec<Range<usize>> = columns.iter()
                .flat_map(|c| [c.whole.start..c.value.start, c.value.end..c.whole.end]).collect();
            marks.sort_by_key(|r| std::cmp::Reverse(r.start));
            marks.into_iter().for_each(|mark| sql.replace_range(mark, ""));
            return sql;
        }
        // The outer one of two nested columns comes first and takes the other along.
        unread.sort_by_key(|r| r.start);
        let mut kept: Vec<Range<usize>> = Vec::with_capacity(unread.len());
        for range in unread {
            if kept.last().is_none_or(|last| range.start >= last.end) { kept.push(range) }
        }
        for range in kept.into_iter().rev() {
            let packed = sql[range.clone()].split_once("*/").is_some_and(|(_, value)| value.starts_with(PACK));
            // `tsql_apply_unpack` refuses this text, so a mistake here is not silent.
            sql.replace_range(range, if packed { "'!'" } else { "NULL" });
        }
    }
    sql
}

/// As `leave_out`, before anything else of the statement takes a parameter.
pub(super) fn leave_out_of_write(sql: String, ctx: &mut super::BindContext<'_>) -> String {
    if !sql.contains(OPEN) {
        return sql;
    }
    let sql = leave_out(sql);
    ctx.drop_params(super::select::last_slot(&sql));
    sql
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_columns_that_are_read_stay() {
        let inner = format!("json_each(json_array(json_object({}, {}))) AS \"a\"", pair("\"a\"", 0, "x"), pair("\"a\"", 1, "1/y"));
        let read = |source: &str, at| format!("tsql_apply_unpack(json_extract({})", reading(source, at));
        let outer = format!("json_each((SELECT json_object({}, {}) FROM {inner})) AS \"b\"",
            pair("\"b\"", 0, &read("\"a\"", 0)), pair("\"b\"", 1, &read("\"a\"", 1)));
        let sql = leave_out(format!("SELECT {} FROM {outer}", read("\"b\"", 0)));
        assert!(sql.contains("'c0', tsql_apply_pack(x), 'c1', '!'") && !sql.contains("1/y") && !sql.contains("/*"), "{sql}");
        let all = leave_out(format!("SELECT {}, {} FROM {outer}", read("\"b\"", 0), read("\"b\"", 1)));
        assert!(all.contains("1/y") && !all.contains("'!'") && !all.contains("/*"), "{all}");
        assert!(!pair("\"a*/\"", 0, "x").contains("/*"));
    }
}
