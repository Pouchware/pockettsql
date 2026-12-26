//! Classify a runtime failure before deciding how its caller handles it.
//! Compilation failures and connection attention have separate boundaries.
use super::*;
use pockettsql_types::error::ErrorOrigin;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Disposition {
    Continue,
    EndBatch,
    Rollback,
}

#[derive(Debug, Clone, Copy)]
pub(in crate::session) struct StatementFailure {
    disposition: Disposition,
    doom_if_caught: bool,
    report_statement_end: bool,
    inside_trigger: bool,
}

impl StatementFailure {
    pub(in crate::session) fn with_rollback(self) -> Self {
        Self { disposition: Disposition::Rollback, ..self }
    }

    /// A trigger reports the end of each statement, not only of DML, and
    /// also when XACT_ABORT ends the batch.
    pub(in crate::session) fn in_trigger(mut self, inside: bool, error: &SqlError) -> Self {
        self.inside_trigger = inside;
        self.report_statement_end |= inside && !error.aborts_batch
            && is_statement_terminating_error(error.number, true)
            && !matches!(error.number, 241 | 245 | 8114 | 8169);
        self
    }

    pub(in crate::session) fn diagnostic(self, error: SqlError) -> SqlError {
        if self.report_statement_end && matches!(error.origin, ErrorOrigin::Engine | ErrorOrigin::StorageLock) {
            pockettsql_types::hierarchy::in_write(error.with_origin(ErrorOrigin::Dml))
        } else if self.inside_trigger && self.report_statement_end
            && error.origin == ErrorOrigin::Projection && error.trailing_info.is_none()
        {
            let mut end = SqlError::new(3621, 0, 0, "The statement has been terminated.");
            end.line = error.line;
            end.procedure = error.procedure.clone();
            let mut error = error;
            error.trailing_info = Some(Box::new(end));
            error
        } else {
            error
        }
    }
}

#[derive(Clone, Copy)]
struct Policy {
    ansi_warnings: bool,
    arithabort: bool,
    xact_abort: bool,
}

impl Policy {
    fn classify(self, error: &SqlError, is_dml: bool) -> StatementFailure {
        let runtime = matches!(error.origin,
            ErrorOrigin::Engine | ErrorOrigin::StorageLock | ErrorOrigin::Dml | ErrorOrigin::Projection
                | ErrorOrigin::ExecutedRow);
        // THROW without arguments keeps the number, and always ends the batch.
        let thrown = error.origin == ErrorOrigin::Throw;
        let is_dml = is_dml || thrown;
        let conversion = (runtime || thrown || error.origin == ErrorOrigin::ColumnRewrite) && matches!(error.number, 241 | 245 | 8114 | 8169)
            || runtime && matches!(error.number, 235 | 281 | 4199 | 8672 | 9400..=9499 | 13607..=13609 | 13611..=13613 | 13621..=13625 | 13638);
        let arithmetic = runtime && matches!(error.number, 220 | 248 | 8115 | 8134)
            && self.arithabort && !self.ansi_warnings;
        // A constraint whose keys do not exist ends the transaction. One that is
        // written wrong only ends the batch.
        let (refused_constraint, wrong_constraint) = match error.origin {
            ErrorOrigin::ConstraintCreation { summary_state, .. } => (summary_state == 1, summary_state == 0),
            _ => (false, error.number == 1750 && error.state == 0),
        };
        let schema_exists = error.number == 2760 && error.last_number() == 2759;
        // A read-only database: DROP only ends the statement.
        let refused_drop = error.number == 3906 && error.origin == ErrorOrigin::ExecutedRow;
        let ends_transaction = refused_constraint
            || (!refused_drop && !wrong_constraint && !schema_exists && !(error.number == 2714 && error.state == 8)
                && is_batch_txn_aborting_error(error.number, is_dml));
        let abort = error.aborts_batch || conversion || arithmetic || error.origin == ErrorOrigin::SchemaChangeTimeout
            || (self.xact_abort && !ignore_xact_abort_error(error));
        let disposition = if abort || ends_transaction {
            Disposition::Rollback
        } else if wrong_constraint {
            Disposition::EndBatch
        } else if error.origin == ErrorOrigin::RaiseError
            || (runtime && error.number == 1222)
            || refused_drop
            || (error.in_function && !thrown)
            || (error.origin == ErrorOrigin::ExecutedRow && error.number == 257)
            // Only the argument of a procedure has the wrong type; elsewhere the statement does not compile.
            || (matches!(error.origin, ErrorOrigin::ParameterBinding | ErrorOrigin::ExecutedRow) && error.number == 206)
            || (runtime && matches!(error.number, 214 | 536) && error.is_raised_by_a_row())
            || (!thrown && (error.number == 3930 || (error.number == 2714 && error.state == 8) || is_statement_terminating_error(error.number, is_dml)))
        {
            Disposition::Continue
        } else {
            Disposition::EndBatch
        };
        StatementFailure {
            disposition,
            // A caught RAISERROR under XACT_ABORT differs from an uncaught one.
            doom_if_caught: abort || (error.number != 3726 && ends_transaction)
                || (self.xact_abort && error.severity == 15)
                || matches!(error.number, 218 | 3727 | 9400)
                || (error.origin == ErrorOrigin::ExecutedRow && error.number == 213)
                || error.number == 266
                || (self.xact_abort && (error.number == 3701 || error.origin == ErrorOrigin::RaiseError)),
            report_statement_end: is_dml && error.number != 3930 && disposition != Disposition::Rollback,
            inside_trigger: false,
        }
    }

}

