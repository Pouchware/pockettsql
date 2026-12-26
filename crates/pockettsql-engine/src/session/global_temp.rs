//! Global temporary tables inside a transaction. The catalog of tempdb is in
//! another file, so a transaction cannot define a table there. Such a table
//! stays with the session until COMMIT, and nobody else sees it before. DDL on
//! a table that exists already moves it to the session in the same way.
use super::temp_alter::InitialRows;
use super::*;
use pockettsql_parser::{CreateIndexStmt, CreateTableStmt};

pub(super) fn is_global(name: &str) -> bool {
    name.starts_with("##")
}

impl Session {
    /// A temporary table that lives in this session.
    pub(super) fn is_own_temp(&self, name: &str) -> bool {
        name.starts_with('#') && (!is_global(name) || self.cold().temp_tables.contains_key(&name.name_key()))
    }

    pub(super) fn tempdb(&self) -> Result<Connection, SqlError> {
        let runtime = Arc::new(RwLock::new(SessionRuntimeInfo::new("tempdb", &self.runtime.read().login_name)));
        Ok(self.instance.open_database_connection("tempdb", runtime)?.1)
    }

    fn in_transaction(&self) -> bool {
        self.transaction.depth() > 0 || self.transaction.storage_active()
    }

    pub(super) fn public_global(&self, name: &str) -> Result<Option<TableMeta>, SqlError> {
        if self.is_dropped_global(name) {
            return Ok(None);
        }
        let Some(alias) = self.attach_external_db("tempdb")? else { return Ok(None) };
        pockettsql_catalog::schema::find_table_in_catalog(&self.conn, &alias, "dbo", name)
    }

    /// A table that this transaction has dropped or moved.
    pub(super) fn is_dropped_global(&self, name: &str) -> bool {
        self.cold().drops_globals && self.dropped_globals().iter().any(|dropped| dropped.same_name(name))
    }

    /// A rollback removes the names together with the storage.
    fn dropped_globals(&self) -> Vec<String> {
        self.conn.prepare("SELECT name FROM temp.__pql_dropped_globals")
            .and_then(|mut stmt| stmt.query_map([], |r| r.get(0))?.collect()).unwrap_or_default()
    }

    fn hide_global(&mut self, name: &str) -> Result<(), SqlError> {
        self.conn.execute_batch("CREATE TEMP TABLE IF NOT EXISTS __pql_dropped_globals(name TEXT PRIMARY KEY)")
            .and_then(|()| self.conn.execute("INSERT OR IGNORE INTO temp.__pql_dropped_globals VALUES(?1)", [name]))
            .map_err(|e| self.map_sqlite_err(e))?;
        self.cold_mut().drops_globals = true;
        Ok(())
    }

    /// Whether the session has to create the table itself.
    pub(super) fn keeps_new_global(&self, name: &str) -> Result<bool, SqlError> {
        if !is_global(name) || !self.in_transaction() {
            return Ok(false);
        }
        if self.public_global(name)?.is_some() {
            return Err(SqlError::object_already_exists(name));
        }
        Ok(true)
    }

    /// Drop a table in a transaction. Returns false if the caller has to do it.
    pub(super) fn drop_own_global(&mut self, name: &str) -> Result<bool, SqlError> {
        if self.is_own_temp(name) {
            self.drop_temp_table(name, false)?;
            return Ok(true);
        }
        if !self.in_transaction() || self.public_global(name)?.is_none() {
            return Ok(false);
        }
        self.hide_global(name)?;
        Ok(true)
    }

