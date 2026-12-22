//! Detect table access before implicit transaction dispatch. A FROM clause
//! can name only constants, and a scalar expression can read a real table.
use pockettsql_types::collation::Name;
use pockettsql_parser::*;

#[derive(Default)]
pub(super) struct Access<'a> {
    ctes: Vec<&'a str>,
    /// A user function can read a table.
    functions: bool,
}

/// Whether the expressions of a statement can read a table. For a compound
/// statement this is only its condition.
pub(super) fn expressions_read(stmt: &Stmt) -> bool {
    let mut access = Access { functions: true, ..Access::default() };
    match stmt {
        Stmt::SelectAssign(select) => access.assignment(select),
        Stmt::SetVar { value, .. } | Stmt::Print(value) | Stmt::Return(Some(value)) => access.expr(value),
        Stmt::If { condition, .. } | Stmt::While { condition, .. } => access.expr(condition),
        Stmt::Declare(vars) => vars.iter().any(|v| access.optional(v.init.as_ref())),
        _ => false,
    }
}

impl<'a> Access<'a> {
    fn declarations(&mut self, ctes: &'a [Cte]) -> bool {
        ctes.iter().any(|cte| {
            self.ctes.push(&cte.name);
            self.select(&cte.query)
        })
    }

    pub fn select(&mut self, s: &'a SelectStmt) -> bool {
        let outer = self.ctes.len();
        let reads = self.declarations(&s.ctes)
            || self.body(&s.body)
            || self.order(&s.order_by)
            || self.optional(s.offset.as_ref())
            || self.optional(s.fetch.as_ref());
        self.ctes.truncate(outer);
        reads
    }

    pub fn assignment(mut self, s: &'a SelectAssignStmt) -> bool {
        self.declarations(&s.ctes)
            || self.sources(&s.from)
            || s.assignments.iter().any(|(_, e)| self.expr(e))
            || self.optional(s.where_clause.as_ref())
            || self.optional(s.having.as_ref())
            || s.top.as_ref().is_some_and(|top| self.expr(&top.expr))
            || self.group(&s.group_by, s.group_by_sets.as_deref())
            || self.order(&s.order_by)
            || self.optional(s.offset.as_ref())
            || self.optional(s.fetch.as_ref())
    }

    fn body(&mut self, body: &'a SetExpr) -> bool {
        match body {
            SetExpr::Query(q) => {
                q.into.is_some()
                    || self.sources(&q.from)
                    || q.projection
                        .iter()
                        .any(|p| matches!(p, SelectItem::Expr { expr, .. } if self.expr(expr)))
                    || self.optional(q.where_clause.as_ref())
                    || self.optional(q.having.as_ref())
                    || q.top.as_ref().is_some_and(|top| self.expr(&top.expr))
                    || self.group(&q.group_by, q.group_by_sets.as_deref())
                    || q.window_defs.iter().any(|w| self.window(&w.spec))
            }
            SetExpr::SetOp { left, right, .. } => self.body(left) || self.body(right),
            SetExpr::Parenthesized(q) => self.select(q),
        }
    }

    fn group(&mut self, keys: &'a [Expr], sets: Option<&'a [Vec<Expr>]>) -> bool {
        self.any(keys) || sets.is_some_and(|groups| groups.iter().any(|g| self.any(g)))
    }

    fn sources(&mut self, tables: &'a [TableRef]) -> bool {
        tables.iter().any(|t| self.source(t))
    }

    fn source(&mut self, t: &'a TableRef) -> bool {
        self.factor(&t.factor) || t.joins.iter().any(|j| self.factor(&j.right) || self.optional(j.on.as_ref()))
    }

    fn factor(&mut self, f: &'a TableFactor) -> bool {
        match f {
            TableFactor::Nested(inner) => self.source(inner),
            TableFactor::Table { name, .. } => {
                name.parts.len() != 1
                    || !self
                        .ctes
                        .iter()
                        .any(|cte| cte.same_name(name.table_name()))
            }
            TableFactor::Derived { query, .. } => self.select(query),
            TableFactor::Values { rows, .. } => rows.iter().any(|row| self.any(row)),
            TableFactor::TableFunction { name, args, .. } => {
                !pockettsql_binder::binder::is_value_rowset(name.table_name()) || self.any(args)
            }
            TableFactor::XmlNodes { source, xpath, .. } => self.expr(source) || self.expr(xpath),
            TableFactor::Pivot { source, .. } | TableFactor::Unpivot { source, .. } => {
                self.factor(source)
            }
        }
    }

