//! SQLite takes a value from any row for a column that is not grouped.
//! SQL Server refuses such a query, so check it before it is lowered.
use pockettsql_types::collation::Name;
use super::group_windows::children;
use super::select::exprs_match_group;
use super::*;
use pockettsql_parser::WindowSpec;

/// Columns of this query block are replaced with this marker and their
/// position in the scope, so that `a`, `T.A` and `dbo.t.a` are equal.
const LOCAL: &str = "\0";

pub(super) struct Block<'a> {
    pub query: &'a QuerySpec,
    pub scope: &'a [ScopeColumn],
    pub quoted_identifier: bool,
}

/// The columns of a grouped query that a subquery in it cannot read.
#[derive(Debug, Clone)]
pub struct Ungrouped {
    pub(crate) level: usize,
    having: bool,
    columns: Vec<(Option<String>, String, String)>,
}

impl Ungrouped {
    pub(super) fn in_having(self) -> Self {
        Self { having: true, ..self }
    }

    pub(crate) fn error(&self, column: &ScopeColumn) -> Option<SqlError> {
        self.columns.iter().find(|(qualifier, name, _)| *qualifier == column.qualifier && *name == column.display_name)
            .map(|(_, _, name)| ungrouped_error(name, if self.having { Place::Having } else { Place::SelectList }))
    }
}

fn ungrouped_error(name: &str, place: Place) -> SqlError {
    let rule = "is not contained in either an aggregate function or the GROUP BY clause.";
    match place {
        Place::SelectList => SqlError::new(8120, 16, 1, format!("Column '{name}' is invalid in the select list because it {rule}")),
        Place::Having => SqlError::new(8121, 16, 1, format!("Column '{name}' is invalid in the HAVING clause because it {rule}")),
        Place::OrderBy => SqlError::new(8127, 16, 1, format!("Column \"{name}\" is invalid in the ORDER BY clause because it {rule}")),
    }
}

pub(super) fn repeated_order_error() -> SqlError {
    SqlError::new(169, 15, 1,
        "A column has been specified more than once in the order by list. Columns in the order by list must be unique.")
}

pub(crate) fn is_constant(e: &Expr) -> bool {
    match e {
        Expr::Null | Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::Money(_) | Expr::String { .. } | Expr::Binary(_) => true,
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => is_constant(expr),
        Expr::BinaryOp { left, right, .. } => is_constant(left) && is_constant(right),
        Expr::Case { operand, when_clauses, else_clause } => operand.as_deref().into_iter()
            .chain(when_clauses.iter().flat_map(|(w, t)| [w, t])).chain(else_clause.as_deref()).all(is_constant),
        _ => false,
    }
}

/// Whether the server computes the expression when it compiles the statement.
pub(crate) fn is_folded(e: &Expr) -> bool {
    match e {
        Expr::Cast { expr, .. } | Expr::Convert { expr, .. } | Expr::Unary { expr, .. } | Expr::Collate { expr, .. } => is_folded(expr),
        Expr::BinaryOp { left, right, .. } => is_folded(left) && is_folded(right),
        Expr::Case { operand, when_clauses, else_clause } => operand.as_deref().into_iter()
            .chain(when_clauses.iter().flat_map(|(w, t)| [w, t])).chain(else_clause.as_deref()).all(is_folded),
        Expr::FunctionCall { name, args, over: None, .. } => name.parts.len() == 1
            && ["CONCAT", "UPPER", "LOWER", "REPLICATE", "SPACE", "CHAR", "NCHAR", "ISNULL", "COALESCE", "NULLIF", "IIF", "LTRIM", "RTRIM",
                "TRIM", "LEFT", "RIGHT", "SUBSTRING", "REPLACE", "STUFF", "REVERSE", "JSON_VALUE", "JSON_QUERY"]
                .iter().any(|known| name.table_name().same_name(known))
            && args.iter().all(|arg| matches!(arg, FunctionArg::Expr(e) if is_folded(e))),
        Expr::Subquery(query) if query.ctes.is_empty() && query.for_json.is_none() && query.for_xml.is_none() => match &query.body {
            SetExpr::Query(q) => q.from.is_empty() && q.where_clause.is_none() && q.top.is_none()
                && matches!(q.projection.as_slice(), [SelectItem::Expr { expr, .. }] if is_folded(expr)),
            _ => false,
        },
        _ => is_constant(e),
    }
}

