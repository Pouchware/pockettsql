//! A grouping-set expansion produces one relation. Window expressions
//! consume that relation, never a single arm of the expansion.
use pockettsql_types::collation::Name;
use super::*;
use pockettsql_parser::WindowSpec;

/// Walk only expressions in this query block. A nested SELECT owns its
/// windows and is lowered independently.
pub(super) fn children(e: &mut Expr) -> Vec<&mut Expr> {
    match e {
        Expr::Unary { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::InSubquery { expr, .. }
        | Expr::QuantifiedCompare { left: expr, .. } => vec![expr],
        Expr::Convert { expr, style, .. } => std::iter::once(expr.as_mut())
            .chain(style.as_deref_mut())
            .collect(),
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom { left, right, .. }
        | Expr::AtTimeZone {
            expr: left,
            tz: right,
        } => vec![left, right],
        Expr::Between {
            expr, low, high, ..
        } => vec![expr, low, high],
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => [expr.as_mut(), pattern.as_mut()]
            .into_iter()
            .chain(escape.as_deref_mut())
            .collect(),
        Expr::InList { expr, list, .. } => std::iter::once(expr.as_mut()).chain(list).collect(),
        Expr::JsonObject { pairs, .. } => pairs.iter_mut().flat_map(|(k, v)| [k, v]).collect(),
        Expr::JsonArray { items, .. } | Expr::StaticMethodCall { args: items, .. } => {
            items.iter_mut().collect()
        }
        Expr::MethodCall { target, args, .. } => {
            std::iter::once(target.as_mut()).chain(args).collect()
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => operand
            .as_deref_mut()
            .into_iter()
            .chain(when_clauses.iter_mut().flat_map(|(w, t)| [w, t]))
            .chain(else_clause.as_deref_mut())
            .collect(),
        Expr::FunctionCall { args, .. } => args
            .iter_mut()
            .filter_map(|arg| match arg {
                FunctionArg::Expr(e) => Some(e),
                FunctionArg::Star => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn has_window(e: &mut Expr) -> bool {
    matches!(e, Expr::FunctionCall { over: Some(_), .. } | Expr::NextValueFor { over: Some(_), .. }) || children(e).into_iter().any(has_window)
}

#[derive(Default)]
struct Inputs(Vec<SelectItem>);

impl Inputs {
    fn project(&mut self, e: &mut Expr) {
        let name = format!("__group_input_{}", self.0.len());
        let expr = std::mem::replace(
            e,
            Expr::CompoundIdent(vec!["__groups".into(), name.clone()]),
        );
        self.0.push(SelectItem::Expr {
            expr,
            alias: Some(name),
        });
    }

    fn window(&mut self, w: &mut WindowSpec) {
        for e in &mut w.partition_by {
            self.project(e);
        }
        for o in &mut w.order_by {
            self.project(&mut o.expr);
        }
    }

    fn split(&mut self, e: &mut Expr) {
        if let Expr::FunctionCall {
            over: Some(w),
            args,
            within_group,
            ..
        } = e
        {
            self.window(w);
            for arg in args {
                if let FunctionArg::Expr(value) = arg {
                    // Keep literal offsets and bucket counts literal.
                    if !matches!(value, Expr::Int(_) | Expr::Var(_) | Expr::Null) {
                        self.project(value);
                    }
                }
            }
            for order in within_group.iter_mut().flatten() {
                self.project(&mut order.expr);
            }
        } else if has_window(e) {
            for child in children(e) {
                self.split(child);
            }
        } else {
            self.project(e);
        }
    }
}

pub(super) fn split(q: &QuerySpec, order: &[OrderByExpr]) -> Option<(QuerySpec, Vec<OrderByExpr>)> {
    q.group_by_sets.as_ref()?;
    let mut projection = q.projection.clone();
    let mut order = order.to_vec();
    if !projection.iter_mut().any(|p| match p {
        SelectItem::Expr { expr, .. } => has_window(expr),
        _ => false,
    }) && !order.iter_mut().any(|o| has_window(&mut o.expr))
    {
        return None;
    }
    let mut inputs = Inputs::default();
    for p in &mut projection {
        if let SelectItem::Expr { expr, alias } = p {
            if alias.is_none() && !has_window(expr) {
                *alias = Some(match expr {
                    Expr::Ident(n) | Expr::QuotedIdent(n) => n.clone(),
                    Expr::CompoundIdent(parts) => parts.last().cloned().unwrap_or_default(),
                    _ => String::new(),
                });
            }
            inputs.split(expr);
        }
    }
    for o in &mut order {
        if matches!(o.expr, Expr::Int(_)) {
            continue;
        }
        if let Expr::Ident(n) | Expr::QuotedIdent(n) = &o.expr
            && projection.iter().any(
                |p| matches!(p,SelectItem::Expr{alias:Some(a),..} if a.same_name(n)),
            )
        {
            continue;
        }
        inputs.split(&mut o.expr);
    }
    let mut inner = q.clone();
    let mut window_defs = std::mem::take(&mut inner.window_defs);
    for window in &mut window_defs {
        inputs.window(&mut window.spec);
    }
    if inputs.0.is_empty() {
        inputs.project(&mut Expr::Int("1".into()));
    }
    inner.projection = inputs.0;
    let top = inner.top.take();
    let into = inner.into.take();
    let distinct = std::mem::take(&mut inner.distinct);
    let query = Box::new(SelectStmt {
        body: SetExpr::Query(inner),
        ctes: vec![],
        xml_namespaces: vec![],
        order_by: vec![],
        offset: None,
        fetch: None,
        for_json: None,
        for_xml: None,
        max_recursion: None,
        query_hints: Default::default(),
    });
    Some((
        QuerySpec {
            distinct,
            top,
            into,
            projection,
            window_defs,
            from: vec![TableRef {
                factor: TableFactor::Derived {
                    query,
                    alias: "__groups".into(),
                    columns: vec![],
                },
                joins: vec![],
            }],
            where_clause: None,
            group_by: vec![],
            group_by_sets: None,
            group_all: false,
            having: None,
        },
        order,
    ))
}
