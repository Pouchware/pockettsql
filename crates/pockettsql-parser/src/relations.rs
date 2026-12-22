//! Syntactic table references for pre-bind checks. Catalog expansion of
//! synonyms, views and functions still belongs to the binder.
use crate::ast::*;

#[derive(Default)]
struct Relations<'a> {
    names: Vec<&'a ObjectName>,
    ctes: Vec<&'a str>,
}

impl SelectStmt {
    pub fn table_references(&self) -> Vec<&ObjectName> {
        let mut r = Relations::default();
        r.select(self);
        r.names
    }
}

impl Stmt {
    pub fn query_table_references(&self) -> Vec<&ObjectName> {
        let mut r = Relations::default();
        match self {
            Stmt::Select(q) => r.select(q),
            Stmt::Insert(i) => {
                r.names.push(&i.table);
                r.top(&i.top);
                r.output(&i.output);
                match &i.source {
                    InsertSource::Values(rows) => r.exprs(rows.iter().flatten()),
                    InsertSource::Select(q) => r.select(q),
                    InsertSource::Exec(_) | InsertSource::DefaultValues => {}
                }
            }
            Stmt::Update(u) => {
                r.with(&u.ctes);
                r.target(&u.target, &u.from);
                r.top(&u.top);
                r.output(&u.output);
                r.exprs(u.assignments.iter().map(|(_, e)| e));
                r.exprs(u.var_assignments.iter().map(|v| &v.value));
                r.exprs(&u.where_clause);
            }
            Stmt::Delete(d) => {
                r.with(&d.ctes);
                r.target(&d.target, &d.from);
                r.top(&d.top);
                r.output(&d.output);
                r.exprs(&d.where_clause);
            }
            Stmt::Merge(m) => {
                r.with(&m.ctes);
                r.table(&m.target);
                r.top(&m.top);
                r.factor(&m.source);
                r.expr(&m.on);
                r.output(&m.output);
                for clause in &m.when_clauses {
                    match clause {
                        MergeWhen::Matched { condition, action }
                        | MergeWhen::NotMatchedBySource { condition, action } => {
                            r.exprs(condition);
                            if let MergeMatchedAction::Update(items) = action {
                                r.exprs(items.iter().map(|(_, e)| e));
                            }
                        }
                        MergeWhen::NotMatchedByTarget {
                            condition, values, ..
                        } => {
                            r.exprs(condition);
                            r.exprs(values);
                        }
                    }
                }
            }
            _ => {}
        }
        r.names
    }
}

