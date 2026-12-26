//! An archive decision shares the physical commit. An error publishing an
//! already committed change is surfaced only after locks and votes finish.
use pockettsql_types::collation::Name;
use super::*;
use pockettsql_catalog::{WalArchiver, replication::Publication};

pub(super) enum Boundary {
    Explicit,
    Request,
    Retention,
}

pub(super) enum Record {
    Prepared {
        archive: Arc<WalArchiver>,
        db: String,
        sql: String,
    },
    Failed(SqlError),
}

impl Session {
    pub(super) fn publish_archive(&mut self, db: &str, sql: &str) -> Result<(), SqlError> {
        let archive = self.instance.wal_archiver();
        if !self.cold().replica_boundary || self.conn.is_autocommit() {
            archive.append(db, sql)?;
        } else {
            if self.tx_res().is_some_and(|r| r.archive.is_some()) {
                return Err(SqlError::internal(
                    "Multiple archive records for one physical transaction.",
                ));
            }
            self.tx_res_mut().archive = Some(Record::Prepared {
                archive,
                db: db.to_owned(),
                sql: sql.to_owned(),
            });
        }
        Ok(())
    }

    pub(super) fn commit_storage(&mut self, boundary: Boundary) -> Result<(), SqlError> {
        if !matches!(boundary, Boundary::Retention) {
            self.flush_captures()?;
        }
        let publication = self.tx_resources.as_deref_mut().and_then(|r| r.archive.take());
        let commit = || {
            match boundary {
                Boundary::Explicit => {
                    retry_busy_cancellable(&self.cancel_flag, || self.conn.execute_batch("COMMIT"))
                }
                Boundary::Request => retry_busy(|| self.conn.execute_batch("COMMIT")),
                Boundary::Retention => retry_busy(|| match self.conn.cleanup() {
                    Some(cleanup) => cleanup.commit(&self.conn),
                    None => self.conn.execute_batch("COMMIT"),
                }),
            }
            .map_err(|e| self.map_sqlite_err(e))
        };
        match publication {
            None => commit(),
            Some(Record::Failed(error)) => Err(error),
            Some(Record::Prepared { archive, db, sql }) => {
                if !db.same_name(&self.current_db()) {
                    return Err(SqlError::internal(
                        "Cannot archive a transaction across databases.",
                    ));
                }
                if let Publication::Pending(error) =
                    archive.commit_with_archive(&self.conn, &db, &sql, commit)?
                {
                    self.tx_res_mut().archive = Some(Record::Failed(error));
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recover_at_physical_commit() {
        const ROOT: &str = "PQL_PHYSICAL_COMMIT_CHILD";
        const EXIT: i32 = 86;
        if let Some(dir) = std::env::var_os(ROOT) {
            let root = std::path::PathBuf::from(dir);
            let instance = Instance::open_dir(root.join("db")).unwrap();
            instance
                .set_wal_archive_dir(Some(root.join("archive")))
                .unwrap();
            let engine = crate::Engine::new(instance);
            let mut s = engine.open_session("master", "sa").unwrap();
            s.execute_batch("CREATE TABLE ledger(id int PRIMARY KEY)")
                .unwrap();
            let pending = root.join("archive/wal_archive.pending");
            if std::env::var_os("PQL_AFTER_COMMIT").is_some() {
                s.conn
                    .wal_hook(Some(move |_: &mut rusqlite::hooks::Wal, _: i32| {
                        if pending.exists() {
                            std::process::exit(EXIT);
                        }
                        Ok(())
                    }))
                    .unwrap();
            } else {
                s.conn
                    .commit_hook(Some(move || {
                        if pending.exists() {
                            std::process::exit(EXIT);
                        }
                        false
                    }))
                    .unwrap();
            }
            match std::env::var("PQL_COMMIT_MODE").unwrap().as_str() {
                "implicit" => {
                    s.execute_batch("INSERT ledger VALUES(1)").unwrap();
                }
                "explicit" => {
                    s.execute_batch("BEGIN TRAN; INSERT ledger VALUES(1); COMMIT")
                        .unwrap();
                }
                "driver" => {
                    s.begin_tx().unwrap();
                    s.execute_batch("INSERT ledger VALUES(1)").unwrap();
                    s.commit_tx().unwrap();
                }
                _ => unreachable!(),
            }
            panic!("commit completed outside the archive decision");
        }
        for mode in ["implicit", "explicit", "driver"] {
            for after in [false, true] {
                let root = std::env::temp_dir()
                    .join(format!("pql-receipt-{}-{mode}-{after}", std::process::id()));
                std::fs::create_dir(&root).unwrap();
                let mut command = std::process::Command::new(std::env::current_exe().unwrap());
                command
                    .args([
                        "--exact",
                        "session::transaction::publication::tests::recover_at_physical_commit",
                    ])
                    .env(ROOT, &root)
                    .env("PQL_COMMIT_MODE", mode)
                    .env_remove("PQL_AFTER_COMMIT");
                if after {
                    command.env("PQL_AFTER_COMMIT", "1");
                }
                assert_eq!(
                    command.status().unwrap().code(),
                    Some(EXIT),
                    "{mode} {after}"
                );
                for _ in 0..2 {
                    let instance = Instance::open_dir(root.join("db")).unwrap();
                    instance
                        .set_wal_archive_dir(Some(root.join("archive")))
                        .unwrap();
                    let entries = instance
                        .wal_archiver()
                        .entries_after_seq("master", 0)
                        .unwrap();
                    assert_eq!(entries.len(), 1 + usize::from(after));
                    let engine = crate::Engine::new(instance);
                    let mut s = engine.open_session("master", "sa").unwrap();
                    let replica = crate::Engine::new(Instance::in_memory().unwrap());
                    let mut r = replica.open_session("master", "sa").unwrap();
                    r.set_replay_mode(true);
                    for entry in entries {
                        r.apply_replay_unit(&entry.sql).unwrap();
                    }
                    for session in [&mut s, &mut r] {
                        let out = session
                            .execute_batch("SELECT COUNT(*) FROM ledger")
                            .unwrap();
                        let ExecOutput::ResultSet(rs) = &out[0] else {
                            panic!("missing result")
                        };
                        assert_eq!(rs.rows, vec![vec![SqlValue::Int(i32::from(after))]]);
                    }
                }
                std::fs::remove_dir_all(root).unwrap();
            }
        }
    }
}
