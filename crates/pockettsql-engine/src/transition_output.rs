//! Evaluate OUTPUT over materialized transition rows using the ordinary
//! expression binder. Row images are parameters, never reads of the live table.
use pockettsql_types::collation::Name;
use crate::Session;
use pockettsql_binder::binder::{BoundOutputInto, bind_output_into, names_identity};
use pockettsql_binder::{
    BindContext, RowPlan, ScopeColumn, lower_expr, sql_value_to_sqlite_param, sqlite_value_to_sql_value,
};
use pockettsql_catalog::TableMeta;
use pockettsql_parser::TriggerEvent;
use pockettsql_parser::{Expr, OutputClause, SelectItem};
use pockettsql_types::{ColumnMeta, ExecOutput, ResultSet, SqlError, SqlValue};

pub(crate) struct TransitionOutput {
    sql: String,
    constants: Vec<SqlValue>,
    width: usize,
    columns: Vec<ColumnMeta>,
    into: Option<BoundOutputInto>,
    rows: Vec<Vec<SqlValue>>,
    startup: Option<Box<str>>,
    params: Vec<SqlValue>,
}

pub(crate) fn output_without_into(target: &str) -> SqlError {
    SqlError::new(334, 16, 1, format!(
        "The target table '{target}' of the DML statement cannot have any enabled triggers if the statement contains an OUTPUT clause without INTO clause."))
}

