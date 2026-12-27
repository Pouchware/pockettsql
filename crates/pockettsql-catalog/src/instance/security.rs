use super::*;

pub type ServerRoleSnapshot = (Vec<(i32, String)>, Vec<(String, String)>);

impl Instance {
    pub fn create_login(&self, name: &str, password: &str) -> Result<(), SqlError> {
        let master = self.open_internal_master_db()?;
        let existing: Option<String> = master
            .query_row(
                "SELECT name FROM __master_logins WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
                |r| r.get(0),
            )
            .ok();
        if existing.is_some() {
            return Err(SqlError::object_already_exists(name));
        }
        let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
        let hashed = hash_password_argon2(password)?;
        master
            .execute(
                "INSERT INTO __master_logins (name, password, create_date) VALUES (?1, ?2, ?3)",
                params![name, hashed, now],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        self.has_user_logins.store(true, Ordering::Release);
        Ok(())
    }

    pub fn alter_login(
        &self,
        name: &str,
        password: Option<&str>,
        enable: Option<bool>,
        default_database: Option<&str>,
    ) -> Result<(), SqlError> {
        let master = self.open_internal_master_db()?;
        let existing: Option<String> = master
            .query_row(
                "SELECT name FROM __master_logins WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
                |r| r.get(0),
            )
            .ok();
        if existing.is_none() {
            return Err(SqlError::invalid_object(name));
        }
        if let Some(pw) = password {
            let hashed = hash_password_argon2(pw)?;
            master
                .execute(
                    "UPDATE __master_logins SET password = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![hashed, name],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        if let Some(en) = enable {
            let dis: i64 = if en { 0 } else { 1 };
            master
                .execute(
                    "UPDATE __master_logins SET is_disabled = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![dis, name],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        if let Some(ddb) = default_database {
            master
                .execute(
                    "UPDATE __master_logins SET default_database = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![ddb, name],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        Ok(())
    }

    pub fn login_exists(&self, name: &str) -> bool {
        if name.eq_ignore_ascii_case("sa") {
            return true;
        }
        if !self.has_user_logins.load(Ordering::Acquire) {
            return false;
        }
        let Ok(master) = self.open_internal_master_db() else {
            return false;
        };
        master
            .query_row(
                "SELECT 1 FROM __master_logins WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![name],
                |_| Ok(()),
            )
            .is_ok()
    }

    pub fn drop_login(&self, name: &str, if_exists: bool) -> Result<(), SqlError> {
        if name.eq_ignore_ascii_case("sa") {
            return Err(SqlError::internal("Cannot drop the 'sa' login."));
        }
        let _guard = self.catalog_lock.lock();
        let master = self.open_internal_master_db()?;
        let deleted = crate::schema::retry_locked(|| {
            let tx = rusqlite::Transaction::new_unchecked(
                &master,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(crate::schema::storage_error)?;
            let deleted = tx
                .execute(
                    "DELETE FROM __master_logins WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![name],
                )
                .map_err(crate::schema::storage_error)?;
            if deleted > 0 {
                tx.execute(
                    "DELETE FROM __master_server_role_members WHERE member_name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![name],
                )
                .map_err(crate::schema::storage_error)?;
                tx.execute(
                    "DELETE FROM __master_server_permissions WHERE grantee_name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![name],
                )
                .map_err(crate::schema::storage_error)?;
            }
            tx.commit().map_err(crate::schema::storage_error)?;
            Ok(deleted)
        })?;
        if deleted == 0 && !if_exists {
            return Err(SqlError::new(15151, 16, 1, format!(
                "Cannot drop the login '{name}', because it does not exist or you do not have permission.")));
        }
        self.refresh_principals_from(&master, true);
        Ok(())
    }

    pub fn shared_principals(&self) -> Arc<RwLock<ServerPrincipalsSnapshot>> {
        Arc::clone(&self.server_principals)
    }

    pub(super) fn refresh_principals_from(&self, master: &Connection, bump_version: bool) {
        let (roles, memberships) = Self::server_role_snapshot_from(master);
        let (logins, has_any_login) = Self::login_snapshot_from(master);
        let server_permissions = Self::server_permissions_snapshot_from(master);
        self.has_user_logins.store(has_any_login, Ordering::Release);
        {
            let mut w = self.server_principals.write();
            w.roles = roles;
            w.memberships = memberships;
            w.logins = logins;
            w.server_permissions = server_permissions;
        }
        if bump_version {
            self.db_catalog_version.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn server_permissions_snapshot_from(master: &Connection) -> Vec<(String, String, char)> {
        let mut out = Vec::new();
        if let Ok(mut stmt) = master.prepare(
            "SELECT grantee_name, permission_name, state FROM __master_server_permissions",
        ) && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(g), Ok(p), Ok(s)) = (
                    r.get::<_, String>(0),
                    r.get::<_, String>(1),
                    r.get::<_, String>(2),
                ) && let Some(ch) = s.chars().next()
                {
                    out.push((g.to_ascii_lowercase(), p.to_ascii_uppercase(), ch));
                }
            }
        }
        out
    }

    pub fn set_server_permission(
        &self,
        grantee: &str,
        permission: &str,
        state: Option<char>,
    ) -> Result<(), SqlError> {
        let _guard = self.catalog_lock.lock();
        let master = self.open_internal_master_db()?;
        let perm = crate::functions::normalize_perm_name(permission);
        crate::schema::retry_locked(|| {
            let tx = rusqlite::Transaction::new_unchecked(
                &master,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(crate::schema::storage_error)?;
            tx.execute(
                "CREATE TABLE IF NOT EXISTS __master_server_permissions (
                    grantee_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
                    permission_name TEXT NOT NULL,
                    state TEXT NOT NULL,
                    PRIMARY KEY (grantee_name, permission_name)
                )",
                [],
            )
            .map_err(crate::schema::storage_error)?;
            match state {
                Some(ch) => {
                    tx.execute(
                        "INSERT INTO __master_server_permissions (grantee_name, permission_name, state)
                         VALUES (?1, ?2, ?3)
                         ON CONFLICT(grantee_name, permission_name) DO UPDATE SET state = excluded.state",
                        params![grantee, perm, ch.to_string()],
                    )
                    .map_err(crate::schema::storage_error)?;
                }
                None => {
                    tx.execute(
                        "DELETE FROM __master_server_permissions
                         WHERE grantee_name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS AND permission_name = ?2",
                        params![grantee, perm],
                    )
                    .map_err(crate::schema::storage_error)?;
                }
            }
            tx.commit().map_err(crate::schema::storage_error)
        })?;
        self.refresh_principals_from(&master, true);
        Ok(())
    }

    pub fn refresh_principals_cache(&self) {
        if let Ok(master) = self.open_internal_master_db() {
            self.refresh_principals_from(&master, true);
        } else {
            self.db_catalog_version.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn server_principal_rows(&self) -> Vec<(i64, String, i64, String, String)> {
        let mut out = vec![(
            1i64,
            "sa".to_string(),
            0i64,
            "master".to_string(),
            "2003-04-08 09:10:42.287".to_string(),
        )];
        if !self.has_user_logins.load(Ordering::Acquire) {
            return out;
        }
        let Ok(master) = self.open_internal_master_db() else {
            return out;
        };
        if let Ok(mut stmt) = master.prepare(
            "SELECT rowid, name, COALESCE(is_disabled, 0), COALESCE(default_database, 'master'), COALESCE(create_date, '') FROM __master_logins ORDER BY rowid",
        ) && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(rid), Ok(name), Ok(dis), Ok(ddb), Ok(cd)) = (
                    r.get::<_, i64>(0),
                    r.get::<_, String>(1),
                    r.get::<_, i64>(2),
                    r.get::<_, String>(3),
                    r.get::<_, String>(4),
                ) {
                    if name.eq_ignore_ascii_case("sa") {
                        continue;
                    }
                    out.push((rid + 255, name, dis, ddb, cd));
                }
            }
        }
        out
    }

    pub fn allocate_tx_id(&self) -> i64 {
        self.next_tx_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn add_custom_message(
        &self,
        msgnum: i32,
        severity: i32,
        msgtext: &str,
        lang: i32,
        with_log: bool,
        replace: bool,
    ) -> Result<(), SqlError> {
        if msgnum <= 50000 {
            return Err(SqlError::new(
                15043,
                16,
                1,
                "You must specify a message number greater than 50000.",
            ));
        }
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let exists: bool = master
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM __master_messages WHERE message_id = ?1)",
                params![msgnum],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if exists && !replace {
            return Err(SqlError::new(
                15041,
                16,
                1,
                format!("Message number {msgnum} already exists. Specify WITH REPLACE to overwrite it."),
            ));
        }
        master
            .execute(
                "INSERT OR REPLACE INTO __master_messages (message_id, language_id, severity, is_event_logged, text) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![msgnum, lang, severity, i32::from(with_log), msgtext],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub fn drop_custom_message(&self, msgnum: i32) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let deleted = master
            .execute(
                "DELETE FROM __master_messages WHERE message_id = ?1",
                params![msgnum],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if deleted == 0 {
            return Err(SqlError::new(
                15046,
                16,
                1,
                format!("Cannot drop message {msgnum} because it does not exist."),
            ));
        }
        Ok(())
    }

    pub fn lookup_custom_message(&self, msgnum: i32) -> Option<(i32, String)> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt).ok()?;
        master
            .query_row(
                "SELECT severity, text FROM __master_messages WHERE message_id = ?1 LIMIT 1",
                params![msgnum],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()
    }

    pub fn list_custom_messages(&self) -> Vec<(i32, i32, i32, bool, String)> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let Ok(master) = self.open_raw_db("master", rt) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Ok(mut stmt) = master.prepare(
            "SELECT message_id, language_id, severity, is_event_logged, text FROM __master_messages ORDER BY message_id",
        ) && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(id), Ok(l), Ok(s), Ok(log), Ok(txt)) = (
                    r.get(0),
                    r.get(1),
                    r.get(2),
                    r.get::<_, i32>(3),
                    r.get(4),
                ) {
                    out.push((id, l, s, log != 0, txt));
                }
            }
        }
        out
    }

    pub fn list_configurations(&self) -> Vec<crate::schema::ConfigurationRow> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let Ok(master) = self.open_raw_db("master", rt) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Ok(mut stmt) = master.prepare(
            "SELECT configuration_id, name, value, minimum, maximum, value_in_use, description, is_dynamic, is_advanced FROM __master_configurations ORDER BY name",
        ) && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(id), Ok(n), Ok(v), Ok(mn), Ok(mx), Ok(vu), Ok(d), Ok(dy), Ok(ad)) = (
                    r.get(0),
                    r.get(1),
                    r.get(2),
                    r.get(3),
                    r.get(4),
                    r.get(5),
                    r.get(6),
                    r.get::<_, i32>(7),
                    r.get::<_, i32>(8),
                ) {
                    out.push((id, n, v, mn, mx, vu, d, dy != 0, ad != 0));
                }
            }
        }
        out
    }

    pub fn set_configuration(&self, name: &str, value: i32) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let row: Option<(i32, String, i32, i32)> = master
            .query_row(
                "SELECT configuration_id, name, minimum, maximum FROM __master_configurations WHERE name LIKE ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![format!("%{name}%")],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let Some((cid, _cname, min_v, max_v)) = row else {
            return Err(SqlError::new(
                15123,
                16,
                1,
                format!("The configuration option '{name}' does not exist, or it may be an advanced option."),
            ));
        };
        if value < min_v || value > max_v {
            return Err(SqlError::new(
                15129,
                16,
                1,
                format!("'{value}' is not a valid value for configuration option '{name}'."),
            ));
        }
        master
            .execute(
                "UPDATE __master_configurations SET value = ?1, value_in_use = ?1 WHERE configuration_id = ?2",
                params![value, cid],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub fn set_login_default_db(&self, login: &str, db: &str) -> Result<(), SqlError> {
        if !self.login_exists(login) {
            return Err(SqlError::new(
                15007,
                16,
                1,
                format!("The login '{login}' does not exist."),
            ));
        }
        if login.eq_ignore_ascii_case("sa") {
            return Ok(());
        }
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        master
            .execute(
                "UPDATE __master_logins SET default_database = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![db, login],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub fn list_logins_detailed(&self) -> Vec<(i32, String, String, String, Vec<u8>)> {
        let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
        let mut out = vec![(1, "sa".to_string(), "master".to_string(), now, vec![0x01])];
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let Ok(master) = self.open_raw_db("master", rt) else {
            return out;
        };
        if let Ok(mut stmt) = master.prepare(
            "SELECT rowid, name, default_database, create_date FROM __master_logins ORDER BY rowid",
        ) && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(rid), Ok(name), Ok(ddb), Ok(cd)) = (
                    r.get::<_, i64>(0),
                    r.get::<_, String>(1),
                    r.get::<_, String>(2),
                    r.get::<_, String>(3),
                ) {
                    if name.eq_ignore_ascii_case("sa") {
                        continue;
                    }
                    let id = (rid as i32) + 255;
                    let mut sid = vec![0x01, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05];
                    sid.extend_from_slice(&id.to_le_bytes());
                    out.push((id, name, ddb, cd, sid));
                }
            }
        }
        out
    }

    pub fn list_server_role_members_detailed(&self) -> Vec<(i32, i32, String, String)> {
        let logins = self.login_snapshot();
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let Ok(master) = self.open_raw_db("master", rt) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Ok(mut stmt) = master.prepare(
            "SELECT r.principal_id, r.name, m.member_name FROM __master_server_role_members m JOIN __master_server_roles r ON r.principal_id = m.role_principal_id",
        ) && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(rid), Ok(rname), Ok(mname)) = (
                    r.get::<_, i32>(0),
                    r.get::<_, String>(1),
                    r.get::<_, String>(2),
                ) {
                    let mid = logins
                        .iter()
                        .find(|(_, n, _)| n.eq_ignore_ascii_case(&mname))
                        .map(|(id, _, _)| *id)
                        .unwrap_or(1);
                    out.push((rid, mid, rname, mname));
                }
            }
        }
        out
    }

    pub fn create_server_role(
        &self,
        name: &str,
        _authorization: Option<&str>,
    ) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let existing: Option<i64> = master
            .query_row(
                "SELECT principal_id FROM __master_server_roles WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
                |r| r.get(0),
            )
            .ok();
        if existing.is_some() {
            return Err(SqlError::new(
                15023,
                16,
                1,
                format!("Server role '{name}' already exists."),
            ));
        }
        let next_id: i64 = master
            .query_row(
                "SELECT COALESCE(MAX(CASE WHEN principal_id >= 100 THEN principal_id ELSE 99 END), 99) + 1 FROM __master_server_roles",
                [],
                |r| r.get(0),
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
        master
            .execute(
                "INSERT INTO __master_server_roles (principal_id, name, is_fixed_role, owning_principal_id, create_date) VALUES (?1, ?2, 0, 1, ?3)",
                params![next_id, name, now],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(())
    }

    pub fn drop_server_role(&self, name: &str, if_exists: bool) -> Result<(), SqlError> {
        let _guard = self.catalog_lock.lock();
        let master = self.open_internal_master_db()?;
        let row: Option<(i64, i64)> = master
            .query_row(
                "SELECT principal_id, is_fixed_role FROM __master_server_roles WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(crate::schema::storage_error)?;
        let Some((pid, is_fixed)) = row else {
            if if_exists {
                return Ok(());
            }
            return Err(SqlError::new(
                15151,
                16,
                1,
                format!("Cannot drop the server role '{name}', because it does not exist or you do not have permission."),
            ));
        };
        if is_fixed != 0 {
            return Err(SqlError::new(
                15151,
                16,
                1,
                format!("Cannot drop fixed server role '{name}'."),
            ));
        }
        crate::schema::retry_locked(|| {
            let tx = rusqlite::Transaction::new_unchecked(
                &master,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(crate::schema::storage_error)?;
            tx.execute(
                "DELETE FROM __master_server_role_members WHERE role_principal_id = ?1",
                params![pid],
            )
            .map_err(crate::schema::storage_error)?;
            tx.execute(
                "DELETE FROM __master_server_permissions WHERE grantee_name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name],
            )
            .map_err(crate::schema::storage_error)?;
            tx.execute(
                "DELETE FROM __master_server_roles WHERE principal_id = ?1",
                params![pid],
            )
            .map_err(crate::schema::storage_error)?;
            tx.commit().map_err(crate::schema::storage_error)
        })?;
        self.refresh_principals_from(&master, true);
        Ok(())
    }

    pub fn alter_server_role_member(
        &self,
        role: &str,
        add: bool,
        member: &str,
    ) -> Result<(), SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let role_id: Option<i64> = master
            .query_row(
                "SELECT principal_id FROM __master_server_roles WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![role],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let Some(rid) = role_id else {
            return Err(SqlError::new(
                15007,
                16,
                1,
                format!("The server role '{role}' does not exist."),
            ));
        };
        if !self.login_exists(member) {
            return Err(SqlError::new(
                15007,
                16,
                1,
                format!("The server principal '{member}' is not valid."),
            ));
        }
        if add {
            master
                .execute(
                    "INSERT OR IGNORE INTO __master_server_role_members (role_principal_id, member_name) VALUES (?1, ?2)",
                    params![rid, member],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
        } else {
            master
                .execute(
                    "DELETE FROM __master_server_role_members WHERE role_principal_id = ?1 AND member_name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![rid, member],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        Ok(())
    }

    pub fn is_server_role_member(&self, role: &str, login: &str) -> Option<bool> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt).ok()?;
        let rid: Option<i64> = master
            .query_row(
                "SELECT principal_id FROM __master_server_roles WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![role],
                |r| r.get(0),
            )
            .ok();
        let rid = rid?;
        if !self.login_exists(login) {
            return None;
        }
        if role.eq_ignore_ascii_case("public") {
            return Some(true);
        }
        let is_mem: bool = master
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM __master_server_role_members WHERE role_principal_id = ?1 AND member_name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                params![rid, login],
                |r| r.get(0),
            )
            .unwrap_or(false);
        Some(is_mem)
    }

    fn server_role_snapshot_from(master: &Connection) -> ServerRoleSnapshot {
        let mut roles = Vec::new();
        if let Ok(mut stmt) = master.prepare("SELECT principal_id, name FROM __master_server_roles")
            && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(id), Ok(n)) = (r.get::<_, i32>(0), r.get::<_, String>(1)) {
                    roles.push((id, n.to_ascii_lowercase()));
                }
            }
        }
        let mut members = Vec::new();
        if let Ok(mut stmt) = master.prepare(
            "SELECT r.name, m.member_name FROM __master_server_role_members m JOIN __master_server_roles r ON r.principal_id = m.role_principal_id",
        ) && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(rn), Ok(mn)) = (r.get::<_, String>(0), r.get::<_, String>(1)) {
                    members.push((rn.to_ascii_lowercase(), mn.to_ascii_lowercase()));
                }
            }
        }
        (roles, members)
    }

    pub fn server_role_snapshot(&self) -> ServerRoleSnapshot {
        let Ok(master) = self.open_internal_master_db() else {
            return (Vec::new(), Vec::new());
        };
        Self::server_role_snapshot_from(&master)
    }

    fn login_snapshot_from(master: &Connection) -> (Vec<(i32, String, Vec<u8>)>, bool) {
        let mut out = vec![(1, "sa".to_string(), vec![0x01])];
        let mut has_any = false;
        if let Ok(mut stmt) = master.prepare("SELECT rowid, name FROM __master_logins ORDER BY rowid")
            && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(rid), Ok(name)) = (r.get::<_, i64>(0), r.get::<_, String>(1)) {
                    has_any = true;
                    if name.eq_ignore_ascii_case("sa") {
                        continue;
                    }
                    let id = (rid as i32) + 255;
                    let mut sid = vec![0x01, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05];
                    sid.extend_from_slice(&id.to_le_bytes());
                    out.push((id, name.to_ascii_lowercase(), sid));
                }
            }
        }
        (out, has_any)
    }

    pub fn login_snapshot(&self) -> Vec<(i32, String, Vec<u8>)> {
        let Ok(master) = self.open_internal_master_db() else {
            return vec![(1, "sa".to_string(), vec![0x01])];
        };
        Self::login_snapshot_from(&master).0
    }

    /// Returns `true` when verifying `username` may touch disk or run Argon2id
    /// (`__master_logins`), and therefore should run off the I/O shard thread.
    /// Ephemeral `--sa-password` (HMAC-SHA256, ~0.6 us) and open-auth logins run inline.
    #[inline]
    pub fn login_needs_blocking(&self, _username: &str) -> bool {
        self.has_user_logins.load(Ordering::Acquire)
    }

    pub fn verify_login(&self, username: &str, password: &str) -> Result<(), SqlError> {
        let user = if username.trim().is_empty() {
            "sa"
        } else {
            username.trim()
        };
        if self.has_user_logins.load(Ordering::Acquire) {
            let master = self.open_internal_master_db()?;
            let stored: Option<String> = master
                .query_row(
                    "SELECT password FROM __master_logins WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![user],
                    |r| r.get(0),
                )
                .ok();
            if let Some(expected) = stored {
                if verify_password_stored(password, &expected) {
                    return Ok(());
                }
                return Err(SqlError::new(
                    18456,
                    14,
                    1,
                    format!("Login failed for user '{user}'."),
                ));
            }
        }
        let sa_mac = *self.sa_password.read();
        if let Some(expected_mac) = sa_mac {
            let candidate_mac = hmac_sha256(&self.sa_hmac_key, password.as_bytes());
            if user.eq_ignore_ascii_case("sa") && bool::from(candidate_mac.ct_eq(&expected_mac)) {
                return Ok(());
            }
            return Err(SqlError::new(
                18456,
                14,
                1,
                format!("Login failed for user '{user}'."),
            ));
        }
        Ok(())
    }

    pub fn create_sequence(
        &self,
        db_name: &str,
        conn: &Connection,
        (schema_name, name): (&str, &str),
        state: SequenceState,
        (ty, user_type_id): (&pockettsql_types::SqlType, Option<i32>),
        cache_size: Option<i64>,
    ) -> Result<(), SqlError> {
        let schema_id = ensure_schema(conn, schema_name)?;
        let existing: Option<i64> = conn
            .query_row(
                "SELECT object_id FROM __sys_sequences WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![schema_id, name],
                |r| r.get(0),
            )
            .ok();
        if existing.is_some() {
            return Err(SqlError::object_already_exists(&format!("{schema_name}.{name}")));
        }
        conn.execute(
            "INSERT INTO __sys_sequences (schema_id, name, current_value, increment_by, min_value, max_value, is_cycling, has_started,
                start_value, is_cached, cache_size, system_type_id, user_type_id, precision) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?3, ?8, ?9, ?10, ?11, ?12)",
            params![schema_id, name, state.current, state.increment, state.min_val, state.max_val, state.cycle,
                state.cache > 1 || cache_size.is_some(), cache_size, ty.system_type_id(), user_type_id, ty.catalog_precision_scale().0],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        self.sequences.insert(sequence_key(db_name, schema_name, name), state);
        Ok(())
    }

    pub fn drop_sequence(
        &self,
        db_name: &str,
        conn: &Connection,
        schema_name: &str,
        name: &str,
        if_exists: bool,
    ) -> Result<(), SqlError> {
        let schema_id = ensure_schema(conn, schema_name)?;
        let deleted = conn
            .execute(
                "DELETE FROM __sys_sequences WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![schema_id, name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        self.sequences.remove(&sequence_key(db_name, schema_name, name));
        if deleted == 0 && !if_exists {
            return Err(SqlError::invalid_object(&format!("{schema_name}.{name}")));
        }
        Ok(())
    }

    /// Keep the old entry: a rollback restores the old name.
    pub fn rename_sequence(&self, db_name: &str, schema_name: &str, old: &str, new: &str) {
        if let Some(state) = self.sequences.get(&sequence_key(db_name, schema_name, old)) {
            self.sequences.insert(sequence_key(db_name, schema_name, new), state);
        }
    }

    pub fn sequence(&self, db_name: &str, schema_name: &str, name: &str) -> Option<SequenceState> {
        self.sequences.get(&sequence_key(db_name, schema_name, name))
    }

    pub fn update_sequence_cache(
        &self,
        db_name: &str,
        schema_name: &str,
        name: &str,
        state: Option<SequenceState>,
    ) {
        let key = sequence_key(db_name, schema_name, name);
        match state {
            Some(state) => self.sequences.insert(key, state),
            None => self.sequences.remove(&key),
        }
    }


}
