use pockettsql_types::collation::Name;
use std::collections::HashSet;

use pockettsql_binder::binder::{MergeTarget, give_ctes, plan_merge};
use pockettsql_binder::binder::{SingleInsertInput, required_value};
use pockettsql_binder::{
    BindContext, Clause, RowLimit, ScopeColumn, column_default, lower_in, bind_select, checked_assignment, lower_expr, sql_value_to_sqlite_param, sqlite_ident,
    sqlite_value_to_sql_value,
};
use pockettsql_catalog::TableMeta;
use pockettsql_parser::{
    Expr, MergeMatchedAction, MergeStmt, MergeWhen, ObjectName, QuerySpec, SelectItem, TopClause,
    SelectStmt, SetExpr, TableFactor, TableRef, TriggerEvent,
};
use pockettsql_types::{ExecOutput, SqlError, SqlType, SqlValue};

use crate::session::{Session, is_repeated_key};

pub(crate) fn action_events(m: &MergeStmt) -> Vec<TriggerEvent> {
    let mut events = Vec::with_capacity(3);
    for clause in &m.when_clauses {
        let event = match clause {
            MergeWhen::Matched { action, .. } | MergeWhen::NotMatchedBySource { action, .. } => match action {
                MergeMatchedAction::Update(_) => TriggerEvent::Update,
                MergeMatchedAction::Delete => TriggerEvent::Delete,
            },
            MergeWhen::NotMatchedByTarget { .. } => TriggerEvent::Insert,
        };
        if !events.contains(&event) {
            events.push(event);
        }
    }
    // The triggers run in this order.
    events.sort_by_key(|event| *event as u8);
    events
}

impl Session {
    /// The table that a MERGE writes, and how to read it through a view or CTE.
    pub(crate) fn merge_target(&self, m: &MergeStmt) -> Result<(TableMeta, Option<MergeTarget>), SqlError> {
        let cte = m.target.parts.len() == 1 && m.ctes.iter().any(|c| c.name.same_name(m.target.table_name()));
        if !cte {
            match self.resolve_user_table(&m.target) {
                Err(e) if e.number == 208 => {}
                found => return Ok((found?, None)),
            }
        }
        let mut written: Vec<String> = Vec::new();
        for clause in &m.when_clauses {
            let columns: Vec<&String> = match clause {
                MergeWhen::NotMatchedByTarget { columns, .. } => columns.iter().collect(),
                MergeWhen::Matched { action: MergeMatchedAction::Update(sets), .. }
                | MergeWhen::NotMatchedBySource { action: MergeMatchedAction::Update(sets), .. } => sets.iter().map(|(c, _)| c).collect(),
                _ => Vec::new(),
            };
            written.extend(columns.into_iter().cloned());
        }
        let plan = plan_merge(&m.target, m.target_alias.as_deref(), &m.ctes, &written, self.conn(), self)?;
        for (view, _) in &plan.base.views {
            self.refuse_instead_of(view, &action_events(m))?;
        }
        Ok((plan.base.table.clone(), Some(plan)))
    }
}

/// The statement with the column names of the base table, and with the
/// common table expressions in every subquery.
fn on_base_table(m: &MergeStmt, target: &TableMeta, planned: Option<&MergeTarget>) -> Result<MergeStmt, SqlError> {
    let mut m = m.clone();
    let base = |name: &mut String| -> Result<(), SqlError> {
        if let Some(plan) = planned {
            *name = plan.columns.iter().find(|(c, _)| c.display_name.same_name(name))
                .and_then(|(_, base)| base.clone()).ok_or_else(|| SqlError::invalid_column(name))?;
        }
        Ok(())
    };
    let ctes = std::mem::take(&mut m.ctes);
    let give = |e: &mut Expr| if !ctes.is_empty() { give_ctes(e, &ctes) };
    give(&mut m.on);
    for clause in &mut m.when_clauses {
        match clause {
            MergeWhen::NotMatchedByTarget { condition, columns, values } => {
                condition.iter_mut().chain(values).for_each(give);
                columns.iter_mut().try_for_each(base)?;
                if let Some(plan) = planned.filter(|_| columns.is_empty()) {
                    let assigned = |name: &String| target.columns.iter()
                        .any(|c| &c.name == name && !c.is_identity && !c.is_computed && c.sql_type != SqlType::RowVersion);
                    *columns = plan.columns.iter().filter_map(|(_, base)| base.clone()).filter(assigned).collect();
                }
            }
            MergeWhen::Matched { condition, action } | MergeWhen::NotMatchedBySource { condition, action } => {
                condition.iter_mut().for_each(give);
                if let MergeMatchedAction::Update(sets) = action {
                    for (name, value) in sets {
                        give(value);
                        base(name)?;
                    }
                }
            }
        }
    }
    m.ctes = ctes;
    Ok(m)
}

/// How the statement sees the target.
struct Target<'a> {
    table: &'a TableMeta,
    alias: &'a str,
    /// A TEMP table with the visible rows of a view or CTE.
    capture: Option<String>,
    /// Name, position in a row, type, nullability and identity.
    columns: Vec<TargetColumn>,
    /// The types of the computed columns. Their values follow the table columns.
    computed: Vec<SqlType>,
}

struct TargetColumn {
    name: String,
    at: usize,
    sql_type: SqlType,
    nullable: bool,
    is_identity: bool,
}

impl<'a> Target<'a> {
    fn new(sess: &Session, table: &'a TableMeta, alias: &'a str, planned: Option<&MergeTarget>) -> Result<Self, SqlError> {
        let column = |name: &str, at: usize| {
            let c = &table.columns[at];
            TargetColumn { name: name.to_owned(), at, sql_type: c.sql_type.clone(), nullable: c.nullable, is_identity: c.is_identity }
        };
        let mut target = Target { table, alias, capture: None, columns: Vec::new(), computed: Vec::new() };
        let Some(plan) = planned else {
            target.columns = table.columns.iter().enumerate().map(|(at, c)| column(&c.name, at)).collect();
            return Ok(target);
        };
        for (shown, base) in &plan.columns {
            let position = base.as_ref().and_then(|b| table.columns.iter().position(|c| &c.name == b));
            target.columns.push(match position {
                Some(at) => column(&shown.display_name, at),
                None => {
                    target.computed.push(shown.sql_type.clone());
                    TargetColumn {
                        name: shown.display_name.clone(), at: table.columns.len() + target.computed.len() - 1,
                        sql_type: shown.sql_type.clone(), nullable: shown.nullable, is_identity: false,
                    }
                }
            });
        }
        let capture = format!("__pql_rows_{}", uuid::Uuid::new_v4().simple());
        let columns: String = (0..target.computed.len()).map(|i| format!(", c{i}")).collect();
        sess.conn().execute_batch(&format!("CREATE TEMP TABLE {capture}(rid INTEGER PRIMARY KEY{columns})")).map_err(|e| sess.map_err(e))?;
        // A view that joins can show a row of the table several times.
        sess.conn().execute(&format!("INSERT OR IGNORE INTO temp.{capture} {}", plan.sql),
            rusqlite::params_from_iter(plan.params.iter().map(sql_value_to_sqlite_param))).map_err(|e| sess.map_err(e))?;
        target.capture = Some(capture);
        Ok(target)
    }

    fn drop_capture(&self, sess: &Session) -> Result<(), SqlError> {
        self.capture.as_ref().map_or(Ok(()), |capture| sess.conn().execute_batch(&format!("DROP TABLE temp.{capture}"))
            .map_err(|e| sess.map_err(e)))
    }

    fn from(&self) -> Result<String, SqlError> {
        let (alias, key) = (sqlite_ident(self.alias), self.table.storage_rowid()?);
        let table = format!("{} AS {alias}", sqlite_ident(&self.table.physical_name));
        Ok(match &self.capture {
            Some(capture) => format!("({table} JOIN temp.{capture} ON {capture}.rid={alias}.{key})"),
            None => table,
        })
    }

    /// The key and the values of a row.
    fn projection(&self, sess: &Session) -> Result<String, SqlError> {
        let alias = sqlite_ident(self.alias);
        let mut list = vec![format!("{alias}.{}", self.table.storage_rowid()?)];
        list.extend(sess.cold().merge_images.iter().map(|c| if c == "NULL" { c.clone() } else { format!("{alias}.{c}") }));
        if let Some(capture) = &self.capture {
            list.extend((0..self.computed.len()).map(|i| format!("{capture}.c{i}")));
        }
        Ok(list.join(", "))
    }

