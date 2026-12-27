use super::*;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Phase {
    Waiting = 1,
    Applying = 2,
}

#[derive(Clone)]
pub(super) struct DbAccessHandle {
    pub(super) revoked: Arc<AtomicBool>,
    pub(super) cancel_flag: Arc<AtomicBool>,
}

#[derive(Default)]
pub(super) struct DbAccessEntry {
    pub(super) holders: HashMap<u64, (std::sync::Weak<()>, DbAccessHandle)>,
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

    /// Atomically validate restore state, online state, `SINGLE_USER` (924), and
    /// `RESTRICTED_USER` (916), and register `spid` as an active holder of `canonical_db`.
    /// The returned `Arc<()>` serves as an RAII pin: once every reference owned by
    /// `spid` for this database is dropped, `Weak::strong_count()` becomes 0 and the
    /// slot is immediately free.
    pub fn acquire_db_access(
        &self,
        canonical_db: &str,
        spid: u64,
        login_name: &str,
        revoked: &Arc<AtomicBool>,
        cancel_flag: &Arc<AtomicBool>,
    ) -> Result<Arc<()>, SqlError> {
        if spid == 0 {
            return self.pin_database(canonical_db);
        }
        let key = canonical_db.to_ascii_lowercase();
        let exempt_user_access = key == "master" || key == "tempdb";
        let mut checked_db_owner: Option<bool> = None;

        loop {
            let need_db_owner_check = {
                let phases = self.restoring_dbs.read();
                if phases.contains_key(&key) {
                    return Err(SqlError::new(
                        927,
                        14,
                        2,
                        format!(
                            "Database '{canonical_db}' cannot be opened. It is in the middle of a restore."
                        ),
                    ));
                }
                let mut access = self.db_access.lock();
                if self.database_options.get(&key, "state").as_deref() == Some("6") {
                    return Err(SqlError::new(
                        942,
                        14,
                        4,
                        format!("Database '{canonical_db}' cannot be opened because it is offline."),
                    ));
                }
                let entry = access.entry(key.clone()).or_default();
                entry.holders.retain(|_, (weak, _)| weak.strong_count() > 0);

                // Re-entry by the same SPID that already holds a live unrevoked pin
                // (e.g. enlisted transaction DB, attached DB, or returning from cross-DB call).
                if let Some((weak, handle)) = entry.holders.get(&spid)
                    && !handle.revoked.load(Ordering::Acquire)
                    && let Some(existing) = weak.upgrade()
                {
                    return Ok(existing);
                }

                let mut need_owner = false;
                if !exempt_user_access {
                    match self.database_options.get(&key, "user_access").as_deref() {
                        Some("1") => {
                            if entry
                                .holders
                                .iter()
                                .any(|(&other_spid, (w, _))| other_spid != spid && w.strong_count() > 0)
                            {
                                return Err(SqlError::new(
                                    924,
                                    14,
                                    1,
                                    format!(
                                        "Database '{canonical_db}' is already open and can only have one user at a time."
                                    ),
                                ));
                            }
                        }
                        Some("2") => {
                            let login_lower = login_name.to_ascii_lowercase();
                            let fast_allowed = login_lower == "sa"
                                || self
                                    .server_principals
                                    .read()
                                    .memberships
                                    .iter()
                                    .any(|(role, member)| {
                                        member == &login_lower
                                            && (role == "sysadmin" || role == "dbcreator")
                                    });
                            if !fast_allowed {
                                match checked_db_owner {
                                    Some(true) => {}
                                    Some(false) => {
                                        return Err(SqlError::new(
                                            916,
                                            14,
                                            1,
                                            format!(
                                                "The server principal \"{login_name}\" is not able to access the database \"{canonical_db}\" under the current security context."
                                            ),
                                        ));
                                    }
                                    None => {
                                        need_owner = true;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }

                if !need_owner {
                    let pin = Arc::new(());
                    entry.holders.insert(
                        spid,
                        (
                            Arc::downgrade(&pin),
                            DbAccessHandle {
                                revoked: Arc::clone(revoked),
                                cancel_flag: Arc::clone(cancel_flag),
                            },
                        ),
                    );
                    if access.len() >= 64 {
                        access.retain(|_, e| {
                            e.holders.retain(|_, (w, _)| w.strong_count() > 0);
                            !e.holders.is_empty()
                        });
                    }
                    return Ok(pin);
                }
                need_owner
            };

            if need_db_owner_check {
                checked_db_owner = Some(self.is_login_db_owner_or_member(canonical_db, login_name));
            }
        }
    }

    /// Take and clear any pending database eviction notifications for `spid`.
    pub fn take_evicted_dbs(&self, spid: u64) -> Vec<(String, i32)> {
        self.evicted_sessions
            .lock()
            .remove(&spid)
            .unwrap_or_default()
    }

    /// Remove any leftover eviction records for `spid` when a session closes.
    pub fn clear_session_evictions(&self, spid: u64) {
        self.evicted_sessions.lock().remove(&spid);
    }

    /// Return the owner login name recorded in `__master_databases.owner_name`.
    pub fn database_owner(&self, canonical_db: &str) -> Option<String> {
        let master = self.open_internal_master_db().ok()?;
        master
            .query_row(
                "SELECT owner_name FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![canonical_db],
                |r| r.get::<_, String>(0),
            )
            .ok()
    }

    /// Whether `login_name` is the database owner (`__master_databases.owner_name`)
    /// or maps to a member (directly or transitively) of the `db_owner` role in `canonical_db`.
    pub fn is_login_db_owner_or_member(&self, canonical_db: &str, login_name: &str) -> bool {
        if self
            .database_owner(canonical_db)
            .is_some_and(|owner| owner.eq_ignore_ascii_case(login_name))
        {
            return true;
        }
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(canonical_db, "sa")));
        let Ok(conn) = self.open_raw_db(canonical_db, rt) else {
            return false;
        };
        conn.query_row(
            "WITH RECURSIVE roles(pid) AS (
                SELECT u.principal_id
                FROM __sys_principals u
                WHERE u.type = 'S'
                  AND (
                      u.login_name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                      OR (u.login_name IS NULL AND u.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS)
                  )
                UNION
                SELECT rm.role_principal_id
                FROM __sys_role_members rm
                JOIN roles ON roles.pid = rm.member_principal_id
            )
            SELECT EXISTS(
                SELECT 1
                FROM roles
                JOIN __sys_principals r ON r.principal_id = roles.pid
                WHERE r.name = 'db_owner' COLLATE SQL_Latin1_General_CP1_CI_AS
            )",
            params![login_name],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(false)
    }

    /// Call while holding restoring_dbs exclusively to exclude new bindings.
    pub(super) fn has_database_users(&self, key: &str) -> bool {
        let has_session_holder = {
            let mut access = self.db_access.lock();
            if let Some(entry) = access.get_mut(key) {
                entry.holders.retain(|_, (w, _)| w.strong_count() > 0);
                !entry.holders.is_empty()
            } else {
                false
            }
        };
        if has_session_holder {
            return true;
        }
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
