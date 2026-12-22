use super::*;

impl Session {
    pub(crate) fn run_sp_msforeachtable(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let cmd1 = s_opt(find_param(params, "command1", 0))
            .ok_or_else(|| SqlError::invalid_syntax("sp_MSforeachtable requires @command1."))?;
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
            .ok_or_else(|| SqlError::invalid_syntax("sp_MSforeachdb requires @command1."))?;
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
            .ok_or_else(|| SqlError::invalid_syntax("sp_changedbowner requires @loginame."))?;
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
            .ok_or_else(|| SqlError::invalid_syntax("sp_renamedb requires @dbname."))?;
        let new_name = s_opt(find_param(params, "newname", 1))
            .ok_or_else(|| SqlError::invalid_syntax("sp_renamedb requires @newname."))?;
        let cur = self.current_db();
        if cur.eq_ignore_ascii_case(&old_name) {
            let _ = self.execute_batch("USE [master]")?;
        }
        self.instance.rename_database(&old_name, &new_name)?;
        let _ = self.instance.sync_connection_db_cache(&self.conn);
        self.invalidate_db_schema();
        outputs.push(ExecOutput::message(format!(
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
            .ok_or_else(|| SqlError::invalid_syntax("sp_serveroption requires @server."))?;
        let opt = s_opt(find_param(params, "optname", 1))
            .ok_or_else(|| SqlError::invalid_syntax("sp_serveroption requires @optname."))?;
        let val_s = s_opt(find_param(params, "optvalue", 2))
            .ok_or_else(|| SqlError::invalid_syntax("sp_serveroption requires @optvalue."))?;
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
            .ok_or_else(|| SqlError::invalid_syntax("sp_droplinkedsrvlogin requires @rmtsrvname."))?;
        self.instance.drop_linked_server_login(&srv)?;
        let _ = self.instance.sync_connection_servers_cache(&self.conn);
        Ok(())
    }

    pub(crate) fn run_sp_testlinkedserver(
        &mut self,
        params: &[RpcParam],
    ) -> Result<(), SqlError> {
        let srv = s_opt(find_param(params, "servername", 0))
            .ok_or_else(|| SqlError::invalid_syntax("sp_testlinkedserver requires @servername."))?;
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
            .ok_or_else(|| SqlError::invalid_syntax("sp_setapprole requires @rolename."))?;
        let password = s_opt(find_param(params, "password", 1))
            .ok_or_else(|| SqlError::invalid_syntax("sp_setapprole requires @password."))?;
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
                SELECT s.name, t.name, c.name, c.column_id, c.default_definition, c.is_nullable,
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