    fn types(&self) -> Vec<&SqlType> {
        self.table.columns.iter().map(|c| &c.sql_type).chain(&self.computed).collect()
    }

    /// The columns in a query on the table, or in the common table expression
    /// of one row.
    fn scope(&self, one_row: bool) -> Vec<ScopeColumn> {
        self.columns.iter().map(|c| {
            let computed = c.at.checked_sub(self.table.columns.len());
            ScopeColumn {
                qualifier: Some(self.alias.to_owned()),
                display_name: c.name.clone(),
                physical_name: computed.map_or_else(|| self.table.columns[c.at].name.clone(), |i| format!("__computed_{i}")),
                sql_type: c.sql_type.clone(),
                nullable: c.nullable,
                is_identity: c.is_identity,
                hidden: false,
                rowguid: false,
                computed_sql: computed.filter(|_| !one_row)
                    .and_then(|i| self.capture.as_ref().map(|capture| format!("{capture}.c{i}"))),
            }
        }).collect()
    }

    fn row_cte(&self, values: &[SqlValue], params: &mut Vec<SqlValue>) -> String {
        let names = self.table.columns.iter().map(|c| sqlite_ident(&c.name))
            .chain((0..self.computed.len()).map(|i| sqlite_ident(&format!("__computed_{i}"))));
        let list: Vec<String> = names.zip(values).map(|(name, value)| {
            params.push(value.clone());
            format!("?{} AS {name}", params.len())
        }).collect();
        format!("{} AS (SELECT {})", sqlite_ident(self.alias), list.join(", "))
    }

    fn rows(&self, sess: &Session, filter: &str, params: &[SqlValue]) -> Result<Vec<(i64, Vec<SqlValue>)>, SqlError> {
        let sql = format!("SELECT {} FROM {}{filter}", self.projection(sess)?, self.from()?);
        query_rows(sess, &sql, params, &self.types())
    }
}

/// The rows of the source. Every relation of a joined source keeps its name.
struct Source {
    columns: Vec<ScopeColumn>,
    rows: Vec<Vec<SqlValue>>,
}

/// The name of the common table expression with one source row.
const SOURCE_ROW: &str = "__pql_source";

impl Source {
    fn row_cte(&self, values: &[SqlValue], params: &mut Vec<SqlValue>) -> String {
        let list: Vec<String> = values.iter().enumerate().map(|(i, value)| {
            params.push(value.clone());
            format!("?{} AS s{i}", params.len())
        }).collect();
        // A source always has a column.
        format!("{SOURCE_ROW} AS (SELECT {})", list.join(", "))
    }
}

pub fn execute_merge(
    sess: &mut Session,
    m: &MergeStmt,
    tgt_meta: &TableMeta,
    planned: Option<&MergeTarget>,
    outputs: &mut Vec<ExecOutput>,
) -> Result<(), SqlError> {
    use pockettsql_binder::binder::validate_write_columns;
    let m = &on_base_table(m, tgt_meta, planned)?;
    tgt_meta.accepts(pockettsql_catalog::schema::HistoryWrite::Merge, || sess.current_db())?;
    for clause in &m.when_clauses {
        match clause {
            MergeWhen::NotMatchedByTarget { columns, values, .. } => {
                validate_write_columns(columns.iter())?;
                let expected = tgt_meta.columns.iter().filter(|c| !c.is_identity && !c.is_computed && !c.hidden).count();
                if columns.is_empty() && values.len() > expected && tgt_meta.columns.iter().any(|c| c.is_identity) {
                    return Err(SqlError::new(8101, 16, 1, format!(
                        "An explicit value for the identity column in table '{}' can only be specified when a column list is used and IDENTITY_INSERT is ON.",
                        m.target_alias.clone().unwrap_or_else(|| m.target.display()))));
                }
                sess.validate_identity_insert(tgt_meta, columns)?;
                for (name, expr) in columns.iter().zip(values) {
                    let col = tgt_meta.columns.iter().find(|c| c.name.same_name(name))
                        .ok_or_else(|| SqlError::invalid_column(name))?;
                    col.validate_insert_value(matches!(expr, Expr::Default), || tgt_meta.full_name(&sess.current_db()))?;
                }
            }
            MergeWhen::Matched { action, .. } | MergeWhen::NotMatchedBySource { action, .. } => {
                if let MergeMatchedAction::Update(sets) = action {
                    validate_write_columns(sets.iter().map(|(name, _)| name))?;
                    for (name, _) in sets {
                        tgt_meta.columns.iter().find(|c| c.name.same_name(name))
                            .ok_or_else(|| SqlError::invalid_column(name))?.validate_update(|| tgt_meta.full_name(&sess.current_db()))?;
                    }
                }
            }
        }
    }
    let tgt_alias = m
        .target_alias
        .clone()
        .unwrap_or_else(|| m.target.table_name().to_string());

    // The dispatcher establishes the statement savepoint before source reads.
    let source = read_source(sess, m)?;
    let target = Target::new(sess, tgt_meta, &tgt_alias, planned)?;
    let images = sess.image_columns_with(tgt_meta, "", |col| {
        let Some(base_idx) = tgt_meta.columns.iter().position(|c| c.name.same_name(col)) else {
            return false;
        };
        let mut exposed = target.columns.iter().filter(|tc| tc.at == base_idx).peekable();
        if exposed.peek().is_none() {
            return false;
        }
        exposed.any(|tc| merge_reads_target_column(m, &tgt_alias, &tc.name))
    })?;
    let outer = std::mem::replace(&mut sess.cold_mut().merge_images, images);
    let result = execute_merge_inner(sess, m, &target, &source, outputs);
    sess.cold_mut().merge_images = outer;
    result?;
    target.drop_capture(sess)
}

