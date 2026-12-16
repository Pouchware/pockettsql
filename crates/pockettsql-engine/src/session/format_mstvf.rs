use super::helpers::*;
use super::*;

impl Session {
    pub(super) fn explain_sqlite_plan(&self, sqlite_sql: &str) -> Vec<String> {
        let eqp_sql = format!("EXPLAIN QUERY PLAN {sqlite_sql}");
        let mut details = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(&eqp_sql)
            && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(d) = r.get::<_, String>(3) {
                    details.push(d);
                }
            }
        }
        if details.is_empty() {
            details.push("CONSTANT ROW".to_string());
        }
        details
    }

    pub(super) fn format_showplan_xml(&self, stmt_text: &str, details: &[String]) -> String {
        let escaped_stmt = xml_escape_attr(stmt_text);
        let mut ops_xml = String::new();
        for (idx, detail) in details.iter().enumerate() {
            let phys_op = if detail.contains("USING INDEX") || detail.contains("USING COVERING INDEX") {
                "Index Seek"
            } else if detail.starts_with("SEARCH") {
                "Clustered Index Seek"
            } else if detail.starts_with("SCAN") {
                "Table Scan"
            } else if detail.contains("TEMP B-TREE") {
                "Sort"
            } else {
                "Compute Scalar"
            };
            let escaped_detail = xml_escape_attr(detail);
            ops_xml.push_str(&format!(
                "<RelOp NodeId=\"{idx}\" PhysicalOp=\"{phys_op}\" LogicalOp=\"{phys_op}\" EstimateRows=\"1\" Parallel=\"0\" EstimatedTotalSubtreeCost=\"0.001\" TableCardinality=\"1\"><OutputList/><Warnings><PlanAffectingConvert Expression=\"{escaped_detail}\"/></Warnings></RelOp>"
            ));
        }
        format!(
            "<ShowPlanXML xmlns=\"http://schemas.microsoft.com/sqlserver/2004/07/showplan\" Version=\"1.5\" Build=\"16.0.1000.6\"><BatchSequence><Batch><Statements><StmtSimple StatementText=\"{escaped_stmt}\" StatementId=\"1\" StatementCompId=\"1\" StatementType=\"SELECT\"><QueryPlan CachedPlanSize=\"16\" CompileTime=\"1\" CompileCPU=\"1\">{ops_xml}</QueryPlan></StmtSimple></Statements></Batch></BatchSequence></ShowPlanXML>"
        )
    }

    pub(super) fn build_showplan_all_rows(stmt_text: &str, details: &[String]) -> ResultSet {
        let cols = vec![
            ColumnMeta::new("StmtText", SqlType::NVarChar(None), true, false),
            ColumnMeta::new("StmtId", SqlType::Int, false, false),
            ColumnMeta::new("NodeId", SqlType::Int, false, false),
            ColumnMeta::new("Parent", SqlType::Int, false, false),
            ColumnMeta::new("PhysicalOp", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("LogicalOp", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("Argument", SqlType::NVarChar(None), true, false),
            ColumnMeta::new("DefinedValues", SqlType::NVarChar(None), true, false),
            ColumnMeta::new("EstimateRows", SqlType::Float, false, false),
            ColumnMeta::new("EstimateIO", SqlType::Float, false, false),
            ColumnMeta::new("EstimateCPU", SqlType::Float, false, false),
            ColumnMeta::new("AvgRowSize", SqlType::Int, false, false),
            ColumnMeta::new("TotalSubtreeCost", SqlType::Float, false, false),
            ColumnMeta::new("OutputList", SqlType::NVarChar(None), true, false),
            ColumnMeta::new("Warnings", SqlType::NVarChar(None), true, false),
            ColumnMeta::new("Type", SqlType::NVarChar(Some(128)), false, false),
            ColumnMeta::new("Parallel", SqlType::Bit, false, false),
            ColumnMeta::new("EstimateExecutions", SqlType::Float, false, false),
        ];
        let mut rows = vec![vec![
            SqlValue::String(stmt_text.to_string()),
            SqlValue::Int(1),
            SqlValue::Int(1),
            SqlValue::Int(0),
            SqlValue::Null,
            SqlValue::Null,
            SqlValue::Null,
            SqlValue::Null,
            SqlValue::Float(1.0),
            SqlValue::Float(0.0),
            SqlValue::Float(0.0001),
            SqlValue::Int(32),
            SqlValue::Float(0.001),
            SqlValue::Null,
            SqlValue::Null,
            SqlValue::String("SELECT".into()),
            SqlValue::Bit(false),
            SqlValue::Float(1.0),
        ]];
        for (idx, d) in details.iter().enumerate() {
            rows.push(vec![
                SqlValue::String(format!("  |--{d}")),
                SqlValue::Int(1),
                SqlValue::Int((idx + 2) as i32),
                SqlValue::Int(1),
                SqlValue::String("PlanNode".into()),
                SqlValue::String(d.clone()),
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::Float(1.0),
                SqlValue::Float(0.003125),
                SqlValue::Float(0.0001581),
                SqlValue::Int(32),
                SqlValue::Float(0.0032831),
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::String("PLAN_ROW".into()),
                SqlValue::Bit(false),
                SqlValue::Float(1.0),
            ]);
        }
        ResultSet { columns: cols, rows }
    }

    pub(super) fn emit_planner_showplan(
        &mut self,
        sel: &SelectStmt,
        plan: &pockettsql_planner::PhysicalPlan,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        let stmt_summary = format!("SELECT /*+ CBO */ FROM {}", first_select_table_name(sel));
        if self.showplan_xml {
            let xml = pockettsql_planner::format_plan_xml(&stmt_summary, plan);
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![ColumnMeta::new(
                    "Microsoft SQL Server 2005 XML Showplan",
                    SqlType::NVarChar(None),
                    true,
                    false,
                )],
                rows: vec![vec![SqlValue::String(xml)]],
            }));
            self.rowcount = 1;
        } else if self.showplan_all {
            let lines = pockettsql_planner::format_plan_text(&stmt_summary, plan);
            let rs = Self::build_showplan_all_rows(&stmt_summary, &lines);
            self.rowcount = rs.rows.len() as i32;
            outputs.push(ExecOutput::ResultSet(rs));
        } else {
            let lines = pockettsql_planner::format_plan_text(&stmt_summary, plan);
            let rows: Vec<Vec<SqlValue>> =
                lines.into_iter().map(|s| vec![SqlValue::String(s)]).collect();
            self.rowcount = rows.len() as i32;
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![ColumnMeta::new("StmtText", SqlType::NVarChar(None), true, false)],
                rows,
            }));
        }
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count: self.rowcount as u64,
                is_select: true,
            });
        }
        Ok(FlowSignal::None)
    }

    pub(super) fn emit_showplan(
        &mut self,
        sqlite_sql: &str,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        let details = self.explain_sqlite_plan(sqlite_sql);
        if self.showplan_xml {
            let xml = self.format_showplan_xml(sqlite_sql, &details);
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![ColumnMeta::new(
                    "Microsoft SQL Server 2005 XML Showplan",
                    SqlType::NVarChar(None),
                    true,
                    false,
                )],
                rows: vec![vec![SqlValue::String(xml)]],
            }));
            self.rowcount = 1;
        } else if self.showplan_all {
            let rs = Self::build_showplan_all_rows(sqlite_sql, &details);
            self.rowcount = rs.rows.len() as i32;
            outputs.push(ExecOutput::ResultSet(rs));
        } else {
            let mut rows = vec![vec![SqlValue::String(sqlite_sql.to_string())]];
            for d in details {
                rows.push(vec![SqlValue::String(format!("  |--{d}"))]);
            }
            self.rowcount = rows.len() as i32;
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![ColumnMeta::new("StmtText", SqlType::NVarChar(None), true, false)],
                rows,
            }));
        }
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count: self.rowcount as u64,
                is_select: true,
            });
        }
        Ok(FlowSignal::None)
    }

    pub(super) fn emit_stats_io(&self, table: &str, rows: u64, outputs: &mut Vec<ExecOutput>) {
        let logical_reads = (rows.max(1)).div_ceil(8);
        outputs.push(ExecOutput::Message(format!(
            "Table '{table}'. Scan count 1, logical reads {logical_reads}, physical reads 0, page server reads 0, read-ahead reads 0, lob logical reads 0, lob physical reads 0, lob page server reads 0, lob read-ahead reads 0."
        )));
    }

    pub(super) fn flush_query_store_for_current_db(&mut self) -> Result<(), SqlError> {
        let db = self.current_db();
        let dirty = self.instance.take_dirty_query_store_entries(&db);
        if dirty.is_empty() {
            return Ok(());
        }
        let own_tx = self.trancount == 0 && !self.tx_sqlite_active;
        if own_tx {
            let _ = retry_busy(|| self.conn.execute_batch("BEGIN IMMEDIATE;"));
        }
        for (sql, count_exec, total_us, last_us, last_ms) in dirty {
            let trimmed = sql.trim();
            if trimmed.is_empty() {
                continue;
            }
            let now = chrono::DateTime::from_timestamp_millis(last_ms as i64)
                .map(|dt| dt.naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string())
                .unwrap_or_else(|| {
                    chrono::Utc::now()
                        .naive_utc()
                        .format("%Y-%m-%d %H:%M:%S%.3f")
                        .to_string()
                });
            let _ = self.conn.prepare_cached(
                "INSERT OR IGNORE INTO __sys_query_store_query_text (query_sql_text) VALUES (?1)",
            ).and_then(|mut s| s.execute(params![trimmed]));
            let Ok(text_id) = self.conn.prepare_cached(
                "SELECT query_text_id FROM __sys_query_store_query_text WHERE query_sql_text = ?1",
            ).and_then(|mut s| s.query_row(params![trimmed], |r| r.get::<_, i64>(0))) else {
                continue;
            };
            let qid_opt: Option<i64> = self
                .conn
                .prepare_cached("SELECT query_id FROM __sys_query_store_query WHERE query_text_id = ?1 LIMIT 1")
                .and_then(|mut s| s.query_row(params![text_id], |r| r.get(0)).optional())
                .ok()
                .flatten();
            let query_id = match qid_opt {
                Some(id) => {
                    let _ = self.conn.execute(
                        "UPDATE __sys_query_store_query SET last_execution_time = ?1 WHERE query_id = ?2",
                        params![now, id],
                    );
                    id
                }
                None => {
                    if self.conn.execute(
                        "INSERT INTO __sys_query_store_query (query_text_id, object_id, count_compiles, last_execution_time) VALUES (?1, 0, 1, ?2)",
                        params![text_id, now],
                    ).is_err() {
                        continue;
                    }
                    self.conn.last_insert_rowid()
                }
            };
            let pid_opt: Option<i64> = self
                .conn
                .prepare_cached("SELECT plan_id FROM __sys_query_store_plan WHERE query_id = ?1 LIMIT 1")
                .and_then(|mut s| s.query_row(params![query_id], |r| r.get(0)).optional())
                .ok()
                .flatten();
            let plan_id = match pid_opt {
                Some(pid) => {
                    let _ = self.conn.execute(
                        "UPDATE __sys_query_store_plan SET last_execution_time = ?1 WHERE plan_id = ?2",
                        params![now, pid],
                    );
                    pid
                }
                None => {
                    let bound_sql = self.parse_cached(&sql).ok().and_then(|entry| {
                        let st = entry
                            .batches
                            .iter()
                            .flat_map(|b| b.statements.iter())
                            .find(|s| {
                                matches!(
                                    s,
                                    Stmt::Select(_) | Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_)
                                )
                            })?;
                        match st {
                            Stmt::Select(s) => bind_select(s, &self.conn, self).map(|b| b.sql).ok(),
                            Stmt::Insert(i) => bind_insert(i, &self.conn, self).map(|b| b.sql).ok(),
                            Stmt::Update(u) => bind_update(u, &self.conn, self).map(|b| b.sql).ok(),
                            Stmt::Delete(d) => bind_delete(d, &self.conn, self).map(|b| b.sql).ok(),
                            _ => None,
                        }
                    });
                    let plan_xml = match bound_sql.as_deref() {
                        Some(bsql) => {
                            let details = self.explain_sqlite_plan(bsql);
                            self.format_showplan_xml(&sql, &details)
                        }
                        None => self.format_showplan_xml(&sql, &[String::from("PLAN CACHED")]),
                    };
                    if self.conn.execute(
                        "INSERT INTO __sys_query_store_plan (query_id, query_plan, is_forced_plan, last_execution_time) VALUES (?1, ?2, 0, ?3)",
                        params![query_id, plan_xml, now],
                    ).is_err() {
                        continue;
                    }
                    self.conn.last_insert_rowid()
                }
            };
            let avg_d = if count_exec > 0 {
                (total_us as f64) / (count_exec as f64)
            } else {
                last_us as f64
            };
            let last_d = last_us as f64;
            let reads = 1.0_f64;
            let cur_rs: Option<i64> = self
                .conn
                .prepare_cached("SELECT runtime_stats_id FROM __sys_query_store_runtime_stats WHERE plan_id = ?1 LIMIT 1")
                .and_then(|mut s| s.query_row(params![plan_id], |r| r.get(0)).optional())
                .ok()
                .flatten();
            if let Some(rs_id) = cur_rs {
                let _ = self.conn.execute(
                    "UPDATE __sys_query_store_runtime_stats SET count_executions = ?1, avg_duration = ?2, last_duration = ?3, avg_logical_io_reads = ?4, last_execution_time = ?5 WHERE runtime_stats_id = ?6",
                    params![count_exec as i64, avg_d, last_d, reads, now, rs_id],
                );
            } else {
                let _ = self.conn.execute(
                    "INSERT INTO __sys_query_store_runtime_stats (plan_id, count_executions, avg_duration, last_duration, avg_logical_io_reads, last_execution_time) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![plan_id, count_exec as i64, avg_d, last_d, reads, now],
                );
            }
        }
        if own_tx {
            let _ = retry_busy(|| self.conn.execute_batch("COMMIT;"));
        }
        Ok(())
    }
}