impl TransitionOutput {
    pub(crate) fn bind(
        session: &Session,
        out: &OutputClause,
        meta: &TableMeta,
        source: Option<(&[ScopeColumn], &pockettsql_parser::MergeStmt)>,
        event: Option<TriggerEvent>,
        joined: Option<&RowPlan>,
        // The names that a view, CTE or derived table shows for its base columns.
        visible: Option<&[(String, Option<String>)]>,
    ) -> Result<Self, SqlError> {
        let mut ctx = BindContext::new(session.conn(), session);
        let target = &meta.columns;
        ctx.output_object = Some(meta.object_id);
        let mut scope = Vec::new();
        let mut add =
            |qualifier: &str, name: &str, ty: &pockettsql_types::SqlType, nullable, is_identity, hidden, rowguid| {
                let slot = ctx.push_param(SqlValue::Null);
                // Keep slot offsets stable for the absent image without exposing it to name resolution.
                if qualifier.is_empty() {
                    return;
                }
                scope.push(ScopeColumn {
                    qualifier: Some(qualifier.to_owned()),
                    display_name: name.to_owned(),
                    physical_name: name.to_owned(),
                    sql_type: ty.clone(),
                    nullable,
                    is_identity,
                    hidden,
                    rowguid,
                    computed_sql: Some(format!("?{slot}")),
                });
            };
        let actions = source.map(|(_, merge)| crate::merge::action_events(merge)).unwrap_or_default();
        for (alias, absent) in [
            ("inserted", TriggerEvent::Delete),
            ("deleted", TriggerEvent::Insert),
        ] {
            for c in target {
                // A view, CTE or derived table shows its own names.
                let name = match visible {
                    Some(names) => names.iter().find(|(_, base)| base.as_ref() == Some(&c.name)).map(|(name, _)| name),
                    None => Some(&c.name),
                };
                add(
                    if event == Some(absent) || name.is_none() { "" } else { alias },
                    name.unwrap_or(&c.name),
                    &c.sql_type,
                    actions.contains(&absent) || c.nullable,
                    c.is_identity,
                    c.hidden,
                    c.rowguid,
                );
            }
        }
        for c in joined.map(|plan| plan.source.as_slice()).unwrap_or_default() {
            add(c.qualifier.as_deref().unwrap_or_default(), &c.display_name, &c.sql_type, c.nullable, false, c.hidden, c.rowguid);
        }
        if let Some((cols, merge)) = source {
            let missing = |clause: &pockettsql_parser::MergeWhen|
                matches!(clause, pockettsql_parser::MergeWhen::NotMatchedBySource { .. });
            let nullable = merge.when_clauses.iter().any(missing);
            let absent = merge.when_clauses.iter().all(missing);
            for c in cols {
                let qualifier = if absent { "" } else { c.qualifier.as_deref().unwrap_or_default() };
                add(qualifier, &c.display_name, &c.sql_type, nullable || c.nullable, c.is_identity, c.hidden, c.rowguid);
            }
            ctx.merge_action_slot = Some(ctx.push_param(SqlValue::Null));
        }
        for qualifier in ["inserted", "deleted"] {
            ctx.record_columns(qualifier, target);
        }
        let fixed = ctx.params.len();
        let mut projections = Vec::new();
        let mut columns = Vec::new();
        for item in &out.items {
            match item {
                SelectItem::Expr { expr, alias } => {
                    let bound = lower_expr(expr, &mut ctx, &scope)?;
                    let column = pockettsql_binder::binder::pseudocolumn(expr, &scope).map(|c| c.display_name.clone());
                    let name = alias.clone().or(column).unwrap_or_else(|| match expr {
                        Expr::CompoundIdent(parts) => parts.last().cloned().unwrap_or_default(),
                        Expr::Ident(name) => name.clone(),
                        Expr::DollarAction => "$action".into(),
                        _ => String::new(),
                    });
                    projections.push(bound.sql);
                    columns.push(ColumnMeta::new(name, bound.sql_type, bound.nullable, names_identity(expr, &scope))
                        .with_collation(ctx.text_collation(expr)));
                }
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                    let alias = match item {
                        SelectItem::QualifiedWildcard(q) => q.table_name(),
                        _ if event == Some(TriggerEvent::Delete) => "deleted",
                        _ => "inserted",
                    };
                    ctx.check_output_column(Some(alias))?;
                    let before = columns.len();
                    for c in scope.iter().filter(|c| !c.hidden && {
                        c.qualifier
                            .as_deref()
                            .is_some_and(|q| q.same_name(alias))
                    }) {
                        projections.push(c.sql_ref());
                        columns.push(ColumnMeta::new(
                            c.display_name.clone(),
                            c.sql_type.clone(),
                            c.nullable,
                            c.is_identity,
                        ).with_collation(ctx.column_collation(alias, &c.display_name)));
                    }
                    if before == columns.len() {
                        return Err(SqlError::new(
                            4104,
                            16,
                            1,
                            format!("Cannot bind '{alias}.*'."),
                        ));
                    }
                }
            }
        }
        let into = out
            .into_table
            .as_ref()
            .map(|(obj, names)| bind_output_into(obj, names, &columns, session.conn(), session))
            .transpose()?;
        let sql = format!("SELECT {}", projections.join(", "));
        session
            .conn()
            .prepare_cached(&sql)
            .map_err(|e| session.map_err(e))?;
        let startup = pockettsql_binder::binder::output_constants(&projections, fixed, &ctx.params);
        Ok(Self {
            params: if startup.is_some() { ctx.params.clone() } else { Vec::new() },
            startup,
            sql,
            columns,
            into,
            constants: ctx.params.split_off(fixed),
            width: target.len(),
            rows: Vec::new(),
        })
    }

    /// Fail on a constant of the list before the first row.
    pub(crate) fn evaluate_constants(&self, session: &Session) -> Result<(), SqlError> {
        session.evaluate_constants(self.startup.as_deref(), &self.params, session.conn())
    }

    pub(crate) fn for_trigger(
        session: &Session,
        output: Option<&OutputClause>,
        meta: &pockettsql_catalog::TableMeta,
        event: TriggerEvent,
        shown: &str,
        joined: Option<&RowPlan>,
    ) -> Result<Option<Self>, SqlError> {
        let Some(out) = output else {
            return Ok(None);
        };
        if out.into_table.is_none() && !session.nested_write {
            return Err(output_without_into(shown));
        }
        Self::bind(session, out, meta, None, Some(event), joined, joined.and_then(|p| p.visible.as_deref())).map(Some)
    }

    pub(crate) fn emit(
        mut self,
        session: &Session,
        inserted: &[Vec<SqlValue>],
        deleted: &[Vec<SqlValue>],
        source: &[Vec<SqlValue>],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<Option<i64>, SqlError> {
        let count = inserted.len().max(deleted.len());
        self.rows.reserve(count);
        let mut stmt = session
            .conn()
            .prepare_cached(&self.sql)
            .map_err(|e| session.map_err(e))?;
        for i in 0..count {
            self.push_bound(
                session,
                &mut stmt,
                inserted.get(i).map(Vec::as_slice),
                deleted.get(i).map(Vec::as_slice),
                source.get(i).map(|row| (row.as_slice(), None)),
            )?;
        }
        self.finish(session, outputs)
    }

    pub(crate) fn push(
        &mut self,
        session: &Session,
        new: Option<&[SqlValue]>,
        old: Option<&[SqlValue]>,
        source: Option<(&[SqlValue], &str)>,
    ) -> Result<(), SqlError> {
        let mut stmt = session
            .conn()
            .prepare_cached(&self.sql)
            .map_err(|e| session.map_err(e))?;
        self.push_bound(session, &mut stmt, new, old, source.map(|(values, action)| (values, Some(action))))
    }

    fn push_bound(
        &mut self,
        session: &Session,
        stmt: &mut rusqlite::Statement<'_>,
        new: Option<&[SqlValue]>,
        old: Option<&[SqlValue]>,
        source: Option<(&[SqlValue], Option<&str>)>,
    ) -> Result<(), SqlError> {
        let mut slot = 1;
        let mut bind = |value: &SqlValue| -> Result<(), SqlError> {
            // SQLite omits trailing unused parameters and leaves holes between numbered ones.
            if slot <= stmt.parameter_count() && stmt.parameter_name(slot).is_some() {
                stmt.raw_bind_parameter(slot, sql_value_to_sqlite_param(value))
                    .map_err(|e| session.map_err(e))?;
            }
            slot += 1;
            Ok(())
        };
        for image in [new, old] {
            if let Some(values) = image {
                if values.len() != self.width {
                    return Err(SqlError::internal("Invalid OUTPUT transition width."));
                }
                for value in values {
                    bind(value)?;
                }
            } else {
                for _ in 0..self.width {
                    bind(&SqlValue::Null)?;
                }
            }
        }
        if let Some((values, action)) = source {
            for value in values {
                bind(value)?;
            }
            if let Some(action) = action {
                bind(&SqlValue::String(action.to_owned()))?;
            }
        }
        for value in &self.constants {
            bind(value)?;
        }
        let mut rows = stmt.raw_query();
        let row = rows
            .next()
            .map_err(|e| session.map_err(e))?
            .ok_or_else(|| SqlError::internal("Missing OUTPUT row."))?;
        let mut result = Vec::with_capacity(self.columns.len());
        for (i, col) in self.columns.iter().enumerate() {
            let raw = row.get_ref(i).map_err(|e| session.map_err(e))?;
            result.push(sqlite_value_to_sql_value(raw, &col.sql_type)?);
        }
        self.rows.push(result);
        Ok(())
    }

    pub(crate) fn finish(
        self,
        session: &Session,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<Option<i64>, SqlError> {
        if let Some(target) = self.into {
            session.insert_output_rows(&target, &self.rows)
        } else {
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: self.columns,
                rows: self.rows,
            }));
            Ok(None)
        }
    }
}