/// Whether `m` references `col` on the MERGE target (rather than on the source).
fn merge_reads_target_column(m: &MergeStmt, tgt_alias: &str, col: &str) -> bool {
    let is_target_qual = |q: &str| {
        q.same_name(tgt_alias)
            || q.eq_ignore_ascii_case("inserted")
            || q.eq_ignore_ascii_case("deleted")
    };
    fn window_reads<'a>(w: &'a pockettsql_parser::WindowSpec, stack: &mut Vec<&'a Expr>) {
        stack.extend(w.partition_by.iter());
        stack.extend(w.order_by.iter().map(|o| &o.expr));
    }
    fn table_factor_reads<'a>(
        factor: &'a TableFactor,
        exprs: &mut Vec<&'a Expr>,
        selects: &mut Vec<&'a SelectStmt>,
    ) {
        match factor {
            TableFactor::Nested(inner) => table_ref_reads(inner, exprs, selects),
            TableFactor::Table { system_time, tablesample, .. } => {
                if let Some(st) = system_time {
                    match st {
                        pockettsql_parser::SystemTimeClause::AsOf(e) => exprs.push(e),
                        pockettsql_parser::SystemTimeClause::FromTo(a, b)
                        | pockettsql_parser::SystemTimeClause::Between(a, b)
                        | pockettsql_parser::SystemTimeClause::ContainedIn(a, b) => {
                            exprs.push(a);
                            exprs.push(b);
                        }
                        pockettsql_parser::SystemTimeClause::All => {}
                    }
                }
                if let Some(ts) = tablesample {
                    exprs.push(&ts.expr);
                    if let Some(rep) = &ts.repeatable {
                        exprs.push(rep);
                    }
                }
            }
            TableFactor::Derived { query, .. } => selects.push(query),
            TableFactor::Values { rows, .. } => {
                for row in rows {
                    exprs.extend(row.iter());
                }
            }
            TableFactor::TableFunction { args, .. } => exprs.extend(args.iter()),
            TableFactor::XmlNodes { source, xpath, .. } => {
                exprs.push(source);
                exprs.push(xpath);
            }
            TableFactor::Pivot { source, agg_col, for_col, .. } => {
                table_factor_reads(source, exprs, selects);
                exprs.push(agg_col);
                exprs.push(for_col);
            }
            TableFactor::Unpivot { source, .. } => table_factor_reads(source, exprs, selects),
        }
    }
    fn table_ref_reads<'a>(
        tref: &'a TableRef,
        exprs: &mut Vec<&'a Expr>,
        selects: &mut Vec<&'a SelectStmt>,
    ) {
        table_factor_reads(&tref.factor, exprs, selects);
        for join in &tref.joins {
            table_factor_reads(&join.right, exprs, selects);
            if let Some(on) = &join.on {
                exprs.push(on);
            }
        }
    }
    fn set_expr_reads<'a>(
        body: &'a SetExpr,
        is_target_qual: &impl Fn(&str) -> bool,
        exprs: &mut Vec<&'a Expr>,
        selects: &mut Vec<&'a SelectStmt>,
    ) -> bool {
        match body {
            SetExpr::Query(q) => {
                if let Some(top) = &q.top {
                    exprs.push(&top.expr);
                }
                for item in &q.projection {
                    match item {
                        SelectItem::Wildcard => {}
                        SelectItem::QualifiedWildcard(obj) => {
                            if is_target_qual(obj.table_name()) {
                                return true;
                            }
                        }
                        SelectItem::Expr { expr, .. } => exprs.push(expr),
                    }
                }
                for tref in &q.from {
                    table_ref_reads(tref, exprs, selects);
                }
                if let Some(w) = &q.where_clause {
                    exprs.push(w);
                }
                exprs.extend(q.group_by.iter());
                if let Some(sets) = &q.group_by_sets {
                    for set in sets {
                        exprs.extend(set.iter());
                    }
                }
                if let Some(h) = &q.having {
                    exprs.push(h);
                }
                for w in &q.window_defs {
                    window_reads(&w.spec, exprs);
                }
                false
            }
            SetExpr::SetOp { left, right, .. } => {
                set_expr_reads(left, is_target_qual, exprs, selects)
                    || set_expr_reads(right, is_target_qual, exprs, selects)
            }
            SetExpr::Parenthesized(inner) => {
                selects.push(inner);
                false
            }
        }
    }

    let expr_reads = |root: &Expr| -> bool {
        let mut exprs = vec![root];
        let mut selects: Vec<&SelectStmt> = Vec::new();
        loop {
            while let Some(cur) = exprs.pop() {
                match cur {
                    Expr::Null
                    | Expr::Bool(_)
                    | Expr::Int(_)
                    | Expr::Float(_)
                    | Expr::Money(_)
                    | Expr::String { .. }
                    | Expr::Binary(_)
                    | Expr::Var(_)
                    | Expr::SysVar(_)
                    | Expr::DollarAction
                    | Expr::Default
                    | Expr::CurrentOf { .. } => {}
                    Expr::Ident(name) | Expr::QuotedIdent(name) => {
                        if name.same_name(col) {
                            return true;
                        }
                    }
                    Expr::CompoundIdent(parts) => {
                        if let Some((last, prefix)) = parts.split_last()
                            && last.same_name(col)
                            && (prefix.is_empty() || prefix.last().is_some_and(|q| is_target_qual(q)))
                        {
                            return true;
                        }
                    }
                    Expr::Subquery(q) | Expr::Exists { subquery: q, .. } => selects.push(q),
                    Expr::BinaryOp { left, right, .. }
                    | Expr::IsDistinctFrom { left, right, .. } => {
                        exprs.push(left);
                        exprs.push(right);
                    }
                    Expr::Unary { expr, .. }
                    | Expr::IsNull { expr, .. }
                    | Expr::Cast { expr, .. }
                    | Expr::Collate { expr, .. } => exprs.push(expr),
                    Expr::AtTimeZone { expr, tz } => {
                        exprs.push(expr);
                        exprs.push(tz);
                    }
                    Expr::Between { expr, low, high, .. } => {
                        exprs.push(expr);
                        exprs.push(low);
                        exprs.push(high);
                    }
                    Expr::InList { expr, list, .. } => {
                        exprs.push(expr);
                        exprs.extend(list.iter());
                    }
                    Expr::InSubquery { expr, subquery, .. } => {
                        exprs.push(expr);
                        selects.push(subquery);
                    }
                    Expr::QuantifiedCompare { left, subquery, .. } => {
                        exprs.push(left);
                        selects.push(subquery);
                    }
                    Expr::Like { expr, pattern, escape, .. } => {
                        exprs.push(expr);
                        exprs.push(pattern);
                        if let Some(esc) = escape {
                            exprs.push(esc);
                        }
                    }
                    Expr::Case { operand, when_clauses, else_clause } => {
                        if let Some(op) = operand {
                            exprs.push(op);
                        }
                        for (w, t) in when_clauses {
                            exprs.push(w);
                            exprs.push(t);
                        }
                        if let Some(el) = else_clause {
                            exprs.push(el);
                        }
                    }
                    Expr::FunctionCall { args, within_group, over, .. } => {
                        for arg in args {
                            if let pockettsql_parser::FunctionArg::Expr(ex) = arg {
                                exprs.push(ex);
                            }
                        }
                        if let Some(wg) = within_group {
                            exprs.extend(wg.iter().map(|o| &o.expr));
                        }
                        if let Some(w) = over {
                            window_reads(w, &mut exprs);
                        }
                    }
                    Expr::MethodCall { target, args, .. } => {
                        exprs.push(target);
                        exprs.extend(args.iter());
                    }
                    Expr::StaticMethodCall { args, .. } => {
                        exprs.extend(args.iter());
                    }
                    Expr::Convert { expr, style, .. } => {
                        exprs.push(expr);
                        if let Some(s) = style {
                            exprs.push(s);
                        }
                    }
                    Expr::JsonObject { pairs, .. } => {
                        for (k, v) in pairs {
                            exprs.push(k);
                            exprs.push(v);
                        }
                    }
                    Expr::JsonArray { items, .. } => exprs.extend(items.iter()),
                    Expr::JsonObjectAgg { key, value, .. } => {
                        exprs.push(key);
                        exprs.push(value);
                    }
                    Expr::JsonArrayAgg { value, order_by, .. } => {
                        exprs.push(value);
                        exprs.extend(order_by.iter().map(|o| &o.expr));
                    }
                    Expr::NextValueFor { over, .. } => {
                        if let Some(w) = over {
                            window_reads(w, &mut exprs);
                        }
                    }
                }
            }
            let Some(sel) = selects.pop() else {
                return false;
            };
            for cte in &sel.ctes {
                selects.push(&cte.query);
            }
            if set_expr_reads(&sel.body, &is_target_qual, &mut exprs, &mut selects) {
                return true;
            }
            exprs.extend(sel.order_by.iter().map(|o| &o.expr));
            if let Some(off) = &sel.offset {
                exprs.push(off);
            }
            if let Some(fet) = &sel.fetch {
                exprs.push(fet);
            }
        }
    };
    if expr_reads(&m.on) {
        return true;
    }
    for clause in &m.when_clauses {
        match clause {
            MergeWhen::Matched { condition, action } | MergeWhen::NotMatchedBySource { condition, action } => {
                if condition.as_ref().is_some_and(expr_reads) {
                    return true;
                }
                if let MergeMatchedAction::Update(sets) = action
                    && sets.iter().any(|(_, val)| expr_reads(val))
                {
                    return true;
                }
            }
            MergeWhen::NotMatchedByTarget { .. } => {}
        }
    }
    if let Some(out) = &m.output {
        for item in out.items.iter().chain(&out.client) {
            match item {
                SelectItem::Wildcard => return true,
                SelectItem::QualifiedWildcard(q) if is_target_qual(q.table_name()) => return true,
                SelectItem::Expr { expr, .. } if expr_reads(expr) => return true,
                _ => {}
            }
        }
    }
    false
}