/// Whether the server knows the value of a condition or value when it compiles the statement.
pub fn is_settled(e: &Expr) -> bool {
    let row = |query: &SelectStmt| query.ctes.is_empty() && query.for_json.is_none() && query.for_xml.is_none()
        && matches!(&query.body, SetExpr::Query(q) if q.from.is_empty() && q.where_clause.is_none() && q.top.is_none()
            && q.projection.iter().all(|item| matches!(item, SelectItem::Expr { expr, .. } if is_settled(expr))));
    match e {
        Expr::Cast { expr, .. } | Expr::Convert { expr, style: None, .. } | Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } => is_settled(expr),
        Expr::BinaryOp { left, right, .. } => is_settled(left) && is_settled(right),
        Expr::InList { expr, list, .. } => is_settled(expr) && list.iter().all(is_settled),
        Expr::Between { expr, low, high, .. } => [expr, low, high].into_iter().all(|e| is_settled(e)),
        Expr::Like { expr, pattern, escape: None, .. } => is_settled(expr) && is_settled(pattern),
        Expr::Case { operand, when_clauses, else_clause } => operand.as_deref().into_iter()
            .chain(when_clauses.iter().flat_map(|(w, t)| [w, t])).chain(else_clause.as_deref()).all(is_settled),
        // The case of a text depends on the collation, which the server reads later.
        Expr::FunctionCall { name, args, over: None, .. } => name.parts.len() == 1
            && ["LEN", "ABS", "DATEADD", "ISNULL", "COALESCE", "NULLIF", "IIF"].iter().any(|known| name.table_name().same_name(known))
            && args.iter().enumerate().all(|(at, arg)| matches!(arg, FunctionArg::Expr(e)
                if is_settled(e) || (at == 0 && name.table_name().same_name("DATEADD")))),
        Expr::Subquery(query) | Expr::Exists { subquery: query, .. } => row(query),
        _ => is_constant(e),
    }
}

/// `(SELECT NULL)` and the like, which give every row the same place.
pub(crate) fn gives_no_order(e: &Expr) -> bool {
    match e {
        Expr::Var(_) | Expr::SysVar(_) => true,
        Expr::Subquery(query) if query.ctes.is_empty() && query.for_json.is_none() && query.for_xml.is_none() => match &query.body {
            SetExpr::Query(q) => q.from.is_empty() && q.where_clause.is_none() && q.top.is_none()
                && matches!(q.projection.as_slice(), [SelectItem::Expr { expr, .. }] if is_constant(expr)),
            _ => false,
        },
        _ => false,
    }
}

/// `-1` is not one: SQL Server reports it as another constant.
pub(crate) fn is_integer_constant(e: &Expr) -> bool {
    match e {
        Expr::Int(_) => true,
        Expr::Cast { expr, sql_type, .. } => sql_type.is_integer() && is_integer_constant(expr),
        Expr::BinaryOp { left, right, .. } => is_integer_constant(left) && is_integer_constant(right),
        _ => false,
    }
}

fn collect_marked(e: &mut Expr, found: &mut Vec<usize>) {
    found.extend(marked(e));
    for part in parts(e) {
        collect_marked(part, found);
    }
}

