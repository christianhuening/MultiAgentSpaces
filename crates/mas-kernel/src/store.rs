use std::path::{Path, PathBuf};
use std::time::Duration;

use mas_core::{LogRecord, Result, SpaceError, Stored, Timestamp};
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::state::Effect;

const SCHEMA_VERSION: &str = "1";

/// Where the database lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// Gone when the kernel is dropped.
    Memory,
    File(PathBuf),
}

impl From<&Path> for Location {
    fn from(p: &Path) -> Self {
        Location::File(p.to_owned())
    }
}

/// SQLite: the log, the live tuples, and a few settings.
pub(crate) struct Store {
    db: Connection,
}

fn storage(e: rusqlite::Error) -> SpaceError {
    let message = match e.sqlite_error_code() {
        // Whoever has a space open keeps its database locked.
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
            "the database is in use by another process; perhaps a hub is running on it".into()
        }
        _ => format!("storage: {e}"),
    };
    SpaceError::internal(message)
}

fn encode<T: Serialize>(v: &T) -> Result<String> {
    serde_json::to_string(v).map_err(|e| SpaceError::internal(format!("encoding: {e}")))
}

fn decode<T: DeserializeOwned>(text: &str) -> Result<T> {
    serde_json::from_str(text).map_err(|e| SpaceError::internal(format!("corrupt record: {e}")))
}

