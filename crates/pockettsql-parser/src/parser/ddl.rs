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
            let name = self.parse_identifier()?;
            loop {
                if self.eat_kw("CONTAINMENT") {
                    if self.eat_tok(&TokenKind::Eq) {
                        let _ = self.parse_identifier()?;
                    }
                } else if self.eat_kw("COLLATE") {
                    let _ = self.parse_identifier()?;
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
            return Ok(Stmt::CreateDatabase { name });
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
            return Ok(Stmt::CreateSchema { name, elements });
        }
        if !or_alter && self.eat_kw("LOGIN") {
            let name = self.parse_identifier()?;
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
            let name = self.parse_identifier()?;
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
            let name = self.parse_identifier()?;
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
            let name = self.parse_identifier()?;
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
                let name = self.parse_identifier()?;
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
            let name = self.parse_identifier()?;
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
        if !or_alter && self.eat_kw("TYPE") {
            let name = self.parse_object_name()?;
            if self.eat_kw("FROM") {
                let base_type = self.parse_sql_type_or_alias()?;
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
                let name = self.parse_identifier()?;
                self.expect_tok(&TokenKind::LParen)?;
                let input_type = self.parse_sql_type_or_alias()?;
                self.expect_tok(&TokenKind::RParen)?;
                self.expect_kw("AS")?;
                self.expect_kw("RANGE")?;
                let range_right = if self.eat_kw("RIGHT") {
                    true
                } else {
                    let _ = self.eat_kw("LEFT");
                    false
                };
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
                let name = self.parse_identifier()?;
                self.expect_kw("AS")?;
                self.expect_kw("PARTITION")?;
                let function_name = self.parse_identifier()?;
                let _all = self.eat_kw("ALL");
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
            let mut cache: Option<i64> = None;
            loop {
                if self.eat_kw("AS") {
                    let _ = self.parse_sql_type()?;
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
                        cache = Some(self.parse_i64_lit()?);
                    } else {
                        cache = None;
                    }
                } else if self.eat_kw("NO") {
                    if self.eat_kw("CYCLE") {
                        cycle = false;
                    } else if self.eat_kw("MINVALUE") {
                        min_value = None;
                    } else if self.eat_kw("MAXVALUE") {
                        max_value = None;
                    } else if self.eat_kw("CACHE") {
                        cache = None;
                    } else {
                        self.advance();
                    }
                } else {
                    break;
                }
            }
            return Ok(Stmt::CreateSequence {
                name,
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
            let name = self.parse_identifier()?;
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
                let name = self.parse_identifier()?;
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
            let name = self.parse_identifier()?;
            let mut login = None;
            if self.eat_kw("FOR") {
                self.expect_kw("LOGIN")?;
                login = Some(self.parse_identifier()?);
            } else if self.eat_kw("WITHOUT") {
                self.expect_kw("LOGIN")?;
            }
            while self.eat_kw("WITH") {
                while !self.is_stmt_end() {
                    self.advance();
                }
            }
            return Ok(Stmt::CreateUser { name, login });
        }
        if !or_alter && self.eat_kw("APPLICATION") {
            self.expect_kw("ROLE")?;
            let name = self.parse_identifier()?;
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
            let name = self.parse_identifier()?;
            if self.eat_kw("AUTHORIZATION") {
                let _ = self.parse_identifier()?;
            }
            return Ok(Stmt::CreateRole { name });
        }
        if !or_alter && self.eat_kw("SERVER") && self.eat_kw("ROLE") {
            let name = self.parse_identifier()?;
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
            let name = self.parse_identifier()?;
            self.expect_kw("ON")?;
            let table = self.parse_object_name()?;
            self.expect_tok(&TokenKind::LParen)?;
            let columns = self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            let where_clause = if self.eat_kw("WHERE") {
                Some(self.parse_expr()?)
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
        if self.eat_kw("INDEX") {
            let name = self.parse_identifier()?;
            self.expect_kw("ON")?;
            let table = self.parse_object_name()?;
            self.expect_tok(&TokenKind::LParen)?;
            let columns = self.parse_order_by_list()?;
            self.expect_tok(&TokenKind::RParen)?;
            let mut included_columns = Vec::new();
            if self.eat_kw("INCLUDE") {
                self.expect_tok(&TokenKind::LParen)?;
                while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                    included_columns.push(self.parse_identifier()?);
                    if !self.eat_tok(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect_tok(&TokenKind::RParen)?;
            }
            let where_clause = if self.eat_kw("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            if self.eat_kw("WITH") {
                if self.eat_tok(&TokenKind::LParen) {
                    let mut depth = 1usize;
                    while depth > 0 && !self.is_eof() {
                        if self.check_tok(&TokenKind::LParen) {
                            depth += 1;
                        } else if self.check_tok(&TokenKind::RParen) {
                            depth -= 1;
                        }
                        self.advance();
                    }
                } else {
                    loop {
                        let _ = self.parse_identifier()?;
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
            if self.eat_kw("ON") {
                let _ = self.parse_identifier()?;
                if self.eat_tok(&TokenKind::LParen) {
                    let _ = self.parse_identifier()?;
                    let _ = self.eat_tok(&TokenKind::RParen);
                }
            }
            return Ok(Stmt::CreateIndex(CreateIndexStmt {
                clustered,
                name,
                table,
                unique,
                columns,
                included_columns,
                where_clause,
            }));
        }

        Err(self.unexpected())
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn parse_table_body(
        &mut self,
    ) -> Result<(Vec<ColumnDef>, Vec<TableConstraint>, Option<(String, String)>), SqlError> {
        self.expect_tok(&TokenKind::LParen)?;
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        let mut period_system_time = None;

        loop {
            if self.check_tok(&TokenKind::RParen) {
                break;
            }
            if self.check_kw("PERIOD") && self.check_kw_at(1, "FOR") && self.check_kw_at(2, "SYSTEM_TIME") {
                self.advance(); // PERIOD
                self.advance(); // FOR
                self.advance(); // SYSTEM_TIME
                self.expect_tok(&TokenKind::LParen)?;
                let start_col = self.parse_identifier()?;
                self.expect_tok(&TokenKind::Comma)?;
                let end_col = self.parse_identifier()?;
                self.expect_tok(&TokenKind::RParen)?;
                period_system_time = Some((start_col, end_col));
            } else if self.check_kw("CONSTRAINT")
                || self.check_kw("PRIMARY")
                || self.check_kw("UNIQUE")
                || self.check_kw("FOREIGN")
                || self.check_kw("CHECK")
                || self.check_kw("INDEX")
            {
                constraints.push(self.parse_table_constraint()?);
            } else {
                columns.push(self.parse_column_def()?);
                constraints.append(&mut self.column_indexes);
            }
            if !self.eat_tok(&TokenKind::Comma) && !self.check_kw("CONSTRAINT") {
                break;
            }
        }
        self.expect_tok(&TokenKind::RParen)?;
        Ok((columns, constraints, period_system_time))
    }

    pub(super) fn parse_system_versioning_with(&mut self) -> Result<(bool, Option<ObjectName>), SqlError> {
        let mut enabled = false;
        let mut history_table = None;
        if self.eat_kw("WITH") && self.eat_tok(&TokenKind::LParen) {
            while !self.check_tok(&TokenKind::RParen) && !self.is_eof() {
                if self.eat_kw("SYSTEM_VERSIONING") {
                    self.expect_tok(&TokenKind::Eq)?;
                    enabled = self.eat_kw("ON");
                    if !enabled {
                        let _ = self.eat_kw("OFF");
                    }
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
                } else {
                    self.advance();
                }
                let _ = self.eat_tok(&TokenKind::Comma);
            }
            self.expect_tok(&TokenKind::RParen)?;
        }
        Ok((enabled, history_table))
    }

    pub(super) fn parse_create_table(&mut self) -> Result<CreateTableStmt, SqlError> {
        let name = self.parse_object_name()?;
        let (columns, constraints, period_system_time) = self.parse_table_body()?;
        let (system_versioning, history_table) = self.parse_system_versioning_with()?;
        let mut filegroup = None;
        loop {
            if self.eat_kw("ON") {
                filegroup = Some(self.parse_identifier()?);
            } else if self.eat_kw("TEXTIMAGE_ON") || self.eat_kw("FILESTREAM_ON") {
                let _ = self.parse_ident_or_string()?;
            } else {
                break;
            }
        }

        Ok(CreateTableStmt {
            name,
            columns,
            constraints,
            period_system_time,
            system_versioning,
            history_table,
            filegroup,
        })
    }

    pub(super) fn parse_column_def(&mut self) -> Result<ColumnDef, SqlError> {
        let name = self.parse_new_name()?;
        if self.eat_kw("AS") {
            let start = self.pos;
            let computed = if self.eat_tok(&TokenKind::LParen) {
                let expr = self.parse_expr()?;
                self.expect_tok(&TokenKind::RParen)?;
                expr
            } else {
                self.parse_expr()?
            };
            let definition = self.slice_raw(start, self.pos);
            let persisted = self.eat_kw("PERSISTED");
            let nullable = if self.eat_kw("NOT") {
                self.expect_kw("NULL")?;
                Some(false)
            } else if self.eat_kw("NULL") {
                Some(true)
            } else {
                None
            };
            return Ok(ColumnDef {
                name,
                sql_type: SqlType::NVarChar(None),
                nullable,
                identity: None,
                default: None,
                is_primary_key: false,
                is_unique: false,
                references: None,
                collation: None,
                computed_expr: Some(computed),
                default_metadata: None,
                computed_definition: Some(definition),
                persisted,
                check_expr: None,
                is_row_start: false,
                is_row_end: false,
                masking_function: None,
                encrypted_with: None,
                fk_constraint_name: None,
                check_constraint_name: None,
                pk_clustered: None,
                uq_clustered: false,
                pk_constraint_name: None,
                uq_constraint_name: None,
            });
        }
        let sql_type = if name.eq_ignore_ascii_case("TIMESTAMP")
            && (matches!(
                self.peek().map(|t| &t.kind),
                Some(TokenKind::Comma | TokenKind::RParen)
            ) || self.check_kw("NULL")
                || self.check_kw("NOT"))
        {
            SqlType::RowVersion
        } else {
            self.parse_sql_type_or_alias()?
        };
        let mut col = ColumnDef {
            name,
            sql_type,
            nullable: None,
            identity: None,
            default: None,
            is_primary_key: false,
            is_unique: false,
            references: None,
            collation: None,
            computed_expr: None,
            default_metadata: None,
            computed_definition: None,
            persisted: false,
            check_expr: None,
            is_row_start: false,
            is_row_end: false,
            masking_function: None,
            encrypted_with: None,
            fk_constraint_name: None,
            check_constraint_name: None,
            pk_clustered: None,
            uq_clustered: false,
            pk_constraint_name: None,
            uq_constraint_name: None,
        };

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
                col.collation = Some(self.parse_identifier()?);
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
                let cname = self.parse_identifier()?;
                if self.eat_kw("PRIMARY") {
                    self.expect_kw("KEY")?;
                    let clustered = self.parse_clustering();
                    if self.check_tok(&TokenKind::LParen) {
                        self.pos = saved;
                        break;
                    }
                    col.is_primary_key = true;
                    col.pk_clustered = clustered;
                    col.pk_constraint_name = Some(cname);
                    self.skip_index_constraint_tail()?;
                } else if self.eat_kw("UNIQUE") {
                    let clustered = self.parse_clustering();
                    if self.check_tok(&TokenKind::LParen) {
                        self.pos = saved;
                        break;
                    }
                    col.is_unique = true;
                    col.uq_clustered = clustered.unwrap_or(false);
                    col.uq_constraint_name = Some(cname);
                    self.skip_index_constraint_tail()?;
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
                    col.check_expr = Some(self.parse_expr()?);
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
            } else if self.eat_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                col.pk_clustered = self.parse_clustering();
                col.is_primary_key = true;
                self.skip_index_constraint_tail()?;
            } else if self.eat_kw("UNIQUE") {
                col.uq_clustered = self.parse_clustering().unwrap_or(false);
                col.is_unique = true;
                self.skip_index_constraint_tail()?;
            } else if self.eat_kw("CHECK") {
                let _ = self.eat_not_for_replication();
                self.expect_tok(&TokenKind::LParen)?;
                col.check_expr = Some(self.parse_expr()?);
                self.expect_tok(&TokenKind::RParen)?;
            } else if self.eat_kw("FOREIGN") {
                self.expect_kw("KEY")?;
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
                let _ = self.eat_kw("HIDDEN");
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
        let definition = self.default_definition(start, &expr);
        col.default_metadata = Some(Box::new(DefaultMetadata { with_values: false, name, definition, repeated: col.default.is_some() }));
        col.default = Some(expr);
        Ok(())
    }

    // Metadata is T-SQL. Never reverse-engineer it from storage SQL.
    fn default_definition(&self, start: usize, expr: &Expr) -> String {
        fn render(expr: &Expr) -> Option<String> {
            match expr {
                Expr::Null => Some("NULL".into()),
                Expr::Int(n) | Expr::Float(n) => Some(format!("({n})")),
                Expr::Money(n) => Some(format!("(${n})")),
                Expr::Unary { op: UnaryOp::Minus, expr } => match expr.as_ref() {
                    Expr::Int(n) | Expr::Float(n) => Some(format!("(-{n})")),
                    Expr::Money(n) => Some(format!("($-{n})")),
                    _ => None,
                },
                Expr::String { value, is_unicode } => {
                    let prefix = if *is_unicode { "N" } else { "" };
                    Some(format!("{prefix}'{}'", value.replace('\'', "''")))
                }
                Expr::FunctionCall { name, args, .. } if args.is_empty() && name.parts.len() == 1 =>
                    Some(format!("{}()", name.table_name().to_ascii_lowercase())),
                Expr::BinaryOp { left, op, right } => {
                    let symbol = match op {
                        BinaryOp::Add => "+", BinaryOp::Sub => "-", BinaryOp::Mul => "*",
                        BinaryOp::Div => "/", BinaryOp::Mod => "%", _ => return None,
                    };
                    let operand = |e: &Expr| render(e).map(|sql| if matches!(e, Expr::BinaryOp { .. }) {
                        format!("({sql})")
                    } else { sql });
                    Some(format!("{}{symbol}{}", operand(left)?, operand(right)?))
                }
                _ => None,
            }
        }
        match render(expr) {
            Some(sql) => format!("({sql})"),
            None => {
                let raw = self.slice_raw(start, self.pos);
                if raw.starts_with('(') { raw } else { format!("({raw})") }
            }
        }
    }

    pub(super) fn parse_default_expr(&mut self) -> Result<Expr, SqlError> {
        if self.eat_tok(&TokenKind::LParen) {
            let e = self.parse_expr()?;
            self.expect_tok(&TokenKind::RParen)?;
            Ok(e)
        } else {
            let op = if self.eat_tok(&TokenKind::Minus) {
                UnaryOp::Minus
            } else if self.eat_tok(&TokenKind::Plus) {
                UnaryOp::Plus
            } else {
                return self.parse_primary();
            };
            Ok(Expr::Unary { op, expr: Box::new(self.parse_primary()?) })
        }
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
            Some(self.parse_identifier()?)
        } else {
            None
        };

        if self.eat_kw("PRIMARY") {
            self.expect_kw("KEY")?;
            let clustered = self.parse_clustering();
            self.expect_tok(&TokenKind::LParen)?;
            let (columns, descending) = self.parse_index_col_names()?;
            self.expect_tok(&TokenKind::RParen)?;
            self.skip_index_constraint_tail()?;
            Ok(TableConstraint::PrimaryKey { name, columns, clustered, descending })
        } else if name.is_none() && self.eat_kw("INDEX") {
            self.parse_inline_index(None)
        } else if self.eat_kw("UNIQUE") {
            let clustered = self.parse_clustering();
            self.expect_tok(&TokenKind::LParen)?;
            let (columns, descending) = self.parse_index_col_names()?;
            self.expect_tok(&TokenKind::RParen)?;
            self.skip_index_constraint_tail()?;
            Ok(TableConstraint::Unique { name, columns, clustered, descending })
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
            let expr = self.parse_expr()?;
            self.expect_tok(&TokenKind::RParen)?;
            Ok(TableConstraint::Check { name, expr })
        } else if self.eat_kw("DEFAULT") {
            let start = self.pos;
            let expr = self.parse_default_expr()?;
            let definition = self.default_definition(start, &expr);
            self.expect_kw("FOR")?;
            let column = self.parse_identifier()?;
            Ok(TableConstraint::Default { name, definition, column, expr })
        } else {
            Err(self.unexpected())
        }
    }

    pub(super) fn skip_index_constraint_tail(&mut self) -> Result<(), SqlError> {
        if self.eat_kw("WITH") {
            if self.eat_tok(&TokenKind::LParen) {
                self.skip_paren_contents()?;
            } else if self.eat_kw("FILLFACTOR") {
                self.expect_tok(&TokenKind::Eq)?;
                let _ = self.advance();
            }
        }
        if self.eat_kw("ON") {
            let _ = self.parse_ident_or_string()?;
            if self.eat_tok(&TokenKind::LParen) {
                self.skip_paren_contents()?;
            }
        }
        if self.eat_kw("FILESTREAM_ON") {
            let _ = self.parse_ident_or_string()?;
        }
        Ok(())
    }

    /// An index inside a table declaration, after the word INDEX. A column that
    /// declares an index is its key, unless the index lists other columns.
    fn parse_inline_index(&mut self, column: Option<&str>) -> Result<TableConstraint, SqlError> {
        let name = self.parse_identifier()?;
        let unique = self.eat_kw("UNIQUE");
        let clustered = self.parse_clustering() == Some(true);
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
        if self.eat_kw("INCLUDE") {
            self.expect_tok(&TokenKind::LParen)?;
            included_columns = self.parse_ident_list()?;
            self.expect_tok(&TokenKind::RParen)?;
        }
        let (mut where_clause, mut filter) = (None, None);
        if self.eat_kw("WHERE") {
            let start = self.pos;
            where_clause = Some(self.parse_expr()?);
            filter = Some(self.slice_raw(start, self.pos));
        }
        self.skip_index_constraint_tail()?;
        Ok(TableConstraint::Index(Box::new(InlineIndex {
            index: CreateIndexStmt {
                clustered, name, table: ObjectName { parts: Vec::new() }, unique, columns, included_columns, where_clause,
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
            cols.push(self.parse_identifier()?);
            descending.push(!self.eat_kw("ASC") && self.eat_kw("DESC"));
            if !self.eat_tok(&TokenKind::Comma) { break; }
        }
        Ok((cols, descending))
    }

    pub(super) fn parse_ident_list(&mut self) -> Result<Vec<String>, SqlError> {
        let mut cols = Vec::new();
        loop {
            cols.push(self.parse_identifier()?);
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
            let name = self.parse_identifier()?;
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
                let name = self.parse_identifier()?;
                return Ok(Stmt::DropColumnMasterKey { name });
            }
            self.expect_kw("ENCRYPTION")?;
            self.expect_kw("KEY")?;
            let name = self.parse_identifier()?;
            return Ok(Stmt::DropColumnEncryptionKey { name });
        }
        if self.eat_kw("SCHEMA") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            return Ok(Stmt::DropSchema { name, if_exists });
        }
        if self.eat_kw("LOGIN") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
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
                    self.expect_tok(&TokenKind::RParen)?;
                }
                obj
            }];
            while self.eat_tok(&TokenKind::Comma) {
                let obj = self.parse_object_name()?;
                if self.eat_tok(&TokenKind::LParen) {
                    self.expect_tok(&TokenKind::RParen)?;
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
            let name = self.parse_object_name()?;
            return Ok(Stmt::DropType { name, if_exists });
        }
        if self.eat_kw("PARTITION") {
            if self.eat_kw("FUNCTION") {
                let name = self.parse_identifier()?;
                return Ok(Stmt::DropPartitionFunction { name });
            }
            if self.eat_kw("SCHEME") {
                let name = self.parse_identifier()?;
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
            let name = self.parse_identifier()?;
            return Ok(Stmt::DropUser { name, if_exists });
        }
        if self.eat_kw("SYMMETRIC") {
            self.expect_kw("KEY")?;
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            let _ = self.eat_kw("REMOVE") && self.eat_kw("PROVIDER") && self.eat_kw("KEY");
            return Ok(Stmt::DropSymmetricKey { name, if_exists });
        }
        if self.eat_kw("ASYMMETRIC") {
            self.expect_kw("KEY")?;
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            let _ = self.eat_kw("REMOVE") && self.eat_kw("PROVIDER") && self.eat_kw("KEY");
            return Ok(Stmt::DropAsymmetricKey { name, if_exists });
        }
        if self.eat_kw("APPLICATION") {
            self.expect_kw("ROLE")?;
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            return Ok(Stmt::DropApplicationRole { name, if_exists });
        }
        if self.eat_kw("ROLE") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            return Ok(Stmt::DropRole { name, if_exists });
        }
        if self.eat_kw("SERVER") && self.eat_kw("ROLE") {
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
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
                let name = self.parse_identifier()?;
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
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_identifier()?;
            let table = if self.eat_kw("ON") {
                Some(self.parse_object_name()?)
            } else {
                None
            };
            return Ok(Stmt::DropIndex {
                name,
                table,
                if_exists,
            });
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
        if self.eat_kw("WITH") {
            loop {
                let _ = self.parse_identifier()?;
                if !self.eat_tok(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect_kw("AS")?;
        let query = Box::new(self.parse_subquery()?);
        if self.check_kw("WITH") && self.check_kw_at(1, "CHECK") {
            self.advance();
            self.expect_kw("CHECK")?;
            self.expect_kw("OPTION")?;
        }
        let raw_sql = self.module_text(start_tok_idx);
        Ok(Stmt::CreateView(CreateViewStmt {
            name,
            write,
            columns,
            query,
            raw_sql,
        }))
    }

    pub(super) fn parse_formal_parameters(&mut self) -> Result<Vec<ProcParam>, SqlError> {
        let mut params = Vec::new();
        loop {
            let pname = match self.advance() {
                Some(Token {
                    kind: TokenKind::Var(v),
                    ..
                }) => v.clone(),
                _ => return Err(self.unexpected()),
            };
            self.mark_variable(Role::Parameter);
            let _ = self.eat_kw("AS");
            let mut is_cursor = false;
            let (sql_type, table_type) = if self.eat_kw("CURSOR") {
                is_cursor = true;
                let _ = self.eat_kw("VARYING");
                (SqlType::NVarChar(None), None)
            } else {
                let saved = self.pos;
                match self.parse_sql_type() {
                    Ok(ty) => (ty, None),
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
        self.skip_module_with_options();
        self.expect_kw("AS")?;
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
                let pname = match self.advance() {
                    Some(Token {
                        kind: TokenKind::Var(v),
                        ..
                    }) => v.clone(),
                    _ => return Err(self.unexpected()),
                };
                self.mark_variable(Role::Parameter);
                let _ = self.eat_kw("AS");
                let sql_type = self.parse_sql_type_or_alias()?;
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
        self.expect_kw("RETURNS")?;
        let kind = if self.eat_kw("TABLE") {
            self.skip_module_with_options();
            self.expect_kw("AS")?;
            self.expect_kw("RETURN")?;
            let query = if self.eat_tok(&TokenKind::LParen) {
                let q = Box::new(self.parse_subquery()?);
                self.expect_tok(&TokenKind::RParen)?;
                q
            } else {
                Box::new(self.parse_subquery()?)
            };
            FunctionKind::InlineTable { query }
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
            let (columns, constraints, _) = self.parse_table_body()?;
            self.skip_module_with_options();
            let _ = self.eat_kw("AS");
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
            self.skip_module_with_options();
            let _ = self.eat_kw("AS");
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
            params,
            kind,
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
        self.skip_module_with_options();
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
        self.skip_module_with_options();
        self.expect_kw("AS")?;
        let body = if self.is_block_begin() {
            {
                let line = self.current_line();
                StmtList::single(self.parse_begin()?, line)
            }
        } else {
            self.parse_stmt_list(true)?
        };
        let raw_sql = self.module_text(start_tok_idx);
        Ok(Stmt::CreateTrigger(CreateTriggerStmt {
            name,
            write,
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
