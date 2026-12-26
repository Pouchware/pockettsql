//! Optional transaction lifecycle observation for stateful clients.
//! Capture actual transitions, including automatic rollback on errors.
use super::Session;

#[derive(Clone, Copy)]
pub enum Change {
    Begin,
    Commit,
    Rollback,
}

#[derive(Default)]
pub struct Trace {
    pub initially_active: bool,
    pub events: Vec<(usize, Change, [u8; 8])>,
    /// `None` is the collation of the server.
    pub collation: Option<&'static pockettsql_types::CollationInfo>,
    /// The metadata of CLR types names it.
    pub database: String,
    pub(in crate::session) position: usize,
    pub(in crate::session) base: usize,
}

impl Session {
    /// Scope the client-reported sibling requests to their transaction.
    /// Nested SQL and TM requests use the same physical commit boundary.
    pub fn with_mars_requests<T>(
        &mut self,
        header: Option<([u8; 8], u32)>,
        execute: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous = self.cold().pending_mars_transaction;
        self.cold_mut().pending_mars_transaction =
            header.and_then(|(id, count)| (count > 1 && id != [0; 8]).then_some(id));
        let result = execute(self);
        self.cold_mut().pending_mars_transaction = previous;
        result
    }

    pub fn observe_transactions(&mut self) {
        self.cold_mut().transaction_trace = Some(Trace {
            initially_active: self.transaction.depth() != 0,
            ..Trace::default()
        });
    }

    pub fn take_transaction_trace(&mut self) -> Trace {
        Trace {
            collation: Some(self.database_collation()),
            database: self.current_db_cached.to_string(),
            ..self
                .cold
                .as_deref_mut()
                .and_then(|c| c.transaction_trace.take())
                .unwrap_or_default()
        }
    }

    pub(in crate::session) fn record_transaction(&mut self, change: Change) {
        if let Some(c) = self.cold.as_deref_mut()
            && let Some(trace) = &mut c.transaction_trace
        {
            let descriptor = self.runtime.read().current_tx_id.to_le_bytes();
            trace.events.push((trace.position, change, descriptor));
        }
    }

    /// MARS scopes SQL-created transactions to the enclosing wire batch.
    /// A transaction inherited from a TM request belongs to the client.
    pub fn finish_mars_batch(
        &mut self,
        initial: [u8; 8],
        outputs: &mut [super::ExecOutput],
    ) -> Result<(), super::SqlError> {
        if self.transaction.depth() == 0 || self.transaction_descriptor() == initial {
            return Ok(());
        }
        use pockettsql_types::error::ErrorOrigin;
        let position = outputs.len();
        let attention = match outputs.last_mut() {
            Some(super::ExecOutput::Error(error)) if error.is_attention() => Some(error),
            _ => None,
        };
        if let Some(trace) = &mut self.cold_mut().transaction_trace {
            trace.position = position;
        }
        self.rollback_tx(None)?;
        let aborted = super::SqlError::new(
            3997,
            16,
            1,
            "A transaction that was started in a MARS batch is still active at the end of the batch. The transaction is rolled back.",
        );
        // An interrupted statement reports the batch rollback as its primary error
        // while retaining the attention origin and termination INFO. A
        // pre-execution schema wait keeps its original diagnostic.
        if let Some(error) = attention {
            if error.origin != ErrorOrigin::SchemaAttention {
                *error = aborted.with_origin(error.origin);
            }
            Ok(())
        } else {
            Err(aborted)
        }
    }

    pub fn can_execute_without_transaction(&self) -> bool {
        self.transaction.depth() == 0 && !self.implicit_transactions
    }
}
