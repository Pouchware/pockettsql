//! ALTER DATABASE and ALTER DATABASE SCOPED CONFIGURATION.
use super::*;
use crate::ast::{DatabaseOption, FileChange, FilegroupChange, TerminationMode};

/// The options that take ON or OFF, and their columns of `sys.databases`.
const SWITCHES: &[(&str, &str)] = &[
    ("ANSI_NULL_DEFAULT", "is_ansi_null_default_on"),
    ("ANSI_NULLS", "is_ansi_nulls_on"),
    ("ANSI_PADDING", "is_ansi_padding_on"),
    ("ANSI_WARNINGS", "is_ansi_warnings_on"),
    ("ARITHABORT", "is_arithabort_on"),
    ("AUTO_CLOSE", "is_auto_close_on"),
    ("AUTO_CREATE_STATISTICS", "is_auto_create_stats_on"),
    ("AUTO_SHRINK", "is_auto_shrink_on"),
    ("AUTO_UPDATE_STATISTICS", "is_auto_update_stats_on"),
    ("AUTO_UPDATE_STATISTICS_ASYNC", "is_auto_update_stats_async_on"),
    ("CONCAT_NULL_YIELDS_NULL", "is_concat_null_yields_null_on"),
    ("CURSOR_CLOSE_ON_COMMIT", "is_cursor_close_on_commit_on"),
    ("DATE_CORRELATION_OPTIMIZATION", "is_date_correlation_on"),
    ("DB_CHAINING", "is_db_chaining_on"),
    ("HONOR_BROKER_PRIORITY", "is_honor_broker_priority_on"),
    ("MEMORY_OPTIMIZED_ELEVATE_TO_SNAPSHOT", "is_memory_optimized_elevate_to_snapshot_on"),
    ("MIXED_PAGE_ALLOCATION", "is_mixed_page_allocation_on"),
    ("NUMERIC_ROUNDABORT", "is_numeric_roundabort_on"),
    ("QUOTED_IDENTIFIER", "is_quoted_identifier_on"),
    ("RECURSIVE_TRIGGERS", "is_recursive_triggers_on"),
    ("SUPPLEMENTAL_LOGGING", "is_supplemental_logging_enabled"),
    ("TEMPORAL_HISTORY_RETENTION", "is_temporal_history_retention_enabled"),
    ("TORN_PAGE_DETECTION", "page_verify_option"),
    ("TRUSTWORTHY", "is_trustworthy_on"),
    ("VARDECIMAL_STORAGE_FORMAT", ""),
];

/// The options that have a word as their value.
const WORDS: &[(&str, &str, &[&str])] = &[
    ("RECOVERY", "recovery_model", &["", "FULL", "BULK_LOGGED", "SIMPLE"]),
    ("PAGE_VERIFY", "page_verify_option", &["NONE", "TORN_PAGE_DETECTION", "CHECKSUM"]),
    ("PARAMETERIZATION", "is_parameterization_forced", &["SIMPLE", "FORCED"]),
    ("CURSOR_DEFAULT", "is_local_cursor_default", &["GLOBAL", "LOCAL"]),
];

/// The options without a value.
const STATES: &[(&str, &str, &str)] = &[
    ("ONLINE", "state", "0"),
    ("OFFLINE", "state", "6"),
    ("EMERGENCY", "state", "5"),
    ("MULTI_USER", "user_access", "0"),
    ("SINGLE_USER", "user_access", "1"),
    ("RESTRICTED_USER", "user_access", "2"),
    ("READ_ONLY", "is_read_only", "1"),
    ("READ_WRITE", "is_read_only", "0"),
    ("ENABLE_BROKER", "is_broker_enabled", "1"),
    ("DISABLE_BROKER", "is_broker_enabled", "0"),
    ("NEW_BROKER", "is_broker_enabled", "1"),
    ("ERROR_BROKER_CONVERSATIONS", "is_broker_enabled", "1"),
];

/// The options that only a contained database has.
const CONTAINED: &[&str] = &[
    "DEFAULT_LANGUAGE", "DEFAULT_FULLTEXT_LANGUAGE", "NESTED_TRIGGERS", "TRANSFORM_NOISE_WORDS", "TWO_DIGIT_YEAR_CUTOFF",
];

