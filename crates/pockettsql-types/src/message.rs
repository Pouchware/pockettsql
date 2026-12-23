//! Message texts of RAISERROR, FORMATMESSAGE and THROW.
use crate::{SqlError, SqlType, SqlValue};
use std::borrow::Cow;

/// EXEC and an RPC refuse a value without a name after one with a name.
pub fn unnamed_argument(position: usize) -> SqlError {
    SqlError::new(119, 15, 1, format!(
        "Must pass parameter number {position} and subsequent parameters as '@name = value'. After the form '@name = value' has been used, all subsequent parameters must be passed in the form '@name = value'."))
}

/// The longest message in UTF-16 units.
const LIMIT: usize = 2047;

/// One substitution value. The type decides which specification accepts it.
#[derive(Debug, Clone, PartialEq)]
pub enum Argument<'a> {
    Null,
    /// A tinyint or smallint.
    Small(i64),
    Int(i64),
    BigInt(i64),
    Text(Cow<'a, str>),
    Binary(Cow<'a, [u8]>),
    /// A constant that no specification accepts, such as `1.5`.
    Other,
}

impl From<&SqlValue> for Argument<'static> {
    fn from(value: &SqlValue) -> Self {
        match value {
            SqlValue::Null => Self::Null,
            SqlValue::TinyInt(n) => Self::Small((*n).into()),
            SqlValue::SmallInt(n) => Self::Small((*n).into()),
            SqlValue::Int(n) => Self::Int((*n).into()),
            SqlValue::BigInt(n) => Self::BigInt(*n),
            SqlValue::String(s) => Self::Text(s.clone().into()),
            SqlValue::Binary(b) => Self::Binary(b.clone().into()),
            _ => Self::Other,
        }
    }
}

/// Whether a value of this type can be a substitution parameter.
pub fn accepts(ty: &SqlType) -> bool {
    matches!(ty, SqlType::Null | SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt)
        || (ty.is_string() && !matches!(ty, SqlType::Text | SqlType::NText | SqlType::Xml))
        || matches!(ty, SqlType::Binary(_) | SqlType::VarBinary(_))
}

pub fn refused_type(name: &str, parameter: usize) -> SqlError {
    SqlError::new(2748, 16, 1, format!(
        "Cannot specify {name} data type (parameter {parameter}) as a substitution parameter."))
}

/// Cut a long text and end it with three dots.
pub fn limit(text: String) -> String {
    if text.encode_utf16().take(LIMIT + 1).count() <= LIMIT {
        return text;
    }
    let mut units = 0;
    let mut out: String = text.chars().take_while(|c| {
        units += c.len_utf16();
        units <= LIMIT - 3
    }).collect();
    out.push_str("...");
    out
}

#[derive(Default)]
struct Spec {
    left: bool,
    plus: bool,
    space: bool,
    alternate: bool,
    zero: bool,
    width: usize,
    precision: Option<usize>,
}

impl Spec {
    fn pad(&self, prefix: &str, body: &str, zero: bool, out: &mut String) {
        let fill = self.width.min(LIMIT).saturating_sub(prefix.chars().count() + body.chars().count());
        let blanks = |out: &mut String| out.extend(std::iter::repeat_n(' ', fill));
        if self.left {
            out.push_str(prefix);
            out.push_str(body);
            blanks(out);
        } else if zero {
            out.push_str(prefix);
            out.extend(std::iter::repeat_n('0', fill));
            out.push_str(body);
        } else {
            blanks(out);
            out.push_str(prefix);
            out.push_str(body);
        }
    }

    fn number(&self, value: i64, conversion: char, wide: bool, out: &mut String) {
        let bits = if wide { value.cast_unsigned() } else { value.cast_unsigned() & u64::from(u32::MAX) };
        let mut digits = match conversion {
            'd' | 'i' => value.unsigned_abs().to_string(),
            'u' => bits.to_string(),
            'o' => format!("{bits:o}"),
            'x' => format!("{bits:x}"),
            _ => format!("{bits:X}"),
        };
        if let Some(precision) = self.precision {
            if precision == 0 && value == 0 {
                digits.clear();
            }
            digits = format!("{digits:0>width$}", width = precision.min(LIMIT));
        }
        let prefix = match conversion {
            'd' | 'i' if value < 0 => "-",
            'd' | 'i' if self.plus => "+",
            'd' | 'i' if self.space => " ",
            'o' if self.alternate && !digits.starts_with('0') => "0",
            'x' if self.alternate && value != 0 => "0x",
            'X' if self.alternate && value != 0 => "0X",
            _ => "",
        };
        self.pad(prefix, &digits, self.zero && self.precision.is_none(), out);
    }
}

