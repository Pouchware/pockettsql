#[derive(Debug, Clone)]
pub struct Login7Request {
    pub packet_size: usize,
    pub username: String,
    pub password: String,
    pub database: String,
    pub host_name: String,
    pub app_name: String,
    /// The client listed at least one feature. Some clients (tedious 6) set the
    /// extension flag with an empty list and reject any FEATUREEXTACK in reply.
    pub feature_ext: bool,
    pub column_encryption: bool,
    pub fedauth_token: Option<String>,
    pub fedauth_two_step: bool,
}

pub fn parse_login7(payload: &[u8]) -> std::io::Result<Login7Request> {
    if payload.len() < 72 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "LOGIN7 packet too short",
        ));
    }

    let raw_pkt_size = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]) as usize;
    let packet_size = if (512..=32767).contains(&raw_pkt_size) {
        raw_pkt_size
    } else {
        4096
    };
    let has_extension = (payload[27] & 0x10) != 0;

    let username = read_utf16_pair(payload, 40);
    let password = read_obf_password_pair(payload, 44);
    let host_name = read_utf16_pair(payload, 36);
    let app_name = read_utf16_pair(payload, 48);
    let database = read_utf16_pair(payload, 68);

    let (feature_ext, column_encryption, fedauth_token, fedauth_two_step) =
        if has_extension && payload.len() >= 90 {
            parse_feature_ext(payload)
        } else {
            (false, false, None, false)
        };

    Ok(Login7Request {
        packet_size,
        username,
        password,
        database,
        host_name,
        app_name,
        feature_ext,
        column_encryption,
        fedauth_token,
        fedauth_two_step,
    })
}

fn parse_feature_ext(payload: &[u8]) -> (bool, bool, Option<String>, bool) {
    // MS-TDS 2.2.6.4 LOGIN7 puts ibExtension/cbExtension at bytes 56..60.
    // Keep fallback at 86..90 for legacy raw-byte test helpers.
    let read_ext_ptr = |off: usize| -> Option<usize> {
        if off + 4 > payload.len() {
            return None;
        }
        let ib = u16::from_le_bytes([payload[off], payload[off + 1]]) as usize;
        let cb = u16::from_le_bytes([payload[off + 2], payload[off + 3]]) as usize;
        if ib == 0 || cb == 0 || ib >= payload.len() {
            return None;
        }
        Some(if cb == 4 && ib + 4 <= payload.len() {
            u32::from_le_bytes([payload[ib], payload[ib + 1], payload[ib + 2], payload[ib + 3]])
                as usize
        } else {
            ib
        })
    };
    let Some(mut pos) = read_ext_ptr(56).or_else(|| read_ext_ptr(86)) else {
        return (false, false, None, false);
    };
    let mut any_feature = false;
    let mut column_encryption = false;
    let mut fedauth_token = None;
    let mut fedauth_two_step = false;
    while pos < payload.len() {
        let feat_id = payload[pos];
        pos += 1;
        if feat_id == 0xFF {
            break;
        }
        if pos + 4 > payload.len() {
            break;
        }
        let feat_len = u32::from_le_bytes([
            payload[pos],
            payload[pos + 1],
            payload[pos + 2],
            payload[pos + 3],
        ]) as usize;
        pos += 4;
        if pos.saturating_add(feat_len) > payload.len() {
            break;
        }
        let feat_data = &payload[pos..pos + feat_len];
        pos += feat_len;
        any_feature = true;
        match feat_id {
            0x04 => {
                column_encryption = true;
            }
            0x02 if !feat_data.is_empty() => {
                let b_opts = feat_data[0];
                if feat_data.len() >= 5 {
                    let cb_tok = u32::from_le_bytes([
                        feat_data[1],
                        feat_data[2],
                        feat_data[3],
                        feat_data[4],
                    ]) as usize;
                    if cb_tok > 0 {
                        let raw = &feat_data[5..5 + cb_tok.min(feat_data.len() - 5)];
                        let tok = if raw.len() >= 2 && raw.len().is_multiple_of(2) && raw[1] == 0 {
                            decode_utf16le(raw)
                        } else {
                            String::from_utf8_lossy(raw).into_owned()
                        };
                        if !tok.is_empty() {
                            fedauth_token = Some(tok);
                        }
                    }
                }
                if fedauth_token.is_none()
                    && (b_opts == 0x01 || (b_opts & 0x06) == 0x04 || feat_data.len() == 1)
                {
                    fedauth_two_step = true;
                }
            }
            _ => {}
        }
    }
    (any_feature, column_encryption, fedauth_token, fedauth_two_step)
}

