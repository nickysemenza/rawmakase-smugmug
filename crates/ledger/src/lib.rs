//! SQLite-backed record of which photo is published where.

mod import;
mod plan_hash;
mod uri;
mod view;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use contract::{
    Album, CatalogView, Claim, Ledger, LedgerError, MatchReport, PublishedCopy, RemoteImage, Saved,
    SendKind, Sending,
};
use rusqlite::{
    Connection, OptionalExtension, Params, Row, Transaction, TransactionBehavior, params,
};

const SCHEMA_VERSION: u32 = 4;
/// The oldest version `open` brings up to date.
const OLDEST_UPGRADED: u32 = 3;
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

// `published_copies.exported` is when the photo SmugMug holds was exported, in
// seconds since 1970; NULL if Lightroom published it. `galleries.path` is a
// JSON array of the folders and the gallery's name.
const UPGRADE_3_TO_4: &str = "
ALTER TABLE published_copies ADD COLUMN exported INTEGER;
UPDATE published_copies SET exported = (
    SELECT MAX(started) FROM sends
    WHERE sends.image = published_copies.image AND state = 'finished');
CREATE TABLE galleries (album TEXT PRIMARY KEY, path TEXT NOT NULL);
";

// `sends.settled` counts up as sends are settled: 1 for the first.
const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS published_copies (
    image TEXT PRIMARY KEY,
    photo_uuid TEXT NOT NULL,
    album TEXT NOT NULL,
    url TEXT,
    exported INTEGER
);
CREATE TABLE IF NOT EXISTS galleries (album TEXT PRIMARY KEY, path TEXT NOT NULL);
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
    file_name TEXT NOT NULL,
    file_md5 TEXT NOT NULL,
    gallery TEXT,
    link TEXT,
    started INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'unsettled'
        CHECK(state IN ('unsettled', 'finished', 'abandoned')),
    settled INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_sends_unsettled_photo
    ON sends (photo_uuid)
    WHERE state = 'unsettled';
CREATE UNIQUE INDEX IF NOT EXISTS idx_sends_unsettled_image
    ON sends (image)
    WHERE state = 'unsettled' AND image IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_sends_unsettled_upload_album_md5
    ON sends (album, file_md5)
    WHERE state = 'unsettled' AND kind = 'upload';
CREATE INDEX IF NOT EXISTS idx_sends_album_md5
    ON sends (album, file_md5);
CREATE INDEX IF NOT EXISTS idx_sends_settled
    ON sends (settled);
";

const SEND_COLUMNS: &str = "id, photo_uuid, kind, album, image, backup_path, backup_md5, \
     file_name, file_md5, gallery, link, started";
