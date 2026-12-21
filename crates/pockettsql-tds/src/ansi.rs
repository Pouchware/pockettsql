//! Default server collation (SQL_Latin1_General_CP1_CI_AS, sort id 52).
//! A byte sequence valid in both encodings must follow the collation flag.
use pockettsql_types::{SqlError, util::cp1252_byte_to_char};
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
