//! SQLite-backed record of which photo is published where.

mod backup;
mod import;
mod plan_hash;
mod uri;
mod view;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use contract::{
    Album, CatalogId, CatalogView, Claim, Creation, CreationClaim, Ledger, LedgerError,
    MatchReport, Observed, Placed, PublishedCopy, RemoteImage, SendKind, Sending,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Params, Row, Transaction, TransactionBehavior, params,
};

const SCHEMA_VERSION: u32 = 5;
/// The oldest version `open` brings up to date.
const OLDEST_UPGRADED: u32 = 3;
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

// `published_copies.exported` is when the photo SmugMug holds was exported, in
// seconds since 1970; NULL if that isn't known, as for Lightroom's own. `galleries.path` is a
// JSON array of the folders and the gallery's name.
const UPGRADE_3_TO_4: &str = "
ALTER TABLE published_copies ADD COLUMN exported INTEGER;
CREATE TABLE galleries (album TEXT PRIMARY KEY, path TEXT NOT NULL);
";

// Schema v5 adds one remembered catalog, one-to-one collection/gallery links,
// per-catalog tracking tables, the SmugMug owner, and unsettled creation claims.
const UPGRADE_4_TO_5: &str = "
CREATE TABLE IF NOT EXISTS remembered_catalog (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    path TEXT NOT NULL,
    collections INTEGER NOT NULL,
    photos INTEGER NOT NULL,
    known INTEGER NOT NULL DEFAULT 0 CHECK (known IN (0, 1)),
    ready INTEGER NOT NULL DEFAULT 0 CHECK (ready IN (0, 1))
);
CREATE TABLE IF NOT EXISTS legacy (id INTEGER PRIMARY KEY CHECK (id = 1));
CREATE TABLE IF NOT EXISTS own_lists (
    name TEXT PRIMARY KEY,
    collection INTEGER NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS collection_links (
    collection INTEGER PRIMARY KEY,
    album TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS set_aside (
    collection INTEGER NOT NULL,
    photo INTEGER NOT NULL,
    PRIMARY KEY (collection, photo)
);
CREATE TABLE IF NOT EXISTS seen (
    collection INTEGER NOT NULL,
    photo INTEGER NOT NULL,
    PRIMARY KEY (collection, photo)
);
CREATE TABLE IF NOT EXISTS listed (
    photo INTEGER PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS marked (
    photo_uuid TEXT PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS owner (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    member TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS creations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    parent TEXT NOT NULL,
    name TEXT NOT NULL,
    folder INTEGER NOT NULL CHECK (folder IN (0, 1)),
    shown TEXT NOT NULL,
    started INTEGER NOT NULL,
    settled INTEGER,
    state TEXT NOT NULL DEFAULT 'unsettled'
        CHECK (state IN ('unsettled', 'created', 'abandoned'))
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_creations_unsettled
    ON creations (parent, folder, name)
    WHERE state = 'unsettled';
";

// `sends.settled` counts up as sends are settled: 1 for the first.
const BASE_SCHEMA_SQL: &str = "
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
const CREATION_COLUMNS: &str = "id, parent, name, folder, shown, started";
/// How long something sent or created may be missing from SmugMug's listings.
const LISTING_LAG: i64 = 60 * 60;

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

fn path_str(path: &Path) -> Result<&str, LedgerError> {
    path.to_str()
        .ok_or_else(|| err("catalog path is not valid UTF-8"))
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
            before: row.get("backup_md5")?,
            backup: row
                .get::<_, Option<String>>("backup_path")?
                .map(PathBuf::from),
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

fn creation_from_row(row: &Row<'_>) -> rusqlite::Result<Creation> {
    Ok(Creation {
        id: row.get(0)?,
        parent: row.get(1)?,
        name: row.get(2)?,
        folder: row.get::<_, i64>(3)? != 0,
        shown: row.get(4)?,
        started: row.get(5)?,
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

/// A copy in `album`, other than `image`, that holds these bytes by its last
/// send. Only one from after `listed` or from the last hour: SmugMug's listing
/// shows older ones, and knows if they are gone.
fn lately_there(
    tx: &Transaction<'_>,
    album: &str,
    file_md5: &str,
    listed: i64,
    image: &str,
) -> rusqlite::Result<Option<PublishedCopy>> {
    tx.query_row(
        &format!(
            "SELECT {COPY_COLUMNS}
             FROM sends s JOIN published_copies c ON c.image = s.image
             WHERE s.state = 'finished' AND s.album = ?1 AND s.file_md5 = ?2
               AND (s.settled > ?3 OR s.started > ?4) AND s.image <> ?5
               AND NOT EXISTS (SELECT 1 FROM sends later WHERE later.image = s.image
                   AND later.state = 'finished' AND later.settled > s.settled)
             LIMIT 1"
        ),
        params![album, file_md5, listed, unix_now() - LISTING_LAG, image],
        copy_from_row,
    )
    .optional()
}

/// Writes a send down; its `id` is given here.
fn insert_send(tx: Transaction<'_>, mut sending: Sending) -> Result<Claim, LedgerError> {
    let (kind, image, backup_path, backup_md5) = match &sending.what {
        SendKind::Upload => ("upload", None, None, None),
        SendKind::Replace {
            image,
            before,
            backup,
        } => (
            "replace",
            Some(image.as_str()),
            backup
                .as_ref()
                .map(|p| p.to_str().ok_or("backup path is not valid UTF-8"))
                .transpose()?,
            Some(before.as_str()),
        ),
    };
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
            backup_md5,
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

/// Verifies `catalog` is the currently seeded catalog and neither count went
/// backwards.
fn check_remembered_catalog(conn: &Connection, catalog: &CatalogId) -> Result<(), LedgerError> {
    let path = path_str(&catalog.path)?;
    let saved: Option<(String, i64, i64)> = conn
        .query_row(
            "SELECT path, collections, photos FROM remembered_catalog WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((saved_path, saved_cols, saved_photos)) = saved else {
        return Err(err("no catalog has been seeded"));
    };
    if saved_path != path {
        return Err(err(format!(
            "catalog {path} is not the seeded catalog ({saved_path})"
        )));
    }
    if catalog.collections < saved_cols || catalog.photos < saved_photos {
        return Err(err(format!(
            "catalog counts went backwards (got collections={}, photos={}; recorded collections={saved_cols}, photos={saved_photos})",
            catalog.collections, catalog.photos
        )));
    }
    Ok(())
}

fn see(tx: &Transaction<'_>, collection: i64, photos: &BTreeSet<i64>) -> rusqlite::Result<()> {
    let mut stmt =
        tx.prepare_cached("INSERT OR IGNORE INTO seen (collection, photo) VALUES (?1, ?2)")?;
    for photo in photos {
        stmt.execute([collection, *photo])?;
    }
    Ok(())
}

fn read_owner(conn: &Connection) -> rusqlite::Result<Option<String>> {
    let sql = "SELECT member FROM owner WHERE id = 1";
    conn.query_row(sql, [], |r| r.get(0)).optional()
}

/// Links `collection` and canonical `album` one-to-one. Repeating the exact
/// same link is harmless; either side already linked otherwise is an error.
fn insert_link(tx: &Transaction<'_>, collection: i64, album: &str) -> Result<(), LedgerError> {
    let existing: Option<String> = tx
        .query_row(
            "SELECT album FROM collection_links WHERE collection = ?1",
            [collection],
            |r| r.get(0),
        )
        .optional()?;
    if existing.as_deref() == Some(album) {
        return Ok(());
    }
    if existing.is_some() {
        return Err(err("that collection stands for another gallery"));
    }
    let other: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM collection_links WHERE album = ?1)",
        [album],
        |r| r.get(0),
    )?;
    if other {
        return Err(err("another collection stands for that gallery"));
    }
    tx.execute(
        "INSERT INTO collection_links (collection, album) VALUES (?1, ?2)",
        params![collection, album],
    )?;
    Ok(())
}

fn settle_creation(tx: &Transaction<'_>, id: i64, created: bool) -> Result<(), LedgerError> {
    let target = if created { "created" } else { "abandoned" };
    let was: Option<String> = tx
        .query_row("SELECT state FROM creations WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()?;
    match was.as_deref() {
        None => Err(err(format!("unknown creation id {id}"))),
        Some(was) if was == target => Ok(()),
        Some("unsettled") => {
            tx.execute(
                "UPDATE creations SET state = ?1, settled = ?2 WHERE id = ?3",
                params![target, unix_now(), id],
            )?;
            Ok(())
        }
        Some(was) => Err(err(format!("creation {id} was already {was}"))),
    }
}

/// SQLite implementation of [`contract::Ledger`].
pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    /// Opens or creates the ledger database at `path`.
    ///
    /// Refuses databases with a `user_version` newer than this build understands.
    /// Before upgrading an existing database, writes a verified copy beside it.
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

        conn.execute_batch(
            "PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;",
        )?;

        if version < SCHEMA_VERSION {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut cur: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
            check_schema_version(cur)?;
            if cur < SCHEMA_VERSION {
                if cur > 0 {
                    // Nobody can write until this commits, so the copy misses
                    // nothing. It is read apart: SQLite doesn't copy from a
                    // connection that is writing.
                    let source =
                        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                    source.busy_timeout(BUSY_TIMEOUT)?;
                    backup::save_pre_upgrade_copy(&source, path, cur)?;
                }
                if cur == 0 {
                    tx.execute_batch(BASE_SCHEMA_SQL)?;
                    tx.execute_batch(UPGRADE_4_TO_5)?;
                    cur = SCHEMA_VERSION;
                } else {
                    if cur == 3 {
                        tx.execute_batch(UPGRADE_3_TO_4)?;
                        cur = 4;
                    }
                    if cur == 4 {
                        tx.execute_batch(UPGRADE_4_TO_5)?;
                        tx.execute("INSERT INTO legacy VALUES (1)", [])?;
                        cur = 5;
                    }
                }
                if cur != SCHEMA_VERSION {
                    return Err(err(format!(
                        "no migration path from ledger schema version {cur} to {SCHEMA_VERSION}"
                    )));
                }
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            tx.commit()?;
        }

        let mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            conn.execute_batch("PRAGMA journal_mode = WAL;")?;
        }

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Once per UTC day, writes `published-YYYY-MM-DD.sqlite` into `folder` via
    /// SQLite's backup API, through a temporary file and rename, and prunes
    /// older files of that exact name pattern beyond `keep`. Calling it again
    /// that day does nothing.
    pub fn copy_daily(&self, folder: &Path, keep: usize) -> Result<(), LedgerError> {
        let today = backup::today_daily_name();
        if folder.join(&today).try_exists()? {
            return Ok(());
        }
        let conn = self.lock_conn()?;
        backup::write_daily_copy(&conn, folder, &today, keep)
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
        if let Some(copy) = lately_there(&tx, &album_uri, &file_md5, listed, "")? {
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
        before: &str,
        file_name: &str,
        file_md5: &str,
    ) -> Result<Claim, LedgerError> {
        let image = uri::canonical_api_image(image)?;
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let file_md5 = file_md5.to_ascii_lowercase();
        let filter = "photo_uuid = ?1 OR image = ?2 OR (file_md5 = ?3 AND album =
             (SELECT album FROM published_copies WHERE image = ?2))";
        let pending = unsettled_where(&tx, filter, params![photo_uuid, image, file_md5])?;
        if let Some(pending) = pending {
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
        if let Some(copy) = lately_there(&tx, &album, &file_md5, i64::MAX, &image)? {
            return Ok(Claim::AlreadyThere(copy));
        }

        insert_send(
            tx,
            Sending {
                id: 0,
                photo_uuid: photo_uuid.to_owned(),
                album,
                what: SendKind::Replace {
                    image,
                    before: before.to_ascii_lowercase(),
                    backup: None,
                },
                file_name: file_name.to_owned(),
                file_md5,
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
        let catalog = view::read_catalog_with_retry(rawmakase)?;
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;
        view::read_ledger(&tx, catalog)
    }

    fn seed(
        &self,
        catalog: &CatalogId,
        links: &BTreeMap<i64, String>,
        aside: &BTreeMap<i64, BTreeSet<i64>>,
        lists: &BTreeMap<String, i64>,
    ) -> Result<(), LedgerError> {
        let path = path_str(&catalog.path)?;
        let canonical_links: Vec<(i64, String)> = links
            .iter()
            .map(|(&col, album)| Ok((col, uri::canonical_api_album(album)?)))
            .collect::<Result<_, LedgerError>>()?;

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "DELETE FROM own_lists;
             DELETE FROM collection_links;
             DELETE FROM set_aside;
             DELETE FROM seen;
             DELETE FROM listed;
             DELETE FROM marked;
             DELETE FROM remembered_catalog;",
        )?;
        tx.execute(
            "INSERT INTO remembered_catalog (id, path, collections, photos)
             VALUES (1, ?1, ?2, ?3)",
            params![path, catalog.collections, catalog.photos],
        )?;
        for (name, list) in lists {
            tx.execute(
                "INSERT INTO own_lists (name, collection) VALUES (?1, ?2)",
                params![name, list],
            )?;
        }
        for (col, album) in &canonical_links {
            tx.execute(
                "INSERT INTO collection_links (collection, album) VALUES (?1, ?2)",
                params![col, album],
            )?;
        }
        for (&col, photos) in aside {
            for &photo in photos {
                tx.execute(
                    "INSERT INTO set_aside (collection, photo) VALUES (?1, ?2)",
                    params![col, photo],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn observe(&self, catalog: &CatalogId, observed: &Observed) -> Result<(), LedgerError> {
        let canonical_links: Vec<(i64, String)> = observed
            .links
            .iter()
            .map(|(&col, album)| Ok((col, uri::canonical_api_album(album)?)))
            .collect::<Result<_, LedgerError>>()?;

        let marked_uuids = if observed.marked.is_empty() {
            Vec::new()
        } else {
            // Check path and counts before opening the catalog file so wrong-catalog
            // calls fail with the right reason without touching disk.
            {
                let conn = self.lock_conn()?;
                check_remembered_catalog(&conn, catalog)?;
            }
            view::resolve_photo_uuids(&catalog.path, &observed.marked)?
        };

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_remembered_catalog(&tx, catalog)?;
        tx.execute(
            "UPDATE remembered_catalog SET collections = ?1, photos = ?2 WHERE id = 1",
            params![catalog.collections, catalog.photos],
        )?;

        for &col in &observed.gone {
            tx.execute("DELETE FROM collection_links WHERE collection = ?1", [col])?;
            tx.execute("DELETE FROM set_aside WHERE collection = ?1", [col])?;
            tx.execute("DELETE FROM seen WHERE collection = ?1", [col])?;
        }
        for (col, album) in &canonical_links {
            insert_link(&tx, *col, album)?;
        }
        for (&col, photos) in &observed.aside {
            for &photo in photos {
                tx.execute(
                    "INSERT OR IGNORE INTO set_aside (collection, photo) VALUES (?1, ?2)",
                    params![col, photo],
                )?;
            }
        }
        for (&col, photos) in &observed.released {
            for &photo in photos {
                tx.execute(
                    "DELETE FROM set_aside WHERE collection = ?1 AND photo = ?2",
                    params![col, photo],
                )?;
            }
        }
        for uuid in &marked_uuids {
            tx.execute(
                "INSERT OR IGNORE INTO marked (photo_uuid) VALUES (?1)",
                [uuid],
            )?;
        }
        tx.execute("DELETE FROM seen", [])?;
        for (&col, photos) in &observed.seen {
            if observed.gone.contains(&col) {
                continue;
            }
            see(&tx, col, photos)?;
        }
        tx.execute("DELETE FROM listed", [])?;
        for &photo in &observed.listed {
            tx.execute("INSERT INTO listed (photo) VALUES (?1)", [photo])?;
        }

        tx.commit()?;
        Ok(())
    }

    fn ready(&self, catalog: &CatalogId, finished: Option<&Placed>) -> Result<(), LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_remembered_catalog(&tx, catalog)?;
        tx.execute(
            "UPDATE remembered_catalog
             SET collections = ?1, photos = ?2, ready = ?3, known = MAX(known, ?3)
             WHERE id = 1",
            params![catalog.collections, catalog.photos, finished.is_some()],
        )?;
        if let Some(placed) = finished {
            for (list, photos) in &placed.lists {
                tx.execute("DELETE FROM seen WHERE collection = ?1", [list])?;
                see(&tx, *list, photos)?;
            }
            tx.execute("DELETE FROM listed", [])?;
            for photo in &placed.listed {
                tx.execute("INSERT INTO listed (photo) VALUES (?1)", [photo])?;
            }
            tx.execute("DELETE FROM legacy", [])?;
        }
        tx.commit()?;
        Ok(())
    }

    fn placing(
        &self,
        catalog: &CatalogId,
        list: i64,
        photos: &BTreeSet<i64>,
    ) -> Result<(), LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_remembered_catalog(&tx, catalog)?;
        see(&tx, list, photos)?;
        tx.commit()?;
        Ok(())
    }

    fn own(&self, catalog: &CatalogId, name: &str, collection: i64) -> Result<(), LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_remembered_catalog(&tx, catalog)?;
        tx.execute(
            "UPDATE remembered_catalog SET collections = ?1, photos = ?2 WHERE id = 1",
            params![catalog.collections, catalog.photos],
        )?;
        tx.execute(
            "INSERT INTO own_lists (name, collection) VALUES (?1, ?2)
             ON CONFLICT (name) DO UPDATE SET collection = excluded.collection",
            params![name, collection],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn link(
        &self,
        catalog: &CatalogId,
        collection: i64,
        album: &str,
        path: &[String],
        creation: Option<i64>,
    ) -> Result<(), LedgerError> {
        let album = uri::canonical_api_album(album)?;
        let path_json = serde_json::to_string(path)?;
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_remembered_catalog(&tx, catalog)?;
        tx.execute(
            "UPDATE remembered_catalog SET collections = ?1, photos = ?2 WHERE id = 1",
            params![catalog.collections, catalog.photos],
        )?;
        insert_link(&tx, collection, &album)?;
        tx.execute(
            "INSERT INTO galleries (album, path) VALUES (?1, ?2)
             ON CONFLICT (album) DO UPDATE SET path = excluded.path",
            params![album, path_json],
        )?;
        if let Some(id) = creation {
            settle_creation(&tx, id, true)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn unmark(&self, photo_uuid: &str) -> Result<(), LedgerError> {
        let conn = self.lock_conn()?;
        conn.execute("DELETE FROM marked WHERE photo_uuid = ?1", [photo_uuid])?;
        Ok(())
    }

    fn owner(&self) -> Result<Option<String>, LedgerError> {
        Ok(read_owner(&*self.lock_conn()?)?)
    }

    fn claim_owner(&self, member: &str) -> Result<String, LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(stored) = read_owner(&tx)? {
            return Ok(stored);
        }
        if member.is_empty() {
            return Err(err("owner member name cannot be empty"));
        }
        tx.execute("INSERT INTO owner (id, member) VALUES (1, ?1)", [member])?;
        tx.commit()?;
        Ok(member.to_owned())
    }

    fn begin_creation(
        &self,
        parent: &str,
        name: &str,
        folder: bool,
        shown: &str,
    ) -> Result<CreationClaim, LedgerError> {
        let folder_flag = i64::from(folder);
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pending: Option<Creation> = tx
            .query_row(
                &format!(
                    "SELECT {CREATION_COLUMNS} FROM creations
                     WHERE state = 'unsettled' AND parent = ?1 AND folder = ?2 AND name = ?3
                     ORDER BY id LIMIT 1"
                ),
                params![parent, folder_flag, name],
                creation_from_row,
            )
            .optional()?;
        if let Some(pending) = pending {
            return Ok(CreationClaim::Unsettled(pending));
        }

        let started = unix_now();
        let recent: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM creations
                 WHERE state = 'created' AND parent = ?1 AND folder = ?2 AND name = ?3
                   AND settled > ?4)",
            params![parent, folder_flag, name, started - LISTING_LAG],
            |r| r.get(0),
        )?;
        if recent {
            return Ok(CreationClaim::Recent);
        }
        tx.execute(
            "INSERT INTO creations (parent, name, folder, shown, started)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![parent, name, folder_flag, shown, started],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(CreationClaim::Go(Creation {
            id,
            parent: parent.to_owned(),
            name: name.to_owned(),
            folder,
            shown: shown.to_owned(),
            started,
        }))
    }

    fn settle_creation(&self, id: i64, created: bool) -> Result<(), LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        settle_creation(&tx, id, created)?;
        tx.commit()?;
        Ok(())
    }

    fn unsettled_creations(&self) -> Result<Vec<Creation>, LedgerError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {CREATION_COLUMNS} FROM creations WHERE state = 'unsettled' ORDER BY id"
        ))?;
        let rows = stmt.query_map([], creation_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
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
