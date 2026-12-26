//! Sequence objects: the counter that all sessions share, and the value that
//! one row of a statement gets from it.
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;
use rusqlite::Connection;

use super::{RuntimeSlot, tsql_udf_err};

/// The size that SQL Server uses for CACHE without a number.
pub const DEFAULT_CACHE: i64 = 50;

/// Database, schema and name.
pub type SequenceKey = (String, String, String);

pub fn sequence_key(db: &str, schema: &str, name: &str) -> SequenceKey {
    (db.to_ascii_lowercase(), schema.to_ascii_lowercase(), name.to_ascii_lowercase())
}

#[derive(Debug, Clone)]
pub struct SequenceState {
    pub current: i64,
    pub increment: i64,
    pub min_val: i64,
    pub max_val: i64,
    pub cycle: bool,
    pub started: bool,
    /// How many values one write to the catalog covers.
    pub cache: i64,
    /// The values that the catalog row still covers.
    covered: i64,
    saving: bool,
}

impl SequenceState {
    pub fn new(current: i64, increment: i64, min_val: i64, max_val: i64) -> Self {
        Self { current, increment, min_val, max_val, cycle: false, started: false,
            cache: DEFAULT_CACHE, covered: 0, saving: false }
    }

    pub fn with(self, cycle: bool, started: bool, cache: i64) -> Self {
        Self { cycle, started, cache, ..self }
    }

    fn following(&self, steps: i64) -> Option<i64> {
        let next = i128::from(self.current) + i128::from(self.increment) * i128::from(steps);
        i64::try_from(next).ok().filter(|v| (self.min_val..=self.max_val).contains(v))
    }

    pub fn is_exhausted(&self) -> bool {
        self.started && !self.cycle && self.following(1).is_none()
    }

    /// Nothing is left when the sequence has reached its limit.
    pub fn next_val(&mut self) -> Option<i64> {
        if !self.started {
            self.started = true;
        } else if let Some(next) = self.following(1) {
            self.current = next;
        } else if self.cycle {
            self.current = if self.increment >= 0 { self.min_val } else { self.max_val };
            self.covered = 0;
        } else {
            return None;
        }
        self.covered -= 1;
        Some(self.current)
    }

    fn needs_save(&self) -> bool {
        self.started && !self.saving && self.covered <= self.cache / 2
    }
}

/// The counters of an instance. A restart continues after the values that the
/// catalog covers, so an unclean stop leaves a gap but repeats no value.
#[derive(Debug, Default)]
pub struct Sequences {
    states: Mutex<HashMap<SequenceKey, SequenceState>>,
    unsaved: AtomicBool,
}

impl Sequences {
    pub fn get(&self, key: &SequenceKey) -> Option<SequenceState> {
        self.states.lock().get(key).cloned()
    }

    pub fn insert(&self, key: SequenceKey, state: SequenceState) {
        self.states.lock().insert(key, state);
    }

    pub fn remove(&self, key: &SequenceKey) {
        self.states.lock().remove(key);
    }

    pub fn forget_database(&self, db: &str) {
        self.states.lock().retain(|(of, _, _), _| of != db);
    }

    pub fn rename_database(&self, old: &str, new: &str) {
        let mut states = self.states.lock();
        let moved: Vec<_> = states.keys().filter(|(db, _, _)| db == old).cloned().collect();
        for key in moved {
            if let Some(state) = states.remove(&key) {
                states.insert((new.to_owned(), key.1, key.2), state);
            }
        }
    }

    fn next(&self, key: &SequenceKey, shown: &str) -> rusqlite::Result<i64> {
        let mut states = self.states.lock();
        let Some(state) = states.get_mut(key) else {
            return Err(rusqlite::Error::UserFunctionError(
                format!("Invalid sequence object name '{}.{}'.", key.1, key.2).into()));
        };
        let value = state.next_val().ok_or_else(|| rusqlite::Error::UserFunctionError(format!(
            "TSQL_ERR_11728_16_1:The sequence object '{shown}' has reached its minimum or maximum value. Restart the sequence object to allow new values to be generated.").into()))?;
        if state.needs_save() {
            self.unsaved.store(true, Ordering::Relaxed);
        }
        Ok(value)
    }

    pub fn has_unsaved(&self) -> bool {
        self.unsaved.load(Ordering::Relaxed)
    }