/// Matches Babelfish `err_handler.c::is_xact_abort_txn_compilation_error`:
/// compile-time errors that roll back an open transaction when `SET XACT_ABORT ON`.
pub(super) fn is_xact_abort_txn_compilation_error(num: i32) -> bool {
    matches!(num, 2747 | 8159 | 11717 | 16948)
}

impl Session {
    // Direct RPC binding can fail before there is a statement to dispatch.
    // SQL EXEC inside TRY uses the enclosing statement's handler instead.
    pub(in crate::session) fn finish_rpc_transaction(
        &mut self,
        result: Result<(), SqlError>,
        outputs: &[ExecOutput],
    ) -> Result<(), SqlError> {
        if let Err(error) = result {
            if error.origin == ErrorOrigin::ParameterBinding {
                let failure = self.statement_failure(&error, false);
                self.apply_uncaught_failure(failure)?;
            }
            return Err(error);
        }
        self.finish_transaction_request(outputs)
    }

    pub(in crate::session) fn apply_caught_failure(&mut self, error: &SqlError) {
        if self.statement_failure(error, error.origin == ErrorOrigin::Dml).doom_if_caught {
            self.transaction.doom();
        }
    }

    /// Whether the error ends only the procedure or the dynamic batch in
    /// which it occurs, so that the caller continues.
    pub(in crate::session) fn ends_scope_only(&self, error: &SqlError) -> bool {
        let ends_batch = matches!(error.number, 0 | 1088 | 4701 | 50000..);
        let in_scope = matches!(error.origin, ErrorOrigin::Engine | ErrorOrigin::Dml | ErrorOrigin::ConstraintCreation { .. })
            || error.number == 1752;
        if self.cold().try_depth > 0 || (self.archiving_suppressed && self.replication_suppressed) || !in_scope || ends_batch {
            return false;
        }
        // A text that does not compile never ends the transaction of its caller.
        error.severity == 15
            || (!error.xact_abort.unwrap_or(self.xact_abort)
                && ((error.number == 2714 && error.state != 6) || self.statement_failure(error, false).disposition == Disposition::EndBatch))
    }

    pub(in crate::session) fn may_continue_after(&self, failure: StatementFailure) -> bool {
        // Replay must stop before a later COMMIT can expose a failed entry's prefix.
        // An error in a function ends the statement that calls it.
        self.cold().try_depth == 0 && self.cold().function_depth == 0 && !(self.archiving_suppressed && self.replication_suppressed)
            && failure.disposition == Disposition::Continue
    }


    pub(in crate::session) fn statement_failure(&self, error: &SqlError, is_dml: bool) -> StatementFailure {
        Policy {
            ansi_warnings: self.ansi_warnings,
            arithabort: self.arithabort,
            xact_abort: error.xact_abort.unwrap_or(self.xact_abort),
        }.classify(error, is_dml)
    }

    pub(in crate::session) fn apply_uncaught_failure(&mut self, failure: StatementFailure) -> Result<(), SqlError> {
        if self.cold().try_depth == 0 && self.transaction.depth() > 0 && failure.disposition == Disposition::Rollback {
            self.rollback_after_error()?;
        }
        Ok(())
    }
}

