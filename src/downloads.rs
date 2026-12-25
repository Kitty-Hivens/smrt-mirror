//! How often each build has been asked for, counted by the mirror itself.
//!
//! A row is a pack, a version, a day and a reason, with a number beside them.
//! Nothing about who asked is taken or kept: not an address, not a client name,
//! not a time finer than the day. The count is therefore of requests and not of
//! people, and a repeated one counts again.
//!
//! In a file of its own rather than in either database beside it. The harvest
//! holds the registry's connection for as long as it writes, which would hold
//! up every install with it, and `accounts.db` is about people.

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS downloads (
    pack_id TEXT NOT NULL,
    version TEXT NOT NULL,
    day     TEXT NOT NULL,
    reason  TEXT NOT NULL CHECK (reason IN ('install', 'update', 'unknown')),
    count   INTEGER NOT NULL,
    PRIMARY KEY (pack_id, version, day, reason)
) WITHOUT ROWID;
";

/// Why a build was asked for, in the caller's own words.
///
/// A manifest is read to install a pack, and also to look at what is in one, to
/// repair an instance and to compare two builds. Only the caller knows which,
/// so one that does not say is `Unknown`: kept apart, and in no number the
/// mirror publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Install,
    Update,
    Unknown,
}

impl Reason {
    pub fn parse(said: Option<&str>) -> Self {
        match said.map(str::trim) {
            Some("install") => Self::Install,
            Some("update") => Self::Update,
            _ => Self::Unknown,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Update => "update",
            Self::Unknown => "unknown",
        }
    }
}

pub struct Downloads {
    conn: Mutex<Connection>,
}

impl Downloads {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let conn = Connection::open(path)
            .with_context(|| format!("opening downloads db at {}", path.display()))?;
        // NORMAL leaves the last few counts to a power cut and spares every
        // install a flush to disk.
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )
        .context("setting downloads pragmas")?;
        conn.execute_batch(SCHEMA)
            .context("creating the downloads table")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Run `f` off the async runtime -- the door for an `async fn`, since every
    /// method below is synchronous.
    pub async fn ask<T, F>(self: &Arc<Self>, f: F) -> Result<T>
    where
        F: FnOnce(&Self) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let me = self.clone();
        tokio::task::spawn_blocking(move || f(&me))
            .await
            .context("downloads task")?
    }

    pub fn count(&self, pack_id: &str, version: &str, reason: Reason) -> Result<()> {
        let day = time::OffsetDateTime::now_utc().date().to_string();
        self.lock().execute(
            "INSERT INTO downloads (pack_id, version, day, reason, count)
             VALUES (?1, ?2, ?3, ?4, 1)
             ON CONFLICT DO UPDATE SET count = count + 1",
            params![pack_id, version, day, reason.as_str()],
        )?;
        Ok(())
    }

    /// Downloads per pack. A pack nobody has said they downloaded is not in it.
    pub fn by_pack(&self) -> Result<HashMap<String, u64>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT pack_id, SUM(count) FROM downloads
             WHERE reason != 'unknown' GROUP BY pack_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The same for one pack's builds, by version.
    pub fn by_version(&self, pack_id: &str) -> Result<HashMap<String, u64>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT version, SUM(count) FROM downloads
             WHERE pack_id = ?1 AND reason != 'unknown' GROUP BY version",
        )?;
        let rows = stmt.query_map([pack_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn forget_pack(&self, pack_id: &str) -> Result<()> {
        self.lock()
            .execute("DELETE FROM downloads WHERE pack_id = ?1", [pack_id])?;
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("downloads mutex poisoned")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_said_is_counted_and_what_was_not_is_kept_apart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("downloads.db");
        let d = Downloads::open(&path).unwrap();
        for (pack, version, said) in [
            ("Create", "0.1.0", Some("install")),
            ("Create", "0.1.0", Some("install")),
            ("Create", "0.1.1", Some(" update ")),
            ("Create", "0.1.1", None),
            ("RPG", "0.1.0", None),
            ("RPG", "0.1.0", Some("curiosity")),
        ] {
            d.count(pack, version, Reason::parse(said)).unwrap();
        }
        drop(d);

        let d = Downloads::open(&path).unwrap();
        assert_eq!(d.by_pack().unwrap(), HashMap::from([("Create".into(), 3)]));
        assert_eq!(
            d.by_version("Create").unwrap(),
            HashMap::from([("0.1.0".into(), 2), ("0.1.1".into(), 1)])
        );
        assert!(d.by_version("RPG").unwrap().is_empty());
        let unsaid: u64 = d
            .lock()
            .query_row(
                "SELECT SUM(count) FROM downloads WHERE reason = 'unknown'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unsaid, 3);

        d.forget_pack("Create").unwrap();
        assert!(d.by_pack().unwrap().is_empty());
    }
}
