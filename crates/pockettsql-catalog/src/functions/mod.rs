pub mod apply;
pub mod for_json;
mod exact_agg;
mod stamps;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use aes_gcm::{
    Aes256Gcm,
    aead::{Aead, KeyInit, Payload},
};
use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use pockettsql_types::{
    SqlDecimal, SqlServerVersion, SqlType, SqlValue,
    format_guid_upper, parse_guid_str,
};
use parking_lot::RwLock;
use rusqlite::Connection;
use rusqlite::functions::{Aggregate, Context as FnContext, FunctionFlags, WindowAggregate};
use rusqlite::types::{Type, Value, ValueRef};
use sha2::{Digest, Sha256, Sha512};
use uuid::Uuid;

pub use clock::{changing_values, note_changing_value, ClockScope, ReadScope, SessionClock};


mod bits;
mod checksum;
mod crypto_agg;
mod clock;
pub(crate) mod sequences;
pub use sequences::SequenceState;
mod date_input;
mod datetime;
mod json_path;
mod json_rows;
pub use json_rows::{JsonColumn, json_columns};
mod json_vector;
pub use json_vector::base64_encode_bytes;
mod series;
pub mod computed;
mod metadata;
pub mod visibility;
mod string_convert;
mod system;
mod system_objects;
pub(crate) use system::sql_handle;

pub use date_input::date_text;
pub use datetime::{date_text_order, parse_datetime_any, parse_datetime_with_dateformat, round_smalldatetime, round_sql_datetime};

/// Statement-local NEW values. Kept outside SQLite so an ABORT cannot erase
/// the failing candidate before the session translates the storage error.
#[derive(Debug, Clone)]
pub struct WriteCandidate {
    pub object_id: i64,
    pub token: i64,
    pub attempts: i64,
    pub columns: Vec<(String, SqlType)>,
    pub values: Vec<Value>,
}

/// A value of sp_set_session_context.
#[derive(Debug, Clone)]
pub struct ContextEntry {
    pub sql_type: SqlType,
    pub value: SqlValue,
    pub read_only: bool,
}

#[derive(Debug, Clone)]
pub struct SessionRuntimeInfo {
    pub db_name: String,
    pub database_options: Arc<crate::instance::DatabaseOptions>,
    pub temp_object_ids: HashMap<String, i32>,
    pub temp_object_names: HashMap<i32, String>,
    pub login_name: String,
    pub spid: u64,
    pub session_context: HashMap<String, ContextEntry>,
    pub server_version: SqlServerVersion,
    pub compat_level: i32,
    /// The collation of the current database.
    pub collation: &'static pockettsql_types::CollationInfo,
    pub datefirst: i32,
    pub dateformat: String,
    pub arithabort: bool,
    pub arithignore: bool,
    /// The suppressed errors of the current statement: 1 for message 3606 and 2 for 3607.
    pub arithmetic_notice: u8,
    /// An aggregate of the current statement has read a NULL.
    pub null_eliminated: Arc<std::sync::atomic::AtomicBool>,
    /// The current INSERT skips rows that repeat a key with IGNORE_DUP_KEY.
    pub ignore_duplicates: bool,
    /// The rows that the current INSERT has skipped.
    pub duplicates_ignored: u64,
    pub clock: Arc<SessionClock>,
    pub ansi_warnings: bool,
    pub context_info: Option<Vec<u8>>,
    pub last_catch_procedure: Option<String>,
    pub trigger_nestlevel: i32,
    /// @@TRANCOUNT, for the functions that the statement calls.
    pub trancount: i32,
    pub trigger_stack: Vec<(i64, bool)>,
    pub trigger_updated_cols: Vec<(Vec<u8>, Vec<String>)>,
    pub host_id: String,
    pub host_name: String,
    pub app_name: String,
    pub proc_id: i64,
    pub cursor_rows: i64,
    pub textsize: i64,
    pub numeric_roundabort: bool,
    pub cursor_status: HashMap<(String, String), i32>,
    pub client_net_address: String,
    pub local_net_address: String,
    pub local_tcp_port: i32,
    pub current_tx_id: i64,
    /// The statement for change data capture.
    pub capture: Arc<crate::change_capture::CaptureStatement>,
    /// WITH CHANGE_TRACKING_CONTEXT of this statement and of the next one.
    pub change_context: Option<Vec<u8>>,
    pub next_change_context: Option<Vec<u8>>,
    pub ansi_nulls: bool,
    pub ansi_padding: bool,
    pub concat_null_yields_null: bool,
    pub quoted_identifier: bool,
    pub principals: Arc<RwLock<ServerPrincipalsSnapshot>>,
    pub app_locks: Option<Arc<crate::AppLockRegistry>>,
    pub server: Option<Arc<crate::activity::ServerActivity>>,
    pub eventdata_xml: Option<String>,
    pub open_symmetric_keys: HashMap<[u8; 16], [u8; 32]>,
    pub current_user_name: String,
    /// True whenever database-scoped impersonation (`EXECUTE AS USER`,
    /// application role, or `WITH EXECUTE AS` module) is active.
    pub impersonating_db_user: bool,
    pub isolation_level: i32,
    pub lock_timeout_ms: i64,
    pub deadlock_priority: i8,
    pub row_count: i64,
    pub prev_error: i32,
    pub open_transactions: i32,
    /// The text that the client sent, or the procedure that it called.
    pub input: String,
    pub ansi_null_dflt_on: bool,
    pub ansi_defaults: bool,
    pub language: String,
    pub options_bitmask: i32,
    pub write_candidates: Vec<WriteCandidate>,
    /// Values that the current UPDATE has assigned to variables.
    pub running_values: Vec<Option<rusqlite::types::Value>>,
    /// The rows of each table that the current statement skips with READPAST.
    pub skipped_rows: std::collections::HashMap<i64, crate::locks::LockedRows>,
}

