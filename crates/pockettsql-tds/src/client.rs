use std::time::Duration;

use chrono::{NaiveDate, NaiveTime};
use pockettsql_types::{ColumnMeta, ResultSet, SqlDecimal, SqlError, SqlType, SqlValue};
use tokio::net::TcpStream;

use crate::login7::decode_utf16le;
use crate::packet::{PacketType, read_tds_message, write_tds_message};
use crate::prelogin::ENCRYPT_OFF;

#[derive(Debug, Clone)]
enum WireColKind {
    Fixed(u8),
    Var1Byte,
    Var2Byte,
    Plp,
}

#[derive(Debug, Clone)]
struct WireCol {
    meta: ColumnMeta,
    type_id: u8,
    kind: WireColKind,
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

fn build_prelogin_plain() -> Vec<u8> {
    vec![0x01, 0x00, 0x06, 0x00, 0x01, 0xFF, ENCRYPT_OFF]
}

fn build_login7_plain(user: &str, password: &str, db: &str) -> Vec<u8> {
    let mut fixed = vec![0u8; 94];
    fixed[4..8].copy_from_slice(&0x7400_0004_u32.to_le_bytes()); // TDS 7.4
    fixed[8..12].copy_from_slice(&4096_u32.to_le_bytes());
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
    append_utf16(36, "pockettsql-linked", false); // HostName
    append_utf16(40, user, false);
    append_utf16(44, password, true);
    append_utf16(48, "pockettsql-linked", false);
    append_utf16(52, "pockettsql-server", false);
    append_utf16(68, db, false);
    let total = (94 + tail.len()) as u32;
    fixed[0..4].copy_from_slice(&total.to_le_bytes());
    fixed.extend_from_slice(&tail);
    fixed
}

fn build_sql_batch(sql: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + sql.len() * 2);
    payload.extend_from_slice(&4_u32.to_le_bytes());
    for u in sql.encode_utf16() {
        payload.extend_from_slice(&u.to_le_bytes());
    }
    payload
}

pub async fn tds_query_plain(
    data_source: &str,
    user: &str,
    password: &str,
    db: &str,
    sql: &str,
) -> Result<ResultSet, SqlError> {
    let target = parse_data_source(data_source);
    let mut stream = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(&target))
        .await
        .map_err(|_| SqlError::internal(format!("Linked server connection timeout to '{target}'.")))?
        .map_err(|e| SqlError::internal(format!("Linked server connection failed to '{target}': {e}")))?;

    write_tds_message(
        &mut stream,
        PacketType::PreLogin,
        0,
        4096,
        &build_prelogin_plain(),
    )
    .await
    .map_err(|e| SqlError::internal(format!("Linked server prelogin send failed: {e}")))?;
    let _ = read_tds_message(&mut stream)
        .await
        .map_err(|e| SqlError::internal(format!("Linked server prelogin read failed: {e}")))?
        .ok_or_else(|| SqlError::internal("Linked server closed during PRELOGIN."))?;

    let login_pkt = build_login7_plain(user, password, db);
    write_tds_message(&mut stream, PacketType::Login7, 0, 4096, &login_pkt)
        .await
        .map_err(|e| SqlError::internal(format!("Linked server login send failed: {e}")))?;
    let (_, _, login_resp) = read_tds_message(&mut stream)
        .await
        .map_err(|e| SqlError::internal(format!("Linked server login read failed: {e}")))?
        .ok_or_else(|| SqlError::internal("Linked server closed during LOGIN7."))?;
    parse_login_response(&login_resp)?;

    let batch_pkt = build_sql_batch(sql);
    write_tds_message(&mut stream, PacketType::SqlBatch, 0, 4096, &batch_pkt)
        .await
        .map_err(|e| SqlError::internal(format!("Linked server query send failed: {e}")))?;

    let (_, _, query_resp) = tokio::time::timeout(Duration::from_secs(30), read_tds_message(&mut stream))
        .await
        .map_err(|_| SqlError::internal("Linked server query timed out."))?
        .map_err(|e| SqlError::internal(format!("Linked server query read failed: {e}")))?
        .ok_or_else(|| SqlError::internal("Linked server closed connection during query."))?;

    parse_query_response(&query_resp)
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
            0xAB | 0xE3 => {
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
        return Err(SqlError::internal("Linked server login failed (missing LOGINACK)."));
    }
    Ok(())
}