/// TOP and SET ROWCOUNT limit the rows that the statement changes.
fn limit_changes(sess: &Session, top: Option<&TopClause>, count: usize) -> Result<usize, SqlError> {
    let mut limit = count;
    if let Some(top) = top {
        let mut ctx = BindContext::new(sess.conn(), sess);
        let value = RowLimit::from(top).check(&top.expr, lower_in(Clause::Top, &top.expr, &mut ctx, &[])?)?;
        let sql = if top.percent { format!("SELECT tsql_top_limit({value}, {count})") } else { format!("SELECT tsql_top_limit({value})") };
        let rows: i64 = sess.conn().query_row(&sql, rusqlite::params_from_iter(ctx.params.iter().map(sql_value_to_sqlite_param)), |r| r.get(0))
            .map_err(|e| sess.map_err(e))?;
        limit = limit.min(usize::try_from(rows).unwrap_or(0));
    }
    let session = usize::try_from(pockettsql_binder::SessionVarsView::rowcount_limit(sess)).unwrap_or(0);
    Ok(if session > 0 { limit.min(session) } else { limit })
}

struct TransitionRows {
    event: TriggerEvent,
    inserted: Vec<Vec<SqlValue>>,
    deleted: Vec<Vec<SqlValue>>,
}

impl TransitionRows {
    fn columns(&self, m: &MergeStmt, target: &TableMeta) -> Vec<String> {
        match self.event {
            TriggerEvent::Insert => target.columns.iter().map(|c| c.name.clone()).collect(),
            TriggerEvent::Delete => Vec::new(),
            TriggerEvent::Update => m.when_clauses.iter().filter_map(|clause| match clause {
                MergeWhen::Matched { action: MergeMatchedAction::Update(sets), .. }
                | MergeWhen::NotMatchedBySource { action: MergeMatchedAction::Update(sets), .. } => Some(sets),
                _ => None,
            }).flatten().map(|(name, _)| name.clone()).collect(),
        }
    }
}

enum PendingMerge<'a> {
    Existing {
        rowid: i64,
        old: Vec<SqlValue>,
        action: &'a MergeMatchedAction,
        /// None for WHEN NOT MATCHED BY SOURCE.
        source: Option<&'a [SqlValue]>,
    },
    Insert {
        columns: &'a [String],
        values: &'a [Expr],
        source: &'a [SqlValue],
    },

}

fn execute_merge_inner(
    sess: &mut Session,
    m: &MergeStmt,
    target: &Target<'_>,
    source: &Source,
    outputs: &mut Vec<ExecOutput>,
) -> Result<(), SqlError> {
    let tgt_meta = target.table;
    let direct_output = m.output.as_ref().is_some_and(|o| o.into_table.is_none());
    let mut transitions: Vec<_> = sess.merge_trigger_events(tgt_meta, action_events(m), direct_output, m.target_alias.as_deref().unwrap_or(&m.target.display()))?
        .into_iter().map(|event| TransitionRows { event, inserted: Vec::new(), deleted: Vec::new() }).collect();
    let mut matched_rowids: HashSet<i64> = HashSet::new();
    // Freeze the join and action predicates before applying any mutation.
    // A source row cannot match a row inserted or changed by an earlier action.
    let mut modified = std::collections::HashMap::new();
    let empty_src = vec![SqlValue::Null; source.columns.len()];
    let mut pending = Vec::new();

    let visible: Option<Vec<(String, Option<String>)>> = target.capture.as_ref().map(|_| target.columns.iter()
        .map(|c| (c.name.clone(), tgt_meta.columns.get(c.at).map(|base| base.name.clone()))).collect());
    let image = |item: &SelectItem| matches!(item, SelectItem::QualifiedWildcard(q)
        if q.table_name().eq_ignore_ascii_case("inserted") || q.table_name().eq_ignore_ascii_case("deleted"));
    if let Some(hidden) = target.columns.iter().find(|c| c.at >= tgt_meta.columns.len())
        && m.output.as_ref().is_some_and(|out| out.items.iter().any(image))
    {
        return Err(SqlError::new(404, 16, 1, format!(
            "The column reference \"inserted.{}\" is not allowed because it refers to a base table that is not being modified in this statement.", hidden.name)));
    }
    let mut output = m.output.as_ref().map(|out| crate::transition_output::TransitionOutput::bind(
        sess, out, tgt_meta, Some((&source.columns, m)), None, None, visible.as_deref(),
    )).transpose()?;
    if evaluate_constants(sess, m, target)? && let Some(output) = &output {
        output.evaluate_constants(sess)?;
    }

    let target_scope = target.scope(false);
    // Use the same target policy for the match and anti-join. Filtering
    // only the former would expose excluded rows to NOT MATCHED BY SOURCE.
    // The rows of a view or CTE already obey the policies.
    let policies: Vec<_> = target.capture.is_none().then(|| (Some(target.alias.to_owned()), tgt_meta.clone())).into_iter().collect();
    for srow in &source.rows {
        let mut ctx = BindContext::new(sess.conn(), sess);
        let source_cte = source.row_cte(srow, &mut ctx.params);
        let mut scope = target_scope.clone();
        scope.extend(source.columns.iter().cloned());
        let b_on = lower_expr(&m.on, &mut ctx, &scope)?;
        let mut predicates = pockettsql_binder::binder::collect_rls_predicates(&policies, &target_scope, &mut ctx)?;
        predicates.push(format!("({})", b_on.sql));
        let match_sql = format!("WITH {source_cte} SELECT {} FROM {} INNER JOIN {SOURCE_ROW} ON ({})",
            target.projection(sess)?, target.from()?, predicates.join(" AND "));
        let matched = query_rows(sess, &match_sql, &ctx.params, &target.types())?;

        if !matched.is_empty() {
            for (rowid, old_vals) in matched {
                matched_rowids.insert(rowid);
                for clause in &m.when_clauses {
                    if let MergeWhen::Matched { condition, action } = clause {
                        if let Some(cond) = condition
                            && !eval_merge_condition(sess, cond, target, Some(&old_vals), source, Some(srow))?
                        {
                            continue;
                        }
                        let deletes = matches!(action, MergeMatchedAction::Delete);
                        if let Some(earlier) = modified.insert(rowid, deletes) {
                            if earlier && deletes {
                                break;
                            }
                            return Err(SqlError::new(8672, 16, 1,
                                concat!(
                                    "The MERGE statement attempted to UPDATE or DELETE the same row more than once. ",
                                    "This happens when a target row matches more than one source row. ",
                                    "A MERGE statement cannot UPDATE/DELETE the same row of the target table multiple times. ",
                                    "Refine the ON clause to ensure a target row matches at most one source row, ",
                                    "or use the GROUP BY clause to group the source rows."
                                )));
                        }
                        pending.push(PendingMerge::Existing { rowid, old: old_vals, action, source: Some(srow) });
                        break;
                    }
                }
            }
        } else {
            for clause in &m.when_clauses {
                if let MergeWhen::NotMatchedByTarget {
                    condition,
                    columns,
                    values,
                } = clause
                {
                    if let Some(cond) = condition
                        && !eval_merge_condition(
                            sess, cond, target, None, source, Some(srow))?
                    {
                        continue;
                    }
                    pending.push(PendingMerge::Insert { columns, values, source: srow });
                    break;
                }
            }
        }
    }

    // Handle WHEN NOT MATCHED BY SOURCE if any
    let has_by_source = m
        .when_clauses
        .iter()
        .any(|c| matches!(c, MergeWhen::NotMatchedBySource { .. }));
    if has_by_source {
        let mut filter = BindContext::new(sess.conn(), sess);
        let predicates = pockettsql_binder::binder::collect_rls_predicates(&policies, &target_scope, &mut filter)?;
        let filtered = if predicates.is_empty() { String::new() } else { format!(" WHERE {}", predicates.join(" AND ")) };
        let all_rows = target.rows(sess, &filtered, &filter.params)?;
        for (rowid, old_vals) in all_rows {
            if matched_rowids.contains(&rowid) {
                continue;
            }
            for clause in &m.when_clauses {
                if let MergeWhen::NotMatchedBySource { condition, action } = clause {
                    if let Some(cond) = condition
                        && !eval_merge_condition(sess, cond, target, Some(&old_vals), source, None)?
                    {
                        continue;
                    }
                    pending.push(PendingMerge::Existing { rowid, old: old_vals, action, source: None });
                    break;
                }
            }
        }
    }

    pending.truncate(limit_changes(sess, m.top.as_ref(), pending.len())?);
    let affected = i32::try_from(pending.len()).map_err(|_| SqlError::arithmetic_overflow("MERGE row count exceeds INT."))?;
    let pending_count = pending.len() as u64;
    // Freeze all assignments before the first write. A scalar subquery can
    // read the target indirectly (e.g. through a view), even on INSERT.
    let mut writes: Vec<(MergeWrite, &[SqlValue])> = Vec::with_capacity(pending.len());
    for change in pending {
        let (write, row) = match change {
            PendingMerge::Existing { rowid, mut old, action, source: row } => {
                let update = match action {
                    MergeMatchedAction::Update(sets) => Some(evaluate_merge_update(sess, target, &old, source, row, sets)?),
                    MergeMatchedAction::Delete => None,
                };
                old.truncate(tgt_meta.columns.len());
                (MergeWrite::Existing { rowid, old, update }, row.unwrap_or(&empty_src))
            }
            PendingMerge::Insert { columns, values, source: row } => {
                let assignment = evaluate_merge_insert(sess, tgt_meta, source, row, columns, values)?;
                (MergeWrite::Insert(assignment), row)
            }
        };
        writes.push((write, row));
    }
    // The server does not run these triggers if OUTPUT sends rows to the client.
    let cascades = if direct_output { Default::default() } else { sess.watch_cascades(tgt_meta, &action_events(m))? };
    // The server checks references after the last row.
    sess.defer_foreign_keys(true)?;
    // An INSERT together with an action that frees a key writes the other
    // unique indexes after all rows.
    let by_row = !frees_keys(sess, m, tgt_meta)?;
    let all: Vec<usize> = (0..writes.len()).collect();
    sess.conn().execute_batch("SAVEPOINT __pql_merge").map_err(|e| sess.map_err(e))?;
    let mut applied = apply_writes(sess, tgt_meta, &mut writes, &all, by_row);
    if applied.as_ref().is_err_and(is_repeated_key) {
        // A later row can free the key.
        sess.conn().execute_batch("ROLLBACK TO __pql_merge").map_err(|e| sess.map_err(e))?;
        let final_error = repeated_after_merge(sess, tgt_meta, &writes)?;
        applied = if let Some(error) = final_error { Err(error) } else { apply_in_order(sess, tgt_meta, &mut writes, by_row).unwrap_or(applied) };
    }
    if applied.is_err() {
        sess.conn().execute_batch("ROLLBACK TO __pql_merge").map_err(|e| sess.map_err(e))?;
    }
    sess.conn().execute_batch("RELEASE __pql_merge").map_err(|e| sess.map_err(e))?;
    sess.defer_foreign_keys(false)?;
    for ((event, old, new), (_, row)) in applied?.into_iter().zip(&writes) {
        if let Some(out) = &mut output {
            let verb = match event {
                TriggerEvent::Insert => "INSERT",
                TriggerEvent::Update => "UPDATE",
                TriggerEvent::Delete => "DELETE",
            };
            out.push(sess, new.as_deref(), old.as_deref(), Some((row, verb)))?;
        }
        if let Some(rows) = transitions.iter_mut().find(|t| t.event == event) {
            rows.deleted.extend(old);
            rows.inserted.extend(new);
        }
    }
    let cascaded = sess.cascaded_rows(cascades)?;
    if !tgt_meta.columns.iter().any(|c| c.is_identity)
        && m.when_clauses.iter().any(|clause| matches!(clause, MergeWhen::NotMatchedByTarget { .. }))
    {
        sess.clear_insert_identity();
    }
    sess.set_rowcount(affected);
    if let Some(out) = output {
        out.finish(sess, outputs)?;
    }
    sess.fire_cascaded(cascaded, outputs)?;
    // Even an action with no rows has an AFTER event. Its transition
    // tables are empty, but @@ROWCOUNT reflects the entire statement.
    for rows in transitions {
        sess.set_rowcount(affected);
        sess.fire_triggers_for_event_with_cols(tgt_meta, rows.event, &rows.inserted,
            &rows.deleted, &rows.columns(m, tgt_meta), outputs)?;
    }
    sess.set_rowcount(affected);
    if !sess.is_nocount() {
        outputs.push(ExecOutput::RowCount {
            count: pending_count,
            is_select: false,
        });
    }

    Ok(())
}

