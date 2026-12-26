//! Pure logical transaction state. Only the transaction coordinator can
//! publish lifecycle transitions after the corresponding storage operation.
use pockettsql_types::SqlError;

#[derive(Debug, Default)]
enum Phase {
    #[default]
    Idle,
    Active {
        depth: i32,
        doomed: bool,
    },
}

#[derive(Debug, Default)]
struct TxNames {
    name: Option<String>,
    marks: Vec<String>,
}

#[derive(Debug, Default)]
pub(in crate::session) struct State {
    phase: Phase,
    names: Option<Box<TxNames>>,
    storage: bool,
    writes: bool,
    ddl: bool,
    /// How many storage transactions have ended. A savepoint ends with its transaction.
    ended: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum RollbackTarget {
    Root,
    Mark(usize),
}

#[derive(Debug)]
pub(super) struct Completion {
    pub writes: bool,
    pub ddl: bool,
}

impl State {
    pub(in crate::session) fn depth(&self) -> i32 {
        match self.phase {
            Phase::Idle => 0,
            Phase::Active { depth, .. } => depth,
        }
    }

    pub(in crate::session) fn xact_state(&self) -> i16 {
        match self.phase {
            Phase::Idle => 0,
            Phase::Active { doomed: true, .. } => -1,
            Phase::Active { .. } => 1,
        }
    }

    pub(in crate::session) fn doomed(&self) -> bool {
        self.xact_state() < 0
    }

    pub(in crate::session) fn storage_active(&self) -> bool {
        self.storage
    }
    pub(in crate::session) fn set_storage_active(&mut self, active: bool) {
        self.storage = active;
    }
    pub(in crate::session) fn has_writes(&self) -> bool {
        self.writes
    }
    pub(in crate::session) fn set_writes(&mut self, writes: bool) {
        self.writes = writes;
    }
    pub(in crate::session) fn schema_changed(&self) -> bool {
        self.ddl
    }
    pub(in crate::session) fn set_ddl(&mut self, ddl: bool) {
        self.ddl = ddl;
    }
    pub(in crate::session) fn mark_count(&self) -> usize {
        self.names.as_deref().map_or(0, |n| n.marks.len())
    }

    pub(in crate::session) fn mark_write(&mut self) {
        if self.depth() > 0 {
            self.writes = true;
        }
    }

    pub(in crate::session) fn mark_ddl(&mut self) {
        self.ddl = true;
    }
    pub(in crate::session) fn catalog_refreshed(&mut self) {
        self.ddl = false;
    }

    pub(super) fn doom(&mut self) {
        if let Phase::Active { doomed, .. } = &mut self.phase {
            *doomed = true;
        }
    }

    // A failed physical rollback cannot be represented by XACT_STATE alone.
    // Without a user scope, only a full reset or disconnect may recover it.
    pub(super) fn cleanup_failed(&mut self) {
        self.storage = true;
        self.doom();
    }

    #[inline]
    pub(in crate::session) fn require_usable(&self) -> Result<(), SqlError> {
        if self.storage && matches!(self.phase, Phase::Idle) {
            return Err(SqlError::internal("Storage rollback failed. Reset or close the connection."));
        }
        Ok(())
    }

    pub(super) fn ended_count(&self) -> u64 {
        self.ended
    }

    pub(super) fn storage_started(&mut self) {
        self.storage = true;
    }
    pub(super) fn storage_ended(&mut self) {
        self.storage = false;
        self.ended += 1;
    }

    pub(super) fn require_committable(&self) -> Result<(), SqlError> {
        if self.doomed() {
            return Err(SqlError::new(
                3930,
                16,
                1,
                "The current transaction cannot be committed and cannot support operations that write to the log file. Roll back the transaction.",
            ));
        }
        Ok(())
    }

