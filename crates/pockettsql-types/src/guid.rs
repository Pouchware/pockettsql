use uuid::Uuid;

use crate::error::SqlError;

/// Convert a canonical RFC-4122 big-endian UUID into Microsoft SQL Server's mixed-endian 16-byte layout.
pub fn guid_to_bytes_le(be: [u8; 16]) -> [u8; 16] {
    Uuid::from_bytes(be).to_bytes_le()
}

/// Convert SQL Server's mixed-endian 16-byte layout back into canonical big-endian UUID bytes.
pub fn guid_from_bytes_le(le: [u8; 16]) -> [u8; 16] {
    *Uuid::from_bytes_le(le).as_bytes()
}

pub fn parse_guid_str(s: &str) -> Result<[u8; 16], SqlError> {
    let inner = s.trim().trim_start_matches('{').trim_end_matches('}');
    let candidate = if inner.len() > 36 {
        if inner.is_char_boundary(36) {
            &inner[..36]
        } else {
            return Err(SqlError::conversion_failed(s, "uniqueidentifier"));
        }
    } else {
        inner
    };
    let parsed = Uuid::parse_str(candidate)
        .map_err(|_| SqlError::conversion_failed(s, "uniqueidentifier"))?;
    Ok(*parsed.as_bytes())
}

pub fn format_guid_upper(be: &[u8; 16]) -> String {
    Uuid::from_bytes(*be)
        .hyphenated()
        .encode_upper(&mut Uuid::encode_buffer())
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_mixed_endian_roundtrip() {
        let be = parse_guid_str("00112233-4455-6677-8899-aabbccddeeff").unwrap();
        let le = guid_to_bytes_le(be);
        // u32 LE: 33 22 11 00, u16 LE: 55 44, u16 LE: 77 66, rest BE: 88 99 aa bb cc dd ee ff
        assert_eq!(
            le,
            [
                0x33, 0x22, 0x11, 0x00, 0x55, 0x44, 0x77, 0x66, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff
            ]
        );
        assert_eq!(guid_from_bytes_le(le), be);
        assert_eq!(
            format_guid_upper(&be),
            "00112233-4455-6677-8899-AABBCCDDEEFF"
        );
    }
}
