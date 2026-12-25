//! Rules of a batch or a module body that the server checks while it reads the
//! text. An error of these does not stop the parser.
use super::*;

/// Where a type is written. The server has other texts and numbers for each.
#[derive(Clone, Default)]
pub(super) enum TypePlace {
    /// CAST and everything without a name of its own.
    #[default]
    Conversion,
    Column(String, usize),
    Variable(String, usize),
}

/// The type is known, but not with this size.
pub(super) fn is_type_size_error(error: &SqlError) -> bool {
    matches!(error.number, 131 | 183 | 192 | 291 | 1001 | 1002 | 2716 | 2717 | 2724 | 2750)
}

#[derive(Default)]
pub(super) struct Body {
    /// Errors by the token that they belong to. A token that is read twice has
    /// one error.
    noted: std::collections::BTreeMap<usize, SqlError>,
    labels: Vec<(usize, String, Vec<usize>)>,
    /// The TRY and CATCH blocks around the current statement.
    pub(super) scope: Vec<usize>,
    /// The labels that GOTO names.
    pub(super) jumps: Vec<(usize, String, Vec<usize>)>,
    pub(super) loops: usize,
    /// RETURN can have a value in a procedure and in a scalar function.
    pub(super) returns_value: bool,
    pub(super) at_start: bool,
    /// The statement opens the batch.
    pub(super) first: bool,
    /// The first token of the body of a module that does not open its batch.
    pub(super) start: Option<usize>,
    /// The body belongs to a function that does not open its batch.
    pub(super) misplaced: bool,
    /// The next statement list is that of TRY or CATCH.
    pub(super) in_try: bool,
    pub(super) type_place: TypePlace,
    /// Parameters and variables so far.
    pub(super) variables: usize,
}

/// The server reads nothing else of a statement after these errors.
pub(super) fn leaves_statement(number: i32) -> bool {
    matches!(number, 137 | 155 | 195 | 1023 | 1087)
}

