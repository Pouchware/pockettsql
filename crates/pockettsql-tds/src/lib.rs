mod transaction;
mod temporal;
pub use temporal::{OffsetBasis, decode_temporal_payload};
mod ansi;
pub mod bulk;
pub mod client;
pub mod conn;
pub mod fedauth;
pub mod login7;
pub mod packet;
pub mod prelogin;
pub mod rpc;
pub mod smp;
pub mod tls;
pub mod tokens;

pub use client::{TdsClient, TdsClientConfig, TdsEncryptMode, tds_query_plain};
pub use conn::{
    ConnectionLimits, LoginRateLimiter, TlsPolicy, handle_connection,
    handle_connection_with_limits, set_dedicated_io_shard,
};
pub use fedauth::FedAuthConfig;
pub use packet::{DEFAULT_MAX_TDS_MESSAGE_BYTES, PacketHeader, PacketType, read_tds_message_limited};
pub use tls::{generate_self_signed_tls_config, load_tls_config_from_pem};

#[cfg(test)]
mod tests {
    use super::login7::deobfuscate_password;
    use super::packet::{PacketHeader, PacketType};
    use super::tokens::{encode_colmetadata, encode_done, encode_loginack, encode_row};
    use pockettsql_types::{ColumnMeta, SqlDecimal, SqlType, SqlValue};

    #[test]
    fn packet_header_roundtrip() {
        let hdr = PacketHeader {
            packet_type: PacketType::TabularResult,
            status: 0x01,
            length: 512,
            spid: 51,
            packet_id: 1,
            window: 0,
        };
        let bytes = hdr.to_bytes();
        assert_eq!(bytes[0], 0x04);
        assert_eq!(bytes[1], 0x01);
        assert_eq!(u16::from_be_bytes([bytes[2], bytes[3]]), 512);
        assert_eq!(u16::from_be_bytes([bytes[4], bytes[5]]), 51);
        let parsed = PacketHeader::from_bytes(&bytes).unwrap();
        assert_eq!(parsed, hdr);
    }

    #[test]
    fn password_deobfuscation_matches_ms_tds() {
        // 's' = 0x73, 'a' = 0x61 in UTF-16LE -> [0x73, 0x00, 0x61, 0x00]
        let plain = [0x73_u8, 0x00, 0x61, 0x00];
        let obf: Vec<u8> = plain
            .iter()
            .map(|&b| b.rotate_right(4) ^ 0xA5)
            .collect();
        assert_eq!(deobfuscate_password(&obf), "sa");
    }

    #[test]
    fn loginack_uses_big_endian_tds_version_and_done_is_8_bytes() {
        let mut buf = Vec::new();
        encode_loginack(&mut buf, "Microsoft SQL Server");
        // Token 0xAD, len(u16 LE), interface(1), TDSVersion(4 bytes BE)
        assert_eq!(buf[0], 0xAD);
        assert_eq!(&buf[4..8], &[0x74, 0x00, 0x00, 0x04]);

        let mut done = Vec::new();
        encode_done(&mut done, 0xFD, 0x0010, 0x00C1, 42);
        // 1 byte token + 2 status + 2 curcmd + 8 rowcount = 13 bytes
        assert_eq!(done.len(), 13);
        assert_eq!(u64::from_le_bytes(done[5..13].try_into().unwrap()), 42);
    }

    #[test]
    fn colmetadata_and_row_encoding_smoke() {
        let cols = vec![
            ColumnMeta::new("Id", SqlType::Int, false, true),
            ColumnMeta::new(
                "Bal",
                SqlType::Decimal {
                    precision: 18,
                    scale: 2,
                },
                false,
                false,
            ),
        ];
        let mut buf = Vec::new();
        encode_colmetadata(&mut buf, &cols);
        encode_row(
            &mut buf,
            &cols,
            &[
                SqlValue::Int(7),
                SqlValue::Decimal(SqlDecimal::parse("123.45").unwrap()),
            ],
        ).unwrap();
        assert_eq!(buf[0], 0x81);
        assert!(buf.contains(&0xD1));
    }

