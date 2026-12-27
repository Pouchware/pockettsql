use super::*;

impl<'a> Parser<'a> {
    pub(super) fn parse_create(&mut self) -> Result<Stmt, SqlError> {
        let start_tok_idx = self.pos;
        self.expect_kw("CREATE")?;
        let or_alter = if self.eat_kw("OR") {
            self.expect_kw("ALTER")?;
            true
        } else {
            false
        };
        let write = if or_alter { ModuleWrite::CreateOrAlter } else { ModuleWrite::Create };
        if !or_alter && self.eat_kw("DATABASE") {
            if self.eat_kw("ENCRYPTION") {
                self.expect_kw("KEY")?;
                self.expect_kw("WITH")?;
                self.expect_kw("ALGORITHM")?;
                self.expect_tok(&TokenKind::Eq)?;
                let algorithm = self.parse_ident_or_string()?;
                self.expect_kw("ENCRYPTION")?;
                self.expect_kw("BY")?;
                self.expect_kw("SERVER")?;
                self.expect_kw("CERTIFICATE")?;
                let encryptor_cert = self.parse_identifier()?;
                return Ok(Stmt::CreateDatabaseEncryptionKey {
                    algorithm,
                    encryptor_cert,
                });
            }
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
            let name = self.parse_new_name()?;
            let mut collation = None;
            loop {
                if self.eat_kw("CONTAINMENT") {
                    if self.eat_tok(&TokenKind::Eq) {
                        let _ = self.parse_identifier()?;
                    }
                } else if self.eat_kw("COLLATE") {
                    collation = Some(self.parse_identifier()?);
                } else if self.eat_kw("ON") {
                    let _ = self.eat_kw("PRIMARY");
                    loop {
                        if self.eat_kw("FILEGROUP") {
                            let _ = self.parse_identifier()?;
                            while self.eat_kw("CONTAINS") {
                                let _ = self.parse_identifier()?;
                            }
                            let _ = self.eat_kw("DEFAULT");
                        }
                        if self.eat_tok(&TokenKind::LParen) {
                            self.skip_paren_contents()?;
                        }
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                } else if self.eat_kw("LOG") {
                    if self.eat_kw("ON") {
                        loop {
                            if self.eat_kw("FILEGROUP") {
                                let _ = self.parse_identifier()?;
                            }
                            if self.eat_tok(&TokenKind::LParen) {
                                self.skip_paren_contents()?;
                            }
                            if !self.eat_tok(&TokenKind::Comma) {
                                break;
                            }
                        }
                    }
                } else if self.eat_kw("WITH") {
                    loop {
                        let _ = self.parse_identifier()?;
                        if self.eat_tok(&TokenKind::Eq) {
                            let _ = self.parse_ident_or_string()?;
                        } else {
                            let _ = self.eat_kw("ON") || self.eat_kw("OFF");
                        }
                        if self.eat_tok(&TokenKind::LParen) {
                            self.skip_paren_contents()?;
                        }
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                } else {
                    break;
                }
            }
            return Ok(Stmt::CreateDatabase { name, collation });
        }
        if !or_alter && self.eat_kw("SCHEMA") {
            let name = if self.eat_kw("AUTHORIZATION") {
                self.parse_identifier()?
            } else {
                let sch = self.parse_identifier()?;
                if self.eat_kw("AUTHORIZATION") {
                    let _owner = self.parse_identifier()?;
                }
                sch
            };
            let mut elements = StmtList::default();
            while (self.check_kw("CREATE") && (self.check_kw_at(1, "TABLE") || self.check_kw_at(1, "VIEW")))
                || self.check_kw("GRANT") || self.check_kw("DENY") || self.check_kw("REVOKE")
            {
                let line = self.current_line();
                self.place = Place::Element;
                let mut element = self.parse_stmt()?;
                if let Stmt::CreateTable(CreateTableStmt { name: object, .. })
                    | Stmt::CreateView(CreateViewStmt { name: object, .. })
                    | Stmt::PermissionStmt { class: SecurableClass::Object, target: Some(object), .. } = &mut element
                    && object.parts.len() == 1
                {
                    object.parts.insert(0, name.clone());
                }
                elements.push(element, line);
            }
            self.module = None;
            // A foreign key finds the other tables of the statement, also later ones.
            let tables: Vec<String> = elements.iter().filter_map(|element| match element {
                Stmt::CreateTable(table) if table.name.schema_name().is_some_and(|s| s.eq_ignore_ascii_case(&name)) =>
                    Some(table.name.table_name().to_owned()),
                _ => None,
            }).collect();
            for element in elements.stmts_mut() {
                let Stmt::CreateTable(table) = element else { continue };
                let keys = table.columns.iter_mut().filter_map(|column| column.references.as_mut())
                    .chain(table.constraints.iter_mut().filter_map(|constraint| match constraint {
                        TableConstraint::ForeignKey { references, .. } => Some(references),
                        _ => None,
                    }));
                for key in keys {
                    if key.table.parts.len() == 1 && tables.iter().any(|t| t.eq_ignore_ascii_case(key.table.table_name())) {
                        key.table.parts.insert(0, name.clone());
                    }
                }
            }
            return Ok(Stmt::CreateSchema { name, elements });
        }
        if !or_alter && self.eat_kw("LOGIN") {
            let name = self.parse_new_name()?;
            let mut password = String::new();
            if self.eat_kw("FROM") {
                if self.eat_kw("WINDOWS") {
                    // optional WITH options handled below
                } else if self.eat_kw("CERTIFICATE") {
                    let _ = self.parse_identifier()?;
                } else if self.eat_kw("ASYMMETRIC") {
                    self.expect_kw("KEY")?;
                    let _ = self.parse_identifier()?;
                } else {
                    return Err(self.unexpected());
                }
            }
            if self.eat_kw("WITH") {
                loop {
                    if self.eat_kw("PASSWORD") {
                        self.expect_tok(&TokenKind::Eq)?;
                        password = match self.advance() {
                            Some(Token {
                                kind: TokenKind::StringLit { value, .. },
                                ..
                            }) => value.clone(),
                            Some(Token {
                                kind: TokenKind::HexLit(bytes),
                                ..
                            }) => format!("0x{}", bytes.iter().map(|b| format!("{b:02X}")).collect::<String>()),
                            _ => return Err(self.unexpected()),
                        };
                        while self.eat_kw("HASHED") || self.eat_kw("MUST_CHANGE") {}
                    } else if self.eat_kw("SID") {
                        self.expect_tok(&TokenKind::Eq)?;
                        match self.advance() {
                            Some(Token {
                                kind: TokenKind::HexLit(_) | TokenKind::StringLit { .. } | TokenKind::Ident(_),
                                ..
                            }) => {}
                            _ => return Err(self.unexpected()),
                        }
                    } else if self.eat_kw("MUST_CHANGE")
                        || self.eat_kw("HASHED")
                        || self.eat_kw("NO_CREDENTIAL")
                    {
                        // flag option without `= val`
                    } else {
                        let _opt = self.parse_identifier()?;
                        if self.eat_tok(&TokenKind::Eq) && !self.is_stmt_end() {
                            self.advance();
                        }
                    }
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            return Ok(Stmt::CreateLogin { name, password });
        }
        if !or_alter && self.eat_kw("CREDENTIAL") {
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
        if !or_alter && self.check_kw("PRIMARY") && self.check_kw_at(1, "XML") && self.check_kw_at(2, "INDEX") {
            self.pos += 3;
            return self.parse_xml_index(true);
        }
        if !or_alter && self.check_kw("XML") && self.check_kw_at(1, "INDEX") {
            self.pos += 2;
            return self.parse_xml_index(false);
        }
        if !or_alter && self.eat_kw("XML") {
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
        if !or_alter && self.eat_kw("MASTER") {
            self.expect_kw("KEY")?;
            self.expect_kw("ENCRYPTION")?;
            self.expect_kw("BY")?;
            self.expect_kw("PASSWORD")?;
            self.expect_tok(&TokenKind::Eq)?;
            let password = self.parse_ident_or_string()?;
            return Ok(Stmt::CreateMasterKey { password });
        }
        if !or_alter && self.eat_kw("CERTIFICATE") {
            let name = self.parse_new_name()?;
            let mut subject = String::new();
            if self.eat_kw("WITH") {
                self.expect_kw("SUBJECT")?;
                self.expect_tok(&TokenKind::Eq)?;
                subject = self.parse_ident_or_string()?;
            }
            return Ok(Stmt::CreateCertificate { name, subject });
        }
        if !or_alter && self.eat_kw("SYMMETRIC") {
            self.expect_kw("KEY")?;
            let name = self.parse_new_name()?;
            if self.eat_kw("AUTHORIZATION") {
                let _ = self.parse_identifier()?;
            }
            let mut algorithm = "AES_256".to_string();
            let mut encryptor_cert = None;
            let mut password = None;
            if self.eat_kw("FROM") {
                let _ = self.eat_kw("PROVIDER");
                let _ = self.parse_identifier();
            }
            if self.eat_kw("WITH") {
                while !self.is_stmt_end() {
                    if self.eat_kw("ALGORITHM") {
                        self.expect_tok(&TokenKind::Eq)?;
                        algorithm = self.parse_identifier()?;
                    } else if self.eat_kw("KEY_SOURCE") || self.eat_kw("IDENTITY_VALUE") {
                        self.expect_tok(&TokenKind::Eq)?;
                        let _ = self.parse_ident_or_string()?;
                    } else {
                        break;
                    }
                    let _ = self.eat_tok(&TokenKind::Comma);
                }
            }
            if self.eat_kw("ENCRYPTION") {
                self.expect_kw("BY")?;
                loop {
                    if self.eat_kw("CERTIFICATE") {
                        encryptor_cert = Some(self.parse_identifier()?);
                    } else if self.eat_kw("PASSWORD") {
                        self.expect_tok(&TokenKind::Eq)?;
                        password = Some(self.parse_ident_or_string()?);
                    } else if self.eat_kw("ASYMMETRIC") || self.eat_kw("SYMMETRIC") {
                        self.expect_kw("KEY")?;
                        let _ = self.parse_identifier()?;
                    } else {
                        break;
                    }
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            return Ok(Stmt::CreateSymmetricKey {
                name,
                algorithm,
                encryptor_cert,
                password,
            });
        }
        if !or_alter && self.eat_kw("ASYMMETRIC") {
            self.expect_kw("KEY")?;
            let name = self.parse_new_name()?;
            if self.eat_kw("AUTHORIZATION") {
                let _ = self.parse_identifier()?;
            }
            if self.eat_kw("FROM") {
                if self.eat_kw("FILE") || self.eat_kw("EXECUTABLE") || self.eat_kw("ASSEMBLY") {
                    let _ = self.eat_kw("FILE");
                    let _ = self.eat_tok(&TokenKind::Eq);
                    let _ = self.parse_ident_or_string();
                } else {
                    let _ = self.parse_identifier();
                }
            }
            let mut algorithm = "RSA_2048".to_string();
            let mut password = None;
            if self.eat_kw("WITH") {
                while !self.is_stmt_end() {
                    if self.eat_kw("ALGORITHM") {
                        self.expect_tok(&TokenKind::Eq)?;
                        algorithm = self.parse_identifier()?;
                    } else if self.eat_kw("PROVIDER_KEY_NAME") || self.eat_kw("CREATION_DISPOSITION") {
                        self.expect_tok(&TokenKind::Eq)?;
                        let _ = self.parse_ident_or_string()?;
                    } else {
                        break;
                    }
                    let _ = self.eat_tok(&TokenKind::Comma);
                }
            }
            if self.eat_kw("ENCRYPTION") {
                self.expect_kw("BY")?;
                self.expect_kw("PASSWORD")?;
                self.expect_tok(&TokenKind::Eq)?;
                password = Some(self.parse_ident_or_string()?);
            }
            return Ok(Stmt::CreateAsymmetricKey {
                name,
                algorithm,
                password,
            });
        }
        if !or_alter && self.eat_kw("COLUMN") {
            if self.eat_kw("MASTER") {
                self.expect_kw("KEY")?;
                let name = self.parse_new_name()?;
                self.expect_kw("WITH")?;
                self.expect_tok(&TokenKind::LParen)?;
                let mut provider = String::new();
                let mut key_path = String::new();
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    if self.eat_kw("KEY_STORE_PROVIDER_NAME") {
                        self.expect_tok(&TokenKind::Eq)?;
                        provider = self.parse_ident_or_string()?;
                    } else if self.eat_kw("KEY_PATH") {
                        self.expect_tok(&TokenKind::Eq)?;
                        key_path = self.parse_ident_or_string()?;
                    } else {
                        self.advance();
                    }
                    let _ = self.eat_tok(&TokenKind::Comma);
                }
                self.expect_tok(&TokenKind::RParen)?;
                return Ok(Stmt::CreateColumnMasterKey {
                    name,
                    provider,
                    key_path,
                });
            }
            self.expect_kw("ENCRYPTION")?;
            self.expect_kw("KEY")?;
            let name = self.parse_new_name()?;
            self.expect_kw("WITH")?;
            self.expect_kw("VALUES")?;
            self.expect_tok(&TokenKind::LParen)?;
            let mut cmk_name = String::new();
            let mut algorithm = String::new();
            let mut encrypted_value = Vec::new();
            while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                if self.eat_kw("COLUMN_MASTER_KEY") {
                    self.expect_tok(&TokenKind::Eq)?;
                    cmk_name = self.parse_identifier()?;
                } else if self.eat_kw("ALGORITHM") {
                    self.expect_tok(&TokenKind::Eq)?;
                    algorithm = self.parse_ident_or_string()?;
                } else if self.eat_kw("ENCRYPTED_VALUE") {
                    self.expect_tok(&TokenKind::Eq)?;
                    encrypted_value = match self.advance() {
                        Some(Token {
                            kind: TokenKind::HexLit(bytes),
                            ..
                        }) => bytes.clone(),
                        Some(Token {
                            kind: TokenKind::StringLit { value, .. },
                            ..
                        }) => value.as_bytes().to_vec(),
                        _ => return Err(self.unexpected()),
                    };
                } else {
                    self.advance();
                }
                let _ = self.eat_tok(&TokenKind::Comma);
            }
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(Stmt::CreateColumnEncryptionKey {
                name,
                cmk_name,
                algorithm,
                encrypted_value,
            });
        }
        if !or_alter && self.eat_kw("TABLE") {
            return Ok(Stmt::CreateTable(self.parse_create_table()?));
        }
        if self.eat_kw("VIEW") {
            return self.parse_view_def(start_tok_idx, write);
        }
        if !or_alter && (self.eat_kw("DEFAULT") || self.eat_kw("RULE")) {
            let is_default = self.tokens[self.pos - 1].lexeme.eq_ignore_ascii_case("DEFAULT");
            let name = self.parse_object_name()?;
            self.expect_kw("AS")?;
            let expr_start = self.pos;
            let _ = self.parse_expr()?;
            if !is_default {
                self.marks.skipped.push((expr_start, self.pos));
            }
            let def_start = self.tokens[start_tok_idx].span.start;
            let def_end = self.tokens[self.pos.saturating_sub(1)].span.end;
            let definition = self.input[def_start..def_end].trim().to_owned();
            return Ok(if is_default {
                Stmt::CreateDefault { name, definition }
            } else {
                Stmt::CreateRule { name, definition }
            });
        }
        if !or_alter && self.eat_kw("TYPE") {
            let name = self.parse_type_name()?;
            if self.eat_kw("FROM") {
                if self.check_kw("TABLE") || self.check_kw("CURSOR") {
                    return Err(self.unexpected());
                }
                let from = self.pos;
                let mut base_type = self.parse_sql_type_or_alias()?;
                // An alias has a type of the system as its base, but not each of them.
                let written = self.tokens[from..self.pos].iter().take_while(|token| token.kind != TokenKind::LParen)
                    .map(|token| token.lexeme.trim_matches(['[', ']', '"'])).collect::<String>();
                let last = written.rsplit('.').next().unwrap_or_default();
                if matches!(base_type, SqlType::UserDefined(_) | SqlType::Geometry | SqlType::Geography | SqlType::HierarchyId
                    | SqlType::Json) || last.eq_ignore_ascii_case("sysname") || last.eq_ignore_ascii_case("vector")
                {
                    base_type = SqlType::UserDefined(Box::new(written));
                } else if base_type == SqlType::RowVersion {
                    base_type = SqlType::UserDefined(Box::new("timestamp".to_owned()));
                }
                let written = self.tokens[self.pos - 1].lexeme.trim_matches(['[', ']', '"']).to_ascii_lowercase();
                if matches!(written.as_str(), "char" | "varchar" | "nchar" | "nvarchar" | "binary" | "varbinary") {
                    let line = self.current_line();
                    return Err(SqlError::new(2724, 16, 1, format!("Parameter or variable '{written}' has an invalid data type.")).with_line(line)
                        .followed_by(SqlError::new(225, 16, 1, format!(
                            "The parameters supplied for the UDT \"{}\" are not valid.", name.table_name())).with_line(line)));
                }
                let nullable = if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                    false
                } else {
                    let _ = self.eat_kw("NULL");
                    true
                };
                return Ok(Stmt::CreateTypeAlias {
                    name,
                    base_type,
                    nullable,
                });
            }
            self.expect_kw("AS")?;
            self.expect_kw("TABLE")?;
            let start = self.pos;
            let (columns, constraints, _) = self.parse_table_body()?;
            let definition = self.input[self.tokens[start].span.start..self.tokens[self.pos - 1].span.end].to_string();
            return Ok(Stmt::CreateTypeTable {
                name,
                definition,
                columns,
                constraints,
            });
        }
        if !or_alter && self.eat_kw("PARTITION") {
            if self.eat_kw("FUNCTION") {
                let name = self.parse_new_name()?;
                self.expect_tok(&TokenKind::LParen)?;
                let input_type = self.parse_sql_type_or_alias()?;
                self.expect_tok(&TokenKind::RParen)?;
                self.expect_kw("AS")?;
                self.expect_kw("RANGE")?;
                let range_right = self.eat_kw("RIGHT");
                if !range_right {
                    let _ = self.eat_kw("LEFT");
                }
                self.expect_kw("FOR")?;
                self.expect_kw("VALUES")?;
                self.expect_tok(&TokenKind::LParen)?;
                let mut values = Vec::new();
                if !self.check_tok(&TokenKind::RParen) {
                    loop {
                        values.push(self.parse_expr()?);
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                return Ok(Stmt::CreatePartitionFunction {
                    name,
                    input_type,
                    range_right,
                    values,
                });
            }
            if self.eat_kw("SCHEME") {
                let name = self.parse_new_name()?;
                self.expect_kw("AS")?;
                self.expect_kw("PARTITION")?;
                let function_name = self.parse_identifier()?;
                let all = self.eat_kw("ALL");
                self.expect_kw("TO")?;
                self.expect_tok(&TokenKind::LParen)?;
                let mut filegroups = Vec::new();
                if !self.check_tok(&TokenKind::RParen) {
                    loop {
                        filegroups.push(self.parse_identifier()?);
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
                return Ok(Stmt::CreatePartitionScheme {
                    name,
                    function_name,
                    all,
                    filegroups,
                });
            }
            return Err(self.unexpected());
        }
        if !or_alter && self.eat_kw("SYNONYM") {
            let name = self.parse_object_name()?;
            self.expect_kw("FOR")?;
            let target = self.parse_object_name()?;
            return Ok(Stmt::CreateSynonym { name, target });
        }
        if self.eat_kw("PROCEDURE") || self.eat_kw("PROC") {
            return self.parse_procedure_def(start_tok_idx, write);
        }
        if self.eat_kw("FUNCTION") {
            return self.parse_function_def(start_tok_idx, write);
        }
        if self.eat_kw("TRIGGER") {
            return self.parse_trigger_def(start_tok_idx, write);
        }

        if !or_alter && self.eat_kw("SEQUENCE") {
            let name = self.parse_object_name()?;
            let mut start_with: Option<i64> = None;
            let mut increment_by: i64 = 1;
            let mut min_value: Option<i64> = None;
            let mut max_value: Option<i64> = None;
            let mut cycle = false;
            let mut cache = SequenceCache::Default;
            let mut sql_type = None;
            loop {
                if self.eat_kw("AS") {
                    sql_type = Some(self.parse_sql_type_or_alias()?);
                } else if self.eat_kw("START") {
                    self.expect_kw("WITH")?;
                    start_with = Some(self.parse_i64_lit()?);
                } else if self.eat_kw("INCREMENT") {
                    self.expect_kw("BY")?;
                    increment_by = self.parse_i64_lit()?;
                } else if self.eat_kw("MINVALUE") {
                    min_value = Some(self.parse_i64_lit()?);
                } else if self.eat_kw("MAXVALUE") {
                    max_value = Some(self.parse_i64_lit()?);
                } else if self.eat_kw("CYCLE") {
                    cycle = true;
                } else if self.eat_kw("CACHE") {
                    if matches!(
                        self.peek().map(|t| &t.kind),
                        Some(TokenKind::IntLit(_) | TokenKind::Minus)
                    ) {
                        cache = SequenceCache::Size(self.parse_i64_lit()?);
                    } else {
                        cache = SequenceCache::Default;
                    }
                } else if self.eat_kw("NO") {
                    if self.eat_kw("CYCLE") {
                        cycle = false;
                    } else if self.eat_kw("MINVALUE") {
                        min_value = None;
                    } else if self.eat_kw("MAXVALUE") {
                        max_value = None;
                    } else if self.eat_kw("CACHE") {
                        cache = SequenceCache::Off;
                    } else {
                        self.advance();
                    }
                } else {
                    break;
                }
            }
            return Ok(Stmt::CreateSequence {
                name,
                sql_type,
                start_with,
                increment_by,
                min_value,
                max_value,
                cycle,
                cache,
            });
        }

        if !or_alter && self.eat_kw("SPATIAL") {
            self.expect_kw("INDEX")?;
            let name = self.parse_new_name()?;
            self.expect_kw("ON")?;
            let table = self.parse_object_name()?;
            self.expect_tok(&TokenKind::LParen)?;
            let column = self.parse_identifier()?;
            self.expect_tok(&TokenKind::RParen)?;
            if self.eat_kw("USING") {
                let _ = self.parse_identifier()?;
            }
            if self.eat_kw("WITH") && self.eat_tok(&TokenKind::LParen) {
                self.skip_paren_contents()?;
            }
            return Ok(Stmt::CreateSpatialIndex {
                name,
                table,
                column,
            });
        }
        if !or_alter && self.eat_kw("MESSAGE") {
            self.expect_kw("TYPE")?;
            let name = self.parse_ident_or_string()?;
            let mut validation = "NONE".to_string();
            if self.eat_kw("VALIDATION") {
                self.expect_tok(&TokenKind::Eq)?;
                validation = self.parse_identifier()?.to_ascii_uppercase();
                if self.eat_kw("WITH") {
                    let _ = self.parse_identifier()?;
                    if self.eat_tok(&TokenKind::RParen) {
                        // noop
                    }
                }
                if self.eat_tok(&TokenKind::LParen) {
                    self.skip_paren_contents()?;
                }
            }
            return Ok(Stmt::CreateMessageType { name, validation });
        }
        if !or_alter && self.eat_kw("CONTRACT") {
            let name = self.parse_ident_or_string()?;
            self.expect_tok(&TokenKind::LParen)?;
            let mut usages = Vec::new();
            while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                let mt = self.parse_ident_or_string()?;
                self.expect_kw("SENT")?;
                self.expect_kw("BY")?;
                let by = self.parse_identifier()?.to_ascii_uppercase();
                usages.push((mt, by));
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect_tok(&TokenKind::RParen)?;
            return Ok(Stmt::CreateContract { name, usages });
        }
        if !or_alter && self.eat_kw("QUEUE") {
            let name = self.parse_object_name()?;
            let (act_st, activation_proc, max_rd) = self.parse_queue_with_activation()?;
            return Ok(Stmt::CreateQueue {
                name,
                activation_status: act_st.unwrap_or(false),
                activation_proc,
                max_readers: max_rd.unwrap_or(1),
            });
        }
        if !or_alter && self.eat_kw("SERVICE") {
            let name = self.parse_ident_or_string()?;
            self.expect_kw("ON")?;
            self.expect_kw("QUEUE")?;
            let queue = self.parse_object_name()?;
            let mut contracts = Vec::new();
            if self.eat_tok(&TokenKind::LParen) {
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    contracts.push(self.parse_ident_or_string()?);
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
            }
            return Ok(Stmt::CreateService {
                name,
                queue,
                contracts,
            });
        }
        if !or_alter && self.eat_kw("FULLTEXT") {
            if self.eat_kw("CATALOG") {
                let name = self.parse_new_name()?;
                let mut is_default = false;
                if self.eat_kw("AS") {
                    self.expect_kw("DEFAULT")?;
                    is_default = true;
                }
                while self.eat_kw("WITH") {
                    let _ = self.parse_identifier()?;
                    if self.eat_tok(&TokenKind::Eq) && !self.is_stmt_end() {
                        self.advance();
                    }
                }
                return Ok(Stmt::CreateFullTextCatalog { name, is_default });
            }
            if self.eat_kw("INDEX") {
                self.expect_kw("ON")?;
                let table = self.parse_object_name()?;
                let mut columns = Vec::new();
                if self.eat_tok(&TokenKind::LParen) {
                    while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                        let col = self.parse_identifier()?;
                        if self.eat_kw("LANGUAGE") && !self.is_eof() {
                            self.advance();
                        }
                        columns.push(col);
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect_tok(&TokenKind::RParen)?;
                }
                let key_index = if self.eat_kw("KEY") {
                    self.expect_kw("INDEX")?;
                    Some(self.parse_identifier()?)
                } else {
                    None
                };
                let catalog = if self.eat_kw("ON") {
                    Some(self.parse_identifier()?)
                } else {
                    None
                };
                if self.eat_kw("WITH") {
                    if self.eat_tok(&TokenKind::LParen) {
                        self.skip_paren_contents()?;
                    } else {
                        while !self.is_stmt_end() {
                            self.advance();
                        }
                    }
                }
                return Ok(Stmt::CreateFullTextIndex {
                    table,
                    columns,
                    key_index,
                    catalog,
                });
            }
            return Err(self.unexpected());
        }

        if !or_alter && self.eat_kw("USER") {
            let name = self.parse_new_name()?;
            let mut login = None;
            if self.eat_kw("FOR") {
                self.expect_kw("LOGIN")?;
                login = Some(self.parse_identifier()?);
            } else if self.eat_kw("WITHOUT") {
                self.expect_kw("LOGIN")?;
            }
            let mut default_schema = None;
            if self.eat_kw("WITH") {
                while !self.is_stmt_end() {
                    if self.eat_kw("DEFAULT_SCHEMA") {
                        self.expect_tok(&TokenKind::Eq)?;
                        default_schema = Some(self.parse_identifier()?);
                    } else {
                        self.advance();
                    }
                }
            }
            return Ok(Stmt::CreateUser { name, login, default_schema });
        }
        if !or_alter && self.eat_kw("APPLICATION") {
            self.expect_kw("ROLE")?;
            let name = self.parse_new_name()?;
            self.expect_kw("WITH")?;
            let mut password = String::new();
            let mut default_schema = None;
            loop {
                if self.eat_kw("PASSWORD") {
                    self.expect_tok(&TokenKind::Eq)?;
                    password = self.parse_ident_or_string()?;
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
            return Ok(Stmt::CreateApplicationRole {
                name,
                password,
                default_schema,
            });
        }
        if !or_alter && self.eat_kw("ROLE") {
            let name = self.parse_new_name()?;
            if self.eat_kw("AUTHORIZATION") {
                let _ = self.parse_identifier()?;
            }
            return Ok(Stmt::CreateRole { name });
        }
        if !or_alter && self.eat_kw("SERVER") && self.eat_kw("ROLE") {
            let name = self.parse_new_name()?;
            let authorization = if self.eat_kw("AUTHORIZATION") {
                Some(self.parse_identifier()?)
            } else {
                None
            };
            return Ok(Stmt::CreateServerRole {
                name,
                authorization,
            });
        }
        if !or_alter && self.eat_kw("SECURITY") {
            self.expect_kw("POLICY")?;
            let name = self.parse_object_name()?;
            self.expect_kw("ADD")?;
            self.expect_kw("FILTER")?;
            self.expect_kw("PREDICATE")?;
            let predicate_func = self.parse_object_name()?;
            self.expect_tok(&TokenKind::LParen)?;
            let predicate_arg_col = self.parse_identifier()?;
            self.expect_tok(&TokenKind::RParen)?;
            self.expect_kw("ON")?;
            let target = self.parse_object_name()?;
            let mut enabled = true;
            if self.eat_kw("WITH") && self.eat_tok(&TokenKind::LParen) {
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    if self.eat_kw("STATE") {
                        self.expect_tok(&TokenKind::Eq)?;
                        enabled = self.eat_kw("ON");
                        if !enabled {
                            let _ = self.eat_kw("OFF");
                        }
                    } else {
                        self.advance();
                    }
                    let _ = self.eat_tok(&TokenKind::Comma);
                }
                self.expect_tok(&TokenKind::RParen)?;
            }
            return Ok(Stmt::CreateSecurityPolicy {
                name,
                predicate_func,
                predicate_arg_col,
                target,
                enabled,
            });
        }

        let unique = self.eat_kw("UNIQUE");
        let clustered = self.parse_clustering().unwrap_or(false);
        if self.eat_kw("STATISTICS") {
            let name = self.parse_new_name()?;
            self.expect_kw("ON")?;
            let table = self.parse_object_name()?;
            self.expect_tok(&TokenKind::LParen)?;
            let columns = self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            let where_clause = if self.eat_kw("WHERE") {
                Some(self.parse_index_filter()?)
            } else {
                None
            };
            if self.eat_kw("WITH") {
                while !self.is_stmt_end() {
                    self.advance();
                }
            }
            return Ok(Stmt::CreateStatistics {
                name,
                table,
                columns,
                where_clause,
            });
        }
        let columnstore = self.eat_kw("COLUMNSTORE");
        if self.eat_kw("INDEX") {
            let name = self.parse_new_name()?;
            self.expect_kw("ON")?;
            let table = self.parse_object_name()?;
            if columnstore {
                return self.parse_columnstore(unique, clustered, name, table).map(Stmt::CreateIndex);
            }
            self.expect_tok(&TokenKind::LParen)?;
            let columns = self.parse_order_by_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            let mut included_columns = Vec::new();
            if clustered && self.check_kw("INCLUDE") {
                return Err(SqlError::new(10601, 16, 1, "Cannot specify included columns for a clustered index.").with_line(self.current_line()));
            }
            if self.eat_kw("INCLUDE") {
                self.expect_tok(&TokenKind::LParen)?;
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    included_columns.push(self.parse_new_name()?);
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
            }
            if clustered && self.check_kw("WHERE") {
                return Err(SqlError::syntax("Incorrect syntax near 'WHERE'.", self.current_line()));
            }
            let where_clause = if self.eat_kw("WHERE") {
                Some(self.parse_index_filter()?)
            } else {
                None
            };
            if where_clause.as_ref().is_some_and(|filter| !super::indexes::is_index_filter(filter)) {
                return Err(SqlError::new(10735, 15, 1, format!(
                    "Incorrect WHERE clause for filtered index '{name}' on table '{}'.", table.display())).with_line(self.current_line()));
            }
            let mut ignore_dup_key = false;
            let mut drop_existing = false;
            if self.eat_kw("WITH") {
                if self.eat_tok(&TokenKind::LParen) {
                    drop_existing = self.option_is_on("DROP_EXISTING");
                    ignore_dup_key = self.parse_index_options()? == Some(true);
                } else {
                    loop {
                        let option = self.parse_identifier()?;
                        ignore_dup_key |= option.eq_ignore_ascii_case("IGNORE_DUP_KEY");
                        drop_existing |= option.eq_ignore_ascii_case("DROP_EXISTING");
                        if self.eat_tok(&TokenKind::Eq)
                            && !self.eat_kw("ON")
                            && !self.eat_kw("OFF")
                        {
                            let _ = self.parse_primary()?;
                        }
                        if !self.eat_tok(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
            }
            let data_space = self.parse_data_space()?;
            return Ok(Stmt::CreateIndex(CreateIndexStmt {
                data_space,
                clustered,
                name,
                table,
                unique,
                columns,
                included_columns,
                where_clause,
                ignore_dup_key,
                kind: IndexKind::Rows,
                drop_existing,
            }));
        }

        Err(self.unexpected())
    }

    /// PERIOD FOR SYSTEM_TIME (start, end)
    pub(super) fn parse_period(&mut self) -> Result<Option<(String, String)>, SqlError> {
        if !(self.check_kw("PERIOD") && self.check_kw_at(1, "FOR") && self.check_kw_at(2, "SYSTEM_TIME")) {
            return Ok(None);
        }
        self.pos += 3;
        self.expect_tok(&TokenKind::LParen)?;
        let start = self.parse_identifier()?;
        self.expect_tok(&TokenKind::Comma)?;
        let end = self.parse_identifier()?;
        self.expect_tok(&TokenKind::RParen)?;
        Ok(Some((start, end)))
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn parse_table_body(
        &mut self,
    ) -> Result<(Vec<ColumnDef>, Vec<TableConstraint>, Option<(String, String)>), SqlError> {
        self.expect_tok(&TokenKind::LParen)?;
        if self.check_tok(&TokenKind::RParen) {
            return Err(self.unexpected());
        }
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        let mut period_system_time = None;

        loop {
            if self.check_tok(&TokenKind::RParen) {
                break;
            }
            if let Some(period) = self.parse_period()? {
                period_system_time = Some(period);
            } else if self.check_kw("CONSTRAINT")
                || self.check_kw("PRIMARY")
                || self.check_kw("UNIQUE")
                || self.check_kw("FOREIGN")
                || self.check_kw("CHECK")
                || self.check_kw("INDEX")
            {
                constraints.push(self.parse_table_constraint()?);
            } else if self.check_kw("REFERENCES") {
                return Err(SqlError::new(142, 15, 2, "Incorrect syntax for definition of the 'TABLE' constraint.")
                    .with_line(self.current_line()));
            } else {
                columns.push(self.parse_column_def(columns.len() + 1)?);
                constraints.append(&mut self.column_indexes);
            }
            // A constraint of the table can follow a column without a comma.
            if !self.eat_tok(&TokenKind::Comma)
                && !["CONSTRAINT", "PRIMARY", "UNIQUE", "FOREIGN"].iter().any(|kw| self.check_kw(kw))
            {
                break;
            }
        }
        self.expect_tok(&TokenKind::RParen)?;
        Ok((columns, constraints, period_system_time))
    }

    /// The name of a type has a schema, but no database.
    fn parse_type_name(&mut self) -> Result<ObjectName, SqlError> {
        let line = self.current_line();
        let name = self.parse_object_name()?;
        if name.parts.len() > 2 {
            return Err(SqlError::new(117, 15, 2, format!(
                "The type name '{}' contains more than the maximum number of prefixes. The maximum is 1.", name.parts[..3].join(".")))
                .with_line(line));
        }
        Ok(name)
    }

    fn parse_on_off(&mut self) -> Result<bool, SqlError> {
        if self.eat_kw("ON") {
            Ok(true)
        } else if self.eat_kw("OFF") {
            Ok(false)
        } else {
            Err(self.unexpected())
        }
    }

    /// The options of a table, which are the last part of its definition.
    pub(super) fn parse_table_options(&mut self) -> Result<(bool, Option<ObjectName>), SqlError> {
        let mut enabled = false;
        let mut history_table = None;
        if !(self.eat_kw("WITH") && self.eat_tok(&TokenKind::LParen)) {
            return Ok((enabled, history_table));
        }
        loop {
            let Some(option) = ["SYSTEM_VERSIONING", "DATA_COMPRESSION", "XML_COMPRESSION", "MEMORY_OPTIMIZED", "LEDGER",
                "REMOTE_DATA_ARCHIVE", "DURABILITY", "FILETABLE_DIRECTORY", "FILETABLE_COLLATE_FILENAME"]
                .into_iter().find(|option| self.check_kw(option)) else { return Err(self.unexpected()) };
            self.advance();
            self.expect_tok(&TokenKind::Eq)?;
            match option {
                "SYSTEM_VERSIONING" => {
                    enabled = self.parse_on_off()?;
                    if self.eat_tok(&TokenKind::LParen) {
                        while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                            if self.eat_kw("HISTORY_TABLE") {
                                self.expect_tok(&TokenKind::Eq)?;
                                history_table = Some(self.parse_object_name()?);
                            } else {
                                self.advance();
                            }
                        }
                        self.expect_tok(&TokenKind::RParen)?;
                    }
                }
                "DATA_COMPRESSION" => {
                    if self.check_kw("COLUMNSTORE") || self.check_kw("COLUMNSTORE_ARCHIVE") {
                        return Err(SqlError::new(10798, 15, 1, "This is not a valid data compression setting for this object. \
                            It can only be used with columnstore indexes. Please choose NONE, PAGE, or ROW compression.")
                            .with_line(self.current_line()));
                    }
                    if !["NONE", "ROW", "PAGE"].into_iter().any(|kind| self.eat_kw(kind)) {
                        return Err(self.unexpected());
                    }
                    if self.eat_kw("ON") {
                        self.expect_kw("PARTITIONS")?;
                        self.expect_tok(&TokenKind::LParen)?;
                        self.skip_to_close()?;
                    }
                }
                "XML_COMPRESSION" | "MEMORY_OPTIMIZED" | "LEDGER" | "REMOTE_DATA_ARCHIVE" => {
                    let on = self.parse_on_off()?;
                    if self.eat_tok(&TokenKind::LParen) {
                        self.skip_to_close()?;
                    } else if option == "REMOTE_DATA_ARCHIVE" && !on {
                        return Err(self.unexpected());
                    }
                }
                _ => self.pos += 1,
            }
            if !self.eat_tok(&TokenKind::Comma) {
                break;
            }
        }
        self.expect_tok(&TokenKind::RParen)?;
        Ok((enabled, history_table))
    }

    /// Skip to the end of parentheses that are open.
    pub(super) fn skip_to_close(&mut self) -> Result<(), SqlError> {
        let mut depth = 1usize;
        while depth > 0 && !self.is_eof() {
            if self.check_tok(&TokenKind::LParen) {
                depth += 1;
            } else if self.check_tok(&TokenKind::RParen) {
                depth -= 1;
            }
            self.advance();
        }
        if depth > 0 { Err(self.unexpected()) } else { Ok(()) }
    }

    pub(super) fn parse_create_table(&mut self) -> Result<CreateTableStmt, SqlError> {
        let name = self.parse_object_name()?;
        let (columns, constraints, period_system_time) = self.parse_table_body()?;
        let (mut filegroup, mut partitioned_on, mut text_place) = (None, None, false);
        loop {
            if let Some(space) = self.parse_data_space()? {
                if space.column.is_some() {
                    partitioned_on = Some(space);
                } else {
                    filegroup = Some(space.name);
                }
            } else if self.check_kw("TEXTIMAGE_ON") || self.check_kw("FILESTREAM_ON") {
                let ends = self.eat_kw("TEXTIMAGE_ON");
                text_place |= ends;
                self.pos += usize::from(!ends);
                let _ = self.parse_ident_or_string()?;
                if ends && self.check_kw("ON") {
                    return Err(self.unexpected());
                }
            } else {
                break;
            }
        }
        let (system_versioning, history_table) = self.parse_table_options()?;

        Ok(CreateTableStmt {
            name,
            text_place,
            columns,
            constraints,
            period_system_time,
            system_versioning,
            history_table,
            filegroup,
            partitioned_on,
        })
    }

    /// A column of ALTER TABLE ADD, where `sysname` takes NULL like other types.
    pub(super) fn parse_added_column(&mut self) -> Result<ColumnDef, SqlError> {
        self.column_from(1, true)
    }

    pub(super) fn parse_column_def(&mut self, position: usize) -> Result<ColumnDef, SqlError> {
        self.column_from(position, false)
    }

    fn column_from(&mut self, position: usize, added: bool) -> Result<ColumnDef, SqlError> {
        let name = self.parse_new_name()?;
        if self.eat_kw("AS") {
            let start = self.pos;
            let computed = self.parse_expr()?;
            let definition = self.definition(start, &computed);
            let mut col = Self::empty_column(name, SqlType::NVarChar(None));
            col.computed_expr = Some(computed);
            col.computed_definition = Some(definition);
            col.persisted = self.eat_kw("PERSISTED");
            return self.parse_column_options(col);
        }
        let start = self.pos;
        let sql_type = if name.eq_ignore_ascii_case("TIMESTAMP")
            && (matches!(
                self.peek().map(|t| &t.kind),
                Some(TokenKind::Comma | TokenKind::RParen)
            ) || self.check_kw("NULL")
                || self.check_kw("NOT"))
        {
            SqlType::RowVersion
        } else if matches!(self.peek(), Some(Token { kind: TokenKind::Comma | TokenKind::RParen | TokenKind::LParen, .. })) {
            return Err(SqlError::new(173, 15, 13, format!("The definition for column '{name}' must include a data type."))
                .with_line(self.current_line()));
        } else {
            self.type_in(TypePlace::Column(name.clone(), position), Self::parse_sql_type_or_alias)?
        };
        let sysname = self.wrote_sysname(start);
        let sql_type = if sysname { SqlType::UserDefined(Box::new("sysname".into())) } else { sql_type };
        let mut col = self.parse_column_options(Self::empty_column(name, sql_type))?;
        if sysname && !added {
            col.nullable = col.nullable.or(Some(false));
        }
        Ok(col)
    }

    /// The type from this token on is `sysname`, which takes no NULL unless
    /// the column allows it.
    pub(super) fn wrote_sysname(&self, start: usize) -> bool {
        let written = self.slice_raw(start, self.pos);
        let is = |part: &str, name: &str| part.trim().trim_matches(['[', ']', '"']).eq_ignore_ascii_case(name);
        match written.split_once('.') {
            Some((schema, name)) => is(schema, "sys") && is(name, "sysname"),
            None => is(&written, "sysname"),
        }
    }

    fn empty_column(name: String, sql_type: SqlType) -> ColumnDef {
        ColumnDef::new(name, sql_type)
    }

    /// The constraints and properties that follow the type or the expression.
    fn parse_column_options(&mut self, mut col: ColumnDef) -> Result<ColumnDef, SqlError> {
        loop {
            if self.eat_kw("MASKED") {
                self.expect_kw("WITH")?;
                self.expect_tok(&TokenKind::LParen)?;
                self.expect_kw("FUNCTION")?;
                self.expect_tok(&TokenKind::Eq)?;
                col.masking_function = Some(self.parse_ident_or_string()?);
                self.expect_tok(&TokenKind::RParen)?;
            } else if self.eat_kw("ENCRYPTED") {
                self.expect_kw("WITH")?;
                self.expect_tok(&TokenKind::LParen)?;
                let mut cek = String::new();
                let mut etype = String::from("DETERMINISTIC");
                let mut alg = String::from("AEAD_AES_256_CBC_HMAC_SHA_256");
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    if self.eat_kw("COLUMN_ENCRYPTION_KEY") {
                        self.expect_tok(&TokenKind::Eq)?;
                        cek = self.parse_identifier()?;
                    } else if self.eat_kw("ENCRYPTION_TYPE") {
                        self.expect_tok(&TokenKind::Eq)?;
                        etype = self.parse_ident_or_string()?.to_ascii_uppercase();
                    } else if self.eat_kw("ALGORITHM") {
                        self.expect_tok(&TokenKind::Eq)?;
                        alg = self.parse_ident_or_string()?;
                    } else {
                        self.advance();
                    }
                    let _ = self.eat_tok(&TokenKind::Comma);
                }
                self.expect_tok(&TokenKind::RParen)?;
                col.encrypted_with = Some((cek, etype, alg));
            } else if self.eat_kw("COLLATE") {
                col.collation = Some(self.parse_collation()?);
            } else if self.eat_kw("NOT") {
                self.expect_kw("NULL")?;
                col.nullable = Some(false);
            } else if self.eat_kw("NULL") {
                col.nullable = Some(true);
            } else if self.eat_kw("IDENTITY") {
                if self.eat_tok(&TokenKind::LParen) {
                    let seed = self.parse_i64_lit()?;
                    self.expect_tok(&TokenKind::Comma)?;
                    let inc = self.parse_i64_lit()?;
                    self.expect_tok(&TokenKind::RParen)?;
                    col.identity = Some((seed, inc));
                } else {
                    col.identity = Some((1, 1));
                }
                let _ = self.eat_not_for_replication();
            } else if self.check_kw("CONSTRAINT") {
                let saved = self.pos;
                self.advance(); // CONSTRAINT
                let cname = self.parse_new_name()?;
                if self.eat_kw("PRIMARY") {
                    self.expect_kw("KEY")?;
                    let clustered = self.parse_clustering();
                    if self.check_tok(&TokenKind::LParen) {
                        self.pos = saved;
                        break;
                    }
                    if col.is_primary_key {
                        col.duplicate_primary_key = true;
                    }
                    col.is_primary_key = true;
                    col.pk_clustered = clustered;
                    col.pk_constraint_name = Some(cname);
                    let (ignore, space) = self.parse_index_constraint_tail()?;
                    col.ignore_dup_key |= ignore;
                    col.pk_data_space = space;
                } else if self.eat_kw("UNIQUE") {
                    let clustered = self.parse_clustering();
                    if self.check_tok(&TokenKind::LParen) {
                        self.pos = saved;
                        break;
                    }
                    col.is_unique = true;
                    col.uq_clustered = clustered.unwrap_or(false);
                    col.uq_constraint_name = Some(cname);
                    let (ignore, space) = self.parse_index_constraint_tail()?;
                    col.ignore_dup_key |= ignore;
                    col.uq_data_space = space;
                } else if self.eat_kw("FOREIGN") {
                    self.expect_kw("KEY")?;
                    if self.check_tok(&TokenKind::LParen) {
                        self.pos = saved;
                        break;
                    }
                    self.expect_kw("REFERENCES")?;
                    self.parse_column_reference(&mut col)?;
                    col.fk_constraint_name = Some(cname);
                    let _ = self.eat_not_for_replication();
                } else if self.eat_kw("DEFAULT") {
                    self.parse_column_default(&mut col, Some(cname))?;
                } else if self.eat_kw("CHECK") {
                    let _ = self.eat_not_for_replication();
                    self.expect_tok(&TokenKind::LParen)?;
                    col.check_expr = Some(self.parse_condition()?);
                    col.check_constraint_name = Some(cname);
                    self.expect_tok(&TokenKind::RParen)?;
                } else if self.eat_kw("REFERENCES") {
                    self.parse_column_reference(&mut col)?;
                    col.fk_constraint_name = Some(cname);
                    let _ = self.eat_not_for_replication();
                } else {
                    return Err(self.unexpected());
                }
            } else if self.eat_kw("DEFAULT") {
                self.parse_column_default(&mut col, None)?;
            } else if self.check_kw("PRIMARY") {
                let saved = self.pos;
                self.advance();
                self.expect_kw("KEY")?;
                let clustered = self.parse_clustering();
                if self.check_tok(&TokenKind::LParen) {
                    self.pos = saved;
                    break;
                }
                col.pk_clustered = clustered;
                if col.is_primary_key {
                    col.duplicate_primary_key = true;
                }
                col.is_primary_key = true;
                let (ignore, space) = self.parse_index_constraint_tail()?;
                col.ignore_dup_key |= ignore;
                col.pk_data_space = space;
            } else if self.check_kw("UNIQUE") {
                let saved = self.pos;
                self.advance();
                let clustered = self.parse_clustering();
                if self.check_tok(&TokenKind::LParen) {
                    self.pos = saved;
                    break;
                }
                col.uq_clustered = clustered.unwrap_or(false);
                col.is_unique = true;
                let (ignore, space) = self.parse_index_constraint_tail()?;
                col.ignore_dup_key |= ignore;
                col.uq_data_space = space;
            } else if self.eat_kw("CHECK") {
                let _ = self.eat_not_for_replication();
                self.expect_tok(&TokenKind::LParen)?;
                col.check_expr = Some(self.parse_condition()?);
                self.expect_tok(&TokenKind::RParen)?;
            } else if self.check_kw("FOREIGN") {
                let saved = self.pos;
                self.advance();
                self.expect_kw("KEY")?;
                if self.check_tok(&TokenKind::LParen) {
                    self.pos = saved;
                    break;
                }
                self.expect_kw("REFERENCES")?;
                self.parse_column_reference(&mut col)?;
                let _ = self.eat_not_for_replication();
            } else if self.eat_kw("REFERENCES") {
                self.parse_column_reference(&mut col)?;
                let _ = self.eat_not_for_replication();
            } else if self.eat_kw("GENERATED") {
                self.expect_kw("ALWAYS")?;
                self.expect_kw("AS")?;
                self.expect_kw("ROW")?;
                if self.eat_kw("START") {
                    col.is_row_start = true;
                } else {
                    self.expect_kw("END")?;
                    col.is_row_end = true;
                }
                col.is_hidden = self.eat_kw("HIDDEN");
            } else if self.eat_kw("ROWGUIDCOL") {
                col.is_rowguid = true;
            } else if self.eat_kw("SPARSE") {
                col.is_sparse = true;
            } else if self.eat_kw("INDEX") {
                let index = self.parse_inline_index(Some(&col.name))?;
                self.column_indexes.push(index);
            } else {
                break;
            }
        }

        Ok(col)
    }

    fn parse_column_default(&mut self, col: &mut ColumnDef, name: Option<String>) -> Result<(), SqlError> {
        let start = self.pos;
        let expr = self.parse_default_expr()?;
        let definition = self.definition(start, &expr);
        col.default_metadata = Some(Box::new(DefaultMetadata { with_values: false, name, definition, repeated: col.default.is_some() }));
        col.default = Some(expr);
        Ok(())
    }

    /// Metadata is T-SQL. Never reverse-engineer it from storage SQL.
    fn definition(&self, start: usize, expr: &Expr) -> String {
        crate::definition::definition(expr).unwrap_or_else(|| {
            let raw = self.slice_raw(start, self.pos);
            if raw.starts_with('(') { raw } else { format!("({raw})") }
        })
    }

    /// A default takes any arithmetic, but no predicate: NOT NULL follows it.
    fn parse_default_expr(&mut self) -> Result<Expr, SqlError> {
        self.parse_expr_bp(31)
    }

    fn parse_column_reference(&mut self, col: &mut ColumnDef) -> Result<(), SqlError> {
        let mut reference = self.parse_fk_ref()?;
        reference.repeated = col.references.is_some();
        col.references = Some(reference);
        Ok(())
    }

    pub(super) fn parse_fk_ref(&mut self) -> Result<ForeignKeyRef, SqlError> {
        let table = self.parse_object_name()?;
        let columns = if self.eat_tok(&TokenKind::LParen) {
            let cols = self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            cols
        } else {
            Vec::new()
        };
        let mut on_delete = None;
        let mut on_update = None;
        while self.eat_kw("ON") {
            if self.eat_kw("DELETE") {
                on_delete = Some(self.parse_ref_action()?);
            } else if self.eat_kw("UPDATE") {
                on_update = Some(self.parse_ref_action()?);
            } else {
                return Err(self.unexpected());
            }
        }
        Ok(ForeignKeyRef {
            table,
            columns,
            on_delete,
            on_update,
            repeated: false,
        })
    }

    pub(super) fn parse_ref_action(&mut self) -> Result<ReferentialAction, SqlError> {
        if self.eat_kw("CASCADE") {
            Ok(ReferentialAction::Cascade)
        } else if self.eat_kw("SET") {
            if self.eat_kw("NULL") {
                Ok(ReferentialAction::SetNull)
            } else if self.eat_kw("DEFAULT") {
                Ok(ReferentialAction::SetDefault)
            } else {
                Err(self.unexpected())
            }
        } else if self.eat_kw("NO") {
            self.expect_kw("ACTION")?;
            Ok(ReferentialAction::NoAction)
        } else {
            Err(self.unexpected())
        }
    }

    pub(super) fn parse_table_constraint(&mut self) -> Result<TableConstraint, SqlError> {
        let name = if self.eat_kw("CONSTRAINT") {
            Some(self.parse_new_name()?)
        } else {
            None
        };

        if self.eat_kw("PRIMARY") {
            self.expect_kw("KEY")?;
            let clustered = self.parse_clustering();
            self.expect_tok(&TokenKind::LParen)?;
            let (columns, descending) = self.parse_index_col_names()?;
            self.expect_tok(&TokenKind::RParen)?;
            let (ignore_dup_key, data_space) = self.parse_index_constraint_tail()?;
            Ok(TableConstraint::PrimaryKey { name, columns, clustered, descending, ignore_dup_key, data_space })
        } else if name.is_none() && self.eat_kw("INDEX") {
            self.parse_inline_index(None)
        } else if self.eat_kw("UNIQUE") {
            let clustered = self.parse_clustering();
            self.expect_tok(&TokenKind::LParen)?;
            let (columns, descending) = self.parse_index_col_names()?;
            self.expect_tok(&TokenKind::RParen)?;
            let (ignore_dup_key, data_space) = self.parse_index_constraint_tail()?;
            Ok(TableConstraint::Unique { name, columns, clustered, descending, ignore_dup_key, data_space })
        } else if self.eat_kw("FOREIGN") {
            self.expect_kw("KEY")?;
            self.expect_tok(&TokenKind::LParen)?;
            let columns = self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            self.expect_kw("REFERENCES")?;
            let references = self.parse_fk_ref()?;
            let _ = self.eat_not_for_replication();
            Ok(TableConstraint::ForeignKey {
                name,
                columns,
                references,
            })
        } else if self.eat_kw("CHECK") {
            let _ = self.eat_not_for_replication();
            self.expect_tok(&TokenKind::LParen)?;
            let expr = self.parse_condition()?;
            self.expect_tok(&TokenKind::RParen)?;
            Ok(TableConstraint::Check { name, expr })
        } else if self.eat_kw("DEFAULT") {
            let start = self.pos;
            let expr = self.parse_default_expr()?;
            let definition = self.definition(start, &expr);
            self.expect_kw("FOR")?;
            let column = self.parse_identifier()?;
            Ok(TableConstraint::Default { name, definition, column, expr })
        } else {
            Err(self.unexpected())
        }
    }

    /// The options of an index after the opening parenthesis. Return the
    /// value of IGNORE_DUP_KEY, the only option that changes any result.
    pub(super) fn parse_index_options(&mut self) -> Result<Option<bool>, SqlError> {
        let start = self.pos;
        self.skip_paren_contents()?;
        let end = std::mem::replace(&mut self.pos, start);
        let mut ignore_dup_key = None;
        while self.pos < end {
            if self.eat_kw("IGNORE_DUP_KEY") {
                self.expect_tok(&TokenKind::Eq)?;
                ignore_dup_key = Some(self.eat_kw("ON"));
            } else {
                self.advance();
            }
        }
        Ok(ignore_dup_key)
    }

    /// ON and the filegroup, or the partition scheme and its column.
    pub(super) fn parse_data_space(&mut self) -> Result<Option<DataSpace>, SqlError> {
        if !self.eat_kw("ON") {
            return Ok(None);
        }
        let name = self.parse_ident_or_string()?;
        let mut column = None;
        if self.eat_tok(&TokenKind::LParen) {
            column = Some(self.parse_identifier()?);
            self.expect_tok(&TokenKind::RParen)?;
        }
        Ok(Some(DataSpace { name, column }))
    }

    /// The clauses after the columns of a key. Return whether the key ignores
    /// the rows of an INSERT that repeat it, and where the key is.
    fn parse_index_constraint_tail(&mut self) -> Result<(bool, Option<DataSpace>), SqlError> {
        let mut ignore_dup_key = false;
        if self.eat_kw("WITH") {
            if self.eat_tok(&TokenKind::LParen) {
                ignore_dup_key = self.parse_index_options()? == Some(true);
            } else if self.eat_kw("FILLFACTOR") {
                self.expect_tok(&TokenKind::Eq)?;
                let _ = self.advance();
            }
        }
        let data_space = self.parse_data_space()?;
        if self.eat_kw("FILESTREAM_ON") {
            let _ = self.parse_ident_or_string()?;
        }
        Ok((ignore_dup_key, data_space))
    }

    /// An index inside a table declaration, after the word INDEX. A column that
    /// declares an index is its key, unless the index lists other columns.
    fn parse_inline_index(&mut self, column: Option<&str>) -> Result<TableConstraint, SqlError> {
        let name = self.parse_new_name()?;
        let unique = self.eat_kw("UNIQUE");
        let clustered = self.parse_clustering() == Some(true);
        if self.eat_kw("COLUMNSTORE") {
            let start = self.pos;
            let index = self.parse_columnstore(unique, clustered, name, ObjectName::from(Vec::new()))?;
            let filter = index.where_clause.is_some().then(|| self.filter_text(start));
            return Ok(TableConstraint::Index(Box::new(InlineIndex { index, column: column.map(str::to_owned), filter })));
        }
        let columns = match column {
            Some(column) if !self.check_tok(&TokenKind::LParen) =>
                vec![OrderByExpr { expr: Expr::Ident(column.to_owned()), asc: true }],
            _ => {
                self.expect_tok(&TokenKind::LParen)?;
                let columns = self.parse_order_by_list()?;
                self.expect_tok(&TokenKind::RParen)?;
                columns
            }
        };
        let mut included_columns = Vec::new();
        if clustered && self.check_kw("INCLUDE") {
            return Err(SqlError::new(10601, 15, 2, "Cannot specify included columns for a clustered index.").with_line(self.current_line()));
        }
        if self.eat_kw("INCLUDE") {
            self.expect_tok(&TokenKind::LParen)?;
            included_columns = self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
        }
        let (mut where_clause, mut filter) = (None, None);
        if self.eat_kw("WHERE") {
            let start = self.pos;
            where_clause = Some(self.parse_index_filter()?);
            filter = Some(self.slice_raw(start, self.pos));
        }
        let (ignore_dup_key, data_space) = self.parse_index_constraint_tail()?;
        Ok(TableConstraint::Index(Box::new(InlineIndex {
            index: CreateIndexStmt {
                clustered, name, table: ObjectName::from(Vec::new()), unique, columns, included_columns, where_clause,
                ignore_dup_key, data_space, kind: IndexKind::Rows, drop_existing: false,
            },
            column: column.map(str::to_owned),
            filter,
        })))
    }

    fn parse_clustering(&mut self) -> Option<bool> {
        if self.eat_kw("CLUSTERED") { Some(true) }
        else if self.eat_kw("NONCLUSTERED") { Some(false) }
        else { None }
    }

    fn parse_index_col_names(&mut self) -> Result<(Vec<String>, Vec<bool>), SqlError> {
        let mut cols = Vec::new();
        let mut descending = Vec::new();
        loop {
            cols.push(self.parse_new_name()?);
            descending.push(!self.eat_kw("ASC") && self.eat_kw("DESC"));
            if !self.eat_tok(&TokenKind::Comma) { break; }
        }
        Ok((cols, descending))
    }

    pub(super) fn parse_ident_list(&mut self) -> Result<Vec<String>, SqlError> {
        let mut cols = Vec::new();
        loop {
            cols.push(self.parse_new_name()?);
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        Ok(cols)
    }

    pub(super) fn parse_drop(&mut self) -> Result<Stmt, SqlError> {
        self.expect_kw("DROP")?;
        if self.eat_kw("DATABASE") {
            if self.eat_kw("ENCRYPTION") {
                self.expect_kw("KEY")?;
                return Ok(Stmt::DropDatabaseEncryptionKey);
            }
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
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_new_name()?;
            return Ok(Stmt::DropDatabase { name, if_exists });
        }
        if self.eat_kw("MASTER") || self.eat_kw("CERTIFICATE") || self.eat_kw("CREDENTIAL") || self.eat_kw("XML") {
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
        if self.eat_kw("COLUMN") {
            if self.eat_kw("MASTER") {
                self.expect_kw("KEY")?;
                let name = self.parse_new_name()?;
                return Ok(Stmt::DropColumnMasterKey { name });
            }
            self.expect_kw("ENCRYPTION")?;
            self.expect_kw("KEY")?;
            let name = self.parse_new_name()?;
            return Ok(Stmt::DropColumnEncryptionKey { name });
        }
        if self.eat_kw("SCHEMA") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_new_name()?;
            return Ok(Stmt::DropSchema { name, if_exists });
        }
        if self.eat_kw("LOGIN") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_new_name()?;
            return Ok(Stmt::DropLogin { name, if_exists });
        }
        if self.eat_kw("TABLE") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_object_name()?];
            while self.eat_tok(&TokenKind::Comma) {
                names.push(self.parse_object_name()?);
            }
            if names.len() == 1 {
                return Ok(Stmt::DropTable {
                    name: names.pop().expect("len 1"),
                    if_exists,
                });
            }
            return Ok(Stmt::DropTables { names, if_exists });
        }
        if self.eat_kw("VIEW") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_object_name()?];
            while self.eat_tok(&TokenKind::Comma) {
                names.push(self.parse_object_name()?);
            }
            if names.len() == 1 {
                return Ok(Stmt::DropView {
                    name: names.pop().expect("len 1"),
                    if_exists,
                });
            }
            return Ok(Stmt::BeginEnd(
                names
                    .into_iter()
                    .map(|name| Stmt::DropView { name, if_exists })
                    .collect(),
            ));
        }
        if self.eat_kw("PROCEDURE") || self.eat_kw("PROC") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_object_name()?];
            while self.eat_tok(&TokenKind::Comma) {
                names.push(self.parse_object_name()?);
            }
            if names.len() == 1 {
                return Ok(Stmt::DropProcedure {
                    name: names.pop().expect("len 1"),
                    if_exists,
                });
            }
            return Ok(Stmt::BeginEnd(
                names
                    .into_iter()
                    .map(|name| Stmt::DropProcedure { name, if_exists })
                    .collect(),
            ));
        }
        if self.eat_kw("FUNCTION") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![{
                let obj = self.parse_object_name()?;
                if self.eat_tok(&TokenKind::LParen) {
                    return Err(self.unexpected());
                }
                obj
            }];
            while self.eat_tok(&TokenKind::Comma) {
                let obj = self.parse_object_name()?;
                if self.eat_tok(&TokenKind::LParen) {
                    return Err(self.unexpected());
                }
                names.push(obj);
            }
            if names.len() == 1 {
                return Ok(Stmt::DropFunction {
                    name: names.pop().expect("len 1"),
                    if_exists,
                });
            }
            return Ok(Stmt::BeginEnd(
                names
                    .into_iter()
                    .map(|name| Stmt::DropFunction { name, if_exists })
                    .collect(),
            ));
        }
        if self.eat_kw("TRIGGER") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_object_name()?];
            while self.eat_tok(&TokenKind::Comma) {
                names.push(self.parse_object_name()?);
            }
            let scope = if self.eat_kw("ON") {
                Some(self.parse_trigger_scope()?)
            } else {
                None
            };
            if names.len() == 1 {
                return Ok(Stmt::DropTrigger {
                    name: names.pop().expect("len 1"),
                    if_exists,
                    scope,
                });
            }
            return Ok(Stmt::BeginEnd(
                names
                    .into_iter()
                    .map(|name| Stmt::DropTrigger {
                        name,
                        if_exists,
                        scope: scope.clone(),
                    })
                    .collect(),
            ));
        }
        if self.eat_kw("SEQUENCE") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_object_name()?];
            while self.eat_tok(&TokenKind::Comma) {
                names.push(self.parse_object_name()?);
            }
            let mut drops: Vec<_> = names.into_iter().map(|name| Stmt::DropSequence { name, if_exists }).collect();
            return Ok(if drops.len() == 1 { drops.remove(0) } else { Stmt::BeginEnd(drops.into()) });
        }
        if self.eat_kw("TYPE") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_type_name()?;
            return Ok(Stmt::DropType { name, if_exists });
        }
        if self.eat_kw("PARTITION") {
            if self.eat_kw("FUNCTION") {
                let name = self.parse_new_name()?;
                return Ok(Stmt::DropPartitionFunction { name });
            }
            if self.eat_kw("SCHEME") {
                let name = self.parse_new_name()?;
                return Ok(Stmt::DropPartitionScheme { name });
            }
            return Err(self.unexpected());
        }
        if self.eat_kw("SYNONYM") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_object_name()?];
            while self.eat_tok(&TokenKind::Comma) {
                names.push(self.parse_object_name()?);
            }
            let mut drops: Vec<_> = names.into_iter().map(|name| Stmt::DropSynonym { name, if_exists }).collect();
            return Ok(if drops.len() == 1 { drops.remove(0) } else { Stmt::BeginEnd(drops.into()) });
        }
        if self.eat_kw("DEFAULT") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_object_name()?];
            while self.eat_tok(&TokenKind::Comma) {
                names.push(self.parse_object_name()?);
            }
            let mut drops: Vec<_> = names.into_iter().map(|name| Stmt::DropDefault { name, if_exists }).collect();
            return Ok(if drops.len() == 1 { drops.remove(0) } else { Stmt::BeginEnd(drops.into()) });
        }
        if self.eat_kw("RULE") {
            let if_exists = self.parse_if_exists()?;
            let mut names = vec![self.parse_object_name()?];
            while self.eat_tok(&TokenKind::Comma) {
                names.push(self.parse_object_name()?);
            }
            let mut drops: Vec<_> = names.into_iter().map(|name| Stmt::DropRule { name, if_exists }).collect();
            return Ok(if drops.len() == 1 { drops.remove(0) } else { Stmt::BeginEnd(drops.into()) });
        }
        if self.eat_kw("MESSAGE") {
            self.expect_kw("TYPE")?;
            let name = self.parse_ident_or_string()?;
            return Ok(Stmt::DropMessageType { name });
        }
        if self.eat_kw("CONTRACT") {
            let name = self.parse_ident_or_string()?;
            return Ok(Stmt::DropContract { name });
        }
        if self.eat_kw("QUEUE") {
            let name = self.parse_object_name()?;
            return Ok(Stmt::DropQueue { name });
        }
        if self.eat_kw("SERVICE") {
            let name = self.parse_ident_or_string()?;
            return Ok(Stmt::DropService { name });
        }
        if self.eat_kw("USER") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_new_name()?;
            return Ok(Stmt::DropUser { name, if_exists });
        }
        if self.eat_kw("SYMMETRIC") {
            self.expect_kw("KEY")?;
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_new_name()?;
            let _ = self.eat_kw("REMOVE") && self.eat_kw("PROVIDER") && self.eat_kw("KEY");
            return Ok(Stmt::DropSymmetricKey { name, if_exists });
        }
        if self.eat_kw("ASYMMETRIC") {
            self.expect_kw("KEY")?;
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_new_name()?;
            let _ = self.eat_kw("REMOVE") && self.eat_kw("PROVIDER") && self.eat_kw("KEY");
            return Ok(Stmt::DropAsymmetricKey { name, if_exists });
        }
        if self.eat_kw("APPLICATION") {
            self.expect_kw("ROLE")?;
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_new_name()?;
            return Ok(Stmt::DropApplicationRole { name, if_exists });
        }
        if self.eat_kw("ROLE") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_new_name()?;
            return Ok(Stmt::DropRole { name, if_exists });
        }
        if self.eat_kw("SERVER") && self.eat_kw("ROLE") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_new_name()?;
            return Ok(Stmt::DropServerRole { name, if_exists });
        }
        if self.eat_kw("SECURITY") {
            self.expect_kw("POLICY")?;
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_object_name()?;
            return Ok(Stmt::DropSecurityPolicy { name, if_exists });
        }
        if self.eat_kw("FULLTEXT") {
            if self.eat_kw("CATALOG") {
                let name = self.parse_new_name()?;
                return Ok(Stmt::DropFullTextCatalog { name });
            }
            if self.eat_kw("INDEX") {
                self.expect_kw("ON")?;
                let table = self.parse_object_name()?;
                return Ok(Stmt::DropFullTextIndex { table });
            }
            return Err(self.unexpected());
        }
        if self.eat_kw("STATISTICS") {
            let mut targets = Vec::new();
            loop {
                let mut obj = self.parse_object_name()?;
                if obj.parts.len() < 2 {
                    return Err(SqlError::syntax(
                        "DROP STATISTICS requires <table>.<statistics_name>.",
                        1,
                    ));
                }
                let stat_name = obj.parts.pop().unwrap_or_default();
                targets.push((obj, stat_name));
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
            return Ok(Stmt::DropStatistics { targets });
        }
        if self.eat_kw("INDEX") {
            return self.parse_drop_index();
        }
        Err(self.unexpected())
    }

    pub(super) fn parse_if_exists(&mut self) -> Result<bool, SqlError> {
        if self.eat_kw("IF") {
            self.expect_kw("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(super) fn parse_view_def(&mut self, start_tok_idx: usize, write: ModuleWrite) -> Result<Stmt, SqlError> {
        let name = self.parse_object_name()?;
        self.module = Some(name.table_name().into());
        let columns = if self.eat_tok(&TokenKind::LParen) {
            let cols = self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            cols
        } else {
            Vec::new()
        };
        self.module_options("VIEW")?;
        self.expect_kw("AS")?;
        self.body.start = Some(self.pos);
        let query = Box::new(self.parse_subquery()?.into_relation());
        let check_option = self.check_kw("WITH") && self.check_kw_at(1, "CHECK");
        if check_option {
            self.advance();
            self.expect_kw("CHECK")?;
            self.expect_kw("OPTION")?;
        }
        let raw_sql = self.module_text(start_tok_idx);
        Ok(Stmt::CreateView(CreateViewStmt {
            name,
            check_option,
            write,
            columns,
            query,
            raw_sql,
        }))
    }

    pub(super) fn parse_formal_parameters(&mut self) -> Result<Vec<ProcParam>, SqlError> {
        self.parse_formal_parameters_inner(false)
    }

    pub(super) fn parse_formal_parameters_inner(&mut self, is_dynamic_params: bool) -> Result<Vec<ProcParam>, SqlError> {
        let mut params = Vec::new();
        loop {
            let Some(Token { kind: TokenKind::Var(pname), .. }) = self.peek() else {
                return Err(self.unexpected());
            };
            let pname = pname.clone();
            self.advance();
            self.mark_variable(Role::Parameter);
            let _ = self.eat_kw("AS");
            let mut is_cursor = false;
            let (sql_type, table_type) = if self.eat_kw("CURSOR") {
                is_cursor = true;
                self.body.variables += 1;
                if is_dynamic_params {
                    if self.check_kw("VARYING") || self.check_kw_at(1, "VARYING") {
                        return Err(SqlError::new(
                            10725,
                            15,
                            1,
                            "Cannot use the VARYING option in a DECLARE, CREATE AGGREGATE or CREATE FUNCTION statement.",
                        ).with_line(self.current_line()));
                    }
                } else if !(self.check_kw("VARYING") && (self.check_kw_at(1, "OUTPUT") || self.check_kw_at(1, "OUT"))) {
                    self.note(self.pos, SqlError::new(1051, 15, 2,
                        "Cursor parameters in a stored procedure must be declared with OUTPUT and VARYING options, and they must be specified in the order CURSOR VARYING OUTPUT."));
                    if self.check_kw_at(1, "VARYING") {
                        self.advance();
                    }
                }
                let _ = self.eat_kw("VARYING");
                (SqlType::NVarChar(None), None)
            } else {
                let saved = self.pos;
                let place = self.variable_place(&pname);
                match self.type_in(place, Self::parse_sql_type) {
                    Ok(ty) => (ty, None),
                    Err(error) if is_type_size_error(&error) => return Err(error),
                    Err(_) => {
                        self.pos = saved;
                        (SqlType::NVarChar(None), Some(self.parse_object_name()?))
                    }
                }
            };
            if !is_cursor {
                let _ = self.eat_kw("VARYING");
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                } else {
                    let _ = self.eat_kw("NULL");
                }
            }
            let default = if !is_cursor && self.eat_tok(&TokenKind::Eq) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            let mut is_output = self.eat_kw("OUTPUT") || self.eat_kw("OUT");
            let is_readonly = self.eat_kw("READONLY");
            if !is_output {
                is_output = self.eat_kw("OUTPUT") || self.eat_kw("OUT");
            }
            params.push(ProcParam {
                name: pname,
                sql_type,
                default,
                is_output,
                table_type,
                is_readonly,
                is_cursor,
            });
            if !self.eat_tok(&TokenKind::Comma) {
                break;
            }
        }
        Ok(params)
    }

    pub(super) fn parse_procedure_def(&mut self, start_tok_idx: usize, write: ModuleWrite) -> Result<Stmt, SqlError> {
        let name = self.parse_object_name()?;
        self.module = Some(name.table_name().into());
        self.body.returns_value = true;
        let has_parens = self.eat_tok(&TokenKind::LParen);
        let mut params = Vec::new();
        if has_parens || matches!(self.peek(), Some(Token { kind: TokenKind::Var(_), .. })) {
            if !(has_parens && self.check_tok(&TokenKind::RParen)) {
                params = self.parse_formal_parameters()?;
            }
            if has_parens {
                self.expect_tok(&TokenKind::RParen)?;
            }
        }
        self.check_parameter_count("CREATE PROCEDURE", params.len());
        self.module_options("PROCEDURE")?;
        self.expect_kw("AS")?;
        self.body.start = Some(self.pos);
        let body = if self.is_block_begin() {
            {
                let line = self.current_line();
                StmtList::single(self.parse_begin()?, line)
            }
        } else {
            self.parse_stmt_list(true)?
        };
        let raw_sql = self.module_text(start_tok_idx);
        Ok(Stmt::CreateProcedure(CreateProcedureStmt {
            name,
            write,
            execute_as: self.execute_as.take(),
            params,
            body,
            raw_sql,
        }))
    }

    pub(super) fn parse_function_def(&mut self, start_tok_idx: usize, write: ModuleWrite) -> Result<Stmt, SqlError> {
        let name = self.parse_object_name()?;
        self.module = Some(name.table_name().into());
        self.expect_tok(&TokenKind::LParen)?;
        let mut params = Vec::new();
        if !self.check_tok(&TokenKind::RParen) {
            loop {
                let Some(Token { kind: TokenKind::Var(pname), .. }) = self.peek() else {
                    return Err(self.unexpected());
                };
                let pname = pname.clone();
                self.advance();
                self.mark_variable(Role::Parameter);
                let _ = self.eat_kw("AS");
                if self.check_kw("CURSOR") {
                    return Err(SqlError::new(10725, 15, 1,
                        "Cannot use the VARYING option in a DECLARE, CREATE AGGREGATE or CREATE FUNCTION statement.")
                        .with_line(self.current_line()));
                }
                let place = self.variable_place(&pname);
                let sql_type = self.type_in(place, Self::parse_sql_type_or_alias)?;
                let _ = self.eat_kw("VARYING");
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                } else {
                    let _ = self.eat_kw("NULL");
                }
                let default = if self.eat_tok(&TokenKind::Eq) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                let is_readonly = self.eat_kw("READONLY");
                params.push(ProcParam {
                    name: pname,
                    sql_type,
                    default,
                    is_output: false,
                    table_type: None,
                    is_readonly,
                    is_cursor: false,
                });
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect_tok(&TokenKind::RParen)?;
        self.check_parameter_count("CREATE FUNCTION", params.len());
        self.expect_kw("RETURNS")?;
        let mut null_on_null_input = false;
        let kind = if self.eat_kw("TABLE") {
            self.module_options("FUNCTION")?;
            if self.execute_as.is_some() {
                return Err(invalid_module_option("FUNCTION", 1));
            }
            self.eat_kw("AS");
        self.body.start = Some(self.pos);
            self.expect_kw("RETURN")?;
            let query = if self.eat_tok(&TokenKind::LParen) {
                let q = Box::new(self.parse_subquery()?);
                self.expect_tok(&TokenKind::RParen)?;
                q
            } else {
                Box::new(self.parse_subquery()?)
            };
            FunctionKind::InlineTable { query: Box::new(query.into_relation()) }
        } else if matches!(self.peek(), Some(Token { kind: TokenKind::Var(_), .. })) {
            let return_var = match self.advance() {
                Some(Token {
                    kind: TokenKind::Var(v),
                    ..
                }) => v.clone(),
                _ => unreachable!(),
            };
            self.mark_variable(Role::Parameter);
            self.expect_kw("TABLE")?;
            let body_start = self.pos;
            let (columns, constraints, _) = self.parse_table_body()?;
            let has_named = columns.iter().any(|c| {
                c.pk_constraint_name.is_some()
                    || c.uq_constraint_name.is_some()
                    || c.check_constraint_name.is_some()
                    || c.fk_constraint_name.is_some()
                    || c.default_metadata.as_ref().is_some_and(|d| d.name.is_some())
            }) || constraints.iter().any(|c| match c {
                TableConstraint::PrimaryKey { name, .. }
                | TableConstraint::Unique { name, .. }
                | TableConstraint::Check { name, .. }
                | TableConstraint::ForeignKey { name, .. } => name.is_some(),
                _ => false,
            });
            if has_named
                && let Some(at) = (body_start..self.pos).find(|&i| {
                    matches!(&self.tokens[i].kind, TokenKind::Ident(w) if w.eq_ignore_ascii_case("CONSTRAINT"))
                })
            {
                self.pos = at;
                return Err(self.unexpected());
            }
            self.module_options("FUNCTION")?;
            let _ = self.eat_kw("AS");
            self.body.start = Some(self.pos);
            let body = if self.is_block_begin() {
                {
                let line = self.current_line();
                StmtList::single(self.parse_begin()?, line)
            }
            } else {
                self.parse_stmt_list(true)?
            };
            FunctionKind::MultiStatementTable {
                return_var,
                columns,
                constraints,
                body,
            }
        } else {
            let return_type = self.parse_sql_type_or_alias()?;
            null_on_null_input = self.module_options("FUNCTION")?;
            let _ = self.eat_kw("AS");
            self.body.start = Some(self.pos);
            self.body.returns_value = true;
            let body = if self.is_block_begin() {
                {
                let line = self.current_line();
                StmtList::single(self.parse_begin()?, line)
            }
            } else {
                self.parse_stmt_list(true)?
            };
            FunctionKind::Scalar { return_type, body }
        };
        let raw_sql = self.module_text(start_tok_idx);
        Ok(Stmt::CreateFunction(CreateFunctionStmt {
            name,
            write,
            execute_as: self.execute_as.take(),
            params,
            kind,
            null_on_null_input,
            raw_sql,
        }))
    }

    pub(super) fn parse_trigger_scope(&mut self) -> Result<TriggerScope, SqlError> {
        if self.eat_kw("DATABASE") {
            Ok(TriggerScope::Database)
        } else if self.eat_kw("ALL") {
            self.expect_kw("SERVER")?;
            Ok(TriggerScope::AllServer)
        } else {
            Ok(TriggerScope::Table(self.parse_object_name()?))
        }
    }

    pub(super) fn parse_trigger_def(&mut self, start_tok_idx: usize, write: ModuleWrite) -> Result<Stmt, SqlError> {
        let name = self.parse_object_name()?;
        self.module = Some(name.table_name().into());
        self.expect_kw("ON")?;
        let scope = self.parse_trigger_scope()?;
        let table = match &scope {
            TriggerScope::Table(t) => t.clone(),
            TriggerScope::Database => ObjectName::single("DATABASE"),
            TriggerScope::AllServer => ObjectName::single("ALL SERVER"),
        };
        self.module_options("TRIGGER")?;
        let mut is_instead_of = false;
        if self.eat_kw("AFTER") || self.eat_kw("FOR") {
            // accepted
        } else if self.eat_kw("INSTEAD") {
            self.expect_kw("OF")?;
            is_instead_of = true;
        } else {
            return Err(self.unexpected());
        }
        let mut events = Vec::new();
        let mut ddl_events = Vec::new();
        let mut seen_ins = false;
        let mut seen_upd = false;
        let mut seen_del = false;
        loop {
            if matches!(scope, TriggerScope::Table(_)) {
                if self.eat_kw("INSERT") {
                    if seen_ins {
                        return Err(SqlError::new(
                            1034,
                            15,
                            1,
                            "Syntax error: Duplicate specification of the action \"INSERT\" in the trigger declaration.",
                        ));
                    }
                    seen_ins = true;
                    events.push(TriggerEvent::Insert);
                } else if self.eat_kw("UPDATE") {
                    if seen_upd {
                        return Err(SqlError::new(
                            1034,
                            15,
                            1,
                            "Syntax error: Duplicate specification of the action \"UPDATE\" in the trigger declaration.",
                        ));
                    }
                    seen_upd = true;
                    events.push(TriggerEvent::Update);
                } else if self.eat_kw("DELETE") {
                    if seen_del {
                        return Err(SqlError::new(
                            1034,
                            15,
                            1,
                            "Syntax error: Duplicate specification of the action \"DELETE\" in the trigger declaration.",
                        ));
                    }
                    seen_del = true;
                    events.push(TriggerEvent::Delete);
                } else {
                    return Err(self.unexpected());
                }
            } else {
                let ev_name = self.parse_identifier()?.to_ascii_uppercase();
                ddl_events.push(ev_name);
            }
            if !self.eat_tok(&TokenKind::Comma) {
                break;
            }
        }
        let _ = self.eat_not_for_replication();
        self.module_options("TRIGGER")?;
        self.expect_kw("AS")?;
        self.body.start = Some(self.pos);
        let body = if self.is_block_begin() {
            {
                let line = self.current_line();
                StmtList::single(self.parse_begin()?, line)
            }
        } else {
            self.parse_stmt_list(true)?
        };
        let raw_sql = self.module_text(start_tok_idx);
        // A trigger is in the schema of its table.
        let mut name = name;
        if matches!(scope, TriggerScope::Table(_)) && name.parts.len() == 1
            && let Some(schema) = table.schema_name().filter(|schema| !schema.is_empty())
        {
            name.parts.insert(0, schema.to_owned());
        }
        Ok(Stmt::CreateTrigger(CreateTriggerStmt {
            name,
            write,
            execute_as: self.execute_as.take(),
            table,
            scope,
            events,
            ddl_events,
            is_instead_of,
            body,
            raw_sql,
        }))
    }


}