    fn window(&mut self, w: &'a WindowSpec) -> bool {
        self.any(&w.partition_by) || self.order(&w.order_by)
    }
    fn order(&mut self, keys: &'a [OrderByExpr]) -> bool {
        keys.iter().any(|k| self.expr(&k.expr))
    }
    fn any(&mut self, items: &'a [Expr]) -> bool {
        items.iter().any(|e| self.expr(e))
    }
    fn optional(&mut self, e: Option<&'a Expr>) -> bool {
        e.is_some_and(|e| self.expr(e))
    }
    pub fn expr(&mut self, e: &'a Expr) -> bool {
        use Expr::*;
        match e {
            Subquery(s) | Exists { subquery: s, .. } => self.select(s),
            InSubquery { expr, subquery, .. }
            | QuantifiedCompare {
                left: expr,
                subquery,
                ..
            } => self.expr(expr) || self.select(subquery),
            Unary { expr, .. } | IsNull { expr, .. } | Cast { expr, .. } | Collate { expr, .. } => {
                self.expr(expr)
            }
            Convert { expr, style, .. } => self.expr(expr) || self.optional(style.as_deref()),
            BinaryOp {
                op: pockettsql_parser::BinaryOp::And | pockettsql_parser::BinaryOp::Or,
                ..
            } if known_predicate(e).is_some() => false,
            BinaryOp { left, right, .. }
            | IsDistinctFrom { left, right, .. }
            | AtTimeZone {
                expr: left,
                tz: right,
            }
            | JsonObjectAgg {
                key: left,
                value: right,
                ..
            } => self.expr(left) || self.expr(right),
            InList { expr, list, .. } => self.expr(expr) || self.any(list),
            Between {
                expr, low, high, ..
            } => self.expr(expr) || self.expr(low) || self.expr(high),
            Like {
                expr,
                pattern,
                escape,
                ..
            } => self.expr(expr) || self.expr(pattern) || self.optional(escape.as_deref()),
            Case {
                operand,
                when_clauses,
                else_clause,
            } => {
                if self.optional(operand.as_deref()) {
                    return true;
                }
                for (condition, result) in when_clauses {
                    if self.expr(condition) {
                        return true;
                    }
                    let taken = match operand {
                        Some(input) => {
                            compare_ints(input, condition, pockettsql_parser::BinaryOp::Eq)
                        }
                        None => known_predicate(condition),
                    };
                    match taken {
                        Some(false) => continue,
                        Some(true) => return self.expr(result),
                        None if self.expr(result) => return true,
                        None => {}
                    }
                }
                self.optional(else_clause.as_deref())
            }
            FunctionCall { name, args, .. }
                if name.parts.len() == 1 && name.table_name().eq_ignore_ascii_case("COALESCE") =>
            {
                for arg in args {
                    if let FunctionArg::Expr(value) = arg {
                        if self.expr(value) {
                            return true;
                        }
                        if matches!(
                            value,
                            Bool(_) | Int(_) | Float(_) | Money(_) | String { .. } | Binary(_)
                        ) {
                            break;
                        }
                    }
                }
                false
            }
            FunctionCall { name, args, .. }
                if name.parts.len() == 1 && name.table_name().eq_ignore_ascii_case("IIF") =>
            {
                if let [
                    FunctionArg::Expr(test),
                    FunctionArg::Expr(yes),
                    FunctionArg::Expr(no),
                ] = args.as_slice()
                    && let Some(taken) = known_predicate(test)
                {
                    return self.expr(if taken { yes } else { no });
                }
                args.iter()
                    .any(|arg| matches!(arg, FunctionArg::Expr(e) if self.expr(e)))
            }
            FunctionCall {
                name,
                args,
                within_group,
                over,
                ..
            } => {
                (self.functions && name.parts.len() > 1) || args.iter()
                    .any(|a| matches!(a, FunctionArg::Expr(e) if self.expr(e)))
                    || within_group.as_ref().is_some_and(|order| self.order(order))
                    || over.as_ref().is_some_and(|w| self.window(w))
            }
            MethodCall { target, args, .. } => self.expr(target) || self.any(args),
            StaticMethodCall { args, .. } | JsonArray { items: args, .. } => self.any(args),
            JsonObject { pairs, .. } => pairs.iter().any(|(k, v)| self.expr(k) || self.expr(v)),
            JsonArrayAgg {
                value, order_by, ..
            } => self.expr(value) || self.order(order_by),
            Null
            | Bool(_)
            | Int(_)
            | Float(_) | Money(_)
            | String { .. }
            | Binary(_)
            | Var(_)
            | SysVar(_)
            | Ident(_)
            | QuotedIdent(_)
            | CompoundIdent(_)
            | DollarAction
            | Default
            | CurrentOf { .. }
            | NextValueFor { .. } => false,
        }
    }
}

// Only prune branches decided at compile time. Session variables and
// predicates requiring conversion or collation remain indeterminate.
fn compare_ints(left: &Expr, right: &Expr, op: BinaryOp) -> Option<bool> {
    let (Expr::Int(l), Expr::Int(r)) = (left, right) else {
        return None;
    };
    let (l, r) = (l.parse::<i32>().ok()?, r.parse::<i32>().ok()?);
    Some(match op {
        BinaryOp::Eq => l == r,
        BinaryOp::Neq => l != r,
        BinaryOp::Lt => l < r,
        BinaryOp::Le => l <= r,
        BinaryOp::Gt => l > r,
        BinaryOp::Ge => l >= r,
        _ => return None,
    })
}

fn known_predicate(e: &Expr) -> Option<bool> {
    match e {
        Expr::Bool(value) => Some(*value),
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } => known_predicate(expr).map(|v| !v),
        Expr::BinaryOp {
            op: op @ (BinaryOp::And | BinaryOp::Or),
            left,
            right,
        } => {
            // FALSE dominates AND, TRUE dominates OR, even with an unknown operand.
            let dominant = *op == BinaryOp::Or;
            match (known_predicate(left), known_predicate(right)) {
                (Some(a), _) if a == dominant => Some(dominant),
                (_, Some(b)) if b == dominant => Some(dominant),
                (Some(_), Some(_)) => Some(!dominant),
                _ => None,
            }
        }
        Expr::BinaryOp { op, left, right } => compare_ints(left, right, *op),
        _ => None,
    }
}
