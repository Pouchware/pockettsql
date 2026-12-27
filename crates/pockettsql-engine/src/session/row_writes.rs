//! UPDATE and DELETE. A statement that reads one table is one SQLite write.
//! Every other statement reads its rows first, by the rules of a SELECT, and
//! then writes the target by row key. An UPDATE that assigns variables reads
//! in clustered-key order, so each row sees the values of the previous one.
use pockettsql_types::collation::Name;
use super::cascades::Cascades;
use super::helpers::build_target_select;
use super::*;
use crate::transition_output::TransitionOutput;
use pockettsql_binder::binder::{InsertThrough, ViewCheck, WrittenTable, bind_select, named_target, sole_target, updated_columns, written_table};
use pockettsql_binder::{BoundWrite, RowPlan, plan_delete, plan_update};
use pockettsql_catalog::TriggerMeta;

/// The table or view that an UPDATE or DELETE writes.
pub(super) struct WriteTarget {
    /// The name of the target in the statement.
    pub shown: String,
    /// None is a table of another database.
    pub table: Option<TableMeta>,
    /// The target is a view, a CTE or a derived table, or the statement joins.
    pub planned: bool,
    instead_of: Option<(TableMeta, Vec<TriggerMeta>)>,
    /// The caller needs permissions on the table itself.
    pub checked: bool,
    /// The views with CHECK OPTION, and the table that they check.
    pub checks: Option<(TableMeta, Vec<ViewCheck>)>,
}

impl WriteTarget {
    /// A trigger runs instead of the write.
    pub fn fires_instead(&self) -> bool {
        self.instead_of.is_some()
    }
}

/// The rows of a plan, in a TEMP table.
struct Evaluated<'p> {
    plan: &'p RowPlan,
    capture: String,
    count: usize,
}

pub(super) struct Images {
    pub keys: Vec<i64>,
    pub inserted: Vec<Vec<SqlValue>>,
    pub deleted: Vec<Vec<SqlValue>>,
}

/// An alias of the only table in the statement needs no FROM clause.
pub(super) fn sole_update(upd: &UpdateStmt) -> Option<UpdateStmt> {
    let (name, alias) = sole_target(&upd.target, &upd.from).filter(|(n, _)| !is_cte(n, &upd.ctes))?;
    Some(UpdateStmt { target: name.clone(), alias: alias.cloned(), hints: target_hints(&upd.hints, &upd.from), from: Vec::new(), ..upd.clone() })
}

fn target_hints(own: &[String], from: &[TableRef]) -> Vec<String> {
    let mut hints = own.to_vec();
    if let [TableRef { factor: pockettsql_parser::TableFactor::Table { hints: named, .. }, .. }] = from {
        hints.extend(named.iter().cloned());
    }
    hints
}

pub(super) fn sole_delete(del: &DeleteStmt) -> Option<DeleteStmt> {
    let (name, alias) = sole_target(&del.target, &del.from).filter(|(n, _)| !is_cte(n, &del.ctes))?;
    Some(DeleteStmt { target: name.clone(), alias: alias.cloned(), hints: target_hints(&del.hints, &del.from), from: Vec::new(), ..del.clone() })
}

pub(super) fn skipped_trigger(view: &ObjectName) -> SqlError {
    SqlError::new(50000, 16, 1, format!(
        "PocketTSQL cannot run the INSTEAD OF trigger of view '{}' for MERGE, or for a statement that names the view through a CTE or another view.",
        view.display()))
}

fn joined_view(event: TriggerEvent, view: &ObjectName) -> SqlError {
    let (number, verb) = if event == TriggerEvent::Update { (414, "UPDATE") } else { (415, "DELETE") };
    SqlError::new(number, 16, 1, format!(
        "{verb} is not allowed because the statement updates view \"{}\" which participates in a join and has an INSTEAD OF {verb} trigger.",
        view.display()))
}

const HIDDEN_ROW: &str = "The attempted insert or update failed because the target view either specifies WITH CHECK OPTION or spans a view that specifies WITH CHECK OPTION and one or more rows resulting from the operation did not qualify under the CHECK OPTION constraint.";

fn is_cte(name: &ObjectName, ctes: &[pockettsql_parser::Cte]) -> bool {
    name.parts.len() == 1 && ctes.iter().any(|c| c.name.same_name(name.table_name()))
}

/// Whether the value for a column could not be computed or stored.
pub(super) fn is_value_error(error: &SqlError) -> bool {
    matches!(error.number, 220 | 232 | 241 | 242 | 244 | 245 | 248 | 515 | 2628 | 8114 | 8115 | 8134 | 8152 | 8169)
}

/// The same list, for the client.
fn listed(output: &Option<pockettsql_parser::OutputClause>) -> Option<pockettsql_parser::OutputClause> {
    output.as_ref().map(|out| pockettsql_parser::OutputClause { into_table: None, client: Vec::new(), ..out.clone() })
}

