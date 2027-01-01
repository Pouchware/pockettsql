use crate::transaction::Notifications;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Buf, BytesMut};
use pockettsql_engine::{CompiledRowSink, Engine, FastCellRef, FastRpcVal, Session};
use pockettsql_types::{ColumnMeta, ExecOutput, SqlError};
use parking_lot::Mutex;
use rustls::ServerConfig;
use tokio::net::TcpStream;
use tracing::{debug, warn};

use crate::bulk::parse_bulk_load_payload;
use crate::fedauth::{FedAuthConfig, validate_fedauth_jwt_async};
use crate::login7::{decode_utf16le, decode_utf16le_into, parse_login7};
use crate::packet::{
    DEFAULT_MAX_TDS_MESSAGE_BYTES, PacketHeader, PacketType, TdsMsgSpan, TdsStreamWriter,
    read_tds_message_into, read_tds_message_limited, read_tds_message_span, skip_all_headers,
    write_tds_message, write_tds_message_buf,
};
use crate::prelogin::{
    ENCRYPT_ON, build_prelogin_response_with, negotiate_encryption_with_policy, parse_prelogin,
};
use crate::rpc::{RpcFastScratch, parse_rpc, try_parse_sp_executesql_or_execute_fast};
use crate::smp::{SMP_ACK, SMP_DATA, SMP_FIN, SMP_SYN, SmpHeader, write_smp_frame};
use crate::tls::TdsStream;
use crate::tokens::{
    encode_colmetadata_ext, encode_database_collation, encode_done, encode_envchange_bytes, encode_envchange_str, encode_error,
    encode_fast_column_with_max_body, encode_featureextack_with, encode_fedauthinfo, encode_info,
    encode_loginack_with_version, encode_return_status, encode_return_value_with_max_body,
    encode_row_with_max_body,
};


#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TlsPolicy {
    #[default]
    Optional,
    RequireTls,
    RequireTds8,
}

#[derive(Debug)]
pub struct LoginRateLimiter {
    max_failures_per_min: u32,
    attempts: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl LoginRateLimiter {
    pub fn new(max_failures_per_min: u32) -> Self {
        Self {
            max_failures_per_min: max_failures_per_min.max(1),
            attempts: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_limited(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let cutoff = Duration::from_secs(60);
        let mut guard = self.attempts.lock();
        let Some(q) = guard.get_mut(&ip) else {
            return false;
        };
        while let Some(&front) = q.front() {
            if now.duration_since(front) > cutoff {
                q.pop_front();
            } else {
                break;
            }
        }
        let limited = q.len() >= self.max_failures_per_min as usize;
        if q.is_empty() {
            guard.remove(&ip);
        }
        limited
    }

    pub fn record_failure(&self, ip: IpAddr) {
        let now = Instant::now();
        let cutoff = Duration::from_secs(60);
        let mut guard = self.attempts.lock();
        if guard.len() >= 16_384 && !guard.contains_key(&ip) {
            guard.retain(|_, v| {
                v.front()
                    .is_some_and(|&f| now.duration_since(f) <= cutoff)
            });
            if guard.len() >= 16_384 {
                guard.clear();
            }
        }
        let q = guard.entry(ip).or_default();
        while let Some(&front) = q.front() {
            if now.duration_since(front) > cutoff {
                q.pop_front();
            } else {
                break;
            }
        }
        q.push_back(now);
    }
}

#[derive(Debug, Clone)]
pub struct ConnectionLimits {
    pub tls_policy: TlsPolicy,
    pub max_message_bytes: usize,
    pub handshake_timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub query_timeout: Option<Duration>,
    pub login_rate_limiter: Option<Arc<LoginRateLimiter>>,
    pub peer_ip: Option<IpAddr>,
    pub fedauth: Option<Arc<FedAuthConfig>>,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            tls_policy: TlsPolicy::Optional,
            max_message_bytes: DEFAULT_MAX_TDS_MESSAGE_BYTES,
            handshake_timeout: Duration::from_secs(15),
            idle_timeout: None,
            query_timeout: None,
            login_rate_limiter: None,
            peer_ip: None,
            fedauth: None,
        }
    }
}

enum TdsWorkOutcome {
    Outputs {
        outputs: Vec<ExecOutput>,
        is_rpc: bool,
    },
    Bulk(Result<u64, SqlError>),
    Raw(Vec<u8>),
}

enum RunOutcome {
    Done(Box<Session>, TdsWorkOutcome),
    Interrupted(Box<Session>, TdsWorkOutcome),
    TimedOut(Box<Session>),
    Disconnected,
}

#[allow(clippy::too_many_arguments)]
async fn run_interruptible_direct<S, F>(
    sess: Box<Session>,
    stream: &mut S,
    read_buf: &mut BytesMut,
    max_msg_bytes: usize,
    max_packet_size: usize,
    query_timeout: Option<Duration>,
    metrics: &Arc<pockettsql_engine::EngineMetrics>,
    client_ce: bool,
    pkt_scratch: &mut Vec<u8>,
    work: F,
) -> std::io::Result<Option<Box<Session>>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: FnOnce(&mut Session) -> TdsWorkOutcome + Send + 'static,
{
    let spid = sess.session_id as u16;
    let (ih, cancel_flag) = sess.interrupt_handle();
    let mut handle = tokio::task::spawn_blocking(move || {
        let mut s = sess;
        let _collation = s.enter_database_collation();
        let out = work(&mut s);
        (s, out)
    });

    let mut attn_scratch = Vec::new();
    let outcome = tokio::select! {
        res = &mut handle => {
            match res {
                Ok((s, out)) => RunOutcome::Done(s, out),
                Err(e) => return Err(std::io::Error::other(format!("Engine task panicked: {e}"))),
            }
        }
        _ = async {
            match query_timeout {
                Some(dur) => tokio::time::sleep(dur).await,
                None => std::future::pending::<()>().await,
            }
        } => {
            cancel_flag.store(true, std::sync::atomic::Ordering::Release);
            ih.interrupt();
            metrics.query_timeouts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match handle.await {
                Ok((s, _)) => RunOutcome::TimedOut(s),
                Err(e) => return Err(std::io::Error::other(format!("Engine task panicked: {e}"))),
            }
        }
        recv = read_tds_message_into(stream, read_buf, max_msg_bytes, &mut attn_scratch) => {
            match recv {
                Ok(Some((PacketType::Attention, _))) => {
                    cancel_flag.store(true, std::sync::atomic::Ordering::Release);
                    ih.interrupt();
                    match handle.await {
                        Ok((s, out)) => RunOutcome::Interrupted(s, out),
                        Err(e) => return Err(std::io::Error::other(format!("Engine task panicked: {e}"))),
                    }
                }
                _ => {
                    cancel_flag.store(true, std::sync::atomic::Ordering::Release);
                    ih.interrupt();
                    let _ = handle.await;
                    RunOutcome::Disconnected
                }
            }
        }
    };

    match outcome {
        RunOutcome::Done(mut s, TdsWorkOutcome::Outputs { outputs, is_rpc }) => {
            write_outputs_streamed(stream, spid, max_packet_size, &outputs, is_rpc, client_ce, s.take_transaction_trace().into())
                .await?;
            Ok(Some(s))
        }
        RunOutcome::Done(mut s, TdsWorkOutcome::Bulk(result)) => {
            let mut resp = Vec::new();
            encode_bulk(&mut resp, result, s.take_transaction_trace().into());
            write_tds_message_buf(stream, PacketType::TabularResult, spid, max_packet_size,
                &resp, pkt_scratch).await?;
            Ok(Some(s))
        }
        RunOutcome::Done(s, TdsWorkOutcome::Raw(bytes)) => {
            write_tds_message_buf(
                stream,
                PacketType::TabularResult,
                spid,
                max_packet_size,
                &bytes,
                pkt_scratch,
            )
            .await?;
            Ok(Some(s))
        }
        RunOutcome::Interrupted(mut s, out) => {
            cancel_flag.store(false, std::sync::atomic::Ordering::Release);
            let attn = encode_attention(&mut s, out);
            write_tds_message_buf(
                stream,
                PacketType::TabularResult,
                spid,
                max_packet_size,
                &attn,
                pkt_scratch,
            )
            .await?;
            Ok(Some(s))
        }
        RunOutcome::TimedOut(mut s) => {
            cancel_flag.store(false, std::sync::atomic::Ordering::Release);
            let mut msg = Vec::new();
            let err = pockettsql_types::SqlError::new(
                -2,
                11,
                0,
                "Execution Timeout Expired. The timeout period elapsed prior to completion of the operation.",
            );
            let mut tx = Notifications::from(s.take_transaction_trace());
            tx.emit(&mut msg, usize::MAX);
            encode_error(&mut msg, &err);
            encode_done(&mut msg, 0xFD, tx.status(0x0002), 0x0000, 0);
            write_tds_message_buf(
                stream,
                PacketType::TabularResult,
                spid,
                max_packet_size,
                &msg,
                pkt_scratch,
            )
            .await?;
            Ok(Some(s))
        }
        RunOutcome::Disconnected => Ok(None),
    }
}

struct ActiveConnGuard(Arc<pockettsql_engine::EngineMetrics>);

impl ActiveConnGuard {
    fn new(metrics: Arc<pockettsql_engine::EngineMetrics>) -> Self {
        metrics
            .active_connections
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        metrics
            .total_connections
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(metrics)
    }
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0
            .active_connections
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

thread_local! {
    static DEDICATED_IO_SHARD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SHARD_TDS_SCRATCH: std::cell::RefCell<Option<Box<ShardTdsScratch>>> =
        const { std::cell::RefCell::new(None) };
}

/// Marks the current OS thread as a dedicated per-core TDS I/O shard so inline fast-path
/// execution is enabled even on `current_thread` Tokio runtimes.
pub fn set_dedicated_io_shard(enabled: bool) {
    DEDICATED_IO_SHARD.with(|c| c.set(enabled));
}

/// Reusable per-shard TDS scratch buffers (1 set per OS I/O thread instead of 1 per connection).
/// Borrows MUST NEVER be held across `.await` points; async fallbacks `take` buffers out and
/// return them afterwards.
struct ShardTdsScratch {
    read_buf: Box<[u8; 8192]>,
    payload_scratch: Vec<u8>,
    sql_scratch: String,
    resp_buf: Vec<u8>,
    pkt_scratch: Vec<u8>,
    rpc_scratch: RpcFastScratch,
}

impl ShardTdsScratch {
    fn new() -> Self {
        Self {
            read_buf: Box::new([0u8; 8192]),
            payload_scratch: Vec::with_capacity(4096),
            sql_scratch: String::with_capacity(512),
            resp_buf: Vec::with_capacity(4096),
            pkt_scratch: Vec::with_capacity(4096),
            rpc_scratch: RpcFastScratch::with_default_cap(),
        }
    }

    #[inline]
    fn shrink_if_oversized(&mut self) {
        const HIGH_WATER: usize = 64 * 1024;
        const SQL_HIGH_WATER: usize = 16 * 1024;
        if self.payload_scratch.capacity() > HIGH_WATER {
            self.payload_scratch = Vec::with_capacity(8 * 1024);
        }
        if self.sql_scratch.capacity() > SQL_HIGH_WATER {
            self.sql_scratch = String::with_capacity(4096);
        }
        if self.resp_buf.capacity() > HIGH_WATER {
            self.resp_buf = Vec::with_capacity(8 * 1024);
        }
        if self.pkt_scratch.capacity() > HIGH_WATER {
            self.pkt_scratch = Vec::with_capacity(8 * 1024);
        }
        if self.rpc_scratch.is_oversized() {
            self.rpc_scratch.shrink_if_oversized();
        }
    }
}

#[inline]
fn with_shard_scratch<R>(f: impl FnOnce(&mut ShardTdsScratch) -> R) -> R {
    SHARD_TDS_SCRATCH.with(|cell| {
        let mut slot = cell.borrow_mut();
        let scratch = slot.get_or_insert_with(|| Box::new(ShardTdsScratch::new()));
        f(scratch)
    })
}

#[inline]
fn return_shard_resp_and_pkt(mut resp: Vec<u8>, mut pkt: Vec<u8>) {
    const HIGH_WATER: usize = 64 * 1024;
    if resp.capacity() > HIGH_WATER {
        resp = Vec::with_capacity(8 * 1024);
    } else {
        resp.clear();
    }
    if pkt.capacity() > HIGH_WATER {
        pkt = Vec::with_capacity(8 * 1024);
    } else {
        pkt.clear();
    }
    let _ = SHARD_TDS_SCRATCH.try_with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut()
            && let Some(s) = slot.as_deref_mut()
        {
            if s.resp_buf.capacity() < resp.capacity() {
                s.resp_buf = resp;
            }
            if s.pkt_scratch.capacity() < pkt.capacity() {
                s.pkt_scratch = pkt;
            }
        }
    });
}