    pub(super) fn begin(&mut self, name: Option<&str>) -> Result<(), SqlError> {
        self.require_committable()?;
        match &mut self.phase {
            Phase::Idle => {
                self.phase = Phase::Active {
                    depth: 1,
                    doomed: false,
                };
                if let Some(tx_name) = name {
                    self.names.get_or_insert_with(Default::default).name = Some(tx_name.to_owned());
                } else if let Some(n) = self.names.as_deref_mut() {
                    n.name = None;
                }
            }
            Phase::Active { depth, .. } => {
                *depth = depth.checked_add(1).ok_or_else(|| {
                    SqlError::arithmetic_overflow("Transaction nesting overflow.")
                })?;
            }
        }
        Ok(())
    }

    pub(super) fn commit_nested(&mut self) -> Result<(), SqlError> {
        self.require_committable()?;
        match &mut self.phase {
            Phase::Active { depth, .. } if *depth > 1 => {
                *depth -= 1;
                Ok(())
            }
            _ => Err(SqlError::internal(
                "Nested commit requires a nested transaction.",
            )),
        }
    }

    pub(super) fn restore_batch_depth(&mut self, restored: i32) {
        if restored > 0
            && let Phase::Active { depth, .. } = &mut self.phase
        {
            *depth = restored;
        }
    }

    pub(super) fn finish(&mut self) -> Completion {
        let completed = Completion {
            writes: self.writes,
            ddl: self.ddl,
        };
        self.phase = Phase::Idle;
        self.names = None;
        self.ended += u64::from(self.storage);
        self.storage = false;
        self.writes = false;
        self.ddl = false;
        completed
    }

    pub(super) fn save(&mut self, name: &str) {
        self.names
            .get_or_insert_with(Default::default)
            .marks
            .push(super::savepoint_key(name));
    }

    pub(super) fn resolve(&self, name: &str) -> Result<RollbackTarget, SqlError> {
        if !name.is_empty()
            && let Some(n) = self.names.as_deref()
        {
            let key = super::savepoint_key(name);
            if let Some(slot) = n.marks.iter().rposition(|mark| mark == &key) {
                return Ok(RollbackTarget::Mark(slot));
            }
            if n.name.as_deref() == Some(name) {
                return Ok(RollbackTarget::Root);
            }
        }
        Err(SqlError::new(
            6401,
            16,
            if name.is_empty() { 2 } else { 1 },
            format!("Cannot roll back {name}. No transaction or savepoint of that name was found."),
        ))
    }

    /// A rollback ends its savepoint. The next one with the same name goes to
    /// the savepoint before, or fails.
    pub(super) fn rolled_back_to(&mut self, slot: usize) {
        if let Some(n) = self.names.as_deref_mut() {
            n.marks.truncate(slot);
        }
    }
}

impl State {
    pub(super) fn require_commit_scope(&self) -> Result<(), SqlError> {
        if self.depth() <= 0 {
            return Err(SqlError::new(
                3902,
                16,
                1,
                "The COMMIT TRANSACTION request has no corresponding BEGIN TRANSACTION.",
            ));
        }
        Ok(())
    }
}

impl State {
    pub(super) fn require_save_scope(&self) -> Result<(), SqlError> {
        if self.depth() <= 0 {
            return Err(SqlError::new(
                628,
                16,
                0,
                "Cannot issue SAVE TRANSACTION when there is no active transaction.",
            ));
        }
        Ok(())
    }
}

impl State {
    pub(super) fn require_rollback_scope(&self) -> Result<(), SqlError> {
        if self.depth() <= 0 {
            return Err(SqlError::new(
                3903,
                16,
                1,
                "The ROLLBACK TRANSACTION request has no corresponding BEGIN TRANSACTION.",
            ));
        }
        Ok(())
    }
}

impl State {
    /// Whether the storage transaction can end and begin again without its
    /// changes. The caller knows that these are only in temporary tables.
    pub(super) fn can_repeat_storage(&self) -> bool {
        self.storage && self.xact_state() == 1 && !self.ddl
    }