/// SQLite integers are signed. Ids and revisions count up from 1 and never get there.
fn signed(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

impl Store {
    pub fn open(location: &Location, space_id: &str) -> Result<Store> {
        let db = match location {
            Location::Memory => Connection::open_in_memory(),
            Location::File(path) => Connection::open(path),
        }
        .map_err(storage)?;
        db.busy_timeout(Duration::from_secs(2)).map_err(storage)?;
        // The exclusive lock keeps a second kernel off the same file.
        db.execute_batch(
            "PRAGMA locking_mode = EXCLUSIVE;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS log (
                 rev       INTEGER PRIMARY KEY,
                 principal TEXT,
                 idem      TEXT,
                 record    TEXT NOT NULL
             );
             CREATE UNIQUE INDEX IF NOT EXISTS log_idem ON log (principal, idem)
                 WHERE idem IS NOT NULL;
             CREATE TABLE IF NOT EXISTS live (
                 id    INTEGER PRIMARY KEY,
                 space TEXT NOT NULL,
                 kind  TEXT NOT NULL,
                 dead  INTEGER NOT NULL,
                 tuple TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             COMMIT;",
        )
        .map_err(storage)?;
        let store = Store { db };
        for (key, wanted) in [("schema", SCHEMA_VERSION), ("space_id", space_id)] {
            match store.meta(key)? {
                None => store.set_meta(key, wanted)?,
                Some(found) if found == wanted => {}
                Some(found) => {
                    return Err(SpaceError::invalid(format!(
                        "the database has {key} \"{found}\", expected \"{wanted}\""
                    )))
                }
            }
        }
        Ok(store)
    }

    /// Opens the database of an existing space for reading and returns the space's
    /// identifier.
    pub fn open_existing(path: &Path) -> Result<(Store, String)> {
        // Reading the write-ahead log of a kernel that was killed takes write access.
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let db = Connection::open_with_flags(path, flags).map_err(storage)?;
        db.busy_timeout(Duration::from_secs(2)).map_err(storage)?;
        db.execute_batch("PRAGMA query_only = ON; PRAGMA locking_mode = EXCLUSIVE;")
            .map_err(storage)?;
        let store = Store { db };
        match store.meta("schema")? {
            Some(schema) if schema == SCHEMA_VERSION => {}
            other => {
                return Err(SpaceError::invalid(format!(
                    "the database has schema {other:?}, expected \"{SCHEMA_VERSION}\""
                )))
            }
        }
        let space_id = store.meta("space_id")?;
        let space_id = space_id.ok_or_else(|| SpaceError::invalid("not a space's database"))?;
        Ok((store, space_id))
    }

    fn meta(&self, key: &str) -> Result<Option<String>> {
        self.db
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()
            .map_err(storage)
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        set_meta(&self.db, key, value).map_err(storage)
    }

    /// When the kernel was last known to be running.
    pub fn heartbeat(&self) -> Result<Option<Timestamp>> {
        self.meta("heartbeat")?
            .map(|v| {
                v.parse()
                    .map(Timestamp)
                    .map_err(|_| SpaceError::internal("corrupt heartbeat"))
            })
            .transpose()
    }

    pub fn set_heartbeat(&self, now: Timestamp) -> Result<()> {
        self.set_meta("heartbeat", &now.0.to_string())
    }

    /// Writes one commit: the record, the rows it changes and the heartbeat.
    pub fn append(&mut self, record: &LogRecord, effects: &[Effect]) -> Result<()> {
        let text = encode(record)?;
        let tx = self.db.transaction().map_err(storage)?;
        tx.prepare_cached("INSERT INTO log (rev, principal, idem, record) VALUES (?1, ?2, ?3, ?4)")
            .and_then(|mut q| {
                q.execute(params![
                    signed(record.rev),
                    record.principal,
                    record.idem,
                    text
                ])
            })
            .map_err(storage)?;
        for (id, row) in effects {
            match row {
                Some(s) => {
                    let text = encode(s)?;
                    tx.prepare_cached(
                        "INSERT OR REPLACE INTO live (id, space, kind, dead, tuple)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                    )
                    .and_then(|mut q| {
                        q.execute(params![
                            signed(*id),
                            s.tuple.space,
                            s.tuple.kind,
                            s.envelope.dead,
                            text
                        ])
                    })
                }
                None => tx
                    .prepare_cached("DELETE FROM live WHERE id = ?1")
                    .and_then(|mut q| q.execute([signed(*id)])),
            }
            .map_err(storage)?;
        }
        set_meta(&tx, "heartbeat", &record.at.0.to_string()).map_err(storage)?;
        tx.commit().map_err(storage)
    }

    /// All live rows, in id order.
    pub fn live(&self) -> Result<Vec<Stored>> {
        let mut q = self
            .db
            .prepare("SELECT tuple FROM live ORDER BY id")
            .map_err(storage)?;
        let mut rows = q.query([]).map_err(storage)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(storage)? {
            out.push(decode(row.get_ref(0).and_then(text).map_err(storage)?)?);
        }
        Ok(out)
    }

    pub fn last_record(&self) -> Result<Option<LogRecord>> {
        self.record_where("ORDER BY rev DESC LIMIT 1", [])
    }

    pub fn by_idem(&self, principal: &str, idem: &str) -> Result<Option<LogRecord>> {
        self.record_where("WHERE principal = ?1 AND idem = ?2", [principal, idem])
    }

    fn record_where(&self, rest: &str, args: impl rusqlite::Params) -> Result<Option<LogRecord>> {
        self.db
            .prepare_cached(&format!("SELECT record FROM log {rest}"))
            .and_then(|mut q| q.query_row(args, |r| r.get::<_, String>(0)).optional())
            .map_err(storage)?
            .map(|text| decode(&text))
            .transpose()
    }

    /// Visits records with a revision above `from`, in order, until `visit` returns
    /// `false`.
    pub fn records(
        &self,
        from: u64,
        mut visit: impl FnMut(LogRecord) -> Result<bool>,
    ) -> Result<()> {
        let mut q = self
            .db
            .prepare_cached("SELECT record FROM log WHERE rev > ?1 ORDER BY rev")
            .map_err(storage)?;
        let mut rows = q.query([signed(from)]).map_err(storage)?;
        while let Some(row) = rows.next().map_err(storage)? {
            let record = decode(row.get_ref(0).and_then(text).map_err(storage)?)?;
            if !visit(record)? {
                break;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn raw(&self) -> &Connection {
        &self.db
    }
}

fn text(v: rusqlite::types::ValueRef<'_>) -> rusqlite::Result<&str> {
    v.as_str().map_err(rusqlite::Error::from)
}

fn set_meta(db: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    db.prepare_cached("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)")?
        .execute([key, value])?;
    Ok(())
}
