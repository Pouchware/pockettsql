//! Text that becomes a value of the xml type. SQL Server refuses text that is
//! not well formed and stores the rest without its declaration, quotes,
//! entities and insignificant white space.
use crate::error::SqlError;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Source { Unicode, Ansi, Unknown }

struct Element {
    name: String,
    namespaces: usize,
    preserve: bool,
}

struct Parser {
    text: Vec<char>,
    at: usize,
    out: String,
    open: Vec<Element>,
    namespaces: Vec<(String, String)>,
    /// The last start tag still has no `>`.
    pending: bool,
    preserve: bool,
    allow_dtd: bool,
    source: Source,
    run: String,
    /// The run holds a character reference or CDATA.
    marked: bool,
}

const XML_URI: &str = "http://www.w3.org/XML/1998/namespace";

/// `style` is the one of CONVERT: 1 keeps white space, 2 allows a DTD.
pub fn canonical(text: &str, source: Source, style: i64) -> Result<String, SqlError> {
    let mut parser = Parser {
        text: text.chars().collect(),
        at: 0,
        out: String::with_capacity(text.len()),
        open: Vec::new(),
        namespaces: Vec::new(),
        pending: false,
        preserve: style & 1 != 0,
        allow_dtd: style & 2 != 0,
        source,
        run: String::new(),
        marked: false,
    };
    parser.content()?;
    Ok(parser.out)
}

fn is_name_start(c: char) -> bool { c.is_alphabetic() || c == '_' }

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '\u{b7}' | '\u{300}'..='\u{36f}')
}

fn is_space(c: char) -> bool { matches!(c, ' ' | '\t' | '\r' | '\n') }

fn is_xml_char(c: char) -> bool { is_space(c) || (c >= ' ' && !matches!(c, '\u{fffe}' | '\u{ffff}')) }

impl Parser {
    fn peek(&self) -> Option<char> { self.text.get(self.at).copied() }

    fn starts_with(&self, token: &str) -> bool {
        token.chars().enumerate().all(|(i, c)| self.text.get(self.at + i) == Some(&c))
    }

    /// An error at the current character, or at the last one of the text.
    fn error(&self, number: i32, message: &str) -> SqlError {
        let at = self.at.min(self.text.len().saturating_sub(1));
        let before = &self.text[..at];
        let line = before.iter().filter(|c| **c == '\n').count() + 1;
        let column = before.iter().rev().take_while(|c| **c != '\n').count() + 1;
        SqlError::new(number, 16, 1, format!("XML parsing: line {line}, character {column}, {message}"))
    }

    fn end_of_input(&self) -> SqlError { self.error(9400, "unexpected end of input") }

    fn skip_space(&mut self) -> bool {
        let start = self.at;
        while self.peek().is_some_and(is_space) { self.at += 1; }
        self.at > start
    }

    /// The text up to `token`, which is consumed too.
    fn until(&mut self, token: &str) -> Option<String> {
        let start = self.at;
        while self.at < self.text.len() {
            if self.starts_with(token) {
                let found = self.text[start..self.at].iter().collect();
                self.at += token.chars().count();
                return Some(found);
            }
            self.at += 1;
        }
        None
    }

    fn content(&mut self) -> Result<(), SqlError> {
        while let Some(c) = self.peek() {
            match c {
                '<' => {
                    self.at += 1;
                    self.markup()?;
                }
                '&' => {
                    self.at += 1;
                    let c = self.reference()?.ok_or_else(|| {
                        self.at -= 1;
                        self.error(9448, "well formed check: undeclared entity")
                    })?;
                    self.run.push(c);
                    self.marked = true;
                }
                ']' if self.starts_with("]]>") => return Err(self.error(9454, "no ']]>' in element content")),
                '\r' => {
                    if self.text.get(self.at + 1) != Some(&'\n') { self.run.push('\n'); }
                    self.at += 1;
                }
                c if !is_xml_char(c) => return Err(self.error(9420, "illegal xml character")),
                c => {
                    self.run.push(c);
                    self.at += 1;
                }
            }
        }
        if !self.open.is_empty() {
            return Err(self.end_of_input());
        }
        self.flush();
        Ok(())
    }

