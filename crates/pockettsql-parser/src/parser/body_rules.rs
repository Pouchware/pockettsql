//! Rules of a batch or a module body that the server checks while it reads the
//! text. An error of these does not stop the parser.
use super::*;

#[derive(Default)]
pub(super) struct Body {
    /// Errors by the token that they belong to. A token that is read twice has
    /// one error.
    noted: std::collections::BTreeMap<usize, SqlError>,
    labels: Vec<(usize, String)>,
    /// The labels that GOTO names.
    pub(super) jumps: Vec<(usize, String)>,
    pub(super) loops: usize,
    /// RETURN cannot have a value here.
    pub(super) refuses_value: bool,
    pub(super) at_start: bool,
}

impl Parser<'_> {
    pub(super) fn note(&mut self, at: usize, error: SqlError) {
        let line = self.tokens.get(at).map_or_else(|| self.current_line(), |token| token.span.line);
        self.body.noted.insert(at, error.with_line(line));
    }

    pub(super) fn note_loop_exit(&mut self) {
        if self.body.loops > 0 {
            return;
        }
        let (number, word) = if self.check_kw("BREAK") { (135, "BREAK") } else { (136, "CONTINUE") };
        self.note(self.pos, SqlError::new(number, 15, 1,
            format!("Cannot use a {word} statement outside the scope of a WHILE statement.")));
    }

    pub(super) fn note_label(&mut self, at: usize, label: &str) {
        if self.body.labels.iter().any(|(place, name)| *place != at && name.to_lowercase() == label.to_lowercase()) {
            self.note(at, SqlError::new(132, 15, 1, format!(
                "The label '{label}' has already been declared. Label names must be unique within a query batch or stored procedure.")));
        }
        self.body.labels.push((at, label.to_owned()));
    }

    pub(super) fn check_parameter_count(&mut self, statement: &str, count: usize) {
        if count > 2100 {
            self.note(self.pos, SqlError::new(180, 15, 1, format!(
                "There are too many parameters in this {statement} statement. The maximum number is 2100.")));
        }
    }

    /// Only a built-in function has a name without a schema.
    pub(super) fn note_call(&mut self, at: usize, name: &ObjectName) {
        let [name] = name.parts.as_slice() else { return };
        // The server leaves a statement at its first unknown function.
        let start = self.marks.statements.range(..=at).next_back().copied().unwrap_or_default();
        if self.body.noted.range(start..at).any(|(_, error)| error.number == 195) {
            return;
        }
        let upper = name.to_ascii_uppercase();
        if BUILT_IN.binary_search(&upper.as_str()).is_err() && !upper.starts_with("TSQL_") && !upper.starts_with("__") {
            self.note(at, SqlError::new(195, 15, 10, format!("'{name}' is not a recognized built-in function name.")));
        }
    }

    /// The result of a batch, with the errors that did not stop the parser.
    pub(super) fn finish(&mut self, parsed: Result<StmtList, SqlError>) -> Result<StmtList, SqlError> {
        let noted = self.take_noted(parsed.is_ok());
        let error = noted.into_iter().chain(self.errors.take()).reduce(SqlError::followed_by);
        match (parsed, error) {
            (Ok(stmts), None) => Ok(stmts),
            (Ok(_), Some(error)) | (Err(error), None) => Err(error),
            (Err(last), Some(first)) => Err(first.followed_by(last)),
        }
    }

    fn take_noted(&mut self, complete: bool) -> Option<SqlError> {
        let mut body = std::mem::take(&mut self.body);
        for (at, label) in body.jumps.iter().filter(|_| complete) {
            if !body.labels.iter().any(|(_, name)| name.to_lowercase() == label.to_lowercase()) {
                body.noted.insert(*at, SqlError::new(133, 15, 1, format!(
                    "A GOTO statement references the label '{label}' but the label has not been declared."))
                    .with_line(self.tokens[*at].span.line));
            }
        }
        body.noted.into_values().reduce(SqlError::followed_by)
    }
}

