//! SQLite-backed record of which photo is published where.

mod import;
mod plan_hash;
mod uri;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use contract::{
    Claim, Ledger, LedgerError, MatchReport, PublishedCopy, RemoteImage, Saved, SendKind, Sending,
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

const SCHEMA_VERSION: u32 = 2;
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
CREATE INDEX IF NOT EXISTS idx_published_copies_photo_album
    ON published_copies (photo_uuid, album);

CREATE TABLE IF NOT EXISTS sends (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    photo_uuid TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('upload', 'replace')),
    album TEXT NOT NULL,
    image TEXT,
    backup_path TEXT,
    backup_md5 TEXT,
    file_md5 TEXT NOT NULL,
    started INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'unsettled'
        CHECK(state IN ('unsettled', 'finished', 'abandoned')),
    settled INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_sends_unsettled_image
    ON sends (image)
    WHERE state = 'unsettled' AND image IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_sends_unsettled_photo_album
    ON sends (photo_uuid, album)
    WHERE state = 'unsettled';
CREATE UNIQUE INDEX IF NOT EXISTS idx_sends_unsettled_upload_album_md5
    ON sends (album, file_md5)
    WHERE state = 'unsettled' AND kind = 'upload';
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

fn check_schema_version(version: u32) -> Result<(), LedgerError> {
    if version > SCHEMA_VERSION {
        return Err(err(format!(
            "ledger schema version {version} is newer than supported version {SCHEMA_VERSION}"
        )));
    }
    if version > 0 && version < SCHEMA_VERSION {
        return Err(err(format!(
            "ledger schema version {version} is older than required version {SCHEMA_VERSION}; remove the old ledger file and re-import"
        )));
    }
    Ok(())
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn sending_from_row(row: &Row<'_>) -> rusqlite::Result<Sending> {
    let id: i64 = row.get(0)?;
    let photo_uuid: String = row.get(1)?;
    let kind: String = row.get(2)?;
    let album: String = row.get(3)?;
    let image: Option<String> = row.get(4)?;
    let backup_path: Option<String> = row.get(5)?;
    let backup_md5: Option<String> = row.get(6)?;
    let file_md5: String = row.get(7)?;
    let started: i64 = row.get(8)?;

    let what = match kind.as_str() {
        "upload" => SendKind::Upload { album },
        "replace" => SendKind::Replace {
            image: image.unwrap_or_default(),
            backup: Saved {
                path: PathBuf::from(backup_path.unwrap_or_default()),
                md5: backup_md5.unwrap_or_default(),
            },
        },
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                err(format!("unexpected send kind: {other}")),
            ));
        }
    };

    Ok(Sending {
        id,
        photo_uuid,
        what,
        file_md5,
        started,
    })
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
        // modify a file from an older or newer schema version.
        let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        check_schema_version(version)?;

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
            check_schema_version(version)?;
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

    fn copy_of_image(&self, image: &str) -> Result<Option<PublishedCopy>, LedgerError> {
        let image = uri::canonical_api_image(image)?;
        let conn = self.lock_conn()?;
        let row = conn
            .query_row(
                "SELECT photo_uuid, album, image, url
                 FROM published_copies
                 WHERE image = ?1",
                [&image],
                |row| {
                    Ok(PublishedCopy {
                        photo_uuid: row.get(0)?,
                        album: row.get(1)?,
                        image: row.get(2)?,
                        url: row.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    fn published_photos(&self) -> Result<usize, LedgerError> {
        let conn = self.lock_conn()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT photo_uuid) FROM published_copies",
            [],
            |r| r.get(0),
        )?;
        Ok(count as usize)
    }

    fn begin_upload(
        &self,
        photo_uuid: &str,
        album: &str,
        file_md5: &str,
    ) -> Result<Claim, LedgerError> {
        let album = uri::canonical_api_album(album)?;
        let file_md5 = file_md5.to_ascii_lowercase();
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        if let Some(existing) = tx
            .query_row(
                "SELECT id, photo_uuid, kind, album, image, backup_path, backup_md5, file_md5, started
                 FROM sends
                 WHERE state = 'unsettled'
                   AND ((photo_uuid = ?1 AND album = ?2)
                        OR (kind = 'upload' AND album = ?2 AND file_md5 = ?3))
                 ORDER BY id ASC
                 LIMIT 1",
                params![photo_uuid, album, file_md5],
                sending_from_row,
            )
            .optional()?
        {
            return Ok(Claim::Unsettled(existing));
        }

        let already_in_album = tx
            .query_row(
                "SELECT 1 FROM published_copies WHERE photo_uuid = ?1 AND album = ?2 LIMIT 1",
                params![photo_uuid, album],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if already_in_album {
            return Ok(Claim::Changed);
        }

        let started = unix_now();
        tx.execute(
            "INSERT INTO sends (photo_uuid, kind, album, file_md5, started, state)
             VALUES (?1, 'upload', ?2, ?3, ?4, 'unsettled')",
            params![photo_uuid, album, file_md5, started],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;

        Ok(Claim::Go(Sending {
            id,
            photo_uuid: photo_uuid.to_owned(),
            what: SendKind::Upload { album },
            file_md5,
            started,
        }))
    }

    fn begin_replacement(
        &self,
        photo_uuid: &str,
        image: &str,
        backup: &Saved,
        file_md5: &str,
    ) -> Result<Claim, LedgerError> {
        let image = uri::canonical_api_image(image)?;
        let backup_path = backup
            .path
            .to_str()
            .ok_or_else(|| err("backup path is not valid UTF-8"))?;

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        if let Some(existing) = tx
            .query_row(
                "SELECT id, photo_uuid, kind, album, image, backup_path, backup_md5, file_md5, started
                 FROM sends
                 WHERE state = 'unsettled' AND image = ?1
                 ORDER BY id ASC
                 LIMIT 1",
                [&image],
                sending_from_row,
            )
            .optional()?
        {
            return Ok(Claim::Unsettled(existing));
        }

        let recorded: Option<(String, String)> = tx
            .query_row(
                "SELECT photo_uuid, album FROM published_copies WHERE image = ?1",
                [&image],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((recorded_photo, album)) = recorded else {
            return Ok(Claim::Changed);
        };
        if recorded_photo != photo_uuid {
            return Ok(Claim::Changed);
        }

        if let Some(existing) = tx
            .query_row(
                "SELECT id, photo_uuid, kind, album, image, backup_path, backup_md5, file_md5, started
                 FROM sends
                 WHERE state = 'unsettled' AND photo_uuid = ?1 AND album = ?2
                 ORDER BY id ASC
                 LIMIT 1",
                params![photo_uuid, album],
                sending_from_row,
            )
            .optional()?
        {
            return Ok(Claim::Unsettled(existing));
        }

        let started = unix_now();
        tx.execute(
            "INSERT INTO sends
                (photo_uuid, kind, album, image, backup_path, backup_md5, file_md5, started, state)
             VALUES (?1, 'replace', ?2, ?3, ?4, ?5, ?6, ?7, 'unsettled')",
            params![
                photo_uuid,
                album,
                image,
                backup_path,
                backup.md5,
                file_md5,
                started
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;

        Ok(Claim::Go(Sending {
            id,
            photo_uuid: photo_uuid.to_owned(),
            what: SendKind::Replace {
                image,
                backup: backup.clone(),
            },
            file_md5: file_md5.to_owned(),
            started,
        }))
    }

    fn finish_upload(&self, id: i64, image: &RemoteImage) -> Result<(), LedgerError> {
        let image_uri = uri::canonical_api_image(&image.uri)?;
        let url = image.url.as_deref().filter(|u| !u.is_empty());

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let send: Option<(String, String, String, Option<String>, String)> = tx
            .query_row(
                "SELECT photo_uuid, kind, album, image, state FROM sends WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;

        let Some((photo_uuid, kind, album, settled_image, state)) = send else {
            return Err(err(format!("unknown send id {id}")));
        };
        if kind != "upload" {
            return Err(err(format!("send {id} is not an upload")));
        }

        match state.as_str() {
            "abandoned" => return Err(err(format!("send {id} was already abandoned"))),
            "finished" => {
                if settled_image.as_deref() == Some(image_uri.as_str()) {
                    return Ok(());
                }
                return Err(err(format!(
                    "send {id} was already finished with a different image"
                )));
            }
            "unsettled" => {}
            other => return Err(err(format!("unexpected send state {other:?}"))),
        }

        if let Some((existing_photo, existing_album)) = tx
            .query_row(
                "SELECT photo_uuid, album FROM published_copies WHERE image = ?1",
                [&image_uri],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            if existing_photo != photo_uuid || existing_album != album {
                return Err(err(format!(
                    "image {image_uri} is already recorded for a different photo or album"
                )));
            }
            if let Some(url) = url {
                tx.execute(
                    "UPDATE published_copies SET url = ?1 WHERE image = ?2",
                    params![url, image_uri],
                )?;
            }
        } else {
            tx.execute(
                "INSERT INTO published_copies (image, photo_uuid, album, url)
                 VALUES (?1, ?2, ?3, ?4)",
                params![image_uri, photo_uuid, album, url],
            )?;
        }

        let settled = unix_now();
        tx.execute(
            "UPDATE sends
             SET state = 'finished', image = ?1, settled = ?2
             WHERE id = ?3 AND state = 'unsettled'",
            params![image_uri, settled, id],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn finish_replacement(&self, id: i64) -> Result<(), LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let send: Option<(String, String)> = tx
            .query_row("SELECT kind, state FROM sends WHERE id = ?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((kind, state)) = send else {
            return Err(err(format!("unknown send id {id}")));
        };
        if kind != "replace" {
            return Err(err(format!("send {id} is not a replacement")));
        }

        match state.as_str() {
            "finished" => return Ok(()),
            "abandoned" => return Err(err(format!("send {id} was already abandoned"))),
            "unsettled" => {}
            other => return Err(err(format!("unexpected send state {other:?}"))),
        }

        let settled = unix_now();
        tx.execute(
            "UPDATE sends
             SET state = 'finished', settled = ?1
             WHERE id = ?2 AND state = 'unsettled'",
            params![settled, id],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn abandon(&self, id: i64) -> Result<(), LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let state: Option<String> = tx
            .query_row("SELECT state FROM sends WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        let Some(state) = state else {
            return Err(err(format!("unknown send id {id}")));
        };

        match state.as_str() {
            "finished" => {
                return Err(err(format!(
                    "send {id} is already finished and cannot be abandoned"
                )));
            }
            "abandoned" => return Ok(()),
            "unsettled" => {}
            other => return Err(err(format!("unexpected send state {other:?}"))),
        }

        let settled = unix_now();
        tx.execute(
            "UPDATE sends
             SET state = 'abandoned', settled = ?1
             WHERE id = ?2 AND state = 'unsettled'",
            params![settled, id],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn unsettled(&self) -> Result<Vec<Sending>, LedgerError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, photo_uuid, kind, album, image, backup_path, backup_md5, file_md5, started
             FROM sends
             WHERE state = 'unsettled'
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], sending_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn import(
        &self,
        lightroom: &Path,
        rawmakase: &Path,
        approved: Option<&str>,
    ) -> Result<MatchReport, LedgerError> {
        import::run(self, lightroom, rawmakase, approved)
    }
}
