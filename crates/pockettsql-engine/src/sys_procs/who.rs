//! `sp_who` and `sp_who2`.
use pockettsql_catalog::activity::{SessionRow, Viewer};

use super::*;

fn pad(text: &str, width: usize) -> SqlValue {
    SqlValue::String(format!("{:<width$}", text.chars().take(width).collect::<String>()))
}

/// The length of the longest value, as the procedure sizes its columns.
fn widest(rows: &[SessionRow], least: usize, of: impl Fn(&SessionRow) -> &str) -> Option<u16> {
    rows.iter().map(|row| of(row).chars().count()).max().unwrap_or(0).max(least).try_into().ok()
}

impl Session {
    /// The sessions that `@loginame` selects: a login, a number or `active`.
    fn sessions_of(&self, procedure: &str, params: &[RpcParam]) -> Result<Vec<SessionRow>, SqlError> {
        let (viewer, logins) = {
            let runtime = self.runtime.read();
            let logins: Vec<String> = runtime.principals.read().logins.iter().map(|(_, name, _)| name.clone()).collect();
            (Viewer::new(&runtime), logins)
        };
        let mut rows = self.instance.activity.sessions(&viewer);
        // The procedure itself reads the list.
        for row in rows.iter_mut().filter(|row| row.id == self.session_id) {
            row.command = "SELECT".into();
        }
        let Some(wanted) = s_opt(find_param(params, "loginame", 0)) else { return Ok(rows) };
        if let Ok(id) = wanted.trim().parse::<u64>() {
            rows.retain(|row| row.id == id);
        } else if wanted.eq_ignore_ascii_case("active") {
            rows.retain(|row| row.status != "sleeping");
        } else if wanted.same_name("sa") || logins.iter().any(|login| login.same_name(&wanted)) {
            rows.retain(|row| row.login.same_name(&wanted));
        } else {
            let mut error = SqlError::new(15007, 16, 1,
                format!("'{wanted}' is not a valid login or you do not have permission."));
            error.procedure = Some(procedure.into());
            return Err(error);
        }
        Ok(rows)
    }

    pub(crate) fn run_sp_who(&self, params: &[RpcParam], outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let rows = self.sessions_of("sp_who", params)?;
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("spid", SqlType::SmallInt, false), col("ecid", SqlType::SmallInt, false),
                col("status", SqlType::NChar(30), false), col("loginame", SqlType::NVarChar(Some(128)), true),
                col("hostname", SqlType::NChar(128), false), col("blk", SqlType::Char(5), true),
                col("dbname", SqlType::NVarChar(Some(128)), true), col("cmd", SqlType::NChar(26), false),
                col("request_id", SqlType::Int, false),
            ],
            rows: rows.iter().map(|row| vec![
                SqlValue::SmallInt(row.id as i16), SqlValue::SmallInt(0),
                pad(if row.status == "running" { "runnable" } else { row.status }, 30),
                SqlValue::String(row.login.clone()), pad(&row.host, 128),
                pad(&row.wait.as_ref().map_or(0, |wait| wait.blocker).to_string(), 5),
                SqlValue::String(row.database.clone()), pad(&row.command, 26), SqlValue::Int(0),
            ]).collect(),
        }));
        Ok(())
    }

    pub(crate) fn run_sp_who2(&self, params: &[RpcParam], outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let rows = self.sessions_of("sp_who2", params)?;
        let text = |name: &str, width| col(name, SqlType::NVarChar(width), true);
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                col("SPID", SqlType::Char(5), true), text("Status", Some(30)),
                text("Login", widest(&rows, 5, |row| &row.login)), text("HostName", widest(&rows, 5, |row| &row.host)),
                col("BlkBy", SqlType::VarChar(Some(5)), false), text("DBName", widest(&rows, 6, |row| &row.database)),
                text("Command", widest(&rows, 16, |row| &row.command)),
                col("CPUTime", SqlType::VarChar(Some(5)), true), col("DiskIO", SqlType::VarChar(Some(4)), true),
                col("LastBatch", SqlType::VarChar(Some(14)), true),
                text("ProgramName", widest(&rows, 5, |row| &row.program)),
                col("SPID", SqlType::Char(5), true), col("REQUESTID", SqlType::Char(5), true),
            ],
            rows: rows.iter().map(|row| {
                let or_dot = |text: &str| SqlValue::String(if text.trim().is_empty() { "  .".into() } else { text.into() });
                // From `2024-01-02 03:04:05.000`.
                let last = format!("{}/{} {}", &row.last_batch[5..7], &row.last_batch[8..10], &row.last_batch[11..19]);
                vec![
                    pad(&row.id.to_string(), 5),
                    SqlValue::String(match row.status {
                        "running" => "RUNNABLE".into(),
                        "suspended" => "SUSPENDED".into(),
                        other => other.into(),
                    }),
                    SqlValue::String(row.login.clone()), or_dot(&row.host),
                    or_dot(&row.wait.as_ref().map(|wait| wait.blocker.to_string()).unwrap_or_default()),
                    SqlValue::String(row.database.clone()), SqlValue::String(row.command.clone()),
                    SqlValue::String("0".into()), SqlValue::String("0".into()), SqlValue::String(last),
                    SqlValue::String(row.program.clone()), pad(&row.id.to_string(), 5), pad("0", 5),
                ]
            }).collect(),
        }));
        Ok(())
    }
}
