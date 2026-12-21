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
    pub(super) position: usize,
    pub(super) base: usize,
}

impl Session {
    pub fn observe_transactions(&mut self) {
        self.transaction_trace = Some(Trace {
            initially_active: self.trancount != 0,
            ..Trace::default()
        });
    }

    pub fn take_transaction_trace(&mut self) -> Trace {
        self.transaction_trace.take().unwrap_or_default()
    }

    pub(super) fn record_transaction(&mut self, change: Change) {
        if let Some(trace) = &mut self.transaction_trace {
            let descriptor = self.runtime.read().current_tx_id.to_le_bytes();
            trace.events.push((trace.position, change, descriptor));
        }
    }

    pub fn can_execute_without_transaction(&self) -> bool {
        self.trancount == 0 && !self.implicit_transactions
    }
}
