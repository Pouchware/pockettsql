use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime};
use pockettsql_engine::{FastRpcVal, RpcCall, RpcParam};
use pockettsql_types::{SqlDecimal, SqlError, SqlType, SqlValue, guid_from_bytes_le};

use crate::login7::{append_utf16le_into, decode_utf16le};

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
    pub utf8: bool,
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
            Ok(TdsWireType { utf8: false, type_id, max_len, precision: 0, scale: 0, is_plp: false, sql_type })
        }
        0x68 => {
            let max_len = read_u8(buf, pos)? as u32;
            Ok(TdsWireType { utf8: false, type_id, max_len, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::Bit })
        }
        0x6D => {
            let max_len = read_u8(buf, pos)? as u32;
            let sql_type = if max_len == 4 { SqlType::Real } else { SqlType::Float };
            Ok(TdsWireType { utf8: false, type_id, max_len, precision: 0, scale: 0, is_plp: false, sql_type })
        }
        0x6A | 0x6C => {
            let max_len = read_u8(buf, pos)? as u32;
            let precision = read_u8(buf, pos)?;
            let scale = read_u8(buf, pos)?;
            Ok(TdsWireType {
                utf8: false,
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
                utf8: false,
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
            } else if type_id == 0xEF {
                SqlType::NChar((max_len / 2).max(1))
            } else {
                SqlType::NVarChar(Some((max_len / 2).max(1)))
            };
            Ok(TdsWireType {
                utf8: false,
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
            let collation = read_slice(buf, pos, 5)?;
            let is_plp = max_len == 0xFFFF;
            let sql_type = if is_plp {
                SqlType::VarChar(None)
            } else if type_id == 0xAF {
                SqlType::Char(max_len.max(1))
            } else {
                SqlType::VarChar(Some(max_len.max(1)))
            };
            Ok(TdsWireType {
                utf8: crate::ansi::is_utf8(collation),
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
            } else if type_id == 0xAD {
                SqlType::Binary(max_len.max(1))
            } else {
                SqlType::VarBinary(Some(max_len.max(1)))
            };
            Ok(TdsWireType {
                utf8: false,
                type_id,
                max_len: max_len as u32,
                precision: 0,
                scale: 0,
                is_plp,
                sql_type,
            })
        }
        0x30 => Ok(TdsWireType { utf8: false, type_id, max_len: 1, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::TinyInt }),
        0x32 => Ok(TdsWireType { utf8: false, type_id, max_len: 1, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::Bit }),
        0x34 => Ok(TdsWireType { utf8: false, type_id, max_len: 2, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::SmallInt }),
        0x38 => Ok(TdsWireType { utf8: false, type_id, max_len: 4, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::Int }),
        0x7F => Ok(TdsWireType { utf8: false, type_id, max_len: 8, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::BigInt }),
        0x3B => Ok(TdsWireType { utf8: false, type_id, max_len: 4, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::Real }),
        0x3E => Ok(TdsWireType { utf8: false, type_id, max_len: 8, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::Float }),
        0x6E | 0x3C | 0x7A => {
            let max_len = match type_id {
                0x3C => 8,
                0x7A => 4,
                _ => read_u8(buf, pos)?,
            };
            let sql_type = money_type(max_len)?;
            let precision = if max_len == 4 { 10 } else { 19 };
            Ok(TdsWireType { utf8: false, type_id, max_len: max_len.into(), precision, scale: 4, is_plp: false, sql_type })
        }
        0x28 => Ok(TdsWireType { utf8: false, type_id, max_len: 3, precision: 10, scale: 0, is_plp: false, sql_type: SqlType::Date }),
        0x29 => {
            let scale = read_u8(buf, pos)?;
            Ok(TdsWireType { utf8: false, type_id, max_len: 5, precision: 16, scale, is_plp: false, sql_type: SqlType::Time(scale) })
        }
        0x2A => {
            let scale = read_u8(buf, pos)?;
            Ok(TdsWireType { utf8: false, type_id, max_len: 8, precision: 27, scale, is_plp: false, sql_type: SqlType::DateTime2(scale) })
        }
        0x2B => {
            let scale = read_u8(buf, pos)?;
            Ok(TdsWireType { utf8: false, type_id, max_len: 10, precision: 34, scale, is_plp: false, sql_type: SqlType::DateTimeOffset(scale) })
        }
        0x6F => {
            let max_len = read_u8(buf, pos)? as u32;
            Ok(TdsWireType { utf8: false, type_id, max_len, precision: 23, scale: 3, is_plp: false, sql_type: SqlType::DateTime })
        }
        0xF1 => {
            let schema_present = read_u8(buf, pos)?;
            if schema_present != 0 {
                let _ = read_b_varchar(buf, pos)?;
                let _ = read_b_varchar(buf, pos)?;
                let cch = read_u16(buf, pos)? as usize;
                let _ = read_slice(buf, pos, cch * 2)?;
            }
            Ok(TdsWireType { utf8: false, type_id, max_len: 0xFFFF, precision: 0, scale: 0, is_plp: true, sql_type: SqlType::Xml })
        }
        0x62 => {
            let max_len = read_u32(buf, pos)?;
            Ok(TdsWireType { utf8: false, type_id, max_len, precision: 0, scale: 0, is_plp: false, sql_type: SqlType::SqlVariant })
        }
        0x63 => {
            let max_len = read_u32(buf, pos)?;
            let _collation = read_slice(buf, pos, 5)?;
            Ok(TdsWireType {
                utf8: false,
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
                utf8: false,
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
                utf8: false,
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
                    Some(b) => Ok(SqlValue::String(crate::ansi::decode(&b, wire.utf8)?)),
                }
            } else {
                let len = read_u16(buf, pos)?;
                if len == 0xFFFF {
                    Ok(SqlValue::Null)
                } else {
                    let b = read_slice(buf, pos, len as usize)?;
                    Ok(SqlValue::String(crate::ansi::decode(b, wire.utf8)?))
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
        0x6E | 0x3C | 0x7A => {
            let len = if wire.type_id == 0x6E {
                let n = read_u8(buf, pos)?;
                if n == 0 { return Ok(SqlValue::Null); }
                usize::from(n)
            } else {
                wire.max_len as usize
            };
            decode_money(&wire.sql_type, read_slice(buf, pos, len)?)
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
        0x29 if !data.is_empty() => {
            let scale = props.first().copied().unwrap_or(7).min(7);
            let t = time_from_ticks(data, scale);
            let dt = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                .unwrap()
                .and_time(t);
            (SqlType::Time(scale), SqlValue::DateTime2(dt))
        }
        0x2A if data.len() >= 6 => {
            let scale = props.first().copied().unwrap_or(7).min(7);
            let tlen = data.len() - 3;
            let t = time_from_ticks(&data[..tlen], scale);
            let days = u32::from_le_bytes([data[tlen], data[tlen + 1], data[tlen + 2], 0]);
            let d = date_from_days_0001(days)?;
            (SqlType::DateTime2(scale), SqlValue::DateTime2(d.and_time(t)))
        }
        0x2B if data.len() >= 8 => {
            let scale = props.first().copied().unwrap_or(7).min(7);
            let tlen = data.len() - 5;
            let t = time_from_ticks(&data[..tlen], scale);
            let days = u32::from_le_bytes([data[tlen], data[tlen + 1], data[tlen + 2], 0]);
            let d = date_from_days_0001(days)?;
            let offset_minutes = i16::from_le_bytes([data[tlen + 3], data[tlen + 4]]);
            (
                SqlType::DateTimeOffset(scale),
                SqlValue::DateTimeOffset {
                    dt: d.and_time(t),
                    offset_minutes,
                },
            )
        }
        0x3A if data.len() >= 4 => {
            let days = u16::from_le_bytes([data[0], data[1]]) as i64;
            let mins = u16::from_le_bytes([data[2], data[3]]) as i64;
            let base = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap();
            let dt = base + chrono::Duration::days(days) + chrono::Duration::minutes(mins);
            (SqlType::SmallDateTime, SqlValue::DateTime2(dt))
        }
        0x3D if data.len() >= 8 => {
            let days = i32::from_le_bytes([data[0], data[1], data[2], data[3]]) as i64;
            let ticks300 = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as i64;
            let ms = (ticks300 * 1000 + 150) / 300;
            let base = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap();
            let dt = base + chrono::Duration::days(days) + chrono::Duration::milliseconds(ms);
            (SqlType::DateTime, SqlValue::DateTime2(dt))
        }
        0x3C => (SqlType::Money, decode_money(&SqlType::Money, data)?),
        0x7A => (SqlType::SmallMoney, decode_money(&SqlType::SmallMoney, data)?),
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

pub(crate) fn read_u64(buf: &[u8], pos: &mut usize) -> Result<u64, SqlError> {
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

#[derive(Debug, Clone, Copy)]
pub enum FastRpcSlot {
    Null,
    Bit(bool),
    Int(i64),
    Float(f64),
    Decimal(SqlDecimal),
    Guid([u8; 16]),
    Date(NaiveDate),
    DateTime2(NaiveDateTime),
    StrRange(usize, usize),
    BinRange(usize, usize),
}

/// Reusable per-connection scratch arena for zero-allocation `sp_executesql` RPC decoding.
#[derive(Debug, Default)]
pub struct RpcFastScratch {
    pub stmt_sql: String,
    pub pdef_sql: String,
    pub name_arena: String,
    pub str_arena: String,
    pub args: Vec<(usize, usize, FastRpcSlot)>,
}

impl RpcFastScratch {
    pub fn with_default_cap() -> Self {
        Self {
            stmt_sql: String::with_capacity(512),
            pdef_sql: String::with_capacity(256),
            name_arena: String::with_capacity(256),
            str_arena: String::with_capacity(512),
            args: Vec::with_capacity(16),
        }
    }

    pub fn shrink_if_oversized(&mut self) {
        if self.stmt_sql.capacity() > 32 * 1024 {
            self.stmt_sql = String::with_capacity(1024);
        }
        if self.pdef_sql.capacity() > 16 * 1024 {
            self.pdef_sql = String::with_capacity(512);
        }
        if self.name_arena.capacity() > 16 * 1024 {
            self.name_arena = String::with_capacity(256);
        }
        if self.str_arena.capacity() > 32 * 1024 {
            self.str_arena = String::with_capacity(1024);
        }
        if self.args.capacity() > 64 {
            self.args = Vec::with_capacity(16);
        }
    }
}

pub struct FastSpExec<'a> {
    pub stmt_sql: &'a str,
    pub pdef_sql: &'a str,
    name_arena: &'a str,
    str_arena: &'a str,
    body: &'a [u8],
    args: &'a [(usize, usize, FastRpcSlot)],
}

impl<'a> FastSpExec<'a> {
    #[inline]
    pub fn fill_args<'b>(&'b self, dst: &mut [(&'b str, FastRpcVal<'b>)]) -> usize
    where
        'a: 'b,
    {
        let n = self.args.len().min(dst.len());
        for (i, &(ns, nl, slot)) in self.args[..n].iter().enumerate() {
            let name = &self.name_arena[ns..ns + nl];
            let val = match slot {
                FastRpcSlot::Null => FastRpcVal::Null,
                FastRpcSlot::Bit(b) => FastRpcVal::Bit(b),
                FastRpcSlot::Int(v) => FastRpcVal::Int(v),
                FastRpcSlot::Float(v) => FastRpcVal::Float(v),
                FastRpcSlot::Decimal(d) => FastRpcVal::Decimal(d),
                FastRpcSlot::Guid(g) => FastRpcVal::Guid(g),
                FastRpcSlot::Date(d) => FastRpcVal::Date(d),
                FastRpcSlot::DateTime2(dt) => FastRpcVal::DateTime2(dt),
                FastRpcSlot::StrRange(s, l) => FastRpcVal::Str(&self.str_arena[s..s + l]),
                FastRpcSlot::BinRange(s, l) => FastRpcVal::Bin(&self.body[s..s + l]),
            };
            dst[i] = (name, val);
        }
        n
    }
}

#[inline]
fn utf16le_eq_ascii_ci(bytes: &[u8], ascii_target: &[u8]) -> bool {
    if bytes.len() != ascii_target.len() * 2 {
        return false;
    }
    for (c, &expected) in bytes.as_chunks::<2>().0.iter().zip(ascii_target.iter()) {
        if c[1] != 0 || !c[0].eq_ignore_ascii_case(&expected) {
            return false;
        }
    }
    true
}

#[inline]
fn skip_plp_single_or_slices(
    buf: &[u8],
    pos: &mut usize,
) -> Option<Option<(usize, usize)>> {
    let total = read_u64(buf, pos).ok()?;
    if total == 0xFFFF_FFFF_FFFF_FFFF {
        return Some(None);
    }
    // Single-chunk fast path (covers >= 99% of RPC PLP values without allocating/reassembling).
    let chunk_len = read_u32(buf, pos).ok()? as usize;
    if chunk_len == 0 {
        return Some(Some((*pos, 0)));
    }
    if *pos + chunk_len > buf.len() {
        return None;
    }
    let data_start = *pos;
    *pos += chunk_len;
    let next_len = read_u32(buf, pos).ok()? as usize;
    if next_len != 0 {
        // Multi-chunk PLP falls back to general RPC parser cleanly.
        return None;
    }
    Some(Some((data_start, chunk_len)))
}

#[inline]
fn parse_fast_scalar_param(
    buf: &[u8],
    pos: &mut usize,
    wire: &TdsWireType,
    str_arena: &mut String,
) -> Option<FastRpcSlot> {
    match wire.type_id {
        0x26 => {
            let vlen = read_u8(buf, pos).ok()?;
            match vlen {
                0 => Some(FastRpcSlot::Null),
                1 => Some(FastRpcSlot::Int(read_u8(buf, pos).ok()? as i64)),
                2 => Some(FastRpcSlot::Int(read_i16(buf, pos).ok()? as i64)),
                4 => Some(FastRpcSlot::Int(read_i32(buf, pos).ok()? as i64)),
                8 => Some(FastRpcSlot::Int(read_i64(buf, pos).ok()?)),
                _ => None,
            }
        }
        0x30 => Some(FastRpcSlot::Int(read_u8(buf, pos).ok()? as i64)),
        0x32 => Some(FastRpcSlot::Bit(read_u8(buf, pos).ok()? != 0)),
        0x34 => Some(FastRpcSlot::Int(read_i16(buf, pos).ok()? as i64)),
        0x38 => Some(FastRpcSlot::Int(read_i32(buf, pos).ok()? as i64)),
        0x7F => Some(FastRpcSlot::Int(read_i64(buf, pos).ok()?)),
        0x3B => {
            let b = read_exact::<4>(buf, pos).ok()?;
            Some(FastRpcSlot::Float(f32::from_le_bytes(b) as f64))
        }
        0x3E => {
            let b = read_exact::<8>(buf, pos).ok()?;
            Some(FastRpcSlot::Float(f64::from_le_bytes(b)))
        }
        0x68 => {
            let vlen = read_u8(buf, pos).ok()?;
            if vlen == 0 {
                Some(FastRpcSlot::Null)
            } else {
                Some(FastRpcSlot::Bit(read_u8(buf, pos).ok()? != 0))
            }
        }
        0x6D => {
            let vlen = read_u8(buf, pos).ok()?;
            if vlen == 0 {
                Some(FastRpcSlot::Null)
            } else if vlen == 4 {
                let b = read_exact::<4>(buf, pos).ok()?;
                Some(FastRpcSlot::Float(f32::from_le_bytes(b) as f64))
            } else {
                let b = read_exact::<8>(buf, pos).ok()?;
                Some(FastRpcSlot::Float(f64::from_le_bytes(b)))
            }
        }
        0x6A | 0x6C => {
            let vlen = read_u8(buf, pos).ok()?;
            if vlen == 0 {
                return Some(FastRpcSlot::Null);
            }
            let sign = read_u8(buf, pos).ok()?;
            let mag_len = (vlen - 1) as usize;
            if *pos + mag_len > buf.len() || mag_len > 16 {
                return None;
            }
            let mut mag_bytes = [0u8; 16];
            mag_bytes[..mag_len].copy_from_slice(&buf[*pos..*pos + mag_len]);
            *pos += mag_len;
            let mag = u128::from_le_bytes(mag_bytes) as i128;
            let signed = if sign == 0 { -mag } else { mag };
            let dec = SqlDecimal::new(signed, wire.scale).ok()?;
            Some(FastRpcSlot::Decimal(dec))
        }
        0x24 => {
            let vlen = read_u8(buf, pos).ok()?;
            if vlen == 0 {
                return Some(FastRpcSlot::Null);
            }
            let b = read_exact::<16>(buf, pos).ok()?;
            Some(FastRpcSlot::Guid(guid_from_bytes_le(b)))
        }
        0xE7 | 0xEF => {
            let slice = if wire.is_plp {
                match skip_plp_single_or_slices(buf, pos)? {
                    None => return Some(FastRpcSlot::Null),
                    Some((s, l)) => &buf[s..s + l],
                }
            } else {
                let len = read_u16(buf, pos).ok()?;
                if len == 0xFFFF {
                    return Some(FastRpcSlot::Null);
                }
                read_slice(buf, pos, len as usize).ok()?
            };
            let start = str_arena.len();
            append_utf16le_into(slice, str_arena);
            Some(FastRpcSlot::StrRange(start, str_arena.len() - start))
        }
        0xA7 | 0xAF => {
            let slice = if wire.is_plp {
                match skip_plp_single_or_slices(buf, pos)? {
                    None => return Some(FastRpcSlot::Null),
                    Some((s, l)) => &buf[s..s + l],
                }
            } else {
                let len = read_u16(buf, pos).ok()?;
                if len == 0xFFFF {
                    return Some(FastRpcSlot::Null);
                }
                read_slice(buf, pos, len as usize).ok()?
            };
            let start = str_arena.len();
            crate::ansi::append(str_arena, slice, wire.utf8).ok()?;
            Some(FastRpcSlot::StrRange(start, str_arena.len() - start))
        }
        0xA5 | 0xAD => {
            if wire.is_plp {
                match skip_plp_single_or_slices(buf, pos)? {
                    None => Some(FastRpcSlot::Null),
                    Some((s, l)) => Some(FastRpcSlot::BinRange(s, l)),
                }
            } else {
                let len = read_u16(buf, pos).ok()?;
                if len == 0xFFFF {
                    return Some(FastRpcSlot::Null);
                }
                let start = *pos;
                let _ = read_slice(buf, pos, len as usize).ok()?;
                Some(FastRpcSlot::BinRange(start, len as usize))
            }
        }
        0x28 => {
            let vlen = read_u8(buf, pos).ok()?;
            if vlen == 0 {
                return Some(FastRpcSlot::Null);
            }
            let b = read_slice(buf, pos, 3).ok()?;
            let mut dbytes = [0u8; 4];
            dbytes[..3].copy_from_slice(b);
            let days = u32::from_le_bytes(dbytes) as i64;
            let epoch = NaiveDate::from_ymd_opt(1, 1, 1)?;
            let d = epoch + Duration::days(days);
            Some(FastRpcSlot::Date(d))
        }
        0x2A => {
            let vlen = read_u8(buf, pos).ok()?;
            if vlen == 0 {
                return Some(FastRpcSlot::Null);
            }
            let time_bytes_len = vlen.saturating_sub(3) as usize;
            let tslice = read_slice(buf, pos, time_bytes_len).ok()?;
            let dslice = read_slice(buf, pos, 3).ok()?;
            let mut tbytes = [0u8; 8];
            tbytes[..time_bytes_len.min(8)].copy_from_slice(&tslice[..time_bytes_len.min(8)]);
            let raw_ticks = u64::from_le_bytes(tbytes);
            let scale_div = 10_u64.pow((7_u8.saturating_sub(wire.scale)) as u32);
            let ticks_100ns = raw_ticks * scale_div;
            let secs = (ticks_100ns / 10_000_000) as u32;
            let nanos = ((ticks_100ns % 10_000_000) * 100) as u32;
            let mut dbytes = [0u8; 4];
            dbytes[..3].copy_from_slice(dslice);
            let days = u32::from_le_bytes(dbytes) as i64;
            let epoch = NaiveDate::from_ymd_opt(1, 1, 1)?;
            let d = epoch + Duration::days(days);
            let t = NaiveTime::from_num_seconds_from_midnight_opt(secs, nanos)?;
            Some(FastRpcSlot::DateTime2(NaiveDateTime::new(d, t)))
        }
        _ => None,
    }
}

/// Zero-allocation fast decoder for `sp_executesql` RPC requests (`ProcID 10` or named).
/// Falls back (`None`) for OUTPUT parameters, TVPs, Always Encrypted params, multi-chunk PLPs,
/// >32 bound args, or exotic types.
pub fn try_parse_sp_executesql_fast<'a>(
    payload: &'a [u8],
    scratch: &'a mut RpcFastScratch,
) -> Option<FastSpExec<'a>> {
    try_parse_sp_executesql_or_execute_fast(payload, scratch, |_, _, _| false)
}

/// Zero-allocation parser for `sp_executesql` (ProcID 10) and `sp_execute` (ProcID 12).
/// For `sp_execute`, `lookup_prepared(handle, stmt_out, pdef_out)` populates the scratch
/// statement/parameter buffers directly from the session's prepared statement map.
pub fn try_parse_sp_executesql_or_execute_fast<'a, F>(
    payload: &'a [u8],
    scratch: &'a mut RpcFastScratch,
    lookup_prepared: F,
) -> Option<FastSpExec<'a>>
where
    F: FnOnce(i32, &mut String, &mut String) -> bool,
{
    if payload.len() < 6 {
        return None;
    }
    let mut pos = 0usize;
    let name_len = u16::from_le_bytes([payload[0], payload[1]]);
    pos += 2;
    let is_sp_execute = if name_len == 0xFFFF {
        if pos + 2 > payload.len() {
            return None;
        }
        let pid = u16::from_le_bytes([payload[pos], payload[pos + 1]]);
        pos += 2;
        if pid == 10 {
            false
        } else if pid == 12 {
            true
        } else {
            return None;
        }
    } else {
        let byte_len = (name_len as usize) * 2;
        if pos + byte_len > payload.len() {
            return None;
        }
        let pname = &payload[pos..pos + byte_len];
        pos += byte_len;
        if utf16le_eq_ascii_ci(pname, b"sp_executesql")
            || utf16le_eq_ascii_ci(pname, b"dbo.sp_executesql")
        {
            false
        } else if utf16le_eq_ascii_ci(pname, b"sp_execute")
            || utf16le_eq_ascii_ci(pname, b"dbo.sp_execute")
        {
            true
        } else {
            return None;
        }
    };

    if pos + 2 > payload.len() {
        return None;
    }
    pos += 2; // OptionFlags

    scratch.stmt_sql.clear();
    scratch.pdef_sql.clear();
    scratch.name_arena.clear();
    scratch.str_arena.clear();
    scratch.args.clear();

    let mut param_ordinal = 0usize;
    let mut prepared_handle: Option<i32> = None;
    while pos < payload.len() {
        let pname_len = payload[pos] as usize;
        pos += 1;
        let pname_bytes = pname_len * 2;
        if pos + pname_bytes + 1 > payload.len() {
            break;
        }
        let name_start = scratch.name_arena.len();
        if pname_len > 0 {
            append_utf16le_into(&payload[pos..pos + pname_bytes], &mut scratch.name_arena);
        }
        let name_str_len = scratch.name_arena.len() - name_start;
        pos += pname_bytes;

        let status_flags = payload[pos];
        pos += 1;
        // OUTPUT or encrypted parameters fall back to general parse_rpc
        if (status_flags & 0x09) != 0 {
            return None;
        }
        if payload.get(pos) == Some(&0xF3) {
            return None;
        }

        let wire = parse_tds_type_info(payload, &mut pos).ok()?;

        if is_sp_execute {
            if param_ordinal == 0 {
                scratch.name_arena.truncate(name_start);
                match parse_fast_scalar_param(payload, &mut pos, &wire, &mut scratch.str_arena)? {
                    FastRpcSlot::Int(h) => prepared_handle = i32::try_from(h).ok(),
                    _ => return None,
                }
            } else {
                if scratch.args.len() >= 32 {
                    return None;
                }
                let slot =
                    parse_fast_scalar_param(payload, &mut pos, &wire, &mut scratch.str_arena)?;
                scratch.args.push((name_start, name_str_len, slot));
            }
        } else if param_ordinal == 0 {
            // @stmt
            if !matches!(wire.type_id, 0xE7 | 0xEF | 0xA7 | 0xAF) {
                return None;
            }
            match parse_fast_scalar_param(payload, &mut pos, &wire, &mut scratch.stmt_sql)? {
                FastRpcSlot::StrRange(_, _) => {}
                _ => return None,
            }
            if name_str_len > 0 {
                let p0 = &scratch.name_arena[name_start..name_start + name_str_len];
                if !p0.trim_start_matches('@').eq_ignore_ascii_case("stmt") {
                    return None;
                }
            }
            scratch.name_arena.truncate(name_start);
        } else if param_ordinal == 1 {
            // @params (optional declaration string)
            if name_str_len > 0 {
                let p1 = &scratch.name_arena[name_start..name_start + name_str_len];
                if !p1.trim_start_matches('@').eq_ignore_ascii_case("params") {
                    // Single non-declared named param directly at index 1? Fall back cleanly.
                    return None;
                }
            }
            scratch.name_arena.truncate(name_start);
            if matches!(wire.type_id, 0xE7 | 0xEF | 0xA7 | 0xAF) {
                match parse_fast_scalar_param(payload, &mut pos, &wire, &mut scratch.pdef_sql)? {
                    FastRpcSlot::StrRange(_, _) | FastRpcSlot::Null => {}
                    _ => return None,
                }
            } else {
                return None;
            }
        } else {
            if scratch.args.len() >= 32 {
                return None;
            }
            let slot = parse_fast_scalar_param(payload, &mut pos, &wire, &mut scratch.str_arena)?;
            scratch.args.push((name_start, name_str_len, slot));
        }

        param_ordinal += 1;
    }

    if is_sp_execute {
        let h = prepared_handle?;
        if !lookup_prepared(h, &mut scratch.stmt_sql, &mut scratch.pdef_sql) {
            return None;
        }
    }

    if param_ordinal == 0 || scratch.stmt_sql.is_empty() {
        return None;
    }

    Some(FastSpExec {
        stmt_sql: &scratch.stmt_sql,
        pdef_sql: &scratch.pdef_sql,
        name_arena: &scratch.name_arena,
        str_arena: &scratch.str_arena,
        body: payload,
        args: &scratch.args,
    })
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

pub(crate) fn money_type(width: u8) -> Result<SqlType, SqlError> {
    match width {
        4 => Ok(SqlType::SmallMoney),
        8 => Ok(SqlType::Money),
        _ => Err(SqlError::syntax("Invalid MONEYN width.", 1)),
    }
}

pub(crate) fn decode_money(ty: &SqlType, bytes: &[u8]) -> Result<SqlValue, SqlError> {
    let invalid = || SqlError::syntax("Invalid money payload width.", 1);
    let raw = match ty {
        SqlType::Money => i128::from(i64::from_le_bytes(bytes.try_into().map_err(|_| invalid())?).rotate_left(32)),
        SqlType::SmallMoney => i128::from(i32::from_le_bytes(bytes.try_into().map_err(|_| invalid())?)),
        _ => return Err(invalid()),
    };
    Ok(SqlValue::Decimal(SqlDecimal::new(raw, 4)?))
}

#[cfg(test)]
mod money_tests {
    use super::*;

    #[test]
    fn money_requires_declared_width_and_preserves_signed_words() {
        for (width, raw) in [(4, i128::from(i32::MIN)), (8, i128::from(i64::MAX)), (8, -1)] {
            let wire = parse_tds_type_info(&[0x6E, width], &mut 0).unwrap();
            let value = SqlValue::Decimal(SqlDecimal::new(raw, 4).unwrap());
            let mut bytes = Vec::new();
            crate::tokens::write_type_value(&mut bytes, &wire.sql_type, &value).unwrap();
            assert_eq!(bytes[0], width);
            assert_eq!(read_tds_type_value(&bytes, &mut 0, &wire).unwrap(), value);
            assert!(read_tds_type_value(&[0], &mut 0, &wire).unwrap().is_null());
            assert!(read_tds_type_value(&[3, 0, 0, 0], &mut 0, &wire).is_err());
            assert!(read_tds_type_value(&bytes[..bytes.len()-1], &mut 0, &wire).is_err());
        }
        assert!(parse_tds_type_info(&[0x6E, 5], &mut 0).is_err());
        let mut buf = Vec::new();
        assert!(crate::tokens::write_type_value(&mut buf, &SqlType::TinyInt, &SqlValue::Int(256)).is_err());
        assert!(buf.is_empty());
    }
}
