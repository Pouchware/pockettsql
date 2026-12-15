use std::sync::Arc;

use pockettsql_binder::bind_select;
use pockettsql_catalog::{
    SessionRuntimeInfo, drop_extended_property, find_module, find_table,
    upsert_extended_property,
};
use pockettsql_parser::{Stmt, parse_batch};
use pockettsql_types::{ColumnMeta, ExecOutput, ResultSet, SqlError, SqlType, SqlValue};
use parking_lot::RwLock;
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
            && !q.eq_ignore_ascii_case(&db)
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
                    pname.eq_ignore_ascii_case(pat)
                };
                if !ok {
                    continue;
                }
            }
            if let Some(opat) = &owner_pat {
                let ok = if use_pattern {
                    sql_like_match(opat, &owner)
                } else {
                    owner.eq_ignore_ascii_case(opat)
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

    fn open_master_conn(&self) -> Result<rusqlite::Connection, SqlError> {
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
            outputs.push(ExecOutput::Message(format!(
                "Updating [{sch}].[{tbl}]\n    Statistics for table '[{sch}].[{tbl}]' have been updated."
            )));
        }
        outputs.push(ExecOutput::Message(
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
        outputs.push(ExecOutput::Message(format!(
            "Number of statistics created: {created}."
        )));
        Ok(())
    }

    pub(crate) fn run_sp_msforeachtable(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let cmd1 = s_opt(find_param(params, "command1", 0))
            .ok_or_else(|| SqlError::syntax("sp_MSforeachtable requires @command1.", 1))?;
        let replace_char = s_opt(find_param(params, "replacechar", 1))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "?".to_string());
        let cmd2 = s_opt(find_param(params, "command2", 2));
        let cmd3 = s_opt(find_param(params, "command3", 3));
        let whereand = s_opt(find_param(params, "whereand", 4));
        let precommand = s_opt(find_param(params, "precommand", 5));
        let postcommand = s_opt(find_param(params, "postcommand", 6));

        if let Some(pre) = precommand {
            let pre_out = self.execute_batch(&pre)?;
            outputs.extend(pre_out);
        }

        let mut sql = String::from(
            "SELECT '[' + s.name + '].[' + o.name + ']' AS qname FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE o.type = 'U'",
        );
        if let Some(wa) = whereand {
            sql.push(' ');
            sql.push_str(&wa);
        }
        sql.push_str(" ORDER BY s.name, o.name");
        let list_out = self.execute_batch(&sql)?;
        let mut tables: Vec<String> = Vec::new();
        for item in list_out {
            if let ExecOutput::ResultSet(rs) = item {
                for r in rs.rows {
                    if let Some(v) = r.first() {
                        tables.push(v.to_display_string());
                    }
                }
            }
        }

        for qname in tables {
            let expanded1 = cmd1.replace(&replace_char, &qname);
            outputs.extend(self.execute_batch(&expanded1)?);
            if let Some(c2) = &cmd2 {
                let expanded2 = c2.replace(&replace_char, &qname);
                outputs.extend(self.execute_batch(&expanded2)?);
            }
            if let Some(c3) = &cmd3 {
                let expanded3 = c3.replace(&replace_char, &qname);
                outputs.extend(self.execute_batch(&expanded3)?);
            }
        }

        if let Some(post) = postcommand {
            let post_out = self.execute_batch(&post)?;
            outputs.extend(post_out);
        }
        Ok(())
    }

    pub(crate) fn run_sp_msforeachdb(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let cmd1 = s_opt(find_param(params, "command1", 0))
            .ok_or_else(|| SqlError::syntax("sp_MSforeachdb requires @command1.", 1))?;
        let replace_char = s_opt(find_param(params, "replacechar", 1))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "?".to_string());
        let cmd2 = s_opt(find_param(params, "command2", 2));
        let cmd3 = s_opt(find_param(params, "command3", 3));
        let precommand = s_opt(find_param(params, "precommand", 4));
        let postcommand = s_opt(find_param(params, "postcommand", 5));

        if let Some(pre) = precommand {
            outputs.extend(self.execute_batch(&pre)?);
        }

        let mconn = self.open_master_conn()?;
        let mut stmt = mconn
            .prepare("SELECT name FROM __master_databases ORDER BY database_id")
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let dbs: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .map_err(|e| SqlError::internal(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        drop(stmt);
        drop(mconn);

        let orig_db = self.current_db();
        for dbname in dbs {
            let expanded1 = cmd1.replace(&replace_char, &dbname);
            outputs.extend(self.execute_batch(&expanded1)?);
            if let Some(c2) = &cmd2 {
                let expanded2 = c2.replace(&replace_char, &dbname);
                outputs.extend(self.execute_batch(&expanded2)?);
            }
            if let Some(c3) = &cmd3 {
                let expanded3 = c3.replace(&replace_char, &dbname);
                outputs.extend(self.execute_batch(&expanded3)?);
            }
        }
        if !self.current_db().eq_ignore_ascii_case(&orig_db) {
            let _ = self.execute_batch(&format!("USE [{}]", orig_db.replace(']', "]]")));
        }

        if let Some(post) = postcommand {
            outputs.extend(self.execute_batch(&post)?);
        }
        Ok(())
    }

    pub(crate) fn run_sp_changedbowner(
        &mut self,
        params: &[RpcParam],
    ) -> Result<(), SqlError> {
        let login = s_opt(find_param(params, "loginame", 0))
            .ok_or_else(|| SqlError::syntax("sp_changedbowner requires @loginame.", 1))?;
        if !self.is_current_principal_sysadmin() {
            return Err(SqlError::new(
                15247,
                16,
                1,
                "User does not have permission to perform this action.",
            ));
        }
        let login_exists = self
            .instance
            .list_logins_detailed()
            .into_iter()
            .any(|(_, n, _, _, _)| n.eq_ignore_ascii_case(&login));
        if !login_exists {
            return Err(SqlError::new(
                15007,
                16,
                1,
                format!("'{login}' is not a valid login or you do not have permission."),
            ));
        }
        let db = self.current_db();
        self.instance.set_database_owner(&db, &login)?;
        self.invalidate_db_schema();
        Ok(())
    }

    pub(crate) fn run_sp_renamedb(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if !self.is_current_principal_sysadmin() {
            return Err(SqlError::new(
                15247,
                16,
                1,
                "User does not have permission to perform this action.",
            ));
        }
        let old_name = s_opt(find_param(params, "dbname", 0))
            .ok_or_else(|| SqlError::syntax("sp_renamedb requires @dbname.", 1))?;
        let new_name = s_opt(find_param(params, "newname", 1))
            .ok_or_else(|| SqlError::syntax("sp_renamedb requires @newname.", 1))?;
        let cur = self.current_db();
        if cur.eq_ignore_ascii_case(&old_name) {
            let _ = self.execute_batch("USE [master]")?;
        }
        self.instance.rename_database(&old_name, &new_name)?;
        let _ = self.instance.sync_connection_db_cache(&self.conn);
        self.invalidate_db_schema();
        outputs.push(ExecOutput::Message(format!(
            "The database name '{new_name}' has been set."
        )));
        Ok(())
    }

    pub(crate) fn run_sp_helpdbfixedrole(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let filter = s_opt(find_param(params, "dbfixedrole", 0));
        let roles: &[(&str, &str)] = &[
            ("db_owner", "Can perform all configuration and maintenance activities on the database, and can also drop the database."),
            ("db_accessadmin", "Can add or remove access to the database for Windows logins, Windows groups, and SQL Server logins."),
            ("db_securityadmin", "Can modify role membership and manage permissions."),
            ("db_ddladmin", "Can run any Data Definition Language (DDL) command in a database."),
            ("db_backupoperator", "Can back up the database."),
            ("db_datareader", "Can read all data from all user tables."),
            ("db_datawriter", "Can add, delete, or change data in all user tables."),
            ("db_denydatareader", "Cannot read any data in the user tables within a database."),
            ("db_denydatawriter", "Cannot add, modify, or delete any data in the user tables within a database."),
        ];
        let rows = roles
            .iter()
            .filter(|(r, _)| match &filter {
                Some(f) => sql_like_match(f, r),
                None => true,
            })
            .map(|(r, d)| {
                vec![
                    SqlValue::String((*r).to_string()),
                    SqlValue::String((*d).to_string()),
                ]
            })
            .collect();
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("DbFixedRole", SqlType::NVarChar(Some(128)), false),
                col("Description", SqlType::NVarChar(Some(255)), false),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_helplogins(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let pat = s_opt(find_param(params, "LoginNamePattern", 0));
        let filtered: Vec<(String, String, Vec<u8>)> = self
            .instance
            .list_logins_detailed()
            .into_iter()
            .filter(|(_, n, _, _, _)| match &pat {
                Some(p) => sql_like_match(p, n),
                None => true,
            })
            .map(|(_, n, defdb, _, sid)| (n, defdb, sid))
            .collect();

        let rows1: Vec<Vec<SqlValue>> = filtered
            .iter()
            .map(|(n, defdb, sid)| {
                vec![
                    SqlValue::String(n.clone()),
                    SqlValue::Binary(sid.clone()),
                    SqlValue::String(defdb.clone()),
                    SqlValue::String("us_english".to_string()),
                    SqlValue::String("yes".to_string()),
                    SqlValue::String("no".to_string()),
                ]
            })
            .collect();
        let rows2: Vec<Vec<SqlValue>> = filtered
            .iter()
            .map(|(n, defdb, _)| {
                let uname = if n.eq_ignore_ascii_case("sa") {
                    "dbo".to_string()
                } else {
                    n.clone()
                };
                vec![
                    SqlValue::String(n.clone()),
                    SqlValue::String(defdb.clone()),
                    SqlValue::String(uname),
                    SqlValue::String("User".to_string()),
                ]
            })
            .collect();

        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("LoginName", SqlType::NVarChar(Some(128)), false),
                col("SID", SqlType::VarBinary(Some(85)), true),
                col("DefDBName", SqlType::NVarChar(Some(128)), true),
                col("DefLangName", SqlType::NVarChar(Some(128)), true),
                col("AUser", SqlType::Char(5), true),
                col("ARemote", SqlType::Char(7), true),
            ],
            rows: rows1,
        }));
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("LoginName", SqlType::NVarChar(Some(128)), false),
                col("DBName", SqlType::NVarChar(Some(128)), false),
                col("UserName", SqlType::NVarChar(Some(128)), false),
                col("UserOrAlias", SqlType::Char(8), false),
            ],
            rows: rows2,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_helpsrvrolemember(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let filter = s_opt(find_param(params, "srvrolename", 0));
        let mconn = self.open_master_conn()?;
        let mut stmt = mconn
            .prepare(
                "SELECT r.name, m.member_name FROM __master_server_role_members m JOIN __master_server_roles r ON r.principal_id = m.role_principal_id ORDER BY r.principal_id, m.member_name",
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let pairs: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| SqlError::internal(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        drop(stmt);
        drop(mconn);

        let rows: Vec<Vec<SqlValue>> = pairs
            .into_iter()
            .filter(|(r, _)| match &filter {
                Some(f) => r.eq_ignore_ascii_case(f),
                None => true,
            })
            .enumerate()
            .map(|(idx, (r, m))| {
                let sid = vec![0x01, 0x05, 0, 0, 0, 0, 0, 5, (idx as u8).wrapping_add(1)];
                vec![
                    SqlValue::String(r),
                    SqlValue::String(m),
                    SqlValue::Binary(sid),
                ]
            })
            .collect();
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("ServerRole", SqlType::NVarChar(Some(128)), false),
                col("MemberName", SqlType::NVarChar(Some(128)), false),
                col("MemberSID", SqlType::VarBinary(Some(85)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_linkedservers(
        &mut self,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let mconn = self.open_master_conn()?;
        let mut stmt = mconn
            .prepare(
                "SELECT name, provider, product, data_source, catalog FROM __master_linked_servers ORDER BY server_id",
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let rows: Vec<Vec<SqlValue>> = stmt
            .query_map([], |r| {
                Ok(vec![
                    SqlValue::String(r.get::<_, String>(0)?),
                    SqlValue::String(r.get::<_, String>(1)?),
                    SqlValue::String(r.get::<_, String>(2)?),
                    SqlValue::String(r.get::<_, String>(3)?),
                    SqlValue::Null,
                    SqlValue::Null,
                    r.get::<_, Option<String>>(4)?
                        .map(SqlValue::String)
                        .unwrap_or(SqlValue::Null),
                ])
            })
            .map_err(|e| SqlError::internal(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("SRV_NAME", SqlType::NVarChar(Some(128)), false),
                col("SRV_PROVIDERNAME", SqlType::NVarChar(Some(128)), false),
                col("SRV_PRODUCT", SqlType::NVarChar(Some(128)), false),
                col("SRV_DATASOURCE", SqlType::NVarChar(Some(4000)), false),
                col("SRV_LOCATION", SqlType::NVarChar(Some(4000)), true),
                col("SRV_PROVIDERSTRING", SqlType::NVarChar(Some(4000)), true),
                col("SRV_CAT", SqlType::NVarChar(Some(128)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_helpserver(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let filter = s_opt(find_param(params, "server", 0));
        let mconn = self.open_master_conn()?;
        let mut stmt = mconn
            .prepare(
                "SELECT server_id, name, data_source, COALESCE(options_json, '{}') FROM __master_linked_servers ORDER BY server_id",
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let list: Vec<(i32, String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(|e| SqlError::internal(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut rows: Vec<Vec<SqlValue>> = Vec::new();
        for (sid, name, ds, opts_json) in list {
            if let Some(f) = &filter
                && !name.eq_ignore_ascii_case(f)
            {
                continue;
            }
            let mut flags: Vec<String> = vec!["data access".to_string(), "use remote collation".to_string()];
            if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(&opts_json) {
                for (k, v) in map {
                    if v == serde_json::Value::Bool(true) && !flags.contains(&k) {
                        flags.push(k);
                    } else if v == serde_json::Value::Bool(false) {
                        flags.retain(|x| !x.eq_ignore_ascii_case(&k));
                    }
                }
            }
            rows.push(vec![
                SqlValue::String(name),
                SqlValue::String(ds),
                SqlValue::String(flags.join(",")),
                SqlValue::Int(sid),
                SqlValue::Null,
                SqlValue::Int(0),
                SqlValue::Int(0),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("name", SqlType::NVarChar(Some(128)), false),
                col("network_name", SqlType::NVarChar(Some(256)), true),
                col("status", SqlType::NVarChar(Some(256)), true),
                col("id", SqlType::Int, false),
                col("collation_name", SqlType::NVarChar(Some(128)), true),
                col("connect_timeout", SqlType::Int, false),
                col("query_timeout", SqlType::Int, false),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_serveroption(
        &mut self,
        params: &[RpcParam],
    ) -> Result<(), SqlError> {
        let srv = s_opt(find_param(params, "server", 0))
            .ok_or_else(|| SqlError::syntax("sp_serveroption requires @server.", 1))?;
        let opt = s_opt(find_param(params, "optname", 1))
            .ok_or_else(|| SqlError::syntax("sp_serveroption requires @optname.", 1))?;
        let val_s = s_opt(find_param(params, "optvalue", 2))
            .ok_or_else(|| SqlError::syntax("sp_serveroption requires @optvalue.", 1))?;
        let opt_val = matches!(
            val_s.trim().to_ascii_lowercase().as_str(),
            "true" | "on" | "1" | "yes"
        );
        self.instance.set_linked_server_option(&srv, &opt, opt_val)?;
        let _ = self.instance.sync_connection_servers_cache(&self.conn);
        self.invalidate_db_schema();
        Ok(())
    }

    pub(crate) fn run_sp_helplinkedsrvlogin(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let filter_srv = s_opt(find_param(params, "rmtsrvname", 0));
        let filter_local = s_opt(find_param(params, "locallogin", 1));
        let mconn = self.open_master_conn()?;
        let mut stmt = mconn
            .prepare("SELECT name, rmt_user FROM __master_linked_servers ORDER BY server_id")
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let list: Vec<(String, Option<String>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| SqlError::internal(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut rows: Vec<Vec<SqlValue>> = Vec::new();
        for (srv, rmt_user) in list {
            if let Some(fs) = &filter_srv
                && !srv.eq_ignore_ascii_case(fs)
            {
                continue;
            }
            if let Some(fl) = &filter_local
                && !fl.eq_ignore_ascii_case("NULL")
            {
                continue;
            }
            rows.push(vec![
                SqlValue::String(srv),
                SqlValue::String("NULL".to_string()),
                SqlValue::SmallInt(if rmt_user.is_none() { 1 } else { 0 }),
                rmt_user.map(SqlValue::String).unwrap_or(SqlValue::Null),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("Linked Server", SqlType::NVarChar(Some(128)), false),
                col("Local Login", SqlType::NVarChar(Some(128)), true),
                col("Is Self Mapping", SqlType::SmallInt, false),
                col("Remote Login", SqlType::NVarChar(Some(128)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_droplinkedsrvlogin(
        &mut self,
        params: &[RpcParam],
    ) -> Result<(), SqlError> {
        let srv = s_opt(find_param(params, "rmtsrvname", 0))
            .ok_or_else(|| SqlError::syntax("sp_droplinkedsrvlogin requires @rmtsrvname.", 1))?;
        self.instance.drop_linked_server_login(&srv)?;
        let _ = self.instance.sync_connection_servers_cache(&self.conn);
        Ok(())
    }

    pub(crate) fn run_sp_testlinkedserver(
        &mut self,
        params: &[RpcParam],
    ) -> Result<(), SqlError> {
        let srv = s_opt(find_param(params, "servername", 0))
            .ok_or_else(|| SqlError::syntax("sp_testlinkedserver requires @servername.", 1))?;
        let mconn = self.open_master_conn()?;
        let row: Option<(String,)> = mconn
            .query_row(
                "SELECT data_source FROM __master_linked_servers WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![srv],
                |r| Ok((r.get(0)?,)),
            )
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let Some((ds,)) = row else {
            return Err(SqlError::new(
                7202,
                11,
                2,
                format!("Could not find server '{srv}' in sys.servers. Verify that the correct server name was specified. If necessary, execute the stored procedure sp_addlinkedserver to add the server to sys.servers."),
            ));
        };
        if ds.is_empty()
            || ds.eq_ignore_ascii_case("localhost")
            || ds.eq_ignore_ascii_case("127.0.0.1")
            || ds.eq_ignore_ascii_case("(local)")
            || self.instance.resolve_database_name(&ds)?.is_some()
        {
            return Ok(());
        }
        // Check if ds looks like an unreachable host:port (attempt quick TCP check with short timeout if host:port)
        if ds.contains(':') {
            use std::net::ToSocketAddrs;
            use std::time::Duration;
            if let Ok(mut addrs) = ds.to_socket_addrs()
                && let Some(addr) = addrs.next()
                && std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err()
            {
                return Err(SqlError::new(
                    10061,
                    16,
                    1,
                    format!("Named Pipes Provider: Could not open a connection to SQL Server '{srv}'."),
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn run_sp_setapprole(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let rolename = s_opt(find_param(params, "rolename", 0))
            .ok_or_else(|| SqlError::syntax("sp_setapprole requires @rolename.", 1))?;
        let password = s_opt(find_param(params, "password", 1))
            .ok_or_else(|| SqlError::syntax("sp_setapprole requires @password.", 1))?;
        crate::security::verify_application_role_password(&self.conn, &rolename, &password)?;

        let f_create_cookie = find_param(params, "fcreatecookie", 3)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(0)
            != 0;
        let cookie_bytes = if f_create_cookie {
            let mut buf = Vec::with_capacity(32);
            buf.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
            buf.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
            buf
        } else {
            Vec::new()
        };
        self.app_role_cookie = Some((rolename.clone(), cookie_bytes.clone()));
        self.user_stack.push(rolename);
        self.sync_runtime_user();

        if f_create_cookie {
            let out_param = params.iter().find(|p| p.is_output);
            let out_name = out_param
                .and_then(|p| p.name.clone())
                .unwrap_or_else(|| "@cookie".into());
            outputs.push(ExecOutput::ReturnValue {
                name: out_name,
                sql_type: SqlType::VarBinary(Some(8000)),
                value: SqlValue::Binary(cookie_bytes),
            });
        }
        Ok(())
    }

    pub(crate) fn run_sp_unsetapprole(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let provided = find_param(params, "cookie", 0).map(|p| match &p.value {
            SqlValue::Binary(b) => b.clone(),
            other => other.to_display_string().into_bytes(),
        });
        let Some((role_name, expected)) = self.app_role_cookie.as_ref() else {
            return Err(SqlError::new(
                15423,
                16,
                1,
                "Invalid cookie passed to sp_unsetapprole.",
            ));
        };
        if expected.is_empty() || provided.as_deref() != Some(expected.as_slice()) {
            return Err(SqlError::new(
                15423,
                16,
                1,
                "Invalid cookie passed to sp_unsetapprole.",
            ));
        }
        if let Some(pos) = self
            .user_stack
            .iter()
            .rposition(|u| u.eq_ignore_ascii_case(role_name))
        {
            self.user_stack.remove(pos);
        }
        self.app_role_cookie = None;
        self.sync_runtime_user();
        Ok(())
    }

    pub(crate) fn run_sp_datatype_info_100(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        self.run_sp_datatype_info(params, outputs)
    }

    pub(crate) fn run_sp_special_columns_100(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        self.run_sp_special_columns(params, outputs)
    }

    pub(crate) fn run_sp_statistics_100(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        self.run_sp_statistics(params, outputs)
    }

    pub(crate) fn run_sp_columns_managed(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let catalog_pat = s_opt(find_param(params, "Catalog", 0));
        let owner_pat = s_opt(find_param(params, "Owner", 1));
        let table_pat = s_opt(find_param(params, "Table", 2));
        let col_pat = s_opt(find_param(params, "Column", 3));
        let db = self.current_db();

        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT s.name, t.name, c.name, c.column_id, c.default_expr, c.is_nullable,
                       tp.name, c.max_length, c.precision, c.scale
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
            let col_id: i32 = r.get(3).map_err(|e| self.map_sqlite_err(e))?;
            let def_expr: Option<String> = r.get(4).map_err(|e| self.map_sqlite_err(e))?;
            let is_null: i32 = r.get(5).map_err(|e| self.map_sqlite_err(e))?;
            let tname: Option<String> = r.get(6).map_err(|e| self.map_sqlite_err(e))?;
            let max_len: i32 = r.get(7).map_err(|e| self.map_sqlite_err(e))?;
            let prec: i32 = r.get(8).map_err(|e| self.map_sqlite_err(e))?;
            let scale: i32 = r.get(9).map_err(|e| self.map_sqlite_err(e))?;

            if let Some(cp) = &catalog_pat
                && !sql_like_match(cp, &db)
            {
                continue;
            }
            if let Some(op) = &owner_pat
                && !sql_like_match(op, &owner)
            {
                continue;
            }
            if let Some(tp_pat) = &table_pat
                && !sql_like_match(tp_pat, &tbl)
            {
                continue;
            }
            if let Some(clp) = &col_pat
                && !sql_like_match(clp, &cname)
            {
                continue;
            }
            let dt = tname.unwrap_or_else(|| "nvarchar".into());
            let dt_low = dt.to_ascii_lowercase();
            let is_char = matches!(dt_low.as_str(), "char" | "varchar" | "nchar" | "nvarchar" | "text" | "ntext");
            let char_max = if is_char {
                Some(if dt_low.starts_with('n') && max_len > 0 { max_len / 2 } else { max_len })
            } else {
                None
            };
            let octet_len = if is_char { Some(max_len) } else { None };
            rows.push(vec![
                SqlValue::String(db.clone()),
                SqlValue::String(owner),
                SqlValue::String(tbl),
                SqlValue::String(cname),
                SqlValue::Int(col_id),
                def_expr.map(SqlValue::String).unwrap_or(SqlValue::Null),
                SqlValue::String(if is_null != 0 { "YES" } else { "NO" }.into()),
                SqlValue::String(dt),
                char_max.map(SqlValue::Int).unwrap_or(SqlValue::Null),
                octet_len.map(SqlValue::Int).unwrap_or(SqlValue::Null),
                if prec > 0 { SqlValue::TinyInt(prec as u8) } else { SqlValue::Null },
                if prec > 0 { SqlValue::SmallInt(10) } else { SqlValue::Null },
                if prec > 0 { SqlValue::Int(scale) } else { SqlValue::Null },
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::Null,
                if is_char { SqlValue::String("iso_1".into()) } else { SqlValue::Null },
                SqlValue::Null,
                SqlValue::Bit(false),
                SqlValue::Bit(false),
                SqlValue::Bit(false),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("TABLE_CATALOG", SqlType::NVarChar(Some(128)), true),
                col("TABLE_SCHEMA", SqlType::NVarChar(Some(128)), true),
                col("TABLE_NAME", SqlType::NVarChar(Some(128)), false),
                col("COLUMN_NAME", SqlType::NVarChar(Some(128)), false),
                col("ORDINAL_POSITION", SqlType::Int, false),
                col("COLUMN_DEFAULT", SqlType::NVarChar(Some(4000)), true),
                col("IS_NULLABLE", SqlType::VarChar(Some(3)), false),
                col("DATA_TYPE", SqlType::NVarChar(Some(128)), false),
                col("CHARACTER_MAXIMUM_LENGTH", SqlType::Int, true),
                col("CHARACTER_OCTET_LENGTH", SqlType::Int, true),
                col("NUMERIC_PRECISION", SqlType::TinyInt, true),
                col("NUMERIC_PRECISION_RADIX", SqlType::SmallInt, true),
                col("NUMERIC_SCALE", SqlType::Int, true),
                col("DATETIME_PRECISION", SqlType::SmallInt, true),
                col("CHARACTER_SET_CATALOG", SqlType::NVarChar(Some(128)), true),
                col("CHARACTER_SET_SCHEMA", SqlType::NVarChar(Some(128)), true),
                col("CHARACTER_SET_NAME", SqlType::NVarChar(Some(128)), true),
                col("COLLATION_CATALOG", SqlType::NVarChar(Some(128)), true),
                col("IS_SPARSE", SqlType::Bit, false),
                col("IS_COLUMN_SET", SqlType::Bit, false),
                col("IS_FILESTREAM", SqlType::Bit, false),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_procedure_params_100_managed(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let proc_pat = s_opt(find_param(params, "procedure_name", 0));
        let schema_pat = s_opt(find_param(params, "procedure_schema", 2));
        let param_pat = s_opt(find_param(params, "parameter_name", 3));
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
            if let Some(pp) = &proc_pat
                && !sql_like_match(pp, &pname)
            {
                continue;
            }
            if let Some(sp) = &schema_pat
                && !sql_like_match(sp, &owner)
            {
                continue;
            }
            procs.push(oid);
        }

        let mut rows = Vec::new();
        for oid in procs {
            let mut pst = self
                .conn
                .prepare(
                    r#"
                    SELECT p.name, p.system_type_id, tp.name, p.max_length, p.precision, p.scale, p.is_output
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
                let tname: String = pr.get::<_, Option<String>>(2).map_err(|e| self.map_sqlite_err(e))?.unwrap_or_else(|| "nvarchar".into());
                let max_len: i32 = pr.get(3).map_err(|e| self.map_sqlite_err(e))?;
                let prec: i32 = pr.get(4).map_err(|e| self.map_sqlite_err(e))?;
                let scale: i32 = pr.get(5).map_err(|e| self.map_sqlite_err(e))?;
                let is_out: i32 = pr.get(6).map_err(|e| self.map_sqlite_err(e))?;
                if let Some(pp) = &param_pat
                    && !sql_like_match(pp, &cname)
                {
                    continue;
                }
                let managed_dt: i16 = match tname.to_ascii_lowercase().as_str() {
                    "bigint" => 0,
                    "binary" => 1,
                    "bit" => 2,
                    "char" => 3,
                    "datetime" => 4,
                    "decimal" | "numeric" => 5,
                    "float" => 6,
                    "image" => 7,
                    "int" => 8,
                    "money" => 9,
                    "nchar" => 10,
                    "ntext" => 11,
                    "nvarchar" | "sysname" => 12,
                    "real" => 13,
                    "uniqueidentifier" => 14,
                    "smalldatetime" => 15,
                    "smallint" => 16,
                    "smallmoney" => 17,
                    "text" => 18,
                    "timestamp" | "rowversion" => 19,
                    "tinyint" => 20,
                    "varbinary" => 21,
                    "varchar" => 22,
                    "sql_variant" => 23,
                    "xml" => 25,
                    "date" => 31,
                    "time" => 32,
                    "datetime2" => 33,
                    "datetimeoffset" => 34,
                    _ => odbc_data_type(sid),
                };
                rows.push(vec![
                    SqlValue::String(cname),
                    SqlValue::SmallInt(if is_out != 0 { 2 } else { 1 }),
                    SqlValue::SmallInt(managed_dt),
                    SqlValue::Int(max_len),
                    if prec > 0 { SqlValue::SmallInt(prec as i16) } else { SqlValue::Null },
                    if scale > 0 { SqlValue::SmallInt(scale as i16) } else { SqlValue::Null },
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::String(tname),
                    SqlValue::Null,
                    SqlValue::Null,
                ]);
            }
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("PARAMETER_NAME", SqlType::NVarChar(Some(128)), true),
                col("PARAMETER_TYPE", SqlType::SmallInt, false),
                col("MANAGED_DATA_TYPE", SqlType::SmallInt, false),
                col("CHARACTER_MAXIMUM_LENGTH", SqlType::Int, true),
                col("NUMERIC_PRECISION", SqlType::SmallInt, true),
                col("NUMERIC_SCALE", SqlType::SmallInt, true),
                col("TYPE_CATALOG_NAME", SqlType::NVarChar(Some(128)), true),
                col("TYPE_SCHEMA_NAME", SqlType::NVarChar(Some(128)), true),
                col("TYPE_NAME", SqlType::NVarChar(Some(128)), true),
                col("XML_CATALOGNAME", SqlType::NVarChar(Some(128)), true),
                col("XML_SCHEMANAME", SqlType::NVarChar(Some(128)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_enum_oledb_providers(
        &mut self,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("Provider Name", SqlType::NVarChar(Some(255)), false),
                col("Parse Name", SqlType::NVarChar(Some(255)), false),
                col("Provider Description", SqlType::NVarChar(Some(255)), false),
            ],
            rows: vec![
                vec![
                    SqlValue::String("MSOLEDBSQL".into()),
                    SqlValue::String("{5A23DE84-1D7B-4A16-8DED-B29C09CB648D}".into()),
                    SqlValue::String("Microsoft OLE DB Driver for SQL Server".into()),
                ],
                vec![
                    SqlValue::String("SQLNCLI11".into()),
                    SqlValue::String("{397C2819-8272-4532-AD3A-FB5E43BEAA39}".into()),
                    SqlValue::String("SQL Server Native Client 11.0".into()),
                ],
            ],
        }));
        Ok(())
    }

    pub(crate) fn run_sp_oledb_ro_usrname(
        &mut self,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let user = self.current_user_name().to_string();
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("RO", SqlType::VarChar(Some(1)), false),
                col("", SqlType::NVarChar(Some(128)), false),
            ],
            rows: vec![vec![SqlValue::String("N".into()), SqlValue::String(user)]],
        }));
        Ok(())
    }

    pub(crate) fn run_xp_instance_regread(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let val_name = s_opt(find_param(params, "value_name", 2)).unwrap_or_default();
        let val = if val_name.eq_ignore_ascii_case("TimeZoneKeyName") {
            SqlValue::String("UTC".into())
        } else if val_name.eq_ignore_ascii_case("LoginMode") {
            SqlValue::Int(2)
        } else if val_name.eq_ignore_ascii_case("TcpPort") {
            SqlValue::String("1433".into())
        } else if val_name.eq_ignore_ascii_case("SQLDataRoot")
            || val_name.eq_ignore_ascii_case("DefaultData")
            || val_name.eq_ignore_ascii_case("DefaultLog")
        {
            SqlValue::String("/var/opt/mssql/data".into())
        } else {
            SqlValue::Null
        };
        if let Some(out_p) = params.iter().find(|p| p.is_output) {
            let ty = match &val {
                SqlValue::Int(_) => SqlType::Int,
                _ => SqlType::NVarChar(Some(512)),
            };
            outputs.push(ExecOutput::ReturnValue {
                name: out_p.name.clone().unwrap_or_else(|| "@value".into()),
                sql_type: ty,
                value: val,
            });
        } else {
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![
                    col("Value", SqlType::NVarChar(Some(128)), false),
                    col("Data", SqlType::NVarChar(Some(512)), true),
                ],
                rows: vec![vec![SqlValue::String(val_name), val]],
            }));
        }
        Ok(())
    }

    pub(crate) fn run_xp_qv(
        &mut self,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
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
