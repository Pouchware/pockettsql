use std::collections::HashMap;

use chrono::Datelike;
use pockettsql_engine::FastCellRef;
use pockettsql_types::{
    ColumnCryptoMeta, ColumnMeta, SqlError, SqlType, SqlValue, guid_to_bytes_le,
};

use pockettsql_types::collation::{DEFAULT_WIRE as DEFAULT_COLLATION, database_collation};

use crate::ansi::Page;
use crate::login7::encode_utf16le;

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

/// The client uses the collation for the text of its next requests.
pub fn encode_database_collation(buf: &mut Vec<u8>, new: &pockettsql_types::CollationInfo, old: Option<&pockettsql_types::CollationInfo>) {
    let old = old.map(|info| info.transport().0);
    encode_envchange_bytes(buf, 7, &new.transport().0, old.as_ref().map_or(&[], |bytes| &bytes[..]));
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
    encode_info_at(buf, number, state, class, msg, 1, "");
}

fn encode_info_at(buf: &mut Vec<u8>, number: i32, state: u8, class: u8, msg: &str, line: i32, procedure: &str) {
    buf.push(0xAB);
    let len_pos = buf.len();
    buf.extend_from_slice(&0_u16.to_le_bytes());
    let body_start = buf.len();
    buf.extend_from_slice(&number.to_le_bytes());
    buf.push(state);
    buf.push(class);
    write_us_varchar(buf, msg);
    write_b_varchar(buf, "pockettsql");
    write_b_varchar(buf, procedure);
    buf.extend_from_slice(&line.to_le_bytes());
    let len_le = ((buf.len() - body_start) as u16).to_le_bytes();
    buf[len_pos] = len_le[0];
    buf[len_pos + 1] = len_le[1];
}

pub(crate) fn encode_message(buf: &mut Vec<u8>, info: &SqlError) {
    encode_info_at(buf, info.number, info.state, info.severity, &info.message,
        info.shown_line(), info.procedure.as_deref().unwrap_or_default());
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
    write_b_varchar(buf, err.procedure.as_deref().unwrap_or_default());
    buf.extend_from_slice(&err.shown_line().to_le_bytes());
    let len_le = ((buf.len() - body_start) as u16).to_le_bytes();
    buf[len_pos] = len_le[0];
    buf[len_pos + 1] = len_le[1];
    let mut next = err.trailing_info.as_deref();
    while let Some(info) = next.take() {
        if info.severity > 10 {
            encode_error(buf, info);
        } else {
            encode_message(buf, info);
            next = info.trailing_info.as_deref();
        }
    }
    encode_termination_info(buf, err);
    if let Some(summary) = err.constraint_summary() {
        encode_error(buf, &summary);
        if err.number == 1505 {
            encode_info_at(buf, 3621, 0, 0, "The statement has been terminated.",
            err.shown_line(), err.procedure.as_deref().unwrap_or_default());
        }
    }
}

pub(crate) fn encode_termination_info(buf: &mut Vec<u8>, err: &SqlError) {
    // Runtime write failures carry a trailing INFO token in SqlException.Errors.
    // A scalar SELECT or user-raised error with the same number does not.
    use pockettsql_types::error::ErrorOrigin;
    if matches!(err.origin, ErrorOrigin::Attention { statement_terminated: true })
        || (err.origin == ErrorOrigin::ColumnRewrite && matches!(err.number, 241 | 245 | 1505 | 8114))
        || (matches!(err.origin, ErrorOrigin::Dml | ErrorOrigin::ColumnRewrite)
            && matches!(err.number, 214 | 220 | 232 | 6522 | 242 | 244 | 248 | 512 | 515 | 517 | 535..=537 | 547 | 550 | 1222 | 2601 | 2627 | 2628 | 8115 | 8134 | 8152 | 9809 | 9810 | 9812 | 9818..=9820 | 9828
                | 16917 | 16929 | 16931..=16933 | 16947)
            && err.is_raised_by_a_row())
    {
        encode_info_at(buf, 3621, 0, 0, "The statement has been terminated.",
            err.shown_line(), err.procedure.as_deref().unwrap_or_default());
    }
}

