use std::collections::HashMap;
use std::sync::Arc;

use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use pockettsql_types::SqlError;
use parking_lot::RwLock;
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

#[derive(Clone, Default)]
pub struct JwksCache {
    keys: Arc<RwLock<HashMap<String, DecodingKey>>>,
}

impl std::fmt::Debug for JwksCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JwksCache")
            .field("cached_kids", &self.keys.read().len())
            .finish()
    }
}

impl JwksCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        self.keys.write().clear();
    }

    pub async fn resolve_rsa_key(
        &self,
        jwks_url: &str,
        kid: Option<&str>,
    ) -> Result<DecodingKey, String> {
        let lookup_key = kid.unwrap_or("__default__");
        if let Some(k) = self.keys.read().get(lookup_key).cloned() {
            return Ok(k);
        }
        if kid.is_none()
            && let Some(k) = self.keys.read().values().next().cloned()
        {
            return Ok(k);
        }

        let fetched = fetch_jwks_keys(jwks_url).await?;
        let mut map = HashMap::new();
        for jwk in fetched {
            if !jwk.kty.eq_ignore_ascii_case("RSA") {
                continue;
            }
            if let (Some(n), Some(e)) = (jwk.n.as_deref(), jwk.e.as_deref())
                && let Ok(dk) = DecodingKey::from_rsa_components(n, e)
            {
                if let Some(id) = jwk.kid {
                    map.insert(id, dk);
                } else {
                    map.insert("__default__".to_string(), dk);
                }
            }
        }
        let found = map
            .get(lookup_key)
            .cloned()
            .or_else(|| {
                if kid.is_none() {
                    map.values().next().cloned()
                } else {
                    None
                }
            });
        *self.keys.write() = map;
        found.ok_or_else(|| match kid {
            Some(k) => format!("JWKS key with kid '{k}' not found at {jwks_url}"),
            None => format!("No usable RSA keys found in JWKS at {jwks_url}"),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct FedAuthConfig {
    pub issuer: Option<String>,
    pub audience: Option<String>,
    pub hs256_secret: Option<String>,
    pub rsa_pub_pem: Option<String>,
    pub jwks_url: Option<String>,
    pub spn: Option<String>,
    pub sts_url: Option<String>,
    pub jwks_cache: JwksCache,
}

#[derive(Debug, Deserialize)]
struct FedAuthClaims {
    sub: Option<String>,
    upn: Option<String>,
    preferred_username: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JwksDoc {
    #[serde(default)]
    keys: Vec<JwkEntry>,
}

#[derive(Debug, Deserialize)]
struct JwkEntry {
    #[serde(default)]
    kty: String,
    kid: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

pub async fn validate_fedauth_jwt_async(
    token: &str,
    cfg_opt: Option<&FedAuthConfig>,
    req_user: &str,
) -> Result<String, SqlError> {
    let fail = |reason: &str| {
        SqlError::new(
            18456,
            14,
            1,
            format!("Login failed for user '{req_user}'. Federated authentication error: {reason}"),
        )
    };
    let Some(cfg) = cfg_opt else {
        return Err(fail("FEDAUTH is not configured on this server."));
    };
    let header = decode_header(token).map_err(|_| fail("Malformed JWT header."))?;
    let key = match header.alg {
        Algorithm::HS256 => {
            let sec = cfg
                .hs256_secret
                .as_deref()
                .ok_or_else(|| fail("HS256 secret is not configured."))?;
            DecodingKey::from_secret(sec.as_bytes())
        }
        Algorithm::RS256 => {
            if let Some(jwks_url) = cfg.jwks_url.as_deref().filter(|s| !s.is_empty()) {
                cfg.jwks_cache
                    .resolve_rsa_key(jwks_url, header.kid.as_deref())
                    .await
                    .map_err(|e| fail(&e))?
            } else {
                let pem = cfg
                    .rsa_pub_pem
                    .as_deref()
                    .ok_or_else(|| fail("RS256 public key PEM or JWKS URL is not configured."))?;
                DecodingKey::from_rsa_pem(pem.as_bytes())
                    .map_err(|_| fail("Invalid configured RSA public key."))?
            }
        }
        _ => return Err(fail("Unsupported JWT signing algorithm.")),
    };
    let mut val = Validation::new(header.alg);
    val.leeway = 5;
    val.validate_exp = true;
    val.required_spec_claims.insert("exp".into());
    if let Some(iss) = cfg.issuer.as_deref().filter(|s| !s.is_empty()) {
        val.set_issuer(&[iss]);
    }
    if let Some(aud) = cfg.audience.as_deref().filter(|s| !s.is_empty()) {
        val.set_audience(&[aud]);
    } else {
        val.validate_aud = false;
    }
    let decoded = decode::<FedAuthClaims>(token, &key, &val)
        .map_err(|e| fail(&format!("Invalid or expired token ({e}).")))?;
    let user = decoded
        .claims
        .upn
        .or(decoded.claims.preferred_username)
        .or(decoded.claims.sub)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "fedauth_user".into());
    Ok(user)
}

#[allow(deprecated)]
async fn fetch_jwks_keys(url: &str) -> Result<Vec<JwkEntry>, String> {
    let (is_https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("Unsupported JWKS URL scheme: {url}"));
    };

    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let default_port: u16 = if is_https { 443 } else { 80 };
    let (host, port) = if let Some(colon) = host_port.rfind(':') {
        let p = host_port[colon + 1..].parse::<u16>().unwrap_or(default_port);
        (&host_port[..colon], p)
    } else {
        (host_port, default_port)
    };

    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    let tcp = TcpStream::connect((host, port))
        .await
        .map_err(|e| format!("JWKS connect to {host}:{port} failed: {e}"))?;

    let mut raw = Vec::new();
    if is_https {
        let mut root_store = rustls::RootCertStore::empty();
        for cert_path in [
            std::env::var("SSL_CERT_FILE").ok().as_deref(),
            Some("/etc/ssl/cert.pem"),
            Some("/etc/ssl/certs/ca-certificates.crt"),
            Some("/etc/pki/tls/certs/ca-bundle.crt"),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(pem) = std::fs::read_to_string(cert_path) {
                for der in extract_pem_cert_ders(&pem) {
                    let _ = root_store.add(rustls::pki_types::CertificateDer::from(der));
                }
            }
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("JWKS TLS config failed: {e}"))?
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(cfg));
        let sni = ServerName::try_from(host.to_string())
            .map_err(|_| format!("Invalid JWKS TLS host name: {host}"))?;
        let mut tls = connector
            .connect(sni, tcp)
            .await
            .map_err(|e| format!("JWKS TLS handshake failed: {e}"))?;
        tls.write_all(req.as_bytes())
            .await
            .map_err(|e| format!("JWKS TLS write failed: {e}"))?;
        tls.flush().await.ok();
        tls.read_to_end(&mut raw)
            .await
            .map_err(|e| format!("JWKS TLS read failed: {e}"))?;
    } else {
        let mut tcp = tcp;
        tcp.write_all(req.as_bytes())
            .await
            .map_err(|e| format!("JWKS HTTP write failed: {e}"))?;
        tcp.flush().await.ok();
        tcp.read_to_end(&mut raw)
            .await
            .map_err(|e| format!("JWKS HTTP read failed: {e}"))?;
    }

    let resp_str = String::from_utf8_lossy(&raw);
    let Some(split_idx) = resp_str.find("\r\n\r\n") else {
        return Err("Invalid HTTP response from JWKS endpoint".into());
    };
    let head = &resp_str[..split_idx];
    let body_raw = &raw[split_idx + 4..];
    let status_line = head.lines().next().unwrap_or("");
    if !status_line.contains(" 200 ") {
        return Err(format!("JWKS HTTP error response: {status_line}"));
    }
    let body_bytes = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        decode_http_chunked(body_raw)
    } else {
        body_raw.to_vec()
    };
    let doc: JwksDoc = serde_json::from_slice(&body_bytes)
        .map_err(|e| format!("Failed parsing JWKS JSON: {e}"))?;
    Ok(doc.keys)
}

fn decode_http_chunked(mut src: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while !src.is_empty() {
        let Some(crlf) = src.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let len_line = std::str::from_utf8(&src[..crlf]).unwrap_or("").trim();
        let hex_part = len_line.split(';').next().unwrap_or("").trim();
        let Ok(sz) = usize::from_str_radix(hex_part, 16) else {
            break;
        };
        src = &src[crlf + 2..];
        if sz == 0 || sz > src.len() {
            break;
        }
        out.extend_from_slice(&src[..sz]);
        src = &src[sz..];
        if src.starts_with(b"\r\n") {
            src = &src[2..];
        }
    }
    out
}

fn extract_pem_cert_ders(pem: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut in_cert = false;
    let mut b64 = String::new();
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed == "-----BEGIN CERTIFICATE-----" {
            in_cert = true;
            b64.clear();
        } else if trimmed == "-----END CERTIFICATE-----" && in_cert {
            if let Ok(der) = base64_decode_std(&b64) {
                out.push(der);
            }
            in_cert = false;
            b64.clear();
        } else if in_cert {
            b64.push_str(trimmed);
        }
    }
    out
}

fn base64_decode_std(input: &str) -> Result<Vec<u8>, ()> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in input.bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(()),
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Ok(out)
}
