//! Columns whose value the statement fixes, as in `WHERE d.customer = @c`.
//!
//! SQLite takes such a condition into a view, but not across the ON of an outer
//! join: with `LEFT JOIN v ON v.customer = d.customer` it builds all rows of
//! `v`. The binder gives `v` the condition `customer = @c` too. A row of `v`
//! that this leaves out can only meet rows of `d` that WHERE leaves out.
//!
//! A joined query that groups its rows takes the same from a table on the left
//! that has such a condition on another column. It only needs the groups that
//! `SELECT d.key FROM d WHERE d.batch = @b` returns.
//!
//! In the same way a view learns which of its columns the query reads, and
//! leaves out a row number that nobody does. It would need all rows of the view.
use pockettsql_parser::{BinaryOp, Expr, FunctionArg, JoinType, ObjectName, OrderByExpr, QuerySpec, SelectItem, SelectStmt, SetExpr, TableFactor, TableRef};
use pockettsql_types::SqlType;
use pockettsql_types::collation::Name;

use super::{BindContext, ScopeColumn, grouping, select};

#[derive(Debug, Clone)]
enum Key {
    Name(String),
    At(usize),
}

#[derive(Debug, Clone)]
enum Value {
    One(Expr),
    /// One of the values of an IN list.
    Any(Vec<Expr>),
    /// One of the values that a query returns.
    Among(Box<SelectStmt>),
    /// Some other condition reads the column. SQLite takes it into a query
    /// that groups its rows only if the column is a key there.
    Read,
    /// Not about a column. The query reads only these of the relations in its FROM.
    Reads(Vec<(Option<String>, String)>),
}

/// Each one becomes a parameter in every query that takes the condition.
const LONGEST_LIST: usize = 1000;

/// An output column of the next query, of which only the rows with `value` matter.
#[derive(Debug, Clone)]
pub(crate) struct Known {
    key: Key,
    value: Value,
    /// The query has to filter its rows itself if its column has this type.
    filter: Option<SqlType>,
}

/// The same for a column of a relation in FROM.
#[derive(Debug, Clone)]
pub(crate) struct Fact {
    source: Option<String>,
    column: String,
    value: Value,
    filter: Option<SqlType>,
    /// Other rows still count in a window function of the query.
    counted: bool,
    /// The query groups its rows.
    grouped: bool,
}

pub(super) fn conjuncts<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    match e {
        Expr::BinaryOp { op: BinaryOp::And, left, right } => {
            conjuncts(left, out);
            conjuncts(right, out);
        }
        _ => out.push(e),
    }
}

fn column(e: &Expr) -> Option<(Option<&str>, &str)> {
    match e {
        Expr::Ident(name) => Some((None, name)),
        Expr::CompoundIdent(parts) => match parts.as_slice() {
            [.., source, name] => Some((Some(source), name)),
            _ => None,
        },
        _ => None,
    }
}

fn is_value(e: &Expr) -> bool {
    matches!(e, Expr::Var(_) | Expr::Int(_) | Expr::String { .. })
}

/// The columns that a condition reads, if it reads nothing else.
fn columns_of(e: &mut Expr, out: &mut Vec<(Option<String>, String)>) -> bool {
    if let Some((source, name)) = column(e) {
        out.push((source.map(str::to_owned), name.to_owned()));
        return true;
    }
    !matches!(e, Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } | Expr::QuantifiedCompare { .. })
        && grouping::parts(e).into_iter().all(|part| columns_of(part, out))
}

