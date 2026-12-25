//! The JSON functions read a text node by node, as the server does: what they
//! never reach is not checked. A path is checked completely before the text.
use std::fmt::Display;
use std::ops::Range;

use rusqlite::types::Value;

/// SQL Server 2025 reports other states, and also reads a text that is one value.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum PathGrammar { Legacy, Sql2025 }

#[derive(PartialEq)]
pub(super) enum Seg {
    /// As written in the path: an escape is not decoded, also not in the text.
    Key(String),
    Idx(usize),
}

pub(super) struct Path {
    pub append: bool,
    pub strict: bool,
    pub steps: Vec<Seg>,
    /// JSON_MODIFY names a new property like this if an index addresses an object.
    first: char,
}

/// An error of a user function.
type Fault = String;

fn fault(number: i32, state: u8, message: impl Display) -> Fault {
    format!("TSQL_ERR_{number}_16_{state}:{message}")
}

/// The character at a place, or a period at the end of the text.
fn unexpected(what: &str, text: &str, at: usize) -> String {
    let found = text[at..].chars().next().unwrap_or('.');
    let position = text[..at].encode_utf16().count();
    format!("{what} is not properly formatted. Unexpected character '{found}' is found at position {position}.")
}

pub(super) fn parse(path: &str, grammar: PathGrammar, may_append: bool) -> Result<Path, Fault> {
    let modern = grammar == PathGrammar::Sql2025;
    let bytes = path.as_bytes();
    let byte = |at: usize| bytes.get(at).copied();
    let bad = |at: usize, state: u8, newer: u8| {
        fault(13607, if modern { newer } else { state }, unexpected("JSON path", path, at))
    };
    let blanks = |at: usize| at + bytes[at..].iter().take_while(|b| b.is_ascii_whitespace()).count();
    // The first letter decides which word it has to be.
    let word = |at: usize, word: &str, state: u8| -> Result<usize, Fault> {
        match word.bytes().enumerate().find(|&(i, letter)| byte(at + i) != Some(letter)) {
            Some((i, _)) => Err(bad(at + i, state, 22)),
            None => Ok(at + word.len()),
        }
    };
    let mut parsed = Path { append: false, strict: false, steps: Vec::new(), first: path.chars().next().unwrap_or('$') };
    let mut at = blanks(0);
    if byte(at) == Some(b'a') {
        at = word(at, "append", 12)?;
        if !may_append {
            return Err(bad(at, 12, 22));
        }
        parsed.append = true;
        at = blanks(at);
    }
    match byte(at) {
        Some(b'l') => at = blanks(word(at, "lax", 1)?),
        Some(b's') => {
            at = blanks(word(at, "strict", 2)?);
            parsed.strict = true;
        }
        _ => {}
    }
    if byte(at) != Some(b'$') {
        return Err(bad(at, 3, 22));
    }
    at += 1;
    while let Some(next) = byte(at) {
        match next {
            b'.' if byte(at + 1) == Some(b'"') => {
                let start = at + 2;
                let mut end = start;
                loop {
                    match byte(end) {
                        None => return Err(bad(start - 1, 9, 20)),
                        Some(b'"') => break,
                        Some(b'\\') => end = escape_end(bytes, end).ok_or_else(|| bad(end, 7, 20))?,
                        Some(_) => end += 1,
                    }
                }
                parsed.steps.push(Seg::Key(path[start..end].to_owned()));
                at = end + 1;
            }
            b'.' => {
                let start = at + 1;
                let part = |b: &u8| if modern { !matches!(b, b'.' | b'[' | b']' | b'"') && !b.is_ascii_whitespace() } else { b.is_ascii_alphanumeric() || *b == b'_' };
                let end = start + bytes[start..].iter().take_while(|b| part(b)).count();
                if start == end || !modern && bytes[start].is_ascii_digit() {
                    return Err(bad(start, 4, if byte(start).is_some_and(|b| b.is_ascii_whitespace()) { 22 } else { 14 }));
                }
                if byte(end) == Some(b'"') && !bytes[end + 1..].contains(&b'"') {
                    return Err(bad(end, 9, 14));
                }
                parsed.steps.push(Seg::Key(path[start..end].to_owned()));
                at = end;
            }
            b'[' => {
                at += 1;
                if modern { at = blanks(at); }
                let start = at;
                let mut index = 0_u32;
                while let Some(digit) = byte(at).filter(u8::is_ascii_digit) {
                    // The server only sees an overflow that makes the number smaller.
                    let next = index.wrapping_mul(10).wrapping_add(u32::from(digit - b'0'));
                    if next < index {
                        return Err(bad(at, 11, 14));
                    }
                    index = next;
                    at += 1;
                }
                let end = at;
                if modern { at = blanks(at); }
                if start == end || byte(at) != Some(b']') {
                    return Err(bad(at, 4, if byte(at).is_none() { 14 } else if start == end { 21 } else { 15 }));
                }
                parsed.steps.push(Seg::Idx(index as usize));
                at += 1;
            }
            _ if blanks(at) == path.len() => break,
            _ => return Err(bad(at, 4, 22)),
        }
    }
    Ok(parsed)
}