    #[test]
    fn bulk_nbcrow_and_unknown_len_plp_roundtrip() {
        use super::bulk::parse_bulk_load_payload;

        let mut buf = Vec::new();
        buf.push(0x81);
        buf.extend_from_slice(&2_u16.to_le_bytes());

        // Col 0: Id INTN
        buf.extend_from_slice(&0_u32.to_le_bytes());
        buf.extend_from_slice(&0x0009_u16.to_le_bytes());
        buf.push(0x26);
        buf.push(4);
        buf.push(2);
        buf.extend_from_slice(&b"I\x00d\x00"[..]);

        // Col 1: Text NVARCHAR(MAX)
        buf.extend_from_slice(&0_u32.to_le_bytes());
        buf.extend_from_slice(&0x0009_u16.to_le_bytes());
        buf.push(0xE7);
        buf.extend_from_slice(&0xFFFF_u16.to_le_bytes());
        buf.extend_from_slice(&[0x09, 0x04, 0xD0, 0x00, 0x34]);
        buf.push(1);
        buf.extend_from_slice(&b"T\x00"[..]);

        // Row 0: NBCROW with Col 0 = 7, Col 1 = 2 chunks + PLP_UNKNOWN_LEN
        buf.push(0xD2);
        buf.push(0x00);
        buf.push(4);
        buf.extend_from_slice(&7_i32.to_le_bytes());
        buf.extend_from_slice(&0xFFFF_FFFF_FFFF_FFFE_u64.to_le_bytes());
        let p1 = b"H\x00e\x00l\x00";
        let p2 = b"l\x00o\x00";
        buf.extend_from_slice(&(p1.len() as u32).to_le_bytes());
        buf.extend_from_slice(p1);
        buf.extend_from_slice(&(p2.len() as u32).to_le_bytes());
        buf.extend_from_slice(p2);
        buf.extend_from_slice(&0_u32.to_le_bytes());

        // Row 1: NBCROW with Col 0 = 8, Col 1 = NULL via bitmap
        buf.push(0xD2);
        buf.push(0x02);
        buf.push(4);
        buf.extend_from_slice(&8_i32.to_le_bytes());

        buf.push(0xFD);
        buf.extend_from_slice(&[0u8; 12]);

        let (names, rows) = parse_bulk_load_payload(&buf, false).unwrap();
        assert_eq!(names, vec!["Id", "T"]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], SqlValue::Int(7));
        assert_eq!(rows[0][1], SqlValue::String("Hello".into()));
        assert_eq!(rows[1][0], SqlValue::Int(8));
        assert_eq!(rows[1][1], SqlValue::Null);
    }

    #[test]
    fn plp_chunks_never_cross_packet_payload_boundaries() {
        use super::tokens::write_plp_bytes_aligned;

        let max_body = 4088usize;
        let payload: Vec<u8> = (0..100_000usize).map(|i| ((i % 251) + 1) as u8).collect();
        for prefix_len in [0usize, 1, 17, 4082, 4083, 4084, 4085, 4086, 4087, 4088, 4089] {
            let mut buf = vec![0xAAu8; prefix_len];
            write_plp_bytes_aligned(&mut buf, &payload, max_body);

            let mut pos = prefix_len;
            let total = u64::from_le_bytes(buf[pos..pos + 8].try_into().unwrap()) as usize;
            assert_eq!(total, payload.len());
            pos += 8;

            let mut rebuilt = Vec::with_capacity(total);
            loop {
                let clen = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
                pos += 4;
                if clen == 0 {
                    break;
                }
                let start = pos;
                let end = pos + clen;
                assert_eq!(
                    start / max_body,
                    (end - 1) / max_body,
                    "prefix_len={prefix_len}: PLP chunk [{start}..{end}) crossed max_body={max_body} boundary"
                );
                rebuilt.extend_from_slice(&buf[start..end]);
                pos = end;
            }
            assert_eq!(rebuilt, payload);
        }
    }

    #[test]
    fn trailing_message_or_envchange_always_ends_with_final_done() {
        use pockettsql_types::{ColumnMeta, ExecOutput, ResultSet, SqlType};
        use super::conn::encode_outputs;

        let assert_ends_with_final_done = |outputs: &[ExecOutput]| {
            let mut buf = Vec::new();
            encode_outputs(&mut buf, outputs, false, false, 4088);
            assert!(buf.len() >= 13, "response shorter than DONE token");
            let tail = &buf[buf.len() - 13..];
            assert_eq!(tail[0], 0xFD, "expected DONE token at end of SQL batch");
            let status = u16::from_le_bytes([tail[1], tail[2]]);
            assert_eq!(status & 0x0001, 0, "DONE_MORE bit must be clear on final DONE");
        };

        assert_ends_with_final_done(&[
            ExecOutput::RowCount { count: 1, is_select: false },
            ExecOutput::message("Column was created"),
        ]);
        assert_ends_with_final_done(&[ExecOutput::message("only print")]);
        assert_ends_with_final_done(&[
            ExecOutput::ResultSet(ResultSet {
                columns: vec![ColumnMeta {
                    name: "X".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    is_identity: false,
                    hidden: false,
                    crypto_meta: None,
                    collation: None,
                    user_type: None,
                }],
                rows: vec![vec![SqlValue::Int(1)]],
            }),
            ExecOutput::message("after select"),
        ]);
    }
}