/// A number is a position in the select list. No other constant sorts.
pub(super) fn check_order_item(expr: &Expr, at: usize, columns: usize) -> Result<(), SqlError> {
    let position = match expr {
        Expr::Int(n) => n.parse::<i64>().ok(),
        Expr::Unary { op: pockettsql_parser::UnaryOp::Minus, expr } => match expr.as_ref() {
            Expr::Int(n) => n.parse::<i64>().ok().map(|n| -n),
            _ => None,
        },
        _ => None,
    };
    if let Some(n) = position {
        return if usize::try_from(n).is_ok_and(|n| (1..=columns).contains(&n)) { Ok(()) } else {
            Err(SqlError::new(108, 16, 1, format!(
                "The ORDER BY position number {n} is out of range of the number of items in the select list.")))
        };
    }
    let place = at + 1;
    if matches!(expr, Expr::Var(name) if !name.starts_with("@@")) {
        return Err(SqlError::new(1008, 16, 1, format!("The SELECT item identified by the ORDER BY number {place} contains a variable as part of the expression identifying a column position. Variables are only allowed when ordering by an expression referencing a column name.")));
    }
    if is_constant(expr) {
        return Err(SqlError::new(408, 16, 1, format!("A constant expression was encountered in the ORDER BY list, position {place}.")));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Place { SelectList, Having, OrderBy }

pub(super) fn is_aggregate_name(name: &str) -> bool {
    ["COUNT", "COUNT_BIG", "SUM", "AVG", "MIN", "MAX", "STDEV", "STDEVP", "VAR", "VARP", "STRING_AGG", "CHECKSUM_AGG",
     "APPROX_COUNT_DISTINCT", "APPROX_PERCENTILE_CONT", "APPROX_PERCENTILE_DISC"]
        .iter().any(|a| name.same_name(a))
}

pub(crate) fn is_aggregate(e: &Expr) -> bool {
    match e {
        Expr::FunctionCall { name, over: None, .. } => name.parts.len() == 1 && is_aggregate_name(name.table_name()),
        Expr::JsonObjectAgg { .. } | Expr::JsonArrayAgg { .. } => true,
        _ => false,
    }
}

/// Every expression of the block below this one, with those of a window.
pub(super) fn parts(e: &mut Expr) -> Vec<&mut Expr> {
    if let Expr::FunctionCall { name, args, over, within_group, .. } = e {
        let skipped = usize::from(name.parts.len() == 1 && takes_datepart(name.table_name()));
        let mut found: Vec<&mut Expr> = args.iter_mut().skip(skipped)
            .filter_map(|arg| if let FunctionArg::Expr(e) = arg { Some(e) } else { None }).collect();
        found.extend(within_group.iter_mut().flatten().map(|o| &mut o.expr));
        if let Some(WindowSpec { partition_by, order_by, .. }) = over {
            found.extend(partition_by.iter_mut().chain(order_by.iter_mut().map(|o| &mut o.expr)));
        }
        return found;
    }
    children(e)
}

/// Whether the keys hold every column that the expression reads.
pub(super) fn computes(keys: &[&Expr], e: &mut Expr) -> bool {
    keys.iter().any(|key| exprs_match_group(key, e))
        || !matches!(e, Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_))
            && parts(e).into_iter().all(|part| computes(keys, part))
}

fn takes_datepart(name: &str) -> bool {
    ["DATEADD", "DATEDIFF", "DATEDIFF_BIG", "DATEPART", "DATENAME", "DATETRUNC", "DATE_BUCKET"]
        .iter().any(|f| name.same_name(f))
}

pub(crate) fn has_aggregate(e: &mut Expr) -> bool {
    is_aggregate(e) || parts(e).into_iter().any(has_aggregate)
}

/// The columns that an aggregate names itself, without those of the values
/// that stand for the parameters of a function.
pub(crate) fn written_columns(e: &Expr) -> Vec<Vec<String>> {
    fn hide(e: &mut Expr) {
        if matches!(e, Expr::FunctionCall { name, args, .. } if crate::subst::parameter_value(name, args).is_some()) {
            *e = Expr::Null;
        }
        parts(e).into_iter().for_each(hide);
    }
    let mut e = e.clone();
    hide(&mut e);
    e.columns().into_iter().map(|parts| parts.into_iter().map(str::to_owned).collect()).collect()
}

/// STRING_AGG cannot merge the groups of ROLLUP, CUBE or GROUPING SETS. A
/// DISTINCT aggregate makes the server compute every group from the rows. Several
/// of them in one query need orders that one sort can meet.
pub(super) fn check_text_aggregates(body: &SetExpr, order_by: &[OrderByExpr]) -> Result<(), SqlError> {
    let q = match body {
        SetExpr::Query(q) => q,
        SetExpr::SetOp { left, right, .. } => {
            check_text_aggregates(left, &[])?;
            return check_text_aggregates(right, &[]);
        }
        _ => return Ok(()),
    };
    fn collect(e: &mut Expr, found: &mut Vec<Vec<OrderByExpr>>, from_rows: &mut bool) {
        if let Expr::FunctionCall { name, distinct, over: None, within_group, .. } = e && name.parts.len() == 1 {
            let is = |function: &str| name.table_name().same_name(function);
            if is("STRING_AGG") {
                found.push(within_group.clone().unwrap_or_default());
            }
            *from_rows |= *distinct && !is("MIN") && !is("MAX");
        }
        for part in parts(e) {
            collect(part, found, from_rows);
        }
    }
    let mut orders = Vec::new();
    let mut from_rows = false;
    let items = q.projection.iter().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        _ => None,
    });
    for e in items.chain(&q.having).chain(order_by.iter().map(|o| &o.expr)) {
        collect(&mut e.clone(), &mut orders, &mut from_rows);
    }
    if !from_rows && !orders.is_empty() && q.group_by_sets.as_ref().is_some_and(|sets| sets.len() > 1) {
        return Err(SqlError::new(8710, 16, 1, "Aggregate functions that are used with CUBE, ROLLUP, or GROUPING SET queries must provide for the merging of subaggregates. To fix this problem, remove the aggregate function or write the query using UNION ALL over GROUP BY clauses."));
    }
    let longest = orders.iter().max_by_key(|order| order.len()).cloned().unwrap_or_default();
    let fits = |order: &Vec<OrderByExpr>| order.iter().zip(&longest)
        .all(|(a, b)| a.asc == b.asc && exprs_match_group(&a.expr, &b.expr));
    if orders.iter().all(fits) {
        return Ok(());
    }
    Err(SqlError::new(8711, 16, 1,
        "Multiple ordered aggregate functions in the same scope have mutually incompatible orderings."))
}