/// Whether `e` references any column name in `computed_cols`, or contains a
/// subquery that could read a computed column (directly, via `*`, or via a view).
fn expr_may_read_computed(e: &Expr, computed_cols: &[String]) -> bool {
    let mut stack = vec![e];
    while let Some(cur) = stack.pop() {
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
                if computed_cols.iter().any(|c| c.same_name(name)) {
                    return true;
                }
            }
            Expr::CompoundIdent(parts) => {
                if parts
                    .last()
                    .is_some_and(|name| computed_cols.iter().any(|c| c.same_name(name)))
                {
                    return true;
                }
            }
            Expr::Subquery(_)
            | Expr::Exists { .. }
            | Expr::InSubquery { .. }
            | Expr::QuantifiedCompare { .. } => return true,
            Expr::Unary { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Collate { expr, .. } => stack.push(expr),
            Expr::BinaryOp { left, right, .. }
            | Expr::IsDistinctFrom { left, right, .. }
            | Expr::AtTimeZone {
                expr: left,
                tz: right,
            } => {
                stack.push(left);
                stack.push(right);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                stack.push(expr);
                stack.push(low);
                stack.push(high);
            }
            Expr::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                stack.push(expr);
                stack.push(pattern);
                if let Some(esc) = escape {
                    stack.push(esc);
                }
            }
            Expr::InList { expr, list, .. } => {
                stack.push(expr);
                stack.extend(list.iter());
            }
            Expr::Case {
                operand,
                when_clauses,
                else_clause,
            } => {
                if let Some(op) = operand {
                    stack.push(op);
                }
                for (w, t) in when_clauses {
                    stack.push(w);
                    stack.push(t);
                }
                if let Some(el) = else_clause {
                    stack.push(el);
                }
            }
            Expr::Convert { expr, style, .. } => {
                stack.push(expr);
                if let Some(s) = style {
                    stack.push(s);
                }
            }
            Expr::FunctionCall {
                args,
                within_group,
                over,
                ..
            } => {
                for arg in args {
                    if let pockettsql_parser::FunctionArg::Expr(ex) = arg {
                        stack.push(ex);
                    }
                }
                if let Some(wg) = within_group {
                    stack.extend(wg.iter().map(|o| &o.expr));
                }
                if let Some(w) = over {
                    stack.extend(w.partition_by.iter());
                    stack.extend(w.order_by.iter().map(|o| &o.expr));
                }
            }
            Expr::MethodCall { target, args, .. } => {
                stack.push(target);
                stack.extend(args.iter());
            }
            Expr::StaticMethodCall { args, .. } => {
                stack.extend(args.iter());
            }
            Expr::JsonObject { pairs, .. } => {
                for (k, v) in pairs {
                    stack.push(k);
                    stack.push(v);
                }
            }
            Expr::JsonArray { items, .. } => stack.extend(items.iter()),
            Expr::JsonObjectAgg { key, value, .. } => {
                stack.push(key);
                stack.push(value);
            }
            Expr::JsonArrayAgg {
                value, order_by, ..
            } => {
                stack.push(value);
                stack.extend(order_by.iter().map(|o| &o.expr));
            }
            Expr::NextValueFor { over, .. } => {
                if let Some(w) = over {
                    stack.extend(w.partition_by.iter());
                    stack.extend(w.order_by.iter().map(|o| &o.expr));
                }
            }
        }
    }
    false
}