    /// Write the text that was read since the last markup.
    fn flush(&mut self) {
        let run = std::mem::take(&mut self.run);
        let marked = std::mem::take(&mut self.marked);
        let blank = run.chars().all(is_space);
        let preserve = self.open.last().map_or(self.preserve, |e| e.preserve);
        if run.is_empty() || (blank && !marked && !preserve) {
            return;
        }
        self.finish_tag();
        for c in run.chars() {
            match c {
                '&' => self.out.push_str("&amp;"),
                '<' => self.out.push_str("&lt;"),
                '>' => self.out.push_str("&gt;"),
                '\r' => self.out.push_str("&#x0D;"),
                c if blank => self.out.push_str(&format!("&#x{:02X};", u32::from(c))),
                c => self.out.push(c),
            }
        }
    }

    fn finish_tag(&mut self) {
        if std::mem::take(&mut self.pending) { self.out.push('>'); }
    }

    fn markup(&mut self) -> Result<(), SqlError> {
        let first = self.at == 1;
        match self.peek() {
            None => Err(self.end_of_input()),
            Some('!') => {
                self.at += 1;
                self.declaration()
            }
            Some('?') => {
                self.at += 1;
                self.instruction()
            }
            Some('/') if !first => {
                self.at += 1;
                self.end_tag()
            }
            Some(_) => {
                self.flush();
                self.start_tag()
            }
        }
    }

    fn declaration(&mut self) -> Result<(), SqlError> {
        if self.peek() == Some('-') {
            self.at += 1;
            let syntax = |p: &Self| p.error(9424, "incorrect comment syntax");
            if self.peek() != Some('-') { return Err(syntax(self)); }
            self.at += 1;
            let Some(comment) = self.until("--") else { return Err(syntax(self)) };
            if self.peek() != Some('>') { return Err(self.error(9412, "'>' expected")); }
            self.at += 1;
            self.flush();
            self.finish_tag();
            self.out.push_str(&format!("<!--{comment}-->"));
            return Ok(());
        }
        if self.peek() == Some('[') {
            for expected in "[CDATA[".chars() {
                if self.peek() != Some(expected) { return Err(self.error(9423, "incorrect CDATA section syntax")); }
                self.at += 1;
            }
            let Some(data) = self.until("]]>") else { return Err(self.error(9423, "incorrect CDATA section syntax")) };
            self.run.push_str(&data.replace("\r\n", "\n").replace('\r', "\n"));
            self.marked = true;
            return Ok(());
        }
        if !self.open.is_empty() || !self.starts_with("DOCTYPE") {
            return Err(self.error(9422, "incorrect document syntax"));
        }
        if !self.allow_dtd {
            return Err(SqlError::new(6359, 16, 1, "Parsing XML with internal subset DTDs not allowed. Use CONVERT with style option 2 to enable limited internal subset DTD support."));
        }
        let mut subset = false;
        while let Some(c) = self.peek() {
            self.at += 1;
            match c {
                '[' => subset = true,
                ']' => subset = false,
                '>' if !subset => return Ok(()),
                _ => {}
            }
        }
        Err(self.end_of_input())
    }

    fn instruction(&mut self) -> Result<(), SqlError> {
        let start = self.at;
        match self.peek() {
            None => return Err(self.end_of_input()),
            Some(c) if !is_name_start(c) => return Err(self.error(9421, "illegal name character")),
            _ => {}
        }
        while self.peek().is_some_and(is_name_char) { self.at += 1; }
        let target: String = self.text[start..self.at].iter().collect();
        if target == "xml" {
            if start != 2 { return Err(self.error(9438, "text/xmldecl not at the beginning of input")); }
            return self.xml_declaration();
        }
        if target.eq_ignore_ascii_case("xml") {
            return Err(self.error(9439, "namespaces beginning with \"xml\" are reserved"));
        }
        if self.peek().is_some_and(|c| !is_space(c) && c != '?') {
            return Err(self.error(9421, "illegal name character"));
        }
        self.skip_space();
        let Some(data) = self.until("?>") else {
            return Err(self.error(9451, "incorrect processing instruction syntax"));
        };
        self.flush();
        self.finish_tag();
        self.out.push_str(&format!("<?{target} {data}?>"));
        Ok(())
    }