/// GROUP BY ALL makes the groups before WHERE. Only the aggregates see the
/// condition, so that a group without a row that meets it stays.
pub(super) fn with_empty_groups(
    q: &QuerySpec, order_by: &[OrderByExpr], ctx: &mut BindContext<'_>,
) -> Result<Option<(QuerySpec, Vec<OrderByExpr>)>, SqlError> {
    let Some(condition) = &q.where_clause else { return Ok(None) };
    ctx.aggregates_filter |= has_subquery(&mut condition.clone());
    let mut query = q.clone();
    query.group_all = false;
    query.where_clause = None;
    let mut order = order_by.to_vec();
    let items = query.projection.iter_mut().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        _ => None,
    });
    for e in items.chain(&mut query.having).chain(order.iter_mut().map(|o| &mut o.expr)) {
        restrict(e, condition)?;
    }
    Ok(Some((query, order)))
}

/// Let every aggregate of the expression read only rows that meet the condition.
fn restrict(e: &mut Expr, condition: &Expr) -> Result<(), SqlError> {
    if !is_aggregate(e) {
        return parts(e).into_iter().try_for_each(|part| restrict(part, condition));
    }
    let when = |value: Expr| Expr::Case { operand: None, when_clauses: vec![(condition.clone(), value)], else_clause: None };
    let Expr::FunctionCall { args, within_group, .. } = e else {
        return Err(SqlError::internal("GROUP BY ALL with a WHERE clause is unsupported with this aggregate function."));
    };
    if let Some(order) = within_group.as_mut().filter(|_| args.len() == 1) {
        // The value of a percentile stands in WITHIN GROUP.
        for o in order {
            o.expr = when(o.expr.clone());
        }
        return Ok(());
    }
    if let Some(first) = args.first_mut() {
        *first = FunctionArg::Expr(when(match first {
            FunctionArg::Expr(value) => value.clone(),
            FunctionArg::Star => Expr::Int("1".into()),
        }));
    }
    Ok(())
}

/// Two calls of a window function are never the same expression.
pub(super) fn has_window(e: &mut Expr) -> bool {
    matches!(e, Expr::FunctionCall { over: Some(_), .. }) || parts(e).into_iter().any(has_window)
}

pub(super) fn has_subquery(e: &mut Expr) -> bool {
    matches!(e, Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. }) || parts(e).into_iter().any(has_subquery)
}

