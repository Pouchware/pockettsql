use pockettsql_types::{SqlError, SqlValue};

use crate::login7::decode_utf16le;
use crate::rpc::{
    TdsWireType, parse_tds_type_info, read_slice, read_tds_type_value, read_u8, read_u16, read_u32,
};

pub fn parse_bulk_load_payload(
    payload: &[u8],
) -> Result<(Vec<String>, Vec<Vec<SqlValue>>), SqlError> {
    let mut pos = 0usize;
    let tok = read_u8(payload, &mut pos)?;
    if tok != 0x81 {
        return Err(SqlError::syntax(
            format!("Expected COLMETADATA (0x81) in BulkLoad packet, got 0x{tok:02X}"),
            1,
        ));
    }

    let col_count = read_u16(payload, &mut pos)? as usize;
    if col_count == 0xFFFF {
        return Ok((Vec::new(), Vec::new()));
    }

    let cap = col_count.min(payload.len() / 8);
    let mut col_names = Vec::with_capacity(cap);
    let mut col_types: Vec<TdsWireType> = Vec::with_capacity(cap);

    for _ in 0..col_count {
        let _user_type = read_u32(payload, &mut pos)?;
        let _flags = read_u16(payload, &mut pos)?;
        let wire = parse_tds_type_info(payload, &mut pos)?;
        let name_cch = read_u8(payload, &mut pos)? as usize;
        let name_bytes = read_slice(payload, &mut pos, name_cch * 2)?;
        col_names.push(decode_utf16le(name_bytes));
        col_types.push(wire);
    }

    let mut rows = Vec::new();
    while pos < payload.len() {
        let token = read_u8(payload, &mut pos)?;
        match token {
            0xD1 => {
                // ROW
                let mut row = Vec::with_capacity(col_count);
                for wt in &col_types {
                    row.push(read_tds_type_value(payload, &mut pos, wt)?);
                }
                rows.push(row);
            }
            0xD2 => {
                // NBCROW (null bitmap compressed row)
                let bitmap_len = col_count.div_ceil(8);
                let bitmap = read_slice(payload, &mut pos, bitmap_len)?.to_vec();
                let mut row = Vec::with_capacity(col_count);
                for (i, wt) in col_types.iter().enumerate() {
                    let is_null = (bitmap[i / 8] & (1 << (i % 8))) != 0;
                    if is_null {
                        row.push(SqlValue::Null);
                    } else {
                        row.push(read_tds_type_value(payload, &mut pos, wt)?);
                    }
                }
                rows.push(row);
            }
            0xFD..=0xFF => {
                // DONE / DONEPROC / DONEINPROC
                break;
            }
            other => {
                return Err(SqlError::syntax(
                    format!("Unexpected token 0x{other:02X} in BulkLoad stream."),
                    1,
                ));
            }
        }
    }

    Ok((col_names, rows))
}
