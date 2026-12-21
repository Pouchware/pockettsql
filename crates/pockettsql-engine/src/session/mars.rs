//! MARS copies the default execution environment into a new batch and
//! publishes it on completion, which can be later than materialization.
//! Storage, locks and transaction viability belong to the physical session.
use super::Session;

// Keep capture, reuse and restore symmetric. In particular, date parsing
// and arithmetic must not read different options from the runtime UDFs.
macro_rules! batch_fields {
    ($($field:ident: $ty:ty),+ $(,)?) => {
        #[derive(Clone)]
        pub struct Environment {
            database: String,
            pin: Option<std::sync::Arc<()>>,
            descriptor: [u8; 8],
            depth: i32,
            $($field: $ty,)+
        }

        impl Environment {
            pub fn capture(session: &Session) -> Self {
                Self {
                    database: session.current_db(),
                    pin: session.db_pin.clone(),
                    descriptor: session.transaction_descriptor(),
                    depth: session.trancount,
                    $($field: session.$field.clone(),)+
                }
            }

            pub fn update(&mut self, session: &Session) {
                self.database.clone_from(&session.current_db_cached);
                self.pin.clone_from(&session.db_pin);
                self.descriptor = session.transaction_descriptor();
                self.depth = session.trancount;
                $(self.$field.clone_from(&session.$field);)+
            }

            pub fn apply(&self, session: &mut Session) -> Result<(), super::SqlError> {
                session.switch_database(&self.database)?;
                // Never resurrect a transaction ended by a sibling.
                if self.depth > 0 && session.transaction_descriptor() == self.descriptor {
                    session.trancount = self.depth;
                }
                if $(session.$field != self.$field)||+ {
                    $(session.$field.clone_from(&self.$field);)+
                    session.sync_runtime_set_options();
                }
                Ok(())
            }
        }
    }
}

batch_fields! {
    // A sibling must see the last completed batch, even when the
    // streaming batch has already finished writing to shared storage.
    rowcount: i32,
    last_identity: Option<i64>,
    scope_identity: Option<i64>,
    last_error: i32,
    fetch_status: i32,
    datefirst: i32,
    dateformat: String,
    language: String,
    context_info: Option<Vec<u8>>,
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