/// The names of `sys.database_scoped_configurations`, and what they take.
enum Setting { Switch, Number, Word }

fn scoped_setting(name: &str) -> Option<Setting> {
    Some(match name {
        "MAXDOP" | "PAUSED_RESUMABLE_INDEX_ABORT_DURATION_MINUTES" | "DW_COMPATIBILITY_LEVEL" => Setting::Number,
        "ELEVATE_ONLINE" | "ELEVATE_RESUMABLE" | "LEDGER_DIGEST_STORAGE_ENDPOINT" => Setting::Word,
        "LEGACY_CARDINALITY_ESTIMATION" | "PARAMETER_SNIFFING" | "QUERY_OPTIMIZER_HOTFIXES" | "IDENTITY_CACHE"
        | "INTERLEAVED_EXECUTION_TVF" | "BATCH_MODE_MEMORY_GRANT_FEEDBACK" | "BATCH_MODE_ADAPTIVE_JOINS"
        | "TSQL_SCALAR_UDF_INLINING" | "OPTIMIZE_FOR_AD_HOC_WORKLOADS" | "XTP_PROCEDURE_EXECUTION_STATISTICS"
        | "XTP_QUERY_EXECUTION_STATISTICS" | "ROW_MODE_MEMORY_GRANT_FEEDBACK" | "ISOLATE_SECURITY_POLICY_CARDINALITY"
        | "BATCH_MODE_ON_ROWSTORE" | "DEFERRED_COMPILATION_TV" | "ACCELERATED_PLAN_FORCING"
        | "GLOBAL_TEMPORARY_TABLE_AUTO_DROP" | "LIGHTWEIGHT_QUERY_PROFILING" | "VERBOSE_TRUNCATION_WARNINGS"
        | "LAST_QUERY_PLAN_STATS" | "EXEC_QUERY_STATS_FOR_SCALAR_FUNCTIONS" | "PARAMETER_SENSITIVE_PLAN_OPTIMIZATION"
        | "ASYNC_STATS_UPDATE_WAIT_AT_LOW_PRIORITY" | "CE_FEEDBACK" | "MEMORY_GRANT_FEEDBACK_PERSISTENCE"
        | "MEMORY_GRANT_FEEDBACK_PERCENTILE_GRANT" | "OPTIMIZED_PLAN_FORCING" | "DOP_FEEDBACK"
        | "FORCE_SHOWPLAN_RUNTIME_PARAMETER_COLLECTION" => Setting::Switch,
        _ => return None,
    })
}

fn option(word: &str, column: &'static str, value: impl Into<String>) -> DatabaseOption {
    DatabaseOption { word: word.to_owned(), column, value: value.into() }
}