/// The names of the columns that the expression reads, or false if it can read others.
fn names_in(e: &mut Expr, out: &mut Vec<(Option<String>, String)>) -> bool {
    match e {
        Expr::Ident(name) | Expr::QuotedIdent(name) => out.push((None, name.clone())),
        Expr::CompoundIdent(_) => match column(e) {
            Some((source, name)) => out.push((source.map(str::to_owned), name.to_owned())),
            None => return false,
        },
        Expr::Null | Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::Money(_) | Expr::String { .. } | Expr::Binary(_)
        | Expr::Var(_) | Expr::SysVar(_) => {}
        Expr::FunctionCall { over: Some(spec), .. } if spec.window_ref.is_some() => return false,
        Expr::Unary { .. } | Expr::BinaryOp { .. } | Expr::IsNull { .. } | Expr::IsDistinctFrom { .. } | Expr::InList { .. }
        | Expr::Between { .. } | Expr::Like { .. } | Expr::Case { .. } | Expr::Cast { .. } | Expr::Convert { .. }
        | Expr::Collate { .. } | Expr::AtTimeZone { .. } | Expr::FunctionCall { .. } =>
            return grouping::parts(e).into_iter().all(|part| names_in(part, out)),
        _ => return false,
    }
    true
}

/// The names of all columns that a query reads, if they are certain.
fn reads(q: &QuerySpec, order_by: &[OrderByExpr]) -> Option<Vec<(Option<String>, String)>> {
    if q.group_by_sets.is_some() || !q.window_defs.is_empty() || q.top.is_some() || q.into.is_some() {
        return None;
    }
    let mut names = Vec::new();
    let mut conditions = Vec::new();
    for entry in &q.from {
        for factor in std::iter::once(&entry.factor).chain(entry.joins.iter().map(|j| &j.right)) {
            if !matches!(factor, TableFactor::Table { .. } | TableFactor::Derived { .. }) {
                return None;
            }
        }
        if entry.joins.iter().any(|j| matches!(j.join_type, JoinType::CrossApply | JoinType::OuterApply)) {
            return None;
        }
        conditions.extend(entry.joins.iter().filter_map(|j| j.on.as_ref()));
    }
    for item in &q.projection {
        let SelectItem::Expr { expr, .. } = item else { return None };
        conditions.push(expr);
    }
    conditions.into_iter().chain(&q.where_clause).chain(&q.group_by).chain(&q.having).chain(order_by.iter().map(|o| &o.expr))
        .all(|e| names_in(&mut e.clone(), &mut names)).then_some(names)
}

/// The query without the row numbers that its reader does not read.
pub(super) fn without_unread_numbers(q: &QuerySpec, known: &[Known], order_by: &[OrderByExpr]) -> Option<QuerySpec> {
    let names = known.iter().find_map(|k| if let Value::Reads(names) = &k.value { Some(names) } else { None })?;
    if q.distinct || q.top.is_some() || q.into.is_some() || !order_by.is_empty() {
        return None;
    }
    let mut query: Option<QuerySpec> = None;
    for (at, item) in q.projection.iter().enumerate() {
        let SelectItem::Expr { expr, alias: Some(alias) } = item else { continue };
        let Expr::FunctionCall { name, over: Some(_), .. } = expr else { continue };
        // An aggregate in the order of the numbers makes all rows one group.
        if q.group_by.is_empty() && grouping::has_aggregate(&mut expr.clone()) {
            continue;
        }
        let numbers = name.parts.len() == 1 && ["ROW_NUMBER", "RANK", "DENSE_RANK"].iter().any(|f| name.table_name().same_name(f));
        if numbers && !names.iter().any(|(_, read)| read.same_name(alias)) {
            query.get_or_insert_with(|| q.clone()).projection[at] = SelectItem::Expr {
                expr: Expr::Cast { expr: Box::new(Expr::Null), sql_type: SqlType::BigInt, is_try: false },
                alias: Some(alias.clone()),
            };
        }
    }
    query
}

