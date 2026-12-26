use pockettsql_types::collation::Name;
use super::format_mstvf::*;
use super::helpers::*;
use super::*;

// Nested execution can deliver SQL errors as protocol events even when
// dispatch itself succeeds. Never install cursor state from a failed batch.
fn cursor_result(events: Vec<ExecOutput>) -> Result<ResultSet, SqlError> {
    let mut result = None;
    for event in events {
        match event {
            ExecOutput::Error(err) => return Err(err),
            ExecOutput::ResultSet(rs) if result.is_none() => result = Some(rs),
            _ => {}
        }
    }
    result.ok_or_else(|| SqlError::new(16945, 16, 1, "The cursor was not declared."))
}

fn cursor_int(params: &[RpcParam], name: &str, pos: usize, default: Option<i32>) -> Result<i32, SqlError> {
    let Some(p) = find_param(params, name, pos) else {
        return default.ok_or_else(|| SqlError::invalid_syntax(format!("Missing @{name}.")));
    };
    let v = p.value.as_i64()?.ok_or_else(|| SqlError::invalid_syntax(format!("NULL @{name}.")))?;
    i32::try_from(v).map_err(|_| SqlError::arithmetic_overflow("int"))
}

impl Session {
    pub(super) fn run_sp_cursoropen(
        &mut self,
        params: &[RpcParam],
        is_prepexec: bool,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        // sp_cursoropen(@cursor OUT, @stmt [, @scrollopt [, @ccopt [, @rowcount OUT [, @params, @p...]]]])
        // sp_cursorprepexec(@handle OUT, @cursor OUT, @params, @stmt [, @scrollopt [, @ccopt [, @rowcount OUT [, @p...]]]])
        let stmt_idx = if is_prepexec { 3 } else { 1 };
        let params_idx = if is_prepexec { 2 } else { 5 };
        let cursor_idx = if is_prepexec { 1 } else { 0 };
        let rowcount_idx = if is_prepexec { 6 } else { 4 };

        let stmt_sql = find_param(params, "stmt", stmt_idx)
            .ok_or_else(|| SqlError::invalid_syntax("sp_cursoropen requires @stmt."))?
            .value
            .to_display_string();
        let pdef = find_param(params, "params", params_idx)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();

        let prepared = is_prepexec.then(|| super::rpc_dispatch::reserve_handle(&mut self.cold_mut().next_prep_handle)).transpose()?;
        let mut query_out = Vec::new();
        if !pdef.is_empty() {
            let mut synth = vec![
                RpcParam::simple(
                    Some("@statement".into()),
                    SqlValue::String(stmt_sql.clone()),
                    SqlType::NVarChar(None),
                    false,
                ),
                RpcParam::simple(
                    Some("@params".into()),
                    SqlValue::String(pdef.clone()),
                    SqlType::NVarChar(None),
                    false,
                ),
            ];
            let bound_start = params_idx + 1;
            if is_prepexec {
                if params.len() > 7 {
                    synth.extend(params.iter().skip(7).cloned());
                }
            } else if params.len() > bound_start {
                synth.extend(params.iter().skip(bound_start).cloned());
            }
            self.run_sp_executesql_rpc(&synth, &mut query_out)?;
        } else {
            query_out = self.execute_batch(&stmt_sql)?;
        }

        let rs = cursor_result(query_out)?;
        let total_rows = i32::try_from(rs.rows.len()).map_err(|_| SqlError::arithmetic_overflow("int"))?;
        let cursor_handle = super::rpc_dispatch::reserve_handle(&mut self.cold_mut().next_api_cursor_handle)?;
        self.cold_mut().api_cursors.insert(
            cursor_handle,
            ApiCursorState {
                stmt_sql: stmt_sql.clone(),
                columns: rs.columns,
                rows: rs.rows,
                pos: 0,
                last_start: 0,
            },
        );

        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        if let Some(prep_handle) = prepared {
            self.cold_mut().api_prepared_cursors.insert(prep_handle, (pdef, stmt_sql));
            let hname = params
                .first()
                .and_then(|p| p.name.clone())
                .unwrap_or_else(|| "@handle".into());
            outputs.push(ExecOutput::ReturnValue {
                name: hname,
                sql_type: SqlType::Int,
                value: SqlValue::Int(prep_handle),
            });
        }
        let cursor_name = params
            .get(cursor_idx)
            .and_then(|p| p.name.clone())
            .unwrap_or_else(|| "@cursor".into());
        outputs.push(ExecOutput::ReturnValue {
            name: cursor_name,
            sql_type: SqlType::Int,
            value: SqlValue::Int(cursor_handle),
        });
        if let Some(rc_param) = find_param(params, "rowcount", rowcount_idx)
            && rc_param.is_output
        {
            outputs.push(ExecOutput::ReturnValue {
                name: rc_param
                    .name
                    .clone()
                    .unwrap_or_else(|| "@rowcount".into()),
                sql_type: SqlType::Int,
                value: SqlValue::Int(total_rows),
            });
        }
        Ok(())
    }

