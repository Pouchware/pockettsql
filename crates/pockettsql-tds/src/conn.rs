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
use crate::smp::{SMP_ACK, SMP_DATA, SMP_FIN, SMP_SYN, SmpHeader, read_smp_frame, write_smp_frame};
use crate::tls::TdsStream;
use crate::tokens::{
    encode_colmetadata_ext, encode_done, encode_envchange_bytes, encode_envchange_str, encode_error,
    encode_fast_column_with_max_body, encode_featureextack_with, encode_fedauthinfo, encode_info,
    encode_loginack_with_version, encode_return_status, encode_return_value_with_max_body,
    encode_row_with_max_body,
};

const DEFAULT_COLLATION_BYTES: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];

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
}

/// Marks the current OS thread as a dedicated per-core TDS I/O shard so inline fast-path
/// execution is enabled even on `current_thread` Tokio runtimes.
pub fn set_dedicated_io_shard(enabled: bool) {
    DEDICATED_IO_SHARD.with(|c| c.set(enabled));
}

#[inline]
async fn write_tabular_fast(
    stream: &mut TdsStream,
    spid: u16,
    max_packet_size: usize,
    payload: &[u8],
    pkt_scratch: &mut Vec<u8>,
) -> std::io::Result<()> {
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
            return Ok(());
        }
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