pub fn encode_done(buf: &mut Vec<u8>, token: u8, status: u16, cur_cmd: u16, row_count: u64) {
    buf.push(token);
    buf.extend_from_slice(&status.to_le_bytes());
    buf.extend_from_slice(&cur_cmd.to_le_bytes());
    buf.extend_from_slice(&row_count.to_le_bytes()); // 8 bytes in TDS 7.2+
}

fn fixed_result_type(col: &ColumnMeta) -> Option<u8> {
    if col.nullable || col.crypto_meta.is_some() {
        return None;
    }
    Some(match col.sql_type {
        SqlType::TinyInt => 0x30,
        SqlType::Bit => 0x32,
        SqlType::SmallInt => 0x34,
        SqlType::Int => 0x38,
        SqlType::BigInt => 0x7F,
        SqlType::Real => 0x3B,
        SqlType::Float => 0x3E,
        SqlType::Money => 0x3C,
        SqlType::SmallMoney => 0x7A,
        SqlType::DateTime => 0x3D,
        SqlType::SmallDateTime => 0x3A,
        _ => return None,
    })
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
        buf.extend_from_slice(&user_type(&col.sql_type).to_le_bytes()); // UserType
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
            // A length-prefixed wire type can encode NULL. Only the bound
            // result column determines whether it permits NULL.
            buf.extend_from_slice(&flags.to_le_bytes());
            if col.crypto_meta.is_some() {
                buf.push(0xA5);
                buf.extend_from_slice(&8000_u16.to_le_bytes());
            } else if let Some(id) = fixed_result_type(col) {
                buf.push(id);
            } else {
                let collation = col.collation.map_or(DEFAULT_COLLATION, |info| info.transport().0);
                write_type_info_with_collation(buf, &col.sql_type, collation);
            }
        }
        write_b_varchar(buf, &col.name);
    }
    if cols.last().is_some_and(ColumnMeta::is_row_state) {
        // Tell the client which column it does not show. The number has one byte.
        let entries: Vec<_> = cols.iter().zip(1_u32..)
            .map(|(col, at)| (at as u8, 0, if col.is_row_state() { 0x14 } else { 0 }, None)).collect();
        encode_colinfo(buf, &entries);
    }
}

pub fn write_type_info(buf: &mut Vec<u8>, ty: &SqlType) {
    write_type_info_with_collation(buf, ty, database_collation().transport().0);
}

fn write_type_info_with_collation(buf: &mut Vec<u8>, ty: &SqlType, collation: [u8; 5]) {
    match ty {
        SqlType::Text | SqlType::NText | SqlType::Image => {
            buf.push(ty.system_type_id());
            let max = if *ty == SqlType::NText { i32::MAX - 1 } else { i32::MAX };
            buf.extend_from_slice(&max.to_le_bytes());
            if *ty != SqlType::Image {
                buf.extend_from_slice(&collation);
            }
            buf.push(0); // No source table parts for the projected value.
        }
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
        SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale } => {
            buf.push(if matches!(ty, SqlType::Numeric { .. }) { 0x6C } else { 0x6A });
            buf.push(17);
            buf.push((*precision).clamp(1, 38));
            buf.push((*scale).min(38));
        }
        SqlType::Money | SqlType::SmallMoney => {
            buf.push(0x6E);
            buf.push(if *ty == SqlType::Money { 8 } else { 4 });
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
            buf.push(0xAD);
            buf.extend_from_slice(&8_u16.to_le_bytes());
        }
        SqlType::Date => {
            buf.push(0x28); // DATETYPE
        }
        SqlType::Time(s) => {
            buf.push(0x29); // TIMETYPE
            buf.push((*s).min(7));
        }
        SqlType::DateTime => buf.extend_from_slice(&[0x6F, 8]),
        SqlType::SmallDateTime => buf.extend_from_slice(&[0x6F, 4]),
        SqlType::DateTime2(s) => buf.extend_from_slice(&[0x2A, *s]),
        SqlType::DateTimeOffset(s) => buf.extend_from_slice(&[0x2B, *s]),
        SqlType::Xml => {
            buf.push(0xF1); // XMLTYPE
            buf.push(0x00); // SchemaPresent = 0
        }
        SqlType::SqlVariant => {
            buf.push(0x62); // SSVARIANT
            buf.extend_from_slice(&8009_u32.to_le_bytes());
        }
        SqlType::HierarchyId | SqlType::Geometry | SqlType::Geography => {
            let (length, class) = match ty {
                SqlType::HierarchyId => (892_u16, "SqlHierarchyId"),
                SqlType::Geometry => (0xFFFF, "SqlGeometry"),
                _ => (0xFFFF, "SqlGeography"),
            };
            buf.push(0xF0); // UDTTYPE
            buf.extend_from_slice(&length.to_le_bytes());
            pockettsql_types::hierarchy::with_database(|name| write_b_varchar(buf, name));
            write_b_varchar(buf, "sys");
            write_b_varchar(buf, ty.sql_server_name());
            write_us_varchar(buf, &format!("Microsoft.SqlServer.Types.{class}, Microsoft.SqlServer.Types, Version=11.0.0.0, Culture=neutral, PublicKeyToken=89845dcd8080cc91"));
        }
        SqlType::Json
        | SqlType::Vector(_)
        | SqlType::UserDefined(_) => {
            buf.push(0xE7); // NVARCHAR(MAX) wire representation
            buf.extend_from_slice(&0xFFFF_u16.to_le_bytes());
            buf.extend_from_slice(&DEFAULT_COLLATION);
        }
    }
}