/// Canonical SQL Server 4-character `type` code for every valid server-scoped
/// permission (per `sys.fn_builtin_permissions('SERVER')`). Returns `None` for
/// database/object-only or unknown permissions.
pub fn server_permission_code(perm: &str) -> Option<&'static str> {
    let norm = normalize_perm_name(perm);
    Some(match norm.as_str() {
        "ADMINISTER BULK OPERATIONS" => "ADBO",
        "ALTER ANY AVAILABILITY GROUP" => "ALAG",
        "ALTER ANY CONNECTION" => "ALAC",
        "ALTER ANY CREDENTIAL" => "ALCR",
        "ALTER ANY DATABASE" => "ALDB",
        "ALTER ANY ENDPOINT" => "ALES",
        "ALTER ANY EVENT NOTIFICATION" => "ALEN",
        "ALTER ANY EVENT SESSION" => "ALAE",
        "ALTER ANY EVENT SESSION ADD EVENT" => "AESE",
        "ALTER ANY EVENT SESSION ADD TARGET" => "AEST",
        "ALTER ANY EVENT SESSION DISABLE" => "AESD",
        "ALTER ANY EVENT SESSION DROP EVENT" => "AESR",
        "ALTER ANY EVENT SESSION DROP TARGET" => "AESG",
        "ALTER ANY EVENT SESSION ENABLE" => "AESA",
        "ALTER ANY EVENT SESSION OPTION" => "AESO",
        "ALTER ANY LINKED SERVER" => "ALLS",
        "ALTER ANY LOGIN" => "ALLG",
        "ALTER ANY SERVER AUDIT" => "ALAA",
        "ALTER ANY SERVER ROLE" => "ALSR",
        "ALTER RESOURCES" => "ALRS",
        "ALTER SERVER STATE" => "ALSS",
        "ALTER SETTINGS" => "ALST",
        "ALTER TRACE" => "ALTR",
        "AUTHENTICATE SERVER" => "AUTH",
        "CONNECT ANY DATABASE" => "CADB",
        "CONNECT SQL" => "COSQ",
        "CONTROL SERVER" => "CL  ",
        "CREATE ANY DATABASE" => "CRDB",
        "CREATE ANY EVENT SESSION" => "CAES",
        "CREATE AVAILABILITY GROUP" => "CRAG",
        "CREATE DDL EVENT NOTIFICATION" => "CRDN",
        "CREATE ENDPOINT" => "CREN",
        "CREATE SERVER ROLE" => "CRSR",
        "CREATE TRACE EVENT NOTIFICATION" => "CRTN",
        "DROP ANY EVENT SESSION" => "DAES",
        "EXTERNAL ACCESS ASSEMBLY" => "XA  ",
        "IMPERSONATE ANY LOGIN" => "IMLG",
        "SELECT ALL USER SECURABLES" => "SAUS",
        "SHUTDOWN" => "SHDN",
        "UNSAFE ASSEMBLY" => "UA  ",
        "VIEW ANY CRYPTOGRAPHICALLY SECURED DEFINITION" => "VACD",
        "VIEW ANY DATABASE" => "VWDB",
        "VIEW ANY DEFINITION" => "VWAD",
        "VIEW ANY ERROR LOG" => "VAEL",
        "VIEW ANY PERFORMANCE DEFINITION" => "VAPD",
        "VIEW ANY SECURITY DEFINITION" => "VASD",
        "VIEW SERVER PERFORMANCE STATE" => "VWSP",
        "VIEW SERVER SECURITY AUDIT" => "VWSA",
        "VIEW SERVER SECURITY STATE" => "VWSE",
        "VIEW SERVER STATE" => "VWSS",
        _ => return None,
    })
}

