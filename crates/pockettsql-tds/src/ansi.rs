//! Default server collation (SQL_Latin1_General_CP1_CI_AS, sort id 52).
//! A byte sequence valid in both encodings must follow the collation flag.
use pockettsql_types::SqlError;
use std::borrow::Cow;

pub(crate) fn is_utf8(collation: &[u8]) -> bool {
    collation.get(3).is_some_and(|flags| flags & 4 != 0)
}

pub(crate) fn append(dst: &mut String, bytes: &[u8], utf8: bool) -> Result<(), SqlError> {
    if utf8 || bytes.is_ascii() {
        dst.push_str(
            std::str::from_utf8(bytes)
                .map_err(|_| SqlError::new(245, 16, 1, "Invalid UTF-8 text."))?,
        );
    } else {
        dst.extend(bytes.iter().copied().map(cp1252_byte_to_char));
    }
    Ok(())
}

pub(crate) fn decode(bytes: &[u8], utf8: bool) -> Result<String, SqlError> {
    let mut result = String::with_capacity(bytes.len());
    append(&mut result, bytes, utf8)?;
    Ok(result)
}

pub(crate) fn encode(s: &str) -> Cow<'_, [u8]> {
    if s.is_ascii() {
        return Cow::Borrowed(s.as_bytes());
    }
    Cow::Owned(
        s.chars()
            .map(|c| {
                if let Ok(byte) = u8::try_from(u32::from(c))
                    && cp1252_byte_to_char(byte) == c
                {
                    return byte;
                }
                // Unrepresentable characters use the default code page substitution.
                (0x80..=0x9f)
                    .find(|&b| cp1252_byte_to_char(b) == c)
                    .unwrap_or(b'?')
            })
            .collect(),
    )
}

fn cp1252_byte_to_char(b: u8) -> char {
    match b {
        0x80 => '€',
        0x82 => '‚',
        0x83 => 'ƒ',
        0x84 => '„',
        0x85 => '…',
        0x86 => '†',
        0x87 => '‡',
        0x88 => 'ˆ',
        0x89 => '‰',
        0x8A => 'Š',
        0x8B => '‹',
        0x8C => 'Œ',
        0x8E => 'Ž',
        0x91 => '‘',
        0x92 => '’',
        0x93 => '“',
        0x94 => '”',
        0x95 => '•',
        0x96 => '–',
        0x97 => '—',
        0x98 => '˜',
        0x99 => '™',
        0x9A => 'š',
        0x9B => '›',
        0x9C => 'œ',
        0x9E => 'ž',
        0x9F => 'Ÿ',
        other => other as char,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_page_is_selected_by_metadata() {
        let bytes: Vec<_> = (0..=255).collect();
        assert_eq!(
            encode(&decode(&bytes, false).unwrap()).as_ref(),
            bytes.as_slice()
        );
        assert_eq!(decode(&[0xc3, 0xa9], false).unwrap(), "Ã©");
        assert_eq!(decode(&[0xc3, 0xa9], true).unwrap(), "é");
        assert!(decode(&[0x80], true).is_err());
    }
}
