use pockettsql_types::collation::Name;
use super::*;

impl Session {
    pub(crate) fn run_sp_stored_procedures(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let name_pat = s_opt(find_param(params, "sp_name", 0));
        let owner_pat = s_opt(find_param(params, "sp_owner", 1));
        let qualifier = s_opt(
            find_param(params, "sp_qualifier", 2)
                .or_else(|| find_param(params, "table_qualifier", 2)),
        );
        let use_pattern = find_param(params, "fusepattern", 3)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .map(|v| v != 0)
            .unwrap_or(true);
        let db = self.current_db();
        if let Some(q) = &qualifier
            && !q.is_empty()
            && !q.same_name(&db)
        {
            return Err(SqlError::new(
                15250,
                16,
                1,
                "The database name component of the object qualifier must be the name of the current database.",
            ));
        }
        let mut st = self
            .conn
            .prepare(
                r#"
                SELECT s.name, m.name, m.object_id, m.object_type
                FROM __sys_modules m
                JOIN __sys_schemas s ON s.schema_id = m.schema_id
                WHERE m.object_type IN ('P', 'FN', 'IF', 'TF')
                ORDER BY s.name, m.name
                "#,
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        let mut it = st.query([]).map_err(|e| self.map_sqlite_err(e))?;
        let mut rows = Vec::new();
        while let Some(r) = it.next().map_err(|e| self.map_sqlite_err(e))? {
            let owner: String = r.get(0).map_err(|e| self.map_sqlite_err(e))?;
            let pname: String = r.get(1).map_err(|e| self.map_sqlite_err(e))?;
            let _oid: i64 = r.get(2).map_err(|e| self.map_sqlite_err(e))?;
            let obj_type: String = r.get(3).map_err(|e| self.map_sqlite_err(e))?;
            if let Some(pat) = &name_pat {
                let ok = if use_pattern {
                    sql_like_match(pat, &pname)
                } else {
                    pname.same_name(pat)
                };
                if !ok {
                    continue;
                }
            }
            if let Some(opat) = &owner_pat {
                let ok = if use_pattern {
                    sql_like_match(opat, &owner)
                } else {
                    owner.same_name(opat)
                };
                if !ok {
                    continue;
                }
            }
            let proc_display = if obj_type == "P" {
                format!("{pname};1")
            } else {
                format!("{pname};0")
            };
            rows.push(vec![
                SqlValue::String(db.clone()),
                SqlValue::String(owner),
                SqlValue::String(proc_display),
                SqlValue::Int(-1),
                SqlValue::Int(-1),
                SqlValue::Int(-1),
                SqlValue::Null,
                SqlValue::SmallInt(2),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("PROCEDURE_QUALIFIER", SqlType::NVarChar(Some(128)), true),
                col("PROCEDURE_OWNER", SqlType::NVarChar(Some(128)), true),
                col("PROCEDURE_NAME", SqlType::NVarChar(Some(134)), false),
                col("NUM_INPUT_PARAMS", SqlType::Int, true),
                col("NUM_OUTPUT_PARAMS", SqlType::Int, true),
                col("NUM_RESULT_SETS", SqlType::Int, true),
                col("REMARKS", SqlType::VarChar(Some(254)), true),
                col("PROCEDURE_TYPE", SqlType::SmallInt, true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_sproc_columns(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let name_pat = s_opt(find_param(params, "procedure_name", 0));
        let owner_pat = s_opt(find_param(params, "procedure_owner", 1));
        let col_pat = s_opt(find_param(params, "column_name", 3));
        let db = self.current_db();
        let mut st = self
            .conn
            .prepare(
                r#"
                SELECT s.name, m.name, m.object_id
                FROM __sys_modules m
                JOIN __sys_schemas s ON s.schema_id = m.schema_id
                WHERE m.object_type IN ('P', 'FN', 'IF', 'TF')
                ORDER BY s.name, m.name
                "#,
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        let mut it = st.query([]).map_err(|e| self.map_sqlite_err(e))?;
        let mut procs = Vec::new();
        while let Some(r) = it.next().map_err(|e| self.map_sqlite_err(e))? {
            let owner: String = r.get(0).map_err(|e| self.map_sqlite_err(e))?;
            let pname: String = r.get(1).map_err(|e| self.map_sqlite_err(e))?;
            let oid: i64 = r.get(2).map_err(|e| self.map_sqlite_err(e))?;
            if let Some(pat) = &name_pat
                && !sql_like_match(pat, &pname)
            {
                continue;
            }
            if let Some(opat) = &owner_pat
                && !sql_like_match(opat, &owner)
            {
                continue;
            }
            procs.push((owner, pname, oid));
        }

        let mut rows = Vec::new();
        for (owner, pname, oid) in procs {
            if col_pat.as_deref().is_none_or(|pat| sql_like_match(pat, "@RETURN_VALUE")) {
                rows.push(vec![
                    SqlValue::String(db.clone()),
                    SqlValue::String(owner.clone()),
                    SqlValue::String(format!("{pname};1")),
                    SqlValue::String("@RETURN_VALUE".into()),
                    SqlValue::SmallInt(5), // SQL_RETURN_VALUE
                    SqlValue::SmallInt(4), // SQL_INTEGER
                    SqlValue::String("int".into()),
                    SqlValue::Int(10),
                    SqlValue::Int(4),
                    SqlValue::SmallInt(0),
                    SqlValue::SmallInt(10),
                    SqlValue::SmallInt(0),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::SmallInt(4),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Int(0),
                    SqlValue::String("NO".into()),
                    SqlValue::TinyInt(56),
                ]);
            }
            let mut pst = self
                .conn
                .prepare(
                    r#"
                    SELECT p.name, p.system_type_id, tp.name, p.max_length, p.precision, p.scale, p.is_output, p.parameter_id
                    FROM __sys_parameters p
                    LEFT JOIN __sys_types tp ON tp.system_type_id = p.system_type_id AND tp.user_type_id = p.system_type_id
                    WHERE p.object_id = ?1
                    ORDER BY p.parameter_id
                    "#,
                )
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut pit = pst.query(params![oid]).map_err(|e| self.map_sqlite_err(e))?;
            while let Some(pr) = pit.next().map_err(|e| self.map_sqlite_err(e))? {
                let cname: String = pr.get(0).map_err(|e| self.map_sqlite_err(e))?;
                let sid: i32 = pr.get(1).map_err(|e| self.map_sqlite_err(e))?;
                let tname: Option<String> = pr.get(2).map_err(|e| self.map_sqlite_err(e))?;
                let max_len: i32 = pr.get(3).map_err(|e| self.map_sqlite_err(e))?;
                let prec: i32 = pr.get(4).map_err(|e| self.map_sqlite_err(e))?;
                let scale: i32 = pr.get(5).map_err(|e| self.map_sqlite_err(e))?;
                let is_out: i32 = pr.get(6).map_err(|e| self.map_sqlite_err(e))?;
                let pid: i32 = pr.get(7).map_err(|e| self.map_sqlite_err(e))?;
                if let Some(pat) = &col_pat
                    && !sql_like_match(pat, &cname)
                {
                    continue;
                }
                rows.push(vec![
                    SqlValue::String(db.clone()),
                    SqlValue::String(owner.clone()),
                    SqlValue::String(format!("{pname};1")),
                    SqlValue::String(cname),
                    SqlValue::SmallInt(if is_out != 0 { 2 } else { 1 }),
                    SqlValue::SmallInt(odbc_data_type(sid)),
                    SqlValue::String(tname.unwrap_or_else(|| "nvarchar".into())),
                    SqlValue::Int(if prec > 0 { prec } else { max_len }),
                    SqlValue::Int(max_len),
                    SqlValue::SmallInt(scale as i16),
                    SqlValue::SmallInt(10),
                    SqlValue::SmallInt(1),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::SmallInt(odbc_data_type(sid)),
                    SqlValue::Null,
                    SqlValue::Int(max_len),
                    SqlValue::Int(pid),
                    SqlValue::String("YES".into()),
                    SqlValue::TinyInt(sid as u8),
                ]);
            }
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("PROCEDURE_QUALIFIER", SqlType::NVarChar(Some(128)), true),
                col("PROCEDURE_OWNER", SqlType::NVarChar(Some(128)), true),
                col("PROCEDURE_NAME", SqlType::NVarChar(Some(134)), false),
                col("COLUMN_NAME", SqlType::NVarChar(Some(128)), false),
                col("COLUMN_TYPE", SqlType::SmallInt, false),
                col("DATA_TYPE", SqlType::SmallInt, false),
                col("TYPE_NAME", SqlType::NVarChar(Some(128)), false),
                col("PRECISION", SqlType::Int, true),
                col("LENGTH", SqlType::Int, true),
                col("SCALE", SqlType::SmallInt, true),
                col("RADIX", SqlType::SmallInt, true),
                col("NULLABLE", SqlType::SmallInt, false),
                col("REMARKS", SqlType::VarChar(Some(254)), true),
                col("COLUMN_DEF", SqlType::NVarChar(Some(4000)), true),
                col("SQL_DATA_TYPE", SqlType::SmallInt, false),
                col("SQL_DATETIME_SUB", SqlType::SmallInt, true),
                col("CHAR_OCTET_LENGTH", SqlType::Int, true),
                col("ORDINAL_POSITION", SqlType::Int, false),
                col("IS_NULLABLE", SqlType::VarChar(Some(254)), true),
                col("SS_DATA_TYPE", SqlType::TinyInt, true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_lock(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let spid1 = find_param(params, "spid1", 0).and_then(|p| p.value.as_i64().ok().flatten());
        let spid2 = find_param(params, "spid2", 1).and_then(|p| p.value.as_i64().ok().flatten());
        let snap = self.instance.lock_manager.active_locks_snapshot();
        let mut rows = Vec::new();
        for (tx_id, db, oid, row_key, mode) in snap {
            if spid1.is_some()
                && spid1 != Some(tx_id as i64)
                && spid2 != Some(tx_id as i64)
            {
                continue;
            }
            let rtype = if row_key.is_some() { "RID " } else { "TAB " };
            let res_str = row_key.unwrap_or(db);
            rows.push(vec![
                SqlValue::SmallInt(tx_id as i16),
                SqlValue::SmallInt(1),
                SqlValue::Int(oid as i32),
                SqlValue::SmallInt(0),
                SqlValue::String(rtype.into()),
                SqlValue::String(res_str),
                SqlValue::String(mode.into()),
                SqlValue::String("GRANT".into()),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("spid", SqlType::SmallInt, false),
                col("dbid", SqlType::SmallInt, false),
                col("ObjId", SqlType::Int, false),
                col("IndId", SqlType::SmallInt, false),
                col("Type", SqlType::Char(4), false),
                col("Resource", SqlType::Char(32), false),
                col("Mode", SqlType::NVarChar(Some(8)), false),
                col("Status", SqlType::NVarChar(Some(5)), false),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_databases(
        &mut self,
        _params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let dbs = self.instance.list_databases()?;
        let rows = dbs
            .into_iter()
            .map(|(_, name, ..)| {
                vec![
                    SqlValue::String(name),
                    SqlValue::Int(8192),
                    SqlValue::Null,
                ]
            })
            .collect();
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("DATABASE_NAME", SqlType::NVarChar(Some(128)), false),
                col("DATABASE_SIZE", SqlType::Int, false),
                col("REMARKS", SqlType::VarChar(Some(254)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_helpdb(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let filter = s_opt(find_param(params, "dbname", 0));
        let dbs = self.instance.list_databases()?;
        let matched: Vec<_> = if let Some(ref fname) = filter {
            let list: Vec<_> = dbs
                .into_iter()
                .filter(|(_, n, ..)| n.same_name(fname))
                .collect();
            if list.is_empty() {
                return Err(SqlError::new(
                    15010,
                    16,
                    1,
                    format!("The database '{fname}' does not exist."),
                ));
            }
            list
        } else {
            dbs
        };
        let rows: Vec<Vec<SqlValue>> = matched
            .iter()
            .map(|(id, name, cdate, compat, _)| {
                vec![
                    SqlValue::String(name.clone()),
                    SqlValue::String("8.00 MB".into()),
                    SqlValue::String("sa".into()),
                    SqlValue::SmallInt(*id as i16),
                    SqlValue::String(cdate.clone()),
                    SqlValue::String("Status=ONLINE, Updateability=READ_WRITE, Recovery=SIMPLE".into()),
                    SqlValue::SmallInt(*compat as i16),
                ]
            })
            .collect();
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("name", SqlType::NVarChar(Some(128)), false),
                col("db_size", SqlType::NVarChar(Some(13)), true),
                col("owner", SqlType::NVarChar(Some(128)), true),
                col("dbid", SqlType::SmallInt, true),
                col("created", SqlType::NVarChar(Some(30)), true),
                col("status", SqlType::NVarChar(Some(600)), true),
                col("compatibility_level", SqlType::SmallInt, true),
            ],
            rows,
        }));
        if let Some(target_name) = filter {
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![
                    col("name", SqlType::NVarChar(Some(128)), false),
                    col("fileid", SqlType::SmallInt, false),
                    col("filename", SqlType::NVarChar(Some(260)), false),
                    col("filegroup", SqlType::NVarChar(Some(128)), true),
                    col("size", SqlType::NVarChar(Some(18)), false),
                    col("maxsize", SqlType::NVarChar(Some(18)), false),
                    col("growth", SqlType::NVarChar(Some(18)), false),
                    col("usage", SqlType::NVarChar(Some(9)), false),
                ],
                rows: vec![
                    vec![
                        SqlValue::String(target_name.clone()),
                        SqlValue::SmallInt(1),
                        SqlValue::String(format!("{target_name}.db")),
                        SqlValue::String("PRIMARY".into()),
                        SqlValue::String("8192 KB".into()),
                        SqlValue::String("Unlimited".into()),
                        SqlValue::String("65536 KB".into()),
                        SqlValue::String("data only".into()),
                    ],
                    vec![
                        SqlValue::String(format!("{target_name}_log")),
                        SqlValue::SmallInt(2),
                        SqlValue::String(format!("{target_name}.db-wal")),
                        SqlValue::Null,
                        SqlValue::String("2048 KB".into()),
                        SqlValue::String("Unlimited".into()),
                        SqlValue::String("65536 KB".into()),
                        SqlValue::String("log only".into()),
                    ],
                ],
            }));
        }
        Ok(())
    }

    pub(crate) fn run_sp_helpfile(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let filter = s_opt(find_param(params, "filename", 0));
        let db = self.current_db();
        let all_rows = vec![
            vec![
                SqlValue::String(db.clone()),
                SqlValue::SmallInt(1),
                SqlValue::String(format!("{db}.db")),
                SqlValue::String("PRIMARY".into()),
                SqlValue::String("8192 KB".into()),
                SqlValue::String("Unlimited".into()),
                SqlValue::String("65536 KB".into()),
                SqlValue::String("data only".into()),
            ],
            vec![
                SqlValue::String(format!("{db}_log")),
                SqlValue::SmallInt(2),
                SqlValue::String(format!("{db}.db-wal")),
                SqlValue::Null,
                SqlValue::String("2048 KB".into()),
                SqlValue::String("Unlimited".into()),
                SqlValue::String("65536 KB".into()),
                SqlValue::String("log only".into()),
            ],
        ];
        let rows: Vec<_> = if let Some(ref fname) = filter {
            all_rows
                .into_iter()
                .filter(|r| r[0].to_display_string().same_name(fname))
                .collect()
        } else {
            all_rows
        };
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("name", SqlType::NVarChar(Some(128)), false),
                col("fileid", SqlType::SmallInt, false),
                col("filename", SqlType::NVarChar(Some(260)), false),
                col("filegroup", SqlType::NVarChar(Some(128)), true),
                col("size", SqlType::NVarChar(Some(18)), false),
                col("maxsize", SqlType::NVarChar(Some(18)), false),
                col("growth", SqlType::NVarChar(Some(18)), false),
                col("usage", SqlType::NVarChar(Some(9)), false),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_helpindex(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let obj_raw = s_opt(find_param(params, "objname", 0))
            .ok_or_else(|| SqlError::invalid_syntax("sp_helpindex requires @objname."))?;
        let clean = obj_raw.replace(['[', ']'], "");
        let (schema_opt, tname) = split_two_part_name(&clean);
        let schema = schema_opt.unwrap_or("dbo");
        let Some(tm) = find_table(&self.conn, schema, tname)? else {
            return Err(SqlError::new(15009, 16, 1, format!(
                "The object '{obj_raw}' does not exist in database '{}' or is invalid for this operation.", self.current_db()))
                .with_line(41).in_module(Some("sp_helpindex".into())));
        };
        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT i.index_id, i.name,
                       CASE WHEN COALESCE(i.is_clustered,i.is_primary_key) = 1 THEN 'CLUSTERED' ELSE 'NONCLUSTERED' END
                           || CASE WHEN i.kind IS NULL THEN '' ELSE ', COLUMNSTORE' END AS type_desc,
                       i.is_unique + 2 * i.ignore_dup_key, i.is_primary_key + 2 * i.is_unique_constraint
                FROM __sys_indexes i
                WHERE i.object_id = ?1 AND i.kind IS NOT 3
                ORDER BY i.name
                "#,
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let idx_list: Vec<(i64, String, String, i64, i64)> = stmt
            .query_map(params![tm.object_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .map_err(|e| SqlError::internal(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut rows = Vec::with_capacity(idx_list.len());
        for (iid, iname, tdesc, uniq, pk) in idx_list {
            let mut kstmt = self
                .conn
                .prepare(
                    r#"
                    SELECT c.name, ic.is_descending_key
                    FROM __sys_index_columns ic
                    JOIN __sys_columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
                    WHERE ic.object_id = ?1 AND ic.index_id = ?2 AND ic.is_included_column = 0
                    ORDER BY ic.key_ordinal
                    "#,
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            let keys: Vec<String> = kstmt
                .query_map(params![tm.object_id, iid], |r| {
                    let cname: String = r.get(0)?;
                    let desc: i64 = r.get(1)?;
                    Ok(if desc != 0 {
                        format!("{cname}(-)")
                    } else {
                        cname
                    })
                })
                .map_err(|e| SqlError::internal(e.to_string()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| SqlError::internal(e.to_string()))?;
            let mut desc_parts = vec![tdesc.to_ascii_lowercase()];
            if uniq & 2 != 0 {
                desc_parts.push("ignore duplicate keys".into());
            }
            if uniq & 1 != 0 {
                desc_parts.push("unique".into());
            }
            match pk {
                0 => {}
                1 => desc_parts.push("primary key".into()),
                _ => desc_parts.push("unique key".into()),
            }
            rows.push(vec![
                SqlValue::String(iname),
                SqlValue::String(format!("{} located on PRIMARY", desc_parts.join(", "))),
                if keys.is_empty() { SqlValue::Null } else { SqlValue::String(keys.join(", ")) },
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("index_name", SqlType::NVarChar(Some(128)), false),
                col("index_description", SqlType::VarChar(Some(210)), true),
                col("index_keys", SqlType::NVarChar(Some(2126)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_helpconstraint(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let obj_raw = s_opt(find_param(params, "objname", 0))
            .ok_or_else(|| SqlError::invalid_syntax("sp_helpconstraint requires @objname."))?;
        let clean = obj_raw.replace(['[', ']'], "");
        let (schema_opt, tname) = split_two_part_name(&clean);
        let schema = schema_opt.unwrap_or("dbo");
        let tm = find_table(&self.conn, schema, tname)?
            .ok_or_else(|| SqlError::invalid_object(&obj_raw))?;
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![col("Object Name", SqlType::NVarChar(Some(256)), false)],
            rows: vec![vec![SqlValue::String(format!("{schema}.{tname}"))]],
        }));
        let mut rows: Vec<Vec<SqlValue>> = Vec::new();
        // Primary key & unique constraints
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT index_id, name, is_primary_key, is_unique_constraint FROM __sys_indexes WHERE object_id = ?1 AND (is_primary_key = 1 OR is_unique_constraint = 1)",
        ) && let Ok(mut idx_rows) = stmt.query(params![tm.object_id])
        {
            while let Ok(Some(r)) = idx_rows.next() {
                if let (Ok(iid), Ok(cname), Ok(pk), Ok(_uq)) = (
                    r.get::<_, i64>(0),
                    r.get::<_, String>(1),
                    r.get::<_, i64>(2),
                    r.get::<_, i64>(3),
                ) {
                    let mut cols = Vec::new();
                    if let Ok(mut cs) = self.conn.prepare(
                        "SELECT c.name FROM __sys_index_columns ic JOIN __sys_columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id WHERE ic.object_id = ?1 AND ic.index_id = ?2 ORDER BY ic.key_ordinal",
                    ) && let Ok(mut cr) = cs.query(params![tm.object_id, iid])
                    {
                        while let Ok(Some(crow)) = cr.next() {
                            if let Ok(cn) = crow.get::<_, String>(0) {
                                cols.push(cn);
                            }
                        }
                    }
                    let ctype = if pk != 0 {
                        "PRIMARY KEY (clustered)"
                    } else {
                        "UNIQUE (non-clustered)"
                    };
                    rows.push(vec![
                        SqlValue::String(ctype.into()),
                        SqlValue::String(cname),
                        SqlValue::String("(n/a)".into()),
                        SqlValue::String("(n/a)".into()),
                        SqlValue::String("(n/a)".into()),
                        SqlValue::String("(n/a)".into()),
                        SqlValue::String(cols.join(", ")),
                    ]);
                }
            }
        }
        // Check constraints
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT name, COALESCE(tsql_definition, definition), is_disabled FROM __sys_check_constraints WHERE parent_object_id = ?1",
        ) && let Ok(mut ck_rows) = stmt.query(params![tm.object_id])
        {
            while let Ok(Some(r)) = ck_rows.next() {
                if let (Ok(cname), Ok(def), Ok(dis)) = (
                    r.get::<_, String>(0),
                    r.get::<_, String>(1),
                    r.get::<_, i64>(2),
                ) {
                    rows.push(vec![
                        SqlValue::String("CHECK on table".into()),
                        SqlValue::String(cname),
                        SqlValue::String("(n/a)".into()),
                        SqlValue::String("(n/a)".into()),
                        SqlValue::String(if dis == 0 { "Enabled" } else { "Disabled" }.into()),
                        SqlValue::String("Is_For_Replication".into()),
                        SqlValue::String(def),
                    ]);
                }
            }
        }
        // Foreign keys
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT name FROM __sys_fks WHERE parent_object_id = ?1",
        ) && let Ok(mut fk_rows) = stmt.query(params![tm.object_id])
        {
            while let Ok(Some(r)) = fk_rows.next() {
                if let Ok(cname) = r.get::<_, String>(0) {
                    rows.push(vec![
                        SqlValue::String("FOREIGN KEY".into()),
                        SqlValue::String(cname),
                        SqlValue::String("No Action".into()),
                        SqlValue::String("No Action".into()),
                        SqlValue::String("Enabled".into()),
                        SqlValue::String("Is_For_Replication".into()),
                        SqlValue::String(String::new()),
                    ]);
                }
            }
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("constraint_type", SqlType::NVarChar(Some(146)), true),
                col("constraint_name", SqlType::NVarChar(Some(128)), false),
                col("delete_action", SqlType::NVarChar(Some(9)), true),
                col("update_action", SqlType::NVarChar(Some(9)), true),
                col("status_enabled", SqlType::NVarChar(Some(8)), true),
                col("status_for_replication", SqlType::NVarChar(Some(19)), true),
                col("constraint_keys", SqlType::NVarChar(Some(2078)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_tables_info_90_rowset(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tbl = find_param(params, "table_name", 0).cloned();
        let sch = find_param(params, "table_schema", 1).cloned();
        let ty = find_param(params, "table_type", 2).cloned();
        let mut mapped = Vec::new();
        if let Some(mut p) = tbl {
            p.name = Some("@table_name".into());
            mapped.push(p);
        }
        if let Some(mut p) = sch {
            p.name = Some("@table_owner".into());
            mapped.push(p);
        }
        if let Some(mut p) = ty {
            p.name = Some("@table_type".into());
            mapped.push(p);
        }
        self.run_sp_tables(&mapped, outputs)
    }

    pub(crate) fn run_sp_table_privileges(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let name_pat = s_opt(find_param(params, "table_name", 0));
        let owner_pat = s_opt(find_param(params, "table_owner", 1));
        let db = self.current_db();
        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT s.name, t.name, pr.name, p.permission_name
                FROM __sys_permissions p
                JOIN __sys_principals pr ON pr.principal_id = p.grantee_principal_id
                JOIN __sys_tables t ON t.object_id = p.major_id
                JOIN __sys_schemas s ON s.schema_id = t.schema_id
                WHERE p.class_desc = 'OBJECT_OR_COLUMN' AND p.state = 'G'
                ORDER BY s.name, t.name, pr.name, p.permission_name
                "#,
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut rows = Vec::new();
        let mut iter = stmt.query([]).map_err(|e| SqlError::internal(e.to_string()))?;
        while let Some(r) = iter.next().map_err(|e| SqlError::internal(e.to_string()))? {
            let sname: String = r.get(0).map_err(|e| SqlError::internal(e.to_string()))?;
            let tname: String = r.get(1).map_err(|e| SqlError::internal(e.to_string()))?;
            let grantee: String = r.get(2).map_err(|e| SqlError::internal(e.to_string()))?;
            let priv_name: String = r.get(3).map_err(|e| SqlError::internal(e.to_string()))?;
            if let Some(ref np) = name_pat
                && !sql_like_match(np, &tname)
            {
                continue;
            }
            if let Some(ref op) = owner_pat
                && !sql_like_match(op, &sname)
            {
                continue;
            }
            rows.push(vec![
                SqlValue::String(db.clone()),
                SqlValue::String(sname),
                SqlValue::String(tname),
                SqlValue::String("dbo".into()),
                SqlValue::String(grantee),
                SqlValue::String(priv_name),
                SqlValue::String("NO".into()),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("TABLE_QUALIFIER", SqlType::NVarChar(Some(128)), true),
                col("TABLE_OWNER", SqlType::NVarChar(Some(128)), true),
                col("TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                col("GRANTOR", SqlType::NVarChar(Some(128)), true),
                col("GRANTEE", SqlType::NVarChar(Some(128)), true),
                col("PRIVILEGE", SqlType::VarChar(Some(32)), true),
                col("IS_GRANTABLE", SqlType::VarChar(Some(3)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_column_privileges(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tbl_name = s_opt(find_param(params, "table_name", 0)).unwrap_or_else(|| "%".into());
        let owner_pat = s_opt(find_param(params, "table_owner", 1));
        let col_pat = s_opt(find_param(params, "column_name", 3));
        let db = self.current_db();
        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT s.name, t.name, c.name, pr.name, p.permission_name
                FROM __sys_permissions p
                JOIN __sys_principals pr ON pr.principal_id = p.grantee_principal_id
                JOIN __sys_tables t ON t.object_id = p.major_id
                JOIN __sys_schemas s ON s.schema_id = t.schema_id
                JOIN __sys_columns c ON c.object_id = t.object_id
                WHERE p.class_desc = 'OBJECT_OR_COLUMN' AND p.state = 'G'
                ORDER BY s.name, t.name, c.column_id, pr.name
                "#,
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut rows = Vec::new();
        let mut iter = stmt.query([]).map_err(|e| SqlError::internal(e.to_string()))?;
        while let Some(r) = iter.next().map_err(|e| SqlError::internal(e.to_string()))? {
            let sname: String = r.get(0).map_err(|e| SqlError::internal(e.to_string()))?;
            let tname: String = r.get(1).map_err(|e| SqlError::internal(e.to_string()))?;
            let cname: String = r.get(2).map_err(|e| SqlError::internal(e.to_string()))?;
            let grantee: String = r.get(3).map_err(|e| SqlError::internal(e.to_string()))?;
            let priv_name: String = r.get(4).map_err(|e| SqlError::internal(e.to_string()))?;
            if !sql_like_match(&tbl_name, &tname) {
                continue;
            }
            if let Some(ref op) = owner_pat
                && !sql_like_match(op, &sname)
            {
                continue;
            }
            if let Some(ref cp) = col_pat
                && !sql_like_match(cp, &cname)
            {
                continue;
            }
            rows.push(vec![
                SqlValue::String(db.clone()),
                SqlValue::String(sname),
                SqlValue::String(tname),
                SqlValue::String(cname),
                SqlValue::String("dbo".into()),
                SqlValue::String(grantee),
                SqlValue::String(priv_name),
                SqlValue::String("NO".into()),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("TABLE_QUALIFIER", SqlType::NVarChar(Some(128)), true),
                col("TABLE_OWNER", SqlType::NVarChar(Some(128)), true),
                col("TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                col("COLUMN_NAME", SqlType::NVarChar(Some(128)), false),
                col("GRANTOR", SqlType::NVarChar(Some(128)), true),
                col("GRANTEE", SqlType::NVarChar(Some(128)), true),
                col("PRIVILEGE", SqlType::VarChar(Some(32)), true),
                col("IS_GRANTABLE", SqlType::VarChar(Some(3)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_refreshsqlmodule(
        &mut self,
        params: &[RpcParam],
        _outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let name = s_opt(find_param(params, "name", 0))
            .ok_or_else(|| SqlError::invalid_syntax("sp_refreshsqlmodule requires @name."))?;
        let clean = name.replace(['[', ']'], "");
        let (schema_opt, mname) = split_two_part_name(&clean);
        let schema = schema_opt.unwrap_or("dbo");
        if find_module(&self.conn, schema, mname, None)?.is_none() {
            return Err(SqlError::invalid_object(&name));
        }
        if let Some(view) = find_module(&self.conn, schema, mname, Some("V"))? {
            self.refresh_view(&view)?;
        }
        self.invalidate_db_schema();
        Ok(())
    }

    pub(crate) fn run_sp_helprole(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let filter = s_opt(find_param(params, "rolename", 0));
        let mut stmt = self
            .conn
            .prepare("SELECT name, principal_id FROM __sys_principals WHERE type = 'R' ORDER BY principal_id")
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut rows = Vec::new();
        let mut iter = stmt.query([]).map_err(|e| SqlError::internal(e.to_string()))?;
        while let Some(r) = iter.next().map_err(|e| SqlError::internal(e.to_string()))? {
            let rname: String = r.get(0).map_err(|e| SqlError::internal(e.to_string()))?;
            let pid: i64 = r.get(1).map_err(|e| SqlError::internal(e.to_string()))?;
            if let Some(ref flt) = filter
                && !rname.same_name(flt)
            {
                continue;
            }
            rows.push(vec![
                SqlValue::String(rname),
                SqlValue::SmallInt(pid as i16),
                SqlValue::SmallInt(0),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("RoleName", SqlType::NVarChar(Some(128)), false),
                col("RoleId", SqlType::SmallInt, false),
                col("IsAppRole", SqlType::SmallInt, false),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_helprolemember(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let filter = s_opt(find_param(params, "rolename", 0));
        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT r.name, m.name, CAST(m.principal_id AS BLOB)
                FROM __sys_role_members rm
                JOIN __sys_principals r ON r.principal_id = rm.role_principal_id
                JOIN __sys_principals m ON m.principal_id = rm.member_principal_id
                ORDER BY r.name, m.name
                "#,
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut rows = Vec::new();
        let mut iter = stmt.query([]).map_err(|e| SqlError::internal(e.to_string()))?;
        while let Some(r) = iter.next().map_err(|e| SqlError::internal(e.to_string()))? {
            let rname: String = r.get(0).map_err(|e| SqlError::internal(e.to_string()))?;
            let mname: String = r.get(1).map_err(|e| SqlError::internal(e.to_string()))?;
            let sid: Vec<u8> = r.get(2).map_err(|e| SqlError::internal(e.to_string()))?;
            if let Some(ref flt) = filter
                && !rname.same_name(flt)
            {
                continue;
            }
            rows.push(vec![
                SqlValue::String(rname),
                SqlValue::String(mname),
                SqlValue::Binary(sid),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("DbRole", SqlType::NVarChar(Some(128)), false),
                col("MemberName", SqlType::NVarChar(Some(128)), false),
                col("MemberSID", SqlType::VarBinary(Some(85)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_helpuser(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let filter = s_opt(find_param(params, "name_in_db", 0));
        let db = self.current_db();
        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT u.name, COALESCE(r.name, 'public'), COALESCE(u.default_schema_name, 'dbo'), u.principal_id
                FROM __sys_principals u
                LEFT JOIN __sys_role_members rm ON rm.member_principal_id = u.principal_id
                LEFT JOIN __sys_principals r ON r.principal_id = rm.role_principal_id
                WHERE u.type = 'S'
                ORDER BY u.principal_id, r.name
                "#,
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut rows = Vec::new();
        let mut iter = stmt.query([]).map_err(|e| SqlError::internal(e.to_string()))?;
        while let Some(r) = iter.next().map_err(|e| SqlError::internal(e.to_string()))? {
            let uname: String = r.get(0).map_err(|e| SqlError::internal(e.to_string()))?;
            let rname: String = r.get(1).map_err(|e| SqlError::internal(e.to_string()))?;
            let def_sch: String = r.get(2).map_err(|e| SqlError::internal(e.to_string()))?;
            let uid: i64 = r.get(3).map_err(|e| SqlError::internal(e.to_string()))?;
            if let Some(ref flt) = filter
                && !uname.same_name(flt)
            {
                continue;
            }
            let login_name = if uname.eq_ignore_ascii_case("dbo") {
                "sa".to_string()
            } else {
                uname.clone()
            };
            rows.push(vec![
                SqlValue::String(uname),
                SqlValue::String(rname),
                SqlValue::String(login_name),
                SqlValue::String(db.clone()),
                SqlValue::String(def_sch),
                SqlValue::SmallInt(uid as i16),
                SqlValue::Binary(vec![0x01]),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("UserName", SqlType::NVarChar(Some(128)), false),
                col("RoleName", SqlType::NVarChar(Some(128)), false),
                col("LoginName", SqlType::NVarChar(Some(128)), true),
                col("DefDBName", SqlType::NVarChar(Some(128)), true),
                col("DefSchemaName", SqlType::NVarChar(Some(128)), true),
                col("UserID", SqlType::SmallInt, false),
                col("SID", SqlType::VarBinary(Some(85)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_configure(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let cname_opt = s_opt(find_param(params, "configname", 0));
        let cval_opt = find_param(params, "configvalue", 1)
            .filter(|p| !p.value.is_null())
            .and_then(|p| p.value.as_i64().ok().flatten());
        if let (Some(cname), Some(cval)) = (&cname_opt, cval_opt) {
            if !self.is_current_principal_sysadmin() {
                return Err(SqlError::new(
                    15247,
                    16,
                    1,
                    "User does not have permission to perform this action.",
                ));
            }
            self.instance.set_configuration(cname, cval as i32)?;
            outputs.push(ExecOutput::message(format!(
                "Configuration option '{cname}' changed from 0 to {cval}. Run the RECONFIGURE statement to install."
            )));
            return Ok(());
        }
        let cfgs = self.instance.list_configurations();
        let show_adv = cfgs
            .iter()
            .find(|(_, n, ..)| n.eq_ignore_ascii_case("show advanced options"))
            .is_some_and(|(_, _, v, ..)| *v != 0);
        let rows = cfgs
            .into_iter()
            .filter(|(_, n, _, _, _, _, _, _, is_adv)| {
                if let Some(ref pat) = cname_opt {
                    n.name_key().contains(&pat.name_key())
                } else {
                    !is_adv || show_adv
                }
            })
            .map(|(_, name, val, mn, mx, vu, _, _, _)| {
                vec![
                    SqlValue::String(name),
                    SqlValue::Int(mn),
                    SqlValue::Int(mx),
                    SqlValue::Int(val),
                    SqlValue::Int(vu),
                ]
            })
            .collect();
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("name", SqlType::NVarChar(Some(35)), false),
                col("minimum", SqlType::Int, false),
                col("maximum", SqlType::Int, false),
                col("config_value", SqlType::Int, false),
                col("run_value", SqlType::Int, false),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_tableoption(
        &mut self,
        params: &[RpcParam],
        _outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tname_raw = s_opt(find_param(params, "TableNamePattern", 0))
            .ok_or_else(|| SqlError::invalid_syntax("sp_tableoption requires @TableNamePattern."))?;
        let _opt_name = s_opt(find_param(params, "OptionName", 1))
            .ok_or_else(|| SqlError::invalid_syntax("sp_tableoption requires @OptionName."))?;
        let _opt_val = s_opt(find_param(params, "OptionValue", 2))
            .ok_or_else(|| SqlError::invalid_syntax("sp_tableoption requires @OptionValue."))?;
        let clean = tname_raw.replace(['[', ']'], "");
        let (schema_opt, tname) = split_two_part_name(&clean);
        let schema = schema_opt.unwrap_or("dbo");
        if find_table(&self.conn, schema, tname)?.is_none() {
            return Err(SqlError::invalid_object(&tname_raw));
        }
        Ok(())
    }

    pub(super) fn open_master_conn(&self) -> Result<rusqlite::Connection, SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
            "master",
            &self.runtime.read().login_name,
        )));
        let (_, mconn) = self.instance.open_database_connection("master", rt)?;
        Ok(mconn)
    }

    pub(crate) fn run_sp_updatestats(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let _resample = s_opt(find_param(params, "resample", 0));
        self.conn
            .execute_batch("ANALYZE;")
            .map_err(|e| self.map_sqlite_err(e))?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.name, t.name FROM __sys_tables t JOIN __sys_schemas s ON s.schema_id = t.schema_id ORDER BY s.name, t.name",
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        for r in rows {
            let (sch, tbl) = r.map_err(|e| SqlError::internal(e.to_string()))?;
            outputs.push(ExecOutput::message(format!(
                "Updating [{sch}].[{tbl}]\n    Statistics for table '[{sch}].[{tbl}]' have been updated."
            )));
        }
        outputs.push(ExecOutput::message(
            "Statistics for all tables have been updated.".to_string(),
        ));
        Ok(())
    }

    pub(crate) fn run_sp_createstats(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let indexonly = s_opt(find_param(params, "indexonly", 0))
            .map(|v| v.eq_ignore_ascii_case("indexonly") || v.eq_ignore_ascii_case("yes"))
            .unwrap_or(false);
        let mut tbl_stmt = self
            .conn
            .prepare("SELECT object_id, name FROM __sys_tables ORDER BY object_id")
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let tables: Vec<(i64, String)> = tbl_stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| SqlError::internal(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut created = 0usize;
        for (oid, _tname) in tables {
            let mut next_sid: i32 = self
                .conn
                .query_row(
                    "SELECT COALESCE(MAX(stats_id), 1) + 1 FROM __sys_user_stats WHERE object_id = ?1",
                    params![oid],
                    |r| r.get(0),
                )
                .unwrap_or(2);
            let mut col_stmt = self
                .conn
                .prepare("SELECT name, column_id FROM __sys_columns WHERE object_id = ?1 ORDER BY column_id")
                .map_err(|e| SqlError::internal(e.to_string()))?;
            let cols: Vec<(String, i32)> = col_stmt
                .query_map(params![oid], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| SqlError::internal(e.to_string()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| SqlError::internal(e.to_string()))?;
            for (cname, cid) in cols {
                if indexonly {
                    let is_idx: bool = self
                        .conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM __sys_index_columns WHERE object_id = ?1 AND column_id = ?2 AND key_ordinal = 1)",
                            params![oid, cid],
                            |r| r.get(0),
                        )
                        .unwrap_or(false);
                    if !is_idx {
                        continue;
                    }
                }
                let has_stat: bool = self
                    .conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM __sys_user_stats WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                        params![oid, cname],
                        |r| r.get(0),
                    )
                    .unwrap_or(false);
                if !has_stat {
                    self.conn
                        .execute(
                            "INSERT INTO __sys_user_stats (object_id, stats_id, name, columns_json, filter_definition) VALUES (?1, ?2, ?3, ?4, NULL)",
                            params![oid, next_sid, cname, cname],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    next_sid += 1;
                    created += 1;
                }
            }
        }
        outputs.push(ExecOutput::message(format!(
            "Number of statistics created: {created}."
        )));
        Ok(())
    }


}