impl Session {
    /// Whether a single-table `UPDATE` touches a table with non-persisted
    /// computed columns AND may read one of them (in `SET`, `WHERE`, `OUTPUT`,
    /// a subquery, or a CTE), requiring the planned read-then-write path so
    /// SQLite does not evaluate the computed expression on written rows.
    fn update_needs_computed_plan(
        &self,
        upd: &UpdateStmt,
        local_table: Option<&TableMeta>,
    ) -> Result<bool, SqlError> {
        let owned;
        let table = match local_table {
            Some(table) => table,
            None => {
                let name = named_target(&upd.target, &upd.from, &upd.ctes)?.unwrap_or(&upd.target);
                let Ok(resolved) =
                    pockettsql_binder::binder::BindContext::new(&self.conn, self).resolve_insert_target(name)
                else {
                    return Ok(false);
                };
                owned = resolved.table;
                &owned
            }
        };
        let comp_cols = self.non_persisted_computed_columns(table)?;
        if comp_cols.is_empty() {
            return Ok(false);
        }
        if !upd.ctes.is_empty() {
            return Ok(true);
        }
        if upd
            .assignments
            .iter()
            .any(|(_, expr)| expr_may_read_computed(expr, &comp_cols))
        {
            return Ok(true);
        }
        if upd
            .where_clause
            .as_ref()
            .is_some_and(|w| expr_may_read_computed(w, &comp_cols))
        {
            return Ok(true);
        }
        if upd.output.as_ref().is_some_and(|out| {
            out.items.iter().chain(&out.client).any(|item| match item {
                pockettsql_parser::SelectItem::Wildcard
                | pockettsql_parser::SelectItem::QualifiedWildcard(_) => true,
                pockettsql_parser::SelectItem::Expr { expr, .. } => {
                    expr_may_read_computed(expr, &comp_cols)
                }
            })
        }) {
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn update_target(&self, upd: &UpdateStmt) -> Result<WriteTarget, SqlError> {
        let columns = updated_columns(upd);
        let mut target = self.write_target(
            TriggerEvent::Update, &upd.target, upd.alias.as_deref(), &upd.from, &upd.ctes, Some(&columns))?;
        target.planned |= !upd.var_assignments.is_empty();
        if !target.planned
            && target.instead_of.is_none()
            && self.update_needs_computed_plan(upd, target.table.as_ref())?
        {
            target.planned = true;
        }
        Ok(target)
    }

    pub(super) fn delete_target(&self, del: &DeleteStmt) -> Result<WriteTarget, SqlError> {
        self.write_target(TriggerEvent::Delete, &del.target, del.alias.as_deref(), &del.from, &del.ctes, None)
    }

    fn write_target(
        &self, event: TriggerEvent, target: &ObjectName, alias: Option<&str>, from: &[TableRef],
        ctes: &[pockettsql_parser::Cte], columns: Option<&[String]>,
    ) -> Result<WriteTarget, SqlError> {
        let mut found = WriteTarget {
            shown: target.display(), table: None, planned: !from.is_empty() && sole_target(target, from).is_none(), instead_of: None, checked: true, checks: None,
        };
        if let Some(name) = named_target(target, from, ctes)? {
            found.instead_of = self.resolve_instead_of_target(name, event)?;
            if let Some((table, _)) = &found.instead_of {
                found.checked = !table.physical_name.is_empty();
                if !found.checked && found.planned {
                    return Err(joined_view(event, name));
                }
                found.table = found.checked.then(|| table.clone());
                return Ok(found);
            }
            found.table = if is_temp_or_var_obj(name) {
                self.cold().temp_tables.get(&name.table_name().name_key()).cloned()
            } else if self.is_foreign(name) {
                None
            } else {
                match self.find_table_cached(name.schema_name().unwrap_or("dbo"), name.table_name())? {
                    Some(table) => Some(table),
                    None => self.resolve_user_table(name).ok(),
                }
            };
            if found.table.is_some() || is_temp_or_var_obj(name) || self.is_foreign(name) {
                return Ok(found);
            }
        }
        let written = written_table(target, alias, from, ctes, columns, &self.conn, self)?;
        for (view, joined) in &written.views {
            if self.resolve_instead_of_target(view, event)?.is_some() {
                // Writing the table would bypass the trigger.
                return Err(if *joined { joined_view(event, view) } else { skipped_trigger(view) });
            }
        }
        self.check_view_permission(&written, event)?;
        found.planned = true;
        found.checked = !written.through_view;
        found.shown = written.written;
        if !written.checks.is_empty() && event == TriggerEvent::Update {
            found.checks = Some((written.table.clone(), written.checks));
        }
        found.table = (!written.foreign).then_some(written.table);
        Ok(found)
    }

    /// The permissions of the first view replace those of the table.
    pub(super) fn check_view_permission(&self, written: &WrittenTable, event: TriggerEvent) -> Result<(), SqlError> {
        let Some((view, _)) = written.views.first().filter(|_| !self.is_current_principal_sysadmin()) else { return Ok(()) };
        let resolved = self.resolve_synonym_obj(view)?;
        let view = resolved.as_ref().unwrap_or(view);
        if self.is_foreign(view) {
            return Ok(());
        }
        let Some(module) = self.find_module_cached(view.schema_name().unwrap_or("dbo"), view.table_name(), Some("V"))? else {
            return Ok(());
        };
        let action = match event {
            TriggerEvent::Insert => "INSERT",
            TriggerEvent::Update => "UPDATE",
            TriggerEvent::Delete => "DELETE",
        };
        crate::security::check_object_permission_with_chain(
            &self.conn, &self.current_db(), self.current_user_name(), module.object_id, action,
            self.cold().ownership_chain_schema.as_deref(),
        )
    }

    /// Run a write whose rows must stay visible through the views.
    pub(crate) fn with_view_checks(
        &mut self, table: &TableMeta, checks: &[ViewCheck], events: &[&str], outputs: &mut Vec<ExecOutput>,
        execute: impl FnOnce(&mut Self, &mut Vec<ExecOutput>) -> Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        if checks.is_empty() {
            return execute(self, outputs);
        }
        let key = table.storage_rowid()?;
        let mut hidden = Vec::new();
        for check in checks {
            let bound = bind_select(&check.query, &self.conn, self)?;
            let mut read = self.conn.prepare(&bound.sql).map_err(|e| self.map_sqlite_err(e))?;
            for (i, value) in bound.params.iter().enumerate() {
                read.raw_bind_parameter(i + 1, sql_value_to_sqlite_param(value)).map_err(|e| self.map_sqlite_err(e))?;
            }
            // A trigger cannot have parameters.
            let sql = read.expanded_sql().ok_or_else(|| SqlError::internal("Out of memory in CHECK OPTION."))?;
            hidden.push(format!("NOT EXISTS(SELECT 1 FROM ({sql}) v WHERE v.{} = NEW.{key})", sqlite_ident(&check.key)));
        }
        let hidden = hidden.join(" OR ");
        let (db, name) = table.physical_name.split_once('.')
            .unwrap_or((if table.object_id < 0 { "temp" } else { "main" }, &table.physical_name));
        let target = format!("{}.{}", sqlite_ident(db), sqlite_ident(name));
        self.with_write_scope(true, outputs, |s, out| {
            let token: i64 = s.conn.query_row("SELECT random()", [], |r| r.get(0)).map_err(|e| s.map_sqlite_err(e))?;
            let trigger = |event: &str| sqlite_ident(&format!("__pql_view_{token}_{event}"));
            for event in events {
                s.conn.execute_batch(&format!(
                    "CREATE TEMP TRIGGER {} AFTER {event} ON {target} WHEN {hidden} BEGIN SELECT RAISE(ABORT, 'TSQL_ERR_550_16_1:{HIDDEN_ROW}'); END",
                    trigger(event))).map_err(|e| s.map_sqlite_err(e))?;
            }
            execute(s, out)?;
            events.iter().try_for_each(|event| s.conn.execute_batch(&format!("DROP TRIGGER temp.{}", trigger(event))))
                .map_err(|e| s.map_sqlite_err(e))
        })
    }

    /// The INSERT into the table behind a view or CTE. None is an INSERT that
    /// names a table, or a view with an INSTEAD OF trigger.
    pub(super) fn insert_through(&self, ins: &InsertStmt) -> Result<Option<InsertThrough>, SqlError> {
        if ins.ctes.is_empty() {
            let local = !self.is_foreign(&ins.table);
            if is_temp_or_var_obj(&ins.table)
                || (local && self.find_table_cached(ins.table.schema_name().unwrap_or("dbo"), ins.table.table_name())?.is_some())
                || pockettsql_binder::binder::BindContext::new(&self.conn, self).resolve_insert_target(&ins.table).is_ok()
                || self.resolve_instead_of_target(&ins.table, TriggerEvent::Insert)?.is_some()
            {
                return Ok(None);
            }
        }
        let found = pockettsql_binder::binder::insert_through(ins, &self.conn, self)?;
        for (view, _) in &found.written.views {
            if self.resolve_instead_of_target(view, TriggerEvent::Insert)?.is_some() {
                return Err(skipped_trigger(view));
            }
        }
        self.check_view_permission(&found.written, TriggerEvent::Insert)?;
        Ok(Some(found))
    }

    pub(super) fn exec_update_rows(
        &mut self, upd: &UpdateStmt, target: &WriteTarget, outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if !upd.xml_modifies.is_empty() {
            return self.modify_xml_columns(upd, target, outputs);
        }
        if !target.planned || (target.instead_of.is_some() && upd.var_assignments.is_empty()) {
            return self.write_updated_rows(upd, target, None, outputs);
        }
        let plan = plan_update(upd, &self.conn, self)?;
        let mut assigned = Vec::new();
        let is_table_var = plan.target.table_name.starts_with('@');
        let mut run_planned = |s: &mut Self, out: &mut Vec<ExecOutput>| -> Result<(), SqlError> {
            let previous = std::mem::replace(&mut s.runtime.write().running_values, vec![None; plan.slots]);
            let rows = s.evaluate_rows(&plan);
            assigned = std::mem::replace(&mut s.runtime.write().running_values, previous);
            let rows = rows?;
            let write_res = if !upd.assignments.is_empty() || upd.output.is_some() {
                s.write_updated_rows(upd, target, Some(&rows), out)
            } else {
                s.touch_rows(&rows, out)
            };
            let drop_res = s.drop_rows(rows);
            write_res.and(drop_res)
        };
        let result = if is_table_var {
            run_planned(self, outputs)
        } else {
            self.with_write_scope(true, outputs, run_planned)
        };
        // OUTPUT reads the values from before the statement. Variables are not
        // transactional and keep the values of the rows before an error.
        for ((name, ty), value) in plan.variables.iter().zip(assigned) {
            if let Some(value) = value {
                let value = sqlite_value_to_sql_value((&value).into(), ty)?;
                self.cold_mut().vars.insert(name.clone(), (ty.clone(), value));
            }
        }
        result
    }

    /// An UPDATE that only assigns variables.
    fn touch_rows(&mut self, rows: &Evaluated<'_>, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let table = &rows.plan.target;
        if table.columns.iter().any(|c| c.sql_type == SqlType::RowVersion) {
            self.conn.execute(&rows.plan.update(&rows.capture).sql, []).map_err(|e| self.map_sqlite_err(e))?;
        }
        // Triggers run, but `inserted` and `deleted` have no rows.
        self.count_after(rows.count, outputs, |session, outputs|
            session.fire_triggers_for_event_with_cols(table, TriggerEvent::Update, &[], &[], &[], outputs))
    }

    fn count_written(&mut self, count: usize, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        self.rowcount = i32::try_from(count).map_err(|_| SqlError::arithmetic_overflow("The row count exceeds INT."))?;
        if !self.nocount {
            outputs.push(ExecOutput::RowCount { count: count as u64, is_select: false });
        }
        Ok(())
    }

    /// A trigger reads the row count, but the client gets it after the trigger.
    pub(super) fn count_after(
        &mut self, count: usize, outputs: &mut Vec<ExecOutput>,
        triggers: impl FnOnce(&mut Self, &mut Vec<ExecOutput>) -> Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        let mut counted = Vec::new();
        self.count_written(count, &mut counted)?;
        triggers(self, outputs)?;
        outputs.append(&mut counted);
        Ok(())
    }

    fn drop_rows(&self, rows: Evaluated<'_>) -> Result<(), SqlError> {
        self.conn.execute_batch(&format!("DROP TABLE temp.{}", rows.capture)).map_err(|e| self.map_sqlite_err(e))
    }

    /// Read every row, and store the new column values by the key of the target.
    fn evaluate_rows<'p>(&self, plan: &'p RowPlan) -> Result<Evaluated<'p>, SqlError> {
        self.evaluate_constants(plan.startup.as_deref(), &plan.params, &self.conn)?;
        let capture = format!("__pql_rows_{}", uuid::Uuid::new_v4().simple());
        let width = plan.column_count() + plan.source.len();
        let columns: String = (0..width).map(|i| format!(", c{i}")).collect();
        self.conn.execute_batch(&format!("CREATE TEMP TABLE {capture}(rid INTEGER PRIMARY KEY{columns})"))
            .map_err(|e| self.map_sqlite_err(e))?;
        let slots = vec!["?"; width + 1].join(", ");
        // The first row of a target wins.
        let fill = (|| -> Result<usize, SqlError> {
            let mut insert = self.conn.prepare(&format!("INSERT OR IGNORE INTO temp.{capture} VALUES({slots})"))
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut stmt = self.conn.prepare(&self.ordered_rows(plan)?).map_err(|e| self.map_sqlite_err(e))?;
            let args = plan.params.iter().map(sql_value_to_sqlite_param);
            let mut rows = stmt.query(rusqlite::params_from_iter(args)).map_err(|e| self.map_sqlite_err(e))?;
            let first = plan.sql_values_start();
            let mut count = 0;
            while let Some(row) = rows.next().map_err(|e| self.map_sqlite_err(e))? {
                self.check_attention()?;
                let mut values = Vec::with_capacity(width + 1);
                values.push(row.get::<_, rusqlite::types::Value>(0).map_err(|e| self.map_sqlite_err(e))?);
                for i in 0..width {
                    values.push(row.get(first + i).map_err(|e| self.map_sqlite_err(e))?);
                }
                count += insert.execute(rusqlite::params_from_iter(values)).map_err(|e| self.map_sqlite_err(e))?;
            }
            Ok(count)
        })();
        match fill {
            Ok(count) => Ok(Evaluated { plan, capture, count }),
            Err(err) => {
                let _ = self.conn.execute_batch(&format!("DROP TABLE IF EXISTS temp.{capture}"));
                Err(err)
            }
        }
    }