    /// Write the counters of one database that have used half of what the
    /// catalog covers. `exact` is for a clean stop, which leaves no gap.
    /// The lock is free during the write, because a statement that holds the
    /// storage can ask for a value.
    pub fn save(&self, db: &str, conn: &Connection, exact: bool) -> rusqlite::Result<()> {
        let mut pending = Vec::new();
        {
            let mut states = self.states.lock();
            let mut others = false;
            for (key, state) in states.iter_mut() {
                if key.0 != db {
                    others |= state.needs_save();
                    continue;
                }
                if !(state.needs_save() || exact && state.started) {
                    continue;
                }
                let mut ahead = if exact { 0 } else { state.cache };
                while ahead > 0 && state.following(ahead).is_none() {
                    ahead /= 2;
                }
                state.saving = true;
                pending.push((key.clone(), state.current, state.increment, ahead));
            }
            self.unsaved.store(others, Ordering::Relaxed);
        }
        let mut result = Ok(());
        for (key, current, increment, ahead) in pending {
            let written = conn.execute(
                "UPDATE __sys_sequences SET current_value = ?1, has_started = 1 WHERE name = ?2 COLLATE NOCASE
                   AND schema_id = (SELECT schema_id FROM __sys_schemas WHERE name = ?3 COLLATE NOCASE)",
                rusqlite::params![current + increment * ahead, key.2, key.1]);
            let mut states = self.states.lock();
            let Some(state) = states.get_mut(&key) else { continue };
            state.saving = false;
            match written {
                // Other sessions may have taken values during the write.
                Ok(_) => {
                    let used = (i128::from(state.current) - i128::from(current)) / i128::from(increment);
                    state.covered = if state.increment == increment && used >= 0 {
                        i64::try_from(i128::from(ahead) - used).unwrap_or(0)
                    } else { 0 };
                    if state.covered < 0 { self.unsaved.store(true, Ordering::Relaxed); }
                }
                Err(error) => {
                    self.unsaved.store(true, Ordering::Relaxed);
                    result = Err(error);
                }
            }
        }
        result
    }
}

/// The value that the current row of a statement has from one sequence.
#[derive(Default)]
struct RowValue {
    statement: u64,
    row: i64,
    sites: Vec<i64>,
    value: i64,
    ranked: Vec<i64>,
}

/// `tsql_next_seq(schema, name, site, row [, rank])`. Every reference in a
/// row gets the same value. A site that comes again belongs to the next row,
/// and so does another row of VALUES. With OVER the rank selects the value.
pub fn register(conn: &Connection, runtime: RuntimeSlot, sequences: Arc<Sequences>) -> rusqlite::Result<()> {
    let flags = rusqlite::functions::FunctionFlags::SQLITE_UTF8;
    let states = Arc::clone(&sequences);
    let session = runtime.clone();
    conn.create_scalar_function("tsql_sequence", 3, flags, move |ctx| {
        let key = session.with_read(|rt| sequence_key(&rt.db_name, &ctx.get::<String>(0).unwrap_or_default(), &ctx.get::<String>(1).unwrap_or_default()));
        let state = states.get(&key);
        Ok(state.and_then(|s| match ctx.get::<String>(2).as_deref() {
            Ok("current") => Some(s.current),
            Ok("exhausted") => Some(i64::from(s.is_exhausted())),
            _ => s.started.then_some(s.current),
        }))
    })?;
    let rows: Mutex<HashMap<SequenceKey, RowValue>> = Mutex::default();
    conn.create_scalar_function("tsql_next_seq", -1, flags, move |ctx| {
        let name: String = ctx.get(1)?;
        let schema_str = ctx.get_raw(0).as_str()?;
        let (key, statement) = runtime.with_read(|runtime| {
            if runtime.database_options.is_on(&runtime.db_name, "is_read_only") {
                return Err(tsql_udf_err(3906, 16, 1, format!("Failed to update database \"{}\" because the database is read-only.", runtime.db_name)));
            }
            Ok((sequence_key(&runtime.db_name, schema_str, &name), runtime.clock.statement_id()))
        })?;
        if ctx.len() < 4 {
            return sequences.next(&key, &name);
        }
        let (site, row) = (ctx.get::<i64>(2)?, ctx.get::<i64>(3)?);
        let mut rows = rows.lock();
        let used = rows.entry(key.clone()).or_default();
        if used.statement != statement {
            *used = RowValue { statement, ..RowValue::default() };
        }
        if ctx.len() > 4 {
            let rank = usize::try_from(ctx.get::<i64>(4)?).unwrap_or(1).max(1);
            while used.ranked.len() < rank {
                used.ranked.push(sequences.next(&key, &name)?);
            }
            return Ok(used.ranked[rank - 1]);
        }
        if used.sites.is_empty() || used.row != row || used.sites.contains(&site) {
            used.sites.clear();
            used.value = sequences.next(&key, &name)?;
            used.row = row;
        }
        used.sites.push(site);
        Ok(used.value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(conn: &Connection) -> i64 {
        conn.query_row("SELECT current_value FROM __sys_sequences", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn the_catalog_covers_every_value_that_was_given() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE __sys_schemas(schema_id INTEGER, name TEXT);
            CREATE TABLE __sys_sequences(schema_id INTEGER, name TEXT, current_value INTEGER, has_started INTEGER);
            INSERT INTO __sys_schemas VALUES(1,'dbo'); INSERT INTO __sys_sequences VALUES(1,'S',1,0);").unwrap();
        let sequences = Sequences::default();
        let key = sequence_key("db", "dbo", "s");
        sequences.insert(key.clone(), SequenceState::new(1, 3, 1, 1000));
        for _ in 0..330 {
            let value = sequences.next(&key, "s").unwrap();
            if sequences.has_unsaved() {
                sequences.save("db", &conn, false).unwrap();
            }
            assert!(stored(&conn) >= value);
        }
        sequences.save("db", &conn, true).unwrap();
        assert_eq!(stored(&conn), sequences.get(&key).unwrap().current);
        while sequences.next(&key, "s").is_ok() {}
        assert!(sequences.get(&key).unwrap().is_exhausted());
    }
}