/// The server evaluates the constants of ON first, and those of SET or VALUES
/// if there is one action. The query with the same join knows the exceptions.
/// Returns whether this holds for the constants of OUTPUT too.
fn evaluate_constants(sess: &Session, m: &MergeStmt, target: &Target<'_>) -> Result<bool, SqlError> {
    let item = |expr: Expr| SelectItem::Expr { expr, alias: None };
    let converted = |name: &String, expr: &Expr| {
        let column = target.table.columns.iter().find(|c| c.name.same_name(name))?;
        (!matches!(expr, Expr::Default)).then(|| item(Expr::Cast {
            expr: Box::new(expr.clone()), sql_type: column.sql_type.clone(), is_try: false,
        }))
    };
    // The first item tells whether the constants count.
    let marker = Expr::Cast { expr: Box::new(Expr::String { value: "1".into(), is_unicode: false }), sql_type: SqlType::Int, is_try: false };
    let mut projection = vec![item(marker)];
    match m.when_clauses.as_slice() {
        [MergeWhen::Matched { action: MergeMatchedAction::Update(sets), .. }
        | MergeWhen::NotMatchedBySource { action: MergeMatchedAction::Update(sets), .. }] =>
            projection.extend(sets.iter().filter_map(|(name, expr)| converted(name, expr))),
        [MergeWhen::NotMatchedByTarget { columns, values, .. }] => {
            let names: Vec<String> = if columns.is_empty() {
                target.table.columns.iter().filter(|c| !c.is_identity && !c.is_computed && !c.hidden).map(|c| c.name.clone()).collect()
            } else {
                columns.clone()
            };
            projection.extend(names.iter().zip(values).filter_map(|(name, expr)| converted(name, expr)));
        }
        _ => {}
    }
    let source = match &m.source {
        TableFactor::Nested(inner) => (**inner).clone(),
        factor => TableRef { factor: factor.clone(), joins: Vec::new() },
    };
    let written = TableRef {
        factor: TableFactor::Table { name: m.target.clone(), alias: Some(target.alias.to_owned()), hints: Vec::new(), system_time: None, tablesample: None }, joins: Vec::new(),
    };
    let one = m.top.as_ref().is_some_and(|top| !top.percent && matches!(&*top.expr, Expr::Int(n) if n == "0" || n == "1"));
    if one { return Ok(false) }
    let select = merge_select(m, projection, vec![written, source], Some(m.on.clone()));
    // MERGE has its own errors for names.
    let Ok(bound) = bind_select(&select, sess.conn(), sess) else { return Ok(false) };
    sess.evaluate_constants(bound.startup.as_deref(), &bound.params, sess.conn())?;
    Ok(bound.startup.is_some())
}

fn merge_select(m: &MergeStmt, projection: Vec<SelectItem>, from: Vec<TableRef>, where_clause: Option<Expr>) -> SelectStmt {
    SelectStmt {
        ctes: m.ctes.clone(),
        xml_namespaces: Vec::new(),
        body: SetExpr::Query(QuerySpec {
            distinct: false,
            top: None,
            projection,
            into: None,
            from,
            where_clause,
            group_by: Vec::new(),
            group_by_sets: None,
            group_all: false,
            having: None,
            window_defs: Vec::new(),
        }),
        order_by: Vec::new(),
        offset: None,
        fetch: None,
        for_json: None,
        for_xml: None,
        max_recursion: m.max_recursion,
        query_hints: Default::default(),
    }
}

