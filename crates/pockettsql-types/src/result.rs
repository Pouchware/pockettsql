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
    /// The number of an alias type in sys.types.
    pub user_type: Option<i32>,
}

impl ColumnMeta {
    /// The hidden column that `FETCH` adds to the row for the client.
    pub const ROW_STATE: &'static str = "ROWSTAT";

    pub fn is_row_state(&self) -> bool {
        self.hidden && self.name == Self::ROW_STATE
    }

    pub fn new(
        name: impl Into<String>,
        sql_type: SqlType,
        nullable: bool,
        is_identity: bool,
    ) -> Self {
        let collation = crate::collation::other_database_collation().filter(|_| sql_type.is_string());
        Self {
            name: name.into(),
            sql_type,
            nullable,
            is_identity,
            hidden: false,
            crypto_meta: None,
            collation,
            user_type: None,
        }
    }

    pub fn with_collation(mut self, name: Option<&str>) -> Self {
        // A column without a collation of its own has the one of the database.
        let Some(name) = name.filter(|_| self.sql_type.is_string()) else { return self };
        self.collation = if name == crate::DEFAULT_COLLATION && crate::collation::other_database_collation().is_none() {
            None
        } else {
            crate::CollationInfo::find(name)
        };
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
    /// The rows that a write has sent before the error that stops it.
    Unfinished(ResultSet),
    /// Successful completion without an affected-row count (e.g. DDL).
    Done,
    RowCount { count: u64, is_select: bool },
    /// End of the previous result set without a row count (SET NOCOUNT ON).
    Uncounted,
    /// Text for the client that is no error, such as PRINT.
    Message(Box<SqlError>),
    EnvDbChange {
        old_db: String,
        new_db: String,
        /// The old and the new collation, when they differ.
        collations: Option<(&'static crate::CollationInfo, &'static crate::CollationInfo)>,
    },
    ScalarReturn { sql_type: SqlType, value: SqlValue },
    ReturnValue { name: String, sql_type: SqlType, value: SqlValue },
    Error(SqlError),
}

impl ExecOutput {
    pub fn message(text: impl Into<String>) -> Self {
        Self::info(0, 0, 1, text)
    }

    /// Message 8153, once for each statement whose aggregates have read a NULL.
    pub fn null_eliminated() -> Self {
        Self::info(8153, 0, 1, "Warning: Null value is eliminated by an aggregate or other SET operation.")
    }

    /// The messages of suppressed arithmetic errors, one of each kind.
    pub fn arithmetic_notices(seen: u8) -> impl Iterator<Item = Self> {
        [(1, 3606, "Arithmetic overflow occurred."), (2, 3607, "Division by zero occurred."),
            (4, 3622, "Warning: An invalid floating point operation occurred.")].into_iter()
            .filter(move |(bit, ..)| seen & bit != 0).map(|(_, number, text)| Self::info(number, 0, 0, text))
    }

    /// It stands between the rows and the end of their result set.
    pub fn is_notice(&self) -> bool {
        matches!(self, Self::Message(message) if matches!(message.number, 3606 | 3607 | 3622 | 8153))
    }

    pub fn info(number: i32, severity: u8, state: u8, text: impl Into<String>) -> Self {
        Self::Message(Box::new(SqlError::new(number, severity, state, text)))
    }
}