    /// Move a table to the session before DDL changes it in a transaction.
    pub(super) fn adopt_global(&mut self, name: &str) -> Result<(), SqlError> {
        if !is_global(name) || self.is_own_temp(name) || !self.in_transaction() {
            return Ok(());
        }
        let Some(table) = self.public_global(name)? else { return Ok(()) };
        let alias = self.attach_external_db("tempdb")?.unwrap_or_default();
        let (script, indexes) = self.describe_global(&alias, &table)?;
        let parsed = |sql: &str| pockettsql_parser::parse_batch(sql).map(|batch| batch.statements.first().cloned());
        let Some(Stmt::CreateTable(create)) = parsed(&script)? else {
            return Err(SqlError::internal("Unknown definition of a global temporary table."));
        };
        let rows = self.stored_rows(&format!("{}.{}", sqlite_ident(&alias), sqlite_ident(&table.physical_name)), &table, &create.columns)?;
        let last = self.last_identity_of(&alias, &table)?;
        self.hide_global(name)?;
        let own = self.create_temp_storage(&table.table_name, &create.columns, &create.constraints, InitialRows::Copied(&rows))?;
        self.set_last_identity_of("temp", &self.conn, &own, last)?;
        for index in indexes {
            let Some(Stmt::CreateIndex(index)) = parsed(&index)? else { continue };
            execute_create_index_on_meta(&self.conn, &own, &index, false)?;
            if let Some(known) = self.cold_mut().temp_definitions.get_mut(&own.physical_name) {
                known.indexes.push(index);
            }
        }
        self.refresh_temp_ignored_keys(&own)
    }