    pub(super) fn run_sp_cursorfetch(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let cursor_handle = cursor_int(params,"cursor",0,None)?;
        let fetchtype = cursor_int(params,"fetchtype",1,Some(2))?;
        let rownum = i64::from(cursor_int(params,"rownum",2,Some(1))?);
        let nrows = usize::try_from(cursor_int(params,"nrows",3,Some(1))?)
            .map_err(|_| SqlError::invalid_syntax("Negative cursor fetch count."))?;

        let Some(st) = self.cold_mut().api_cursors.get_mut(&cursor_handle) else {
            return Err(SqlError::new(
                16943,
                16,
                1,
                format!("Could not complete cursor operation because handle {cursor_handle} does not exist."),
            ));
        };

        let total = st.rows.len();
        let (start, end, next_pos) = match fetchtype {
            1 => {
                // FIRST
                let e = nrows.min(total);
                (0, e, e)
            }
            4 => {
                // PREV: return up to nrows strictly before current fetch window
                let e = st.last_start.min(total);
                let s = e.saturating_sub(nrows);
                (s, e, e)
            }
            8 => {
                // LAST
                let s = total.saturating_sub(nrows);
                (s, total, total)
            }
            16 => {
                // ABSOLUTE (1-based)
                let s = if rownum >= 1 {
                    ((rownum - 1) as usize).min(total)
                } else if rownum < 0 {
                    total.saturating_sub((-rownum) as usize)
                } else {
                    total
                };
                let e = s.saturating_add(nrows).min(total);
                (s, e, e)
            }
            32 => {
                // RELATIVE (from start of current fetch window)
                let base = st.last_start as i64 + rownum;
                let s = if base <= 0 { 0 } else { (base as usize).min(total) };
                let e = s.saturating_add(nrows).min(total);
                (s, e, e)
            }
            2 => {
                // NEXT
                let s = st.pos.min(total);
                let e = s.saturating_add(nrows).min(total);
                (s, e, e)
            }
            _ => return Err(SqlError::new(50000,16,1,"Unsupported sp_cursorfetch operation.")),
        };
        st.last_start = start;
        st.pos = next_pos;
        let sliced = if start < end {
            st.rows[start..end].to_vec()
        } else {
            Vec::new()
        };
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: st.columns.clone(),
            rows: sliced,
        }));
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    pub(super) fn run_sp_cursorclose(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let handle = cursor_int(params,"cursor",0,None)?;
        if self.cold_mut().api_cursors.remove(&handle).is_none() {
            return Err(SqlError::new(16943,16,1,"Cursor handle does not exist."));
        }
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    pub(super) fn run_sp_cursorprepare(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        // sp_cursorprepare(@prepared_handle OUT, @params, @stmt [, @options [, @scrollopt [, @ccopt]]])
        let pdef = find_param(params, "params", 1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let stmt_sql = find_param(params, "stmt", 2)
            .ok_or_else(|| SqlError::invalid_syntax("sp_cursorprepare requires @stmt."))?
            .value
            .to_display_string();
        let _ = parse_batch(&stmt_sql)?;
        let handle = super::rpc_dispatch::reserve_handle(&mut self.cold_mut().next_prep_handle)?;
        self.cold_mut().api_prepared_cursors.insert(handle, (pdef, stmt_sql));
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        let out_name = params
            .first()
            .and_then(|p| p.name.clone())
            .unwrap_or_else(|| "@prepared_handle".into());
        outputs.push(ExecOutput::ReturnValue {
            name: out_name,
            sql_type: SqlType::Int,
            value: SqlValue::Int(handle),
        });
        Ok(())
    }

    pub(super) fn run_sp_cursorexecute(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        // sp_cursorexecute(@prepared_handle, @cursor OUT [, @scrollopt [, @ccopt [, @rowcount OUT [, @p...]]]])
        let prep_handle = cursor_int(params,"prepared_handle",0,None)?;
        let (pdef, stmt_sql) = self
            .cold()
            .api_prepared_cursors
            .get(&prep_handle)
            .cloned()
            .ok_or_else(|| {
                SqlError::new(
                    16943,
                    16,
                    1,
                    format!("Prepared cursor handle {prep_handle} does not exist."),
                )
            })?;
        let mut query_out = Vec::new();
        if !pdef.is_empty() {
            let mut synth = vec![
                RpcParam::simple(
                    Some("@statement".into()),
                    SqlValue::String(stmt_sql.clone()),
                    SqlType::NVarChar(None),
                    false,
                ),
                RpcParam::simple(
                    Some("@params".into()),
                    SqlValue::String(pdef),
                    SqlType::NVarChar(None),
                    false,
                ),
            ];
            if params.len() > 5 {
                synth.extend(params.iter().skip(5).cloned());
            }
            self.run_sp_executesql_rpc(&synth, &mut query_out)?;
        } else {
            query_out = self.execute_batch(&stmt_sql)?;
        }
        let rs = cursor_result(query_out)?;
        let total_rows = i32::try_from(rs.rows.len()).map_err(|_| SqlError::arithmetic_overflow("int"))?;
        let cursor_handle = super::rpc_dispatch::reserve_handle(&mut self.cold_mut().next_api_cursor_handle)?;
        self.cold_mut().api_cursors.insert(
            cursor_handle,
            ApiCursorState {
                stmt_sql,
                columns: rs.columns,
                rows: rs.rows,
                pos: 0,
                last_start: 0,
            },
        );
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        let cursor_name = params
            .get(1)
            .and_then(|p| p.name.clone())
            .unwrap_or_else(|| "@cursor".into());
        outputs.push(ExecOutput::ReturnValue {
            name: cursor_name,
            sql_type: SqlType::Int,
            value: SqlValue::Int(cursor_handle),
        });
        if let Some(rc_param) = find_param(params, "rowcount", 4)
            && rc_param.is_output
        {
            outputs.push(ExecOutput::ReturnValue {
                name: rc_param.name.clone().unwrap_or_else(|| "@rowcount".into()),
                sql_type: SqlType::Int,
                value: SqlValue::Int(total_rows),
            });
        }
        Ok(())
    }

    pub(super) fn run_sp_cursorunprepare(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let handle = cursor_int(params,"prepared_handle",0,None)?;
        if self.cold_mut().api_prepared_cursors.remove(&handle).is_none() {
            return Err(SqlError::new(16943,16,1,"Cursor handle does not exist."));
        }
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    pub(super) fn run_sp_cursor(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        // sp_cursor(@cursor, @optype, @rownum, @table [, col_values...])
        let cursor_handle = cursor_int(params, "cursor", 0, None)?;
        let optype = cursor_int(params, "optype", 1, None)?;
        let rownum = usize::try_from(cursor_int(params, "rownum", 2, Some(1))?)
            .map_err(|_| SqlError::invalid_syntax("Invalid cursor row."))?;
        let table_arg = find_param(params, "table", 3)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string());

        let unsupported = || {
            SqlError::new(
                50000,
                16,
                1,
                "Unsupported sp_cursor operation or cursor shape. Positioned writes require a single base table and a projected primary key.",
            )
        };
        let stale = || {
            SqlError::new(
                16934,
                16,
                1,
                "Optimistic concurrency check failed or row is out of range.",
            )
        };
        let st = self.cold().api_cursors.get(&cursor_handle).ok_or_else(|| {
            SqlError::new(
                16943,
                16,
                1,
                format!("Could not complete cursor operation because handle {cursor_handle} does not exist."),
            )
        })?;
        let row_idx = if optype == 4 {
            0
        } else {
            rownum.checked_sub(1).ok_or_else(unsupported)?
        };
        match optype {
            1 | 2 | 4 => {
                // Use the same parameterized DML pipeline as a client write. A
                // projected row alone is not a unique locator for duplicate data.
                let batch = parse_batch(&st.stmt_sql)?;
                let [Stmt::Select(select)] = &*batch.statements else {
                    return Err(unsupported());
                };
                let SetExpr::Query(q) = &select.body else {
                    return Err(unsupported());
                };
                let [source] = q.from.as_slice() else {
                    return Err(unsupported());
                };
                let pockettsql_parser::TableFactor::Table { name, .. } = &source.factor else {
                    return Err(unsupported());
                };
                use pockettsql_parser::SelectItem;
                if !select.ctes.is_empty()
                    || !source.joins.is_empty()
                    || name.parts.len() > 2
                    || q.projection.iter().any(|item| {
                        !matches!(
                            item,
                            SelectItem::Wildcard
                                | SelectItem::QualifiedWildcard(_)
                                | SelectItem::Expr {
                                    expr: Expr::Ident(_) | Expr::CompoundIdent(_),
                                    alias: None
                                }
                        )
                    })
                {
                    return Err(unsupported());
                }
                let tm = find_table(&self.conn, name.schema_name().unwrap_or("dbo"), name.table_name())?
                    .ok_or_else(|| SqlError::invalid_object(&name.display()))?;
                if let Some(arg) = table_arg.filter(|a| !a.is_empty()) {
                    let clean = arg.replace(['[', ']'], "");
                    let (schema, table) = split_two_part_name(&clean);
                    if !table.same_name(&tm.table_name)
                        || schema.is_some_and(|s| !s.same_name(&tm.schema_name))
                    {
                        return Err(SqlError::invalid_object(&arg));
                    }
                }
                let cols = &st.columns;
                let keys: Vec<_> = tm.columns.iter().filter(|c| c.is_primary_key).collect();
                if keys.is_empty()
                    || keys
                        .iter()
                        .any(|k| !cols.iter().any(|c| c.name.same_name(&k.name)))
                {
                    return Err(unsupported());
                }
                let quote = |s: &str| format!("[{}]", s.replace(']', "]]"));
                let table = format!("{}.{}", quote(&tm.schema_name), quote(&tm.table_name));
                let mut args = Vec::new();
                let mut defs = Vec::new();
                let mut param = |ty: &SqlType, v: &SqlValue| {
                    let key = format!("@cursor_arg_{}", args.len());
                    defs.push(format!("{key} {}", ty.serialize_spec()));
                    args.push(RpcParam::simple(Some(key.clone()), v.clone(), ty.clone(), false));
                    key
                };
                let mut predicates = Vec::new();
                if optype != 4 {
                    let old = st.rows.get(row_idx).ok_or_else(stale)?;
                    if old.len() != cols.len() {
                        return Err(unsupported());
                    }
                    for (c, v) in cols.iter().zip(old) {
                        let key = quote(&c.name);
                        predicates.push(if v.is_null() {
                            format!("{key} IS NULL")
                        } else {
                            format!("{key} = {}", param(&c.sql_type, v))
                        });
                    }
                }
                let mut names = Vec::new();
                let mut vals = Vec::new();
                for (i, p) in params.iter().skip(4).enumerate() {
                    let col = p
                        .name
                        .as_deref()
                        .filter(|n| !n.is_empty())
                        .map(|n| n.trim_start_matches('@'))
                        .or_else(|| cols.get(i).map(|c| c.name.as_str()))
                        .ok_or_else(unsupported)?;
                    if !tm.columns.iter().any(|c| c.name.same_name(col)) {
                        return Err(SqlError::invalid_column(col));
                    }
                    names.push(quote(col));
                    vals.push(param(&p.sql_type, &p.value));
                }
                if (optype == 2) != names.is_empty() {
                    return Err(unsupported());
                }
                let image = if optype == 2 { "deleted" } else { "inserted" };
                let output = cols
                    .iter()
                    .map(|c| format!("{image}.{}", quote(&c.name)))
                    .collect::<Vec<_>>()
                    .join(",");
                let predicate = predicates.join(" AND ");
                let sql = match optype {
                    1 => {
                        let sets = names
                            .iter()
                            .zip(&vals)
                            .map(|(a, b)| format!("{a}={b}"))
                            .collect::<Vec<_>>()
                            .join(",");
                        format!("UPDATE {table} SET {sets} OUTPUT {output} WHERE {predicate}")
                    }
                    2 => format!("DELETE FROM {table} OUTPUT {output} WHERE {predicate}"),
                    _ => format!(
                        "INSERT INTO {table} ({}) OUTPUT {output} VALUES ({})",
                        names.join(","),
                        vals.join(",")
                    ),
                };
                let mut call = vec![
                    RpcParam::simple(None, SqlValue::String(sql), SqlType::NVarChar(None), false),
                    RpcParam::simple(
                        None,
                        SqlValue::String(defs.join(",")),
                        SqlType::NVarChar(None),
                        false,
                    ),
                ];
                call.extend(args);
                let mut out = Vec::new();
                self.run_sp_executesql_rpc(&call, &mut out)?;
                let mut rows = cursor_result(out)?.rows;
                if rows.len() != 1 {
                    return Err(stale());
                }
                let row = rows.remove(0);
                let st = self.cold_mut().api_cursors.get_mut(&cursor_handle).ok_or_else(stale)?;
                match optype {
                    1 => st.rows[row_idx] = row,
                    2 => {
                        st.rows.remove(row_idx);
                    }
                    _ => st.rows.push(row),
                }
            }
            32 if row_idx < st.rows.len() => {
                self.cold_mut().api_cursors.get_mut(&cursor_handle).ok_or_else(stale)?.pos = row_idx;
            }
            32 => return Err(stale()),
            _ => return Err(unsupported()),
        }
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    pub(super) fn run_sp_cursor_list(
        &mut self,
        _params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let mut rows = Vec::new();
        for (name, c) in &self.cold().cursors {
            rows.push(vec![
                SqlValue::String(name.clone()),
                SqlValue::String(name.clone()),
                SqlValue::SmallInt(1),
                SqlValue::Int(if c.is_open { 1 } else { 0 }),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(if c.is_open { 1 } else { 0 }),
                SqlValue::Int(c.row_count()),
                SqlValue::SmallInt(self.cold().fetch_status as i16),
                SqlValue::SmallInt(c.columns.len() as i16),
                SqlValue::Int(c.row_count()),
                SqlValue::SmallInt(0),
                SqlValue::Int(0),
            ]);
        }
        for (handle, ac) in &self.cold().api_cursors {
            rows.push(vec![
                SqlValue::String(format!("API_{handle}")),
                SqlValue::String(format!("API_{handle}")),
                SqlValue::SmallInt(2),
                SqlValue::Int(1),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(1),
                SqlValue::Int(ac.rows.len() as i32),
                SqlValue::SmallInt(0),
                SqlValue::SmallInt(ac.columns.len() as i16),
                SqlValue::Int(ac.rows.len() as i32),
                SqlValue::SmallInt(0),
                SqlValue::Int(*handle),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                ColumnMeta::new("reference_name", SqlType::NVarChar(Some(256)), false, false),
                ColumnMeta::new("cursor_name", SqlType::NVarChar(Some(256)), false, false),
                ColumnMeta::new("cursor_scope", SqlType::SmallInt, false, false),
                ColumnMeta::new("status", SqlType::Int, false, false),
                ColumnMeta::new("model", SqlType::SmallInt, false, false),
                ColumnMeta::new("concurrency", SqlType::SmallInt, false, false),
                ColumnMeta::new("scrollable", SqlType::SmallInt, false, false),
                ColumnMeta::new("open_status", SqlType::SmallInt, false, false),
                ColumnMeta::new("cursor_rows", SqlType::Int, false, false),
                ColumnMeta::new("fetch_status", SqlType::SmallInt, false, false),
                ColumnMeta::new("column_count", SqlType::SmallInt, false, false),
                ColumnMeta::new("row_count", SqlType::Int, false, false),
                ColumnMeta::new("last_operation", SqlType::SmallInt, false, false),
                ColumnMeta::new("cursor_handle", SqlType::Int, false, false),
            ],
            rows,
        }));
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    pub(super) fn run_sp_describe_cursor(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let identity = find_param(params, "cursor_identity", 2)
            .filter(|p| !p.value.is_null())
            .or_else(|| find_param(params, "cursor_source", 1))
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let mut rows = Vec::new();
        if let Ok(handle) = identity.trim().parse::<i32>()
            && let Some(ac) = self.cold().api_cursors.get(&handle)
        {
            rows.push(vec![
                SqlValue::String(format!("API_{handle}")),
                SqlValue::String(format!("API_{handle}")),
                SqlValue::Int(1),
                SqlValue::Int(ac.rows.len() as i32),
                SqlValue::SmallInt(ac.columns.len() as i16),
                SqlValue::Int(handle),
            ]);
        } else if let Some((name, c)) = self
            .cold()
            .cursors
            .iter()
            .find(|(k, _)| k.same_name(identity.trim()))
        {
            rows.push(vec![
                SqlValue::String(name.clone()),
                SqlValue::String(name.clone()),
                SqlValue::Int(if c.is_open { 1 } else { 0 }),
                SqlValue::Int(c.row_count()),
                SqlValue::SmallInt(c.columns.len() as i16),
                SqlValue::Int(0),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                ColumnMeta::new("reference_name", SqlType::NVarChar(Some(256)), false, false),
                ColumnMeta::new("cursor_name", SqlType::NVarChar(Some(256)), false, false),
                ColumnMeta::new("open_status", SqlType::Int, false, false),
                ColumnMeta::new("cursor_rows", SqlType::Int, false, false),
                ColumnMeta::new("column_count", SqlType::SmallInt, false, false),
                ColumnMeta::new("cursor_handle", SqlType::Int, false, false),
            ],
            rows,
        }));
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    pub(super) fn run_sp_set_session_context(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let fail = |number, state, text: String| Err(SqlError::new(number, 16, state, text)
            .with_line(1).in_module(Some("sp_set_session_context".into())));
        let (Some(key), Some(value)) = (find_param(params, "key", 0), find_param(params, "value", 1)) else {
            return fail(16903, 1, "The \"sp_set_connection_context\" procedure was called with an incorrect number of parameters.".into());
        };
        if key.value.is_null() {
            return fail(225, 1, "The parameters supplied for the procedure \"sp_set_session_context\" are not valid.".into());
        }
        let key = key.value.to_display_string();
        if key.is_empty() || key.encode_utf16().count() > 128 {
            return fail(15666, 1, format!("Cannot set key '{key}' in the session context. The size of the key cannot exceed 256 bytes."));
        }
        let read_only = find_param(params, "read_only", 2).is_some_and(|p| p.value.as_i64().ok().flatten().is_some_and(|v| v != 0));
        let entry = match &value.value {
            SqlValue::Variant { base_type, value } => ContextEntry { sql_type: (**base_type).clone(), value: (**value).clone(), read_only },
            other => ContextEntry {
                sql_type: match &value.sql_type {
                    SqlType::VarChar(None) => SqlType::VarChar(Some(8000)),
                    SqlType::NVarChar(None) => SqlType::NVarChar(Some(4000)),
                    ty => ty.clone(),
                },
                value: other.clone(), read_only,
            },
        };
        let mut runtime = self.runtime.write();
        if runtime.session_context.get(&key).is_some_and(|entry| entry.read_only) {
            return fail(15664, 1, format!("Cannot set key '{key}' in the session context. The key has been set as read_only for this session."));
        }
        if entry.value.is_null() && !read_only {
            runtime.session_context.remove(&key);
        } else {
            runtime.session_context.insert(key, entry);
        }
        Ok(())
    }

    /// The resource, the principal and the owner that both lock procedures take.
    fn lock_arguments(&self, params: &[RpcParam], owner_at: usize, principal_at: usize) -> Result<(String, String, LockOwner), SqlError> {
        let text = |name: &str, at| find_param(params, name, at).filter(|p| !p.value.is_null()).map(|p| p.value.to_display_string());
        let principal = text("DbPrincipal", principal_at).unwrap_or_else(|| "public".into());
        let known: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM __sys_principals WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS)",
            [&principal], |row| row.get(0)).map_err(|e| self.map_sqlite_err(e))?;
        if !known && !["public", "dbo", "guest", "db_owner"].iter().any(|name| principal.same_name(name)) {
            return Err(lock_error(1202, 1, format!("The database-principal '{principal}' does not exist or user is not a member.")));
        }
        let resource = text("Resource", 0)
            .ok_or_else(|| lock_error(1224, 5, "An invalid application lock resource was passed to xp_userlock."))?;
        let owner = if text("LockOwner", owner_at).is_some_and(|owner| owner.trim_end().eq_ignore_ascii_case("session")) {
            LockOwner::Session(self.session_id)
        } else if self.transaction.depth() > 0 {
            LockOwner::Transaction(self.session_id)
        } else {
            return Err(lock_error(3918, 1, "The statement or function must be executed in the context of a user transaction."));
        };
        Ok((resource, principal, owner))
    }

    pub(super) fn run_sp_getapplock(&self, params: &[RpcParam], outputs: &mut Vec<ExecOutput>) -> Result<i32, SqlError> {
        let mut notice = |number, text: String| {
            let ExecOutput::Message(message) = ExecOutput::info(number, 0, 1, text) else { return Ok(-999) };
            outputs.push(ExecOutput::Message(Box::new(message.with_line(1).in_module(Some("sp_getapplock".into())))));
            Ok(-999)
        };
        let Some(mode) = find_param(params, "LockMode", 1) else {
            return Err(SqlError::new(201, 16, 4, "Procedure or function 'sp_getapplock' expects parameter '@LockMode', which was not supplied.")
                .with_line(0).in_module(Some("sp_getapplock".into())));
        };
        let mode = mode.value.to_display_string();
        if !AppLockRegistry::is_mode(&mode) {
            return notice(15625, format!("Option '{mode}' not recognized for '@LockMode' parameter."));
        }
        let owner = find_param(params, "LockOwner", 2).filter(|p| !p.value.is_null())
            .map_or_else(|| "Transaction".into(), |p| p.value.to_display_string());
        if !is_lock_owner(&owner) {
            return notice(15625, format!("Option '{owner}' not recognized for '@LockOwner' parameter."));
        }
        if owner.trim_end().eq_ignore_ascii_case("transaction") && self.transaction.depth() == 0 {
            return notice(15626, "You attempted to acquire a transactional application lock without an active transaction.".into());
        }
        let timeout = match find_param(params, "LockTimeout", 3).and_then(|p| p.value.as_i64().ok().flatten()) {
            None | Some(-99) => self.lock_timeout_ms,
            Some(timeout) if timeout < -1 =>
                return Err(lock_error(1227, 2, "An invalid application lock time-out was passed to xp_userlock.")),
            Some(timeout) => timeout,
        };
        let (resource, principal, owner) = self.lock_arguments(params, 2, 4)?;
        Ok(self.instance.app_locks.acquire(&self.current_db(), &principal, &resource, &mode, owner, timeout))
    }

    pub(super) fn run_sp_releaseapplock(&self, params: &[RpcParam], outputs: &mut Vec<ExecOutput>) -> Result<i32, SqlError> {
        if let Some(owner) = find_param(params, "LockOwner", 1).filter(|p| !p.value.is_null()).map(|p| p.value.to_display_string())
            && !is_lock_owner(&owner)
        {
            let mut message = SqlError::new(15625, 0, 1, format!("Option '{owner}' not recognized for '@LockOwner' parameter."));
            message.locate(1, Some(&"sp_releaseapplock".into()));
            outputs.push(ExecOutput::Message(Box::new(message)));
            return Ok(-999);
        }
        let (resource, principal, owner) = self.lock_arguments(params, 1, 2)?;
        if self.instance.app_locks.release(&self.current_db(), &principal, &resource, owner) {
            return Ok(0);
        }
        Err(lock_error(1223, 1, format!(
            "Cannot release the application lock (Database Principal: '{principal}', Resource: '{resource}') because it is not currently held.")))
    }

    pub(super) fn run_sp_describe_undeclared_parameters(
        &self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tsql = find_param(params, "tsql", 0)
            .ok_or_else(|| SqlError::invalid_syntax("sp_describe_undeclared_parameters requires @tsql."))?;
        if tsql.value.is_null() || !matches!(tsql.sql_type, SqlType::NVarChar(_) | SqlType::NChar(_) | SqlType::NText) {
            return Err(SqlError::new(214, 16, 21, "Procedure expects parameter '@tsql' of type 'nvarchar(max)'."));
        }
        let tsql = tsql.value
            .to_display_string();
        let params_decl = find_param(params, "params", 1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string());
        let found = describe_undeclared_parameters_with_conn(
            &self.conn,
            &tsql,
            params_decl.as_deref(),
        )?;

        let columns = vec![
            ColumnMeta::new("parameter_ordinal", SqlType::Int, false, false),
            ColumnMeta::new("name", SqlType::NVarChar(Some(128)), false, false),
            ColumnMeta::new("suggested_system_type_id", SqlType::Int, false, false),
            ColumnMeta::new("suggested_system_type_name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_max_length", SqlType::SmallInt, false, false),
            ColumnMeta::new("suggested_precision", SqlType::TinyInt, false, false),
            ColumnMeta::new("suggested_scale", SqlType::TinyInt, false, false),
            ColumnMeta::new("suggested_user_type_id", SqlType::Int, true, false),
            ColumnMeta::new("suggested_user_type_database", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_user_type_schema", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_user_type_name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_assembly_qualified_type_name", SqlType::NVarChar(Some(4000)), true, false),
            ColumnMeta::new("suggested_xml_collection_id", SqlType::Int, true, false),
            ColumnMeta::new("suggested_xml_collection_database", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_xml_collection_schema", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_xml_collection_name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_is_xml_document", SqlType::Bit, false, false),
            ColumnMeta::new("suggested_is_case_sensitive", SqlType::Bit, false, false),
            ColumnMeta::new("suggested_is_fixed_length_clr_type", SqlType::Bit, false, false),
            ColumnMeta::new("suggested_is_input", SqlType::Bit, false, false),
            ColumnMeta::new("suggested_is_output", SqlType::Bit, false, false),
            ColumnMeta::new("formal_parameter_name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_tds_type_id", SqlType::Int, false, false),
            ColumnMeta::new("suggested_tds_length", SqlType::Int, false, false),
        ];

        let rows = found
            .into_iter()
            .enumerate()
            .map(|(i, (name, ty))| {
                let (prec, scale, tds_type, tds_len) = Self::describe_param_tds_metrics(&ty);
                vec![
                    SqlValue::Int((i + 1) as i32),
                    SqlValue::String(name),
                    SqlValue::Int(ty.system_type_id() as i32),
                    SqlValue::String(ty.declared_name()),
                    SqlValue::SmallInt(ty.max_length_bytes()),
                    SqlValue::TinyInt(prec),
                    SqlValue::TinyInt(scale),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Bit(false),
                    SqlValue::Bit(false),
                    SqlValue::Bit(false),
                    SqlValue::Bit(true),
                    SqlValue::Bit(false),
                    SqlValue::Null,
                    SqlValue::Int(tds_type),
                    SqlValue::Int(tds_len),
                ]
            })
            .collect();

        outputs.push(ExecOutput::ResultSet(ResultSet { columns, rows }));
        Ok(())
    }

    pub(super) fn describe_param_tds_metrics(ty: &SqlType) -> (u8, u8, i32, i32) {
        let (prec, scale) = if *ty == SqlType::Null { (0, 0) } else { ty.catalog_precision_scale() };
        let (tds_type, tds_len) = wire_type(ty, true);
        (prec, scale, tds_type, tds_len)
    }

    pub(super) fn run_sp_describe_parameter_encryption(
        &self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tsql = find_param(params, "tsql", 0)
            .ok_or_else(|| SqlError::invalid_syntax("sp_describe_parameter_encryption requires @tsql."))?
            .value
            .to_display_string();
        let params_decl = find_param(params, "params", 1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();

        let mut declared_names: Vec<String> = Vec::new();
        if !params_decl.trim().is_empty() {
            for part in split_top_level_param_decls(&params_decl) {
                let first_tok = part.split_whitespace().next().unwrap_or("");
                if first_tok.starts_with('@') {
                    declared_names.push(first_tok.to_string());
                }
            }
        }
        if declared_names.is_empty()
            && let Ok(undeclared) = describe_undeclared_parameters(&tsql)
        {
            for (pname, _) in undeclared {
                declared_names.push(pname);
            }
        }

        let db_id = pockettsql_catalog::tde::lookup_database_id(&self.conn, &self.current_db());
        let mut param_crypto: HashMap<String, ColumnCryptoMeta> = HashMap::new();
        if let Ok(batch) = parse_batch(&tsql) {
            for st in &batch.statements {
                self.collect_param_crypto_from_stmt(st, db_id, &mut param_crypto);
            }
        }

        let mut cek_list: Vec<ColumnCryptoMeta> = Vec::new();
        let mut cek_ordinals: HashMap<(u32, u32), i32> = HashMap::new();
        let mut param_rows = Vec::with_capacity(declared_names.len());
        for (idx, pname) in declared_names.iter().enumerate() {
            let key = pname.trim_start_matches('@').name_key();
            if let Some(cm) = param_crypto.get(&key) {
                let ord = *cek_ordinals.entry((cm.database_id, cm.cek_id)).or_insert_with(|| {
                    let next = cek_list.len() as i32;
                    cek_list.push(cm.clone());
                    next
                });
                param_rows.push(vec![
                    SqlValue::Int((idx + 1) as i32),
                    SqlValue::String(pname.clone()),
                    SqlValue::TinyInt(2), // AEAD_AES_256_CBC_HMAC_SHA_256
                    SqlValue::TinyInt(cm.encryption_type),
                    SqlValue::Int(ord),
                    SqlValue::TinyInt(1),
                ]);
            } else {
                param_rows.push(vec![
                    SqlValue::Int((idx + 1) as i32),
                    SqlValue::String(pname.clone()),
                    SqlValue::TinyInt(0),
                    SqlValue::TinyInt(0), // Plaintext
                    SqlValue::Null,
                    SqlValue::TinyInt(0),
                ]);
            }
        }

        let cek_cols = vec![
            ColumnMeta::new("column_encryption_key_ordinal", SqlType::Int, false, false),
            ColumnMeta::new("database_id", SqlType::Int, false, false),
            ColumnMeta::new("column_encryption_key_id", SqlType::Int, false, false),
            ColumnMeta::new("column_encryption_key_version", SqlType::Int, false, false),
            ColumnMeta::new(
                "column_encryption_key_metadata_version",
                SqlType::Binary(8),
                false,
                false,
            ),
            ColumnMeta::new(
                "column_encryption_key_encrypted_value",
                SqlType::VarBinary(Some(8000)),
                false,
                false,
            ),
            ColumnMeta::new(
                "column_master_key_store_provider_name",
                SqlType::NVarChar(Some(128)),
                false,
                false,
            ),
            ColumnMeta::new(
                "column_master_key_path",
                SqlType::NVarChar(Some(4000)),
                false,
                false,
            ),
            ColumnMeta::new(
                "column_encryption_key_encryption_algorithm_name",
                SqlType::NVarChar(Some(128)),
                false,
                false,
            ),
        ];
        let cek_rows: Vec<Vec<SqlValue>> = cek_list
            .into_iter()
            .enumerate()
            .map(|(ord, cm)| {
                vec![
                    SqlValue::Int(ord as i32),
                    SqlValue::Int(cm.database_id as i32),
                    SqlValue::Int(cm.cek_id as i32),
                    SqlValue::Int(cm.cek_version as i32),
                    SqlValue::Binary(cm.cek_md_version.to_vec()),
                    SqlValue::Binary(cm.encrypted_cek_value),
                    SqlValue::String(cm.provider_name),
                    SqlValue::String(cm.key_path),
                    SqlValue::String(cm.cek_algorithm),
                ]
            })
            .collect();

        let param_cols = vec![
            ColumnMeta::new("parameter_ordinal", SqlType::Int, false, false),
            ColumnMeta::new("parameter_name", SqlType::NVarChar(Some(128)), false, false),
            ColumnMeta::new("column_encryption_algorithm", SqlType::TinyInt, false, false),
            ColumnMeta::new("column_encryption_type", SqlType::TinyInt, false, false),
            ColumnMeta::new("column_encryption_key_ordinal", SqlType::Int, true, false),
            ColumnMeta::new("column_normalization_rule_version", SqlType::TinyInt, false, false),
        ];

        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: cek_cols,
            rows: cek_rows,
        }));
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: param_cols,
            rows: param_rows,
        }));
        Ok(())
    }

    pub(super) fn collect_param_crypto_from_stmt(
        &self,
        stmt: &Stmt,
        db_id: u32,
        out: &mut HashMap<String, ColumnCryptoMeta>,
    ) {
        let mut table_maps: Vec<(Option<String>, TableMeta, HashMap<String, ColumnCryptoMeta>)> =
            Vec::new();
        let mut load_tbl = |obj: &ObjectName, alias: Option<&str>| {
            let schema = obj.schema_name().unwrap_or("dbo");
            let name = obj.table_name();
            if let Ok(Some(tm)) = find_table(&self.conn, schema, name)
                && let Ok(cmap) = pockettsql_catalog::tde::load_table_column_crypto_map(
                    &self.conn,
                    db_id,
                    tm.object_id,
                )
                && !cmap.is_empty()
            {
                table_maps.push((alias.map(|s| s.name_key()), tm, cmap));
            }
        };

        match stmt {
            Stmt::Insert(ins) => {
                load_tbl(&ins.table, None);
                if let Some((_, tm, cmap)) = table_maps.first()
                    && let Ok(tcols) = pockettsql_catalog::load_columns(&self.conn, tm.object_id)
                {
                    let target_names: Vec<String> = if ins.columns.is_empty() {
                        tcols
                            .iter()
                            .filter(|c| !c.is_identity && !c.is_computed)
                            .map(|c| c.name.clone())
                            .collect()
                    } else {
                        ins.columns.clone()
                    };
                    match &ins.source {
                        pockettsql_parser::InsertSource::Values(rows) => {
                            for row in rows {
                                for (expr, cname) in row.iter().zip(target_names.iter()) {
                                    if let Expr::Var(vname) = expr
                                        && let Some(cm) = cmap.get(&cname.name_key())
                                    {
                                        out.insert(vname.name_key(), cm.clone());
                                    }
                                }
                            }
                        }
                        pockettsql_parser::InsertSource::Select(sel) => {
                            self.collect_param_crypto_from_query(&sel.body, db_id, out);
                        }
                        _ => {}
                    }
                }
            }
            Stmt::Update(upd) => {
                load_tbl(&upd.target, None);
                for tr in &upd.from {
                    collect_crypto_tables_from_tref(self, tr, db_id, &mut table_maps);
                }
                for (cname, expr) in &upd.assignments {
                    if let Expr::Var(vname) = expr
                        && let Some(cm) = find_crypto_in_maps(&table_maps, None, cname)
                    {
                        out.insert(vname.name_key(), cm);
                    }
                }
                if let Some(w) = &upd.where_clause {
                    collect_param_crypto_from_expr(w, &table_maps, out);
                }
            }
            Stmt::Delete(del) => {
                load_tbl(&del.target, None);
                for tr in &del.from {
                    collect_crypto_tables_from_tref(self, tr, db_id, &mut table_maps);
                }
                if let Some(w) = &del.where_clause {
                    collect_param_crypto_from_expr(w, &table_maps, out);
                }
            }
            Stmt::Select(sel) => {
                self.collect_param_crypto_from_query(&sel.body, db_id, out);
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                for stmt in then_branch.iter().chain(else_branch.iter().flatten()) {
                    self.collect_param_crypto_from_stmt(stmt, db_id, out);
                }
            }
            _ => {}
        }
    }

    pub(super) fn collect_param_crypto_from_query(
        &self,
        body: &SetExpr,
        db_id: u32,
        out: &mut HashMap<String, ColumnCryptoMeta>,
    ) {
        match body {
            SetExpr::Query(q) => {
                let mut table_maps = Vec::new();
                for tr in &q.from {
                    collect_crypto_tables_from_tref(self, tr, db_id, &mut table_maps);
                }
                if let Some(w) = &q.where_clause {
                    collect_param_crypto_from_expr(w, &table_maps, out);
                }
                if let Some(h) = &q.having {
                    collect_param_crypto_from_expr(h, &table_maps, out);
                }
            }
            SetExpr::SetOp { left, right, .. } => {
                self.collect_param_crypto_from_query(left, db_id, out);
                self.collect_param_crypto_from_query(right, db_id, out);
            }
            SetExpr::Parenthesized(inner) => {
                self.collect_param_crypto_from_query(&inner.body, db_id, out);
            }
        }
    }

    pub(super) fn run_sp_xml_preparedocument(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let h_name = params
            .first()
            .and_then(|p| p.name.clone())
            .unwrap_or_else(|| "@hdoc".into());
        let given = |name: &str, at: usize| find_param(params, name, at).filter(|p| !p.value.is_null()).map(|p| p.value.to_display_string());
        let xml_text = given("xmltext", 1);
        if let Some(text) = &xml_text
            && let Err(reason) = pockettsql_catalog::xml::check_document(text)
        {
            let empty = text.trim().is_empty();
            let (code, line) = if empty { ("0xc00ce558", 0) } else { ("0xc00ce56d", text.lines().count()) };
            outputs.push(ExecOutput::Message(Box::new(SqlError::new(6601, 0, 1,
                format!("The XML parse error {code} occurred on line number {line}, near the XML text \"{text}\".")))));
            return Err(SqlError::new(6602, 16, 2, format!("The error description is '{reason}'.")));
        }
        let prolog = given("xpath_namespaces", 2).map_or(Ok(String::new()), |text| pockettsql_catalog::xml::namespaces_of(&text))
            .map_err(|reason| SqlError::new(6602, 16, 2, format!("The error description is '{reason}'.")))?;
        let handle = self.cold().next_xml_doc;
        self.cold_mut().next_xml_doc += 1;
        self.cold_mut().xml_docs.insert(handle, (xml_text.unwrap_or_default(), prolog));
        outputs.push(ExecOutput::ReturnValue {
            name: h_name,
            sql_type: SqlType::Int,
            value: SqlValue::Int(handle),
        });
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    pub(super) fn run_sp_xml_removedocument(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let handle = find_param(params, "hdoc", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(0) as i32;
        match self.cold_mut().xml_docs.remove(&handle) {
            Some(_) => Ok(()),
            None => Err(SqlError::new(6607, 16, 3, "sp_xml_removedocument: The value supplied for parameter number 1 is invalid.")),
        }
    }

    pub(super) fn run_sp_describe_first_result_set(
        &self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tsql = find_param(params, "tsql", 0)
            .ok_or_else(|| SqlError::invalid_syntax("sp_describe_first_result_set requires @tsql."))?
            .value
            .to_display_string();

        let params_decl = find_param(params, "params", 1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string());
        let browse = find_param(params, "browse_information_mode", 2)
            .is_some_and(|p| !p.value.is_null() && p.value.to_display_string() != "0");
        let described = describe_batch(&self.conn, self, &tsql, params_decl.as_deref(), browse)
            .map_err(DescribeFailure::into_error)?;
        let (columns, rows) = description_rows(&described, &self.current_db(), &self.conn);
        outputs.push(ExecOutput::ResultSet(ResultSet { columns, rows }));
        Ok(())
    }

    pub(super) fn run_sp_tablecollations(
        &self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let obj_str = params
            .first()
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let cleaned = obj_str.replace(['[', ']', '`', '"'], "");
        let parts: Vec<&str> = cleaned.split('.').filter(|s| !s.is_empty()).collect();
        let (schema, table) = match parts.len() {
            0 => ("dbo", ""),
            1 => ("dbo", parts[0]),
            _ => (parts[parts.len() - 2], parts[parts.len() - 1]),
        };
        let columns = vec![
            ColumnMeta::new("colid", SqlType::Int, false, false),
            ColumnMeta::new("name", SqlType::NVarChar(Some(128)), false, false),
            ColumnMeta::new("tds_collation", SqlType::Binary(5), true, false),
            ColumnMeta::new("name_col", SqlType::NVarChar(Some(128)), true, false),
        ];
        let mut rows = Vec::new();
        if let Some(tm) = find_table(&self.conn, schema, table)? {
            for col in tm.columns {
                let is_char = matches!(
                    col.sql_type,
                    SqlType::Char(_) | SqlType::VarChar(_) | SqlType::NChar(_) | SqlType::NVarChar(_)
                );
                rows.push(vec![
                    SqlValue::Int(col.column_id),
                    SqlValue::String(col.name),
                    if is_char {
                        SqlValue::Binary(vec![0x09, 0x04, 0xD0, 0x00, 0x34])
                    } else {
                        SqlValue::Null
                    },
                    if is_char {
                        SqlValue::String("SQL_Latin1_General_CP1_CI_AS".into())
                    } else {
                        SqlValue::Null
                    },
                ]);
            }
        }
        outputs.push(ExecOutput::ResultSet(ResultSet { columns, rows }));
        Ok(())
    }
}

fn is_lock_owner(owner: &str) -> bool {
    ["session", "transaction"].iter().any(|name| owner.trim_end().eq_ignore_ascii_case(name))
}

/// The procedures leave these checks to an extended procedure.
fn lock_error(number: i32, state: u8, text: impl Into<String>) -> SqlError {
    SqlError::new(number, 16, state, text).with_line(1).in_module(Some("sys.xp_userlock".into()))
}