/// The end of the escape that starts with a backslash.
fn escape_end(bytes: &[u8], at: usize) -> Option<usize> {
    match bytes.get(at + 1)? {
        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => Some(at + 2),
        b'u' => bytes.get(at + 2..at + 6)?.iter().all(u8::is_ascii_hexdigit).then_some(at + 6),
        _ => None,
    }
}

/// The text of a string without its quotes.
fn decode(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_owned();
    }
    let bytes = raw.as_bytes();
    let (mut units, mut at) = (Vec::with_capacity(raw.len()), 0);
    while at < bytes.len() {
        let end = if bytes[at] == b'\\' { escape_end(bytes, at).unwrap_or(bytes.len()) } else {
            at + raw[at..].find('\\').unwrap_or(raw.len() - at)
        };
        if bytes[at] != b'\\' {
            units.extend(raw[at..end].encode_utf16());
        } else {
            units.push(match bytes[at + 1] {
                b'b' => 8,
                b'f' => 12,
                b'n' => 10,
                b'r' => 13,
                b't' => 9,
                b'u' => u16::from_str_radix(&raw[at + 2..end], 16).unwrap_or(0xFFFD),
                plain => u16::from(plain),
            });
        }
        at = end;
    }
    String::from_utf16_lossy(&units)
}

#[derive(Clone, Copy, PartialEq)]
enum Shape { Object, Array }

#[derive(Clone, PartialEq)]
enum Node {
    /// The name of a property, between its quotes.
    Key(Range<usize>),
    Begin(Shape, usize),
    /// The place of the closing bracket.
    End(usize),
    Scalar(Range<usize>),
    Finish,
}

#[derive(Clone, Copy, PartialEq)]
enum Expected { Colon, Value, First, Next, Nothing }

/// The place of the character that does not fit.
struct Unexpected(usize);

pub(super) struct Reader<T> {
    text: T,
    at: usize,
    open: Vec<Shape>,
    expected: Expected,
    /// The text can be a single value.
    scalars: bool,
    /// For JSON_MODIFY.
    changes: bool,
}

enum Target {
    Found(Node),
    /// The step that finds nothing, what it looked into, and whether a value follows.
    Missing(usize, Place, bool),
}

enum Place {
    /// The closing bracket, if the reader has passed it.
    Object(Option<usize>),
    Array,
    Scalar,
}

impl<T: AsRef<str>> Reader<T> {
    fn new(text: T, scalars: bool) -> Self {
        Self { text, at: 0, open: Vec::new(), expected: Expected::Value, scalars, changes: false }
    }