    fn xml_declaration(&mut self) -> Result<(), SqlError> {
        let syntax = |p: &Self| if p.at >= p.text.len() { p.end_of_input() } else { p.error(9441, "incorrect xml declaration syntax") };
        let mut expected = &["version", "encoding", "standalone"][..];
        let mut encoding = None;
        loop {
            let spaced = self.skip_space();
            if self.starts_with("?>") && expected.len() < 3 { break; }
            let start = self.at;
            while self.peek().is_some_and(is_name_char) { self.at += 1; }
            let name: String = self.text[start..self.at].iter().collect();
            let Some(place) = expected.iter().position(|e| *e == name).filter(|p| spaced && (*p == 0 || expected.len() < 3)) else {
                return Err(syntax(self));
            };
            expected = &expected[place + 1..];
            self.skip_space();
            if self.peek() != Some('=') { return Err(syntax(self)); }
            self.at += 1;
            self.skip_space();
            let Some(quote) = self.peek().filter(|c| matches!(c, '"' | '\'')) else { return Err(syntax(self)) };
            self.at += 1;
            let Some(value) = self.until(&quote.to_string()) else { return Err(self.end_of_input()) };
            let valid = match name.as_str() {
                "version" => value == "1.0",
                "standalone" => matches!(value.as_str(), "yes" | "no"),
                _ => {
                    encoding = Some(value.to_ascii_lowercase());
                    true
                }
            };
            if !valid {
                self.at -= 1;
                return Err(syntax(self));
            }
        }
        self.at += 1;
        if let Some(encoding) = encoding {
            let wide = matches!(encoding.as_str(), "utf-16" | "ucs-2" | "iso-10646-ucs-2" | "unicode");
            let known = wide || ["utf-8", "us-ascii", "ascii", "iso-8859-", "windows-", "gb2312", "gbk", "gb18030", "big5", "shift_jis", "shift-jis", "euc-", "koi8-"]
                .iter().any(|name| encoding.starts_with(name));
            if !known { return Err(self.error(9401, "unrecognized encoding")); }
            if self.source != Source::Unknown && wide != (self.source == Source::Unicode) {
                return Err(self.error(9402, "unable to switch the encoding"));
            }
        }
        self.at += 1;
        Ok(())
    }

    fn end_tag(&mut self) -> Result<(), SqlError> {
        if self.peek().is_none() { return Err(self.end_of_input()); }
        let name = self.qualified_name()?;
        self.skip_space();
        if self.peek() != Some('>') { return Err(self.error(9412, "'>' expected")); }
        if self.open.last().is_none_or(|e| e.name != name) {
            return Err(self.error(9436, "end tag does not match start tag"));
        }
        self.at += 1;
        self.flush();
        if std::mem::take(&mut self.pending) {
            self.out.push_str("/>");
        } else {
            self.out.push_str(&format!("</{name}>"));
        }
        if let Some(element) = self.open.pop() { self.namespaces.truncate(element.namespaces); }
        Ok(())
    }

    fn qualified_name(&mut self) -> Result<String, SqlError> {
        let start = self.at;
        for part in 0.. {
            if !self.peek().is_some_and(is_name_start) {
                return Err(self.error(9455, "illegal qualified name character"));
            }
            while self.peek().is_some_and(is_name_char) { self.at += 1; }
            if self.peek() != Some(':') { break; }
            if part == 1 { return Err(self.error(9456, "multiple colons in qualified name")); }
            self.at += 1;
        }
        Ok(self.text[start..self.at].iter().collect())
    }

