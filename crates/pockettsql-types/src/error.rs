use std::sync::Arc;
use thiserror::Error;

/// Transaction effects depend on the statement that raised a diagnostic,
/// even when its public SQL number, severity and state are identical.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorOrigin {
    Engine,
    ParameterBinding,
    Attention { statement_terminated: bool },
    /// Cancelled during schema resolution, before statement execution.
    SchemaAttention,
    SchemaProbeTimeout { local_binding: bool },
    SchemaChangeTimeout,
    ConstraintCreation { summary_state: u8, local_binding: bool },
    Dml,
    /// Another connection holds a physical SQLite lock. No statement effect
    /// remains, so the session can wait and repeat the statement.
    StorageLock,
    ColumnRewrite,
    Projection,
    /// A row of INSERT … EXEC. The server sends no message 3621 after it.
    ExecutedRow,
    RaiseError,
    Throw,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("Msg {number}, Level {severity}, State {state}, Line {line}: {message}")]
pub struct SqlError {
    pub origin: ErrorOrigin,
    pub number: i32,
    pub state: u8,
    pub severity: u8,
    pub message: String,
    /// `UNLOCATED` until the statement that failed is known.
    pub line: i32,
    /// The procedure or trigger that reports the error.
    pub procedure: Option<Arc<str>>,
    /// A trigger failed: its caller cannot continue and loses the transaction.
    pub aborts_batch: bool,
    /// It ended a procedure, trigger or dynamic batch on its way to the caller.
    pub left_scope: bool,
    /// A statement inside a function failed. For the caller this happens while its own
    /// statement runs, also for a name that the function cannot find.
    pub in_function: bool,
    /// XACT_ABORT where the error happened. A module can have another setting than its caller.
    pub xact_abort: Option<bool>,
    pub trailing_info: Option<Box<SqlError>>,
}

impl SqlError {
    const UNLOCATED: i32 = -1;

    /// Give an error without a line, and those it carries, a place.
    pub fn locate(&mut self, line: i32, procedure: Option<&Arc<str>>) {
        let mut next = Some(self);
        while let Some(error) = next {
            if error.line == Self::UNLOCATED {
                error.line = line;
                error.procedure = procedure.cloned();
            }
            next = error.trailing_info.as_deref_mut();
        }
    }

    /// Name the module of an error that already has a line.
    pub fn in_module(mut self, module: Option<Arc<str>>) -> Self {
        let mut next = Some(&mut self);
        while let Some(error) = next {
            error.procedure = module.clone();
            next = error.trailing_info.as_deref_mut();
        }
        self
    }

    /// Name the module of the errors that do not belong to another one.
    pub fn within_module(mut self, module: &Arc<str>) -> Self {
        let mut next = Some(&mut self);
        while let Some(error) = next {
            error.procedure.get_or_insert_with(|| module.clone());
            next = error.trailing_info.as_deref_mut();
        }
        self
    }

    /// The line to show. A failure outside a statement belongs to the first.
    pub fn shown_line(&self) -> i32 {
        if self.line == Self::UNLOCATED { 1 } else { self.line }
    }

    /// A syntax error that only the binder or the engine can see.
    pub fn invalid_syntax(message: impl Into<String>) -> Self {
        Self::new(102, 15, 1, message)
    }

    pub fn constraint_creation(number: i32, state: u8, message: impl Into<String>) -> Self {
        Self::new(number, 16, state, message).with_origin(ErrorOrigin::ConstraintCreation {
            summary_state: u8::from(matches!(number, 1505 | 1753 | 1757 | 1761 | 1762 | 1763 | 1767 | 1768 | 1770 | 1773 | 1774
                | 1776 | 1778 | 1785 | 1787 | 1902 | 1908 | 1944 | 2714 | 2729)),
            local_binding: !matches!(number, 1505 | 1753 | 1757 | 1761 | 1762 | 1763 | 1767 | 1768 | 1770 | 1773 | 1774
                | 1776 | 1778 | 1785 | 1787 | 1902 | 1908 | 1944 | 2714 | 2729),
        })
    }