/// What a condition says about the columns of one relation.
fn read_condition(part: &Expr, single: Option<&str>, mut add: impl FnMut(Option<String>, String, Value)) {
    if let Expr::BinaryOp { op: BinaryOp::Eq, left, right } = part {
        let (of, value) = if is_value(right) { (left, right) } else { (right, left) };
        if let Some((source, column)) = column(of).filter(|_| is_value(value)) {
            let source = source.or(single).map(str::to_owned);
            add(source, column.to_owned(), Value::One(value.as_ref().clone()));
            return;
        }
    }
    if let Expr::InList { expr, list, negated: false } = part
        && list.len() <= LONGEST_LIST && list.iter().all(is_value)
        && let Some((source, column)) = column(expr)
    {
        add(source.or(single).map(str::to_owned), column.to_owned(), Value::Any(list.clone()));
        return;
    }
    let mut columns = Vec::new();
    if !columns_of(&mut part.clone(), &mut columns) {
        return;
    }
    columns.iter_mut().for_each(|(source, _)| if source.is_none() { *source = single.map(str::to_owned) });
    // SQLite takes a condition on two relations into neither.
    if columns.windows(2).all(|two| matches!((&two[0].0, &two[1].0), (Some(a), Some(b)) if a.same_name(b))) {
        columns.into_iter().for_each(|(source, name)| add(source, name, Value::Read));
    }
}

/// Only equal values of these types are the same value in every comparison.
fn exact(ty: &SqlType) -> bool {
    ty.is_integer() || matches!(ty, SqlType::Date)
}

/// Whether comparing a column of the type with the value cannot fail where the original comparison does not.
fn compares(ty: &SqlType, value: &Expr, ctx: &BindContext<'_>) -> bool {
    let given = match value {
        Expr::Int(_) => return ty.is_integer(),
        Expr::String { .. } => return matches!(ty, SqlType::Date),
        Expr::Var(name) => ctx.resolve_var(name),
        _ => return false,
    };
    given.is_ok_and(|(given, _)| if ty.is_integer() { given.is_integer() } else { given.is_datetime() || given.is_string() })
}

/// The source column that output column `key` of the query returns unchanged.
fn origin(q: &QuerySpec, key: &Key, single: Option<&str>) -> Option<(Option<String>, String)> {
    let plain = |e: &Expr| column(e).map(|(source, name)| (source.map(str::to_owned), name.to_owned()));
    let item = match key {
        Key::At(at) => {
            let before = q.projection.get(..=*at)?;
            if before.iter().any(|item| !matches!(item, SelectItem::Expr { .. })) {
                return None;
            }
            before.last()
        }
        Key::Name(name) => q.projection.iter().find(|item| match item {
            SelectItem::Expr { alias: Some(alias), .. } => alias.same_name(name),
            SelectItem::Expr { expr, alias: None } => column(expr).is_some_and(|(_, own)| own.same_name(name)),
            _ => false,
        }),
    };
    if let Some(SelectItem::Expr { expr, .. }) = item {
        let grouped = !q.group_by.is_empty();
        return plain(expr).filter(|_| !grouped || q.group_by.iter().any(|key| select::exprs_match_group(key, expr)));
    }
    let Key::Name(name) = key else { return None };
    let mut stars = q.projection.iter().filter(|item| !matches!(item, SelectItem::Expr { .. }));
    match (stars.next()?, stars.next()) {
        (SelectItem::Wildcard, None) => Some((Some(single?.to_owned()), name.clone())),
        (SelectItem::QualifiedWildcard(source), None) => Some((Some(source.table_name().to_owned()), name.clone())),
        _ => None,
    }
    .filter(|_| q.group_by.is_empty())
}