    fn start_tag(&mut self) -> Result<(), SqlError> {
        let name = self.qualified_name()?;
        let mut attributes: Vec<(String, String)> = Vec::new();
        let namespaces = self.namespaces.len();
        let mut preserve = self.open.last().map_or(self.preserve, |e| e.preserve);
        let empty = loop {
            let spaced = self.skip_space();
            match self.peek() {
                None => return Err(self.end_of_input()),
                Some('>') => break false,
                Some('/') => {
                    self.at += 1;
                    if self.peek() != Some('>') { return Err(self.error(9412, "'>' expected")); }
                    break true;
                }
                Some(_) if !spaced => return Err(if attributes.is_empty() {
                    self.error(9455, "illegal qualified name character")
                } else {
                    self.error(9410, "whitespace expected")
                }),
                Some(_) => {}
            }
            let attribute = self.qualified_name()?;
            self.skip_space();
            if self.peek() != Some('=') { return Err(self.error(9414, "equal expected")); }
            self.at += 1;
            self.skip_space();
            let value = self.attribute_value()?;
            if attribute == "xml:space" { preserve = value == "preserve"; }
            if let Some(prefix) = attribute.strip_prefix("xmlns:").or((attribute == "xmlns").then_some("")) {
                self.namespaces.push((prefix.to_owned(), value.clone()));
            }
            attributes.push((attribute, value));
        };
        self.check_names(&name, &attributes, namespaces)?;
        self.at += 1;
        self.finish_tag();
        self.out.push('<');
        self.out.push_str(&name);
        for (attribute, value) in &attributes {
            self.out.push_str(&format!(" {attribute}=\""));
            for c in value.chars() {
                match c {
                    '&' => self.out.push_str("&amp;"),
                    '<' => self.out.push_str("&lt;"),
                    '>' => self.out.push_str("&gt;"),
                    '"' => self.out.push_str("&quot;"),
                    '\t' | '\n' | '\r' => self.out.push_str(&format!("&#x{:02X};", u32::from(c))),
                    c => self.out.push(c),
                }
            }
            self.out.push('"');
        }
        if empty {
            self.out.push_str("/>");
            self.namespaces.truncate(namespaces);
        } else {
            self.pending = true;
            self.open.push(Element { name, namespaces, preserve });
        }
        Ok(())
    }

    /// The rules of namespaces. An error is reported at the end of the tag.
    fn check_names(&self, name: &str, attributes: &[(String, String)], own: usize) -> Result<(), SqlError> {
        for (prefix, uri) in &self.namespaces[own..] {
            if prefix == "xmlns" {
                return Err(self.error(9465, "XML namespace prefix 'xmlns' is reserved for use by XML."));
            }
            if (prefix == "xml") != (uri == XML_URI) {
                return Err(self.error(9464, "XML namespace prefix 'xml' can only be associated with the URI http://www.w3.org/XML/1998/namespace. This URI cannot be used with other prefixes."));
            }
            if uri.is_empty() && !prefix.is_empty() {
                return Err(self.error(9460, "non default namespace with empty uri"));
            }
        }
        let uri = |name: &str| match name.split_once(':') {
            None => Ok(String::new()),
            Some(("xml" | "xmlns", _)) => Ok(XML_URI.to_owned()),
            Some((prefix, _)) => self.namespaces.iter().rev().find(|(p, _)| p == prefix).map(|(_, uri)| uri.clone())
                .ok_or_else(|| self.error(9459, "undeclared prefix")),
        };
        uri(name)?;
        let mut seen = Vec::with_capacity(attributes.len());
        for (attribute, _) in attributes {
            let local = if attribute.starts_with("xmlns:") { attribute } else { attribute.rsplit(':').next().unwrap_or(attribute) };
            let key = (uri(attribute)?, local);
            if seen.contains(&key) { return Err(self.error(9437, "duplicate attribute")); }
            seen.push(key);
        }
        Ok(())
    }

    fn attribute_value(&mut self) -> Result<String, SqlError> {
        let Some(quote) = self.peek().filter(|c| matches!(c, '"' | '\'')) else {
            return Err(self.error(9413, "A string literal was expected"));
        };
        self.at += 1;
        let mut value = String::new();
        let mut undeclared = false;
        loop {
            match self.peek() {
                None => return Err(self.end_of_input()),
                Some(c) if c == quote => break,
                Some('<') => return Err(self.error(9415, "well formed check: no '<' in attribute value")),
                Some('&') => {
                    self.at += 1;
                    match self.reference()? {
                        Some(c) => value.push(c),
                        None => undeclared = true,
                    }
                }
                Some('\r') if self.text.get(self.at + 1) == Some(&'\n') => self.at += 1,
                Some(c) if is_space(c) => {
                    value.push(' ');
                    self.at += 1;
                }
                Some(c) if !is_xml_char(c) => return Err(self.error(9420, "illegal xml character")),
                Some(c) => {
                    value.push(c);
                    self.at += 1;
                }
            }
        }
        if undeclared { return Err(self.error(9448, "well formed check: undeclared entity")); }
        self.at += 1;
        Ok(value)
    }

