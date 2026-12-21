use pockettsql_types::{SqlError, SqlValue};

use crate::login7::decode_utf16le;
use crate::rpc::{
    TdsWireType, parse_tds_type_info, read_slice, read_tds_type_value, read_u8, read_u16, read_u32,
};

pub fn parse_bulk_load_payload(
    payload: &[u8],
    client_ce: bool,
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
    if col_count == 0 || col_count == 0xFFFF {
        return Err(SqlError::syntax("Bulk load requires column metadata.", 1));
    }

    if client_ce {
        let cek_count = read_u16(payload, &mut pos)?;
        for _ in 0..cek_count {
            let _db_id = read_u32(payload, &mut pos)?;
            let _cek_id = read_u32(payload, &mut pos)?;
            let _cek_ver = read_u32(payload, &mut pos)?;
            let _md_ver = read_slice(payload, &mut pos, 8)?;
            let ek_cnt = read_u8(payload, &mut pos)?;
            for _ in 0..ek_cnt {
                let val_len = read_u16(payload, &mut pos)? as usize;
                let _val = read_slice(payload, &mut pos, val_len)?;
                let prov_cch = read_u8(payload, &mut pos)? as usize;
                let _prov = read_slice(payload, &mut pos, prov_cch * 2)?;
                let path_cch = read_u16(payload, &mut pos)? as usize;
                let _path = read_slice(payload, &mut pos, path_cch * 2)?;
                let algo_cch = read_u8(payload, &mut pos)? as usize;
                let _algo = read_slice(payload, &mut pos, algo_cch * 2)?;
            }
        }
    }

    let cap = col_count.min(payload.len() / 8);
    let mut col_names = Vec::with_capacity(cap);
    let mut col_types: Vec<TdsWireType> = Vec::with_capacity(cap);

    for _ in 0..col_count {
        let _user_type = read_u32(payload, &mut pos)?;
        let flags = read_u16(payload, &mut pos)?;
        let wire = parse_tds_type_info(payload, &mut pos)?;
        if client_ce && (flags & 0x0800) != 0 {
            let _ord = read_u16(payload, &mut pos)?;
            let _base_ut = read_u32(payload, &mut pos)?;
            let _base_wire = parse_tds_type_info(payload, &mut pos)?;
            let enc_algo = read_u8(payload, &mut pos)?;
            if enc_algo == 0 {
                let cch = read_u8(payload, &mut pos)? as usize;
                let _ = read_slice(payload, &mut pos, cch * 2)?;
            }
            let _enc_type = read_u8(payload, &mut pos)?;
            let _norm_ver = read_u8(payload, &mut pos)?;
        }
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
            0xFD => {
                // MS-TDS 2.2.6.1 requires a terminal DONE. A complete row
                // prefix does not authorize publishing a truncated packet.
                let status = read_u16(payload, &mut pos)?;
                let _command = read_u16(payload, &mut pos)?;
                // SqlClient 6.1.8 emits a four-byte zero placeholder
                // for client bulk DONE even on a modern TDS connection.
                let compact = status == 0 && payload[pos..] == [0; 4];
                const INCOMPLETE: u16 = 0x01 | 0x02 | 0x20 | 0x100;
                if status & INCOMPLETE != 0 || (!compact && payload.len() - pos != 8) {
                    return Err(SqlError::syntax("Invalid terminal bulk DONE.", 1));
                }
                return Ok((col_names, rows));
            }
            other => {
                return Err(SqlError::syntax(
                    format!("Unexpected token 0x{other:02X} in BulkLoad stream."),
                    1,
                ));
            }
        }
    }

    Err(SqlError::syntax("Missing terminal bulk DONE.", 1))
}

#[test]
fn bulk_requires_complete_successful_done() {
    let mut payload = vec![
        0x81, 1, 0, 0, 0, 0, 0, 0, 0, 0x26, 4, 1, b'v', 0, 0xd1, 4, 42, 0, 0, 0, 0xfd,
    ];
    let status = payload.len();
    payload.extend_from_slice(&[0; 8]);
    assert_eq!(
        parse_bulk_load_payload(&payload, false).unwrap().1,
        vec![vec![SqlValue::Int(42)]]
    );
    payload.extend_from_slice(&[0; 4]);
    payload[status] = 0x10;
    payload[status + 4] = 1;
    assert_eq!(
        parse_bulk_load_payload(&payload, false).unwrap().1,
        vec![vec![SqlValue::Int(42)]]
    );
    for end in 0..payload.len() {
        assert!(
            parse_bulk_load_payload(&payload[..end], false).is_err(),
            "accepted prefix {end}"
        );
    }
    for flag in [1u16, 2, 32, 256] {
        payload[status..status + 2].copy_from_slice(&flag.to_le_bytes());
        assert!(parse_bulk_load_payload(&payload, false).is_err());
    }
    payload[status..status + 2].fill(0);
    payload.push(0xd1);
    assert!(parse_bulk_load_payload(&payload, false).is_err());
}