#[inline]
fn return_shard_payload(mut payload: Vec<u8>) {
    const HIGH_WATER: usize = 64 * 1024;
    if payload.capacity() > HIGH_WATER {
        payload = Vec::with_capacity(8 * 1024);
    } else {
        payload.clear();
    }
    let _ = SHARD_TDS_SCRATCH.try_with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut()
            && let Some(s) = slot.as_deref_mut()
            && s.payload_scratch.capacity() < payload.capacity()
        {
            s.payload_scratch = payload;
        }
    });
}

#[inline]
fn try_write_tabular_fast_sync(
    stream: &TdsStream,
    spid: u16,
    max_packet_size: usize,
    payload: &[u8],
) -> bool {
    let max_body = max_packet_size.saturating_sub(PacketHeader::SIZE).max(512);
    if !payload.is_empty() && payload.len() <= max_body {
        let hdr_bytes = PacketHeader {
            packet_type: PacketType::TabularResult,
            status: 0x01,
            length: (PacketHeader::SIZE + payload.len()) as u16,
            spid,
            packet_id: 1,
            window: 0,
        }
        .to_bytes();
        let total = PacketHeader::SIZE + payload.len();
        let bufs = [
            std::io::IoSlice::new(&hdr_bytes),
            std::io::IoSlice::new(payload),
        ];
        if let Some(Ok(n)) = stream.try_write_vectored_plain(&bufs)
            && n == total
        {
            return true;
        }
    }
    false
}

#[inline]
async fn write_tabular_fast(
    stream: &mut TdsStream,
    spid: u16,
    max_packet_size: usize,
    payload: &[u8],
    pkt_scratch: &mut Vec<u8>,
) -> std::io::Result<()> {
    if try_write_tabular_fast_sync(stream, spid, max_packet_size, payload) {
        return Ok(());
    }
    write_tds_message_buf(
        stream,
        PacketType::TabularResult,
        spid,
        max_packet_size,
        payload,
        pkt_scratch,
    )
    .await
}

struct HandshakeOutcome {
    stream: TdsStream,
    session: Box<Session>,
    max_packet_size: usize,
    mars_enabled: bool,
    client_ce: bool,
}

async fn run_handshake(
    tcp: TcpStream,
    engine: Arc<Engine>,
    tls_config: Option<Arc<ServerConfig>>,
    limits: &ConnectionLimits,
    local_sa: Option<std::net::SocketAddr>,
    peer_ip: Option<IpAddr>,
) -> std::io::Result<Option<HandshakeOutcome>> {
    let mut peek = [0u8; 1];
    let peeked = tcp.peek(&mut peek).await.unwrap_or(0);
    let mut is_tds8 = false;
    let mut stream = if peeked == 1 && peek[0] == 0x16 {
        if let Some(cfg) = tls_config.as_ref() {
            is_tds8 = true;
            debug!("TDS 8.0 direct TLS ClientHello detected");
            TdsStream::accept_direct_tls(tcp, Arc::clone(cfg)).await?
        } else {
            if limits.tls_policy == TlsPolicy::RequireTds8 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "TDS 8.0 requires TLS configuration",
                ));
            }
            TdsStream::Plain(tcp)
        }
    } else {
        if limits.tls_policy == TlsPolicy::RequireTds8 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "TDS 8.0 direct TLS (Encrypt=Strict) is required by server policy",
            ));
        }
        TdsStream::Plain(tcp)
    };
    let mut max_packet_size = 4096usize;
    let mut mars_enabled = false;
    let mut prelogin_fedauth = false;
    let require_tls = matches!(
        limits.tls_policy,
        TlsPolicy::RequireTls | TlsPolicy::RequireTds8
    );

    // Handle initial PRELOGIN (and optional TLS upgrade) before LOGIN7 and MARS/non-MARS branching.
    let mut pending_first = loop {
        let Some((pkt_type, pkt_status, payload)) =
            read_tds_message_limited(&mut stream, limits.max_message_bytes).await?
        else {
            return Ok(None);
        };
        if pkt_type == PacketType::PreLogin {
            let req = parse_prelogin(&payload);
            let enc = if is_tds8 {
                ENCRYPT_ON
            } else {
                negotiate_encryption_with_policy(
                    req.encryption,
                    tls_config.is_some(),
                    require_tls,
                )
            };
            mars_enabled = req.mars;
            prelogin_fedauth = req.fedauth_required && limits.fedauth.is_some();
            debug!(
                client_enc = req.encryption,
                server_enc = enc,
                mars = mars_enabled,
                fedauth = prelogin_fedauth,
                tds8 = is_tds8,
                "TDS PRELOGIN"
            );
            let resp = build_prelogin_response_with(enc, mars_enabled, prelogin_fedauth);
            write_tds_message(&mut stream, PacketType::TabularResult, 0, max_packet_size, &resp)
                .await?;
            if (enc == ENCRYPT_ON || enc == crate::prelogin::ENCRYPT_REQ) && !is_tds8 {
                let TdsStream::Plain(raw_tcp) = stream else {
                    return Err(std::io::Error::other("Unexpected TLS state"));
                };
                let cfg = tls_config
                    .clone()
                    .ok_or_else(|| std::io::Error::other("Missing TLS config"))?;
                stream = match TdsStream::accept_tds_tls(raw_tcp, cfg).await {
                    Ok(s) => s,
                    Err(e) => {
                        warn!(error = %e, "TDS TLS handshake failed");
                        return Err(e);
                    }
                };
                debug!("TDS TLS handshake completed");
            }
        } else {
            break Some((pkt_type, pkt_status, payload));
        }
    };

    // Enforce TLS policy before accepting LOGIN7 credentials.
    if require_tls && matches!(stream, TdsStream::Plain(_)) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "TLS encryption is required by server policy",
        ));
    }

    // Perform LOGIN7 directly on `stream` before splitting or entering SMP/MARS framing.
    let (login_type, _login_status, login_payload) = match pending_first.take() {
        Some(msg) => msg,
        None => match read_tds_message_limited(&mut stream, limits.max_message_bytes).await? {
            Some(msg) => msg,
            None => return Ok(None),
        },
    };
    if login_type != PacketType::Login7 {
        warn!(?login_type, "Expected LOGIN7 packet");
        return Ok(None);
    }

    let req = parse_login7(&login_payload)?;
    let client_ce = req.column_encryption;
    // Negotiate max packet size per MS-TDS (512..=32767).
    max_packet_size = req.packet_size.clamp(512, 32767);
    let db_req = if req.database.is_empty() {
        "master"
    } else {
        req.database.as_str()
    };
    debug!(
        user = %req.username,
        db = %db_req,
        app = %req.app_name,
        mars = mars_enabled,
        "TDS LOGIN7"
    );

    let mut login_resp = Vec::new();
    if let (Some(lim), Some(ip)) = (&limits.login_rate_limiter, peer_ip)
        && lim.is_limited(ip)
    {
        engine
            .metrics()
            .rate_limited_logins
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        engine
            .metrics()
            .auth_failures
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let err = pockettsql_types::SqlError::new(
            18456,
            14,
            1,
            format!("Login failed for user '{}'. Too many failed attempts.", req.username),
        );
        encode_error(&mut login_resp, &err);
        encode_done(&mut login_resp, 0xFD, 0x0002, 0x0000, 0);
        write_tds_message(
            &mut stream,
            PacketType::TabularResult,
            0,
            max_packet_size,
            &login_resp,
        )
        .await?;
        return Ok(None);
    }

    let mut fedauth_used = false;
    let inline_tok = if let Some(tok) = req.fedauth_token.clone() {
        Some(tok)
    } else if req.fedauth_two_step || prelogin_fedauth {
        let cfg_ref = limits.fedauth.as_deref();
        let spn = cfg_ref
            .and_then(|c| c.spn.as_deref())
            .unwrap_or("https://database.windows.net/");
        let sts = cfg_ref
            .and_then(|c| c.sts_url.as_deref())
            .unwrap_or("https://login.microsoftonline.com/common");
        let mut info_buf = Vec::new();
        encode_fedauthinfo(&mut info_buf, spn, sts);
        write_tds_message(
            &mut stream,
            PacketType::TabularResult,
            0,
            max_packet_size,
            &info_buf,
        )
        .await?;

        let Some((fa_type, _fa_st, fa_payload)) =
            read_tds_message_limited(&mut stream, limits.max_message_bytes).await?
        else {
            return Ok(None);
        };
        if fa_type != PacketType::FedAuthToken {
            return Ok(None);
        }
        Some(parse_fedauth_token_packet(&fa_payload))
    } else {
        None
    };

    // Run ephemeral `--sa-password` (HMAC-SHA256, ~0.6 us) and open-auth logins inline on
    // the I/O shard thread so `sa` logins never spawn a Tokio blocking thread. Only offload
    // Argon2id / `__master_logins` verification to `spawn_blocking`. Always run
    // `open_session_boxed` directly on the I/O shard thread so `SHARD_CONN_POOL_ENABLED` is
    // `true` and `Session` + `Connection` allocate on the shard's own mimalloc `theap`.
    let authed_user = if let Some(tok) = inline_tok.as_deref() {
        match validate_fedauth_jwt_async(tok, limits.fedauth.as_deref(), &req.username).await {
            Ok(jwt_user) => {
                fedauth_used = true;
                Ok(jwt_user)
            }
            Err(e) => Err(e),
        }
    } else if !engine.login_needs_blocking(&req.username) {
        engine
            .verify_login(&req.username, &req.password)
            .map(|()| req.username.clone())
    } else {
        let eng = Arc::clone(&engine);
        let user_owned = req.username.clone();
        let pass_owned = req.password.clone();
        tokio::task::spawn_blocking(move || eng.verify_login(&user_owned, &pass_owned))
            .await
            .unwrap_or_else(|e| Err(SqlError::internal(format!("login task failed: {e}"))))
            .map(|()| req.username.clone())
    };
    let auth_res = match authed_user {
        Ok(user) => engine.open_session_boxed(db_req, &user),
        Err(err) => Err(err),
    };
    let session = match auth_res {
        Ok(mut s) => {
            s.set_client_names(&req.host_name, &req.app_name);
            if let Some(lsa) = local_sa {
                let c_ip = peer_ip
                    .map(|ip| ip.to_string())
                    .unwrap_or_else(|| "127.0.0.1".to_string());
                s.set_network_endpoints(lsa.ip().to_string(), lsa.port() as i32, c_ip);
            }
            let actual_db = s.current_db();
            let sess_spid = s.session_id as u16;
            encode_envchange_str(&mut login_resp, 1, &actual_db, "master");
            encode_database_collation(&mut login_resp, s.database_collation(), None);
            encode_envchange_str(&mut login_resp, 2, "us_english", "");
            encode_envchange_str(&mut login_resp, 4, &max_packet_size.to_string(), "4096");
            encode_info(
                &mut login_resp,
                5701,
                2,
                0,
                &format!("Changed database context to '{actual_db}'."),
            );
            encode_info(
                &mut login_resp,
                5703,
                1,
                0,
                "Changed language setting to us_english.",
            );
            let sql_ver = engine.instance().sql_version();
            let tds_ver_be = if is_tds8 {
                [0x08, 0x00, 0x00, 0x00]
            } else {
                [0x74, 0x00, 0x00, 0x04]
            };
            encode_loginack_with_version(
                &mut login_resp,
                "Microsoft SQL Server",
                sql_ver.loginack_prog_version(),
                tds_ver_be,
            );
            if req.feature_ext {
                encode_featureextack_with(&mut login_resp, fedauth_used, req.column_encryption);
            }
            encode_done(&mut login_resp, 0xFD, 0x0000, 0x0000, 0);
            write_tds_message(
                &mut stream,
                PacketType::TabularResult,
                sess_spid,
                max_packet_size,
                &login_resp,
            )
            .await?;
            s
        }
        Err(err) => {
            if err.number == 18456 {
                engine
                    .metrics()
                    .auth_failures
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if let (Some(lim), Some(ip)) = (&limits.login_rate_limiter, peer_ip) {
                    lim.record_failure(ip);
                }
            }
            let login_err = if err.number == 911 {
                pockettsql_types::SqlError::new(
                    4060,
                    11,
                    1,
                    format!(
                        "Cannot open database \"{db_req}\" requested by the login. The login failed."
                    ),
                )
            } else {
                err
            };
            encode_error(&mut login_resp, &login_err);
            encode_done(&mut login_resp, 0xFD, 0x0002, 0x0000, 0);
            write_tds_message(
                &mut stream,
                PacketType::TabularResult,
                0,
                max_packet_size,
                &login_resp,
            )
            .await?;
            return Ok(None);
        }
    };
    Ok(Some(HandshakeOutcome {
        stream,
        session,
        max_packet_size,
        mars_enabled,
        client_ce,
    }))
}

