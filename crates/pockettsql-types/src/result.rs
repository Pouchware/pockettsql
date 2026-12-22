use crate::error::SqlError;
use crate::types::SqlType;
use crate::value::SqlValue;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnCryptoMeta {
    pub database_id: u32,
    pub cek_id: u32,
    pub cek_version: u32,
    pub cek_md_version: [u8; 8],
    pub encrypted_cek_value: Vec<u8>,
    pub provider_name: String,
    pub key_path: String,
    pub cek_algorithm: String,
    pub encryption_type: u8, // 1 = Deterministic, 2 = Randomized
    pub base_type: SqlType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMeta {
    pub name: String,
    pub sql_type: SqlType,
    pub nullable: bool,
    pub is_identity: bool,
    /// A star over the query leaves out this column.
    pub hidden: bool,
    pub crypto_meta: Option<Box<ColumnCryptoMeta>>,
    /// `None` for the default collation.
    pub collation: Option<&'static crate::CollationInfo>,
}

impl ColumnMeta {
    pub fn new(
        name: impl Into<String>,
        sql_type: SqlType,
        nullable: bool,
        is_identity: bool,
    ) -> Self {
        Self {
            name: name.into(),
            sql_type,
            nullable,
            is_identity,
            hidden: false,
            crypto_meta: None,
            collation: None,
        }
    }

    pub fn with_collation(mut self, name: Option<&str>) -> Self {
        self.collation = name.filter(|_| self.sql_type.is_string())
            .filter(|name| *name != crate::DEFAULT_COLLATION).and_then(crate::CollationInfo::find);
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResultSet {
    pub columns: Vec<ColumnMeta>,
    pub rows: Vec<Vec<SqlValue>>,
}

impl ResultSet {
    pub fn empty() -> Self {
        Self {
            columns: Vec::new(),
            rows: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExecOutput {
    ResultSet(ResultSet),
    /// Successful completion without an affected-row count (e.g. DDL).
    Done,
    RowCount { count: u64, is_select: bool },
    /// End of the previous result set without a row count (SET NOCOUNT ON).
    Uncounted,
    /// Text for the client that is no error, such as PRINT.
    Message(Box<SqlError>),
    EnvDbChange { old_db: String, new_db: String },
    ScalarReturn { sql_type: SqlType, value: SqlValue },
    ReturnValue { name: String, sql_type: SqlType, value: SqlValue },
    Error(SqlError),
}

impl ExecOutput {
    pub fn message(text: impl Into<String>) -> Self {
        Self::info(0, 0, 1, text)
    }

    pub fn info(number: i32, severity: u8, state: u8, text: impl Into<String>) -> Self {
        Self::Message(Box::new(SqlError::new(number, severity, state, text)))
    }
}