/// What the query knows of its sources, from its reader and from its own WHERE.
pub(super) fn facts(q: &QuerySpec, mut known: Vec<Known>, order_by: Option<&[OrderByExpr]>, ctx: &BindContext<'_>) -> Vec<Fact> {
    known.retain(|k| !matches!(k.value, Value::Reads(_)));
    // Slots of an UPDATE change from row to row.
    if ctx.running.is_some() || q.from.is_empty() {
        return Vec::new();
    }
    let relations: Vec<&TableFactor> = q.from.iter().flat_map(TableRef::relations).collect();
    let single = match relations.as_slice() {
        [one] => Some(select::relation_name(one, false)),
        _ => None,
    };
    // Fewer rows change what these compute.
    let counts = q.top.is_some() || q.group_all || q.group_by_sets.is_some() || q.into.is_some() || select::totals(q) && q.group_by.is_empty();
    let counted = !known.is_empty() && q.projection.iter().any(|item| matches!(item, SelectItem::Expr { expr, .. } if grouping::has_window(&mut expr.clone())));
    let mut facts = Vec::new();
    if !counts {
        for Known { key, value, filter } in known {
            let grouped = !q.group_by.is_empty();
            if let Some((source, column)) = origin(q, &key, single.as_deref()) {
                facts.push(Fact { source: source.or_else(|| single.clone()), column, value, filter, counted, grouped });
            } else if grouped {
                facts.push(Fact { source: Some(String::new()), column: String::new(), value: Value::Read, filter: None, counted, grouped });
            }
        }
    }
    let mut parts = Vec::new();
    q.where_clause.iter().for_each(|w| conjuncts(w, &mut parts));
    for part in parts {
        read_condition(part, single.as_deref(), |source, column, value| {
            facts.push(Fact { source, column, value, filter: None, counted: false, grouped: false });
        });
    }
    if let Some(names) = order_by.and_then(|order_by| reads(q, order_by)) {
        facts.push(Fact { source: None, column: String::new(), value: Value::Reads(names), filter: None, counted: false, grouped: false });
    }
    facts
}

fn compare(op: BinaryOp, left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp { op, left: Box::new(left), right: Box::new(right) }
}

pub(super) fn select(query: QuerySpec) -> SelectStmt {
    SelectStmt {
        ctes: Vec::new(), xml_namespaces: Vec::new(), body: SetExpr::Query(query), order_by: Vec::new(), offset: None, fetch: None,
        for_json: None, for_xml: None, max_recursion: None, query_hints: Default::default(),
    }
}

/// A text that equals no text of another length in any collation. Some letters
/// equal two, such as `ss`, but not in all types.
fn one_form(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.is_ascii() && !text.is_empty() && !["ss", "ae", "oe", "th", "ij", "dz", "lj", "nj", "ff", "fi", "fl", "st", "ts", "ng"].iter().any(|two| lower.contains(two))
}

/// The type of the column of a fact, if comparing it with the value is safe.
fn column_type<'a>(fact: &Fact, scope: &'a [ScopeColumn], ctx: &BindContext<'_>) -> Option<&'a SqlType> {
    let source = fact.source.as_ref()?;
    let mut found = scope.iter().filter(|c| c.display_name.same_name(&fact.column) && c.qualifier.as_ref().is_some_and(|q| q.same_name(source)));
    let (Some(column), None) = (found.next(), found.next()) else { return None };
    let ty = &column.sql_type;
    let text = fact.grouped && ty.is_string() && matches!(&fact.value, Value::One(Expr::String { value, .. }) if one_form(value));
    (text || exact(ty) && fact.filter.as_ref().is_none_or(|wanted| wanted == ty) && match &fact.value {
        Value::One(value) => compares(ty, value, ctx),
        Value::Any(values) => values.iter().all(|value| compares(ty, value, ctx)),
        Value::Among(_) => fact.filter.is_some(),
        Value::Read | Value::Reads(_) => false,
    }).then_some(ty)
}

