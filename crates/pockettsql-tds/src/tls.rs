use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use rcgen::generate_simple_self_signed;
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use crate::packet::{PacketHeader, PacketType};

#[allow(deprecated)]
pub fn generate_self_signed_tls_config() -> Result<Arc<ServerConfig>, io::Error> {
    let subject_alt_names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    let certified = generate_simple_self_signed(subject_alt_names)
        .map_err(|e| io::Error::other(format!("rcgen failed: {e}")))?;

    let cert_der = CertificateDer::from(certified.cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        certified.key_pair.serialize_der(),
    ));

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(format!("rustls versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .map_err(|e| io::Error::other(format!("rustls cert: {e}")))?;

    Ok(Arc::new(config))
}

#[allow(deprecated)]
pub fn load_tls_config_from_pem(cert_pem: &str, key_pem: &str) -> Result<Arc<ServerConfig>, io::Error> {
    let certs: Vec<CertificateDer<'static>> = extract_pem_ders(cert_pem)
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    if certs.is_empty() {
        return Err(io::Error::other("No certificate found in PEM file"));
    }
    let kp = rcgen::KeyPair::from_pem(key_pem)
        .map_err(|e| io::Error::other(format!("Invalid private key PEM: {e}")))?;
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(kp.serialize_der()));

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(format!("rustls versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key_der)
        .map_err(|e| io::Error::other(format!("rustls cert: {e}")))?;
    Ok(Arc::new(config))
}

fn extract_pem_ders(pem: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut in_block = false;
    let mut b64 = String::new();
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("-----BEGIN ") {
            in_block = true;
            b64.clear();
        } else if trimmed.starts_with("-----END ") {
            if in_block
                && !b64.is_empty()
                && let Ok(der) = decode_b64(&b64)
            {
                out.push(der);
            }
            in_block = false;
            b64.clear();
        } else if in_block {
            b64.push_str(trimmed);
        }
    }
    out
}

fn decode_b64(input: &str) -> Result<Vec<u8>, ()> {
    let mut buf = Vec::with_capacity(input.len() * 3 / 4);
    let mut val = 0u32;
    let mut bits = -8i32;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let d = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(()),
        } as u32;
        val = (val << 6) | d;
        bits += 6;
        if bits >= 0 {
            buf.push(((val >> bits) & 0xFF) as u8);
            bits -= 8;
        }
    }
    Ok(buf)
}

#[derive(Debug)]
enum ReadPhase {
    Header { buf: [u8; 8], filled: usize },
    Payload { remaining: usize },
    Passthrough { buf: [u8; 8], pos: usize, len: usize },
}

/// Adapts an underlying `TcpStream` so that during the TLS handshake, incoming and outgoing
/// TLS records are framed inside MS-TDS `PRELOGIN` (`0x12`) packets. Once `finish_handshake()`
/// is called after `TlsAcceptor::accept`, bytes pass directly without TDS headers.
pub struct TdsTlsHandshakeIo<S> {
    inner: S,
    handshaking: bool,
    read_phase: ReadPhase,
    write_buf: Vec<u8>,
    write_pos: usize,
    pending_consume: usize,
}