struct Arguments<'a> {
    values: &'a [Argument<'a>],
    at: usize,
}

impl<'a> Arguments<'a> {
    /// A missing value prints like NULL.
    fn next(&mut self) -> &'a Argument<'a> {
        self.at += 1;
        self.values.get(self.at - 1).unwrap_or(&Argument::Null)
    }

    fn mismatch(&self) -> SqlError {
        SqlError::new(2786, 16, 1, format!(
            "The data type of substitution parameter {} does not match the expected type of the format specification.", self.at))
    }

    fn size(&mut self) -> Result<usize, SqlError> {
        match self.next() {
            Argument::Null => Ok(0),
            Argument::Small(n) | Argument::Int(n) => Ok(usize::try_from(*n).unwrap_or(0)),
            _ => Err(self.mismatch()),
        }
    }
}

/// The severity and the text of a message that the system procedures raise.
pub fn system(number: i32) -> Option<(i32, &'static str)> {
    Some(match number {
        15009 => (16, "The object '%s' does not exist in database '%s' or is invalid for this operation."),
        15070 => (10, "Object '%s' was successfully marked for recompilation."),
        15165 => (16, "Could not find object '%s' or you do not have permission."),
        15197 => (16, "There is no text for object '%s'."),
        15250 => (16, "The database name component of the object qualifier must be the name of the current database."),
        15305 => (16, "The @TriggerType parameter value must be 'insert', 'update', or 'delete'."),
        15469 => (10, "No constraints are defined on object '%s', or you do not have permissions."),
        15470 => (10, "No foreign keys reference table '%s', or you do not have permissions on referencing tables."),
        15472 => (10, "The object '%s' does not have any indexes, or you do not have permissions."),
        15574 => (10, "This object does not have any statistics."),
        15575 => (10, "This object does not have any statistics or indexes."),
        15645 => (16, "Column '%s' does not exist."),
        15646 => (16, "Column '%s' is not a computed column."),
        15647 => (10, "No views with schema binding reference table '%s'."),
        _ => return None,
    })
}

/// Replace the specifications of RAISERROR, which follow printf.
pub fn format(template: &str, values: &[Argument<'_>]) -> Result<String, SqlError> {
    let mut out = String::with_capacity(template.len());
    let mut arguments = Arguments { values, at: 0 };
    let mut rest = template;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let text = &rest[start..];
        if let Some(after) = text.strip_prefix("%%") {
            out.push('%');
            rest = after;
            continue;
        }
        rest = substitute(text, &mut arguments, &mut out)?;
    }
    out.push_str(rest);
    Ok(limit(out))
}