    /// The columns of other relations that OUTPUT reads, by the key of the target.
    fn source_rows(&self, rows: Option<&Evaluated<'_>>, keys: &[i64]) -> Result<Vec<Vec<SqlValue>>, SqlError> {
        let Some(Evaluated { plan, capture, .. }) = rows.filter(|r| !r.plan.source.is_empty()) else {
            return Ok(Vec::new());
        };
        let first = plan.column_count();
        let columns = (0..plan.source.len()).map(|i| format!("c{}", first + i)).collect::<Vec<_>>().join(", ");
        let mut stmt = self.conn.prepare(&format!("SELECT {columns} FROM temp.{capture} WHERE rid=?1"))
            .map_err(|e| self.map_sqlite_err(e))?;
        keys.iter().map(|key| {
            let mut found = stmt.query([key]).map_err(|e| self.map_sqlite_err(e))?;
            let row = found.next().map_err(|e| self.map_sqlite_err(e))?
                .ok_or_else(|| SqlError::internal("Missing source row."))?;
            plan.source.iter().enumerate().map(|(i, c)| {
                sqlite_value_to_sql_value(row.get_ref(i).map_err(|e| self.map_sqlite_err(e))?, &c.sql_type)
            }).collect()
        }).collect()
    }

    fn write_updated_rows(
        &mut self, upd: &UpdateStmt, target: &WriteTarget, rows: Option<&Evaluated<'_>>, outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if let Some((view, triggers)) = &target.instead_of {
            return self.update_instead_of(upd, view, triggers.clone(), &target.shown, outputs);
        }
        let bound = match rows {
            Some(rows) => rows.plan.update(&rows.capture),
            None => bind_update(&UpdateStmt { output: None, ..upd.clone() }, &self.conn, self)?,
        };
        let owned;
        let table = match (rows, &target.table) {
            (Some(rows), _) => Some(&rows.plan.target),
            (None, Some(table)) => Some(table),
            (None, None) if upd.output.is_some() => {
                owned = self.resolve_user_table(&upd.target)?;
                Some(&owned)
            }
            _ => None,
        };
        let has_triggers = match &target.table {
            Some(table) => self.table_has_triggers(table, TriggerEvent::Update)?,
            None => false,
        };
        let cascades = match table {
            // The server does not run these triggers if OUTPUT sends rows to the client.
            Some(table) if upd.output.as_ref().is_none_or(|out| out.into_table.is_some()) =>
                self.watch_cascades(table, &[TriggerEvent::Update])?,
            _ => Default::default(),
        };
        let Some(table) = table.filter(|_| has_triggers || upd.output.is_some()) else {
            let start = outputs.len();
            return match self.run_bound_write(&bound, outputs) {
                Ok(()) => self.finish_cascades(cascades, start, outputs),
                Err(error) => {
                    let images = self.update_again(upd, rows, &bound, error)?;
                    self.count_written(images.keys.len(), outputs)?;
                    self.finish_cascades(cascades, start, outputs)
                }
            };
        };
        self.evaluate_constants(bound.startup.as_deref(), &bound.params, &self.conn)?;
        let output = self.write_output(upd.output.as_ref(), table, TriggerEvent::Update, has_triggers, &target.shown, rows)?;
        self.output_constants(output.as_ref(), rows, || bind_update(&UpdateStmt { output: listed(&upd.output), ..upd.clone() }, &self.conn, self))?;
        let images = match self.update_images(table, &bound, upd) {
            Err(error) => self.update_again(upd, rows, &bound, error)?,
            images => images?,
        };
        let cascaded = self.cascaded_rows(cascades)?;
        if let Some(out) = output {
            let source = self.source_rows(rows, &images.keys)?;
            out.emit(self, &images.inserted, &images.deleted, &source, outputs)?;
        }
        let count = images.inserted.len();
        self.rowcount = count as i32;
        self.fire_cascaded(cascaded, outputs)?;
        if has_triggers {
            let columns: Vec<String> = upd.assignments.iter().map(|(c, _)| c.clone()).collect();
            self.fire_triggers_for_event_with_cols(
                table, TriggerEvent::Update, &images.inserted, &images.deleted, &columns, outputs)?;
        }
        if !self.nocount {
            outputs.push(ExecOutput::RowCount { count: count as u64, is_select: false });
        }
        Ok(())
    }

    /// The first try found a repeated key. A later row can free this key.
    fn update_again(
        &mut self, upd: &UpdateStmt, rows: Option<&Evaluated<'_>>, bound: &BoundWrite, error: SqlError,
    ) -> Result<Images, SqlError> {
        if bound.sql.contains("tsql_next_seq") {
            return Err(error);
        }
        if rows.is_none() && upd.assignments.len() > 1 && is_value_error(&error) {
            // SQLite computes the values in the order of the table, and the
            // server in the order of the SET list.
            self.with_write_scope(true, &mut Vec::new(), |s, _| {
                let plan = plan_update(&UpdateStmt { output: None, ..upd.clone() }, &s.conn, s)?;
                s.evaluate_rows(&plan)?;
                Err(error.clone())
            })?;
            return Err(error);
        }
        if !super::unique_order::is_repeated_key(&error) {
            return Err(error);
        }
        let mut images = None;
        self.with_write_scope(true, &mut Vec::new(), |s, _| {
            if let Some(rows) = rows {
                images = s.update_rows_again(upd, rows)?;
                return Ok(());
            }
            let plan = plan_update(&UpdateStmt { output: None, ..upd.clone() }, &s.conn, s)?;
            let rows = s.evaluate_rows(&plan)?;
            images = s.update_rows_again(upd, &rows)?;
            s.drop_rows(rows)
        })?;
        images.ok_or(error)
    }

    fn update_rows_again(&self, upd: &UpdateStmt, rows: &Evaluated<'_>) -> Result<Option<Images>, SqlError> {
        let (table, columns) = (&rows.plan.target, rows.plan.columns());
        match self.repeated_after_update(table, columns, &rows.capture) {
            Some(error) => {
                let several = rows.count > 1 || pockettsql_binder::binder::may_move_rows(&self.conn, table, upd);
                let lost = if several { self.lost_reference(table, columns, &rows.capture) } else { None };
                Err(lost.unwrap_or(error))
            }
            None => self.update_in_order(table, columns, &rows.capture, upd),
        }
    }

    /// The binder decides whether a write of one table evaluates the constants
    /// of OUTPUT first, and the plan decides it for a join.
    fn output_constants(
        &self, output: Option<&TransitionOutput>, rows: Option<&Evaluated<'_>>,
        bind: impl FnOnce() -> Result<pockettsql_binder::BoundWrite, SqlError>,
    ) -> Result<(), SqlError> {
        let Some(output) = output else { return Ok(()) };
        match rows {
            Some(rows) if rows.plan.evaluates_output => output.evaluate_constants(self),
            Some(_) => Ok(()),
            // A view has its own errors.
            None => bind().map_or(Ok(()), |bound| self.evaluate_constants(bound.startup.as_deref(), &bound.params, &self.conn)),
        }
    }

    fn write_output(
        &self, output: Option<&pockettsql_parser::OutputClause>, table: &TableMeta, event: TriggerEvent, has_triggers: bool,
        shown: &str, rows: Option<&Evaluated<'_>>,
    ) -> Result<Option<TransitionOutput>, SqlError> {
        let plan = rows.map(|r| r.plan);
        if has_triggers {
            return TransitionOutput::for_trigger(self, output, table, event, shown, plan);
        }
        output.map(|out| TransitionOutput::bind(
            self, out, table, None, Some(event), plan, plan.and_then(|p| p.visible.as_deref()))).transpose()
    }

    fn update_instead_of(
        &mut self, upd: &UpdateStmt, view: &TableMeta, triggers: Vec<TriggerMeta>, shown: &str, outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        pockettsql_binder::binder::validate_write_columns(upd.assignments.iter().map(|(name, _)| name))?;
        for (name, _) in &upd.assignments {
            view.columns.iter().find(|c| c.name.same_name(name))
                .ok_or_else(|| SqlError::invalid_column(name))?.validate_update(|| view.full_name(&self.current_db()))?;
        }
        let projection = TransitionOutput::for_trigger(self, upd.output.as_ref(), view, TriggerEvent::Update, shown, None)?;
        self.output_constants(projection.as_ref(), None, || bind_update(&UpdateStmt { output: listed(&upd.output), ..upd.clone() }, &self.conn, self))?;
        let select = |assignments: Option<&[(String, Expr)]>| build_target_select(
            &upd.target, upd.alias.as_deref(), &upd.from, &upd.ctes, &upd.where_clause, upd.top.as_ref(), &view.columns, assignments);
        let mut images = select(None)?;
        let changed = select(Some(&upd.assignments))?;
        let (SetExpr::Query(before), SetExpr::Query(after)) = (&mut images.body, changed.body) else {
            return Err(SqlError::internal("Missing UPDATE transition projection."));
        };
        // Both row images must use the same match, including TOP and volatile filters.
        before.projection.extend(after.projection);
        let mut deleted = self.run_bound_query(&bind_select(&images, &self.conn, self)?)?.rows;
        let inserted: Vec<_> = deleted.iter_mut().map(|row| row.split_off(view.columns.len())).collect();
        if let Some(out) = projection {
            out.emit(self, &inserted, &deleted, &[], outputs)?;
        }
        self.count_after(inserted.len(), outputs, |s, out| s.run_trigger_list(view, triggers, &inserted, &deleted, true, out))
    }

    fn modify_xml_columns(
        &mut self, upd: &UpdateStmt, target: &WriteTarget, outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let probe = DeleteStmt {
            hints: upd.hints.clone(),
            ctes: upd.ctes.clone(), top: upd.top.clone(), target: upd.target.clone(), alias: upd.alias.clone(),
            output: None, from: upd.from.clone(), where_clause: upd.where_clause.clone(), max_recursion: upd.max_recursion,
        };
        let plan = plan_delete(&probe, &self.conn, self)?;
        let (tm, key) = (&plan.target, plan.key);
        let rowids: Vec<i64> = {
            let mut stmt = self.conn.prepare(&format!("SELECT DISTINCT * FROM ({})", plan.sql)).map_err(|e| self.map_sqlite_err(e))?;
            let args = plan.params.iter().map(sql_value_to_sqlite_param);
            stmt.query_map(rusqlite::params_from_iter(args), |r| r.get(0))
                .and_then(Iterator::collect).map_err(|e| self.map_sqlite_err(e))?
        };
        let vars_map = self.collect_xml_vars();
        let mut modified = 0u64;
        for rid in &rowids {
            for (col_name, dml) in &upd.xml_modifies {
                let cmeta = tm
                    .columns
                    .iter()
                    .find(|c| c.name.same_name(col_name))
                    .ok_or_else(|| SqlError::invalid_column(col_name))?;
                let cur: Option<String> = self
                    .conn
                    .query_row(
                        &format!(
                            "SELECT {} FROM {} WHERE {key} = ?1",
                            sqlite_ident(&cmeta.name),
                            sqlite_ident(&tm.physical_name)
                        ),
                        params![rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?
                    .flatten();
                if let Some(xml_doc) = cur {
                    let next_xml =
                        pockettsql_catalog::xml::xml_modify(&xml_doc, dml, &vars_map)
                            .map_err(|e| SqlError::from_storage_function(&e).unwrap_or_else(|| SqlError::internal(e)))?;
                    self.conn
                        .execute(
                            &format!(
                                "UPDATE {} SET {} = ?1 WHERE {key} = ?2",
                                sqlite_ident(&tm.physical_name),
                                sqlite_ident(&cmeta.name)
                            ),
                            params![next_xml, rid],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                }
            }
            modified += 1;
        }
        if !upd.assignments.is_empty() {
            let rest = UpdateStmt { xml_modifies: Vec::new(), ..upd.clone() };
            return self.exec_update_rows(&rest, target, outputs);
        }
        self.rowcount = modified as i32;
        if !self.nocount {
            outputs.push(ExecOutput::RowCount { count: modified, is_select: false });
        }
        Ok(())
    }

    fn update_images(
        &self, meta: &TableMeta, bound: &pockettsql_binder::BoundWrite, update: &UpdateStmt,
    ) -> Result<Images, SqlError> {
        let key = meta.storage_rowid()?;
        let table = sqlite_table_ref(&meta.physical_name);
        let capture = format!("__pql_old_{}", uuid::Uuid::new_v4().simple());
        let columns = (0..meta.columns.len()).map(|i| format!("c{i}")).collect::<Vec<_>>().join(", ");
        let before = self.image_columns(meta, &update.output, "OLD.")?.join(", ");
        // Internal writes (notably rowversion maintenance) can touch the same
        // row again. Retain the first before-image and select only direct keys.
        self.conn.execute_batch(&format!(
            "CREATE TEMP TABLE {capture}(rid INTEGER PRIMARY KEY, {columns}, old_rid);
             CREATE TEMP TRIGGER {capture}_tr BEFORE UPDATE ON {table}
             BEGIN
                 INSERT INTO {capture} VALUES(NEW.{key}, {before}, OLD.{key}) ON CONFLICT(rid) DO NOTHING;
             END;"
        )).map_err(|e| self.map_sqlite_err(e))?;
        let mut direct = HashSet::new();
        let written = (|| {
            let sql = format!("{} RETURNING {key}", bound.sql);
            let mut stmt = self.conn.prepare(&sql).map_err(|e| self.map_sqlite_err(e))?;
            let args = bound.params.iter().map(sql_value_to_sqlite_param);
            let mut rows = stmt.query(rusqlite::params_from_iter(args)).map_err(|e| self.map_sqlite_err(e))?;
            while let Some(row) = rows.next().map_err(|e| self.map_sqlite_err_for_write(e, bound))? {
                let id: i64 = row.get(0).map_err(|e| self.map_sqlite_err(e))?;
                if !direct.insert(id) {
                    return Err(SqlError::internal("Duplicate UPDATE transition key."));
                }
            }
            Ok(())
        })();
        if let Err(error) = written {
            self.conn.execute_batch(&format!("DROP TRIGGER temp.{capture}_tr; DROP TABLE temp.{capture};"))
                .map_err(|e| self.map_sqlite_err(e))?;
            return Err(error);
        }
        let mut keys = Vec::with_capacity(direct.len());
        let mut inserted = Vec::with_capacity(direct.len());
        let mut deleted = Vec::with_capacity(direct.len());
        if !direct.is_empty() {
            // Read the stored post-image after internal storage triggers,
            // before SQL Server AFTER triggers. Drive lookups from the delta.
            let after = self.image_columns(meta, &update.output, "t.")?.join(", ");
            let sql = format!("SELECT d.*, {after} FROM temp.{capture} d CROSS JOIN {table} t WHERE t.{key}=d.rid");
            let mut stmt = self.conn.prepare(&sql).map_err(|e| self.map_sqlite_err(e))?;
            let mut rows = stmt.query([]).map_err(|e| self.map_sqlite_err(e))?;
            while let Some(row) = rows.next().map_err(|e| self.map_sqlite_err(e))? {
                let id: i64 = row.get(0).map_err(|e| self.map_sqlite_err(e))?;
                if !direct.remove(&id) {
                    continue;
                }
                let image = |start: usize| -> Result<Vec<SqlValue>, SqlError> {
                    meta.columns.iter().enumerate().map(|(i, c)| {
                        let raw = row.get_ref(start + i).map_err(|e| self.map_sqlite_err(e))?;
                        sqlite_value_to_sql_value(raw, &c.sql_type)
                    }).collect()
                };
                deleted.push(image(1)?);
                inserted.push(image(2 + meta.columns.len())?);
                // A key column can hold the row key, so an UPDATE can change it.
                keys.push(row.get(1 + meta.columns.len()).map_err(|e| self.map_sqlite_err(e))?);
            }
        }
        self.conn.execute_batch(&format!("DROP TRIGGER temp.{capture}_tr; DROP TABLE temp.{capture};"))
            .map_err(|e| self.map_sqlite_err(e))?;
        if !direct.is_empty() {
            return Err(SqlError::internal("Missing UPDATE transition row."));
        }
        Ok(Images { keys, inserted, deleted })
    }

    pub(super) fn exec_delete_rows(
        &mut self, del: &DeleteStmt, target: &WriteTarget, outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if let Some((view, triggers)) = &target.instead_of {
            let projection = TransitionOutput::for_trigger(
                self, del.output.as_ref(), view, TriggerEvent::Delete, &target.shown, None)?;
            self.output_constants(projection.as_ref(), None, || bind_delete(&DeleteStmt { output: listed(&del.output), ..del.clone() }, &self.conn, self))?;
            let select = build_target_select(
                &del.target, del.alias.as_deref(), &del.from, &del.ctes, &del.where_clause, del.top.as_ref(), &view.columns, None)?;
            let deleted = self.run_bound_query(&bind_select(&select, &self.conn, self)?)?.rows;
            if let Some(out) = projection {
                out.emit(self, &[], &deleted, &[], outputs)?;
            }
            return self.count_after(deleted.len(), outputs, |s, out| {
                s.run_trigger_list(view, triggers.clone(), &[], &deleted, true, out)
            });
        }
        if !target.planned {
            return self.write_deleted_rows(del, target, None, outputs);
        }
        let plan = plan_delete(del, &self.conn, self)?;
        self.with_write_scope(true, outputs, |s, out| {
            let rows = s.evaluate_rows(&plan)?;
            s.write_deleted_rows(del, target, Some(&rows), out)?;
            s.drop_rows(rows)
        })
    }

    fn write_deleted_rows(
        &mut self, del: &DeleteStmt, target: &WriteTarget, rows: Option<&Evaluated<'_>>, outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let has_triggers = match &target.table {
            Some(table) => self.table_has_triggers(table, TriggerEvent::Delete)?,
            None => false,
        };
        let written = rows.map(|r| &r.plan.target).or(target.table.as_ref());
        let table = written
            .filter(|_| has_triggers || (rows.is_some() && del.output.is_some()));
        let bind = |s: &Self, output| match rows {
            Some(rows) => Ok(rows.plan.delete(&rows.capture)),
            None => bind_delete(&DeleteStmt { output, ..del.clone() }, &s.conn, s),
        };
        let cascades = match written {
            Some(table) if del.output.as_ref().is_none_or(|out| out.into_table.is_some()) =>
                self.watch_cascades(table, &[TriggerEvent::Delete])?,
            _ => Default::default(),
        };
        let Some(table) = table else {
            let bound = bind(self, del.output.clone())?;
            return self.write_with_cascades(&bound, cascades, outputs);
        };
        let output = self.write_output(del.output.as_ref(), table, TriggerEvent::Delete, has_triggers, &target.shown, rows)?;
        let bound = bind(self, None)?;
        self.evaluate_constants(bound.startup.as_deref(), &bound.params, &self.conn)?;
        self.output_constants(output.as_ref(), rows, || bind(self, listed(&del.output)))?;
        let (keys, deleted) = self.deleted_images(table, &bound, del)?;
        let cascaded = self.cascaded_rows(cascades)?;
        self.rowcount = deleted.len() as i32;
        if let Some(out) = output {
            let source = self.source_rows(rows, &keys)?;
            out.emit(self, &[], &deleted, &source, outputs)?;
        }
        self.fire_cascaded(cascaded, outputs)?;
        if has_triggers {
            self.fire_triggers_for_event(table, TriggerEvent::Delete, &[], &deleted, outputs)?;
        }
        if !self.nocount {
            outputs.push(ExecOutput::RowCount { count: deleted.len() as u64, is_select: false });
        }
        Ok(())
    }

    fn write_with_cascades(
        &mut self, bound: &BoundWrite, cascades: Cascades, outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let start = outputs.len();
        self.run_bound_write(bound, outputs)?;
        self.finish_cascades(cascades, start, outputs)
    }

    fn finish_cascades(
        &mut self, cascades: Cascades, start: usize, outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let cascaded = self.cascaded_rows(cascades)?;
        if cascaded.is_empty() {
            return Ok(());
        }
        // The client gets the count of the statement after the triggers.
        let counted = (outputs.len() > start && matches!(outputs.last(), Some(ExecOutput::RowCount { .. })))
            .then(|| outputs.pop()).flatten();
        self.fire_cascaded(cascaded, outputs)?;
        outputs.extend(counted);
        Ok(())
    }

    fn deleted_images(&self, table: &TableMeta, bound: &BoundWrite, delete: &DeleteStmt) -> Result<(Vec<i64>, Vec<Vec<SqlValue>>), SqlError> {
        let columns = self.image_columns(table, &delete.output, "")?.join(", ");
        let mut stmt = self.conn.prepare(&format!("{} RETURNING {}, {columns}", bound.sql, table.storage_rowid()?))
            .map_err(|e| self.map_sqlite_err(e))?;
        let args = bound.params.iter().map(sql_value_to_sqlite_param);
        let mut rows = stmt.query(rusqlite::params_from_iter(args)).map_err(|e| self.map_sqlite_err(e))?;
        let (mut keys, mut deleted) = (Vec::new(), Vec::new());
        while let Some(row) = rows.next().map_err(|e| self.map_sqlite_err_for_write(e, bound))? {
            keys.push(row.get(0).map_err(|e| self.map_sqlite_err(e))?);
            deleted.push(table.columns.iter().enumerate().map(|(i, c)| {
                sqlite_value_to_sql_value(row.get_ref(i + 1).map_err(|e| self.map_sqlite_err(e))?, &c.sql_type)
            }).collect::<Result<Vec<_>, _>>()?);
        }
        Ok((keys, deleted))
    }

    /// Scan in clustered-key order, unless the filter selects rows by an index.
    fn ordered_rows(&self, plan: &RowPlan) -> Result<String, SqlError> {
        if !plan.sql.contains("/*order*/") {
            return Ok(plan.sql.clone());
        }
        let args = plan.params.iter().map(sql_value_to_sqlite_param);
        let step: String = self.conn.query_row(
            &format!("EXPLAIN QUERY PLAN {}", plan.sql), rusqlite::params_from_iter(args), |r| r.get(3),
        ).map_err(|e| self.map_sqlite_err(e))?;
        if step.starts_with("SEARCH") {
            return Ok(plan.sql.clone());
        }
        if !plan.order.is_empty() {
            return Ok(plan.sql.replacen("/*order*/", "NOT INDEXED", 1) + &plan.order);
        }
        let hint = match self.clustered_storage_index(&plan.target)? {
            Some(index) => format!("INDEXED BY {}", sqlite_ident(&index)),
            None => "NOT INDEXED".to_owned(),
        };
        Ok(plan.sql.replacen("/*order*/", &hint, 1))
    }

    /// The columns of the clustered key, each with whether it descends, and
    /// whether the key is unique. A heap has no columns.
    fn clustered_key(&self, table: &TableMeta) -> Result<(Vec<(String, bool)>, bool), SqlError> {
        if table.object_id < 0 {
            return Ok((self.temp_clustered_key(table).into_iter().map(|name| (name, false)).collect(), true));
        }
        let rows: Vec<(String, bool, bool)> = self.conn.prepare_cached(
            "SELECT c.name, k.is_descending_key, i.is_unique OR i.is_primary_key FROM main.__sys_indexes i
             JOIN main.__sys_index_columns k ON k.object_id=i.object_id AND k.index_id=i.index_id AND k.key_ordinal>0
             JOIN main.__sys_columns c ON c.object_id=k.object_id AND c.column_id=k.column_id
             WHERE i.object_id=?1 AND COALESCE(i.is_clustered,i.is_primary_key)=1 ORDER BY k.key_ordinal",
        ).and_then(|mut st| st.query_map([table.object_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
            .map_err(|e| self.map_sqlite_err(e))?;
        let unique = rows.iter().all(|row| row.2);
        Ok((rows.into_iter().map(|(name, descends, _)| (name, descends)).collect(), unique))
    }

    /// The order in which an AFTER trigger reads its rows. The server gives the
    /// rows of `inserted` and `deleted` last to first, as it wrote them: in the
    /// order of the clustered key, except for an INSERT of constants (`listed`).
    pub(super) fn transition_order(
        &self, table: &TableMeta, inserted: &[Vec<SqlValue>], deleted: &[Vec<SqlValue>], listed: bool,
    ) -> Result<[Vec<Vec<SqlValue>>; 2], SqlError> {
        let count = inserted.len().max(deleted.len());
        if count < 2 { return Ok([inserted.to_vec(), deleted.to_vec()]) }
        let (key, unique) = if listed { Default::default() } else { self.clustered_key(table)? };
        let places: Vec<_> = key.iter().filter_map(|(name, descends)| {
            let at = table.columns.iter().position(|c| c.name.same_name(name))?;
            Some((at, *descends, pockettsql_planner::stats::column_collation(&table.columns[at])))
        }).collect();
        let order = |rows: &[Vec<SqlValue>]| {
            let mut list: Vec<usize> = (0..rows.len()).collect();
            for (at, descends, collation) in places.iter().rev() {
                let value = |i: &usize| pockettsql_planner::SqlKey::from_sql_value(&rows[*i][*at], *collation);
                if *descends {
                    list.sort_by_cached_key(|i| std::cmp::Reverse(value(i)));
                } else {
                    list.sort_by_cached_key(value);
                }
            }
            list
        };
        let read = |rows: &[Vec<SqlValue>], order: &[usize]| order.iter().rev().filter_map(|i| rows.get(*i).cloned()).collect::<Vec<_>>();
        let before = order(if deleted.is_empty() { inserted } else { deleted });
        // Only a change of a unique key writes the new rows apart from the old ones.
        let after = if unique && !deleted.is_empty() && !inserted.is_empty() { order(inserted) } else { before.clone() };
        Ok([read(inserted, &after), read(deleted, &before)])
    }

    /// The SQLite index with the columns of the clustered key. None means that
    /// the row key has the same order, or that the table is a heap.
    fn clustered_storage_index(&self, table: &TableMeta) -> Result<Option<String>, SqlError> {
        let (key, _) = self.clustered_key(table)?;
        if key.is_empty() {
            return Ok(None);
        }
        let (schema, name) = table.physical_name.split_once('.')
            .unwrap_or((if table.object_id < 0 { "temp" } else { "main" }, &table.physical_name));
        let found = self.conn.prepare(
            "SELECT l.name, group_concat(lower(x.name), char(31)) FROM pragma_index_list(?1, ?2) l, pragma_index_xinfo(l.name, ?2) x
             WHERE x.key=1 AND l.partial=0 GROUP BY l.name",
        ).and_then(|mut st| st.query_map([name, schema], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>())
            .map_err(|e| self.map_sqlite_err(e))?;
        let key = key.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>().join("\u{1f}").to_lowercase();
        Ok(found.into_iter().find(|(_, columns)| columns.as_ref() == Some(&key)).map(|(name, _)| name))
    }
}
