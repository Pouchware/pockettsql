use std::time::Duration;

use chrono::{NaiveDate, NaiveTime};
use pockettsql_types::{ColumnMeta, ResultSet, SqlDecimal, SqlError, SqlType, SqlValue};
use tokio::net::TcpStream;

use crate::login7::decode_utf16le;
use crate::packet::{
    DEFAULT_MAX_TDS_MESSAGE_BYTES, PacketType, read_tds_message_into, read_tds_message_limited,
    write_tds_message, write_tds_message_buf,
};
use crate::prelogin::{ENCRYPT_NOT_SUP, ENCRYPT_OFF, ENCRYPT_ON, ENCRYPT_REQ, parse_prelogin};
use crate::tls::TdsClientStream;

pub const DEFAULT_CLIENT_MAX_MESSAGE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TdsEncryptMode {
    Disable,
    #[default]
    Optional,
    Require,
    Strict,
}

#[derive(Debug, Clone)]
pub struct TdsClientConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: String,
    pub encrypt: TdsEncryptMode,
    pub trust_server_certificate: bool,
    pub ca_pem: Option<String>,
    pub app_name: String,
    pub connect_timeout: Duration,
    pub query_timeout: Duration,
    pub max_message_bytes: usize,
}

impl Default for TdsClientConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 1433,
            user: "sa".to_string(),
            password: String::new(),
            database: "master".to_string(),
            encrypt: TdsEncryptMode::Optional,
            trust_server_certificate: false,
            ca_pem: None,
            app_name: "pockettsql-migrate".to_string(),
            connect_timeout: Duration::from_secs(15),
            query_timeout: Duration::from_secs(300),
            max_message_bytes: DEFAULT_CLIENT_MAX_MESSAGE_BYTES,
        }
    }
}

impl TdsClientConfig {
    /// Parses either a `sqlserver://user:pass@host:port?database=...` URL or an
    /// ADO.NET `Server=host,port;Database=...;User Id=...;Password=...` connection string.
    pub fn parse(conn: &str) -> Result<Self, SqlError> {
        let trimmed = conn.trim();
        let mut cfg = Self::default();
        if let Some(rest) = trimmed.strip_prefix("sqlserver://") {
            let (before_q, query) = rest.split_once('?').unwrap_or((rest, ""));
            let (auth_part, host_part) = before_q.rsplit_once('@').unwrap_or(("", before_q));
            if !auth_part.is_empty() {
                let (u, p) = auth_part.split_once(':').unwrap_or((auth_part, ""));
                cfg.user = percent_decode(u);
                cfg.password = percent_decode(p);
            }
            let (h, p) = split_host_port(host_part, 1433);
            cfg.host = h;
            cfg.port = p;
            for pair in query.split('&').filter(|s| !s.is_empty()) {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                apply_kv(&mut cfg, k, &percent_decode(v))?;
            }
            return Ok(cfg);
        }

        if trimmed.contains('=') {
            for part in trimmed.split(';').filter(|s| !s.trim().is_empty()) {
                let (k, v) = part.split_once('=').ok_or_else(|| {
                    SqlError::internal(format!("Invalid connection string segment: '{part}'"))
                })?;
                apply_kv(&mut cfg, k.trim(), v.trim())?;
            }
            return Ok(cfg);
        }

        let (h, p) = split_host_port(trimmed, 1433);
        cfg.host = h;
        cfg.port = p;
        Ok(cfg)
    }

