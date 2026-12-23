use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use pockettsql_types::{ColumnMeta, SqlDecimal, SqlType, SqlValue};

/// Zero-allocation borrowed RPC parameter value for hot-path `sp_executesql` execution.
#[derive(Debug, Clone, Copy)]
pub enum FastRpcVal<'a> {
    Null,
    Bit(bool),
    TinyInt(u8),
    SmallInt(i16),
    Int(i64),
    BigInt(i64),
    Real(f32),
    Float(f64),
    Decimal(SqlDecimal),
    Guid([u8; 16]),
    Date(NaiveDate),
    DateTime2(NaiveDateTime),
    Str(&'a str),
    VarChar(&'a str),
    Bin(&'a [u8]),
}

/// Zero-allocation borrowed result cell passed directly from SQLite `ValueRef` to MS-TDS encoding.
#[derive(Debug, Clone)]
pub enum FastCellRef<'a> {
    Null,
    Bit(bool),
    Int(i64),
    Float(f64),
    Decimal(SqlDecimal),
    Guid([u8; 16]),
    Date(NaiveDate),
    Time(NaiveTime),
    DateTime2(NaiveDateTime),
    DateTimeOffset { dt: NaiveDateTime, offset_minutes: i16 },
    Str(&'a str),
    Bin(&'a [u8]),
    Owned(SqlValue),
}

pub trait CompiledRowSink {
    fn on_columns(&mut self, cols: &[ColumnMeta]);
    #[inline]
    fn on_columns_cached(
        &mut self,
        cols: &[ColumnMeta],
        _wire_cache: &std::sync::OnceLock<Box<[u8]>>,
    ) {
        self.on_columns(cols);
    }
    fn on_row_start(&mut self);
    /// A fully decoded row can now be retained if a later row fails.
    fn on_row_end(&mut self) {}
    fn on_cell(&mut self, col: &ColumnMeta, cell: FastCellRef<'_>);
    /// Text for the client that comes after the rows.
    fn on_message(&mut self, _message: &pockettsql_types::SqlError) {}
    /// A rejected row without an error requests buffered execution. A failed
    /// encoder must propagate its error instead of replaying the SELECT.
    fn take_error(&mut self) -> Option<pockettsql_types::SqlError> {
        None
    }
    fn should_abort(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone)]
pub struct RpcParam {
    pub name: Option<String>,
    pub value: SqlValue,
    pub sql_type: SqlType,
    pub is_output: bool,
    pub is_encrypted: bool,
    /// The caller asks for the default of the declaration. The value is NULL.
    pub use_default: bool,
    pub tvp_type: Option<String>,
    pub tvp_cols: Vec<(String, SqlType)>,
    pub tvp_rows: Option<Vec<Vec<SqlValue>>>,
}

impl RpcParam {
    pub fn simple(
        name: Option<String>,
        value: SqlValue,
        sql_type: SqlType,
        is_output: bool,
    ) -> Self {
        Self {
            name,
            value,
            sql_type,
            is_output,
            is_encrypted: false,
            use_default: false,
            tvp_type: None,
            tvp_cols: Vec::new(),
            tvp_rows: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RpcCall {
    pub proc_name: String,
    pub proc_id: Option<u16>,
    pub params: Vec<RpcParam>,
}