impl Block<'_> {
    /// `keys` are all keys of the grouping, also those that this branch of a
    /// ROLLUP leaves out. The result has the columns that are not grouped.
    pub(super) fn check(&self, keys: &[Expr], expanded: bool, order_by: &[OrderByExpr], level: usize) -> Result<Option<Ungrouped>, SqlError> {
        let keys: Vec<Expr> = if keys.is_empty() { &self.query.group_by } else { keys }.iter().map(|k| self.canonical(k)).collect();
        for key in &keys {
            if has_aggregate(&mut key.clone()) || has_subquery(&mut key.clone()) {
                return Err(crate::expr::group_by_expression_error());
            }
            if !self.has_column(&mut key.clone()) {
                return Err(SqlError::new(164, 15, 1,
                    "Each GROUP BY expression must contain at least one column that is not an outer reference."));
            }
        }
        let plain = |e: &Expr| matches!(e, Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_) | Expr::Int(_) | Expr::Var(_));
        let grouped = expanded || !keys.is_empty() || self.query.having.is_some()
            || self.query.projection.iter().filter_map(|item| if let SelectItem::Expr { expr, .. } = item { Some(expr) } else { None })
                .chain(order_by.iter().map(|o| &o.expr))
                .any(|e| !plain(e) && (has_aggregate(&mut e.clone()) || self.aggregates_inside(e)));
        if !grouped && order_by.is_empty() {
            return Ok(None);
        }
        let outputs = self.outputs();
        if grouped {
            for (_, expr) in &outputs {
                self.visit(&mut expr.clone(), &keys, Place::SelectList)?;
            }
            for window in &self.query.window_defs {
                for expr in window.spec.partition_by.iter().chain(window.spec.order_by.iter().map(|o| &o.expr)) {
                    self.visit(&mut self.canonical(expr), &keys, Place::SelectList)?;
                }
            }
            if let Some(having) = &self.query.having {
                self.visit(&mut self.canonical(having), &keys, Place::Having)?;
            }
        }
        self.check_order(order_by, &outputs, grouped.then_some(&keys))?;
        Ok(grouped.then(|| {
            let mut grouped = Vec::new();
            for key in &keys {
                collect_marked(&mut key.clone(), &mut grouped);
            }
            Ungrouped {
                level,
                having: false,
                columns: self.scope.iter().enumerate().filter(|(at, _)| !grouped.contains(at))
                    .map(|(at, c)| (c.qualifier.clone(), c.display_name.clone(), self.column_name(at))).collect(),
            }
        }))
    }

    /// An aggregate in a subquery belongs to this query if it reads only its columns.
    fn aggregates_inside(&self, e: &Expr) -> bool {
        self.owns_aggregate(&mut e.clone(), None)
    }

    /// `inner` are the names of the tables of the subqueries around the expression.
    fn owns_aggregate(&self, e: &mut Expr, inner: Option<&[String]>) -> bool {
        if let Expr::Subquery(query) = e {
            let SetExpr::Query(block) = &query.body else { return false };
            if !query.ctes.is_empty() {
                return false;
            }
            let mut names = inner.unwrap_or_default().to_vec();
            names.extend(block.from.iter().flat_map(TableRef::relations).map(|factor| match factor {
                TableFactor::TableFunction { name, alias, .. } => alias.clone().unwrap_or_else(|| name.table_name().to_owned()),
                _ => super::select::relation_name(factor, false),
            }));
            return block.projection.iter().any(|item| match item {
                SelectItem::Expr { expr, .. } => self.owns_aggregate(&mut expr.clone(), Some(&names)),
                _ => false,
            });
        }
        if let Some(inner) = inner && is_aggregate(e) {
            if parts(e).into_iter().any(has_subquery) {
                return false;
            }
            let columns = written_columns(e);
            return !columns.is_empty() && columns.iter().all(|column| {
                let hidden = match column.as_slice() {
                    [.., table, _] => inner.iter().any(|name| name.same_name(table)),
                    _ => !inner.is_empty(),
                };
                !hidden && self.local(&column.iter().map(String::as_str).collect::<Vec<_>>()).is_some()
            });
        }
        parts(e).into_iter().any(|part| self.owns_aggregate(part, inner))
    }

    fn outputs(&self) -> Vec<(&str, Expr)> {
        let mut outputs = Vec::new();
        for item in &self.query.projection {
            match item {
                SelectItem::Expr { expr, alias } => {
                    let name = alias.as_deref().or(match expr {
                        Expr::Ident(name) | Expr::QuotedIdent(name) => Some(name),
                        Expr::CompoundIdent(parts) => parts.last().map(String::as_str),
                        _ => None,
                    });
                    outputs.push((name.unwrap_or_default(), self.canonical(expr)));
                }
                wildcard => outputs.extend(self.covered(wildcard).map(|at| (self.scope[at].display_name.as_str(), marker(at)))),
            }
        }
        outputs
    }

    fn check_order(&self, order_by: &[OrderByExpr], outputs: &[(&str, Expr)], keys: Option<&Vec<Expr>>) -> Result<(), SqlError> {
        let mut seen: Vec<(Option<usize>, Expr)> = Vec::new();
        for (at, o) in order_by.iter().enumerate() {
            let output = match &o.expr {
                Expr::Int(n) => n.parse::<usize>().ok().map(|n| n.wrapping_sub(1)).filter(|n| *n < outputs.len()),
                Expr::Ident(name) | Expr::QuotedIdent(name) | Expr::String { value: name, .. } => {
                    let mut named = outputs.iter().enumerate().filter(|(_, (output, _))| output.same_name(name));
                    let first = named.next();
                    if named.next().is_some() {
                        return Err(SqlError::new(209, 16, 1, format!("Ambiguous column name '{name}'.")));
                    }
                    first.map(|(position, _)| position)
                }
                _ => None,
            };
            if output.is_none() {
                match &o.expr {
                    Expr::QuotedIdent(name) if !self.quoted_identifier =>
                        check_order_item(&Expr::String { value: name.clone(), is_unicode: false }, at, outputs.len())?,
                    expr => check_order_item(expr, at, outputs.len())?,
                }
            }
            let mut key = output.map_or_else(|| self.canonical(&o.expr), |position| outputs[position].1.clone());
            // An expression means the first column of the select list that holds it.
            // Another column can hold it too, and sorts on its own.
            let position = output.or_else(|| outputs.iter().position(|(_, expr)| *expr == key));
            if seen.iter().any(|(other, expr)| if position.is_some() { *other == position } else { other.is_none() && *expr == key }) {
                return Err(repeated_order_error());
            }
            seen.push((position, key.clone()));
            if output.is_some() || matches!(key, Expr::Var(_)) {
                continue;
            }
            if let Some(alias) = self.unbound_alias(&mut key, outputs) {
                return Err(SqlError::invalid_column(&alias));
            }
            if !has_window(&mut key) && outputs.iter().any(|(_, expr)| *expr == key) {
                continue;
            }
            if self.query.distinct {
                return Err(SqlError::new(145, 15, 1,
                    "ORDER BY items must appear in the select list if SELECT DISTINCT is specified."));
            }
            if let Some(keys) = keys {
                self.visit(&mut key, keys, Place::OrderBy)?;
            }
        }
        Ok(())
    }

    /// An expression of ORDER BY reads the columns of FROM and no alias.
    fn unbound_alias(&self, e: &mut Expr, outputs: &[(&str, Expr)]) -> Option<String> {
        if let Expr::Ident(name) = e {
            return (outputs.iter().any(|(output, _)| output.same_name(name))
                && !self.scope.iter().any(|c| c.answers_to(name))).then(|| name.clone());
        }
        parts(e).into_iter().find_map(|part| self.unbound_alias(part, outputs))
    }

    fn covered(&self, wildcard: &SelectItem) -> impl Iterator<Item = usize> {
        let qualifier = if let SelectItem::QualifiedWildcard(name) = wildcard { Some(name.table_name().to_owned()) } else { None };
        self.scope.iter().enumerate()
            .filter(move |(_, c)| !c.hidden && qualifier.as_ref()
                .is_none_or(|q| c.qualifier.as_ref().is_some_and(|name| name.same_name(q))))
            .map(|(at, _)| at)
    }

    /// The column of this block that a name refers to. An unknown name, an
    /// ambiguous one and an outer reference are left to the binder.
    fn local(&self, names: &[&str]) -> Option<usize> {
        let (column, rest) = names.split_last()?;
        let mut found = self.scope.iter().enumerate().filter(|(_, c)| c.answers_to(column)
            && rest.last().is_none_or(|q| c.qualifier.as_ref().is_some_and(|name| name.same_name(q))));
        let (at, _) = found.next()?;
        (found.next().is_none()).then_some(at)
    }

    fn canonical(&self, e: &Expr) -> Expr {
        let mut e = e.clone();
        self.mark(&mut e);
        e
    }

    fn mark(&self, e: &mut Expr) {
        let at = match e {
            Expr::Ident(name) => self.local(&[name]),
            Expr::QuotedIdent(name) if self.quoted_identifier => self.local(&[name]),
            Expr::CompoundIdent(names) => self.local(&names.iter().map(String::as_str).collect::<Vec<_>>()),
            _ => None,
        };
        if let Some(at) = at {
            *e = marker(at);
            return;
        }
        if let Some(method) = self.node_method(e) {
            *e = method;
        }
        if let Expr::FunctionCall { name, args, .. } = e {
            if let [FunctionArg::Expr(Expr::Ident(part)), ..] = args.as_mut_slice()
                && takes_datepart(name.table_name())
                && let Some(known) = pockettsql_parser::date_parts::canonical_datepart(part)
            {
                known.clone_into(part);
            }
            for part in &mut name.parts {
                part.make_ascii_uppercase();
            }
        }
        for part in parts(e) {
            self.mark(part);
        }
    }

    /// The parser reads the method of a column as a function with a schema.
    fn node_method(&self, e: &Expr) -> Option<Expr> {
        let (parts, args, call) = match e {
            Expr::FunctionCall { name, args, .. } => (&name.parts, args.as_slice(), true),
            Expr::CompoundIdent(parts) => (parts, [].as_slice(), false),
            _ => return None,
        };
        let (method, column) = parts.split_last()?;
        let at = self.local(&column.iter().map(String::as_str).collect::<Vec<_>>())?;
        self.scope[at].sql_type.is_clr().then(|| Expr::MethodCall {
            target: Box::new(marker(at)),
            method: method.clone(),
            args: args.iter().filter_map(|arg| if let FunctionArg::Expr(e) = arg { Some(e.clone()) } else { None }).collect(),
            call,
        })
    }

    fn has_column(&self, e: &mut Expr) -> bool {
        marked(e).is_some() || parts(e).into_iter().any(|part| self.has_column(part))
            // The binder reports an unknown name, and may know columns that this check does not.
            || matches!(e, Expr::Ident(_) | Expr::CompoundIdent(_))
    }

    fn visit(&self, e: &mut Expr, keys: &[Expr], place: Place) -> Result<(), SqlError> {
        if keys.contains(e) || is_aggregate(e) || matches!(e, Expr::FunctionCall { name, .. }
            if name.table_name() == "GROUPING" || name.table_name() == "GROUPING_ID")
        {
            return Ok(());
        }
        if let Some(at) = marked(e) {
            return Err(ungrouped_error(&self.column_name(at), place));
        }
        parts(e).into_iter().try_for_each(|part| self.visit(part, keys, place))
    }

    /// The table as the query names it, and not its alias.
    fn column_name(&self, at: usize) -> String {
        let column = &self.scope[at];
        let Some(qualifier) = &column.qualifier else { return column.display_name.clone() };
        let table = self.query.from.iter().flat_map(TableRef::relations).find_map(|factor| match factor {
            TableFactor::Table { name, alias, .. }
                if alias.as_deref().unwrap_or(name.table_name()).same_name(qualifier) => Some(name.parts.join(".")),
            _ => None,
        });
        format!("{}.{}", table.as_ref().unwrap_or(qualifier), column.display_name)
    }
}

fn marker(at: usize) -> Expr {
    Expr::CompoundIdent(vec![LOCAL.to_owned(), at.to_string()])
}

fn marked(e: &Expr) -> Option<usize> {
    match e {
        Expr::CompoundIdent(parts) if parts[0] == LOCAL => parts[1].parse().ok(),
        _ => None,
    }
}