/// Matches Babelfish `err_handler.c::is_ignorable_error` (statement-terminating errors).
/// Note: Error 547 is statement-terminating only for DML (`INSERT`/`UPDATE`/`DELETE`);
/// for DDL (e.g. `ALTER TABLE ADD CONSTRAINT`) it is transaction-aborting.
pub(in crate::session) fn is_statement_terminating_error(num: i32, is_dml: bool) -> bool {
    if num == 547 {
        return is_dml;
    }
    matches!(
        num,
        155 | 201 | 214 | 220 | 229 | 230 | 232 | 241 | 242 | 244 | 245 | 248 | 266 | 296 | 306 | 477 | 512 | 515
            | 226 | 2501 | 3021 | 6115 | 7997 | 15023
            | 517 | 535 | 537 | 544 | 545 | 550 | 574 | 1801 | 2601 | 2627 | 2628 | 2732 | 2787
            | 2740 | 2812 | 3701 | 3705 | 3902 | 3903 | 3914 | 6106 | 6401 | 6602 | 6603 | 6607 | 6615 | 8114 | 8115 | 8134 | 8143 | 8144 | 8145
            | 8146 | 8152 | 8164 | 8169 | 8179 | 9809 | 9810 | 9812 | 9818 | 9819 | 9820 | 9828 | 13600 | 13605 | 15003 | 15151 | 15247 | 16905 | 16911 | 16915..=16917 | 16924 | 16925
            | 16929 | 16931..=16933 | 16947 | 16950 | 6522
    )
}

/// Matches Babelfish `err_handler.c::is_batch_txn_aborting_error`:
/// errors that abort the batch AND roll back the active transaction even when `XACT_ABORT` is OFF.
fn is_batch_txn_aborting_error(num: i32, is_dml: bool) -> bool {
    if num == 547 {
        return !is_dml;
    }
    matches!(
        num,
        217..=219 | 222 | 289 | 293 | 556 | 628 | 911 | 1088 | 1205 | 1505 | 1701 | 1715 | 1718 | 1750 | 1765 | 1767 | 1768 | 1778 | 1946
            | 2714 | 3609 | 3906 | 3915 | 3916 | 3616 | 3623 | 3723 | 3726 | 3728 | 3729 | 3732 | 4514 | 4708 | 4712
            | 1902 | 1911 | 1913 | 1919 | 2706 | 2727 | 2760 | 4506 | 4511 | 4913 | 4916 | 4917 | 4922..=4924 | 5074 | 15217 | 15517
            | 4701 | 4901 | 4920 | 4936 | 4996..=4998 | 8106 | 8107 | 9441 | 9451 | 10610 | 11700 | 11701 | 11702 | 11703
            | 11705 | 11706 | 11708 | 15226
    )
}

