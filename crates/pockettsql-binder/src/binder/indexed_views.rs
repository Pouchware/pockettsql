//! Indexes on views. The view keeps no rows of its own: its index is an
//! entry of the catalog, and each write checks that the keys stay unique.

use pockettsql_types::collation::Name;
use pockettsql_parser::{CreateIndexStmt, JoinType};
use rusqlite::params;

use super::*;
use super::group_windows::children;
use super::grouping::{has_aggregate, has_subquery, has_window, is_aggregate_name};

pub struct IndexedView<'a> {
    pub database: &'a str,
    pub object_id: i64,
    pub schema: &'a str,
    pub name: &'a str,
    /// The columns of CREATE VIEW, which can be empty.
    pub columns: &'a [String],
    pub query: &'a SelectStmt,
}

fn storage(e: rusqlite::Error) -> SqlError {
    SqlError::internal(e.to_string())
}

fn factors<'a>(from: &'a [TableRef], out: &mut Vec<(&'a TableFactor, JoinType)>) {
    fn one<'a>(factor: &'a TableFactor, by: JoinType, out: &mut Vec<(&'a TableFactor, JoinType)>) {
        match factor {
            TableFactor::Nested(inner) => tree(inner, by, out),
            _ => out.push((factor, by)),
        }
    }
    fn tree<'a>(t: &'a TableRef, by: JoinType, out: &mut Vec<(&'a TableFactor, JoinType)>) {
        one(&t.factor, by, out);
        for join in &t.joins {
            one(&join.right, join.join_type, out);
        }
    }
    for t in from {
        tree(t, JoinType::Inner, out);
    }
}

/// The aggregates of an expression: name, DISTINCT and argument.
fn aggregates(e: &mut Expr, out: &mut Vec<(String, bool, Option<Expr>)>) {
    if let Expr::FunctionCall { name, distinct, args, over: None, .. } = e
        && name.parts.len() == 1 && is_aggregate_name(name.table_name())
    {
        let arg = match args.first() {
            Some(FunctionArg::Expr(e)) => Some(e.clone()),
            _ => None,
        };
        out.push((name.table_name().to_ascii_uppercase(), *distinct, arg));
        return;
    }
    for child in children(e) {
        aggregates(child, out);
    }
}

fn projected(query: &QuerySpec) -> Vec<Expr> {
    query.projection.iter().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr.clone()),
        _ => None,
    }).collect()
}

/// The names of the columns, in the order of the SELECT list.
fn output_names(view: &IndexedView<'_>, query: &QuerySpec) -> Vec<String> {
    if !view.columns.is_empty() {
        return view.columns.to_vec();
    }
    query.projection.iter().map(|item| match item {
        SelectItem::Expr { alias: Some(alias), .. } => alias.clone(),
        SelectItem::Expr { expr: Expr::Ident(name), .. } => name.clone(),
        SelectItem::Expr { expr: Expr::CompoundIdent(parts), .. } => parts.last().cloned().unwrap_or_default(),
        _ => String::new(),
    }).collect()
}

fn column_name(e: &Expr) -> Option<&str> {
    match e {
        Expr::Ident(name) => Some(name),
        Expr::CompoundIdent(parts) => parts.last().map(String::as_str),
        _ => None,
    }
}

fn same_column(a: &Expr, b: &Expr) -> bool {
    a == b || matches!((column_name(a), column_name(b)), (Some(a), Some(b)) if a.same_name(b))
}