pub const DEFAULT_TDS_MAX_BODY: usize = 4088;

pub fn encode_row(buf: &mut Vec<u8>, cols: &[ColumnMeta], values: &[SqlValue]) -> Result<(), SqlError> {
    encode_row_with_max_body(buf, cols, values, DEFAULT_TDS_MAX_BODY)?;
    Ok(())
}

pub fn encode_row_with_max_body(
    buf: &mut Vec<u8>,
    cols: &[ColumnMeta],
    values: &[SqlValue],
    max_body: usize,
) -> Result<(), SqlError> {
    if cols.len() != values.len() {
        return Err(SqlError::internal("TDS row length differs from column metadata."));
    }
    buf.push(0xD1); // ROW token
    for (col, val) in cols.iter().zip(values.iter()) {
        if col.crypto_meta.is_some() {
            write_type_value_with_max_body(buf, &SqlType::VarBinary(Some(8000)), val, max_body)?;
        } else {
            let page = col.collation.map_or_else(latin1, |info| info.transport().1);
            write_cell(buf, &col.sql_type, val, max_body, fixed_result_type(col).is_some(), page)?;
        }
    }
    Ok(())
}

pub fn encode_return_status(buf: &mut Vec<u8>, status: i32) {
    buf.push(0x79); // RETURNSTATUS
    buf.extend_from_slice(&status.to_le_bytes());
}

pub fn encode_return_value(buf: &mut Vec<u8>, name: &str, ty: &SqlType, val: &SqlValue) -> Result<(), SqlError> {
    encode_return_value_with_max_body(buf, name, ty, val, DEFAULT_TDS_MAX_BODY)?;
    Ok(())
}

/// Only the user type tells a row version from another binary(8).
fn user_type(ty: &SqlType) -> u32 {
    if *ty == SqlType::RowVersion { 80 } else { 0 }
}

pub fn encode_return_value_with_max_body(
    buf: &mut Vec<u8>,
    name: &str,
    ty: &SqlType,
    val: &SqlValue,
    max_body: usize,
) -> Result<(), SqlError> {
    buf.push(0xAC); // RETURNVALUE
    buf.extend_from_slice(&0_u16.to_le_bytes()); // ParamOrdinal
    write_b_varchar(buf, name);
    buf.push(if name.is_empty() { 0x02 } else { 0x01 }); // UDF return or named output
    buf.extend_from_slice(&user_type(ty).to_le_bytes()); // UserType
    buf.extend_from_slice(&0x0001_u16.to_le_bytes()); // Flags (nullable)
    write_type_info(buf, ty);
    write_type_value_with_max_body(buf, ty, val, max_body)?;
    Ok(())
}