pub fn normalize_perm_name(perm: &str) -> String {
    perm.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

pub fn is_server_permission(perm: &str) -> bool {
    server_permission_code(perm).is_some()
}

#[derive(Debug, Clone)]
pub struct ServerPrincipalsSnapshot {
    /// Server roles as `(principal_id, name_lower)`.
    pub roles: Vec<(i32, String)>,
    pub memberships: Vec<(String, String)>,
    pub logins: Vec<(i32, String, Vec<u8>)>,
    /// Server-level permissions: `(grantee_lower, permission_upper, 'G' | 'D')`.
    pub server_permissions: Vec<(String, String, char)>,
}

impl ServerPrincipalsSnapshot {
    /// Whether `login_lower` holds `perm_upper` at the server scope (directly, via
    /// a server role, or via a covering permission such as `CONTROL SERVER` or
    /// `VIEW SERVER STATE`), honoring explicit `DENY` (`'D'`).
    pub fn has_server_permission(&self, login_lower: &str, perm_upper: &str) -> bool {
        let mut grantees = vec![login_lower, "public"];
        for (role, member) in &self.memberships {
            if member == login_lower {
                grantees.push(role.as_str());
            }
        }
        if perm_upper == "ANY" {
            return self
                .server_permissions
                .iter()
                .any(|(g, _, st)| *st == 'G' && grantees.contains(&g.as_str()));
        }
        let matches_perm = |p: &str| {
            p == perm_upper
                || p == "CONTROL SERVER"
                || (p == "VIEW SERVER STATE"
                    && matches!(
                        perm_upper,
                        "VIEW SERVER PERFORMANCE STATE" | "VIEW SERVER SECURITY STATE"
                    ))
                || (p == "VIEW ANY DEFINITION"
                    && matches!(
                        perm_upper,
                        "VIEW ANY PERFORMANCE DEFINITION" | "VIEW ANY SECURITY DEFINITION"
                    ))
        };
        if self
            .server_permissions
            .iter()
            .any(|(g, p, st)| *st == 'D' && grantees.contains(&g.as_str()) && matches_perm(p))
        {
            return false;
        }
        self.server_permissions
            .iter()
            .any(|(g, p, st)| *st == 'G' && grantees.contains(&g.as_str()) && matches_perm(p))
    }
}

impl Default for ServerPrincipalsSnapshot {
    fn default() -> Self {
        Self {
            roles: vec![
                (2, "public".into()),
                (3, "sysadmin".into()),
                (4, "securityadmin".into()),
                (5, "serveradmin".into()),
                (6, "setupadmin".into()),
                (7, "processadmin".into()),
                (8, "diskadmin".into()),
                (9, "dbcreator".into()),
                (10, "bulkadmin".into()),
            ],
            memberships: vec![("sysadmin".into(), "sa".into())],
            logins: vec![(1, "sa".into(), vec![0x01])],
            server_permissions: Vec::new(),
        }
    }
}

impl Default for SessionRuntimeInfo {
    fn default() -> Self {
        Self {
            db_name: "master".into(),
            database_options: Arc::default(),
            temp_object_ids: HashMap::new(),
            temp_object_names: HashMap::new(),
            login_name: "sa".into(),
            spid: 51,
            session_context: HashMap::new(),
            server_version: SqlServerVersion::Sql2022,
            compat_level: 160,
            collation: pockettsql_types::CollationInfo::server(),
            datefirst: 7,
            dateformat: "mdy".into(),
            arithabort: false,
            arithignore: false,
            arithmetic_notice: 0,
            null_eliminated: Arc::default(),
            ignore_duplicates: false,
            duplicates_ignored: 0,
            clock: Arc::default(),
            ansi_warnings: true,
            context_info: None,
            last_catch_procedure: None,
            trigger_nestlevel: 0,
            trancount: 0,
            trigger_stack: Vec::new(),
            trigger_updated_cols: Vec::new(),
            host_id: std::process::id().to_string(),
            host_name: "pockettsql-client".into(),
            app_name: "pockettsql-client".into(),
            proc_id: 0,
            cursor_rows: 0,
            textsize: 2_147_483_647,
            numeric_roundabort: false,
            cursor_status: HashMap::new(),
            client_net_address: "127.0.0.1".into(),
            local_net_address: "127.0.0.1".into(),
            local_tcp_port: 1433,
            current_tx_id: 100,
            capture: Arc::default(),
            change_context: None,
            next_change_context: None,
            ansi_nulls: true,
            ansi_padding: true,
            concat_null_yields_null: true,
            quoted_identifier: true,
            principals: Arc::new(RwLock::new(ServerPrincipalsSnapshot::default())),
            app_locks: None,
            server: None,
            eventdata_xml: None,
            open_symmetric_keys: HashMap::new(),
            current_user_name: "dbo".into(),
            impersonating_db_user: false,
            isolation_level: 2,
            lock_timeout_ms: -1,
            deadlock_priority: 0,
            row_count: 0,
            prev_error: 0,
            open_transactions: 0,
            input: String::new(),
            ansi_null_dflt_on: true,
            ansi_defaults: false,
            language: "us_english".into(),
            write_candidates: Vec::new(),
            running_values: Vec::new(),
            skipped_rows: std::collections::HashMap::new(),
            options_bitmask: 8 | 16 | 32 | 256 | 1024 | 4096,
        }
    }
}

impl SessionRuntimeInfo {
    /// The compatibility level that decides which truncation error comes.
    pub fn truncation_level(&self, level: i32) -> i32 {
        let short = self.database_options.get(&self.db_name, "scoped.VERBOSE_TRUNCATION_WARNINGS").as_deref() == Some("0");
        if short { level.min(140) } else { level }
    }

    pub(super) fn suppress_arithmetic(&mut self, number: i32) -> bool {
        if !self.arithmetic_returns_null() { return false; }
        if number == 3623 {
            self.arithmetic_notice |= 4;
        } else if !self.arithignore {
            self.arithmetic_notice |= if number == 8134 { 2 } else { 1 };
        }
        true
    }

    pub(super) fn arithmetic_returns_null(&self) -> bool {
        pockettsql_types::arithmetic_returns_null(self.ansi_warnings, self.arithabort)
    }

    pub fn new(db_name: impl Into<String>, login_name: impl Into<String>) -> Self {
        Self {
            db_name: db_name.into(),
            login_name: login_name.into(),
            ..Default::default()
        }
    }
}

/// Swappable per-connection handle to the active session's `SessionRuntimeInfo`.
///
/// Allows a pooled `rusqlite::Connection` (with all UDFs already registered) to
/// be checked out by any session without re-registering UDFs: calling `swap` or
/// `set` atomically retargets every registered UDF, sequence, clock, null-notice,
/// and CDC hook on that connection to the new session's runtime.
#[derive(Clone, Debug)]
pub struct RuntimeSlot(Arc<RwLock<Arc<RwLock<SessionRuntimeInfo>>>>);

impl RuntimeSlot {
    pub fn new(runtime: Arc<RwLock<SessionRuntimeInfo>>) -> Self {
        Self(Arc::new(RwLock::new(runtime)))
    }

    #[inline]
    pub fn get(&self) -> Arc<RwLock<SessionRuntimeInfo>> {
        Arc::clone(&self.0.read())
    }

    #[inline]
    pub fn swap(&self, next: Arc<RwLock<SessionRuntimeInfo>>) -> Arc<RwLock<SessionRuntimeInfo>> {
        std::mem::replace(&mut *self.0.write(), next)
    }

    #[inline]
    pub fn set(&self, next: Arc<RwLock<SessionRuntimeInfo>>) {
        *self.0.write() = next;
    }

    #[inline]
    pub fn with_read<R>(&self, f: impl FnOnce(&SessionRuntimeInfo) -> R) -> R {
        let outer = self.0.read();
        let inner = outer.read();
        f(&inner)
    }

    #[inline]
    pub fn with_write<R>(&self, f: impl FnOnce(&mut SessionRuntimeInfo) -> R) -> R {
        let outer = self.0.read();
        let mut inner = outer.write();
        f(&mut inner)
    }
}

/// The binder gives this function to an aggregate in place of a NULL. It is not
/// deterministic, so SQLite calls it only when there is one.
pub fn register_null_notice(conn: &Connection, seen: Arc<std::sync::atomic::AtomicBool>) -> rusqlite::Result<()> {
    conn.create_scalar_function("tsql_null_seen", 0, FunctionFlags::SQLITE_UTF8, move |_| {
        seen.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(Value::Null)
    })
}

fn register_null_notice_slot(conn: &Connection, runtime: RuntimeSlot) -> rusqlite::Result<()> {
    conn.create_scalar_function("tsql_null_seen", 0, FunctionFlags::SQLITE_UTF8, move |_| {
        runtime.with_read(|rt| {
            rt.null_eliminated
                .store(true, std::sync::atomic::Ordering::Relaxed);
        });
        Ok(Value::Null)
    })
}

/// Register only T-SQL collations (no UDFs or virtual tables) for lightweight
/// internal connections (e.g. `master` catalog queries).
pub fn register_collations_only(conn: &Connection) -> rusqlite::Result<()> {
    for &(name, compare) in KEY_COLLATIONS {
        conn.create_collation(name, compare)?;
    }
    let rules = pockettsql_types::Collation::default();
    conn.create_collation("DATABASE_DEFAULT", move |a, b| rules.compare(a, b))?;
    conn.collation_needed(needed_collation)?;
    Ok(())
}

pub fn register_sqlite_extensions(
    conn: &Connection,
    runtime: Arc<RwLock<SessionRuntimeInfo>>,
) -> rusqlite::Result<()> {
    register_sqlite_extensions_with_slot(conn, RuntimeSlot::new(runtime))
}

pub fn register_sqlite_extensions_with_slot(
    conn: &Connection,
    runtime: RuntimeSlot,
) -> rusqlite::Result<()> {
    stamps::register(conn)?;
    register_null_notice_slot(conn, runtime.clone())?;
    let capture = runtime.clone();
    conn.create_scalar_function("__pql_candidate", -1, FunctionFlags::SQLITE_UTF8, move |ctx| {
        if !ctx.is_empty()
            && let ValueRef::Integer(token) = ctx.get_raw(0)
        {
            capture.with_write(|rt| {
                if let Some(row) = rt.write_candidates.iter_mut().rev().find(|r| r.token == token)
                    && ctx.len() == row.columns.len() + 1
                {
                    row.attempts = row.attempts.checked_add(1).ok_or(rusqlite::Error::InvalidQuery)?;
                    row.values.clear();
                    row.values.extend((1..ctx.len()).map(|i| value_ref_to_owned(ctx.get_raw(i))));
                }
                Ok::<(), rusqlite::Error>(())
            })?;
        }
        Ok(0)
    })?;
    // 1. Collations
    register_collations_only(conn)?;

    datetime::register_datetime_udfs(conn, runtime.clone())?;
    string_convert::register_string_and_convert_udfs(conn, runtime.clone())?;
    system::register_system_udfs(conn, runtime.clone())?;
    visibility::register_visibility_udfs(conn, runtime.clone())?;
    metadata::register_metadata_udfs(conn)?;
    computed::register(conn)?;
    checksum::register(conn)?;
    bits::register(conn)?;
    json_vector::register_json_format_udfs(conn, runtime.clone())?;
    json_vector::register_sql2025_udfs(conn, runtime.clone())?;

    crate::fts::register_fts_udfs(conn)?;
    crate::xml::register_xml_udfs(conn)?;
    crate::hierarchy::register_hierarchy_udfs(conn)?;
    crate::spatial::register_spatial_udfs(conn)?;
    crate::tz::register_timezone_udfs(conn)?;
    system::register_variant_udfs(conn)?;
    system::register_ddm_udf(conn)?;
    crypto_agg::register_batch3_udfs(conn, runtime.clone())?;
    series::register(conn)?;
    system_objects::register(conn)?;
    crate::change_capture::register_functions(conn, runtime)?;

    Ok(())
}

type KeyComparison = fn(&str, &str) -> std::cmp::Ordering;

/// A value in FOR XML.
pub fn xml_text(value: &SqlValue, ty: &SqlType) -> Result<Option<String>, pockettsql_types::SqlError> {
    Ok(Some(match value {
        SqlValue::Null => return Ok(None),
        SqlValue::Variant { base_type, value } => return xml_text(value, base_type),
        SqlValue::Binary(bytes) if ty.is_clr() => pockettsql_types::clr::to_text(ty, bytes)?,
        SqlValue::Binary(bytes) => base64_encode_bytes(bytes, false),
        SqlValue::String(text) => text.clone(),
        _ if ty.is_datetime() || matches!(ty, SqlType::Float | SqlType::Real | SqlType::Money | SqlType::SmallMoney) =>
            pockettsql_types::text::serialized(value, ty)?,
        _ => value.to_display_string(),
    }))
}

/// SQLite asks for every other collation by name.
fn needed_collation(conn: &Connection, name: &str) -> rusqlite::Result<()> {
    pockettsql_types::Collation::from_name(name)
        .map_or(Ok(()), |rules| conn.create_collation(name, move |a, b| rules.compare(a, b)))
}

const KEY_COLLATIONS: &[(&str, KeyComparison)] = &[
    ("TSQL_VARIANT", pockettsql_types::variant::compare),
    ("TSQL_DECIMAL", compare_decimal_collation),
    ("DateTimeOffset_UTC", compare_offset),
];

fn compare_offset(a: &str, b: &str) -> std::cmp::Ordering {
    match (
        crate::tz::parse_datetimeoffset_any(a),
        crate::tz::parse_datetimeoffset_any(b),
    ) {
        (Some((da, oa)), Some((db, ob))) => {
            let ua = da - chrono::Duration::minutes(oa as i64);
            let ub = db - chrono::Duration::minutes(ob as i64);
            ua.cmp(&ub)
        }
        _ => a.cmp(b),
    }
}

pub(super) fn compare_decimal_collation(a: &str, b: &str) -> std::cmp::Ordering {
    match (SqlDecimal::parse(a), SqlDecimal::parse(b)) {
        (Ok(da), Ok(db)) => da.cmp(&db),
        _ => a.cmp(b),
    }
}

pub(super) fn value_ref_to_string(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Null => String::new(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Blob(b) => {
            if b.len() == 16 {
                let arr: [u8; 16] = b.try_into().unwrap();
                format_guid_upper(&arr)
            } else {
                format!("0x{}", hex_bytes(b))
            }
        }
    }
}

pub(super) fn value_ref_raw_bytes(v: ValueRef<'_>) -> Vec<u8> {
    match v {
        ValueRef::Null => Vec::new(),
        ValueRef::Integer(i) => i.to_le_bytes().to_vec(),
        ValueRef::Real(f) => f.to_le_bytes().to_vec(),
        ValueRef::Text(t) => t.to_vec(),
        ValueRef::Blob(b) => b.to_vec(),
    }
}

pub(crate) const BLOB_JSON_SENTINEL: &str = "__POCKETTSQL_BLOB_HEX_V1__:";

pub(crate) fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    let trimmed = hex.trim();
    if !trimmed.is_ascii() || !trimmed.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(trimmed.len() / 2);
    for i in (0..trimmed.len()).step_by(2) {
        let byte = u8::from_str_radix(&trimmed[i..i + 2], 16).ok()?;
        out.push(byte);
    }
    Some(out)
}

