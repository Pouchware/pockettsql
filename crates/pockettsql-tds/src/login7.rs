#[derive(Debug, Clone)]
pub struct Login7Request {
    pub packet_size: usize,
    pub username: String,
    pub password: String,
    pub database: String,
    pub app_name: String,
    pub feature_ext: bool,
    pub column_encryption: bool,
    pub fedauth_token: Option<String>,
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
    let feature_ext = (payload[27] & 0x10) != 0;

    let username = read_utf16_pair(payload, 40);
    let password = read_obf_password_pair(payload, 44);
    let app_name = read_utf16_pair(payload, 48);
    let database = read_utf16_pair(payload, 68);

    let (column_encryption, fedauth_token) = if feature_ext && payload.len() >= 90 {
        parse_feature_ext(payload)
    } else {
        (false, None)
    };

    Ok(Login7Request {
        packet_size,
        username,
        password,
        database,
        app_name,
        feature_ext,
        column_encryption,
        fedauth_token,
    })
}

fn parse_feature_ext(payload: &[u8]) -> (bool, Option<String>) {
    let ib_ext = u16::from_le_bytes([payload[86], payload[87]]) as usize;
    let cb_ext = u16::from_le_bytes([payload[88], payload[89]]) as usize;
    if ib_ext == 0 || cb_ext == 0 || ib_ext >= payload.len() {
        return (false, None);
    }
    let mut pos = if cb_ext == 4 && ib_ext + 4 <= payload.len() {
        u32::from_le_bytes([
            payload[ib_ext],
            payload[ib_ext + 1],
            payload[ib_ext + 2],
            payload[ib_ext + 3],
        ]) as usize
    } else {
        ib_ext
    };
    let mut column_encryption = false;
    let mut fedauth_token = None;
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
        match feat_id {
            0x04 => {
                column_encryption = true;
            }
            0x02 => {
                // FEDAUTH FeatureExt: bOptions(1) + cbToken(4 LE) + SecurityToken bytes.
                if feat_data.len() >= 5 {
                    let cb_tok = u32::from_le_bytes([
                        feat_data[1],
                        feat_data[2],
                        feat_data[3],
                        feat_data[4],
                    ]) as usize;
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
            _ => {}
        }
    }
    (column_encryption, fedauth_token)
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

pub fn decode_utf16le(bytes: &[u8]) -> String {
    let u16s: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&u16s)
}

pub fn encode_utf16le(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}
