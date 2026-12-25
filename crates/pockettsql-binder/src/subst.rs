use pockettsql_types::collation::Name;
use std::collections::HashMap;

use pockettsql_parser::{
    Cte, Expr, FunctionArg, Join, ObjectName, OrderByExpr, QuerySpec, SelectItem, SelectStmt, SetExpr,
    TableFactor, TableRef, TopClause, WindowSpec,
};

/// Ends the name that a table of a function body gets. No user writes it.
const RENAMED: char = '\u{e000}';

/// The parser cannot make these functions. They hold what stands for a
/// parameter in an aggregate, whose columns do not count as columns of the
/// aggregate. With the second one, the aggregate has no column of its own.
pub const PARAMETER: &str = "{parameter}";
pub const ONLY_PARAMETER: &str = "{only parameter}";

/// The value that stands for a parameter in an aggregate.
pub fn parameter_value<'a>(name: &ObjectName, args: &'a [FunctionArg]) -> Option<(&'a Expr, bool)> {
    match (&name.parts[..], args) {
        ([name], [FunctionArg::Expr(value)]) if name == PARAMETER => Some((value, false)),
        ([name], [FunctionArg::Expr(value)]) if name == ONLY_PARAMETER => Some((value, true)),
        _ => None,
    }
}

/// The name of a table without the mark of a renamed one.
pub fn written_name(name: &str) -> &str {
    name.split(RENAMED).next().unwrap_or(name)
}

/// A name that a rowset gets instead of its own, one for each level of queries.
pub fn renamed_at(name: &str, level: usize) -> String {
    format!("{name}{RENAMED}q{level}")
}

/// What stands in a function body for its parameters. An argument can name a
/// table of the caller, and a table of the body with this name gets another one:
/// `FROM t CROSS APPLY f(t.a)`, where `f` reads `t` as well.
#[derive(Clone, Default)]
pub struct Arguments {
    values: HashMap<String, Expr>,
    renamed: Vec<(String, String)>,
    /// The table of each column that an argument names without one.
    tables: HashMap<String, String>,
    /// The function around the values, inside an aggregate.
    around: Option<&'static str>,
}

impl Arguments {
    /// `table_of` finds the table of a column that has no other name part.
    pub fn new<'a>(
        given: impl IntoIterator<Item = &'a Expr>, table_of: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let mut found = Self::default();
        let mut used: Vec<String> = Vec::new();
        for parts in given.into_iter().flat_map(Expr::columns) {
            match parts.as_slice() {
                [name] => if let Some(table) = table_of(name).filter(|table| !table.is_empty()) {
                    found.tables.insert(name.name_key(), table.clone());
                    used.push(table);
                },
                [tables @ .., _] => used.extend(tables.iter().map(|table| (*table).to_owned())),
                [] => {}
            }
        }
        for table in &used {
            if found.renamed(table).is_some() {
                continue;
            }
            let base = written_name(table);
            let new = (1..).map(|n| format!("{base}{RENAMED}{n}"))
                .find(|new| !used.iter().any(|other| other.same_name(new))).unwrap_or_default();
            found.renamed.push((table.clone(), new));
        }
        found
    }

    /// Adds an argument, whose columns belong to the caller.
    pub fn insert_argument(&mut self, name: &str, value: &Expr, typed: impl FnOnce(Expr) -> Expr) {
        let caller = Self { tables: self.tables.clone(), ..Self::default() };
        self.values.insert(name.name_key(), typed(subst_expr(value, &caller)));
    }

    /// Every argument is there, so the names in the body are its own.
    pub fn for_body(mut self) -> Self {
        self.tables.clear();
        self
    }

    /// Adds a value that already has its final names.
    pub fn insert(&mut self, name: &str, value: Expr) {
        self.values.insert(name.name_key(), value);
    }

    fn renamed(&self, table: &str) -> Option<&str> {
        self.renamed.iter().find(|(old, _)| old.same_name(table)).map(|(_, new)| new.as_str())
    }

    fn alias(&self, alias: &str) -> String {
        self.renamed(alias).unwrap_or(alias).to_owned()
    }

    fn source(&self, name: &ObjectName, alias: Option<&str>) -> Option<String> {
        self.renamed(alias.unwrap_or(name.table_name())).or(alias).map(str::to_owned)
    }

    fn column(&self, parts: &[String]) -> Vec<String> {
        if let [.., table, column] = parts
            && let Some(new) = self.renamed(table)
        {
            return vec![new.to_owned(), column.clone()];
        }
        match parts {
            // The property of a column.
            [table, rest @ ..] if rest.len() > 1 => std::iter::once(self.alias(table)).chain(rest.iter().cloned()).collect(),
            _ => parts.to_vec(),
        }
    }
}

