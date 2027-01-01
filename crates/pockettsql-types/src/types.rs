use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SqlType {
    Bit,
    TinyInt,
    SmallInt,
    Int,
    BigInt,
    Real,
    Float,
    Decimal { precision: u8, scale: u8 },
    Numeric { precision: u8, scale: u8 },
    Money,
    SmallMoney,
    Char(u16),
    VarChar(Option<u16>),
    NChar(u16),
    NVarChar(Option<u16>),
    Binary(u16),
    VarBinary(Option<u16>),
    UniqueIdentifier,
    Date,
    Time(u8),
    DateTime,
    SmallDateTime,
    DateTime2(u8),
    DateTimeOffset(u8),
    RowVersion,
    Text,
    NText,
    Image,
    Xml,
    Json,
    Vector(u16),
    HierarchyId,
    SqlVariant,
    Geometry,
    Geography,
    UserDefined(Box<String>),
    Null,
}

use crate::type_pair;

impl SqlType {
    /// Preserve the declared exact type when an operation changes its shape.
    pub fn with_decimal_shape(&self, precision: u8, scale: u8) -> Self {
        Self::fixed_decimal(precision, scale, matches!(self, Self::Numeric { .. }))
    }

    pub fn fixed_decimal(precision: u8, scale: u8, numeric: bool) -> Self {
        if numeric { Self::Numeric { precision, scale } } else { Self::Decimal { precision, scale } }
    }

    /// Infer transport capacity before lowering a value. A bounded type is
    /// valid only when the entire value fits, including surrogate pairs.
    pub fn inferred_text(s: &str, unicode: bool) -> Self {
        if unicode {
            let units = s.encode_utf16().take(4001).count().max(1);
            Self::NVarChar((units <= 4000).then_some(units as u16))
        } else {
            let bytes = s.chars().take(8001).count().max(1);
            Self::VarChar((bytes <= 8000).then_some(bytes as u16))
        }
    }

    pub fn inferred_binary(len: usize) -> Self {
        Self::VarBinary(u16::try_from(len.max(1)).ok().filter(|n| *n <= 8000))
    }


