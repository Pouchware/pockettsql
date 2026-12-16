use super::format_mstvf::*;
use super::helpers::*;
use super::*;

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
            .ok_or_else(|| SqlError::syntax("sp_cursoropen requires @stmt.", 1))?
            .value
            .to_display_string();
        let pdef = find_param(params, "params", params_idx)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();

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

        let rs = query_out
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .unwrap_or_else(|| ResultSet {
                columns: Vec::new(),
                rows: Vec::new(),
            });
        let total_rows = rs.rows.len() as i32;
        let cursor_handle = self.next_api_cursor_handle;
        self.next_api_cursor_handle += 1;
        self.api_cursors.insert(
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
        if is_prepexec {
            let prep_handle = self.next_prep_handle;
            self.next_prep_handle += 1;
            self.prepared.insert(prep_handle, (pdef, stmt_sql));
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
        let cursor_handle = find_param(params, "cursor", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .ok_or_else(|| SqlError::syntax("sp_cursorfetch requires @cursor.", 1))?
            as i32;
        let fetchtype = find_param(params, "fetchtype", 1)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(2);
        let rownum = find_param(params, "rownum", 2)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(1);
        let nrows = find_param(params, "nrows", 3)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(1)
            .max(0) as usize;

        let Some(st) = self.api_cursors.get_mut(&cursor_handle) else {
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
            _ => {
                // NEXT (2) or default
                let s = st.pos.min(total);
                let e = s.saturating_add(nrows).min(total);
                (s, e, e)
            }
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
        if let Some(handle) = find_param(params, "cursor", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
        {
            self.api_cursors.remove(&(handle as i32));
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
            .ok_or_else(|| SqlError::syntax("sp_cursorprepare requires @stmt.", 1))?
            .value
            .to_display_string();
        let _ = parse_batch(&stmt_sql)?;
        let handle = self.next_prep_handle;
        self.next_prep_handle += 1;
        self.api_prepared_cursors.insert(handle, (pdef, stmt_sql));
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
        let prep_handle = find_param(params, "prepared_handle", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .ok_or_else(|| SqlError::syntax("sp_cursorexecute requires @prepared_handle.", 1))?
            as i32;
        let (pdef, stmt_sql) = self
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
        let rs = query_out
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .unwrap_or_else(|| ResultSet {
                columns: Vec::new(),
                rows: Vec::new(),
            });
        let total_rows = rs.rows.len() as i32;
        let cursor_handle = self.next_api_cursor_handle;
        self.next_api_cursor_handle += 1;
        self.api_cursors.insert(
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
        if let Some(handle) = find_param(params, "prepared_handle", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
        {
            self.api_prepared_cursors.remove(&(handle as i32));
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
        let cursor_handle = find_param(params, "cursor", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .ok_or_else(|| SqlError::syntax("sp_cursor requires @cursor.", 1))?
            as i32;
        let optype = find_param(params, "optype", 1)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .ok_or_else(|| SqlError::syntax("sp_cursor requires @optype.", 1))?;
        let rownum = find_param(params, "rownum", 2)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(1)
            .max(1) as usize;
        let table_arg = find_param(params, "table", 3)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string());

        let (stmt_sql, cur_cols, cur_rows) = {
            let Some(st) = self.api_cursors.get(&cursor_handle) else {
                return Err(SqlError::new(
                    16943,
                    16,
                    1,
                    format!(
                        "Could not complete cursor operation because handle {cursor_handle} does not exist."
                    ),
                ));
            };
            (st.stmt_sql.clone(), st.columns.clone(), st.rows.clone())
        };

        let resolve_target = || -> Result<TableMeta, SqlError> {
            if let Some(tname) = &table_arg {
                let clean = tname.replace(['[', ']'], "");
                let (s_opt, n) = split_two_part_name(&clean);
                if let Some(tm) = find_table(&self.conn, s_opt.unwrap_or("dbo"), n)? {
                    return Ok(tm);
                }
            }
            if let Ok(b) = parse_batch(&stmt_sql)
                && let Some(Stmt::Select(sel)) = b.statements.first()
                && let SetExpr::Query(q) = &sel.body
                && let Some(tref) = q.from.first()
                && let pockettsql_parser::TableFactor::Table { name, .. } = &tref.factor
                && let Some(tm) = find_table(
                    &self.conn,
                    name.schema_name().unwrap_or("dbo"),
                    name.table_name(),
                )?
            {
                return Ok(tm);
            }
            Err(SqlError::invalid_object(
                table_arg.as_deref().unwrap_or("cursor_target"),
            ))
        };

        match optype {
            // 1 = UPDATE, 2 = DELETE, 4 = INSERT, 33 = REFRESH
            1 | 2 => {
                let tm = resolve_target()?;
                let row_idx = rownum - 1;
                let Some(existing_row) = cur_rows.get(row_idx) else {
                    return Err(SqlError::new(
                        16934,
                        16,
                        1,
                        "Optimistic concurrency check failed or row is out of range.",
                    ));
                };
                let mut where_parts = Vec::new();
                let mut sql_params: Vec<rusqlite::types::Value> = Vec::new();
                let mut p_idx = 1usize;
                for (i, c) in cur_cols.iter().enumerate() {
                    if let Some(val) = existing_row.get(i) {
                        where_parts.push(format!("{} IS ?{p_idx}", sqlite_ident(&c.name)));
                        sql_params.push(sql_value_to_sqlite_param(val));
                        p_idx += 1;
                    }
                }
                if optype == 1 {
                    let mut set_parts = Vec::new();
                    let mut new_row = existing_row.clone();
                    for (vi, vp) in params.iter().skip(4).enumerate() {
                        let cname = vp
                            .name
                            .as_deref()
                            .map(|s| s.trim_start_matches('@').to_string())
                            .or_else(|| cur_cols.get(vi).map(|c| c.name.clone()))
                            .unwrap_or_else(|| format!("col_{}", vi + 1));
                        set_parts.push(format!("{} = ?{p_idx}", sqlite_ident(&cname)));
                        sql_params.push(sql_value_to_sqlite_param(&vp.value));
                        p_idx += 1;
                        if let Some(pos) = cur_cols
                            .iter()
                            .position(|c| c.name.eq_ignore_ascii_case(&cname))
                        {
                            new_row[pos] = vp.value.clone();
                        }
                    }
                    if !set_parts.is_empty() && !where_parts.is_empty() {
                        let sql = format!(
                            "UPDATE {} SET {} WHERE rowid IN (SELECT rowid FROM {} WHERE {} LIMIT 1)",
                            sqlite_ident(&tm.physical_name),
                            set_parts.join(", "),
                            sqlite_ident(&tm.physical_name),
                            where_parts.join(" AND ")
                        );
                        self.conn
                            .execute(&sql, rusqlite::params_from_iter(sql_params.iter()))
                            .map_err(|e| self.map_sqlite_err(e))?;
                        if let Some(st) = self.api_cursors.get_mut(&cursor_handle)
                            && let Some(slot) = st.rows.get_mut(row_idx)
                        {
                            *slot = new_row;
                        }
                    }
                } else if !where_parts.is_empty() {
                    let sql = format!(
                        "DELETE FROM {} WHERE rowid IN (SELECT rowid FROM {} WHERE {} LIMIT 1)",
                        sqlite_ident(&tm.physical_name),
                        sqlite_ident(&tm.physical_name),
                        where_parts.join(" AND ")
                    );
                    self.conn
                        .execute(&sql, rusqlite::params_from_iter(sql_params.iter()))
                        .map_err(|e| self.map_sqlite_err(e))?;
                    if let Some(st) = self.api_cursors.get_mut(&cursor_handle)
                        && row_idx < st.rows.len()
                    {
                        st.rows.remove(row_idx);
                    }
                }
            }
            4 => {
                // INSERT
                let tm = resolve_target()?;
                let mut col_names = Vec::new();
                let mut col_vals = Vec::new();
                for (vi, vp) in params.iter().skip(4).enumerate() {
                    let cname = vp
                        .name
                        .as_deref()
                        .map(|s| s.trim_start_matches('@').to_string())
                        .or_else(|| tm.columns.get(vi).map(|c| c.name.clone()))
                        .ok_or_else(|| SqlError::syntax("Column ordinal out of range in sp_cursor INSERT.", 1))?;
                    col_names.push(cname);
                    col_vals.push(vp.value.clone());
                }
                if !col_names.is_empty() {
                    let cols_sql: Vec<String> = col_names.iter().map(|c| sqlite_ident(c)).collect();
                    let phs: Vec<String> = (1..=col_vals.len()).map(|i| format!("?{i}")).collect();
                    let sql = format!(
                        "INSERT INTO {} ({}) VALUES ({})",
                        sqlite_ident(&tm.physical_name),
                        cols_sql.join(", "),
                        phs.join(", ")
                    );
                    let p_vec: Vec<rusqlite::types::Value> =
                        col_vals.iter().map(sql_value_to_sqlite_param).collect();
                    self.conn
                        .execute(&sql, rusqlite::params_from_iter(p_vec.iter()))
                        .map_err(|e| self.map_sqlite_err(e))?;
                    if let Some(st) = self.api_cursors.get_mut(&cursor_handle) {
                        let new_row: Vec<SqlValue> = st
                            .columns
                            .iter()
                            .map(|c| {
                                col_names
                                    .iter()
                                    .position(|cn| cn.eq_ignore_ascii_case(&c.name))
                                    .map(|idx| col_vals[idx].clone())
                                    .unwrap_or(SqlValue::Null)
                            })
                            .collect();
                        st.rows.push(new_row);
                    }
                }
            }
            33 => {
                // REFRESH
                if let Ok(outs) = self.execute_batch(&stmt_sql)
                    && let Some(rs) = outs.into_iter().find_map(|o| match o {
                        ExecOutput::ResultSet(r) => Some(r),
                        _ => None,
                    })
                    && let Some(st) = self.api_cursors.get_mut(&cursor_handle)
                {
                    st.columns = rs.columns;
                    st.rows = rs.rows;
                }
            }
            _ => {
                // 16 (SETPOSITION) / 34 (LOCK) / no-op
                if let Some(st) = self.api_cursors.get_mut(&cursor_handle)
                    && optype == 16
                {
                    st.pos = (rownum - 1).min(st.rows.len());
                }
            }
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
        for (name, c) in &self.cursors {
            rows.push(vec![
                SqlValue::String(name.clone()),
                SqlValue::String(name.clone()),
                SqlValue::SmallInt(1),
                SqlValue::Int(if c.is_open { 1 } else { 0 }),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(if c.is_open { 1 } else { 0 }),
                SqlValue::Int(c.rows.len() as i32),
                SqlValue::SmallInt(self.fetch_status as i16),
                SqlValue::SmallInt(c.rows.first().map(|r| r.len()).unwrap_or(0) as i16),
                SqlValue::Int(c.rows.len() as i32),
                SqlValue::SmallInt(0),
                SqlValue::Int(0),
            ]);
        }
        for (handle, ac) in &self.api_cursors {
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
            && let Some(ac) = self.api_cursors.get(&handle)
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
            .cursors
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(identity.trim()))
        {
            rows.push(vec![
                SqlValue::String(name.clone()),
                SqlValue::String(name.clone()),
                SqlValue::Int(if c.is_open { 1 } else { 0 }),
                SqlValue::Int(c.rows.len() as i32),
                SqlValue::SmallInt(c.rows.first().map(|r| r.len()).unwrap_or(0) as i16),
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
        let key = find_param(params, "key", 0)
            .ok_or_else(|| SqlError::syntax("sp_set_session_context requires @key.", 1))?
            .value
            .to_display_string();
        let val = find_param(params, "value", 1)
            .map(|p| p.value.clone())
            .unwrap_or(SqlValue::Null);
        let mut rt = self.runtime.write();
        if val.is_null() {
            rt.session_context.remove(&key);
        } else {
            rt.session_context.insert(key, val.to_display_string());
        }
        Ok(())
    }

    pub(super) fn run_sp_getapplock(&self, params: &[RpcParam]) -> Result<i32, SqlError> {
        let resource = find_param(params, "Resource", 0)
            .ok_or_else(|| SqlError::syntax("sp_getapplock requires @Resource.", 1))?
            .value
            .to_display_string();
        let lock_mode = find_param(params, "LockMode", 1)
            .map(|p| p.value.to_display_string())
            .unwrap_or_else(|| "Exclusive".into());
        let lock_owner_str = find_param(params, "LockOwner", 2)
            .map(|p| p.value.to_display_string())
            .unwrap_or_else(|| "Transaction".into());
        let timeout = match find_param(params, "LockTimeout", 3)
            .and_then(|p| p.value.as_i64().ok().flatten())
        {
            None | Some(-99) => self.lock_timeout_ms,
            Some(t) if t < -1 => return Ok(-999),
            Some(t) => t,
        };
        if !matches!(
            lock_mode.trim().to_ascii_lowercase().as_str(),
            "shared"
                | "s"
                | "exclusive"
                | "x"
                | "update"
                | "u"
                | "intentshared"
                | "is"
                | "intentexclusive"
                | "ix"
                | "sharedintentexclusive"
                | "six"
        ) {
            return Ok(-999);
        }

        let owner = if lock_owner_str.eq_ignore_ascii_case("Session") {
            LockOwner::Session(self.session_id)
        } else {
            if self.trancount <= 0 {
                return Err(SqlError::new(
                    3989,
                    16,
                    1,
                    "Cannot acquire lock with Transaction owner outside an active transaction.",
                ));
            }
            LockOwner::Transaction(self.session_id)
        };

        let db = self.current_db();
        Ok(self
            .instance
            .app_locks
            .acquire(&db, &resource, &lock_mode, owner, timeout))
    }

    pub(super) fn run_sp_releaseapplock(&self, params: &[RpcParam]) -> Result<i32, SqlError> {
        let resource = find_param(params, "Resource", 0)
            .ok_or_else(|| SqlError::syntax("sp_releaseapplock requires @Resource.", 1))?
            .value
            .to_display_string();
        let lock_owner_str = find_param(params, "LockOwner", 1)
            .map(|p| p.value.to_display_string())
            .unwrap_or_else(|| "Transaction".into());
        let owner = if lock_owner_str.eq_ignore_ascii_case("Session") {
            LockOwner::Session(self.session_id)
        } else {
            LockOwner::Transaction(self.session_id)
        };
        let db = self.current_db();
        Ok(self.instance.app_locks.release(&db, &resource, owner))
    }

    pub(super) fn run_sp_describe_undeclared_parameters(
        &self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tsql = find_param(params, "tsql", 0)
            .ok_or_else(|| SqlError::syntax("sp_describe_undeclared_parameters requires @tsql.", 1))?
            .value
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
            ColumnMeta::new("suggested_system_type_name", SqlType::NVarChar(Some(256)), false, false),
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
                    SqlValue::String(ty.sql_server_name().into()),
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
        let prec = match ty {
            SqlType::Bit => 1,
            SqlType::TinyInt => 3,
            SqlType::SmallInt => 5,
            SqlType::Int => 10,
            SqlType::BigInt => 19,
            SqlType::Real => 24,
            SqlType::Float => 53,
            SqlType::Money => 19,
            SqlType::SmallMoney => 10,
            SqlType::Decimal { precision, .. } => *precision,
            SqlType::Date => 10,
            SqlType::DateTime => 23,
            SqlType::SmallDateTime => 16,
            SqlType::DateTime2(s) => 19 + if *s > 0 { *s + 1 } else { 0 },
            SqlType::Time(s) => 8 + if *s > 0 { *s + 1 } else { 0 },
            SqlType::DateTimeOffset(s) => 26 + if *s > 0 { *s + 1 } else { 0 },
            _ => 0,
        };
        let scale = match ty {
            SqlType::Money | SqlType::SmallMoney => 4,
            SqlType::Decimal { scale, .. } => *scale,
            SqlType::DateTime => 3,
            SqlType::SmallDateTime => 0,
            SqlType::DateTime2(s) | SqlType::Time(s) | SqlType::DateTimeOffset(s) => *s,
            _ => 0,
        };
        let tds_type = match ty {
            SqlType::Bit => 104,
            SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt => 38,
            SqlType::Real | SqlType::Float => 109,
            SqlType::Money | SqlType::SmallMoney => 110,
            SqlType::Decimal { .. } => 108,
            SqlType::Date => 40,
            SqlType::Time(_) => 41,
            SqlType::DateTime | SqlType::SmallDateTime => 111,
            SqlType::DateTime2(_) => 42,
            SqlType::DateTimeOffset(_) => 43,
            SqlType::UniqueIdentifier => 36,
            SqlType::Xml => 241,
            SqlType::VarChar(_) => 167,
            SqlType::Char(_) => 175,
            SqlType::NVarChar(_) => 231,
            SqlType::NChar(_) => 239,
            SqlType::VarBinary(_) => 165,
            SqlType::Binary(_) => 173,
            _ => 231,
        };
        let tds_len = match ty {
            SqlType::Xml => 0,
            SqlType::VarChar(None) | SqlType::NVarChar(None) | SqlType::VarBinary(None) => 0,
            SqlType::Decimal { .. } => 17,
            SqlType::Date => 3,
            SqlType::Time(_) => 5,
            SqlType::DateTime2(_) => 8,
            SqlType::DateTimeOffset(_) => 10,
            _ => ty.max_length_bytes() as i32,
        };
        (prec, scale, tds_type, tds_len)
    }

    pub(super) fn run_sp_describe_parameter_encryption(
        &self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tsql = find_param(params, "tsql", 0)
            .ok_or_else(|| SqlError::syntax("sp_describe_parameter_encryption requires @tsql.", 1))?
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
            let key = pname.trim_start_matches('@').to_ascii_lowercase();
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
                table_maps.push((alias.map(|s| s.to_ascii_lowercase()), tm, cmap));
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
                                        && let Some(cm) = cmap.get(&cname.to_ascii_lowercase())
                                    {
                                        out.insert(vname.to_ascii_lowercase(), cm.clone());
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
                        out.insert(vname.to_ascii_lowercase(), cm);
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
                self.collect_param_crypto_from_stmt(then_branch, db_id, out);
                if let Some(el) = else_branch {
                    self.collect_param_crypto_from_stmt(el, db_id, out);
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
        let xml_text = find_param(params, "xmltext", 1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_else(|| "<root/>".into());
        pockettsql_catalog::xml::parse_xml(&xml_text)
            .map_err(|e| SqlError::new(6603, 16, 1, format!("XML parsing error: {e}")))?;
        let handle = self.next_xml_doc;
        self.next_xml_doc += 1;
        self.xml_docs.insert(handle, xml_text);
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
        self.xml_docs.remove(&handle);
        Ok(())
    }

    pub(super) fn run_sp_describe_first_result_set(
        &self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tsql = find_param(params, "tsql", 0)
            .ok_or_else(|| SqlError::syntax("sp_describe_first_result_set requires @tsql.", 1))?
            .value
            .to_display_string();

        let batch = parse_batch(&tsql)?;
        let undeclared = describe_undeclared_parameters(&tsql).unwrap_or_default();

        struct DescribeVars {
            vars: HashMap<String, (SqlType, SqlValue)>,
            fallback: EmptySessionVars,
        }
        impl SessionVarsView for DescribeVars {
            fn get_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
                self.vars.get(&name.to_ascii_lowercase()).cloned()
            }
            fn get_sys_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
                self.fallback.get_sys_var(name)
            }
            fn last_identity(&self) -> Option<i64> {
                None
            }
            fn last_catch_error(&self) -> Option<&SqlError> {
                None
            }
        }

        let mut vars_map = HashMap::new();
        for (name, ty) in undeclared {
            vars_map.insert(
                name.trim_start_matches('@').to_ascii_lowercase(),
                (ty, SqlValue::Null),
            );
        }
        let dvars = DescribeVars {
            vars: vars_map,
            fallback: EmptySessionVars,
        };

        let mut result_cols = Vec::new();
        for s in &batch.statements {
            if let Stmt::Select(sel) = s {
                let bound = bind_select(sel, &self.conn, &dvars)?;
                result_cols = bound.columns;
                break;
            }
        }

        let columns = vec![
            ColumnMeta::new("is_hidden", SqlType::Bit, false, false),
            ColumnMeta::new("column_ordinal", SqlType::Int, false, false),
            ColumnMeta::new("name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("is_nullable", SqlType::Bit, false, false),
            ColumnMeta::new("system_type_id", SqlType::Int, false, false),
            ColumnMeta::new("system_type_name", SqlType::NVarChar(Some(256)), true, false),
            ColumnMeta::new("max_length", SqlType::SmallInt, false, false),
            ColumnMeta::new("precision", SqlType::TinyInt, false, false),
            ColumnMeta::new("scale", SqlType::TinyInt, false, false),
            ColumnMeta::new("collation_name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("user_type_id", SqlType::Int, true, false),
            ColumnMeta::new("user_type_database", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("user_type_schema", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("user_type_name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new(
                "assembly_qualified_type_name",
                SqlType::NVarChar(Some(4000)),
                true,
                false,
            ),
            ColumnMeta::new("xml_collection_id", SqlType::Int, true, false),
            ColumnMeta::new("xml_collection_database", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("xml_collection_schema", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("xml_collection_name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("is_xml_document", SqlType::Bit, false, false),
            ColumnMeta::new("is_case_sensitive", SqlType::Bit, false, false),
            ColumnMeta::new("is_fixed_length_clr_type", SqlType::Bit, false, false),
            ColumnMeta::new("source_server", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("source_database", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("source_schema", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("source_table", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("source_column", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("is_identity_column", SqlType::Bit, true, false),
            ColumnMeta::new("is_part_of_unique_key", SqlType::Bit, true, false),
            ColumnMeta::new("is_updateable", SqlType::Bit, true, false),
            ColumnMeta::new("is_computed_column", SqlType::Bit, true, false),
            ColumnMeta::new("is_sparse_column_set", SqlType::Bit, true, false),
            ColumnMeta::new("ordinal_in_order_by_list", SqlType::SmallInt, true, false),
            ColumnMeta::new("order_by_is_descending", SqlType::Bit, true, false),
            ColumnMeta::new("order_by_list_length", SqlType::SmallInt, true, false),
            ColumnMeta::new("tds_type_id", SqlType::Int, true, false),
            ColumnMeta::new("tds_length", SqlType::Int, true, false),
            ColumnMeta::new("tds_collation_id", SqlType::Int, true, false),
            ColumnMeta::new("tds_collation_sort_id", SqlType::TinyInt, true, false),
        ];

        let rows = result_cols
            .into_iter()
            .enumerate()
            .map(|(i, c)| {
                let (prec, scale) = c.sql_type.catalog_precision_scale();
                let collation = if c.sql_type.is_string() {
                    SqlValue::String("SQL_Latin1_General_CP1_CI_AS".into())
                } else {
                    SqlValue::Null
                };
                vec![
                    SqlValue::Bit(false),
                    SqlValue::Int((i + 1) as i32),
                    if c.name.is_empty() {
                        SqlValue::Null
                    } else {
                        SqlValue::String(c.name)
                    },
                    SqlValue::Bit(c.nullable),
                    SqlValue::Int(c.sql_type.system_type_id() as i32),
                    SqlValue::String(c.sql_type.sql_server_name().into()),
                    SqlValue::SmallInt(c.sql_type.max_length_bytes()),
                    SqlValue::TinyInt(prec),
                    SqlValue::TinyInt(scale),
                    collation,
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
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Bit(c.is_identity),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Bit(false),
                    SqlValue::Bit(false),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                ]
            })
            .collect();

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

    pub(super) fn run_sp_rename(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let obj_raw = find_param(params, "objname", 0)
            .ok_or_else(|| SqlError::syntax("sp_rename requires @objname.", 1))?
            .value
            .to_display_string();
        let new_raw = find_param(params, "newname", 1)
            .ok_or_else(|| SqlError::syntax("sp_rename requires @newname.", 1))?
            .value
            .to_display_string();
        let obj_type = find_param(params, "objtype", 2)
            .map(|p| p.value.to_display_string().to_ascii_uppercase())
            .unwrap_or_else(|| "OBJECT".into());
        let clean_new = new_raw
            .trim()
            .trim_matches(|c| c == '[' || c == ']')
            .to_string();
        let clean_obj = obj_raw.replace(['[', ']'], "");
        let parts: Vec<&str> = clean_obj.split('.').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();

        if obj_type == "COLUMN" {
            if parts.len() < 2 {
                return Err(SqlError::syntax("sp_rename COLUMN requires table.column.", 1));
            }
            let (schema, tbl, old_col) = match parts.len() {
                2 => ("dbo", parts[0], parts[1]),
                _ => (parts[parts.len() - 3], parts[parts.len() - 2], parts[parts.len() - 1]),
            };
            let meta = find_table(&self.conn, schema, tbl)?
                .ok_or_else(|| SqlError::invalid_object(&obj_raw))?;
            self.conn
                .execute_batch(&format!(
                    "ALTER TABLE {} RENAME COLUMN {} TO {}",
                    sqlite_ident(&meta.physical_name),
                    sqlite_ident(old_col),
                    sqlite_ident(&clean_new)
                ))
                .map_err(|e| self.map_sqlite_err(e))?;
            self.conn
                .execute(
                    "UPDATE __sys_columns SET name = ?1 WHERE object_id = ?2 AND name = ?3 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![clean_new, meta.object_id, old_col],
                )
                .map_err(|e| self.map_sqlite_err(e))?;
        } else if obj_type == "INDEX" {
            if parts.len() < 2 {
                return Err(SqlError::syntax("sp_rename INDEX requires table.index.", 1));
            }
            let (schema, tbl, old_idx) = match parts.len() {
                2 => ("dbo", parts[0], parts[1]),
                _ => (
                    parts[parts.len() - 3],
                    parts[parts.len() - 2],
                    parts[parts.len() - 1],
                ),
            };
            let meta = find_table(&self.conn, schema, tbl)?
                .ok_or_else(|| SqlError::invalid_object(&obj_raw))?;
            let old_phys = format!("{}__{}", meta.physical_name, old_idx.to_ascii_lowercase());
            let new_phys = format!("{}__{}", meta.physical_name, clean_new.to_ascii_lowercase());
            let old_bare = old_phys.split_once('.').map(|(_, b)| b).unwrap_or(&old_phys);
            let new_bare = new_phys.split_once('.').map(|(_, b)| b).unwrap_or(&new_phys);
            let db_prefix = meta
                .physical_name
                .split_once('.')
                .map(|(s, _)| s)
                .unwrap_or("main");
            let idx_sql_opt: Option<String> = self
                .conn
                .query_row(
                    &format!(
                        "SELECT sql FROM {}.sqlite_master WHERE type = 'index' AND LOWER(name) = LOWER(?1)",
                        sqlite_ident(db_prefix)
                    ),
                    params![old_bare],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            if let Some(old_sql) = idx_sql_opt {
                self.conn
                    .execute_batch(&format!("DROP INDEX IF EXISTS {}", sqlite_ident(&old_phys)))
                    .map_err(|e| self.map_sqlite_err(e))?;
                let new_sql = old_sql.replacen(old_bare, new_bare, 1);
                self.conn
                    .execute_batch(&new_sql)
                    .map_err(|e| self.map_sqlite_err(e))?;
            }
            self.conn
                .execute(
                    "UPDATE __sys_indexes SET name = ?1 WHERE object_id = ?2 AND name = ?3 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![clean_new, meta.object_id, old_idx],
                )
                .map_err(|e| self.map_sqlite_err(e))?;
        } else {
            let (schema, old_tbl) = match parts.len() {
                0 => return Err(SqlError::invalid_object(&obj_raw)),
                1 => ("dbo", parts[0]),
                _ => (parts[parts.len() - 2], parts[parts.len() - 1]),
            };
            let meta = find_table(&self.conn, schema, old_tbl)?
                .ok_or_else(|| SqlError::invalid_object(&obj_raw))?;
            let new_phys = format!("{}__{}", schema.to_ascii_lowercase(), clean_new.to_ascii_lowercase());
            self.conn
                .execute_batch(&format!(
                    "ALTER TABLE {} RENAME TO {}",
                    sqlite_ident(&meta.physical_name),
                    sqlite_ident(&new_phys)
                ))
                .map_err(|e| self.map_sqlite_err(e))?;
            self.conn
                .execute(
                    "UPDATE __sys_tables SET name = ?1, physical_name = ?2 WHERE object_id = ?3",
                    params![clean_new, new_phys, meta.object_id],
                )
                .map_err(|e| self.map_sqlite_err(e))?;
        }
        Ok(())
    }


}