pub(super) fn factor_has_4part_table(tf: &TableFactor) -> bool {
    match tf {
        TableFactor::Table { name, .. } => name.parts.len() == 4,
        TableFactor::TableFunction { name, .. } => {
            name.parts.len() == 1
                && (name.table_name().eq_ignore_ascii_case("OPENQUERY")
                    || name.table_name().eq_ignore_ascii_case("OPENROWSET"))
        }
        TableFactor::Derived { query, .. } => select_has_4part_table(query),
        _ => false,
    }
}

pub(super) fn set_expr_has_4part_table(se: &SetExpr) -> bool {
    match se {
        SetExpr::Query(q) => q.from.iter().any(|tr| {
            factor_has_4part_table(&tr.factor)
                || tr.joins.iter().any(|j| factor_has_4part_table(&j.right))
        }),
        SetExpr::SetOp { left, right, .. } => {
            set_expr_has_4part_table(left) || set_expr_has_4part_table(right)
        }
        SetExpr::Parenthesized(inner) => select_has_4part_table(inner),
    }
}

pub(super) fn select_has_4part_table(sel: &SelectStmt) -> bool {
    sel.ctes.iter().any(|c| select_has_4part_table(&c.query))
        || set_expr_has_4part_table(&sel.body)
}

pub(super) fn first_select_table_name(sel: &SelectStmt) -> &str {
    if let SetExpr::Query(q) = &sel.body
        && let Some(tr) = q.from.first()
        && let TableFactor::Table { name, .. } = &tr.factor
    {
        return name.table_name();
    }
    "Worktable"
}

pub(super) fn xml_escape_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

pub(super) fn format_raiserror_message(template: &str, args: &[SqlValue]) -> String {
    if args.is_empty() {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len());
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0usize;
    let mut arg_idx = 0usize;
    while i < chars.len() {
        if chars[i] == '%' && i + 1 < chars.len() {
            if chars[i + 1] == '%' {
                out.push('%');
                i += 2;
                continue;
            }
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_ascii_digit() || matches!(chars[j], '-' | '+' | '.' | '*' | 'l' | 'I')) {
                j += 1;
            }
            if j < chars.len() && matches!(chars[j], 'd' | 'i' | 'u' | 'o' | 'x' | 'X' | 's' | 'S') {
                if let Some(val) = args.get(arg_idx) {
                    out.push_str(&val.to_display_string());
                    arg_idx += 1;
                }
                i = j + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub(super) fn remap_sqlite_numbered_params(
    sql_frag: &str,
    all_params: &[rusqlite::types::Value],
) -> (String, Vec<rusqlite::types::Value>) {
    let bytes = sql_frag.as_bytes();
    let mut out = String::with_capacity(sql_frag.len());
    let mut mapped = Vec::new();
    let mut idx_map: HashMap<usize, usize> = HashMap::new();
    let mut i = 0usize;
    let mut in_single = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            in_single = !in_single;
            out.push('\'');
            i += 1;
            continue;
        }
        if !in_single && b == b'?' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > start
                && let Ok(orig_idx) = sql_frag[start..end].parse::<usize>()
                && orig_idx >= 1
                && orig_idx <= all_params.len()
            {
                let new_idx = *idx_map.entry(orig_idx).or_insert_with(|| {
                    mapped.push(all_params[orig_idx - 1].clone());
                    mapped.len()
                });
                out.push('?');
                out.push_str(&new_idx.to_string());
                i = end;
                continue;
            }
        }
        out.push(b as char);
        i += 1;
    }
    (out, mapped)
}

pub(crate) fn find_param<'a>(params: &'a [RpcParam], name: &str, pos: usize) -> Option<&'a RpcParam> {
    params
        .iter()
        .find(|p| {
            p.name
                .as_deref()
                .map(|n| n.trim_start_matches('@').eq_ignore_ascii_case(name))
                .unwrap_or(false)
        })
        .or_else(|| params.get(pos).filter(|p| p.name.is_none()))
}