/// Write the value of the specification at the start of `text` and return the
/// text after it.
fn substitute<'t>(text: &'t str, arguments: &mut Arguments<'_>, out: &mut String) -> Result<&'t str, SqlError> {
    let invalid = || SqlError::new(2787, 16, 1, format!("Invalid format specification: '{text}'."));
    let bytes = text.as_bytes();
    let mut at = 1;
    let mut spec = Spec::default();
    while let Some(flag) = bytes.get(at) {
        match flag {
            b'-' => spec.left = true,
            b'+' => spec.plus = true,
            b' ' => spec.space = true,
            b'#' => spec.alternate = true,
            b'0' => spec.zero = true,
            _ => break,
        }
        at += 1;
    }
    let size = |at: &mut usize, arguments: &mut Arguments<'_>| -> Result<usize, SqlError> {
        if bytes.get(*at) == Some(&b'*') {
            *at += 1;
            return arguments.size();
        }
        let start = *at;
        while bytes.get(*at).is_some_and(u8::is_ascii_digit) {
            *at += 1;
        }
        Ok(if start == *at { 0 } else { text[start..*at].parse().unwrap_or(LIMIT) })
    };
    spec.width = size(&mut at, arguments)?;
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        spec.precision = Some(size(&mut at, arguments)?);
    }
    let modifier = ["I64", "h", "l"].into_iter().find(|m| text[at..].starts_with(m)).unwrap_or("");
    at += modifier.len();
    let conversion = match bytes.get(at) {
        Some(b's') if modifier.is_empty() => 's',
        Some(c @ (b'd' | b'i' | b'u' | b'o' | b'x' | b'X')) => char::from(*c),
        _ => return Err(invalid()),
    };
    let value = arguments.next();
    match (conversion, modifier, value) {
        (_, _, Argument::Null) => out.push_str("(null)"),
        ('s', _, Argument::Text(value)) => {
            let shown: Cow<'_, str> = match spec.precision {
                Some(count) => value.chars().take(count).collect::<String>().into(),
                None => value.as_ref().into(),
            };
            spec.pad("", &shown, spec.zero, out);
        }
        ('s', ..) => return Err(arguments.mismatch()),
        ('x' | 'X', "" | "l", Argument::Binary(bytes)) => {
            let digits: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            let (prefix, digits) = if conversion == 'X' { ("0X", digits.to_uppercase()) } else { ("0x", digits) };
            spec.pad(if spec.alternate { prefix } else { "" }, &digits, spec.zero, out);
        }
        (_, "" | "l", Argument::Binary(bytes)) => {
            let last = &bytes[bytes.len().saturating_sub(4)..];
            let number = last.iter().fold(0u32, |n, b| (n << 8) | u32::from(*b)).cast_signed();
            spec.number(number.into(), conversion, false, out);
        }
        (_, "I64", Argument::BigInt(n)) => spec.number(*n, conversion, true, out),
        (_, "" | "l", Argument::Int(n)) | (_, "" | "l" | "h", Argument::Small(n)) => spec.number(*n, conversion, false, out),
        _ => return Err(arguments.mismatch()),
    }
    Ok(&text[at + 1..])
}

/// THROW has no values. A percent sign escapes the next character, and the
/// whole text is lost if that character has no meaning.
pub fn throw_text(template: String) -> String {
    if !template.contains('%') {
        return limit(template);
    }
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(c @ ('%' | ' ' | '.' | '!')) => out.push(c),
            // The server writes the letter too.
            Some('n') => out.push_str("\r\nn"),
            Some('0') => {}
            _ => return String::new(),
        }
    }
    limit(out)
}

#[cfg(test)]
mod tests {
    use super::{Argument::{BigInt, Binary, Int, Null, Small, Text}, format, limit, throw_text};

    #[test]
    fn follows_printf() {
        let n = || Int(42);
        assert_eq!(format("[%5d][%-5d][%05d][%+d][% d][%.3d][%8.3d]", &[n(), n(), n(), n(), n(), n(), n()]).unwrap(),
            "[   42][42   ][00042][+42][ 42][042][     042]");
        assert_eq!(format("[%x][%#X][%#o][%u][%.0d]", &[Int(-1), Int(255), Int(8), Int(-1), Int(0)]).unwrap(),
            "[ffffffff][0XFF][010][4294967295][]");
        assert_eq!(format("[%*d][%.*s][%05s]", &[Int(6), n(), Int(2), Text("abcd".into()), Text("abc".into())]).unwrap(),
            "[    42][ab][00abc]");
        assert_eq!(format("[%#x][%d][%I64d]", &[Binary(vec![0xab, 0xcd].into()), Binary(vec![0xab, 0xcd].into()), BigInt(5)]).unwrap(),
            "[0xabcd][43981][5]");
        assert_eq!(format("%5s %d 50% off %%", &[Null]).unwrap(), "(null) (null) 50(null)ff %");
    }

    #[test]
    fn refuses_other_types_and_specifications() {
        let number = |text: &str, value| format(text, &[value]).unwrap_err().number;
        assert_eq!(number("%d", Text("a".into())), 2786);
        assert_eq!(number("%s", Int(1)), 2786);
        assert_eq!(number("%d", BigInt(1)), 2786);
        assert_eq!(number("%hd", Int(1)), 2786);
        assert_eq!(number("%q é", Small(1)), 2787);
        assert_eq!(number("100%", Small(1)), 2787);
    }

    #[test]
    fn cuts_long_texts() {
        assert_eq!(limit("x".repeat(2047)).len(), 2047);
        assert!(limit("x".repeat(2048)).ends_with("xx..."));
        assert_eq!(throw_text("50% off 100%%".into()), "50 off 100%");
        assert_eq!(throw_text("LIKE '%a%'".into()), "");
    }
}