pub fn subst_expr(expr: &Expr, map: &Arguments) -> Expr {
    match expr {
        Expr::Var(v) => map
            .values
            .get(&v.name_key())
            .cloned()
            .map_or_else(|| expr.clone(), |value| match map.around {
                Some(function) => Expr::FunctionCall {
                    name: ObjectName::single(function), distinct: false, args: vec![FunctionArg::Expr(value)],
                    within_group: None, over: None, ignore_nulls: false,
                },
                None => value,
            }),
        Expr::Ident(name) | Expr::QuotedIdent(name) => match map.tables.get(&name.name_key()) {
            Some(table) => Expr::CompoundIdent(vec![table.clone(), name.clone()]),
            None => expr.clone(),
        },
        Expr::CompoundIdent(parts) => Expr::CompoundIdent(map.column(parts)),
        Expr::Unary { op, expr: inner } => Expr::Unary {
            op: *op,
            expr: Box::new(subst_expr(inner, map)),
        },
        Expr::BinaryOp { op, left, right } => Expr::BinaryOp {
            op: *op,
            left: Box::new(subst_expr(left, map)),
            right: Box::new(subst_expr(right, map)),
        },
        Expr::IsNull { expr: inner, negated } => Expr::IsNull {
            expr: Box::new(subst_expr(inner, map)),
            negated: *negated,
        },
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => Expr::IsDistinctFrom {
            left: Box::new(subst_expr(left, map)),
            right: Box::new(subst_expr(right, map)),
            negated: *negated,
        },
        Expr::JsonObject {
            pairs,
            absent_on_null,
        } => Expr::JsonObject {
            pairs: pairs
                .iter()
                .map(|(k, v)| (subst_expr(k, map), subst_expr(v, map)))
                .collect(),
            absent_on_null: *absent_on_null,
        },
        Expr::JsonArray {
            items,
            absent_on_null,
        } => Expr::JsonArray {
            items: items.iter().map(|i| subst_expr(i, map)).collect(),
            absent_on_null: *absent_on_null,
        },
        Expr::JsonObjectAgg {
            key,
            value,
            absent_on_null,
        } => Expr::JsonObjectAgg {
            key: Box::new(subst_expr(key, map)),
            value: Box::new(subst_expr(value, map)),
            absent_on_null: *absent_on_null,
        },
        Expr::JsonArrayAgg {
            value,
            order_by,
            absent_on_null,
        } => Expr::JsonArrayAgg {
            value: Box::new(subst_expr(value, map)),
            order_by: order_by
                .iter()
                .map(|o| OrderByExpr {
                    expr: subst_expr(&o.expr, map),
                    asc: o.asc,
                })
                .collect(),
            absent_on_null: *absent_on_null,
        },
        Expr::InList {
            expr: inner,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(subst_expr(inner, map)),
            list: list.iter().map(|x| subst_expr(x, map)).collect(),
            negated: *negated,
        },
        Expr::InSubquery {
            expr: inner,
            subquery,
            negated,
        } => Expr::InSubquery {
            expr: Box::new(subst_expr(inner, map)),
            subquery: Box::new(subst_select(subquery, map)),
            negated: *negated,
        },
        Expr::Between {
            expr: inner,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(subst_expr(inner, map)),
            low: Box::new(subst_expr(low, map)),
            high: Box::new(subst_expr(high, map)),
            negated: *negated,
        },
        Expr::Like {
            expr: inner,
            pattern,
            escape,
            negated,
        } => Expr::Like {
            expr: Box::new(subst_expr(inner, map)),
            pattern: Box::new(subst_expr(pattern, map)),
            escape: escape.as_ref().map(|e| Box::new(subst_expr(e, map))),
            negated: *negated,
        },
        Expr::Exists { subquery, negated } => Expr::Exists {
            subquery: Box::new(subst_select(subquery, map)),
            negated: *negated,
        },
        Expr::Subquery(sq) => Expr::Subquery(Box::new(subst_select(sq, map))),
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => Expr::Case {
            operand: operand.as_ref().map(|o| Box::new(subst_expr(o, map))),
            when_clauses: when_clauses
                .iter()
                .map(|(w, t)| (subst_expr(w, map), subst_expr(t, map)))
                .collect(),
            else_clause: else_clause.as_ref().map(|e| Box::new(subst_expr(e, map))),
        },
        Expr::Cast {
            expr: inner,
            sql_type,
            is_try,
        } => Expr::Cast {
            expr: Box::new(subst_expr(inner, map)),
            sql_type: sql_type.clone(),
            is_try: *is_try,
        },
        Expr::Convert {
            sql_type,
            expr: inner,
            style,
            is_try,
        } => Expr::Convert {
            sql_type: sql_type.clone(),
            expr: Box::new(subst_expr(inner, map)),
            style: style.as_ref().map(|s| Box::new(subst_expr(s, map))),
            is_try: *is_try,
        },
        Expr::FunctionCall {
            name,
            distinct,
            args,
            within_group,
            over,
            ignore_nulls,
        } => Expr::FunctionCall {
            name: name.clone(),
            distinct: *distinct,
            args: {
                let aggregate = !map.values.is_empty() && crate::binder::is_aggregate(expr);
                let inside = aggregate.then(|| {
                    let named = args.iter().any(|a| matches!(a, FunctionArg::Expr(e) if !e.columns().is_empty()));
                    Arguments { around: Some(if named { PARAMETER } else { ONLY_PARAMETER }), ..map.clone() }
                });
                let map = inside.as_ref().unwrap_or(map);
                args.iter()
                    .map(|a| match a {
                        FunctionArg::Star => FunctionArg::Star,
                        FunctionArg::Expr(e) => FunctionArg::Expr(subst_expr(e, map)),
                    })
                    .collect()
            },
            within_group: within_group.as_ref().map(|obs| {
                obs.iter()
                    .map(|o| OrderByExpr {
                        expr: subst_expr(&o.expr, map),
                        asc: o.asc,
                    })
                    .collect()
            }),
            over: over.as_ref().map(|w| WindowSpec {
                window_ref: w.window_ref.clone(),
                partition_by: w.partition_by.iter().map(|p| subst_expr(p, map)).collect(),
                order_by: w
                    .order_by
                    .iter()
                    .map(|o| OrderByExpr {
                        expr: subst_expr(&o.expr, map),
                        asc: o.asc,
                    })
                    .collect(),
                frame: w.frame.clone(),
            }),
            ignore_nulls: *ignore_nulls,
        },
        Expr::MethodCall {
            target,
            method,
            args,
            call,
        } => Expr::MethodCall {
            call: *call,
            target: Box::new(subst_expr(target, map)),
            method: method.clone(),
            args: args.iter().map(|a| subst_expr(a, map)).collect(),
        },
        Expr::StaticMethodCall {
            type_name,
            method,
            args,
        } => Expr::StaticMethodCall {
            type_name: type_name.clone(),
            method: method.clone(),
            args: args.iter().map(|a| subst_expr(a, map)).collect(),
        },
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(subst_expr(expr, map)),
            collation: collation.clone(),
        },
        Expr::AtTimeZone { expr, tz } => Expr::AtTimeZone {
            expr: Box::new(subst_expr(expr, map)),
            tz: Box::new(subst_expr(tz, map)),
        },
        Expr::DollarAction => Expr::DollarAction,
        Expr::Default => Expr::Default,
        Expr::CurrentOf { .. } | Expr::NextValueFor { .. } => expr.clone(),
        Expr::QuantifiedCompare {
            left,
            op,
            quantifier,
            subquery,
        } => Expr::QuantifiedCompare {
            left: Box::new(subst_expr(left, map)),
            op: *op,
            quantifier: *quantifier,
            subquery: Box::new(subst_select(subquery, map)),
        },
        _ => expr.clone(),
    }
}