pub(crate) fn coerce_value(val: SqlValue, target: &SqlType) -> Result<SqlValue, SqlError> {
    if val.is_null() {
        return Ok(SqlValue::Null);
    }
    match target {
        SqlType::Bit => Ok(SqlValue::Bit(val.as_bool()?.unwrap_or(false))),
        SqlType::TinyInt => {
            let v = val.as_i64()?.unwrap_or(0);
            u8::try_from(v).map(SqlValue::TinyInt).map_err(|_| {
                SqlError::new(220, 16, 2, "Arithmetic overflow error for data type tinyint.")
            })
        }
        SqlType::SmallInt => {
            let v = val.as_i64()?.unwrap_or(0);
            i16::try_from(v).map(SqlValue::SmallInt).map_err(|_| {
                SqlError::new(220, 16, 2, "Arithmetic overflow error for data type smallint.")
            })
        }
        SqlType::Int => {
            let v = val.as_i64()?.unwrap_or(0);
            i32::try_from(v).map(SqlValue::Int).map_err(|_| {
                SqlError::new(220, 16, 2, "Arithmetic overflow error for data type int.")
            })
        }
        SqlType::BigInt => Ok(SqlValue::BigInt(val.as_i64()?.unwrap_or(0))),
        SqlType::Decimal { scale, .. } => match val {
            SqlValue::Decimal(d) => Ok(SqlValue::Decimal(d.rescale(*scale)?)),
            SqlValue::Int(i) => Ok(SqlValue::Decimal(SqlDecimal::from_i64(i as i64).rescale(*scale)?)),
            SqlValue::BigInt(i) => Ok(SqlValue::Decimal(SqlDecimal::from_i64(i).rescale(*scale)?)),
            SqlValue::String(s) => Ok(SqlValue::Decimal(SqlDecimal::parse(&s)?.rescale(*scale)?)),
            other => Ok(SqlValue::Decimal(
                SqlDecimal::parse(&other.to_display_string())?.rescale(*scale)?,
            )),
        },
        SqlType::Money | SqlType::SmallMoney => {
            let is_sm = matches!(target, SqlType::SmallMoney);
            let dec = match val {
                SqlValue::Decimal(d) => d.rescale(4)?,
                SqlValue::Int(i) => SqlDecimal::from_i64(i as i64).rescale(4)?,
                SqlValue::BigInt(i) => SqlDecimal::from_i64(i).rescale(4)?,
                SqlValue::String(s) => SqlDecimal::parse_money(&s, is_sm)?,
                other => SqlDecimal::parse_money(&other.to_display_string(), is_sm)?,
            };
            if is_sm && (dec.unscaled < i32::MIN as i128 || dec.unscaled > i32::MAX as i128) {
                return Err(SqlError::new(
                    8115,
                    16,
                    8,
                    "Arithmetic overflow error converting expression to data type smallmoney.",
                ));
            }
            Ok(SqlValue::Decimal(dec))
        }
        SqlType::Float => match val {
            SqlValue::Float(f) => Ok(SqlValue::Float(f)),
            SqlValue::Real(f) => Ok(SqlValue::Float(f as f64)),
            SqlValue::TinyInt(i) => Ok(SqlValue::Float(i as f64)),
            SqlValue::SmallInt(i) => Ok(SqlValue::Float(i as f64)),
            SqlValue::Int(i) => Ok(SqlValue::Float(i as f64)),
            SqlValue::BigInt(i) => Ok(SqlValue::Float(i as f64)),
            SqlValue::Bit(b) => Ok(SqlValue::Float(if b { 1.0 } else { 0.0 })),
            SqlValue::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Ok(SqlValue::Float(0.0))
                } else {
                    Ok(SqlValue::Float(
                        t.parse::<f64>()
                            .map_err(|_| SqlError::conversion_failed(&s, "float"))?,
                    ))
                }
            }
            other => Ok(SqlValue::Float(
                other
                    .to_display_string()
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| SqlError::conversion_failed(&other.to_display_string(), "float"))?,
            )),
        },
        SqlType::Real => match val {
            SqlValue::Real(f) => Ok(SqlValue::Real(f)),
            SqlValue::Float(f) => Ok(SqlValue::Real(f as f32)),
            other => {
                let f = match coerce_value(other, &SqlType::Float)? {
                    SqlValue::Float(f) => f as f32,
                    _ => 0.0,
                };
                Ok(SqlValue::Real(f))
            }
        },
        SqlType::Date => match val {
            SqlValue::Date(d) => Ok(SqlValue::Date(d)),
            SqlValue::DateTime2(dt) => Ok(SqlValue::Date(dt.date())),
            SqlValue::DateTimeOffset { dt, .. } => Ok(SqlValue::Date(dt.date())),
            SqlValue::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Ok(SqlValue::Date(
                        chrono::NaiveDate::from_ymd_opt(1900, 1, 1).unwrap(),
                    ))
                } else {
                    pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                        .map(|(dt, _)| SqlValue::Date(dt.date()))
                        .ok_or_else(|| SqlError::conversion_failed(&s, "date"))
                }
            }
            other => Ok(other),
        },
        SqlType::DateTime => match val {
            SqlValue::DateTime2(dt) => pockettsql_catalog::functions::round_sql_datetime(dt)
                .map(SqlValue::DateTime2)
                .map_err(|msg| {
                    SqlError::new(
                        242,
                        16,
                        3,
                        msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                    )
                }),
            SqlValue::Date(d) => pockettsql_catalog::functions::round_sql_datetime(
                d.and_hms_opt(0, 0, 0).unwrap(),
            )
            .map(SqlValue::DateTime2)
            .map_err(|msg| {
                SqlError::new(
                    242,
                    16,
                    3,
                    msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                )
            }),
            SqlValue::DateTimeOffset { dt, .. } => {
                pockettsql_catalog::functions::round_sql_datetime(dt)
                    .map(SqlValue::DateTime2)
                    .map_err(|msg| {
                        SqlError::new(
                            242,
                            16,
                            3,
                            msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                        )
                    })
            }
            SqlValue::String(s) => {
                let t = s.trim();
                let dt = if t.is_empty() {
                    chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap()
                } else {
                    pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                        .map(|(dt, _)| dt)
                        .ok_or_else(|| SqlError::conversion_failed(&s, "datetime"))?
                };
                pockettsql_catalog::functions::round_sql_datetime(dt)
                    .map(SqlValue::DateTime2)
                    .map_err(|msg| {
                        SqlError::new(
                            242,
                            16,
                            3,
                            msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                        )
                    })
            }
            other => Ok(other),
        },
        SqlType::SmallDateTime => match val {
            SqlValue::DateTime2(dt) => pockettsql_catalog::functions::round_smalldatetime(dt)
                .map(SqlValue::DateTime2)
                .map_err(|msg| {
                    SqlError::new(
                        242,
                        16,
                        3,
                        msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                    )
                }),
            SqlValue::Date(d) => pockettsql_catalog::functions::round_smalldatetime(
                d.and_hms_opt(0, 0, 0).unwrap(),
            )
            .map(SqlValue::DateTime2)
            .map_err(|msg| {
                SqlError::new(
                    242,
                    16,
                    3,
                    msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                )
            }),
            SqlValue::DateTimeOffset { dt, .. } => {
                pockettsql_catalog::functions::round_smalldatetime(dt)
                    .map(SqlValue::DateTime2)
                    .map_err(|msg| {
                        SqlError::new(
                            242,
                            16,
                            3,
                            msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                        )
                    })
            }
            SqlValue::String(s) => {
                let t = s.trim();
                let dt = if t.is_empty() {
                    chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap()
                } else {
                    pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                        .map(|(dt, _)| dt)
                        .ok_or_else(|| SqlError::conversion_failed(&s, "smalldatetime"))?
                };
                pockettsql_catalog::functions::round_smalldatetime(dt)
                    .map(SqlValue::DateTime2)
                    .map_err(|msg| {
                        SqlError::new(
                            242,
                            16,
                            3,
                            msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                        )
                    })
            }
            other => Ok(other),
        },
        SqlType::DateTime2(scale) => {
            use chrono::Datelike;
            let sc = u32::from(*scale);
            match val {
                SqlValue::DateTime2(dt) => {
                    if !(1..=9999).contains(&dt.date().year()) {
                        return Err(SqlError::conversion_failed("datetime2", "datetime2"));
                    }
                    Ok(SqlValue::DateTime2(pockettsql_catalog::tz::round_dt_to_scale(
                        dt, sc,
                    )))
                }
                SqlValue::Date(d) => Ok(SqlValue::DateTime2(d.and_hms_opt(0, 0, 0).unwrap())),
                SqlValue::DateTimeOffset { dt, .. } => {
                    if !(1..=9999).contains(&dt.date().year()) {
                        return Err(SqlError::conversion_failed("datetime2", "datetime2"));
                    }
                    Ok(SqlValue::DateTime2(pockettsql_catalog::tz::round_dt_to_scale(
                        dt, sc,
                    )))
                }
                SqlValue::String(s) => {
                    let t = s.trim();
                    if t.is_empty() {
                        Ok(SqlValue::DateTime2(
                            chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                                .unwrap()
                                .and_hms_opt(0, 0, 0)
                                .unwrap(),
                        ))
                    } else {
                        let (dt, _) = pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                            .ok_or_else(|| SqlError::conversion_failed(&s, "datetime2"))?;
                        if !(1..=9999).contains(&dt.date().year()) {
                            return Err(SqlError::conversion_failed(&s, "datetime2"));
                        }
                        Ok(SqlValue::DateTime2(pockettsql_catalog::tz::round_dt_to_scale(
                            dt, sc,
                        )))
                    }
                }
                other => Ok(other),
            }
        }
        SqlType::DateTimeOffset(scale) => {
            use chrono::Datelike;
            let sc = u32::from(*scale);
            match val {
                SqlValue::DateTimeOffset { dt, offset_minutes } => {
                    if !(1..=9999).contains(&dt.date().year()) {
                        return Err(SqlError::conversion_failed("datetimeoffset", "datetimeoffset"));
                    }
                    Ok(SqlValue::DateTimeOffset {
                        dt: pockettsql_catalog::tz::round_dt_to_scale(dt, sc),
                        offset_minutes,
                    })
                }
                SqlValue::Date(d) => Ok(SqlValue::DateTimeOffset {
                    dt: d.and_hms_opt(0, 0, 0).unwrap(),
                    offset_minutes: 0,
                }),
                SqlValue::DateTime2(dt) => Ok(SqlValue::DateTimeOffset {
                    dt: pockettsql_catalog::tz::round_dt_to_scale(dt, sc),
                    offset_minutes: 0,
                }),
                SqlValue::String(s) => {
                    let t = s.trim();
                    if t.is_empty() {
                        Ok(SqlValue::DateTimeOffset {
                            dt: chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                                .unwrap()
                                .and_hms_opt(0, 0, 0)
                                .unwrap(),
                            offset_minutes: 0,
                        })
                    } else {
                        let (dt, offset_minutes) =
                            pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                                .ok_or_else(|| SqlError::conversion_failed(&s, "datetimeoffset"))?;
                        if !(1..=9999).contains(&dt.date().year()) {
                            return Err(SqlError::conversion_failed(&s, "datetimeoffset"));
                        }
                        Ok(SqlValue::DateTimeOffset {
                            dt: pockettsql_catalog::tz::round_dt_to_scale(dt, sc),
                            offset_minutes,
                        })
                    }
                }
                other => Ok(other),
            }
        }
        SqlType::UniqueIdentifier => match val {
            SqlValue::Guid(g) => Ok(SqlValue::Guid(g)),
            SqlValue::String(s) => pockettsql_types::parse_guid_str(&s).map(SqlValue::Guid),
            SqlValue::Binary(b) if b.len() == 16 => {
                let mut arr = [0u8; 16];
                arr.copy_from_slice(&b);
                Ok(SqlValue::Guid(arr))
            }
            other => Ok(other),
        },
        SqlType::Char(_)
        | SqlType::VarChar(_)
        | SqlType::NChar(_)
        | SqlType::NVarChar(_)
        | SqlType::Xml
        | SqlType::HierarchyId
        | SqlType::Geometry
        | SqlType::Geography
        | SqlType::Json
        | SqlType::Vector(_) => Ok(SqlValue::String(val.to_display_string())),
        SqlType::SqlVariant => match val {
            v @ SqlValue::Variant { .. } => Ok(v),
            other => Ok(SqlValue::Variant {
                base_type: Box::new(other.default_type()),
                value: Box::new(other),
            }),
        },
        _ => Ok(val),
    }
}

