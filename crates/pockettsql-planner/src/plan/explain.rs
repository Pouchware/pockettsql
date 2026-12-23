use super::builder::build_plan_internal;
use super::*;

pub fn will_intercept_select(
    sel: &SelectStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
    cfg: PlannerConfig,
) -> bool {
    if !sel.xml_namespaces.is_empty() {
        return false;
    }
    let rw = rewrite_select(sel);
    let eff = rw.as_ref().unwrap_or(sel);
    build_plan_internal(eff, conn, vars, &cfg).is_some()
}

pub fn explain_select_plan(
    sel: &SelectStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
    mut cfg: PlannerConfig,
) -> Option<PhysicalPlan> {
    if !sel.xml_namespaces.is_empty() {
        return None;
    }
    cfg.force_for_showplan = true;
    let rw = rewrite_select(sel);
    let eff = rw.as_ref().unwrap_or(sel);
    build_plan_internal(eff, conn, vars, &cfg).map(|(p, _)| p)
}

pub fn try_plan_and_execute(
    sel: &SelectStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
    cfg: PlannerConfig,
) -> Result<Option<pockettsql_types::ResultSet>, SqlError> {
    // The planner compares and reads text by the collation of the server.
    if !sel.xml_namespaces.is_empty() || pockettsql_types::collation::other_database_collation().is_some() {
        return Ok(None);
    }
    let rw = rewrite_select(sel);
    let eff = rw.as_ref().unwrap_or(sel);
    let Some((plan, _rels)) = build_plan_internal(eff, conn, vars, &cfg) else {
        return Ok(None);
    };
    // The types of a computed column come from the binder. A plan that would
    // send another type leaves the statement to the regular path.
    let computes = computes_columns(eff);
    let mut bound = None;
    if computes || pockettsql_binder::may_have_constants(eff) {
        let Ok(query) = pockettsql_binder::bind_select(eff, conn, vars) else { return Ok(None) };
        // The regular path reports a constant that fails.
        if !constants_work(&query, conn) { return Ok(None) }
        bound = Some(query);
    }
    let bound = if computes {
        let Some(bound) = bound else { return Ok(None) };
        let PhysicalPlan::Project { items, .. } = &plan else { return Ok(None) };
        if bound.columns.len() != items.len()
            || bound.columns.iter().zip(items).any(|(column, (_, planned))| column.sql_type != planned.sql_type)
        {
            return Ok(None);
        }
        Some(bound.columns)
    } else {
        None
    };
    let mut rs = execute_plan(&plan, conn, vars, &cfg)?;
    for (column, bound) in rs.columns.iter_mut().zip(bound.into_iter().flatten()) {
        column.nullable = bound.nullable;
    }
    Ok(Some(rs))
}

fn constants_work(bound: &pockettsql_binder::BoundQuery, conn: &Connection) -> bool {
    let Some(sql) = bound.startup.as_deref() else { return true };
    (|| {
        let mut stmt = conn.prepare_cached(sql)?;
        let used = stmt.parameter_count();
        let values = bound.params.iter().take(used).map(pockettsql_binder::sql_value_to_sqlite_param);
        stmt.query_row(rusqlite::params_from_iter(values), |_| Ok(()))
    })().is_ok()
}

/// Whether the select list has more than columns and stars.
fn computes_columns(sel: &SelectStmt) -> bool {
    let pockettsql_parser::SetExpr::Query(query) = &sel.body else { return true };
    query.projection.iter().any(|item| matches!(item, pockettsql_parser::SelectItem::Expr { expr, .. }
        if !matches!(expr, Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_))))
}