pub fn subst_select(stmt: &SelectStmt, map: &Arguments) -> SelectStmt {
    // A name without a table can belong to the tables of this query.
    let inner;
    let map = if map.tables.is_empty() {
        map
    } else {
        inner = Arguments { tables: HashMap::new(), ..map.clone() };
        &inner
    };
    SelectStmt {
        ctes: stmt
            .ctes
            .iter()
            .map(|c| Cte {
                name: c.name.clone(),
                columns: c.columns.clone(),
                query: Box::new(subst_select(&c.query, map)),
            })
            .collect(),
        xml_namespaces: stmt.xml_namespaces.clone(),
        body: subst_set_expr(&stmt.body, map),
        order_by: stmt
            .order_by
            .iter()
            .map(|o| OrderByExpr {
                expr: subst_expr(&o.expr, map),
                asc: o.asc,
            })
            .collect(),
        offset: stmt.offset.as_ref().map(|e| subst_expr(e, map)),
        fetch: stmt.fetch.as_ref().map(|e| subst_expr(e, map)),
        for_json: stmt.for_json.clone(),
        for_xml: stmt.for_xml.clone(),
        max_recursion: stmt.max_recursion,
        query_hints: stmt.query_hints.clone(),
    }
}

fn subst_set_expr(se: &SetExpr, map: &Arguments) -> SetExpr {
    match se {
        SetExpr::Query(q) => SetExpr::Query(QuerySpec {
            distinct: q.distinct,
            top: q.top.as_ref().map(|t| TopClause {
                expr: Box::new(subst_expr(&t.expr, map)),
                percent: t.percent,
                with_ties: t.with_ties,
            }),
            projection: q
                .projection
                .iter()
                .map(|p| match p {
                    SelectItem::Expr { expr, alias } => SelectItem::Expr {
                        expr: subst_expr(expr, map),
                        alias: alias.clone(),
                    },
                    SelectItem::QualifiedWildcard(name) => SelectItem::QualifiedWildcard(match map.renamed(name.table_name()) {
                        Some(new) => ObjectName::single(new),
                        None => name.clone(),
                    }),
                    SelectItem::Wildcard => SelectItem::Wildcard,
                })
                .collect(),
            into: q.into.clone(),
            from: if q.from.is_empty() && !map.values.is_empty() && q.projection.iter()
                .any(|item| matches!(item, SelectItem::Expr { expr, .. } if crate::binder::has_aggregate(&mut expr.clone())))
            {
                // An aggregate of a parameter needs a row that it belongs to.
                let factor = TableFactor::Values {
                    rows: vec![vec![Expr::Int("0".into())]], alias: "{row}".into(), columns: vec!["n".into()],
                };
                vec![TableRef { factor, joins: Vec::new() }]
            } else {
                q.from.iter().map(|tr| subst_table_ref(tr, map)).collect()
            },
            where_clause: q.where_clause.as_ref().map(|w| subst_expr(w, map)),
            group_by: q.group_by.iter().map(|g| subst_expr(g, map)).collect(),
            group_all: q.group_all,
            group_by_sets: q.group_by_sets.as_ref().map(|sets| {
                sets.iter()
                    .map(|s| s.iter().map(|g| subst_expr(g, map)).collect())
                    .collect()
            }),
            having: q.having.as_ref().map(|h| subst_expr(h, map)),
            window_defs: q
                .window_defs
                .iter()
                .map(|nw| pockettsql_parser::NamedWindow {
                    name: nw.name.clone(),
                    spec: WindowSpec {
                        window_ref: nw.spec.window_ref.clone(),
                        partition_by: nw.spec.partition_by.iter().map(|p| subst_expr(p, map)).collect(),
                        order_by: nw
                            .spec
                            .order_by
                            .iter()
                            .map(|o| OrderByExpr {
                                expr: subst_expr(&o.expr, map),
                                asc: o.asc,
                            })
                            .collect(),
                        frame: nw.spec.frame.clone(),
                    },
                })
                .collect(),
        }),
        SetExpr::SetOp {
            op,
            all,
            left,
            right,
        } => SetExpr::SetOp {
            op: *op,
            all: *all,
            left: Box::new(subst_set_expr(left, map)),
            right: Box::new(subst_set_expr(right, map)),
        },
        SetExpr::Parenthesized(s) => SetExpr::Parenthesized(Box::new(subst_select(s, map))),
    }
}