pub(super) fn apply_assign_op(
    op: AssignOp,
    cur: SqlValue,
    rhs: SqlValue,
    ty: &SqlType,
) -> Result<SqlValue, SqlError> {
    if matches!(op, AssignOp::Assign) {
        return Ok(rhs);
    }
    if cur.is_null() || rhs.is_null() {
        return Ok(SqlValue::Null);
    }
    if ty.is_string()
        && matches!(op, AssignOp::AddAssign) {
            return Ok(SqlValue::String(format!(
                "{}{}",
                cur.to_display_string(),
                rhs.to_display_string()
            )));
        }
    if let (SqlValue::Decimal(a), SqlValue::Decimal(b)) = (&cur, &rhs) {
        let res = match op {
            AssignOp::AddAssign => a.checked_add(*b)?,
            AssignOp::SubAssign => a.checked_sub(*b)?,
            AssignOp::MulAssign => a.checked_mul(*b)?,
            AssignOp::DivAssign => a.checked_div(*b)?,
            _ => *b,
        };
        return Ok(SqlValue::Decimal(res));
    }
    let a = cur.as_i64()?.unwrap_or(0);
    let b = rhs.as_i64()?.unwrap_or(0);
    let out = match op {
        AssignOp::AddAssign => a.wrapping_add(b),
        AssignOp::SubAssign => a.wrapping_sub(b),
        AssignOp::MulAssign => a.wrapping_mul(b),
        AssignOp::DivAssign => {
            if b == 0 {
                return Err(SqlError::divide_by_zero());
            }
            a / b
        }
        AssignOp::ModAssign => {
            if b == 0 {
                return Err(SqlError::divide_by_zero());
            }
            a % b
        }
        AssignOp::Assign => b,
    };
    coerce_value(SqlValue::BigInt(out), ty)
}

pub(super) fn build_update_output_row(
    out: &pockettsql_parser::OutputClause,
    cols: &[pockettsql_catalog::ColumnCatalogMeta],
    old_row: &[SqlValue],
    new_row: &[SqlValue],
) -> Vec<SqlValue> {
    let mut row = Vec::new();
    for item in &out.items {
        match item {
            pockettsql_parser::SelectItem::Wildcard => {
                row.extend(new_row.iter().cloned());
            }
            pockettsql_parser::SelectItem::QualifiedWildcard(q) => {
                if q.table_name().eq_ignore_ascii_case("DELETED") {
                    row.extend(old_row.iter().cloned());
                } else {
                    row.extend(new_row.iter().cloned());
                }
            }
            pockettsql_parser::SelectItem::Expr { expr, .. } => match expr {
                Expr::CompoundIdent(parts) if parts.len() >= 2 => {
                    let qual = &parts[parts.len() - 2];
                    let cname = &parts[parts.len() - 1];
                    let idx = cols
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case(cname));
                    let val = idx
                        .and_then(|i| {
                            if qual.eq_ignore_ascii_case("DELETED") {
                                old_row.get(i).cloned()
                            } else {
                                new_row.get(i).cloned()
                            }
                        })
                        .unwrap_or(SqlValue::Null);
                    row.push(val);
                }
                Expr::Ident(cname) => {
                    let idx = cols
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case(cname));
                    row.push(idx.and_then(|i| new_row.get(i).cloned()).unwrap_or(SqlValue::Null));
                }
                Expr::Int(s) => row.push(s.parse::<i32>().map(SqlValue::Int).unwrap_or(SqlValue::Null)),
                Expr::String { value, .. } => row.push(SqlValue::String(value.clone())),
                _ => row.push(SqlValue::Null),
            },
        }
    }
    row
}

pub(crate) fn split_two_part_name(raw: &str) -> (Option<&str>, &str) {
    let parts: Vec<&str> = raw
        .split('.')
        .map(|p| p.trim().trim_matches(|c| c == '[' || c == ']' || c == '"'))
        .collect();
    if parts.len() >= 2 {
        (Some(parts[parts.len() - 2]), parts[parts.len() - 1])
    } else {
        (None, parts[0])
    }
}