    pub fn leaves_execution_scope(mut self) -> Self {
        self.left_scope = true;
        if let ErrorOrigin::SchemaProbeTimeout { local_binding } = &mut self.origin {
            *local_binding = false;
        }
        if let ErrorOrigin::ConstraintCreation { local_binding, .. } = &mut self.origin {
            *local_binding = false;
        }
        self
    }

    pub fn inside_function(mut self) -> Self {
        self.in_function = true;
        self
    }

    /// Whether the statement failed before it ran. CATCH sees that only from
    /// outside the procedure or batch of the statement.
    pub fn is_local_compile_error(&self) -> bool {
        !self.left_scope && !self.in_function && matches!(self.origin, ErrorOrigin::Engine | ErrorOrigin::Dml | ErrorOrigin::Projection | ErrorOrigin::ExecutedRow)
            // The path of a JSON function is wrong when the statement starts.
            && !(self.number == 8116 && matches!(self.state, 8 | 9))
            && matches!(self.number,
                102 | 156 | 164 | 174 | 189 | 195 | 205..=209 | 213 | 257 | 342 | 402 | 529 | 911 | 1033 | 1038 | 2705 | 2715 | 2744 | 2749
                | 4104 | 4121 | 4902 | 8116 | 8117 | 8120 | 8121 | 8147 | 8155 | 8156 | 8168 | 10733)
    }

    /// Some numbers mean two things. This is false if the compiler, or a
    /// procedure that checks its parameters, reported the error.
    pub fn is_raised_by_a_row(&self) -> bool {
        match self.number {
            214 => self.state == 11,
            536 => self.state < 6,
            _ => true,
        }
    }

    /// The number that @@ERROR has after the error and those that follow it.
    pub fn last_number(&self) -> i32 {
        if matches!(self.origin, ErrorOrigin::ConstraintCreation { .. }) {
            return 1750;
        }
        let mut last = self;
        while let Some(next) = last.trailing_info.as_deref().filter(|next| next.severity > 10) {
            last = next;
        }
        last.number
    }

    /// CATCH sees the last error of a statement that reports several, and the
    /// first one of a batch that does not compile.
    pub fn caught(mut self) -> Self {
        if let Some(summary) = self.constraint_summary() {
            return summary;
        }
        if self.severity == 15 || (matches!(self.number, 207 | 209 | 4104) && self.last_number() != 1750) {
            self.trailing_info = None;
            return self;
        }
        let mut last = self;
        // The name that a view does not find matters more than the view, which follows.
        while last.trailing_info.as_ref().is_some_and(|next| next.severity > 10 && next.number != 4413) {
            let (line, procedure) = (last.line, last.procedure.take());
            let Some(next) = last.trailing_info.take() else { break };
            last = *next;
            if last.line == 0 {
                last.line = line;
            }
            last.procedure = last.procedure.or(procedure);
        }
        last
    }

    pub fn constraint_summary(&self) -> Option<Self> {
        let ErrorOrigin::ConstraintCreation { summary_state, .. } = self.origin else { return None };
        let mut summary = Self::new(1750, 16, summary_state, "Could not create constraint or index. See previous errors.");
        summary.line = self.line;
        summary.procedure = self.procedure.clone();
        Some(summary)
    }

    pub fn cancelled() -> Self {
        Self::new(0, 11, 0, "A severe error occurred on the current command.  The results, if any, should be discarded.")
            .with_origin(ErrorOrigin::Attention { statement_terminated: false })
    }


    pub fn is_attention(&self) -> bool {
        matches!(self.origin, ErrorOrigin::Attention { .. } | ErrorOrigin::SchemaAttention)
    }

    pub fn lock_timeout(schema: bool) -> Self {
        Self::new(1222, 16, if schema { 56 } else { 51 }, "Lock request time out period exceeded.")
    }

