pub const ENCRYPT_OFF: u8 = 0x00;
pub const ENCRYPT_ON: u8 = 0x01;
pub const ENCRYPT_NOT_SUP: u8 = 0x02;
pub const ENCRYPT_REQ: u8 = 0x03;

#[derive(Debug, Clone, Copy)]
pub struct PreLoginRequest {
    pub encryption: u8,
    pub mars: bool,
    pub fedauth_required: bool,
}

pub fn parse_prelogin(payload: &[u8]) -> PreLoginRequest {
    let mut encryption = ENCRYPT_NOT_SUP;
    let mut mars = false;
    let mut fedauth_required = false;
    let mut pos = 0usize;
    while pos < payload.len() {
        let token = payload[pos];
        if token == 0xFF {
            break;
        }
        if pos + 5 > payload.len() {
            break;
        }
        let offset = u16::from_be_bytes([payload[pos + 1], payload[pos + 2]]) as usize;
        let length = u16::from_be_bytes([payload[pos + 3], payload[pos + 4]]) as usize;
        pos += 5;
        if length >= 1 && offset + length <= payload.len() {
            match token {
                0x01 => encryption = payload[offset],
                0x04 => mars = payload[offset] == 0x01,
                0x06 => fedauth_required = payload[offset] != 0x00,
                _ => {}
            }
        }
    }
    PreLoginRequest {
        encryption,
        mars,
        fedauth_required,
    }
}

/// Builds MS-TDS PRELOGIN response payload with negotiated encryption and MARS bytes.
pub fn build_prelogin_response(encryption: u8, mars: bool) -> Vec<u8> {
    build_prelogin_response_with(encryption, mars, false)
}

/// Builds MS-TDS PRELOGIN response payload including optional FEDAUTHREQUIRED (`0x06`).
pub fn build_prelogin_response_with(
    encryption: u8,
    mars: bool,
    fedauth_required: bool,
) -> Vec<u8> {
    let opt_count: u16 = if fedauth_required { 6 } else { 5 };
    let header_len: u16 = opt_count * 5 + 1;
    let mut out = Vec::with_capacity(48);

    let enc_byte = [encryption];
    let mars_byte = [u8::from(mars)];
    let fed_byte = [0x01u8];
    let mut offset = header_len;
    let mut specs: Vec<(u8, &[u8])> = vec![
        (0x00, &[16, 0, 0x03, 0xE8, 0, 0]), // SQL 2022 (16.0.1000.0)
        (0x01, &enc_byte),
        (0x02, &[0x00]),       // default instance
        (0x03, &[0, 0, 0, 0]), // thread id
        (0x04, &mars_byte),    // MARS negotiated
    ];
    if fedauth_required {
        specs.push((0x06, &fed_byte));
    }

    for (token, data) in &specs {
        out.push(*token);
        out.extend_from_slice(&offset.to_be_bytes());
        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        offset += data.len() as u16;
    }
    out.push(0xFF);

    for (_, data) in &specs {
        out.extend_from_slice(data);
    }

    out
}

pub fn negotiate_encryption(client_enc: u8, has_tls: bool) -> u8 {
    negotiate_encryption_with_policy(client_enc, has_tls, false)
}

pub fn negotiate_encryption_with_policy(client_enc: u8, has_tls: bool, require_tls: bool) -> u8 {
    if !has_tls {
        return ENCRYPT_NOT_SUP;
    }
    if require_tls {
        return match client_enc {
            ENCRYPT_ON | ENCRYPT_REQ => ENCRYPT_ON,
            _ => ENCRYPT_REQ,
        };
    }
    match client_enc {
        ENCRYPT_ON | ENCRYPT_REQ => ENCRYPT_ON,
        _ => ENCRYPT_NOT_SUP,
    }
}
