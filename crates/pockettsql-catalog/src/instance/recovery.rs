use super::*;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Phase {
    Waiting = 1,
    Applying = 2,
}

const RESTORE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

fn catalog_error(e: rusqlite::Error) -> SqlError {
    SqlError::internal(format!("Restore state catalog: {e}"))
}

impl Instance {
    // Exclude other restores, DROP and RENAME while a target is replaced.
    // Archived SQL can attempt a catalog operation on this same thread, so
    // the wait is bounded instead of deadlocking.
    pub fn acquire_restore(&self) -> Result<parking_lot::RwLockWriteGuard<'_, ()>, SqlError> {
        self.restore_lock
            .try_write_for(RESTORE_WAIT)
            .ok_or_else(|| SqlError::internal("Restore operation already active"))
    }

    // Catalog changes only conflict with a restore, not with each other.
    pub(super) fn exclude_restore(&self) -> Result<parking_lot::RwLockReadGuard<'_, ()>, SqlError> {
        self.restore_lock
            .try_read_for(RESTORE_WAIT)
            .ok_or_else(|| SqlError::internal("Restore operation already active"))
    }

    pub(super) fn load_restore_state(&self, master: &Connection) -> Result<(), SqlError> {
        let exists: bool = master.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('__master_databases') WHERE name='restore_phase')",
            [], |r| r.get(0)).map_err(catalog_error)?;
        if !exists {
            master.execute("ALTER TABLE __master_databases ADD COLUMN restore_phase INTEGER NOT NULL DEFAULT 0 CHECK(restore_phase IN (0,1,2))", []).map_err(catalog_error)?;
        }
        self.load_restore_state_fast(master)
    }

    pub(super) fn load_restore_state_fast(&self, master: &Connection) -> Result<(), SqlError> {
        let mut stmt = master
            .prepare("SELECT name, restore_phase FROM __master_databases WHERE restore_phase<>0")
            .map_err(catalog_error)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(catalog_error)?;
        let mut phases = self.restoring_dbs.write();
        for row in rows {
            let (name, phase) = row.map_err(catalog_error)?;
            phases.insert(
                name.to_ascii_lowercase(),
                match phase {
                    1 => Phase::Waiting,
                    2 => Phase::Applying,
                    _ => return Err(SqlError::internal("Invalid persisted restore phase")),
                },
            );
        }
        Ok(())
    }

    /// Hold for the lifetime of a session database binding or attachment.
    /// The read guard pairs with record_restore_state's write guard: nobody
    /// can enter between its exclusive-access check and publishing Applying.
    pub fn pin_database(&self, db: &str) -> Result<Arc<()>, SqlError> {
        let key = db.to_ascii_lowercase();
        let phases = self.restoring_dbs.read();
        if phases.contains_key(&key) {
            return Err(SqlError::new(
                927,
                14,
                2,
                format!("Database '{db}' cannot be opened. It is in the middle of a restore."),
            ));
        }
        let mut users = self.db_users.lock();
        if let Some(pin) = users.get(&key).and_then(std::sync::Weak::upgrade) {
            return Ok(pin);
        }
        // Failed opens of arbitrary database names must not grow the map.
        if users.len() >= 64 {
            users.retain(|_, weak| weak.strong_count() != 0);
        }
        let pin = Arc::new(());
        users.insert(key, Arc::downgrade(&pin));
        Ok(pin)
    }

    /// Call while holding restoring_dbs exclusively to exclude new bindings.
    pub(super) fn has_database_users(&self, key: &str) -> bool {
        self.db_users
            .lock()
            .get(key)
            .is_some_and(|pin| pin.strong_count() != 0)
    }

    pub fn is_database_restoring(&self, db: &str) -> bool {
        self.restoring_dbs
            .read()
            .contains_key(&db.to_ascii_lowercase())
    }

    pub fn check_restore_ready(&self, db: &str) -> Result<(), SqlError> {
        if self.restoring_dbs.read().get(&db.to_ascii_lowercase()) == Some(&Phase::Applying) {
            return Err(SqlError::internal(
                "Incomplete restore. Restart from a full backup.",
            ));
        }
        Ok(())
    }

    pub fn mark_restore_in_progress(&self, db: &str) -> Result<(), SqlError> {
        self.record_restore_state(db, Some(Phase::Applying))
    }

    pub fn finish_restore(&self, db: &str, recover: bool) -> Result<(), SqlError> {
        self.record_restore_state(db, (!recover).then_some(Phase::Waiting))
    }

    fn record_restore_state(&self, db: &str, phase: Option<Phase>) -> Result<(), SqlError> {
        let master = self.open_internal_master_db()?;
        let key = db.to_ascii_lowercase();
        let mut phases = self.restoring_dbs.write();
        if phase == Some(Phase::Applying) && self.has_database_users(&key) {
            return Err(SqlError::new(
                3101,
                16,
                1,
                "Exclusive access could not be obtained because the database is in use.",
            ));
        }
        let changed = master
            .execute(
                "UPDATE __master_databases SET restore_phase=?1 WHERE name=?2",
                params![phase.map_or(0, |p| p as i64), db],
            )
            .map_err(catalog_error)?;
        if changed != 1 {
            return Err(SqlError::database_not_found(db));
        }
        if let Some(p) = phase {
            phases.insert(key, p);
        } else {
            phases.remove(&key);
        }
        Ok(())
    }
}