pub async fn handle_connection(
    tcp: TcpStream,
    engine: Arc<Engine>,
    tls_config: Option<Arc<ServerConfig>>,
) -> std::io::Result<()> {
    handle_connection_with_limits(tcp, engine, tls_config, ConnectionLimits::default()).await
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

    let handshake_res = tokio::time::timeout(limits.handshake_timeout, async {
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

        let auth_res = if let Some(tok) = inline_tok.as_deref() {
            match validate_fedauth_jwt_async(tok, limits.fedauth.as_deref(), &req.username).await {
                Ok(jwt_user) => {
                    fedauth_used = true;
                    let eng = Arc::clone(&engine);
                    let db_owned = db_req.to_string();
                    tokio::task::spawn_blocking(move || eng.open_session(&db_owned, &jwt_user))
                        .await
                        .unwrap_or_else(|e| Err(SqlError::internal(format!("login task failed: {e}"))))
                }
                Err(e) => Err(e),
            }
        } else {
            let eng = Arc::clone(&engine);
            let db_owned = db_req.to_string();
            let user_owned = req.username.clone();
            let pass_owned = req.password.clone();
            tokio::task::spawn_blocking(move || {
                eng.verify_login(&user_owned, &pass_owned)
                    .and_then(|_| eng.open_session(&db_owned, &user_owned))
            })
            .await
            .unwrap_or_else(|e| Err(SqlError::internal(format!("login task failed: {e}"))))
        };
        let session = match auth_res {
            Ok(s) => {
                if let Some(lsa) = local_sa {
                    let c_ip = peer_ip
                        .map(|ip| ip.to_string())
                        .unwrap_or_else(|| "127.0.0.1".to_string());
                    s.set_network_endpoints(lsa.ip().to_string(), lsa.port() as i32, c_ip);
                }
                let actual_db = s.current_db();
                let sess_spid = s.session_id as u16;
                encode_envchange_str(&mut login_resp, 1, &actual_db, "master");
                encode_envchange_bytes(&mut login_resp, 7, &DEFAULT_COLLATION_BYTES, &[]);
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
        Ok(Some((stream, session, max_packet_size, mars_enabled, client_ce)))
    })
    .await;

    let (mut stream, session, max_packet_size, mars_enabled, client_ce) = match handshake_res {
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
        let mut session = session;
        if let Err(err) = session.attach_shard_conn() {
            return Err(std::io::Error::other(err.message));
        }
        return handle_mars_connection(stream, session, max_packet_size, client_ce).await;
    }

    let mut session = Box::new(session);
    let mut read_buf = BytesMut::with_capacity(8 * 1024);
    let mut payload_scratch = Vec::with_capacity(4096);
    let mut sql_scratch = String::with_capacity(512);
    let mut resp_buf = Vec::with_capacity(4096);
    let mut pkt_scratch = Vec::with_capacity(4096);
    let mut rpc_scratch = RpcFastScratch::with_default_cap();
    let max_msg_bytes = limits.max_message_bytes;
    let is_io_shard = DEDICATED_IO_SHARD.with(|c| c.get());
    let allow_inline_runtime = is_io_shard
        || tokio::runtime::Handle::current().runtime_flavor()
            == tokio::runtime::RuntimeFlavor::MultiThread;

    let metrics_ref = Arc::clone(engine.metrics());
    loop {
        if is_io_shard {
            session.detach_shard_conn_if_clean();
        }
        if read_buf.capacity() > 64 * 1024
            || payload_scratch.capacity() > 64 * 1024
            || resp_buf.capacity() > 64 * 1024
            || pkt_scratch.capacity() > 64 * 1024
            || sql_scratch.capacity() > 16 * 1024
        {
            shrink_connection_buffers(
                &mut read_buf,
                &mut payload_scratch,
                &mut sql_scratch,
                &mut resp_buf,
                &mut pkt_scratch,
                &mut rpc_scratch,
            );
        }
        let next_span = if let Some(idle) = limits.idle_timeout {
            match tokio::time::timeout(
                idle,
                read_tds_message_span(&mut stream, &mut read_buf, max_msg_bytes, &mut payload_scratch),
            )
            .await
            {
                Ok(m) => m?,
                Err(_) => {
                    debug!(spid = session.session_id, "Closing idle TDS connection");
                    break;
                }
            }
        } else {
            read_tds_message_span(&mut stream, &mut read_buf, max_msg_bytes, &mut payload_scratch).await?
        };

        let Some(span) = next_span else {
            break;
        };

        let (pkt_type, pkt_status, inline_pkt_len) = match span {
            TdsMsgSpan::Inline {
                pkt_type,
                status,
                pkt_len,
            } => (pkt_type, status, Some(pkt_len)),
            TdsMsgSpan::Assembled { pkt_type, status } => (pkt_type, status, None),
        };

        if pkt_status & 0x02 != 0 {
            if let Some(len) = inline_pkt_len {
                read_buf.advance(len);
            }
            resp_buf.clear();
            ignore_event(&mut session, pkt_type, &mut resp_buf);
            write_tabular_fast(&mut stream, session.session_id as u16, max_packet_size,
                &resp_buf, &mut pkt_scratch).await?;
            continue;
        }
        if is_io_shard && let Err(err) = session.attach_shard_conn() {
            if let Some(len) = inline_pkt_len { read_buf.advance(len); }
            resp_buf.clear();
            encode_error(&mut resp_buf, &err);
            encode_done(&mut resp_buf, 0xFD, 0x0002, 0x0000, 0);
            write_tabular_fast(
                &mut stream,
                session.session_id as u16,
                max_packet_size,
                &resp_buf,
                &mut pkt_scratch,
            )
            .await?;
            continue;
        }

        if pkt_type != PacketType::BulkLoad {
            session.cancel_pending_bulk();
        }
        let spid = session.session_id as u16;
        let max_body = max_packet_size.saturating_sub(PacketHeader::SIZE).max(512);
        let can_reset = (pkt_status & 0x18) == 0
            || session.can_reset_connection_inline((pkt_status & 0x10) != 0);
        let can_base_inline = allow_inline_runtime
            && limits.query_timeout.is_none()
            && session.can_execute_without_transaction()
            && !session.has_replication_hook()
            && can_reset;

        // Fast zero-copy single-packet dispatch for SqlBatch & Rpc before falling back to payload_scratch.
        if let Some(pkt_len) = inline_pkt_len {
            if can_base_inline && pkt_type == PacketType::SqlBatch {
                let body = skip_all_headers(&read_buf[PacketHeader::SIZE..pkt_len]);
                decode_utf16le_into(body, &mut sql_scratch);
                resp_buf.clear();
                let reset_prefix_len = if (pkt_status & 0x18) != 0 {
                    reset_for_request(&mut session, pkt_status, &mut resp_buf)
                        .map_err(|e| std::io::Error::other(e.to_string()))?;
                    resp_buf.len()
                } else {
                    0
                };
                let mut sink = TdsDirectRowSink {
                    row_start: None,
                    buf: &mut resp_buf,
                    client_ce,
                    max_body,
                    rows: 0,
                    aborted: false,
                    error: None,
                };
                match session.execute_compiled_select_streaming(
                    &sql_scratch,
                    "",
                    &[],
                    client_ce,
                    &mut sink,
                ) {
                    Ok(Some(row_count)) => {
                        read_buf.advance(pkt_len);
                        encode_done(&mut resp_buf, 0xFD, 0x0010, 0x00C1, row_count);
                        write_tabular_fast(
                            &mut stream,
                            spid,
                            max_packet_size,
                            &resp_buf,
                            &mut pkt_scratch,
                        )
                        .await?;
                        continue;
                    }
                    Ok(None) => {
                        resp_buf.truncate(reset_prefix_len);
                        match session.execute_compiled_dml_fast(&sql_scratch, "", &[]) {
                            Ok(Some(pockettsql_engine::CompiledDmlOutcome::Done {
                                row_count,
                                cur_cmd,
                            })) => {
                                read_buf.advance(pkt_len);
                                let (st, cnt) = if session.is_nocount() {
                                    (0x0000, 0)
                                } else {
                                    (0x0010, row_count)
                                };
                                encode_done(&mut resp_buf, 0xFD, st, cur_cmd, cnt);
                                write_tabular_fast(
                                    &mut stream,
                                    spid,
                                    max_packet_size,
                                    &resp_buf,
                                    &mut pkt_scratch,
                                )
                                .await?;
                                continue;
                            }
                            Ok(Some(pending @ pockettsql_engine::CompiledDmlOutcome::Pending { .. })) => {
                                read_buf.advance(pkt_len);
                                if is_io_shard {
                                    session.detach_shard_conn_if_clean();
                                }
                                match session.complete_compiled_dml(pending).await {
                                    Ok((row_count, cur_cmd)) => {
                                        let (st, cnt) = if session.is_nocount() {
                                            (0x0000, 0)
                                        } else {
                                            (0x0010, row_count)
                                        };
                                        encode_done(&mut resp_buf, 0xFD, st, cur_cmd, cnt);
                                    }
                                    Err(err) => {
                                        encode_error(&mut resp_buf, &err);
                                        encode_done(&mut resp_buf, 0xFD, 0x0002, 0x0000, 0);
                                    }
                                }
                                write_tabular_fast(
                                    &mut stream,
                                    spid,
                                    max_packet_size,
                                    &resp_buf,
                                    &mut pkt_scratch,
                                )
                                .await?;
                                continue;
                            }
                            Ok(None) => {}
                            Err(err) => {
                                read_buf.advance(pkt_len);
                                resp_buf.truncate(reset_prefix_len);
                                encode_error(&mut resp_buf, &err);
                                encode_done(&mut resp_buf, 0xFD, 0x0002, 0x0000, 0);
                                write_tabular_fast(
                                    &mut stream,
                                    spid,
                                    max_packet_size,
                                    &resp_buf,
                                    &mut pkt_scratch,
                                )
                                .await?;
                                continue;
                            }
                        }
                    }
                    Err(err) => {
                        read_buf.advance(pkt_len);
                        sink.discard_incomplete_row();
                        encode_error(&mut resp_buf, &err);
                        encode_done(&mut resp_buf, 0xFD, 0x0002, 0x0000, 0);
                        write_tds_message_buf(
                            &mut stream,
                            PacketType::TabularResult,
                            spid,
                            max_packet_size,
                            &resp_buf,
                            &mut pkt_scratch,
                        )
                        .await?;
                        continue;
                    }
                }
            } else if can_base_inline && pkt_type == PacketType::Rpc && (pkt_status & 0x18) == 0 {
                // Fast parsing resolves sp_execute against session state. A reset
                // packet must invalidate that state before any handle lookup.
                let body = skip_all_headers(&read_buf[PacketHeader::SIZE..pkt_len]);
                if let Some(fast_exec) = try_parse_sp_executesql_or_execute_fast(
                    body,
                    &mut rpc_scratch,
                    |h, s, p| session.lookup_prepared_into(h, s, p),
                ) {
                    let mut stack_args = [("", FastRpcVal::Null); 32];
                    let n_args = fast_exec.fill_args(&mut stack_args);
                    resp_buf.clear();
                    let mut sink = TdsDirectRowSink {
                        row_start: None,
                        buf: &mut resp_buf,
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
                            read_buf.advance(pkt_len);
                            encode_done(&mut resp_buf, 0xFF, 0x0011, 0x00C1, row_count);
                            encode_done(&mut resp_buf, 0xFE, 0x0000, 0x00E0, 0);
                            write_tabular_fast(
                                &mut stream,
                                spid,
                                max_packet_size,
                                &resp_buf,
                                &mut pkt_scratch,
                            )
                            .await?;
                            continue;
                        }
                        Ok(None) => {
                            resp_buf.clear();
                            match session.execute_compiled_dml_fast(
                                fast_exec.stmt_sql,
                                fast_exec.pdef_sql,
                                &stack_args[..n_args],
                            ) {
                                Ok(Some(pockettsql_engine::CompiledDmlOutcome::Done {
                                    row_count,
                                    cur_cmd,
                                })) => {
                                    read_buf.advance(pkt_len);
                                    if !session.is_nocount() {
                                        encode_done(&mut resp_buf, 0xFF, 0x0011, cur_cmd, row_count);
                                    }
                                    encode_done(&mut resp_buf, 0xFE, 0x0000, 0x00E0, 0);
                                    write_tabular_fast(
                                        &mut stream,
                                        spid,
                                        max_packet_size,
                                        &resp_buf,
                                        &mut pkt_scratch,
                                    )
                                    .await?;
                                    continue;
                                }
                                Ok(Some(pending @ pockettsql_engine::CompiledDmlOutcome::Pending { .. })) => {
                                    read_buf.advance(pkt_len);
                                    if is_io_shard {
                                        session.detach_shard_conn_if_clean();
                                    }
                                    match session.complete_compiled_dml(pending).await {
                                        Ok((row_count, cur_cmd)) => {
                                            if !session.is_nocount() {
                                                encode_done(
                                                    &mut resp_buf,
                                                    0xFF,
                                                    0x0011,
                                                    cur_cmd,
                                                    row_count,
                                                );
                                            }
                                            encode_done(&mut resp_buf, 0xFE, 0x0000, 0x00E0, 0);
                                        }
                                        Err(err) => {
                                            encode_error(&mut resp_buf, &err);
                                            encode_done(&mut resp_buf, 0xFE, 0x0002, 0x00E0, 0);
                                        }
                                    }
                                    write_tabular_fast(
                                        &mut stream,
                                        spid,
                                        max_packet_size,
                                        &resp_buf,
                                        &mut pkt_scratch,
                                    )
                                    .await?;
                                    continue;
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    read_buf.advance(pkt_len);
                                    resp_buf.clear();
                                    encode_error(&mut resp_buf, &err);
                                    encode_done(&mut resp_buf, 0xFE, 0x0002, 0x00E0, 0);
                                    write_tabular_fast(
                                        &mut stream,
                                        spid,
                                        max_packet_size,
                                        &resp_buf,
                                        &mut pkt_scratch,
                                    )
                                    .await?;
                                    continue;
                                }
                            }
                        }
                        Err(err) => {
                            read_buf.advance(pkt_len);
                            sink.discard_incomplete_row();
                            encode_error(&mut resp_buf, &err);
                            encode_done(&mut resp_buf, 0xFE, 0x0002, 0x00E0, 0);
                            write_tds_message_buf(
                                &mut stream,
                                PacketType::TabularResult,
                                spid,
                                max_packet_size,
                                &resp_buf,
                                &mut pkt_scratch,
                            )
                            .await?;
                            continue;
                        }
                    }
                }
            }
            payload_scratch.clear();
            payload_scratch.extend_from_slice(&read_buf[PacketHeader::SIZE..pkt_len]);
            read_buf.advance(pkt_len);
        }

        match pkt_type {
            PacketType::SqlBatch => {
                if can_base_inline {
                    let body = skip_all_headers(&payload_scratch);
                    decode_utf16le_into(body, &mut sql_scratch);
                    if (pkt_status & 0x18) == 0 {
                        resp_buf.clear();
                        let mut sink = TdsDirectRowSink {
                            row_start: None,
                            buf: &mut resp_buf,
                            client_ce,
                            max_body,
                            rows: 0,
                            aborted: false,
                            error: None,
                        };
                        match session.execute_compiled_select_streaming(
                            &sql_scratch,
                            "",
                            &[],
                            client_ce,
                            &mut sink,
                        ) {
                            Ok(Some(row_count)) => {
                                encode_done(&mut resp_buf, 0xFD, 0x0010, 0x00C1, row_count);
                                write_tds_message_buf(
                                    &mut stream,
                                    PacketType::TabularResult,
                                    spid,
                                    max_packet_size,
                                    &resp_buf,
                                    &mut pkt_scratch,
                                )
                                .await?;
                                continue;
                            }
                            Ok(None) => {
                                resp_buf.clear();
                            }
                            Err(err) => {
                                sink.discard_incomplete_row();
                                encode_error(&mut resp_buf, &err);
                                encode_done(&mut resp_buf, 0xFD, 0x0002, 0x0000, 0);
                                write_tds_message_buf(
                                    &mut stream,
                                    PacketType::TabularResult,
                                    spid,
                                    max_packet_size,
                                    &resp_buf,
                                    &mut pkt_scratch,
                                )
                                .await?;
                                continue;
                            }
                        }
                    }
                    if session.is_fast_inline_sql(&sql_scratch) {
                        debug!(spid = session.session_id, sql = %sql_scratch, "TDS SQL_BATCH (inline)");
                        resp_buf.clear();
                        if (pkt_status & 0x18) != 0 {
                            reset_for_request(&mut session, pkt_status, &mut resp_buf)
                                .map_err(|e| std::io::Error::other(e.to_string()))?;
                        }
                        match session.execute_batch(&sql_scratch) {
                            Ok(outputs) => {
                                let total_rows: usize = outputs
                                    .iter()
                                    .filter_map(|o| match o {
                                        ExecOutput::ResultSet(rs) => Some(rs.rows.len()),
                                        _ => None,
                                    })
                                    .sum();
                                if total_rows <= 64 || !resp_buf.is_empty() {
                                    encode_outputs(&mut resp_buf, &outputs, false, client_ce, max_body);
                                    write_tds_message_buf(
                                        &mut stream,
                                        PacketType::TabularResult,
                                        spid,
                                        max_packet_size,
                                        &resp_buf,
                                        &mut pkt_scratch,
                                    )
                                    .await?;
                                } else {
                                    write_outputs_streamed_with_bufs(
                                        &mut stream,
                                        spid,
                                        max_packet_size,
                                        &outputs,
                                        false,
                                        client_ce,
                                        Notifications::default(),
                                        &mut resp_buf,
                                        &mut pkt_scratch,
                                    )
                                    .await?;
                                }
                            }
                            Err(err) => {
                                encode_error(&mut resp_buf, &err);
                                encode_done(&mut resp_buf, 0xFD, 0x0002, 0x0000, 0);
                                write_tds_message_buf(
                                    &mut stream,
                                    PacketType::TabularResult,
                                    spid,
                                    max_packet_size,
                                    &resp_buf,
                                    &mut pkt_scratch,
                                )
                                .await?;
                            }
                        }
                        continue;
                    }
                }
                let payload = payload_scratch.clone();
                session = match run_interruptible_direct(
                    session,
                    &mut stream,
                    &mut read_buf,
                    max_msg_bytes,
                    max_packet_size,
                    limits.query_timeout,
                    &metrics_ref,
                    client_ce,
                    &mut pkt_scratch,
                    move |s| execute_tds_request_outcome(s, pkt_type, pkt_status, payload, client_ce, max_body),
                )
                .await?
                {
                    Some(next_sess) => next_sess,
                    None => break,
                };
            }
            PacketType::Rpc => {
                if can_base_inline {
                    let body = skip_all_headers(&payload_scratch);
                    if (pkt_status & 0x18) == 0
                        && let Some(fast_exec) = try_parse_sp_executesql_or_execute_fast(
                            body,
                            &mut rpc_scratch,
                            |h, s, p| session.lookup_prepared_into(h, s, p),
                        )
                    {
                        let mut stack_args = [("", FastRpcVal::Null); 32];
                        let n_args = fast_exec.fill_args(&mut stack_args);
                        resp_buf.clear();
                        let mut sink = TdsDirectRowSink {
                            row_start: None,
                            buf: &mut resp_buf,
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
                                encode_done(&mut resp_buf, 0xFF, 0x0011, 0x00C1, row_count);
                                encode_done(&mut resp_buf, 0xFE, 0x0000, 0x00E0, 0);
                                write_tds_message_buf(
                                    &mut stream,
                                    PacketType::TabularResult,
                                    spid,
                                    max_packet_size,
                                    &resp_buf,
                                    &mut pkt_scratch,
                                )
                                .await?;
                                continue;
                            }
                            Ok(None) => {
                                resp_buf.clear();
                            }
                            Err(err) => {
                                sink.discard_incomplete_row();
                                encode_error(&mut resp_buf, &err);
                                encode_done(&mut resp_buf, 0xFE, 0x0002, 0x00E0, 0);
                                write_tds_message_buf(
                                    &mut stream,
                                    PacketType::TabularResult,
                                    spid,
                                    max_packet_size,
                                    &resp_buf,
                                    &mut pkt_scratch,
                                )
                                .await?;
                                continue;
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
                            resp_buf.clear();
                            if (pkt_status & 0x18) != 0 {
                                reset_for_request(&mut session, pkt_status, &mut resp_buf)
                                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                            }
                            match session.execute_rpc_wire(call) {
                                Ok(outputs) => {
                                    let total_rows: usize = outputs
                                        .iter()
                                        .filter_map(|o| match o {
                                            ExecOutput::ResultSet(rs) => Some(rs.rows.len()),
                                            _ => None,
                                        })
                                        .sum();
                                    if total_rows <= 64 || !resp_buf.is_empty() {
                                        encode_outputs(&mut resp_buf, &outputs, true, client_ce, max_body);
                                        write_tds_message_buf(
                                            &mut stream,
                                            PacketType::TabularResult,
                                            spid,
                                            max_packet_size,
                                            &resp_buf,
                                            &mut pkt_scratch,
                                        )
                                        .await?;
                                    } else {
                                        write_outputs_streamed_with_bufs(
                                            &mut stream,
                                            spid,
                                            max_packet_size,
                                            &outputs,
                                            true,
                                            client_ce,
                                            Notifications::default(),
                                            &mut resp_buf,
                                            &mut pkt_scratch,
                                        )
                                        .await?;
                                    }
                                }
                                Err(err) => {
                                    encode_error(&mut resp_buf, &err);
                                    encode_done(&mut resp_buf, 0xFE, 0x0002, 0x00E0, 0);
                                    write_tds_message_buf(
                                        &mut stream,
                                        PacketType::TabularResult,
                                        spid,
                                        max_packet_size,
                                        &resp_buf,
                                        &mut pkt_scratch,
                                    )
                                    .await?;
                                }
                            }
                            continue;
                        }
                    }
                }
                let payload = payload_scratch.clone();
                session = match run_interruptible_direct(
                    session,
                    &mut stream,
                    &mut read_buf,
                    max_msg_bytes,
                    max_packet_size,
                    limits.query_timeout,
                    &metrics_ref,
                    client_ce,
                    &mut pkt_scratch,
                    move |s| execute_tds_request_outcome(s, pkt_type, pkt_status, payload, client_ce, max_body),
                )
                .await?
                {
                    Some(next_sess) => next_sess,
                    None => break,
                };
            }
            PacketType::BulkLoad => {
                let payload = payload_scratch.clone();
                session = match run_interruptible_direct(
                    session,
                    &mut stream,
                    &mut read_buf,
                    max_msg_bytes,
                    max_packet_size,
                    limits.query_timeout,
                    &metrics_ref,
                    client_ce,
                    &mut pkt_scratch,
                    move |s| execute_tds_request_outcome(s, pkt_type, pkt_status, payload, client_ce, max_body),
                )
                .await?
                {
                    Some(next_sess) => next_sess,
                    None => break,
                };
            }
            PacketType::TransactionManager => {
                let payload = payload_scratch.clone();
                session = match run_interruptible_direct(
                    session,
                    &mut stream,
                    &mut read_buf,
                    max_msg_bytes,
                    max_packet_size,
                    limits.query_timeout,
                    &metrics_ref,
                    client_ce,
                    &mut pkt_scratch,
                    move |s| execute_tds_request_outcome(s, pkt_type, pkt_status, payload, client_ce, max_body),
                )
                .await?
                {
                    Some(next_sess) => next_sess,
                    None => break,
                };
            }
            PacketType::Attention => {
                let payload = payload_scratch.clone();
                let resp = execute_tds_request(&mut session, pkt_type, pkt_status, payload, client_ce, max_body);
                write_tds_message_buf(
                    &mut stream,
                    PacketType::TabularResult,
                    spid,
                    max_packet_size,
                    &resp,
                    &mut pkt_scratch,
                )
                .await?;
            }
            other => {
                warn!(?other, "Unhandled TDS packet type");
                break;
            }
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

fn execute_tds_request_outcome(
    s: &mut Session,
    pkt_type: PacketType,
    pkt_status: u8,
    payload: Vec<u8>,
    client_ce: bool,
    max_body: usize,
) -> TdsWorkOutcome {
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

// A SELECT that failed while producing rows must deliver ERROR before
// DONE. Otherwise SqlClient reports a successful end of rows on Read().
fn needs_result_done(next: Option<&ExecOutput>) -> bool {
    !matches!(next, Some(ExecOutput::RowCount { .. } | ExecOutput::Error(SqlError {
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

    #[inline]
    fn take_error(&mut self) -> Option<SqlError> {
        self.error.take()
    }

    #[inline]
    fn should_abort(&self) -> bool {
        self.aborted
    }
}

fn shrink_connection_buffers(
    read_buf: &mut BytesMut,
    payload_scratch: &mut Vec<u8>,
    sql_scratch: &mut String,
    resp_buf: &mut Vec<u8>,
    pkt_scratch: &mut Vec<u8>,
    rpc_scratch: &mut RpcFastScratch,
) {
    const HIGH_WATER: usize = 64 * 1024;
    if read_buf.is_empty() && read_buf.capacity() > HIGH_WATER {
        *read_buf = BytesMut::with_capacity(8 * 1024);
    }
    if payload_scratch.capacity() > HIGH_WATER {
        *payload_scratch = Vec::with_capacity(8 * 1024);
    }
    if sql_scratch.capacity() > HIGH_WATER {
        *sql_scratch = String::with_capacity(4096);
    }
    if resp_buf.capacity() > HIGH_WATER {
        *resp_buf = Vec::with_capacity(8 * 1024);
    }
    if pkt_scratch.capacity() > HIGH_WATER {
        *pkt_scratch = Vec::with_capacity(8 * 1024);
    }
    rpc_scratch.shrink_if_oversized();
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
        .any(|o| matches!(o, ExecOutput::ReturnValue { .. }));

    for (idx, out) in outputs.iter().enumerate() {
        tx.emit(sw.buffer_mut(), idx);
        let has_more = tx.pending() || outputs[idx + 1..]
            .iter()
            .any(|o| !matches!(o, ExecOutput::ReturnValue { .. }));
        match out {
            ExecOutput::ResultSet(rs) => {
                encode_colmetadata_ext(sw.buffer_mut(), &rs.columns, client_ce);
                sw.flush_full_packets().await?;
                for row in &rs.rows {
                    let start = sw.buffer_mut().len();
                    if let Err(err) = encode_row_with_max_body(sw.buffer_mut(), &rs.columns, row, max_body) {
                        sw.buffer_mut().truncate(start);
                        encode_error(sw.buffer_mut(), &err);
                        encode_done(sw.buffer_mut(), if is_rpc { 0xFE } else { 0xFD }, tx.status(0x0002), 0, 0);
                        return sw.finish().await;
                    }
                    if sw.buffer_mut().len() > max_packet_size {
                        sw.flush_full_packets().await?;
                    }
                }
                if needs_result_done(outputs.get(idx + 1)) {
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
            ExecOutput::RowCount { count, is_select } => {
                let cmd = if *is_select { 0x00C1 } else { 0x00C3 };
                let status = if is_rpc || has_more || has_ret_vals {
                    0x0011
                } else {
                    0x0010
                };
                encode_done(sw.buffer_mut(), stmt_done_token, tx.status(status), cmd, *count);
                last_done_was_final = !is_rpc && (status & 0x0001) == 0;
                sw.flush_full_packets().await?;
            }
            ExecOutput::Message(msg) => {
                encode_info(sw.buffer_mut(), 0, 1, 0, msg);
                last_done_was_final = false;
                sw.flush_full_packets().await?;
            }
            ExecOutput::EnvDbChange { old_db, new_db } => {
                encode_envchange_str(sw.buffer_mut(), 1, new_db, old_db);
                encode_info(
                    sw.buffer_mut(),
                    5701,
                    2,
                    0,
                    &format!("Changed database context to '{new_db}'."),
                );
                last_done_was_final = false;
                sw.flush_full_packets().await?;
            }
            ExecOutput::ReturnValue { .. } => {}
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
        for out in outputs {
            if let ExecOutput::ReturnValue { name, value, .. } = out
                && name.eq_ignore_ascii_case("RETURN_VALUE")
            {
                let rc = value.as_i64().ok().flatten().unwrap_or(0) as i32;
                encode_return_status(sw.buffer_mut(), rc);
            }
        }
        for out in outputs {
            if let ExecOutput::ReturnValue {
                name,
                sql_type,
                value,
            } = out
                && !name.eq_ignore_ascii_case("RETURN_VALUE")
            {
                let start = sw.buffer_mut().len();
                if let Err(err) = encode_return_value_with_max_body(sw.buffer_mut(), name, sql_type, value, max_body) {
                    sw.buffer_mut().truncate(start);
                    encode_error(sw.buffer_mut(), &err);
                    encode_done(sw.buffer_mut(), if is_rpc { 0xFE } else { 0xFD }, tx.status(0x0002), 0, 0);
                    return sw.finish().await;
                }
            }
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
    let change = session.reset_connection(status & 0x10 != 0)?;
    encode_envchange_bytes(buf, 18, &[], &[]);
    if let Some((old_db, new_db)) = change {
        encode_envchange_str(buf, 1, &new_db, &old_db);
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

async fn flush_sid_out(
    stream: &mut TdsStream,
    sid: u16,
    state: &mut MarsSidState,
) -> std::io::Result<bool> {
    let mut sent_any = false;
    while state.seq_out < state.peer_wndw {
        let Some(pkt) = state.pending_out.pop_front() else {
            break;
        };
        state.seq_out += 1;
        let hdr = SmpHeader {
            flags: SMP_DATA,
            sid,
            length: (SmpHeader::SIZE + pkt.len()) as u32,
            seqnum: state.seq_out,
            wndw: state.seq_in + 4,
        };
        write_smp_frame(stream, hdr, &pkt).await?;
        sent_any = true;
    }
    Ok(sent_any)
}

async fn handle_mars_connection(
    mut stream: TdsStream,
    session: Session,
    max_packet_size: usize,
    client_ce: bool,
) -> std::io::Result<()> {
    const MAX_MARS_MSG_BYTES: usize = 64 * 1024 * 1024;
    let mut session = Some(session);
    let mut sids: HashMap<u16, MarsSidState> = HashMap::new();

    while let Some((hdr, payload)) = read_smp_frame(&mut stream).await? {
        let sid = hdr.sid;
        if (hdr.flags & SMP_SYN) != 0 {
            debug!(sid, wndw = hdr.wndw, "MARS SMP SYN");
            sids.insert(
                sid,
                MarsSidState {
                    seq_in: 0,
                    seq_out: 0,
                    peer_wndw: hdr.wndw.max(1),
                    in_buf: Vec::new(),
                    tds_type: None,
                    tds_status: 0,
                    tds_payload: Vec::new(),
                    pending_out: VecDeque::new(),
                },
            );
            let ack = SmpHeader {
                flags: SMP_ACK,
                sid,
                length: SmpHeader::SIZE as u32,
                seqnum: 0,
                wndw: 4,
            };
            write_smp_frame(&mut stream, ack, &[]).await?;
            continue;
        }

        if (hdr.flags & SMP_FIN) != 0 {
            debug!(sid, "MARS SMP FIN");
            let (seq_out, wndw) = sids
                .remove(&sid)
                .map(|st| (st.seq_out, st.seq_in + 4))
                .unwrap_or((0, 4));
            let fin = SmpHeader {
                flags: SMP_FIN,
                sid,
                length: SmpHeader::SIZE as u32,
                seqnum: seq_out,
                wndw,
            };
            write_smp_frame(&mut stream, fin, &[]).await?;
            continue;
        }

        if (hdr.flags & SMP_ACK) != 0 {
            if let Some(st) = sids.get_mut(&sid) {
                st.peer_wndw = st.peer_wndw.max(hdr.wndw);
                flush_sid_out(&mut stream, sid, st).await?;
            }
            continue;
        }

        if (hdr.flags & SMP_DATA) != 0 {
            let mut completed_requests: Vec<(PacketType, u8, Vec<u8>)> = Vec::new();
            let Some(st) = sids.get_mut(&sid) else {
                warn!(sid, "MARS SMP DATA for unknown SID");
                continue;
            };
            st.seq_in = hdr.seqnum;
            st.peer_wndw = st.peer_wndw.max(hdr.wndw);
            if st.in_buf.len().saturating_add(payload.len()) > MAX_MARS_MSG_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "MARS SMP buffer exceeded max_message_bytes ({MAX_MARS_MSG_BYTES})"
                    ),
                ));
            }
            st.in_buf.extend_from_slice(&payload);

            while st.in_buf.len() >= PacketHeader::SIZE {
                let pkt_len = u16::from_be_bytes([st.in_buf[2], st.in_buf[3]]) as usize;
                if pkt_len < PacketHeader::SIZE {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Invalid TDS packet length inside SMP DATA: {pkt_len}"),
                    ));
                }
                if st.in_buf.len() < pkt_len {
                    break;
                }
                let raw_pkt: Vec<u8> = st.in_buf.drain(..pkt_len).collect();
                let mut hdr_arr = [0u8; 8];
                hdr_arr.copy_from_slice(&raw_pkt[..8]);
                let tds_hdr = PacketHeader::from_bytes(&hdr_arr)?;
                if st.tds_type.is_none() {
                    st.tds_type = Some(tds_hdr.packet_type);
                    st.tds_status = tds_hdr.status;
                }
                if st.tds_payload.len().saturating_add(raw_pkt.len() - 8) > MAX_MARS_MSG_BYTES
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "MARS TDS payload exceeded max_message_bytes ({MAX_MARS_MSG_BYTES})"
                        ),
                    ));
                }
                st.tds_payload.extend_from_slice(&raw_pkt[8..]);

                if (tds_hdr.status & 0x01) != 0 {
                    let pkt_type = st.tds_type.take().unwrap_or(tds_hdr.packet_type);
                    let pkt_status = tds_hdr.completed_status(st.tds_status);
                    st.tds_status = 0;
                    let tds_payload = std::mem::take(&mut st.tds_payload);
                    completed_requests.push((pkt_type, pkt_status, tds_payload));
                }
            }

            let mut sent_data = false;
            let max_body = max_packet_size.saturating_sub(PacketHeader::SIZE).max(512);
            for (pkt_type, pkt_status, tds_payload) in completed_requests {
                let Some(sess) = session.take() else {
                    return Ok(());
                };
                let spid = sess.session_id as u16;
                let (next_sess, resp_bytes) = tokio::task::spawn_blocking(move || {
                    let mut s = sess;
                    let bytes =
                        execute_tds_request(&mut s, pkt_type, pkt_status, tds_payload, client_ce, max_body);
                    (s, bytes)
                })
                .await
                .map_err(|e| std::io::Error::other(format!("Engine task panicked: {e}")))?;
                session = Some(next_sess);

                if let Some(st) = sids.get_mut(&sid) {
                    for pkt in frame_tds_packets(
                        PacketType::TabularResult,
                        spid,
                        max_packet_size,
                        &resp_bytes,
                    ) {
                        st.pending_out.push_back(pkt);
                    }
                    if flush_sid_out(&mut stream, sid, st).await? {
                        sent_data = true;
                    }
                }
            }

            if !sent_data && let Some(st) = sids.get(&sid) {
                let ack = SmpHeader {
                    flags: SMP_ACK,
                    sid,
                    length: SmpHeader::SIZE as u32,
                    seqnum: st.seq_out,
                    wndw: st.seq_in + 4,
                };
                write_smp_frame(&mut stream, ack, &[]).await?;
            }
        }
    }

    Ok(())
}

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
        .any(|o| matches!(o, ExecOutput::ReturnValue { .. }));

    // First emit any ResultSets, Messages, EnvChanges, RowCounts; ReturnValues go before final DONEPROC
    for (idx, out) in outputs.iter().enumerate() {
        tx.emit(buf, idx);
        let has_more = tx.pending() || outputs[idx + 1..]
            .iter()
            .any(|o| !matches!(o, ExecOutput::ReturnValue { .. }));
        match out {
            ExecOutput::ResultSet(rs) => {
                encode_colmetadata_ext(buf, &rs.columns, client_ce);
                for row in &rs.rows {
                    let start = buf.len();
                    if let Err(err) = encode_row_with_max_body(buf, &rs.columns, row, max_body) {
                        buf.truncate(start);
                        encode_error(buf, &err);
                        encode_done(buf, if is_rpc { 0xFE } else { 0xFD }, tx.status(0x0002), 0, 0);
                        return;
                    }
                }
                // If no explicit RowCount follows immediately, emit DONE/DONEINPROC here
                if needs_result_done(outputs.get(idx + 1)) {
                    let status = if is_rpc || has_more || has_ret_vals {
                        0x0011
                    } else {
                        0x0010
                    };
                    encode_done(buf, stmt_done_token, tx.status(status), 0x00C1, rs.rows.len() as u64);
                    last_done_was_final = !is_rpc && (status & 0x0001) == 0;
                }
            }
            ExecOutput::RowCount { count, is_select } => {
                let cmd = if *is_select { 0x00C1 } else { 0x00C3 };
                let status = if is_rpc || has_more || has_ret_vals {
                    0x0011
                } else {
                    0x0010
                };
                encode_done(buf, stmt_done_token, tx.status(status), cmd, *count);
                last_done_was_final = !is_rpc && (status & 0x0001) == 0;
            }
            ExecOutput::Message(msg) => {
                encode_info(buf, 0, 1, 0, msg);
                last_done_was_final = false;
            }
            ExecOutput::EnvDbChange { old_db, new_db } => {
                encode_envchange_str(buf, 1, new_db, old_db);
                encode_info(
                    buf,
                    5701,
                    2,
                    0,
                    &format!("Changed database context to '{new_db}'."),
                );
                last_done_was_final = false;
            }
            ExecOutput::ReturnValue { .. } => {}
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
        for out in outputs {
            if let ExecOutput::ReturnValue { name, value, .. } = out
                && name.eq_ignore_ascii_case("RETURN_VALUE")
            {
                let rc = value.as_i64().ok().flatten().unwrap_or(0) as i32;
                encode_return_status(buf, rc);
            }
        }
        for out in outputs {
            if let ExecOutput::ReturnValue {
                name,
                sql_type,
                value,
            } = out
                && !name.eq_ignore_ascii_case("RETURN_VALUE")
            {
                let start = buf.len();
                if let Err(err) = encode_return_value_with_max_body(buf, name, sql_type, value, max_body) {
                    buf.truncate(start);
                    encode_error(buf, &err);
                    encode_done(buf, if is_rpc { 0xFE } else { 0xFD }, tx.status(0x0002), 0, 0);
                    return;
                }
            }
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
