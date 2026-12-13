use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime};
use pockettsql_engine::{RpcCall, RpcParam};
use pockettsql_types::{SqlDecimal, SqlError, SqlType, SqlValue, guid_from_bytes_le};

use crate::login7::decode_utf16le;

pub fn parse_rpc(payload: &[u8]) -> Result<RpcCall, SqlError> {
    let mut pos = 0usize;
    if payload.len() < 4 {
        return Err(SqlError::syntax("Truncated RPC packet.", 1));
    }

    let name_len = u16::from_le_bytes([payload[pos], payload[pos + 1]]);
    pos += 2;

    let (proc_name, proc_id) = if name_len == 0xFFFF {
        if pos + 2 > payload.len() {
            return Err(SqlError::syntax("Truncated RPC ProcID.", 1));
        }
        let pid = u16::from_le_bytes([payload[pos], payload[pos + 1]]);
        pos += 2;
        (String::new(), Some(pid))
    } else {
        let byte_len = (name_len as usize) * 2;
        if pos + byte_len > payload.len() {
            return Err(SqlError::syntax("Truncated RPC ProcName.", 1));
        }
        let name = decode_utf16le(&payload[pos..pos + byte_len]);
        pos += byte_len;
        (name, None)
    };

    if pos + 2 > payload.len() {
        return Err(SqlError::syntax("Truncated RPC OptionFlags.", 1));
    }
    let _option_flags = u16::from_le_bytes([payload[pos], payload[pos + 1]]);
    pos += 2;

    let mut params = Vec::new();
    while pos < payload.len() {
        let pname_len = payload[pos] as usize;
        pos += 1;
        let pname_bytes = pname_len * 2;
        if pos + pname_bytes + 1 > payload.len() {
            break;
        }
        let name = if pname_len > 0 {
            Some(decode_utf16le(&payload[pos..pos + pname_bytes]))
        } else {
            None
        };
        pos += pname_bytes;

        let status_flags = payload[pos];
        pos += 1;
        let is_output = (status_flags & 0x01) != 0;
        let is_encrypted = (status_flags & 0x08) != 0;

        if payload.get(pos) == Some(&0xF3) {
            pos += 1;
            let param = parse_tvp_param(payload, &mut pos, name, is_output)?;
            params.push(param);
        } else {
            let wire = parse_tds_type_info(payload, &mut pos)?;
            let value = read_tds_type_value(payload, &mut pos, &wire)?;
            let sql_type = if is_encrypted {
                let base_wire = parse_tds_type_info(payload, &mut pos)?;
                let enc_algo = read_u8(payload, &mut pos)?;
                if enc_algo == 0 {
                    let _algo_name = read_b_varchar(payload, &mut pos)?;
                }
                let _enc_type = read_u8(payload, &mut pos)?;
                // DatabaseId(4) + CekId(4) + CekVersion(4) + CekMDVersion(8) + NormalizationRuleVersion(1) = 21 bytes
                let _crypto_key_meta = read_slice(payload, &mut pos, 21)?;
                base_wire.sql_type
            } else {
                wire.sql_type
            };
            let mut rp = RpcParam::simple(name, value, sql_type, is_output);
            rp.is_encrypted = is_encrypted;
            params.push(rp);
        }
    }

    Ok(RpcCall {
        proc_name,
        proc_id,
        params,
    })
}

fn read_b_varchar(buf: &[u8], pos: &mut usize) -> Result<String, SqlError> {
    let char_len = read_u8(buf, pos)? as usize;
    let bytes = read_slice(buf, pos, char_len * 2)?;
    Ok(decode_utf16le(bytes))
}

