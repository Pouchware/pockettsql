//! MS-TDS 2.2.6.9. Parse the complete request before changing transaction state.
use crate::tokens::encode_envchange_bytes;
use pockettsql_engine::{IsolationLevel, Session};
use pockettsql_types::SqlError;

struct Begin {
    isolation: Option<IsolationLevel>,
    name: Option<String>,
}

enum Request {
    DtcAddress,
    Begin(Begin),
    Save(String),
    End {
        rollback: bool,
        name: Option<String>,
        next: Option<Begin>,
    },
}

fn invalid() -> SqlError {
    SqlError::internal("Invalid transaction manager request.")
}

fn byte(input: &mut &[u8]) -> Result<u8, SqlError> {
    let (value, rest) = input.split_first().ok_or_else(invalid)?;
    *input = rest;
    Ok(*value)
}

fn name(input: &mut &[u8]) -> Result<Option<String>, SqlError> {
    let len = usize::from(byte(input)?);
    if len == 0 {
        return Ok(None);
    }
    if len > 64 || !len.is_multiple_of(2) {
        return Err(invalid());
    }
    let (raw, rest) = input.split_at_checked(len).ok_or_else(invalid)?;
    let units = raw
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes);
    let value = char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .map_err(|_| invalid())?;
    if value.contains('\0') {
        return Err(invalid());
    }
    *input = rest;
    Ok(Some(value))
}

fn begin(input: &mut &[u8]) -> Result<Begin, SqlError> {
    let isolation = match byte(input)? {
        0 => None,
        1 => Some(IsolationLevel::ReadUncommitted),
        2 => Some(IsolationLevel::ReadCommitted),
        3 => Some(IsolationLevel::RepeatableRead),
        4 => Some(IsolationLevel::Serializable),
        5 => Some(IsolationLevel::Snapshot),
        _ => return Err(invalid()),
    };
    Ok(Begin {
        isolation,
        name: name(input)?,
    })
}

fn parse(body: &[u8]) -> Result<Request, SqlError> {
    let (kind, mut input) = body.split_first_chunk::<2>().ok_or_else(invalid)?;
    let request = match u16::from_le_bytes(*kind) {
        0 if input == [0, 0] => return Ok(Request::DtcAddress),
        5 => Request::Begin(begin(&mut input)?),
        kind @ (7 | 8) => {
            let name = name(&mut input)?;
            let next = match byte(&mut input)? {
                0 => None,
                1 => Some(begin(&mut input)?),
                _ => return Err(invalid()),
            };
            Request::End {
                rollback: kind == 8,
                name,
                next,
            }
        }
        9 => Request::Save(
            name(&mut input)?
                .ok_or_else(|| SqlError::new(3900, 16, 1, "Savepoint request with empty name."))?,
        ),
        _ => {
            return Err(SqlError::internal(
                "Unsupported transaction manager request.",
            ));
        }
    };
    if !input.is_empty() {
        return Err(invalid());
    }
    Ok(request)
}

use pockettsql_engine::session::transaction_events::{Change, Trace};

pub(crate) struct Notifications {
    active: bool,
    collation: Option<&'static pockettsql_types::CollationInfo>,
    database: String,
    events: std::iter::Peekable<std::vec::IntoIter<(usize, Change, [u8; 8])>>,
}

impl Default for Notifications {
    fn default() -> Self {
        Trace::default().into()
    }
}

impl From<Trace> for Notifications {
    fn from(trace: Trace) -> Self {
        Self {
            active: trace.initially_active,
            collation: trace.collation,
            database: trace.database,
            events: trace.events.into_iter().peekable(),
        }
    }
}

impl Notifications {
    pub fn enter_database(&self) {
        pockettsql_types::hierarchy::enter_database(&self.database);
    }

    /// Output parameters and variants have the collation of the database.
    pub fn enter_collation(&self) -> pockettsql_types::collation::DatabaseCollation {
        pockettsql_types::collation::DatabaseCollation::enter(
            self.collation.unwrap_or_else(pockettsql_types::CollationInfo::server))
    }

    pub fn emit(&mut self, buf: &mut Vec<u8>, position: usize) {
        while let Some((_, change, id)) = self.events.next_if(|e| e.0 <= position) {
            self.active = matches!(change, Change::Begin);
            match change {
                Change::Begin => encode_envchange_bytes(buf, 8, &id, &[]),
                Change::Commit => encode_envchange_bytes(buf, 9, &[], &id),
                Change::Rollback => encode_envchange_bytes(buf, 10, &[], &id),
            }
        }
    }

    pub fn pending(&mut self) -> bool {
        self.events.peek().is_some()
    }

    pub fn status(&self, flags: u16) -> u16 {
        flags | if self.active { 0x0004 } else { 0 }
    }
}

pub(crate) fn execute(s: &mut Session, body: &[u8]) -> Result<(), SqlError> {
    match parse(body)? {
        Request::DtcAddress => Ok(()),
        Request::Save(mark) => s.save_tx(&mark),
        Request::Begin(tx) => s.begin_named_tx(tx.name.as_deref(), tx.isolation),
        Request::End {
            rollback,
            name,
            next,
        } => {
            if rollback {
                s.rollback_tx(name.as_deref())?;
            } else {
                s.commit_tx()?;
            }
            if s.trancount() == 0
                && let Some(tx) = next
            {
                s.begin_named_tx(tx.name.as_deref(), tx.isolation)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_incomplete_prefix_and_trailing_byte_is_invalid() {
        for isolation in 0..=5 {
            for units in [vec![0x41_u16], vec![0xd83d, 0xde80], vec![0x5d; 32]] {
                let mut label = vec![u8::try_from(units.len() * 2).unwrap()];
                label.extend(units.into_iter().flat_map(u16::to_le_bytes));
                for mut packet in [
                    vec![5, 0, isolation],
                    vec![9, 0],
                    vec![7, 0, 0, 1, isolation],
                    vec![8, 0, 0, 1, isolation],
                ] {
                    packet.extend_from_slice(&label);
                    assert!(parse(&packet).is_ok());
                    for len in 0..packet.len() {
                        assert!(parse(&packet[..len]).is_err(), "{packet:?} at {len}");
                    }
                    packet.push(0);
                    assert!(parse(&packet).is_err());
                }
            }
        }
    }
}