pub(super) fn find_table_in_attached_schema(
    conn: &Connection,
    attach_alias: &str,
    schema_name: &str,
    table_name: &str,
) -> Option<TableMeta> {
    let qa = sqlite_ident(attach_alias);
    let row: (i64, i64, String, String, String) = conn
        .query_row(
            &format!(
                r#"
                SELECT t.object_id, t.schema_id, s.name, t.name, t.physical_name
                FROM {qa}.__sys_tables t
                JOIN {qa}.__sys_schemas s ON s.schema_id = t.schema_id
                WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                  AND t.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                "#
            ),
            rusqlite::params![schema_name, table_name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .ok()??;

    let mut stmt = conn
        .prepare(&format!(
            r#"
            SELECT column_id, name, type_spec, is_nullable, is_identity,
                   identity_seed, identity_increment, is_primary_key,
                   default_expr, collation_name
            FROM {qa}.__sys_columns
            WHERE object_id = ?1
            ORDER BY column_id ASC
            "#
        ))
        .ok()?;
    let rows = stmt
        .query_map(rusqlite::params![row.0], |r| {
            let type_spec: String = r.get(2)?;
            let sql_type = SqlType::deserialize_spec(&type_spec).unwrap_or(SqlType::NVarChar(None));
            Ok(ColumnCatalogMeta {
                column_id: r.get(0)?,
                name: r.get(1)?,
                sql_type,
                nullable: r.get::<_, i64>(3)? != 0,
                is_identity: r.get::<_, i64>(4)? != 0,
                identity_seed: r.get(5)?,
                identity_increment: r.get(6)?,
                is_primary_key: r.get::<_, i64>(7)? != 0,
                is_computed: false,
                default_expr: r.get(8)?,
                collation_name: r.get(9)?,
                masking_function: None,
            })
        })
        .ok()?;
    let mut columns = Vec::new();
    for item in rows {
        columns.push(item.ok()?);
    }
    Some(TableMeta {
        object_id: row.0,
        schema_id: row.1,
        schema_name: row.2,
        table_name: row.3,
        physical_name: row.4,
        filegroup: "PRIMARY".into(),
        columns,
    })
}

pub(super) fn format_resultset_as_json(
    rs: &ResultSet,
    fj: &ForJsonSpec,
    json_flags: &[bool],
) -> Result<String, SqlError> {
    if !fj.auto_mode && rs.columns.iter().any(|c| c.name.is_empty()) {
        return Err(SqlError::new(
            13600,
            16,
            1,
            "Column expressions and data sources without names or aliases cannot be formatted as JSON text using FOR JSON clause. Add alias to the unnamed column or table.",
        ));
    }
    let mut row_strs = Vec::with_capacity(rs.rows.len());
    for row in &rs.rows {
        let mut obj = serde_json::Map::new();
        let mut auto_pairs: Vec<(String, serde_json::Value)> = Vec::new();
        for (idx, (col, val)) in rs.columns.iter().zip(row.iter()).enumerate() {
            if val.is_null() && !fj.include_null_values {
                continue;
            }
            let key = col.name.clone();
            let jv = if json_flags.get(idx).copied().unwrap_or(false)
                && let SqlValue::String(s) = val
            {
                serde_json::from_str::<serde_json::Value>(s)
                    .unwrap_or_else(|_| sql_value_to_json(val))
            } else {
                sql_value_to_json(val)
            };
            if fj.auto_mode {
                auto_pairs.push((key, jv));
            } else if key.contains('.') {
                insert_nested_json(&mut obj, &key, jv);
            } else {
                obj.insert(key, jv);
            }
        }
        if fj.auto_mode {
            let mut s = String::from("{");
            for (i, (k, v)) in auto_pairs.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                let k_json = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string());
                s.push_str(&k_json);
                s.push(':');
                s.push_str(&v.to_string());
            }
            s.push('}');
            row_strs.push(s);
        } else {
            row_strs.push(serde_json::Value::Object(obj).to_string());
        }
    }
    if fj.without_array_wrapper && fj.root.is_none() {
        if row_strs.is_empty() {
            return Ok(String::new());
        }
        return Ok(row_strs.join(","));
    }
    let body_str = if fj.without_array_wrapper && row_strs.len() == 1 {
        row_strs.into_iter().next().unwrap()
    } else {
        format!("[{}]", row_strs.join(","))
    };
    Ok(if let Some(root_key) = &fj.root {
        let rk = serde_json::to_string(root_key).unwrap_or_else(|_| "\"root\"".to_string());
        format!("{{{rk}:{body_str}}}")
    } else {
        body_str
    })
}

pub(super) fn format_resultset_as_xml_for_select(
    sel: &SelectStmt,
    rs: &ResultSet,
    fx: &ForXmlSpec,
) -> String {
    match &fx.mode {
        ForXmlMode::Auto => {
            let col_names: Vec<String> = rs.columns.iter().map(|c| c.name.clone()).collect();
            let col_tables = derive_for_xml_auto_tables(sel, col_names.len());
            let rows: Vec<Vec<Option<String>>> = rs
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|val| {
                            if val.is_null() {
                                None
                            } else {
                                Some(val.to_display_string())
                            }
                        })
                        .collect()
                })
                .collect();
            pockettsql_catalog::xml::format_rows_as_xml_auto_with_ns(
                &col_names,
                &col_tables,
                &rows,
                fx.root.as_deref(),
                fx.elements,
                fx.elements_xsinil,
                &sel.xml_namespaces,
            )
        }
        ForXmlMode::Explicit => {
            let col_names: Vec<String> = rs.columns.iter().map(|c| c.name.clone()).collect();
            let rows: Vec<Vec<Option<String>>> = rs
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|val| {
                            if val.is_null() {
                                None
                            } else {
                                Some(val.to_display_string())
                            }
                        })
                        .collect()
                })
                .collect();
            pockettsql_catalog::xml::format_rows_as_xml_explicit(
                &col_names,
                &rows,
                fx.root.as_deref(),
                fx.elements_xsinil,
            )
        }
        _ => format_resultset_as_xml_with_ns(rs, fx, &sel.xml_namespaces),
    }
}

pub(super) fn derive_for_xml_auto_tables(sel: &SelectStmt, col_len: usize) -> Vec<String> {
    let SetExpr::Query(q) = &sel.body else {
        return vec!["row".into(); col_len];
    };
    let mut table_entries: Vec<(String, String)> = Vec::new();
    let push_tf = |tf: &TableFactor, entries: &mut Vec<(String, String)>| {
        if let TableFactor::Table { name, alias, .. } = tf {
            let tname = name.table_name().to_string();
            let key = alias
                .as_ref()
                .map(|a| a.to_string())
                .unwrap_or_else(|| tname.clone());
            entries.push((key, tname));
        }
    };
    for tr in &q.from {
        push_tf(&tr.factor, &mut table_entries);
        for j in &tr.joins {
            push_tf(&j.right, &mut table_entries);
        }
    }
    let default_tbl = table_entries
        .first()
        .map(|(k, _)| k.clone())
        .unwrap_or_else(|| "row".into());
    if table_entries.len() <= 1 && q.projection.len() != col_len {
        return vec![default_tbl; col_len];
    }
    let mut out = Vec::with_capacity(col_len);
    for item in &q.projection {
        match item {
            SelectItem::QualifiedWildcard(qual_name) => {
                let qual = qual_name.table_name();
                let tag = table_entries
                    .iter()
                    .find(|(k, t)| k.eq_ignore_ascii_case(qual) || t.eq_ignore_ascii_case(qual))
                    .map(|(k, _)| k.clone())
                    .unwrap_or_else(|| qual.to_string());
                out.push(tag);
            }
            SelectItem::Wildcard => out.push(default_tbl.clone()),
            SelectItem::Expr { expr, .. } => {
                let tag = match expr {
                    Expr::CompoundIdent(parts) if parts.len() >= 2 => {
                        let q = &parts[parts.len() - 2];
                        table_entries
                            .iter()
                            .find(|(k, t)| k.eq_ignore_ascii_case(q) || t.eq_ignore_ascii_case(q))
                            .map(|(k, _)| k.clone())
                            .unwrap_or_else(|| q.clone())
                    }
                    _ => default_tbl.clone(),
                };
                out.push(tag);
            }
        }
    }
    while out.len() < col_len {
        out.push(default_tbl.clone());
    }
    out.truncate(col_len);
    out
}

pub(super) fn format_resultset_as_xml_with_ns(
    rs: &ResultSet,
    fx: &ForXmlSpec,
    xml_namespaces: &[(Option<String>, String)],
) -> String {
    let row_tag: Option<String> = match &fx.mode {
        ForXmlMode::Raw(opt) => Some(opt.clone().unwrap_or_else(|| "row".into())),
        ForXmlMode::Auto | ForXmlMode::Explicit => Some("row".into()),
        ForXmlMode::Path(None) => Some("row".into()),
        ForXmlMode::Path(Some(p)) => {
            if p.is_empty() {
                None
            } else {
                Some(p.clone())
            }
        }
    };
    let use_elements = matches!(fx.mode, ForXmlMode::Path(_)) || fx.elements;
    let col_names: Vec<String> = rs.columns.iter().map(|c| c.name.clone()).collect();
    let rows: Vec<Vec<Option<String>>> = rs
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|val| {
                    if val.is_null() {
                        None
                    } else {
                        Some(val.to_display_string())
                    }
                })
                .collect()
        })
        .collect();
    pockettsql_catalog::xml::format_rows_as_xml_with_ns(
        &col_names,
        &rows,
        row_tag.as_deref(),
        fx.root.as_deref(),
        use_elements,
        fx.elements_xsinil,
        xml_namespaces,
    )
}

pub(super) fn insert_nested_json(
    root: &mut serde_json::Map<String, serde_json::Value>,
    dotted_key: &str,
    val: serde_json::Value,
) {
    let mut parts = dotted_key.split('.').peekable();
    let mut cur = root;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            cur.insert(part.to_string(), val);
            return;
        }
        let entry = cur
            .entry(part.to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if !entry.is_object() {
            *entry = serde_json::Value::Object(serde_json::Map::new());
        }
        cur = entry.as_object_mut().unwrap();
    }
}

pub(super) fn sql_value_to_json(val: &SqlValue) -> serde_json::Value {
    match val {
        SqlValue::Null => serde_json::Value::Null,
        SqlValue::Bit(b) => serde_json::Value::Bool(*b),
        SqlValue::TinyInt(v) => serde_json::Value::Number((*v).into()),
        SqlValue::SmallInt(v) => serde_json::Value::Number((*v).into()),
        SqlValue::Int(v) => serde_json::Value::Number((*v).into()),
        SqlValue::BigInt(v) => serde_json::Value::Number((*v).into()),
        SqlValue::Real(f) => serde_json::Number::from_f64(*f as f64)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        SqlValue::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        SqlValue::Decimal(d) => {
            if let Ok(n) = serde_json::from_str::<serde_json::Number>(&d.to_string()) {
                serde_json::Value::Number(n)
            } else {
                serde_json::Value::String(d.to_string())
            }
        }
        _ => serde_json::Value::String(val.to_display_string()),
    }
}