fn read_source(sess: &mut Session, m: &MergeStmt) -> Result<Source, SqlError> {
    let table = match &m.source {
        TableFactor::Nested(inner) => (**inner).clone(),
        factor => TableRef { factor: factor.clone(), joins: Vec::new() },
    };
    let name = |factor: &TableFactor| match factor {
        TableFactor::Table { name, alias, .. } | TableFactor::TableFunction { name, alias, .. } =>
            alias.clone().unwrap_or_else(|| name.table_name().to_string()),
        TableFactor::Derived { alias, .. } | TableFactor::Values { alias, .. } | TableFactor::XmlNodes { alias, .. } => alias.clone(),
        TableFactor::Pivot { alias, .. } => alias.clone().unwrap_or_else(|| "__piv".into()),
        TableFactor::Unpivot { alias, .. } => alias.clone().unwrap_or_else(|| "__unpiv".into()),
        TableFactor::Nested(_) => String::new(),
    };
    let names: Vec<String> = table.relations().into_iter().map(name).collect();
    let select = |projection: Vec<SelectItem>| merge_select(m, projection, vec![table.clone()], None);
    let sel = select(vec![SelectItem::Wildcard]);
    // The star reads columns that the statement does not use.
    let bound = pockettsql_binder::BoundQuery { startup: None, ..bind_select(&sel, sess.conn(), sess)? };
    let mut qualifiers = Vec::with_capacity(bound.columns.len());
    for name in &names {
        let count = if names.len() == 1 { bound.columns.len() } else {
            let of_relation = SelectItem::QualifiedWildcard(ObjectName::from(vec![name.clone()]));
            bind_select(&select(vec![of_relation]), sess.conn(), sess)?.columns.len()
        };
        qualifiers.extend(std::iter::repeat_n(name, count));
    }
    let result = sess.run_bound_query_pub(&bound)?;
    let columns = result.columns.into_iter().zip(qualifiers).enumerate().map(|(i, (c, qualifier))| ScopeColumn {
        qualifier: Some(qualifier.clone()),
        physical_name: c.name.clone(),
        display_name: c.name,
        sql_type: c.sql_type,
        nullable: c.nullable,
        is_identity: c.is_identity,
        hidden: c.hidden,
        rowguid: false,
        computed_sql: Some(format!("{SOURCE_ROW}.s{i}")),
    }).collect();
    Ok(Source { columns, rows: result.rows })
}

fn query_rows(
    sess: &Session, sql: &str, params: &[SqlValue], types: &[&SqlType],
) -> Result<Vec<(i64, Vec<SqlValue>)>, SqlError> {
    let mut stmt = sess.conn().prepare(sql).map_err(|e| sess.map_err(e))?;
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter().map(sql_value_to_sqlite_param)))
        .map_err(|e| sess.map_err(e))?;
    let mut out = Vec::new();
    while let Some(r) = rows.next().map_err(|e| sess.map_err(e))? {
        let rowid: i64 = r.get(0).map_err(|e| sess.map_err(e))?;
        let values = types.iter().enumerate().map(|(i, ty)| {
            sqlite_value_to_sql_value(r.get_ref(i + 1).map_err(|e| sess.map_err(e))?, ty)
        }).collect::<Result<_, SqlError>>()?;
        out.push((rowid, values));
    }
    Ok(out)
}

fn query_target_rows(
    sess: &Session, sql: &str, params: &[SqlValue], tgt_meta: &TableMeta,
) -> Result<Vec<(i64, Vec<SqlValue>)>, SqlError> {
    query_rows(sess, sql, params, &tgt_meta.columns.iter().map(|c| &c.sql_type).collect::<Vec<_>>())
}

/// The rows that an expression of a clause sees, as common table expressions.
/// WHEN NOT MATCHED has no target row, and BY SOURCE has no source row. Their
/// columns are not in scope, so a plain name cannot be ambiguous.
fn visible_rows(
    target: &Target<'_>, tgt_vals: Option<&[SqlValue]>, source: &Source, src_vals: Option<&[SqlValue]>, params: &mut Vec<SqlValue>,
) -> (Vec<ScopeColumn>, String, String) {
    let (mut scope, mut ctes, mut from) = (Vec::new(), Vec::new(), Vec::new());
    if let Some(values) = src_vals {
        scope.extend(source.columns.iter().cloned());
        ctes.push(source.row_cte(values, params));
        from.push(SOURCE_ROW.to_owned());
    }
    if let Some(values) = tgt_vals {
        scope.extend(target.scope(true));
        ctes.push(target.row_cte(values, params));
        from.push(sqlite_ident(target.alias));
    }
    (scope, ctes.join(", "), from.join(", "))
}

fn eval_merge_condition(
    sess: &Session, cond: &Expr, target: &Target<'_>, tgt_vals: Option<&[SqlValue]>, source: &Source, src_vals: Option<&[SqlValue]>,
) -> Result<bool, SqlError> {
    let mut ctx = BindContext::new(sess.conn(), sess);
    let (scope, ctes, from) = visible_rows(target, tgt_vals, source, src_vals, &mut ctx.params);
    let b = lower_expr(cond, &mut ctx, &scope)?;
    let sql = format!("WITH {ctes} SELECT CASE WHEN ({}) THEN 1 ELSE 0 END FROM {from}", b.sql);
    let flag: i64 = sess.conn()
        .query_row(&sql, rusqlite::params_from_iter(ctx.params.iter().map(sql_value_to_sqlite_param)), |r| r.get(0))
        .map_err(|e| sess.map_err(e))?;
    Ok(flag != 0)
}

fn evaluate_merge_update(
    sess: &Session, target: &Target<'_>, old_vals: &[SqlValue], source: &Source, src_vals: Option<&[SqlValue]>, sets: &[(String, Expr)],
) -> Result<MergeAssignment, SqlError> {
    let tgt_meta = target.table;
    let mut ctx = BindContext::new(sess.conn(), sess);
    let (scope, ctes, from) = visible_rows(target, Some(old_vals), source, src_vals, &mut ctx.params);

    let mut eval_proj = Vec::with_capacity(sets.len());
    let mut target_col_indices = Vec::with_capacity(sets.len());
    for (col_name, expr) in sets {
        let cidx = tgt_meta
            .columns
            .iter()
            .position(|c| c.name.same_name(col_name))
            .ok_or_else(|| SqlError::invalid_column(col_name))?;
        let col = &tgt_meta.columns[cidx];
        if matches!(expr, Expr::Default) {
            eval_proj.push(column_default(col, tgt_meta, &mut ctx)?.unwrap_or_else(|| "NULL".into()));
            target_col_indices.push(cidx);
            continue;
        }
        let be = lower_in(Clause::Set, expr, &mut ctx, &scope)?;
        eval_proj.push(checked_assignment(be, &col.sql_type, col.code_page(), &tgt_meta.schema_name,
            &tgt_meta.table_name, &col.name, &mut ctx)?);
        target_col_indices.push(cidx);
    }

    let eval_sql = format!("WITH {ctes} SELECT {} FROM {from}", eval_proj.join(", "));
    evaluate_assignment(sess, tgt_meta, &eval_sql, &ctx.params, target_col_indices)
}

struct MergeAssignment {
    columns: Vec<usize>,
    values: Vec<SqlValue>,
}

enum MergeWrite {
    Existing { rowid: i64, old: Vec<SqlValue>, update: Option<MergeAssignment> },
    Insert(MergeAssignment),
}

fn evaluate_assignment(
    sess: &Session, target: &TableMeta, sql: &str, params: &[SqlValue], columns: Vec<usize>,
) -> Result<MergeAssignment, SqlError> {
    let mut stmt = sess.conn().prepare(sql).map_err(|e| sess.map_err(e))?;
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter().map(sql_value_to_sqlite_param)))
        .map_err(|e| sess.map_err(e))?;
    let row = rows.next().map_err(|e| sess.map_err(e))?
        .ok_or_else(|| SqlError::internal("MERGE assignment returned no row."))?;
    let mut values = Vec::with_capacity(columns.len());
    for (i, &index) in columns.iter().enumerate() {
        let raw = row.get_ref(i).map_err(|e| sess.map_err(e))?;
        values.push(sqlite_value_to_sql_value(raw, &target.columns[index].sql_type)?);
    }
    Ok(MergeAssignment { columns, values })
}

type Written = (TriggerEvent, Option<Vec<SqlValue>>, Option<Vec<SqlValue>>);