/// Matches Babelfish `err_handler.c::ignore_xact_abort_error`:
/// errors that do NOT trigger transaction rollback even when `SET XACT_ABORT ON`.
fn ignore_xact_abort_error(err: &SqlError) -> bool {
    use pockettsql_types::error::ErrorOrigin;
    match err.origin {
        ErrorOrigin::Throw => return false,
        // WITH LOG is missing: the server raises this one itself.
        ErrorOrigin::RaiseError => return err.number != 2754,
        ErrorOrigin::SchemaProbeTimeout { .. } | ErrorOrigin::SchemaChangeTimeout | ErrorOrigin::Engine | ErrorOrigin::ParameterBinding | ErrorOrigin::ConstraintCreation { .. } | ErrorOrigin::SchemaAttention | ErrorOrigin::Attention { .. } | ErrorOrigin::Dml | ErrorOrigin::StorageLock | ErrorOrigin::ColumnRewrite | ErrorOrigin::Projection | ErrorOrigin::ExecutedRow => {}
    }
    let num = err.number;
    matches!(
        num,
        129 | 132 | 133 | 134 | 135 | 136 | 141 | 153 | 180 | 266 | 487 | 1034 | 1049 | 2787
            | 3701 | 10727 | 10733 | 11555 | 11709 | 15003
    ) || num >= 50000
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statement_and_transaction_boundaries() {
        for ansi_warnings in [false, true] {
            for arithabort in [false, true] {
                for xact_abort in [false, true] {
                    let policy = Policy { ansi_warnings, arithabort, xact_abort };
                    for (number, abort) in [
                        (245, true), (241, true), (8114, true), (8169, true),
                        (2627, xact_abort), (515, xact_abort),
                        (8134, xact_abort || (arithabort && !ansi_warnings)),
                        (8115, xact_abort || (arithabort && !ansi_warnings)),
                    ] {
                        let error = SqlError::new(number, 16, 1, "test");
                        let failure = policy.classify(&error, true);
                        assert_eq!(failure.disposition, if abort { Disposition::Rollback } else { Disposition::Continue });
                        assert_eq!(failure.doom_if_caught, abort);
                        assert_eq!(failure.diagnostic(error).origin == ErrorOrigin::Dml, !abort);
                    }
                }
            }
        }
    }

    #[test]
    fn lock_timeouts_depend_on_request_phase() {
        let policy = Policy { ansi_warnings: true, arithabort: true, xact_abort: false };
        let row = SqlError::lock_timeout(false);
        let bind = SqlError::lock_timeout(true)
            .with_origin(ErrorOrigin::SchemaProbeTimeout { local_binding: true });
        let change = SqlError::lock_timeout(true).with_origin(ErrorOrigin::SchemaChangeTimeout);
        assert_eq!(policy.classify(&row, true).disposition, Disposition::Continue);
        assert_eq!(policy.classify(&row, false).disposition, Disposition::Continue);
        assert_eq!(policy.classify(&bind, false).disposition, Disposition::EndBatch);
        assert!(policy.classify(&change, false).doom_if_caught);
        assert_eq!(policy.classify(&change, false).disposition, Disposition::Rollback);
        let abort = Policy { xact_abort: true, ..policy };
        for error in [row, bind, change] {
            assert_eq!(abort.classify(&error, false).disposition, Disposition::Rollback);
        }
    }

    #[test]
    fn origin_and_statement_kind_affect_disposition() {
        let policy = Policy { ansi_warnings: true, arithabort: true, xact_abort: true };
        let raised = SqlError::new(50001, 16, 1, "user").with_origin(ErrorOrigin::RaiseError);
        let failure = policy.classify(&raised, false);
        assert_eq!(failure.disposition, Disposition::Continue);
        assert!(failure.doom_if_caught);
        let thrown = raised.with_origin(ErrorOrigin::Throw);
        assert_eq!(policy.classify(&thrown, false).disposition, Disposition::Rollback);
        let policy = Policy { xact_abort: false, ..policy };
        let conversion = SqlError::new(8114, 16, 5, "conversion");
        assert_eq!(policy.classify(&conversion, false).disposition, Disposition::Rollback);
        let binding = conversion.with_origin(ErrorOrigin::ParameterBinding);
        assert_eq!(policy.classify(&binding, false).disposition, Disposition::Continue);
        assert!(!policy.classify(&binding, false).doom_if_caught);
        let violation = SqlError::new(547, 16, 1, "constraint");
        assert_eq!(policy.classify(&violation, true).disposition, Disposition::Continue);
        assert_eq!(policy.classify(&violation, false).disposition, Disposition::Rollback);
    }
}

#[cfg(test)]
#[test]
fn rpc_entry_points_apply_binding_policy_before_returning_an_error() {
    let engine = crate::Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    session.execute_batch("CREATE PROCEDURE dbo.bind_float @x float AS SELECT @x").unwrap();
    for wire in [false, true] {
        for abort in [false, true] {
            session.execute_batch(if abort { "SET XACT_ABORT ON" } else { "SET XACT_ABORT OFF" }).unwrap();
            session.begin_tx().unwrap();
            let call = RpcCall {
                proc_name: "dbo.bind_float".into(),
                proc_id: None,
                params: vec![RpcParam::simple(
                    Some("@x".into()), SqlValue::String("bad".into()), SqlType::VarChar(Some(32)), false,
                )],
            };
            let err = if wire {
                let mut outputs = session.execute_rpc_wire(call).unwrap();
                let Some(ExecOutput::Error(err)) = outputs.pop() else { panic!("expected binding error") };
                err
            } else {
                session.execute_rpc(call).unwrap_err()
            };
            assert_eq!(err.number, 8114);
            assert_eq!(session.transaction.depth(), i32::from(!abort));
            assert_eq!(session.transaction.xact_state(), i16::from(!abort));
            if !abort { session.rollback_tx(None).unwrap(); }
        }
    }
}