pub(super) fn hex_bytes(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for byte in b {
        use std::fmt::Write;
        let _ = write!(&mut s, "{byte:02X}");
    }
    s
}

pub(super) fn value_ref_to_decimal(v: ValueRef<'_>) -> rusqlite::Result<SqlDecimal> {
    match v {
        ValueRef::Integer(i) => Ok(SqlDecimal::from_i64(i)),
        ValueRef::Real(f) => SqlDecimal::parse(&f.to_string())
            .map_err(|e| rusqlite::Error::UserFunctionError(e.message.into())),
        ValueRef::Text(t) => {
            let s = std::str::from_utf8(t).unwrap_or("");
            SqlDecimal::parse(s).map_err(|e| rusqlite::Error::UserFunctionError(e.message.into()))
        }
        _ => Err(rusqlite::Error::InvalidColumnType(0, "decimal".into(), Type::Text)),
    }
}

pub(super) fn dec_bin_op<F>(runtime: &RuntimeSlot, v1: ValueRef<'_>, v2: ValueRef<'_>, f: F) -> rusqlite::Result<Value>
where
    F: FnOnce(SqlDecimal, SqlDecimal) -> Result<SqlDecimal, pockettsql_types::SqlError>,
{
    if matches!(v1, ValueRef::Null) || matches!(v2, ValueRef::Null) {
        return Ok(Value::Null);
    }
    let d1 = value_ref_to_decimal(v1)?;
    let d2 = value_ref_to_decimal(v2)?;
    match f(d1, d2) {
        Ok(d) => Ok(Value::Text(d.to_string())),
        Err(e) if matches!(e.number, 8115 | 8134) && runtime.with_write(|rt| rt.suppress_arithmetic(e.number)) => Ok(Value::Null),
        Err(e) => Err(tsql_udf_err(e.number, e.severity, e.state, &e.message)),
    }
}

