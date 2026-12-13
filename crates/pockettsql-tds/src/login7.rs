#[derive(Debug, Clone)]
pub struct Login7Request {
    pub packet_size: usize,
    pub username: String,
    pub password: String,
    pub database: String,
    pub app_name: String,
    pub feature_ext: bool,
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

    Ok(Login7Request {
        packet_size,
        username,
        password,
        database,
        app_name,
        feature_ext,
    })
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