fn parse_tvp_param(
    buf: &[u8],
    pos: &mut usize,
    name: Option<String>,
    is_output: bool,
) -> Result<RpcParam, SqlError> {
    let _db_name = read_b_varchar(buf, pos)?;
    let schema_name = read_b_varchar(buf, pos)?;
    let type_name = read_b_varchar(buf, pos)?;
    let full_type = if schema_name.is_empty() {
        type_name
    } else {
        format!("{schema_name}.{type_name}")
    };

    let col_count = read_u16(buf, pos)?;
    let mut col_meta: Vec<(String, u16, TdsWireType)> = Vec::new();
    if col_count != 0xFFFF {
        for _ in 0..col_count {
            let _user_type = read_u32(buf, pos)?;
            let flags = read_u16(buf, pos)?;
            let wire = parse_tds_type_info(buf, pos)?;
            let col_name = read_b_varchar(buf, pos)?;
            col_meta.push((col_name, flags, wire));
        }
    }

    // Optional metadata tokens (TVP_ORDER_UNIQUE = 0x10, TVP_COLUMN_ORDERING = 0x12) until TVP_END_TOKEN (0x00)
    loop {
        if *pos >= buf.len() {
            break;
        }
        let tok = read_u8(buf, pos)?;
        match tok {
            0x00 => break,
            0x10 => {
                let cnt = read_u16(buf, pos)? as usize;
                let _ = read_slice(buf, pos, cnt * 3)?;
            }
            0x12 => {
                let cnt = read_u16(buf, pos)? as usize;
                let _ = read_slice(buf, pos, cnt * 2)?;
            }
            _ => break,
        }
    }

    // Rows (TVP_ROW = 0x01) until TVP_END_TOKEN (0x00)
    let mut rows = Vec::new();
    while *pos < buf.len() {
        let tok = read_u8(buf, pos)?;
        if tok == 0x00 {
            break;
        }
        if tok != 0x01 {
            return Err(SqlError::syntax(
                format!("Unexpected TVP token 0x{tok:02X}"),
                1,
            ));
        }
        let mut row = Vec::with_capacity(col_meta.len());
        for (_, flags, wire) in &col_meta {
            if (*flags & 0x0200) != 0 {
                row.push(SqlValue::Null);
            } else {
                row.push(read_tds_type_value(buf, pos, wire)?);
            }
        }
        rows.push(row);
    }

    let tvp_cols = col_meta
        .into_iter()
        .map(|(n, _, w)| (n, w.sql_type))
        .collect();

    Ok(RpcParam {
        name,
        value: SqlValue::Null,
        sql_type: SqlType::NVarChar(None),
        is_output,
        is_encrypted: false,
        tvp_type: Some(full_type),
        tvp_cols,
        tvp_rows: Some(rows),
    })
}

#[derive(Debug, Clone)]
pub struct TdsWireType {
    pub type_id: u8,
    pub max_len: u32,
    pub precision: u8,
    pub scale: u8,
    pub is_plp: bool,
    pub sql_type: SqlType,
}