    /// The statements that create a table and its indexes.
    fn describe_global(&self, alias: &str, table: &TableMeta) -> Result<(String, Vec<String>), SqlError> {
        let fail = |e| self.map_sqlite_err(e);
        let at = sqlite_ident(alias);
        let quoted = |name: &str| format!("[{}]", name.replace(']', "]]"));
        let columns = self.conn.prepare(&format!(
            "SELECT c.computed_definition,
                    COALESCE((SELECT x.hidden = 3 FROM pragma_table_xinfo(?2, ?3) x WHERE x.name = c.name COLLATE NOCASE), 0), d.name, d.definition FROM {at}.__sys_columns c
             LEFT JOIN {at}.__view_sys_default_constraints d ON d.parent_object_id = c.object_id AND d.parent_column_id = c.column_id
             WHERE c.object_id = ?1 ORDER BY c.column_id"))
            .and_then(|mut stmt| stmt.query_map(rusqlite::params![table.object_id, table.physical_name, alias], |r| Ok((
                r.get::<_, Option<String>>(0)?, r.get::<_, bool>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?)))?
                .collect::<Result<Vec<_>, _>>()).map_err(fail)?;
        let mut parts = Vec::new();
        for (column, (computed, persisted, name, default)) in table.columns.iter().zip(columns) {
            let mut part = quoted(&column.name);
            if let Some(definition) = computed.filter(|_| column.is_computed) {
                part.push_str(&format!(" AS {definition}{}", if persisted { " PERSISTED" } else { "" }));
                parts.push(part);
                continue;
            }
            part.push_str(&format!(" {}", column.sql_type));
            if let Some(collation) = column.collation_name.as_ref().filter(|_| column.sql_type.is_string()) {
                part.push_str(&format!(" COLLATE {collation}"));
            }
            if column.is_identity {
                part.push_str(&format!(" IDENTITY({},{})", column.identity_seed, column.identity_increment));
            }
            part.push_str(if column.nullable { " NULL" } else { " NOT NULL" });
            if let (Some(name), Some(default)) = (name, default) {
                part.push_str(&format!(" CONSTRAINT {} DEFAULT {default}", quoted(&name)));
            }
            parts.push(part);
        }
        let mut stmt = self.conn.prepare(&format!(
            "SELECT name, is_unique, is_primary_key, is_unique_constraint, COALESCE(is_clustered, is_primary_key), ignore_dup_key,
                    tsql_filter, columns_json, index_id FROM {at}.__sys_indexes WHERE object_id = ?1 ORDER BY index_id")).map_err(fail)?;
        let mut rows = stmt.query([table.object_id]).map_err(fail)?;
        let mut indexes = Vec::new();
        while let Some(r) = rows.next().map_err(fail)? {
            let flag = |i: usize| r.get::<_, bool>(i).map_err(fail);
            let name = quoted(&r.get::<_, String>(0).map_err(fail)?);
            let id: i64 = r.get(8).map_err(fail)?;
            let named = self.conn.prepare(&format!(
                "SELECT c.name, i.is_descending_key, i.is_included_column FROM {at}.__view_sys_index_columns i
                 JOIN {at}.__sys_columns c ON c.object_id = i.object_id AND c.column_id = i.column_id
                 WHERE i.object_id = ?1 AND i.index_id = ?2 ORDER BY i.index_column_id"))
                .and_then(|mut stmt| stmt.query_map([table.object_id, id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?, r.get::<_, bool>(2)?)))?
                    .collect::<Result<Vec<_>, _>>()).map_err(fail)?;
            let keys = named.iter().filter(|c| !c.2).map(|c| quoted(&c.0) + if c.1 { " DESC" } else { "" }).collect::<Vec<_>>().join(",");
            let included = named.iter().filter(|c| c.2).map(|c| quoted(&c.0)).collect::<Vec<_>>().join(",");
            let kind = if flag(4)? { "CLUSTERED" } else { "NONCLUSTERED" };
            let with = if flag(5)? { " WITH (IGNORE_DUP_KEY = ON)" } else { "" };
            if flag(2)? || flag(3)? {
                let word = if flag(2)? { "PRIMARY KEY" } else { "UNIQUE" };
                parts.push(format!("CONSTRAINT {name} {word} {kind} ({keys}){with}"));
                continue;
            }
            let unique = if flag(1)? { "UNIQUE " } else { "" };
            let mut sql = format!("CREATE {unique}{kind} INDEX {name} ON {} ({keys})", quoted(&table.table_name));
            if !included.is_empty() {
                sql.push_str(&format!(" INCLUDE ({included})"));
            }
            if let Some(filter) = r.get::<_, Option<String>>(6).map_err(fail)? {
                sql.push_str(&format!(" WHERE {filter}"));
            }
            indexes.push(sql + with);
        }
        parts.extend(self.conn.prepare(&format!(
            "SELECT name, COALESCE(tsql_definition, definition) FROM {at}.__sys_check_constraints WHERE parent_object_id = ?1 ORDER BY object_id"))
            .and_then(|mut stmt| stmt.query_map([table.object_id], |r| Ok(format!(
                "CONSTRAINT {} CHECK ({})", quoted(&r.get::<_, String>(0)?), r.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>()).map_err(fail)?);
        Ok((format!("CREATE TABLE {} ({})", quoted(&table.table_name), parts.join(", ")), indexes))
    }

    /// The stored values in the order of `columns`. A computed column has none.
    fn stored_rows(&self, from: &str, table: &TableMeta, columns: &[ColumnDef]) -> Result<Vec<Vec<SqlValue>>, SqlError> {
        let fail = |e| self.map_sqlite_err(e);
        let list = table.columns.iter().map(|c| sqlite_ident(&c.name)).collect::<Vec<_>>().join(", ");
        let mut stmt = self.conn.prepare(&format!("SELECT {list} FROM {from} ORDER BY {}", table.storage_rowid()?)).map_err(fail)?;
        let mut rows = stmt.query([]).map_err(fail)?;
        let mut values = Vec::new();
        while let Some(row) = rows.next().map_err(fail)? {
            values.push(table.columns.iter().zip(columns).enumerate().filter(|(_, (_, declared))| declared.computed_expr.is_none())
                .map(|(i, (c, _))| sqlite_value_to_sql_value(row.get_ref(i).map_err(fail)?, &c.sql_type)).collect::<Result<_, _>>()?);
        }
        Ok(values)
    }

    fn last_identity_of(&self, schema: &str, table: &TableMeta) -> Result<Option<i64>, SqlError> {
        if !table.columns.iter().any(|c| c.is_identity) {
            return Ok(None);
        }
        let at = sqlite_ident(schema);
        let read = |sql: String, key: &dyn rusqlite::ToSql| self.conn.query_row(&sql, [key], |r| r.get::<_, i64>(0)).optional()
            .map_err(|e| self.map_sqlite_err(e));
        if table.custom_identity().is_some() {
            let states = if schema == "temp" { "__pql_temp_identity_state" } else { "__sys_identity_state" };
            return read(format!("SELECT last_value FROM {at}.{states} WHERE object_id = ?1"), &table.object_id);
        }
        read(format!("SELECT seq FROM {at}.sqlite_sequence WHERE name = ?1"), &table.physical_name)
    }

    fn set_last_identity_of(&self, schema: &str, conn: &Connection, table: &TableMeta, last: Option<i64>) -> Result<(), SqlError> {
        let Some(last) = last else { return Ok(()) };
        let result = if table.custom_identity().is_some() {
            let states = if schema == "temp" { "__pql_temp_identity_state" } else { "__sys_identity_state" };
            conn.execute(&format!("UPDATE {schema}.{states} SET last_value = ?1 WHERE object_id = ?2"), rusqlite::params![last, table.object_id])
        } else {
            conn.execute(&format!("DELETE FROM {schema}.sqlite_sequence WHERE name = ?1"), [&table.physical_name]).and_then(|_|
                conn.execute(&format!("INSERT INTO {schema}.sqlite_sequence(name, seq) VALUES(?1, ?2)"), rusqlite::params![table.physical_name, last]))
        };
        result.map(drop).map_err(|e| self.map_sqlite_err(e))
    }

    /// Give the tables of a committed transaction to all sessions.
    pub(super) fn publish_globals(&mut self) -> Result<(), SqlError> {
        let own: Vec<TableMeta> = self.cold().temp_tables.iter().filter(|(name, _)| is_global(name)).map(|(_, table)| table.clone()).collect();
        if own.is_empty() && !self.cold().drops_globals {
            return Ok(());
        }
        self.release_read_snapshot();
        let dropped = if std::mem::take(&mut self.cold_mut().drops_globals) { self.dropped_globals() } else { Vec::new() };
        self.conn.execute_batch("DROP TABLE IF EXISTS temp.__pql_dropped_globals").map_err(|e| self.map_sqlite_err(e))?;
        let mut waiting = Vec::with_capacity(own.len());
        for table in own {
            let super::temp_alter::TempDefinition { columns, constraints, indexes, .. } = self.temp_declaration(&table)?;
            let rows = self.stored_rows(&format!("temp.{}", sqlite_ident(&table.physical_name)), &table, &columns)?;
            let last = self.last_identity_of("temp", &table)?;
            let name = ObjectName::single(table.table_name.clone());
            let create = CreateTableStmt {
                name: name.clone(), columns, constraints, period_system_time: None, system_versioning: false,
                history_table: None, partitioned_on: None, filegroup: None, text_place: false,
            };
            let indexes: Vec<_> = indexes.into_iter().map(|index| CreateIndexStmt { table: name.clone(), ..index }).collect();
            waiting.push((create, rows, indexes, last));
            self.drop_temp_table(&table.table_name, true)?;
        }
        // Another session can write to tempdb at this moment.
        let tempdb = self.tempdb()?;
        pockettsql_catalog::schema::retry_locked(|| pockettsql_binder::ddl::atomic_ddl(&tempdb, || {
            for name in &dropped {
                execute_drop_table(&tempdb, &ObjectName::single(name.clone()), true)?;
            }
            for (create, rows, indexes, last) in &waiting {
                pockettsql_binder::ddl::create_table_with_initial_rows(&tempdb, create, rows)?;
                for index in indexes {
                    execute_create_index(&tempdb, index)?;
                }
                if let Some(public) = find_table(&tempdb, "dbo", create.name.table_name())? {
                    self.set_last_identity_of("main", &tempdb, &public, *last)?;
                }
            }
            Ok(())
        }))?;
        Ok(())
    }
}
