//! Rows of temporary tables that outlive a rollback in SQLite.
use rusqlite::{Connection, types::Value};

use crate::session::*;

struct Table {
    name: String,
    ddl: String,
    indexes: Vec<String>,
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
}

pub(in crate::session) struct TempCopy {
    tables: Vec<Table>,
    /// Whether these are all temporary tables of the session.
    complete: bool,
}

fn names(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    conn.prepare("SELECT name FROM sqlite_temp_master WHERE type='table' AND rootpage>0 AND name NOT LIKE 'sqlite!_%' ESCAPE '!'")?
        .query_map([], |r| r.get(0))?.collect()
}

fn definition(conn: &Connection, name: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT sql FROM sqlite_temp_master WHERE type='table' AND name=?1", [name], |r| r.get(0)).optional()
}

fn list(columns: &[String]) -> String {
    columns.iter().map(|c| sqlite_ident(c)).collect::<Vec<_>>().join(", ")
}

impl TempCopy {
    pub fn all(conn: &Connection) -> rusqlite::Result<Self> {
        let names = names(conn)?.into_iter().map(|name| (name, true));
        Ok(Self { complete: true, ..Self::of(conn, names)? })
    }

    /// Copy the named tables. The flag tells whether to keep the rows.
    pub fn of(conn: &Connection, names: impl IntoIterator<Item = (String, bool)>) -> rusqlite::Result<Self> {
        let mut tables = Vec::new();
        for (name, keep) in names {
            let Some(ddl) = definition(conn, &name)? else { continue };
            let indexes = conn.prepare("SELECT sql FROM sqlite_temp_master WHERE type='index' AND tbl_name=?1 AND sql IS NOT NULL")?
                .query_map([&name], |r| r.get(0))?.collect::<Result<_, _>>()?;
            // Generated columns cannot be written.
            let mut columns = conn.prepare("SELECT name FROM pragma_table_xinfo(?1, 'temp') WHERE hidden=0")?
                .query_map([&name], |r| r.get(0))?.collect::<Result<Vec<String>, _>>()?;
            let keyed: bool = conn.query_row("SELECT wr FROM pragma_table_list(?1) WHERE schema='temp'", [&name], |r| r.get(0))?;
            let rowid = ["rowid", "_rowid_", "oid"].into_iter().find(|id| !columns.iter().any(|c| c.eq_ignore_ascii_case(id)));
            if let Some(rowid) = rowid.filter(|_| !keyed) {
                columns.push(rowid.into());
            }
            let mut rows = Vec::new();
            if keep {
                let mut stmt = conn.prepare(&format!("SELECT {} FROM temp.{}", list(&columns), sqlite_ident(&name)))?;
                let mut found = stmt.query([])?;
                while let Some(row) = found.next()? {
                    rows.push((0..columns.len()).map(|i| row.get(i)).collect::<Result<_, _>>()?);
                }
            }
            tables.push(Table { name, ddl, indexes, columns, rows });
        }
        Ok(Self { tables, complete: false })
    }

    pub fn restore(self, conn: &Connection) -> rusqlite::Result<()> {
        if self.complete {
            for name in names(conn)? {
                if !self.tables.iter().any(|t| t.name == name) {
                    conn.execute_batch(&format!("DROP TABLE temp.{}", sqlite_ident(&name)))?;
                }
            }
        }
        for table in self.tables {
            let name = sqlite_ident(&table.name);
            if definition(conn, &table.name)?.as_ref() == Some(&table.ddl) {
                conn.execute_batch(&format!("DELETE FROM temp.{name}"))?;
            } else {
                // SQLite stores the text without TEMP. Running it as it is
                // would leave the table in the user's database.
                let ddl = table.ddl.replacen("CREATE TABLE", "CREATE TEMP TABLE", 1);
                conn.execute_batch(&format!("DROP TABLE IF EXISTS temp.{name}; {ddl}"))?;
                for index in &table.indexes {
                    conn.execute_batch(index)?;
                }
            }
            let places = vec!["?"; table.columns.len()].join(", ");
            let mut insert = conn.prepare(&format!("INSERT INTO temp.{name} ({}) VALUES ({places})", list(&table.columns)))?;
            for row in table.rows {
                insert.execute(rusqlite::params_from_iter(row))?;
            }
        }
        Ok(())
    }
}

impl Session {
    /// In WAL mode a transaction that has read cannot write any more once
    /// another session has committed. The rows that it depends on are locked,
    /// so it can start again as the writer, with its temporary tables and
    /// savepoints.
    /// Return false when this is not the reason why the statement failed.
    pub(in crate::session) fn restart_as_writer(&mut self) -> Result<bool, SqlError> {
        use rusqlite::TransactionState::{Read, Write};
        let state = |db: &str| self.conn.transaction_state(Some(db));
        let databases = || (0..).map_while(|i| self.conn.db_name(i).ok()).filter(|db| db != "temp");
        if !self.transaction.can_repeat_storage()
            || self.has_staged_ops()
            || self.cold().open_boundaries > 0
            || self.cold().trigger_depth > 0
            || self.cold().replica_boundary
            || self.isolation_level == IsolationLevel::Snapshot
            || !matches!(state("main"), Ok(Read))
            || databases().any(|db| !matches!(state(&db), Ok(s) if s != Write))
        {
            return Ok(false);
        }
        self.take_writer()?;
        // Only temporary tables have changed. Going back through the savepoints
        // shows what they were like at each of them.
        let last = TempCopy::all(&self.conn).map_err(|e| self.map_sqlite_err(e))?;
        let marks = 0..self.transaction.mark_count();
        let earlier = marks.clone().rev().map(|slot| {
            self.conn.execute_batch(&format!("ROLLBACK TO SAVEPOINT __pql_user_{slot}"))?;
            TempCopy::all(&self.conn)
        }).collect::<rusqlite::Result<Vec<_>>>();
        let ended = earlier.and_then(|earlier| self.conn.execute_batch("ROLLBACK").map(|()| earlier));
        let earlier = match ended {
            Ok(earlier) => earlier,
            Err(error) => {
                self.transaction.doom();
                return Err(self.map_sqlite_err(error));
            }
        };
        let writer = self.begin_storage(true, true);
        let restored = if writer.is_ok() { Ok(()) } else { self.begin_storage(false, false) }
            .and_then(|()| {
                for (slot, copy) in marks.zip(earlier.into_iter().rev()) {
                    copy.restore(&self.conn)?;
                    self.conn.execute_batch(&format!("SAVEPOINT __pql_user_{slot}"))?;
                }
                last.restore(&self.conn)
            });
        if let Err(error) = restored {
            self.transaction.doom();
            return Err(self.map_sqlite_err(error));
        }
        Ok(writer.is_ok())
    }
}
