//! AFTER triggers of the tables that a foreign key changes along with the
//! table of the statement. SQLite runs the referential actions. TEMP triggers
//! keep the rows, and the T-SQL triggers run after all rows are written.
use std::sync::atomic::Ordering;

use super::dml_triggers::handles_event;
use super::*;
use pockettsql_catalog::CascadeMeta;

/// The rows of one table, while the statement runs.
struct Watched {
    table: TableMeta,
    event: TriggerEvent,
    columns: Vec<String>,
    capture: String,
}

struct Changed {
    table: TableMeta,
    event: TriggerEvent,
    columns: Vec<String>,
    inserted: Vec<Vec<SqlValue>>,
    deleted: Vec<Vec<SqlValue>>,
}

/// The cascades of a statement that is about to write.
#[derive(Default)]
pub(crate) struct Cascades(Vec<Watched>);

/// The rows that the foreign keys have changed.
#[derive(Default)]
pub(crate) struct CascadedRows(Vec<Changed>);

fn event_of(cascade: &CascadeMeta) -> TriggerEvent {
    if cascade.deletes { TriggerEvent::Delete } else { TriggerEvent::Update }
}

impl Session {
    fn cascades_cached(&self, table: i64, event: TriggerEvent) -> Result<Vec<CascadeMeta>, SqlError> {
        let delete = event == TriggerEvent::Delete;
        if event == TriggerEvent::Insert || table <= 0 {
            return Ok(Vec::new());
        }
        if self.transaction.schema_changed() {
            return pockettsql_catalog::find_cascades(&self.conn, table, delete);
        }
        let version = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(version);
        if let Some(hit) = self.catalog_cache.inner.read().cascades.get(&(table, delete)) {
            return Ok(hit.to_vec());
        }
        let found = pockettsql_catalog::find_cascades(&self.conn, table, delete)?;
        let mut cache = self.catalog_cache.inner.write();
        if cache.schema_ver == version {
            cache.cascades.insert((table, delete), found.clone().into());
        }
        Ok(found)
    }

    /// The tables with a trigger for the change, in the order of the keys.
    fn cascades_with_triggers(&self, table: i64, event: TriggerEvent) -> Result<Vec<CascadeMeta>, SqlError> {
        let mut found = self.cascades_cached(table, event)?;
        let mut error = None;
        found.retain(|cascade| {
            let active = self.triggers_for_table_cached(cascade.object_id)
                .map(|all| all.iter().any(|t| !t.is_instead_of && handles_event(t, event_of(cascade))));
            active.unwrap_or_else(|e| { error = Some(e); false })
        });
        error.map_or(Ok(found), Err)
    }

    pub(super) fn cascade_fires_triggers(&self, table: i64) -> Result<bool, SqlError> {
        Ok(!self.cascades_with_triggers(table, TriggerEvent::Delete)?.is_empty()
            || !self.cascades_with_triggers(table, TriggerEvent::Update)?.is_empty())
    }