pub(super) fn get_f64_arg(v: ValueRef<'_>) -> rusqlite::Result<Option<f64>> {
    match v {
        ValueRef::Null => Ok(None),
        ValueRef::Integer(i) => Ok(Some(i as f64)),
        ValueRef::Real(f) => Ok(Some(f)),
        ValueRef::Text(t) => {
            let s = std::str::from_utf8(t).unwrap_or("").trim();
            let f = s.parse::<f64>().ok().filter(|_| !s.contains(['n', 'N']))
                .ok_or_else(|| tsql_udf_err(8114, 16, 5, "Error converting data type varchar to float."))?;
            Ok(Some(f))
        }
        _ => Ok(None),
    }
}

pub(super) fn get_f64_pair(v1: ValueRef<'_>, v2: ValueRef<'_>) -> rusqlite::Result<Option<(f64, f64)>> {
    let Some(a) = get_f64_arg(v1)? else {
        return Ok(None);
    };
    let Some(b) = get_f64_arg(v2)? else {
        return Ok(None);
    };
    Ok(Some((a, b)))
}

pub(super) fn value_ref_to_serde_json(v: ValueRef<'_>) -> serde_json::Value {
    match v {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(i) => serde_json::json!(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        ValueRef::Text(t) => serde_json::Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(_) => serde_json::Value::String(value_ref_to_string(v)),
    }
}

pub(super) fn value_ref_to_owned(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Integer(i),
        ValueRef::Real(f) => Value::Real(f),
        ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::Blob(b.to_vec()),
    }
}

