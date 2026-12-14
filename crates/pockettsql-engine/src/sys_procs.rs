use pockettsql_binder::bind_select;
use pockettsql_catalog::{
    drop_extended_property, find_module, find_table, upsert_extended_property,
};
use pockettsql_parser::{Stmt, parse_batch};
use pockettsql_types::{ColumnMeta, ExecOutput, ResultSet, SqlError, SqlType, SqlValue};
use rusqlite::{OptionalExtension, params};

use crate::rpc::RpcParam;
use crate::session::{Session, find_param, split_two_part_name};

fn col(name: &str, sql_type: SqlType, nullable: bool) -> ColumnMeta {
    ColumnMeta::new(name, sql_type, nullable, false)
}

fn s_opt(p: Option<&RpcParam>) -> Option<String> {
    p.filter(|x| !x.value.is_null())
        .map(|x| x.value.to_display_string())
}

fn like_to_regex_or_sql(val: &str) -> String {
    val.to_string()
}

fn sql_like_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '%' {
            dp[i][0] = dp[i - 1][0];
        }
        for j in 1..=t.len() {
            if p[i - 1] == '%' {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if p[i - 1] == '_' || p[i - 1] == t[j - 1] {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }
    dp[p.len()][t.len()]
}

impl Session {
    pub(crate) fn run_sp_help(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let obj_opt = s_opt(find_param(params, "objname", 0));
        let Some(obj_raw) = obj_opt else {
            let mut stmt = self
                .conn
                .prepare(
                    r#"
                    SELECT o.name, s.name AS owner, o.type_desc
                    FROM __view_sys_objects o
                    JOIN __sys_schemas s ON s.schema_id = o.schema_id
                    ORDER BY o.type_desc, s.name, o.name
                    "#,
                )
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut rows_iter = stmt.query([]).map_err(|e| self.map_sqlite_err(e))?;
            let mut rows = Vec::new();
            while let Some(r) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                let n: String = r.get(0).map_err(|e| self.map_sqlite_err(e))?;
                let o: String = r.get(1).map_err(|e| self.map_sqlite_err(e))?;
                let td: String = r.get(2).map_err(|e| self.map_sqlite_err(e))?;
                rows.push(vec![
                    SqlValue::String(n),
                    SqlValue::String(o),
                    SqlValue::String(td),
                ]);
            }
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![
                    col("Name", SqlType::NVarChar(Some(128)), false),
                    col("Owner", SqlType::NVarChar(Some(128)), false),
                    col("Object_type", SqlType::NVarChar(Some(64)), false),
                ],
                rows,
            }));
            return Ok(());
        };

        let clean = obj_raw.replace(['[', ']'], "");
        let (schema_opt, name) = split_two_part_name(&clean);
        let schema = schema_opt.unwrap_or("dbo");

        let tbl_opt = find_table(&self.conn, schema, name)?.or_else(|| {
            if schema_opt.is_none() {
                find_table(&self.conn, "dbo", name).ok().flatten()
            } else {
                None
            }
        });

        if let Some(tm) = tbl_opt {
            let create_date: String = self
                .conn
                .query_row(
                    "SELECT create_date FROM __sys_tables WHERE object_id = ?1",
                    params![tm.object_id],
                    |r| r.get(0),
                )
                .unwrap_or_else(|_| "2026-01-01 00:00:00.000".into());

            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![
                    col("Name", SqlType::NVarChar(Some(128)), false),
                    col("Owner", SqlType::NVarChar(Some(128)), false),
                    col("Type", SqlType::NVarChar(Some(64)), false),
                    col("Created_datetime", SqlType::NVarChar(Some(64)), false),
                ],
                rows: vec![vec![
                    SqlValue::String(tm.table_name.clone()),
                    SqlValue::String(tm.schema_name.clone()),
                    SqlValue::String("user table".into()),
                    SqlValue::String(create_date),
                ]],
            }));

            let mut col_rows = Vec::with_capacity(tm.columns.len());
            let mut id_rows = Vec::new();
            for c in &tm.columns {
                let len = c.sql_type.max_length_bytes() as i32;
                let (prec, scale) = match &c.sql_type {
                    SqlType::Decimal { precision, scale } => {
                        (precision.to_string(), scale.to_string())
                    }
                    SqlType::Int => ("10".into(), "0".into()),
                    SqlType::BigInt => ("19".into(), "0".into()),
                    SqlType::SmallInt => ("5".into(), "0".into()),
                    SqlType::TinyInt => ("3".into(), "0".into()),
                    _ => (String::new(), String::new()),
                };
                col_rows.push(vec![
                    SqlValue::String(c.name.clone()),
                    SqlValue::String(c.sql_type.serialize_spec()),
                    SqlValue::String(if c.is_computed { "yes" } else { "no" }.into()),
                    SqlValue::Int(len),
                    SqlValue::String(prec),
                    SqlValue::String(scale),
                    SqlValue::String(if c.nullable { "yes" } else { "no" }.into()),
                    SqlValue::String("no".into()),
                    SqlValue::String("no".into()),
                    SqlValue::String(
                        c.collation_name
                            .clone()
                            .unwrap_or_else(|| "SQL_Latin1_General_CP1_CI_AS".into()),
                    ),
                ]);
                if c.is_identity {
                    id_rows.push(vec![
                        SqlValue::String(c.name.clone()),
                        SqlValue::BigInt(c.identity_seed),
                        SqlValue::BigInt(c.identity_increment),
                        SqlValue::Int(0),
                    ]);
                }
            }
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![
                    col("Column_name", SqlType::NVarChar(Some(128)), false),
                    col("Type", SqlType::NVarChar(Some(128)), false),
                    col("Computed", SqlType::VarChar(Some(35)), false),
                    col("Length", SqlType::Int, false),
                    col("Prec", SqlType::VarChar(Some(10)), true),
                    col("Scale", SqlType::VarChar(Some(10)), true),
                    col("Nullable", SqlType::VarChar(Some(35)), false),
                    col("TrimTrailingBlanks", SqlType::VarChar(Some(35)), false),
                    col("FixedLenNullInSource", SqlType::VarChar(Some(35)), false),
                    col("Collation", SqlType::NVarChar(Some(128)), true),
                ],
                rows: col_rows,
            }));
            if id_rows.is_empty() {
                id_rows.push(vec![
                    SqlValue::String("No identity column defined.".into()),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                ]);
            }
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![
                    col("Identity", SqlType::NVarChar(Some(128)), false),
                    col("Seed", SqlType::BigInt, true),
                    col("Increment", SqlType::BigInt, true),
                    col("Not For Replication", SqlType::Int, true),
                ],
                rows: id_rows,
            }));

            // Indexes
            let mut idx_stmt = self
                .conn
                .prepare(
                    "SELECT name, is_unique, is_primary_key, columns_json FROM __sys_indexes WHERE object_id = ?1",
                )
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut idx_iter = idx_stmt
                .query(params![tm.object_id])
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut idx_rows = Vec::new();
            while let Some(r) = idx_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                let iname: String = r.get(0).map_err(|e| self.map_sqlite_err(e))?;
                let uniq: i32 = r.get(1).map_err(|e| self.map_sqlite_err(e))?;
                let pk: i32 = r.get(2).map_err(|e| self.map_sqlite_err(e))?;
                let cjson: String = r.get(3).map_err(|e| self.map_sqlite_err(e))?;
                let mut desc = if pk != 0 {
                    "nonclustered, unique, primary key".to_string()
                } else if uniq != 0 {
                    "nonclustered, unique".to_string()
                } else {
                    "nonclustered".to_string()
                };
                desc.push_str(" located on PRIMARY");
                idx_rows.push(vec![
                    SqlValue::String(iname),
                    SqlValue::String(desc),
                    SqlValue::String(cjson),
                ]);
            }
            if !idx_rows.is_empty() {
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: vec![
                        col("index_name", SqlType::NVarChar(Some(128)), false),
                        col("index_description", SqlType::VarChar(Some(256)), false),
                        col("index_keys", SqlType::NVarChar(Some(512)), false),
                    ],
                    rows: idx_rows,
                }));
            }
            return Ok(());
        }

        let mod_opt = find_module(&self.conn, schema, name, None)?.or_else(|| {
            if schema_opt.is_none() {
                find_module(&self.conn, "dbo", name, None).ok().flatten()
            } else {
                None
            }
        });
        if let Some(m) = mod_opt {
            let tlabel = match m.object_type.as_str() {
                "P" => "stored procedure",
                "V" => "view",
                "FN" => "scalar function",
                "IF" | "TF" => "table function",
                _ => m.object_type.as_str(),
            };
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![
                    col("Name", SqlType::NVarChar(Some(128)), false),
                    col("Owner", SqlType::NVarChar(Some(128)), false),
                    col("Type", SqlType::NVarChar(Some(64)), false),
                    col("Created_datetime", SqlType::NVarChar(Some(64)), false),
                ],
                rows: vec![vec![
                    SqlValue::String(m.name),
                    SqlValue::String(m.schema_name),
                    SqlValue::String(tlabel.into()),
                    SqlValue::String("2026-01-01 00:00:00.000".into()),
                ]],
            }));
            return Ok(());
        }

        Err(SqlError::new(
            15009,
            16,
            1,
            format!(
                "The object '{obj_raw}' does not exist in database '{}' or is invalid for this operation.",
                self.current_db()
            ),
        ))
    }

    pub(crate) fn run_sp_helptext(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let obj_raw = s_opt(find_param(params, "objname", 0))
            .ok_or_else(|| SqlError::syntax("sp_helptext requires @objname.", 1))?;
        let clean = obj_raw.replace(['[', ']'], "");
        let (schema_opt, name) = split_two_part_name(&clean);
        let schema = schema_opt.unwrap_or("dbo");

        let def_opt: Option<String> = if let Some(m) = find_module(&self.conn, schema, name, None)? {
            Some(m.definition)
        } else if schema_opt.is_none()
            && let Some(m) = find_module(&self.conn, "dbo", name, None)?
        {
            Some(m.definition)
        } else {
            self.conn
                .query_row(
                    r#"
                    SELECT t.definition
                    FROM __sys_triggers t
                    JOIN __sys_schemas s ON s.schema_id = t.schema_id
                    WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                      AND t.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                    "#,
                    params![schema, name],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| self.map_sqlite_err(e))?
        };

        let Some(definition) = def_opt else {
            return Err(SqlError::new(
                15009,
                16,
                1,
                format!(
                    "The object '{obj_raw}' does not exist in database '{}' or is invalid for this operation.",
                    self.current_db()
                ),
            ));
        };

        let rows: Vec<Vec<SqlValue>> = definition
            .lines()
            .map(|l| vec![SqlValue::String(format!("{l}\r\n"))])
            .collect();
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![col("Text", SqlType::NVarChar(Some(255)), true)],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_tables(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let name_pat = s_opt(find_param(params, "table_name", 0));
        let owner_pat = s_opt(find_param(params, "table_owner", 1));
        let type_filter = s_opt(find_param(params, "table_type", 3));
        let db = self.current_db();

        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT s.name AS owner, t.name AS tbl, 'TABLE' AS tt
                FROM __sys_tables t
                JOIN __sys_schemas s ON s.schema_id = t.schema_id
                WHERE t.is_user_table = 1
                UNION ALL
                SELECT s.name AS owner, m.name AS tbl, 'VIEW' AS tt
                FROM __sys_modules m
                JOIN __sys_schemas s ON s.schema_id = m.schema_id
                WHERE m.object_type = 'V'
                ORDER BY tt, owner, tbl
                "#,
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        let mut iter = stmt.query([]).map_err(|e| self.map_sqlite_err(e))?;
        let mut rows = Vec::new();
        while let Some(r) = iter.next().map_err(|e| self.map_sqlite_err(e))? {
            let owner: String = r.get(0).map_err(|e| self.map_sqlite_err(e))?;
            let tbl: String = r.get(1).map_err(|e| self.map_sqlite_err(e))?;
            let tt: String = r.get(2).map_err(|e| self.map_sqlite_err(e))?;
            if let Some(pat) = &name_pat
                && !sql_like_match(&like_to_regex_or_sql(pat), &tbl)
            {
                continue;
            }
            if let Some(opat) = &owner_pat
                && !sql_like_match(&like_to_regex_or_sql(opat), &owner)
            {
                continue;
            }
            if let Some(tf) = &type_filter {
                let up = tf.to_ascii_uppercase();
                if !up.contains(&tt) {
                    continue;
                }
            }
            rows.push(vec![
                SqlValue::String(db.clone()),
                SqlValue::String(owner),
                SqlValue::String(tbl),
                SqlValue::String(tt),
                SqlValue::Null,
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("TABLE_QUALIFIER", SqlType::NVarChar(Some(128)), true),
                col("TABLE_OWNER", SqlType::NVarChar(Some(128)), true),
                col("TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                col("TABLE_TYPE", SqlType::VarChar(Some(32)), true),
                col("REMARKS", SqlType::VarChar(Some(254)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_columns(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let name_pat = s_opt(find_param(params, "table_name", 0));
        let owner_pat = s_opt(find_param(params, "table_owner", 1));
        let col_pat = s_opt(find_param(params, "column_name", 3));
        let db = self.current_db();

        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT s.name, t.name, c.name, c.system_type_id, tp.name, c.max_length,
                       c.precision, c.scale, c.is_nullable, c.default_expr, c.column_id
                FROM __sys_columns c
                JOIN __sys_tables t ON t.object_id = c.object_id
                JOIN __sys_schemas s ON s.schema_id = t.schema_id
                LEFT JOIN __sys_types tp ON tp.system_type_id = c.system_type_id AND tp.user_type_id = c.system_type_id
                WHERE t.is_user_table = 1
                ORDER BY s.name, t.name, c.column_id
                "#,
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        let mut iter = stmt.query([]).map_err(|e| self.map_sqlite_err(e))?;
        let mut rows = Vec::new();
        while let Some(r) = iter.next().map_err(|e| self.map_sqlite_err(e))? {
            let owner: String = r.get(0).map_err(|e| self.map_sqlite_err(e))?;
            let tbl: String = r.get(1).map_err(|e| self.map_sqlite_err(e))?;
            let cname: String = r.get(2).map_err(|e| self.map_sqlite_err(e))?;
            let stype_id: i32 = r.get(3).map_err(|e| self.map_sqlite_err(e))?;
            let tname: Option<String> = r.get(4).map_err(|e| self.map_sqlite_err(e))?;
            let max_len: i32 = r.get(5).map_err(|e| self.map_sqlite_err(e))?;
            let prec: i32 = r.get(6).map_err(|e| self.map_sqlite_err(e))?;
            let scale: i32 = r.get(7).map_err(|e| self.map_sqlite_err(e))?;
            let is_null: i32 = r.get(8).map_err(|e| self.map_sqlite_err(e))?;
            let def_expr: Option<String> = r.get(9).map_err(|e| self.map_sqlite_err(e))?;
            let col_id: i32 = r.get(10).map_err(|e| self.map_sqlite_err(e))?;

            if let Some(pat) = &name_pat
                && !sql_like_match(pat, &tbl)
            {
                continue;
            }
            if let Some(opat) = &owner_pat
                && !sql_like_match(opat, &owner)
            {
                continue;
            }
            if let Some(cpat) = &col_pat
                && !sql_like_match(cpat, &cname)
            {
                continue;
            }
            rows.push(vec![
                SqlValue::String(db.clone()),
                SqlValue::String(owner),
                SqlValue::String(tbl),
                SqlValue::String(cname),
                SqlValue::SmallInt(odbc_data_type(stype_id)),
                SqlValue::String(tname.unwrap_or_else(|| "nvarchar".into())),
                SqlValue::Int(if prec > 0 { prec } else { max_len }),
                SqlValue::Int(max_len),
                SqlValue::SmallInt(scale as i16),
                SqlValue::SmallInt(10),
                SqlValue::SmallInt(if is_null != 0 { 1 } else { 0 }),
                SqlValue::Null,
                def_expr.map(SqlValue::String).unwrap_or(SqlValue::Null),
                SqlValue::SmallInt(odbc_data_type(stype_id)),
                SqlValue::Null,
                SqlValue::Int(max_len),
                SqlValue::Int(col_id),
                SqlValue::String(if is_null != 0 { "YES" } else { "NO" }.into()),
                SqlValue::TinyInt(stype_id as u8),
            ]);
        }

        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("TABLE_QUALIFIER", SqlType::NVarChar(Some(128)), true),
                col("TABLE_OWNER", SqlType::NVarChar(Some(128)), true),
                col("TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                col("COLUMN_NAME", SqlType::NVarChar(Some(128)), false),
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

    pub(crate) fn run_sp_pkeys(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tbl_raw = s_opt(find_param(params, "table_name", 0))
            .ok_or_else(|| SqlError::syntax("sp_pkeys requires @table_name.", 1))?;
        let owner = s_opt(find_param(params, "table_owner", 1)).unwrap_or_else(|| "dbo".into());
        let db = self.current_db();

        let mut rows = Vec::new();
        if let Some(tm) = find_table(&self.conn, &owner, &tbl_raw)? {
            let pk_name: String = self
                .conn
                .query_row(
                    "SELECT name FROM __sys_indexes WHERE object_id = ?1 AND is_primary_key = 1 LIMIT 1",
                    params![tm.object_id],
                    |r| r.get(0),
                )
                .unwrap_or_else(|_| format!("PK_{}", tm.table_name));
            let mut seq = 1i16;
            for c in &tm.columns {
                if c.is_primary_key {
                    rows.push(vec![
                        SqlValue::String(db.clone()),
                        SqlValue::String(tm.schema_name.clone()),
                        SqlValue::String(tm.table_name.clone()),
                        SqlValue::String(c.name.clone()),
                        SqlValue::SmallInt(seq),
                        SqlValue::String(pk_name.clone()),
                    ]);
                    seq += 1;
                }
            }
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("TABLE_QUALIFIER", SqlType::NVarChar(Some(128)), true),
                col("TABLE_OWNER", SqlType::NVarChar(Some(128)), true),
                col("TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                col("COLUMN_NAME", SqlType::NVarChar(Some(128)), false),
                col("KEY_SEQ", SqlType::SmallInt, false),
                col("PK_NAME", SqlType::NVarChar(Some(128)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_fkeys(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let pk_tbl = s_opt(find_param(params, "pktable_name", 0));
        let fk_tbl = s_opt(find_param(params, "fktable_name", 3));
        let db = self.current_db();

        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT s_pk.name, t_pk.name, c_pk.name,
                       s_fk.name, t_fk.name, c_fk.name,
                       fc.constraint_column_id, f.update_referential_action, f.delete_referential_action,
                       f.name, COALESCE(pk_i.name, 'PK_' || t_pk.name)
                FROM __sys_fks f
                JOIN __sys_fk_columns fc ON fc.constraint_object_id = f.object_id
                JOIN __sys_tables t_pk ON t_pk.object_id = f.referenced_object_id
                JOIN __sys_schemas s_pk ON s_pk.schema_id = t_pk.schema_id
                JOIN __sys_columns c_pk ON c_pk.object_id = f.referenced_object_id AND c_pk.column_id = fc.referenced_column_id
                JOIN __sys_tables t_fk ON t_fk.object_id = f.parent_object_id
                JOIN __sys_schemas s_fk ON s_fk.schema_id = t_fk.schema_id
                JOIN __sys_columns c_fk ON c_fk.object_id = f.parent_object_id AND c_fk.column_id = fc.parent_column_id
                LEFT JOIN __sys_indexes pk_i ON pk_i.object_id = t_pk.object_id AND pk_i.is_primary_key = 1
                ORDER BY t_fk.name, fc.constraint_column_id
                "#,
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        let mut iter = stmt.query([]).map_err(|e| self.map_sqlite_err(e))?;
        let mut rows = Vec::new();
        while let Some(r) = iter.next().map_err(|e| self.map_sqlite_err(e))? {
            let pk_s: String = r.get(0).map_err(|e| self.map_sqlite_err(e))?;
            let pk_t: String = r.get(1).map_err(|e| self.map_sqlite_err(e))?;
            let pk_c: String = r.get(2).map_err(|e| self.map_sqlite_err(e))?;
            let fk_s: String = r.get(3).map_err(|e| self.map_sqlite_err(e))?;
            let fk_t: String = r.get(4).map_err(|e| self.map_sqlite_err(e))?;
            let fk_c: String = r.get(5).map_err(|e| self.map_sqlite_err(e))?;
            let seq: i32 = r.get(6).map_err(|e| self.map_sqlite_err(e))?;
            let upd: i32 = r.get(7).map_err(|e| self.map_sqlite_err(e))?;
            let del: i32 = r.get(8).map_err(|e| self.map_sqlite_err(e))?;
            let fk_name: String = r.get(9).map_err(|e| self.map_sqlite_err(e))?;
            let pk_name: String = r.get(10).map_err(|e| self.map_sqlite_err(e))?;

            if let Some(p) = &pk_tbl
                && !p.eq_ignore_ascii_case(&pk_t)
            {
                continue;
            }
            if let Some(f) = &fk_tbl
                && !f.eq_ignore_ascii_case(&fk_t)
            {
                continue;
            }
            rows.push(vec![
                SqlValue::String(db.clone()),
                SqlValue::String(pk_s),
                SqlValue::String(pk_t),
                SqlValue::String(pk_c),
                SqlValue::String(db.clone()),
                SqlValue::String(fk_s),
                SqlValue::String(fk_t),
                SqlValue::String(fk_c),
                SqlValue::SmallInt(seq as i16),
                SqlValue::SmallInt(upd as i16),
                SqlValue::SmallInt(del as i16),
                SqlValue::String(fk_name),
                SqlValue::String(pk_name),
                SqlValue::SmallInt(7),
            ]);
        }

        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("PKTABLE_QUALIFIER", SqlType::NVarChar(Some(128)), true),
                col("PKTABLE_OWNER", SqlType::NVarChar(Some(128)), true),
                col("PKTABLE_NAME", SqlType::NVarChar(Some(128)), false),
                col("PKCOLUMN_NAME", SqlType::NVarChar(Some(128)), false),
                col("FKTABLE_QUALIFIER", SqlType::NVarChar(Some(128)), true),
                col("FKTABLE_OWNER", SqlType::NVarChar(Some(128)), true),
                col("FKTABLE_NAME", SqlType::NVarChar(Some(128)), false),
                col("FKCOLUMN_NAME", SqlType::NVarChar(Some(128)), false),
                col("KEY_SEQ", SqlType::SmallInt, false),
                col("UPDATE_RULE", SqlType::SmallInt, true),
                col("DELETE_RULE", SqlType::SmallInt, true),
                col("FK_NAME", SqlType::NVarChar(Some(128)), true),
                col("PK_NAME", SqlType::NVarChar(Some(128)), true),
                col("DEFERRABILITY", SqlType::SmallInt, true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_spaceused(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let obj_opt = s_opt(find_param(params, "objname", 0));
        if let Some(obj_raw) = obj_opt {
            let clean = obj_raw.replace(['[', ']'], "");
            let (schema_opt, name) = split_two_part_name(&clean);
            let schema = schema_opt.unwrap_or("dbo");
            let tm = find_table(&self.conn, schema, name)?
                .ok_or_else(|| SqlError::invalid_object(&obj_raw))?;
            let count: i64 = self
                .conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM \"{}\"", tm.physical_name),
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let data_kb = ((count * 64 + 1023) / 1024).max(if count > 0 { 8 } else { 0 });
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![
                    col("name", SqlType::NVarChar(Some(128)), false),
                    col("rows", SqlType::VarChar(Some(20)), false),
                    col("reserved", SqlType::VarChar(Some(18)), false),
                    col("data", SqlType::VarChar(Some(18)), false),
                    col("index_size", SqlType::VarChar(Some(18)), false),
                    col("unused", SqlType::VarChar(Some(18)), false),
                ],
                rows: vec![vec![
                    SqlValue::String(tm.table_name),
                    SqlValue::String(count.to_string()),
                    SqlValue::String(format!("{data_kb} KB")),
                    SqlValue::String(format!("{data_kb} KB")),
                    SqlValue::String("0 KB".into()),
                    SqlValue::String("0 KB".into()),
                ]],
            }));
        } else {
            let page_count: i64 = self
                .conn
                .query_row("PRAGMA page_count", [], |r| r.get(0))
                .unwrap_or(16);
            let page_size: i64 = self
                .conn
                .query_row("PRAGMA page_size", [], |r| r.get(0))
                .unwrap_or(4096);
            let kb = (page_count * page_size) / 1024;
            let mb = format!("{:.2} MB", (kb as f64) / 1024.0);
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![
                    col("database_name", SqlType::NVarChar(Some(128)), false),
                    col("database_size", SqlType::VarChar(Some(18)), false),
                    col("unallocated space", SqlType::VarChar(Some(18)), false),
                ],
                rows: vec![vec![
                    SqlValue::String(self.current_db()),
                    SqlValue::String(mb),
                    SqlValue::String("0.00 MB".into()),
                ]],
            }));
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![
                    col("reserved", SqlType::VarChar(Some(18)), false),
                    col("data", SqlType::VarChar(Some(18)), false),
                    col("index_size", SqlType::VarChar(Some(18)), false),
                    col("unused", SqlType::VarChar(Some(18)), false),
                ],
                rows: vec![vec![
                    SqlValue::String(format!("{kb} KB")),
                    SqlValue::String(format!("{kb} KB")),
                    SqlValue::String("0 KB".into()),
                    SqlValue::String("0 KB".into()),
                ]],
            }));
        }
        Ok(())
    }

    pub(crate) fn run_sp_who(
        &self,
        _params: &[RpcParam],
        v2: bool,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let rt = self.runtime.read();
        let login = rt.login_name.clone();
        let db = rt.db_name.clone();
        let spid = self.session_id as i16;
        if v2 {
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![
                    col("SPID", SqlType::SmallInt, false),
                    col("Status", SqlType::VarChar(Some(30)), false),
                    col("Login", SqlType::NVarChar(Some(128)), false),
                    col("HostName", SqlType::NVarChar(Some(128)), false),
                    col("BlkBy", SqlType::VarChar(Some(10)), false),
                    col("DBName", SqlType::NVarChar(Some(128)), false),
                    col("Command", SqlType::VarChar(Some(32)), false),
                    col("CPUTime", SqlType::Int, false),
                    col("DiskIO", SqlType::Int, false),
                    col("LastBatch", SqlType::VarChar(Some(20)), false),
                    col("ProgramName", SqlType::NVarChar(Some(128)), false),
                    col("SPID2", SqlType::SmallInt, false),
                    col("REQUESTID", SqlType::Int, false),
                ],
                rows: vec![vec![
                    SqlValue::SmallInt(spid),
                    SqlValue::String("RUNNABLE".into()),
                    SqlValue::String(login),
                    SqlValue::String("localhost".into()),
                    SqlValue::String("  .".into()),
                    SqlValue::String(db),
                    SqlValue::String("SELECT".into()),
                    SqlValue::Int(0),
                    SqlValue::Int(0),
                    SqlValue::String("01/01 00:00:00".into()),
                    SqlValue::String("pockettsql".into()),
                    SqlValue::SmallInt(spid),
                    SqlValue::Int(0),
                ]],
            }));
        } else {
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![
                    col("spid", SqlType::SmallInt, false),
                    col("ecid", SqlType::SmallInt, false),
                    col("status", SqlType::NVarChar(Some(30)), false),
                    col("loginame", SqlType::NVarChar(Some(128)), false),
                    col("hostname", SqlType::NVarChar(Some(128)), false),
                    col("blk", SqlType::VarChar(Some(5)), false),
                    col("dbname", SqlType::NVarChar(Some(128)), false),
                    col("cmd", SqlType::NVarChar(Some(16)), false),
                    col("request_id", SqlType::Int, false),
                ],
                rows: vec![vec![
                    SqlValue::SmallInt(spid),
                    SqlValue::SmallInt(0),
                    SqlValue::String("runnable".into()),
                    SqlValue::String(login),
                    SqlValue::String("localhost".into()),
                    SqlValue::String("0".into()),
                    SqlValue::String(db),
                    SqlValue::String("SELECT".into()),
                    SqlValue::Int(0),
                ]],
            }));
        }
        Ok(())
    }

    pub(crate) fn run_sp_extendedproperty(
        &mut self,
        params: &[RpcParam],
        mode: &str,
    ) -> Result<(), SqlError> {
        let name = s_opt(find_param(params, "name", 0))
            .ok_or_else(|| SqlError::syntax("Extended property requires @name.", 1))?;
        let mut p_idx = 1usize;
        let val_opt = if mode != "DROP" {
            p_idx = 2;
            s_opt(find_param(params, "value", 1))
        } else {
            None
        };
        let l0_type = s_opt(find_param(params, "level0type", p_idx));
        let l0_name = s_opt(find_param(params, "level0name", p_idx + 1));
        let l1_type = s_opt(find_param(params, "level1type", p_idx + 2));
        let l1_name = s_opt(find_param(params, "level1name", p_idx + 3));
        let l2_type = s_opt(find_param(params, "level2type", p_idx + 4));
        let l2_name = s_opt(find_param(params, "level2name", p_idx + 5));

        let (class, class_desc, major_id, minor_id) = match (l0_type, l0_name, l1_type, l1_name) {
            (None, _, _, _) => (0, "DATABASE", 0i64, 0i64),
            (Some(_), Some(schema), None, _) => {
                let sid: i64 = self
                    .conn
                    .query_row(
                        "SELECT schema_id FROM __sys_schemas WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                        params![schema],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?
                    .ok_or_else(|| SqlError::invalid_object(&schema))?;
                (3, "SCHEMA", sid, 0)
            }
            (Some(_), Some(schema), Some(_l1t), Some(obj)) => {
                let mut oid = None;
                let mut minor = 0i64;
                if let Some(tm) = find_table(&self.conn, &schema, &obj)? {
                    oid = Some(tm.object_id);
                    if let (Some(l2t), Some(l2n)) = (&l2_type, &l2_name)
                        && l2t.eq_ignore_ascii_case("COLUMN")
                        && let Some(c) = tm.columns.iter().find(|c| c.name.eq_ignore_ascii_case(l2n))
                    {
                        minor = c.column_id as i64;
                    }
                } else if let Some(m) = find_module(&self.conn, &schema, &obj, None)? {
                    oid = Some(m.object_id);
                }
                let Some(oid) = oid else {
                    return Err(SqlError::invalid_object(&format!("{schema}.{obj}")));
                };
                (1, "OBJECT_OR_COLUMN", oid, minor)
            }
            _ => return Err(SqlError::syntax("Invalid extended property target.", 1)),
        };

        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM __sys_extended_properties WHERE class = ?1 AND major_id = ?2 AND minor_id = ?3 AND name = ?4 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![class, major_id, minor_id, name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| self.map_sqlite_err(e))?;

        match mode {
            "ADD" => {
                if exists.is_some() {
                    return Err(SqlError::new(
                        15233,
                        16,
                        1,
                        format!("Property cannot be added. Property '{name}' already exists for object."),
                    ));
                }
                upsert_extended_property(
                    &self.conn,
                    class,
                    class_desc,
                    major_id,
                    minor_id,
                    &name,
                    val_opt.as_deref(),
                )?;
            }
            "UPDATE" => {
                if exists.is_none() {
                    return Err(SqlError::new(
                        15217,
                        16,
                        1,
                        format!("Property cannot be updated or deleted. Property '{name}' does not exist."),
                    ));
                }
                upsert_extended_property(
                    &self.conn,
                    class,
                    class_desc,
                    major_id,
                    minor_id,
                    &name,
                    val_opt.as_deref(),
                )?;
            }
            _ => {
                if exists.is_none() {
                    return Err(SqlError::new(
                        15217,
                        16,
                        1,
                        format!("Property cannot be updated or deleted. Property '{name}' does not exist."),
                    ));
                }
                drop_extended_property(&self.conn, class, major_id, minor_id, &name)?;
            }
        }
        Ok(())
    }

    pub(crate) fn run_sp_refreshview(&self, params: &[RpcParam]) -> Result<(), SqlError> {
        let obj_raw = s_opt(find_param(params, "viewname", 0))
            .ok_or_else(|| SqlError::syntax("sp_refreshview requires @viewname.", 1))?;
        let clean = obj_raw.replace(['[', ']'], "");
        let (schema_opt, name) = split_two_part_name(&clean);
        let schema = schema_opt.unwrap_or("dbo");
        let m = find_module(&self.conn, schema, name, Some("V"))?
            .or_else(|| {
                if schema_opt.is_none() {
                    find_module(&self.conn, "dbo", name, Some("V")).ok().flatten()
                } else {
                    None
                }
            })
            .ok_or_else(|| SqlError::invalid_object(&obj_raw))?;
        let batch = parse_batch(&m.definition)?;
        if let Some(Stmt::CreateView(cv)) = batch.statements.first() {
            let _ = bind_select(&cv.query, &self.conn, self)?;
        }
        Ok(())
    }

    pub(crate) fn run_sp_recompile(
        &self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let obj_raw = s_opt(find_param(params, "objname", 0))
            .ok_or_else(|| SqlError::syntax("sp_recompile requires @objname.", 1))?;
        let clean = obj_raw.replace(['[', ']'], "");
        let (schema_opt, name) = split_two_part_name(&clean);
        let schema = schema_opt.unwrap_or("dbo");
        let found = find_table(&self.conn, schema, name)?.is_some()
            || find_module(&self.conn, schema, name, None)?.is_some()
            || (schema_opt.is_none()
                && (find_table(&self.conn, "dbo", name)?.is_some()
                    || find_module(&self.conn, "dbo", name, None)?.is_some()));
        if !found {
            return Err(SqlError::invalid_object(&obj_raw));
        }
        self.clear_parse_cache();
        outputs.push(ExecOutput::Message(format!(
            "Object '{obj_raw}' was successfully marked for recompilation."
        )));
        Ok(())
    }

    pub(crate) fn run_sp_depends(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let obj_raw = s_opt(find_param(params, "objname", 0))
            .ok_or_else(|| SqlError::syntax("sp_depends requires @objname.", 1))?;
        let clean = obj_raw.replace(['[', ']'], "");
        let (schema_opt, name) = split_two_part_name(&clean);
        let schema = schema_opt.unwrap_or("dbo");
        let mut rows = Vec::new();
        if let Some(tm) = find_table(&self.conn, schema, name)? {
            let mut st = self
                .conn
                .prepare(
                    r#"
                    SELECT s.name || '.' || t.name, 'user table'
                    FROM __sys_fks f
                    JOIN __sys_tables t ON t.object_id = f.parent_object_id
                    JOIN __sys_schemas s ON s.schema_id = t.schema_id
                    WHERE f.referenced_object_id = ?1
                    "#,
                )
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut it = st.query(params![tm.object_id]).map_err(|e| self.map_sqlite_err(e))?;
            while let Some(r) = it.next().map_err(|e| self.map_sqlite_err(e))? {
                let dname: String = r.get(0).map_err(|e| self.map_sqlite_err(e))?;
                let dty: String = r.get(1).map_err(|e| self.map_sqlite_err(e))?;
                rows.push(vec![
                    SqlValue::String(dname),
                    SqlValue::String(dty),
                ]);
            }
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("name", SqlType::NVarChar(Some(128)), false),
                col("type", SqlType::VarChar(Some(32)), false),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_datatype_info(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let filter_dt = find_param(params, "data_type", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .filter(|&dt| dt != 0);

        struct DtRow(&'static str, i16, i32, Option<&'static str>, Option<&'static str>, Option<&'static str>, i16, i16, i16, i16);
        let catalog = [
            DtRow("int", 4, 10, None, None, None, 1, 0, 2, 56),
            DtRow("bigint", -5, 19, None, None, None, 1, 0, 2, 127),
            DtRow("smallint", 5, 5, None, None, None, 1, 0, 2, 52),
            DtRow("tinyint", -6, 3, None, None, None, 1, 0, 2, 48),
            DtRow("bit", -7, 1, None, None, None, 1, 0, 2, 104),
            DtRow("decimal", 3, 38, None, None, Some("precision,scale"), 1, 0, 2, 106),
            DtRow("numeric", 2, 38, None, None, Some("precision,scale"), 1, 0, 2, 108),
            DtRow("money", 3, 19, Some("$"), None, None, 1, 0, 2, 60),
            DtRow("smallmoney", 3, 10, Some("$"), None, None, 1, 0, 2, 122),
            DtRow("float", 8, 53, None, None, None, 1, 0, 2, 62),
            DtRow("real", 7, 24, None, None, None, 1, 0, 2, 59),
            DtRow("varchar", 12, 8000, Some("'"), Some("'"), Some("max length"), 1, 0, 3, 167),
            DtRow("nvarchar", -9, 4000, Some("N'"), Some("'"), Some("max length"), 1, 0, 3, 231),
            DtRow("char", 1, 8000, Some("'"), Some("'"), Some("length"), 1, 0, 3, 175),
            DtRow("nchar", -8, 4000, Some("N'"), Some("'"), Some("length"), 1, 0, 3, 239),
            DtRow("text", -1, 2_147_483_647, Some("'"), Some("'"), None, 1, 0, 1, 35),
            DtRow("ntext", -10, 1_073_741_823, Some("N'"), Some("'"), None, 1, 0, 1, 99),
            DtRow("varbinary", -3, 8000, Some("0x"), None, Some("max length"), 1, 0, 2, 165),
            DtRow("binary", -2, 8000, Some("0x"), None, Some("length"), 1, 0, 2, 173),
            DtRow("image", -4, 2_147_483_647, Some("0x"), None, None, 1, 0, 0, 34),
            DtRow("date", 91, 10, Some("'"), Some("'"), None, 1, 0, 2, 40),
            DtRow("time", -154, 16, Some("'"), Some("'"), Some("scale"), 1, 0, 2, 41),
            DtRow("datetime", 93, 23, Some("'"), Some("'"), None, 1, 0, 2, 61),
            DtRow("datetime2", 93, 27, Some("'"), Some("'"), Some("scale"), 1, 0, 2, 42),
            DtRow("datetimeoffset", -155, 34, Some("'"), Some("'"), Some("scale"), 1, 0, 2, 43),
            DtRow("uniqueidentifier", -11, 36, Some("'"), Some("'"), None, 1, 0, 2, 36),
            DtRow("xml", -152, 2_147_483_647, Some("N'"), Some("'"), None, 1, 1, 0, 241),
        ];

        let mut rows = Vec::new();
        for d in catalog {
            if let Some(f) = filter_dt
                && i64::from(d.1) != f
            {
                continue;
            }
            let is_money = i16::from(d.0.contains("money"));
            rows.push(vec![
                SqlValue::String(d.0.into()),
                SqlValue::SmallInt(d.1),
                SqlValue::Int(d.2),
                d.3.map(|s| SqlValue::String(s.into())).unwrap_or(SqlValue::Null),
                d.4.map(|s| SqlValue::String(s.into())).unwrap_or(SqlValue::Null),
                d.5.map(|s| SqlValue::String(s.into())).unwrap_or(SqlValue::Null),
                SqlValue::SmallInt(d.6),
                SqlValue::SmallInt(d.7),
                SqlValue::SmallInt(d.8),
                SqlValue::SmallInt(0),
                SqlValue::SmallInt(is_money),
                SqlValue::SmallInt(i16::from(matches!(d.0, "int" | "bigint" | "smallint" | "tinyint"))),
                SqlValue::String(d.0.into()),
                SqlValue::SmallInt(0),
                SqlValue::SmallInt(if matches!(d.0, "decimal" | "numeric") { 38 } else { 0 }),
                SqlValue::SmallInt(d.1),
                SqlValue::Null,
                SqlValue::Int(10),
                SqlValue::Null,
                SqlValue::SmallInt(d.9),
            ]);
        }

        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("TYPE_NAME", SqlType::NVarChar(Some(128)), false),
                col("DATA_TYPE", SqlType::SmallInt, false),
                col("PRECISION", SqlType::Int, true),
                col("LITERAL_PREFIX", SqlType::VarChar(Some(32)), true),
                col("LITERAL_SUFFIX", SqlType::VarChar(Some(32)), true),
                col("CREATE_PARAMS", SqlType::VarChar(Some(32)), true),
                col("NULLABLE", SqlType::SmallInt, true),
                col("CASE_SENSITIVE", SqlType::SmallInt, true),
                col("SEARCHABLE", SqlType::SmallInt, true),
                col("UNSIGNED_ATTRIBUTE", SqlType::SmallInt, true),
                col("MONEY", SqlType::SmallInt, true),
                col("AUTO_INCREMENT", SqlType::SmallInt, true),
                col("LOCAL_TYPE_NAME", SqlType::NVarChar(Some(128)), true),
                col("MINIMUM_SCALE", SqlType::SmallInt, true),
                col("MAXIMUM_SCALE", SqlType::SmallInt, true),
                col("SQL_DATA_TYPE", SqlType::SmallInt, false),
                col("SQL_DATETIME_SUB", SqlType::SmallInt, true),
                col("NUM_PREC_RADIX", SqlType::Int, true),
                col("INTERVAL_PRECISION", SqlType::SmallInt, true),
                col("USERTYPE", SqlType::SmallInt, true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_server_info(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let attr_filter = find_param(params, "attribute_id", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .filter(|&id| id != 0);
        let ver_str = self.instance.sql_version().product_version().to_string();
        let attrs: Vec<(i32, &str, String)> = vec![
            (1, "DBMS_NAME", "Microsoft SQL Server".into()),
            (2, "DBMS_VER", format!("Microsoft SQL Server 2022 - {ver_str}")),
            (10, "OWNER_TERM", "owner".into()),
            (11, "QUALIFIER_TERM", "database".into()),
            (12, "IDENTIFIER_CASE", "MIXED".into()),
            (13, "TX_ISOLATION", "2".into()),
            (14, "COLLATION_SEQ", "charset=iso_1 sort_order=nocase_iso charset_num=1 sort_order_num=52".into()),
            (16, "IDENTIFIER_QUOTE_CHAR", "\"".into()),
            (17, "MULTI_RESULT_SETS", "Y".into()),
            (18, "ACCESSIBLE_TABLES", "Y".into()),
            (19, "USER_FUNCTIONS", "Y".into()),
            (20, "ORDER_BY_EXPRESSIONS", "Y".into()),
            (22, "NUMERIC_FUNCTIONS", "ABS,ACOS,ASIN,ATAN,ATAN2,CEILING,COS,COT,DEGREES,EXP,FLOOR,LOG,LOG10,MOD,PI,POWER,RADIANS,RAND,ROUND,SIGN,SIN,SQRT,TAN".into()),
            (500, "SYS_SPROC_VERSION", ver_str),
        ];
        let mut rows = Vec::new();
        for (id, name, val) in attrs {
            if let Some(f) = attr_filter
                && i64::from(id) != f
            {
                continue;
            }
            rows.push(vec![
                SqlValue::Int(id),
                SqlValue::String(name.into()),
                SqlValue::String(val),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("attribute_id", SqlType::Int, false),
                col("attribute_name", SqlType::VarChar(Some(60)), false),
                col("attribute_value", SqlType::VarChar(Some(255)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_statistics(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tbl_raw = s_opt(find_param(params, "table_name", 0))
            .ok_or_else(|| SqlError::syntax("sp_statistics requires @table_name.", 1))?;
        let owner = s_opt(find_param(params, "table_owner", 1)).unwrap_or_else(|| "dbo".into());
        let index_pat = s_opt(find_param(params, "index_name", 3));
        let is_unique_only = s_opt(find_param(params, "is_unique", 4))
            .map(|s| s.eq_ignore_ascii_case("Y"))
            .unwrap_or(false);
        let db = self.current_db();
        let mut rows = Vec::new();
        if let Some(tm) = find_table(&self.conn, &owner, &tbl_raw)? {
            let card: i64 = self
                .conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM \"{}\"", tm.physical_name.replace('"', "\"\"")),
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            if !is_unique_only && index_pat.is_none() {
                rows.push(vec![
                    SqlValue::String(db.clone()),
                    SqlValue::String(tm.schema_name.clone()),
                    SqlValue::String(tm.table_name.clone()),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::SmallInt(0),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Int(card as i32),
                    SqlValue::Int(1),
                    SqlValue::Null,
                ]);
            }
            let mut st = self
                .conn
                .prepare(
                    r#"
                    SELECT i.name, i.is_unique, i.is_primary_key, CASE WHEN i.is_primary_key != 0 THEN 1 ELSE 2 END, ic.key_ordinal, c.name, ic.is_descending_key, i.filter_definition
                    FROM __sys_indexes i
                    JOIN __sys_index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
                    JOIN __sys_columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
                    WHERE i.object_id = ?1 AND ic.is_included_column = 0
                    ORDER BY i.index_id, ic.key_ordinal
                    "#,
                )
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut it = st.query(params![tm.object_id]).map_err(|e| self.map_sqlite_err(e))?;
            while let Some(r) = it.next().map_err(|e| self.map_sqlite_err(e))? {
                let iname: String = r.get(0).map_err(|e| self.map_sqlite_err(e))?;
                let is_uniq: i32 = r.get(1).map_err(|e| self.map_sqlite_err(e))?;
                let _is_pk: i32 = r.get(2).map_err(|e| self.map_sqlite_err(e))?;
                let idx_type: i32 = r.get(3).map_err(|e| self.map_sqlite_err(e))?;
                let seq: i32 = r.get(4).map_err(|e| self.map_sqlite_err(e))?;
                let cname: String = r.get(5).map_err(|e| self.map_sqlite_err(e))?;
                let is_desc: i32 = r.get(6).map_err(|e| self.map_sqlite_err(e))?;
                let filter_def: Option<String> = r.get(7).map_err(|e| self.map_sqlite_err(e))?;
                if is_unique_only && is_uniq == 0 {
                    continue;
                }
                if let Some(pat) = &index_pat
                    && !sql_like_match(pat, &iname)
                {
                    continue;
                }
                let stat_type = if idx_type == 1 { 1i16 } else { 3i16 };
                rows.push(vec![
                    SqlValue::String(db.clone()),
                    SqlValue::String(tm.schema_name.clone()),
                    SqlValue::String(tm.table_name.clone()),
                    SqlValue::SmallInt(if is_uniq != 0 { 0 } else { 1 }),
                    SqlValue::String(tm.table_name.clone()),
                    SqlValue::String(iname),
                    SqlValue::SmallInt(stat_type),
                    SqlValue::SmallInt(seq as i16),
                    SqlValue::String(cname),
                    SqlValue::String(if is_desc != 0 { "D" } else { "A" }.into()),
                    SqlValue::Int(card as i32),
                    SqlValue::Int(1),
                    filter_def.map(SqlValue::String).unwrap_or(SqlValue::Null),
                ]);
            }
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("TABLE_QUALIFIER", SqlType::NVarChar(Some(128)), true),
                col("TABLE_OWNER", SqlType::NVarChar(Some(128)), true),
                col("TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                col("NON_UNIQUE", SqlType::SmallInt, true),
                col("INDEX_QUALIFIER", SqlType::NVarChar(Some(128)), true),
                col("INDEX_NAME", SqlType::NVarChar(Some(128)), true),
                col("TYPE", SqlType::SmallInt, false),
                col("SEQ_IN_INDEX", SqlType::SmallInt, true),
                col("COLUMN_NAME", SqlType::NVarChar(Some(128)), true),
                col("COLLATION", SqlType::Char(1), true),
                col("CARDINALITY", SqlType::Int, true),
                col("PAGES", SqlType::Int, true),
                col("FILTER_CONDITION", SqlType::VarChar(Some(128)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_special_columns(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tbl_raw = s_opt(find_param(params, "table_name", 0))
            .ok_or_else(|| SqlError::syntax("sp_special_columns requires @table_name.", 1))?;
        let owner = s_opt(find_param(params, "table_owner", 1)).unwrap_or_else(|| "dbo".into());
        let mut rows = Vec::new();
        if let Some(tm) = find_table(&self.conn, &owner, &tbl_raw)? {
            let mut st = self
                .conn
                .prepare(
                    r#"
                    SELECT c.name, c.system_type_id, tp.name, c.max_length, c.precision, c.scale
                    FROM __sys_columns c
                    LEFT JOIN __sys_types tp ON tp.system_type_id = c.system_type_id AND tp.user_type_id = c.system_type_id
                    WHERE c.object_id = ?1 AND c.is_primary_key = 1
                    ORDER BY c.column_id
                    "#,
                )
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut it = st.query(params![tm.object_id]).map_err(|e| self.map_sqlite_err(e))?;
            while let Some(r) = it.next().map_err(|e| self.map_sqlite_err(e))? {
                let cname: String = r.get(0).map_err(|e| self.map_sqlite_err(e))?;
                let sid: i32 = r.get(1).map_err(|e| self.map_sqlite_err(e))?;
                let tname: Option<String> = r.get(2).map_err(|e| self.map_sqlite_err(e))?;
                let max_len: i32 = r.get(3).map_err(|e| self.map_sqlite_err(e))?;
                let prec: i32 = r.get(4).map_err(|e| self.map_sqlite_err(e))?;
                let scale: i32 = r.get(5).map_err(|e| self.map_sqlite_err(e))?;
                rows.push(vec![
                    SqlValue::SmallInt(1),
                    SqlValue::String(cname),
                    SqlValue::SmallInt(odbc_data_type(sid)),
                    SqlValue::String(tname.unwrap_or_else(|| "int".into())),
                    SqlValue::Int(if prec > 0 { prec } else { max_len }),
                    SqlValue::Int(max_len),
                    SqlValue::SmallInt(scale as i16),
                    SqlValue::SmallInt(1),
                ]);
            }
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("SCOPE", SqlType::SmallInt, true),
                col("COLUMN_NAME", SqlType::NVarChar(Some(128)), false),
                col("DATA_TYPE", SqlType::SmallInt, false),
                col("TYPE_NAME", SqlType::NVarChar(Some(128)), false),
                col("PRECISION", SqlType::Int, true),
                col("LENGTH", SqlType::Int, true),
                col("SCALE", SqlType::SmallInt, true),
                col("PSEUDO_COLUMN", SqlType::SmallInt, true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_stored_procedures(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let name_pat = s_opt(find_param(params, "sp_name", 0));
        let owner_pat = s_opt(find_param(params, "sp_owner", 1));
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
        let mut rows = Vec::new();
        while let Some(r) = it.next().map_err(|e| self.map_sqlite_err(e))? {
            let owner: String = r.get(0).map_err(|e| self.map_sqlite_err(e))?;
            let pname: String = r.get(1).map_err(|e| self.map_sqlite_err(e))?;
            let _oid: i64 = r.get(2).map_err(|e| self.map_sqlite_err(e))?;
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
            rows.push(vec![
                SqlValue::String(db.clone()),
                SqlValue::String(owner),
                SqlValue::String(format!("{pname};1")),
                SqlValue::Int(-1),
                SqlValue::Int(-1),
                SqlValue::Int(-1),
                SqlValue::Null,
                SqlValue::SmallInt(1),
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
            .map(|(_, name, _, _)| {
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
                .filter(|(_, n, _, _)| n.eq_ignore_ascii_case(fname))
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
            .map(|(id, name, cdate, compat)| {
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
                .filter(|r| r[0].to_display_string().eq_ignore_ascii_case(fname))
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
            .ok_or_else(|| SqlError::syntax("sp_helpindex requires @objname.", 1))?;
        let clean = obj_raw.replace(['[', ']'], "");
        let (schema_opt, tname) = split_two_part_name(&clean);
        let schema = schema_opt.unwrap_or("dbo");
        let tm = find_table(&self.conn, schema, tname)?
            .ok_or_else(|| SqlError::invalid_object(&obj_raw))?;
        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT i.index_id, i.name,
                       CASE WHEN i.index_id = 1 THEN 'CLUSTERED' ELSE 'NONCLUSTERED' END AS type_desc,
                       i.is_unique, i.is_primary_key
                FROM __sys_indexes i
                WHERE i.object_id = ?1
                ORDER BY i.index_id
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
            if uniq != 0 {
                desc_parts.push("unique".into());
            }
            if pk != 0 {
                desc_parts.push("primary key".into());
            }
            desc_parts.push("located on PRIMARY".into());
            rows.push(vec![
                SqlValue::String(iname),
                SqlValue::String(desc_parts.join(", ")),
                SqlValue::String(keys.join(", ")),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("index_name", SqlType::NVarChar(Some(128)), false),
                col("index_description", SqlType::VarChar(Some(210)), true),
                col("index_keys", SqlType::NVarChar(Some(2078)), true),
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
            .ok_or_else(|| SqlError::syntax("sp_helpconstraint requires @objname.", 1))?;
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
            "SELECT index_id, name, is_primary_key, is_unique FROM __sys_indexes WHERE object_id = ?1 AND (is_primary_key = 1 OR is_unique = 1)",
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
            "SELECT name, definition, is_disabled FROM __sys_check_constraints WHERE parent_object_id = ?1",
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
            .ok_or_else(|| SqlError::syntax("sp_refreshsqlmodule requires @name.", 1))?;
        let clean = name.replace(['[', ']'], "");
        let (schema_opt, mname) = split_two_part_name(&clean);
        let schema = schema_opt.unwrap_or("dbo");
        if find_module(&self.conn, schema, mname, None)?.is_none() {
            return Err(SqlError::invalid_object(&name));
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
                && !rname.eq_ignore_ascii_case(flt)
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
                && !rname.eq_ignore_ascii_case(flt)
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
                && !uname.eq_ignore_ascii_case(flt)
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
            outputs.push(ExecOutput::Message(format!(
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
                    n.to_ascii_lowercase().contains(&pat.to_ascii_lowercase())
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
            .ok_or_else(|| SqlError::syntax("sp_tableoption requires @TableNamePattern.", 1))?;
        let _opt_name = s_opt(find_param(params, "OptionName", 1))
            .ok_or_else(|| SqlError::syntax("sp_tableoption requires @OptionName.", 1))?;
        let _opt_val = s_opt(find_param(params, "OptionValue", 2))
            .ok_or_else(|| SqlError::syntax("sp_tableoption requires @OptionValue.", 1))?;
        let clean = tname_raw.replace(['[', ']'], "");
        let (schema_opt, tname) = split_two_part_name(&clean);
        let schema = schema_opt.unwrap_or("dbo");
        if find_table(&self.conn, schema, tname)?.is_none() {
            return Err(SqlError::invalid_object(&tname_raw));
        }
        Ok(())
    }
}

fn odbc_data_type(sys_id: i32) -> i16 {
    match sys_id {
        56 => 4,          // int -> SQL_INTEGER
        127 => -5,        // bigint -> SQL_BIGINT
        52 => 5,          // smallint -> SQL_SMALLINT
        48 => -6,         // tinyint -> SQL_TINYINT
        104 => -7,        // bit -> SQL_BIT
        59 => 7,          // real -> SQL_REAL
        62 => 8,          // float -> SQL_DOUBLE
        106 | 108 => 3,   // decimal/numeric -> SQL_DECIMAL
        60 | 122 => 3,    // money -> SQL_DECIMAL
        231 => -9,        // nvarchar -> SQL_WVARCHAR
        239 => -8,        // nchar -> SQL_WCHAR
        167 => 12,        // varchar -> SQL_VARCHAR
        175 => 1,         // char -> SQL_CHAR
        165 | 173 => -2,  // binary -> SQL_BINARY
        36 => -11,        // uniqueidentifier
        40 => 91,         // date
        41 => -154,       // time
        42 | 61 => 93,    // datetime/datetime2
        43 => -155,       // datetimeoffset
        _ => -9,
    }
}
