//! The binary form of `hierarchyid`, which sorts byte by byte in tree order,
//! and the methods of the type.

use crate::{SqlError, SqlType, SqlValue};

/// Number of the first value, the bits that start the code, and the widths of
/// its groups of value bits. A group ends with a zero, the last two with a one.
struct Range {
    first: i64,
    prefix: (u64, u32),
    groups: &'static [u32],
}

const RANGES: [Range; 12] = [
    Range { first: -281_479_271_682_120, prefix: (0b000_100, 6), groups: &[14, 21, 6, 3, 1, 3] },
    Range { first: -4_294_971_464, prefix: (0b000_101, 6), groups: &[19, 6, 3, 1, 3] },
    Range { first: -4_168, prefix: (0b000_110, 6), groups: &[5, 3, 1, 3] },
    Range { first: -72, prefix: (0b0010, 4), groups: &[2, 1, 3] },
    Range { first: -8, prefix: (0b0_0111, 5), groups: &[3] },
    Range { first: 0, prefix: (0b01, 2), groups: &[2] },
    Range { first: 4, prefix: (0b100, 3), groups: &[2] },
    Range { first: 8, prefix: (0b101, 3), groups: &[3] },
    Range { first: 16, prefix: (0b110, 3), groups: &[2, 1, 3] },
    Range { first: 80, prefix: (0b1110, 4), groups: &[3, 3, 1, 3] },
    Range { first: 1_104, prefix: (0b1_1110, 5), groups: &[5, 3, 1, 3] },
    Range { first: 5_200, prefix: (0b11_1110, 6), groups: &[19, 6, 3, 1, 3] },
];
const LAST: Range = Range { first: 4_294_972_496, prefix: (0b11_1111, 6), groups: &[14, 21, 6, 3, 1, 3] };
const MAX: i64 = 281_479_271_683_151;

/// One level is a list of numbers, such as `1.5`.
type Path = Vec<Vec<i64>>;

fn ranges() -> impl DoubleEndedIterator<Item = &'static Range> {
    RANGES.iter().chain(std::iter::once(&LAST))
}

#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    used: usize,
}