    pub fn addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

fn split_host_port(raw: &str, default_port: u16) -> (String, u16) {
    let s = raw.trim().trim_start_matches("tcp:");
    if let Some((h, p)) = s.split_once(',') {
        let port = p.trim().parse::<u16>().unwrap_or(default_port);
        return (h.trim().to_string(), port);
    }
    if let Some((h, p)) = s.rsplit_once(':')
        && !h.contains(':')
        && let Ok(port) = p.trim().parse::<u16>()
    {
        return (h.trim().to_string(), port);
    }
    (s.to_string(), default_port)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_bool(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn apply_kv(cfg: &mut TdsClientConfig, k: &str, v: &str) -> Result<(), SqlError> {
    match k.trim().to_ascii_lowercase().as_str() {
        "server" | "data source" | "addr" | "address" => {
            let (h, p) = split_host_port(v, cfg.port);
            cfg.host = h;
            cfg.port = p;
        }
        "port" => {
            if let Ok(p) = v.parse::<u16>() {
                cfg.port = p;
            }
        }
        "database" | "initial catalog" => cfg.database = v.to_string(),
        "user" | "user id" | "uid" => cfg.user = v.to_string(),
        "password" | "pwd" => cfg.password = v.to_string(),
        "encrypt" => {
            cfg.encrypt = match v.trim().to_ascii_lowercase().as_str() {
                "false" | "no" | "disable" | "off" => TdsEncryptMode::Disable,
                "optional" => TdsEncryptMode::Optional,
                "true" | "yes" | "require" | "mandatory" => TdsEncryptMode::Require,
                "strict" => TdsEncryptMode::Strict,
                other => {
                    return Err(SqlError::internal(format!(
                        "Unsupported Encrypt value '{other}' in connection string"
                    )));
                }
            };
        }
        "trustservercertificate" | "trust_server_certificate" | "trust_server_cert" => {
            cfg.trust_server_certificate = parse_bool(v);
        }
        "application name" | "app" => cfg.app_name = v.to_string(),
        "connect timeout" | "connection timeout" => {
            if let Ok(secs) = v.parse::<u64>() {
                cfg.connect_timeout = Duration::from_secs(secs.max(1));
            }
        }
        _ => {}
    }
    Ok(())
}

#[derive(Debug, Clone)]
enum WireColKind {
    Fixed(u8),
    Var1Byte,
    Var2Byte,
    Plp,
    TextPtr(bool),
}

#[derive(Debug, Clone)]
struct WireCol {
    meta: ColumnMeta,
    type_id: u8,
    kind: WireColKind,
    scale: u8,
}

fn parse_data_source(ds: &str) -> String {
    let trimmed = ds.trim();
    if trimmed.contains(',') {
        trimmed.replacen(',', ":", 1)
    } else if trimmed.contains(':') {
        trimmed.to_string()
    } else {
        format!("{trimmed}:1433")
    }
}

fn build_prelogin(encrypt_flag: u8) -> Vec<u8> {
    // Option 0: VERSION (6 bytes @ offset 16), Option 1: ENCRYPTION (1 byte @ offset 22), Terminator 0xFF
    let mut out = Vec::with_capacity(24);
    out.push(0x00);
    out.extend_from_slice(&11_u16.to_be_bytes());
    out.extend_from_slice(&6_u16.to_be_bytes());
    out.push(0x01);
    out.extend_from_slice(&17_u16.to_be_bytes());
    out.extend_from_slice(&1_u16.to_be_bytes());
    out.push(0xFF);
    out.extend_from_slice(&[16, 0, 0, 0, 0, 0]);
    out.push(encrypt_flag);
    out
}

fn build_login7(user: &str, password: &str, db: &str, app_name: &str) -> Vec<u8> {
    let mut fixed = vec![0u8; 94];
    fixed[4..8].copy_from_slice(&0x7400_0004_u32.to_le_bytes()); // TDS 7.4
    fixed[8..12].copy_from_slice(&4096_u32.to_le_bytes());
    fixed[25] = 0x02; // OptionFlags2: fODBC = 1 (sets TEXTSIZE 2147483647 & ANSI/SqlClient defaults)
    let mut tail = Vec::new();
    let mut append_utf16 = |off_slot: usize, text: &str, is_pw: bool| {
        let off = (94 + tail.len()) as u16;
        let cch = text.encode_utf16().count() as u16;
        for u in text.encode_utf16() {
            let mut b = u.to_le_bytes();
            if is_pw {
                b[0] = b[0].rotate_right(4) ^ 0xA5;
                b[1] = b[1].rotate_right(4) ^ 0xA5;
            }
            tail.extend_from_slice(&b);
        }
        fixed[off_slot..off_slot + 2].copy_from_slice(&off.to_le_bytes());
        fixed[off_slot + 2..off_slot + 4].copy_from_slice(&cch.to_le_bytes());
    };
    append_utf16(36, app_name, false); // HostName
    append_utf16(40, user, false);
    append_utf16(44, password, true);
    append_utf16(48, app_name, false); // AppName
    append_utf16(52, "pockettsql-client", false);
    append_utf16(68, db, false);
    let total = (94 + tail.len()) as u32;
    fixed[0..4].copy_from_slice(&total.to_le_bytes());
    fixed.extend_from_slice(&tail);
    fixed
}

fn build_sql_batch_into(sql: &str, out: &mut Vec<u8>) {
    // MS-TDS 7.2+ ALL_HEADERS: TotalLength (22) + TransactionDescriptor header (18 bytes, Type=0x0002)
    out.clear();
    out.reserve(22 + sql.len() * 2);
    out.extend_from_slice(&22_u32.to_le_bytes());
    out.extend_from_slice(&18_u32.to_le_bytes()); // HeaderLength
    out.extend_from_slice(&2_u16.to_le_bytes()); // HeaderType: TransactionDescriptor / MARS
    out.extend_from_slice(&0_u64.to_le_bytes()); // TransactionDescriptor
    out.extend_from_slice(&1_u32.to_le_bytes()); // OutstandingRequestCount
    if sql.is_ascii() {
        let bytes = sql.as_bytes();
        let base = out.len();
        out.resize(base + bytes.len() * 2, 0);
        for (dst, &b) in out[base..].as_chunks_mut::<2>().0.iter_mut().zip(bytes) {
            dst[0] = b;
        }
    } else {
        for u in sql.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
    }
}

pub struct TdsClient {
    stream: TdsClientStream,
    cfg: TdsClientConfig,
    packet_id: u8,
    read_buf: bytes::BytesMut,
    payload_buf: Vec<u8>,
    send_buf: Vec<u8>,
    pkt_buf: Vec<u8>,
}

impl TdsClient {
    pub async fn connect(cfg: TdsClientConfig) -> Result<Self, SqlError> {
        let addr = cfg.addr();
        let tcp = tokio::time::timeout(cfg.connect_timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| SqlError::internal(format!("TDS connection timeout to '{addr}'.")))?
            .map_err(|e| SqlError::internal(format!("TDS connection failed to '{addr}': {e}")))?;
        let _ = tcp.set_nodelay(true);

        let mut stream = if cfg.encrypt == TdsEncryptMode::Strict {
            TdsClientStream::connect_direct_tls(
                tcp,
                &cfg.host,
                cfg.trust_server_certificate,
                cfg.ca_pem.as_deref(),
            )
            .await
            .map_err(|e| SqlError::internal(format!("TDS 8.0 TLS handshake failed: {e}")))?
        } else {
            TdsClientStream::Plain(tcp)
        };

        let req_enc = match cfg.encrypt {
            TdsEncryptMode::Disable => ENCRYPT_NOT_SUP,
            TdsEncryptMode::Optional | TdsEncryptMode::Require | TdsEncryptMode::Strict => ENCRYPT_ON,
        };
        write_tds_message(
            &mut stream,
            PacketType::PreLogin,
            0,
            4096,
            &build_prelogin(req_enc),
        )
        .await
        .map_err(|e| SqlError::internal(format!("PRELOGIN send failed: {e}")))?;

        let (_, _, pre_resp) =
            read_tds_message_limited(&mut stream, DEFAULT_MAX_TDS_MESSAGE_BYTES)
                .await
                .map_err(|e| SqlError::internal(format!("PRELOGIN read failed: {e}")))?
                .ok_or_else(|| SqlError::internal("Server closed connection during PRELOGIN."))?;

        let srv_enc = parse_prelogin(&pre_resp).encryption;
        if cfg.encrypt != TdsEncryptMode::Strict {
            let need_tls = matches!(srv_enc, ENCRYPT_ON | ENCRYPT_REQ);
            if cfg.encrypt == TdsEncryptMode::Disable && need_tls {
                return Err(SqlError::internal(
                    "Remote SQL Server requires TLS encryption (Encrypt=Disable rejected).",
                ));
            }
            if cfg.encrypt == TdsEncryptMode::Require && srv_enc == ENCRYPT_NOT_SUP {
                return Err(SqlError::internal(
                    "Remote SQL Server does not support TLS encryption (Encrypt=Require failed).",
                ));
            }
            if need_tls || (cfg.encrypt == TdsEncryptMode::Require && srv_enc == ENCRYPT_OFF) {
                let tcp = match stream {
                    TdsClientStream::Plain(t) => t,
                    _ => unreachable!(),
                };
                stream = TdsClientStream::connect_tds74_tls(
                    tcp,
                    &cfg.host,
                    cfg.trust_server_certificate,
                    cfg.ca_pem.as_deref(),
                )
                .await
                .map_err(|e| SqlError::internal(format!("TDS TLS handshake failed: {e}")))?;
            }
        }

        let login_pkt = build_login7(&cfg.user, &cfg.password, &cfg.database, &cfg.app_name);
        write_tds_message(&mut stream, PacketType::Login7, 0, 4096, &login_pkt)
            .await
            .map_err(|e| SqlError::internal(format!("LOGIN7 send failed: {e}")))?;

        let (_, _, login_resp) =
            read_tds_message_limited(&mut stream, DEFAULT_MAX_TDS_MESSAGE_BYTES)
                .await
                .map_err(|e| SqlError::internal(format!("LOGIN7 read failed: {e}")))?
                .ok_or_else(|| SqlError::internal("Server closed connection during LOGIN7."))?;
        parse_login_response(&login_resp)?;

        Ok(Self {
            stream,
            cfg,
            packet_id: 1,
            read_buf: bytes::BytesMut::with_capacity(8 * 1024),
            payload_buf: Vec::with_capacity(4096),
            send_buf: Vec::with_capacity(512),
            pkt_buf: Vec::with_capacity(4096),
        })
    }

    pub async fn use_database(&mut self, db: &str) -> Result<(), SqlError> {
        let escaped = db.replace(']', "]]");
        self.query(&format!("USE [{escaped}];")).await?;
        Ok(())
    }

    pub async fn query(&mut self, sql: &str) -> Result<ResultSet, SqlError> {
        let mut all = self.query_all(sql).await?;
        Ok(if all.is_empty() {
            ResultSet::empty()
        } else {
            all.remove(0)
        })
    }

    pub async fn query_all(&mut self, sql: &str) -> Result<Vec<ResultSet>, SqlError> {
        build_sql_batch_into(sql, &mut self.send_buf);
        let _ = self.packet_id;
        self.packet_id = self.packet_id.wrapping_add(1).max(1);
        write_tds_message_buf(
            &mut self.stream,
            PacketType::SqlBatch,
            0,
            4096,
            &self.send_buf,
            &mut self.pkt_buf,
        )
        .await
        .map_err(|e| SqlError::internal(format!("TDS SQL_BATCH send failed: {e}")))?;

        let read_fut = read_tds_message_into(
            &mut self.stream,
            &mut self.read_buf,
            self.cfg.max_message_bytes,
            &mut self.payload_buf,
        );
        let got = tokio::time::timeout(self.cfg.query_timeout, read_fut)
            .await
            .map_err(|_| SqlError::internal("TDS query timed out."))?
            .map_err(|e| SqlError::internal(format!("TDS query read failed: {e}")))?;
        if got.is_none() {
            return Err(SqlError::internal("Server closed connection during query."));
        }

        let res = parse_query_responses(&self.payload_buf);
        if self.payload_buf.capacity() > 64 * 1024 {
            self.payload_buf = Vec::with_capacity(4096);
        }
        if self.read_buf.is_empty() && self.read_buf.capacity() > 64 * 1024 {
            self.read_buf = bytes::BytesMut::with_capacity(8 * 1024);
        }
        res
    }
}

pub async fn tds_query_plain(
    data_source: &str,
    user: &str,
    password: &str,
    db: &str,
    sql: &str,
) -> Result<ResultSet, SqlError> {
    let target = parse_data_source(data_source);
    let (host, port) = split_host_port(&target, 1433);
    let mut cfg = TdsClientConfig {
        host,
        port,
        user: user.to_string(),
        password: password.to_string(),
        database: db.to_string(),
        encrypt: TdsEncryptMode::Disable,
        trust_server_certificate: true,
        app_name: "pockettsql-linked".to_string(),
        connect_timeout: Duration::from_secs(10),
        query_timeout: Duration::from_secs(30),
        ..Default::default()
    };
    cfg.ca_pem = None;
    let mut client = TdsClient::connect(cfg).await?;
    client.query(sql).await
}

fn parse_login_response(buf: &[u8]) -> Result<(), SqlError> {
    let mut pos = 0usize;
    let mut logged_in = false;
    while pos < buf.len() {
        let tok = buf[pos];
        pos += 1;
        match tok {
            0xAD => {
                let len = read_u16(buf, &mut pos)? as usize;
                pos = pos.saturating_add(len).min(buf.len());
                logged_in = true;
            }
            0xAA => {
                return Err(read_error_token(buf, &mut pos)?);
            }
            0xAB | 0xE3 | 0xA9 => {
                let len = read_u16(buf, &mut pos)? as usize;
                pos = pos.saturating_add(len).min(buf.len());
            }
            0xAE => {
                while pos < buf.len() {
                    let fid = buf[pos];
                    pos += 1;
                    if fid == 0xFF {
                        break;
                    }
                    let dlen = read_u32(buf, &mut pos)? as usize;
                    pos = pos.saturating_add(dlen).min(buf.len());
                }
            }
            0xFD..=0xFF => {
                pos = pos.saturating_add(12).min(buf.len());
            }
            _ => break,
        }
    }
    if !logged_in {
        return Err(SqlError::internal(
            "SQL Server login failed (missing LOGINACK).",
        ));
    }
    Ok(())
}

fn parse_query_responses(buf: &[u8]) -> Result<Vec<ResultSet>, SqlError> {
    let mut pos = 0usize;
    let mut wire_cols: Vec<WireCol> = Vec::new();
    let mut rows: Vec<Vec<SqlValue>> = Vec::new();
    let mut out_sets: Vec<ResultSet> = Vec::new();
    let mut has_cols = false;
    let mut first_err: Option<SqlError> = None;

    while pos < buf.len() {
        let tok = buf[pos];
        pos += 1;
        match tok {
            0x81 => {
                if has_cols {
                    out_sets.push(ResultSet {
                        columns: wire_cols.into_iter().map(|c| c.meta).collect(),
                        rows: std::mem::take(&mut rows),
                    });
                }
                wire_cols = read_colmetadata(buf, &mut pos)?;
                has_cols = !wire_cols.is_empty();
            }
            0xD1 => {
                let mut row = Vec::with_capacity(wire_cols.len());
                for wc in &wire_cols {
                    row.push(read_col_value(buf, &mut pos, wc)?);
                }
                rows.push(row);
            }
            0xD2 => {
                // NBCROW (Null Bitmap Compressed Row)
                let bitmap_len = wire_cols.len().div_ceil(8);
                let bitmap = read_slice(buf, &mut pos, bitmap_len)?.to_vec();
                let mut row = Vec::with_capacity(wire_cols.len());
                for (i, wc) in wire_cols.iter().enumerate() {
                    let is_null = (bitmap[i / 8] & (1u8 << (i % 8))) != 0;
                    if is_null {
                        row.push(SqlValue::Null);
                    } else {
                        row.push(read_col_value(buf, &mut pos, wc)?);
                    }
                }
                rows.push(row);
            }
            0xAA => {
                let err = read_error_token(buf, &mut pos)?;
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
            0xAB | 0xE3 | 0xA9 | 0xAC => {
                let len = read_u16(buf, &mut pos)? as usize;
                pos = pos.saturating_add(len).min(buf.len());
            }
            0x79 => {
                pos = pos.saturating_add(4).min(buf.len());
            }
            0xA4 | 0xA5 | 0x78 => {
                // TABNAME / COLINFO / OFFSET
                if tok == 0x78 {
                    pos = pos.saturating_add(4).min(buf.len());
                } else {
                    let len = read_u16(buf, &mut pos)? as usize;
                    pos = pos.saturating_add(len).min(buf.len());
                }
            }
            0xFD..=0xFF => {
                let _status = read_u16(buf, &mut pos)?;
                let _cur_cmd = read_u16(buf, &mut pos)?;
                let _row_cnt = read_u64(buf, &mut pos)?;
            }
            other => {
                return Err(SqlError::internal(format!(
                    "Unsupported token 0x{other:02X} in TDS stream"
                )));
            }
        }
    }

    if let Some(err) = first_err {
        return Err(err);
    }
    if has_cols || !rows.is_empty() {
        out_sets.push(ResultSet {
            columns: wire_cols.into_iter().map(|c| c.meta).collect(),
            rows,
        });
    }
    Ok(out_sets)
}

fn read_colmetadata(buf: &[u8], pos: &mut usize) -> Result<Vec<WireCol>, SqlError> {
    let count = read_u16(buf, pos)?;
    if count == 0xFFFF {
        return Ok(Vec::new());
    }
    let mut cols = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let _user_type = read_u32(buf, pos)?;
        let flags = read_u16(buf, pos)?;
        let nullable = (flags & 0x0001) != 0;
        let is_identity = (flags & 0x0010) != 0;
        let type_id = read_u8(buf, pos)?;
        let mut scale_val = 7u8;
        let (sql_type, kind) = match type_id {
            0x30 => (SqlType::TinyInt, WireColKind::Fixed(1)),
            0x32 => (SqlType::Bit, WireColKind::Fixed(1)),
            0x34 => (SqlType::SmallInt, WireColKind::Fixed(2)),
            0x38 => (SqlType::Int, WireColKind::Fixed(4)),
            0x3A => (SqlType::DateTime2(0), WireColKind::Fixed(4)), // SMALLDATETIME
            0x3B => (SqlType::Real, WireColKind::Fixed(4)),
            0x3C => (SqlType::Decimal { precision: 19, scale: 4 }, WireColKind::Fixed(8)), // MONEY
            0x3D => (SqlType::DateTime2(3), WireColKind::Fixed(8)), // DATETIME
            0x3E => (SqlType::Float, WireColKind::Fixed(8)),
            0x7A => (SqlType::Decimal { precision: 10, scale: 4 }, WireColKind::Fixed(4)), // SMALLMONEY
            0x7F => (SqlType::BigInt, WireColKind::Fixed(8)),
            0x68 => {
                let _ = read_u8(buf, pos)?;
                (SqlType::Bit, WireColKind::Var1Byte)
            }
            0x26 => {
                let mlen = read_u8(buf, pos)?;
                let ty = match mlen {
                    1 => SqlType::TinyInt,
                    2 => SqlType::SmallInt,
                    4 => SqlType::Int,
                    _ => SqlType::BigInt,
                };
                (ty, WireColKind::Var1Byte)
            }
            0x6D => {
                let mlen = read_u8(buf, pos)?;
                let ty = if mlen == 4 { SqlType::Real } else { SqlType::Float };
                (ty, WireColKind::Var1Byte)
            }
            0x6E => {
                let mlen = read_u8(buf, pos)?;
                let precision = if mlen <= 4 { 10 } else { 19 };
                (SqlType::Decimal { precision, scale: 4 }, WireColKind::Var1Byte) // MONEYN
            }
            0x6F => {
                let mlen = read_u8(buf, pos)?;
                let scale = if mlen <= 4 { 0 } else { 3 };
                (SqlType::DateTime2(scale), WireColKind::Var1Byte) // DATETIMN
            }
            0x6A | 0x6C => {
                let _mlen = read_u8(buf, pos)?;
                let precision = read_u8(buf, pos)?;
                let scale = read_u8(buf, pos)?;
                scale_val = scale;
                (SqlType::Decimal { precision, scale }, WireColKind::Var1Byte)
            }
            0x24 => {
                let _ = read_u8(buf, pos)?;
                (SqlType::UniqueIdentifier, WireColKind::Var1Byte)
            }
            0x28 => (SqlType::Date, WireColKind::Var1Byte),
            0x29 => {
                let scale = read_u8(buf, pos)?;
                scale_val = scale;
                (SqlType::Time(scale), WireColKind::Var1Byte)
            }
            0x2A => {
                let scale = read_u8(buf, pos)?;
                scale_val = scale;
                (SqlType::DateTime2(scale), WireColKind::Var1Byte)
            }
            0x2B => {
                let scale = read_u8(buf, pos)?;
                scale_val = scale;
                (SqlType::DateTimeOffset(scale), WireColKind::Var1Byte)
            }
            0xE7 | 0xEF => {
                let mlen = read_u16(buf, pos)?;
                *pos = pos.saturating_add(5).min(buf.len());
                if mlen == 0xFFFF {
                    (SqlType::NVarChar(None), WireColKind::Plp)
                } else if type_id == 0xEF {
                    (SqlType::NChar(mlen / 2), WireColKind::Var2Byte)
                } else {
                    (SqlType::NVarChar(Some(mlen / 2)), WireColKind::Var2Byte)
                }
            }
            0xA7 | 0xAF => {
                let mlen = read_u16(buf, pos)?;
                *pos = pos.saturating_add(5).min(buf.len());
                if mlen == 0xFFFF {
                    (SqlType::VarChar(None), WireColKind::Plp)
                } else if type_id == 0xAF {
                    (SqlType::Char(mlen), WireColKind::Var2Byte)
                } else {
                    (SqlType::VarChar(Some(mlen)), WireColKind::Var2Byte)
                }
            }
            0xA5 | 0xAD => {
                let mlen = read_u16(buf, pos)?;
                if mlen == 0xFFFF {
                    (SqlType::VarBinary(None), WireColKind::Plp)
                } else if type_id == 0xAD {
                    (SqlType::Binary(mlen), WireColKind::Var2Byte)
                } else {
                    (SqlType::VarBinary(Some(mlen)), WireColKind::Var2Byte)
                }
            }
            0x23 | 0x63 => {
                let _mlen = read_u32(buf, pos)?;
                *pos = pos.saturating_add(5).min(buf.len()); // collation
                let num_parts = read_u8(buf, pos)?;
                for _ in 0..num_parts {
                    let _ = read_us_varchar(buf, pos)?;
                }
                if type_id == 0x63 {
                    (SqlType::NVarChar(None), WireColKind::TextPtr(true))
                } else {
                    (SqlType::VarChar(None), WireColKind::TextPtr(false))
                }
            }
            0x22 => {
                let _mlen = read_u32(buf, pos)?;
                let num_parts = read_u8(buf, pos)?;
                for _ in 0..num_parts {
                    let _ = read_us_varchar(buf, pos)?;
                }
                (SqlType::VarBinary(None), WireColKind::TextPtr(false))
            }
            0xF1 => {
                let schema_present = read_u8(buf, pos)?;
                if schema_present != 0 {
                    let _ = read_b_varchar(buf, pos)?;
                    let _ = read_b_varchar(buf, pos)?;
                    let _ = read_us_varchar(buf, pos)?;
                }
                (SqlType::Xml, WireColKind::Plp)
            }
            0xF0 => {
                // CLR UDT (e.g., hierarchyid / geometry / geography)
                let _max_byte_size = read_u16(buf, pos)?;
                let _db = read_b_varchar(buf, pos)?;
                let _schema = read_b_varchar(buf, pos)?;
                let _type_name = read_b_varchar(buf, pos)?;
                let _asm_name = read_us_varchar(buf, pos)?;
                (SqlType::VarBinary(None), WireColKind::Plp)
            }
            0x62 => {
                let _mlen = read_u32(buf, pos)?;
                (SqlType::NVarChar(None), WireColKind::Plp)
            }
            other => {
                return Err(SqlError::internal(format!(
                    "Unsupported column wire type 0x{other:02X} in TDS result"
                )));
            }
        };
        let col_name = read_b_varchar(buf, pos)?;
        cols.push(WireCol {
            meta: ColumnMeta::new(col_name, sql_type, nullable, is_identity),
            type_id,
            kind,
            scale: scale_val,
        });
    }
    Ok(cols)
}

fn read_col_value(buf: &[u8], pos: &mut usize, wc: &WireCol) -> Result<SqlValue, SqlError> {
    if wc.type_id == 0x62 {
        // SSVARIANT: 4B total len (0 = NULL), else 1B base_type, 1B prop_bytes, props, payload
        let total = read_u32(buf, pos)? as usize;
        if total == 0 {
            return Ok(SqlValue::Null);
        }
        let payload = read_slice(buf, pos, total)?;
        if payload.len() < 2 {
            return Ok(SqlValue::Null);
        }
        let base_type = payload[0];
        let prop_len = payload[1] as usize;
        let data = &payload[2 + prop_len.min(payload.len() - 2)..];
        let ty = match base_type {
            0x30 => SqlType::TinyInt,
            0x32 => SqlType::Bit,
            0x34 => SqlType::SmallInt,
            0x38 => SqlType::Int,
            0x7F => SqlType::BigInt,
            0x3B => SqlType::Real,
            0x3E => SqlType::Float,
            0x24 => SqlType::UniqueIdentifier,
            0x28 => SqlType::Date,
            0xE7 | 0xEF => SqlType::NVarChar(None),
            0xA7 | 0xAF => SqlType::VarChar(None),
            0xA5 | 0xAD => SqlType::VarBinary(None),
            _ => SqlType::VarBinary(None),
        };
        return decode_typed_bytes(&ty, base_type, 7, data);
    }

    let raw: Option<&[u8]> = match wc.kind {
        WireColKind::Fixed(n) => Some(read_slice(buf, pos, n as usize)?),
        WireColKind::Var1Byte => {
            let len = read_u8(buf, pos)? as usize;
            if len == 0 {
                None
            } else {
                Some(read_slice(buf, pos, len)?)
            }
        }
        WireColKind::Var2Byte => {
            let len = read_u16(buf, pos)?;
            if len == 0xFFFF {
                None
            } else {
                Some(read_slice(buf, pos, len as usize)?)
            }
        }
        WireColKind::TextPtr(is_unicode) => {
            let ptr_len = read_u8(buf, pos)? as usize;
            if ptr_len == 0 {
                None
            } else {
                let _ = read_slice(buf, pos, ptr_len)?;
                let _ts = read_slice(buf, pos, 8)?;
                let data_len = read_u32(buf, pos)? as usize;
                let slice = read_slice(buf, pos, data_len)?;
                if is_unicode {
                    return Ok(SqlValue::String(decode_utf16le(slice)));
                }
                return decode_typed_bytes(&wc.meta.sql_type, wc.type_id, wc.scale, slice);
            }
        }
        WireColKind::Plp => {
            let total = read_u64(buf, pos)?;
            if total == 0xFFFF_FFFF_FFFF_FFFF {
                return Ok(SqlValue::Null);
            }
            let mut acc = Vec::new();
            loop {
                let chunk_len = read_u32(buf, pos)? as usize;
                if chunk_len == 0 {
                    break;
                }
                let slice = read_slice(buf, pos, chunk_len)?;
                acc.extend_from_slice(slice);
            }
            return decode_typed_bytes(&wc.meta.sql_type, wc.type_id, wc.scale, &acc);
        }
    };
    match raw {
        None => Ok(SqlValue::Null),
        Some(bytes) => decode_typed_bytes(&wc.meta.sql_type, wc.type_id, wc.scale, bytes),
    }
}

fn decode_varchar_bytes(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    // Windows-1252 / Latin-1 single-byte fallback when non-UTF8
    bytes
        .iter()
        .map(|&b| cp1252_byte_to_char(b))
        .collect()
}

fn cp1252_byte_to_char(b: u8) -> char {
    match b {
        0x80 => '€',
        0x82 => '‚',
        0x83 => 'ƒ',
        0x84 => '„',
        0x85 => '…',
        0x86 => '†',
        0x87 => '‡',
        0x88 => 'ˆ',
        0x89 => '‰',
        0x8A => 'Š',
        0x8B => '‹',
        0x8C => 'Œ',
        0x8E => 'Ž',
        0x91 => '‘',
        0x92 => '’',
        0x93 => '“',
        0x94 => '”',
        0x95 => '•',
        0x96 => '–',
        0x97 => '—',
        0x98 => '˜',
        0x99 => '™',
        0x9A => 'š',
        0x9B => '›',
        0x9C => 'œ',
        0x9E => 'ž',
        0x9F => 'Ÿ',
        other => other as char,
    }
}

fn time_ticks_to_100ns(bytes: &[u8], scale: u8) -> u64 {
    let mut tbuf = [0u8; 8];
    let clen = bytes.len().min(5);
    tbuf[..clen].copy_from_slice(&bytes[..clen]);
    let raw = u64::from_le_bytes(tbuf);
    let mul = 10_u64.pow(7_u32.saturating_sub(scale.min(7) as u32));
    raw.saturating_mul(mul)
}

fn decode_typed_bytes(
    ty: &SqlType,
    type_id: u8,
    scale: u8,
    bytes: &[u8],
) -> Result<SqlValue, SqlError> {
    if matches!(type_id, 0x3C | 0x7A | 0x6E) {
        // MONEY (8B) / SMALLMONEY (4B)
        let unscaled: i128 = if bytes.len() >= 8 {
            let hi = i32::from_le_bytes(bytes[..4].try_into().unwrap_or([0; 4])) as i64;
            let lo = u32::from_le_bytes(bytes[4..8].try_into().unwrap_or([0; 4])) as i64;
            ((hi << 32) | lo) as i128
        } else {
            i32::from_le_bytes(bytes[..4].try_into().unwrap_or([0; 4])) as i128
        };
        return Ok(SqlValue::Decimal(SqlDecimal::new(unscaled, 4)?));
    }

    if matches!(type_id, 0x3D | 0x3A | 0x6F) {
        let base_1900 = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
        if bytes.len() >= 8 {
            // DATETIME: 4B signed days since 1900-01-01 + 4B 1/300s ticks
            let days = i32::from_le_bytes(bytes[..4].try_into().unwrap_or([0; 4])) as i64;
            let ticks300 = u32::from_le_bytes(bytes[4..8].try_into().unwrap_or([0; 4])) as u64;
            let d = base_1900 + chrono::Duration::days(days);
            let total_ms = (ticks300 * 1000 + 150) / 300;
            let secs = ((total_ms / 1000) as u32).min(86399);
            let nanos = ((total_ms % 1000) * 1_000_000) as u32;
            let t = NaiveTime::from_num_seconds_from_midnight_opt(secs, nanos)
                .unwrap_or_else(|| NaiveTime::from_hms_opt(0, 0, 0).unwrap());
            return Ok(SqlValue::DateTime2(d.and_time(t)));
        } else {
            // SMALLDATETIME: 2B u16 days since 1900-01-01 + 2B u16 minutes
            let days = u16::from_le_bytes([bytes[0], bytes.get(1).copied().unwrap_or(0)]) as i64;
            let mins = u16::from_le_bytes([bytes.get(2).copied().unwrap_or(0), bytes.get(3).copied().unwrap_or(0)]) as u32;
            let d = base_1900 + chrono::Duration::days(days);
            let t = NaiveTime::from_num_seconds_from_midnight_opt(mins.saturating_mul(60).min(86399), 0)
                .unwrap_or_else(|| NaiveTime::from_hms_opt(0, 0, 0).unwrap());
            return Ok(SqlValue::DateTime2(d.and_time(t)));
        }
    }

    match ty {
        SqlType::Bit => Ok(SqlValue::Bit(bytes.first().copied().unwrap_or(0) != 0)),
        SqlType::TinyInt => Ok(SqlValue::TinyInt(bytes.first().copied().unwrap_or(0))),
        SqlType::SmallInt => {
            let v = if bytes.len() >= 2 {
                i16::from_le_bytes([bytes[0], bytes[1]])
            } else {
                bytes.first().copied().unwrap_or(0) as i16
            };
            Ok(SqlValue::SmallInt(v))
        }
        SqlType::Int => {
            let v = match bytes.len() {
                1 => bytes[0] as i8 as i32,
                2 => i16::from_le_bytes([bytes[0], bytes[1]]) as i32,
                _ => i32::from_le_bytes(bytes[..4].try_into().unwrap_or([0; 4])),
            };
            Ok(SqlValue::Int(v))
        }
        SqlType::BigInt => {
            let v = match bytes.len() {
                1 => bytes[0] as i8 as i64,
                2 => i16::from_le_bytes([bytes[0], bytes[1]]) as i64,
                4 => i32::from_le_bytes(bytes[..4].try_into().unwrap_or([0; 4])) as i64,
                _ => i64::from_le_bytes(bytes[..8].try_into().unwrap_or([0; 8])),
            };
            Ok(SqlValue::BigInt(v))
        }
        SqlType::Real => {
            let v = f32::from_le_bytes(bytes[..4].try_into().unwrap_or([0; 4]));
            Ok(SqlValue::Real(v))
        }
        SqlType::Float => {
            let v = if bytes.len() == 4 {
                f32::from_le_bytes(bytes[..4].try_into().unwrap_or([0; 4])) as f64
            } else {
                f64::from_le_bytes(bytes[..8].try_into().unwrap_or([0; 8]))
            };
            Ok(SqlValue::Float(v))
        }
        SqlType::Decimal { scale: dscale, .. } => {
            let sign = bytes.first().copied().unwrap_or(1);
            let mut mag = [0u8; 16];
            let copy_len = bytes.len().saturating_sub(1).min(16);
            mag[..copy_len].copy_from_slice(&bytes[1..1 + copy_len]);
            let mut v = i128::from_le_bytes(mag);
            if sign == 0 {
                v = -v;
            }
            Ok(SqlValue::Decimal(SqlDecimal::new(v, *dscale)?))
        }
        SqlType::UniqueIdentifier => {
            let mut arr = [0u8; 16];
            if bytes.len() >= 16 {
                arr.copy_from_slice(&bytes[..16]);
            }
            Ok(SqlValue::Guid(uuid::Uuid::from_bytes_le(arr).into_bytes()))
        }
        SqlType::NVarChar(_) | SqlType::NChar(_) | SqlType::Xml => Ok(SqlValue::String(decode_utf16le(bytes))),
        SqlType::VarChar(_) | SqlType::Char(_) => {
            if matches!(type_id, 0xE7 | 0xEF | 0x63) {
                Ok(SqlValue::String(decode_utf16le(bytes)))
            } else {
                Ok(SqlValue::String(decode_varchar_bytes(bytes)))
            }
        }
        SqlType::VarBinary(_) | SqlType::Binary(_) => Ok(SqlValue::Binary(bytes.to_vec())),
        SqlType::Date => {
            let days = u32::from_le_bytes([
                bytes.first().copied().unwrap_or(0),
                bytes.get(1).copied().unwrap_or(0),
                bytes.get(2).copied().unwrap_or(0),
                0,
            ]);
            let base = NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
            let d = base + chrono::Duration::days(days as i64);
            Ok(SqlValue::Date(d))
        }
        SqlType::Time(_) => {
            let ticks = time_ticks_to_100ns(bytes, scale);
            let secs = (ticks / 10_000_000) as u32;
            let nanos = ((ticks % 10_000_000) * 100) as u32;
            let t = NaiveTime::from_num_seconds_from_midnight_opt(secs, nanos)
                .unwrap_or_else(|| NaiveTime::from_hms_opt(0, 0, 0).unwrap());
            let d = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
            Ok(SqlValue::DateTime2(d.and_time(t)))
        }
        SqlType::DateTime2(_) => {
            let tlen = bytes.len().saturating_sub(3);
            let ticks = time_ticks_to_100ns(&bytes[..tlen], scale);
            let d_off = tlen;
            let days = if bytes.len() >= d_off + 3 {
                u32::from_le_bytes([bytes[d_off], bytes[d_off + 1], bytes[d_off + 2], 0])
            } else {
                0
            };
            let base = NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
            let d = base + chrono::Duration::days(days as i64);
            let secs = (ticks / 10_000_000) as u32;
            let nanos = ((ticks % 10_000_000) * 100) as u32;
            let t = NaiveTime::from_num_seconds_from_midnight_opt(secs, nanos)
                .unwrap_or_else(|| NaiveTime::from_hms_opt(0, 0, 0).unwrap());
            Ok(SqlValue::DateTime2(d.and_time(t)))
        }
        SqlType::DateTimeOffset(_) => {
            let tlen = bytes.len().saturating_sub(5);
            let ticks = time_ticks_to_100ns(&bytes[..tlen], scale);
            let d_off = tlen;
            let days = if bytes.len() >= d_off + 3 {
                u32::from_le_bytes([bytes[d_off], bytes[d_off + 1], bytes[d_off + 2], 0])
            } else {
                0
            };
            let off_i = d_off + 3;
            let off = if bytes.len() >= off_i + 2 {
                i16::from_le_bytes([bytes[off_i], bytes[off_i + 1]])
            } else {
                0
            };
            let base = NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
            let d = base + chrono::Duration::days(days as i64);
            let secs = (ticks / 10_000_000) as u32;
            let nanos = ((ticks % 10_000_000) * 100) as u32;
            let t = NaiveTime::from_num_seconds_from_midnight_opt(secs, nanos)
                .unwrap_or_else(|| NaiveTime::from_hms_opt(0, 0, 0).unwrap());
            Ok(SqlValue::DateTimeOffset {
                dt: d.and_time(t),
                offset_minutes: off,
            })
        }
        _ => Ok(SqlValue::String(decode_utf16le(bytes))),
    }
}

fn read_error_token(buf: &[u8], pos: &mut usize) -> Result<SqlError, SqlError> {
    let tok_len = read_u16(buf, pos)? as usize;
    let body = read_slice(buf, pos, tok_len)?;
    let mut bpos = 0usize;
    let err_num = read_u32(body, &mut bpos)? as i32;
    let state = read_u8(body, &mut bpos)?;
    let severity = read_u8(body, &mut bpos)?;
    let msg = read_us_varchar(body, &mut bpos)?;
    Ok(SqlError::new(err_num, severity, state, msg))
}

use crate::rpc::{read_slice, read_u16, read_u32, read_u64, read_u8};

fn read_b_varchar(buf: &[u8], pos: &mut usize) -> Result<String, SqlError> {
    let cch = read_u8(buf, pos)? as usize;
    let bytes = read_slice(buf, pos, cch * 2)?;
    Ok(decode_utf16le(bytes))
}

fn read_us_varchar(buf: &[u8], pos: &mut usize) -> Result<String, SqlError> {
    let cch = read_u16(buf, pos)? as usize;
    let bytes = read_slice(buf, pos, cch * 2)?;
    Ok(decode_utf16le(bytes))
}
