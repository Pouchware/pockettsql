use std::collections::HashMap;

use chrono::Timelike;
use pockettsql_engine::FastCellRef;
use pockettsql_types::{
    ColumnCryptoMeta, ColumnMeta, SqlDecimal, SqlError, SqlType, SqlValue, guid_to_bytes_le,
};

use crate::login7::encode_utf16le;

const DEFAULT_COLLATION: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];
const BIN2_COLLATION: [u8; 5] = [0x09, 0x04, 0x00, 0x20, 0x00];

#[inline]
pub fn write_b_varchar(buf: &mut Vec<u8>, s: &str) {
    let len_pos = buf.len();
    buf.push(0);
    let mut cch = 0usize;
    if s.is_ascii() {
        let take = s.len().min(255);
        buf.reserve(take * 2);
        for &b in &s.as_bytes()[..take] {
            buf.push(b);
            buf.push(0);
        }
        cch = take;
    } else {
        for u in s.encode_utf16() {
            if cch >= 255 {
                break;
            }
            buf.extend_from_slice(&u.to_le_bytes());
            cch += 1;
        }
    }
    buf[len_pos] = cch as u8;
}

#[inline]
pub fn write_us_varchar(buf: &mut Vec<u8>, s: &str) {
    let len_pos = buf.len();
    buf.extend_from_slice(&0_u16.to_le_bytes());
    let mut cch = 0usize;
    if s.is_ascii() {
        let take = s.len().min(u16::MAX as usize);
        buf.reserve(take * 2);
        for &b in &s.as_bytes()[..take] {
            buf.push(b);
            buf.push(0);
        }
        cch = take;
    } else {
        for u in s.encode_utf16() {
            if cch >= u16::MAX as usize {
                break;
            }
            buf.extend_from_slice(&u.to_le_bytes());
            cch += 1;
        }
    }
    let bytes = (cch as u16).to_le_bytes();
    buf[len_pos] = bytes[0];
    buf[len_pos + 1] = bytes[1];
}

#[inline]
fn push_ascii_as_utf16le(buf: &mut Vec<u8>, bytes: &[u8]) {
    let base = buf.len();
    buf.resize(base + bytes.len() * 2, 0);
    for (dst, &b) in buf[base..].as_chunks_mut::<2>().0.iter_mut().zip(bytes) {
        dst[0] = b;
    }
}

fn write_str_utf16le_varlen(buf: &mut Vec<u8>, s: &str, max_bytes: usize) {
    let len_pos = buf.len();
    buf.extend_from_slice(&0_u16.to_le_bytes());
    let max_cch = max_bytes / 2;
    let mut written_bytes = 0usize;
    if s.is_ascii() {
        let take = s.len().min(max_cch);
        push_ascii_as_utf16le(buf, &s.as_bytes()[..take]);
        written_bytes = take * 2;
    } else {
        for u in s.encode_utf16() {
            if written_bytes + 2 > max_bytes {
                break;
            }
            buf.extend_from_slice(&u.to_le_bytes());
            written_bytes += 2;
        }
    }
    let len_le = (written_bytes as u16).to_le_bytes();
    buf[len_pos] = len_le[0];
    buf[len_pos + 1] = len_le[1];
}

#[inline]
fn write_str_utf16le_plp_aligned(buf: &mut Vec<u8>, s: &str, max_body: usize) {
    let max_body = max_body.max(16);
    if s.is_ascii() {
        let raw = s.as_bytes();
        let total_bytes = (raw.len() * 2) as u64;
        buf.extend_from_slice(&total_bytes.to_le_bytes());
        let mut off = 0usize;
        while off < raw.len() {
            let pos_after_hdr = (buf.len() + 4) % max_body;
            let avail_in_pkt = max_body - pos_after_hdr;
            let max_chunk_bytes = if avail_in_pkt <= 1 {
                2
            } else {
                avail_in_pkt & !1
            };
            let take_chars = (raw.len() - off).min((max_chunk_bytes / 2).max(1));
            let chunk_bytes = (take_chars * 2) as u32;
            buf.extend_from_slice(&chunk_bytes.to_le_bytes());
            push_ascii_as_utf16le(buf, &raw[off..off + take_chars]);
            off += take_chars;
        }
        buf.extend_from_slice(&0_u32.to_le_bytes());
        return;
    }
    let raw = encode_utf16le(s);
    write_plp_bytes_aligned(buf, &raw, max_body);
}

pub fn encode_envchange_str(buf: &mut Vec<u8>, env_type: u8, new_val: &str, old_val: &str) {
    buf.push(0xE3);
    let len_pos = buf.len();
    buf.extend_from_slice(&0_u16.to_le_bytes());
    let body_start = buf.len();
    buf.push(env_type);
    write_b_varchar(buf, new_val);
    write_b_varchar(buf, old_val);
    let len_le = ((buf.len() - body_start) as u16).to_le_bytes();
    buf[len_pos] = len_le[0];
    buf[len_pos + 1] = len_le[1];
}

pub fn encode_envchange_bytes(buf: &mut Vec<u8>, env_type: u8, new_val: &[u8], old_val: &[u8]) {
    buf.push(0xE3);
    let len_pos = buf.len();
    buf.extend_from_slice(&0_u16.to_le_bytes());
    let body_start = buf.len();
    buf.push(env_type);
    buf.push(new_val.len() as u8);
    buf.extend_from_slice(new_val);
    buf.push(old_val.len() as u8);
    buf.extend_from_slice(old_val);
    let len_le = ((buf.len() - body_start) as u16).to_le_bytes();
    buf[len_pos] = len_le[0];
    buf[len_pos + 1] = len_le[1];
}

pub fn encode_loginack(buf: &mut Vec<u8>, prog_name: &str) {
    encode_loginack_with_version(buf, prog_name, [16, 0, 0x03, 0xE8], [0x74, 0x00, 0x00, 0x04]);
}

pub fn encode_loginack_with_version(
    buf: &mut Vec<u8>,
    prog_name: &str,
    prog_version: [u8; 4],
    tds_version_be: [u8; 4],
) {
    buf.push(0xAD);
    let len_pos = buf.len();
    buf.extend_from_slice(&0_u16.to_le_bytes());
    let body_start = buf.len();
    buf.push(0x01); // Interface: SQL_TSQL
    // CRITICAL: TDSVersion in LOGINACK is big-endian!
    buf.extend_from_slice(&tds_version_be);
    write_b_varchar(buf, prog_name);
    buf.extend_from_slice(&prog_version);
    let len_le = ((buf.len() - body_start) as u16).to_le_bytes();
    buf[len_pos] = len_le[0];
    buf[len_pos + 1] = len_le[1];
}