impl Parser<'_> {
    pub(super) fn note(&mut self, at: usize, error: SqlError) {
        let line = self.tokens.get(at).map_or_else(|| self.current_line(), |token| token.span.line);
        self.body.noted.insert(at, error.with_line(line));
    }

    /// Reads a type with the name that errors of its size have.
    pub(super) fn type_in<T>(
        &mut self, place: TypePlace, read: impl FnOnce(&mut Self) -> Result<T, SqlError>,
    ) -> Result<T, SqlError> {
        let outer = std::mem::replace(&mut self.body.type_place, place);
        let read = read(self);
        self.body.type_place = outer;
        read
    }

    pub(super) fn variable_place(&mut self, name: &str) -> TypePlace {
        self.body.variables += 1;
        let name = if name.starts_with('@') { name.to_owned() } else { format!("@{name}") };
        TypePlace::Variable(name, self.body.variables)
    }

    fn type_error(&self, number: i32, class: u8, state: u8, message: String) -> SqlError {
        SqlError::new(number, class, state, message).with_line(self.current_line())
    }

    pub(super) fn parse_type_scale(&mut self) -> Result<u64, SqlError> {
        match self.advance() {
            Some(Token { kind: TokenKind::IntLit(digits), .. }) => Ok(digits.parse().unwrap_or(u64::MAX)),
            _ => Err(self.unexpected()),
        }
    }

    pub(super) fn parse_type_size(&mut self) -> Result<u64, SqlError> {
        match self.parse_type_scale()? {
            0 => Err(self.type_error(1001, 15, 1, format!(
                "Line {}: Length or precision specification 0 is invalid.", self.current_line()))),
            size => Ok(size),
        }
    }

    pub(super) fn parse_time_scale(&mut self) -> Result<u8, SqlError> {
        match self.parse_type_scale()? {
            scale @ 0..=7 => Ok(scale as u8),
            scale => Err(self.type_error(1002, 15, 1, format!(
                "Line {}: Specified scale {scale} is invalid.", self.current_line()))),
        }
    }

    /// The precision of a decimal type. Without a scale CAST takes the largest
    /// precision for a higher one.
    pub(super) fn check_precision(&self, ty: &str, precision: u64, scale: Option<u64>) -> Result<u64, SqlError> {
        let too_large = precision > 38;
        if let (TypePlace::Column(name, _), Some(scale)) = (&self.body.type_place, scale)
            && scale > precision && too_large
        {
            return Err(self.type_error(183, 15, 1, format!(
                "The scale ({scale}) for column '{name}' must be within the range 0 to {precision}.")));
        }
        match (&self.body.type_place, scale) {
            (TypePlace::Column(_, at), _) | (TypePlace::Variable(_, at), None) if too_large => Err(self.precision_error(*at, precision, 38)),
            (_, Some(_)) if too_large => Err(self.type_error(2717, 16, 1, format!(
                "The size ({precision}) given to the type '{}' exceeds the maximum allowed (38).", ty.to_lowercase()))),
            (_, Some(scale)) if scale > precision =>
                Err(self.type_error(192, 15, 1, "The scale must be less than or equal to the precision.".into())),
            _ => Ok(precision.min(38)),
        }
    }

    fn precision_error(&self, at: usize, precision: u64, max: u64) -> SqlError {
        self.type_error(2750, 16, 1, format!(
            "Column or parameter #{at}: Specified column precision {precision} is greater than the maximum precision of {max}."))
    }

    /// The precision of FLOAT. CAST takes 53 for a higher one.
    pub(super) fn parse_float_precision(&mut self) -> Result<u64, SqlError> {
        let precision = self.parse_type_size()?;
        match self.body.type_place {
            TypePlace::Column(_, at) | TypePlace::Variable(_, at) if precision > 53 => Err(self.precision_error(at, precision, 53)),
            TypePlace::Conversion if precision > 8000 => Err(self.type_error(131, 15, 3, format!(
                "The size ({precision}) given to the type 'float' exceeds the maximum allowed for any data type (8000)."))),
            _ => Ok(precision),
        }
    }

    pub(super) fn parse_bounded_len(&mut self, ty: &str, max: u64) -> Result<u16, SqlError> {
        let size = self.parse_type_size()?;
        if self.check_tok(&TokenKind::Comma)
            && let TypePlace::Column(name, _) | TypePlace::Variable(name, _) = &self.body.type_place
        {
            let name = name.clone();
            self.advance();
            let _ = self.parse_type_scale();
            return Err(self.type_error(
                2724,
                16,
                4,
                format!("Parameter or variable '{name}' has an invalid data type."),
            ));
        }
        if size <= max {
            return Ok(size as u16);
        }
        let allowed = format!("exceeds the maximum allowed for any data type ({max}).");
        Err(match (&self.body.type_place, max) {
            (TypePlace::Column(name, _) | TypePlace::Variable(name, _), 4000) => self.type_error(2717, 16, 2, format!(
                "The size ({size}) given to the parameter '{name}' exceeds the maximum allowed (4000).")),
            (TypePlace::Conversion, 4000) => self.type_error(131, 16, 1, format!(
                "The size ({size}) given to the convert specification '{ty}' {allowed}")),
            (TypePlace::Column(name, _), _) => self.type_error(131, 15, 2, format!(
                "The size ({size}) given to the column '{name}' {allowed}")),
            _ => self.type_error(131, 15, 3, format!("The size ({size}) given to the type '{ty}' {allowed}")),
        })
    }

    /// The type has only one size.
    pub(super) fn refuse_width(&mut self, ty: &str) -> Result<(), SqlError> {
        let ty = ty.to_lowercase();
        let (TypePlace::Column(_, at) | TypePlace::Variable(_, at)) = self.body.type_place else {
            return Err(self.type_error(291, 16, 1, format!(
                "CAST or CONVERT: invalid attributes specified for type '{ty}'")));
        };
        self.note(self.pos, SqlError::new(2716, 16, 1, format!(
            "Column, parameter, or variable #{at}: Cannot specify a column width on data type {ty}.")));
        self.parse_type_scale()?;
        Ok(())
    }

    /// A number needs a type that can have it.
    pub(super) fn check_number(&mut self, text: &str) {
        let at = self.pos.saturating_sub(1);
        if text.contains(['e', 'E']) {
            if text.parse::<f64>().is_ok_and(f64::is_infinite) {
                self.note(at, SqlError::new(168, 15, 1, format!(
                    "The floating point value '{text}' is out of the range of computer representation (8 bytes).")));
            }
        } else if text.trim_start_matches('0').bytes().filter(u8::is_ascii_digit).count() > 38 {
            self.note(at, SqlError::new(1007, 15, 1, format!(
                "The number '{text}' is out of the range for numeric representation (maximum precision 38).")));
        }
    }

    /// The name after COLLATE.
    pub(super) fn parse_collation(&mut self) -> Result<String, SqlError> {
        let line = self.current_line();
        let name = self.parse_identifier()?;
        if name.eq_ignore_ascii_case("default") && !self.tokens[self.pos - 1].lexeme.eq_ignore_ascii_case("default") {
            return Err(SqlError::syntax(format!("Incorrect syntax near '{name}'."), line));
        }
        Ok(name)
    }

    /// `type::method(...)` and `type::property`, after the colons. The tokens
    /// from `start` on are the type.
    pub(super) fn parse_static_member(&mut self, start: usize) -> Result<Expr, SqlError> {
        let colons = self.pos - 1;
        let mut parts = Vec::new();
        for (i, token) in self.tokens[start..colons].iter().enumerate() {
            match &token.kind {
                TokenKind::Ident(s) | TokenKind::BracketIdent(s) | TokenKind::QuotedIdent(s) if i % 2 == 0 => parts.push(s.clone()),
                TokenKind::Dot if i % 2 == 1 => {}
                _ => {
                    self.pos = colons;
                    return Err(self.unexpected());
                }
            }
        }
        if parts.len() == 2 && parts[0].eq_ignore_ascii_case("sys") {
            parts.remove(0);
        }
        let type_name = parts.join(".");
        if self.check_kw("NULL") {
            return Err(self.unexpected());
        }
        let method = self.parse_identifier()?;
        let class = match type_name.to_ascii_uppercase().as_str() {
            "GEOMETRY" => "SqlGeometry",
            "GEOGRAPHY" => "SqlGeography",
            "HIERARCHYID" => "SqlHierarchyId",
            upper if plain_type(upper, 1).is_some() => {
                return Err(self.type_error(258, 15, 1, format!("Cannot call methods on {}.", upper.to_lowercase())));
            }
            _ => "",
        };
        let args = if class.is_empty() || self.check_tok(&TokenKind::LParen) {
            self.parse_paren_expr_list()?
        } else if method == "Null" {
            Vec::new()
        } else {
            return Err(self.type_error(6592, 16, 3, format!(
                "Could not find property or field '{method}' for type 'Microsoft.SqlServer.Types.{class}' in assembly 'Microsoft.SqlServer.Types'.")));
        };
        Ok(Expr::StaticMethodCall { type_name, method, args })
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
        if self.body.labels.iter().any(|(place, name, _)| *place != at && name.to_lowercase() == label.to_lowercase()) {
            self.note(at, SqlError::new(132, 15, 1, format!(
                "The label '{label}' has already been declared. Label names must be unique within a query batch or stored procedure.")));
        }
        let scope = self.body.scope.clone();
        self.body.labels.push((at, label.to_owned(), scope));
    }

    /// The statements of a TRY or CATCH block.
    pub(super) fn parse_scope(&mut self) -> Result<StmtList, SqlError> {
        self.body.scope.push(self.pos);
        self.body.in_try = true;
        let body = self.parse_stmt_list(true)?;
        self.body.scope.pop();
        Ok(body)
    }

    /// No object, column or alias has an empty name. `""` can be the empty text
    /// of a module from a session without QUOTED_IDENTIFIER.
    pub(super) fn note_empty_name(&mut self, at: usize, name: &str) {
        let quoted = matches!(self.tokens.get(at), Some(Token { kind: TokenKind::QuotedIdent(_), .. }));
        if name.is_empty() && !(quoted && self.module.is_some()) {
            let start = self.marks.statements.range(..=at).next_back().copied().unwrap_or_default();
            let text = |at: usize| matches!(self.tokens.get(at), Some(Token { kind: TokenKind::StringLit { .. }, .. }));
            // Of the aliases that are texts only the first is reported.
            if !(text(at) && self.body.noted.range(start..at).any(|(at, error)| error.number == 1038 && text(*at))) {
                self.note(at, SqlError::empty_name(4));
            }
        }
    }

    pub(super) fn check_parameter_count(&mut self, statement: &str, count: usize) {
        if count > 2100 {
            self.note(self.pos, SqlError::new(180, 15, 1, format!(
                "There are too many parameters in this {statement} statement. The maximum number is 2100.")));
        }
    }

    /// Only a built-in function has a name without a schema.
    pub(super) fn note_call(&mut self, at: usize, name: &ObjectName, args: &[FunctionArg]) {
        let [name] = name.parts.as_slice() else { return };
        // The parser reduces a call at its last token.
        let end = self.pos - 1;
        let line = self.tokens[at].span.line;
        // The server leaves a statement at its first unknown function.
        let start = self.marks.statements.range(..=at).next_back().copied().unwrap_or_default();
        if self.body.noted.range(start..=end).any(|(_, error)| leaves_statement(error.number)) {
            return;
        }
        let upper = name.to_ascii_uppercase();
        if BUILT_IN.binary_search(&upper.as_str()).is_err() && !upper.starts_with("TSQL_") && !upper.starts_with("__") {
            let error = SqlError::new(195, 15, 10, format!("'{name}' is not a recognized built-in function name."));
            self.body.noted.insert(end, error.with_line(line));
        } else if let Err(error) = crate::date_parts::check_call(name, args) {
            self.body.noted.insert(end, error.with_line(line));
        }
    }

    /// Hands over the errors that did not stop the parser.
    pub(super) fn collect_noted(&mut self, complete: bool) {
        let mut body = std::mem::take(&mut self.body);
        for (at, label, from) in body.jumps.iter().filter(|_| complete) {
            let target = body.labels.iter().find(|(_, name, _)| name.to_lowercase() == label.to_lowercase());
            let error = match target {
                Some((_, _, scope)) if from.starts_with(scope) => continue,
                Some(_) => SqlError::new(1026, 15, 0, "GOTO cannot be used to jump into a TRY or CATCH scope."),
                None => SqlError::new(133, 15, 1, format!(
                    "A GOTO statement references the label '{label}' but the label has not been declared.")),
            };
            body.noted.insert(*at, error.with_line(self.tokens[*at].span.line));
        }
        for (at, error) in body.noted {
            self.add_noted(at, error);
        }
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