const COPY_COLUMNS: &str = "c.photo_uuid, c.album, c.image, c.url";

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
    if version > 0 && version < OLDEST_UPGRADED {
        return Err(err(format!(
            "ledger schema version {version} is older than required version {OLDEST_UPGRADED}; remove the old ledger file and re-import"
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
    let what = match row.get_ref("kind")?.as_str()? {
        "upload" => SendKind::Upload,
        _ => SendKind::Replace {
            image: row.get("image")?,
            backup: Saved {
                path: PathBuf::from(row.get::<_, String>("backup_path")?),
                md5: row.get("backup_md5")?,
            },
        },
    };
    Ok(Sending {
        id: row.get("id")?,
        photo_uuid: row.get("photo_uuid")?,
        album: row.get("album")?,
        what,
        file_name: row.get("file_name")?,
        file_md5: row.get("file_md5")?,
        gallery: row.get("gallery")?,
        link: row.get("link")?,
        started: row.get("started")?,
    })
}

fn copy_from_row(row: &Row<'_>) -> rusqlite::Result<PublishedCopy> {
    Ok(PublishedCopy {
        photo_uuid: row.get(0)?,
        album: row.get(1)?,
        image: row.get(2)?,
        url: row.get(3)?,
    })
}

/// The oldest unsettled send that matches `filter`.
fn unsettled_where(
    tx: &Transaction<'_>,
    filter: &str,
    params: impl Params,
) -> rusqlite::Result<Option<Sending>> {
    tx.query_row(
        &format!(
            "SELECT {SEND_COLUMNS} FROM sends
             WHERE state = 'unsettled' AND ({filter}) ORDER BY id LIMIT 1"
        ),
        params,
        sending_from_row,
    )
    .optional()
}

/// Writes a send down; its `id` is given here.
fn insert_send(tx: Transaction<'_>, mut sending: Sending) -> Result<Claim, LedgerError> {
    let (kind, image, backup) = match &sending.what {
        SendKind::Upload => ("upload", None, None),
        SendKind::Replace { image, backup } => ("replace", Some(image), Some(backup)),
    };
    let backup_path = backup
        .map(|b| b.path.to_str().ok_or("backup path is not valid UTF-8"))
        .transpose()?;
    tx.execute(
        "INSERT INTO sends (photo_uuid, kind, album, image, backup_path, backup_md5,
                            file_name, file_md5, gallery, link, started)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            sending.photo_uuid,
            kind,
            sending.album,
            image,
            backup_path,
            backup.map(|b| &b.md5),
            sending.file_name,
            sending.file_md5,
            sending.gallery,
            sending.link,
            sending.started
        ],
    )?;
    sending.id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(Claim::Go(sending))
}

/// Moves an unsettled send to `state`. Doing it again is harmless and answers
/// `false`; a send already settled another way stays as it is, and is an error.
fn settle(
    tx: &Transaction<'_>,
    id: i64,
    kind: Option<&str>,
    state: &str,
    image: Option<&str>,
) -> Result<bool, LedgerError> {
    let send: Option<(String, String, Option<String>)> = tx
        .query_row(
            "SELECT kind, state, image FROM sends WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((was_kind, was, was_image)) = send else {
        return Err(err(format!("unknown send id {id}")));
    };
    if let Some(kind) = kind.filter(|k| *k != was_kind) {
        return Err(err(format!("send {id} is a {was_kind}, not a {kind}")));
    }
    if was == state && (image.is_none() || image == was_image.as_deref()) {
        return Ok(false);
    }
    if was != "unsettled" {
        return Err(err(format!("send {id} was already {was}")));
    }
    tx.execute(
        "UPDATE sends
         SET state = ?1, image = COALESCE(?2, image),
             settled = (SELECT COALESCE(MAX(settled), 0) + 1 FROM sends)
         WHERE id = ?3",
        params![state, image, id],
    )?;
    Ok(true)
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

        if version < SCHEMA_VERSION {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
            check_schema_version(version)?;
            if version == 0 {
                tx.execute_batch(SCHEMA_SQL)?;
            } else if version < SCHEMA_VERSION {
                tx.execute_batch(UPGRADE_3_TO_4)?;
            }
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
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

    fn settle_alone(&self, id: i64, kind: Option<&str>, state: &str) -> Result<(), LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        settle(&tx, id, kind, state, None)?;
        tx.commit()?;
        Ok(())
    }
}

impl Ledger for Store {
    fn copies_of(&self, photo_uuid: &str) -> Result<Vec<PublishedCopy>, LedgerError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {COPY_COLUMNS} FROM published_copies c
             WHERE c.photo_uuid = ?1 ORDER BY c.album, c.image"
        ))?;
        let copies = stmt.query_map([photo_uuid], copy_from_row)?;
        Ok(copies.collect::<Result<_, _>>()?)
    }

    fn copy_of_image(&self, image: &str) -> Result<Option<PublishedCopy>, LedgerError> {
        let image = uri::canonical_api_image(image)?;
        let conn = self.lock_conn()?;
        Ok(conn
            .query_row(
                &format!("SELECT {COPY_COLUMNS} FROM published_copies c WHERE c.image = ?1"),
                [&image],
                copy_from_row,
            )
            .optional()?)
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

    fn mark(&self) -> Result<i64, LedgerError> {
        let conn = self.lock_conn()?;
        let sql = "SELECT COALESCE(MAX(settled), 0) FROM sends";
        Ok(conn.query_row(sql, [], |r| r.get(0))?)
    }

    fn begin_upload(
        &self,
        photo_uuid: &str,
        album: &Album,
        file_name: &str,
        file_md5: &str,
        listed: i64,
    ) -> Result<Claim, LedgerError> {
        let album_uri = uri::canonical_api_album(&album.uri)?;
        let file_md5 = file_md5.to_ascii_lowercase();
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let filter = "photo_uuid = ?1 OR (album = ?2 AND file_md5 = ?3)";
        let pending = unsettled_where(&tx, filter, params![photo_uuid, album_uri, file_md5])?;
        if let Some(pending) = pending {
            return Ok(Claim::Unsettled(pending));
        }
        let in_album: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM published_copies WHERE photo_uuid = ?1 AND album = ?2)",
            params![photo_uuid, album_uri],
            |r| r.get(0),
        )?;
        if in_album {
            return Ok(Claim::Changed);
        }
        let there = tx
            .query_row(
                &format!(
                    "SELECT {COPY_COLUMNS}
                     FROM sends s JOIN published_copies c ON c.image = s.image
                     WHERE s.state = 'finished' AND s.album = ?1 AND s.file_md5 = ?2
                       AND s.settled > ?3
                     LIMIT 1"
                ),
                params![album_uri, file_md5, listed],
                copy_from_row,
            )
            .optional()?;
        if let Some(copy) = there {
            return Ok(Claim::AlreadyThere(copy));
        }

        insert_send(
            tx,
            Sending {
                id: 0,
                photo_uuid: photo_uuid.to_owned(),
                album: album_uri,
                what: SendKind::Upload,
                file_name: file_name.to_owned(),
                file_md5,
                gallery: Some(album.name.clone()),
                link: Some(album.url.clone()).filter(|u| !u.is_empty()),
                started: unix_now(),
            },
        )
    }

    fn begin_replacement(
        &self,
        photo_uuid: &str,
        image: &str,
        gallery: Option<&str>,
        backup: &Saved,
        file_name: &str,
        file_md5: &str,
    ) -> Result<Claim, LedgerError> {
        let image = uri::canonical_api_image(image)?;
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let filter = "photo_uuid = ?1 OR image = ?2";
        if let Some(pending) = unsettled_where(&tx, filter, params![photo_uuid, image])? {
            return Ok(Claim::Unsettled(pending));
        }
        let recorded: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT album, url FROM published_copies WHERE image = ?1 AND photo_uuid = ?2",
                [&image, photo_uuid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((album, link)) = recorded else {
            return Ok(Claim::Changed);
        };

        insert_send(
            tx,
            Sending {
                id: 0,
                photo_uuid: photo_uuid.to_owned(),
                album,
                what: SendKind::Replace {
                    image,
                    backup: backup.clone(),
                },
                file_name: file_name.to_owned(),
                file_md5: file_md5.to_ascii_lowercase(),
                gallery: gallery.map(str::to_owned),
                link,
                started: unix_now(),
            },
        )
    }

    fn finish_upload(&self, id: i64, image: &RemoteImage) -> Result<(), LedgerError> {
        let image_uri = uri::canonical_api_image(&image.uri)?;
        let url = image.url.as_deref().filter(|u| !u.is_empty());
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !settle(&tx, id, Some("upload"), "finished", Some(&image_uri))? {
            return Ok(());
        }
        let recorded = tx.execute(
            "INSERT INTO published_copies (image, photo_uuid, album, url)
             SELECT ?1, photo_uuid, album, ?2 FROM sends WHERE id = ?3
             ON CONFLICT (image) DO UPDATE SET url = COALESCE(excluded.url, url)
             WHERE photo_uuid = excluded.photo_uuid AND album = excluded.album",
            params![image_uri, url, id],
        )?;
        if recorded == 0 {
            return Err(err(format!(
                "image {image_uri} is already recorded for a different photo or album"
            )));
        }
        tx.commit()?;
        Ok(())
    }

    fn finish_replacement(&self, id: i64) -> Result<(), LedgerError> {
        self.settle_alone(id, Some("replace"), "finished")
    }

    fn abandon(&self, id: i64) -> Result<(), LedgerError> {
        self.settle_alone(id, None, "abandoned")
    }

    fn unsettled(&self) -> Result<Vec<Sending>, LedgerError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {SEND_COLUMNS} FROM sends WHERE state = 'unsettled' ORDER BY id"
        ))?;
        let sends = stmt.query_map([], sending_from_row)?;
        Ok(sends.collect::<Result<_, _>>()?)
    }

    fn note_exported(&self, photo_uuid: &str, image: &str, at: i64) -> Result<(), LedgerError> {
        let conn = self.lock_conn()?;
        conn.execute(
            "UPDATE published_copies SET exported = ?3 WHERE image = ?1 AND photo_uuid = ?2",
            params![uri::canonical_api_image(image)?, photo_uuid, at],
        )?;
        Ok(())
    }

    fn view(&self, rawmakase: &Path) -> Result<CatalogView, LedgerError> {
        let mut conn = self.lock_conn()?;
        view::read(&conn.transaction()?, rawmakase)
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
