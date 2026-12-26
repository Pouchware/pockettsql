//! MARS copies the default execution environment into a new batch and
//! publishes it on completion, which can be later than materialization.
//! Storage, locks and transaction viability belong to the physical session.
use super::Session;

// Keep capture, reuse and restore symmetric. In particular, date parsing
// and arithmetic must not read different options from the runtime UDFs.
macro_rules! batch_fields {
    (hot { $($hfield:ident: $hty:ty),+ $(,)? } cold { $($cfield:ident: $cty:ty),+ $(,)? }) => {
        #[derive(Clone)]
        pub struct Environment {
            database: String,
            pin: Option<std::sync::Arc<()>>,
            descriptor: [u8; 8],
            depth: i32,
            $($hfield: $hty,)+
            $($cfield: $cty,)+
        }

        impl Environment {
            pub fn capture(session: &Session) -> Self {
                let cold = session.cold();
                Self {
                    database: session.current_db(),
                    pin: session.db_pin.clone(),
                    descriptor: session.transaction_descriptor(),
                    depth: session.transaction.depth(),
                    $($hfield: session.$hfield.clone(),)+
                    $($cfield: cold.$cfield.clone(),)+
                }
            }

            pub fn update(&mut self, session: &Session) {
                let cold = session.cold();
                self.database.clear();
                self.database.push_str(&session.current_db_cached);
                self.pin.clone_from(&session.db_pin);
                self.descriptor = session.transaction_descriptor();
                self.depth = session.transaction.depth();
                $(self.$hfield.clone_from(&session.$hfield);)+
                $(self.$cfield.clone_from(&cold.$cfield);)+
            }

            pub fn apply(&self, session: &mut Session) -> Result<(), super::SqlError> {
                session.switch_database(&self.database)?;
                // Never resurrect a transaction ended by a sibling.
                session.restore_transaction_depth(self.descriptor, self.depth);
                let hot_changed = $(session.$hfield != self.$hfield)||+;
                let cold_changed = {
                    let cold = session.cold();
                    $(cold.$cfield != self.$cfield)||+
                };
                if hot_changed || cold_changed {
                    $(session.$hfield.clone_from(&self.$hfield);)+
                    if cold_changed {
                        let cold = session.cold_mut();
                        $(cold.$cfield.clone_from(&self.$cfield);)+
                    }
                    session.sync_runtime_set_options();
                }
                Ok(())
            }
        }
    }
}

batch_fields! {
    hot {
        // A sibling must see the last completed batch, even when the
        // streaming batch has already finished writing to shared storage.
        rowcount: i32,
        last_error: i32,
        datefirst: i32,
        lock_timeout_ms: i64,
        deadlock_priority: i8,
        textsize: i64,
        rowcount_limit: i64,
        nocount: bool,
        xact_abort: bool,
        implicit_transactions: bool,
        ansi_nulls: bool,
        concat_null_yields_null: bool,
        quoted_identifier: bool,
        arithabort: bool,
        arithignore: bool,
        ansi_warnings: bool,
        ansi_padding: bool,
        ansi_null_dflt_on: bool,
        cursor_close_on_commit: bool,
        numeric_roundabort: bool,
        stats_io: bool,
        stats_time: bool,
    }
    cold {
        last_identity: Option<i64>,
        scope_identity: Option<i64>,
        fetch_status: i32,
        dateformat: String,
        language: String,
        context_info: Option<Vec<u8>>,
    }
}