impl<S> TdsTlsHandshakeIo<S> {
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            handshaking: true,
            read_phase: ReadPhase::Header {
                buf: [0u8; 8],
                filled: 0,
            },
            write_buf: Vec::new(),
            write_pos: 0,
            pending_consume: 0,
        }
    }

    pub fn finish_handshake(&mut self) {
        self.handshaking = false;
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for TdsTlsHandshakeIo<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.handshaking {
            if let ReadPhase::Passthrough {
                buf: pre,
                pos,
                len,
            } = &mut this.read_phase
                && *pos < *len
            {
                let take = (*len - *pos).min(buf.remaining());
                buf.put_slice(&pre[*pos..*pos + take]);
                *pos += take;
                return Poll::Ready(Ok(()));
            }
            return Pin::new(&mut this.inner).poll_read(cx, buf);
        }

        loop {
            let mut switch_passthrough: Option<([u8; 8], usize)> = None;
            let mut switch_payload: Option<usize> = None;
            let mut switch_header = false;
            match &mut this.read_phase {
                ReadPhase::Passthrough {
                    buf: pre,
                    pos,
                    len,
                } => {
                    if *pos < *len {
                        let take = (*len - *pos).min(buf.remaining());
                        buf.put_slice(&pre[*pos..*pos + take]);
                        *pos += take;
                        return Poll::Ready(Ok(()));
                    }
                    return Pin::new(&mut this.inner).poll_read(cx, buf);
                }
                ReadPhase::Header {
                    buf: hdr_buf,
                    filled,
                } => {
                    while *filled < 8 {
                        let mut tmp = ReadBuf::new(&mut hdr_buf[*filled..]);
                        ready!(Pin::new(&mut this.inner).poll_read(cx, &mut tmp))?;
                        let n = tmp.filled().len();
                        if n == 0 {
                            if *filled == 0 {
                                return Poll::Ready(Ok(()));
                            }
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "Truncated TDS TLS header",
                            )));
                        }
                        *filled += n;
                        if hdr_buf[0] != PacketType::PreLogin as u8 {
                            switch_passthrough = Some((*hdr_buf, *filled));
                            break;
                        }
                    }
                    if switch_passthrough.is_none() {
                        let hdr = PacketHeader::from_bytes(hdr_buf)?;
                        let body_len = (hdr.length as usize).saturating_sub(PacketHeader::SIZE);
                        if body_len == 0 {
                            *filled = 0;
                            continue;
                        }
                        switch_payload = Some(body_len);
                    }
                }
                ReadPhase::Payload { remaining } => {
                    let max_take = buf.remaining().min(*remaining);
                    if max_take == 0 {
                        return Poll::Ready(Ok(()));
                    }
                    let before = buf.filled().len();
                    let mut sub = buf.take(max_take);
                    ready!(Pin::new(&mut this.inner).poll_read(cx, &mut sub))?;
                    let read_n = sub.filled().len();
                    if read_n == 0 {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "Truncated TDS TLS payload",
                        )));
                    }
                    unsafe {
                        buf.assume_init(before + read_n);
                    }
                    buf.set_filled(before + read_n);
                    *remaining -= read_n;
                    if *remaining == 0 {
                        switch_header = true;
                    } else {
                        return Poll::Ready(Ok(()));
                    }
                }
            }
            if let Some((pre, len)) = switch_passthrough {
                this.handshaking = false;
                this.read_phase = ReadPhase::Passthrough {
                    buf: pre,
                    pos: 0,
                    len,
                };
                continue;
            }
            if let Some(body_len) = switch_payload {
                this.read_phase = ReadPhase::Payload {
                    remaining: body_len,
                };
                continue;
            }
            if switch_header {
                this.read_phase = ReadPhase::Header {
                    buf: [0u8; 8],
                    filled: 0,
                };
                return Poll::Ready(Ok(()));
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for TdsTlsHandshakeIo<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if !this.handshaking {
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        }

        if !buf.is_empty() {
            this.write_buf.extend_from_slice(buf);
            return Poll::Ready(Ok(buf.len()));
        }
        Poll::Ready(Ok(0))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.handshaking {
            return Pin::new(&mut this.inner).poll_flush(cx);
        }
        if !this.write_buf.is_empty() && this.pending_consume == 0 {
            let raw = std::mem::take(&mut this.write_buf);
            let max_chunk = 4088;
            let chunks: Vec<&[u8]> = raw.chunks(max_chunk).collect();
            let total = chunks.len();
            let mut framed = Vec::with_capacity(raw.len() + total * 8);
            for (i, chunk) in chunks.into_iter().enumerate() {
                let is_last = i + 1 == total;
                let hdr = PacketHeader {
                    packet_type: PacketType::PreLogin,
                    status: if is_last { 0x01 } else { 0x00 },
                    length: (PacketHeader::SIZE + chunk.len()) as u16,
                    spid: 0,
                    packet_id: ((i % 255) + 1) as u8,
                    window: 0,
                };
                framed.extend_from_slice(&hdr.to_bytes());
                framed.extend_from_slice(chunk);
            }
            this.write_buf = framed;
            this.write_pos = 0;
            this.pending_consume = 1;
        }

        while this.write_pos < this.write_buf.len() {
            let n = ready!(
                Pin::new(&mut this.inner).poll_write(cx, &this.write_buf[this.write_pos..])
            )?;
            if n == 0 {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "Zero write during flush",
                )));
            }
            this.write_pos += n;
        }
        this.write_buf.clear();
        this.write_pos = 0;
        this.pending_consume = 0;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

pub enum TdsStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TdsTlsHandshakeIo<TcpStream>>>),
    DirectTls(Box<TlsStream<TcpStream>>),
}

impl TdsStream {
    pub async fn accept_tds_tls(
        stream: TcpStream,
        tls_config: Arc<ServerConfig>,
    ) -> io::Result<Self> {
        let acceptor = TlsAcceptor::from(tls_config);
        let io = TdsTlsHandshakeIo::new(stream);
        let mut tls_stream = acceptor.accept(io).await?;
        tls_stream.get_mut().0.finish_handshake();
        Ok(Self::Tls(Box::new(tls_stream)))
    }

    pub async fn accept_direct_tls(
        stream: TcpStream,
        tls_config: Arc<ServerConfig>,
    ) -> io::Result<Self> {
        let acceptor = TlsAcceptor::from(tls_config);
        let tls_stream = acceptor.accept(stream).await?;
        Ok(Self::DirectTls(Box::new(tls_stream)))
    }
}

impl AsyncRead for TdsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TdsStream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            TdsStream::Tls(s) => Pin::new(s).poll_read(cx, buf),
            TdsStream::DirectTls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TdsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            TdsStream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            TdsStream::Tls(s) => Pin::new(s).poll_write(cx, buf),
            TdsStream::DirectTls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TdsStream::Plain(s) => Pin::new(s).poll_flush(cx),
            TdsStream::Tls(s) => Pin::new(s).poll_flush(cx),
            TdsStream::DirectTls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TdsStream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            TdsStream::Tls(s) => Pin::new(s).poll_shutdown(cx),
            TdsStream::DirectTls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}