fn latin1() -> Page {
    Some(pockettsql_types::CodePage::latin1())
}

fn database_page() -> Page {
    database_collation().transport().1
}

fn write_text(buf: &mut Vec<u8>, ty: &SqlType, text: &str, max_body: usize, page: Page) {
    match ty {
        SqlType::VarChar(None) => write_plp_bytes_aligned(buf, &crate::ansi::encode(text, page), max_body),
        SqlType::Char(_) | SqlType::VarChar(Some(_)) => {
            let encoded = crate::ansi::encode(text, page);
            let len = encoded.len().min(8000);
            buf.extend_from_slice(&(len as u16).to_le_bytes());
            buf.extend_from_slice(&encoded[..len]);
        }
        SqlType::NChar(_) | SqlType::NVarChar(Some(_)) => write_str_utf16le_varlen(buf, text, 8000),
        _ => write_str_utf16le_plp_aligned(buf, text, max_body),
    }
}

// Normal rows, output parameters and variants share the same checked
// conversion. Variants carry the base type instead of a length byte.
fn write_numeric(buf: &mut Vec<u8>, ty: &SqlType, value: &SqlValue, omit_length: bool) -> Result<u8, SqlError> {
    let value = value.coerce_numeric(ty)?;
    let mut emit = |id, bytes: &[u8]| {
        if !omit_length { buf.push(bytes.len() as u8); }
        buf.extend_from_slice(bytes);
        Ok(id)
    };
    match value {
        SqlValue::Bit(b) => emit(0x32, &[u8::from(b)]),
        SqlValue::TinyInt(n) => emit(0x30, &[n]),
        SqlValue::SmallInt(n) => emit(0x34, &n.to_le_bytes()),
        SqlValue::Int(n) => emit(0x38, &n.to_le_bytes()),
        SqlValue::BigInt(n) => emit(0x7F, &n.to_le_bytes()),
        SqlValue::Real(n) => emit(0x3B, &n.to_le_bytes()),
        SqlValue::Float(n) => emit(0x3E, &n.to_le_bytes()),
        SqlValue::Decimal(d) if *ty == SqlType::SmallMoney => {
            let n = i32::try_from(d.unscaled).map_err(|_| SqlError::arithmetic_overflow("smallmoney"))?;
            emit(0x7A, &n.to_le_bytes())
        }
        SqlValue::Decimal(d) if *ty == SqlType::Money => {
            let n = i64::try_from(d.unscaled).map_err(|_| SqlError::arithmetic_overflow("money"))?;
            // TDS MONEY sends the high 32-bit word first, little endian within each word.
            emit(0x3C, &n.rotate_left(32).to_le_bytes())
        }
        SqlValue::Decimal(d) => {
            let mut bytes = [0; 17];
            bytes[0] = u8::from(d.unscaled >= 0);
            bytes[1..].copy_from_slice(&d.unscaled.unsigned_abs().to_le_bytes());
            emit(if matches!(ty, SqlType::Numeric { .. }) { 0x6C } else { 0x6A }, &bytes)
        }
        _ => Err(SqlError::internal("Expected a non-null numeric value.")),
    }
}

fn write_binary(buf: &mut Vec<u8>, ty: &SqlType, raw: &[u8], max_body: usize) -> Result<(), SqlError> {
    let limit = match ty {
        SqlType::VarBinary(None) => {
            write_plp_bytes_aligned(buf, raw, max_body);
            return Ok(());
        }
        SqlType::Binary(n) | SqlType::VarBinary(Some(n)) => (*n).clamp(1, 8000),
        SqlType::RowVersion => 8,
        _ => return Err(SqlError::internal("Unexpected binary type.")),
    };
    if raw.len() > usize::from(limit) {
        return Err(SqlError::internal("Binary payload exceeds declared width."));
    }
    buf.extend_from_slice(&(raw.len() as u16).to_le_bytes());
    buf.extend_from_slice(raw);
    Ok(())
}

fn write_time(buf: &mut Vec<u8>, ty: &SqlType, t: chrono::NaiveTime) -> Result<(), SqlError> {
    let dt = chrono::NaiveDate::from_ymd_opt(1900, 1, 1).unwrap().and_time(t);
    crate::temporal::encode(buf, ty, dt, 0, false)
}