pub fn parse_tds_type_info(buf: &[u8], pos: &mut usize) -> Result<TdsWireType, SqlError> {
    if *pos >= buf.len() {
        return Err(SqlError::syntax("Unexpected end of TDS type info.", 1));
    }
    let type_id = buf[*pos];
    *pos += 1;

    match type_id {
        0x26 => {
            let max_len = read_u8(buf, pos)? as u32;
            let sql_type = match max_len {
                1 => SqlType::TinyInt,
                2 => SqlType::SmallInt,
                4 => SqlType::Int,
                _ => SqlType::BigInt,
            };
            Ok(TdsWireType { type_id, max_len, precision: 0, scale: 0, is_plp: false, sql_type })
        }
        0x68 => {
            let max_len = read_u8(buf, pos)? as u32;
            Ok(TdsWireType { type_id, max_len, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::Bit })
        }
        0x6D => {
            let max_len = read_u8(buf, pos)? as u32;
            let sql_type = if max_len == 4 { SqlType::Real } else { SqlType::Float };
            Ok(TdsWireType { type_id, max_len, precision: 0, scale: 0, is_plp: false, sql_type })
        }
        0x6A | 0x6C => {
            let max_len = read_u8(buf, pos)? as u32;
            let precision = read_u8(buf, pos)?;
            let scale = read_u8(buf, pos)?;
            Ok(TdsWireType {
                type_id,
                max_len,
                precision,
                scale,
                is_plp: false,
                sql_type: SqlType::Decimal { precision, scale },
            })
        }
        0x24 => {
            let max_len = read_u8(buf, pos)? as u32;
            Ok(TdsWireType {
                type_id,
                max_len,
                precision: 0,
                scale: 0,
                is_plp: false,
                sql_type: SqlType::UniqueIdentifier,
            })
        }
        0xE7 | 0xEF => {
            let max_len = read_u16(buf, pos)?;
            let _collation = read_slice(buf, pos, 5)?;
            let is_plp = max_len == 0xFFFF;
            let sql_type = if is_plp {
                SqlType::NVarChar(None)
            } else {
                SqlType::NVarChar(Some((max_len / 2).max(1)))
            };
            Ok(TdsWireType {
                type_id,
                max_len: max_len as u32,
                precision: 0,
                scale: 0,
                is_plp,
                sql_type,
            })
        }
        0xA7 | 0xAF => {
            let max_len = read_u16(buf, pos)?;
            let _collation = read_slice(buf, pos, 5)?;
            let is_plp = max_len == 0xFFFF;
            let sql_type = if is_plp {
                SqlType::VarChar(None)
            } else {
                SqlType::VarChar(Some(max_len.max(1)))
            };
            Ok(TdsWireType {
                type_id,
                max_len: max_len as u32,
                precision: 0,
                scale: 0,
                is_plp,
                sql_type,
            })
        }
        0xA5 | 0xAD => {
            let max_len = read_u16(buf, pos)?;
            let is_plp = max_len == 0xFFFF;
            let sql_type = if is_plp {
                SqlType::VarBinary(None)
            } else {
                SqlType::VarBinary(Some(max_len.max(1)))
            };
            Ok(TdsWireType {
                type_id,
                max_len: max_len as u32,
                precision: 0,
                scale: 0,
                is_plp,
                sql_type,
            })
        }
        0x30 => Ok(TdsWireType { type_id, max_len: 1, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::TinyInt }),
        0x32 => Ok(TdsWireType { type_id, max_len: 1, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::Bit }),
        0x34 => Ok(TdsWireType { type_id, max_len: 2, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::SmallInt }),
        0x38 => Ok(TdsWireType { type_id, max_len: 4, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::Int }),
        0x7F => Ok(TdsWireType { type_id, max_len: 8, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::BigInt }),
        0x3B => Ok(TdsWireType { type_id, max_len: 4, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::Real }),
        0x3E => Ok(TdsWireType { type_id, max_len: 8, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::Float }),
        0x6E => {
            let max_len = read_u8(buf, pos)? as u32;
            Ok(TdsWireType { type_id, max_len, precision: 19, scale: 4, is_plp: false, sql_type: SqlType::Money })
        }
        0x28 => Ok(TdsWireType { type_id, max_len: 3, precision: 10, scale: 0, is_plp: false, sql_type: SqlType::Date }),
        0x29 => {
            let scale = read_u8(buf, pos)?;
            Ok(TdsWireType { type_id, max_len: 5, precision: 16, scale, is_plp: false, sql_type: SqlType::Time(scale) })
        }
        0x2A => {
            let scale = read_u8(buf, pos)?;
            Ok(TdsWireType { type_id, max_len: 8, precision: 27, scale, is_plp: false, sql_type: SqlType::DateTime2(scale) })
        }
        0x2B => {
            let scale = read_u8(buf, pos)?;
            Ok(TdsWireType { type_id, max_len: 10, precision: 34, scale, is_plp: false, sql_type: SqlType::DateTimeOffset(scale) })
        }
        0x6F => {
            let max_len = read_u8(buf, pos)? as u32;
            Ok(TdsWireType { type_id, max_len, precision: 23, scale: 3, is_plp: false, sql_type: SqlType::DateTime })
        }
        0xF1 => {
            let schema_present = read_u8(buf, pos)?;
            if schema_present != 0 {
                let _ = read_b_varchar(buf, pos)?;
                let _ = read_b_varchar(buf, pos)?;
                let _ = read_u16(buf, pos)?;
            }
            Ok(TdsWireType { type_id, max_len: 0xFFFF, precision: 0, scale: 0, is_plp: true, sql_type: SqlType::Xml })
        }
        0x62 => {
            let max_len = read_u32(buf, pos)?;
            Ok(TdsWireType { type_id, max_len, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::SqlVariant })
        }
        0x63 => {
            let max_len = read_u32(buf, pos)?;
            let _collation = read_slice(buf, pos, 5)?;
            Ok(TdsWireType {
                type_id,
                max_len,
                precision: 0,
                scale: 0,
                is_plp: false,
                sql_type: SqlType::NVarChar(None),
            })
        }
        0x23 => {
            let max_len = read_u32(buf, pos)?;
            let _collation = read_slice(buf, pos, 5)?;
            Ok(TdsWireType {
                type_id,
                max_len,
                precision: 0,
                scale: 0,
                is_plp: false,
                sql_type: SqlType::VarChar(None),
            })
        }
        0x22 => {
            let max_len = read_u32(buf, pos)?;
            Ok(TdsWireType {
                type_id,
                max_len,
                precision: 0,
                scale: 0,
                is_plp: false,
                sql_type: SqlType::VarBinary(None),
            })
        }
        other => Err(SqlError::syntax(
            format!("Unsupported TDS type id: 0x{other:02X}"),
            1,
        )),
    }
}