fn parse_query_response(buf: &[u8]) -> Result<ResultSet, SqlError> {
    let mut pos = 0usize;
    let mut wire_cols: Vec<WireCol> = Vec::new();
    let mut rows: Vec<Vec<SqlValue>> = Vec::new();

    while pos < buf.len() {
        let tok = buf[pos];
        pos += 1;
        match tok {
            0x81 => {
                wire_cols = read_colmetadata(buf, &mut pos)?;
            }
            0xD1 => {
                let mut row = Vec::with_capacity(wire_cols.len());
                for wc in &wire_cols {
                    row.push(read_col_value(buf, &mut pos, wc)?);
                }
                rows.push(row);
            }
            0xAA => {
                return Err(read_error_token(buf, &mut pos)?);
            }
            0xAB | 0xE3 | 0xA9 => {
                let len = read_u16(buf, &mut pos)? as usize;
                pos = pos.saturating_add(len).min(buf.len());
            }
            0x79 => {
                pos = pos.saturating_add(4).min(buf.len());
            }
            0xFD..=0xFF => {
                pos = pos.saturating_add(12).min(buf.len());
            }
            other => {
                return Err(SqlError::internal(format!(
                    "Unsupported token 0x{other:02X} in linked server TDS stream"
                )));
            }
        }
    }

    Ok(ResultSet {
        columns: wire_cols.into_iter().map(|c| c.meta).collect(),
        rows,
    })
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
        let (sql_type, kind) = match type_id {
            0x30 => (SqlType::TinyInt, WireColKind::Fixed(1)),
            0x32 => (SqlType::Bit, WireColKind::Fixed(1)),
            0x34 => (SqlType::SmallInt, WireColKind::Fixed(2)),
            0x38 => (SqlType::Int, WireColKind::Fixed(4)),
            0x3B => (SqlType::Real, WireColKind::Fixed(4)),
            0x3E => (SqlType::Float, WireColKind::Fixed(8)),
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
            0x6A | 0x6C => {
                let _mlen = read_u8(buf, pos)?;
                let precision = read_u8(buf, pos)?;
                let scale = read_u8(buf, pos)?;
                (SqlType::Decimal { precision, scale }, WireColKind::Var1Byte)
            }
            0x24 => {
                let _ = read_u8(buf, pos)?;
                (SqlType::UniqueIdentifier, WireColKind::Var1Byte)
            }
            0x28 => (SqlType::Date, WireColKind::Var1Byte),
            0x29 => {
                let scale = read_u8(buf, pos)?;
                (SqlType::Time(scale), WireColKind::Var1Byte)
            }
            0x2A => {
                let scale = read_u8(buf, pos)?;
                (SqlType::DateTime2(scale), WireColKind::Var1Byte)
            }
            0x2B => {
                let scale = read_u8(buf, pos)?;
                (SqlType::DateTimeOffset(scale), WireColKind::Var1Byte)
            }
            0xE7 | 0xEF => {
                let mlen = read_u16(buf, pos)?;
                *pos = pos.saturating_add(5).min(buf.len());
                if mlen == 0xFFFF {
                    (SqlType::NVarChar(None), WireColKind::Plp)
                } else {
                    (SqlType::NVarChar(Some(mlen / 2)), WireColKind::Var2Byte)
                }
            }
            0xA7 | 0xAF => {
                let mlen = read_u16(buf, pos)?;
                *pos = pos.saturating_add(5).min(buf.len());
                if mlen == 0xFFFF {
                    (SqlType::VarChar(None), WireColKind::Plp)
                } else {
                    (SqlType::VarChar(Some(mlen)), WireColKind::Var2Byte)
                }
            }
            0xA5 | 0xAD => {
                let mlen = read_u16(buf, pos)?;
                if mlen == 0xFFFF {
                    (SqlType::VarBinary(None), WireColKind::Plp)
                } else {
                    (SqlType::VarBinary(Some(mlen)), WireColKind::Var2Byte)
                }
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
            0x62 => {
                let _mlen = read_u32(buf, pos)?;
                (SqlType::NVarChar(None), WireColKind::Plp)
            }
            other => {
                return Err(SqlError::internal(format!(
                    "Unsupported column wire type 0x{other:02X} in linked server result"
                )));
            }
        };
        let col_name = read_b_varchar(buf, pos)?;
        cols.push(WireCol {
            meta: ColumnMeta::new(col_name, sql_type, nullable, is_identity),
            type_id,
            kind,
        });
    }
    Ok(cols)
}

