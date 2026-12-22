//! Code pages of `varchar` text. `code_pages.tsv` holds, for each page, the
//! characters of the bytes from 0x80 and the other characters that SQL Server
//! converts to a similar one, such as `ş` to `s` in 1252.
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

#[derive(Debug)]
pub struct CodePage {
    pub number: u16,
    high: Vec<char>,
    bytes: HashMap<char, u8>,
}

static PAGES: LazyLock<Vec<CodePage>> =
    LazyLock::new(|| include_str!("code_pages.tsv").lines().filter_map(CodePage::read).collect());
static LATIN1: LazyLock<&'static CodePage> = LazyLock::new(|| CodePage::find(1252).expect("code page 1252"));

impl CodePage {
    fn read(line: &str) -> Option<Self> {
        let hex = |text: &str| u32::from_str_radix(text, 16).ok();
        let mut fields = line.split('\t');
        let number = fields.next()?.parse().ok()?;
        let codes = fields.next()?;
        let high: Vec<char> = (0..128).map(|i| char::from_u32(hex(codes.get(i * 4..i * 4 + 4)?)?)).collect::<Option<_>>()?;
        let mut bytes = HashMap::new();
        for pair in fields.next()?.split(' ') {
            let (from, to) = pair.split_once(':')?;
            bytes.insert(char::from_u32(hex(from)?)?, u8::try_from(hex(to)?).ok()?);
        }
        bytes.extend(high.iter().copied().zip(0x80..=0xff));
        Some(Self { number, high, bytes })
    }

    /// `None` for UTF-8 and for the double-byte pages, which keep their text.
    pub fn find(number: u16) -> Option<&'static Self> {
        PAGES.iter().find(|page| page.number == number)
    }

    /// The size of text in a code page. The double-byte pages use two bytes
    /// outside ASCII, except for the narrow kana of 932.
    pub fn stored_bytes(number: u16, text: &str) -> usize {
        text.chars().map(|c| Self::char_bytes(number, c)).sum()
    }

    fn char_bytes(number: u16, c: char) -> usize {
        match number {
            65001 => c.len_utf8(),
            _ if c.is_ascii() => 1,
            932 if ('\u{ff61}'..='\u{ff9f}').contains(&c) => 1,
            932 | 936 | 949 | 950 => 2,
            _ => c.len_utf16(),
        }
    }

    /// The longest start of the text that fits in `width` bytes.
    pub fn prefix(number: u16, text: &str, width: usize) -> &str {
        let mut used = 0;
        let end = text.char_indices().find(|(_, c)| {
            used += Self::char_bytes(number, *c);
            used > width
        });
        end.map_or(text, |(at, _)| &text[..at])
    }

    /// Code page 1252.
    pub fn latin1() -> &'static Self {
        *LATIN1
    }

    /// A character outside the page becomes `?` for each UTF-16 unit.
    pub fn encode<'a>(&self, text: &'a str) -> Cow<'a, [u8]> {
        if text.is_ascii() {
            return Cow::Borrowed(text.as_bytes());
        }
        let mut out = Vec::with_capacity(text.len());
        for c in text.chars() {
            match u8::try_from(c) {
                Ok(byte @ ..0x80) => out.push(byte),
                _ => match self.bytes.get(&c) {
                    Some(byte) => out.push(*byte),
                    None => out.extend(std::iter::repeat_n(b'?', c.len_utf16())),
                },
            }
        }
        Cow::Owned(out)
    }

    pub fn character(&self, byte: u8) -> char {
        byte.checked_sub(0x80).map_or(char::from(byte), |i| self.high[usize::from(i)])
    }

    pub fn decode(&self, bytes: &[u8]) -> String {
        bytes.iter().map(|byte| self.character(*byte)).collect()
    }

    /// The text as it is after storage in this code page.
    pub fn fit<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if text.is_ascii() || text.chars().all(|c| c.is_ascii() || self.bytes.get(&c).is_some_and(|b| self.character(*b) == c)) {
            return Cow::Borrowed(text);
        }
        Cow::Owned(self.decode(&self.encode(text)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_keeps_its_own_characters_and_finds_similar_ones() {
        let fit = |page, text: &'static str| CodePage::find(page).unwrap().fit(text).into_owned();
        assert_eq!(fit(1252, "ışĞİ é€"), "isGI é€");
        assert_eq!(fit(1254, "ışĞİ é€"), "ışĞİ é€");
        assert_eq!(fit(1252, "日😀Ω"), "???O");
        assert_eq!(fit(1251, "Привет"), "Привет");
        assert_eq!(CodePage::find(1254).unwrap().encode("ışĞ").as_ref(), [0xfd, 0xfe, 0xd0]);
        for page in PAGES.iter() {
            let all: Vec<u8> = (0..=255).collect();
            assert_eq!(page.encode(&page.decode(&all)).as_ref(), all, "{}", page.number);
        }
        assert!(CodePage::find(65001).is_none());
    }
}