    /// The character after `&`, or None for an entity that is not declared.
    fn reference(&mut self) -> Result<Option<char>, SqlError> {
        if self.peek().is_none() { return Err(self.end_of_input()); }
        let semicolon = |p: &mut Self| if p.peek() == Some(';') {
            p.at += 1;
            Ok(())
        } else {
            Err(p.error(9411, "semicolon expected"))
        };
        if self.peek() == Some('#') {
            self.at += 1;
            let radix = if self.peek() == Some('x') { self.at += 1; 16 } else { 10 };
            let mut code = 0u32;
            let start = self.at;
            while let Some(digit) = self.peek().and_then(|c| c.to_digit(radix)) {
                code = code.saturating_mul(radix).saturating_add(digit);
                self.at += 1;
            }
            if self.at == start || self.peek().is_some_and(char::is_alphanumeric) {
                return Err(if radix == 16 { self.error(9416, "hexadecimal digit expected") } else { self.error(9417, "decimal digit expected") });
            }
            let Some(c) = char::from_u32(code).filter(|c| is_xml_char(*c)) else {
                return Err(self.error(9420, "illegal xml character"));
            };
            semicolon(self)?;
            return Ok(Some(c));
        }
        if !self.peek().is_some_and(is_name_start) { return Err(self.error(9421, "illegal name character")); }
        let start = self.at;
        while self.peek().is_some_and(is_name_char) { self.at += 1; }
        let name: String = self.text[start..self.at].iter().collect();
        semicolon(self)?;
        Ok(match name.as_str() {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_the_form_of_sql_server() {
        for (text, stored) in [
            ("<a></a>", "<a/>"), ("<a  b = '1'  />", "<a b=\"1\"/>"), ("<a b='\"'/>", "<a b=\"&quot;\"/>"),
            ("<a> <b/> </a>", "<a><b/></a>"), ("<a xml:space=\"preserve\"> <b/> </a>", "<a xml:space=\"preserve\">&#x20;<b/>&#x20;</a>"),
            ("<a> x <b/> y </a>", "<a> x <b/> y </a>"), ("<a>&#32;&#13;</a>", "<a>&#x20;&#x0D;</a>"),
            ("<a><![CDATA[<x>&]]></a>", "<a>&lt;x&gt;&amp;</a>"), ("<a b=\"&#10;x\ny\"/>", "<a b=\"&#x0A;x y\"/>"),
            ("<?xml version=\"1.0\"?>\n<a/>", "<a/>"), ("<a><?pi?></a>", "<a><?pi ?></a>"), (" ", ""), ("a<b/>c", "a<b/>c"), ("<a/>>", "<a/>&gt;"),
        ] {
            let first = canonical(text, Source::Unicode, 0).unwrap();
            assert_eq!(first, stored, "{text}");
            assert_eq!(canonical(&first, Source::Unknown, 0).unwrap(), stored, "{text}");
        }
    }

    #[test]
    fn reports_the_place_of_an_error() {
        for (text, number, line, column) in [
            ("<a>", 9400, 1, 3), ("<a", 9400, 1, 2), ("<a></b>", 9436, 1, 7), ("<a b=1/>", 9413, 1, 6), ("<a b=\"1\" b=\"2\"/>", 9437, 1, 16),
            ("<a>&x;</a>", 9448, 1, 6), ("<a b=\"&x;\"/>", 9448, 1, 10), ("<a>&</a>", 9421, 1, 5), ("</a>", 9455, 1, 2), ("<a></a></a>", 9436, 1, 11),
            ("<p:a/>", 9459, 1, 6), ("<a>\n\n<b></a>", 9436, 3, 7), ("<!-- a -- b --><a/>", 9412, 1, 10), ("<a>&#xD800;</a>", 9420, 1, 11),
            ("<?xml?><a/>", 9441, 1, 6), ("<?xml version=\"2.0\"?><a/>", 9441, 1, 19), ("<?xml version=\"1.0\" encoding=\"utf-8\"?><a/>", 9402, 1, 38),
            (" <?xml version=\"1.0\"?><a/>", 9438, 1, 7), ("<a:b:c xmlns:a=\"u\"/>", 9456, 1, 5),
        ] {
            let error = canonical(text, Source::Unicode, 0).unwrap_err();
            assert_eq!(error.number, number, "{text}");
            assert!(error.message.starts_with(&format!("XML parsing: line {line}, character {column},")), "{text}: {}", error.message);
        }
    }
}