    /// Decode the error envelope emitted by T-SQL storage functions, including
    /// the legacy number-only form. The message may contain further colons.
    pub fn from_storage_function(message: &str) -> Option<Self> {
        let (_, payload) = message.split_once("TSQL_ERR_")?;
        let (header, body) = payload.split_once(':')?;
        let mut fields = header.split('_');
        let number = fields.next()?.parse().ok()?;
        let severity = fields.next().and_then(|s| s.parse().ok()).unwrap_or(16);
        let state = fields.next().and_then(|s| s.parse().ok()).unwrap_or(1);
        let marks = fields.next().unwrap_or_default();
        let mut error = Self::new(number, severity, state, body.trim());
        error.in_function = marks.contains('F');
        Some(if marks.contains('D') { error.with_origin(ErrorOrigin::Dml) } else { error })
    }

    /// The form that `from_storage_function` reads. It keeps the end of a
    /// statement inside a function.
    pub fn storage_function_text(&self) -> String {
        let marks = match (self.origin == ErrorOrigin::Dml, self.in_function) {
            (false, false) => "",
            (true, false) => "_D",
            (false, true) => "_F",
            (true, true) => "_DF",
        };
        format!("TSQL_ERR_{}_{}_{}{marks}:{}", self.number, self.severity, self.state, self.message)
    }

    pub fn new(number: i32, severity: u8, state: u8, message: impl Into<String>) -> Self {
        Self {
            origin: ErrorOrigin::Engine,
            number,
            state,
            severity,
            message: message.into(),
            line: Self::UNLOCATED,
            procedure: None,
            aborts_batch: false,
            left_scope: false,
            in_function: false,
            xact_abort: None,
            trailing_info: None,
        }
    }

    pub fn with_origin(mut self, origin: ErrorOrigin) -> Self {
        self.origin = origin;
        self
    }

    pub fn with_line(mut self, line: i32) -> Self {
        self.line = line.max(1);
        self
    }

    pub fn syntax(message: impl Into<String>, line: i32) -> Self {
        Self::new(102, 15, 1, message).with_line(line)
    }

    pub fn with_number(mut self, number: i32) -> Self {
        self.number = number;
        self
    }

    /// Report another error after this one and the errors it carries.
    pub fn followed_by(mut self, next: Self) -> Self {
        self.trailing_info = Some(Box::new(match self.trailing_info.take() {
            Some(info) => info.followed_by(next),
            None => next,
        }));
        self
    }

    pub fn undeclared_variable(name: &str) -> Self {
        Self::new(
            137,
            15,
            2,
            format!("Must declare the scalar variable \"{name}\"."),
        )
    }

    pub fn invalid_column(name: &str) -> Self {
        Self::new(207, 16, 1, format!("Invalid column name '{name}'."))
    }

    pub fn invalid_object(name: &str) -> Self {
        let state = if name.starts_with('#') { 0 } else { 1 };
        Self::new(208, 16, state, format!("Invalid object name '{name}'."))
    }

    pub fn implicit_conversion(source: &str, target: &str) -> Self {
        Self::new(257, 16, 3, format!(
            "Implicit conversion from data type {source} to {target} is not allowed. Use the CONVERT function to run this query."))
    }

    /// A sql_variant converts to another type only through CAST or CONVERT.
    pub fn implicit_variant(target: &str) -> Self {
        Self::new(257, 16, 3, format!("Implicit conversion from data type sql_variant to {target} is not allowed. Use the CONVERT function to run this query."))
    }

    pub fn conversion_failed(value: &str, target: &str) -> Self {
        Self::new(
            245,
            16,
            1,
            format!("Conversion failed when converting the value '{value}' to data type {target}."),
        )
    }