pub fn write_type_value(buf: &mut Vec<u8>, ty: &SqlType, val: &SqlValue) -> Result<(), SqlError> {
    write_type_value_with_max_body(buf, ty, val, DEFAULT_TDS_MAX_BODY)?;
    Ok(())
}

pub fn write_type_value_with_max_body(
    buf: &mut Vec<u8>,
    ty: &SqlType,
    val: &SqlValue,
    max_body: usize,
) -> Result<(), SqlError> {
    write_cell(buf, ty, val, max_body, false, database_page())
}

fn write_cell(
    buf: &mut Vec<u8>, ty: &SqlType, val: &SqlValue, max_body: usize, fixed: bool, page: Page,
) -> Result<(), SqlError> {
    if fixed && matches!(val, SqlValue::Null) {
        return Err(SqlError::internal("NULL in a fixed-width TDS result column."));
    }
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
        return Ok(());
    }

    match ty {
        SqlType::Text | SqlType::NText | SqlType::Image => {
            // Legacy LOB rows carry a text pointer and timestamp, then a
            // four-byte length. No updatable pointer is exposed.
            buf.push(16);
            buf.extend_from_slice(&[0; 24]);
            let offset = buf.len();
            buf.extend_from_slice(&[0; 4]);
            match (ty, val) {
                (SqlType::Text, SqlValue::String(s)) => buf.extend_from_slice(&crate::ansi::encode(s, page)),
                (SqlType::NText, SqlValue::String(s)) => buf.extend(s.encode_utf16().flat_map(u16::to_le_bytes)),
                (SqlType::Image, SqlValue::Binary(b)) => buf.extend_from_slice(b),
                _ => return Err(SqlError::internal("Invalid legacy LOB value.")),
            }
            let len = i32::try_from(buf.len() - offset - 4)
                .map_err(|_| SqlError::internal("Legacy LOB exceeds TDS size limit."))?;
            buf[offset..offset + 4].copy_from_slice(&len.to_le_bytes());
        }
        SqlType::Bit | SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::Null
        | SqlType::BigInt | SqlType::Real | SqlType::Float | SqlType::Decimal { .. } | SqlType::Numeric { .. }
        | SqlType::Money | SqlType::SmallMoney => {
            write_numeric(buf, ty, val, fixed)?;
        }
        SqlType::UniqueIdentifier => {
            let bytes = match val {
                SqlValue::Guid(g) => *g,
                SqlValue::Binary(b) if b.len() == 16 => b.as_slice().try_into().unwrap(),
                other => pockettsql_types::parse_guid_str(&other.to_display_string())?,
            };
            buf.push(16);
            buf.extend_from_slice(&guid_to_bytes_le(bytes));
        }
        SqlType::Char(_) | SqlType::VarChar(Some(_)) | SqlType::NChar(_) | SqlType::NVarChar(Some(_)) => {
            if let SqlValue::String(s) = val {
                write_text(buf, ty, s, max_body, page);
            } else {
                let s = val.to_display_string();
                write_text(buf, ty, &s, max_body, page);
            }
        }
        SqlType::VarChar(None)
        | SqlType::NVarChar(None)
        | SqlType::Xml
        | SqlType::Json
        | SqlType::Vector(_)
        | SqlType::UserDefined(_) => {
            if let SqlValue::String(s) = val {
                write_text(buf, ty, s, max_body, page);
            } else {
                let s = val.to_display_string();
                write_text(buf, ty, &s, max_body, page);
            }
        }
        SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::RowVersion => {
            let SqlValue::Binary(raw) = val else {
                return Err(SqlError::internal("Expected binary value."));
            };
            write_binary(buf, ty, raw, max_body)?;
        }
        SqlType::HierarchyId | SqlType::Geometry | SqlType::Geography => {
            let SqlValue::Binary(raw) = val else {
                return Err(SqlError::internal("Expected the bytes of a CLR type."));
            };
            write_plp_bytes_aligned(buf, raw, max_body);
        }
        SqlType::Date => {
            let d = match val {
                SqlValue::Date(d) => *d,
                SqlValue::DateTime2(dt) => dt.date(),
                _ => return Err(SqlError::internal("Invalid DATE cell.")),
            };
            let days = days_since_0001_01_01(d)?;
            buf.push(3);
            buf.extend_from_slice(&days.to_le_bytes()[..3]);
        }
        SqlType::Time(_) => {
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
                        .map_err(|_| SqlError::internal("Invalid TIME text."))?
                }
                _ => return Err(SqlError::internal("Invalid TIME cell.")),
            };
            write_time(buf, ty, t)?;
        }
        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => {
            let dt = match val {
                SqlValue::DateTime2(dt) => *dt,
                SqlValue::Date(d) => d.and_hms_opt(0, 0, 0).unwrap(),
                _ => return Err(SqlError::internal("Invalid datetime cell.")),
            };
            crate::temporal::encode(buf, ty, dt, 0, fixed)?;
        }
        SqlType::DateTimeOffset(_) => {
            let (dt, offset) = match val {
                SqlValue::DateTimeOffset { dt, offset_minutes } => (*dt, *offset_minutes),
                SqlValue::DateTime2(dt) => (*dt, 0),
                _ => return Err(SqlError::internal("Invalid datetimeoffset cell.")),
            };
            crate::temporal::encode(buf, ty, dt, offset, false)?;
        }
        SqlType::SqlVariant => {
            let (base_ty, inner_val): (SqlType, &SqlValue) = match val {
                SqlValue::Variant { base_type, value } => ((**base_type).clone(), value.as_ref()),
                other => (other.default_type(), other),
            };
            if inner_val.is_null() {
                buf.extend_from_slice(&0_u32.to_le_bytes());
            } else {
                write_ssvariant_value(buf, &base_ty, inner_val)?;
            }
        }
    }
    Ok(())
}

