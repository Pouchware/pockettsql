use crate::types::SqlType;
use crate::value::SqlValue;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMeta {
    pub name: String,
    pub sql_type: SqlType,
    pub nullable: bool,
    pub is_identity: bool,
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
    RowCount { count: u64, is_select: bool },
    Message(String),
    EnvDbChange { old_db: String, new_db: String },
    ReturnValue { name: String, sql_type: SqlType, value: SqlValue },
}
