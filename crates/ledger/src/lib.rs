//! SQLite-backed record of which photo is published where.

mod import;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use contract::{Ledger, LedgerError, MatchReport, PublishedCopy, Replacement};
use rusqlite::{Connection, TransactionBehavior, params};

const SCHEMA_VERSION: u32 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS published_copies (
    image TEXT PRIMARY KEY,
    photo_uuid TEXT NOT NULL,
    album TEXT NOT NULL,
    url TEXT
);
CREATE INDEX IF NOT EXISTS idx_published_copies_photo_uuid
    ON published_copies (photo_uuid);
CREATE TABLE IF NOT EXISTS replacements (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    image TEXT NOT NULL,
    backup TEXT NOT NULL,
    started_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    finished_at TEXT
);
";

#[derive(Debug)]
pub(crate) struct MessageError(String);

impl fmt::Display for MessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MessageError {}

pub(crate) fn err(msg: impl Into<String>) -> LedgerError {
    Box::new(MessageError(msg.into()))
}

/// SQLite implementation of [`contract::Ledger`].
pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    /// Opens or creates the ledger database at `path`.
    ///
    /// Refuses databases with a `user_version` newer than this build understands.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LedgerError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let mut conn = Connection::open(path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;

        // Check user_version before mutating journal_mode or schema so we never
        // modify a file created by a newer schema version.
        let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(err(format!(
                "ledger schema version {version} is newer than supported version {SCHEMA_VERSION}"
            )));
        }

        let mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            conn.execute_batch("PRAGMA journal_mode = WAL;")?;
        }
        conn.execute_batch(
            "PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;",
        )?;

        if version == 0 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
            if version > SCHEMA_VERSION {
                return Err(err(format!(
                    "ledger schema version {version} is newer than supported version {SCHEMA_VERSION}"
                )));
            }
            if version == 0 {
                tx.execute_batch(SCHEMA_SQL)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            tx.commit()?;
        }

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock_conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>, LedgerError> {
        self.conn
            .lock()
            .map_err(|_| err("ledger connection lock poisoned"))
    }
}

impl Ledger for Store {
    fn copies_of(&self, photo_uuid: &str) -> Result<Vec<PublishedCopy>, LedgerError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT photo_uuid, album, image, url
             FROM published_copies
             WHERE photo_uuid = ?1
             ORDER BY album, image",
        )?;
        let rows = stmt.query_map([photo_uuid], |row| {
            Ok(PublishedCopy {
                photo_uuid: row.get(0)?,
                album: row.get(1)?,
                image: row.get(2)?,
                url: row.get(3)?,
            })
        })?;

        let mut copies = Vec::new();
        for row in rows {
            copies.push(row?);
        }
        Ok(copies)
    }

    fn published_photos(&self) -> Result<usize, LedgerError> {
        let conn = self.lock_conn()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT photo_uuid) FROM published_copies",
            [],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(count)?)
    }

    fn record(&self, copy: &PublishedCopy) -> Result<(), LedgerError> {
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT INTO published_copies (image, photo_uuid, album, url)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(image) DO UPDATE SET url = excluded.url",
            params![copy.image, copy.photo_uuid, copy.album, copy.url],
        )?;
        Ok(())
    }

    fn begin_replacement(&self, image: &str, backup: &Path) -> Result<Replacement, LedgerError> {
        let backup_str = backup
            .to_str()
            .ok_or_else(|| err("backup path is not valid UTF-8"))?;
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT INTO replacements (image, backup) VALUES (?1, ?2)",
            params![image, backup_str],
        )?;
        let id = conn.last_insert_rowid();
        Ok(Replacement {
            id,
            image: image.to_owned(),
            backup: PathBuf::from(backup_str),
            finished: None,
        })
    }

    fn finish_replacement(&self, id: i64) -> Result<(), LedgerError> {
        let conn = self.lock_conn()?;
        let updated = conn.execute(
            "UPDATE replacements
             SET finished_at = COALESCE(finished_at, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
             WHERE id = ?1",
            [id],
        )?;
        if updated == 0 {
            return Err(err(format!("unknown replacement id {id}")));
        }
        Ok(())
    }

    fn replacements(&self) -> Result<Vec<Replacement>, LedgerError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, image, backup, finished_at
             FROM replacements
             ORDER BY id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let backup: String = row.get(2)?;
            Ok(Replacement {
                id: row.get(0)?,
                image: row.get(1)?,
                backup: PathBuf::from(backup),
                finished: row.get(3)?,
            })
        })?;

        let mut list = Vec::new();
        for row in rows {
            list.push(row?);
        }
        Ok(list)
    }

    fn import(
        &self,
        lightroom: &Path,
        rawmakase: &Path,
        apply: bool,
    ) -> Result<MatchReport, LedgerError> {
        import::run(self, lightroom, rawmakase, apply)
    }
}