/// The names of all functions that a call can have without a schema.
const BUILT_IN: &[&str] = &[
    "ABS", "ACOS", "AI_GENERATE_EMBEDDINGS", "ANY_VALUE", "APPLOCK_MODE", "APPLOCK_TEST", "APPROX_COUNT_DISTINCT",
    "APPROX_PERCENTILE_CONT", "APPROX_PERCENTILE_DISC", "APP_NAME", "ASCII", "ASIN", "ASSEMBLYPROPERTY",
    "ASYMKEYPROPERTY", "ASYMKEY_ID", "ATAN", "ATN2", "AVG", "BASE64_DECODE", "BASE64_ENCODE", "BINARY_CHECKSUM",
    "BIT_COUNT", "CAST", "CEILING", "CERTENCODED", "CERTPRIVATEKEY", "CERTPROPERTY", "CERT_ID", "CERT_NAME",
    "CHANGE_TRACKING_CURRENT_VERSION", "CHANGE_TRACKING_IS_COLUMN_IN_MASK", "CHANGE_TRACKING_MIN_VALID_VERSION", "CHAR",
    "CHARINDEX", "CHECKSUM", "CHECKSUM_AGG", "CHOOSE", "COALESCE", "COLLATIONPROPERTY", "COLUMNPROPERTY",
    "COLUMNS_UPDATED", "COL_LENGTH", "COL_NAME", "COMPRESS", "CONCAT", "CONCAT_WS", "CONNECTIONPROPERTY", "CONTAINS",
    "CONTAINSTABLE", "CONTEXT_INFO", "CONVERT", "COS", "COT", "COUNT", "COUNT_BIG", "CRYPT_GEN_RANDOM", "CUBE",
    "CUME_DIST", "CURRENT_DATE", "CURRENT_REQUEST_ID", "CURRENT_TIMESTAMP", "CURRENT_TIMEZONE", "CURRENT_TIMEZONE_ID",
    "CURRENT_TRANSACTION_ID", "CURRENT_USER", "CURSOR_STATUS", "DATABASEPROPERTY", "DATABASEPROPERTYEX",
    "DATABASE_PRINCIPAL_ID", "DATALENGTH", "DATEADD", "DATEDIFF", "DATEDIFF_BIG", "DATEFROMPARTS", "DATENAME",
    "DATEPART", "DATETIME2FROMPARTS", "DATETIMEFROMPARTS", "DATETIMEOFFSETFROMPARTS", "DATETRUNC", "DATE_BUCKET", "DAY",
    "DB_ID", "DB_NAME", "DECOMPRESS", "DECRYPTBYASYMKEY", "DECRYPTBYCERT", "DECRYPTBYKEY", "DECRYPTBYKEYAUTOASYMKEY",
    "DECRYPTBYKEYAUTOCERT", "DECRYPTBYPASSPHRASE", "DEFAULT_DOMAIN", "DEGREES", "DENSE_RANK", "DIFFERENCE",
    "EDGE_ID_FROM_PARTS", "EDIT_DISTANCE", "EDIT_DISTANCE_SIMILARITY", "ENCRYPTBYASYMKEY", "ENCRYPTBYCERT",
    "ENCRYPTBYKEY", "ENCRYPTBYPASSPHRASE", "EOMONTH", "ERROR_LINE", "ERROR_MESSAGE", "ERROR_NUMBER", "ERROR_PROCEDURE",
    "ERROR_SEVERITY", "ERROR_STATE", "EVENTDATA", "EXP", "FILEGROUPPROPERTY", "FILEGROUP_ID", "FILEGROUP_NAME",
    "FILEPROPERTY", "FILEPROPERTYEX", "FILETABLEROOTPATH", "FILE_ID", "FILE_IDEX", "FILE_NAME", "FIRST_VALUE", "FLOOR",
    "FORMAT", "FORMATMESSAGE", "FREETEXT", "FREETEXTTABLE", "FULLTEXTCATALOGPROPERTY", "FULLTEXTSERVICEPROPERTY",
    "GENERATE_SERIES", "GETANSINULL", "GETDATE", "GETFILENAMESPACEPATH", "GETPATHLOCATOR", "GETUTCDATE", "GET_BIT",
    "GET_FILESTREAM_TRANSACTION_CONTEXT", "GET_SID", "GRAPH_ID_FROM_EDGE_ID", "GRAPH_ID_FROM_NODE_ID", "GREATEST",
    "GROUPING", "GROUPING_ID", "GROUPING_SETS", "HASHBYTES", "HAS_DBACCESS", "HAS_PERMS_BY_NAME", "HOST_ID",
    "HOST_NAME", "IDENTITY", "IDENT_CURRENT", "IDENT_INCR", "IDENT_SEED", "IIF", "INDEXKEY_PROPERTY", "INDEXPROPERTY",
    "INDEX_COL", "ISDATE", "ISJSON", "ISNULL", "ISNUMERIC", "IS_MEMBER", "IS_OBJECTSIGNED", "IS_ROLEMEMBER",
    "IS_SRVROLEMEMBER", "JARO_WINKLER_DISTANCE", "JARO_WINKLER_SIMILARITY", "JSON_ARRAY", "JSON_ARRAYAGG",
    "JSON_CONTAINS", "JSON_MODIFY", "JSON_OBJECT", "JSON_OBJECTAGG", "JSON_PATH_EXISTS", "JSON_QUERY", "JSON_VALUE",
    "KEY_GUID", "KEY_ID", "KEY_NAME", "LAG", "LAST_VALUE", "LEAD", "LEAST", "LEFT", "LEFT_SHIFT", "LEN", "LOG", "LOG10",
    "LOGINPROPERTY", "LOWER", "LTRIM", "MAX", "MIN", "MIN_ACTIVE_ROWVERSION", "MONTH", "NCHAR", "NEWID",
    "NEWSEQUENTIALID", "NODE_ID_FROM_PARTS", "NTILE", "NULLIF", "OBJECTPROPERTY", "OBJECTPROPERTYEX",
    "OBJECT_DEFINITION", "OBJECT_ID", "OBJECT_ID_FROM_EDGE_ID", "OBJECT_ID_FROM_NODE_ID", "OBJECT_NAME",
    "OBJECT_SCHEMA_NAME", "OPENDATASOURCE", "OPENJSON", "OPENQUERY", "OPENROWSET", "OPENXML", "ORIGINAL_DB_NAME",
    "ORIGINAL_LOGIN", "PARSE", "PARSENAME", "PATINDEX", "PERCENTILE_CONT", "PERCENTILE_DISC", "PERCENT_RANK",
    "PERMISSIONS", "PI", "POWER", "PREDICT", "PRODUCT", "PROGRAM_NAME", "PUBLISHINGSERVERNAME", "PWDCOMPARE",
    "PWDENCRYPT", "QUOTENAME", "RADIANS", "RAND", "RANK", "REGEXP_COUNT", "REGEXP_INSTR", "REGEXP_LIKE",
    "REGEXP_MATCHES", "REGEXP_REPLACE", "REGEXP_SPLIT_TO_TABLE", "REGEXP_SUBSTR", "REPLACE", "REPLICATE", "REVERSE",
    "RIGHT", "RIGHT_SHIFT", "ROLE_ID", "ROLLUP", "ROUND", "ROWCOUNT_BIG", "ROW_NUMBER", "RTRIM", "SCHEMA_ID",
    "SCHEMA_NAME", "SCOPE_IDENTITY", "SERVERPROPERTY", "SESSIONPROPERTY", "SESSION_CONTEXT", "SESSION_USER", "SET_BIT",
    "SID_BINARY", "SIGN", "SIGNBYASYMKEY", "SIGNBYCERT", "SIN", "SMALLDATETIMEFROMPARTS", "SOUNDEX", "SPACE",
    "SQL_VARIANT_PROPERTY", "SQRT", "SQUARE", "STATS_DATE", "STDEV", "STDEVP", "STR", "STRING_AGG", "STRING_ESCAPE",
    "STRING_SPLIT", "STUFF", "SUBSTRING", "SUM", "SUSER_ID", "SUSER_NAME", "SUSER_SID", "SUSER_SNAME", "SWITCHOFFSET",
    "SYMKEYPROPERTY", "SYSDATETIME", "SYSDATETIMEOFFSET", "SYSTEM_USER", "SYSUTCDATETIME", "TAN", "TERTIARY_WEIGHTS",
    "TEXTPTR", "TEXTVALID", "TIMEFROMPARTS", "TODATETIMEOFFSET", "TRANSLATE", "TRIGGER_NESTLEVEL", "TRIM", "TRY_CAST",
    "TRY_CONVERT", "TRY_PARSE", "TYPEPROPERTY", "TYPE_ID", "TYPE_NAME", "UNICODE", "UNISTR", "UPDATE", "UPPER",
    "USER_ID", "USER_NAME", "VAR", "VARP", "VECTORPROPERTY", "VECTOR_DISTANCE", "VECTOR_NORM", "VECTOR_NORMALIZE",
    "VERIFYSIGNEDBYASYMKEY", "VERIFYSIGNEDBYCERT", "XACT_STATE", "YEAR",
];