/// Apply the writes in the given order. The result has the order of `writes`.
fn apply_writes(
    sess: &mut Session, target: &TableMeta, writes: &mut [(MergeWrite, &[SqlValue])], order: &[usize], by_row: bool,
) -> Result<Vec<Written>, SqlError> {
    let key = target.storage_rowid()?;
    let mut written: Vec<Option<Written>> = writes.iter().map(|_| None).collect();
    let mut repeated = None;
    let mut stored = false;
    for &at in order {
        let result = (|| Ok(match &mut writes[at].0 {
            MergeWrite::Existing { rowid, old, update: Some(assignment) } => {
                let new = apply_merge_update(sess, target, *rowid, old, assignment, by_row)?;
                (TriggerEvent::Update, Some(old.clone()), Some(new))
            }
            MergeWrite::Existing { rowid, old, update: None } => {
                let changed = sess.conn().execute(
                    &format!("DELETE FROM {} WHERE {key} = ?1", sqlite_ident(&target.physical_name)),
                    [*rowid],
                ).map_err(|e| sess.map_err(e))?;
                if changed != 1 {
                    return Err(SqlError::internal("MERGE delete target changed during execution."));
                }
                (TriggerEvent::Delete, Some(old.clone()), None)
            }
            MergeWrite::Insert(assignment) => {
                let (_, new) = apply_merge_insert(sess, target, assignment, by_row)?;
                (TriggerEvent::Insert, None, Some(new))
            }
        }))();
        match result {
            Ok(row) => {
                stored |= row.0 != TriggerEvent::Delete;
                written[at] = Some(row);
            }
            // The rows after this one can still break a CHECK constraint.
            Err(error) if !by_row && is_repeated_key(&error) && !error.message.contains(" PRIMARY KEY ") => {
                repeated.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
    }
    if let Some(error) = repeated {
        return Err(error);
    }
    sess.check_deferred_foreign_keys(stored)?;
    written.into_iter().map(|row| row.ok_or_else(|| SqlError::internal("Missing row of a MERGE."))).collect()
}

/// The key that repeats after all writes.
fn repeated_after_merge(
    sess: &Session, target: &TableMeta, writes: &[(MergeWrite, &[SqlValue])],
) -> Result<Option<SqlError>, SqlError> {
    let fail = |e| sess.map_err(e);
    let width = target.columns.len();
    let capture = format!("__pql_after_{}", uuid::Uuid::new_v4().simple());
    let columns: String = (0..width).map(|i| format!(", c{i}")).collect();
    sess.conn().execute_batch(&format!("CREATE TEMP TABLE {capture}(rid INTEGER, live INTEGER{columns})")).map_err(fail)?;
    // The storage knows the defaults, so they are not known here.
    let mut known = vec![true; width];
    {
        let slots = vec!["?"; width + 2].join(", ");
        let mut insert = sess.conn().prepare(&format!("INSERT INTO temp.{capture} VALUES({slots})")).map_err(fail)?;
        for (write, _) in writes {
            let (rowid, old, set) = match write {
                MergeWrite::Existing { rowid, old, update } => (Some(*rowid), Some(old), update.as_ref()),
                MergeWrite::Insert(set) => (None, None, Some(set)),
            };
            let mut row = vec![rowid.map_or(rusqlite::types::Value::Null, rusqlite::types::Value::Integer),
                rusqlite::types::Value::Integer(i64::from(set.is_some()))];
            for (i, known) in known.iter_mut().enumerate() {
                let value = set.and_then(|set| set.columns.iter().rposition(|c| *c == i).map(|at| &set.values[at]))
                    .or_else(|| old.map(|old| &old[i]));
                *known &= value.is_some();
                row.push(value.map_or(rusqlite::types::Value::Null, sql_value_to_sqlite_param));
            }
            insert.execute(rusqlite::params_from_iter(row)).map_err(fail)?;
        }
    }
    let error = sess.repeated_after(target, |at| known[at].then(|| format!("a.c{at}")), &format!("temp.{capture} a WHERE a.live"),
        &format!("SELECT rid FROM temp.{capture} WHERE rid IS NOT NULL"));
    sess.conn().execute_batch(&format!("DROP TABLE temp.{capture}")).map_err(fail)?;
    Ok(error)
}

/// Delete first, then update the rows in an order that keeps the keys unique,
/// and insert last. None means that another order cannot help.
fn apply_in_order(
    sess: &mut Session, target: &TableMeta, writes: &mut [(MergeWrite, &[SqlValue])], by_row: bool,
) -> Option<Result<Vec<Written>, SqlError>> {
    let (mut deletes, mut updates, mut inserts) = (Vec::new(), std::collections::HashMap::new(), Vec::new());
    let mut changed = std::collections::BTreeSet::new();
    for (at, (write, _)) in writes.iter().enumerate() {
        match write {
            MergeWrite::Existing { update: None, .. } => deletes.push(at),
            MergeWrite::Existing { rowid, update: Some(set), .. } => {
                changed.extend(set.columns.iter().copied());
                updates.insert(*rowid, at);
            }
            MergeWrite::Insert(_) => inserts.push(at),
        }
    }
    let changed: Vec<usize> = changed.into_iter().collect();
    let names: Vec<String> = changed.iter().map(|&i| target.columns[i].name.clone()).collect();
    let mut parking = crate::session::Parking::default();
    let mut plan = || -> Result<Option<Vec<usize>>, SqlError> {
        let mut order = deletes.clone();
        if updates.is_empty() {
            order.extend(&inserts);
            return Ok((!deletes.is_empty()).then_some(order));
        }
        let capture = format!("__pql_rows_{}", uuid::Uuid::new_v4().simple());
        let columns: String = (0..changed.len()).map(|i| format!(", c{i}")).collect();
        let slots = vec!["?"; changed.len() + 1].join(", ");
        sess.conn().execute_batch(&format!("CREATE TEMP TABLE {capture}(rid INTEGER PRIMARY KEY{columns})")).map_err(|e| sess.map_err(e))?;
        {
            let mut insert = sess.conn().prepare(&format!("INSERT INTO temp.{capture} VALUES({slots})")).map_err(|e| sess.map_err(e))?;
            for (rowid, &at) in &updates {
                let MergeWrite::Existing { old, update: Some(set), .. } = &writes[at].0 else { continue };
                let mut row = vec![rusqlite::types::Value::Integer(*rowid)];
                row.extend(changed.iter().map(|i| {
                    let new = set.columns.iter().rposition(|c| c == i).map_or(&old[*i], |at| &set.values[at]);
                    sql_value_to_sqlite_param(new)
                }));
                insert.execute(rusqlite::params_from_iter(row)).map_err(|e| sess.map_err(e))?;
            }
        }
        let found = sess.unique_write_order(target, &names, &capture)?;
        sess.conn().execute_batch(&format!("DROP TABLE temp.{capture}")).map_err(|e| sess.map_err(e))?;
        let Some(found) = found else {
            if deletes.is_empty() && inserts.is_empty() {
                return Ok(None);
            }
            let mut rest: Vec<usize> = updates.values().copied().collect();
            rest.sort_unstable();
            order.extend(rest);
            order.extend(&inserts);
            return Ok(Some(order));
        };
        parking = sess.park_rows(target, &found)?;
        for row in &found.rows {
            let at = updates[row];
            if let (Some(place), MergeWrite::Existing { rowid, .. }) = (parking.moved.get(row), &mut writes[at].0) {
                *rowid = *place;
            }
            order.push(at);
        }
        order.extend(&inserts);
        Ok(Some(order))
    };
    match plan() {
        Ok(None) => None,
        Ok(Some(order)) => Some(apply_writes(sess, target, writes, &order, by_row)
            .and_then(|written| parking.finish(sess.conn(), target).map(|()| written))),
        Err(error) => Some(Err(error)),
    }
}

fn frees_keys(sess: &Session, m: &MergeStmt, target: &TableMeta) -> Result<bool, SqlError> {
    if !m.when_clauses.iter().any(|clause| matches!(clause, MergeWhen::NotMatchedByTarget { .. })) {
        return Ok(false);
    }
    let keys: Vec<String> = pockettsql_catalog::load_table_indexes(sess.conn(), target.object_id)?.into_iter()
        .filter(|index| index.is_unique).flat_map(|index| index.columns).collect();
    Ok(m.when_clauses.iter().any(|clause| match clause {
        MergeWhen::Matched { action, .. } | MergeWhen::NotMatchedBySource { action, .. } => match action {
            MergeMatchedAction::Delete => true,
            MergeMatchedAction::Update(sets) => sets.iter().any(|(name, _)| keys.iter().any(|key| key.same_name(name))),
        },
        MergeWhen::NotMatchedByTarget { .. } => false,
    }))
}

/// The error of a row that MERGE cannot write. `row` has all its columns.
fn merge_failure(
    sess: &Session, error: rusqlite::Error, (sql, params): (&str, &[rusqlite::types::Value]), target: &TableMeta, row: &[SqlValue], by_row: bool,
) -> SqlError {
    let slots: Vec<String> = (1..=row.len()).map(|i| format!("?{i}")).collect();
    let input = SingleInsertInput {
        object_id: target.object_id,
        columns: target.columns.iter().map(|c| (c.name.clone(), c.sql_type.clone())).collect(),
        sql: format!("SELECT {}", slots.join(", ")),
    };
    let values: Vec<_> = row.iter().map(sql_value_to_sqlite_param).collect();
    sess.write_failure(error, by_row.then_some((sql, params)), Some((&input, &values)))
}

fn apply_merge_update(
    sess: &Session, tgt_meta: &TableMeta, rowid: i64, old: &[SqlValue], assignment: &MergeAssignment, by_row: bool,
) -> Result<Vec<SqlValue>, SqlError> {
    let key = tgt_meta.storage_rowid()?;
    let MergeAssignment { columns: target_col_indices, values: new_col_vals } = assignment;
    let mut set_sqls = Vec::with_capacity(target_col_indices.len());
    let mut upd_params = Vec::with_capacity(target_col_indices.len() + 1);
    for (i, &cidx) in target_col_indices.iter().enumerate() {
        set_sqls.push(format!(
            "{} = ?{}",
            sqlite_ident(&tgt_meta.columns[cidx].name),
            i + 1
        ));
        upd_params.push(sql_value_to_sqlite_param(&new_col_vals[i]));
    }
    upd_params.push(rusqlite::types::Value::Integer(rowid));

    let upd_sql = format!(
        "UPDATE {} SET {} WHERE {key} = ?{}",
        sqlite_ident(&tgt_meta.physical_name),
        set_sqls.join(", "),
        upd_params.len()
    );
    let rowid: i64 = sess.conn()
        .query_row(&format!("{upd_sql} RETURNING {key}"), rusqlite::params_from_iter(upd_params.iter()), |r| r.get(0))
        .map_err(|e| {
            let mut row = old.to_vec();
            for (&index, value) in target_col_indices.iter().zip(new_col_vals) {
                row[index] = value.clone();
            }
            merge_failure(sess, e, (&upd_sql, &upd_params), tgt_meta, &row, by_row)
        })?;

    // Read back updated row (captures ROWVERSION / triggers too)
    let read_sql = format!(
        "SELECT {key}, {} FROM {} WHERE {key} = ?1",
        sess.cold().merge_images.join(", "),
        sqlite_ident(&tgt_meta.physical_name)
    );
    let read = query_target_rows(sess, &read_sql, &[SqlValue::BigInt(rowid)], tgt_meta)?;
    read.into_iter().next().map(|(_, v)| v)
        .ok_or_else(|| SqlError::internal("MERGE update target disappeared."))
}

fn evaluate_merge_insert(
    sess: &mut Session,
    tgt_meta: &TableMeta,
    source: &Source,
    src_vals: &[SqlValue],
    columns: &[String],
    values: &[Expr],
) -> Result<MergeAssignment, SqlError> {
    let mut target_cols: Vec<_> = if columns.is_empty() {
        tgt_meta
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.is_identity && !c.is_computed && c.sql_type != SqlType::RowVersion)
            .map(|(i, _)| i)
            .collect()
    } else {
        let mut out = Vec::with_capacity(columns.len());
        for cname in columns {
            let found = tgt_meta
                .columns
                .iter()
                .position(|c| c.name.same_name(cname))
                .ok_or_else(|| SqlError::invalid_column(cname))?;
            out.push(found);
        }
        out
    };

    if target_cols.len() != values.len() {
        return Err(SqlError::new(213, 16, 1, "Column name or number of supplied values does not match table definition."));
    }

    let mut ctx = BindContext::new(sess.conn(), sess);
    ctx.bind_single_row();
    ctx.store_rows();
    let src_cte = source.row_cte(src_vals, &mut ctx.params);
    let mut eval_proj = Vec::with_capacity(values.len());
    for (v, &index) in values.iter().zip(&target_cols) {
        let col = &tgt_meta.columns[index];
        if col.sql_type == SqlType::RowVersion && matches!(v, Expr::Default) {
            eval_proj.push("zeroblob(8)".into());
            continue;
        }
        if matches!(v, Expr::Default) {
            eval_proj.push(column_default(col, tgt_meta, &mut ctx)?.unwrap_or_else(|| "NULL".into()));
            continue;
        }
        let be = lower_in(Clause::Values, v, &mut ctx, &source.columns)?;
        // The server converts constants before it reads a row.
        let nullable = be.nullable && !matches!(v, Expr::Null);
        let value = checked_assignment(be, &col.sql_type, col.code_page(), &tgt_meta.schema_name,
            &tgt_meta.table_name, &col.name, &mut ctx)?;
        eval_proj.push(required_value(value, nullable, col, tgt_meta, &ctx));
    }

    // The storage knows the other defaults.
    for (index, col) in tgt_meta.columns.iter().enumerate() {
        if col.default_expr.as_ref().is_some_and(|d| d.starts_with("NEXT VALUE FOR ")) && !target_cols.contains(&index)
            && let Some(sql) = column_default(col, tgt_meta, &mut ctx)?
        {
            eval_proj.push(sql);
            target_cols.push(index);
        }
    }

    let eval_sql = format!(
        "WITH {src_cte} SELECT {} FROM {}",
        eval_proj.join(", "),
        SOURCE_ROW
    );
    evaluate_assignment(sess, tgt_meta, &eval_sql, &ctx.params, target_cols)
}

fn apply_merge_insert(
    sess: &mut Session, tgt_meta: &TableMeta, assignment: &mut MergeAssignment, by_row: bool,
) -> Result<(i64, Vec<SqlValue>), SqlError> {
    let key = tgt_meta.storage_rowid()?;
    // A second try keeps the identity value of the first one.
    if let Some(id) = tgt_meta.custom_identity()
        && let Some(index) = tgt_meta.columns.iter().position(|c| c.is_identity)
        && !assignment.columns.contains(&index)
    {
        let value = sess.identity_range(tgt_meta.object_id, id)?.at(0)?;
        assignment.columns.push(index);
        assignment.values.push(SqlValue::BigInt(value));
    }
    let MergeAssignment { columns: target_cols, values: ins_vals } = assignment;
    let col_names: Vec<String> = target_cols.iter().map(|&i| sqlite_ident(&tgt_meta.columns[i].name)).collect();
    let placeholders: Vec<String> = (1..=col_names.len()).map(|i| format!("?{i}")).collect();
    let ins_sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        sqlite_ident(&tgt_meta.physical_name),
        col_names.join(", "),
        placeholders.join(", ")
    );
    let ins_params: Vec<rusqlite::types::Value> =
        ins_vals.iter().map(sql_value_to_sqlite_param).collect();
    sess.conn()
        .execute(&ins_sql, rusqlite::params_from_iter(ins_params.iter()))
        .map_err(|e| {
            let row: Vec<_> = (0..tgt_meta.columns.len())
                .map(|i| target_cols.iter().position(|&c| c == i).map_or(SqlValue::Null, |at| ins_vals[at].clone())).collect();
            merge_failure(sess, e, (&ins_sql, &ins_params), tgt_meta, &row, by_row)
        })?;
    let rowid = sess.conn().last_insert_rowid();

    let read_sql = format!(
        "SELECT {key}, {} FROM {} WHERE {key} = ?1",
        sess.cold().merge_images.join(", "),
        sqlite_ident(&tgt_meta.physical_name)
    );
    let read = query_target_rows(sess, &read_sql, &[SqlValue::BigInt(rowid)], tgt_meta)?;
    let inserted = read.into_iter().next().ok_or_else(|| SqlError::internal("MERGE insert target disappeared."))?;
    if let Some(pos) = tgt_meta.columns.iter().position(|c| c.is_identity) {
        let identity = inserted.1[pos].as_i64()?.ok_or_else(|| SqlError::internal("Missing MERGE identity."))?;
        sess.set_last_identity(identity);
    }
    Ok(inserted)
}
