//! Syntactic table references for pre-bind checks. Catalog expansion of
//! synonyms, views and functions still belongs to the binder.
use std::borrow::Cow;

use crate::ast::*;
use pockettsql_types::SqlType;

/// One query of a statement, for the locks on the rows that it reads.
#[derive(Debug)]
pub struct ReadQuery<'a> {
    /// The common table expressions that the query can name.
    pub ctes: Vec<&'a Cte>,
    pub from: Cow<'a, [TableRef]>,
    pub filter: Option<&'a Expr>,
    /// Only when it limits the rows of the tables and not of groups.
    pub top: Option<&'a TopClause>,
    pub order_by: &'a [OrderByExpr],
    /// The table that the statement writes, with its alias.
    pub target: Option<(&'a ObjectName, Option<&'a str>)>,
}

#[derive(Default)]
pub(crate) struct Relations<'a> {
    names: Vec<&'a ObjectName>,
    ctes: Vec<&'a Cte>,
    queries: Vec<ReadQuery<'a>>,
    /// The uses of NEXT VALUE FOR, each with the error of its place.
    pub(crate) sequences: Vec<(&'a ObjectName, Option<&'a WindowSpec>, Option<i32>)>,
    place: Option<i32>,
    reads: Reads<'a>,
    scope: Option<usize>,
    /// The query that is being read has a FROM clause.
    has_source: bool,
    /// For each call, whether it stands in a query with a FROM clause.
    beside_table: Vec<bool>,
}

/// What a statement reads, for the check of its permissions.
#[derive(Default, Debug)]
pub struct Reads<'a> {
    pub scopes: Vec<ReadScope<'a>>,
    /// Functions that the statement calls by a name with a schema, and
    /// whether they are the source of rows.
    pub calls: Vec<(&'a ObjectName, bool)>,
    /// Each `*` of a SELECT list, and whether it has a table.
    pub wildcards: Vec<bool>,
    /// The types of the database that CAST and CONVERT name.
    pub types: Vec<&'a SqlType>,
    /// Sequences referenced by NEXT VALUE FOR.
    pub sequences: Vec<&'a ObjectName>,
}

/// The tables of one query and the columns that it names. A name that none of
/// them has can belong to a query around it.
#[derive(Default, Debug)]
pub struct ReadScope<'a> {
    pub parent: Option<usize>,
    pub tables: Vec<ReadTable<'a>>,
    pub columns: Vec<Vec<&'a str>>,
    /// Every column of all tables, or of the one with this name.
    pub stars: Vec<Option<&'a str>>,
}

#[derive(Debug)]
pub struct ReadTable<'a> {
    pub name: &'a ObjectName,
    pub alias: Option<&'a str>,
    /// The statement writes it, and reads it only where it names a column.
    pub written: bool,
}

impl Expr {
    /// Whether the expression contains a query.
    pub fn has_query(&self) -> bool {
        let mut r = Relations::default();
        r.enter(|r| r.expr(self));
        r.reads.scopes.len() > 1
    }

    /// The parts of each column name in the expression.
    pub fn columns(&self) -> Vec<Vec<&str>> {
        let mut r = Relations::default();
        r.enter(|r| r.expr(self));
        r.reads.scopes.iter().flat_map(|scope| &scope.columns).cloned().collect()
    }
}

impl SelectStmt {
    pub fn table_references(&self) -> Vec<&ObjectName> {
        let mut r = Relations::default();
        r.select(self);
        r.names
    }

    /// This query and the queries in it.
    pub fn read_queries(&self) -> Vec<ReadQuery<'_>> {
        let mut r = Relations::default();
        r.select(self);
        r.queries
    }
}

impl Stmt {
    /// The queries of this statement, without the statements that it contains.
    pub fn read_queries(&self) -> Vec<ReadQuery<'_>> {
        Relations::of(self).queries
    }

    /// What this statement reads, without the statements that it contains.
    pub fn reads(&self) -> Reads<'_> {
        Relations::of(self).reads
    }

    /// What a view or function reads, one entry for each of its statements.
    pub fn module_reads(&self) -> Vec<Reads<'_>> {
        fn collect<'a>(list: &'a StmtList, out: &mut Vec<Reads<'a>>) {
            for stmt in list.iter() {
                out.push(stmt.reads());
                match stmt {
                    Stmt::If { then_branch, else_branch, .. } => {
                        collect(then_branch, out);
                        if let Some(list) = else_branch {
                            collect(list, out);
                        }
                    }
                    Stmt::While { body, .. } | Stmt::BeginEnd(body) => collect(body, out),
                    _ => {}
                }
            }
        }
        let query = |q| {
            let mut r = Relations::default();
            r.select(q);
            vec![r.reads]
        };
        match self {
            Stmt::CreateView(view) => query(&view.query),
            Stmt::CreateFunction(function) => match &function.kind {
                FunctionKind::InlineTable { query: q } => query(q),
                FunctionKind::Scalar { body, .. } | FunctionKind::MultiStatementTable { body, .. } => {
                    let mut out = Vec::new();
                    collect(body, &mut out);
                    out
                }
            },
            _ => Vec::new(),
        }
    }

    pub fn query_table_references(&self) -> Vec<&ObjectName> {
        let mut r = Relations::default();
        r.statement(self);
        r.names
    }
}

