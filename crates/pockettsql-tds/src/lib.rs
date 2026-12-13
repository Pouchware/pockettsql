pub mod bulk;
pub mod conn;
pub mod login7;
pub mod packet;
pub mod prelogin;
pub mod rpc;
pub mod smp;
pub mod tls;
pub mod tokens;

pub use conn::{
    ConnectionLimits, FedAuthConfig, LoginRateLimiter, TlsPolicy, handle_connection,
    handle_connection_with_limits,
};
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
            ColumnMeta {
                name: "Id".into(),
                sql_type: SqlType::Int,
                nullable: false,
                is_identity: true,
            },
            ColumnMeta {
                name: "Bal".into(),
                sql_type: SqlType::Decimal {
                    precision: 18,
                    scale: 2,
                },
                nullable: false,
                is_identity: false,
            },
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
        );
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

        let (names, rows) = parse_bulk_load_payload(&buf).unwrap();
        assert_eq!(names, vec!["Id", "T"]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], SqlValue::Int(7));
        assert_eq!(rows[0][1], SqlValue::String("Hello".into()));
        assert_eq!(rows[1][0], SqlValue::Int(8));
        assert_eq!(rows[1][1], SqlValue::Null);
    }
}
