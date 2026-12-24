//! The rows of sp_datatype_info and sp_datatype_info_100, as recorded from SQL Server 2022.

pub(super) struct DataType {
    pub name: &'static str,
    pub id: i16,
    pub precision: i32,
    pub prefix: Option<&'static str>,
    pub suffix: Option<&'static str>,
    pub params: Option<&'static str>,
    pub nullable: i16,
    pub case: i16,
    pub search: i16,
    pub unsigned: Option<i16>,
    pub money: i16,
    pub auto: Option<i16>,
    pub min_scale: Option<i16>,
    pub max_scale: Option<i16>,
    pub sql_type: i16,
    pub sub: Option<i16>,
    pub radix: Option<i32>,
    pub user_type: i16,
}

/// The types that clients of version 10 and later know.
#[rustfmt::skip]
pub(super) const DATA_TYPES: [DataType; 37] = [
    DataType { name: "datetimeoffset", id: -155, precision: 34, prefix: Some("'"), suffix: Some("'"), params: Some("scale"), nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: Some(0), max_scale: Some(7), sql_type: -155, sub: Some(0), radix: None, user_type: 0 },
    DataType { name: "time", id: -154, precision: 16, prefix: Some("'"), suffix: Some("'"), params: Some("scale"), nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: Some(0), max_scale: Some(7), sql_type: -154, sub: Some(0), radix: None, user_type: 0 },
    DataType { name: "xml", id: -152, precision: 0, prefix: Some("N'"), suffix: Some("'"), params: None, nullable: 1, case: 1, search: 0, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -152, sub: None, radix: None, user_type: 0 },
    DataType { name: "sql_variant", id: -150, precision: 8000, prefix: None, suffix: None, params: None, nullable: 1, case: 0, search: 2, unsigned: None, money: 0, auto: None, min_scale: Some(0), max_scale: Some(0), sql_type: -150, sub: None, radix: Some(10), user_type: 0 },
    DataType { name: "uniqueidentifier", id: -11, precision: 36, prefix: Some("'"), suffix: Some("'"), params: None, nullable: 1, case: 0, search: 2, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -11, sub: None, radix: None, user_type: 0 },
    DataType { name: "ntext", id: -10, precision: 1_073_741_823, prefix: Some("N'"), suffix: Some("'"), params: None, nullable: 1, case: 0, search: 1, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -10, sub: None, radix: None, user_type: 0 },
    DataType { name: "nvarchar", id: -9, precision: 4000, prefix: Some("N'"), suffix: Some("'"), params: Some("max length"), nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -9, sub: None, radix: None, user_type: 0 },
    DataType { name: "sysname", id: -9, precision: 128, prefix: Some("N'"), suffix: Some("'"), params: None, nullable: 0, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -9, sub: None, radix: None, user_type: 18 },
    DataType { name: "nchar", id: -8, precision: 4000, prefix: Some("N'"), suffix: Some("'"), params: Some("length"), nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -8, sub: None, radix: None, user_type: 0 },
    DataType { name: "bit", id: -7, precision: 1, prefix: None, suffix: None, params: None, nullable: 1, case: 0, search: 2, unsigned: None, money: 0, auto: None, min_scale: Some(0), max_scale: Some(0), sql_type: -7, sub: None, radix: None, user_type: 16 },
    DataType { name: "tinyint", id: -6, precision: 3, prefix: None, suffix: None, params: None, nullable: 1, case: 0, search: 2, unsigned: Some(1), money: 0, auto: Some(0), min_scale: Some(0), max_scale: Some(0), sql_type: -6, sub: None, radix: Some(10), user_type: 5 },
    DataType { name: "tinyint identity", id: -6, precision: 3, prefix: None, suffix: None, params: None, nullable: 0, case: 0, search: 2, unsigned: Some(1), money: 0, auto: Some(1), min_scale: Some(0), max_scale: Some(0), sql_type: -6, sub: None, radix: Some(10), user_type: 5 },
    DataType { name: "bigint", id: -5, precision: 19, prefix: None, suffix: None, params: None, nullable: 1, case: 0, search: 2, unsigned: Some(0), money: 0, auto: Some(0), min_scale: Some(0), max_scale: Some(0), sql_type: -5, sub: None, radix: Some(10), user_type: 0 },
    DataType { name: "bigint identity", id: -5, precision: 19, prefix: None, suffix: None, params: None, nullable: 0, case: 0, search: 2, unsigned: Some(0), money: 0, auto: Some(1), min_scale: Some(0), max_scale: Some(0), sql_type: -5, sub: None, radix: Some(10), user_type: 0 },
    DataType { name: "image", id: -4, precision: 2_147_483_647, prefix: Some("0x"), suffix: None, params: None, nullable: 1, case: 0, search: 0, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -4, sub: None, radix: None, user_type: 20 },
    DataType { name: "varbinary", id: -3, precision: 8000, prefix: Some("0x"), suffix: None, params: Some("max length"), nullable: 1, case: 0, search: 2, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -3, sub: None, radix: None, user_type: 4 },
    DataType { name: "binary", id: -2, precision: 8000, prefix: Some("0x"), suffix: None, params: Some("length"), nullable: 1, case: 0, search: 2, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -2, sub: None, radix: None, user_type: 3 },
    DataType { name: "timestamp", id: -2, precision: 8, prefix: Some("0x"), suffix: None, params: None, nullable: 0, case: 0, search: 2, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -2, sub: None, radix: None, user_type: 80 },
    DataType { name: "text", id: -1, precision: 2_147_483_647, prefix: Some("'"), suffix: Some("'"), params: None, nullable: 1, case: 0, search: 1, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -1, sub: None, radix: None, user_type: 19 },
    DataType { name: "char", id: 1, precision: 8000, prefix: Some("'"), suffix: Some("'"), params: Some("length"), nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: 1, sub: None, radix: None, user_type: 1 },
    DataType { name: "numeric", id: 2, precision: 38, prefix: None, suffix: None, params: Some("precision,scale"), nullable: 1, case: 0, search: 2, unsigned: Some(0), money: 0, auto: Some(0), min_scale: Some(0), max_scale: Some(38), sql_type: 2, sub: None, radix: Some(10), user_type: 10 },
    DataType { name: "numeric() identity", id: 2, precision: 38, prefix: None, suffix: None, params: Some("precision"), nullable: 0, case: 0, search: 2, unsigned: Some(0), money: 0, auto: Some(1), min_scale: Some(0), max_scale: Some(0), sql_type: 2, sub: None, radix: Some(10), user_type: 10 },
    DataType { name: "decimal", id: 3, precision: 38, prefix: None, suffix: None, params: Some("precision,scale"), nullable: 1, case: 0, search: 2, unsigned: Some(0), money: 0, auto: Some(0), min_scale: Some(0), max_scale: Some(38), sql_type: 3, sub: None, radix: Some(10), user_type: 24 },
    DataType { name: "money", id: 3, precision: 19, prefix: Some("$"), suffix: None, params: None, nullable: 1, case: 0, search: 2, unsigned: Some(0), money: 1, auto: Some(0), min_scale: Some(4), max_scale: Some(4), sql_type: 3, sub: None, radix: Some(10), user_type: 11 },
    DataType { name: "smallmoney", id: 3, precision: 10, prefix: Some("$"), suffix: None, params: None, nullable: 1, case: 0, search: 2, unsigned: Some(0), money: 1, auto: Some(0), min_scale: Some(4), max_scale: Some(4), sql_type: 3, sub: None, radix: Some(10), user_type: 21 },
    DataType { name: "decimal() identity", id: 3, precision: 38, prefix: None, suffix: None, params: Some("precision"), nullable: 0, case: 0, search: 2, unsigned: Some(0), money: 0, auto: Some(1), min_scale: Some(0), max_scale: Some(0), sql_type: 3, sub: None, radix: Some(10), user_type: 24 },
    DataType { name: "int", id: 4, precision: 10, prefix: None, suffix: None, params: None, nullable: 1, case: 0, search: 2, unsigned: Some(0), money: 0, auto: Some(0), min_scale: Some(0), max_scale: Some(0), sql_type: 4, sub: None, radix: Some(10), user_type: 7 },
    DataType { name: "int identity", id: 4, precision: 10, prefix: None, suffix: None, params: None, nullable: 0, case: 0, search: 2, unsigned: Some(0), money: 0, auto: Some(1), min_scale: Some(0), max_scale: Some(0), sql_type: 4, sub: None, radix: Some(10), user_type: 7 },
    DataType { name: "smallint", id: 5, precision: 5, prefix: None, suffix: None, params: None, nullable: 1, case: 0, search: 2, unsigned: Some(0), money: 0, auto: Some(0), min_scale: Some(0), max_scale: Some(0), sql_type: 5, sub: None, radix: Some(10), user_type: 6 },
    DataType { name: "smallint identity", id: 5, precision: 5, prefix: None, suffix: None, params: None, nullable: 0, case: 0, search: 2, unsigned: Some(0), money: 0, auto: Some(1), min_scale: Some(0), max_scale: Some(0), sql_type: 5, sub: None, radix: Some(10), user_type: 6 },
    DataType { name: "float", id: 6, precision: 15, prefix: None, suffix: None, params: None, nullable: 1, case: 0, search: 2, unsigned: Some(0), money: 0, auto: Some(0), min_scale: None, max_scale: None, sql_type: 6, sub: None, radix: Some(10), user_type: 8 },
    DataType { name: "real", id: 7, precision: 7, prefix: None, suffix: None, params: None, nullable: 1, case: 0, search: 2, unsigned: Some(0), money: 0, auto: Some(0), min_scale: None, max_scale: None, sql_type: 7, sub: None, radix: Some(10), user_type: 23 },
    DataType { name: "date", id: 9, precision: 10, prefix: Some("'"), suffix: Some("'"), params: None, nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: Some(0), sql_type: 9, sub: Some(1), radix: None, user_type: 0 },
    DataType { name: "datetime2", id: 11, precision: 27, prefix: Some("'"), suffix: Some("'"), params: Some("scale"), nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: Some(0), max_scale: Some(7), sql_type: 9, sub: Some(3), radix: None, user_type: 0 },
    DataType { name: "datetime", id: 11, precision: 23, prefix: Some("'"), suffix: Some("'"), params: None, nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: Some(3), max_scale: Some(3), sql_type: 9, sub: Some(3), radix: None, user_type: 12 },
    DataType { name: "smalldatetime", id: 11, precision: 16, prefix: Some("'"), suffix: Some("'"), params: None, nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: Some(0), max_scale: Some(0), sql_type: 9, sub: Some(3), radix: None, user_type: 22 },
    DataType { name: "varchar", id: 12, precision: 8000, prefix: Some("'"), suffix: Some("'"), params: Some("max length"), nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: 12, sub: None, radix: None, user_type: 2 },
];

/// Older clients see the types that they do not know as text.
#[rustfmt::skip]
pub(super) const DATA_TYPES_AS_TEXT: [DataType; 5] = [
    DataType { name: "xml", id: -10, precision: 1_073_741_823, prefix: Some("N'"), suffix: Some("'"), params: None, nullable: 1, case: 1, search: 0, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -10, sub: None, radix: None, user_type: 0 },
    DataType { name: "date", id: -9, precision: 10, prefix: Some("'"), suffix: Some("'"), params: None, nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -9, sub: None, radix: None, user_type: 0 },
    DataType { name: "time", id: -9, precision: 16, prefix: Some("'"), suffix: Some("'"), params: None, nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -9, sub: None, radix: None, user_type: 0 },
    DataType { name: "datetime2", id: -9, precision: 27, prefix: Some("'"), suffix: Some("'"), params: None, nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -9, sub: None, radix: None, user_type: 0 },
    DataType { name: "datetimeoffset", id: -9, precision: 34, prefix: Some("'"), suffix: Some("'"), params: None, nullable: 1, case: 0, search: 3, unsigned: None, money: 0, auto: None, min_scale: None, max_scale: None, sql_type: -9, sub: None, radix: None, user_type: 0 },
];