enum InlineFastOutcome {
    /// Response was already written synchronously via `try_write_vectored_plain`.
    Written,
    /// Response encoded into `resp`; caller must write asynchronously then return buffers.
    WriteAsync {
        resp: Vec<u8>,
        pkt: Vec<u8>,
        fast: bool,
    },
    /// Compiled DML queued to `WriteCoordinator`; caller must await completion.
    PendingDml {
        pending: pockettsql_engine::CompiledDmlOutcome,
        is_rpc: bool,
        reset_prefix: Vec<u8>,
    },
    /// Statement is not eligible for the zero-copy fast path; copy payload and dispatch normally.
    Fallback,
}

/// Synchronous inline fast-path dispatcher. Keeps `stack_args: [(&str, FastRpcVal); 32]` and
/// all `ShardTdsScratch` borrows strictly on the synchronous call stack — NEVER across `.await`!
#[allow(clippy::too_many_arguments)]
fn try_dispatch_inline_fast_sync(
    stream: &TdsStream,
    session: &mut Session,
    pkt_type: PacketType,
    pkt_status: u8,
    raw_payload: &[u8],
    spid: u16,
    max_packet_size: usize,
    max_body: usize,
    client_ce: bool,
    is_io_shard: bool,
    scratch: &mut ShardTdsScratch,
) -> std::io::Result<InlineFastOutcome> {
    try_dispatch_inline_fast_split(
        stream,
        session,
        pkt_type,
        pkt_status,
        raw_payload,
        spid,
        max_packet_size,
        max_body,
        client_ce,
        is_io_shard,
        &mut scratch.sql_scratch,
        &mut scratch.rpc_scratch,
        &mut scratch.resp_buf,
        &mut scratch.pkt_scratch,
    )
}

#[allow(clippy::too_many_arguments)]
async fn finish_pending_dml(
    stream: &mut TdsStream,
    session: &mut Session,
    pending: pockettsql_engine::CompiledDmlOutcome,
    is_rpc: bool,
    mut resp: Vec<u8>,
    spid: u16,
    max_packet_size: usize,
) -> std::io::Result<bool> {
    let done = session.complete_compiled_dml(pending).await.transpose();
    let Some(done) = done else {
        return Ok(false);
    };
    match done {
        Ok((row_count, cur_cmd)) => {
            if is_rpc {
                if !session.is_nocount() {
                    encode_done(&mut resp, 0xFF, 0x0011, cur_cmd, row_count);
                }
                encode_done(&mut resp, 0xFE, 0x0000, 0x00E0, 0);
            } else {
                let (st, cnt) = if session.is_nocount() {
                    (0x0000, 0)
                } else {
                    (0x0010, row_count)
                };
                encode_done(&mut resp, 0xFD, st, cur_cmd, cnt);
            }
        }
        Err(err) => {
            encode_error(&mut resp, &err);
            if is_rpc {
                encode_done(&mut resp, 0xFE, 0x0002, 0x00E0, 0);
            } else {
                encode_done(&mut resp, 0xFD, 0x0002, 0x0000, 0);
            }
        }
    }
    let mut pkt = with_shard_scratch(|s| std::mem::take(&mut s.pkt_scratch));
    let write_res = write_tabular_fast(stream, spid, max_packet_size, &resp, &mut pkt).await;
    return_shard_resp_and_pkt(resp, pkt);
    write_res?;
    Ok(true)
}

enum InlineGeneralOutcome {
    Encoded { resp: Vec<u8>, pkt: Vec<u8> },
    Streamed { outputs: Vec<ExecOutput>, is_rpc: bool },
    Interruptible,
}