fn read_utf16_pair(payload: &[u8], pair_offset: usize) -> String {
    if pair_offset + 4 > payload.len() {
        return String::new();
    }
    let off = u16::from_le_bytes([payload[pair_offset], payload[pair_offset + 1]]) as usize;
    let cch = u16::from_le_bytes([payload[pair_offset + 2], payload[pair_offset + 3]]) as usize;
    let byte_len = cch * 2;
    if cch == 0 || off + byte_len > payload.len() {
        return String::new();
    }
    decode_utf16le(&payload[off..off + byte_len])
}

fn read_obf_password_pair(payload: &[u8], pair_offset: usize) -> String {
    if pair_offset + 4 > payload.len() {
        return String::new();
    }
    let off = u16::from_le_bytes([payload[pair_offset], payload[pair_offset + 1]]) as usize;
    let cch = u16::from_le_bytes([payload[pair_offset + 2], payload[pair_offset + 3]]) as usize;
    let byte_len = cch * 2;
    if cch == 0 || off + byte_len > payload.len() {
        return String::new();
    }
    deobfuscate_password(&payload[off..off + byte_len])
}

pub fn deobfuscate_password(bytes: &[u8]) -> String {
    let decoded: Vec<u8> = bytes
        .iter()
        .map(|&b| {
            let x = b ^ 0xA5;
            x.rotate_left(4)
        })
        .collect();
    decode_utf16le(&decoded)
}

#[inline]
pub fn append_utf16le_into(bytes: &[u8], out: &mut String) {
    let pairs = bytes.as_chunks::<2>().0;
    out.reserve(pairs.len());
    // Fast safe single-pass ASCII path using a 256-byte stack chunk buffer (0 allocations, 0 unsafe).
    let mut stack = [0u8; 256];
    let mut i = 0usize;
    while i < pairs.len() {
        let mut n = 0usize;
        while i < pairs.len() && n < stack.len() {
            let lo = pairs[i][0];
            let hi = pairs[i][1];
            if (hi | (lo & 0x80)) != 0 {
                break;
            }
            stack[n] = lo;
            n += 1;
            i += 1;
        }
        if n > 0
            && let Ok(s) = std::str::from_utf8(&stack[..n])
        {
            out.push_str(s);
        }
        if n < stack.len() {
            break;
        }
    }
    if i == pairs.len() {
        return;
    }
    let rem = &pairs[i..];
    out.reserve(rem.len() * 3);
    for r in std::char::decode_utf16(rem.iter().map(|c| u16::from_le_bytes(*c))) {
        out.push(r.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
}

#[inline]
pub fn decode_utf16le_into(bytes: &[u8], out: &mut String) {
    out.clear();
    append_utf16le_into(bytes, out);
}

pub fn decode_utf16le(bytes: &[u8]) -> String {
    let mut out = String::new();
    decode_utf16le_into(bytes, &mut out);
    out
}

pub fn encode_utf16le(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login7_with_features(features: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8; 94];
        p[27] = 0x10;
        p[56..58].copy_from_slice(&94u16.to_le_bytes());
        p[58..60].copy_from_slice(&4u16.to_le_bytes());
        p.extend_from_slice(&98u32.to_le_bytes());
        p.extend_from_slice(features);
        p
    }

    #[test]
    fn empty_feature_list_is_not_acknowledged() {
        assert!(!parse_login7(&login7_with_features(&[0xFF])).unwrap().feature_ext);
        // UTF8_SUPPORT, one data byte.
        let utf8 = login7_with_features(&[0x0A, 1, 0, 0, 0, 1, 0xFF]);
        assert!(parse_login7(&utf8).unwrap().feature_ext);
    }
}
