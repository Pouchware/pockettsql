use pockettsql_types::collation::Name;
use std::collections::HashMap;

use pockettsql_parser::{
    Cte, Expr, FunctionArg, Join, OrderByExpr, QuerySpec, SelectItem, SelectStmt, SetExpr,
    TableFactor, TableRef, TopClause, WindowSpec,
};

pub fn subst_expr(expr: &Expr, map: &HashMap<String, Expr>) -> Expr {
    match expr {
        Expr::Var(v) => map
            .get(&v.name_key())
            .cloned()
            .unwrap_or_else(|| expr.clone()),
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
            args: args
                .iter()
                .map(|a| match a {
                    FunctionArg::Star => FunctionArg::Star,
                    FunctionArg::Expr(e) => FunctionArg::Expr(subst_expr(e, map)),
                })
                .collect(),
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
        } => Expr::MethodCall {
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

pub fn subst_select(stmt: &SelectStmt, map: &HashMap<String, Expr>) -> SelectStmt {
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

fn subst_set_expr(se: &SetExpr, map: &HashMap<String, Expr>) -> SetExpr {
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
                    other => other.clone(),
                })
                .collect(),
            into: q.into.clone(),
            from: q.from.iter().map(|tr| subst_table_ref(tr, map)).collect(),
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

fn subst_table_ref(tr: &TableRef, map: &HashMap<String, Expr>) -> TableRef {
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

fn subst_factor(tf: &TableFactor, map: &HashMap<String, Expr>) -> TableFactor {
    match tf {
        TableFactor::Nested(inner) => TableFactor::Nested(Box::new(subst_table_ref(inner, map))),
        TableFactor::Derived {
            query,
            alias,
            columns,
        } => TableFactor::Derived {
            query: Box::new(subst_select(query, map)),
            alias: alias.clone(),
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
            alias: alias.clone(),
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
            for_col: for_col.clone(),
            in_values: in_values.clone(),
            alias: alias.clone(),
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
            alias: alias.clone(),
        },
        TableFactor::XmlNodes {
            source,
            xpath,
            alias,
            col_alias,
        } => TableFactor::XmlNodes {
            source: subst_expr(source, map),
            xpath: subst_expr(xpath, map),
            alias: alias.clone(),
            col_alias: col_alias.clone(),
        },
        TableFactor::Values { rows, alias, columns } => TableFactor::Values {
            rows: rows.iter().map(|row| row.iter().map(|value| subst_expr(value, map)).collect()).collect(),
            alias: alias.clone(),
            columns: columns.clone(),
        },
        TableFactor::Table { .. } => tf.clone(),
    }
}