impl<'a> Relations<'a> {
    /// What a statement names, without the statements that it contains.
    pub(crate) fn of(stmt: &'a Stmt) -> Self {
        let mut r = Relations::default();
        match stmt {
            Stmt::Print(e) | Stmt::Return(Some(e)) | Stmt::SetVar { value: e, .. }
            | Stmt::If { condition: e, .. } | Stmt::While { condition: e, .. } => r.expr(e),
            Stmt::Declare(items) => r.exprs(items.iter().filter_map(|d| d.init.as_ref())),
            Stmt::DeclareCursor { cursor, .. } => r.select(&cursor.query),
            Stmt::SelectAssign(q) => {
                r.with(&q.ctes);
                r.has_source = !q.from.is_empty();
                r.reads_rows(&q.from, q.where_clause.as_ref(), q.top.as_ref().filter(|_| q.group_by.is_empty() && !q.distinct), &q.order_by);
                r.enter(|r| {
                    r.top(&q.top);
                    r.exprs(q.assignments.iter().map(|(_, e)| e));
                    r.sources(&q.from);
                    r.clause(q.where_clause.iter().chain(&q.group_by)
                        .chain(q.group_by_sets.iter().flatten().flatten()).chain(&q.having));
                    r.order(&q.order_by);
                    r.clause(q.offset.iter().chain(&q.fetch));
                });
            }
            Stmt::Insert(_) => r.statement(stmt),
            _ => r.enter(|r| r.statement(stmt)),
        }
        r
    }

    pub(crate) fn names(&self) -> &[&'a ObjectName] {
        &self.names
    }

    /// The name of each call, whether it is a source of rows, and whether its
    /// query has a FROM clause.
    pub(crate) fn functions(&self) -> impl Iterator<Item = (&'a ObjectName, bool, bool)> {
        self.reads.calls.iter().zip(&self.beside_table).map(|((name, in_from), beside)| (*name, *in_from, *beside))
    }

    /// The outermost place decides the error.
    pub(crate) fn within(&mut self, error: i32, read: impl FnOnce(&mut Self)) {
        let outer = self.place;
        self.place = outer.or(Some(error));
        read(self);
        self.place = outer;
    }

    /// Read the clauses of one query. Return its scope.
    fn enter(&mut self, read: impl FnOnce(&mut Self)) {
        let outer = self.scope;
        self.reads.scopes.push(ReadScope { parent: outer, ..ReadScope::default() });
        self.scope = Some(self.reads.scopes.len() - 1);
        read(self);
        self.scope = outer;
    }