pub(super) fn format_node_text(plan: &PhysicalPlan, depth: usize, out: &mut Vec<String>) {
    let indent = "  ".repeat(depth);
    let prefix = if depth == 0 { "  |--" } else { &format!("{indent}|--") };
    match plan {
        PhysicalPlan::SeqScan {
            rel,
            est_rows,
            cost,
            pathkeys,
        } => {
            let ord = if pathkeys.is_empty() { "" } else { ", ORDERED" };
            out.push(format!(
                "{prefix}Table Scan(OBJECT:({} AS {}){ord}, EstRows={est_rows:.0}, Cost={:.2})",
                rel.display_name, rel.alias, cost.total
            ));
        }
        PhysicalPlan::ParallelSeqScan {
            rel,
            workers,
            est_rows,
            cost,
        } => {
            out.push(format!(
                "{prefix}Parallel Table Scan(OBJECT:({} AS {}), Workers={workers}, EstRows={est_rows:.0}, Cost={:.2})",
                rel.display_name, rel.alias, cost.total
            ));
        }
        PhysicalPlan::IndexSeek {
            rel,
            seek,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Index Seek(OBJECT:({}.[{}]), EstRows={est_rows:.0}, Cost={:.2})",
                rel.display_name, seek.index_name, cost.total
            ));
        }
        PhysicalPlan::MinMaxIndexAgg { rel, targets, cost } => {
            let desc: Vec<String> = targets
                .iter()
                .map(|t| {
                    let kind = if t.is_max { "MAX" } else { "MIN" };
                    format!("{kind}({}) VIA [{}]", t.col_name, t.index_name)
                })
                .collect();
            out.push(format!(
                "{prefix}Index Seek(MinMax, OBJECT:({}), {}, EstRows=1, Cost={:.2})",
                rel.display_name,
                desc.join(", "),
                cost.total
            ));
        }
        PhysicalPlan::Filter {
            child,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Filter(EstRows={est_rows:.0}, Cost={:.2})",
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::HashJoin {
            left,
            right,
            join_type,
            inner_unique,
            parallel,
            workers,
            push_minmax,
            est_rows,
            cost,
            ..
        } => {
            let par = if *parallel {
                format!(", Parallel={workers}")
            } else {
                String::new()
            };
            let mm = if *push_minmax { ", MinMaxPushdown" } else { "" };
            let iu = if *inner_unique { ", InnerUnique" } else { "" };
            out.push(format!(
                "{prefix}Hash Match({}{par}{mm}{iu}, EstRows={est_rows:.0}, Cost={:.2})",
                join_type.as_str(),
                cost.total
            ));
            format_node_text(left, depth + 1, out);
            format_node_text(right, depth + 1, out);
        }
        PhysicalPlan::MergeJoin {
            left,
            right,
            join_type,
            inner_unique,
            est_rows,
            cost,
            ..
        } => {
            let iu = if *inner_unique { ", InnerUnique" } else { "" };
            out.push(format!(
                "{prefix}Merge Join({}{iu}, EstRows={est_rows:.0}, Cost={:.2})",
                join_type.as_str(),
                cost.total
            ));
            format_node_text(left, depth + 1, out);
            format_node_text(right, depth + 1, out);
        }
        PhysicalPlan::NestedLoopJoin {
            left,
            right,
            join_type,
            inner_unique,
            est_rows,
            cost,
            ..
        } => {
            let iu = if *inner_unique { ", InnerUnique" } else { "" };
            out.push(format!(
                "{prefix}Nested Loops({}{iu}, EstRows={est_rows:.0}, Cost={:.2})",
                join_type.as_str(),
                cost.total
            ));
            format_node_text(left, depth + 1, out);
            format_node_text(right, depth + 1, out);
        }
        PhysicalPlan::Memoize {
            child,
            inner_keys,
            max_entries,
            est_hit_ratio,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Memoize(keys=[{}], max_entries={max_entries}, HitRatio={:.0}%, EstRows={est_rows:.0}, Cost={:.2})",
                inner_keys.join(", "),
                est_hit_ratio * 100.0,
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::ParallelHashAggregate {
            child,
            stage,
            workers,
            est_rows,
            cost,
            ..
        } => {
            let stage_tag = match stage {
                AggStage::Full => "Aggregate",
                AggStage::EagerPartial => "Eager Partial Aggregate",
                AggStage::FinalCombine => "Final Combine Aggregate",
            };
            let op_name = if *workers > 1 {
                format!("Parallel Hash Match({stage_tag}, Workers={workers}")
            } else {
                format!("Hash Match({stage_tag}")
            };
            out.push(format!(
                "{prefix}{op_name}, EstRows={est_rows:.0}, Cost={:.2})",
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::Sort {
            child,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Sort(EstRows={est_rows:.0}, Cost={:.2})",
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::IncrementalSort {
            child,
            presorted_keys,
            limit,
            est_rows,
            cost,
            ..
        } => {
            let top_tag = limit.map(|l| format!(", TOP {l}")).unwrap_or_default();
            out.push(format!(
                "{prefix}Incremental Sort(presorted={presorted_keys}{top_tag}, EstRows={est_rows:.0}, Cost={:.2})",
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::TopNHeapSort {
            child,
            limit,
            offset,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Sort(TOP {limit}, OFFSET {offset}, EstRows={est_rows:.0}, Cost={:.2})",
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::Limit {
            child,
            limit,
            offset,
            est_rows,
            cost,
        } => {
            out.push(format!(
                "{prefix}Top(LIMIT={:?}, OFFSET={offset}, EstRows={est_rows:.0}, Cost={:.2})",
                limit, cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::Distinct {
            child,
            est_rows,
            cost,
        } => {
            out.push(format!(
                "{prefix}Hash Match(Aggregate, Distinct, EstRows={est_rows:.0}, Cost={:.2})",
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::Project {
            child,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Compute Scalar(EstRows={est_rows:.0}, Cost={:.2})",
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
    }
}

pub fn format_plan_text(stmt_text: &str, plan: &PhysicalPlan) -> Vec<String> {
    let mut rows = vec![stmt_text.to_string()];
    format_node_text(plan, 0, &mut rows);
    rows
}

use pockettsql_types::xml_escape;

pub(super) fn format_node_xml(plan: &PhysicalPlan, next_id: &mut usize, out: &mut String) {
    let node_id = *next_id;
    *next_id += 1;
    let cost = plan.cost();
    let (phys_op, log_op, parallel, children): (&str, &str, u8, Vec<&PhysicalPlan>) = match plan {
        PhysicalPlan::SeqScan { .. } => ("Table Scan", "Table Scan", 0, vec![]),
        PhysicalPlan::ParallelSeqScan { .. } => ("Table Scan", "Table Scan", 1, vec![]),
        PhysicalPlan::IndexSeek { .. } => ("Index Seek", "Index Seek", 0, vec![]),
        PhysicalPlan::MinMaxIndexAgg { .. } => ("Index Seek", "Top", 0, vec![]),
        PhysicalPlan::Filter { child, .. } => ("Filter", "Filter", 0, vec![child]),
        PhysicalPlan::HashJoin {
            left,
            right,
            join_type,
            parallel,
            ..
        } => (
            "Hash Match",
            join_type.as_str(),
            u8::from(*parallel),
            vec![left, right],
        ),
        PhysicalPlan::MergeJoin {
            left,
            right,
            join_type,
            ..
        } => ("Merge Join", join_type.as_str(), 0, vec![left, right]),
        PhysicalPlan::NestedLoopJoin {
            left,
            right,
            join_type,
            ..
        } => ("Nested Loops", join_type.as_str(), 0, vec![left, right]),
        PhysicalPlan::Memoize { child, .. } => ("Memoize", "Cache", 0, vec![child]),
        PhysicalPlan::ParallelHashAggregate {
            child,
            stage,
            workers,
            ..
        } => (
            "Hash Match",
            match stage {
                AggStage::Full => "Aggregate",
                AggStage::EagerPartial => "Partial Aggregate",
                AggStage::FinalCombine => "Final Aggregate",
            },
            u8::from(*workers > 1),
            vec![child],
        ),
        PhysicalPlan::Sort { child, .. } => ("Sort", "Sort", 0, vec![child]),
        PhysicalPlan::IncrementalSort { child, .. } => ("Incremental Sort", "Incremental Sort", 0, vec![child]),
        PhysicalPlan::TopNHeapSort { child, .. } => ("Sort", "TopN Sort", 0, vec![child]),
        PhysicalPlan::Limit { child, .. } => ("Top", "Top", 0, vec![child]),
        PhysicalPlan::Distinct { child, .. } => ("Hash Match", "Distinct Sort", 0, vec![child]),
        PhysicalPlan::Project { child, .. } => ("Compute Scalar", "Compute Scalar", 0, vec![child]),
    };

    out.push_str(&format!(
        "<RelOp NodeId=\"{node_id}\" PhysicalOp=\"{phys_op}\" LogicalOp=\"{log_op}\" EstimateRows=\"{:.2}\" Parallel=\"{parallel}\" EstimatedTotalSubtreeCost=\"{:.4}\" TableCardinality=\"{:.2}\"><OutputList/>",
        cost.rows, cost.total, cost.rows
    ));
    if !children.is_empty() {
        out.push_str(&format!("<{}>", phys_op.replace(' ', "")));
        for ch in children {
            format_node_xml(ch, next_id, out);
        }
        out.push_str(&format!("</{}>", phys_op.replace(' ', "")));
    }
    out.push_str("</RelOp>");
}

pub fn format_plan_xml(stmt_text: &str, plan: &PhysicalPlan) -> String {
    let mut ops_xml = String::new();
    let mut next_id = 0usize;
    format_node_xml(plan, &mut next_id, &mut ops_xml);
    let escaped = xml_escape(stmt_text);
    let cost = plan.cost();
    format!(
        "<ShowPlanXML xmlns=\"http://schemas.microsoft.com/sqlserver/2004/07/showplan\" Version=\"1.5\" Build=\"16.0.1000.6\"><BatchSequence><Batch><Statements><StmtSimple StatementText=\"{escaped}\" StatementId=\"1\" StatementCompId=\"1\" StatementType=\"SELECT\" StatementSubTreeCost=\"{:.4}\" StatementEstRows=\"{:.2}\"><QueryPlan CachedPlanSize=\"16\" CompileTime=\"1\" CompileCPU=\"1\">{ops_xml}</QueryPlan></StmtSimple></Statements></Batch></BatchSequence></ShowPlanXML>",
        cost.total, cost.rows
    )
}