impl<'a> Relations<'a> {
    fn table(&mut self, n: &'a ObjectName) {
        if n.parts.len() != 1
            || !self
                .ctes
                .iter()
                .any(|c| c.eq_ignore_ascii_case(n.table_name()))
        {
            self.names.push(n);
        }
    }
    fn target(&mut self, n: &'a ObjectName, from: &'a [TableRef]) {
        let alias = n.parts.len()==1 && from.iter().flat_map(TableRef::relations).any(|f| matches!(f,TableFactor::Table{alias:Some(a),..} if a.eq_ignore_ascii_case(n.table_name())));
        if !alias {
            self.table(n);
        }
        self.sources(from);
    }
    fn with(&mut self, ctes: &'a [Cte]) {
        for cte in ctes {
            self.ctes.push(&cte.name);
            self.select(&cte.query);
        }
    }
    fn select(&mut self, q: &'a SelectStmt) {
        let depth = self.ctes.len();
        self.with(&q.ctes);
        self.set(&q.body);
        self.order(&q.order_by);
        self.exprs(&q.offset);
        self.exprs(&q.fetch);
        self.ctes.truncate(depth);
    }
    fn set(&mut self, set: &'a SetExpr) {
        match set {
            SetExpr::Query(q) => {
                self.top(&q.top);
                self.items(&q.projection);
                self.sources(&q.from);
                self.exprs(&q.where_clause);
                self.exprs(&q.group_by);
                self.exprs(q.group_by_sets.iter().flatten().flatten());
                self.exprs(&q.having);
                for w in &q.window_defs {
                    self.window(&w.spec);
                }
            }
            SetExpr::SetOp { left, right, .. } => {
                self.set(left);
                self.set(right);
            }
            SetExpr::Parenthesized(q) => self.select(q),
        }
    }
    fn top(&mut self, top: &'a Option<TopClause>) {
        if let Some(t) = top {
            self.expr(&t.expr);
        }
    }
    fn output(&mut self, output: &'a Option<OutputClause>) {
        if let Some(o) = output {
            if let Some((name, _)) = &o.into_table {
                self.names.push(name);
            }
            self.items(&o.items);
        }
    }
    fn items(&mut self, items: &'a [SelectItem]) {
        for item in items {
            if let SelectItem::Expr { expr, .. } = item {
                self.expr(expr);
            }
        }
    }
    fn sources(&mut self, from: &'a [TableRef]) {
        for t in from {
            self.source(t);
        }
    }
    fn source(&mut self, t: &'a TableRef) {
        self.factor(&t.factor);
        for j in &t.joins {
            self.factor(&j.right);
            self.exprs(&j.on);
        }
    }
    fn factor(&mut self, f: &'a TableFactor) {
        match f {
            TableFactor::Nested(inner) => self.source(inner),
            TableFactor::Table {
                name,
                system_time,
                tablesample,
                ..
            } => {
                self.table(name);
                use SystemTimeClause::*;
                match system_time {
                    Some(AsOf(e)) => self.expr(e),
                    Some(FromTo(a, b) | Between(a, b) | ContainedIn(a, b)) => self.exprs([a, b]),
                    Some(All) | None => {}
                }
                if let Some(t) = tablesample {
                    self.expr(&t.expr);
                    self.exprs(&t.repeatable);
                }
            }
            TableFactor::Derived { query, .. } => self.select(query),
            TableFactor::Values { rows, .. } => self.exprs(rows.iter().flatten()),
            TableFactor::TableFunction { args, .. } => self.exprs(args),
            TableFactor::XmlNodes { source, xpath, .. } => self.exprs([source, xpath]),
            TableFactor::Pivot {
                source, agg_col, ..
            } => {
                self.factor(source);
                self.expr(agg_col);
            }
            TableFactor::Unpivot { source, .. } => self.factor(source),
        }
    }
    fn window(&mut self, w: &'a WindowSpec) {
        self.exprs(&w.partition_by);
        self.order(&w.order_by);
    }
    fn order(&mut self, o: &'a [OrderByExpr]) {
        self.exprs(o.iter().map(|i| &i.expr));
    }
    fn exprs(&mut self, items: impl IntoIterator<Item = &'a Expr>) {
        for e in items {
            self.expr(e);
        }
    }
    fn expr(&mut self, e: &'a Expr) {
        use Expr::*;
        match e {
            Null
            | Bool(_)
            | Int(_)
            | Float(_)
            | Money(_)
            | String { .. }
            | Binary(_)
            | Var(_)
            | SysVar(_)
            | Ident(_)
            | QuotedIdent(_)
            | CompoundIdent(_)
            | DollarAction
            | Default
            | NextValueFor(_) => {}
            Unary { expr, .. } | IsNull { expr, .. } | Cast { expr, .. } | Collate { expr, .. } => {
                self.expr(expr)
            }
            BinaryOp { left, right, .. }
            | IsDistinctFrom { left, right, .. }
            | JsonObjectAgg {
                key: left,
                value: right,
                ..
            }
            | AtTimeZone {
                expr: left,
                tz: right,
            } => {
                self.expr(left);
                self.expr(right);
            }
            JsonObject { pairs, .. } => {
                for (k, v) in pairs {
                    self.exprs([k, v]);
                }
            }
            JsonArray { items, .. } | StaticMethodCall { args: items, .. } => self.exprs(items),
            JsonArrayAgg {
                value, order_by, ..
            } => {
                self.expr(value);
                self.order(order_by);
            }
            InList { expr, list, .. }
            | MethodCall {
                target: expr,
                args: list,
                ..
            } => {
                self.expr(expr);
                self.exprs(list);
            }
            InSubquery { expr, subquery, .. }
            | QuantifiedCompare {
                left: expr,
                subquery,
                ..
            } => {
                self.expr(expr);
                self.select(subquery);
            }
            Between {
                expr, low, high, ..
            } => {
                self.expr(expr);
                self.expr(low);
                self.expr(high);
            }
            Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                self.expr(expr);
                self.expr(pattern);
                self.exprs(escape.as_deref());
            }
            Exists { subquery, .. } | Subquery(subquery) => self.select(subquery),
            Case {
                operand,
                when_clauses,
                else_clause,
            } => {
                self.exprs(operand.as_deref());
                for (a, b) in when_clauses {
                    self.exprs([a, b]);
                }
                self.exprs(else_clause.as_deref());
            }
            Convert { expr, style, .. } => {
                self.expr(expr);
                self.exprs(style.as_deref());
            }
            FunctionCall {
                args,
                within_group,
                over,
                ..
            } => {
                for arg in args {
                    if let FunctionArg::Expr(e) = arg {
                        self.expr(e);
                    }
                }
                if let Some(order) = within_group {
                    self.order(order);
                }
                if let Some(w) = over {
                    self.window(w);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    fn names(sql: &str) -> Vec<String> {
        crate::parse_batch(sql).unwrap().statements[0]
            .query_table_references()
            .into_iter()
            .map(|n| n.display())
            .collect()
    }

    #[test]
    fn cte_names_hide_only_unqualified_references() {
        assert_eq!(
            names(
                "WITH t AS (SELECT k FROM dbo.t), u AS (SELECT k FROM T) SELECT k FROM u UNION ALL SELECT k FROM archive.t"
            ),
            ["dbo.t", "archive.t"]
        );
    }

    #[test]
    fn nested_sources_include_join_predicates_and_windows() {
        let mut refs = names(
            "SELECT ROW_NUMBER() OVER (ORDER BY (SELECT MAX(k) FROM ranks)) FROM a JOIN b ON b.k=a.k AND EXISTS (SELECT 1 FROM z) WHERE a.k IN (SELECT k FROM (SELECT k FROM items) i)",
        );
        refs.sort();
        assert_eq!(refs, ["a", "b", "items", "ranks", "z"]);
    }

    #[test]
    fn dml_includes_sources_and_output_without_treating_alias_as_table() {
        let mut refs = names(
            "UPDATE t SET v=(SELECT MAX(v) FROM prices) OUTPUT inserted.v INTO auditlog FROM dbo.stock t JOIN supplier s ON t.id=s.id",
        );
        refs.sort();
        assert_eq!(refs, ["auditlog", "dbo.stock", "prices", "supplier"]);
        assert_eq!(names("INSERT dst SELECT k FROM src"), ["dst", "src"]);
    }
}