impl Bits {
    fn push(&mut self, value: u64, width: u32) {
        for bit in (0..width).rev() {
            if self.used.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if value >> bit & 1 == 1 && let Some(last) = self.bytes.last_mut() {
                *last |= 0x80 >> (self.used % 8);
            }
            self.used += 1;
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn peek(&self, width: u32) -> Option<u64> {
        (0..width as usize).try_fold(0, |value, i| {
            let bit = self.at + i;
            let byte = self.bytes.get(bit / 8)?;
            Some(value << 1 | u64::from(byte >> (7 - bit % 8) & 1))
        })
    }

    fn take(&mut self, width: u32) -> Option<u64> {
        let value = self.peek(width)?;
        self.at += width as usize;
        Some(value)
    }

    /// The zeros that fill the last byte end the value.
    fn finished(&self) -> bool {
        let left = self.bytes.len() * 8 - self.at;
        left < 8 && self.peek(u32::try_from(left).unwrap_or(0)) == Some(0)
    }
}

/// The bit after group `i`: ones around the single bit before the last group.
fn separator(groups: &[u32], i: usize) -> Option<u64> {
    (i + 1 < groups.len()).then(|| u64::from(i + 2 == groups.len()))
}

fn push_number(bits: &mut Bits, number: i64, ends_level: bool) -> Option<()> {
    // The number before a dot is stored one higher, so that a node sorts
    // between its left neighbour and the next one.
    let number = number.checked_add(i64::from(!ends_level))?;
    if number > MAX {
        return None;
    }
    let range = ranges().rev().find(|range| range.first <= number)?;
    bits.push(range.prefix.0, range.prefix.1);
    let value = u64::try_from(number - range.first).ok()?;
    let mut left: u32 = range.groups.iter().sum();
    for (i, &width) in range.groups.iter().enumerate() {
        left -= width;
        bits.push(value >> left & ((1 << width) - 1), width);
        if let Some(bit) = separator(range.groups, i) {
            bits.push(bit, 1);
        }
    }
    bits.push(u64::from(ends_level), 1);
    Some(())
}

fn encode(path: &Path) -> Option<Vec<u8>> {
    let mut bits = Bits::default();
    for level in path {
        for (i, &number) in level.iter().enumerate() {
            push_number(&mut bits, number, i + 1 == level.len())?;
        }
    }
    Some(bits.bytes)
}

fn decode(bytes: &[u8]) -> Option<Path> {
    let mut reader = Reader { bytes, at: 0 };
    let mut path = Path::new();
    let mut level = Vec::new();
    while !(level.is_empty() && reader.finished()) {
        let range = ranges().find(|range| reader.peek(range.prefix.1) == Some(range.prefix.0))?;
        reader.at += range.prefix.1 as usize;
        let mut value = 0;
        for (i, &width) in range.groups.iter().enumerate() {
            value = value << width | reader.take(width)?;
            if separator(range.groups, i).is_some() {
                reader.take(1)?;
            }
        }
        let number = range.first + i64::try_from(value).ok()?;
        if reader.take(1)? == 1 {
            level.push(number);
            path.push(std::mem::take(&mut level));
        } else {
            level.push(number - 1);
        }
    }
    Some(path)
}

fn text(path: &Path) -> String {
    let mut out = String::from("/");
    for level in path {
        for (i, number) in level.iter().enumerate() {
            if i > 0 {
                out.push('.');
            }
            out.push_str(&number.to_string());
        }
        out.push('/');
    }
    out
}

thread_local! {
    static DATABASE: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// The database of the request on this thread. The metadata of a CLR type names it.
pub fn enter_database(name: &str) {
    DATABASE.with_borrow_mut(|held| if held != name { name.clone_into(held) });
}

pub fn with_database<T>(read: impl FnOnce(&str) -> T) -> T {
    DATABASE.with_borrow(|name| read(name))
}

/// The name of a CLR type with its database.
pub fn full_name(ty: &SqlType) -> String {
    with_database(|database| format!("{database}.sys.{}", ty.sql_server_name()))
}

/// The state of the error of a text that a statement converts for the rows that it writes.
pub fn in_write(mut error: SqlError) -> SqlError {
    if error.number == 6522 && error.message.contains("SqlHierarchyId.Parse failed") {
        error.state = 1;
    }
    error
}

/// What JSON_OBJECT and JSON_ARRAY show for each value that is not NULL.
pub const JSON_ELEMENT: &str = "<SqlHierarchyId xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"/>";

const EXCEPTION: &str = "Microsoft.SqlServer.Types.HierarchyIdException";
const PARSE: &str = "SqlHierarchyId.Parse(SqlString input)";
const DESCENDANT: &str = "SqlHierarchyId.GetDescendant(SqlHierarchyId child1, SqlHierarchyId child2)";
const INIT: &str = "XmlIdGenerator.Init(OrdPath pordpathParent, OrdPath pordpathLeft, OrdPath pordpathRight)";

/// An exception of a CLR type, with the methods that it passed.
pub(crate) fn clr_error(ty: &str, exception: &str, message: &str, trace: &[&str]) -> SqlError {
    let trace: String = trace.iter().map(|method| format!("   at Microsoft.SqlServer.Types.{method}\r\n")).collect();
    clr_error_with(ty, exception, message, &trace)
}

fn clr_error_with(ty: &str, exception: &str, message: &str, trace: &str) -> SqlError {
    SqlError::new(6522, 16, 2, format!(
        "A .NET Framework error occurred during execution of user-defined routine or aggregate \"{ty}\": \r\n{exception}: {message}\r\n{exception}: \r\n{trace}."))
}

fn fault(message: &str, trace: &[&str]) -> SqlError {
    clr_error("hierarchyid", EXCEPTION, message, trace)
}

fn damaged(trace: &[&str], end: &str) -> SqlError {
    let mut error = fault("24000: SqlHierarchyId operation failed because HierarchyId object was constructed from an invalid binary string. ", trace);
    error.message.truncate(error.message.len() - 1);
    error.message.push_str(end);
    error.message.push('.');
    error
}

fn read(bytes: &[u8], trace: &[&str]) -> Result<Path, SqlError> {
    decode(bytes).ok_or_else(|| damaged(trace, ""))
}

/// Decimal digits of every script are digits here.
fn ascii_digit(c: char) -> char {
    const ZEROS: [u32; 37] = [
        0x660, 0x6F0, 0x7C0, 0x966, 0x9E6, 0xA66, 0xAE6, 0xB66, 0xBE6, 0xC66, 0xCE6, 0xD66, 0xDE6, 0xE50, 0xED0, 0xF20, 0x1040,
        0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80, 0x1A90, 0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0,
        0xA9F0, 0xAA50, 0xABF0, 0xFF10, 0x30,
    ];
    let value = ZEROS.iter().find_map(|zero| u32::from(c).checked_sub(*zero).filter(|digit| *digit < 10));
    value.and_then(|digit| char::from_digit(digit, 10)).unwrap_or(c)
}

pub fn parse(input: &str) -> Result<Vec<u8>, SqlError> {
    let invalid = |trace: &[&str]| fault(&format!(
        "24001: SqlHierarchyId.Parse failed because the input string '{input}' is not a valid string representation of a SqlHierarchyId node."), trace);
    if input == "/" {
        return Ok(Vec::new());
    }
    let ascii: String = input.chars().map(ascii_digit).collect();
    let inner = ascii.strip_prefix('/').and_then(|rest| rest.strip_suffix('/')).ok_or_else(|| invalid(&[PARSE]))?;
    let number = |text: &str| -> Option<i64> {
        let digits = text.strip_prefix('-').unwrap_or(text);
        let plain = digits.bytes().all(|b| b.is_ascii_digit()) && (text == "0" || !digits.starts_with('0'));
        plain.then(|| text.parse().ok()).flatten()
    };
    let path: Option<Path> = inner.split('/').map(|level| level.split('.').map(number).collect()).collect();
    let trace: &[&str] = if inner.is_empty() { &[PARSE] } else { &["OrdPath.InitFromString(String chDottedString)", PARSE] };
    path.and_then(|path| encode(&path)).ok_or_else(|| invalid(trace))
}

/// Bytes from outside: only the last byte is checked at once.
pub fn from_bytes(bytes: &[u8]) -> Result<Vec<u8>, SqlError> {
    if bytes.last() == Some(&0) {
        return Err(damaged(&[
            "OrdPath.Init(Byte[] bytes, UInt32 byteLength)", "SqlHierarchyId.Read(BinaryReader r)",
        ], "   at SqlHierarchyId::.DeserializeValidate(IntPtr , SqlHierarchyId& , CClrLobContext* )\r\n"));
    }
    Ok(bytes.to_vec())
}

/// Conversion from or to a CLR type.
pub fn convert(value: &SqlValue, source: &SqlType, target: &SqlType) -> Result<SqlValue, SqlError> {
    let bytes = match value {
        SqlValue::Binary(bytes) if source.is_clr() => bytes.clone(),
        SqlValue::Binary(bytes) => from_bytes(bytes)?,
        other => parse(&other.to_display_string())?,
    };
    let name = source.sql_server_name();
    match target {
        SqlType::VarBinary(Some(n)) | SqlType::Binary(n) if bytes.len() > usize::from(*n) => Err(SqlError::new(9801, 16, 1,
            format!("Error converting sys.{name} to binary. The result would be truncated."))),
        SqlType::Binary(n) if bytes.len() < usize::from(*n) => Err(SqlError::new(6207, 16, 1, format!(
            "Error converting sys.{name} to fixed length binary type. The result would be padded and cannot be converted back."))),
        ty if ty.is_string() => {
            let mut text = to_text(&bytes)?;
            if let SqlType::Char(n) | SqlType::NChar(n) | SqlType::VarChar(Some(n)) | SqlType::NVarChar(Some(n)) = target {
                let (used, width) = (text.encode_utf16().count(), usize::from(*n));
                if used > width {
                    return Err(clr_error_with(name, TRUNCATION, &format!(
                        "Trying to convert return value or output parameter of size {} bytes to a T-SQL type with a smaller size limit of {} bytes.",
                        used * 2, width * 2),
                        "   at System.Data.SqlServer.Internal.CXVariantBase.StringToWSTR(String pstrValue, Int64 cbMaxLength, Int32 iOffset, EPadding ePad)\r\n"));
                }
                if matches!(target, SqlType::Char(_) | SqlType::NChar(_)) {
                    text.push_str(&" ".repeat(width - used));
                }
            }
            Ok(SqlValue::String(text))
        }
        _ => Ok(SqlValue::Binary(bytes)),
    }
}

const TRUNCATION: &str = "System.Data.SqlServer.TruncationException";

/// `TRY_CAST` does not hide a text that is too long for its type.
pub fn is_truncation(error: &SqlError) -> bool {
    error.number == 6522 && error.message.contains(TRUNCATION)
}

pub fn to_text(bytes: &[u8]) -> Result<String, SqlError> {
    read(bytes, &[
        "OrdPath.GetBits(UInt16 startBit, UInt16 nBits, UInt64& bits)",
        "OrdPath.ExtractOrd(UInt16& bitOffset, UInt32 stage, Int64& ord)",
        "OrdPath.ExtractComponent(UInt16& bitOffset, SComponent& component, levelType& type)",
        "OrdPath.ToString()",
    ]).map(|path| text(&path))
}

pub fn level(bytes: &[u8]) -> Result<usize, SqlError> {
    read(bytes, &["OrdPath.ParseTheBinary()", "SqlHierarchyId.GetLevel()"]).map(|path| path.len())
}

/// The node `levels` above, or none above the root.
pub fn ancestor(bytes: &[u8], levels: i64) -> Result<Option<Vec<u8>>, SqlError> {
    const METHOD: &str = "SqlHierarchyId.GetAncestor(Int32 n)";
    if levels < 0 {
        return Err(clr_error("hierarchyid", "System.ArgumentOutOfRangeException",
            "Specified argument was out of the range of valid values.\r\nParameter name: 24011: SqlHierarchyId.GetAncestor failed because 'n' was negative.", &[METHOD]));
    }
    let mut path = read(bytes, &["OrdPath.SetToAncestor(Byte[] bytes, UInt32& byteLength, UInt32 levelsUp)", METHOD])?;
    let Some(kept) = usize::try_from(levels).ok().and_then(|levels| path.len().checked_sub(levels)) else { return Ok(None) };
    path.truncate(kept);
    Ok(encode(&path))
}

/// The bits up to the last one. Zeros only fill the last byte.
fn used_bits(bytes: &[u8]) -> usize {
    bytes.last().map_or(0, |last| bytes.len() * 8 - last.trailing_zeros().min(8) as usize)
}

/// Compares the bits, also those of a damaged value.
pub fn is_descendant(node: &[u8], parent: &[u8]) -> bool {
    let bits = used_bits(parent);
    let (whole, rest) = (bits / 8, bits % 8);
    used_bits(node) >= bits && node[..whole] == parent[..whole]
        && (rest == 0 || (node[whole] ^ parent[whole]) >> (8 - rest) == 0)
}

pub fn reparented(node: &[u8], old_root: &[u8], new_root: &[u8]) -> Result<Vec<u8>, SqlError> {
    let trace = &["SqlHierarchyId.GetReparentedValue(SqlHierarchyId oldRoot, SqlHierarchyId newRoot)"];
    let (node, old, mut new) = (read(node, trace)?, read(old_root, trace)?, read(new_root, trace)?);
    let rest = node.strip_prefix(old.as_slice()).ok_or_else(|| fault(&format!(
        "24009: SqlHierarchyId.GetReparentedValue failed because 'oldRoot' was not an ancestor node of 'this'.  'oldRoot' was '{}', and 'this' was '{}'.",
        text(&old), text(&node)), trace))?;
    new.extend_from_slice(rest);
    encode(&new).ok_or_else(|| damaged(trace, ""))
}

/// A new child between two others. Without neighbours it is the first child.
pub fn descendant(parent: &[u8], child1: Option<&[u8]>, child2: Option<&[u8]>) -> Result<Vec<u8>, SqlError> {
    let mut path = read(parent, &[DESCENDANT])?;
    let node = |child: Option<&[u8]>| child.map(|child| read(child, &[DESCENDANT])).transpose();
    let (child1, child2) = (node(child1)?, node(child2)?);
    // First both must be below the parent, then both directly below it.
    let last = |node: &Option<Path>, name: &str, deep: bool| -> Result<Option<(Path, Vec<i64>)>, SqlError> {
        let Some(node) = node else { return Ok(None) };
        match node.strip_prefix(path.as_slice()) {
            Some([level]) => Ok(Some((node.clone(), level.clone()))),
            Some([_, ..]) if !deep => Ok(None),
            _ => {
                let fake = "OrdPath.ExtractOrdComponentFake(OrdPath parent, Boolean fLeft, UInt16& bitOffset, Int64& ord, levelType& type)";
                let trace: &[&str] = if deep { &[fake, INIT, DESCENDANT] } else { &[INIT, DESCENDANT] };
                Err(fault(&format!(
                    "24008: SqlHierarchyId.GetDescendant failed because '{name}' must be a child of 'this'.  '{name}' was '{}' and 'this' was '{}'.",
                    text(node), text(&path)), trace))
            }
        }
    };
    last(&child1, "child1", false)?;
    last(&child2, "child2", false)?;
    let (left, right) = (last(&child1, "child1", true)?, last(&child2, "child2", true)?);
    let level = match (left, right) {
        (None, None) => vec![1],
        (Some((_, a)), None) => vec![a[0] + 1],
        (None, Some((_, b))) => vec![b[0] - 1],
        (Some((left, a)), Some((right, b))) => {
            if encode(&left) >= encode(&right) {
                return Err(fault(&format!(
                    "24007: SqlHierarchyId.GetDescendant failed because 'child1' must be less than 'child2'.  'child1' was '{}' and 'child2' was '{}'.",
                    text(&left), text(&right)), &[INIT, DESCENDANT]));
            }
            between(&a, &b)
        }
    };
    path.push(level);
    encode(&path).ok_or_else(|| damaged(&[DESCENDANT], ""))
}

fn between(a: &[i64], b: &[i64]) -> Vec<i64> {
    let same = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    match (a.get(same), b.get(same)) {
        // `b` continues `a`.
        (None, Some(next)) => [a, &[next - 1]].concat(),
        (Some(x), Some(y)) if y - x > 1 => [&a[..same], &[x + 1]].concat(),
        _ => match a.get(same + 1) {
            Some(next) => [&a[..=same], &[next + 1]].concat(),
            None => [a, &[1]].concat(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_have_the_bytes_of_sql_server() {
        for (path, bytes) in [
            ("/", ""), ("/1/", "58"), ("/1/2/", "5B40"), ("/1.1/", "62C0"), ("/1.2.3/", "639E"), ("/0/", "48"),
            ("/-1/", "3F80"), ("/-8/", "3880"), ("/-9/", "2DF8"), ("/-72/", "2088"), ("/-73/", "1BEEFC"), ("/3/", "78"),
            ("/4/", "84"), ("/7/", "9C"), ("/8/", "A2"), ("/15/", "BE"), ("/16/", "C110"), ("/79/", "DBF0"),
            ("/80/", "E00440"), ("/1103/", "EEEFC0"), ("/1104/", "F00088"), ("/5200/", "F80000000220"),
            ("/99999/", "F80005A447E0"), ("/-4168/", "180044"), ("/-4169/", "17FFFFBF77E0"), ("/1/2/3/4/5/", "5B5F0C60"),
            ("/281479271683151/", "FFFFF7FFFFDFBBF0"), ("/-281479271682120/", "1000000000000110"),
        ] {
            let value = parse(path).unwrap();
            assert_eq!(value.iter().map(|b| format!("{b:02X}")).collect::<String>(), bytes, "{path}");
            assert_eq!(to_text(&value).unwrap(), path);
        }
        for text in ["", "1", "/1", "//", "/a/", "/ 1/", " /1/", "/+1/", "/01/", "/1./", "/281479271683152/"] {
            assert_eq!(parse(text).unwrap_err().number, 6522, "{text}");
        }
        assert_eq!(to_text(&[0xFF, 0xFF]).unwrap_err().number, 6522);
    }
}