#[cfg(test)]
mod tests {
    use super::BUILT_IN;

    #[test]
    fn names_are_sorted() {
        assert!(BUILT_IN.is_sorted());
    }

    #[test]
    fn errors_of_a_body_come_together() {
        let errors = |sql: &str| crate::parse_batch(sql).map(drop).map_err(|e| e.number);
        for (sql, number) in [
            ("BREAK", 135), ("CREATE PROCEDURE p AS IF 1 = 1 CONTINUE", 136), ("a: a:", 132), ("GOTO a", 133),
            ("CREATE PROCEDURE p AS SELECT nothing_known(1)", 195), ("DROP FUNCTION f()", 102),
            ("DELETE TOP 2 FROM t", 102), ("CREATE PROCEDURE p AS BEGIN glarg buh END", 102),
            ("CREATE FUNCTION f() RETURNS @t TABLE (a INT) AS BEGIN RETURN 1 END", 178),
        ] {
            assert_eq!(errors(sql), Err(number), "{sql}");
        }
        for sql in [
            "WHILE 1 = 1 BEGIN IF 1 = 1 BREAK ELSE CONTINUE END", "GOTO a; a: SELECT 1", "sp_who", "CREATE PROCEDURE p AS sp_who",
            "SELECT dbo.f(1), COUNT(*) FROM f(1) GROUP BY ROLLUP(a)", "DELETE TOP (2) FROM t",
        ] {
            assert_eq!(errors(sql), Ok(()), "{sql}");
        }
    }
}
