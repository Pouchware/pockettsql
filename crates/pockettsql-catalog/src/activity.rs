//! What every session of the server is doing. The management views and
//! `sp_who` read it. It never touches storage, so a monitor is not blocked by
//! the transaction that it looks at.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use chrono::{DateTime, Utc};
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};

use crate::functions::SessionRuntimeInfo;
use crate::locks::{LockManager, LockRequest};

type Runtime = RwLock<SessionRuntimeInfo>;

/// The requests of one session.
pub struct SessionActivity {
    id: u64,
    runtime: Mutex<Weak<Runtime>>,
    login: i64,
    started: AtomicI64,
    finished: AtomicI64,
    running: AtomicBool,
    command: Mutex<&'static str>,
}

fn now() -> i64 {
    Utc::now().timestamp_millis()
}

/// The text of a datetime column.
fn text(millis: i64) -> String {
    DateTime::from_timestamp_millis(millis).unwrap_or_default().format("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

impl SessionActivity {
    pub fn begin(&self) {
        *self.command.lock() = "";
        self.started.store(now(), Ordering::Relaxed);
        self.running.store(true, Ordering::Release);
    }

    pub fn end(&self) {
        if self.running.swap(false, Ordering::AcqRel) {
            self.finished.store(now(), Ordering::Relaxed);
        }
    }

    /// The name of the statement that runs, such as `ALTER TABLE`.
    pub fn set_command(&self, name: &'static str) {
        *self.command.lock() = name;
    }

    /// A pooled connection brings its own runtime.
    pub fn set_runtime(&self, runtime: &Arc<Runtime>) {
        *self.runtime.lock() = Arc::downgrade(runtime);
    }
}

/// One session as the views show it.
pub struct SessionRow {
    pub id: u64,
    pub status: &'static str,
    pub command: String,
    pub login: String,
    pub host: String,
    pub program: String,
    pub database: String,
    pub last_batch: String,
    pub wait: Option<LockRequest>,
    details: Value,
}

pub struct ServerActivity {
    locks: Arc<LockManager>,
    sessions: Mutex<BTreeMap<u64, Weak<SessionActivity>>>,
}

impl ServerActivity {
    pub fn new(locks: Arc<LockManager>) -> Self {
        Self { locks, sessions: Mutex::default() }
    }

    /// The session is listed as long as the caller keeps the result.
    pub fn register(&self, id: u64, runtime: &Arc<Runtime>) -> Arc<SessionActivity> {
        let time = now();
        let session = Arc::new(SessionActivity {
            id, runtime: Mutex::new(Arc::downgrade(runtime)), login: time, started: AtomicI64::new(time),
            finished: AtomicI64::new(time), running: AtomicBool::new(false), command: Mutex::new(""),
        });
        let mut sessions = self.sessions.lock();
        sessions.retain(|_, session| session.strong_count() > 0);
        sessions.insert(id, Arc::downgrade(&session));
        session
    }

    fn runtime(&self, id: u64) -> Option<Arc<Runtime>> {
        let session = self.sessions.lock().get(&id)?.upgrade()?;
        session.runtime.lock().upgrade()
    }

    /// Returns the SPID of another active session currently connected to `db_name`, if any.
    pub fn other_session_in_database(&self, db_name: &str, exclude_spid: u64) -> Option<u64> {
        let live: Vec<Arc<SessionActivity>> = self
            .sessions
            .lock()
            .values()
            .filter_map(Weak::upgrade)
            .filter(|s| s.id != exclude_spid)
            .collect();
        for session in live {
            if let Some(rt_arc) = session.runtime.lock().upgrade()
                && let Some(rt) = rt_arc.try_read_for(Duration::from_millis(50))
                && rt.db_name.eq_ignore_ascii_case(db_name)
            {
                return Some(session.id);
            }
        }
        None
    }

    /// The sessions that `viewer` may see. Sysadmin or `VIEW SERVER STATE` sees all sessions.
    fn visible(&self, viewer: &Viewer) -> Vec<Arc<SessionActivity>> {
        self.sessions.lock().values().filter_map(Weak::upgrade)
            .filter(|session| viewer.all || session.id == viewer.id).collect()
    }

    pub fn sessions(&self, viewer: &Viewer) -> Vec<SessionRow> {
        let mut waits: BTreeMap<u64, LockRequest> = self.locks.waiting().into_iter().map(|w| (w.session, w)).collect();
        self.visible(viewer).into_iter().filter_map(|session| {
            let runtime = session.runtime.lock().upgrade()?;
            // Its owner holds this lock only for a moment.
            let runtime = runtime.try_read_for(Duration::from_millis(50))?;
            let own = session.id == viewer.id;
            let wait = waits.remove(&session.id);
            let running = own || wait.is_some() || session.running.load(Ordering::Acquire);
            let command = match *session.command.lock() {
                _ if !running => "AWAITING COMMAND".to_owned(),
                "" => first_word(&runtime.input),
                name => name.to_owned(),
            };
            let started = session.started.load(Ordering::Relaxed);
            let status = if wait.is_some() { "suspended" } else if running { "running" } else { "sleeping" };
            let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02X}")).collect::<String>();
            let details = json!({
                "id": session.id, "own": own, "running": running, "status": status, "command": command,
                "login_time": text(session.login), "started": text(started),
                "finished": text(session.finished.load(Ordering::Relaxed)),
                "elapsed": if running { (now() - started).max(0) } else { 0 },
                "login": runtime.login_name, "host": runtime.host_name, "program": runtime.app_name,
                "host_id": runtime.host_id, "db": runtime.db_name, "client": runtime.client_net_address,
                "handle": hex(&crate::functions::sql_handle(&runtime)),
                "context": runtime.context_info.as_deref().map(hex),
                "language": runtime.language, "date_format": runtime.dateformat, "date_first": runtime.datefirst,
                "text_size": runtime.textsize, "quoted_identifier": i32::from(runtime.quoted_identifier),
                "arithabort": i32::from(runtime.arithabort), "ansi_null_dflt_on": i32::from(runtime.ansi_null_dflt_on),
                "ansi_defaults": i32::from(runtime.ansi_defaults), "ansi_warnings": i32::from(runtime.ansi_warnings),
                "ansi_padding": i32::from(runtime.ansi_padding), "ansi_nulls": i32::from(runtime.ansi_nulls),
                "concat_null_yields_null": i32::from(runtime.concat_null_yields_null),
                "isolation": runtime.isolation_level, "lock_timeout": runtime.lock_timeout_ms,
                "deadlock_priority": runtime.deadlock_priority, "row_count": runtime.row_count,
                "prev_error": runtime.prev_error, "open_tran": runtime.open_transactions,
                "transaction": runtime.current_tx_id, "wait": wait.as_ref().map(wait_details),
            });
            Some(SessionRow {
                id: session.id, status, command, login: runtime.login_name.clone(), host: runtime.host_name.clone(),
                program: runtime.app_name.clone(), database: runtime.db_name.clone(), last_batch: text(started), wait, details,
            })
        }).collect()
    }

    fn requests(&self, viewer: &Viewer) -> Value {
        let mut found = self.locks.held();
        found.extend(self.locks.waiting());
        let found = found.into_iter().filter(|lock| viewer.all || lock.session == viewer.id);
        found.map(|lock| json!([lock.session, lock.row.is_some(), lock.database, lock.object, lock.description(),
            lock.mode, if lock.waited.is_some() { "WAIT" } else { "GRANT" }])).collect()
    }
}

fn wait_details(wait: &LockRequest) -> Value {
    json!({
        "type": wait_type(wait), "ms": wait.waited.map(|t| u64::try_from(t.as_millis()).unwrap_or(u64::MAX)),
        "blocker": wait.blocker, "held": wait.blocker_mode, "db": wait.database, "object": wait.object,
        "row": wait.row.is_some(), "description": wait.description(),
    })
}

fn wait_type(wait: &LockRequest) -> String {
    format!("LCK_M_{}", wait.mode.to_ascii_uppercase().replace('-', "_"))
}

fn first_word(sql: &str) -> String {
    let word = sql.split(|c: char| !c.is_ascii_alphabetic()).find(|w| !w.is_empty()).unwrap_or("").to_ascii_uppercase();
    match word.as_str() {
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" => word,
        "EXEC" | "EXECUTE" => "EXECUTE".into(),
        _ => "SELECT".into(),
    }
}

impl std::fmt::Debug for ServerActivity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ServerActivity")
    }
}