fn write_ssvariant_value(buf: &mut Vec<u8>, base_ty: &SqlType, val: &SqlValue) -> Result<(), SqlError> {
    let base_type_id: u8;
    let mut props: Vec<u8> = Vec::new();
    let mut data: Vec<u8> = Vec::new();

    match base_ty {
        SqlType::Bit | SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::Null
        | SqlType::BigInt | SqlType::Real | SqlType::Float | SqlType::Decimal { .. } | SqlType::Numeric { .. }
        | SqlType::Money | SqlType::SmallMoney => {
            base_type_id = write_numeric(&mut data, base_ty, val, true)?;
            if let SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale } = base_ty {
                props.extend_from_slice(&[*precision, *scale]);
            }
        }
        SqlType::UniqueIdentifier => {
            base_type_id = 0x24;
            let bytes = match val {
                SqlValue::Guid(g) => *g,
                SqlValue::Binary(b) if b.len() == 16 => b.as_slice().try_into().unwrap(),
                other => pockettsql_types::parse_guid_str(&other.to_display_string())?,
            };
            data.extend_from_slice(&guid_to_bytes_le(bytes));
        }
        SqlType::Binary(_) | SqlType::VarBinary(_) => {
            base_type_id = if matches!(base_ty, SqlType::Binary(_)) { 0xAD } else { 0xA5 };
            props.extend_from_slice(&base_ty.max_length_bytes().to_le_bytes());
            let SqlValue::Binary(b) = val else {
                return Err(SqlError::internal("Invalid binary variant."));
            };
            data.extend_from_slice(b);
        }
        SqlType::Date => {
            base_type_id = 0x28;
            let d = match val {
                SqlValue::Date(d) => *d,
                SqlValue::DateTime2(dt) => dt.date(),
                _ => return Err(SqlError::internal("Invalid DATE cell.")),
            };
            let days = days_since_0001_01_01(d)?;
            data.extend_from_slice(&days.to_le_bytes()[..3]);
        }
        SqlType::Time(_) | SqlType::DateTime | SqlType::SmallDateTime
        | SqlType::DateTime2(_) | SqlType::DateTimeOffset(_) => {
            let (id, scale) = match base_ty {
                SqlType::Time(s) => (0x29, *s),
                SqlType::DateTimeOffset(s) => (0x2B, *s),
                SqlType::DateTime2(s) => (0x2A, *s),
                SqlType::DateTime => (0x3D, 0),
                _ => (0x3A, 0),
            };
            base_type_id = id;
            if id != 0x3D && id != 0x3A { props.push(scale); }
            let (dt, offset) = match val {
                SqlValue::DateTime2(dt) => (*dt, 0),
                SqlValue::Date(d) => (d.and_hms_opt(0, 0, 0).unwrap(), 0),
                SqlValue::DateTimeOffset { dt, offset_minutes } => (*dt, *offset_minutes),
                _ => return Err(SqlError::internal("Invalid temporal variant.")),
            };
            crate::temporal::encode(&mut data, base_ty, dt, offset, true)?;
        }
        SqlType::Char(_) | SqlType::VarChar(Some(_)) | SqlType::NChar(_) | SqlType::NVarChar(Some(_)) => {
            base_type_id = match base_ty {
                SqlType::Char(_) => 0xAF,
                SqlType::VarChar(_) => 0xA7,
                SqlType::NChar(_) => 0xEF,
                _ => 0xE7,
            };
            let SqlValue::String(s) = val else {
                return Err(SqlError::internal("Invalid character variant."));
            };
            props.extend_from_slice(&database_collation().transport().0);
            props.extend_from_slice(&base_ty.max_length_bytes().to_le_bytes());
            if matches!(base_ty, SqlType::Char(_) | SqlType::VarChar(_)) {
                data.extend_from_slice(&crate::ansi::encode(s, database_page()));
            } else {
                data = encode_utf16le(s);
            }
        }
        _ => return Err(SqlError::internal("Unsupported sql_variant base type.")),
    }
    if (base_ty.is_string() || base_ty.is_binary())
        && !usize::try_from(base_ty.max_length_bytes()).is_ok_and(|limit| data.len() <= limit)
    {
        return Err(SqlError::internal("Invalid sql_variant payload length."));
    }

    let total_len = (2 + props.len() + data.len()) as u32;
    buf.extend_from_slice(&total_len.to_le_bytes());
    buf.push(base_type_id);
    buf.push(props.len() as u8);
    buf.extend_from_slice(&props);
    buf.extend_from_slice(&data);
    Ok(())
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