    /// Keep the rows that foreign keys change from here on.
    pub(crate) fn watch_cascades(&self, table: &TableMeta, events: &[TriggerEvent]) -> Result<Cascades, SqlError> {
        // MERGE can delete some rows of a table and update others.
        let mut found: Vec<Vec<CascadeMeta>> = Vec::new();
        for event in [TriggerEvent::Delete, TriggerEvent::Update].iter().filter(|e| events.contains(e)) {
            for cascade in self.cascades_with_triggers(table.object_id, *event)? {
                match found.iter_mut().find(|same| same[0].object_id == cascade.object_id) {
                    Some(same) if same.iter().any(|c| c.deletes == cascade.deletes) => {}
                    Some(same) => same.push(cascade),
                    None => found.push(vec![cascade]),
                }
            }
        }
        let mut watched = Vec::new();
        for mut same in found {
            same.sort_by_key(|c| !c.deletes);
            for cascade in same {
                let table = self.find_table_cached(&cascade.schema_name, &cascade.table_name)?
                    .ok_or_else(|| SqlError::internal("Missing table of a foreign key."))?;
                let event = event_of(&cascade);
                let key = table.storage_rowid()?;
                let capture = format!("__pql_fk_{}", uuid::Uuid::new_v4().simple());
                let columns: String = (0..table.columns.len()).map(|i| format!(", c{i}")).collect();
                let old: String = table.columns.iter().map(|c| format!(", OLD.{}", sqlite_ident(&c.name))).collect();
                let (when, row) = if cascade.deletes { ("AFTER DELETE", "OLD") } else { ("BEFORE UPDATE", "NEW") };
                // A row that frees its key for another row changes twice.
                let moved = if cascade.deletes { String::new() } else {
                    format!("UPDATE {capture} SET rid = NEW.{key} WHERE rid = OLD.{key} AND NEW.{key} <> OLD.{key};")
                };
                self.conn.execute_batch(&format!(
                    "CREATE TEMP TABLE {capture}(rid INTEGER PRIMARY KEY{columns});
                     CREATE TEMP TRIGGER {capture}_tr {when} ON {}
                     BEGIN {moved} INSERT INTO {capture} VALUES({row}.{key}{old}) ON CONFLICT(rid) DO NOTHING; END;",
                    sqlite_table_ref(&table.physical_name)
                )).map_err(|e| self.map_sqlite_err(e))?;
                watched.push(Watched { table, event, columns: cascade.columns, capture });
            }
        }
        Ok(Cascades(watched))
    }

    /// The statement has written its rows.
    pub(crate) fn cascaded_rows(&self, cascades: Cascades) -> Result<CascadedRows, SqlError> {
        let mut changed = Vec::new();
        for Watched { table, event, columns, capture } in cascades.0 {
            let width = table.columns.len();
            let before: Vec<String> = (0..width).map(|i| format!("d.c{i}")).collect();
            let sql = if event == TriggerEvent::Delete {
                format!("SELECT {} FROM temp.{capture} d ORDER BY d.rid", before.join(", "))
            } else {
                let after: String = table.columns.iter().map(|c| format!(", t.{}", sqlite_ident(&c.name))).collect();
                format!("SELECT {}{after} FROM temp.{capture} d CROSS JOIN {} t WHERE t.{}=d.rid ORDER BY d.rid",
                    before.join(", "), sqlite_table_ref(&table.physical_name), table.storage_rowid()?)
            };
            let (mut inserted, mut deleted) = (Vec::new(), Vec::new());
            {
                let mut stmt = self.conn.prepare(&sql).map_err(|e| self.map_sqlite_err(e))?;
                let mut rows = stmt.query([]).map_err(|e| self.map_sqlite_err(e))?;
                while let Some(row) = rows.next().map_err(|e| self.map_sqlite_err(e))? {
                    let image = |start: usize| table.columns.iter().enumerate().map(|(i, c)| {
                        sqlite_value_to_sql_value(row.get_ref(start + i).map_err(|e| self.map_sqlite_err(e))?, &c.sql_type)
                    }).collect::<Result<Vec<_>, SqlError>>();
                    deleted.push(image(0)?);
                    if event != TriggerEvent::Delete {
                        inserted.push(image(width)?);
                    }
                }
            }
            self.conn.execute_batch(&format!("DROP TRIGGER temp.{capture}_tr; DROP TABLE temp.{capture};"))
                .map_err(|e| self.map_sqlite_err(e))?;
            if !deleted.is_empty() {
                changed.push(Changed { table, event, columns, inserted, deleted });
            }
        }
        Ok(CascadedRows(changed))
    }

    /// The server starts with the table that it reached last. The triggers of
    /// the table in the statement come after these.
    pub(crate) fn fire_cascaded(&mut self, rows: CascadedRows, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let count = self.rowcount;
        for change in rows.0.iter().rev() {
            let written: usize = rows.0.iter().filter(|c| c.table.object_id == change.table.object_id).map(|c| c.deleted.len()).sum();
            self.rowcount = i32::try_from(written)
                .map_err(|_| SqlError::arithmetic_overflow("The row count exceeds INT."))?;
            self.fire_triggers_for_event_with_cols(
                &change.table, change.event, &change.inserted, &change.deleted, &change.columns, outputs)?;
        }
        self.rowcount = count;
        Ok(())
    }
}

impl CascadedRows {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