    /// Prefix usable without transcoding, padding or splitting a scalar.
    /// For VARCHAR, UTF-8 byte length is a conservative fit check. Defer
    /// uncertain code-page conversions to the regular assignment path.
    pub fn variable_text_prefix<'a>(&self, value: &'a str) -> Option<&'a str> {
        match self {
            Self::VarChar(None) | Self::NVarChar(None) => Some(value),
            Self::VarChar(Some(n)) if value.len() <= usize::from(*n) => Some(value),
            Self::VarChar(Some(n)) if value.is_ascii() => Some(&value[..usize::from(*n)]),
            Self::NVarChar(Some(n)) => {
                let mut left = usize::from(*n);
                // UTF-8 byte count always bounds UTF-16 code unit count.
                if value.len() <= left {
                    return Some(value);
                }
                for (offset, ch) in value.char_indices() {
                    let Some(next) = left.checked_sub(ch.len_utf16()) else {
                        return Some(&value[..offset]);
                    };
                    left = next;
                }
                Some(value)
            }
            _ => None,
        }
    }

    /// Return the assigned string, or the fitting prefix for a truncation diagnostic.
    /// Callers supply the table context and compatibility-specific error number.
    pub fn checked_text_width(
        s: &str,
        limit: u16,
        unicode: bool,
        fixed: bool,
    ) -> Result<std::borrow::Cow<'_, str>, &str> {
        let width = usize::from(limit);
        let prefix = if unicode {
            Self::NVarChar(Some(limit)).variable_text_prefix(s).expect("bounded NVARCHAR")
        } else if s.len() <= width {
            s
        } else {
            &s[..s.char_indices().nth(width).map_or(s.len(), |(i, _)| i)]
        };
        if !s[prefix.len()..].trim_matches(' ').is_empty() {
            return Err(prefix);
        }
        if fixed {
            let used = if unicode { prefix.encode_utf16().count() } else { prefix.chars().count() };
            if used < width {
                let mut padded = prefix.to_owned();
                padded.extend(std::iter::repeat_n(' ', width - used));
                return Ok(std::borrow::Cow::Owned(padded));
            }
        }
        Ok(std::borrow::Cow::Borrowed(prefix))
    }

    /// Text in a variable or parameter of this type. The types without N hold
    /// only the characters of the database code page.
    #[inline]
    pub fn held_text<'a>(&self, s: &'a str) -> std::borrow::Cow<'a, str> {
        if !self.is_ansi() {
            return std::borrow::Cow::Borrowed(s);
        }
        match crate::collation::database_page() {
            Some(page) => page.fit(s),
            None => std::borrow::Cow::Borrowed(s),
        }
    }

    /// Text in a variable of this type with a length, cut and filled with
    /// blanks. None is a type without a length, or a value that already fits.
    pub fn sized_text(&self, s: &str) -> Option<String> {
        let (width, unicode, fixed) = match self {
            Self::Char(n) => (*n, false, true),
            Self::NChar(n) => (*n, true, true),
            Self::VarChar(Some(n)) => (*n, false, false),
            Self::NVarChar(Some(n)) => (*n, true, false),
            _ => return None,
        };
        let limit = usize::from(width);
        let page = crate::collation::database_page().map_or_else(crate::collation::database_code_page, |page| page.number);
        let (prefix, used) = if unicode {
            let prefix = Self::NVarChar(Some(width)).variable_text_prefix(s)?;
            (prefix, prefix.encode_utf16().count())
        } else {
            let prefix = crate::CodePage::prefix(page, s, limit);
            (prefix, crate::CodePage::stored_bytes(page, prefix))
        };
        let blanks = if fixed { limit.saturating_sub(used) } else { 0 };
        (prefix.len() < s.len() || blanks > 0).then(|| format!("{prefix}{}", " ".repeat(blanks)))
    }

    /// `char`, `varchar` and `text`.
    pub fn is_ansi(&self) -> bool {
        matches!(self, Self::Char(_) | Self::VarChar(_) | Self::Text)
    }

    /// Like `checked_text_width`, for a column in UTF-8 or a double-byte page.
    pub fn checked_byte_width(s: &str, limit: u16, fixed: bool, page: u16) -> Result<std::borrow::Cow<'_, str>, &str> {
        let width = usize::from(limit);
        let prefix = crate::CodePage::prefix(page, s, width);
        if !s[prefix.len()..].trim_matches(' ').is_empty() {
            return Err(prefix);
        }
        let used = crate::CodePage::stored_bytes(page, prefix);
        Ok(if fixed && used < width {
            std::borrow::Cow::Owned(format!("{prefix}{}", " ".repeat(width - used)))
        } else {
            std::borrow::Cow::Borrowed(prefix)
        })
    }

    pub fn variable_binary_prefix<'a>(&self, bytes: &'a [u8]) -> Option<&'a [u8]> {
        match self {
            Self::VarBinary(None) => Some(bytes),
            Self::VarBinary(Some(n)) => Some(&bytes[..bytes.len().min(usize::from(*n))]),
            _ => None,
        }
    }

    /// Incompatible declared types fail even when the supplied value is NULL.
    pub fn validate_assignment_pair(&self, target: &Self) -> Result<(), crate::SqlError> {
        type_pair::check(type_pair::Operation::Assign, target, self)
    }

    /// CAST and CONVERT reject forbidden type pairs before evaluating
    /// the operand, including in TRY variants and for typed nulls.
    pub fn validate_explicit_conversion(&self, target: &Self) -> Result<(), crate::SqlError> {
        type_pair::check(type_pair::Operation::Cast, target, self)
    }

    /// False for the types without comparison and sorting.
    pub fn is_comparable(&self) -> bool {
        !matches!(self, SqlType::Text | SqlType::NText | SqlType::Image | SqlType::Xml | SqlType::Geometry | SqlType::Geography)
    }

    pub fn is_numeric(&self) -> bool {
        matches!(
            self,
            SqlType::Bit
                | SqlType::TinyInt
                | SqlType::SmallInt
                | SqlType::Int
                | SqlType::BigInt
                | SqlType::Real
                | SqlType::Float
                | SqlType::Decimal { .. } | SqlType::Numeric { .. }
                | SqlType::Money
                | SqlType::SmallMoney
        )
    }

    pub fn is_integer(&self) -> bool {
        matches!(
            self,
            SqlType::Bit | SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt
        )
    }

    pub fn is_decimal(&self) -> bool {
        matches!(
            self,
            SqlType::Decimal { .. } | SqlType::Numeric { .. } | SqlType::Money | SqlType::SmallMoney
        )
    }

    pub fn replace_result(&self, pattern: &Self, replacement: &Self) -> Self {
        let large = matches!(self, Self::VarChar(None) | Self::NVarChar(None));
        if [self, pattern, replacement].iter().any(|t| matches!(t, Self::NChar(_) | Self::NVarChar(_))) {
            Self::NVarChar((!large).then_some(4000))
        } else {
            Self::VarChar((!large).then_some(8000))
        }
    }

    /// LEFT, RIGHT and REPLICATE implicitly convert non-text values to VARCHAR.
    pub fn implicit_text_input(&self) -> Self {
        let width = match self {
            Self::Binary(n) => *n,
            Self::VarBinary(n) => return Self::VarChar(*n),
            Self::RowVersion => 8,
            Self::Bit | Self::Null => 1,
            Self::TinyInt => 4,
            Self::SmallInt => 6,
            Self::Int => 12,
            Self::BigInt => 24,
            Self::Real | Self::Float => 23,
            Self::Decimal { .. } | Self::Numeric { .. } => 41,
            ty if ty.is_string() => return ty.clone(),
            _ => 40,
        };
        Self::VarChar(Some(width))
    }

    /// Result of `+` between two character strings.
    pub fn string_sum(&self, other: &Self) -> Self {
        // An untyped NULL counts as one character.
        let part = |ty: &Self| match ty {
            Self::Null => (Some(1), false, false),
            Self::Char(n) => (Some(*n), false, true),
            Self::NChar(n) => (Some(*n), true, true),
            Self::VarChar(n) => (*n, false, false),
            Self::NVarChar(n) => (*n, true, false),
            _ => (None, true, false),
        };
        let ((a, wide_a, fixed_a), (b, wide_b, fixed_b)) = (part(self), part(other));
        let unicode = wide_a || wide_b;
        let limit: u16 = if unicode { 4000 } else { 8000 };
        let width = a.zip(b).map(|(a, b)| a.saturating_add(b).min(limit));
        match (width, unicode, fixed_a && fixed_b) {
            (Some(n), true, true) => Self::NChar(n),
            (Some(n), false, true) => Self::Char(n),
            (n, true, _) => Self::NVarChar(n),
            (n, false, _) => Self::VarChar(n),
        }
    }

    pub fn concat_result(args: &[Self], separated: bool) -> Self {
        let mut unicode = false;
        let mut capacity = Some(0usize);
        for (i, arg) in args.iter().enumerate() {
            if *arg == Self::Null { continue; }
            let ty = arg.implicit_text_input();
            unicode |= matches!(ty, Self::NChar(_) | Self::NVarChar(_));
            let width = match ty {
                Self::Char(n) | Self::NChar(n) => Some(n),
                Self::VarChar(n) | Self::NVarChar(n) => n,
                _ => None,
            };
            let copies = if separated && i == 0 { args.len().saturating_sub(2) } else { 1 };
            capacity = capacity.zip(width).map(|(total, n)| {
                total.saturating_add(usize::from(n).saturating_mul(copies))
            });
        }
        let limit = if unicode { 4000 } else { 8000 };
        let n = capacity.map(|n| u16::try_from(n).unwrap_or(limit).clamp(1, limit));
        if unicode { Self::NVarChar(n) } else { Self::VarChar(n) }
    }

    /// Literal counts narrow metadata. Runtime counts need the whole bounded
    /// domain, while MAX is inherited regardless of the number of copies.
    pub fn replicate_result(&self, copies: Option<u64>) -> Self {
        let width = |n: u16, limit: u16, minimum: u16| {
            copies.and_then(|k| u16::try_from(k.saturating_mul(u64::from(n))).ok())
                .map_or(limit, |n| if n == 0 { minimum } else { n.min(limit) })
        };
        match self.implicit_text_input() {
            Self::NChar(n) | Self::NVarChar(Some(n)) => Self::NVarChar(Some(width(n, 4000, 1))),
            Self::Char(n) | Self::VarChar(Some(n)) => Self::VarChar(Some(width(n, 8000, 2))),
            large => large,
        }
    }

    // SQL metadata reserves up to eight bytes per UTF-8 position and two
    // UTF-16 units per SC position. Actual storage uses the encoded length.
    fn position_capacity(coll: crate::Collation, unicode: bool) -> u64 {
        if !unicode && coll.utf8() { 8 }
        else if unicode && coll.supplementary_characters() { 2 }
        else { 1 }
    }

    pub fn stuff_result(&self, replacement: &Self, start: Option<i64>, len: Option<i64>, coll: crate::Collation) -> Self {
        let source = self.implicit_text_input();
        let insert = replacement.implicit_text_input();
        let width = |ty: &Self| match ty {
            Self::NVarChar(n) | Self::VarChar(n) => *n,
            Self::NChar(n) | Self::Char(n) => Some(*n),
            _ => None,
        };
        let unicode = [&source, &insert].into_iter()
            .any(|ty| matches!(ty, Self::NVarChar(_) | Self::NChar(_)));
        let limit = if unicode { 4000 } else { 8000 };
        let capacity = width(&source).zip(width(&insert)).map(|(n, m)| {
            let (Some(start), Some(len)) = (start, len) else { return limit };
            let n = i64::from(n);
            if start > n || matches!(self, Self::Null) { return limit; }
            let factor = if Self::position_capacity(coll, unicode) == 1 { 1 } else { 2 };
            let prefix = start.saturating_mul(factor).saturating_sub(1).min(n);
            let units = prefix.max(n.saturating_sub(len)).saturating_add(i64::from(m)).max(0);
            u16::try_from(units).unwrap_or(limit).clamp(1, limit)
        });
        if unicode { Self::NVarChar(capacity) } else { Self::VarChar(capacity) }
    }

    pub fn substring_result(&self, length: Option<u64>, coll: crate::Collation) -> Option<Self> {
        let limit = |width: u16, factor: u64| {
            length.and_then(|n| u16::try_from(n.saturating_mul(factor)).ok())
                .map_or(width, |n| width.min(n.max(1)))
        };
        let ansi = Self::position_capacity(coll, false);
        let wide = Self::position_capacity(coll, true);
        Some(match self {
            Self::Char(n) | Self::VarChar(Some(n)) => Self::VarChar(Some(limit(*n, ansi))),
            Self::NChar(n) | Self::NVarChar(Some(n)) => Self::NVarChar(Some(limit(*n, wide))),
            Self::Binary(n) | Self::VarBinary(Some(n)) => Self::VarBinary(Some(limit(*n, 1))),
            Self::RowVersion => Self::VarBinary(Some(limit(8, 1))),
            Self::VarChar(None) | Self::NVarChar(None) | Self::VarBinary(None) => self.clone(),
            Self::Null => Self::VarChar(Some(1)),
            _ => return None,
        })
    }

    pub fn scalar_storage_bytes(&self) -> Option<i16> {
        if matches!(self, Self::Decimal { .. } | Self::Numeric { .. }) { return None; }
        (self.is_numeric() || self.is_datetime() || matches!(self, Self::UniqueIdentifier | Self::RowVersion))
            .then(|| self.max_length_bytes())
    }

    pub fn length_value(&self, n: usize) -> Result<crate::SqlValue, crate::SqlError> {
        if self.length_result() == Self::BigInt {
            i64::try_from(n).map(crate::SqlValue::BigInt)
        } else {
            i32::try_from(n).map(crate::SqlValue::Int)
        }.map_err(|_| crate::SqlError::arithmetic_overflow("String length or position"))
    }

    pub fn length_result(&self) -> Self {
        match self {
            Self::VarChar(None) | Self::NVarChar(None) | Self::VarBinary(None) => Self::BigInt,
            _ => Self::Int,
        }
    }

    pub fn is_string(&self) -> bool {
        matches!(
            self,
            SqlType::Char(_) | SqlType::VarChar(_) | SqlType::NChar(_) | SqlType::NVarChar(_) | SqlType::Text | SqlType::NText
        )
    }

    /// A CLR type, whose values are stored in their binary form.
    pub fn is_clr(&self) -> bool {
        matches!(self, SqlType::HierarchyId | SqlType::Geometry | SqlType::Geography)
    }

    pub fn is_binary(&self) -> bool {
        matches!(
            self,
            SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::RowVersion | SqlType::Image
        )
    }

    /// Common type for two temporal values, or a temporal value and
    /// character input. Scale is part of the type, independent of order.
    pub fn common_temporal(&self, other: &Self) -> Option<Self> {
        use SqlType::*;
        if self.is_string() && other.is_datetime() { return Some(other.clone()); }
        if self.is_datetime() && other.is_string() { return Some(self.clone()); }
        if !self.is_datetime() || !other.is_datetime() { return None; }
        let digits = |ty: &Self| match ty {
            DateTimeOffset(n) | DateTime2(n) | Time(n) => *n,
            DateTime => 3,
            _ => 0,
        };
        let scale = digits(self).max(digits(other));
        Some(match (self, other) {
            (DateTimeOffset(_), _) | (_, DateTimeOffset(_)) => DateTimeOffset(scale),
            (DateTime2(_), _) | (_, DateTime2(_)) => DateTime2(scale),
            (DateTime, _) | (_, DateTime) => DateTime,
            (SmallDateTime, _) | (_, SmallDateTime) => SmallDateTime,
            (Date, Date) => Date,
            (Time(a), Time(b)) => Time(*a.max(b)),
            _ => return None,
        })
    }

    /// Type of a value once a time zone offset is attached to it.
    pub fn with_offset(&self) -> Self {
        match self {
            Self::DateTimeOffset(n) | Self::DateTime2(n) | Self::Time(n) => Self::DateTimeOffset(*n),
            Self::DateTime => Self::DateTimeOffset(3),
            Self::SmallDateTime | Self::Date => Self::DateTimeOffset(0),
            _ => Self::DateTimeOffset(7),
        }
    }

    pub fn is_datetime(&self) -> bool {
        matches!(
            self,
            SqlType::Date
                | SqlType::Time(_)
                | SqlType::DateTime
                | SqlType::SmallDateTime
                | SqlType::DateTime2(_)
                | SqlType::DateTimeOffset(_)
        )
    }

    /// Canonical SQL Server type name for `sys.types` / `INFORMATION_SCHEMA`.
    pub fn sql_server_name(&self) -> &'static str {
        match self {
            SqlType::Bit => "bit",
            SqlType::TinyInt => "tinyint",
            SqlType::SmallInt => "smallint",
            SqlType::Int => "int",
            SqlType::BigInt => "bigint",
            SqlType::Real => "real",
            SqlType::Float => "float",
            SqlType::Decimal { .. } => "decimal",
            SqlType::Numeric { .. } => "numeric",
            SqlType::Money => "money",
            SqlType::SmallMoney => "smallmoney",
            SqlType::Char(_) => "char",
            SqlType::VarChar(_) => "varchar",
            SqlType::NChar(_) => "nchar",
            SqlType::NVarChar(_) => "nvarchar",
            SqlType::Binary(_) => "binary",
            SqlType::VarBinary(_) => "varbinary",
            SqlType::UniqueIdentifier => "uniqueidentifier",
            SqlType::Date => "date",
            SqlType::Time(_) => "time",
            SqlType::DateTime => "datetime",
            SqlType::SmallDateTime => "smalldatetime",
            SqlType::DateTime2(_) => "datetime2",
            SqlType::DateTimeOffset(_) => "datetimeoffset",
            SqlType::RowVersion => "timestamp",
            SqlType::Text => "text",
            SqlType::NText => "ntext",
            SqlType::Image => "image",
            SqlType::Xml => "xml",
            SqlType::Json => "json",
            SqlType::Vector(_) => "vector",
            SqlType::HierarchyId => "hierarchyid",
            SqlType::SqlVariant => "sql_variant",
            SqlType::Geometry => "geometry",
            SqlType::Geography => "geography",
            SqlType::UserDefined(_) => "nvarchar",
            SqlType::Null => "int",
        }
    }

    /// The type with its length or precision, as metadata procedures show it.
    pub fn declared_name(&self) -> String {
        let name = self.sql_server_name();
        match self {
            Self::Char(n) | Self::NChar(n) | Self::Binary(n) => format!("{name}({n})"),
            Self::VarChar(n) | Self::NVarChar(n) | Self::VarBinary(n) => match n {
                Some(n) => format!("{name}({n})"),
                None => format!("{name}(max)"),
            },
            Self::Decimal { precision, scale } | Self::Numeric { precision, scale } => format!("{name}({precision},{scale})"),
            Self::Time(n) | Self::DateTime2(n) | Self::DateTimeOffset(n) => format!("{name}({n})"),
            _ => name.to_owned(),
        }
    }

    /// SQL Server `sys.types.user_type_id` / `system_type_id`
    pub fn system_type_id(&self) -> u8 {
        match self {
            SqlType::Bit => 104,
            SqlType::TinyInt => 48,
            SqlType::SmallInt => 52,
            SqlType::Int | SqlType::Null => 56,
            SqlType::BigInt => 127,
            SqlType::Real => 59,
            SqlType::Float => 62,
            SqlType::Decimal { .. } => 106,
            SqlType::Numeric { .. } => 108,
            SqlType::Money => 60,
            SqlType::SmallMoney => 122,
            SqlType::Char(_) => 175,
            SqlType::VarChar(_) => 167,
            SqlType::NChar(_) => 239,
            SqlType::NVarChar(_) => 231,
            SqlType::Binary(_) => 173,
            SqlType::VarBinary(_) => 165,
            SqlType::UniqueIdentifier => 36,
            SqlType::Date => 40,
            SqlType::Time(_) => 41,
            SqlType::DateTime => 61,
            SqlType::SmallDateTime => 58,
            SqlType::DateTime2(_) => 42,
            SqlType::DateTimeOffset(_) => 43,
            SqlType::RowVersion => 189,
            SqlType::Text => 35,
            SqlType::NText => 99,
            SqlType::Image => 34,
            SqlType::Xml => 241,
            SqlType::Json => 244,
            SqlType::Vector(_) => 245,
            SqlType::HierarchyId | SqlType::Geometry | SqlType::Geography => 240,
            SqlType::UserDefined(_) => 231,
            SqlType::SqlVariant => 98,
        }
    }

    /// Comparison semantics for values kept in SQLite TEXT columns.
    /// Expressions such as IFNULL lose the column's declared collation.
    pub fn storage_key_collation(&self) -> Option<&'static str> {
        match self {
            Self::SqlVariant => Some("TSQL_VARIANT"),
            Self::DateTimeOffset(_) => Some("DateTimeOffset_UTC"),
            ty if ty.is_decimal() => Some("TSQL_DECIMAL"),
            _ => None,
        }
    }

    pub fn catalog_precision_scale(&self) -> (u8, u8) {
        match self {
            SqlType::Bit => (1, 0),
            SqlType::TinyInt => (3, 0),
            SqlType::SmallInt => (5, 0),
            SqlType::Int | SqlType::Null => (10, 0),
            SqlType::BigInt => (19, 0),
            SqlType::Real => (24, 0),
            SqlType::Float => (53, 0),
            SqlType::SmallMoney => (10, 4),
            SqlType::Money => (19, 4),
            SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale } => (*precision, *scale),
            SqlType::Date => (10, 0),
            SqlType::SmallDateTime => (16, 0),
            SqlType::DateTime => (23, 3),
            SqlType::Time(s) => (if *s == 0 { 8 } else { 9 + *s }, *s),
            SqlType::DateTime2(s) => (if *s == 0 { 19 } else { 20 + *s }, *s),
            SqlType::DateTimeOffset(s) => (if *s == 0 { 26 } else { 27 + *s }, *s),
            _ => (0, 0),
        }
    }

    pub fn max_length_bytes(&self) -> i16 {
        match self {
            SqlType::Bit | SqlType::TinyInt => 1,
            SqlType::SmallInt => 2,
            SqlType::Int | SqlType::Real | SqlType::SmallMoney | SqlType::SmallDateTime | SqlType::Null => 4,
            SqlType::BigInt | SqlType::Float | SqlType::Money | SqlType::DateTime | SqlType::RowVersion => 8,
            SqlType::UniqueIdentifier => 16,
            SqlType::Date => 3,
            SqlType::Time(s) => match (*s).min(7) {
                0..=2 => 3,
                3..=4 => 4,
                _ => 5,
            },
            SqlType::DateTime2(s) => match (*s).min(7) {
                0..=2 => 6,
                3..=4 => 7,
                _ => 8,
            },
            SqlType::DateTimeOffset(s) => match (*s).min(7) {
                0..=2 => 8,
                3..=4 => 9,
                _ => 10,
            },
            SqlType::Decimal { precision, .. } | SqlType::Numeric { precision, .. } => {
                if *precision <= 9 {
                    5
                } else if *precision <= 19 {
                    9
                } else if *precision <= 28 {
                    13
                } else {
                    17
                }
            }
            SqlType::Char(n) => (*n).min(8000) as i16,
            SqlType::VarChar(Some(n)) => (*n).min(8000) as i16,
            SqlType::VarChar(None) => -1,
            SqlType::NChar(n) => ((*n as u32) * 2).min(8000) as i16,
            SqlType::NVarChar(Some(n)) => ((*n as u32) * 2).min(8000) as i16,
            SqlType::NVarChar(None) | SqlType::Xml | SqlType::Json | SqlType::Geometry | SqlType::Geography => -1,
            SqlType::HierarchyId => 892,
            SqlType::Vector(d) => ((*d as u32) * 4).min(i16::MAX as u32) as i16,
            SqlType::SqlVariant => 8016,
            SqlType::UserDefined(_) => -1,
            SqlType::Binary(n) => (*n).min(8000) as i16,
            SqlType::VarBinary(Some(n)) => (*n).min(8000) as i16,
            SqlType::Text | SqlType::NText | SqlType::Image => 16,
            SqlType::VarBinary(None) => -1,
        }
    }

    /// SQL Server catalog `(precision, scale)` pair for `sys.columns` / `sys.types`.
    pub fn precision_and_scale(&self) -> (i32, i32) {
        let (precision, scale) = self.catalog_precision_scale();
        (i32::from(precision), i32::from(scale))
    }

    /// Encode type into canonical metadata string for `__sys_columns`.
    pub fn serialize_spec(&self) -> String {
        match self {
            SqlType::Bit => "BIT".into(),
            SqlType::TinyInt => "TINYINT".into(),
            SqlType::SmallInt => "SMALLINT".into(),
            SqlType::Int => "INT".into(),
            SqlType::BigInt => "BIGINT".into(),
            SqlType::Real => "REAL".into(),
            SqlType::Float => "FLOAT".into(),
            SqlType::Decimal { precision, scale } => format!("DECIMAL({precision},{scale})"),
            SqlType::Numeric { precision, scale } => format!("NUMERIC({precision},{scale})"),
            SqlType::Money => "MONEY".into(),
            SqlType::SmallMoney => "SMALLMONEY".into(),
            SqlType::Char(n) => format!("CHAR({n})"),
            SqlType::VarChar(Some(n)) => format!("VARCHAR({n})"),
            SqlType::VarChar(None) => "VARCHAR(MAX)".into(),
            SqlType::NChar(n) => format!("NCHAR({n})"),
            SqlType::NVarChar(Some(n)) => format!("NVARCHAR({n})"),
            SqlType::NVarChar(None) => "NVARCHAR(MAX)".into(),
            SqlType::Binary(n) => format!("BINARY({n})"),
            SqlType::VarBinary(Some(n)) => format!("VARBINARY({n})"),
            SqlType::VarBinary(None) => "VARBINARY(MAX)".into(),
            SqlType::UniqueIdentifier => "UNIQUEIDENTIFIER".into(),
            SqlType::Date => "DATE".into(),
            SqlType::Time(s) => format!("TIME({s})"),
            SqlType::DateTime => "DATETIME".into(),
            SqlType::SmallDateTime => "SMALLDATETIME".into(),
            SqlType::DateTime2(s) => format!("DATETIME2({s})"),
            SqlType::DateTimeOffset(s) => format!("DATETIMEOFFSET({s})"),
            SqlType::RowVersion => "ROWVERSION".into(),
            SqlType::Text => "TEXT".into(),
            SqlType::NText => "NTEXT".into(),
            SqlType::Image => "IMAGE".into(),
            SqlType::Xml => "XML".into(),
            SqlType::Json => "JSON".into(),
            SqlType::Vector(d) => {
                if *d == 0 {
                    "VECTOR".into()
                } else {
                    format!("VECTOR({d})")
                }
            }
            SqlType::HierarchyId => "HIERARCHYID".into(),
            SqlType::SqlVariant => "SQL_VARIANT".into(),
            SqlType::Geometry => "GEOMETRY".into(),
            SqlType::Geography => "GEOGRAPHY".into(),
            SqlType::UserDefined(n) => format!("USERDEFINED({n})"),
            SqlType::Null => "NULL".into(),
        }
    }

    /// Parse from serialized metadata string.
    pub fn deserialize_spec(s: &str) -> Option<Self> {
        if let Some(ty) = Self::without_parameters(s) {
            return Some(ty);
        }
        let upper = s.trim().to_ascii_uppercase();
        if let Some(inner) = upper.strip_prefix("DECIMAL(").or_else(|| upper.strip_prefix("NUMERIC(")).and_then(|r| r.strip_suffix(')')) {
            let mut parts = inner.split(',');
            let p = parts.next()?.trim().parse().ok()?;
            let sc = parts.next()?.trim().parse().ok()?;
            return Some(SqlType::fixed_decimal(p, sc, upper.starts_with("NUMERIC(")));
        }
        if let Some(inner) = upper.strip_prefix("CHAR(").and_then(|r| r.strip_suffix(')')) {
            return Some(SqlType::Char(inner.trim().parse().ok()?));
        }
        if let Some(inner) = upper.strip_prefix("VARCHAR(").and_then(|r| r.strip_suffix(')')) {
            if inner.trim() == "MAX" {
                return Some(SqlType::VarChar(None));
            }
            return Some(SqlType::VarChar(Some(inner.trim().parse().ok()?)));
        }
        if let Some(inner) = upper.strip_prefix("NCHAR(").and_then(|r| r.strip_suffix(')')) {
            return Some(SqlType::NChar(inner.trim().parse().ok()?));
        }
        if let Some(inner) = upper.strip_prefix("NVARCHAR(").and_then(|r| r.strip_suffix(')')) {
            if inner.trim() == "MAX" {
                return Some(SqlType::NVarChar(None));
            }
            return Some(SqlType::NVarChar(Some(inner.trim().parse().ok()?)));
        }
        if let Some(inner) = upper.strip_prefix("BINARY(").and_then(|r| r.strip_suffix(')')) {
            return Some(SqlType::Binary(inner.trim().parse().ok()?));
        }
        if let Some(inner) = upper.strip_prefix("VARBINARY(").and_then(|r| r.strip_suffix(')')) {
            if inner.trim() == "MAX" {
                return Some(SqlType::VarBinary(None));
            }
            return Some(SqlType::VarBinary(Some(inner.trim().parse().ok()?)));
        }
        if let Some(inner) = upper.strip_prefix("TIME(").and_then(|r| r.strip_suffix(')')) {
            return Some(SqlType::Time(inner.trim().parse().ok()?));
        }
        if let Some(inner) = upper.strip_prefix("DATETIME2(").and_then(|r| r.strip_suffix(')')) {
            return Some(SqlType::DateTime2(inner.trim().parse().ok()?));
        }
        if let Some(inner) = upper
            .strip_prefix("DATETIMEOFFSET(")
            .and_then(|r| r.strip_suffix(')'))
        {
            return Some(SqlType::DateTimeOffset(inner.trim().parse().ok()?));
        }
        if let Some(inner) = upper.strip_prefix("VECTOR(").and_then(|r| r.strip_suffix(')')) {
            return Some(SqlType::Vector(inner.trim().parse().ok()?));
        }
        if let Some(inner) = s.trim().strip_prefix("USERDEFINED(").and_then(|r| r.strip_suffix(')')) {
            return Some(SqlType::UserDefined(Box::new(inner.trim().to_string())));
        }
        Self::without_parameters(&upper)
    }

    fn without_parameters(upper: &str) -> Option<Self> {
        match upper {
            "TEXT" => Some(SqlType::Text),
            "NTEXT" => Some(SqlType::NText),
            "IMAGE" => Some(SqlType::Image),
            "BIT" => Some(SqlType::Bit),
            "TINYINT" => Some(SqlType::TinyInt),
            "SMALLINT" => Some(SqlType::SmallInt),
            "INT" | "INTEGER" => Some(SqlType::Int),
            "BIGINT" => Some(SqlType::BigInt),
            "REAL" => Some(SqlType::Real),
            "FLOAT" => Some(SqlType::Float),
            "MONEY" => Some(SqlType::Money),
            "SMALLMONEY" => Some(SqlType::SmallMoney),
            "UNIQUEIDENTIFIER" => Some(SqlType::UniqueIdentifier),
            "DATE" => Some(SqlType::Date),
            "DATETIME" => Some(SqlType::DateTime),
            "SMALLDATETIME" => Some(SqlType::SmallDateTime),
            "ROWVERSION" | "TIMESTAMP" => Some(SqlType::RowVersion),
            "XML" => Some(SqlType::Xml),
            "JSON" => Some(SqlType::Json),
            "VECTOR" => Some(SqlType::Vector(0)),
            "HIERARCHYID" => Some(SqlType::HierarchyId),
            "SQL_VARIANT" => Some(SqlType::SqlVariant),
            "GEOMETRY" => Some(SqlType::Geometry),
            "GEOGRAPHY" => Some(SqlType::Geography),
            "NULL" => Some(SqlType::Null),
            _ => None,
        }
    }
}

impl fmt::Display for SqlType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.serialize_spec())
    }
}

/// The name of a type that is not one of the system. The parser leaves a `(` at its end
/// where the statement gives a size, which no such type takes.
pub fn without_size(name: &str) -> &str {
    name.strip_suffix('(').unwrap_or(name)
}