pub(crate) fn tsql_udf_err(
    number: i32,
    severity: u8,
    state: u8,
    msg: impl std::fmt::Display,
) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(format!("TSQL_ERR_{number}_{severity}_{state}:{msg}").into())
}



/// A number argument. With statistics, SQLite computes the constant side of a
/// comparison while it plans, and gives every argument of the function the
/// affinity of the compared column. A number then arrives as text, and an
/// error would fail the whole statement.
pub(super) fn number_arg<T: rusqlite::types::FromSql + std::str::FromStr>(
    ctx: &rusqlite::functions::Context<'_>, index: usize,
) -> rusqlite::Result<T> {
    if let ValueRef::Text(text) = ctx.get_raw(index)
        && let Some(value) = std::str::from_utf8(text).ok().and_then(|text| text.parse().ok())
    {
        return Ok(value);
    }
    ctx.get(index)
}

pub(super) fn int_arg(ctx: &rusqlite::functions::Context<'_>, index: usize) -> rusqlite::Result<i64> {
    number_arg(ctx, index)
}

pub(crate) fn reg_det<F, T>(
    conn: &Connection,
    name: &str,
    n_arg: i32,
    f: F,
) -> rusqlite::Result<()>
where
    F: Fn(&mut rusqlite::functions::Context<'_>) -> rusqlite::Result<T> + Send + 'static,
    T: rusqlite::types::ToSql,
{
    conn.create_scalar_function(
        name,
        n_arg,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        f,
    )
}

/// A function of approximate numbers. Its errors give NULL and a message when
/// the session suppresses arithmetic errors.
pub(super) fn reg_math(
    conn: &Connection,
    runtime: &RuntimeSlot,
    name: &str,
    n_arg: i32,
    f: impl Fn(&mut rusqlite::functions::Context<'_>) -> rusqlite::Result<Value> + Send + 'static,
) -> rusqlite::Result<()> {
    let runtime = runtime.clone();
    reg_det(conn, name, n_arg, move |ctx| {
        let result = match f(ctx) {
            Ok(Value::Real(x)) if x.is_infinite() =>
                Err(tsql_udf_err(8115, 16, 2, "Arithmetic overflow error converting expression to data type float.")),
            other => other,
        };
        result.or_else(|error| {
            let number = pockettsql_types::SqlError::from_storage_function(&error.to_string()).map_or(0, |fault| fault.number);
            if matches!(number, 3623 | 8115 | 8134) && runtime.with_write(|rt| rt.suppress_arithmetic(number)) {
                Ok(Value::Null)
            } else {
                Err(error)
            }
        })
    })
}

const GENERATED: &str = "generated_";

/// SQLite accepts only deterministic functions in generated columns. The twin
/// of a volatile function is marked as such: SQLite evaluates it once for each
/// statement, unless its arguments read a column.
pub fn reg_volatile<F, T>(conn: &Connection, name: &str, n_arg: i32, f: F) -> rusqlite::Result<()>
where
    F: Fn(&mut rusqlite::functions::Context<'_>) -> rusqlite::Result<T> + Send + Sync + 'static,
    T: rusqlite::types::ToSql,
{
    let f = Arc::new(f);
    let twin = Arc::clone(&f);
    conn.create_scalar_function(name, n_arg, FunctionFlags::SQLITE_UTF8, move |ctx| f(ctx))?;
    conn.create_scalar_function(
        format!("{GENERATED}{name}").as_str(),
        if n_arg == 0 { -1 } else { n_arg },
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        move |ctx| twin(ctx),
    )
}

/// Replace volatile functions by their twins in the expression of a generated
/// column. `row_column` makes NEWID differ between rows.
pub fn generated_expression(conn: &Connection, sql: &str, row_column: Option<&str>) -> rusqlite::Result<String> {
    if !sql.contains("tsql_") {
        return Ok(sql.to_owned());
    }
    let twins = conn.prepare("SELECT DISTINCT name FROM pragma_function_list WHERE name LIKE 'generated\\_tsql\\_%' ESCAPE '\\'")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(c) = rest.chars().next() {
        let len = if c == '\'' || c == '"' {
            // A doubled quote reads as two adjacent strings.
            rest[1..].find(c).map_or(rest.len(), |end| end + 2)
        } else if c.is_ascii_alphabetic() || c == '_' {
            rest.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(rest.len())
        } else {
            c.len_utf8()
        };
        let (token, tail) = rest.split_at(len);
        rest = tail;
        if token.starts_with("tsql_") && twins.contains(&format!("{GENERATED}{token}")) {
            out.push_str(GENERATED);
            out.push_str(token);
            if token == "tsql_newid" && let (Some(column), Some(tail)) = (row_column, rest.strip_prefix("()")) {
                out.push_str(&format!("({})", pockettsql_types::sqlite_ident(column)));
                rest = tail;
            }
        } else {
            out.push_str(token);
        }
    }
    Ok(out)
}

/// Register a non-deterministic SQLite UDF without creating a `generated_*`
/// deterministic twin. Use `reg_volatile` only for user-callable T-SQL functions
/// that can legitimately appear in computed/generated column expressions.
pub(crate) fn reg_fn<F, T>(
    conn: &Connection,
    name: &str,
    n_arg: i32,
    f: F,
) -> rusqlite::Result<()>
where
    F: Fn(&mut rusqlite::functions::Context<'_>) -> rusqlite::Result<T> + Send + 'static,
    T: rusqlite::types::ToSql,
{
    conn.create_scalar_function(name, n_arg, FunctionFlags::SQLITE_UTF8, f)
}
