use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use chrono::{Datelike, Timelike, Utc};
use pockettsql_binder::{
    BindContext, ScopeColumn, lower_expr, sql_value_to_sqlite_param, sqlite_ident,
    sqlite_value_to_sql_value,
};
use pockettsql_catalog::{Instance, SessionRuntimeInfo, ensure_schema};
use pockettsql_parser::{Expr, ObjectName, SelectItem};
use pockettsql_types::{
    ColumnMeta, ExecOutput, ResultSet, SqlError, SqlType, SqlValue, format_guid_upper,
    parse_guid_str,
};
use parking_lot::{Mutex, RwLock};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

static ACTIVE_QUEUE_READERS: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();

struct QueueReaderGuard {
    key: String,
}

impl Drop for QueueReaderGuard {
    fn drop(&mut self) {
        if let Some(m) = ACTIVE_QUEUE_READERS.get() {
            let mut map = m.lock();
            if let Some(cnt) = map.get_mut(&self.key) {
                *cnt = cnt.saturating_sub(1);
                if *cnt == 0 {
                    map.remove(&self.key);
                }
            }
        }
    }
}

use crate::rpc::RpcParam;
use crate::session::{Session, find_param};

fn s_opt(p: Option<&RpcParam>) -> Option<String> {
    p.filter(|x| !x.value.is_null())
        .map(|x| x.value.to_display_string())
}