fn read_col_value(buf: &[u8], pos: &mut usize, wc: &WireCol) -> Result<SqlValue, SqlError> {
    let raw: Option<&[u8]> = match wc.kind {
        WireColKind::Fixed(n) => {
            let len = n as usize;
            Some(read_slice(buf, pos, len)?)
        }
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
            return decode_typed_bytes(&wc.meta.sql_type, wc.type_id, &acc);
        }
    };
    match raw {
        None => Ok(SqlValue::Null),
        Some(bytes) => decode_typed_bytes(&wc.meta.sql_type, wc.type_id, bytes),
    }
}

fn decode_typed_bytes(ty: &SqlType, type_id: u8, bytes: &[u8]) -> Result<SqlValue, SqlError> {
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
        SqlType::Decimal { scale, .. } => {
            let sign = bytes.first().copied().unwrap_or(1);
            let mut mag = [0u8; 16];
            let copy_len = bytes.len().saturating_sub(1).min(16);
            mag[..copy_len].copy_from_slice(&bytes[1..1 + copy_len]);
            let mut v = i128::from_le_bytes(mag);
            if sign == 0 {
                v = -v;
            }
            Ok(SqlValue::Decimal(SqlDecimal::new(v, *scale)?))
        }
        SqlType::UniqueIdentifier => {
            let mut arr = [0u8; 16];
            if bytes.len() >= 16 {
                arr.copy_from_slice(&bytes[..16]);
            }
            Ok(SqlValue::Guid(uuid::Uuid::from_bytes_le(arr).into_bytes()))
        }
        SqlType::NVarChar(_) | SqlType::Xml => Ok(SqlValue::String(decode_utf16le(bytes))),
        SqlType::VarChar(_) => {
            if matches!(type_id, 0xE7 | 0xEF) {
                Ok(SqlValue::String(decode_utf16le(bytes)))
            } else {
                Ok(SqlValue::String(String::from_utf8_lossy(bytes).into_owned()))
            }
        }
        SqlType::VarBinary(_) => Ok(SqlValue::Binary(bytes.to_vec())),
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
            let mut tbuf = [0u8; 8];
            let clen = bytes.len().min(5);
            tbuf[..clen].copy_from_slice(&bytes[..clen]);
            let ticks = u64::from_le_bytes(tbuf);
            let secs = (ticks / 10_000_000) as u32;
            let nanos = ((ticks % 10_000_000) * 100) as u32;
            let t = NaiveTime::from_num_seconds_from_midnight_opt(secs, nanos)
                .unwrap_or_else(|| NaiveTime::from_hms_opt(0, 0, 0).unwrap());
            let d = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
            Ok(SqlValue::DateTime2(d.and_time(t)))
        }
        SqlType::DateTime2(_) => {
            let mut tbuf = [0u8; 8];
            let tlen = bytes.len().min(5);
            tbuf[..tlen].copy_from_slice(&bytes[..tlen]);
            let ticks = u64::from_le_bytes(tbuf);
            let days = if bytes.len() >= 8 {
                u32::from_le_bytes([bytes[5], bytes[6], bytes[7], 0])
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
            let mut tbuf = [0u8; 8];
            let tlen = bytes.len().min(5);
            tbuf[..tlen].copy_from_slice(&bytes[..tlen]);
            let ticks = u64::from_le_bytes(tbuf);
            let days = if bytes.len() >= 8 {
                u32::from_le_bytes([bytes[5], bytes[6], bytes[7], 0])
            } else {
                0
            };
            let off = if bytes.len() >= 10 {
                i16::from_le_bytes([bytes[8], bytes[9]])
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

fn read_u8(buf: &[u8], pos: &mut usize) -> Result<u8, SqlError> {
    if *pos >= buf.len() {
        return Err(SqlError::internal("Unexpected EOF reading TDS byte."));
    }
    let v = buf[*pos];
    *pos += 1;
    Ok(v)
}

fn read_u16(buf: &[u8], pos: &mut usize) -> Result<u16, SqlError> {
    let s = read_slice(buf, pos, 2)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32(buf: &[u8], pos: &mut usize) -> Result<u32, SqlError> {
    let s = read_slice(buf, pos, 4)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64(buf: &[u8], pos: &mut usize) -> Result<u64, SqlError> {
    let s = read_slice(buf, pos, 8)?;
    Ok(u64::from_le_bytes(s.try_into().unwrap()))
}

fn read_slice<'a>(buf: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8], SqlError> {
    if *pos + len > buf.len() {
        return Err(SqlError::internal("Unexpected EOF in TDS stream."));
    }
    let s = &buf[*pos..*pos + len];
    *pos += len;
    Ok(s)
}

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