pub fn encode_featureextack(buf: &mut Vec<u8>) {
    encode_featureextack_with(buf, false, false);
}

pub fn encode_featureextack_with(buf: &mut Vec<u8>, fedauth: bool, column_encryption: bool) {
    buf.push(0xAE); // FEATUREEXTACK
    if fedauth {
        buf.push(0x02); // FEDAUTH
        buf.extend_from_slice(&0_u32.to_le_bytes());
    }
    if column_encryption {
        buf.push(0x04); // COLUMNENCRYPTION
        buf.extend_from_slice(&1_u32.to_le_bytes());
        buf.push(0x01); // Version 1 supported
    }
    buf.push(0xFF); // FeatureId::Terminator
}

/// Encodes MS-TDS 2.2.7.10 `FEDAUTHINFO` (`0xEE`) token containing `STSURL` (`0x01`) and `SPN` (`0x02`).
pub fn encode_fedauthinfo(buf: &mut Vec<u8>, spn: &str, sts_url: &str) {
    let sts_bytes = encode_utf16le(sts_url);
    let spn_bytes = encode_utf16le(spn);
    // Offset relative to start of CountOfInfoIDs (4 + 2 * 9 = 22 bytes).
    let sts_offset: u32 = 22;
    let spn_offset: u32 = sts_offset + sts_bytes.len() as u32;
    let total_len: u32 = spn_offset + spn_bytes.len() as u32;

    buf.push(0xEE);
    buf.extend_from_slice(&total_len.to_le_bytes());
    buf.extend_from_slice(&2_u32.to_le_bytes()); // CountOfInfoIDs

    buf.push(0x01); // InfoID::STSURL
    buf.extend_from_slice(&(sts_bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(&sts_offset.to_le_bytes());

    buf.push(0x02); // InfoID::SPN
    buf.extend_from_slice(&(spn_bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(&spn_offset.to_le_bytes());

    buf.extend_from_slice(&sts_bytes);
    buf.extend_from_slice(&spn_bytes);
}

pub fn encode_info(buf: &mut Vec<u8>, number: i32, state: u8, class: u8, msg: &str) {
    buf.push(0xAB);
    let len_pos = buf.len();
    buf.extend_from_slice(&0_u16.to_le_bytes());
    let body_start = buf.len();
    buf.extend_from_slice(&number.to_le_bytes());
    buf.push(state);
    buf.push(class);
    write_us_varchar(buf, msg);
    write_b_varchar(buf, "pockettsql");
    write_b_varchar(buf, "");
    buf.extend_from_slice(&1_i32.to_le_bytes());
    let len_le = ((buf.len() - body_start) as u16).to_le_bytes();
    buf[len_pos] = len_le[0];
    buf[len_pos + 1] = len_le[1];
}

pub fn encode_error(buf: &mut Vec<u8>, err: &SqlError) {
    buf.push(0xAA);
    let len_pos = buf.len();
    buf.extend_from_slice(&0_u16.to_le_bytes());
    let body_start = buf.len();
    buf.extend_from_slice(&err.number.to_le_bytes());
    buf.push(err.state);
    buf.push(err.severity);
    write_us_varchar(buf, &err.message);
    write_b_varchar(buf, "pockettsql");
    write_b_varchar(buf, "");
    buf.extend_from_slice(&err.line.to_le_bytes());
    let len_le = ((buf.len() - body_start) as u16).to_le_bytes();
    buf[len_pos] = len_le[0];
    buf[len_pos + 1] = len_le[1];
}

pub fn encode_done(buf: &mut Vec<u8>, token: u8, status: u16, cur_cmd: u16, row_count: u64) {
    buf.push(token);
    buf.extend_from_slice(&status.to_le_bytes());
    buf.extend_from_slice(&cur_cmd.to_le_bytes());
    buf.extend_from_slice(&row_count.to_le_bytes()); // 8 bytes in TDS 7.2+
}

pub fn encode_colmetadata(buf: &mut Vec<u8>, cols: &[ColumnMeta]) {
    encode_colmetadata_ext(buf, cols, false);
}

pub fn encode_colmetadata_ext(buf: &mut Vec<u8>, cols: &[ColumnMeta], client_ce: bool) {
    buf.push(0x81);
    buf.extend_from_slice(&(cols.len() as u16).to_le_bytes());

    let any_ce = client_ce && cols.iter().any(|c| c.crypto_meta.is_some());
    let mut cek_ordinals: Option<HashMap<(u32, u32), u16>> = None;
    if client_ce {
        if any_ce {
            let mut cek_entries: Vec<&ColumnCryptoMeta> = Vec::new();
            let mut ordinals: HashMap<(u32, u32), u16> = HashMap::new();
            for col in cols {
                if let Some(cm) = &col.crypto_meta {
                    ordinals.entry((cm.database_id, cm.cek_id)).or_insert_with(|| {
                        let ord = cek_entries.len() as u16;
                        cek_entries.push(cm);
                        ord
                    });
                }
            }
            buf.extend_from_slice(&(cek_entries.len() as u16).to_le_bytes());
            for cm in &cek_entries {
                buf.extend_from_slice(&cm.database_id.to_le_bytes());
                buf.extend_from_slice(&cm.cek_id.to_le_bytes());
                buf.extend_from_slice(&cm.cek_version.to_le_bytes());
                buf.extend_from_slice(&cm.cek_md_version);
                buf.push(1); // Count of EK_INFO
                let val_len = cm.encrypted_cek_value.len().min(u16::MAX as usize);
                buf.extend_from_slice(&(val_len as u16).to_le_bytes());
                buf.extend_from_slice(&cm.encrypted_cek_value[..val_len]);
                write_b_varchar(buf, &cm.provider_name);
                write_us_varchar(buf, &cm.key_path);
                write_b_varchar(buf, &cm.cek_algorithm);
            }
            cek_ordinals = Some(ordinals);
        } else {
            buf.extend_from_slice(&0_u16.to_le_bytes());
        }
    }

    for col in cols {
        buf.extend_from_slice(&0_u32.to_le_bytes()); // UserType
        let mut flags: u16 = 0x0008; // fUpdateable
        if col.nullable {
            flags |= 0x0001; // fNullable
        }
        if col.is_identity {
            flags |= 0x0010;
        }
        if any_ce && let Some(cm) = &col.crypto_meta {
            flags |= 0x0800; // fEncrypted
            buf.extend_from_slice(&flags.to_le_bytes());
            // Outer wire type: BIGVARBINARY(8000)
            buf.push(0xA5);
            buf.extend_from_slice(&8000_u16.to_le_bytes());
            // CryptoMetadata
            let ord = cek_ordinals
                .as_ref()
                .and_then(|m| m.get(&(cm.database_id, cm.cek_id)).copied())
                .unwrap_or(0);
            buf.extend_from_slice(&ord.to_le_bytes());
            buf.extend_from_slice(&0_u32.to_le_bytes()); // Base UserType
            let coll = if cm.encryption_type == 1 {
                BIN2_COLLATION
            } else {
                DEFAULT_COLLATION
            };
            write_type_info_with_collation(buf, &cm.base_type, coll);
            buf.push(2); // EncryptionAlgo = AEAD_AES_256_CBC_HMAC_SHA_256
            buf.push(cm.encryption_type);
            buf.push(1); // NormalizationRuleVersion
        } else {
            // Nullable wire types are always used (0x26/0x6A etc.) so keep fNullable/fUpdateable compatible.
            if !col.nullable {
                flags |= 0x0001;
            }
            buf.extend_from_slice(&flags.to_le_bytes());
            if col.crypto_meta.is_some() {
                buf.push(0xA5);
                buf.extend_from_slice(&8000_u16.to_le_bytes());
            } else {
                write_type_info(buf, &col.sql_type);
            }
        }
        write_b_varchar(buf, &col.name);
    }
}

pub fn write_type_info(buf: &mut Vec<u8>, ty: &SqlType) {
    write_type_info_with_collation(buf, ty, DEFAULT_COLLATION);
}

fn write_type_info_with_collation(buf: &mut Vec<u8>, ty: &SqlType, collation: [u8; 5]) {
    match ty {
        SqlType::Bit => {
            buf.push(0x68); // BITNTYPE
            buf.push(1);
        }
        SqlType::TinyInt => {
            buf.push(0x26); // INTNTYPE
            buf.push(1);
        }
        SqlType::SmallInt => {
            buf.push(0x26);
            buf.push(2);
        }
        SqlType::Int | SqlType::Null => {
            buf.push(0x26);
            buf.push(4);
        }
        SqlType::BigInt => {
            buf.push(0x26);
            buf.push(8);
        }
        SqlType::Real => {
            buf.push(0x6D); // FLTNTYPE
            buf.push(4);
        }
        SqlType::Float => {
            buf.push(0x6D);
            buf.push(8);
        }
        SqlType::Decimal { precision, scale } => {
            buf.push(0x6A); // DECIMALNTYPE
            buf.push(17);
            buf.push((*precision).clamp(1, 38));
            buf.push((*scale).min(38));
        }
        SqlType::Money | SqlType::SmallMoney => {
            buf.push(0x6A);
            buf.push(17);
            buf.push(19);
            buf.push(4);
        }
        SqlType::UniqueIdentifier => {
            buf.push(0x24); // GUIDTYPE
            buf.push(16);
        }
        SqlType::Char(n) | SqlType::VarChar(Some(n)) => {
            buf.push(if matches!(ty, SqlType::Char(_)) { 0xAF } else { 0xA7 });
            buf.extend_from_slice(&(*n).clamp(1, 8000).to_le_bytes());
            buf.extend_from_slice(&collation);
        }
        SqlType::VarChar(None) => {
            buf.push(0xA7);
            buf.extend_from_slice(&u16::MAX.to_le_bytes());
            buf.extend_from_slice(&collation);
        }
        SqlType::NVarChar(opt) => {
            buf.push(0xE7); // NVARCHARTYPE
            let bytes_len: u16 = match opt {
                Some(n) => ((*n as u32) * 2).clamp(2, 8000) as u16,
                None => 0xFFFF,
            };
            buf.extend_from_slice(&bytes_len.to_le_bytes());
            buf.extend_from_slice(&collation);
        }
        SqlType::NChar(n) => {
            buf.push(0xEF);
            let bytes_len = ((*n as u32) * 2).clamp(2, 8000) as u16;
            buf.extend_from_slice(&bytes_len.to_le_bytes());
            buf.extend_from_slice(&collation);
        }
        SqlType::Binary(n) => {
            buf.push(0xAD); // BIGBINARYTYPE
            buf.extend_from_slice(&(*n).clamp(1, 8000).to_le_bytes());
        }
        SqlType::VarBinary(opt) => {
            buf.push(0xA5);
            let len: u16 = match opt {
                Some(n) => (*n).clamp(1, 8000),
                None => 0xFFFF,
            };
            buf.extend_from_slice(&len.to_le_bytes());
        }
        SqlType::RowVersion => {
            buf.push(0xA5);
            buf.extend_from_slice(&8_u16.to_le_bytes());
        }
        SqlType::Date => {
            buf.push(0x28); // DATETYPE
        }
        SqlType::Time(s) => {
            buf.push(0x29); // TIMETYPE
            buf.push((*s).min(7));
        }
        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => {
            buf.push(0x2A); // DATETIME2NTYPE
            buf.push(7);
        }
        SqlType::DateTimeOffset(_) => {
            buf.push(0x2B); // DATETIMEOFFSETNTYPE
            buf.push(7);
        }
        SqlType::Xml => {
            buf.push(0xF1); // XMLTYPE
            buf.push(0x00); // SchemaPresent = 0
        }
        SqlType::SqlVariant => {
            buf.push(0x62); // SSVARIANT
            buf.extend_from_slice(&8009_u32.to_le_bytes());
        }
        SqlType::HierarchyId
        | SqlType::Geometry
        | SqlType::Geography
        | SqlType::Json
        | SqlType::Vector(_)
        | SqlType::UserDefined(_) => {
            buf.push(0xE7); // NVARCHAR(MAX) wire representation
            buf.extend_from_slice(&0xFFFF_u16.to_le_bytes());
            buf.extend_from_slice(&DEFAULT_COLLATION);
        }
    }
}

pub const DEFAULT_TDS_MAX_BODY: usize = 4088;

pub fn encode_row(buf: &mut Vec<u8>, cols: &[ColumnMeta], values: &[SqlValue]) {
    encode_row_with_max_body(buf, cols, values, DEFAULT_TDS_MAX_BODY);
}

pub fn encode_row_with_max_body(
    buf: &mut Vec<u8>,
    cols: &[ColumnMeta],
    values: &[SqlValue],
    max_body: usize,
) {
    buf.push(0xD1); // ROW token
    for (col, val) in cols.iter().zip(values.iter()) {
        if col.crypto_meta.is_some() {
            write_type_value_with_max_body(buf, &SqlType::VarBinary(Some(8000)), val, max_body);
        } else {
            write_type_value_with_max_body(buf, &col.sql_type, val, max_body);
        }
    }
}

pub fn encode_return_status(buf: &mut Vec<u8>, status: i32) {
    buf.push(0x79); // RETURNSTATUS
    buf.extend_from_slice(&status.to_le_bytes());
}

pub fn encode_return_value(buf: &mut Vec<u8>, name: &str, ty: &SqlType, val: &SqlValue) {
    encode_return_value_with_max_body(buf, name, ty, val, DEFAULT_TDS_MAX_BODY);
}

pub fn encode_return_value_with_max_body(
    buf: &mut Vec<u8>,
    name: &str,
    ty: &SqlType,
    val: &SqlValue,
    max_body: usize,
) {
    buf.push(0xAC); // RETURNVALUE
    buf.extend_from_slice(&0_u16.to_le_bytes()); // ParamOrdinal
    write_b_varchar(buf, name);
    buf.push(0x01); // Status: output parameter
    buf.extend_from_slice(&0_u32.to_le_bytes()); // UserType
    buf.extend_from_slice(&0x0001_u16.to_le_bytes()); // Flags (nullable)
    write_type_info(buf, ty);
    write_type_value_with_max_body(buf, ty, val, max_body);
}

fn write_text(buf: &mut Vec<u8>, ty: &SqlType, text: &str, max_body: usize) {
    match ty {
        SqlType::VarChar(None) => write_plp_bytes_aligned(buf, &crate::ansi::encode(text), max_body),
        SqlType::Char(_) | SqlType::VarChar(Some(_)) => {
            let encoded = crate::ansi::encode(text);
            let len = encoded.len().min(8000);
            buf.extend_from_slice(&(len as u16).to_le_bytes());
            buf.extend_from_slice(&encoded[..len]);
        }
        SqlType::NChar(_) | SqlType::NVarChar(Some(_)) => write_str_utf16le_varlen(buf, text, 8000),
        _ => write_str_utf16le_plp_aligned(buf, text, max_body),
    }
}

pub fn write_type_value(buf: &mut Vec<u8>, ty: &SqlType, val: &SqlValue) {
    write_type_value_with_max_body(buf, ty, val, DEFAULT_TDS_MAX_BODY);
}

pub fn write_type_value_with_max_body(
    buf: &mut Vec<u8>,
    ty: &SqlType,
    val: &SqlValue,
    max_body: usize,
) {
    let is_plp = matches!(
        ty,
        SqlType::VarChar(None)
            | SqlType::NVarChar(None)
            | SqlType::VarBinary(None)
            | SqlType::Xml
            | SqlType::HierarchyId
            | SqlType::Geometry
            | SqlType::Geography
            | SqlType::Json
            | SqlType::Vector(_)
            | SqlType::UserDefined(_)
    );

    if val.is_null() {
        match ty {
            SqlType::Char(_)
            | SqlType::VarChar(Some(_))
            | SqlType::NChar(_)
            | SqlType::NVarChar(Some(_))
            | SqlType::Binary(_)
            | SqlType::VarBinary(Some(_))
            | SqlType::RowVersion => {
                buf.extend_from_slice(&0xFFFF_u16.to_le_bytes());
            }
            SqlType::SqlVariant => {
                buf.extend_from_slice(&0_u32.to_le_bytes());
            }
            _ if is_plp => {
                buf.extend_from_slice(&0xFFFF_FFFF_FFFF_FFFF_u64.to_le_bytes());
            }
            _ => {
                buf.push(0); // 1-byte length = 0 means NULL
            }
        }
        return;
    }

    match ty {
        SqlType::Bit => {
            let b = val.as_bool().ok().flatten().unwrap_or(false);
            buf.push(1);
            buf.push(if b { 1 } else { 0 });
        }
        SqlType::TinyInt => {
            let v = val.as_i64().ok().flatten().unwrap_or(0) as u8;
            buf.push(1);
            buf.push(v);
        }
        SqlType::SmallInt => {
            let v = val.as_i64().ok().flatten().unwrap_or(0) as i16;
            buf.push(2);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        SqlType::Int | SqlType::Null => {
            let v = val.as_i64().ok().flatten().unwrap_or(0) as i32;
            buf.push(4);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        SqlType::BigInt => {
            let v = val.as_i64().ok().flatten().unwrap_or(0);
            buf.push(8);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        SqlType::Real => {
            let f = match val {
                SqlValue::Real(r) => *r,
                SqlValue::Float(fl) => *fl as f32,
                other => other.to_display_string().parse().unwrap_or(0.0),
            };
            buf.push(4);
            buf.extend_from_slice(&f.to_le_bytes());
        }
        SqlType::Float => {
            let f = match val {
                SqlValue::Float(fl) => *fl,
                SqlValue::Real(r) => *r as f64,
                other => other.to_display_string().parse().unwrap_or(0.0),
            };
            buf.push(8);
            buf.extend_from_slice(&f.to_le_bytes());
        }
        SqlType::Decimal { scale, .. } => {
            let d = match val {
                SqlValue::Decimal(d) => d.rescale(*scale).unwrap_or(*d),
                SqlValue::Int(i) => SqlDecimal::from_i64(*i as i64).rescale(*scale).unwrap_or(SqlDecimal::zero(*scale)),
                SqlValue::BigInt(i) => SqlDecimal::from_i64(*i).rescale(*scale).unwrap_or(SqlDecimal::zero(*scale)),
                other => SqlDecimal::parse(&other.to_display_string())
                    .and_then(|x| x.rescale(*scale))
                    .unwrap_or(SqlDecimal::zero(*scale)),
            };
            buf.push(17);
            buf.push(if d.unscaled >= 0 { 1 } else { 0 });
            buf.extend_from_slice(&d.unscaled.unsigned_abs().to_le_bytes());
        }
        SqlType::Money | SqlType::SmallMoney => {
            let d = match val {
                SqlValue::Decimal(d) => d.rescale(4).unwrap_or(*d),
                other => SqlDecimal::parse(&other.to_display_string())
                    .and_then(|x| x.rescale(4))
                    .unwrap_or(SqlDecimal::zero(4)),
            };
            buf.push(17);
            buf.push(if d.unscaled >= 0 { 1 } else { 0 });
            buf.extend_from_slice(&d.unscaled.unsigned_abs().to_le_bytes());
        }
        SqlType::UniqueIdentifier => {
            let bytes = match val {
                SqlValue::Guid(g) => *g,
                SqlValue::Binary(b) if b.len() == 16 => b.as_slice().try_into().unwrap(),
                other => pockettsql_types::parse_guid_str(&other.to_display_string()).unwrap_or([0; 16]),
            };
            buf.push(16);
            buf.extend_from_slice(&guid_to_bytes_le(bytes));
        }
        SqlType::Char(_) | SqlType::VarChar(Some(_)) | SqlType::NChar(_) | SqlType::NVarChar(Some(_)) => {
            if let SqlValue::String(s) = val {
                write_text(buf, ty, s, max_body);
            } else {
                let s = val.to_display_string();
                write_text(buf, ty, &s, max_body);
            }
        }
        SqlType::VarChar(None)
        | SqlType::NVarChar(None)
        | SqlType::Xml
        | SqlType::HierarchyId
        | SqlType::Geometry
        | SqlType::Geography
        | SqlType::Json
        | SqlType::Vector(_)
        | SqlType::UserDefined(_) => {
            if let SqlValue::String(s) = val {
                write_text(buf, ty, s, max_body);
            } else {
                let s = val.to_display_string();
                write_text(buf, ty, &s, max_body);
            }
        }
        SqlType::Binary(_) | SqlType::VarBinary(Some(_)) | SqlType::RowVersion => {
            let raw = match val {
                SqlValue::Binary(b) => b.as_slice(),
                _ => &[],
            };
            let len = raw.len().min(8000);
            buf.extend_from_slice(&(len as u16).to_le_bytes());
            buf.extend_from_slice(&raw[..len]);
        }
        SqlType::VarBinary(None) => {
            let raw = match val {
                SqlValue::Binary(b) => b.as_slice(),
                _ => &[],
            };
            write_plp_bytes_aligned(buf, raw, max_body);
        }
        SqlType::Date => {
            let d = match val {
                SqlValue::Date(d) => *d,
                SqlValue::DateTime2(dt) => dt.date(),
                _ => chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap(),
            };
            let days = days_since_0001_01_01(d);
            buf.push(3);
            buf.extend_from_slice(&days.to_le_bytes()[..3]);
        }
        SqlType::Time(s) => {
            let t = match val {
                SqlValue::DateTime2(dt) => dt.time(),
                SqlValue::String(st) => {
                    let trimmed = st.trim();
                    chrono::NaiveTime::parse_from_str(trimmed, "%H:%M:%S%.f")
                        .or_else(|_| chrono::NaiveTime::parse_from_str(trimmed, "%H:%M:%S"))
                        .or_else(|_| {
                            chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f")
                                .or_else(|_| {
                                    chrono::NaiveDateTime::parse_from_str(
                                        trimmed,
                                        "%Y-%m-%d %H:%M:%S",
                                    )
                                })
                                .map(|dt| dt.time())
                        })
                        .unwrap_or_else(|_| chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap())
                }
                _ => chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
            };
            let scale = (*s).min(7);
            let nbytes: usize = match scale {
                0..=2 => 3,
                3..=4 => 4,
                _ => 5,
            };
            let ticks = ticks_100ns_in_day(t) / 10_u64.pow(7 - scale as u32);
            buf.push(nbytes as u8);
            buf.extend_from_slice(&ticks.to_le_bytes()[..nbytes]);
        }
        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => {
            let dt = match val {
                SqlValue::DateTime2(dt) => *dt,
                SqlValue::Date(d) => d.and_hms_opt(0, 0, 0).unwrap(),
                _ => chrono::NaiveDate::from_ymd_opt(1970, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap(),
            };
            let days = days_since_0001_01_01(dt.date());
            let ticks = ticks_100ns_in_day(dt.time());
            buf.push(8);
            buf.extend_from_slice(&ticks.to_le_bytes()[..5]);
            buf.extend_from_slice(&days.to_le_bytes()[..3]);
        }
        SqlType::DateTimeOffset(_) => {
            let (dt, offset) = match val {
                SqlValue::DateTimeOffset { dt, offset_minutes } => (*dt, *offset_minutes),
                SqlValue::DateTime2(dt) => (*dt, 0),
                _ => (
                    chrono::NaiveDate::from_ymd_opt(1970, 1, 1)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap(),
                    0,
                ),
            };
            let days = days_since_0001_01_01(dt.date());
            let ticks = ticks_100ns_in_day(dt.time());
            buf.push(10);
            buf.extend_from_slice(&ticks.to_le_bytes()[..5]);
            buf.extend_from_slice(&days.to_le_bytes()[..3]);
            buf.extend_from_slice(&offset.to_le_bytes());
        }
        SqlType::SqlVariant => {
            let (base_ty, inner_val): (SqlType, &SqlValue) = match val {
                SqlValue::Variant { base_type, value } => ((**base_type).clone(), value.as_ref()),
                other => (other.default_type(), other),
            };
            if inner_val.is_null() {
                buf.extend_from_slice(&0_u32.to_le_bytes());
            } else {
                write_ssvariant_value(buf, &base_ty, inner_val);
            }
        }
    }
}

fn write_ssvariant_value(buf: &mut Vec<u8>, base_ty: &SqlType, val: &SqlValue) {
    let base_type_id: u8;
    let mut props: Vec<u8> = Vec::new();
    let mut data: Vec<u8> = Vec::new();

    match base_ty {
        SqlType::Bit => {
            base_type_id = 0x32;
            data.push(if val.as_bool().ok().flatten().unwrap_or(false) { 1 } else { 0 });
        }
        SqlType::TinyInt => {
            base_type_id = 0x30;
            data.push(val.as_i64().ok().flatten().unwrap_or(0) as u8);
        }
        SqlType::SmallInt => {
            base_type_id = 0x34;
            let v = val.as_i64().ok().flatten().unwrap_or(0) as i16;
            data.extend_from_slice(&v.to_le_bytes());
        }
        SqlType::Int | SqlType::Null => {
            base_type_id = 0x38;
            let v = val.as_i64().ok().flatten().unwrap_or(0) as i32;
            data.extend_from_slice(&v.to_le_bytes());
        }
        SqlType::BigInt => {
            base_type_id = 0x7F;
            let v = val.as_i64().ok().flatten().unwrap_or(0);
            data.extend_from_slice(&v.to_le_bytes());
        }
        SqlType::Real => {
            base_type_id = 0x3B;
            let f = match val {
                SqlValue::Real(r) => *r,
                SqlValue::Float(fl) => *fl as f32,
                other => other.to_display_string().parse().unwrap_or(0.0),
            };
            data.extend_from_slice(&f.to_le_bytes());
        }
        SqlType::Float => {
            base_type_id = 0x3E;
            let f = match val {
                SqlValue::Float(fl) => *fl,
                SqlValue::Real(r) => *r as f64,
                other => other.to_display_string().parse().unwrap_or(0.0),
            };
            data.extend_from_slice(&f.to_le_bytes());
        }
        SqlType::Decimal { precision, scale } => {
            base_type_id = 0x6C;
            let d = match val {
                SqlValue::Decimal(d) => d.rescale(*scale).unwrap_or(*d),
                other => SqlDecimal::parse(&other.to_display_string())
                    .and_then(|x| x.rescale(*scale))
                    .unwrap_or(SqlDecimal::zero(*scale)),
            };
            props.push((*precision).clamp(1, 38));
            props.push((*scale).min(38));
            data.push(if d.unscaled >= 0 { 1 } else { 0 });
            data.extend_from_slice(&d.unscaled.unsigned_abs().to_le_bytes());
        }
        SqlType::Money | SqlType::SmallMoney => {
            base_type_id = 0x6C;
            let d = match val {
                SqlValue::Decimal(d) => d.rescale(4).unwrap_or(*d),
                other => SqlDecimal::parse(&other.to_display_string())
                    .and_then(|x| x.rescale(4))
                    .unwrap_or(SqlDecimal::zero(4)),
            };
            props.push(19);
            props.push(4);
            data.push(if d.unscaled >= 0 { 1 } else { 0 });
            data.extend_from_slice(&d.unscaled.unsigned_abs().to_le_bytes());
        }
        SqlType::UniqueIdentifier => {
            base_type_id = 0x24;
            let bytes = match val {
                SqlValue::Guid(g) => *g,
                SqlValue::Binary(b) if b.len() == 16 => b.as_slice().try_into().unwrap(),
                other => pockettsql_types::parse_guid_str(&other.to_display_string()).unwrap_or([0; 16]),
            };
            data.extend_from_slice(&guid_to_bytes_le(bytes));
        }
        SqlType::Binary(_) | SqlType::VarBinary(_) => {
            base_type_id = 0xA5;
            props.extend_from_slice(&8000_u16.to_le_bytes());
            if let SqlValue::Binary(b) = val {
                data.extend_from_slice(&b[..b.len().min(8000)]);
            }
        }
        SqlType::Date => {
            base_type_id = 0x28;
            let d = match val {
                SqlValue::Date(d) => *d,
                SqlValue::DateTime2(dt) => dt.date(),
                _ => chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap(),
            };
            let days = days_since_0001_01_01(d);
            data.extend_from_slice(&days.to_le_bytes()[..3]);
        }
        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => {
            base_type_id = 0x2A;
            props.push(7);
            let dt = match val {
                SqlValue::DateTime2(dt) => *dt,
                SqlValue::Date(d) => d.and_hms_opt(0, 0, 0).unwrap(),
                _ => chrono::NaiveDate::from_ymd_opt(1970, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap(),
            };
            let days = days_since_0001_01_01(dt.date());
            let ticks = ticks_100ns_in_day(dt.time());
            data.extend_from_slice(&ticks.to_le_bytes()[..5]);
            data.extend_from_slice(&days.to_le_bytes()[..3]);
        }
        _ => {
            base_type_id = 0xE7;
            let s = val.to_display_string();
            let raw = encode_utf16le(&s);
            let len = raw.len().min(8000);
            props.extend_from_slice(&DEFAULT_COLLATION);
            props.extend_from_slice(&8000_u16.to_le_bytes());
            data.extend_from_slice(&raw[..len]);
        }
    }

    let total_len = (2 + props.len() + data.len()) as u32;
    buf.extend_from_slice(&total_len.to_le_bytes());
    buf.push(base_type_id);
    buf.push(props.len() as u8);
    buf.extend_from_slice(&props);
    buf.extend_from_slice(&data);
}

/// Writes a PLP payload split into chunks that never cross a TDS packet payload boundary (`max_body`),
/// preventing `Microsoft.Data.SqlClient` `TdsParserStateObject.TryReadChars` from reading past `_inBytesPacket`.
pub fn write_plp_bytes_aligned(buf: &mut Vec<u8>, raw: &[u8], max_body: usize) {
    let max_body = max_body.max(16);
    let total_len = raw.len() as u64;
    buf.extend_from_slice(&total_len.to_le_bytes());
    let mut off = 0usize;
    while off < raw.len() {
        let pos_after_hdr = (buf.len() + 4) % max_body;
        let avail_in_pkt = max_body - pos_after_hdr;
        let rem = raw.len() - off;
        let max_chunk = if avail_in_pkt <= 1 {
            1
        } else {
            avail_in_pkt & !1
        };
        let take = rem.min(max_chunk);
        buf.extend_from_slice(&(take as u32).to_le_bytes());
        buf.extend_from_slice(&raw[off..off + take]);
        off += take;
    }
    buf.extend_from_slice(&0_u32.to_le_bytes()); // PLP terminator
}

fn days_since_0001_01_01(d: chrono::NaiveDate) -> u32 {
    let epoch = chrono::NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
    (d - epoch).num_days().max(0) as u32
}

fn ticks_100ns_in_day(t: chrono::NaiveTime) -> u64 {
    let secs = t.num_seconds_from_midnight() as u64;
    let nanos = t.nanosecond() as u64;
    secs * 10_000_000 + (nanos / 100)
}

/// Zero-allocation encoder for `FastCellRef<'_>` streaming directly from SQLite `ValueRef` into `buf`.
pub fn encode_fast_cell_with_max_body(
    buf: &mut Vec<u8>,
    ty: &SqlType,
    cell: FastCellRef<'_>,
    max_body: usize,
) {
    use std::io::Write;

    if matches!(cell, FastCellRef::Null) {
        let is_plp = matches!(
            ty,
            SqlType::VarChar(None)
                | SqlType::NVarChar(None)
                | SqlType::VarBinary(None)
                | SqlType::Xml
                | SqlType::HierarchyId
                | SqlType::Geometry
                | SqlType::Geography
                | SqlType::Json
                | SqlType::Vector(_)
                | SqlType::UserDefined(_)
        );
        match ty {
            SqlType::Char(_)
            | SqlType::VarChar(Some(_))
            | SqlType::NChar(_)
            | SqlType::NVarChar(Some(_))
            | SqlType::Binary(_)
            | SqlType::VarBinary(Some(_))
            | SqlType::RowVersion => buf.extend_from_slice(&0xFFFF_u16.to_le_bytes()),
            SqlType::SqlVariant => buf.extend_from_slice(&0_u32.to_le_bytes()),
            _ if is_plp => buf.extend_from_slice(&0xFFFF_FFFF_FFFF_FFFF_u64.to_le_bytes()),
            _ => buf.push(0),
        }
        return;
    }

    if let FastCellRef::Owned(sv) = cell {
        write_type_value_with_max_body(buf, ty, &sv, max_body);
        return;
    }

    let mut stack_buf = [0u8; 64];
    match ty {
        SqlType::Bit => {
            let b = match cell {
                FastCellRef::Bit(b) => b,
                FastCellRef::Int(i) => i != 0,
                FastCellRef::Float(f) => f != 0.0,
                FastCellRef::Str(s) => s == "1" || s.eq_ignore_ascii_case("true"),
                _ => false,
            };
            buf.push(1);
            buf.push(u8::from(b));
        }
        SqlType::TinyInt => {
            let v = match cell {
                FastCellRef::Int(i) => i as u8,
                FastCellRef::Bit(b) => u8::from(b),
                FastCellRef::Float(f) => f as u8,
                _ => 0,
            };
            buf.push(1);
            buf.push(v);
        }
        SqlType::SmallInt => {
            let v = match cell {
                FastCellRef::Int(i) => i as i16,
                FastCellRef::Bit(b) => i16::from(b),
                FastCellRef::Float(f) => f as i16,
                _ => 0,
            };
            buf.push(2);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        SqlType::Int | SqlType::Null => {
            let v = match cell {
                FastCellRef::Int(i) => i as i32,
                FastCellRef::Bit(b) => i32::from(b),
                FastCellRef::Float(f) => f as i32,
                _ => 0,
            };
            buf.push(4);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        SqlType::BigInt => {
            let v = match cell {
                FastCellRef::Int(i) => i,
                FastCellRef::Bit(b) => i64::from(b),
                FastCellRef::Float(f) => f as i64,
                _ => 0,
            };
            buf.push(8);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        SqlType::Real => {
            let f = match cell {
                FastCellRef::Float(f) => f as f32,
                FastCellRef::Int(i) => i as f32,
                FastCellRef::Bit(true) => 1.0,
                _ => 0.0,
            };
            buf.push(4);
            buf.extend_from_slice(&f.to_le_bytes());
        }
        SqlType::Float => {
            let f = match cell {
                FastCellRef::Float(f) => f,
                FastCellRef::Int(i) => i as f64,
                FastCellRef::Bit(true) => 1.0,
                _ => 0.0,
            };
            buf.push(8);
            buf.extend_from_slice(&f.to_le_bytes());
        }
        SqlType::Decimal { scale, .. } => {
            let d = match cell {
                FastCellRef::Decimal(d) => d.rescale(*scale).unwrap_or(d),
                FastCellRef::Int(i) => SqlDecimal::from_i64(i)
                    .rescale(*scale)
                    .unwrap_or(SqlDecimal::zero(*scale)),
                _ => SqlDecimal::zero(*scale),
            };
            buf.push(17);
            buf.push(u8::from(d.unscaled >= 0));
            buf.extend_from_slice(&d.unscaled.unsigned_abs().to_le_bytes());
        }
        SqlType::Money | SqlType::SmallMoney => {
            let d = match cell {
                FastCellRef::Decimal(d) => d.rescale(4).unwrap_or(d),
                FastCellRef::Int(i) => SqlDecimal::from_i64(i)
                    .rescale(4)
                    .unwrap_or(SqlDecimal::zero(4)),
                _ => SqlDecimal::zero(4),
            };
            buf.push(17);
            buf.push(u8::from(d.unscaled >= 0));
            buf.extend_from_slice(&d.unscaled.unsigned_abs().to_le_bytes());
        }
        SqlType::UniqueIdentifier => {
            let bytes = match cell {
                FastCellRef::Guid(g) => g,
                FastCellRef::Bin(b) if b.len() == 16 => b.try_into().unwrap(),
                _ => [0; 16],
            };
            buf.push(16);
            buf.extend_from_slice(&guid_to_bytes_le(bytes));
        }
        SqlType::Char(_)
        | SqlType::VarChar(Some(_))
        | SqlType::NChar(_)
        | SqlType::NVarChar(Some(_)) => match cell {
            FastCellRef::Str(s) => write_text(buf, ty, s, max_body),
            FastCellRef::Int(i) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{i}");
                let pos = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..pos]).unwrap_or("");
                write_text(buf, ty, s, max_body);
            }
            FastCellRef::Float(f) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{f}");
                let pos = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..pos]).unwrap_or("");
                write_text(buf, ty, s, max_body);
            }
            _ => buf.extend_from_slice(&0_u16.to_le_bytes()),
        },
        SqlType::VarChar(None)
        | SqlType::NVarChar(None)
        | SqlType::Xml
        | SqlType::HierarchyId
        | SqlType::Geometry
        | SqlType::Geography
        | SqlType::Json
        | SqlType::Vector(_)
        | SqlType::UserDefined(_) => match cell {
            FastCellRef::Str(s) => write_text(buf, ty, s, max_body),
            FastCellRef::Int(i) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{i}");
                let pos = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..pos]).unwrap_or("");
                write_text(buf, ty, s, max_body);
            }
            _ => write_plp_bytes_aligned(buf, &[], max_body),
        },
        SqlType::Binary(_) | SqlType::VarBinary(Some(_)) | SqlType::RowVersion => {
            let raw = match cell {
                FastCellRef::Bin(b) => b,
                _ => &[],
            };
            let len = raw.len().min(8000);
            buf.extend_from_slice(&(len as u16).to_le_bytes());
            buf.extend_from_slice(&raw[..len]);
        }
        SqlType::VarBinary(None) => {
            let raw = match cell {
                FastCellRef::Bin(b) => b,
                _ => &[],
            };
            write_plp_bytes_aligned(buf, raw, max_body);
        }
        SqlType::Date => {
            let d = match cell {
                FastCellRef::Date(d) => d,
                FastCellRef::DateTime2(dt) => dt.date(),
                _ => chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap(),
            };
            let days = days_since_0001_01_01(d);
            buf.push(3);
            buf.extend_from_slice(&days.to_le_bytes()[..3]);
        }
        SqlType::Time(s) => {
            let t = match cell {
                FastCellRef::Time(t) => t,
                FastCellRef::DateTime2(dt) => dt.time(),
                _ => chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
            };
            let scale = (*s).min(7);
            let nbytes: usize = match scale {
                0..=2 => 3,
                3..=4 => 4,
                _ => 5,
            };
            let ticks = ticks_100ns_in_day(t) / 10_u64.pow(7 - scale as u32);
            buf.push(nbytes as u8);
            buf.extend_from_slice(&ticks.to_le_bytes()[..nbytes]);
        }
        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => {
            let dt = match cell {
                FastCellRef::DateTime2(dt) => dt,
                FastCellRef::Date(d) => d.and_hms_opt(0, 0, 0).unwrap(),
                _ => chrono::NaiveDate::from_ymd_opt(1970, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap(),
            };
            let days = days_since_0001_01_01(dt.date());
            let ticks = ticks_100ns_in_day(dt.time());
            buf.push(8);
            buf.extend_from_slice(&ticks.to_le_bytes()[..5]);
            buf.extend_from_slice(&days.to_le_bytes()[..3]);
        }
        SqlType::DateTimeOffset(_) => {
            let (dt, offset) = match cell {
                FastCellRef::DateTimeOffset { dt, offset_minutes } => (dt, offset_minutes),
                FastCellRef::DateTime2(dt) => (dt, 0),
                _ => (
                    chrono::NaiveDate::from_ymd_opt(1970, 1, 1)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap(),
                    0,
                ),
            };
            let days = days_since_0001_01_01(dt.date());
            let ticks = ticks_100ns_in_day(dt.time());
            buf.push(10);
            buf.extend_from_slice(&ticks.to_le_bytes()[..5]);
            buf.extend_from_slice(&days.to_le_bytes()[..3]);
            buf.extend_from_slice(&offset.to_le_bytes());
        }
        SqlType::SqlVariant => {
            match cell {
                FastCellRef::Int(i) => {
                    let v = SqlValue::BigInt(i);
                    write_type_value_with_max_body(buf, ty, &v, max_body);
                }
                FastCellRef::Float(f) => {
                    let v = SqlValue::Float(f);
                    write_type_value_with_max_body(buf, ty, &v, max_body);
                }
                FastCellRef::Str(s) => {
                    let v = match SqlValue::decode_variant_json(s) {
                        Some((bt, iv)) => SqlValue::Variant {
                            base_type: Box::new(bt),
                            value: Box::new(iv),
                        },
                        None => SqlValue::String(s.to_string()),
                    };
                    write_type_value_with_max_body(buf, ty, &v, max_body);
                }
                FastCellRef::Bin(b) => {
                    let v = SqlValue::Binary(b.to_vec());
                    write_type_value_with_max_body(buf, ty, &v, max_body);
                }
                FastCellRef::Owned(v) => {
                    write_type_value_with_max_body(buf, ty, &v, max_body);
                }
                _ => buf.extend_from_slice(&0_u32.to_le_bytes()),
            }
        }
    }
}

/// MS-TDS `TABNAME` (`0xA4`) token used in BROWSE mode / keyset cursors.
pub fn encode_tabname(buf: &mut Vec<u8>, parts: &[&str]) {
    buf.push(0xA4);
    let len_pos = buf.len();
    buf.extend_from_slice(&0_u16.to_le_bytes());
    let body_start = buf.len();
    buf.push(parts.len().min(4) as u8);
    for part in parts.iter().take(4) {
        write_us_varchar(buf, part);
    }
    let len_le = ((buf.len() - body_start) as u16).to_le_bytes();
    buf[len_pos] = len_le[0];
    buf[len_pos + 1] = len_le[1];
}

/// MS-TDS `COLINFO` (`0xA5`) token used alongside `TABNAME`.
/// Each entry: `(col_num, table_num, status, optional_base_col_name)`.
pub fn encode_colinfo(buf: &mut Vec<u8>, entries: &[(u8, u8, u8, Option<&str>)]) {
    buf.push(0xA5);
    let len_pos = buf.len();
    buf.extend_from_slice(&0_u16.to_le_bytes());
    let body_start = buf.len();
    for &(col_num, table_num, status, base_name) in entries {
        buf.push(col_num);
        buf.push(table_num);
        buf.push(status);
        if let Some(name) = base_name {
            write_b_varchar(buf, name);
        }
    }
    let len_le = ((buf.len() - body_start) as u16).to_le_bytes();
    buf[len_pos] = len_le[0];
    buf[len_pos + 1] = len_le[1];
}

#[cfg(test)]
mod tabname_colinfo_tests {
    use super::{encode_colinfo, encode_tabname};

    #[test]
    fn encodes_tabname_and_colinfo_tokens() {
        let mut buf = Vec::new();
        encode_tabname(&mut buf, &["dbo", "Users"]);
        assert_eq!(buf[0], 0xA4);
        let tlen = u16::from_le_bytes([buf[1], buf[2]]) as usize;
        assert_eq!(buf.len(), 3 + tlen);
        assert_eq!(buf[3], 2);

        let start = buf.len();
        encode_colinfo(&mut buf, &[(1, 1, 0x20, Some("Id")), (2, 1, 0x00, None)]);
        assert_eq!(buf[start], 0xA5);
        let clen = u16::from_le_bytes([buf[start + 1], buf[start + 2]]) as usize;
        assert_eq!(buf.len(), start + 3 + clen);
    }
}