    /// A negative level is a variable in an UPDATE. Its value is the state.
    pub fn truncation(level: i32, table: &str, column: &str, prefix: &str) -> Self {
        if let Ok(state @ 1..) = u8::try_from(-level) {
            return Self::new(8152, 16, state, "String or binary data would be truncated.");
        }
        if level < 150 {
            return Self::new(8152, 16, 30, "String or binary data would be truncated.");
        }
        Self::new(2628, 16, 1, format!(
            "String or binary data would be truncated in table '{table}', column '{column}'. Truncated value: '{prefix}'."
        ))
    }

    pub fn cannot_insert_null(column: &str, table: &str) -> Self {
        Self::new(
            515,
            16,
            2,
            format!("Cannot insert the value NULL into column '{column}', table '{table}'; column does not allow nulls."),
        )
    }

    pub fn fk_violation(detail: impl Into<String>) -> Self {
        Self::new(547, 16, 0, detail)
    }

    pub fn unique_violation(detail: impl Into<String>) -> Self {
        Self::new(2627, 14, 1, detail)
    }

    pub fn object_already_exists(name: &str) -> Self {
        Self::new(
            2714,
            16,
            6,
            format!("There is already an object named '{name}' in the database."),
        )
    }

    pub fn database_already_exists(name: &str) -> Self {
        Self::new(
            1801,
            16,
            3,
            format!("Database '{name}' already exists. Choose a different database name."),
        )
    }

    pub fn database_not_found(name: &str) -> Self {
        Self::new(
            911,
            16,
            1,
            format!("Database '{name}' does not exist. Make sure that the name is entered correctly."),
        )
    }

    pub fn divide_by_zero() -> Self {
        Self::new(8134, 16, 1, "Divide by zero error encountered.")
    }

    pub fn arithmetic_overflow(detail: impl Into<String>) -> Self {
        Self::new(8115, 16, 2, detail)
    }

    pub fn user_error(number: i32, severity: u8, state: u8, message: impl Into<String>) -> Self {
        Self::new(number, severity, state, message)
    }

    /// `x.*` where no table has the name `x`.
    pub fn unknown_prefix(prefix: &str) -> Self {
        Self::new(107, 15, 1, format!(
            "The column prefix '{prefix}' does not match with a table name or alias name used in the query."))
    }

    /// An object, a column or an alias without a name.
    pub fn empty_name(state: u8) -> Self {
        Self::new(1038, 15, state, concat!(
            "An object or column name is missing or empty. For SELECT INTO statements, verify each column has a name. ",
            "For other statements, look for empty alias names. Aliases defined as \"\" or [] are not allowed. ",
            "Change the alias to a valid name."))
    }

    pub fn internal(message: impl Into<String>) -> Self {
        let message = message.into();
        // Catalog, binder and engine code all report SQLite failures as text.
        // Classify contention here so no layer leaks it as an internal error.
        // Without a file, the rollback of a session also stops the reads of others.
        if ["database is locked", "database table is locked", "database schema is locked", "abort due to ROLLBACK"]
            .iter()
            .any(|text| message.contains(text))
        {
            return Self::storage_lock();
        }
        Self::new(50000, 16, 1, message)
    }

    pub fn missing_ddl_target(name: &str, state: u8) -> Self {
        Self::new(1088, 16, state, format!(
            "Cannot find the object \"{name}\" because it does not exist or you do not have permissions."))
    }

    pub fn missing_key_column(column: &str) -> Self {
        Self::new(1911, 16, 1, format!("Column name '{column}' does not exist in the target table or view."))
    }

    pub fn statistics_exist(table: &str, name: &str) -> Self {
        Self::new(1927, 16, 2, format!("There are already statistics on table '{table}' named '{name}'."))
    }

    pub fn missing_statistics(table: &str, name: &str, state: u8) -> Self {
        Self::new(3701, 11, state, format!(
            "Cannot drop the statistics '{table}.{name}', because it does not exist or you do not have permission."))
    }

    pub fn storage_lock() -> Self {
        Self::lock_timeout(false).with_origin(ErrorOrigin::StorageLock)
    }
}