    fn peek(&mut self) -> Option<u8> {
        let bytes = self.text.as_ref().as_bytes();
        self.at += bytes[self.at..].iter().take_while(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n')).count();
        bytes.get(self.at).copied()
    }

    fn next(&mut self) -> Result<Node, Unexpected> {
        let mut next = self.peek();
        let shape = self.open.last().copied();
        match self.expected {
            Expected::Nothing => return if next.is_none() { Ok(Node::Finish) } else { Err(Unexpected(self.at)) },
            Expected::First | Expected::Next => {
                let close = if shape == Some(Shape::Object) { b'}' } else { b']' };
                if next == Some(close) {
                    self.open.pop();
                    self.at += 1;
                    self.after_value();
                    return Ok(Node::End(self.at - 1));
                }
                if self.expected == Expected::Next {
                    if next != Some(b',') {
                        return Err(Unexpected(self.at));
                    }
                    self.at += 1;
                    next = self.peek();
                }
                if shape == Some(Shape::Object) {
                    if next != Some(b'"') {
                        return Err(Unexpected(self.at));
                    }
                    let name = self.string()?;
                    self.expected = Expected::Colon;
                    return Ok(Node::Key(name.start + 1..name.end - 1));
                }
            }
            Expected::Colon => {
                if next != Some(b':') {
                    return Err(Unexpected(self.at));
                }
                self.at += 1;
                next = self.peek();
            }
            Expected::Value => {}
        }
        let start = self.at;
        let begin = match next {
            Some(b'{') => Some(Shape::Object),
            Some(b'[') => Some(Shape::Array),
            _ => None,
        };
        if let Some(shape) = begin {
            self.open.push(shape);
            self.at += 1;
            self.expected = Expected::First;
            return Ok(Node::Begin(shape, start));
        }
        if self.open.is_empty() && !self.scalars {
            return Err(Unexpected(start));
        }
        let scalar = if next == Some(b'"') { self.string()? } else { self.word()? };
        self.after_value();
        Ok(Node::Scalar(scalar))
    }

    fn after_value(&mut self) {
        self.expected = if self.open.is_empty() { Expected::Nothing } else { Expected::Next };
    }

    fn string(&mut self) -> Result<Range<usize>, Unexpected> {
        let start = self.at;
        let bytes = self.text.as_ref().as_bytes();
        let mut end = start + 1;
        loop {
            match bytes.get(end) {
                None | Some(0..0x20) => return Err(Unexpected(start)),
                Some(b'"') => break,
                Some(b'\\') => end = escape_end(bytes, end).ok_or(Unexpected(start))?,
                Some(_) => end += 1,
            }
        }
        self.at = end + 1;
        Ok(start..self.at)
    }

    /// A number, or one of the three words.
    fn word(&mut self) -> Result<Range<usize>, Unexpected> {
        let start = self.at;
        let rest = &self.text.as_ref().as_bytes()[start..];
        let length = rest.iter().take_while(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' | b':')).count();
        let word = &rest[..length];
        if !matches!(word, b"null" | b"true" | b"false") && !is_number(word) {
            return Err(Unexpected(start));
        }
        self.at += length;
        Ok(start..self.at)
    }

    /// Reads the rest of a node, and gives its end.
    fn finish(&mut self, node: &Node) -> Result<usize, Unexpected> {
        if let Node::Begin(..) = node {
            return self.close(self.open.len());
        }
        Ok(self.at)
    }

    /// Reads up to the end of the container at this depth, and gives the place behind it.
    fn close(&mut self, depth: usize) -> Result<usize, Unexpected> {
        while self.open.len() >= depth {
            self.next()?;
        }
        Ok(self.at)
    }

    /// A reader that found nothing stops at the next name or value. One that changes
    /// the text does not check that value, and tells that there is one.
    fn past_ends(&mut self) -> Result<bool, Unexpected> {
        loop {
            if self.open.last() == Some(&Shape::Array) && self.expected == Expected::Next && self.peek() == Some(b',') {
                return Ok(true);
            }
            if !matches!(self.next()?, Node::End(_)) {
                return Ok(false);
            }
        }
    }

    /// What follows a value in its container. The value behind a comma is not read.
    fn separator(&mut self) -> Result<(), Unexpected> {
        match self.peek() {
            Some(b',' | b']') => Ok(()),
            _ => Err(Unexpected(self.at)),
        }
    }

    fn rest(&mut self) -> Result<(), Unexpected> {
        while self.next()? != Node::Finish {}
        Ok(())
    }

    fn locate(&mut self, steps: &[Seg], matched: &mut bool) -> Result<Target, Unexpected> {
        *matched = steps.is_empty();
        let mut node = self.next()?;
        for (number, step) in steps.iter().enumerate() {
            let Node::Begin(shape, _) = node else {
                let more = self.past_ends()?;
                return Ok(Target::Missing(number, Place::Scalar, more));
            };
            let mut index = 0;
            let last = number + 1 == steps.len();
            loop {
                // An index is reached before its value is read.
                *matched = last && shape == Shape::Array && matches!(step, Seg::Idx(wanted) if index == *wanted && index > 0)
                    && self.peek() == Some(b',');
                node = self.next()?;
                let found = match (&node, step) {
                    (Node::End(at), _) => {
                        *matched = false;
                        let place = if shape == Shape::Object { Place::Object(Some(*at)) } else { Place::Array };
                        let more = self.past_ends()?;
                        return Ok(Target::Missing(number, place, more));
                    }
                    (Node::Key(name), Seg::Key(key)) => self.text.as_ref()[name.clone()] == **key,
                    (Node::Key(_), Seg::Idx(_)) => return Ok(Target::Missing(number, Place::Object(None), false)),
                    (_, Seg::Key(_)) => return Ok(Target::Missing(number, Place::Array, true)),
                    (_, Seg::Idx(wanted)) => index == *wanted,
                };
                *matched = found && last;
                if shape == Shape::Object {
                    node = self.next()?;
                }
                if found {
                    break;
                }
                self.finish(&node)?;
                index += 1;
            }
        }
        Ok(Target::Found(node))
    }

    /// The text of a scalar, and the kind that OPENJSON gives it.
    fn scalar(&self, at: Range<usize>) -> (Option<String>, i64) {
        let raw = &self.text.as_ref()[at];
        match raw.as_bytes()[0] {
            b'"' => (Some(decode(&raw[1..raw.len() - 1])), 1),
            b'n' => (None, 0),
            b't' | b'f' => (Some(raw.to_owned()), 3),
            _ => (Some(raw.to_owned()), 2),
        }
    }

    fn bad_text(&self, at: &Unexpected, state: u8) -> Fault {
        fault(13609, state, unexpected("JSON text", self.text.as_ref(), at.0))
    }
}

fn is_number(word: &[u8]) -> bool {
    let digits = |word: &[u8]| word.iter().take_while(|b| b.is_ascii_digit()).count();
    let mut rest = word.strip_prefix(b"-").unwrap_or(word);
    let whole = digits(rest);
    if whole == 0 || whole > 1 && rest[0] == b'0' {
        return false;
    }
    rest = &rest[whole..];
    if let Some(fraction) = rest.strip_prefix(b".") {
        let count = digits(fraction);
        if count == 0 {
            return false;
        }
        rest = &fraction[count..];
    }
    if let Some(exponent) = rest.strip_prefix(b"e").or_else(|| rest.strip_prefix(b"E")) {
        let exponent = exponent.strip_prefix(b"-").or_else(|| exponent.strip_prefix(b"+")).unwrap_or(exponent);
        let count = digits(exponent);
        return count > 0 && count == exponent.len();
    }
    rest.is_empty()
}

/// The state tells who looked for the property.
fn missing(state: u8) -> Fault {
    fault(13608, state, "Property cannot be found on the specified JSON path.")
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Wanted { Scalar, Container }

/// JSON_VALUE and JSON_QUERY. A column of OPENJSON reads its row with them, and has no limit of the length.
pub(super) fn read(
    json: &str, path: &str, wanted: Wanted, grammar: PathGrammar, state: u8, column: bool,
) -> Result<Value, Fault> {
    let path = parse(path, grammar, false)?;
    let mut reader = Reader::new(json, column || grammar == PathGrammar::Sql2025);
    let node = match reader.locate(&path.steps, &mut false) {
        Err(at) => return Err(reader.bad_text(&at, state)),
        Ok(Target::Missing(..)) if path.strict => return Err(missing(if column { 6 } else { 1 })),
        Ok(Target::Missing(..)) => return Ok(Value::Null),
        Ok(Target::Found(node)) => node,
    };
    match node {
        Node::Scalar(at) if wanted == Wanted::Scalar => {
            let Some(text) = reader.scalar(at).0 else { return Ok(Value::Null) };
            if !column && text.len() > 4000 && text.encode_utf16().count() > 4000 {
                return if path.strict {
                    Err(fault(13625, 1, "String value in the specified JSON path would be truncated."))
                } else {
                    Ok(Value::Null)
                };
            }
            Ok(Value::Text(text))
        }
        Node::Begin(..) if wanted == Wanted::Scalar => match reader.finish(&node) {
            Ok(_) if !path.strict => Ok(Value::Null),
            Ok(_) if column => Err(fault(13624, 1, "Object or array cannot be found in the specified JSON path.")),
            Ok(_) => Err(fault(13623, 2, "Scalar value cannot be found in the specified JSON path.")),
            Err(at) => Err(reader.bad_text(&at, state)),
        },
        Node::Begin(_, start) if wanted == Wanted::Container => match reader.finish(&node) {
            Ok(end) => Ok(Value::Text(json[start..end].to_owned())),
            Err(at) => Err(reader.bad_text(&at, state)),
        },
        Node::Scalar(at) if &json[at.clone()] == "null" => Ok(Value::Null),
        _ if !path.strict => Ok(Value::Null),
        _ if column => Err(fault(13624, 1, "Object or array cannot be found in the specified JSON path.")),
        _ => Err(fault(13624, 2, "Object or array cannot be found in the specified JSON path.")),
    }
}

/// JSON_PATH_EXISTS checks the whole text first, and has no error for it.
pub(super) fn exists(json: &str, path: &str, grammar: PathGrammar) -> Result<bool, Fault> {
    let path = parse(path, grammar, false)?;
    let modern = grammar == PathGrammar::Sql2025;
    Ok(Reader::new(json, modern).rest().is_ok()
        && matches!(Reader::new(json, modern).locate(&path.steps, &mut false), Ok(Target::Found(_))))
}

/// ISJSON. Without a kind it is an object or an array.
pub(super) fn is_json(json: &str, kind: &str) -> bool {
    let mut reader = Reader::new(json, true);
    let Ok(first) = reader.next() else { return false };
    let fits = match (&first, kind) {
        (_, "VALUE") => true,
        (Node::Begin(shape, _), "ARRAY") => *shape == Shape::Array,
        (Node::Begin(shape, _), "OBJECT") => *shape == Shape::Object,
        (Node::Scalar(at), "SCALAR") => !json[at.clone()].starts_with(['n', 't', 'f']),
        (Node::Begin(..), "") => true,
        _ => false,
    };
    fits && reader.rest().is_ok()
}

pub(super) fn modify(input: &str, path: &str, value: Option<&str>, grammar: PathGrammar) -> Result<String, Fault> {
    let path = parse(path, grammar, true)?;
    let Some(last) = path.steps.last() else {
        if path.append {
            return append_to_all(input, value, grammar);
        }
        return Err(fault(13619, 1, "Unsupported JSON path found in argument 2 of JSON_MODIFY."));
    };
    let mut reader = Reader::new(input, grammar == PathGrammar::Sql2025);
    reader.changes = true;
    change(&mut reader, input, &path, last, value).map_err(|at| reader.bad_text(&at, 7))?
}

/// `append $` adds to a text that is an array, and leaves an object as it is.
fn append_to_all(input: &str, value: Option<&str>, grammar: PathGrammar) -> Result<String, Fault> {
    let mut reader = Reader::new(input, grammar == PathGrammar::Sql2025);
    let read = (|| {
        let node = reader.next()?;
        let end = reader.finish(&node)?;
        reader.rest()?;
        Ok((matches!(node, Node::Begin(Shape::Array, _)), end))
    })();
    let (is_array, end) = read.map_err(|at| reader.bad_text(&at, 7))?;
    if !is_array {
        return Ok(input.to_owned());
    }
    let comma = if input[..end - 1].trim_end_matches([' ', '\t', '\r', '\n']).ends_with('[') { "" } else { "," };
    Ok([&input[..end - 1], comma, value.unwrap_or("null"), &input[end - 1..]].concat())
}

/// The new text, or the error of a strict path. The outer error is one of the old text.
fn change(
    reader: &mut Reader<&str>, input: &str, path: &Path, last: &Seg, value: Option<&str>,
) -> Result<Result<String, Fault>, Unexpected> {
    let new = value.unwrap_or("null");
    let unchanged = || Ok(Ok(input.to_owned()));
    let splice = |from: usize, to: usize, text: &str| [&input[..from], text, &input[to..]].concat();
    // Before a closing bracket.
    let add = |close: usize, member: &str| {
        let empty = input[..close].trim_end_matches([' ', '\t', '\r', '\n']).ends_with(['{', '[']);
        splice(close, close, &format!("{}{member}", if empty { "" } else { "," }))
    };
    match reader.locate(&path.steps, &mut false)? {
        Target::Found(node) => {
            let start = match &node {
                Node::Begin(_, start) => *start,
                Node::Scalar(at) => at.start,
                _ => return unchanged(),
            };
            let end = reader.finish(&node)?;
            reader.rest()?;
            if path.append {
                return Ok(match node {
                    Node::Begin(Shape::Array, _) => Ok(add(end - 1, new)),
                    _ if path.strict => Err(fault(13621, 1, "Array cannot be found in the specified JSON path.")),
                    _ => Ok(input.to_owned()),
                });
            }
            let Seg::Key(key) = last else { return Ok(Ok(splice(start, end, new))) };
            if value.is_some() || path.strict {
                return Ok(Ok(splice(start, end, new)));
            }
            // Without a value the property goes, together with one comma.
            let blank = [' ', '\t', '\r', '\n'];
            let before = input[..start].trim_end_matches([' ', '\t', '\r', '\n', ':']);
            let name = before.len() - key.len() - 2;
            let comma = input[..name].trim_end_matches(blank);
            if comma.ends_with(',') {
                return Ok(Ok(splice(comma.len() - 1, end, "")));
            }
            let after = input.len() - input[end..].trim_start_matches(blank).len();
            Ok(Ok(splice(name, if input[after..].starts_with(',') { after + 1 } else { end }, "")))
        }
        Target::Missing(..) if path.strict => Ok(Err(missing(2))),
        Target::Missing(step, place, more) => {
            if step + 1 < path.steps.len() {
                return unchanged();
            }
            let depth = path.steps.len();
            let close = match place {
                Place::Object(Some(close)) => close,
                Place::Object(None) => reader.close(depth)? - 1,
                Place::Array | Place::Scalar if more => return unchanged(),
                Place::Array | Place::Scalar => {
                    reader.rest()?;
                    return unchanged();
                }
            };
            reader.rest()?;
            let name = match last {
                Seg::Key(key) => key.clone(),
                Seg::Idx(_) => path.first.to_string(),
            };
            Ok(Ok(if path.append {
                add(close, &format!("\"{name}\":[{new}]"))
            } else if value.is_some() {
                add(close, &format!("\"{name}\":{new}"))
            } else {
                input.to_owned()
            }))
        }
    }
}

/// The rows of OPENJSON, read one after another. A damaged text has the rows before the damage.
pub(super) struct Rows {
    reader: Reader<String>,
    /// With columns, a row is a whole element, and an object is one row.
    typed: bool,
    /// The start and the depth of an object that is one row.
    whole: Option<(usize, usize)>,
    index: i64,
    /// Read behind the last row.
    pending: Option<Node>,
    ended: bool,
}

/// The kind of an object that is the only row of an OPENJSON with columns.
pub(super) const WHOLE: i64 = 6;

pub(super) struct Row {
    pub key: String,
    pub value: Option<String>,
    pub kind: i64,
}

impl Rows {
    pub fn open(json: String, path: &str, typed: bool, grammar: PathGrammar) -> Result<Self, Fault> {
        let path = parse(path, grammar, false)?;
        let mut reader = Reader::new(json, grammar == PathGrammar::Sql2025);
        let mut matched = false;
        let found = match reader.locate(&path.steps, &mut matched) {
            Err(at) => return Err(reader.bad_text(&at, if matched { 4 } else { 3 })),
            Ok(Target::Missing(..)) if path.strict => return Err(missing(if typed { 4 } else { 3 })),
            Ok(Target::Found(node)) => Some(node),
            Ok(Target::Missing(..)) => None,
        };
        let mut rows = Self { reader, typed, whole: None, index: 0, pending: None, ended: false };
        let depth = rows.reader.open.len();
        match &found {
            Some(Node::Begin(..)) => {
                let first = rows.next_node()?;
                // An empty container has no row, also with columns.
                rows.ended = matches!(first, Node::End(_));
                rows.pending = Some(first);
            }
            _ => rows.ended = true,
        }
        if rows.ended && path.strict {
            return Err(fault(13611, if typed { 2 } else { 1 },
                "Value referenced by JSON path is not an array or object and cannot be opened with OPENJSON."));
        }
        if typed && let Some(Node::Begin(Shape::Object, start)) = found {
            rows.whole = Some((start, depth));
        }
        Ok(rows)
    }

    fn next_node(&mut self) -> Result<Node, Fault> {
        self.reader.next().map_err(|at| self.reader.bad_text(&at, 4))
    }

    pub fn next(&mut self) -> Result<Option<Row>, Fault> {
        if self.ended {
            return Ok(None);
        }
        if let Some((start, depth)) = self.whole.take() {
            let end = self.reader.close(depth).map_err(|at| self.reader.bad_text(&at, 4))?;
            self.ended = true;
            return Ok(Some(Row { key: String::new(), value: Some(self.reader.text[start..end].to_owned()), kind: WHOLE }));
        }
        let mut node = match self.pending.take() {
            Some(node) => node,
            None => self.next_node()?,
        };
        let key = match &node {
            Node::End(_) | Node::Finish => {
                self.ended = true;
                return Ok(None);
            }
            Node::Key(name) => {
                let key = decode(&self.reader.text[name.clone()]);
                node = self.next_node()?;
                key
            }
            _ => self.index.to_string(),
        };
        let row = match &node {
            Node::Begin(shape, start) => {
                let end = self.reader.close(self.reader.open.len()).map_err(|at| self.reader.bad_text(&at, 4))?;
                Row { key, value: Some(self.reader.text[*start..end].to_owned()), kind: if *shape == Shape::Array { 4 } else { 5 } }
            }
            Node::Scalar(at) if self.typed => Row { key, value: Some(self.reader.text[at.clone()].to_owned()), kind: 0 },
            Node::Scalar(at) => {
                let (value, kind) = self.reader.scalar(at.clone());
                Row { key, value, kind }
            }
            _ => return Ok(None),
        };
        self.index += 1;
        if self.typed {
            self.reader.separator().map_err(|at| self.reader.bad_text(&at, 4))?;
        }
        Ok(Some(row))
    }
}
