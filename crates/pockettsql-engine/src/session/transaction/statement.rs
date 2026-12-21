//! Decide implicit scope and storage requirements before dispatch.
use super::*;

fn stmt_starts_implicit_tx(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Insert(_)
        | Stmt::Update(_)
        | Stmt::Delete(_)
        | Stmt::Merge(_)
        | Stmt::TruncateTable { .. } => true,
        // An explicit SQL BEGIN nests inside the unnamed implicit transaction.
        // Driver BEGIN is a separate protocol request, not an SQL statement.
        Stmt::BeginTran { .. } => true,
        Stmt::Select(sel) => table_access::Access::default().select(sel),
        Stmt::SelectAssign(sel) => table_access::Access::default().assignment(sel),
        Stmt::SetVar { value, .. } => table_access::Access::default().expr(value),
        Stmt::Declare(vars) => vars.iter().filter_map(|v| v.init.as_ref())
            .any(|e| table_access::Access::default().expr(e)),
        _ => {
            stmt_is_ddl_like(stmt)
                && !matches!(
                    stmt,
                    Stmt::CreateDatabase { .. }
                        | Stmt::DropDatabase { .. }
                        | Stmt::AlterDatabase { .. }
                )
        }
    }
}

impl Session {
    pub(in crate::session) fn prepare_statement_transaction(&mut self, stmt: &Stmt) -> Result<(), SqlError> {
        if !(self.showplan_text || self.showplan_xml || self.showplan_all)
            && self.implicit_transactions && self.transaction.depth() == 0 && stmt_starts_implicit_tx(stmt) {
            self.begin_tx()?;
            // Implicit BEGIN has no SQL text in the enclosing request.
            if self.in_execute_batch && self.replay_enabled() {
                self.journal_request(&self.current_db(), "BEGIN TRANSACTION;", false)?;
            }
        }
        // SQLite TEMP writes need rollback scope, but reserving the main
        // writer here would block unrelated DDL on every other connection.
        if self.transaction.depth() > 0 && !self.transaction.storage_active() {
            let target = match stmt {
                Stmt::Insert(i) => Some(&i.table),
                Stmt::Update(u) => Some(&u.target),
                Stmt::Delete(d) => Some(&d.target),
                _ => None,
            };
            if target.is_some_and(|name| name.parts.len() == 1
                && name.table_name().starts_with('#') && !name.table_name().starts_with("##")) {
                self.materialize_storage(false)?;
            }
        }
        if self.transaction.depth() > 0
            && !self.transaction.storage_active()
            && !matches!(
                stmt,
                Stmt::Select(_)
                    | Stmt::Insert(_)
                    | Stmt::Update(_)
                    | Stmt::Delete(_)
                    | Stmt::BeginTran { .. }
                    | Stmt::CommitTran { .. }
                    | Stmt::RollbackTran { .. }
                    | Stmt::SaveTran { .. }
                    | Stmt::WaitForDelay(_)
                    | Stmt::WaitForTime(_)
                    | Stmt::SetOption(_)
                    | Stmt::SetVar { .. }
                    | Stmt::SelectAssign(_)
                    | Stmt::Declare(_)
                    | Stmt::DeclareTable { .. }
                    | Stmt::Print(_)
                    | Stmt::If { .. }
                    | Stmt::While { .. }
                    | Stmt::BeginEnd(_)
                    | Stmt::TryCatch { .. }
                    | Stmt::Return(_)
                    | Stmt::Break
                    | Stmt::Continue
                    | Stmt::Goto(_)
                    | Stmt::Label(_)
                    | Stmt::Throw(_)
                    | Stmt::RaisError { .. }
                    | Stmt::NoOp
            )
        {
            self.materialize_tx_to_sqlite()?;
        }
        Ok(())
    }
}
