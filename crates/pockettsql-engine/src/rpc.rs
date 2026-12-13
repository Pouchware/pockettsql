use pockettsql_types::{SqlType, SqlValue};

#[derive(Debug, Clone)]
pub struct RpcParam {
    pub name: Option<String>,
    pub value: SqlValue,
    pub sql_type: SqlType,
    pub is_output: bool,
    pub is_encrypted: bool,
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