fn subst_table_ref(tr: &TableRef, map: &Arguments) -> TableRef {
    TableRef {
        factor: subst_factor(&tr.factor, map),
        joins: tr
            .joins
            .iter()
            .map(|j| Join {
                join_type: j.join_type,
                hint: j.hint,
                right: subst_factor(&j.right, map),
                on: j.on.as_ref().map(|e| subst_expr(e, map)),
            })
            .collect(),
    }
}

fn subst_factor(tf: &TableFactor, map: &Arguments) -> TableFactor {
    match tf {
        TableFactor::Nested(inner) => TableFactor::Nested(Box::new(subst_table_ref(inner, map))),
        TableFactor::Derived {
            query,
            alias,
            columns,
        } => TableFactor::Derived {
            query: Box::new(subst_select(query, map)),
            alias: map.alias(alias),
            columns: columns.clone(),
        },
        TableFactor::TableFunction {
            name,
            args,
            with_schema,
            alias,
        } => TableFactor::TableFunction {
            name: name.clone(),
            args: args.iter().map(|a| subst_expr(a, map)).collect(),
            with_schema: with_schema.clone(),
            alias: map.source(name, alias.as_deref()),
        },
        TableFactor::Pivot {
            source,
            agg_func,
            agg_col,
            for_col,
            in_values,
            alias,
        } => TableFactor::Pivot {
            source: Box::new(subst_factor(source, map)),
            agg_func: agg_func.clone(),
            agg_col: subst_expr(agg_col, map),
            for_col: subst_expr(for_col, map),
            in_values: in_values.clone(),
            alias: alias.as_deref().map(|alias| map.alias(alias)),
        },
        TableFactor::Unpivot {
            source,
            val_col,
            for_col,
            in_cols,
            alias,
        } => TableFactor::Unpivot {
            source: Box::new(subst_factor(source, map)),
            val_col: val_col.clone(),
            for_col: for_col.clone(),
            in_cols: in_cols.clone(),
            alias: alias.as_deref().map(|alias| map.alias(alias)),
        },
        TableFactor::XmlNodes {
            source,
            xpath,
            alias,
            col_alias,
        } => TableFactor::XmlNodes {
            source: subst_expr(source, map),
            xpath: subst_expr(xpath, map),
            alias: map.alias(alias),
            col_alias: col_alias.clone(),
        },
        TableFactor::Values { rows, alias, columns } => TableFactor::Values {
            rows: rows.iter().map(|row| row.iter().map(|value| subst_expr(value, map)).collect()).collect(),
            alias: map.alias(alias),
            columns: columns.clone(),
        },
        TableFactor::Table { name, alias, system_time, tablesample, hints } => TableFactor::Table {
            name: name.clone(),
            alias: map.source(name, alias.as_deref()),
            system_time: system_time.clone(),
            tablesample: tablesample.clone(),
            hints: hints.clone(),
        },
    }
}