    fn scope(&mut self) -> Option<&mut ReadScope<'a>> {
        self.scope.map(|i| &mut self.reads.scopes[i])
    }

    fn reads_table(&mut self, name: &'a ObjectName, alias: Option<&'a str>, written: bool) {
        let cte = name.parts.len() == 1 && self.ctes.iter().any(|c| c.name.eq_ignore_ascii_case(name.table_name()));
        if !cte && let Some(scope) = self.scope() {
            scope.tables.push(ReadTable { name, alias, written });
        }
    }

    fn reads_rows(
        &mut self, from: impl Into<Cow<'a, [TableRef]>>, filter: Option<&'a Expr>, top: Option<&'a TopClause>, order_by: &'a [OrderByExpr],
    ) {
        let from = from.into();
        if !from.is_empty() {
            self.queries.push(ReadQuery { ctes: self.ctes.clone(), from, filter, top, order_by, target: None });
        }
    }

    fn star(&mut self, table: Option<&'a str>) {
        if let Some(scope) = self.scope() {
            scope.stars.push(table);
        }
    }

    fn target_type(&mut self, ty: &'a SqlType) {
        if matches!(ty, SqlType::UserDefined(_)) {
            self.reads.types.push(ty);
        }
    }
    fn column(&mut self, parts: Vec<&'a str>) {
        if let Some(scope) = self.scope() {
            scope.columns.push(parts);
        }
    }

    pub(crate) fn statement(&mut self, stmt: &'a Stmt) {
        let r = self;
        r.has_source = matches!(stmt, Stmt::Update(_) | Stmt::Delete(_) | Stmt::Merge(_));
        match stmt {
            Stmt::Select(q) => r.select(q),
            Stmt::Insert(i) => {
                if let Some(written) = &i.written {
                    r.statement(&written.stmt);
                }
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
                r.reads_rows(&u.from, u.where_clause.as_ref(), None, &[]);
                r.writes_first(&u.target, u.alias.as_deref(), &u.from);
                r.target(&u.target, &u.from, u.alias.as_deref());
                r.top(&u.top);
                r.output(&u.output);
                r.exprs(u.assignments.iter().map(|(_, e)| e));
                r.exprs(u.var_assignments.iter().map(|v| &v.value));
                r.clause(&u.where_clause);
            }
            Stmt::Delete(d) => {
                r.with(&d.ctes);
                r.reads_rows(&d.from, d.where_clause.as_ref(), None, &[]);
                r.writes_first(&d.target, d.alias.as_deref(), &d.from);
                r.target(&d.target, &d.from, d.alias.as_deref());
                r.top(&d.top);
                r.output(&d.output);
                r.clause(&d.where_clause);
            }
            Stmt::Merge(m) => {
                r.with(&m.ctes);
                r.reads_rows(vec![TableRef { factor: m.source.clone(), joins: Vec::new() }], None, None, &[]);
                r.table(&m.target);
                r.reads_table(&m.target, m.target_alias.as_deref(), true);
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
    }

    /// The query of an UPDATE or DELETE with a FROM clause has a target.
    fn writes_first(&mut self, target: &'a ObjectName, alias: Option<&'a str>, from: &[TableRef]) {
        if !from.is_empty() && let Some(query) = self.queries.last_mut() {
            query.target = Some((target, alias));
        }
    }

    fn table(&mut self, n: &'a ObjectName) {
        if n.parts.len() != 1
            || !self
                .ctes
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(n.table_name()))
        {
            self.names.push(n);
        }
    }
    fn target(&mut self, n: &'a ObjectName, from: &'a [TableRef], own: Option<&'a str>) {
        let alias = n.parts.len()==1 && from.iter().flat_map(TableRef::relations).any(|f| matches!(f,TableFactor::Table{alias:Some(a),..} if a.eq_ignore_ascii_case(n.table_name())));
        if !alias {
            self.table(n);
            self.reads_table(n, own, true);
        }
        self.sources(from);
    }
    fn with(&mut self, ctes: &'a [Cte]) {
        for cte in ctes {
            self.ctes.push(cte);
            self.within(11719, |r| r.select(&cte.query));
        }
    }
    pub(crate) fn select(&mut self, q: &'a SelectStmt) {
        let depth = self.ctes.len();
        self.with(&q.ctes);
        let first = self.reads.scopes.len();
        let own = self.queries.len();
        self.set(&q.body);
        if matches!(&q.body, SetExpr::Query(spec) if !spec.from.is_empty()) {
            self.queries[own].order_by = &q.order_by;
        }
        // The order of a single query sees its tables.
        let source = self.has_source;
        self.has_source |= matches!(&q.body, SetExpr::Query(spec) if !spec.from.is_empty());
        let outer = self.scope;
        if self.reads.scopes.len() > first {
            self.scope = Some(first);
        }
        self.order(&q.order_by);
        self.scope = outer;
        self.has_source = source;
        self.clause(q.offset.iter().chain(&q.fetch));
        self.ctes.truncate(depth);
    }
    fn set(&mut self, set: &'a SetExpr) {
        match set {
            SetExpr::Query(q) => self.enter(|r| r.query(q)),
            SetExpr::SetOp { left, right, .. } => {
                self.set(left);
                self.set(right);
            }
            SetExpr::Parenthesized(q) => self.select(q),
        }
    }
    fn query(&mut self, q: &'a QuerySpec) {
        let outer = std::mem::replace(&mut self.has_source, !q.from.is_empty());
        self.reads_rows(&q.from, q.where_clause.as_ref(),
            q.top.as_ref().filter(|_| !q.distinct && q.group_by.is_empty() && q.having.is_none()), &[]);
        self.top(&q.top);
        self.items(&q.projection);
        self.sources(&q.from);
        self.clause(q.where_clause.iter().chain(&q.group_by)
            .chain(q.group_by_sets.iter().flatten().flatten()).chain(&q.having));
        for w in &q.window_defs {
            self.window(&w.spec);
        }
        self.has_source = outer;
    }
    fn top(&mut self, top: &'a Option<TopClause>) {
        if let Some(t) = top {
            self.within(11720, |r| r.expr(&t.expr));
        }
    }
    fn output(&mut self, output: &'a Option<OutputClause>) {
        if let Some(o) = output {
            if let Some((name, _)) = &o.into_table {
                self.names.push(name);
            }
            self.within(11720, |r| r.items(&o.items));
            self.within(11720, |r| r.items(&o.client));
        }
    }
    fn items(&mut self, items: &'a [SelectItem]) {
        for item in items {
            match item {
                SelectItem::Expr { expr, .. } => self.expr(expr),
                SelectItem::Wildcard => {
                    self.reads.wildcards.push(false);
                    self.star(None);
                }
                SelectItem::QualifiedWildcard(name) => {
                    self.reads.wildcards.push(true);
                    self.star(Some(name.table_name()));
                }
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
            self.clause(&j.on);
        }
    }
    fn factor(&mut self, f: &'a TableFactor) {
        match f {
            TableFactor::Nested(inner) => self.source(inner),
            TableFactor::Table {
                name,
                system_time,
                tablesample,
                alias,
                ..
            } => {
                self.table(name);
                self.reads_table(name, alias.as_deref(), false);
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
            TableFactor::Derived { query, .. } => self.within(11719, |r| r.select(query)),
            TableFactor::Values { rows, .. } => self.within(11719, |r| r.exprs(rows.iter().flatten())),
            TableFactor::TableFunction { name, args, .. } => {
                self.reads.calls.push((name, true));
                self.beside_table.push(self.has_source);
                self.exprs(args);
            }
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
        self.clause(&w.partition_by);
        self.order(&w.order_by);
    }
    fn order(&mut self, o: &'a [OrderByExpr]) {
        self.clause(o.iter().map(|i| &i.expr));
    }
    fn clause(&mut self, items: impl IntoIterator<Item = &'a Expr>) {
        self.within(11720, |r| r.exprs(items));
    }
    pub(crate) fn exprs(&mut self, items: impl IntoIterator<Item = &'a Expr>) {
        for e in items {
            self.expr(e);
        }
    }
    pub(crate) fn expr(&mut self, e: &'a Expr) {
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
            | DollarAction
            | CurrentOf { .. }
            | Default => {}
            Ident(name) | QuotedIdent(name) => self.column(vec![name]),
            CompoundIdent(parts) => self.column(parts.iter().map(|p| p.as_str()).collect()),
            NextValueFor { name, over } => {
                self.sequences.push((name, over.as_ref(), self.place));
                self.reads.sequences.push(name);
                if let Some(w) = over {
                    self.window(w);
                }
            }
            Unary { expr, .. } | IsNull { expr, .. } | Collate { expr, .. } => self.expr(expr),
            Cast { expr, sql_type, .. } => {
                self.target_type(sql_type);
                self.expr(expr);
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
                self.within(11719, |r| r.select(subquery));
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
            Exists { subquery, .. } | Subquery(subquery) => self.within(11719, |r| r.select(subquery)),
            Case {
                operand,
                when_clauses,
                else_clause,
            } => {
                self.within(11741, |r| {
                    r.exprs(operand.as_deref());
                    for (a, b) in when_clauses {
                        r.exprs([a, b]);
                    }
                    r.exprs(else_clause.as_deref());
                });
            }
            Convert { expr, sql_type, style, .. } => {
                self.target_type(sql_type);
                self.expr(expr);
                self.exprs(style.as_deref());
            }
            FunctionCall {
                name,
                args,
                within_group,
                over,
                ..
            } => {
                let outer = self.place;
                self.place = outer.or_else(|| crate::sequence_use::call_error(name.table_name(), over.is_some()));
                if name.parts.len() > 1 {
                    self.reads.calls.push((name, false));
                    self.beside_table.push(self.has_source);
                }
                for arg in args {
                    match arg {
                        FunctionArg::Expr(e) => self.expr(e),
                        FunctionArg::Star => self.star(None),
                    }
                }
                self.place = outer;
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