pub fn read_tds_type_value(
    buf: &[u8],
    pos: &mut usize,
    wire: &TdsWireType,
) -> Result<SqlValue, SqlError> {
    match wire.type_id {
        0x26 => {
            let val_len = read_u8(buf, pos)?;
            if val_len == 0 {
                return Ok(SqlValue::Null);
            }
            match val_len {
                1 => Ok(SqlValue::TinyInt(read_u8(buf, pos)?)),
                2 => Ok(SqlValue::SmallInt(read_i16(buf, pos)?)),
                4 => Ok(SqlValue::Int(read_i32(buf, pos)?)),
                8 => Ok(SqlValue::BigInt(read_i64(buf, pos)?)),
                _ => Err(SqlError::syntax("Unsupported INTN length.", 1)),
            }
        }
        0x68 => {
            let val_len = read_u8(buf, pos)?;
            if val_len == 0 {
                Ok(SqlValue::Null)
            } else {
                Ok(SqlValue::Bit(read_u8(buf, pos)? != 0))
            }
        }
        0x6D => {
            let val_len = read_u8(buf, pos)?;
            if val_len == 0 {
                return Ok(SqlValue::Null);
            }
            if val_len == 4 {
                let b = read_exact::<4>(buf, pos)?;
                Ok(SqlValue::Real(f32::from_le_bytes(b)))
            } else {
                let b = read_exact::<8>(buf, pos)?;
                Ok(SqlValue::Float(f64::from_le_bytes(b)))
            }
        }
        0x6A | 0x6C => {
            let val_len = read_u8(buf, pos)?;
            if val_len == 0 {
                return Ok(SqlValue::Null);
            }
            let sign = read_u8(buf, pos)?;
            let mag_len = (val_len - 1) as usize;
            let mut mag_bytes = [0u8; 16];
            if *pos + mag_len > buf.len() || mag_len > 16 {
                return Err(SqlError::syntax("Invalid DECIMALN payload.", 1));
            }
            mag_bytes[..mag_len].copy_from_slice(&buf[*pos..*pos + mag_len]);
            *pos += mag_len;
            let mag = u128::from_le_bytes(mag_bytes) as i128;
            let signed = if sign == 0 { -mag } else { mag };
            Ok(SqlValue::Decimal(SqlDecimal::new(signed, wire.scale)?))
        }
        0x24 => {
            let val_len = read_u8(buf, pos)?;
            if val_len == 0 {
                return Ok(SqlValue::Null);
            }
            let b = read_exact::<16>(buf, pos)?;
            Ok(SqlValue::Guid(guid_from_bytes_le(b)))
        }
        0xE7 | 0xEF => {
            if wire.is_plp {
                match read_plp(buf, pos)? {
                    None => Ok(SqlValue::Null),
                    Some(b) => Ok(SqlValue::String(decode_utf16le(&b))),
                }
            } else {
                let len = read_u16(buf, pos)?;
                if len == 0xFFFF {
                    Ok(SqlValue::Null)
                } else {
                    let b = read_slice(buf, pos, len as usize)?;
                    Ok(SqlValue::String(decode_utf16le(b)))
                }
            }
        }
        0xA7 | 0xAF => {
            if wire.is_plp {
                match read_plp(buf, pos)? {
                    None => Ok(SqlValue::Null),
                    Some(b) => Ok(SqlValue::String(String::from_utf8_lossy(&b).into_owned())),
                }
            } else {
                let len = read_u16(buf, pos)?;
                if len == 0xFFFF {
                    Ok(SqlValue::Null)
                } else {
                    let b = read_slice(buf, pos, len as usize)?;
                    Ok(SqlValue::String(String::from_utf8_lossy(b).into_owned()))
                }
            }
        }
        0xA5 | 0xAD => {
            if wire.is_plp {
                match read_plp(buf, pos)? {
                    None => Ok(SqlValue::Null),
                    Some(b) => Ok(SqlValue::Binary(b)),
                }
            } else {
                let len = read_u16(buf, pos)?;
                if len == 0xFFFF {
                    Ok(SqlValue::Null)
                } else {
                    let b = read_slice(buf, pos, len as usize)?;
                    Ok(SqlValue::Binary(b.to_vec()))
                }
            }
        }
        0x30 => Ok(SqlValue::TinyInt(read_u8(buf, pos)?)),
        0x32 => Ok(SqlValue::Bit(read_u8(buf, pos)? != 0)),
        0x34 => Ok(SqlValue::SmallInt(read_i16(buf, pos)?)),
        0x38 => Ok(SqlValue::Int(read_i32(buf, pos)?)),
        0x7F => Ok(SqlValue::BigInt(read_i64(buf, pos)?)),
        0x3B => {
            let b = read_exact::<4>(buf, pos)?;
            Ok(SqlValue::Real(f32::from_le_bytes(b)))
        }
        0x3E => {
            let b = read_exact::<8>(buf, pos)?;
            Ok(SqlValue::Float(f64::from_le_bytes(b)))
        }
        0x6E => {
            let val_len = read_u8(buf, pos)?;
            if val_len == 0 {
                return Ok(SqlValue::Null);
            }
            if val_len == 4 && wire.max_len >= 4 {
                let v = read_i32(buf, pos)? as i128;
                return Ok(SqlValue::Decimal(SqlDecimal::new(v, 4)?));
            }
            let hi = read_i32(buf, pos)? as i64;
            let lo = read_u32(buf, pos)? as i64;
            let combined = ((hi as i128) << 32) | (lo as i128);
            Ok(SqlValue::Decimal(SqlDecimal::new(combined, 4)?))
        }
        0x28 => {
            let val_len = read_u8(buf, pos)?;
            if val_len == 0 {
                return Ok(SqlValue::Null);
            }
            let b = read_exact::<3>(buf, pos)?;
            let days = u32::from_le_bytes([b[0], b[1], b[2], 0]);
            let d = date_from_days_0001(days)?;
            Ok(SqlValue::Date(d))
        }
        0x29 => {
            let val_len = read_u8(buf, pos)?;
            if val_len == 0 {
                return Ok(SqlValue::Null);
            }
            let b = read_slice(buf, pos, val_len as usize)?;
            let t = time_from_ticks(b, wire.scale);
            Ok(SqlValue::DateTime2(NaiveDateTime::new(
                NaiveDate::from_ymd_opt(1900, 1, 1).unwrap(),
                t,
            )))
        }
        0x2A => {
            let val_len = read_u8(buf, pos)?;
            if val_len == 0 {
                return Ok(SqlValue::Null);
            }
            let time_len = (val_len as usize).saturating_sub(3);
            let tb = read_slice(buf, pos, time_len)?;
            let db = read_exact::<3>(buf, pos)?;
            let days = u32::from_le_bytes([db[0], db[1], db[2], 0]);
            let d = date_from_days_0001(days)?;
            let t = time_from_ticks(tb, wire.scale);
            Ok(SqlValue::DateTime2(NaiveDateTime::new(d, t)))
        }
        0x2B => {
            let val_len = read_u8(buf, pos)?;
            if val_len == 0 {
                return Ok(SqlValue::Null);
            }
            let time_len = (val_len as usize).saturating_sub(5);
            let tb = read_slice(buf, pos, time_len)?;
            let db = read_exact::<3>(buf, pos)?;
            let offset_minutes = read_i16(buf, pos)?;
            let days = u32::from_le_bytes([db[0], db[1], db[2], 0]);
            let d = date_from_days_0001(days)?;
            let t = time_from_ticks(tb, wire.scale);
            Ok(SqlValue::DateTimeOffset {
                dt: NaiveDateTime::new(d, t),
                offset_minutes,
            })
        }
        0x6F => {
            let val_len = read_u8(buf, pos)?;
            if val_len == 0 {
                return Ok(SqlValue::Null);
            }
            if val_len == 4 {
                let days = read_u16(buf, pos)? as i64;
                let mins = read_u16(buf, pos)? as i64;
                let base = NaiveDate::from_ymd_opt(1900, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap();
                Ok(SqlValue::DateTime2(
                    base + Duration::days(days) + Duration::minutes(mins),
                ))
            } else {
                let days = read_i32(buf, pos)? as i64;
                let ticks_300 = read_u32(buf, pos)? as i64;
                let ms = (ticks_300 * 10) / 3;
                let base = NaiveDate::from_ymd_opt(1900, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap();
                Ok(SqlValue::DateTime2(
                    base + Duration::days(days) + Duration::milliseconds(ms),
                ))
            }
        }
        0xF1 => match read_plp(buf, pos)? {
            None => Ok(SqlValue::Null),
            Some(b) => Ok(SqlValue::String(decode_utf16le(&b))),
        },
        0x62 => {
            let total_len = read_u32(buf, pos)? as usize;
            if total_len == 0 {
                return Ok(SqlValue::Null);
            }
            let base_id = read_u8(buf, pos)?;
            let prop_len = read_u8(buf, pos)? as usize;
            let props = read_slice(buf, pos, prop_len)?;
            let data_len = total_len.saturating_sub(2 + prop_len);
            let data = read_slice(buf, pos, data_len)?;
            decode_ssvariant(base_id, props, data)
        }
        0x63 => {
            let len = read_u32(buf, pos)?;
            if len == 0xFFFF_FFFF {
                Ok(SqlValue::Null)
            } else {
                let b = read_slice(buf, pos, len as usize)?;
                Ok(SqlValue::String(decode_utf16le(b)))
            }
        }
        0x23 => {
            let len = read_u32(buf, pos)?;
            if len == 0xFFFF_FFFF {
                Ok(SqlValue::Null)
            } else {
                let b = read_slice(buf, pos, len as usize)?;
                Ok(SqlValue::String(String::from_utf8_lossy(b).into_owned()))
            }
        }
        0x22 => {
            let len = read_u32(buf, pos)?;
            if len == 0xFFFF_FFFF {
                Ok(SqlValue::Null)
            } else {
                let b = read_slice(buf, pos, len as usize)?;
                Ok(SqlValue::Binary(b.to_vec()))
            }
        }
        other => Err(SqlError::syntax(
            format!("Unsupported TDS type id: 0x{other:02X}"),
            1,
        )),
    }
}

fn date_from_days_0001(days: u32) -> Result<NaiveDate, SqlError> {
    let epoch = NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
    epoch
        .checked_add_days(chrono::Days::new(days as u64))
        .ok_or_else(|| SqlError::conversion_failed(&days.to_string(), "date"))
}

fn decode_ssvariant(base_id: u8, props: &[u8], data: &[u8]) -> Result<SqlValue, SqlError> {
    let (bt, val) = match base_id {
        0x32 => (SqlType::Bit, SqlValue::Bit(data.first().copied().unwrap_or(0) != 0)),
        0x30 => (SqlType::TinyInt, SqlValue::TinyInt(data.first().copied().unwrap_or(0))),
        0x34 if data.len() >= 2 => (
            SqlType::SmallInt,
            SqlValue::SmallInt(i16::from_le_bytes([data[0], data[1]])),
        ),
        0x38 if data.len() >= 4 => (
            SqlType::Int,
            SqlValue::Int(i32::from_le_bytes([data[0], data[1], data[2], data[3]])),
        ),
        0x7F if data.len() >= 8 => (
            SqlType::BigInt,
            SqlValue::BigInt(i64::from_le_bytes(data[..8].try_into().unwrap())),
        ),
        0x3B if data.len() >= 4 => (
            SqlType::Real,
            SqlValue::Real(f32::from_le_bytes(data[..4].try_into().unwrap())),
        ),
        0x3E if data.len() >= 8 => (
            SqlType::Float,
            SqlValue::Float(f64::from_le_bytes(data[..8].try_into().unwrap())),
        ),
        0x6A | 0x6C if props.len() >= 2 && !data.is_empty() => {
            let p = props[0];
            let s = props[1];
            let pos_sign = data[0] == 1;
            let mut raw16 = [0u8; 16];
            let copy_len = (data.len() - 1).min(16);
            raw16[..copy_len].copy_from_slice(&data[1..1 + copy_len]);
            let mag = u128::from_le_bytes(raw16) as i128;
            let signed = if pos_sign { mag } else { -mag };
            (
                SqlType::Decimal { precision: p, scale: s },
                SqlValue::Decimal(SqlDecimal::new(signed, s)?),
            )
        }
        0x24 if data.len() == 16 => (
            SqlType::UniqueIdentifier,
            SqlValue::Guid(guid_from_bytes_le(data.try_into().unwrap())),
        ),
        0xE7 | 0xEF => {
            let s = decode_utf16le(data);
            (SqlType::NVarChar(Some(s.chars().count().clamp(1, 4000) as u16)), SqlValue::String(s))
        }
        0xA7 | 0xAF => {
            let s = String::from_utf8_lossy(data).into_owned();
            (SqlType::VarChar(Some(s.len().clamp(1, 8000) as u16)), SqlValue::String(s))
        }
        0xA5 | 0xAD => (
            SqlType::VarBinary(Some(data.len().clamp(1, 8000) as u16)),
            SqlValue::Binary(data.to_vec()),
        ),
        0x28 if data.len() >= 3 => {
            let days = u32::from_le_bytes([data[0], data[1], data[2], 0]);
            (SqlType::Date, SqlValue::Date(date_from_days_0001(days)?))
        }
        _ => {
            let s = decode_utf16le(data);
            (SqlType::NVarChar(Some(4000)), SqlValue::String(s))
        }
    };
    Ok(SqlValue::Variant {
        base_type: Box::new(bt),
        value: Box::new(val),
    })
}

fn time_from_ticks(bytes: &[u8], scale: u8) -> NaiveTime {
    let mut raw: u64 = 0;
    for (i, &b) in bytes.iter().take(8).enumerate() {
        raw |= (b as u64) << (i * 8);
    }
    let scale_pow = 10_u64.pow((7_u8.saturating_sub(scale)) as u32);
    let ticks_100ns = raw.saturating_mul(scale_pow);
    let total_secs = (ticks_100ns / 10_000_000) as u32;
    let nanos = ((ticks_100ns % 10_000_000) * 100) as u32;
    NaiveTime::from_num_seconds_from_midnight_opt(total_secs.min(86_399), nanos)
        .unwrap_or_else(|| NaiveTime::from_hms_opt(0, 0, 0).unwrap())
}

fn read_plp(buf: &[u8], pos: &mut usize) -> Result<Option<Vec<u8>>, SqlError> {
    let total = read_u64(buf, pos)?;
    if total == 0xFFFF_FFFF_FFFF_FFFF {
        return Ok(None);
    }
    let mut out = Vec::new();
    loop {
        let chunk_len = read_u32(buf, pos)? as usize;
        if chunk_len == 0 {
            break;
        }
        let s = read_slice(buf, pos, chunk_len)?;
        out.extend_from_slice(s);
    }
    Ok(Some(out))
}

pub(crate) fn read_u8(buf: &[u8], pos: &mut usize) -> Result<u8, SqlError> {
    if *pos >= buf.len() {
        return Err(SqlError::syntax("Unexpected end of RPC buffer.", 1));
    }
    let v = buf[*pos];
    *pos += 1;
    Ok(v)
}

pub(crate) fn read_u16(buf: &[u8], pos: &mut usize) -> Result<u16, SqlError> {
    let b = read_exact::<2>(buf, pos)?;
    Ok(u16::from_le_bytes(b))
}

fn read_i16(buf: &[u8], pos: &mut usize) -> Result<i16, SqlError> {
    let b = read_exact::<2>(buf, pos)?;
    Ok(i16::from_le_bytes(b))
}

fn read_i32(buf: &[u8], pos: &mut usize) -> Result<i32, SqlError> {
    let b = read_exact::<4>(buf, pos)?;
    Ok(i32::from_le_bytes(b))
}

pub(crate) fn read_u32(buf: &[u8], pos: &mut usize) -> Result<u32, SqlError> {
    let b = read_exact::<4>(buf, pos)?;
    Ok(u32::from_le_bytes(b))
}

fn read_i64(buf: &[u8], pos: &mut usize) -> Result<i64, SqlError> {
    let b = read_exact::<8>(buf, pos)?;
    Ok(i64::from_le_bytes(b))
}

fn read_u64(buf: &[u8], pos: &mut usize) -> Result<u64, SqlError> {
    let b = read_exact::<8>(buf, pos)?;
    Ok(u64::from_le_bytes(b))
}

fn read_exact<const N: usize>(buf: &[u8], pos: &mut usize) -> Result<[u8; N], SqlError> {
    if *pos + N > buf.len() {
        return Err(SqlError::syntax("Unexpected end of RPC buffer.", 1));
    }
    let mut arr = [0u8; N];
    arr.copy_from_slice(&buf[*pos..*pos + N]);
    *pos += N;
    Ok(arr)
}

pub(crate) fn read_slice<'a>(buf: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8], SqlError> {
    if *pos + len > buf.len() {
        return Err(SqlError::syntax("Unexpected end of RPC buffer.", 1));
    }
    let s = &buf[*pos..*pos + len];
    *pos += len;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_param_header(buf: &mut Vec<u8>, name: &str) {
        let chars: Vec<u16> = name.encode_utf16().collect();
        buf.push(chars.len() as u8);
        for u in chars {
            buf.extend_from_slice(&u.to_le_bytes());
        }
        buf.push(0); // status_flags
    }

    #[test]
    fn rpc_decodes_ntext_text_image_and_nulls() {
        let mut payload = Vec::new();
        // ProcID = 10 (sp_executesql)
        payload.extend_from_slice(&0xFFFFu16.to_le_bytes());
        payload.extend_from_slice(&10u16.to_le_bytes());
        // OptionFlags
        payload.extend_from_slice(&0u16.to_le_bytes());

        // 0x63 NTEXT non-null
        push_param_header(&mut payload, "@nt");
        payload.push(0x63);
        payload.extend_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        payload.extend_from_slice(&[0x09, 0x04, 0xD0, 0x00, 0x34]); // collation
        let nt_bytes: Vec<u8> = "Merhaba"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        payload.extend_from_slice(&(nt_bytes.len() as u32).to_le_bytes());
        payload.extend_from_slice(&nt_bytes);

        // 0x23 TEXT NULL
        push_param_header(&mut payload, "@tx_null");
        payload.push(0x23);
        payload.extend_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        payload.extend_from_slice(&[0x09, 0x04, 0xD0, 0x00, 0x34]);
        payload.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());

        // 0x22 IMAGE non-null
        push_param_header(&mut payload, "@img");
        payload.push(0x22);
        payload.extend_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        payload.extend_from_slice(&3u32.to_le_bytes());
        payload.extend_from_slice(&[1, 2, 3]);

        // 0x22 IMAGE NULL
        push_param_header(&mut payload, "@img_null");
        payload.push(0x22);
        payload.extend_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        payload.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());

        let call = parse_rpc(&payload).unwrap();
        assert_eq!(call.proc_id, Some(10));
        assert_eq!(call.params.len(), 4);
        assert_eq!(call.params[0].value, SqlValue::String("Merhaba".into()));
        assert_eq!(call.params[1].value, SqlValue::Null);
        assert_eq!(call.params[2].value, SqlValue::Binary(vec![1, 2, 3]));
        assert_eq!(call.params[3].value, SqlValue::Null);
    }
}