pub(super) fn retry_busy<T, F>(mut op: F) -> Result<T, rusqlite::Error>
where
    F: FnMut() -> Result<T, rusqlite::Error>,
{
    let started = std::time::Instant::now();
    let mut attempt = 0u32;
    loop {
        match op() {
            Ok(v) => return Ok(v),
            Err(rusqlite::Error::SqliteFailure(f, _))
                if (f.code == rusqlite::ErrorCode::DatabaseBusy
                    || f.code == rusqlite::ErrorCode::DatabaseLocked)
                    && attempt < 4
                    && started.elapsed() < std::time::Duration::from_secs(10) =>
            {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis((5 * attempt as u64).min(50)));
            }
            Err(e) => return Err(e),
        }
    }
}

pub(super) fn retry_busy_cancellable<T, F>(cancel_flag: &AtomicBool, mut op: F) -> Result<T, rusqlite::Error>
where
    F: FnMut() -> Result<T, rusqlite::Error>,
{
    let started = std::time::Instant::now();
    let mut attempt = 0u32;
    loop {
        if cancel_flag.load(Ordering::Acquire) {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
                Some("interrupted".to_string()),
            ));
        }
        match op() {
            Ok(v) => return Ok(v),
            Err(rusqlite::Error::SqliteFailure(f, _))
                if (f.code == rusqlite::ErrorCode::DatabaseBusy
                    || f.code == rusqlite::ErrorCode::DatabaseLocked)
                    && attempt < 4
                    && started.elapsed() < std::time::Duration::from_secs(10)
                    && !cancel_flag.load(Ordering::Acquire) =>
            {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis((5 * attempt as u64).min(50)));
            }
            Err(e) => return Err(e),
        }
    }
}

impl Session {
    pub(super) fn resolve_alias_obj(&self, obj: &ObjectName) -> Result<Option<SqlType>, SqlError> {
        resolve_alias_obj_on_conn(&self.conn, obj)
    }