/// The query with the conditions that its reader allows it to add to its WHERE,
/// and the columns that other conditions of the reader still need as keys.
pub(super) fn filtered(q: &QuerySpec, facts: &[Fact], scope: &[ScopeColumn], ctx: &BindContext<'_>) -> (Option<QuerySpec>, Vec<(String, String)>) {
    let mut query: Option<QuerySpec> = None;
    let mut needed = Vec::new();
    for fact in facts.iter().filter(|f| f.counted || f.grouped || f.filter.is_some()) {
        if column_type(fact, scope, ctx).is_none() {
            if let Some(source) = fact.source.as_ref().filter(|_| fact.grouped) {
                needed.push((source.name_key(), fact.column.name_key()));
            }
            continue;
        }
        let Some(source) = &fact.source else { continue };
        let column = Expr::CompoundIdent(vec![source.clone(), fact.column.clone()]);
        // Any other query leaves this to a grouped one that it reads.
        if matches!(fact.value, Value::Among(_)) && (fact.counted || !fact.grouped) {
            continue;
        }
        let mut next = query.clone().unwrap_or_else(|| q.clone());
        // One such condition changes the numbers that the next one would count on.
        if fact.counted && (q.distinct || query.is_some() || !number_within(&mut next, q, fact, &column, scope)) {
            continue;
        }
        let filter = match &fact.value {
            Value::One(value) => compare(BinaryOp::Eq, column, value.clone()),
            Value::Any(values) => Expr::InList { expr: Box::new(column), list: values.clone(), negated: false },
            Value::Among(values) => Expr::InSubquery { expr: Box::new(column), subquery: values.clone(), negated: false },
            Value::Read | Value::Reads(_) => continue,
        };
        next.where_clause = Some(match next.where_clause.take() {
            Some(own) => compare(BinaryOp::And, own, filter),
            None => filter,
        });
        query = Some(next);
    }
    (query, needed)
}

/// The FROM of a query of which only the groups matter. An outer join that no
/// key and no condition reads adds no group and takes none away.
fn without_unread_joins(q: &QuerySpec, scope: &[ScopeColumn]) -> Vec<TableRef> {
    let mut from = q.from.clone();
    let source_of = |(source, name): (Option<String>, String)| source.or_else(|| {
        let mut found = scope.iter().filter(|c| c.display_name.same_name(&name));
        found.next().filter(|_| found.next().is_none()).and_then(|c| c.qualifier.clone())
    });
    while let [TableRef { joins, .. }] = from.as_mut_slice()
        && let Some(last) = joins.last().filter(|j| j.join_type == JoinType::Left)
    {
        let name = select::relation_name(&last.right, false);
        let mut read = Vec::new();
        let known = q.group_by.iter().chain(&q.where_clause).chain(joins[..joins.len() - 1].iter().filter_map(|j| j.on.as_ref()))
            .all(|e| columns_of(&mut e.clone(), &mut read))
            && read.into_iter().all(|column| source_of(column).is_some_and(|source| !source.same_name(&name)));
        if !known {
            break;
        }
        joins.pop();
    }
    from
}