fn days_since_0001_01_01(d: chrono::NaiveDate) -> Result<u32, SqlError> {
    if !(1..=9999).contains(&d.year()) {
        return Err(SqlError::conversion_failed(&d.to_string(), "date"));
    }
    Ok((d.num_days_from_ce() - 1) as u32)
}

/// Borrow SQLite text and binary directly. Stack values share the normal
/// encoder so a representation mismatch cannot become an empty cell.
pub fn encode_fast_cell_with_max_body(
    buf: &mut Vec<u8>,
    ty: &SqlType,
    cell: FastCellRef<'_>,
    max_body: usize,
) -> Result<(), SqlError> {
    encode_fast_cell(buf, ty, cell, max_body, false, database_page())
}

pub fn encode_fast_column_with_max_body(
    buf: &mut Vec<u8>, col: &ColumnMeta, cell: FastCellRef<'_>, max_body: usize,
) -> Result<(), SqlError> {
    let ty = if col.crypto_meta.is_some() { &SqlType::VarBinary(Some(8000)) } else { &col.sql_type };
    let page = col.collation.map_or_else(latin1, |info| info.transport().1);
    encode_fast_cell(buf, ty, cell, max_body, fixed_result_type(col).is_some(), page)
}

fn encode_fast_cell(
    buf: &mut Vec<u8>, ty: &SqlType, cell: FastCellRef<'_>, max_body: usize, fixed: bool, page: Page,
) -> Result<(), SqlError> {
    let value = match cell {
        FastCellRef::Null => SqlValue::Null,
        FastCellRef::Owned(value) => value,
        FastCellRef::Bit(b) => SqlValue::Bit(b),
        FastCellRef::Int(n) => SqlValue::BigInt(n),
        FastCellRef::Float(n) => SqlValue::Float(n),
        FastCellRef::Decimal(d) => SqlValue::Decimal(d),
        FastCellRef::Guid(g) => SqlValue::Guid(g),
        FastCellRef::Date(d) => SqlValue::Date(d),
        FastCellRef::DateTime2(dt) => SqlValue::DateTime2(dt),
        FastCellRef::DateTimeOffset { dt, offset_minutes } => SqlValue::DateTimeOffset { dt, offset_minutes },
        FastCellRef::Time(t) if matches!(ty, SqlType::Time(_)) => {
            return write_time(buf, ty, t);
        }
        FastCellRef::Time(_) => return Err(SqlError::internal("Unexpected TIME cell.")),
        FastCellRef::Str(s) => match ty {
            SqlType::Char(_) | SqlType::VarChar(_) | SqlType::NChar(_) | SqlType::NVarChar(_)
            | SqlType::Xml
            | SqlType::Json | SqlType::Vector(_) | SqlType::UserDefined(_) => {
                write_text(buf, ty, s, max_body, page);
                return Ok(());
            }
            SqlType::SqlVariant => match SqlValue::decode_variant_json(s) {
                Some((bt, iv)) => SqlValue::Variant { base_type: Box::new(bt), value: Box::new(iv) },
                None => SqlValue::String(s.to_owned()),
            },
            SqlType::UniqueIdentifier => SqlValue::Guid(pockettsql_types::parse_guid_str(s)?),
            ty if ty.is_clr() => pockettsql_types::clr::parse(ty, s)?,
            _ => SqlValue::String(s.to_owned()),
        },
        FastCellRef::Bin(b) => match ty {
            SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::RowVersion => {
                return write_binary(buf, ty, b, max_body);
            }
            SqlType::UniqueIdentifier if b.len() == 16 => SqlValue::Guid(b.try_into().unwrap()),
            _ => SqlValue::Binary(b.to_vec()),
        },
    };
    write_cell(buf, ty, &value, max_body, fixed, page)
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

#[cfg(test)]
mod cell_tests {
    use super::*;

    #[test]
    fn result_flags_and_payloads_agree_on_fixed_and_nullable_columns() {
        let cols = [
            ColumnMeta::new("", SqlType::Int, false, true),
            ColumnMeta::new("", SqlType::Int, true, false),
        ];
        let mut buf = Vec::new();
        encode_colmetadata(&mut buf, &cols);
        assert_eq!(buf, [
            0x81, 2, 0,
            0, 0, 0, 0, 0x18, 0, 0x38, 0,
            0, 0, 0, 0, 9, 0, 0x26, 4, 0,
        ]);
        buf.clear();
        encode_row(&mut buf, &cols, &[SqlValue::Int(5), SqlValue::Int(7)]).unwrap();
        assert_eq!(buf, [0xD1, 5, 0, 0, 0, 4, 7, 0, 0, 0]);
        let mut fast = vec![0xD1];
        for (col, n) in cols.iter().zip([5, 7]) {
            encode_fast_column_with_max_body(&mut fast, col, FastCellRef::Int(n), 4096).unwrap();
        }
        assert_eq!(fast, buf);
        assert!(encode_row(&mut buf, &cols, &[SqlValue::Null, SqlValue::Null]).is_err());
    }

    #[test]
    fn invalid_cells_never_synthesize_a_value() {
        for ty in [
            SqlType::UniqueIdentifier, SqlType::Time(3), SqlType::Date,
            SqlType::DateTime2(7), SqlType::DateTimeOffset(7), SqlType::Binary(3),
        ] {
            let mut buf = Vec::new();
            assert!(write_type_value(&mut buf, &ty, &SqlValue::Int(12)).is_err());
            assert!(encode_fast_cell_with_max_body(&mut buf, &ty, FastCellRef::Int(12), 4096).is_err());
            assert!(buf.is_empty());
        }
        let mut buf = Vec::new();
        let ty = SqlType::VarBinary(Some(2));
        assert!(encode_fast_cell_with_max_body(&mut buf, &ty, FastCellRef::Bin(&[1, 2, 3]), 4096).is_err());
        assert!(buf.is_empty());
    }
}