    pub(super) fn emit_output_rows_for_insert(
        &mut self,
        out: &pockettsql_parser::OutputClause,
        cols: &[pockettsql_catalog::ColumnCatalogMeta],
        inserted_rows: &[Vec<SqlValue>],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let mut out_columns = Vec::new();
        for item in &out.items {
            match item {
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                    for c in cols {
                        out_columns.push(ColumnMeta::new(
                            c.name.clone(),
                            c.sql_type.clone(),
                            c.nullable,
                            c.is_identity,
                        ));
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    let (cname, cty) = match expr {
                        Expr::CompoundIdent(parts) if parts.len() >= 2 => {
                            let cname = parts.last().cloned().unwrap_or_default();
                            let found = cols.iter().find(|c| c.name.eq_ignore_ascii_case(&cname));
                            (
                                alias.clone().unwrap_or(cname),
                                found.map(|c| c.sql_type.clone()).unwrap_or(SqlType::NVarChar(None)),
                            )
                        }
                        Expr::Ident(c) => {
                            let found = cols.iter().find(|col| col.name.eq_ignore_ascii_case(c));
                            (
                                alias.clone().unwrap_or_else(|| c.clone()),
                                found.map(|col| col.sql_type.clone()).unwrap_or(SqlType::NVarChar(None)),
                            )
                        }
                        Expr::Int(_) => (alias.clone().unwrap_or_default(), SqlType::Int),
                        _ => (alias.clone().unwrap_or_default(), SqlType::NVarChar(None)),
                    };
                    out_columns.push(ColumnMeta::new(cname, cty, true, false));
                }
            }
        }
        let empty: Vec<SqlValue> = Vec::new();
        let out_rows: Vec<Vec<SqlValue>> = inserted_rows
            .iter()
            .map(|r| build_update_output_row(out, cols, &empty, r))
            .collect();
        if let Some((into_obj, into_cols)) = &out.into_table {
            let (into_phys, into_meta_cols) = self.resolve_table_or_temp(into_obj)?;
            let target_cols = if into_cols.is_empty() {
                into_meta_cols.iter().map(|c| c.name.clone()).collect()
            } else {
                into_cols.clone()
            };
            self.insert_rows_into_physical(&into_phys, &target_cols, &out_rows)?;
        } else {
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: out_columns,
                rows: out_rows,
            }));
        }
        Ok(())
    }

    pub(super) fn resolve_table_or_temp(
        &self,
        obj: &ObjectName,
    ) -> Result<(String, Vec<pockettsql_catalog::ColumnCatalogMeta>), SqlError> {
        let tname = obj.table_name();
        if is_temp_or_var_obj(obj)
            && let Some(tm) = self.temp_tables.get(&tname.to_ascii_lowercase())
        {
            return Ok((tm.physical_name.clone(), tm.columns.clone()));
        }
        let tm = self.resolve_user_table(obj)?;
        Ok((tm.physical_name, tm.columns))
    }

    pub(super) fn apply_result_sets_spec(
        &self,
        rpc_outputs: &mut [ExecOutput],
        spec: &ResultSetsSpec,
    ) -> Result<(), SqlError> {
        match spec {
            ResultSetsSpec::Undefined => Ok(()),
            ResultSetsSpec::None => {
                if rpc_outputs.iter().any(|o| matches!(o, ExecOutput::ResultSet(_))) {
                    return Err(SqlError::new(
                        11535,
                        16,
                        1,
                        "EXECUTE statement failed because its WITH RESULT SETS clause specified 0 result set(s), and the statement tried to send more result sets than this.",
                    ));
                }
                Ok(())
            }
            ResultSetsSpec::Definitions(defs) => {
                let mut rs_idx = 0usize;
                for out in rpc_outputs.iter_mut() {
                    if let ExecOutput::ResultSet(rs) = out {
                        let Some(col_defs) = defs.get(rs_idx) else {
                            return Err(SqlError::new(
                                11535,
                                16,
                                1,
                                "EXECUTE statement failed because its WITH RESULT SETS clause specified fewer result set(s) than the statement sent.",
                            ));
                        };
                        if rs.columns.len() != col_defs.len() {
                            return Err(SqlError::new(
                                11537,
                                16,
                                1,
                                format!(
                                    "EXECUTE statement failed because its WITH RESULT SETS clause specified {} column(s) for result set number {}, but the statement sent {} column(s) at run time.",
                                    col_defs.len(),
                                    rs_idx + 1,
                                    rs.columns.len()
                                ),
                            ));
                        }
                        let mut resolved_defs = Vec::with_capacity(col_defs.len());
                        for (ci, (cname, cty, cnull)) in col_defs.iter().enumerate() {
                            let (eff_ty, alias_null) = resolve_sql_type_alias(&self.conn, cty)?;
                            let eff_null = *cnull && alias_null.unwrap_or(true);
                            rs.columns[ci].name = cname.clone();
                            rs.columns[ci].sql_type = eff_ty.clone();
                            rs.columns[ci].nullable = eff_null;
                            resolved_defs.push(eff_ty);
                        }
                        for row in &mut rs.rows {
                            for (ci, val) in row.iter_mut().enumerate() {
                                let taken = std::mem::replace(val, SqlValue::Null);
                                *val = coerce_value(taken, &resolved_defs[ci])?;
                            }
                        }
                        rs_idx += 1;
                    }
                }
                if rs_idx != defs.len() {
                    return Err(SqlError::new(
                        11535,
                        16,
                        1,
                        format!(
                            "EXECUTE statement failed because its WITH RESULT SETS clause specified {} result set(s), and the statement tried to send {} result set(s).",
                            defs.len(),
                            rs_idx
                        ),
                    ));
                }
                Ok(())
            }
        }
    }

    pub(super) fn create_var_from_table_type(
        &mut self,
        var_name: &str,
        tt_obj: &ObjectName,
    ) -> Result<TableMeta, SqlError> {
        let schema = tt_obj.schema_name().unwrap_or("dbo");
        let tbl = tt_obj.table_name();
        let (_, json_str) = find_table_type(&self.conn, schema, tbl)?
            .or_else(|| {
                if tt_obj.schema_name().is_none() {
                    find_table_type(&self.conn, "dbo", tbl).ok().flatten()
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                SqlError::new(
                    2715,
                    16,
                    3,
                    format!(
                        "Column, parameter, or variable : Cannot find data type {}.",
                        tt_obj.display()
                    ),
                )
            })?;
        let val: serde_json::Value = serde_json::from_str(&json_str)
            .map_err(|e| SqlError::internal(format!("Corrupt table type metadata: {e}")))?;
        let ddl = val
            .get("ddl")
            .and_then(|v| v.as_str())
            .ok_or_else(|| SqlError::internal("Missing ddl in table type metadata."))?;
        let batch = parse_batch(ddl)?;
        let Some(Stmt::CreateTable(ct)) = batch.statements.first() else {
            return Err(SqlError::internal("Corrupt table type DDL."));
        };
        let full_name = if var_name.starts_with('@') {
            var_name.to_string()
        } else {
            format!("@{var_name}")
        };
        self.create_temp_table(&full_name, &ct.columns, &ct.constraints, false)
    }

    pub(super) fn read_all_table_rows(&self, tm: &TableMeta) -> Result<Vec<Vec<SqlValue>>, SqlError> {
        if tm.columns.is_empty() {
            return Ok(Vec::new());
        }
        let cols_sql: Vec<String> = tm.columns.iter().map(|c| sqlite_ident(&c.name)).collect();
        let sql = format!(
            "SELECT {} FROM {}",
            cols_sql.join(", "),
            sqlite_ident(&tm.physical_name)
        );
        let mut stmt = self.conn.prepare(&sql).map_err(|e| self.map_sqlite_err(e))?;
        let mut iter = stmt.query([]).map_err(|e| self.map_sqlite_err(e))?;
        let mut rows = Vec::new();
        while let Some(r) = iter.next().map_err(|e| self.map_sqlite_err(e))? {
            let mut vals = Vec::with_capacity(tm.columns.len());
            for (i, c) in tm.columns.iter().enumerate() {
                let raw = r.get_ref(i).map_err(|e| self.map_sqlite_err(e))?;
                vals.push(sqlite_value_to_sql_value(raw, &c.sql_type)?);
            }
            rows.push(vals);
        }
        Ok(rows)
    }

    pub(super) fn has_any_mstvf_cached(&self) -> bool {
        if self.tx_had_ddl {
            return self
                .conn
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM __sys_modules WHERE object_type = 'TF')")
                .and_then(|mut s| s.query_row([], |r| r.get::<_, i64>(0)))
                .map(|v| v != 0)
                .unwrap_or(true);
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        {
            let guard = self.catalog_cache.inner.read();
            if let Some(has) = guard.has_any_mstvf {
                return has;
            }
        }
        let has: bool = self
            .conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM __sys_modules WHERE object_type = 'TF')")
            .and_then(|mut s| s.query_row([], |r| r.get::<_, i64>(0)))
            .map(|v| v != 0)
            .unwrap_or(true);
        let mut guard = self.catalog_cache.inner.write();
        if guard.schema_ver == cur_ver {
            guard.has_any_mstvf = Some(has);
        }
        has
    }

    pub(super) fn materialize_mstvfs_in_select(
        &mut self,
        sel: &SelectStmt,
    ) -> Result<(Option<SelectStmt>, Vec<String>), SqlError> {
        if !self.has_any_mstvf_cached() && !select_has_4part_table(sel) {
            return Ok((None, Vec::new()));
        }
        let mut temps = Vec::new();
        let mut changed = false;

        let mut new_ctes = Vec::with_capacity(sel.ctes.len());
        for cte in &sel.ctes {
            let (rw, t) = self.materialize_mstvfs_in_select(&cte.query)?;
            temps.extend(t);
            if let Some(q) = rw {
                changed = true;
                let mut cp = cte.clone();
                cp.query = Box::new(q);
                new_ctes.push(cp);
            } else {
                new_ctes.push(cte.clone());
            }
        }

        let (new_body, b_changed) = match self.materialize_mstvfs_in_set_expr(&sel.body, &mut temps) {
            Ok(v) => v,
            Err(e) => {
                self.drop_mstvf_temps(&temps);
                return Err(e);
            }
        };
        if b_changed {
            changed = true;
        }

        if !changed {
            return Ok((None, temps));
        }
        let mut out = sel.clone();
        out.ctes = new_ctes;
        out.body = new_body;
        Ok((Some(out), temps))
    }

    pub(super) fn materialize_mstvfs_in_set_expr(
        &mut self,
        se: &SetExpr,
        temps: &mut Vec<String>,
    ) -> Result<(SetExpr, bool), SqlError> {
        match se {
            SetExpr::Query(q) => {
                let mut changed = false;
                let mut new_from = Vec::with_capacity(q.from.len());
                for tr in &q.from {
                    let (new_fac, f_ch) = self.materialize_mstvfs_in_factor(&tr.factor, temps)?;
                    changed |= f_ch;
                    let mut new_joins = Vec::with_capacity(tr.joins.len());
                    for j in &tr.joins {
                        let (nj_fac, j_ch) = self.materialize_mstvfs_in_factor(&j.right, temps)?;
                        changed |= j_ch;
                        let mut nj = j.clone();
                        nj.right = nj_fac;
                        new_joins.push(nj);
                    }
                    new_from.push(pockettsql_parser::TableRef {
                        factor: new_fac,
                        joins: new_joins,
                    });
                }
                if !changed {
                    return Ok((se.clone(), false));
                }
                let mut nq = q.clone();
                nq.from = new_from;
                Ok((SetExpr::Query(nq), true))
            }
            SetExpr::SetOp {
                op,
                all,
                left,
                right,
            } => {
                let (nl, lc) = self.materialize_mstvfs_in_set_expr(left, temps)?;
                let (nr, rc) = self.materialize_mstvfs_in_set_expr(right, temps)?;
                if !lc && !rc {
                    return Ok((se.clone(), false));
                }
                Ok((
                    SetExpr::SetOp {
                        op: *op,
                        all: *all,
                        left: Box::new(nl),
                        right: Box::new(nr),
                    },
                    true,
                ))
            }
            SetExpr::Parenthesized(inner) => {
                let (rw, t) = self.materialize_mstvfs_in_select(inner)?;
                temps.extend(t);
                if let Some(q) = rw {
                    Ok((SetExpr::Parenthesized(Box::new(q)), true))
                } else {
                    Ok((se.clone(), false))
                }
            }
        }
    }

    pub(super) fn materialize_mstvfs_in_factor(
        &mut self,
        tf: &TableFactor,
        temps: &mut Vec<String>,
    ) -> Result<(TableFactor, bool), SqlError> {
        match tf {
            TableFactor::Table { name, alias, .. } if name.parts.len() == 4 => {
                let server = &name.parts[0];
                let remote_db = &name.parts[1];
                let remote_schema = &name.parts[2];
                let remote_table = &name.parts[3];
                let cfg = self.instance.get_linked_server(server)?.ok_or_else(|| {
                    SqlError::new(
                        7202,
                        11,
                        2,
                        format!("Could not find server '{server}' in sys.servers."),
                    )
                })?;
                let client = self.instance.linked_server_client().ok_or_else(|| {
                    SqlError::internal("No LinkedServerClient configured on server instance.")
                })?;
                let esc = |s: &str| format!("[{}]", s.replace(']', "]]"));
                let remote_sql = format!(
                    "SELECT * FROM {}.{}.{};",
                    esc(remote_db),
                    esc(remote_schema),
                    esc(remote_table)
                );
                let rs = client.execute_query(&cfg, &remote_sql)?;
                let col_defs: Vec<ColumnDef> = rs
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(idx, c)| ColumnDef {
                        name: if c.name.is_empty() {
                            format!("col_{}", idx + 1)
                        } else {
                            c.name.clone()
                        },
                        sql_type: c.sql_type.clone(),
                        nullable: Some(c.nullable),
                        identity: None,
                        default: None,
                        is_primary_key: false,
                        is_unique: false,
                        references: None,
                        fk_constraint_name: None,
                        collation: None,
                        computed_expr: None,
                        persisted: false,
                        check_expr: None,
                        check_constraint_name: None,
                        is_row_start: false,
                        is_row_end: false,
                        masking_function: None,
                        encrypted_with: None,
                    })
                    .collect();
                self.temp_counter += 1;
                let tmp_name = format!("#__linked_{}", self.temp_counter);
                self.create_temp_table(&tmp_name, &col_defs, &[], false)?;
                let col_names: Vec<String> = col_defs.iter().map(|c| c.name.clone()).collect();
                let meta = self.resolve_user_table(&ObjectName::single(&tmp_name))?;
                self.insert_rows_into_physical(&meta.physical_name, &col_names, &rs.rows)?;
                temps.push(tmp_name.clone());
                Ok((
                    TableFactor::Table {
                        name: ObjectName::single(tmp_name),
                        system_time: None,
                        tablesample: None,
                        hints: Vec::new(),
                        alias: alias.clone().or_else(|| Some(remote_table.clone())),
                    },
                    true,
                ))
            }
            TableFactor::TableFunction { name, args, alias, .. } => {
                if name.parts.len() == 1 && name.table_name().eq_ignore_ascii_case("OPENQUERY") {
                    let server = match args.first() {
                        Some(Expr::Ident(s))
                        | Some(Expr::QuotedIdent(s))
                        | Some(Expr::String { value: s, .. }) => s.clone(),
                        _ => {
                            return Err(SqlError::syntax(
                                "OPENQUERY requires a linked server name as first argument.",
                                1,
                            ));
                        }
                    };
                    let remote_sql = match args.get(1) {
                        Some(q_expr) => self.eval_expr_typed(q_expr, None)?.to_display_string(),
                        None => {
                            return Err(SqlError::syntax(
                                "OPENQUERY requires a query string as second argument.",
                                1,
                            ));
                        }
                    };
                    let cfg = self.instance.get_linked_server(&server)?.ok_or_else(|| {
                        SqlError::new(
                            7202,
                            11,
                            2,
                            format!("Could not find server '{server}' in sys.servers."),
                        )
                    })?;
                    let client = self.instance.linked_server_client().ok_or_else(|| {
                        SqlError::internal("No LinkedServerClient configured on server instance.")
                    })?;
                    let rs = client.execute_query(&cfg, &remote_sql)?;
                    let col_defs: Vec<ColumnDef> = rs
                        .columns
                        .iter()
                        .enumerate()
                        .map(|(idx, c)| ColumnDef {
                            name: if c.name.is_empty() {
                                format!("col_{}", idx + 1)
                            } else {
                                c.name.clone()
                            },
                            sql_type: c.sql_type.clone(),
                            nullable: Some(c.nullable),
                            identity: None,
                            default: None,
                            is_primary_key: false,
                            is_unique: false,
                            references: None,
                            fk_constraint_name: None,
                            collation: None,
                            computed_expr: None,
                            persisted: false,
                            check_expr: None,
                            check_constraint_name: None,
                            is_row_start: false,
                            is_row_end: false,
                            masking_function: None,
                            encrypted_with: None,
                        })
                        .collect();
                    self.temp_counter += 1;
                    let tmp_name = format!("#__openquery_{}", self.temp_counter);
                    let meta = self.create_temp_table(&tmp_name, &col_defs, &[], false)?;
                    let cnames: Vec<String> = col_defs.iter().map(|c| c.name.clone()).collect();
                    if !rs.rows.is_empty() {
                        self.insert_rows_into_physical(&meta.physical_name, &cnames, &rs.rows)?;
                    }
                    temps.push(tmp_name.clone());
                    return Ok((
                        TableFactor::Table {
                            name: ObjectName::single(tmp_name),
                            system_time: None,
                            tablesample: None,
                            hints: Vec::new(),
                            alias: alias.clone().or_else(|| Some("openquery".into())),
                        },
                        true,
                    ));
                }
                if name.parts.len() == 1 && name.table_name().eq_ignore_ascii_case("OPENROWSET") {
                    if args.len() < 2 {
                        return Err(SqlError::syntax(
                            "OPENROWSET(BULK) requires file path and SINGLE_CLOB/SINGLE_NCLOB/SINGLE_BLOB.",
                            1,
                        ));
                    }
                    let raw_path = self.eval_expr_typed(&args[0], None)?.to_display_string();
                    let mode = self
                        .eval_expr_typed(&args[1], None)?
                        .to_display_string()
                        .to_ascii_uppercase();
                    let resolved = self.instance.resolve_bulk_path(&raw_path)?;
                    let bytes = std::fs::read(&resolved).map_err(|e| {
                        SqlError::new(
                            4860,
                            16,
                            1,
                            format!(
                                "Cannot bulk load. The file \"{raw_path}\" does not exist or could not be opened: {e}"
                            ),
                        )
                    })?;
                    let (col_ty, cell_val) = match mode.as_str() {
                        "SINGLE_BLOB" => (SqlType::VarBinary(None), SqlValue::Binary(bytes)),
                        "SINGLE_CLOB" => (
                            SqlType::VarChar(None),
                            SqlValue::String(String::from_utf8_lossy(&bytes).into_owned()),
                        ),
                        "SINGLE_NCLOB" => {
                            let s = decode_nclob_bytes(&bytes);
                            (SqlType::NVarChar(None), SqlValue::String(s))
                        }
                        other => {
                            return Err(SqlError::syntax(
                                format!("Unsupported OPENROWSET(BULK) option '{other}'."),
                                1,
                            ));
                        }
                    };
                    let cdef = ColumnDef {
                        name: "BulkColumn".into(),
                        sql_type: col_ty,
                        nullable: Some(true),
                        identity: None,
                        default: None,
                        is_primary_key: false,
                        is_unique: false,
                        references: None,
                        fk_constraint_name: None,
                        collation: None,
                        computed_expr: None,
                        persisted: false,
                        check_expr: None,
                        check_constraint_name: None,
                        is_row_start: false,
                        is_row_end: false,
                        masking_function: None,
                        encrypted_with: None,
                    };
                    self.temp_counter += 1;
                    let tmp_name = format!("#__openrowset_{}", self.temp_counter);
                    let meta = self.create_temp_table(&tmp_name, &[cdef], &[], false)?;
                    self.insert_rows_into_physical(
                        &meta.physical_name,
                        &["BulkColumn".to_string()],
                        &[vec![cell_val]],
                    )?;
                    temps.push(tmp_name.clone());
                    return Ok((
                        TableFactor::Table {
                            name: ObjectName::single(tmp_name),
                            system_time: None,
                            tablesample: None,
                            hints: Vec::new(),
                            alias: alias.clone().or_else(|| Some("openrowset".into())),
                        },
                        true,
                    ));
                }
                let schema = name.schema_name().unwrap_or("dbo");
                let tbl = name.table_name();
                let m_opt = find_module(&self.conn, schema, tbl, Some("TF"))?.or_else(|| {
                    if name.schema_name().is_none() {
                        find_module(&self.conn, "dbo", tbl, Some("TF")).ok().flatten()
                    } else {
                        None
                    }
                });
                let Some(m) = m_opt else {
                    return Ok((tf.clone(), false));
                };
                if self.nestlevel >= 32 {
                    return Err(SqlError::new(
                        217,
                        16,
                        1,
                        "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32).",
                    ));
                }
                let batch = parse_batch(&m.definition)?;
                let Some(Stmt::CreateFunction(cf)) = batch.statements.first() else {
                    return Ok((tf.clone(), false));
                };
                let FunctionKind::MultiStatementTable {
                    return_var,
                    columns,
                    constraints,
                    body,
                } = &cf.kind
                else {
                    return Ok((tf.clone(), false));
                };

                if args.iter().any(expr_needs_from_scope) {
                    return Ok((tf.clone(), false));
                }
                let mut tf_vars: HashMap<String, (SqlType, SqlValue)> = HashMap::new();
                for (i, p) in cf.params.iter().enumerate() {
                    let (eff_ty, _) = resolve_sql_type_alias(&self.conn, &p.sql_type)?;
                    let arg_expr = args.get(i).cloned().or_else(|| p.default.clone()).unwrap_or(Expr::Null);
                    let val = self.eval_expr_typed(&arg_expr, Some(&eff_ty))?;
                    tf_vars.insert(p.name.to_ascii_lowercase(), (eff_ty, val));
                }

                let at_keys: Vec<String> = self
                    .temp_tables
                    .keys()
                    .filter(|k| k.starts_with('@'))
                    .cloned()
                    .collect();
                let mut saved_at = HashMap::new();
                for k in at_keys {
                    if let Some(tm) = self.temp_tables.remove(&k) {
                        saved_at.insert(k, tm);
                    }
                }

                let ret_key = format!("@{}", return_var.to_ascii_lowercase());
                self.create_temp_table(&ret_key, columns, constraints, false)?;
                std::mem::swap(&mut self.vars, &mut tf_vars);
                self.hoist_declares(body);
                self.nestlevel += 1;
                let mut discard = Vec::new();
                let body_res = self.exec_stmt_list(body, &mut discard);
                self.nestlevel -= 1;
                std::mem::swap(&mut self.vars, &mut tf_vars);

                let ret_meta = self.temp_tables.remove(&ret_key);
                self.cleanup_table_vars();
                for (k, tm) in saved_at {
                    self.temp_tables.insert(k, tm);
                }

                match body_res {
                    Ok(FlowSignal::Goto(label)) => {
                        if let Some(rm) = ret_meta {
                            let _ = self.conn.execute_batch(&format!(
                                "DROP TABLE IF EXISTS {}",
                                sqlite_ident(&rm.physical_name)
                            ));
                        }
                        return Err(SqlError::new(
                            133,
                            15,
                            1,
                            format!(
                                "A GOTO statement references the label '{label}' but the label has not been declared."
                            ),
                        ));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        if let Some(rm) = ret_meta {
                            let _ = self.conn.execute_batch(&format!(
                                "DROP TABLE IF EXISTS {}",
                                sqlite_ident(&rm.physical_name)
                            ));
                        }
                        return Err(e);
                    }
                }

                self.temp_counter += 1;
                let tmp_name = format!("#__mstvf_{}", self.temp_counter);
                if let Some(mut rm) = ret_meta {
                    rm.table_name = tmp_name.clone();
                    self.temp_tables.insert(tmp_name.to_ascii_lowercase(), rm);
                    temps.push(tmp_name.clone());
                }
                Ok((
                    TableFactor::Table {
                        name: ObjectName::single(tmp_name),
                        system_time: None,
                        tablesample: None,
                        hints: Vec::new(),
                        alias: alias.clone().or_else(|| Some(tbl.to_string())),
                    },
                    true,
                ))
            }
            TableFactor::Derived {
                query,
                alias,
                columns,
            } => {
                let (rw, t) = self.materialize_mstvfs_in_select(query)?;
                temps.extend(t);
                if let Some(q) = rw {
                    Ok((
                        TableFactor::Derived {
                            query: Box::new(q),
                            alias: alias.clone(),
                            columns: columns.clone(),
                        },
                        true,
                    ))
                } else {
                    Ok((tf.clone(), false))
                }
            }
            _ => Ok((tf.clone(), false)),
        }
    }

    pub(super) fn drop_mstvf_temps(&mut self, temps: &[String]) {
        for t in temps {
            let _ = self.drop_temp_table(t, true);
        }
    }
}