/// Let the window functions of the query give the same results for the rows
/// with one value of a column when it reads no others. A partition by the
/// column does. `ROW_NUMBER() OVER (ORDER BY column, ...)` also counts the rows
/// before them, which needs no sort.
fn number_within(query: &mut QuerySpec, q: &QuerySpec, fact: &Fact, own: &Expr, scope: &[ScopeColumn]) -> bool {
    let Value::One(value) = &fact.value else { return false };
    if !q.window_defs.is_empty() || q.having.is_some() {
        return false;
    }
    let alone = q.from.iter().flat_map(TableRef::relations).count() == 1;
    let same = |e: &Expr| column(e).is_some_and(|(source, name)| name.same_name(&fact.column)
        && source.map_or(alone, |s| fact.source.as_ref().is_some_and(|own| own.same_name(s))));
    for item in &mut query.projection {
        let SelectItem::Expr { expr, alias } = item else { continue };
        if !grouping::has_window(&mut expr.clone()) {
            continue;
        }
        let Expr::FunctionCall { name, over: Some(spec), .. } = &*expr else { return false };
        if spec.window_ref.is_some() {
            return false;
        }
        if spec.partition_by.iter().any(same) {
            continue;
        }
        let Some(first) = spec.order_by.first().filter(|o| same(&o.expr)) else { return false };
        if !name.table_name().same_name("ROW_NUMBER") || !spec.partition_by.is_empty() || alias.is_none() {
            return false;
        }
        let mut before = compare(if first.asc { BinaryOp::Lt } else { BinaryOp::Gt }, own.clone(), value.clone());
        if first.asc {
            before = compare(BinaryOp::Or, before, Expr::IsNull { expr: Box::new(own.clone()), negated: false });
        }
        let call = |name: &str, args| Expr::FunctionCall { name: ObjectName::single(name), distinct: false, args, within_group: None, over: None, ignore_nulls: false };
        let where_clause = Some(match &q.where_clause {
            Some(own) => compare(BinaryOp::And, own.clone(), before),
            None => before,
        });
        let count = vec![SelectItem::Expr { expr: call("COUNT_BIG", vec![FunctionArg::Star]), alias: None }];
        let counted = if q.group_by.is_empty() {
            QuerySpec { projection: count, where_clause, ..q.clone() }
        } else {
            let groups = QuerySpec {
                projection: vec![SelectItem::Expr { expr: Expr::Int("1".into()), alias: Some("one".into()) }],
                from: without_unread_joins(q, scope), where_clause, ..q.clone()
            };
            let factor = TableFactor::Derived { query: Box::new(select(groups)), alias: "groups".into(), columns: Vec::new() };
            QuerySpec { projection: count, from: vec![TableRef { factor, joins: Vec::new() }], ..Default::default() }
        };
        let counted = select(counted);
        let counted = call("ISNULL", vec![FunctionArg::Expr(Expr::Subquery(Box::new(counted))), FunctionArg::Expr(Expr::Int("0".into()))]);
        *expr = compare(BinaryOp::Add, counted, expr.clone());
    }
    true
}

/// What the query knows of a relation in its FROM.
pub(super) fn of_relation(factor: &TableFactor, ctx: &BindContext<'_>) -> Vec<Known> {
    if ctx.facts.is_empty() || !matches!(factor, TableFactor::Table { .. } | TableFactor::Derived { .. }) {
        return Vec::new();
    }
    let name = select::relation_name(factor, false);
    ctx.facts.iter().filter(|f| matches!(f.value, Value::Reads(_)) || !f.counted && f.source.as_ref().is_some_and(|s| s.same_name(&name)))
        .map(|f| Known {
            key: Key::Name(f.column.clone()),
            value: match &f.value {
                Value::Reads(names) => Value::Reads(names.iter().filter(|(source, _)| source.as_ref().is_none_or(|s| s.same_name(&name))).cloned().collect()),
                value => value.clone(),
            },
            filter: f.filter.clone().filter(|_| matches!(f.value, Value::Among(_)) && !f.grouped),
        }).collect()
}

/// The values of a column of a base table on the left, if the query has conditions on that table.
fn values_of(left: &TableRef, source: &str, wanted: &str, ctx: &BindContext<'_>) -> Option<Value> {
    let factor = left.relations().into_iter().find(|r| select::relation_name(r, false).same_name(source))?;
    let TableFactor::Table { system_time: None, tablesample: None, .. } = factor else { return None };
    ctx.table_aliases.iter().rev().find(|(name, _)| name.same_name(source)).filter(|(_, table)| table.object_id > 0)?;
    let own = |name: &str| Expr::CompoundIdent(vec![source.to_owned(), name.to_owned()]);
    let conditions = ctx.facts.iter().filter(|f| !f.counted && f.source.as_ref().is_some_and(|s| s.same_name(source)))
        .filter_map(|f| match &f.value {
            Value::One(value) => Some(compare(BinaryOp::Eq, own(&f.column), value.clone())),
            Value::Any(values) => Some(Expr::InList { expr: Box::new(own(&f.column)), list: values.clone(), negated: false }),
            _ => None,
        })
        .reduce(|a, b| compare(BinaryOp::And, a, b))?;
    Some(Value::Among(Box::new(select(QuerySpec {
        projection: vec![SelectItem::Expr { expr: own(wanted), alias: None }],
        from: vec![TableRef { factor: factor.clone(), joins: Vec::new() }],
        where_clause: Some(conditions),
        ..Default::default()
    }))))
}

