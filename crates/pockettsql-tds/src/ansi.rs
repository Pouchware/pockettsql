//! Text of the types `char`, `varchar` and `text`. A byte sequence valid in
//! several encodings must follow the collation, where no code page means UTF-8.
use std::borrow::Cow;

use pockettsql_types::{CodePage, SqlError};

pub(crate) type Page = Option<&'static CodePage>;

pub(crate) fn encode(text: &str, page: Page) -> Cow<'_, [u8]> {
    page.map_or(Cow::Borrowed(text.as_bytes()), |page| page.encode(text))
}

pub(crate) fn append(dst: &mut String, bytes: &[u8], page: Page) -> Result<(), SqlError> {
    match page {
        Some(page) if !bytes.is_ascii() => dst.extend(bytes.iter().map(|byte| page.character(*byte))),
        _ => dst.push_str(
            std::str::from_utf8(bytes)
                .map_err(|_| SqlError::new(245, 16, 1, "Invalid UTF-8 text."))?,
        ),
    }
    Ok(())
}

pub(crate) fn decode(bytes: &[u8], page: Page) -> Result<String, SqlError> {
    let mut result = String::with_capacity(bytes.len());
    append(&mut result, bytes, page)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pockettsql_types::CollationInfo;

    #[test]
    fn code_page_is_selected_by_metadata() {
        let latin1 = Some(CodePage::latin1());
        let bytes: Vec<_> = (0..=255).collect();
        assert_eq!(encode(&decode(&bytes, latin1).unwrap(), latin1).as_ref(), bytes.as_slice());
        assert_eq!(decode(&[0xc3, 0xa9], latin1).unwrap(), "Ã©");
        assert_eq!(decode(&[0xc3, 0xa9], None).unwrap(), "é");
        assert!(decode(&[0x80], None).is_err());
        let page = |name| CollationInfo::sent_page(&CollationInfo::find(name).unwrap().wire()).map(|p| p.number);
        assert_eq!(page("Turkish_CI_AS"), Some(1254));
        assert_eq!(page("SQL_Latin1_General_CP1254_CI_AS"), Some(1254));
        assert_eq!(page("Cyrillic_General_100_BIN2"), Some(1251));
        assert_eq!(page("Turkish_100_CI_AS_SC_UTF8"), None);
        assert_eq!(page("Latin1_General_BIN"), Some(1252));
    }
}
