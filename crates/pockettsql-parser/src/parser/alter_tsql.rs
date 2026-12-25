use super::*;

impl<'a> Parser<'a> {
    /// `PARTITION = number`, or None for all of them.
    fn parse_partition_choice(&mut self) -> Result<Option<Expr>, SqlError> {
        if !self.eat_kw("PARTITION") {
            return Ok(None);
        }
        self.expect_tok(&TokenKind::Eq)?;
        if self.eat_kw("ALL") { Ok(None) } else { self.parse_expr().map(Some) }
    }

    /// WITH and a list of options that only change the storage of the server.
    fn skip_with_options(&mut self) -> Result<(), SqlError> {
        if self.check_kw("WITH") && self.check_tok_at(1, &TokenKind::LParen) {
            self.pos += 2;
            self.skip_paren_contents()?;
        }
        Ok(())
    }

    pub(super) fn parse_alter(&mut self) -> Result<Stmt, SqlError> {
        let start_tok_idx = self.pos;
        self.expect_kw("ALTER")?;
        if self.eat_kw("VIEW") {
            return self.parse_view_def(start_tok_idx, ModuleWrite::Alter);
        }
        if self.eat_kw("PROCEDURE") || self.eat_kw("PROC") {
            return self.parse_procedure_def(start_tok_idx, ModuleWrite::Alter);
        }
        if self.eat_kw("FUNCTION") {
            return self.parse_function_def(start_tok_idx, ModuleWrite::Alter);
        }
        if self.eat_kw("TRIGGER") {
            return self.parse_trigger_def(start_tok_idx, ModuleWrite::Alter);
        }
        if self.eat_kw("SEQUENCE") {
            let name = self.parse_object_name()?;
            let mut restart_with = None;
            let mut increment_by = None;
            let mut min_value = None;
            let mut max_value = None;
            let mut cycle = None;
            let mut cache = None;
            let start = self.pos;
            while !self.is_stmt_end() {
                if self.eat_kw("RESTART") {
                    if self.eat_kw("WITH") {
                        restart_with = Some(Some(self.parse_i64_lit()?));
                    } else {
                        restart_with = Some(None);
                    }
                } else if self.eat_kw("INCREMENT") {
                    self.expect_kw("BY")?;
                    increment_by = Some(self.parse_i64_lit()?);
                } else if self.eat_kw("MINVALUE") {
                    min_value = Some(Some(self.parse_i64_lit()?));
                } else if self.eat_kw("MAXVALUE") {
                    max_value = Some(Some(self.parse_i64_lit()?));
                } else if self.eat_kw("CYCLE") {
                    cycle = Some(true);
                } else if self.eat_kw("NO") {
                    if self.eat_kw("MINVALUE") {
                        min_value = Some(None);
                    } else if self.eat_kw("MAXVALUE") {
                        max_value = Some(None);
                    } else if self.eat_kw("CYCLE") {
                        cycle = Some(false);
                    } else if self.eat_kw("CACHE") {
                        cache = Some(SequenceCache::Off);
                    } else {
                        return Err(self.unexpected());
                    }
                } else if self.eat_kw("CACHE") {
                    let sized = matches!(self.peek().map(|t| &t.kind), Some(TokenKind::IntLit(_) | TokenKind::Minus));
                    cache = Some(if sized { SequenceCache::Size(self.parse_i64_lit()?) } else { SequenceCache::Default });
                } else if self.check_kw("START") || self.check_kw("AS") {
                    let (number, argument) = if self.check_kw("AS") { (11711, "AS") } else { (11710, "START WITH") };
                    return Err(SqlError::new(number, 15, 1,
                        format!("Argument '{argument}' cannot be used in an ALTER SEQUENCE statement.")).with_line(self.current_line()));
                } else {
                    break;
                }
            }
            if self.pos == start {
                return Err(SqlError::new(11715, 15, 1, "No properties specified for ALTER SEQUENCE.").with_line(self.current_line()));
            }
            return Ok(Stmt::AlterSequence {
                name,
                restart_with,
                increment_by,
                min_value,
                max_value,
                cycle,
                cache,
            });
        }
        if self.eat_kw("SCHEMA") {
            let target_schema = self.parse_identifier()?;
            self.expect_kw("TRANSFER")?;
            if (self.check_kw("OBJECT")
                || self.check_kw("TYPE")
                || self.check_kw("XML"))
                && matches!(
                    self.peek_n(1),
                    Some(Token {
                        kind: TokenKind::ColonColon,
                        ..
                    })
                )
            {
                self.advance();
                self.advance();
            }
            let object = self.parse_object_name()?;
            return Ok(Stmt::AlterSchemaTransfer {
                target_schema,
                object,
            });
        }
        if self.eat_kw("USER") {
            let name = self.parse_identifier()?;
            self.expect_kw("WITH")?;
            let mut new_name = None;
            let mut default_schema = None;
            loop {
                if self.eat_kw("NAME") {
                    self.expect_tok(&TokenKind::Eq)?;
                    new_name = Some(self.parse_identifier()?);
                } else if self.eat_kw("DEFAULT_SCHEMA") {
                    self.expect_tok(&TokenKind::Eq)?;
                    if self.eat_kw("NULL") {
                        default_schema = Some(None);
                    } else {
                        default_schema = Some(Some(self.parse_identifier()?));
                    }
                } else if self.eat_kw("LOGIN") {
                    self.expect_tok(&TokenKind::Eq)?;
                    let _ = self.parse_identifier()?;
                } else {
                    return Err(self.unexpected());
                }
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            return Ok(Stmt::AlterUser {
                name,
                new_name,
                default_schema,
            });
        }
        if self.eat_kw("INDEX") {
            let index_name = if self.eat_kw("ALL") {
                None
            } else {
                Some(self.parse_identifier()?)
            };
            self.expect_kw("ON")?;
            let table = self.parse_object_name()?;
            let action = if self.eat_kw("REBUILD") {
                AlterIndexAction::Rebuild
            } else if self.eat_kw("REORGANIZE") {
                AlterIndexAction::Reorganize
            } else if self.eat_kw("DISABLE") {
                AlterIndexAction::Disable
            } else if self.eat_kw("SET") {
                AlterIndexAction::Set
            } else {
                return Err(self.unexpected());
            };
            let partition = if matches!(action, AlterIndexAction::Rebuild | AlterIndexAction::Reorganize) {
                self.parse_partition_choice()?
            } else {
                None
            };
            let mut ignore_dup_key = None;
            if action == AlterIndexAction::Set {
                self.expect_tok(&TokenKind::LParen)?;
                ignore_dup_key = self.parse_index_options()?;
            } else if self.eat_kw("WITH") && self.eat_tok(&TokenKind::LParen) {
                ignore_dup_key = self.parse_index_options()?;
            }
            return Ok(Stmt::AlterIndex {
                index_name,
                table,
                action,
                partition,
                ignore_dup_key,
            });
        }
        if self.eat_kw("PARTITION") {
            if self.eat_kw("FUNCTION") {
                let name = self.parse_identifier()?;
                if self.eat_tok(&TokenKind::LParen) {
                    self.expect_tok(&TokenKind::RParen)?;
                }
                let mut split_value = None;
                let mut merge_value = None;
                if self.eat_kw("SPLIT") {
                    self.expect_kw("RANGE")?;
                    self.expect_tok(&TokenKind::LParen)?;
                    split_value = Some(self.parse_expr()?);
                    self.expect_tok(&TokenKind::RParen)?;
                } else if self.eat_kw("MERGE") {
                    self.expect_kw("RANGE")?;
                    self.expect_tok(&TokenKind::LParen)?;
                    merge_value = Some(self.parse_expr()?);
                    self.expect_tok(&TokenKind::RParen)?;
                } else {
                    return Err(self.unexpected());
                }
                return Ok(Stmt::AlterPartitionFunction {
                    name,
                    split_value,
                    merge_value,
                });
            }
            if self.eat_kw("SCHEME") {
                let name = self.parse_identifier()?;
                self.expect_kw("NEXT")?;
                self.expect_kw("USED")?;
                let next_used = if self.is_stmt_end() {
                    None
                } else {
                    Some(self.parse_identifier()?)
                };
                return Ok(Stmt::AlterPartitionScheme { name, next_used });
            }
            return Err(self.unexpected());
        }
        if self.eat_kw("LOGIN") {
            let name = self.parse_identifier()?;
            let mut password = None;
            let mut enable = None;
            let mut default_database = None;
            if self.eat_kw("WITH") {
                loop {
                    if self.eat_kw("PASSWORD") {
                        self.expect_tok(&TokenKind::Eq)?;
                        password = match self.advance() {
                            Some(Token {
                                kind: TokenKind::StringLit { value, .. },
                                ..
                            }) => Some(value.clone()),
                            Some(Token {
                                kind: TokenKind::HexLit(bytes),
                                ..
                            }) => Some(format!(
                                "0x{}",
                                bytes.iter().map(|b| format!("{b:02X}")).collect::<String>()
                            )),
                            _ => return Err(self.unexpected()),
                        };
                        while self.eat_kw("HASHED") || self.eat_kw("MUST_CHANGE") || self.eat_kw("UNLOCK") {
                        }
                    } else if self.eat_kw("DEFAULT_DATABASE") {
                        self.expect_tok(&TokenKind::Eq)?;
                        default_database = Some(self.parse_ident_or_string()?);
                    } else if self.eat_kw("NO") && self.eat_kw("CREDENTIAL") {
                        // NO CREDENTIAL flag
                    } else if self.eat_kw("MUST_CHANGE")
                        || self.eat_kw("HASHED")
                        || self.eat_kw("UNLOCK")
                    {
                        // standalone flag
                    } else if !self.is_stmt_end() {
                        let _key = self.parse_identifier()?;
                        if self.eat_tok(&TokenKind::Eq) && !self.is_stmt_end() {
                            let _ = self.advance();
                        }
                    }
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            } else if self.eat_kw("ENABLE") {
                enable = Some(true);
            } else if self.eat_kw("DISABLE") {
                enable = Some(false);
            }
            return Ok(Stmt::AlterLogin {
                name,
                password,
                enable,
                default_database,
            });
        }
        if self.eat_kw("AUTHORIZATION") {
            self.expect_kw("ON")?;
            if (self.check_kw("DATABASE")
                || self.check_kw("SCHEMA")
                || self.check_kw("OBJECT")
                || self.check_kw("LOGIN")
                || self.check_kw("ROLE")
                || self.check_kw("TYPE"))
                && matches!(
                    self.peek_n(1),
                    Some(Token {
                        kind: TokenKind::ColonColon | TokenKind::Colon,
                        ..
                    })
                )
            {
                self.advance();
                if !self.eat_tok(&TokenKind::ColonColon) {
                    self.advance();
                    let _ = self.eat_tok(&TokenKind::Colon);
                }
            }
            let target = self.parse_object_name()?.display();
            self.expect_kw("TO")?;
            let principal = self.parse_identifier()?;
            return Ok(Stmt::AlterAuthorization { target, principal });
        }
        if self.eat_kw("DATABASE") {
            if self.eat_kw("SCOPED") {
                while !self.is_eof()
                    && !self.check_tok(&TokenKind::Semicolon)
                    && !self.check_kw("GO")
                    && !self.check_kw("END")
                    && !self.check_kw("ELSE")
                {
                    self.advance();
                }
                return Ok(Stmt::NoOp);
            }
            let name = self.parse_identifier()?;
            let mut compatibility_level = None;
            let mut allow_snapshot_isolation = None;
            let mut read_committed_snapshot = None;
            let mut change_tracking: Option<bool> = None;
            let mut change_tracking_retention_minutes: Option<i64> = None;
            let mut change_tracking_auto_cleanup: Option<bool> = None;
            let mut encryption: Option<bool> = None;
            let mut collation = None;
            while !self.is_eof()
                && !self.check_tok(&TokenKind::Semicolon)
                && !self.check_kw("GO")
                && !self.check_kw("END")
                && !self.check_kw("ELSE")
                && !self.check_kw("CATCH")
            {
                if self.eat_kw("COMPATIBILITY_LEVEL") {
                    let _ = self.eat_tok(&TokenKind::Eq);
                    if let Ok(lvl) = self.parse_i64_lit() {
                        compatibility_level = Some(lvl as i32);
                    }
                } else if self.eat_kw("ALLOW_SNAPSHOT_ISOLATION") {
                    allow_snapshot_isolation = Some(self.eat_kw("ON"));
                    if allow_snapshot_isolation == Some(false) {
                        let _ = self.eat_kw("OFF");
                    }
                } else if self.eat_kw("READ_COMMITTED_SNAPSHOT") {
                    read_committed_snapshot = Some(self.eat_kw("ON"));
                    if read_committed_snapshot == Some(false) {
                        let _ = self.eat_kw("OFF");
                    }
                } else if self.eat_kw("CHANGE_TRACKING") {
                    let _ = self.eat_tok(&TokenKind::Eq);
                    let on = self.eat_kw("ON");
                    if !on {
                        let _ = self.eat_kw("OFF");
                    }
                    change_tracking = Some(on);
                    if self.eat_tok(&TokenKind::LParen) {
                        while !self.eat_tok(&TokenKind::RParen) && !self.is_eof() {
                            if self.eat_kw("CHANGE_RETENTION") {
                                let _ = self.eat_tok(&TokenKind::Eq);
                                let num = self.parse_i64_lit().unwrap_or(48);
                                let unit = self.parse_identifier().unwrap_or_else(|_| "HOURS".into());
                                let mins = if unit.eq_ignore_ascii_case("DAYS") || unit.eq_ignore_ascii_case("DAY") {
                                    num * 24 * 60
                                } else if unit.eq_ignore_ascii_case("HOURS") || unit.eq_ignore_ascii_case("HOUR") {
                                    num * 60
                                } else {
                                    num
                                };
                                change_tracking_retention_minutes = Some(mins.max(0));
                            } else if self.eat_kw("AUTO_CLEANUP") {
                                let _ = self.eat_tok(&TokenKind::Eq);
                                let ac = self.eat_kw("ON");
                                if !ac {
                                    let _ = self.eat_kw("OFF");
                                }
                                change_tracking_auto_cleanup = Some(ac);
                            } else {
                                self.advance();
                            }
                            let _ = self.eat_tok(&TokenKind::Comma);
                        }
                    }
                } else if self.eat_kw("ENCRYPTION") {
                    let on = self.eat_kw("ON");
                    if !on {
                        let _ = self.eat_kw("OFF");
                    }
                    encryption = Some(on);
                } else if self.eat_kw("COLLATE") {
                    collation = Some(self.parse_identifier()?);
                } else {
                    self.advance();
                }
            }
            // An option without an effect here still names a database, and cannot run in a transaction.
            return Ok(Stmt::AlterDatabase {
                name,
                compatibility_level,
                allow_snapshot_isolation,
                read_committed_snapshot,
                change_tracking,
                change_tracking_retention_minutes,
                change_tracking_auto_cleanup,
                encryption,
                collation,
            });
        }
        if self.eat_kw("SECURITY") {
            self.expect_kw("POLICY")?;
            while !self.is_eof()
                && !self.check_tok(&TokenKind::Semicolon)
                && !self.check_kw("GO")
                && !self.check_kw("END")
                && !self.check_kw("ELSE")
            {
                self.advance();
            }
            return Ok(Stmt::NoOp);
        }
        if self.eat_kw("MASTER")
            || self.eat_kw("CERTIFICATE")
            || self.eat_kw("SYMMETRIC")
            || self.eat_kw("ASYMMETRIC")
            || self.eat_kw("CREDENTIAL")
            || self.eat_kw("FULLTEXT")
            || self.eat_kw("XML")
        {
            while !self.is_eof()
                && !self.check_tok(&TokenKind::Semicolon)
                && !self.check_kw("GO")
                && !self.check_kw("END")
                && !self.check_kw("ELSE")
            {
                self.advance();
            }
            return Ok(Stmt::NoOp);
        }
        if self.eat_kw("APPLICATION") {
            self.expect_kw("ROLE")?;
            let name = self.parse_identifier()?;
            self.expect_kw("WITH")?;
            let mut new_name = None;
            let mut password = None;
            let mut default_schema = None;
            loop {
                if self.eat_kw("NAME") {
                    self.expect_tok(&TokenKind::Eq)?;
                    new_name = Some(self.parse_identifier()?);
                } else if self.eat_kw("PASSWORD") {
                    self.expect_tok(&TokenKind::Eq)?;
                    password = Some(self.parse_ident_or_string()?);
                } else if self.eat_kw("DEFAULT_SCHEMA") {
                    self.expect_tok(&TokenKind::Eq)?;
                    default_schema = Some(self.parse_identifier()?);
                } else {
                    return Err(self.unexpected());
                }
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            return Ok(Stmt::AlterApplicationRole {
                name,
                new_name,
                password,
                default_schema,
            });
        }
        if self.eat_kw("ROLE") {
            let role = self.parse_identifier()?;
            let add = if self.eat_kw("ADD") {
                true
            } else {
                self.expect_kw("DROP")?;
                false
            };
            self.expect_kw("MEMBER")?;
            let member = self.parse_identifier()?;
            return Ok(Stmt::AlterRole { role, add, member });
        }
        if self.eat_kw("SERVER") && self.eat_kw("ROLE") {
            let role = self.parse_identifier()?;
            let add = if self.eat_kw("ADD") {
                true
            } else {
                self.expect_kw("DROP")?;
                false
            };
            self.expect_kw("MEMBER")?;
            let member = self.parse_identifier()?;
            return Ok(Stmt::AlterServerRole { role, add, member });
        }
        if self.eat_kw("QUEUE") {
            let name = self.parse_object_name()?;
            let (activation_status, activation_proc, max_readers) =
                self.parse_queue_with_activation()?;
            return Ok(Stmt::AlterQueue {
                name,
                activation_status,
                activation_proc,
                max_readers,
            });
        }
        self.expect_kw("TABLE")?;
        let name = self.parse_object_name()?;
        let mut actions = Vec::new();
        let with_check = if self.eat_kw("WITH") {
            if self.eat_kw("CHECK") {
                Some(true)
            } else {
                self.expect_kw("NOCHECK")?;
                Some(false)
            }
        } else {
            None
        };
        if self.eat_kw("CHECK") {
            self.expect_kw("CONSTRAINT")?;
            let constraint = if self.eat_kw("ALL") {
                None
            } else {
                Some(self.parse_identifier()?)
            };
            actions.push(AlterTableAction::ToggleConstraint {
                with_check,
                enable: true,
                constraint,
            });
        } else if self.eat_kw("NOCHECK") {
            self.expect_kw("CONSTRAINT")?;
            let constraint = if self.eat_kw("ALL") {
                None
            } else {
                Some(self.parse_identifier()?)
            };
            actions.push(AlterTableAction::ToggleConstraint {
                with_check,
                enable: false,
                constraint,
            });
        } else if self.eat_kw("ADD") {
            loop {
                if let Some((start, end)) = self.parse_period()? {
                    actions.push(AlterTableAction::AddPeriod { start, end });
                } else if self.check_kw("CONSTRAINT")
                    || self.check_kw("PRIMARY")
                    || self.check_kw("UNIQUE")
                    || self.check_kw("FOREIGN")
                    || self.check_kw("CHECK")
                    || self.check_kw("DEFAULT")
                    || self.check_kw("INDEX")
                {
                    let c = self.parse_table_constraint()?;
                    // SQL Server accepts WITH VALUES on an existing column
                    // but does not rewrite even its NULL rows in this form.
                    if matches!(c, TableConstraint::Default { .. }) && self.eat_kw("WITH") {
                        self.expect_kw("VALUES")?;
                    }
                    if let Some(wc) = with_check {
                        actions.push(AlterTableAction::AddConstraintWithCheck {
                            constraint: c,
                            with_check: wc,
                        });
                    } else {
                        actions.push(AlterTableAction::AddConstraint(c));
                    }
                } else {
                    let mut column = self.parse_added_column()?;
                    if let Some(default) = &mut column.default_metadata
                        && self.check_kw("WITH") && self.check_kw_at(1, "VALUES")
                    {
                        self.pos += 2;
                        default.with_values = true;
                    }
                    actions.push(AlterTableAction::AddColumn(column));
                    actions.extend(self.column_indexes.drain(..).map(AlterTableAction::AddConstraint));
                }
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        } else if self.eat_kw("ALTER") {
            self.expect_kw("COLUMN")?;
            let col_name = self.parse_new_name()?;
            let hidden = self.check_kw("ADD");
            if (hidden || self.check_kw("DROP")) && self.check_kw_at(1, "HIDDEN") {
                self.pos += 2;
                actions.push(AlterTableAction::SetColumnHidden { column: col_name, hidden });
            } else if (hidden || self.check_kw("DROP")) && self.check_kw_at(1, "ROWGUIDCOL") {
                self.pos += 2;
                actions.push(AlterTableAction::SetColumnRowGuid { column: col_name, on: hidden });
            } else if (hidden || self.check_kw("DROP")) && self.check_kw_at(1, "SPARSE") {
                self.pos += 2;
                actions.push(AlterTableAction::SetColumnSparse { column: col_name, on: hidden });
            } else if self.eat_kw("ADD") && self.eat_kw("MASKED") {
                self.expect_kw("WITH")?;
                self.expect_tok(&TokenKind::LParen)?;
                self.expect_kw("FUNCTION")?;
                self.expect_tok(&TokenKind::Eq)?;
                let mf = self.parse_ident_or_string()?;
                self.expect_tok(&TokenKind::RParen)?;
                actions.push(AlterTableAction::AlterColumnMask {
                    column: col_name,
                    masking_function: Some(mf),
                });
            } else if self.eat_kw("DROP") && self.eat_kw("MASKED") {
                actions.push(AlterTableAction::AlterColumnMask {
                    column: col_name,
                    masking_function: None,
                });
            } else {
                // Re-parse full column def after putting back? Parse rest directly:
                let start = self.pos;
                let ty = self.type_in(TypePlace::Column(col_name.clone(), 1), Self::parse_sql_type_or_alias)?;
                let mut col = ColumnDef::new(col_name, ty);
                let sysname = self.wrote_sysname(start);
                if self.eat_kw("COLLATE") {
                    col.collation = Some(self.parse_identifier()?);
                    if !col.sql_type.is_string() && !matches!(col.sql_type, SqlType::UserDefined(_)) {
                        return Err(SqlError::new(447, 16, 1, format!(
                            "Expression type {} is invalid for COLLATE clause.", col.sql_type.sql_server_name())));
                    }
                }
                col.is_sparse = self.eat_kw("SPARSE");
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                    col.nullable = Some(false);
                } else if self.eat_kw("NULL") {
                    col.nullable = Some(true);
                }
                if sysname {
                    col.nullable = col.nullable.or(Some(false));
                }
                actions.push(AlterTableAction::AlterColumn(col));
            }
        } else if self.eat_kw("DROP") {
            if !self.check_kw("PERIOD") {
                // The kind applies until the list names another one.
                let mut column = false;
                loop {
                    if self.eat_kw("COLUMN") {
                        column = true;
                    } else if self.eat_kw("CONSTRAINT") {
                        column = false;
                    }
                    let if_exists = self.parse_if_exists()?;
                    let name = self.parse_new_name()?;
                    actions.push(if column {
                        AlterTableAction::DropColumn { name, if_exists }
                    } else {
                        AlterTableAction::DropConstraint { name, if_exists }
                    });
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            } else if self.eat_kw("PERIOD") {
                self.expect_kw("FOR")?;
                self.expect_kw("SYSTEM_TIME")?;
                actions.push(AlterTableAction::DropPeriod);
            } else {
                return Err(self.unexpected());
            }
        } else if self.eat_kw("REBUILD") {
            let partition = self.parse_partition_choice()?;
            self.skip_with_options()?;
            actions.push(AlterTableAction::Rebuild { partition });
        } else if self.eat_kw("SWITCH") {
            let source = if self.eat_kw("PARTITION") { Some(self.parse_expr()?) } else { None };
            self.expect_kw("TO")?;
            let target = self.parse_object_name()?;
            let target_partition = if self.eat_kw("PARTITION") { Some(self.parse_expr()?) } else { None };
            self.skip_with_options()?;
            actions.push(AlterTableAction::SwitchPartition { source, target, target_partition });
        } else if self.eat_kw("SET") {
            self.expect_tok(&TokenKind::LParen)?;
            if self.eat_kw("SYSTEM_VERSIONING") {
                self.expect_tok(&TokenKind::Eq)?;
                let enabled = self.eat_kw("ON");
                if !enabled {
                    self.expect_kw("OFF")?;
                }
                let mut history_table = None;
                let mut consistency_check = true;
                if self.eat_tok(&TokenKind::LParen) {
                    while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                        if self.eat_kw("HISTORY_TABLE") {
                            self.expect_tok(&TokenKind::Eq)?;
                            history_table = Some(self.parse_object_name()?);
                        } else if self.eat_kw("DATA_CONSISTENCY_CHECK") {
                            self.expect_tok(&TokenKind::Eq)?;
                            consistency_check = self.eat_kw("ON");
                        } else {
                            self.advance();
                        }
                    }
                    self.expect_tok(&TokenKind::RParen)?;
                }
                self.expect_tok(&TokenKind::RParen)?;
                actions.push(AlterTableAction::SetSystemVersioning {
                    enabled,
                    history_table,
                    consistency_check,
                });
            } else if self.eat_kw("LOCK_ESCALATION") {
                self.expect_tok(&TokenKind::Eq)?;
                if !["AUTO", "TABLE", "DISABLE"].into_iter().any(|kind| self.eat_kw(kind)) {
                    let Some(token) = self.peek().filter(|token| token.kind != TokenKind::RParen) else { return Err(self.unexpected()) };
                    return Err(SqlError::new(155, 15, 1, format!("'{}' is not a recognized ALTER TABLE option.", token.lexeme))
                        .with_line(token.span.line));
                }
                self.skip_to_close()?;
            } else if self.eat_kw("FILESTREAM_ON") || self.eat_kw("REMOTE_DATA_ARCHIVE") {
                self.expect_tok(&TokenKind::Eq)?;
                self.skip_to_close()?;
            } else {
                return Err(self.unexpected());
            }
        } else if self.eat_kw("ENABLE") {
            if self.eat_kw("TRIGGER") {
                let triggers = if self.eat_kw("ALL") {
                    None
                } else {
                    let mut list = vec![self.parse_object_name()?];
                    while self.eat_tok(&TokenKind::Comma) {
                        list.push(self.parse_object_name()?);
                    }
                    Some(list)
                };
                return Ok(Stmt::ToggleTrigger {
                    enable: true,
                    altered: true,
                    triggers,
                    scope: TriggerScope::Table(name),
                });
            }
            self.expect_kw("CHANGE_TRACKING")?;
            let mut track_columns_updated = false;
            if self.eat_kw("WITH") {
                self.expect_tok(&TokenKind::LParen)?;
                if self.eat_kw("TRACK_COLUMNS_UPDATED") {
                    self.expect_tok(&TokenKind::Eq)?;
                    track_columns_updated = self.eat_kw("ON");
                    if !track_columns_updated {
                        self.expect_kw("OFF")?;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
            }
            actions.push(AlterTableAction::EnableChangeTracking {
                track_columns_updated,
            });
        } else if self.eat_kw("DISABLE") {
            if self.eat_kw("TRIGGER") {
                let triggers = if self.eat_kw("ALL") {
                    None
                } else {
                    let mut list = vec![self.parse_object_name()?];
                    while self.eat_tok(&TokenKind::Comma) {
                        list.push(self.parse_object_name()?);
                    }
                    Some(list)
                };
                return Ok(Stmt::ToggleTrigger {
                    enable: false,
                    altered: true,
                    triggers,
                    scope: TriggerScope::Table(name),
                });
            }
            self.expect_kw("CHANGE_TRACKING")?;
            actions.push(AlterTableAction::DisableChangeTracking);
        } else {
            return Err(self.unexpected());
        }
        Ok(Stmt::AlterTable(AlterTableStmt { name, actions }))
    }

    // ---- Procedural ----

    pub(super) fn parse_cursor_target(&mut self) -> Result<(String, bool, bool), SqlError> {
        let is_global = self.eat_kw("GLOBAL");
        if let Some(Token {
            kind: TokenKind::Var(v),
            ..
        }) = self.peek().cloned()
        {
            self.advance();
            return Ok((v, false, true));
        }
        let name = self.parse_new_name()?;
        Ok((name, is_global, false))
    }

    /// The options after CURSOR, and whether the cursor is global.
    pub(super) fn parse_cursor_definition(&mut self, insensitive: bool, scroll: bool, default_global: bool) -> Result<(bool, CursorDefinition), SqlError> {
        let mut is_global = default_global;
        if (insensitive || scroll) && !self.check_kw("FOR") {
            self.note(self.pos, SqlError::new(1049, 15, 1,
                "Mixing old and new syntax to specify cursor options is not allowed."));
        }
        let mut kind = insensitive.then_some(CursorKind::Static);
        let (mut scroll, mut forward_only, mut read_only) = (scroll, false, false);
        while !self.is_eof() && !self.check_kw("FOR") {
            let opt = self.parse_identifier()?.to_ascii_uppercase();
            match opt.as_str() {
                "LOCAL" => is_global = false,
                "GLOBAL" => is_global = true,
                "SCROLL" => scroll = true,
                "FORWARD_ONLY" => forward_only = true,
                "READ_ONLY" => read_only = true,
                "FAST_FORWARD" => kind = Some(CursorKind::FastForward),
                "STATIC" => kind = Some(CursorKind::Static),
                "KEYSET" => kind = Some(CursorKind::Keyset),
                "DYNAMIC" => kind = Some(CursorKind::Dynamic),
                _ => {}
            }
        }
        self.expect_kw("FOR")?;
        let query = self.parse_select()?;
        super::select::refuse_document(&query, "CURSOR")?;
        let mut update_of = None;
        if self.eat_kw("FOR") {
            if self.eat_kw("READ") {
                self.expect_kw("ONLY")?;
                read_only = true;
            } else if self.eat_kw("UPDATE") {
                if self.eat_kw("OF") {
                    update_of = Some(self.parse_ident_list()?);
                }
            } else {
                return Err(self.unexpected());
            }
        }
        Ok((is_global, CursorDefinition { kind, scroll, forward_only, read_only, update_of, query }))
    }

    /// `CURRENT OF cursor`, after WHERE.
    pub(super) fn parse_current_of(&mut self) -> Result<Option<Expr>, SqlError> {
        if !(self.check_kw("CURRENT") && self.check_kw_at(1, "OF")) {
            return Ok(None);
        }
        self.pos += 2;
        let (cursor, is_global, is_var) = self.parse_cursor_target()?;
        Ok(Some(Expr::CurrentOf { cursor, is_global, is_var }))
    }

    pub(super) fn parse_declare(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("DECLARE")?;
        if matches!(
            self.peek(),
            Some(Token {
                kind: TokenKind::Ident(_) | TokenKind::BracketIdent(_) | TokenKind::QuotedIdent(_),
                ..
            })
        ) && (self.check_kw_at(1, "CURSOR")
            || self.check_kw_at(1, "INSENSITIVE")
            || self.check_kw_at(1, "SCROLL"))
        {
            let name = self.parse_new_name()?;
            let (mut scroll, mut insensitive) = (false, false);
            while !self.is_eof() && !self.check_kw("CURSOR") {
                let kw = self.parse_identifier()?;
                scroll |= kw.eq_ignore_ascii_case("SCROLL");
                insensitive |= kw.eq_ignore_ascii_case("INSENSITIVE");
            }
            self.expect_kw("CURSOR")?;
            let (is_global, cursor) = self.parse_cursor_definition(insensitive, scroll, true)?;
            return Ok(Stmt::DeclareCursor { name, is_global, cursor: Box::new(cursor) });
        }
        if matches!(self.peek(), Some(Token { kind: TokenKind::Var(_), .. }))
            && (self.check_kw_at(1, "TABLE")
                || (self.check_kw_at(1, "AS") && self.check_kw_at(2, "TABLE")))
        {
            let name = match self.advance() {
                Some(Token {
                    kind: TokenKind::Var(v),
                    ..
                }) => v.clone(),
                _ => unreachable!(),
            };
            self.mark_variable(Role::Table);
            let _ = self.eat_kw("AS");
            self.expect_kw("TABLE")?;
            let start = self.pos;
            let (columns, constraints, _) = self.parse_table_body()?;
            if matches!(self.tokens[self.pos - 2].kind, TokenKind::Comma) {
                self.pos -= 1;
                return Err(self.unexpected());
            }
            let foreign = columns.iter().any(|c| c.references.is_some())
                || constraints.iter().any(|c| matches!(c, TableConstraint::ForeignKey { .. }));
            if foreign && let Some(at) = (start..self.pos).find(|&i| matches!(&self.tokens[i].kind,
                TokenKind::Ident(word) if word.eq_ignore_ascii_case("REFERENCES") || word.eq_ignore_ascii_case("FOREIGN")))
            {
                self.pos = at;
                return Err(self.unexpected());
            }
            return Ok(Stmt::DeclareTable {
                name,
                columns,
                constraints,
            });
        }
        // Without a sign the name can only be that of a cursor.
        if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Ident(_) | TokenKind::BracketIdent(_) | TokenKind::QuotedIdent(_)))
            && let Some(Token { kind: TokenKind::Ident(option), .. }) = self.peek_n(1).cloned()
            && !is_reserved_word(&option)
        {
            self.pos += 1;
            return Err(SqlError::new(155, 15, 2, format!("'{option}' is not a recognized CURSOR option.")).with_line(self.current_line()));
        }
        let mut decls = Vec::new();
        let mut cursor_vars = Vec::new();
        loop {
            let Some(Token { kind: TokenKind::Var(name), .. }) = self.peek() else {
                return Err(self.unexpected());
            };
            let name = name.clone();
            self.advance();
            self.mark_variable(Role::Scalar);
            let declared = self.pos - 1;
            let _ = self.eat_kw("AS");
            if self.eat_kw("CURSOR") {
                self.marks.roles.insert(declared, Role::Other);
                cursor_vars.push(name);
            } else {
                let saved = self.pos;
                let place = self.variable_place(&name);
                let (sql_type, table_type) = match self.type_in(place, Self::parse_sql_type) {
                    Ok(ty) => (ty, None),
                    Err(error) if is_type_size_error(&error) => return Err(error),
                    Err(_) => {
                        self.pos = saved;
                        self.marks.roles.insert(declared, Role::Other);
                        let name = self.parse_object_name()?;
                        if self.skip_type_size() == Some(true) {
                            (SqlType::UserDefined(Box::new(name.display() + "(")), None)
                        } else {
                            (SqlType::NVarChar(None), Some(name))
                        }
                    }
                };
                let init = if self.eat_tok(&TokenKind::Eq) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                decls.push(VarDecl {
                    name,
                    sql_type,
                    init,
                    table_type,
                });
            }
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        if cursor_vars.is_empty() {
            Ok(Stmt::Declare(decls))
        } else if decls.is_empty() && cursor_vars.len() == 1 {
            Ok(Stmt::DeclareCursorVar(cursor_vars.into_iter().next().unwrap()))
        } else {
            let mut stmts: Vec<Stmt> = cursor_vars.into_iter().map(Stmt::DeclareCursorVar).collect();
            if !decls.is_empty() {
                stmts.push(Stmt::Declare(decls));
            }
            Ok(Stmt::BeginEnd(stmts.into()))
        }
    }

    pub(super) fn parse_set(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("SET")?;
        if let Some(Token {
            kind: TokenKind::Var(v),
            ..
        }) = self.peek().cloned()
        {
            self.advance();
            self.mark_variable(Role::Target);
            let target = self.pos - 1;
            if self.eat_tok(&TokenKind::Dot) {
                let m = self.parse_identifier()?;
                if m.eq_ignore_ascii_case("modify") {
                    self.expect_tok(&TokenKind::LParen)?;
                    let dml = self.parse_ident_or_string()?;
                    self.expect_tok(&TokenKind::RParen)?;
                    self.resolve_target(target, 1);
                    return Ok(Stmt::XmlModifyVar { var: v, dml });
                }
                let current = Expr::Var(v.clone());
                let value = if self.check_tok(&TokenKind::LParen) {
                    self.parse_paren_expr_list()?;
                    None
                } else {
                    let op = self.parse_assign_op()?;
                    let value = self.parse_expr()?;
                    let member = Expr::MethodCall { call: false, target: Box::new(current.clone()), method: m.clone(), args: Vec::new() };
                    Some(Self::assigned_value(op, member, value))
                };
                self.resolve_target(target, 1);
                return Ok(Stmt::SetVar { name: v, value: Self::changed_value(current, m, value) });
            }
            let op = self.parse_assign_op()?;
            if op.is_none() && self.eat_kw("CURSOR") {
                let (_, cursor) = self.parse_cursor_definition(false, false, false)?;
                self.resolve_target(target, 3);
                return Ok(Stmt::SetCursorVar { var: v, cursor: Box::new(cursor) });
            }
            let value = self.parse_expr()?;
            self.resolve_target(target, 1);
            let value = Self::assigned_value(op, Expr::Var(v.clone()), value);
            return Ok(Stmt::SetVar { name: v, value });
        }

        // Session options: SET NOCOUNT ON, SET TRANSACTION ISOLATION LEVEL ..., etc.
        let option = self.parse_identifier()?;
        if option.eq_ignore_ascii_case("IDENTITY_INSERT") {
            let tbl = self.parse_object_name()?;
            let val = self.parse_identifier()?;
            return Ok(Stmt::SetOption(SetOptionStmt {
                option: "IDENTITY_INSERT".into(),
                value: val,
                value_expr: None,
                target_table: Some(tbl),
            }));
        }
        if option.eq_ignore_ascii_case("STATISTICS") {
            let mut kinds = vec![self.parse_identifier()?.to_ascii_uppercase()];
            while self.eat_tok(&TokenKind::Comma) {
                kinds.push(self.parse_identifier()?.to_ascii_uppercase());
            }
            let val = self.parse_identifier()?;
            if kinds.len() == 1 {
                return Ok(Stmt::SetOption(SetOptionStmt {
                    option: format!("STATISTICS {}", kinds[0]),
                    value: val,
                    value_expr: None,
                    target_table: None,
                }));
            }
            let stmts = kinds
                .into_iter()
                .map(|k| {
                    Stmt::SetOption(SetOptionStmt {
                        option: format!("STATISTICS {k}"),
                        value: val.clone(),
                        value_expr: None,
                        target_table: None,
                    })
                })
                .collect();
            return Ok(Stmt::BeginEnd(stmts));
        }
        if option.eq_ignore_ascii_case("OFFSETS") {
            let _first = self.parse_identifier()?;
            while self.eat_tok(&TokenKind::Comma) {
                let _ = self.parse_identifier()?;
            }
            let val = self.parse_identifier()?;
            return Ok(Stmt::SetOption(SetOptionStmt {
                option: "OFFSETS".into(),
                value: val,
                value_expr: None,
                target_table: None,
            }));
        }
        if option.eq_ignore_ascii_case("TRANSACTION") || option.eq_ignore_ascii_case("TRAN") {
            self.expect_kw("ISOLATION")?;
            self.expect_kw("LEVEL")?;
            let mut parts = Vec::new();
            while !self.is_stmt_end() {
                parts.push(self.parse_identifier()?);
            }
            return Ok(Stmt::SetOption(SetOptionStmt {
                option: "TRANSACTION ISOLATION LEVEL".into(),
                value: parts.join(" "),
                value_expr: None,
                target_table: None,
            }));
        }
        if option.eq_ignore_ascii_case("LOCK_TIMEOUT")
            || option.eq_ignore_ascii_case("ROWCOUNT")
            || option.eq_ignore_ascii_case("DATEFIRST")
            || option.eq_ignore_ascii_case("CONTEXT_INFO")
            || option.eq_ignore_ascii_case("TEXTSIZE")
            || option.eq_ignore_ascii_case("DEADLOCK_PRIORITY")
        {
            let expr = self.parse_expr()?;
            let value = match &expr {
                Expr::Int(n) => n.clone(),
                Expr::Ident(s) => s.clone(),
                Expr::Unary {
                    op: UnaryOp::Minus,
                    expr: inner,
                } => match inner.as_ref() {
                    Expr::Int(n) => format!("-{n}"),
                    _ => String::new(),
                },
                Expr::Var(v) => format!("@{v}"),
                Expr::String { value, .. } => value.clone(),
                _ => String::new(),
            };
            let digits = value.trim_start_matches('-');
            let number = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
            if number && value.parse::<i32>().is_err() {
                return Err(match option.to_ascii_uppercase().as_str() {
                    "LOCK_TIMEOUT" => SqlError::new(102, 15, 3, "Incorrect syntax near 'LOCK_TIMEOUT'."),
                    "DATEFIRST" => SqlError::new(2743, 16, 3, "SET DATEFIRST option requires integer parameter."),
                    _ => SqlError::new(1080, 15, 1, format!("The integer value {value} is out of range.")),
                }.with_line(self.current_line()));
            }
            return Ok(Stmt::SetOption(SetOptionStmt {
                option,
                value,
                value_expr: Some(expr),
                target_table: None,
            }));
        }

        // Support comma-separated SET options, e.g. SET ANSI_NULLS, QUOTED_IDENTIFIER ON
        let mut options = vec![option];
        while self.eat_tok(&TokenKind::Comma) {
            options.push(self.parse_identifier()?);
        }

        let value = match self.peek() {
            Some(Token {
                kind: TokenKind::IntLit(n),
                ..
            }) => {
                let n = n.clone();
                self.advance();
                n
            }
            Some(Token {
                kind: TokenKind::StringLit { value, .. },
                ..
            }) => {
                let v = value.clone();
                self.advance();
                v
            }
            Some(Token {
                kind: TokenKind::Ident(_),
                ..
            }) => self.parse_identifier()?,
            Some(Token {
                kind: TokenKind::Var(v),
                ..
            }) => {
                let v = format!("@{v}");
                self.advance();
                v
            }
            _ => String::new(),
        };

        if options.iter().any(|o| o.eq_ignore_ascii_case("PARSEONLY")) {
            if self.module.is_some() {
                return Err(SqlError::new(1059, 15, 1, "Cannot set or reset the 'parseonly' option within a procedure or function."));
            }
            self.parse_only = Some(value.eq_ignore_ascii_case("ON"));
            options.retain(|o| !o.eq_ignore_ascii_case("PARSEONLY"));
            if options.is_empty() {
                return Ok(Stmt::NoOp);
            }
        }

        if options.len() == 1 {
            Ok(Stmt::SetOption(SetOptionStmt {
                option: options.into_iter().next().unwrap(),
                value,
                value_expr: None,
                target_table: None,
            }))
        } else {
            Ok(Stmt::BeginEnd(
                options
                    .into_iter()
                    .map(|opt| {
                        Stmt::SetOption(SetOptionStmt {
                            option: opt,
                            value: value.clone(),
                            value_expr: None,
                            target_table: None,
                        })
                    })
                    .collect(),
            ))
        }
    }

    pub(super) fn parse_dbcc_string_or_obj(&mut self) -> Result<ObjectName, SqlError> {
        if let Some(Token {
            kind: TokenKind::StringLit { value, .. },
            ..
        }) = self.peek().cloned()
        {
            self.advance();
            let parts: Vec<String> = value
                .split('.')
                .map(|p| {
                    let t = p.trim();
                    if t.starts_with('[') && t.ends_with(']') && t.len() >= 2 {
                        t[1..t.len() - 1].to_string()
                    } else {
                        t.to_string()
                    }
                })
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                return Err(self.syntax_err("Invalid object name in DBCC statement."));
            }
            Ok(ObjectName { parts })
        } else if let Some(Token {
            kind: TokenKind::Var(v),
            ..
        }) = self.peek().cloned()
        {
            self.advance();
            Ok(ObjectName {
                parts: vec![format!("@{v}")],
            })
        } else {
            self.parse_object_name()
        }
    }

    pub(super) fn parse_dbcc(&mut self) -> Result<Stmt, SqlError> {
        let cmd = self.parse_identifier()?.to_ascii_uppercase();
        match cmd.as_str() {
            "CHECKIDENT" => {
                self.expect_tok(&TokenKind::LParen)?;
                let table = self.parse_dbcc_string_or_obj()?;
                let mut noreseed = false;
                let mut reseed = None;
                if self.eat_tok(&TokenKind::Comma) {
                    if self.eat_kw("NORESEED") {
                        noreseed = true;
                    } else {
                        self.expect_kw("RESEED")?;
                        if self.eat_tok(&TokenKind::Comma) {
                            reseed = Some(match self.peek().map(|t| t.kind.clone()) {
                                Some(TokenKind::Var(name)) => {
                                    self.advance();
                                    Expr::Var(name)
                                }
                                _ => Expr::Int(self.parse_i64_lit()?.to_string()),
                            });
                        }
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                let option = if self.eat_kw("WITH") { self.parse_identifier()? } else { String::new() };
                Ok(Stmt::DbccCheckIdent {
                    table,
                    reseed,
                    noreseed,
                    no_infomsgs: option.eq_ignore_ascii_case("NO_INFOMSGS"),
                    last_value: option.eq_ignore_ascii_case("PQL_LAST_VALUE"),
                })
            }
            "FREEPROCCACHE" => {
                if self.eat_tok(&TokenKind::LParen) {
                    while !self.eat_tok(&TokenKind::RParen) && self.peek().is_some() {
                        self.advance();
                    }
                }
                let mut no_infomsgs = false;
                if self.eat_kw("WITH") {
                    no_infomsgs = self.parse_identifier()?.eq_ignore_ascii_case("NO_INFOMSGS");
                }
                Ok(Stmt::Dbcc(DbccStmt::FreeProcCache { no_infomsgs }))
            }
            "DROPCLEANBUFFERS" => {
                let mut no_infomsgs = false;
                if self.eat_kw("WITH") {
                    no_infomsgs = self.parse_identifier()?.eq_ignore_ascii_case("NO_INFOMSGS");
                }
                Ok(Stmt::Dbcc(DbccStmt::DropCleanBuffers { no_infomsgs }))
            }
            "USEROPTIONS" => {
                let no_infomsgs = self.eat_kw("WITH");
                if no_infomsgs {
                    self.expect_kw("NO_INFOMSGS")?;
                }
                Ok(Stmt::Dbcc(DbccStmt::UserOptions { no_infomsgs }))
            }
            "SHOW_STATISTICS" => {
                self.expect_tok(&TokenKind::LParen)?;
                let table = self.parse_dbcc_string_or_obj()?;
                self.expect_tok(&TokenKind::Comma)?;
                let target = match self.peek().cloned() {
                    Some(Token {
                        kind: TokenKind::StringLit { value, .. },
                        ..
                    }) => {
                        self.advance();
                        value
                    }
                    _ => self.parse_identifier()?,
                };
                self.expect_tok(&TokenKind::RParen)?;
                let mut option = None;
                if self.eat_kw("WITH") {
                    option = Some(self.parse_identifier()?.to_ascii_uppercase());
                }
                Ok(Stmt::Dbcc(DbccStmt::ShowStatistics {
                    table,
                    target,
                    option,
                }))
            }
            "OPENTRAN" => {
                let mut database = None;
                if self.eat_tok(&TokenKind::LParen) {
                    if !self.check_tok(&TokenKind::RParen) {
                        database = Some(match self.peek().cloned() {
                            Some(Token {
                                kind: TokenKind::StringLit { value, .. },
                                ..
                            }) => {
                                self.advance();
                                value
                            }
                            _ => self.parse_identifier()?,
                        });
                    }
                    self.expect_tok(&TokenKind::RParen)?;
                }
                let mut table_results = false;
                let mut no_infomsgs = false;
                if self.eat_kw("WITH") {
                    loop {
                        let w = self.parse_identifier()?;
                        if w.eq_ignore_ascii_case("TABLERESULTS") {
                            table_results = true;
                        } else if w.eq_ignore_ascii_case("NO_INFOMSGS") {
                            no_infomsgs = true;
                        }
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
                Ok(Stmt::Dbcc(DbccStmt::OpenTran {
                    database,
                    table_results,
                    no_infomsgs,
                }))
            }
            "INPUTBUFFER" => {
                self.expect_tok(&TokenKind::LParen)?;
                let spid = self.parse_i64_lit()?;
                self.expect_tok(&TokenKind::RParen)?;
                if self.eat_kw("WITH") {
                    let _ = self.parse_identifier()?;
                }
                Ok(Stmt::Dbcc(DbccStmt::InputBuffer { spid }))
            }
            "SHRINKDATABASE" => {
                self.expect_tok(&TokenKind::LParen)?;
                let database = match self.peek().cloned() {
                    Some(Token {
                        kind: TokenKind::StringLit { value, .. },
                        ..
                    }) => {
                        self.advance();
                        value
                    }
                    _ => self.parse_identifier()?,
                };
                let target_percent = if self.eat_tok(&TokenKind::Comma) {
                    Some(self.parse_i64_lit()?)
                } else {
                    None
                };
                if self.eat_tok(&TokenKind::Comma) {
                    let _ = self.parse_identifier()?;
                }
                self.expect_tok(&TokenKind::RParen)?;
                Ok(Stmt::Dbcc(DbccStmt::ShrinkDatabase {
                    database,
                    target_percent,
                }))
            }
            "SHRINKFILE" => {
                self.expect_tok(&TokenKind::LParen)?;
                let file = match self.peek().cloned() {
                    Some(Token {
                        kind: TokenKind::StringLit { value, .. },
                        ..
                    }) => {
                        self.advance();
                        value
                    }
                    Some(Token {
                        kind: TokenKind::IntLit(n),
                        ..
                    }) => {
                        self.advance();
                        n
                    }
                    _ => self.parse_identifier()?,
                };
                let target_size = if self.eat_tok(&TokenKind::Comma) {
                    Some(self.parse_i64_lit()?)
                } else {
                    None
                };
                if self.eat_tok(&TokenKind::Comma) {
                    let _ = self.parse_identifier()?;
                }
                self.expect_tok(&TokenKind::RParen)?;
                Ok(Stmt::Dbcc(DbccStmt::ShrinkFile { file, target_size }))
            }
            "CHECKDB" | "CHECKTABLE" | "CHECKCONSTRAINTS" | "CHECKFILEGROUP" | "TRACEON"
            | "TRACEOFF" | "TRACESTATUS" | "SQLPERF" | "DBREINDEX" | "UPDATEUSAGE"
            | "FREESESSIONCACHE" | "FREESYSTEMCACHE" | "CLEANTABLE" | "HELP" | "INDEXDEFRAG"
            | "PROCCACHE" | "SHOWCONTIG" | "SHRINKLOG" | "OUTPUTBUFFER" | "CLONEDATABASE" => {
                if self.eat_tok(&TokenKind::LParen) {
                    let mut depth = 1usize;
                    while depth > 0 && self.peek().is_some() {
                        if self.eat_tok(&TokenKind::LParen) {
                            depth += 1;
                        } else if self.eat_tok(&TokenKind::RParen) {
                            depth -= 1;
                        } else {
                            self.advance();
                        }
                    }
                }
                if self.eat_kw("WITH") {
                    loop {
                        let _ = self.parse_identifier()?;
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
                Ok(Stmt::NoOp)
            }
            _ => Err(self.syntax_err(format!("Unsupported DBCC command: DBCC {cmd}"))),
        }
    }

    pub(super) fn parse_if(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("IF")?;
        let condition = self.parse_condition()?;
        let then_branch = self.parse_branch()?;
        self.skip_semicolons();
        let else_branch = if self.eat_kw("ELSE") {
            Some(self.parse_branch()?)
        } else {
            None
        };
        Ok(Stmt::If {
            condition,
            then_branch,
            else_branch,
        })
    }

    pub(super) fn parse_while(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("WHILE")?;
        let condition = self.parse_condition()?;
        self.body.loops += 1;
        // BREAK is still in the loop after an error in its body.
        let body = self.parse_branch()?;
        self.body.loops -= 1;
        Ok(Stmt::While { condition, body })
    }

    fn parse_transaction_name(&mut self) -> Result<TransactionName, SqlError> {
        if let Some(Token { kind: TokenKind::Var(v), .. }) = self.peek().cloned() {
            self.advance();
            return Ok(TransactionName::Variable(v));
        }
        let name = self.parse_identifier()?;
        if name.encode_utf16().count() > 32 {
            return Err(SqlError::new(103, 15, 2, format!(
                "The identifier that starts with '{name}' is too long. Maximum length is 32."
            )));
        }
        Ok(TransactionName::Identifier(name))
    }

    pub(super) fn parse_begin(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("BEGIN")?;
        if self.check_kw("DISTRIBUTED") && (self.check_kw_at(1, "TRAN") || self.check_kw_at(1, "TRANSACTION")) {
            self.advance();
        }
        if self.eat_kw("TRAN") || self.eat_kw("TRANSACTION") {
            let name = if !self.is_stmt_end() && !self.check_kw("WITH") {
                Some(self.parse_transaction_name()?)
            } else {
                None
            };
            if self.eat_kw("WITH") {
                if matches!(self.peek(), Some(Token { kind: TokenKind::Ident(word), .. }) if !is_reserved_word(word)) && !self.eat_kw("MARK") {
                    self.pos += 1;
                    return Err(self.unexpected());
                }
                if let Some(Token {
                    kind: TokenKind::StringLit { .. },
                    ..
                }) = self.peek()
                {
                    self.advance();
                }
            }
            return Ok(Stmt::BeginTran { name });
        }
        if self.eat_kw("DIALOG") {
            let _ = self.eat_kw("CONVERSATION");
            let handle_var = match self.advance() {
                Some(Token {
                    kind: TokenKind::Var(v),
                    ..
                }) => v.clone(),
                _ => return Err(self.unexpected()),
            };
            self.expect_kw("FROM")?;
            self.expect_kw("SERVICE")?;
            let from_service = self.parse_ident_or_string()?;
            self.expect_kw("TO")?;
            self.expect_kw("SERVICE")?;
            let to_service = self.parse_expr()?;
            if self.eat_tok(&TokenKind::Comma) {
                let _broker_inst = self.parse_expr()?;
            }
            let contract = if self.eat_kw("ON") {
                self.expect_kw("CONTRACT")?;
                Some(self.parse_ident_or_string()?)
            } else {
                None
            };
            if self.eat_kw("WITH") {
                while !self.is_stmt_end() {
                    if self.eat_tok(&TokenKind::Semicolon) {
                        break;
                    }
                    self.advance();
                }
            }
            return Ok(Stmt::BeginDialog {
                handle_var,
                from_service,
                to_service,
                contract,
            });
        }
        if self.eat_kw("TRY") {
            if self.check_kw("END") {
                return Err(self.stray_word());
            }
            let try_body = self.parse_scope()?;
            self.expect_kw("END")?;
            self.expect_kw("TRY")?;
            self.expect_kw("BEGIN")?;
            self.expect_kw("CATCH")?;
            let catch_body = self.parse_scope()?;
            self.expect_kw("END")?;
            self.expect_kw("CATCH")?;
            return Ok(Stmt::TryCatch {
                try_body,
                catch_body,
            });
        }
        if self.check_kw("END") {
            let end = &self.tokens[self.pos];
            return Err(SqlError::syntax(format!("Incorrect syntax near '{}'.", end.lexeme), end.span.line));
        }
        let body = self.parse_stmt_list(true)?;
        self.expect_kw("END")?;
        Ok(Stmt::BeginEnd(body))
    }

    pub(super) fn parse_commit(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("COMMIT")?;
        let had_tran = self.eat_kw("TRAN") || self.eat_kw("TRANSACTION");
        if !had_tran && self.eat_kw("WORK") {
            return Ok(Stmt::CommitTran { name: None });
        }
        let name = if !self.is_stmt_end() && !self.check_kw("WITH") {
            Some(self.parse_transaction_name()?)
        } else {
            None
        };
        if self.eat_kw("WITH") && self.eat_tok(&TokenKind::LParen) {
            let mut depth = 1usize;
            while depth > 0 && self.peek().is_some() {
                if self.eat_tok(&TokenKind::LParen) {
                    depth += 1;
                } else if self.eat_tok(&TokenKind::RParen) {
                    depth -= 1;
                } else {
                    self.advance();
                }
            }
        }
        Ok(Stmt::CommitTran { name })
    }

    pub(super) fn parse_rollback(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("ROLLBACK")?;
        let had_tran = self.eat_kw("TRAN") || self.eat_kw("TRANSACTION");
        if !had_tran && self.eat_kw("WORK") {
            return Ok(Stmt::RollbackTran { name: None });
        }
        let name = if !self.is_stmt_end() {
            Some(self.parse_transaction_name()?)
        } else {
            None
        };
        Ok(Stmt::RollbackTran { name })
    }

    pub(super) fn parse_save_tran(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("SAVE")?;
        let _ = self.eat_kw("TRAN") || self.eat_kw("TRANSACTION");
        let name = self.parse_transaction_name()?;
        Ok(Stmt::SaveTran { name })
    }

    pub(super) fn eat_not_for_replication(&mut self) -> bool {
        if self.check_kw("NOT")
            && self.check_kw_at(1, "FOR")
            && self.check_kw_at(2, "REPLICATION")
        {
            self.advance();
            self.advance();
            self.advance();
            true
        } else {
            false
        }
    }

    /// `EXEC(...)` only takes strings and variables, joined with a plus.
    fn parse_dynamic_text(&mut self) -> Result<Expr, SqlError> {
        let mut text: Option<Expr> = None;
        loop {
            if !matches!(self.peek(), Some(Token { kind: TokenKind::Var(_) | TokenKind::SysVar(_) | TokenKind::StringLit { .. }, .. })) {
                return Err(self.unexpected());
            }
            let term = self.parse_primary()?;
            text = Some(match text {
                Some(left) => Expr::BinaryOp { op: BinaryOp::Add, left: Box::new(left), right: Box::new(term) },
                None => term,
            });
            if !self.eat_tok(&TokenKind::Plus) {
                return text.ok_or_else(|| self.unexpected());
            }
        }
    }

    pub(super) fn parse_exec(&mut self) -> Result<ExecStmt, SqlError> {
        self.advance(); // EXEC / EXECUTE
        if self.eat_tok(&TokenKind::LParen) {
            let mut args = Vec::new();
            let sql_expr = self.parse_dynamic_text()?;
            args.push(ExecArg {
                name: None,
                value: sql_expr,
                is_output: false,
            });
            while self.eat_tok(&TokenKind::Comma) {
                let val = self.parse_expr()?;
                let is_output = self.eat_kw("OUTPUT") || self.eat_kw("OUT");
                args.push(ExecArg {
                    name: None,
                    value: val,
                    is_output,
                });
            }
            self.expect_tok(&TokenKind::RParen)?;
            let as_user = if self.eat_kw("AS") {
                if !self.eat_kw("LOGIN") {
                    self.expect_kw("USER")?;
                }
                self.expect_tok(&TokenKind::Eq)?;
                if matches!(self.peek(), Some(Token { kind: TokenKind::Var(_), .. })) {
                    return Err(self.unexpected());
                }
                Some(self.parse_ident_or_string()?)
            } else {
                None
            };
            let at_server = if self.eat_kw("AT") {
                Some(self.parse_identifier()?)
            } else {
                None
            };
            self.refuse_execute_option(&["RESULT"])?;
            let result_sets = self.parse_optional_result_sets()?;
            return Ok(ExecStmt {
                dynamic: true,
                name_variable: None,
                proc_name: ObjectName::single("sp_executesql"),
                return_var: None,
                args,
                result_sets,
                at_server,
                as_user,
            });
        }
        self.parse_exec_body(false)
    }

    pub(super) fn parse_exec_body(&mut self, implicit: bool) -> Result<ExecStmt, SqlError> {
        let mut return_var = None;
        if let Some(Token {
            kind: TokenKind::Var(v),
            ..
        }) = self.peek().cloned()
            && matches!(self.peek_n(1), Some(Token { kind: TokenKind::Eq, .. }))
        {
            self.advance();
            self.advance();
            return_var = Some(v);
        }

        let name_variable = match self.peek() {
            Some(Token { kind: TokenKind::Var(name), .. }) if !implicit => Some(name.clone()),
            _ => None,
        };
        let proc_name = if let Some(name) = &name_variable {
            self.advance();
            ObjectName::single(format!("@{name}"))
        } else {
            self.parse_object_name()?
        };
        if implicit
            && matches!(
                self.peek().map(|t| &t.kind),
                Some(TokenKind::Eq | TokenKind::LParen | TokenKind::Star)
            )
        {
            self.eat_tok(&TokenKind::LParen);
            return Err(self.unexpected());
        }
        let mut args = Vec::new();
        if !(self.is_stmt_end() || self.check_kw("WITH")) {
            loop {
                let name = if let Some(Token {
                    kind: TokenKind::Var(v),
                    ..
                }) = self.peek().cloned()
                    && matches!(self.peek_n(1), Some(Token { kind: TokenKind::Eq, .. }))
                {
                    self.advance();
                    self.mark_variable(Role::Name);
                    self.advance();
                    Some(v)
                } else {
                    None
                };
                let value = self.parse_exec_value()?;
                let is_output = self.eat_kw("OUTPUT") || self.eat_kw("OUT");
                if is_output && !matches!(value, Expr::Var(_)) {
                    return Err(SqlError::new(179, 15, 1,
                        "Cannot use the OUTPUT option when passing a constant to a stored procedure."));
                }
                if name.is_none() && args.iter().any(|arg: &ExecArg| arg.name.is_some()) {
                    return Err(pockettsql_types::message::unnamed_argument(args.len() + 1));
                }
                args.push(ExecArg {
                    name,
                    value,
                    is_output,
                });
                if !self.eat_tok(&TokenKind::Comma) {
                    self.end_exec_arguments()?;
                    break;
                }
            }
        }
        let result_sets = self.parse_execute_options()?;

        Ok(ExecStmt {
            dynamic: false,
            name_variable,
            proc_name,
            return_var,
            args,
            result_sets,
            at_server: None,
            as_user: None,
        })
    }

    /// An argument of EXECUTE is a constant, a variable or a name. It is not an
    /// expression, and a name without quotes is a text.
    fn parse_exec_value(&mut self) -> Result<Expr, SqlError> {
        let text = |value: String| Expr::String { value, is_unicode: false };
        match self.peek().map(|t| t.kind.clone()) {
            Some(TokenKind::Minus) => {
                self.advance();
                if !matches!(self.peek().map(|t| &t.kind), Some(TokenKind::IntLit(_) | TokenKind::FloatLit(_) | TokenKind::MoneyLit(_))) {
                    return Err(self.unexpected());
                }
                Ok(Expr::Unary { op: UnaryOp::Minus, expr: Box::new(self.parse_primary_atom()?) })
            }
            Some(TokenKind::LParen) => {
                self.advance();
                Err(self.unexpected())
            }
            Some(TokenKind::QuotedIdent(name) | TokenKind::BracketIdent(name)) => {
                self.advance();
                Ok(text(name))
            }
            Some(TokenKind::Ident(word)) => {
                if self.eat_kw("DEFAULT") {
                    return Ok(Expr::Default);
                }
                if self.eat_kw("NULL") {
                    return Ok(Expr::Null);
                }
                if is_reserved_word(&word) {
                    return Err(self.unexpected());
                }
                self.advance();
                Ok(text(word))
            }
            Some(TokenKind::IntLit(_) | TokenKind::FloatLit(_) | TokenKind::MoneyLit(_) | TokenKind::HexLit(_)
                | TokenKind::StringLit { .. } | TokenKind::Var(_) | TokenKind::SysVar(_) | TokenKind::LBrace) => self.parse_primary_atom(),
            _ => Err(self.unexpected()),
        }
    }

    /// What follows the last argument has to begin another statement.
    fn end_exec_arguments(&mut self) -> Result<(), SqlError> {
        match self.peek().map(|t| &t.kind) {
            Some(TokenKind::LParen) if !self.check_kw_at(1, "SELECT") && !self.check_kw_at(1, "WITH") && !self.check_tok_at(1, &TokenKind::LParen) => {
                self.advance();
                Err(self.unexpected())
            }
            None | Some(TokenKind::Semicolon | TokenKind::LParen | TokenKind::RParen | TokenKind::RBrace | TokenKind::Ident(_)) => Ok(()),
            _ => Err(self.unexpected()),
        }
    }

    /// `WITH word` that begins no CTE is an unknown option of EXECUTE.
    fn refuse_execute_option(&mut self, known: &[&str]) -> Result<(), SqlError> {
        if self.check_kw("WITH")
            && matches!(self.peek_n(1), Some(Token { kind: TokenKind::Ident(_), .. }))
            && !known.iter().any(|option| self.check_kw_at(1, option))
            && !self.check_kw_at(2, "AS")
            && !self.check_tok_at(2, &TokenKind::LParen)
            && !self.check_tok_at(2, &TokenKind::Comma)
        {
            self.advance();
            return Err(self.unexpected());
        }
        Ok(())
    }

    /// `WITH RECOMPILE` and `RESULT SETS`, each once and in any order.
    fn parse_execute_options(&mut self) -> Result<Option<ResultSetsSpec>, SqlError> {
        self.refuse_execute_option(&["RECOMPILE", "RESULT"])?;
        // It can also begin the next statement.
        if !(self.check_kw("WITH") && ["RECOMPILE", "RESULT"].iter().any(|option| self.check_kw_at(1, option))) {
            return Ok(None);
        }
        self.advance();
        let mut recompile = false;
        let mut result_sets = None;
        loop {
            if !recompile && self.eat_kw("RECOMPILE") {
                recompile = true;
            } else if result_sets.is_none() && self.check_kw("RESULT") {
                result_sets = Some(self.parse_result_sets()?);
            } else {
                return Err(self.unexpected());
            }
            if !self.eat_tok(&TokenKind::Comma) {
                return Ok(result_sets);
            }
        }
    }

    pub(super) fn parse_optional_result_sets(&mut self) -> Result<Option<ResultSetsSpec>, SqlError> {
        if !(self.check_kw("WITH") && self.check_kw_at(1, "RESULT")) {
            return Ok(None);
        }
        self.advance(); // WITH
        self.parse_result_sets().map(Some)
    }

    fn parse_result_sets(&mut self) -> Result<ResultSetsSpec, SqlError> {
        self.expect_kw("RESULT")?;
        self.expect_kw("SETS")?;
        if self.eat_kw("NONE") {
            return Ok(ResultSetsSpec::None);
        }
        if self.eat_kw("UNDEFINED") {
            return Ok(ResultSetsSpec::Undefined);
        }
        self.expect_tok(&TokenKind::LParen)?;
        let mut defs = Vec::new();
        if !self.check_tok(&TokenKind::RParen) {
            loop {
                self.expect_tok(&TokenKind::LParen)?;
                let mut cols = Vec::new();
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    let col_name = self.parse_identifier()?;
                    let col_ty = self.parse_sql_type_or_alias()?;
                    let nullable = if self.eat_kw("NOT") {
                        self.expect_kw("NULL")?;
                        false
                    } else {
                        let _ = self.eat_kw("NULL");
                        true
                    };
                    let _ = self.eat_kw("COLLATE") && {
                        let _ = self.parse_identifier()?;
                        true
                    };
                    cols.push((col_name, col_ty, nullable));
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                defs.push(cols);
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect_tok(&TokenKind::RParen)?;
        Ok(ResultSetsSpec::Definitions(defs))
    }

    // ---- Expressions (Pratt parser) ----


    pub(super) fn parse_ident_or_string(&mut self) -> Result<String, SqlError> {
        if let Some(Token {
            kind: TokenKind::StringLit { value, .. },
            ..
        }) = self.peek().cloned()
        {
            let value = self.with_xml_namespaces(value);
            self.advance();
            return Ok(value);
        }
        self.parse_identifier()
    }

    /// The text of a query on XML declares the namespaces of the statement.
    pub(super) fn with_xml_namespaces(&self, text: String) -> String {
        let before = |back: usize| self.pos.checked_sub(back).and_then(|at| self.tokens.get(at)).map(|t| &t.kind);
        let query = !self.xml_namespaces.is_empty()
            && matches!(before(1), Some(TokenKind::LParen))
            && matches!(before(2), Some(TokenKind::Ident(name)) if ["value", "query", "exist", "nodes", "modify"].iter().any(|m| name.eq_ignore_ascii_case(m)))
            && matches!(before(3), Some(TokenKind::Dot));
        if !query {
            return text;
        }
        let mut out = String::new();
        for (prefix, uri) in &self.xml_namespaces {
            let uri = uri.replace('&', "&amp;").replace('"', "\"\"");
            match prefix {
                Some(prefix) => out.push_str(&format!("declare namespace {prefix}=\"{uri}\";")),
                None => out.push_str(&format!("declare default element namespace \"{uri}\";")),
            }
        }
        out + &text
    }

    pub(super) fn parse_receive(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("RECEIVE")?;
        let top = self.parse_top_clause()?.map(|t| *t.expr);
        let mut items = Vec::new();
        if !self.check_kw("FROM") {
            loop {
                items.push(self.parse_select_item()?);
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect_kw("FROM")?;
        let queue = self.parse_object_name()?;
        let into_table = if self.eat_kw("INTO") {
            Some(self.parse_object_name_or_var()?.display())
        } else {
            None
        };
        if self.eat_kw("WHERE") {
            let _ = self.parse_expr()?;
        }
        Ok(Stmt::ReceiveFromQueue {
            top,
            items,
            queue,
            into_table,
            timeout_ms: None,
        })
    }

    pub(super) fn parse_permission_stmt(&mut self) -> Result<Stmt, SqlError> {
        let kind = if self.eat_kw("GRANT") {
            PermKind::Grant
        } else if self.eat_kw("DENY") {
            PermKind::Deny
        } else {
            self.expect_kw("REVOKE")?;
            PermKind::Revoke
        };
        let mut permissions = Vec::new();
        loop {
            let mut words = Vec::new();
            let first = self.parse_identifier()?;
            words.push(first.to_ascii_uppercase());
            while !self.is_stmt_end()
                && !self.check_tok(&TokenKind::Comma)
                && !self.check_kw("ON")
                && !self.check_kw("TO")
                && !self.check_kw("FROM")
                && !self.check_kw("AS")
                && !self.check_kw("WITH")
                && !self.check_kw("CASCADE")
            {
                if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Ident(_))) {
                    words.push(self.parse_identifier()?.to_ascii_uppercase());
                } else {
                    break;
                }
            }
            let mut columns = Vec::new();
            if self.eat_tok(&TokenKind::LParen) {
                columns = self.parse_ident_list()?;
                self.expect_tok(&TokenKind::RParen)?;
            }
            permissions.push((words.join(" "), columns));
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        let mut class = SecurableClass::Object;
        let target = if self.eat_kw("ON") {
            if let Some(Token { kind: TokenKind::Ident(word), .. }) = self.peek()
                && matches!(self.peek_n(1), Some(Token { kind: TokenKind::ColonColon | TokenKind::Colon, .. }))
            {
                class = match word.to_ascii_uppercase().as_str() {
                    "OBJECT" => SecurableClass::Object,
                    "SCHEMA" => SecurableClass::Schema,
                    "DATABASE" => SecurableClass::Database,
                    "TYPE" => SecurableClass::Type,
                    "USER" => SecurableClass::User,
                    "ROLE" => SecurableClass::Role,
                    "LOGIN" | "SERVER" => SecurableClass::Other,
                    _ => return Err(self.unexpected()),
                };
                self.advance();
                if !self.eat_tok(&TokenKind::ColonColon) {
                    self.advance();
                    let _ = self.eat_tok(&TokenKind::Colon);
                }
            }
            let object = self.parse_object_name()?;
            if class == SecurableClass::Object && self.eat_tok(&TokenKind::LParen) {
                let columns = self.parse_ident_list()?;
                self.expect_tok(&TokenKind::RParen)?;
                if permissions.iter().any(|(_, own)| !own.is_empty()) {
                    return Err(SqlError::new(1019, 15, 1, "Invalid column list after object name in GRANT/REVOKE statement."));
                }
                permissions.iter_mut().for_each(|(_, own)| own.clone_from(&columns));
            }
            Some(object)
        } else {
            class = SecurableClass::Database;
            None
        };
        let whole = |name: &str| !matches!(name, "SELECT" | "UPDATE" | "REFERENCES" | "UNMASK" | "ALL" | "ALL PRIVILEGES");
        if permissions.iter().any(|(name, columns)| !columns.is_empty() && (target.is_none() || class != SecurableClass::Object || whole(name))) {
            return Err(SqlError::new(1020, 15, 1,
                "Sub-entity lists (such as column or security expressions) cannot be specified for entity-level permissions."));
        }
        if kind == PermKind::Revoke {
            let _ = self.eat_kw("FROM") || self.eat_kw("TO");
        } else {
            self.expect_kw("TO")?;
        }
        let mut principals = vec![self.parse_identifier()?];
        while self.eat_tok(&TokenKind::Comma) {
            principals.push(self.parse_identifier()?);
        }
        loop {
            if self.eat_kw("WITH") {
                if self.eat_kw("GRANT") {
                    let _ = self.eat_kw("OPTION");
                }
            } else if self.eat_kw("CASCADE") {
                // accepted
            } else if self.eat_kw("AS") {
                let _ = self.parse_identifier()?;
            } else {
                break;
            }
        }
        Ok(Stmt::PermissionStmt {
            kind,
            permissions,
            class,
            target,
            principals,
        })
    }

    pub(super) fn parse_queue_with_activation(&mut self) -> Result<QueueActivationOpts, SqlError> {
        let mut status = None;
        let mut proc_name = None;
        let mut max_readers = None;
        if self.eat_kw("WITH") {
            loop {
                if self.eat_kw("STATUS") || self.eat_kw("RETENTION") {
                    self.expect_tok(&TokenKind::Eq)?;
                    let _ = self.parse_identifier()?;
                } else if self.eat_kw("ACTIVATION") {
                    self.expect_tok(&TokenKind::LParen)?;
                    while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                        if self.eat_kw("STATUS") {
                            self.expect_tok(&TokenKind::Eq)?;
                            let st = self.eat_kw("ON");
                            if !st {
                                let _ = self.eat_kw("OFF");
                            }
                            status = Some(st);
                        } else if self.eat_kw("PROCEDURE_NAME") {
                            self.expect_tok(&TokenKind::Eq)?;
                            proc_name = Some(self.parse_object_name()?);
                        } else if self.eat_kw("MAX_QUEUE_READERS") {
                            self.expect_tok(&TokenKind::Eq)?;
                            max_readers = Some(self.parse_i64_lit()? as i32);
                        } else if self.eat_kw("EXECUTE") {
                            let _ = self.eat_kw("AS");
                            let _ = self.parse_ident_or_string()?;
                        } else {
                            self.advance();
                        }
                        let _ = self.eat_tok(&TokenKind::Comma);
                    }
                    self.expect_tok(&TokenKind::RParen)?;
                } else if self.eat_tok(&TokenKind::LParen) {
                    self.skip_paren_contents()?;
                } else {
                    break;
                }
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        }
        Ok((status, proc_name, max_readers))
    }


}