    pub(super) fn can_restart_storage(&self) -> bool {
        self.storage
            && self.xact_state() == 1
            && !self.writes
            && !self.ddl
            && self.mark_count() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_errors_are_command_specific() {
        let mut tx = State::default();
        tx.doom();
        tx.restore_batch_depth(2);
        assert_eq!(tx.require_commit_scope().unwrap_err().number, 3902);
        assert_eq!(tx.require_save_scope().unwrap_err().number, 628);
        assert_eq!(tx.require_rollback_scope().unwrap_err().number, 3903);
        assert_eq!((tx.depth(), tx.xact_state()), (0, 0));
    }

    #[test]
    fn nested_names_and_duplicate_marks_do_not_replace_the_root() {
        let mut tx = State::default();
        tx.begin(Some("Outer")).unwrap();
        assert_eq!(tx.resolve("outer").unwrap_err().number, 6401);
        assert_eq!(tx.resolve("Outer").unwrap(), RollbackTarget::Root);
        tx.save("Outer");
        tx.begin(Some("Inner")).unwrap();
        tx.save("outer  ");
        tx.save("later");
        tx.commit_nested().unwrap();
        assert_eq!(tx.resolve("Inner").unwrap_err().number, 6401);
        assert_eq!(tx.mark_count(), 3);
        assert_eq!(tx.resolve("Outer").unwrap(), RollbackTarget::Mark(1));
        tx.rolled_back_to(1);
        assert_eq!(tx.resolve("later").unwrap_err().number, 6401);
        assert_eq!(tx.resolve("Outer").unwrap(), RollbackTarget::Mark(0));
    }

    #[test]
    fn storage_restart_requires_a_clean_materialized_scope() {
        for event in [
            State::doom,
            State::mark_write,
            State::mark_ddl,
            |s: &mut State| s.save("m"),
        ] {
            let mut tx = State::default();
            tx.begin(None).unwrap();
            assert!(!tx.can_restart_storage());
            tx.storage_started();
            assert!(tx.can_restart_storage());
            event(&mut tx);
            assert!(!tx.can_restart_storage());
        }
    }

    #[test]
    fn batch_restore_preserves_doom_and_completion_clears_all_flags() {
        let mut tx = State::default();
        tx.begin(Some("old")).unwrap();
        tx.storage_started();
        tx.mark_write();
        tx.mark_ddl();
        tx.save("s");
        tx.doom();
        tx.restore_batch_depth(2);
        assert_eq!(tx.commit_nested().unwrap_err().number, 3930);
        assert_eq!((tx.depth(), tx.xact_state()), (2, -1));
        let done = tx.finish();
        assert!(done.writes && done.ddl);
        tx.restore_batch_depth(1);
        assert_eq!((tx.depth(), tx.xact_state()), (0, 0));
        tx.begin(None).unwrap();
        assert!(!tx.storage_active() && !tx.schema_changed());
        assert_eq!(tx.mark_count(), 0);
        assert!(tx.resolve("old").is_err());
        assert!(!tx.finish().writes);
    }

    #[test]
    fn bounded_transition_sequences_match_signed_depth_model() {
        // Sign encodes committability independently of the production enum.
        for mut path in 0..4usize.pow(7) {
            let mut tx = State::default();
            let mut model = 0_i32;
            for _ in 0..7 {
                match path % 4 {
                    0 => {
                        assert_eq!(tx.begin(None).is_ok(), model >= 0);
                        if model >= 0 {
                            model += 1;
                        }
                    }
                    1 => {
                        if model == 1 {
                            tx.finish();
                            model = 0;
                        } else {
                            assert_eq!(tx.commit_nested().is_ok(), model > 1);
                            if model > 1 {
                                model -= 1;
                            }
                        }
                    }
                    2 => {
                        tx.doom();
                        model = -model.abs();
                    }
                    _ => {
                        tx.finish();
                        model = 0;
                    }
                }
                assert_eq!(
                    (tx.depth(), i32::from(tx.xact_state())),
                    (model.abs(), model.signum())
                );
                path /= 4;
            }
        }
    }
}
