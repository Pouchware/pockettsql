use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use rcgen::generate_simple_self_signed;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::DigitallySignedStruct;
use rustls::SignatureScheme;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};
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
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(format!("rustls versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .map_err(|e| io::Error::other(format!("rustls cert: {e}")))?;
    // MS-TDS 7.4 switches out of PreLogin TLS framing immediately on Client Finished;
    // suppress post-handshake TLS 1.3 NewSessionTicket records that could be framed
    // in PreLogin while the client has already entered raw TLS passthrough.
    config.send_tls13_tickets = 0;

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
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(format!("rustls versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key_der)
        .map_err(|e| io::Error::other(format!("rustls cert: {e}")))?;
    config.send_tls13_tickets = 0;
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
        self.write_buf = Vec::new();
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

impl TdsStream {
    #[inline]
    pub fn is_plain(&self) -> bool {
        matches!(self, TdsStream::Plain(_))
    }

    #[inline]
    pub fn try_read_plain(&self, buf: &mut [u8]) -> Option<io::Result<usize>> {
        match self {
            TdsStream::Plain(s) => Some(s.try_read(buf)),
            _ => None,
        }
    }

    #[inline]
    pub async fn readable_plain(&self) -> io::Result<()> {
        match self {
            TdsStream::Plain(s) => s.readable().await,
            _ => Ok(()),
        }
    }

    #[inline]
    pub fn try_write_vectored_plain(&self, bufs: &[io::IoSlice<'_>]) -> Option<io::Result<usize>> {
        match self {
            TdsStream::Plain(s) => Some(s.try_write_vectored(bufs)),
            _ => None,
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

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            TdsStream::Plain(s) => Pin::new(s).poll_write_vectored(cx, bufs),
            TdsStream::Tls(s) => Pin::new(s).poll_write_vectored(cx, bufs),
            TdsStream::DirectTls(s) => Pin::new(s).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            TdsStream::Plain(s) => s.is_write_vectored(),
            TdsStream::Tls(s) => s.is_write_vectored(),
            TdsStream::DirectTls(s) => s.is_write_vectored(),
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

#[derive(Debug)]
struct TrustAllServerCertVerifier {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for TrustAllServerCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        match verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        ) {
            Ok(v) => Ok(v),
            Err(rustls::Error::InvalidCertificate(rustls::CertificateError::Other(_))) => {
                verify_x509_v1_signature(message, cert.as_ref(), dss)
            }
            Err(e) => Err(e),
        }
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        match verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        ) {
            Ok(v) => Ok(v),
            Err(rustls::Error::InvalidCertificate(rustls::CertificateError::Other(_))) => {
                verify_x509_v1_signature(message, cert.as_ref(), dss)
            }
            Err(e) => Err(e),
        }
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn verify_x509_v1_signature(
    message: &[u8],
    cert_der: &[u8],
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, rustls::Error> {
    let key_bytes = extract_x509_subject_public_key(cert_der)
        .ok_or(rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
    let alg: &'static dyn ring::signature::VerificationAlgorithm = match dss.scheme {
        SignatureScheme::RSA_PKCS1_SHA256 => &ring::signature::RSA_PKCS1_2048_8192_SHA256,
        SignatureScheme::RSA_PKCS1_SHA384 => &ring::signature::RSA_PKCS1_2048_8192_SHA384,
        SignatureScheme::RSA_PKCS1_SHA512 => &ring::signature::RSA_PKCS1_2048_8192_SHA512,
        SignatureScheme::RSA_PSS_SHA256 => &ring::signature::RSA_PSS_2048_8192_SHA256,
        SignatureScheme::RSA_PSS_SHA384 => &ring::signature::RSA_PSS_2048_8192_SHA384,
        SignatureScheme::RSA_PSS_SHA512 => &ring::signature::RSA_PSS_2048_8192_SHA512,
        SignatureScheme::ECDSA_NISTP256_SHA256 => &ring::signature::ECDSA_P256_SHA256_ASN1,
        SignatureScheme::ECDSA_NISTP384_SHA384 => &ring::signature::ECDSA_P384_SHA384_ASN1,
        _ => {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::BadSignature,
            ))
        }
    };
    ring::signature::UnparsedPublicKey::new(alg, key_bytes)
        .verify(message, dss.signature())
        .map(|()| HandshakeSignatureValid::assertion())
        .map_err(|_| rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature))
}

fn read_der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let &tag = input.first()?;
    let &len_byte = input.get(1)?;
    let (len, hdr_len) = if (len_byte & 0x80) == 0 {
        (len_byte as usize, 2usize)
    } else {
        let count = (len_byte & 0x7F) as usize;
        if count == 0 || count > 4 || input.len() < 2 + count {
            return None;
        }
        let mut len = 0usize;
        for &b in &input[2..2 + count] {
            len = (len << 8) | (b as usize);
        }
        (len, 2 + count)
    };
    let end = hdr_len.checked_add(len)?;
    if input.len() < end {
        return None;
    }
    Some((tag, &input[hdr_len..end], &input[end..]))
}

fn extract_x509_subject_public_key(cert_der: &[u8]) -> Option<&[u8]> {
    let (tag, cert_body, _) = read_der_tlv(cert_der)?;
    if tag != 0x30 {
        return None;
    }
    let (tbs_tag, tbs_body, _) = read_der_tlv(cert_body)?;
    if tbs_tag != 0x30 {
        return None;
    }
    let (first_tag, _, mut cursor) = read_der_tlv(tbs_body)?;
    // X.509 v2/v3 starts with [0] EXPLICIT Version (0xA0); v1 omits it and starts with serialNumber.
    let skip_remaining = if first_tag == 0xA0 { 5 } else { 4 };
    for _ in 0..skip_remaining {
        let (_, _, next) = read_der_tlv(cursor)?;
        cursor = next;
    }
    let (spki_tag, spki_body, _) = read_der_tlv(cursor)?;
    if spki_tag != 0x30 {
        return None;
    }
    let (_, _, spki_rest) = read_der_tlv(spki_body)?;
    let (bs_tag, bs_body, _) = read_der_tlv(spki_rest)?;
    if bs_tag != 0x03 || bs_body.is_empty() {
        return None;
    }
    Some(&bs_body[1..])
}

#[allow(deprecated)]
pub fn build_client_tls_config(
    trust_server_certificate: bool,
    ca_pem: Option<&str>,
) -> io::Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    if trust_server_certificate {
        let cfg = ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| io::Error::other(format!("rustls client versions: {e}")))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(TrustAllServerCertVerifier { provider }))
            .with_no_client_auth();
        return Ok(Arc::new(cfg));
    }

    let roots = match ca_pem {
        Some(p) => {
            let mut store = RootCertStore::empty();
            for der in extract_pem_ders(p) {
                let _ = store.add(CertificateDer::from(der));
            }
            store
        }
        None => load_system_root_certs(),
    };
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(format!("rustls client versions: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

fn parse_client_server_name(host: &str) -> io::Result<ServerName<'static>> {
    let trimmed = host.trim().trim_matches(['[', ']']);
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        Ok(ServerName::IpAddress(ip.into()))
    } else {
        ServerName::try_from(trimmed.to_string())
            .map_err(|e| io::Error::other(format!("Invalid TLS server name '{trimmed}': {e}")))
    }
}

pub enum TdsClientStream {
    Plain(TcpStream),
    Tds74Tls(Box<tokio_rustls::client::TlsStream<TdsTlsHandshakeIo<TcpStream>>>),
    DirectTls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl TdsClientStream {
    pub async fn connect_tds74_tls(
        stream: TcpStream,
        host: &str,
        trust_server_certificate: bool,
        ca_pem: Option<&str>,
    ) -> io::Result<Self> {
        let cfg = build_client_tls_config(trust_server_certificate, ca_pem)?;
        let connector = TlsConnector::from(cfg);
        let sni = parse_client_server_name(host)?;
        let io = TdsTlsHandshakeIo::new(stream);
        let mut tls_stream = connector.connect(sni, io).await?;
        tls_stream.get_mut().0.finish_handshake();
        Ok(Self::Tds74Tls(Box::new(tls_stream)))
    }

    pub async fn connect_direct_tls(
        stream: TcpStream,
        host: &str,
        trust_server_certificate: bool,
        ca_pem: Option<&str>,
    ) -> io::Result<Self> {
        let cfg = build_client_tls_config(trust_server_certificate, ca_pem)?;
        let connector = TlsConnector::from(cfg);
        let sni = parse_client_server_name(host)?;
        let tls_stream = connector.connect(sni, stream).await?;
        Ok(Self::DirectTls(Box::new(tls_stream)))
    }
}

impl AsyncRead for TdsClientStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TdsClientStream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            TdsClientStream::Tds74Tls(s) => Pin::new(s).poll_read(cx, buf),
            TdsClientStream::DirectTls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TdsClientStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            TdsClientStream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            TdsClientStream::Tds74Tls(s) => Pin::new(s).poll_write(cx, buf),
            TdsClientStream::DirectTls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            TdsClientStream::Plain(s) => Pin::new(s).poll_write_vectored(cx, bufs),
            TdsClientStream::Tds74Tls(s) => Pin::new(s).poll_write_vectored(cx, bufs),
            TdsClientStream::DirectTls(s) => Pin::new(s).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            TdsClientStream::Plain(s) => s.is_write_vectored(),
            TdsClientStream::Tds74Tls(s) => s.is_write_vectored(),
            TdsClientStream::DirectTls(s) => s.is_write_vectored(),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TdsClientStream::Plain(s) => Pin::new(s).poll_flush(cx),
            TdsClientStream::Tds74Tls(s) => Pin::new(s).poll_flush(cx),
            TdsClientStream::DirectTls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TdsClientStream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            TdsClientStream::Tds74Tls(s) => Pin::new(s).poll_shutdown(cx),
            TdsClientStream::DirectTls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

pub(crate) fn load_system_root_certs() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = roots.add(cert);
    }
    if let Ok(ssl_cert_file) = std::env::var("SSL_CERT_FILE")
        && let Ok(pem) = std::fs::read_to_string(ssl_cert_file)
    {
        for der in extract_pem_ders(&pem) {
            let _ = roots.add(CertificateDer::from(der));
        }
    }
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_root_certs_loads_non_empty_store() {
        let store = load_system_root_certs();
        assert!(!store.is_empty());
    }
}
