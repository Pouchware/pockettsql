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
                col("PROCEDURE_NAME", SqlType::NVarChar(Some(134)), true),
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
                let shape = super::columns::Source {
                    type_id: sid.into(), type_name: tname.unwrap_or_else(|| "nvarchar".into()), max_length: max_len.into(),
                    precision: prec.into(), scale: scale.into(), nullable: true,
                }.shape(false, false);
                let int = |value: i64| SqlValue::Int(value as i32);
                rows.push(vec![
                    SqlValue::String(db.clone()),
                    SqlValue::String(owner.clone()),
                    SqlValue::String(format!("{pname};1")),
                    SqlValue::String(cname),
                    SqlValue::SmallInt(if is_out != 0 { 2 } else { 1 }),
                    SqlValue::SmallInt(shape.data_type),
                    SqlValue::String(shape.type_name),
                    int(shape.precision),
                    int(shape.length),
                    shape.scale.map_or(SqlValue::Null, |v| SqlValue::SmallInt(v as i16)),
                    shape.radix.map_or(SqlValue::Null, SqlValue::SmallInt),
                    SqlValue::SmallInt(1),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::SmallInt(shape.sql_data_type),
                    shape.datetime_sub.map_or(SqlValue::Null, SqlValue::SmallInt),
                    if shape.octets { int(shape.length) } else { SqlValue::Null },
                    SqlValue::Int(pid),
                    SqlValue::String("YES".into()),
                    SqlValue::TinyInt(shape.ss_data_type),
                ]);
            }
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("PROCEDURE_QUALIFIER", SqlType::NVarChar(Some(128)), true),
                col("PROCEDURE_OWNER", SqlType::NVarChar(Some(128)), true),
                col("PROCEDURE_NAME", SqlType::NVarChar(Some(134)), true),
                col("COLUMN_NAME", SqlType::NVarChar(Some(128)), true),
                col("COLUMN_TYPE", SqlType::SmallInt, true),
                col("DATA_TYPE", SqlType::SmallInt, true),
                col("TYPE_NAME", SqlType::NVarChar(Some(128)), true),
                col("PRECISION", SqlType::Int, true),
                col("LENGTH", SqlType::Int, true),
                col("SCALE", SqlType::SmallInt, true),
                col("RADIX", SqlType::SmallInt, true),
                col("NULLABLE", SqlType::SmallInt, true),
                col("REMARKS", SqlType::VarChar(Some(254)), true),
                col("COLUMN_DEF", SqlType::NVarChar(Some(4000)), true),
                col("SQL_DATA_TYPE", SqlType::SmallInt, true),
                col("SQL_DATETIME_SUB", SqlType::SmallInt, true),
                col("CHAR_OCTET_LENGTH", SqlType::Int, true),
                col("ORDINAL_POSITION", SqlType::Int, true),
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
                col("spid", SqlType::SmallInt, true),
                col("dbid", SqlType::SmallInt, true),
                col("ObjId", SqlType::Int, true),
                col("IndId", SqlType::SmallInt, true),
                col("Type", SqlType::Char(4), true),
                col("Resource", SqlType::Char(32), true),
                col("Mode", SqlType::NVarChar(Some(8)), true),
                col("Status", SqlType::NVarChar(Some(5)), true),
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
                col("DATABASE_NAME", SqlType::NVarChar(Some(128)), true),
                col("DATABASE_SIZE", SqlType::Int, true),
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
                    format!("The database '{fname}' does not exist. Supply a valid database name. To see available databases, use sys.databases."),
                ).with_line(1).in_module(Some("sp_helpdb".into())));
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
            return Err(unknown_module(&name));
        }
        if let Some(view) = find_module(&self.conn, schema, mname, Some("V"))? {
            self.refresh_view(&view)?;
        }
        if let Some(function) = find_module(&self.conn, schema, mname, Some("IF"))? {
            self.refresh_view(&function)?;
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
                SqlValue::Int(pid as i32),
                SqlValue::Int(0),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("RoleName", SqlType::NVarChar(Some(128)), false),
                col("RoleId", SqlType::Int, false),
                col("IsAppRole", SqlType::Int, false),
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
        let cfgs = self.instance.list_configurations();
        let show_adv = cfgs
            .iter()
            .find(|(_, n, ..)| n.eq_ignore_ascii_case("show advanced options"))
            .is_some_and(|(_, _, v, ..)| *v != 0);
        let error = |number, text| SqlError::new(number, 16, 1, text).with_line(1).in_module(Some("sp_configure".into()));
        let wanted: Option<Vec<_>> = cname_opt.as_ref().map(|name| cfgs.iter()
            .filter(|(_, n, _, _, _, _, _, _, advanced)| (show_adv || !advanced) && n.name_key().contains(&name.name_key())).collect());
        if let (Some(name), Some([])) = (&cname_opt, wanted.as_deref()) {
            return Err(error(15123, format!("The configuration option '{name}' does not exist, or it may be an advanced option.")));
        }
        if let (Some(cname), Some(cval)) = (&cname_opt, cval_opt) {
            if !self.is_current_principal_sysadmin() {
                return Err(SqlError::new(
                    15247,
                    16,
                    1,
                    "User does not have permission to perform this action.",
                ));
            }
            let old = wanted.as_deref().and_then(|found| found.first()).map_or(0, |option| option.2);
            self.instance.set_configuration(cname, cval as i32).map_err(|e| error(e.number, e.message))?;
            let mut message = SqlError::new(15457, 0, 1, format!(
                "Configuration option '{cname}' changed from {old} to {cval}. Run the RECONFIGURE statement to install."));
            message.locate(1, Some(&"sp_configure".into()));
            outputs.push(ExecOutput::Message(Box::new(message)));
            return Ok(());
        }
        let rows = cfgs
            .into_iter()
            .filter(|(_, n, _, _, _, _, _, _, is_adv)| {
                (show_adv || !is_adv) && cname_opt.as_ref().is_none_or(|pat| n.name_key().contains(&pat.name_key()))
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
                col("minimum", SqlType::Int, true),
                col("maximum", SqlType::Int, true),
                col("config_value", SqlType::Int, true),
                col("run_value", SqlType::Int, true),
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