#[allow(clippy::too_many_arguments)]
fn try_inline_general_sync(
    session: &mut Session,
    pkt_type: PacketType,
    pkt_status: u8,
    payload: &[u8],
    client_ce: bool,
    max_body: usize,
    is_io_shard: bool,
    can_fast_reset: bool,
    skip_fast_select: bool,
) -> std::io::Result<InlineGeneralOutcome> {
    with_shard_scratch(|scratch| {
        match pkt_type {
            PacketType::SqlBatch => {
                let body = skip_all_headers(payload);
                decode_utf16le_into(body, &mut scratch.sql_scratch);
                if !skip_fast_select && (pkt_status & 0x18) == 0 {
                    scratch.resp_buf.clear();
                    let mut sink = TdsDirectRowSink {
                        row_start: None,
                        buf: &mut scratch.resp_buf,
                        client_ce,
                        max_body,
                        rows: 0,
                        aborted: false,
                        error: None,
                    };
                    match session.execute_compiled_select_streaming(
                        &scratch.sql_scratch,
                        "",
                        &[],
                        client_ce,
                        &mut sink,
                    ) {
                        Ok(Some(row_count)) => {
                            let (status, count) = if session.is_nocount() {
                                (0, 0)
                            } else {
                                (0x0010, row_count)
                            };
                            encode_done(&mut scratch.resp_buf, 0xFD, status, 0x00C1, count);
                            if is_io_shard {
                                session.detach_shard_conn_if_clean();
                            }
                            return Ok(InlineGeneralOutcome::Encoded {
                                resp: std::mem::take(&mut scratch.resp_buf),
                                pkt: std::mem::take(&mut scratch.pkt_scratch),
                            });
                        }
                        Ok(None) => {
                            scratch.resp_buf.clear();
                        }
                        Err(err) => {
                            sink.discard_incomplete_row();
                            encode_error(&mut scratch.resp_buf, &err);
                            encode_done(&mut scratch.resp_buf, 0xFD, 0x0002, 0x0000, 0);
                            if is_io_shard {
                                session.detach_shard_conn_if_clean();
                            }
                            return Ok(InlineGeneralOutcome::Encoded {
                                resp: std::mem::take(&mut scratch.resp_buf),
                                pkt: std::mem::take(&mut scratch.pkt_scratch),
                            });
                        }
                    }
                }
                if session.is_fast_inline_sql(&scratch.sql_scratch) {
                    debug!(spid = session.session_id, sql = %scratch.sql_scratch, "TDS SQL_BATCH (inline)");
                    scratch.resp_buf.clear();
                    if (pkt_status & 0x18) != 0 {
                        reset_for_request(session, pkt_status, &mut scratch.resp_buf)
                            .map_err(|e| std::io::Error::other(e.to_string()))?;
                    }
                    let outputs = session.execute_batch_stream(&scratch.sql_scratch);
                    // Detach back to SHARD_CONN_POOL immediately before any multi-packet
                    // async TCP write (e.g. large LOB rows), so sibling connections on this
                    // shard reuse the pooled SQLite connection instead of opening new ones.
                    if is_io_shard {
                        session.detach_shard_conn_if_clean();
                    }
                    let total_rows: usize = outputs
                        .iter()
                        .filter_map(|o| match o {
                            ExecOutput::ResultSet(rs) | ExecOutput::Unfinished(rs) => {
                                Some(rs.rows.len())
                            }
                            _ => None,
                        })
                        .sum();
                    if total_rows <= 64 || !scratch.resp_buf.is_empty() {
                        encode_outputs(&mut scratch.resp_buf, &outputs, false, client_ce, max_body);
                        return Ok(InlineGeneralOutcome::Encoded {
                            resp: std::mem::take(&mut scratch.resp_buf),
                            pkt: std::mem::take(&mut scratch.pkt_scratch),
                        });
                    }
                    return Ok(InlineGeneralOutcome::Streamed {
                        outputs,
                        is_rpc: false,
                    });
                }
            }
            PacketType::Rpc => {
                let body = skip_all_headers(payload);
                if !skip_fast_select
                    && can_fast_reset
                    && let Some(fast_exec) = try_parse_sp_executesql_or_execute_fast(
                        body,
                        &mut scratch.rpc_scratch,
                        |h, s, p| {
                            if (pkt_status & 0x18) != 0 {
                                false
                            } else {
                                session.lookup_prepared_into(h, s, p)
                            }
                        },
                    )
                {
                    let mut stack_args = [("", FastRpcVal::Null); 32];
                    let n_args = fast_exec.fill_args(&mut stack_args);
                    scratch.resp_buf.clear();
                    if (pkt_status & 0x18) != 0 {
                        reset_for_request(session, pkt_status, &mut scratch.resp_buf)
                            .map_err(|e| std::io::Error::other(e.to_string()))?;
                    }
                    let mut sink = TdsDirectRowSink {
                        row_start: None,
                        buf: &mut scratch.resp_buf,
                        client_ce,
                        max_body,
                        rows: 0,
                        aborted: false,
                        error: None,
                    };
                    match session.execute_compiled_select_streaming(
                        fast_exec.stmt_sql,
                        fast_exec.pdef_sql,
                        &stack_args[..n_args],
                        client_ce,
                        &mut sink,
                    ) {
                        Ok(Some(row_count)) => {
                            let (status, count) = if session.is_nocount() {
                                (0x0001, 0)
                            } else {
                                (0x0011, row_count)
                            };
                            encode_done(&mut scratch.resp_buf, 0xFF, status, 0x00C1, count);
                            encode_done(&mut scratch.resp_buf, 0xFE, 0x0000, 0x00E0, 0);
                            if is_io_shard {
                                session.detach_shard_conn_if_clean();
                            }
                            return Ok(InlineGeneralOutcome::Encoded {
                                resp: std::mem::take(&mut scratch.resp_buf),
                                pkt: std::mem::take(&mut scratch.pkt_scratch),
                            });
                        }
                        Ok(None) => {
                            scratch.resp_buf.clear();
                        }
                        Err(err) => {
                            sink.discard_incomplete_row();
                            encode_error(&mut scratch.resp_buf, &err);
                            encode_done(&mut scratch.resp_buf, 0xFE, 0x0002, 0x00E0, 0);
                            if is_io_shard {
                                session.detach_shard_conn_if_clean();
                            }
                            return Ok(InlineGeneralOutcome::Encoded {
                                resp: std::mem::take(&mut scratch.resp_buf),
                                pkt: std::mem::take(&mut scratch.pkt_scratch),
                            });
                        }
                    }
                }
                if let Ok(call) = parse_rpc(body) {
                    let is_sp_exec = call.proc_id == Some(10)
                        || call.proc_name.eq_ignore_ascii_case("sp_executesql")
                        || call.proc_name.eq_ignore_ascii_case("dbo.sp_executesql");
                    let fast_rpc = is_sp_exec
                        && call.params.first().is_some_and(|p| {
                            let stmt_sql = p.value.to_display_string();
                            session.is_fast_inline_sql(&stmt_sql)
                        });
                    if fast_rpc {
                        debug!(
                            spid = session.session_id,
                            proc_name = %call.proc_name,
                            proc_id = ?call.proc_id,
                            "TDS RPC (inline)"
                        );
                        scratch.resp_buf.clear();
                        if (pkt_status & 0x18) != 0 {
                            reset_for_request(session, pkt_status, &mut scratch.resp_buf)
                                .map_err(|e| std::io::Error::other(e.to_string()))?;
                        }
                        match session.execute_rpc_wire(call) {
                            Ok(outputs) => {
                                if is_io_shard {
                                    session.detach_shard_conn_if_clean();
                                }
                                let total_rows: usize = outputs
                                    .iter()
                                    .filter_map(|o| match o {
                                        ExecOutput::ResultSet(rs) | ExecOutput::Unfinished(rs) => {
                                            Some(rs.rows.len())
                                        }
                                        _ => None,
                                    })
                                    .sum();
                                if total_rows <= 64 || !scratch.resp_buf.is_empty() {
                                    encode_outputs(
                                        &mut scratch.resp_buf,
                                        &outputs,
                                        true,
                                        client_ce,
                                        max_body,
                                    );
                                    return Ok(InlineGeneralOutcome::Encoded {
                                        resp: std::mem::take(&mut scratch.resp_buf),
                                        pkt: std::mem::take(&mut scratch.pkt_scratch),
                                    });
                                }
                                return Ok(InlineGeneralOutcome::Streamed {
                                    outputs,
                                    is_rpc: true,
                                });
                            }
                            Err(err) => {
                                if is_io_shard {
                                    session.detach_shard_conn_if_clean();
                                }
                                encode_error(&mut scratch.resp_buf, &err);
                                encode_done(&mut scratch.resp_buf, 0xFE, 0x0002, 0x00E0, 0);
                                return Ok(InlineGeneralOutcome::Encoded {
                                    resp: std::mem::take(&mut scratch.resp_buf),
                                    pkt: std::mem::take(&mut scratch.pkt_scratch),
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(InlineGeneralOutcome::Interruptible)
    })
}

/// Out-of-line general/slow packet handler called via `Box::pin(...)` so its state machine
/// (including `run_interruptible_direct` and `write_outputs_streamed_with_bufs`) never inflates
/// the `handle_connection_with_limits` Future.
#[allow(clippy::too_many_arguments)]
async fn handle_slow_packet(
    mut session: Box<Session>,
    stream: &mut TdsStream,
    read_buf: &mut BytesMut,
    pkt_type: PacketType,
    pkt_status: u8,
    payload: Vec<u8>,
    max_msg_bytes: usize,
    max_packet_size: usize,
    query_timeout: Option<Duration>,
    metrics_ref: &Arc<pockettsql_engine::EngineMetrics>,
    client_ce: bool,
    is_io_shard: bool,
    can_base_inline: bool,
    can_fast_reset: bool,
    skip_fast_select: bool,
) -> std::io::Result<Option<Box<Session>>> {
    let spid = session.session_id as u16;
    let max_body = max_packet_size.saturating_sub(PacketHeader::SIZE).max(512);
    match pkt_type {
        PacketType::SqlBatch | PacketType::Rpc => {
            if can_base_inline {
                match try_inline_general_sync(
                    &mut session,
                    pkt_type,
                    pkt_status,
                    &payload,
                    client_ce,
                    max_body,
                    is_io_shard,
                    can_fast_reset,
                    skip_fast_select,
                )? {
                    InlineGeneralOutcome::Encoded { resp, mut pkt } => {
                        let res = write_tds_message_buf(
                            stream,
                            PacketType::TabularResult,
                            spid,
                            max_packet_size,
                            &resp,
                            &mut pkt,
                        )
                        .await;
                        return_shard_resp_and_pkt(resp, pkt);
                        return_shard_payload(payload);
                        res?;
                        return Ok(Some(session));
                    }
                    InlineGeneralOutcome::Streamed { outputs, is_rpc } => {
                        let (mut resp, mut pkt) = with_shard_scratch(|s| {
                            (
                                std::mem::take(&mut s.resp_buf),
                                std::mem::take(&mut s.pkt_scratch),
                            )
                        });
                        let res = write_outputs_streamed_with_bufs(
                            stream,
                            spid,
                            max_packet_size,
                            &outputs,
                            is_rpc,
                            client_ce,
                            Notifications::default(),
                            &mut resp,
                            &mut pkt,
                        )
                        .await;
                        return_shard_resp_and_pkt(resp, pkt);
                        return_shard_payload(payload);
                        res?;
                        return Ok(Some(session));
                    }
                    InlineGeneralOutcome::Interruptible => {}
                }
            }
            let mut pkt = with_shard_scratch(|s| std::mem::take(&mut s.pkt_scratch));
            let res = run_interruptible_direct(
                session,
                stream,
                read_buf,
                max_msg_bytes,
                max_packet_size,
                query_timeout,
                metrics_ref,
                client_ce,
                &mut pkt,
                move |s| {
                    execute_tds_request_outcome(s, pkt_type, pkt_status, payload, client_ce, max_body)
                },
            )
            .await;
            return_shard_resp_and_pkt(Vec::new(), pkt);
            match res {
                Ok(Some(mut sess)) => {
                    if is_io_shard {
                        sess.detach_shard_conn_if_clean();
                    }
                    Ok(Some(sess))
                }
                other => other,
            }
        }
        PacketType::BulkLoad | PacketType::TransactionManager => {
            let mut pkt = with_shard_scratch(|s| std::mem::take(&mut s.pkt_scratch));
            let res = run_interruptible_direct(
                session,
                stream,
                read_buf,
                max_msg_bytes,
                max_packet_size,
                query_timeout,
                metrics_ref,
                client_ce,
                &mut pkt,
                move |s| {
                    execute_tds_request_outcome(s, pkt_type, pkt_status, payload, client_ce, max_body)
                },
            )
            .await;
            return_shard_resp_and_pkt(Vec::new(), pkt);
            match res {
                Ok(Some(mut sess)) => {
                    if is_io_shard {
                        sess.detach_shard_conn_if_clean();
                    }
                    Ok(Some(sess))
                }
                other => other,
            }
        }
        PacketType::Attention => {
            let resp =
                execute_tds_request(&mut session, pkt_type, pkt_status, payload, client_ce, max_body);
            let mut pkt = with_shard_scratch(|s| std::mem::take(&mut s.pkt_scratch));
            let res = write_tds_message_buf(
                stream,
                PacketType::TabularResult,
                spid,
                max_packet_size,
                &resp,
                &mut pkt,
            )
            .await;
            return_shard_resp_and_pkt(Vec::new(), pkt);
            res?;
            Ok(Some(session))
        }
        other => {
            warn!(?other, "Unhandled TDS packet type");
            return_shard_payload(payload);
            Ok(None)
        }
    }
}

pub async fn handle_connection(
    tcp: TcpStream,
    engine: Arc<Engine>,
    tls_config: Option<Arc<ServerConfig>>,
) -> std::io::Result<()> {
    handle_connection_with_limits(tcp, engine, tls_config, ConnectionLimits::default()).await
}

enum PlainReadStep {
    WouldBlock,
    Eof,
    Written,
    WriteAsync {
        resp: Vec<u8>,
        pkt: Vec<u8>,
        fast: bool,
    },
    PendingDml {
        pending: pockettsql_engine::CompiledDmlOutcome,
        is_rpc: bool,
        reset_prefix: Vec<u8>,
        fallback_payload: Vec<u8>,
        pkt_type: PacketType,
        pkt_status: u8,
        can_base_inline: bool,
        can_fast_reset: bool,
    },
    SlowPacket {
        pkt_type: PacketType,
        pkt_status: u8,
        payload: Vec<u8>,
        can_base_inline: bool,
        can_fast_reset: bool,
        skip_fast_select: bool,
    },
    NeedMoreBytes,
}

#[allow(clippy::too_many_arguments)]
fn try_read_and_dispatch_plain_sync(
    stream: &TdsStream,
    session: &mut Session,
    read_buf: &mut BytesMut,
    max_msg_bytes: usize,
    max_packet_size: usize,
    query_timeout: Option<Duration>,
    client_ce: bool,
    is_io_shard: bool,
    allow_inline_runtime: bool,
) -> std::io::Result<PlainReadStep> {
    with_shard_scratch(|scratch| {
        scratch.shrink_if_oversized();
        let n = match stream.try_read_plain(&mut scratch.read_buf[..]) {
            Some(Ok(0)) => return Ok(PlainReadStep::Eof),
            Some(Ok(n)) => n,
            Some(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                return Ok(PlainReadStep::WouldBlock);
            }
            Some(Err(e)) => return Err(e),
            None => return Ok(PlainReadStep::NeedMoreBytes),
        };
        if n >= PacketHeader::SIZE {
            let hdr_arr: [u8; 8] = scratch.read_buf[..PacketHeader::SIZE]
                .try_into()
                .expect("slice len checked");
            let hdr = PacketHeader::from_bytes(&hdr_arr)?;
            let pkt_len = hdr.length as usize;
            let body_len = pkt_len - PacketHeader::SIZE;
            if body_len > max_msg_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("TDS message exceeds maximum allowed size ({max_msg_bytes} bytes)"),
                ));
            }
            if (hdr.status & 0x01) != 0 && pkt_len <= n {
                if pkt_len < n {
                    read_buf.extend_from_slice(&scratch.read_buf[pkt_len..n]);
                }
                let pkt_type = hdr.packet_type;
                let pkt_status = hdr.status;
                let spid = session.session_id as u16;
                if pkt_status & 0x02 != 0 {
                    scratch.resp_buf.clear();
                    ignore_event(session, pkt_type, &mut scratch.resp_buf);
                    if try_write_tabular_fast_sync(stream, spid, max_packet_size, &scratch.resp_buf)
                    {
                        return Ok(PlainReadStep::Written);
                    }
                    return Ok(PlainReadStep::WriteAsync {
                        resp: std::mem::take(&mut scratch.resp_buf),
                        pkt: std::mem::take(&mut scratch.pkt_scratch),
                        fast: true,
                    });
                }
                if is_io_shard
                    && let Err(err) = session.attach_shard_conn()
                {
                    scratch.resp_buf.clear();
                    encode_error(&mut scratch.resp_buf, &err);
                    encode_done(&mut scratch.resp_buf, 0xFD, 0x0002, 0x0000, 0);
                    if try_write_tabular_fast_sync(stream, spid, max_packet_size, &scratch.resp_buf)
                    {
                        return Ok(PlainReadStep::Written);
                    }
                    return Ok(PlainReadStep::WriteAsync {
                        resp: std::mem::take(&mut scratch.resp_buf),
                        pkt: std::mem::take(&mut scratch.pkt_scratch),
                        fast: true,
                    });
                }
                if pkt_type != PacketType::BulkLoad {
                    session.cancel_pending_bulk();
                }
                let max_body = max_packet_size.saturating_sub(PacketHeader::SIZE).max(512);
                let can_reset = (pkt_status & 0x18) == 0
                    || session.can_reset_connection_inline((pkt_status & 0x10) != 0);
                let can_base_inline = allow_inline_runtime
                    && query_timeout.is_none()
                    && session.can_execute_without_transaction()
                    && !session.has_replication_hook()
                    && can_reset;
                let can_fast_reset = (pkt_status & 0x18) == 0 || session.is_reset_clean();
                let mut tried_fast_select = false;
                if can_base_inline
                    && can_fast_reset
                    && matches!(pkt_type, PacketType::SqlBatch | PacketType::Rpc)
                {
                    tried_fast_select = true;
                    // Copy the slice pointer out via split borrow on `scratch` fields by
                    // temporarily taking `read_buf` is unnecessary if we pass `&raw_payload`
                    // from a stack-borrowed slice — `read_buf` is distinct from other fields!
                    let raw_payload: &[u8] = &scratch.read_buf[PacketHeader::SIZE..pkt_len];
                    // SAFETY / borrow split: `try_dispatch_inline_fast_sync` uses sql/rpc/resp/pkt
                    // scratch, never `read_buf`. Copy into a stack array for <=4 KiB or pass split.
                    let outcome = try_dispatch_inline_fast_split(
                        stream,
                        session,
                        pkt_type,
                        pkt_status,
                        raw_payload,
                        spid,
                        max_packet_size,
                        max_body,
                        client_ce,
                        is_io_shard,
                        &mut scratch.sql_scratch,
                        &mut scratch.rpc_scratch,
                        &mut scratch.resp_buf,
                        &mut scratch.pkt_scratch,
                    )?;
                    match outcome {
                        InlineFastOutcome::Written => return Ok(PlainReadStep::Written),
                        InlineFastOutcome::WriteAsync { resp, pkt, fast } => {
                            return Ok(PlainReadStep::WriteAsync { resp, pkt, fast });
                        }
                        InlineFastOutcome::PendingDml {
                            pending,
                            is_rpc,
                            reset_prefix,
                        } => {
                            scratch.payload_scratch.clear();
                            scratch.payload_scratch.extend_from_slice(raw_payload);
                            return Ok(PlainReadStep::PendingDml {
                                pending,
                                is_rpc,
                                reset_prefix,
                                fallback_payload: std::mem::take(&mut scratch.payload_scratch),
                                pkt_type,
                                pkt_status,
                                can_base_inline,
                                can_fast_reset,
                            });
                        }
                        InlineFastOutcome::Fallback => {}
                    }
                }
                scratch.payload_scratch.clear();
                scratch
                    .payload_scratch
                    .extend_from_slice(&scratch.read_buf[PacketHeader::SIZE..pkt_len]);
                return Ok(PlainReadStep::SlowPacket {
                    pkt_type,
                    pkt_status,
                    payload: std::mem::take(&mut scratch.payload_scratch),
                    can_base_inline,
                    can_fast_reset,
                    skip_fast_select: tried_fast_select,
                });
            }
        }
        read_buf.extend_from_slice(&scratch.read_buf[..n]);
        Ok(PlainReadStep::NeedMoreBytes)
    })
}

/// Split-borrow variant of `try_dispatch_inline_fast_sync` so `scratch.read_buf` can remain
/// borrowed immutably while `sql_scratch`, `rpc_scratch`, `resp_buf`, and `pkt_scratch` are mutated.
#[allow(clippy::too_many_arguments)]
fn try_dispatch_inline_fast_split(
    stream: &TdsStream,
    session: &mut Session,
    pkt_type: PacketType,
    pkt_status: u8,
    raw_payload: &[u8],
    spid: u16,
    max_packet_size: usize,
    max_body: usize,
    client_ce: bool,
    is_io_shard: bool,
    sql_scratch: &mut String,
    rpc_scratch: &mut RpcFastScratch,
    resp_buf: &mut Vec<u8>,
    pkt_scratch: &mut Vec<u8>,
) -> std::io::Result<InlineFastOutcome> {
    if pkt_type == PacketType::SqlBatch {
        let body = skip_all_headers(raw_payload);
        decode_utf16le_into(body, sql_scratch);
        resp_buf.clear();
        let reset_prefix_len = if (pkt_status & 0x18) != 0 {
            reset_for_request(session, pkt_status, resp_buf)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            resp_buf.len()
        } else {
            0
        };
        let first_sql_byte = sql_scratch
            .as_bytes()
            .iter()
            .copied()
            .find(|b| !b.is_ascii_whitespace());
        let mut sink = TdsDirectRowSink {
            row_start: None,
            buf: resp_buf,
            client_ce,
            max_body,
            rows: 0,
            aborted: false,
            error: None,
        };
        let select_res =
            if matches!(first_sql_byte, Some(b'I' | b'i' | b'U' | b'u' | b'D' | b'd')) {
                Ok(None)
            } else {
                session.execute_compiled_select_streaming(sql_scratch, "", &[], client_ce, &mut sink)
            };
        match select_res {
            Ok(Some(row_count)) => {
                let (status, count) = if session.is_nocount() {
                    (0, 0)
                } else {
                    (0x0010, row_count)
                };
                encode_done(resp_buf, 0xFD, status, 0x00C1, count);
                if is_io_shard {
                    session.detach_shard_conn_if_clean();
                }
                if try_write_tabular_fast_sync(stream, spid, max_packet_size, resp_buf) {
                    return Ok(InlineFastOutcome::Written);
                }
                return Ok(InlineFastOutcome::WriteAsync {
                    resp: std::mem::take(resp_buf),
                    pkt: std::mem::take(pkt_scratch),
                    fast: true,
                });
            }
            Ok(None) => {
                resp_buf.truncate(reset_prefix_len);
                match session.execute_compiled_dml_fast(sql_scratch, "", &[]) {
                    Ok(Some(pockettsql_engine::CompiledDmlOutcome::Done {
                        row_count,
                        cur_cmd,
                    })) => {
                        let (st, cnt) = if session.is_nocount() {
                            (0x0000, 0)
                        } else {
                            (0x0010, row_count)
                        };
                        encode_done(resp_buf, 0xFD, st, cur_cmd, cnt);
                        if is_io_shard {
                            session.detach_shard_conn_if_clean();
                        }
                        if try_write_tabular_fast_sync(stream, spid, max_packet_size, resp_buf) {
                            return Ok(InlineFastOutcome::Written);
                        }
                        return Ok(InlineFastOutcome::WriteAsync {
                            resp: std::mem::take(resp_buf),
                            pkt: std::mem::take(pkt_scratch),
                            fast: true,
                        });
                    }
                    Ok(Some(
                        pending @ pockettsql_engine::CompiledDmlOutcome::Pending { .. },
                    )) => {
                        if is_io_shard {
                            session.detach_shard_conn_if_clean();
                        }
                        let reset_prefix = if reset_prefix_len > 0 {
                            resp_buf[..reset_prefix_len].to_vec()
                        } else {
                            Vec::new()
                        };
                        return Ok(InlineFastOutcome::PendingDml {
                            pending,
                            is_rpc: false,
                            reset_prefix,
                        });
                    }
                    Ok(None) => return Ok(InlineFastOutcome::Fallback),
                    Err(err) => {
                        resp_buf.truncate(reset_prefix_len);
                        encode_error(resp_buf, &err);
                        encode_done(resp_buf, 0xFD, 0x0002, 0x0000, 0);
                        if is_io_shard {
                            session.detach_shard_conn_if_clean();
                        }
                        if try_write_tabular_fast_sync(stream, spid, max_packet_size, resp_buf) {
                            return Ok(InlineFastOutcome::Written);
                        }
                        return Ok(InlineFastOutcome::WriteAsync {
                            resp: std::mem::take(resp_buf),
                            pkt: std::mem::take(pkt_scratch),
                            fast: true,
                        });
                    }
                }
            }
            Err(err) => {
                sink.discard_incomplete_row();
                encode_error(resp_buf, &err);
                encode_done(resp_buf, 0xFD, 0x0002, 0x0000, 0);
                if is_io_shard {
                    session.detach_shard_conn_if_clean();
                }
                return Ok(InlineFastOutcome::WriteAsync {
                    resp: std::mem::take(resp_buf),
                    pkt: std::mem::take(pkt_scratch),
                    fast: false,
                });
            }
        }
    } else if pkt_type == PacketType::Rpc {
        let body = skip_all_headers(raw_payload);
        if let Some(fast_exec) =
            try_parse_sp_executesql_or_execute_fast(body, rpc_scratch, |h, s, p| {
                if (pkt_status & 0x18) != 0 {
                    false
                } else {
                    session.lookup_prepared_into(h, s, p)
                }
            })
        {
            let mut stack_args = [("", FastRpcVal::Null); 32];
            let n_args = fast_exec.fill_args(&mut stack_args);
            resp_buf.clear();
            let reset_prefix_len = if (pkt_status & 0x18) != 0 {
                reset_for_request(session, pkt_status, resp_buf)
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                resp_buf.len()
            } else {
                0
            };
            let mut sink = TdsDirectRowSink {
                row_start: None,
                buf: resp_buf,
                client_ce,
                max_body,
                rows: 0,
                aborted: false,
                error: None,
            };
            match session.execute_compiled_select_streaming(
                fast_exec.stmt_sql,
                fast_exec.pdef_sql,
                &stack_args[..n_args],
                client_ce,
                &mut sink,
            ) {
                Ok(Some(row_count)) => {
                    let (status, count) = if session.is_nocount() {
                        (0x0001, 0)
                    } else {
                        (0x0011, row_count)
                    };
                    encode_done(resp_buf, 0xFF, status, 0x00C1, count);
                    encode_done(resp_buf, 0xFE, 0x0000, 0x00E0, 0);
                    if is_io_shard {
                        session.detach_shard_conn_if_clean();
                    }
                    if try_write_tabular_fast_sync(stream, spid, max_packet_size, resp_buf) {
                        return Ok(InlineFastOutcome::Written);
                    }
                    return Ok(InlineFastOutcome::WriteAsync {
                        resp: std::mem::take(resp_buf),
                        pkt: std::mem::take(pkt_scratch),
                        fast: true,
                    });
                }
                Ok(None) => {
                    resp_buf.truncate(reset_prefix_len);
                    match session.execute_compiled_dml_fast(
                        fast_exec.stmt_sql,
                        fast_exec.pdef_sql,
                        &stack_args[..n_args],
                    ) {
                        Ok(Some(pockettsql_engine::CompiledDmlOutcome::Done {
                            row_count,
                            cur_cmd,
                        })) => {
                            if !session.is_nocount() {
                                encode_done(resp_buf, 0xFF, 0x0011, cur_cmd, row_count);
                            }
                            encode_done(resp_buf, 0xFE, 0x0000, 0x00E0, 0);
                            if is_io_shard {
                                session.detach_shard_conn_if_clean();
                            }
                            if try_write_tabular_fast_sync(stream, spid, max_packet_size, resp_buf)
                            {
                                return Ok(InlineFastOutcome::Written);
                            }
                            return Ok(InlineFastOutcome::WriteAsync {
                                resp: std::mem::take(resp_buf),
                                pkt: std::mem::take(pkt_scratch),
                                fast: true,
                            });
                        }
                        Ok(Some(
                            pending @ pockettsql_engine::CompiledDmlOutcome::Pending { .. },
                        )) => {
                            if is_io_shard {
                                session.detach_shard_conn_if_clean();
                            }
                            let reset_prefix = if reset_prefix_len > 0 {
                                resp_buf[..reset_prefix_len].to_vec()
                            } else {
                                Vec::new()
                            };
                            return Ok(InlineFastOutcome::PendingDml {
                                pending,
                                is_rpc: true,
                                reset_prefix,
                            });
                        }
                        Ok(None) => return Ok(InlineFastOutcome::Fallback),
                        Err(err) => {
                            resp_buf.truncate(reset_prefix_len);
                            encode_error(resp_buf, &err);
                            encode_done(resp_buf, 0xFE, 0x0002, 0x00E0, 0);
                            if is_io_shard {
                                session.detach_shard_conn_if_clean();
                            }
                            if try_write_tabular_fast_sync(stream, spid, max_packet_size, resp_buf)
                            {
                                return Ok(InlineFastOutcome::Written);
                            }
                            return Ok(InlineFastOutcome::WriteAsync {
                                resp: std::mem::take(resp_buf),
                                pkt: std::mem::take(pkt_scratch),
                                fast: true,
                            });
                        }
                    }
                }
                Err(err) => {
                    sink.discard_incomplete_row();
                    encode_error(resp_buf, &err);
                    encode_done(resp_buf, 0xFE, 0x0002, 0x00E0, 0);
                    if is_io_shard {
                        session.detach_shard_conn_if_clean();
                    }
                    return Ok(InlineFastOutcome::WriteAsync {
                        resp: std::mem::take(resp_buf),
                        pkt: std::mem::take(pkt_scratch),
                        fast: false,
                    });
                }
            }
        }
    }
    Ok(InlineFastOutcome::Fallback)
}

#[allow(clippy::too_many_arguments)]
async fn read_buffered_and_dispatch(
    mut session: Box<Session>,
    stream: &mut TdsStream,
    read_buf: &mut BytesMut,
    max_msg_bytes: usize,
    max_packet_size: usize,
    idle_timeout: Option<Duration>,
    query_timeout: Option<Duration>,
    metrics_ref: &Arc<pockettsql_engine::EngineMetrics>,
    client_ce: bool,
    is_io_shard: bool,
    allow_inline_runtime: bool,
) -> std::io::Result<Option<Box<Session>>> {
    if read_buf.is_empty() {
        session.park_for_idle_wait(is_io_shard);
    }
    let mut payload_scratch = with_shard_scratch(|s| {
        s.shrink_if_oversized();
        std::mem::take(&mut s.payload_scratch)
    });
    let next_span = if let Some(idle) = idle_timeout {
        match tokio::time::timeout(
            idle,
            read_tds_message_span(stream, read_buf, max_msg_bytes, &mut payload_scratch),
        )
        .await
        {
            Ok(m) => m?,
            Err(_) => {
                return_shard_payload(payload_scratch);
                debug!(spid = session.session_id, "Closing idle TDS connection");
                return Ok(None);
            }
        }
    } else {
        read_tds_message_span(stream, read_buf, max_msg_bytes, &mut payload_scratch).await?
    };

    let Some(span) = next_span else {
        return_shard_payload(payload_scratch);
        return Ok(None);
    };

    let (pkt_type, pkt_status, inline_pkt_len) = match span {
        TdsMsgSpan::Inline {
            pkt_type,
            status,
            pkt_len,
        } => (pkt_type, status, Some(pkt_len)),
        TdsMsgSpan::Assembled { pkt_type, status } => (pkt_type, status, None),
    };

    let spid = session.session_id as u16;
    if pkt_status & 0x02 != 0 {
        if let Some(len) = inline_pkt_len {
            read_buf.advance(len);
        }
        return_shard_payload(payload_scratch);
        let (resp, mut pkt) = with_shard_scratch(|s| {
            s.resp_buf.clear();
            ignore_event(&mut session, pkt_type, &mut s.resp_buf);
            (std::mem::take(&mut s.resp_buf), std::mem::take(&mut s.pkt_scratch))
        });
        let res = write_tabular_fast(stream, spid, max_packet_size, &resp, &mut pkt).await;
        return_shard_resp_and_pkt(resp, pkt);
        res?;
        return Ok(Some(session));
    }
    if is_io_shard
        && let Err(err) = session.attach_shard_conn()
    {
        if let Some(len) = inline_pkt_len {
            read_buf.advance(len);
        }
        return_shard_payload(payload_scratch);
        let (resp, mut pkt) = with_shard_scratch(|s| {
            s.resp_buf.clear();
            encode_error(&mut s.resp_buf, &err);
            encode_done(&mut s.resp_buf, 0xFD, 0x0002, 0x0000, 0);
            (std::mem::take(&mut s.resp_buf), std::mem::take(&mut s.pkt_scratch))
        });
        let res = write_tabular_fast(stream, spid, max_packet_size, &resp, &mut pkt).await;
        return_shard_resp_and_pkt(resp, pkt);
        res?;
        return Ok(Some(session));
    }

    if pkt_type != PacketType::BulkLoad {
        session.cancel_pending_bulk();
    }
    let max_body = max_packet_size.saturating_sub(PacketHeader::SIZE).max(512);
    let can_reset = (pkt_status & 0x18) == 0
        || session.can_reset_connection_inline((pkt_status & 0x10) != 0);
    let can_base_inline = allow_inline_runtime
        && query_timeout.is_none()
        && session.can_execute_without_transaction()
        && !session.has_replication_hook()
        && can_reset;
    let can_fast_reset = (pkt_status & 0x18) == 0 || session.is_reset_clean();

    let mut tried_fast_select = false;
    if let Some(pkt_len) = inline_pkt_len {
        if can_base_inline
            && can_fast_reset
            && matches!(pkt_type, PacketType::SqlBatch | PacketType::Rpc)
        {
            tried_fast_select = true;
            let outcome = with_shard_scratch(|scratch| {
                try_dispatch_inline_fast_sync(
                    stream,
                    &mut session,
                    pkt_type,
                    pkt_status,
                    &read_buf[PacketHeader::SIZE..pkt_len],
                    spid,
                    max_packet_size,
                    max_body,
                    client_ce,
                    is_io_shard,
                    scratch,
                )
            })?;
            match outcome {
                InlineFastOutcome::Written => {
                    read_buf.advance(pkt_len);
                    return_shard_payload(payload_scratch);
                    return Ok(Some(session));
                }
                InlineFastOutcome::WriteAsync { resp, mut pkt, fast } => {
                    read_buf.advance(pkt_len);
                    return_shard_payload(payload_scratch);
                    let res = if fast {
                        write_tabular_fast(stream, spid, max_packet_size, &resp, &mut pkt).await
                    } else {
                        write_tds_message_buf(
                            stream,
                            PacketType::TabularResult,
                            spid,
                            max_packet_size,
                            &resp,
                            &mut pkt,
                        )
                        .await
                    };
                    return_shard_resp_and_pkt(resp, pkt);
                    res?;
                    return Ok(Some(session));
                }
                InlineFastOutcome::PendingDml {
                    pending,
                    is_rpc,
                    reset_prefix,
                } => {
                    if finish_pending_dml(
                        stream,
                        &mut session,
                        pending,
                        is_rpc,
                        reset_prefix,
                        spid,
                        max_packet_size,
                    )
                    .await?
                    {
                        read_buf.advance(pkt_len);
                        return_shard_payload(payload_scratch);
                        return Ok(Some(session));
                    }
                }
                InlineFastOutcome::Fallback => {}
            }
        }
        payload_scratch.clear();
        payload_scratch.extend_from_slice(&read_buf[PacketHeader::SIZE..pkt_len]);
        read_buf.advance(pkt_len);
    }

    handle_slow_packet(
        session,
        stream,
        read_buf,
        pkt_type,
        pkt_status,
        payload_scratch,
        max_msg_bytes,
        max_packet_size,
        query_timeout,
        metrics_ref,
        client_ce,
        is_io_shard,
        can_base_inline,
        can_fast_reset,
        tried_fast_select,
    )
    .await
}

pub async fn handle_connection_with_limits(
    tcp: TcpStream,
    engine: Arc<Engine>,
    tls_config: Option<Arc<ServerConfig>>,
    limits: ConnectionLimits,
) -> std::io::Result<()> {
    let _conn_guard = ActiveConnGuard::new(Arc::clone(engine.metrics()));
    let _ = tcp.set_nodelay(true);
    let local_sa = tcp.local_addr().ok();
    let peer_ip = limits
        .peer_ip
        .or_else(|| tcp.peer_addr().ok().map(|sa| sa.ip()));

    let handshake_timeout = limits.handshake_timeout;
    let max_msg_bytes = limits.max_message_bytes;
    let idle_timeout = limits.idle_timeout;
    let query_timeout = limits.query_timeout;
    let metrics_ref = Arc::clone(engine.metrics());

    let handshake_res = Box::pin(tokio::time::timeout(
        handshake_timeout,
        run_handshake(tcp, engine, tls_config, &limits, local_sa, peer_ip),
    ))
    .await;
    drop(limits);

    let HandshakeOutcome {
        mut stream,
        mut session,
        max_packet_size,
        mars_enabled,
        client_ce,
    } = match handshake_res {
        Ok(res) => match res? {
            Some(v) => v,
            None => return Ok(()),
        },
        Err(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "TDS handshake timed out",
            ));
        }
    };

    if mars_enabled {
        if let Err(err) = session.attach_shard_conn() {
            return Err(std::io::Error::other(err.message));
        }
        return Box::pin(mars::handle_mars_connection(
            stream,
            session,
            max_packet_size,
            client_ce,
            max_msg_bytes,
            query_timeout,
        ))
        .await;
    }

    // Start with 0-byte `BytesMut`: idle plain-TCP connections borrow the per-shard 8 KiB
    // read buffer and allocate per-connection storage only when a partial/pipelined packet
    // spans reads (releasing it back to empty once consumed).
    let mut read_buf = BytesMut::new();
    let is_io_shard = DEDICATED_IO_SHARD.with(|c| c.get());
    let allow_inline_runtime = is_io_shard
        || tokio::runtime::Handle::current().runtime_flavor()
            == tokio::runtime::RuntimeFlavor::MultiThread;

    loop {
        if stream.is_plain() && read_buf.is_empty() {
            if read_buf.capacity() > 0 {
                read_buf = BytesMut::new();
            }
            match try_read_and_dispatch_plain_sync(
                &stream,
                &mut session,
                &mut read_buf,
                max_msg_bytes,
                max_packet_size,
                query_timeout,
                client_ce,
                is_io_shard,
                allow_inline_runtime,
            )? {
                PlainReadStep::Written => continue,
                PlainReadStep::Eof => break,
                PlainReadStep::WouldBlock => {
                    session.park_for_idle_wait(is_io_shard);
                    if let Some(idle) = idle_timeout {
                        match tokio::time::timeout(idle, stream.readable_plain()).await {
                            Ok(r) => r?,
                            Err(_) => {
                                debug!(spid = session.session_id, "Closing idle TDS connection");
                                break;
                            }
                        }
                    } else {
                        stream.readable_plain().await?;
                    }
                    continue;
                }
                PlainReadStep::WriteAsync { resp, mut pkt, fast } => {
                    let spid = session.session_id as u16;
                    let res = if fast {
                        write_tabular_fast(&mut stream, spid, max_packet_size, &resp, &mut pkt)
                            .await
                    } else {
                        write_tds_message_buf(
                            &mut stream,
                            PacketType::TabularResult,
                            spid,
                            max_packet_size,
                            &resp,
                            &mut pkt,
                        )
                        .await
                    };
                    return_shard_resp_and_pkt(resp, pkt);
                    res?;
                    continue;
                }
                PlainReadStep::PendingDml {
                    pending,
                    is_rpc,
                    reset_prefix,
                    fallback_payload,
                    pkt_type,
                    pkt_status,
                    can_base_inline,
                    can_fast_reset,
                } => {
                    let spid = session.session_id as u16;
                    let handled = Box::pin(finish_pending_dml(
                        &mut stream,
                        &mut session,
                        pending,
                        is_rpc,
                        reset_prefix,
                        spid,
                        max_packet_size,
                    ))
                    .await?;
                    if handled {
                        return_shard_payload(fallback_payload);
                        continue;
                    }
                    session = match Box::pin(handle_slow_packet(
                        session,
                        &mut stream,
                        &mut read_buf,
                        pkt_type,
                        pkt_status,
                        fallback_payload,
                        max_msg_bytes,
                        max_packet_size,
                        query_timeout,
                        &metrics_ref,
                        client_ce,
                        is_io_shard,
                        can_base_inline,
                        can_fast_reset,
                        true,
                    ))
                    .await?
                    {
                        Some(next_sess) => next_sess,
                        None => break,
                    };
                    continue;
                }
                PlainReadStep::SlowPacket {
                    pkt_type,
                    pkt_status,
                    payload,
                    can_base_inline,
                    can_fast_reset,
                    skip_fast_select,
                } => {
                    session = match Box::pin(handle_slow_packet(
                        session,
                        &mut stream,
                        &mut read_buf,
                        pkt_type,
                        pkt_status,
                        payload,
                        max_msg_bytes,
                        max_packet_size,
                        query_timeout,
                        &metrics_ref,
                        client_ce,
                        is_io_shard,
                        can_base_inline,
                        can_fast_reset,
                        skip_fast_select,
                    ))
                    .await?
                    {
                        Some(next_sess) => next_sess,
                        None => break,
                    };
                    continue;
                }
                PlainReadStep::NeedMoreBytes => {}
            }
        }

        // TLS streams, pipelined leftovers, or partial/multi-packet TCP frames.
        session = match Box::pin(read_buffered_and_dispatch(
            session,
            &mut stream,
            &mut read_buf,
            max_msg_bytes,
            max_packet_size,
            idle_timeout,
            query_timeout,
            &metrics_ref,
            client_ce,
            is_io_shard,
            allow_inline_runtime,
        ))
        .await?
        {
            Some(next_sess) => next_sess,
            None => break,
        };
        if read_buf.is_empty() && (stream.is_plain() || read_buf.capacity() > 64 * 1024) {
            read_buf = BytesMut::new();
        }
    }

    Ok(())
}

fn execute_bulk(s: &mut Session, payload: &[u8], client_ce: bool) -> Result<u64, SqlError> {
    s.observe_transactions();
    let (cols, rows) = parse_bulk_load_payload(payload, client_ce)
        .inspect_err(|_| s.cancel_pending_bulk())?;
    s.execute_bulk_rows(&cols, rows)
}

fn encode_bulk(resp: &mut Vec<u8>, result: Result<u64, SqlError>, mut tx: Notifications) {
    tx.emit(resp, usize::MAX);
    match result {
        Ok(count) => encode_done(resp, 0xFD, tx.status(0x0010), 0x00F0, count),
        Err(err) => {
            encode_error(resp, &err);
            encode_done(resp, 0xFD, tx.status(0x0002), 0x0000, 0);
        }
    }
}

fn encode_attention(s: &mut Session, out: TdsWorkOutcome) -> Vec<u8> {
    let mut attn = Vec::new();
    let mut tx = Notifications::from(s.take_transaction_trace());
    tx.emit(&mut attn, usize::MAX);
    match out {
        TdsWorkOutcome::Outputs { outputs, .. } => {
            if let Some(ExecOutput::Error(error)) = outputs.last()
                && error.is_attention()
            {
                encode_error(&mut attn, error);
            }
        }
        // Bulk timeout reports termination INFO without the SQL
        // batch's severity-11 ERROR. SqlClient adds its own cancel.
        TdsWorkOutcome::Bulk(Err(error)) if error.is_attention() => {
            crate::tokens::encode_termination_info(&mut attn, &error);
        }
        _ => {}
    }
    encode_done(&mut attn, 0xFD, tx.status(0x0020), 0x0000, 0);
    attn
}

fn execute_tds_request_outcome(
    s: &mut Session,
    pkt_type: PacketType,
    pkt_status: u8,
    payload: Vec<u8>,
    client_ce: bool,
    max_body: usize,
) -> TdsWorkOutcome {
    if pkt_status & 2 != 0 {
        return TdsWorkOutcome::Raw(execute_tds_request(s, pkt_type, pkt_status, payload, client_ce, max_body));
    }
    match pkt_type {
        PacketType::SqlBatch => {
            if (pkt_status & 0x18) != 0 {
                return TdsWorkOutcome::Raw(execute_tds_request(
                    s, pkt_type, pkt_status, payload, client_ce, max_body,
                ));
            }
            s.observe_transactions();
            let body = skip_all_headers(&payload);
            let sql = decode_utf16le(body);
            debug!(spid = s.session_id, sql = %sql, "TDS SQL_BATCH");
            let outputs = s.execute_batch_stream(&sql);
            TdsWorkOutcome::Outputs {
                outputs,
                is_rpc: false,
            }
        }
        PacketType::Rpc => {
            if (pkt_status & 0x18) != 0 {
                return TdsWorkOutcome::Raw(execute_tds_request(
                    s, pkt_type, pkt_status, payload, client_ce, max_body,
                ));
            }
            s.observe_transactions();
            let body = skip_all_headers(&payload);
            match parse_rpc(body) {
                Ok(call) => {
                    debug!(spid = s.session_id, proc_name = %call.proc_name, proc_id = ?call.proc_id, "TDS RPC");
                    match s.execute_rpc_wire(call) {
                        Ok(outputs) => TdsWorkOutcome::Outputs {
                            outputs,
                            is_rpc: true,
                        },
                        Err(err) => {
                            TdsWorkOutcome::Outputs { outputs: vec![ExecOutput::Error(err)], is_rpc: true }
                        }
                    }
                }
                Err(err) => {
                    TdsWorkOutcome::Outputs { outputs: vec![ExecOutput::Error(err)], is_rpc: true }
                }
            }
        }
        PacketType::BulkLoad => TdsWorkOutcome::Bulk(execute_bulk(s, &payload, client_ce)),
        _ => TdsWorkOutcome::Raw(execute_tds_request(s, pkt_type, pkt_status, payload, client_ce, max_body)),
    }
}

fn encode_routine_returns(buf: &mut Vec<u8>, outputs: &[ExecOutput], max_body: usize) -> Result<(), SqlError> {
    for out in outputs {
        if let ExecOutput::ReturnValue { name, value, .. } = out
            && name.eq_ignore_ascii_case("RETURN_VALUE")
        {
            let pockettsql_types::SqlValue::Int(status) = value else {
                return Err(SqlError::internal("Expected an INT procedure status."));
            };
            encode_return_status(buf, *status);
        }
    }
    for out in outputs {
        match out {
            ExecOutput::ScalarReturn { sql_type, value } =>
                encode_return_value_with_max_body(buf, "", sql_type, value, max_body)?,
            ExecOutput::ReturnValue { name, sql_type, value } if !name.eq_ignore_ascii_case("RETURN_VALUE") =>
                encode_return_value_with_max_body(buf, name, sql_type, value, max_body)?,
            _ => {}
        }
    }
    Ok(())
}

// DONE_COUNT means the count is valid, including zero. A statement
// without a count must leave SqlClient.RecordsAffected unchanged.
fn completion_fields(output: &ExecOutput, more: bool) -> (u16, u16, u64) {
    let status = u16::from(more);
    match output {
        ExecOutput::Done => (status, 0, 0),
        ExecOutput::Uncounted => (status, 0x00C1, 0),
        ExecOutput::RowCount { count, is_select } =>
            (status | 0x0010, if *is_select { 0x00C1 } else { 0x00C3 }, *count),
        _ => unreachable!("not a statement completion"),
    }
}

// A SELECT that failed while producing rows must deliver ERROR before
// DONE. Otherwise SqlClient reports a successful end of rows on Read().
fn needs_result_done(next: Option<&ExecOutput>) -> bool {
    !matches!(next, Some(ExecOutput::RowCount { .. } | ExecOutput::Uncounted | ExecOutput::Error(SqlError {
        origin: pockettsql_types::error::ErrorOrigin::Projection, ..
    })))
}

struct TdsDirectRowSink<'a> {
    row_start: Option<usize>,
    buf: &'a mut Vec<u8>,
    client_ce: bool,
    max_body: usize,
    rows: u64,
    aborted: bool,
    error: Option<SqlError>,
}

impl TdsDirectRowSink<'_> {
    fn discard_incomplete_row(&mut self) {
        if let Some(start) = self.row_start.take() {
            self.buf.truncate(start);
        }
    }
}

impl CompiledRowSink for TdsDirectRowSink<'_> {
    fn on_row_end(&mut self) {
        if !self.aborted {
            self.row_start = None;
        }
    }

    #[inline]
    fn on_columns(&mut self, cols: &[ColumnMeta]) {
        encode_colmetadata_ext(self.buf, cols, self.client_ce);
    }

    #[inline]
    fn on_columns_cached(
        &mut self,
        cols: &[ColumnMeta],
        wire_cache: &std::sync::OnceLock<Box<[u8]>>,
    ) {
        let bytes = wire_cache.get_or_init(|| {
            let mut tmp = Vec::with_capacity(cols.len() * 32 + 16);
            encode_colmetadata_ext(&mut tmp, cols, self.client_ce);
            tmp.into_boxed_slice()
        });
        self.buf.extend_from_slice(bytes);
    }

    #[inline]
    fn on_row_start(&mut self) {
        self.row_start = Some(self.buf.len());
        self.buf.push(0xD1);
        self.rows += 1;
    }

    #[inline]
    fn on_cell(&mut self, col: &ColumnMeta, cell: FastCellRef<'_>) {
        if self.aborted {
            return;
        }
        if let Err(err) = encode_fast_column_with_max_body(self.buf, col, cell, self.max_body) {
            self.error = Some(err);
            self.aborted = true;
        }
        if self.rows > 64 || self.buf.len() > 65_536 {
            self.aborted = true;
        }
    }

    fn on_message(&mut self, message: &SqlError) {
        crate::tokens::encode_message(self.buf, message);
    }

    #[inline]
    fn take_error(&mut self) -> Option<SqlError> {
        self.error.take()
    }

    #[inline]
    fn should_abort(&self) -> bool {
        self.aborted
    }
}