/// The session that reads a view.
pub struct Viewer {
    id: u64,
    all: bool,
}

impl Viewer {
    pub fn new(runtime: &SessionRuntimeInfo) -> Self {
        let login = runtime.login_name.to_ascii_lowercase();
        let principals = runtime.principals.read();
        let is_sysadmin = login == "dbo"
            || principals
                .memberships
                .iter()
                .any(|(role, member)| role == "sysadmin" && *member == login);
        let all = is_sysadmin || principals.has_server_permission(&login, "VIEW SERVER STATE");
        Self { id: runtime.spid, all }
    }
}

/// The server and the reader, without a lock on the runtime of the reader.
fn scope(runtime: &Runtime) -> (Option<Arc<ServerActivity>>, Viewer) {
    let runtime = runtime.read();
    (runtime.server.clone(), Viewer::new(&runtime))
}

pub(crate) fn sessions_json(runtime: &Runtime) -> String {
    let (server, viewer) = scope(runtime);
    server.map_or_else(|| "[]".into(), |server|
        Value::from_iter(server.sessions(&viewer).into_iter().map(|row| row.details)).to_string())
}

pub(crate) fn locks_json(runtime: &Runtime) -> String {
    let (server, viewer) = scope(runtime);
    server.map_or_else(|| "[]".into(), |server| server.requests(&viewer).to_string())
}

/// The text that a session sent last.
pub(crate) fn input_of(runtime: &Runtime, id: u64) -> Option<String> {
    let (server, viewer) = scope(runtime);
    if viewer.id == id {
        return Some(runtime.read().input.clone());
    }
    let other = server.filter(|_| viewer.all)?.runtime(id)?;
    let input = other.try_read_for(Duration::from_millis(50))?.input.clone();
    Some(input)
}

/// The text of the session whose handle this is.
pub(crate) fn input_with(runtime: &Runtime, matches: impl Fn(&str) -> bool) -> Option<String> {
    let own = runtime.read().input.clone();
    if matches(&own) {
        return Some(own);
    }
    let (server, viewer) = scope(runtime);
    let ids: Vec<u64> = server?.visible(&viewer).iter().map(|session| session.id).collect();
    ids.into_iter().filter_map(|id| input_of(runtime, id)).find(|input| matches(input))
}