impl IndexedView<'_> {
    fn shown(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }

    fn error(&self, number: i32, reason: &str) -> SqlError {
        SqlError::new(number, 16, 1, format!("Cannot create index on view \"{}.{}\" {reason}", self.database, self.shown()))
    }

    /// The rules for the query of a view with a clustered index.
    fn check_query(&self, index: &str, conn: &Connection, vars: &dyn SessionVarsView) -> Result<(), SqlError> {
        let full = format!("{}.{}", self.database, self.shown());
        if let Some(cte) = self.query.ctes.first() {
            return Err(self.error(10137, &format!(
                "because it references common table expression \"{}\". Views referencing common table expressions cannot be indexed. Consider not indexing the view, or removing the common table expression from the view definition.", cte.name)));
        }
        let mut body = &self.query.body;
        while let SetExpr::Parenthesized(inner) = body {
            body = &inner.body;
        }
        let SetExpr::Query(query) = body else {
            return Err(SqlError::new(10116, 16, 1, format!(
                "Cannot create index on view '{full}' because it contains one or more UNION, INTERSECT, or EXCEPT operators. Consider creating a separate indexed view for each query that is an input to the UNION, INTERSECT, or EXCEPT operators of the original view.")));
        };
        let mut sources = Vec::new();
        factors(&query.from, &mut sources);
        let mut seen: Vec<&ObjectName> = Vec::new();
        for (source, join) in &sources {
            match join {
                JoinType::Left | JoinType::Right | JoinType::Full => return Err(self.error(10113,
                    "because it uses a LEFT, RIGHT, or FULL OUTER join, and no OUTER joins are allowed in indexed views. Consider using an INNER join instead.")),
                JoinType::CrossApply | JoinType::OuterApply => return Err(self.error(10142,
                    "because it contains an APPLY. Consider not indexing the view, or removing APPLY.")),
                JoinType::Inner | JoinType::Cross => {}
            }
            match source {
                TableFactor::Derived { alias, .. } => return Err(self.error(10109, &format!(
                    "because it references derived table \"{alias}\" (defined by SELECT statement in FROM clause). Consider removing the reference to the derived table or not indexing the view."))),
                TableFactor::Pivot { .. } => return Err(self.error(10114,
                    "because it uses the PIVOT operator. Consider not indexing this view.")),
                TableFactor::Unpivot { .. } => return Err(self.error(10115,
                    "because it uses the UNPIVOT operator. Consider not indexing this view.")),
                TableFactor::Table { name, .. } => {
                    let schema = name.schema_name().unwrap_or("dbo");
                    if find_module(conn, schema, name.table_name(), Some("V"))?.is_some() {
                        return Err(SqlError::new(1937, 16, 1, format!(
                            "Cannot create index on view '{full}' because it references another view '{}'. Consider expanding referenced view's definition by hand in indexed view definition.", name.display())));
                    }
                    if seen.iter().any(|other| other.table_name().same_name(name.table_name())
                        && other.schema_name().unwrap_or("dbo").same_name(schema))
                    {
                        return Err(SqlError::new(1947, 16, 1, format!(
                            "Cannot create index on view \"{full}\". The view contains a self join on \"{}.{}\".", self.database, name.display())));
                    }
                    seen.push(name);
                }
                _ => {}
            }
        }
        let mut list = projected(query);
        let conditions = || query.where_clause.iter().chain(query.from.iter().flat_map(|t| t.joins.iter().filter_map(|j| j.on.as_ref())));
        let mut every: Vec<Expr> = list.iter().chain(conditions()).chain(&query.group_by).chain(&query.having).cloned().collect();
        if every.iter_mut().any(has_subquery) {
            return Err(self.error(10127,
                "because it contains one or more subqueries. Consider changing the view to use only joins instead of subqueries. Alternatively, consider not indexing this view."));
        }
        if every.iter_mut().any(has_window) {
            return Err(self.error(10143,
                "because it contains a ranking or aggregate window function. Remove the function from the view definition or, alternatively, do not index the view."));
        }
        let mut used = Vec::new();
        for item in &mut list {
            aggregates(item, &mut used);
        }
        for (name, distinct, _) in &used {
            if name == "COUNT" {
                return Err(self.error(10136, "because it uses the aggregate COUNT. Use COUNT_BIG instead."));
            }
            if !matches!(name.as_str(), "SUM" | "COUNT_BIG") {
                return Err(self.error(10125, &format!(
                    "because it uses aggregate \"{name}\". Consider eliminating the aggregate, not indexing the view, or using alternate aggregates. For example, for AVG substitute SUM and COUNT_BIG, or for COUNT, substitute COUNT_BIG.")));
            }
            if *distinct {
                return Err(self.error(10126, &format!(
                    "because it uses aggregate \"{name}\" with the DISTINCT keyword. Consider not indexing this view or eliminating DISTINCT. Consider use of a GROUP BY or COUNT_BIG(*) view to simulate DISTINCT on grouping columns.")));
            }
        }
        if query.group_by_sets.is_some() {
            return Err(self.error(10119, "because it contains a CUBE, ROLLUP, or GROUPING SETS operator. Consider not indexing this view."));
        }
        if query.having.is_some() {
            return Err(self.error(10121, "because it contains a HAVING clause. Consider removing the HAVING clause."));
        }
        if query.top.is_some() || self.query.offset.is_some() || self.query.fetch.is_some() {
            return Err(self.error(10101,
                "because it contains the TOP or OFFSET keyword. Consider removing the TOP or OFFSET or not indexing the view."));
        }
        if query.distinct {
            return Err(self.error(10100,
                "because it contains the DISTINCT keyword. Consider removing DISTINCT from the view or not indexing the view. Alternatively, consider replacing DISTINCT with GROUP BY or COUNT_BIG(*) to simulate DISTINCT on grouping columns."));
        }
        if let Some(function) = self.nondeterministic(conn)? {
            return Err(SqlError::new(1949, 16, 1, format!(
                "Cannot create index on view '{full}'. The function '{function}' yields nondeterministic results. Use a deterministic system function, or modify the user-defined function to return deterministic results.")));
        }
        if query.group_by.is_empty() && used.is_empty() {
            return Ok(());
        }
        if list.iter_mut().any(|e| {
            let plain = query.group_by.iter().any(|key| same_column(key, e))
                || matches!(e, Expr::FunctionCall { name, over: None, .. } if is_aggregate_name(name.table_name()));
            !plain && (has_aggregate(e) || column_name(e).is_none())
        }) {
            return Err(SqlError::new(8668, 16, 0, format!(
                "Cannot create the clustered index '{index}' on view '{full}' because the select list of the view contains an expression on result of aggregate function or grouping column. Consider removing expression on result of aggregate function or grouping column from select list.")));
        }
        if !query.group_by.iter().all(|key| list.iter().any(|e| same_column(key, e))) {
            return Err(SqlError::new(8660, 16, 0, format!(
                "Cannot create the clustered index \"{index}\" on view \"{full}\" because the select list of the view definition does not include all columns in the GROUP BY clause. Consider adding these columns to the select list.")));
        }
        if !used.iter().any(|(name, _, argument)| name == "COUNT_BIG" && argument.is_none()) {
            return Err(SqlError::new(10138, 16, 1, format!(
                "Cannot create index on view '{full}' because its select list does not include a proper use of COUNT_BIG. Consider adding COUNT_BIG(*) to select list.")));
        }
        for (name, _, argument) in &used {
            let Some(argument) = argument.as_ref().filter(|_| name == "SUM") else { continue };
            let mut summed = query.clone();
            summed.group_by.clear();
            summed.projection = vec![SelectItem::Expr { expr: argument.clone(), alias: Some("summed".into()) }];
            let select = SelectStmt { body: SetExpr::Query(summed), order_by: Vec::new(), ..self.query.clone() };
            if bind_select(&select, conn, vars)?.columns.first().is_some_and(|c| c.nullable) {
                return Err(SqlError::new(8662, 16, 0, format!(
                    "Cannot create the clustered index \"{index}\" on view \"{full}\" because the view references an unknown value (SUM aggregate of nullable expression). Consider referencing only non-nullable values in SUM. ISNULL() may be useful for this.")));
            }
        }
        Ok(())
    }

    fn nondeterministic(&self, conn: &Connection) -> Result<Option<String>, SqlError> {
        let text: String = conn.query_row("SELECT definition FROM __sys_modules WHERE object_id = ?1", [self.object_id], |r| r.get(0))
            .map_err(storage)?;
        Ok(pockettsql_parser::definition::nondeterministic_call(&text))
    }

    /// Add the index to the catalog. The caller checks that the keys are unique.
    pub fn create_index(&self, conn: &Connection, vars: &dyn SessionVarsView, stmt: &CreateIndexStmt) -> Result<(), SqlError> {
        let shown = stmt.table.display();
        let columns: Vec<(i64, String, SqlType)> = conn
            .prepare("SELECT column_id, name, type_spec FROM __sys_columns WHERE object_id = ?1 ORDER BY column_id")
            .and_then(|mut st| st.query_map([self.object_id], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?)))?.collect::<Result<Vec<_>, _>>())
            .map_err(storage)?.into_iter()
            .map(|(id, name, spec)| (id, name, SqlType::deserialize_spec(&spec).unwrap_or(SqlType::SqlVariant))).collect();
        let find = |name: &str| columns.iter().find(|(_, known, _)| known.same_name(name)).ok_or_else(|| SqlError::new(1911, 16, 1, format!(
            "Column name '{name}' does not exist in the target table or view.")));
        let mut keys = Vec::new();
        for key in &stmt.columns {
            keys.push((find(column_name(&key.expr).unwrap_or_default())?, !key.asc));
        }
        let included = stmt.included_columns.iter().map(|name| find(name)).collect::<Result<Vec<_>, _>>()?;
        if stmt.where_clause.is_some() {
            return Err(SqlError::new(10610, 16, 1, format!(
                "Filtered index '{}' cannot be created on object '{shown}' because it is not a user table. Filtered indexes are only supported on tables. If you are trying to create a filtered index on a view, consider creating an indexed view with the filter expression incorporated in the view definition.", stmt.name)));
        }
        let existing: Vec<(i64, String)> = conn
            .prepare("SELECT index_id, name FROM __sys_indexes WHERE object_id = ?1 ORDER BY index_id")
            .and_then(|mut st| st.query_map([self.object_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).map_err(storage)?;
        if stmt.clustered && !stmt.unique {
            return Err(SqlError::new(1941, 16, 1, format!(
                "Cannot create nonunique clustered index on view '{shown}' because only unique clustered indexes are allowed. Consider creating unique clustered index instead.")));
        }
        match existing.iter().find(|(id, _)| *id == 1) {
            Some((_, clustered)) if stmt.clustered => return Err(SqlError::new(1902, 16, 3, format!(
                "Cannot create more than one clustered index on view '{shown}'. Drop the existing clustered index '{clustered}' before creating another."))),
            None if !stmt.clustered => return Err(SqlError::new(1940, 16, 1, format!(
                "Cannot create index on view '{shown}'. It does not have a unique clustered index."))),
            _ => {}
        }
        if existing.iter().any(|(_, name)| name.same_name(&stmt.name)) {
            return Err(SqlError::new(1913, 16, 1, format!(
                "The operation failed because an index or statistics with name '{}' already exists on view '{shown}'.", stmt.name)));
        }
        if stmt.clustered {
            self.check_query(&stmt.name, conn, vars)?;
        }
        for ((_, name, ty), _) in &keys {
            if matches!(ty, SqlType::Float | SqlType::Real) && !self.is_stored(name) {
                return Err(SqlError::new(1901, 16, 1, format!(
                    "Cannot create index or statistics '{}' on view '{shown}' because key column '{name}' is imprecise, computed and not persisted. Consider removing reference to column in view index or statistics key or changing column to be precise. If column is computed in base table consider marking it PERSISTED there.", stmt.name)));
            }
            if !crate::ddl::is_key_type(ty) {
                return Err(SqlError::new(1919, 16, 1, format!(
                    "Column '{name}' in table '{shown}' is of a type that is invalid for use as a key column in an index.")));
            }
        }
        let id = if stmt.clustered { 1 } else { (2..).find(|id| existing.iter().all(|(used, _)| used != id)).unwrap_or(2) };
        conn.execute(
            "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, columns_json, is_clustered, ignore_dup_key)
             VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, ?6, ?7)",
            params![self.object_id, id, stmt.name, stmt.unique,
                keys.iter().map(|((_, name, _), _)| name.as_str()).collect::<Vec<_>>().join(","), stmt.clustered, stmt.ignore_dup_key])
            .map_err(storage)?;
        let entries = keys.iter().enumerate().map(|(i, ((column, ..), descending))| (*column, i + 1, *descending, false))
            .chain(included.iter().map(|(column, ..)| (*column, 0, false, true)));
        for (at, (column, ordinal, descending, included)) in entries.enumerate() {
            conn.execute(
                "INSERT OR REPLACE INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key, is_included_column)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![self.object_id, id, at as i64 + 1, column, ordinal as i64, descending, included]).map_err(storage)?;
        }
        Ok(())
    }

    fn block(&self) -> Option<&QuerySpec> {
        match &self.query.body {
            SetExpr::Query(query) => Some(query),
            _ => None,
        }
    }

    /// Whether the column is one of a table and no expression.
    fn is_stored(&self, name: &str) -> bool {
        self.block().is_some_and(|query| output_names(self, query).iter().zip(projected(query))
            .any(|(known, e)| known.same_name(name) && column_name(&e).is_some()))
    }

    /// Whether the definition alone shows that no two rows have the same keys:
    /// they are the groups, or they select one row of each table.
    pub fn proves_unique(&self, conn: &Connection, keys: &[String]) -> Result<bool, SqlError> {
        let Some(query) = self.block() else { return Ok(false) };
        let names = output_names(self, query);
        let list = projected(query);
        let key_exprs: Vec<&Expr> = names.iter().zip(&list)
            .filter(|(name, _)| keys.iter().any(|key| key.same_name(name))).map(|(_, e)| e).collect();
        if !query.group_by.is_empty() {
            return Ok(query.group_by.iter().all(|key| key_exprs.iter().any(|e| same_column(key, e))));
        }
        let mut sources = Vec::new();
        factors(&query.from, &mut sources);
        let mut tables = Vec::new();
        for (source, _) in sources {
            let TableFactor::Table { name, alias, .. } = source else { return Ok(false) };
            let Some(meta) = find_table(conn, name.schema_name().unwrap_or("dbo"), name.table_name())? else { return Ok(false) };
            tables.push((alias.as_deref().unwrap_or(name.table_name()), meta));
        }
        let locate = |e: &Expr| -> Option<(usize, String)> {
            let (qualifier, name) = match e {
                Expr::Ident(name) => (None, name),
                Expr::CompoundIdent(parts) => (parts.iter().rev().nth(1), parts.last()?),
                _ => return None,
            };
            tables.iter().position(|(alias, meta)| qualifier.is_none_or(|q| q.same_name(alias))
                && meta.columns.iter().any(|c| c.name.same_name(name))).map(|at| (at, name.clone()))
        };
        // The columns whose value follows from the keys.
        let mut fixed: Vec<(usize, String)> = key_exprs.into_iter().filter_map(locate).collect();
        let mut equal = Vec::new();
        fn conjuncts(e: &Expr, out: &mut Vec<(Expr, Expr)>) {
            if let Expr::BinaryOp { op, left, right } = e {
                match op {
                    pockettsql_parser::BinaryOp::And => {
                        conjuncts(left, out);
                        conjuncts(right, out);
                    }
                    pockettsql_parser::BinaryOp::Eq => out.push(((**left).clone(), (**right).clone())),
                    _ => {}
                }
            }
        }
        fn conditions<'a>(t: &'a TableRef, out: &mut Vec<&'a Expr>) {
            for factor in std::iter::once(&t.factor).chain(t.joins.iter().map(|j| &j.right)) {
                if let TableFactor::Nested(inner) = factor {
                    conditions(inner, out);
                }
            }
            out.extend(t.joins.iter().filter_map(|j| j.on.as_ref()));
        }
        let mut found: Vec<&Expr> = query.where_clause.iter().collect();
        for t in &query.from {
            conditions(t, &mut found);
        }
        for e in found {
            conjuncts(e, &mut equal);
        }
        let mut unique = Vec::new();
        for (_, meta) in &tables {
            let indexes: Vec<String> = conn.prepare_cached(
                "SELECT json_group_array(c.name) FROM __sys_indexes i
                 JOIN __sys_index_columns k ON k.object_id = i.object_id AND k.index_id = i.index_id AND k.key_ordinal > 0
                 JOIN __sys_columns c ON c.object_id = k.object_id AND c.column_id = k.column_id
                 WHERE i.object_id = ?1 AND i.is_unique = 1 AND i.is_disabled = 0 AND COALESCE(i.has_filter, 0) = 0
                 GROUP BY i.index_id")
                .and_then(|mut st| st.query_map([meta.object_id], |r| r.get(0))?.collect()).map_err(storage)?;
            unique.push(indexes.iter().filter_map(|names| serde_json::from_str::<Vec<String>>(names).ok()).collect::<Vec<_>>());
        }
        let mut selected = vec![false; tables.len()];
        loop {
            let mut changed = false;
            let has = |fixed: &[(usize, String)], at: usize, name: &str| fixed.iter().any(|(t, n)| *t == at && n.same_name(name));
            for (a, b) in &equal {
                for (a, b) in [(a, b), (b, a)] {
                    let Some((at, name)) = locate(b) else { continue };
                    let known = match locate(a) {
                        Some((from, source)) => selected[from] || has(&fixed, from, &source),
                        None => matches!(a, Expr::Int(_) | Expr::String { .. }),
                    };
                    if known && !has(&fixed, at, &name) {
                        fixed.push((at, name));
                        changed = true;
                    }
                }
            }
            for at in 0..tables.len() {
                if !selected[at] && unique[at].iter().any(|columns| columns.iter().all(|c| has(&fixed, at, c))) {
                    selected[at] = true;
                    changed = true;
                }
            }
            if !changed {
                return Ok(selected.iter().all(|s| *s));
            }
        }
    }
}