impl Parser<'_> {
    /// Behind ALTER DATABASE.
    pub(super) fn parse_alter_database(&mut self) -> Result<Stmt, SqlError> {
        if self.check_kw("SCOPED") && !self.check_kw_at(1, "SET") && !self.check_kw_at(1, "MODIFY") {
            self.advance();
            return self.parse_scoped_configuration();
        }
        let name = if self.eat_kw("CURRENT") { "CURRENT".to_owned() } else { self.parse_new_name()? };
        let mut change = Stmt::AlterDatabase {
            name,
            compatibility_level: None,
            allow_snapshot_isolation: None,
            read_committed_snapshot: None,
            change_tracking: None,
            change_tracking_retention_minutes: None,
            change_tracking_auto_cleanup: None,
            encryption: None,
            collation: None,
            options: Vec::new(),
            rename: None,
            filegroup: None,
            file: None,
            termination: TerminationMode::None,
        };
        if self.eat_kw("COLLATE") {
            let new = self.parse_new_name()?;
            if let Stmt::AlterDatabase { collation, .. } = &mut change { *collation = Some(new) }
        } else if self.eat_kw("SET") {
            loop {
                self.parse_database_option(&mut change)?;
                if !self.eat_tok(&TokenKind::Comma) { break }
            }
            if self.eat_kw("WITH") {
                let mode = if self.eat_kw("ROLLBACK") {
                    if self.eat_kw("AFTER") {
                        let secs = self.parse_number()?;
                        self.eat_kw("SECONDS");
                        TerminationMode::After(u32::try_from(secs.max(0)).unwrap_or(u32::MAX))
                    } else {
                        self.expect_kw("IMMEDIATE")?;
                        TerminationMode::Immediate
                    }
                } else {
                    self.expect_kw("NO_WAIT")?;
                    TerminationMode::NoWait
                };
                if let Stmt::AlterDatabase { termination, .. } = &mut change {
                    *termination = mode;
                }
            }
        } else if self.check_kw("MODIFY") && self.check_kw_at(1, "NAME") {
            self.pos += 2;
            if !self.eat_tok(&TokenKind::Eq) { return Err(self.unexpected()) }
            let new = self.parse_new_name()?;
            if let Stmt::AlterDatabase { rename, .. } = &mut change { *rename = Some(new) }
        } else if (self.check_kw("ADD") || self.check_kw("REMOVE") || self.check_kw("MODIFY")) && self.check_kw_at(1, "FILEGROUP") {
            let verb = self.pos;
            self.pos += 2;
            let group = self.parse_new_name()?;
            let mut default = false;
            if self.tokens[verb].lexeme.eq_ignore_ascii_case("MODIFY") {
                let scan_start = self.pos;
                self.skip_file_options();
                default = self.tokens[scan_start..self.pos].iter().any(|t| t.lexeme.eq_ignore_ascii_case("DEFAULT"));
            } else {
                self.skip_file_options();
            }
            let new = match self.tokens[verb].lexeme.to_ascii_uppercase().as_str() {
                "ADD" => FilegroupChange::Add(group),
                "REMOVE" => FilegroupChange::Remove(group),
                _ => FilegroupChange::Modify { name: group, default },
            };
            if let Stmt::AlterDatabase { filegroup, .. } = &mut change { *filegroup = Some(new) }
        } else if ["ADD", "REMOVE", "MODIFY"].iter().any(|verb| self.check_kw(verb))
            && (self.check_kw_at(1, "FILE") || self.check_kw_at(1, "LOG"))
        {
            let verb = self.tokens[self.pos].lexeme.to_ascii_uppercase();
            self.pos += 2;
            if self.check_kw("FILE") {
                self.advance();
            }
            let file_change = match verb.as_str() {
                "REMOVE" => {
                    let target = self.parse_new_name()?;
                    self.skip_file_options();
                    Some(FileChange::Remove(target))
                }
                "MODIFY" => {
                    let spec_start = self.pos;
                    self.skip_file_options();
                    let found_name = Self::extract_file_spec_option(&self.tokens[spec_start..self.pos], "NAME");
                    found_name.map(FileChange::Modify)
                }
                "ADD" => {
                    let spec_start = self.pos;
                    let line = self.current_line();
                    self.skip_file_options();
                    if Self::extract_file_spec_option(&self.tokens[spec_start..self.pos], "FILENAME").is_none() {
                        return Err(SqlError::new(
                            1036,
                            15,
                            1,
                            "File option FILENAME is required in this CREATE/ALTER DATABASE statement.",
                        ).with_line(line));
                    }
                    None
                }
                _ => {
                    self.skip_file_options();
                    None
                }
            };
            if let Stmt::AlterDatabase { file, .. } = &mut change { *file = file_change }
        } else {
            if self.check_kw("MODIFY") && self.tokens.len() > self.pos + 1 { self.advance(); }
            return Err(self.unexpected());
        }
        Ok(change)
    }

    /// Extract `OPTION = value` from a parenthesized file specification token slice.
    fn extract_file_spec_option(tokens: &[Token], key: &str) -> Option<String> {
        let mut i = 0;
        while i + 2 < tokens.len() {
            if tokens[i].lexeme.eq_ignore_ascii_case(key) && tokens[i + 1].kind == TokenKind::Eq {
                let val = &tokens[i + 2];
                return Some(match &val.kind {
                    TokenKind::StringLit { value, .. } => value.clone(),
                    TokenKind::Ident(s) | TokenKind::QuotedIdent(s) => s.clone(),
                    _ => val.lexeme.clone(),
                });
            }
            i += 1;
        }
        None
    }

    /// Files have no counterpart here.
    fn skip_file_options(&mut self) {
        while !self.is_eof()
            && !self.check_tok(&TokenKind::Semicolon)
            && !["GO", "END", "ELSE", "CATCH", "SELECT", "ALTER", "CREATE", "PRINT", "EXEC", "IF"].iter().any(|word| self.check_kw(word))
        {
            if self.check_tok(&TokenKind::LParen) { self.skip_parentheses() } else { self.advance(); }
        }
    }

    fn skip_parentheses(&mut self) {
        let mut depth = 0;
        while let Some(token) = self.advance() {
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth -= 1,
                _ => {}
            }
            if depth <= 0 { break }
        }
    }

    fn parse_number(&mut self) -> Result<i64, SqlError> {
        let at = usize::from(self.check_tok(&TokenKind::Minus));
        if !matches!(self.peek_n(at), Some(Token { kind: TokenKind::IntLit(_), .. })) {
            return Err(self.unexpected());
        }
        self.parse_i64_lit()
    }

    fn parse_switch(&mut self) -> Result<bool, SqlError> {
        if self.eat_kw("ON") { return Ok(true) }
        self.expect_kw("OFF")?;
        Ok(false)
    }

    /// The server knows the options only after it has read name and value.
    fn wrong_option(&self, at: usize) -> SqlError {
        let token = &self.tokens[at];
        let mut error = SqlError::syntax(format!("Incorrect syntax near '{}'.", token.lexeme), token.span.line);
        error.state = 6;
        error
    }

    fn at_option_end(&self) -> bool {
        self.is_eof() || self.check_tok(&TokenKind::Semicolon) || self.check_tok(&TokenKind::Comma) || self.check_kw("WITH")
    }

    fn parse_database_option(&mut self, change: &mut Stmt) -> Result<(), SqlError> {
        let Stmt::AlterDatabase {
            compatibility_level, allow_snapshot_isolation, read_committed_snapshot, change_tracking,
            change_tracking_retention_minutes, change_tracking_auto_cleanup, encryption, options, ..
        } = change else { unreachable!() };
        let at = self.pos;
        let Some(Token { kind: TokenKind::Ident(word), .. }) = self.peek() else { return Err(self.unexpected()) };
        let word = word.to_ascii_uppercase();
        if is_reserved_word(&word) { return Err(self.unexpected()) }
        self.advance();
        let mut add = |new: DatabaseOption| {
            if options.iter().any(|old| old.column == new.column && old.value != new.value) {
                let state = if new.column == "is_read_only" { 3 } else { 1 };
                return Err(SqlError::new(5062, 16, state, format!(
                    "The option \"{}\" conflicts with another requested option. The options cannot both be requested at the same time.", new.word)));
            }
            options.push(new);
            Ok(())
        };
        if let Some((_, column, value)) = STATES.iter().find(|(name, ..)| *name == word) {
            return add(option(&word, column, *value));
        }
        if let Some((_, column, values)) = WORDS.iter().find(|(name, ..)| *name == word) {
            if self.at_option_end() || self.check_tok(&TokenKind::Eq) { return Err(self.wrong_option(at)) }
            let value = values.iter().position(|value| !value.is_empty() && self.check_kw(value));
            let Some(value) = value else { return Err(self.wrong_option(self.pos)) };
            self.advance();
            return add(option(&word, column, value.to_string()));
        }
        let assigned = self.check_tok(&TokenKind::Eq);
        match word.as_str() {
            "ALLOW_SNAPSHOT_ISOLATION" | "READ_COMMITTED_SNAPSHOT" => {
                if assigned || self.at_option_end() { return Err(self.wrong_option(at)) }
                let on = Some(self.parse_switch()?);
                if word.starts_with('A') { *allow_snapshot_isolation = on } else { *read_committed_snapshot = on }
            }
            "ENCRYPTION" => *encryption = Some(if self.eat_kw("SUSPEND") || self.eat_kw("RESUME") { true } else { self.parse_switch()? }),
            "COMPATIBILITY_LEVEL" => {
                if !self.eat_tok(&TokenKind::Eq) { return Err(self.unexpected()) }
                if matches!(self.peek(), Some(Token { kind: TokenKind::Ident(_), .. })) { return Err(self.wrong_option(at)) }
                *compatibility_level = Some(i32::try_from(self.parse_number()?).unwrap_or(-1));
            }
            "CHANGE_TRACKING" => {
                if self.eat_tok(&TokenKind::Eq) {
                    *change_tracking = Some(self.parse_switch()?);
                } else if !self.check_tok(&TokenKind::LParen) {
                    return Err(self.unexpected());
                }
                if self.eat_tok(&TokenKind::LParen) {
                    loop {
                        if self.eat_kw("CHANGE_RETENTION") {
                            if !self.eat_tok(&TokenKind::Eq) { return Err(self.unexpected()) }
                            let count = self.parse_number()?;
                            let (minutes, unit) = if self.eat_kw("DAYS") { (24 * 60, "3") } else if self.eat_kw("HOURS") { (60, "2") } else {
                                self.expect_kw("MINUTES")?;
                                (1, "1")
                            };
                            *change_tracking_retention_minutes = Some(count.saturating_mul(minutes).max(0));
                            add(option(&word, "change_retention", count.to_string()))?;
                            add(option(&word, "change_retention_units", unit))?;
                        } else {
                            self.expect_kw("AUTO_CLEANUP")?;
                            if !self.eat_tok(&TokenKind::Eq) { return Err(self.unexpected()) }
                            *change_tracking_auto_cleanup = Some(self.parse_switch()?);
                        }
                        if !self.eat_tok(&TokenKind::Comma) { break }
                    }
                    if !self.eat_tok(&TokenKind::RParen) { return Err(self.unexpected()) }
                }
            }
            "QUERY_STORE" | "ACCELERATED_DATABASE_RECOVERY" => {
                let query_store = word.starts_with('Q');
                if self.eat_tok(&TokenKind::Eq) {
                    let on = self.parse_switch()?;
                    let column = if query_store { "is_query_store_on" } else { "is_accelerated_database_recovery_on" };
                    add(option(&word, column, i32::from(on).to_string()))?;
                } else if query_store && self.eat_kw("CLEAR") {
                    self.eat_kw("ALL");
                } else if !(query_store && self.check_tok(&TokenKind::LParen)) {
                    return Err(self.unexpected());
                }
                if self.check_tok(&TokenKind::LParen) { self.skip_parentheses() }
            }
            "DELAYED_DURABILITY" => {
                if !self.eat_tok(&TokenKind::Eq) { return Err(self.unexpected()) }
                let value = ["DISABLED", "ALLOWED", "FORCED"].iter().position(|value| self.eat_kw(value));
                let Some(value) = value else { return Err(self.unexpected()) };
                add(option(&word, "delayed_durability", value.to_string()))?;
            }
            "TARGET_RECOVERY_TIME" => {
                if !self.eat_tok(&TokenKind::Eq) { return Err(self.unexpected()) }
                let count = self.parse_number()?;
                let seconds = if self.eat_kw("MINUTES") { count.saturating_mul(60) } else {
                    self.expect_kw("SECONDS")?;
                    count
                };
                add(option(&word, "target_recovery_time_in_seconds", seconds.to_string()))?;
            }
            "CONTAINMENT" => {
                if !self.eat_tok(&TokenKind::Eq) { return Err(self.unexpected()) }
                if self.eat_kw("PARTIAL") { add(option(&word, "containment", "1"))? } else { self.expect_kw("NONE")? }
            }
            _ if CONTAINED.contains(&word.as_str()) => {
                if !self.eat_tok(&TokenKind::Eq) { return Err(self.unexpected()) }
                self.advance();
                add(option(&word, "contained", word.to_ascii_lowercase()))?;
            }
            "HADR" | "PARTNER" | "WITNESS" => {
                self.eat_tok(&TokenKind::Eq);
                self.advance();
                if self.check_tok(&TokenKind::Eq) { self.pos += 2 }
                add(option(&word, "mirror", word.clone()))?;
            }
            "AUTOMATIC_TUNING" if self.check_tok(&TokenKind::LParen) => {
                let on = self.check_kw_at(1, "FORCE_LAST_GOOD_PLAN") && self.check_kw_at(3, "ON");
                self.skip_parentheses();
                if on { add(option(&word, "tuning", "1"))? }
            }
            "AUTOMATIC_TUNING" | "FILESTREAM" => {
                self.eat_tok(&TokenKind::Eq);
                if self.check_tok(&TokenKind::LParen) { self.skip_parentheses() } else { self.advance(); }
            }
            _ => {
                let Some((_, column)) = SWITCHES.iter().find(|(name, _)| *name == word) else {
                    return Err(match word.as_str() {
                        "DATA_RETENTION" => { self.pos = at; self.unexpected() }
                        _ => self.wrong_option(at),
                    });
                };
                if assigned {
                    match word.as_str() {
                        "MEMORY_OPTIMIZED_ELEVATE_TO_SNAPSHOT" => { self.advance(); }
                        "AUTO_CREATE_STATISTICS" | "TEMPORAL_HISTORY_RETENTION" => return Err(self.unexpected()),
                        _ => return Err(self.wrong_option(at)),
                    }
                } else if self.at_option_end() {
                    match word.as_str() {
                        "AUTO_CREATE_STATISTICS" => return Ok(()),
                        "TEMPORAL_HISTORY_RETENTION" => { self.pos = at; return Err(self.unexpected()) }
                        _ => return Err(self.wrong_option(at)),
                    }
                }
                let on = self.parse_switch()?;
                if !column.is_empty() { add(option(&word, column, i32::from(on).to_string()))? }
                if word == "AUTO_CREATE_STATISTICS" && self.eat_tok(&TokenKind::LParen) {
                    if !on { return Err(self.unexpected()) }
                    self.expect_kw("INCREMENTAL")?;
                    if !self.eat_tok(&TokenKind::Eq) { return Err(self.unexpected()) }
                    let incremental = self.parse_switch()?;
                    add(option(&word, "is_auto_create_stats_incremental_on", i32::from(incremental).to_string()))?;
                    if !self.eat_tok(&TokenKind::RParen) { return Err(self.unexpected()) }
                }
            }
        }
        Ok(())
    }

    fn parse_scoped_configuration(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("CONFIGURATION").map_err(|error| if self.is_eof() {
            SqlError::syntax("Incorrect syntax near 'SCOPED'.", self.current_line())
        } else { error })?;
        if self.is_eof() || self.check_tok(&TokenKind::Semicolon) {
            return Err(SqlError::syntax("Incorrect syntax near 'SCOPED'.", self.current_line()));
        }
        if self.eat_kw("CLEAR") {
            self.expect_kw("PROCEDURE_CACHE")?;
            let handle = matches!(self.peek(), Some(Token { kind: TokenKind::HexLit(_), .. }));
            if handle { self.advance(); }
            return Ok(Stmt::AlterScopedConfiguration { secondary: false, setting: None, plan: handle });
        }
        let secondary = self.eat_kw("FOR");
        if secondary { self.expect_kw("SECONDARY")? }
        self.expect_kw("SET")?;
        let Some(Token { kind: TokenKind::Ident(word), .. }) = self.peek() else { return Err(self.unexpected()) };
        let name = word.to_ascii_uppercase();
        let Some(kind) = scoped_setting(&name) else { return Err(self.unexpected()) };
        self.advance();
        if !self.eat_tok(&TokenKind::Eq) { return Err(self.unexpected()) }
        let value = if self.eat_kw("PRIMARY") {
            "PRIMARY".to_owned()
        } else {
            match kind {
                Setting::Switch => i32::from(self.parse_switch()?).to_string(),
                Setting::Number => self.parse_number()?.to_string(),
                Setting::Word => match self.peek() {
                    Some(Token { kind: TokenKind::StringLit { value, .. }, .. }) => {
                        let value = value.clone();
                        self.advance();
                        value
                    }
                    _ => {
                        let word = ["OFF", "WHEN_SUPPORTED", "FAIL_UNSUPPORTED"].iter().find(|word| self.check_kw(word));
                        let Some(word) = word else { return Err(self.unexpected()) };
                        self.advance();
                        (*word).to_owned()
                    }
                },
            }
        };
        Ok(Stmt::AlterScopedConfiguration { secondary, setting: Some((name, value)), plan: false })
    }
}