/// The same for the right side of a join, also from its ON and the columns on the left.
pub(super) fn of_joined(join: &pockettsql_parser::Join, from: &TableRef, left: &[ScopeColumn], ctx: &mut BindContext<'_>) -> Vec<Known> {
    let mut known = of_relation(&join.right, ctx);
    if ctx.running.is_some() {
        return known;
    }
    let Some(on) = join.on.as_ref().filter(|_| matches!(join.join_type, JoinType::Inner | JoinType::Left)) else { return known };
    if !matches!(join.right, TableFactor::Table { .. } | TableFactor::Derived { .. }) {
        return known;
    }
    let name = select::relation_name(&join.right, false);
    let mut parts = Vec::new();
    conjuncts(on, &mut parts);
    for part in &parts {
        read_condition(part, None, |source, column, value| {
            if source.is_some_and(|s| s.same_name(&name)) {
                known.push(Known { key: Key::Name(column), value, filter: None });
            }
        });
    }
    for part in parts {
        let Expr::BinaryOp { op: BinaryOp::Eq, left: a, right: b } = part else { continue };
        let (Some((Some(a_source), a_name)), Some((Some(b_source), b_name))) = (column(a), column(b)) else { continue };
        let (own, source, other) = match (a_source.same_name(&name), b_source.same_name(&name)) {
            (true, false) => (a_name, b_source, b_name),
            (false, true) => (b_name, a_source, a_name),
            _ => continue,
        };
        let same = |s: &Option<String>| s.as_ref().is_some_and(|s| s.same_name(source));
        let Some(ty) = left.iter().find(|c| same(&c.qualifier) && c.display_name.same_name(other)).map(|c| &c.sql_type).filter(|ty| exact(ty)) else { continue };
        let one = |f: &&Fact| !f.counted && same(&f.source) && f.column.same_name(other) && matches!(f.value, Value::One(_) | Value::Any(_));
        let Some(value) = ctx.facts.iter().find(one).map(|f| f.value.clone()).or_else(|| values_of(from, source, other, ctx)) else { continue };
        known.push(Known { key: Key::Name(own.to_owned()), value: value.clone(), filter: Some(ty.clone()) });
        if matches!(value, Value::One(_) | Value::Any(_)) {
            ctx.facts.push(Fact { source: Some(name.clone()), column: own.to_owned(), value, filter: None, counted: false, grouped: false });
        }
    }
    known
}

/// For a relation that names its columns itself.
pub(super) fn renamed(mut known: Vec<Known>, columns: &[String]) -> Vec<Known> {
    if !columns.is_empty() {
        known.retain_mut(|k| {
            let Key::Name(name) = &k.key else { return true };
            let at = columns.iter().position(|c| c.same_name(name));
            at.map(|at| k.key = Key::At(at)).is_some()
        });
    }
    known
}

/// UNION takes its names from the first query, and the others their columns by place.
pub(super) fn by_place(mut known: Vec<Known>, union: &SetExpr) -> Vec<Known> {
    if known.is_empty() {
        return known;
    }
    let mut first = union;
    let q = loop {
        match first {
            SetExpr::Query(q) => break q,
            SetExpr::SetOp { left, .. } => first = left,
            SetExpr::Parenthesized(inner) => first = &inner.body,
        }
    };
    known.retain_mut(|k| {
        let Key::Name(name) = &k.key else { return true };
        let at = q.projection.iter().position(|item| match item {
            SelectItem::Expr { alias: Some(alias), .. } => alias.same_name(name),
            SelectItem::Expr { expr, alias: None } => column(expr).is_some_and(|(_, own)| own.same_name(name)),
            _ => false,
        }).filter(|at| q.projection[..*at].iter().all(|item| matches!(item, SelectItem::Expr { .. })));
        at.map(|at| k.key = Key::At(at)).is_some()
    });
    known
}