impl Session {
    pub(crate) fn exec_create_spatial_index(
        &mut self,
        name: &str,
        table: &ObjectName,
        column: &str,
    ) -> Result<(), SqlError> {
        let tm = self.resolve_user_table(table)?;
        let clean_col = column.replace(['"', '\''], "");
        let rtree_name = format!(
            "__rtree_{}_{}",
            tm.object_id,
            clean_col.to_ascii_lowercase()
        );
        let rtree_ident = sqlite_ident(&rtree_name);
        let phys_ident = sqlite_ident(&tm.physical_name);
        let col_ident = sqlite_ident(&clean_col);

        let sql = format!(
            r#"
            DROP TRIGGER IF EXISTS "{rtree_name}_ai";
            DROP TRIGGER IF EXISTS "{rtree_name}_ad";
            DROP TRIGGER IF EXISTS "{rtree_name}_au";
            DROP TABLE IF EXISTS {rtree_ident};
            CREATE VIRTUAL TABLE {rtree_ident} USING rtree(id, minX, maxX, minY, maxY);
            INSERT OR REPLACE INTO {rtree_ident} (id, minX, maxX, minY, maxY)
            SELECT rowid, tsql_geom_minx({col_ident}), tsql_geom_maxx({col_ident}),
                   tsql_geom_miny({col_ident}), tsql_geom_maxy({col_ident})
            FROM {phys_ident};
            CREATE TRIGGER "{rtree_name}_ai" AFTER INSERT ON {phys_ident} BEGIN
                INSERT OR REPLACE INTO {rtree_ident} (id, minX, maxX, minY, maxY)
                VALUES (new.rowid, tsql_geom_minx(new.{col_ident}), tsql_geom_maxx(new.{col_ident}),
                        tsql_geom_miny(new.{col_ident}), tsql_geom_maxy(new.{col_ident}));
            END;
            CREATE TRIGGER "{rtree_name}_ad" AFTER DELETE ON {phys_ident} BEGIN
                DELETE FROM {rtree_ident} WHERE id = old.rowid;
            END;
            CREATE TRIGGER "{rtree_name}_au" AFTER UPDATE ON {phys_ident} BEGIN
                INSERT OR REPLACE INTO {rtree_ident} (id, minX, maxX, minY, maxY)
                VALUES (new.rowid, tsql_geom_minx(new.{col_ident}), tsql_geom_maxx(new.{col_ident}),
                        tsql_geom_miny(new.{col_ident}), tsql_geom_maxy(new.{col_ident}));
            END;
            "#,
        );
        self.conn
            .execute_batch(&sql)
            .map_err(|e| self.map_sqlite_err(e))?;

        let next_idx: i64 = self
            .conn
            .query_row(
                "SELECT COALESCE(MAX(index_id), 1) + 1 FROM __sys_indexes WHERE object_id = ?1",
                params![tm.object_id],
                |r| r.get(0),
            )
            .unwrap_or(2);
        let cols_json = clean_col.clone();
        self.conn
            .execute(
                "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, columns_json) VALUES (?1, ?2, ?3, 0, 0, ?4)",
                params![tm.object_id, next_idx, name, cols_json],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok(())
    }

    pub(crate) fn exec_create_message_type(
        &mut self,
        name: &str,
        validation: &str,
    ) -> Result<(), SqlError> {
        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT message_type_id FROM __sys_service_message_types WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| self.map_sqlite_err(e))?;
        if exists.is_some() {
            return Err(SqlError::object_already_exists(name));
        }
        self.conn
            .execute(
                "INSERT INTO __sys_service_message_types (name, validation) VALUES (?1, ?2)",
                params![name, validation],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok(())
    }

    pub(crate) fn exec_drop_message_type(&mut self, name: &str) -> Result<(), SqlError> {
        let n = self
            .conn
            .execute(
                "DELETE FROM __sys_service_message_types WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        if n == 0 {
            return Err(SqlError::invalid_object(name));
        }
        Ok(())
    }

    pub(crate) fn exec_create_contract(&mut self, name: &str) -> Result<(), SqlError> {
        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT service_contract_id FROM __sys_service_contracts WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| self.map_sqlite_err(e))?;
        if exists.is_some() {
            return Err(SqlError::object_already_exists(name));
        }
        self.conn
            .execute(
                "INSERT INTO __sys_service_contracts (name) VALUES (?1)",
                params![name],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok(())
    }

    pub(crate) fn exec_drop_contract(&mut self, name: &str) -> Result<(), SqlError> {
        let n = self
            .conn
            .execute(
                "DELETE FROM __sys_service_contracts WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        if n == 0 {
            return Err(SqlError::invalid_object(name));
        }
        Ok(())
    }

    pub(crate) fn exec_create_queue(
        &mut self,
        queue: &ObjectName,
        activation_status: bool,
        activation_proc: Option<&ObjectName>,
        max_readers: i32,
    ) -> Result<(), SqlError> {
        let schema = queue.schema_name().unwrap_or("dbo");
        let name = queue.table_name();
        let sid = ensure_schema(&self.conn, schema)?;
        let phys = format!(
            "{}__queue_{}",
            schema.to_ascii_lowercase(),
            name.to_ascii_lowercase()
        );
        let act_proc_str = activation_proc.map(|p| {
            if p.schema_name().is_some() {
                p.display()
            } else {
                format!("dbo.{}", p.table_name())
            }
        });
        self.conn
            .execute(
                "INSERT INTO __sys_service_queues (schema_id, name, physical_name, is_receive_enabled, is_enqueue_enabled, activation_status, activation_procedure, max_queue_readers) VALUES (?1, ?2, ?3, 1, 1, ?4, ?5, ?6)",
                params![
                    sid,
                    name,
                    phys,
                    if activation_status { 1 } else { 0 },
                    act_proc_str,
                    max_readers.max(1)
                ],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok(())
    }

    pub(crate) fn exec_alter_queue(
        &mut self,
        queue: &ObjectName,
        activation_status: Option<bool>,
        activation_proc: Option<&ObjectName>,
        max_readers: Option<i32>,
    ) -> Result<(), SqlError> {
        let qid = self.resolve_queue_id(queue)?;
        if let Some(st) = activation_status {
            self.conn
                .execute(
                    "UPDATE __sys_service_queues SET activation_status = ?1 WHERE object_id = ?2",
                    params![if st { 1 } else { 0 }, qid],
                )
                .map_err(|e| self.map_sqlite_err(e))?;
        }
        if let Some(proc_obj) = activation_proc {
            let p_str = if proc_obj.schema_name().is_some() {
                proc_obj.display()
            } else {
                format!("dbo.{}", proc_obj.table_name())
            };
            self.conn
                .execute(
                    "UPDATE __sys_service_queues SET activation_procedure = ?1 WHERE object_id = ?2",
                    params![p_str, qid],
                )
                .map_err(|e| self.map_sqlite_err(e))?;
        }
        if let Some(mr) = max_readers {
            self.conn
                .execute(
                    "UPDATE __sys_service_queues SET max_queue_readers = ?1 WHERE object_id = ?2",
                    params![mr.max(1), qid],
                )
                .map_err(|e| self.map_sqlite_err(e))?;
        }
        Ok(())
    }

    pub(crate) fn exec_drop_queue(&mut self, queue: &ObjectName) -> Result<(), SqlError> {
        let schema = queue.schema_name().unwrap_or("dbo");
        let name = queue.table_name();
        let qid: Option<i64> = self
            .conn
            .query_row(
                r#"
                SELECT q.object_id FROM __sys_service_queues q
                JOIN __sys_schemas s ON s.schema_id = q.schema_id
                WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                  AND q.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                "#,
                params![schema, name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| self.map_sqlite_err(e))?;
        let Some(oid) = qid else {
            return Err(SqlError::invalid_object(&queue.display()));
        };
        let _ = self.conn.execute(
            "DELETE FROM __sys_broker_messages WHERE queue_object_id = ?1",
            params![oid],
        );
        self.conn
            .execute(
                "DELETE FROM __sys_service_queues WHERE object_id = ?1",
                params![oid],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok(())
    }

    pub(crate) fn exec_create_service(
        &mut self,
        name: &str,
        queue: &ObjectName,
        contracts: &[String],
    ) -> Result<(), SqlError> {
        let qid = self.resolve_queue_id(queue)?;
        let cjson = serde_json::to_string(contracts).unwrap_or_else(|_| "[]".into());
        self.conn
            .execute(
                "INSERT INTO __sys_services (name, service_queue_id, contracts_json) VALUES (?1, ?2, ?3)",
                params![name, qid, cjson],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok(())
    }

    pub(crate) fn exec_drop_service(&mut self, name: &str) -> Result<(), SqlError> {
        let n = self
            .conn
            .execute(
                "DELETE FROM __sys_services WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        if n == 0 {
            return Err(SqlError::invalid_object(name));
        }
        Ok(())
    }

    fn resolve_queue_id(&self, queue: &ObjectName) -> Result<i64, SqlError> {
        let schema = queue.schema_name().unwrap_or("dbo");
        let name = queue.table_name();
        let qid: Option<i64> = self
            .conn
            .query_row(
                r#"
                SELECT q.object_id FROM __sys_service_queues q
                JOIN __sys_schemas s ON s.schema_id = q.schema_id
                WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                  AND q.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                "#,
                params![schema, name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| self.map_sqlite_err(e))?;
        qid.ok_or_else(|| SqlError::invalid_object(&queue.display()))
    }

    pub(crate) fn exec_begin_dialog(
        &mut self,
        handle_var: &str,
        from_service: &str,
        to_service_expr: &Expr,
        contract: Option<&str>,
    ) -> Result<(), SqlError> {
        let to_service = self
            .eval_expr_typed(to_service_expr, None)?
            .to_display_string();
        let _from_ok: i64 = self
            .conn
            .query_row(
                "SELECT service_id FROM __sys_services WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![from_service],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| self.map_sqlite_err(e))?
            .ok_or_else(|| SqlError::invalid_object(from_service))?;
        let _to_ok: i64 = self
            .conn
            .query_row(
                "SELECT service_id FROM __sys_services WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![to_service],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| self.map_sqlite_err(e))?
            .ok_or_else(|| SqlError::invalid_object(&to_service))?;

        let guid = *Uuid::new_v4().as_bytes();
        let c_name = contract.unwrap_or("DEFAULT");
        self.conn
            .execute(
                "INSERT INTO __sys_broker_conversations (conversation_handle, from_service, to_service, service_contract_name, state, next_seq) VALUES (?1, ?2, ?3, ?4, 'CO', 0)",
                params![guid.to_vec(), from_service, to_service, c_name],
            )
            .map_err(|e| self.map_sqlite_err(e))?;

        let key = handle_var.to_ascii_lowercase();
        let ty = self
            .vars
            .get(&key)
            .map(|(t, _)| t.clone())
            .unwrap_or(SqlType::UniqueIdentifier);
        self.vars.insert(key, (ty, SqlValue::Guid(guid)));
        Ok(())
    }

    pub(crate) fn exec_send_on_conversation(
        &mut self,
        handle_expr: &Expr,
        message_type: Option<&str>,
        body_expr: Option<&Expr>,
    ) -> Result<(), SqlError> {
        let h_val = self.eval_expr_typed(handle_expr, Some(&SqlType::UniqueIdentifier))?;
        let handle_bytes = match h_val {
            SqlValue::Guid(g) => g.to_vec(),
            other => parse_guid_str(&other.to_display_string())?.to_vec(),
        };
        let (to_service, contract, next_seq): (String, String, i64) = self
            .conn
            .query_row(
                "SELECT to_service, service_contract_name, next_seq FROM __sys_broker_conversations WHERE conversation_handle = ?1",
                params![handle_bytes],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| self.map_sqlite_err(e))?
            .ok_or_else(|| SqlError::internal("Conversation handle not found."))?;

        let qid: i64 = self
            .conn
            .query_row(
                "SELECT service_queue_id FROM __sys_services WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![to_service],
                |r| r.get(0),
            )
            .map_err(|e| self.map_sqlite_err(e))?;

        let body_bytes: Vec<u8> = if let Some(be) = body_expr {
            let v = self.eval_expr_typed(be, None)?;
            match v {
                SqlValue::Null => Vec::new(),
                SqlValue::Binary(b) => b,
                other => {
                    let s = other.to_display_string();
                    if matches!(be, Expr::String { is_unicode: false, .. }) {
                        s.into_bytes()
                    } else {
                        s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
                    }
                }
            }
        } else {
            Vec::new()
        };

        let mt = message_type.unwrap_or("DEFAULT");
        self.conn
            .execute(
                "UPDATE __sys_broker_conversations SET next_seq = ?1 WHERE conversation_handle = ?2",
                params![next_seq + 1, handle_bytes],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        self.conn
            .execute(
                "INSERT INTO __sys_broker_messages (queue_object_id, conversation_handle, message_type_name, message_body, service_name, service_contract_name, message_sequence_number) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![qid, handle_bytes, mt, body_bytes, to_service, contract, next_seq],
            )
            .map_err(|e| self.map_sqlite_err(e))?;

        let notify_key = format!("{}:{qid}", self.current_db());
        self.instance.broker.notify(&notify_key);

        if let Ok(Some((act_status, act_proc_opt, max_readers))) = self
            .conn
            .query_row(
                "SELECT activation_status, activation_procedure, max_queue_readers FROM __sys_service_queues WHERE object_id = ?1",
                params![qid],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?)),
            )
            .optional()
            && act_status != 0
            && max_readers > 0
            && let Some(proc_name) = act_proc_opt
        {
            let map_mutex = ACTIVE_QUEUE_READERS.get_or_init(|| Mutex::new(HashMap::new()));
            let should_spawn = {
                let mut guard = map_mutex.lock();
                let cur = guard.entry(notify_key.clone()).or_insert(0);
                if *cur < (max_readers as usize) {
                    *cur += 1;
                    true
                } else {
                    false
                }
            };
            if should_spawn {
                let inst = Arc::clone(&self.instance);
                let db = self.current_db();
                let key_clone = notify_key;
                let sid = self.session_id.saturating_add(50_000);
                std::thread::spawn(move || {
                    let _reader_guard = QueueReaderGuard { key: key_clone };
                    if let Ok(mut s) = Session::new(inst, sid, &db, "sa") {
                        let _ = s.execute_batch(&format!("EXEC {proc_name}"));
                    }
                });
            }
        }
        Ok(())
    }

    pub(crate) fn exec_receive_from_queue(
        &mut self,
        top: Option<&Expr>,
        items: &[SelectItem],
        queue: &ObjectName,
        into_table: Option<&str>,
        timeout_ms_expr: Option<&Expr>,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let qid = self.resolve_queue_id(queue)?;
        let limit = if let Some(te) = top {
            self.eval_expr_typed(te, Some(&SqlType::Int))?
                .as_i64()?
                .unwrap_or(100)
                .max(0)
        } else {
            10_000
        };
        let timeout_ms: Option<u64> = if let Some(tme) = timeout_ms_expr {
            Some(
                self.eval_expr_typed(tme, Some(&SqlType::BigInt))?
                    .as_i64()?
                    .unwrap_or(0)
                    .max(0) as u64,
            )
        } else {
            None
        };

        let notify_key = format!("{}:{qid}", self.current_db());
        let deadline = timeout_ms.map(|ms| Instant::now() + std::time::Duration::from_millis(ms));

        let mut received_rows = Vec::new();
        loop {
            if self.cancel_flag.load(Ordering::Relaxed) {
                return Err(SqlError::new(
                    0,
                    11,
                    0,
                    "A severe error occurred on the current command. Operation cancelled by user.",
                ));
            }
            let seen_gen = self.instance.broker.current_gen(&notify_key);
            let mut stmt = self
                .conn
                .prepare(
                    r#"
                    SELECT message_id, conversation_handle, message_type_name, message_body,
                           service_name, service_contract_name, message_sequence_number
                    FROM __sys_broker_messages
                    WHERE queue_object_id = ?1
                    ORDER BY message_id ASC
                    LIMIT ?2
                    "#,
                )
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut iter = stmt
                .query(params![qid, limit])
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut ids = Vec::new();
            while let Some(r) = iter.next().map_err(|e| self.map_sqlite_err(e))? {
                let mid: i64 = r.get(0).map_err(|e| self.map_sqlite_err(e))?;
                let ch_bytes: Vec<u8> = r.get(1).map_err(|e| self.map_sqlite_err(e))?;
                let mt: String = r.get(2).map_err(|e| self.map_sqlite_err(e))?;
                let body: Option<Vec<u8>> = r.get(3).map_err(|e| self.map_sqlite_err(e))?;
                let sname: String = r.get(4).map_err(|e| self.map_sqlite_err(e))?;
                let cname: String = r.get(5).map_err(|e| self.map_sqlite_err(e))?;
                let seq: i64 = r.get(6).map_err(|e| self.map_sqlite_err(e))?;
                ids.push(mid);
                let g: [u8; 16] = ch_bytes.try_into().unwrap_or([0; 16]);
                received_rows.push(vec![
                    SqlValue::Guid(g),
                    SqlValue::String(mt),
                    body.map(SqlValue::Binary).unwrap_or(SqlValue::Null),
                    SqlValue::String(sname),
                    SqlValue::String(cname),
                    SqlValue::BigInt(seq),
                ]);
            }
            drop(iter);
            drop(stmt);

            if !ids.is_empty() {
                for id in ids {
                    self.conn
                        .execute("DELETE FROM __sys_broker_messages WHERE message_id = ?1", params![id])
                        .map_err(|e| self.map_sqlite_err(e))?;
                }
                break;
            }
            if timeout_ms_expr.is_none() {
                break;
            }
            let rem_ms = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        break;
                    }
                    Some((dl - now).as_millis() as u64)
                }
                None => None,
            };
            if !self
                .instance
                .broker
                .wait_for_change(&notify_key, seen_gen, rem_ms, &self.cancel_flag)
            {
                break;
            }
        }

        self.rowcount = received_rows.len() as i32;
        if let Some(tbl_name) = into_table {
            let obj = ObjectName {
                parts: tbl_name.split('.').map(|s| s.to_string()).collect(),
            };
            let tm = self.resolve_user_table(&obj)?;
            let col_names: Vec<String> = tm.columns.iter().map(|c| c.name.clone()).collect();
            self.insert_rows_into_physical(&tm.physical_name, &col_names, &received_rows)?;
            if !self.nocount {
                outputs.push(ExecOutput::RowCount {
                    count: received_rows.len() as u64,
                    is_select: false,
                });
            }
        } else {
            let cols = vec![
                ColumnMeta {
                    name: "conversation_handle".into(),
                    sql_type: SqlType::UniqueIdentifier,
                    nullable: false,
                    is_identity: false,
                },
                ColumnMeta {
                    name: "message_type_name".into(),
                    sql_type: SqlType::NVarChar(Some(256)),
                    nullable: false,
                    is_identity: false,
                },
                ColumnMeta {
                    name: "message_body".into(),
                    sql_type: SqlType::VarBinary(None),
                    nullable: true,
                    is_identity: false,
                },
                ColumnMeta {
                    name: "service_name".into(),
                    sql_type: SqlType::NVarChar(Some(512)),
                    nullable: false,
                    is_identity: false,
                },
                ColumnMeta {
                    name: "service_contract_name".into(),
                    sql_type: SqlType::NVarChar(Some(256)),
                    nullable: false,
                    is_identity: false,
                },
                ColumnMeta {
                    name: "message_sequence_number".into(),
                    sql_type: SqlType::BigInt,
                    nullable: false,
                    is_identity: false,
                },
            ];
            let has_custom_proj = !items.is_empty() && !matches!(items, [SelectItem::Wildcard]);
            if has_custom_proj {
                let (q_sql, out_cols, base_params) = {
                    let mut ctx = BindContext::new(&self.conn, self);
                    for _ in 0..cols.len() {
                        ctx.push_param(SqlValue::Null);
                    }
                    let scope: Vec<ScopeColumn> = cols
                        .iter()
                        .map(|c| ScopeColumn {
                            qualifier: Some("q".to_string()),
                            display_name: c.name.clone(),
                            physical_name: c.name.clone(),
                            sql_type: c.sql_type.clone(),
                            nullable: c.nullable,
                            is_identity: c.is_identity,
                            computed_sql: None,
                        })
                        .collect();
                    let mut proj_sqls = Vec::new();
                    let mut out_cols = Vec::new();
                    for item in items {
                        match item {
                            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                                for c in &cols {
                                    proj_sqls.push(format!("q.{}", sqlite_ident(&c.name)));
                                    out_cols.push(c.clone());
                                }
                            }
                            SelectItem::Expr { expr, alias } => {
                                let be = lower_expr(expr, &mut ctx, &scope)?;
                                let cname = alias.clone().unwrap_or_else(|| match expr {
                                    Expr::Ident(s) => s.clone(),
                                    Expr::CompoundIdent(p) => p.last().cloned().unwrap_or_default(),
                                    _ => String::new(),
                                });
                                let col_sql = if let Some(al) = alias {
                                    format!("{} AS {}", be.sql, sqlite_ident(al))
                                } else {
                                    be.sql
                                };
                                proj_sqls.push(col_sql);
                                out_cols.push(ColumnMeta {
                                    name: cname,
                                    sql_type: be.sql_type,
                                    nullable: be.nullable,
                                    is_identity: false,
                                });
                            }
                        }
                    }
                    let q_sql = format!(
                        "SELECT {} FROM (SELECT ?1 AS conversation_handle, ?2 AS message_type_name, ?3 AS message_body, ?4 AS service_name, ?5 AS service_contract_name, ?6 AS message_sequence_number) q",
                        proj_sqls.join(", ")
                    );
                    (q_sql, out_cols, ctx.params)
                };
                let mut stmt = self.conn.prepare(&q_sql).map_err(|e| self.map_sqlite_err(e))?;
                let mut projected_rows = Vec::with_capacity(received_rows.len());
                for row in &received_rows {
                    let mut sqlite_params: Vec<rusqlite::types::Value> =
                        base_params.iter().map(sql_value_to_sqlite_param).collect();
                    for (idx, v) in row.iter().enumerate() {
                        sqlite_params[idx] = sql_value_to_sqlite_param(v);
                    }
                    let mut rows_q = stmt
                        .query(rusqlite::params_from_iter(sqlite_params.iter()))
                        .map_err(|e| self.map_sqlite_err(e))?;
                    if let Some(r) = rows_q.next().map_err(|e| self.map_sqlite_err(e))? {
                        let mut out_row = Vec::with_capacity(out_cols.len());
                        for (c_idx, cm) in out_cols.iter().enumerate() {
                            let raw = r.get_ref(c_idx).map_err(|e| self.map_sqlite_err(e))?;
                            out_row.push(sqlite_value_to_sql_value(raw, &cm.sql_type)?);
                        }
                        projected_rows.push(out_row);
                    }
                }
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: out_cols,
                    rows: projected_rows,
                }));
            } else {
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: cols,
                    rows: received_rows,
                }));
            }
            if !self.nocount {
                outputs.push(ExecOutput::RowCount {
                    count: self.rowcount as u64,
                    is_select: true,
                });
            }
        }
        Ok(())
    }

    pub(crate) fn exec_end_conversation(&mut self, handle_expr: &Expr) -> Result<(), SqlError> {
        let h_val = self.eval_expr_typed(handle_expr, Some(&SqlType::UniqueIdentifier))?;
        let handle_bytes = match h_val {
            SqlValue::Guid(g) => g.to_vec(),
            other => parse_guid_str(&other.to_display_string())?.to_vec(),
        };
        self.conn
            .execute(
                "UPDATE __sys_broker_conversations SET state = 'CD' WHERE conversation_handle = ?1",
                params![handle_bytes],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok(())
    }

    fn open_msdb(&self) -> Result<rusqlite::Connection, SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
            "msdb",
            &self.runtime.read().login_name,
        )));
        let (_, conn) = self.instance.open_database_connection("msdb", rt)?;
        Ok(conn)
    }

    fn resolve_msdb_job_id(
        msdb: &rusqlite::Connection,
        params: &[RpcParam],
    ) -> Result<Vec<u8>, SqlError> {
        if let Some(p) = find_param(params, "job_id", 0)
            && !p.value.is_null()
            && p.name
                .as_deref()
                .map(|n| !n.trim_start_matches('@').eq_ignore_ascii_case("job_name"))
                .unwrap_or(true)
            && let SqlValue::Guid(g) = p.value
        {
            return Ok(g.to_vec());
        }
        if let Some(name) = s_opt(find_param(params, "job_name", 0)) {
            if let Ok(g) = parse_guid_str(&name) {
                return Ok(g.to_vec());
            }
            let jid: Option<Vec<u8>> = msdb
                .query_row(
                    "SELECT job_id FROM dbo__sysjobs WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![name],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| SqlError::internal(e.to_string()))?;
            return jid.ok_or_else(|| SqlError::invalid_object(&name));
        }
        Err(SqlError::syntax("Job procedure requires @job_name or @job_id.", 1))
    }

    pub(crate) fn run_sp_add_job(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let msdb = self.open_msdb()?;
        let job_name = s_opt(find_param(params, "job_name", 0))
            .ok_or_else(|| SqlError::syntax("sp_add_job requires @job_name.", 1))?;
        let enabled = find_param(params, "enabled", 1)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(1);
        let desc = s_opt(find_param(params, "description", 2));
        let job_guid = *Uuid::new_v4().as_bytes();
        let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();

        msdb.execute(
            "INSERT INTO dbo__sysjobs (job_id, name, enabled, description, date_created) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![job_guid.to_vec(), job_name, enabled, desc, now],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;

        if let Some(p_out) = params.iter().find(|p| p.is_output) {
            outputs.push(ExecOutput::ReturnValue {
                name: p_out.name.clone().unwrap_or_else(|| "@job_id".into()),
                sql_type: SqlType::UniqueIdentifier,
                value: SqlValue::Guid(job_guid),
            });
        }
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    pub(crate) fn run_sp_add_jobstep(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let msdb = self.open_msdb()?;
        let job_id = Self::resolve_msdb_job_id(&msdb, params)?;
        let step_id = find_param(params, "step_id", 1)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(1);
        let step_name = s_opt(find_param(params, "step_name", 2)).unwrap_or_else(|| format!("Step {step_id}"));
        let subsystem = s_opt(find_param(params, "subsystem", 3)).unwrap_or_else(|| "TSQL".into());
        let command = s_opt(find_param(params, "command", 4)).unwrap_or_default();
        let db_name = s_opt(find_param(params, "database_name", 5)).unwrap_or_else(|| "master".into());

        msdb.execute(
            "INSERT OR REPLACE INTO dbo__sysjobsteps (job_id, step_id, step_name, subsystem, command, database_name) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![job_id, step_id, step_name, subsystem, command, db_name],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub(crate) fn run_sp_add_schedule(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let msdb = self.open_msdb()?;
        let name = s_opt(find_param(params, "schedule_name", 0))
            .ok_or_else(|| SqlError::syntax("sp_add_schedule requires @schedule_name.", 1))?;
        let enabled = find_param(params, "enabled", 1)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(1);
        let freq_type = find_param(params, "freq_type", 2)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(4);
        let freq_interval = find_param(params, "freq_interval", 3)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(1);
        msdb.execute(
            "INSERT INTO dbo__sysschedules (name, enabled, freq_type, freq_interval) VALUES (?1, ?2, ?3, ?4)",
            params![name, enabled, freq_type, freq_interval],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        let sid = msdb.last_insert_rowid() as i32;
        if let Some(p_out) = params.iter().find(|p| p.is_output) {
            outputs.push(ExecOutput::ReturnValue {
                name: p_out.name.clone().unwrap_or_else(|| "@schedule_id".into()),
                sql_type: SqlType::Int,
                value: SqlValue::Int(sid),
            });
        }
        Ok(())
    }

    pub(crate) fn run_sp_attach_schedule(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let msdb = self.open_msdb()?;
        let job_id = Self::resolve_msdb_job_id(&msdb, params)?;
        let sched_id: i64 = if let Some(p) = find_param(params, "schedule_id", 1)
            && let Ok(Some(id)) = p.value.as_i64()
        {
            id
        } else if let Some(sname) = s_opt(find_param(params, "schedule_name", 1)) {
            msdb.query_row(
                "SELECT schedule_id FROM dbo__sysschedules WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![sname],
                |r| r.get(0),
            )
            .map_err(|_| SqlError::invalid_object(&sname))?
        } else {
            return Err(SqlError::syntax("sp_attach_schedule requires @schedule_id or @schedule_name.", 1));
        };
        msdb.execute(
            "INSERT OR IGNORE INTO dbo__sysjobschedules (schedule_id, job_id) VALUES (?1, ?2)",
            params![sched_id, job_id],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub(crate) fn run_sp_start_job(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let msdb = self.open_msdb()?;
        let job_id = Self::resolve_msdb_job_id(&msdb, params)?;
        run_msdb_job_by_id(&self.instance, &msdb, self.session_id + 10000, &job_id)?;
        outputs.push(ExecOutput::Message("Job started successfully.".into()));
        Ok(())
    }

    pub(crate) fn run_sp_delete_job(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let msdb = self.open_msdb()?;
        let job_id = Self::resolve_msdb_job_id(&msdb, params)?;
        msdb.execute("DELETE FROM dbo__sysjobhistory WHERE job_id = ?1", params![job_id])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        msdb.execute("DELETE FROM dbo__sysjobschedules WHERE job_id = ?1", params![job_id])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        msdb.execute("DELETE FROM dbo__sysjobsteps WHERE job_id = ?1", params![job_id])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        msdb.execute("DELETE FROM dbo__sysjobs WHERE job_id = ?1", params![job_id])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub(crate) fn run_sp_help_job(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let msdb = self.open_msdb()?;
        let name_filter = s_opt(find_param(params, "job_name", 0));
        let mut stmt = msdb
            .prepare("SELECT job_id, name, enabled, description FROM dbo__sysjobs ORDER BY name")
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut iter = stmt.query([]).map_err(|e| SqlError::internal(e.to_string()))?;
        let mut rows = Vec::new();
        while let Some(r) = iter.next().map_err(|e| SqlError::internal(e.to_string()))? {
            let jid: Vec<u8> = r.get(0).map_err(|e| SqlError::internal(e.to_string()))?;
            let jname: String = r.get(1).map_err(|e| SqlError::internal(e.to_string()))?;
            let en: i64 = r.get(2).map_err(|e| SqlError::internal(e.to_string()))?;
            let desc: Option<String> = r.get(3).map_err(|e| SqlError::internal(e.to_string()))?;
            if let Some(nf) = &name_filter
                && !jname.eq_ignore_ascii_case(nf)
            {
                continue;
            }
            let g: [u8; 16] = jid.try_into().unwrap_or([0; 16]);
            let _ = format_guid_upper(&g);
            rows.push(vec![
                SqlValue::Guid(g),
                SqlValue::String(jname),
                SqlValue::TinyInt(en as u8),
                desc.map(SqlValue::String).unwrap_or(SqlValue::Null),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                ColumnMeta {
                    name: "job_id".into(),
                    sql_type: SqlType::UniqueIdentifier,
                    nullable: false,
                    is_identity: false,
                },
                ColumnMeta {
                    name: "name".into(),
                    sql_type: SqlType::NVarChar(Some(128)),
                    nullable: false,
                    is_identity: false,
                },
                ColumnMeta {
                    name: "enabled".into(),
                    sql_type: SqlType::TinyInt,
                    nullable: false,
                    is_identity: false,
                },
                ColumnMeta {
                    name: "description".into(),
                    sql_type: SqlType::NVarChar(Some(512)),
                    nullable: true,
                    is_identity: false,
                },
            ],
            rows,
        }));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn exec_bulk_insert_file(
        &mut self,
        table: &ObjectName,
        path: &str,
        field_terminator: &str,
        row_terminator: &str,
        first_row: usize,
        last_row: Option<usize>,
        keep_nulls: bool,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tm = self.resolve_user_table(table)?;
        let resolved_path = self.instance.resolve_bulk_path(path)?;
        let raw_bytes = std::fs::read(&resolved_path).map_err(|e| {
            SqlError::new(
                4861,
                16,
                1,
                format!("Cannot bulk load because the file \"{path}\" could not be opened. {e}"),
            )
        })?;
        let text_owned = String::from_utf8_lossy(&raw_bytes);
        let text = text_owned.strip_prefix('\u{FEFF}').unwrap_or(&text_owned);

        let normalized;
        let line_iter: Vec<&str> = if row_terminator == "\n" {
            normalized = text.replace("\r\n", "\n");
            normalized.split('\n').collect()
        } else {
            text.split(row_terminator).collect()
        };

        let insert_cols: Vec<_> = tm
            .columns
            .iter()
            .filter(|c| !c.is_computed)
            .cloned()
            .collect();
        let col_names: Vec<String> = insert_cols.iter().map(|c| c.name.clone()).collect();

        let mut rows_to_insert: Vec<Vec<SqlValue>> = Vec::new();
        for (idx, line) in line_iter.into_iter().enumerate() {
            let line_num = idx + 1;
            if line_num < first_row {
                continue;
            }
            if let Some(last) = last_row
                && line_num > last
            {
                break;
            }
            if line.is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split(field_terminator).collect();
            let mut row = Vec::with_capacity(insert_cols.len());
            for (ci, col) in insert_cols.iter().enumerate() {
                let raw_f = fields.get(ci).copied().unwrap_or("");
                if raw_f.is_empty() && (keep_nulls || col.nullable) {
                    row.push(SqlValue::Null);
                } else {
                    row.push(crate::session::coerce_value(
                        SqlValue::String(raw_f.to_string()),
                        &col.sql_type,
                    )?);
                }
            }
            rows_to_insert.push(row);
        }

        let count = rows_to_insert.len() as u64;
        if !rows_to_insert.is_empty() {
            self.insert_rows_into_physical(&tm.physical_name, &col_names, &rows_to_insert)?;
        }
        self.rowcount = count as i32;
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count,
                is_select: false,
            });
        }
        Ok(())
    }
}

pub(crate) fn run_msdb_job_by_id(
    instance: &Arc<Instance>,
    msdb: &rusqlite::Connection,
    session_id_base: u64,
    job_id: &[u8],
) -> Result<(), SqlError> {
    let mut stmt = msdb
        .prepare(
            "SELECT step_id, step_name, command, database_name FROM dbo__sysjobsteps WHERE job_id = ?1 ORDER BY step_id ASC",
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let mut iter = stmt
        .query(params![job_id])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let mut steps = Vec::new();
    while let Some(r) = iter.next().map_err(|e| SqlError::internal(e.to_string()))? {
        let sid: i64 = r.get(0).map_err(|e| SqlError::internal(e.to_string()))?;
        let sname: String = r.get(1).map_err(|e| SqlError::internal(e.to_string()))?;
        let cmd: String = r.get(2).map_err(|e| SqlError::internal(e.to_string()))?;
        let db: String = r.get(3).map_err(|e| SqlError::internal(e.to_string()))?;
        steps.push((sid, sname, cmd, db));
    }
    drop(iter);
    drop(stmt);

    let now = Utc::now().naive_utc();
    let run_date = now.year() * 10000 + (now.month() as i32) * 100 + (now.day() as i32);
    let run_time = (now.hour() as i32) * 10000 + (now.minute() as i32) * 100 + (now.second() as i32);

    for (step_id, step_name, cmd, db) in steps {
        let mut job_sess = Session::new(Arc::clone(instance), session_id_base, &db, "sa")?;
        let exec_res = job_sess.execute_batch(&cmd);
        let (status, msg) = match exec_res {
            Ok(_) => (1, "Executed as user: sa. The step succeeded.".to_string()),
            Err(e) => (0, format!("Executed as user: sa. {}", e.message)),
        };
        msdb.execute(
            "INSERT INTO dbo__sysjobhistory (job_id, step_id, step_name, run_status, message, run_date, run_time) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![job_id, step_id, step_name, status, msg, run_date, run_time],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}