async fn write_outputs_streamed<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    spid: u16,
    max_packet_size: usize,
    outputs: &[ExecOutput],
    is_rpc: bool,
    client_ce: bool,
    tx: Notifications,
) -> std::io::Result<()> {
    let mut staging = Vec::with_capacity(max_packet_size * 2);
    let mut pkt_buf = Vec::with_capacity(max_packet_size + PacketHeader::SIZE);
    write_outputs_streamed_with_bufs(
        writer,
        spid,
        max_packet_size,
        outputs,
        is_rpc,
        client_ce,
        tx,
        &mut staging,
        &mut pkt_buf,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn write_outputs_streamed_with_bufs<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    spid: u16,
    max_packet_size: usize,
    outputs: &[ExecOutput],
    is_rpc: bool,
    client_ce: bool,
    mut tx: Notifications,
    staging: &mut Vec<u8>,
    pkt_buf: &mut Vec<u8>,
) -> std::io::Result<()> {
    let max_body = max_packet_size.saturating_sub(PacketHeader::SIZE).max(512);
    let mut sw = TdsStreamWriter::with_buffers(
        writer,
        PacketType::TabularResult,
        spid,
        max_packet_size,
        staging,
        pkt_buf,
    );
    let mut last_done_was_final = false;
    let mut had_error = false;
    let stmt_done_token = if is_rpc { 0xFF } else { 0xFD };
    let has_ret_vals = outputs
        .iter()
        .any(|o| matches!(o, ExecOutput::ReturnValue { .. } | ExecOutput::ScalarReturn { .. }));

    for (idx, out) in outputs.iter().enumerate() {
        tx.emit(sw.buffer_mut(), idx);
        let has_more = tx.pending() || outputs[idx + 1..]
            .iter()
            .any(|o| !matches!(o, ExecOutput::ReturnValue { .. } | ExecOutput::ScalarReturn { .. }));
        match out {
            ExecOutput::ResultSet(rs) | ExecOutput::Unfinished(rs) => {
                tx.enter_database();
                encode_colmetadata_ext(sw.buffer_mut(), &rs.columns, client_ce);
                sw.flush_full_packets().await?;
                for row in &rs.rows {
                    let start = sw.buffer_mut().len();
                    let result = {
                        let _collation = tx.enter_collation();
                        encode_row_with_max_body(sw.buffer_mut(), &rs.columns, row, max_body)
                    };
                    if let Err(err) = result {
                        sw.buffer_mut().truncate(start);
                        encode_error(sw.buffer_mut(), &err);
                        encode_done(sw.buffer_mut(), if is_rpc { 0xFE } else { 0xFD }, tx.status(0x0002), 0, 0);
                        return sw.finish().await;
                    }
                    if sw.buffer_mut().len() > max_packet_size {
                        sw.flush_full_packets().await?;
                    }
                }
                if matches!(out, ExecOutput::ResultSet(_)) && needs_result_done(outputs[idx + 1..].iter().find(|o| !o.is_notice())) {
                    let status = if is_rpc || has_more || has_ret_vals {
                        0x0011
                    } else {
                        0x0010
                    };
                    encode_done(
                        sw.buffer_mut(),
                        stmt_done_token,
                        tx.status(status),
                        0x00C1,
                        rs.rows.len() as u64,
                    );
                    last_done_was_final = !is_rpc && (status & 0x0001) == 0;
                }
                sw.flush_full_packets().await?;
            }
            completion @ (ExecOutput::Done | ExecOutput::Uncounted | ExecOutput::RowCount { .. }) => {
                let (status, cmd, count) = completion_fields(completion, is_rpc || has_more || has_ret_vals);
                encode_done(sw.buffer_mut(), stmt_done_token, tx.status(status), cmd, count);
                last_done_was_final = !is_rpc && (status & 0x0001) == 0;
                sw.flush_full_packets().await?;
            }
            ExecOutput::Message(msg) => {
                crate::tokens::encode_message(sw.buffer_mut(), msg);
                last_done_was_final = false;
                sw.flush_full_packets().await?;
            }
            ExecOutput::EnvDbChange { old_db, new_db, collations } => {
                encode_envchange_str(sw.buffer_mut(), 1, new_db, old_db);
                if let Some((old, new)) = collations {
                    encode_database_collation(sw.buffer_mut(), new, Some(old));
                }
                encode_info(
                    sw.buffer_mut(),
                    5701,
                    1,
                    0,
                    &format!("Changed database context to '{new_db}'."),
                );
                last_done_was_final = false;
                sw.flush_full_packets().await?;
            }
            ExecOutput::ReturnValue { .. } | ExecOutput::ScalarReturn { .. } => {}
            ExecOutput::Error(err) => {
                encode_error(sw.buffer_mut(), err);
                had_error = true;
                if !is_rpc && !has_more && !has_ret_vals {
                    encode_done(sw.buffer_mut(), 0xFD, tx.status(0x0002), 0x0000, 0);
                    last_done_was_final = true;
                } else {
                    last_done_was_final = false;
                }
                sw.flush_full_packets().await?;
            }
        }
    }

    tx.emit(sw.buffer_mut(), usize::MAX);
    let final_err_flag = tx.status(if had_error { 0x0002 } else { 0x0000 });
    if has_ret_vals {
        let start = sw.buffer_mut().len();
        let result = {
            let _collation = tx.enter_collation();
            encode_routine_returns(sw.buffer_mut(), outputs, max_body)
        };
        if let Err(err) = result {
            sw.buffer_mut().truncate(start);
            encode_error(sw.buffer_mut(), &err);
            encode_done(sw.buffer_mut(), if is_rpc { 0xFE } else { 0xFD }, tx.status(0x0002), 0, 0);
            return sw.finish().await;
        }
        encode_done(
            sw.buffer_mut(),
            if is_rpc { 0xFE } else { 0xFD },
            final_err_flag,
            0x00E0,
            0,
        );
    } else if is_rpc {
        encode_done(sw.buffer_mut(), 0xFE, final_err_flag, 0x00E0, 0);
    } else if !last_done_was_final {
        encode_done(sw.buffer_mut(), 0xFD, final_err_flag, 0x0000, 0);
    }

    sw.finish().await
}

fn reset_for_request(session: &mut Session, status: u8, buf: &mut Vec<u8>) -> Result<(), SqlError> {
    let old = session.database_collation();
    let change = session.reset_connection(status & 0x10 != 0)?;
    encode_envchange_bytes(buf, 18, &[], &[]);
    if let Some((old_db, new_db)) = change {
        encode_envchange_str(buf, 1, &new_db, &old_db);
        if session.database_collation() != old {
            encode_database_collation(buf, session.database_collation(), Some(old));
        }
    }
    Ok(())
}

// MS-TDS 2.2.1.7. An incomplete request is discarded before decoding,
// including any pending INSERT BULK. There is no attention ACK.
fn ignore_event(session: &mut Session, pkt_type: PacketType, response: &mut Vec<u8>) {
    session.cancel_pending_bulk();
    // SQL Server retains the bulk command in DONE.CurCmd on discard.
    let command = if pkt_type == PacketType::BulkLoad { 0xFD } else { 0 };
    encode_done(response, 0xFD, 0x0002, command, 0);
}

fn execute_tds_request(
    s: &mut Session,
    pkt_type: PacketType,
    pkt_status: u8,
    payload: Vec<u8>,
    client_ce: bool,
    max_body: usize,
) -> Vec<u8> {
    let mut resp = Vec::new();
    if pkt_status & 0x02 != 0 {
        ignore_event(s, pkt_type, &mut resp);
        return resp;
    }
    if pkt_status & 0x18 != 0
        && matches!(pkt_type, PacketType::Rpc | PacketType::SqlBatch | PacketType::TransactionManager)
        && let Err(err) = reset_for_request(s, pkt_status, &mut resp)
    {
        encode_error(&mut resp, &err);
        encode_done(&mut resp, if pkt_type == PacketType::Rpc { 0xFE } else { 0xFD }, 0x0002, 0, 0);
        return resp;
    }
    match pkt_type {
        PacketType::SqlBatch => {
            s.observe_transactions();
            let body = skip_all_headers(&payload);
            let sql = decode_utf16le(body);
            debug!(spid = s.session_id, sql = %sql, "TDS SQL_BATCH");
            let outputs = s.execute_batch_stream(&sql);
            encode_traced(&mut resp, &outputs, false, client_ce, max_body, s.take_transaction_trace().into());
        }
        PacketType::Rpc => {
            s.observe_transactions();
            let body = skip_all_headers(&payload);
            let outputs = match parse_rpc(body).and_then(|call| s.execute_rpc_wire(call)) {
                Ok(outputs) => outputs,
                Err(err) => vec![ExecOutput::Error(err)],
            };
            encode_traced(&mut resp, &outputs, true, client_ce, max_body, s.take_transaction_trace().into());
        }
        PacketType::BulkLoad => {
            let result = execute_bulk(s, &payload, client_ce);
            encode_bulk(&mut resp, result, s.take_transaction_trace().into());
        }
        PacketType::TransactionManager => {
            s.observe_transactions();
            let body = skip_all_headers(&payload);
            let result = crate::transaction::execute(s, body);
            s.publish_open_transactions();
            let mut tx = Notifications::from(s.take_transaction_trace());
            tx.emit(&mut resp, usize::MAX);
            if let Err(ref err) = result {
                encode_error(&mut resp, err);
            }
            encode_done(&mut resp, 0xFD, tx.status(if result.is_err() { 2 } else { 0 }), 0, 0);
        }
        PacketType::Attention => {
            encode_done(&mut resp, 0xFD, 0x0020, 0x0000, 0);
        }
        other => {
            warn!(?other, "Unhandled TDS packet type in execute_tds_request");
            encode_done(&mut resp, 0xFD, 0x0002, 0x0000, 0);
        }
    }
    resp
}

struct MarsSidState {
    completion: Option<pockettsql_engine::session::mars::Environment>,
    seq_in: u32,
    seq_out: u32,
    peer_wndw: u32,
    in_buf: Vec<u8>,
    tds_type: Option<PacketType>,
    tds_status: u8,
    tds_payload: Vec<u8>,
    pending_out: VecDeque<Vec<u8>>,
}

fn frame_tds_packets(
    packet_type: PacketType,
    spid: u16,
    max_packet_size: usize,
    payload: &[u8],
) -> Vec<Vec<u8>> {
    let max_body = max_packet_size.saturating_sub(PacketHeader::SIZE).max(512);
    if payload.is_empty() {
        let hdr = PacketHeader {
            packet_type,
            status: 0x01,
            length: PacketHeader::SIZE as u16,
            spid,
            packet_id: 1,
            window: 0,
        };
        return vec![hdr.to_bytes().to_vec()];
    }

    let chunks: Vec<&[u8]> = payload.chunks(max_body).collect();
    let total = chunks.len();
    let mut packets = Vec::with_capacity(total);
    for (i, chunk) in chunks.into_iter().enumerate() {
        let is_last = i + 1 == total;
        let hdr = PacketHeader {
            packet_type,
            status: if is_last { 0x01 } else { 0x00 },
            length: (PacketHeader::SIZE + chunk.len()) as u16,
            spid,
            packet_id: ((i % 255) + 1) as u8,
            window: 0,
        };
        let mut pkt = Vec::with_capacity(PacketHeader::SIZE + chunk.len());
        pkt.extend_from_slice(&hdr.to_bytes());
        pkt.extend_from_slice(chunk);
        packets.push(pkt);
    }
    packets
}

mod mars;

pub(crate) fn encode_outputs(
    buf: &mut Vec<u8>,
    outputs: &[ExecOutput],
    is_rpc: bool,
    client_ce: bool,
    max_body: usize,
) {
    encode_traced(buf, outputs, is_rpc, client_ce, max_body, Notifications::default());
}

fn encode_traced(
    buf: &mut Vec<u8>,
    outputs: &[ExecOutput],
    is_rpc: bool,
    client_ce: bool,
    max_body: usize,
    mut tx: Notifications,
) {
    let mut last_done_was_final = false;
    let mut had_error = false;
    // Inside an RPC, individual statement results terminate with DONEINPROC (0xFF)
    // and the overall RPC terminates with DONEPROC (0xFE). Drivers such as tedious/node-mssql
    // require DONEINPROC (or DONE for SQL_BATCH) to finalize each recordset.
    let stmt_done_token = if is_rpc { 0xFF } else { 0xFD };
    let has_ret_vals = outputs
        .iter()
        .any(|o| matches!(o, ExecOutput::ReturnValue { .. } | ExecOutput::ScalarReturn { .. }));

    // First emit any ResultSets, Messages, EnvChanges, RowCounts; ReturnValues go before final DONEPROC
    for (idx, out) in outputs.iter().enumerate() {
        tx.emit(buf, idx);
        let has_more = tx.pending() || outputs[idx + 1..]
            .iter()
            .any(|o| !matches!(o, ExecOutput::ReturnValue { .. } | ExecOutput::ScalarReturn { .. }));
        match out {
            ExecOutput::ResultSet(rs) | ExecOutput::Unfinished(rs) => {
                tx.enter_database();
                encode_colmetadata_ext(buf, &rs.columns, client_ce);
                for row in &rs.rows {
                    let start = buf.len();
                    let result = {
                        let _collation = tx.enter_collation();
                        encode_row_with_max_body(buf, &rs.columns, row, max_body)
                    };
                    if let Err(err) = result {
                        buf.truncate(start);
                        encode_error(buf, &err);
                        encode_done(buf, if is_rpc { 0xFE } else { 0xFD }, tx.status(0x0002), 0, 0);
                        return;
                    }
                }
                // If no explicit RowCount follows immediately, emit DONE/DONEINPROC here
                if matches!(out, ExecOutput::ResultSet(_)) && needs_result_done(outputs[idx + 1..].iter().find(|o| !o.is_notice())) {
                    let status = if is_rpc || has_more || has_ret_vals {
                        0x0011
                    } else {
                        0x0010
                    };
                    encode_done(buf, stmt_done_token, tx.status(status), 0x00C1, rs.rows.len() as u64);
                    last_done_was_final = !is_rpc && (status & 0x0001) == 0;
                }
            }
            completion @ (ExecOutput::Done | ExecOutput::Uncounted | ExecOutput::RowCount { .. }) => {
                let (status, cmd, count) = completion_fields(completion, is_rpc || has_more || has_ret_vals);
                encode_done(buf, stmt_done_token, tx.status(status), cmd, count);
                last_done_was_final = !is_rpc && (status & 0x0001) == 0;
            }
            ExecOutput::Message(msg) => {
                crate::tokens::encode_message(buf, msg);
                last_done_was_final = false;
            }
            ExecOutput::EnvDbChange { old_db, new_db, collations } => {
                encode_envchange_str(buf, 1, new_db, old_db);
                if let Some((old, new)) = collations {
                    encode_database_collation(buf, new, Some(old));
                }
                encode_info(
                    buf,
                    5701,
                    1,
                    0,
                    &format!("Changed database context to '{new_db}'."),
                );
                last_done_was_final = false;
            }
            ExecOutput::ReturnValue { .. } | ExecOutput::ScalarReturn { .. } => {}
            ExecOutput::Error(err) => {
                encode_error(buf, err);
                had_error = true;
                if !is_rpc && !has_more && !has_ret_vals {
                    encode_done(buf, 0xFD, tx.status(0x0002), 0x0000, 0);
                    last_done_was_final = true;
                } else {
                    last_done_was_final = false;
                }
            }
        }
    }

    tx.emit(buf, usize::MAX);
    let final_err_flag = tx.status(if had_error { 0x0002 } else { 0x0000 });
    if has_ret_vals {
        let start = buf.len();
        let result = {
            let _collation = tx.enter_collation();
            encode_routine_returns(buf, outputs, max_body)
        };
        if let Err(err) = result {
            buf.truncate(start);
            encode_error(buf, &err);
            encode_done(buf, if is_rpc { 0xFE } else { 0xFD }, tx.status(0x0002), 0, 0);
            return;
        }
        encode_done(
            buf,
            if is_rpc { 0xFE } else { 0xFD },
            final_err_flag,
            0x00E0,
            0,
        );
        return;
    }

    if is_rpc {
        encode_done(buf, 0xFE, final_err_flag, 0x00E0, 0);
    } else if !last_done_was_final {
        encode_done(buf, 0xFD, final_err_flag, 0x0000, 0);
    }
}

fn parse_fedauth_token_packet(payload: &[u8]) -> String {
    if payload.len() < 8 {
        return String::new();
    }
    let cb_tok = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
    let raw = &payload[8..8 + cb_tok.min(payload.len() - 8)];
    if raw.len() >= 2 && raw.len().is_multiple_of(2) && raw[1] == 0 {
        decode_utf16le(raw)
    } else {
        String::from_utf8_lossy(raw).into_owned()
    }
}

#[test]
fn direct_sink_keeps_metadata_and_only_complete_rows_on_failure() {
    let mut buf = vec![0xE3];
    let mut sink = TdsDirectRowSink {
        row_start: None,
        buf: &mut buf,
        client_ce: false,
        max_body: 0,
        rows: 0,
        aborted: false,
        error: None,
    };
    let column = ColumnMeta::new("n", pockettsql_types::SqlType::Int, false, false);
    sink.on_columns(std::slice::from_ref(&column));
    let metadata = sink.buf.clone();
    sink.discard_incomplete_row();
    assert_eq!(*sink.buf, metadata);
    sink.on_row_start();
    sink.on_cell(&column, FastCellRef::Int(42));
    sink.on_row_end();
    let complete = sink.buf.clone();
    assert!(complete.len() > metadata.len());
    sink.on_row_start();
    sink.discard_incomplete_row();
    assert_eq!(*sink.buf, complete);
}

#[cfg(test)]
mod completion_tests {
    use super::*;

    #[tokio::test]
    async fn zero_and_absent_counts_are_distinct_in_both_encoders() {
        let outputs = [
            ExecOutput::Done,
            ExecOutput::RowCount { count: 0, is_select: false },
            ExecOutput::Uncounted,
        ];
        for rpc in [false, true] {
            let mut plain = Vec::new();
            encode_outputs(&mut plain, &outputs, rpc, false, 4088);
            let mut wire = Vec::new();
            write_outputs_streamed(&mut wire, 42, 4096, &outputs, rpc, false, Notifications::default())
                .await.unwrap();
            assert_eq!(&wire[PacketHeader::SIZE..], plain.as_slice());
            for (index, counted) in [false, true, false].into_iter().enumerate() {
                let token = &plain[index * 13..][..13];
                assert_eq!(token[0], if rpc { 0xff } else { 0xfd });
                let status = u16::from_le_bytes([token[1], token[2]]);
                assert_eq!(status & 0x10 != 0, counted);
                assert_eq!(status & 1 != 0, rpc || index < 2);
                assert_eq!(token[3], if index == 2 { 0xc1 } else { token[3] });
                assert_eq!(&token[5..], &[0; 8]);
            }
        }
    }

    #[tokio::test]
    async fn handle_connection_future_is_compact() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tcp = TcpStream::connect(addr).await.unwrap();
        let engine = Engine::new(pockettsql_catalog::Instance::in_memory().unwrap());
        let fut = handle_connection_with_limits(tcp, engine, None, ConnectionLimits::default());
        let sz = std::mem::size_of_val(&fut);
        eprintln!("[tds_conn_future] size_of_val(&handle_connection_with_limits) = {sz} bytes");
        assert!(
            sz <= 1536,
            "Expected handle_connection_with_limits Future <= 1536 B (was 20,384 B), got {sz} B"
        );
    }
}
