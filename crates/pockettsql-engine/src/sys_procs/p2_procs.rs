use pockettsql_types::collation::Name;
use pockettsql_catalog::find_table;
use pockettsql_types::{ExecOutput, ResultSet, SqlError, SqlType, SqlValue};
use rusqlite::params;

use crate::rpc::RpcParam;
use crate::session::{Session, find_param, split_two_part_name};

use super::col;

impl Session {
    pub(crate) fn run_sp_helptrigger(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tbl_raw = find_param(params, "tabname", 0)
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let (sch_opt, tname) = split_two_part_name(tbl_raw.trim());
        let sch = sch_opt.unwrap_or("dbo");
        let tm = find_table(&self.conn, sch, tname)?
            .ok_or_else(|| SqlError::invalid_object(&tbl_raw))?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT m.name, tr.is_instead_of, tr.on_update, tr.on_insert, tr.on_delete
                 FROM __sys_triggers tr
                 JOIN __sys_modules m ON m.object_id = tr.object_id
                 WHERE tr.parent_object_id = ?1 ORDER BY m.name",
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        let mut rows = Vec::new();
        let mut q = stmt
            .query(params![tm.object_id])
            .map_err(|e| self.map_sqlite_err(e))?;
        while let Some(r) = q.next().map_err(|e| self.map_sqlite_err(e))? {
            let name: String = r.get(0).unwrap_or_default();
            let iof: i32 = r.get(1).unwrap_or(0);
            let upd: i32 = r.get(2).unwrap_or(0);
            let ins: i32 = r.get(3).unwrap_or(0);
            let del: i32 = r.get(4).unwrap_or(0);
            rows.push(vec![
                SqlValue::String(name),
                SqlValue::String(sch.to_string()),
                SqlValue::Int(upd),
                SqlValue::Int(del),
                SqlValue::Int(ins),
                SqlValue::Int(if iof == 0 { 1 } else { 0 }),
                SqlValue::Int(iof),
                SqlValue::String(sch.to_string()),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("trigger_name", SqlType::NVarChar(Some(128)), false),
                col("trigger_owner", SqlType::NVarChar(Some(128)), false),
                col("isupdate", SqlType::Int, false),
                col("isdelete", SqlType::Int, false),
                col("isinsert", SqlType::Int, false),
                col("isafter", SqlType::Int, false),
                col("isinsteadof", SqlType::Int, false),
                col("trigger_schema", SqlType::NVarChar(Some(128)), false),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_helpstats(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tbl_raw = find_param(params, "objname", 0)
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let (sch_opt, tname) = split_two_part_name(tbl_raw.trim());
        let sch = sch_opt.unwrap_or("dbo");
        let tm = find_table(&self.conn, sch, tname)?
            .ok_or_else(|| SqlError::invalid_object(&tbl_raw))?;
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM __sys_indexes WHERE object_id = ?1 ORDER BY index_id")
            .map_err(|e| self.map_sqlite_err(e))?;
        let mut rows = Vec::new();
        let mut q = stmt
            .query(params![tm.object_id])
            .map_err(|e| self.map_sqlite_err(e))?;
        while let Some(r) = q.next().map_err(|e| self.map_sqlite_err(e))? {
            let name: String = r.get(0).unwrap_or_default();
            rows.push(vec![SqlValue::String(name), SqlValue::String(String::new())]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("statistics_name", SqlType::NVarChar(Some(128)), false),
                col("statistics_keys", SqlType::NVarChar(Some(4000)), true),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_helpfilegroup(&mut self, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("groupname", SqlType::NVarChar(Some(128)), false),
                col("groupid", SqlType::SmallInt, false),
                col("filecount", SqlType::Int, false),
            ],
            rows: vec![vec![
                SqlValue::String("PRIMARY".into()),
                SqlValue::SmallInt(1),
                SqlValue::Int(1),
            ]],
        }));
        Ok(())
    }

    pub(crate) fn run_sp_helpsrvrole(&mut self, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let roles = [
            ("sysadmin", "System Administrators"),
            ("securityadmin", "Security Administrators"),
            ("serveradmin", "Server Administrators"),
            ("setupadmin", "Setup Administrators"),
            ("processadmin", "Process Administrators"),
            ("diskadmin", "Disk Administrators"),
            ("dbcreator", "Database Creators"),
            ("bulkadmin", "Bulk Insert Administrators"),
            ("public", "Public"),
        ];
        let rows = roles
            .iter()
            .map(|(r, d)| vec![SqlValue::String((*r).into()), SqlValue::String((*d).into())])
            .collect();
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("ServerRole", SqlType::NVarChar(Some(128)), false),
                col("Description", SqlType::NVarChar(Some(256)), false),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_helplanguage(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let filter = find_param(params, "language", 0)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string());
        let mut stmt = self
            .conn
            .prepare(
                "SELECT langid, dateformat, datefirst, upgrade, name, alias, months, shortmonths, days, lcid, msglangid
                 FROM __view_sys_syslanguages
                 WHERE (?1 IS NULL OR name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS OR alias = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS)
                 ORDER BY langid",
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        let mut rows = Vec::new();
        let mut q = stmt
            .query(params![filter])
            .map_err(|e| self.map_sqlite_err(e))?;
        while let Some(r) = q.next().map_err(|e| self.map_sqlite_err(e))? {
            rows.push(vec![
                SqlValue::SmallInt(r.get::<_, i16>(0).unwrap_or(0)),
                SqlValue::String(r.get::<_, String>(1).unwrap_or_default()),
                SqlValue::TinyInt(r.get::<_, u8>(2).unwrap_or(7)),
                SqlValue::Int(r.get(3).unwrap_or(0)),
                SqlValue::String(r.get::<_, String>(4).unwrap_or_default()),
                SqlValue::String(r.get::<_, String>(5).unwrap_or_default()),
                SqlValue::String(r.get::<_, String>(6).unwrap_or_default()),
                SqlValue::String(r.get::<_, String>(7).unwrap_or_default()),
                SqlValue::String(r.get::<_, String>(8).unwrap_or_default()),
                SqlValue::Int(r.get(9).unwrap_or(1033)),
                SqlValue::SmallInt(r.get(10).unwrap_or(1033)),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("langid", SqlType::SmallInt, false),
                col("dateformat", SqlType::NVarChar(Some(3)), false),
                col("datefirst", SqlType::TinyInt, false),
                col("upgrade", SqlType::Int, true),
                col("name", SqlType::NVarChar(Some(128)), false),
                col("alias", SqlType::NVarChar(Some(128)), false),
                col("months", SqlType::NVarChar(Some(372)), false),
                col("shortmonths", SqlType::NVarChar(Some(132)), false),
                col("days", SqlType::NVarChar(Some(217)), false),
                col("lcid", SqlType::Int, false),
                col("msglangid", SqlType::SmallInt, false),
            ],
            rows,
        }));
        Ok(())
    }

    pub(crate) fn run_sp_dbcmptlevel(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let db = find_param(params, "dbname", 0)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_else(|| self.current_db());
        if let Some(new_lvl_p) = find_param(params, "new_cmptlevel", 1).filter(|p| !p.value.is_null())
        {
            let lvl = new_lvl_p.value.as_i64()?.unwrap_or(160) as i32;
            let _ = self.instance.set_database_compat_level(&db, lvl);
            if db.same_name(&self.current_db()) {
                self.runtime.write().compat_level = lvl;
            }
            outputs.push(ExecOutput::message(format!(
                "The current compatibility level is {lvl}."
            )));
        } else {
            let lvl = self
                .instance
                .get_database_compat_level(&db)
                .unwrap_or(self.runtime.read().compat_level);
            outputs.push(ExecOutput::message(format!(
                "The current compatibility level is {lvl}."
            )));
        }
        Ok(())
    }

    pub(crate) fn run_sp_validname(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let name = find_param(params, "name", 0)
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let raise_err = find_param(params, "raise_error", 1)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(1)
            != 0;
        let valid = !name.trim().is_empty() && name.chars().count() <= 128 && !name.contains('\0');
        if !valid && raise_err {
            return Err(SqlError::new(
                15006,
                16,
                1,
                format!("'{name}' is not a valid name because it contains invalid characters."),
            ));
        }
        Ok(())
    }

    pub(crate) fn run_sp_sequence_get_range(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let seq_raw = find_param(params, "sequence_name", 0)
            .map(|p| p.value.to_display_string())
            .ok_or_else(|| SqlError::invalid_syntax("sp_sequence_get_range requires @sequence_name."))?;
        let range_size = find_param(params, "range_size", 1)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(1);
        if range_size <= 0 {
            return Err(SqlError::new(
                11732,
                16,
                1,
                "The range size must be a positive integer.",
            ));
        }
        let (sch_opt, sname) = split_two_part_name(seq_raw.trim());
        let sch = sch_opt.unwrap_or("dbo");
        let first_val: i64 = self
            .conn
            .query_row("SELECT tsql_next_seq(?1, ?2)", params![sch, sname], |r| r.get(0))
            .map_err(|e| self.map_sqlite_err(e))?;
        let mut last_val = first_val;
        for _ in 1..range_size {
            last_val = self
                .conn
                .query_row("SELECT tsql_next_seq(?1, ?2)", params![sch, sname], |r| r.get(0))
                .map_err(|e| self.map_sqlite_err(e))?;
        }
        outputs.push(ExecOutput::ReturnValue {
            name: "@range_first_value".into(),
            sql_type: SqlType::BigInt,
            value: SqlValue::BigInt(first_val),
        });
        outputs.push(ExecOutput::ReturnValue {
            name: "@range_last_value".into(),
            sql_type: SqlType::BigInt,
            value: SqlValue::BigInt(last_val),
        });
        Ok(())
    }

    pub(crate) fn run_sp_settriggerorder(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let trig_raw = find_param(params, "triggername", 0)
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let order = find_param(params, "order", 1)
            .map(|p| p.value.to_display_string().trim().to_ascii_uppercase())
            .unwrap_or_default();
        if !matches!(order.as_str(), "FIRST" | "LAST" | "NONE") {
            return Err(SqlError::new(
                15241,
                16,
                1,
                format!("Order '{order}' is not valid. Valid values are 'First', 'Last', or 'None'."),
            ));
        }
        let (_, tname) = split_two_part_name(trig_raw.trim());
        let exists: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM __sys_triggers tr JOIN __sys_modules m ON m.object_id = tr.object_id WHERE m.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                params![tname],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !exists {
            return Err(SqlError::new(
                15151,
                16,
                1,
                format!("Cannot alter the trigger '{trig_raw}', because it does not exist or you do not have permission."),
            ));
        }
        Ok(())
    }

    pub(crate) fn run_sp_addlogin(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let login = find_param(params, "loginame", 0)
            .map(|p| p.value.to_display_string())
            .ok_or_else(|| SqlError::invalid_syntax("sp_addlogin requires @loginame."))?;
        let passwd = find_param(params, "passwd", 1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let sql = format!(
            "CREATE LOGIN [{}] WITH PASSWORD = '{}';",
            login.replace(']', "]]"),
            passwd.replace('\'', "''")
        );
        let _ = self.execute_batch(&sql)?;
        Ok(())
    }

    pub(crate) fn run_sp_droplogin(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let login = find_param(params, "loginame", 0)
            .map(|p| p.value.to_display_string())
            .ok_or_else(|| SqlError::invalid_syntax("sp_droplogin requires @loginame."))?;
        let sql = format!("DROP LOGIN [{}];", login.replace(']', "]]"));
        let _ = self.execute_batch(&sql)?;
        Ok(())
    }

    pub(crate) fn run_xp_msver(&mut self, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get() as i32)
            .unwrap_or(4);
        let rows = vec![
            vec![
                SqlValue::Int(1),
                SqlValue::String("ProductName".into()),
                SqlValue::Null,
                SqlValue::String("Microsoft SQL Server".into()),
            ],
            vec![
                SqlValue::Int(2),
                SqlValue::String("ProductVersion".into()),
                SqlValue::Int(1048576),
                SqlValue::String("16.0.1000.6".into()),
            ],
            vec![
                SqlValue::Int(3),
                SqlValue::String("Language".into()),
                SqlValue::Int(1033),
                SqlValue::String("English (United States)".into()),
            ],
            vec![
                SqlValue::Int(4),
                SqlValue::String("Platform".into()),
                SqlValue::Null,
                SqlValue::String(std::env::consts::ARCH.into()),
            ],
            vec![
                SqlValue::Int(16),
                SqlValue::String("ProcessorCount".into()),
                SqlValue::Int(cpus),
                SqlValue::String(cpus.to_string()),
            ],
        ];
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("Index", SqlType::Int, false),
                col("Name", SqlType::NVarChar(Some(128)), false),
                col("Internal_Value", SqlType::Int, true),
                col("Character_Value", SqlType::NVarChar(Some(256)), true),
            ],
            rows,
        }));
        Ok(())
    }
}
