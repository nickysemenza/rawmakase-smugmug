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
    Album, CatalogId, CatalogView, Claim, Creation, CreationClaim, Gaps, Gate, Ledger, LedgerError,
    MatchReport, Observed, OwnList, Placed, PublishedCopy, RemoteImage, SendKind, Sending,
    StaleCatalog, StaleRevision, WrongOwner, safe_url,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Params, Row, Transaction, TransactionBehavior, params,
};

const SCHEMA_VERSION: u32 = 6;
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

// Schema v5 adds one remembered catalog with a monotonic revision, one-to-one
// collection/gallery links, per-photo holds, all-time own list ids, per-list
// known membership, the SmugMug owner, and unsettled creation claims.
const V5_TABLES_SQL: &str = "
CREATE TABLE IF NOT EXISTS remembered_catalog (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    path TEXT NOT NULL,
    collections INTEGER NOT NULL,
    photos INTEGER NOT NULL,
    known INTEGER NOT NULL DEFAULT 0 CHECK (known IN (0, 1)),
    ready INTEGER NOT NULL DEFAULT 0 CHECK (ready IN (0, 1)),
    revision INTEGER NOT NULL DEFAULT 0,
    file INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS legacy (id INTEGER PRIMARY KEY CHECK (id = 1));
CREATE TABLE IF NOT EXISTS own_lists (
    collection INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    seen_name TEXT NOT NULL,
    active INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0, 1))
);
CREATE TABLE IF NOT EXISTS collection_links (
    collection INTEGER PRIMARY KEY,
    album TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS former_links (
    collection INTEGER PRIMARY KEY,
    album TEXT NOT NULL,
    name TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS held (
    photo_uuid TEXT PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS list_known (
    collection INTEGER NOT NULL,
    photo INTEGER NOT NULL,
    confirmed INTEGER NOT NULL DEFAULT 1 CHECK (confirmed IN (0, 1)),
    PRIMARY KEY (collection, photo)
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

// Schema v6 tells the photos the person set aside (`held`) from the albums that
// lacked one from the start (`gaps`). `old_holds` has a row until the holds of
// v5, which didn't, are sorted.
const V6_TABLES_SQL: &str = "
CREATE TABLE IF NOT EXISTS gaps (
    photo_uuid TEXT NOT NULL,
    album TEXT NOT NULL,
    PRIMARY KEY (photo_uuid, album)
);
CREATE TABLE IF NOT EXISTS old_holds (id INTEGER PRIMARY KEY CHECK (id = 1));
";

const UPGRADE_4_TO_5_ALTERS: &str = "
ALTER TABLE sends ADD COLUMN settled_at INTEGER;
";

// `sends.settled` counts up as sends are settled: 1 for the first.
// `sends.settled_at` records when it settled, in seconds since 1970.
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
    settled INTEGER,
    settled_at INTEGER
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
        link: row
            .get::<_, Option<String>>("link")?
            .and_then(|u| safe_url(&u).map(str::to_owned)),
        started: row.get("started")?,
    })
}

fn copy_from_row(row: &Row<'_>) -> rusqlite::Result<PublishedCopy> {
    Ok(PublishedCopy {
        photo_uuid: row.get(0)?,
        album: row.get(1)?,
        image: row.get(2)?,
        url: row
            .get::<_, Option<String>>(3)?
            .and_then(|u| safe_url(&u).map(str::to_owned)),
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
/// send. Only one from after `listed` or settled within the last hour:
/// SmugMug's listing shows older ones, and knows if they are gone. When
/// `exclude_photo` is set (for a replacement), another recorded image of the
/// same photo in the same gallery does not count as a duplicate.
fn lately_there(
    tx: &Transaction<'_>,
    album: &str,
    file_md5: &str,
    listed: i64,
    image: &str,
    exclude_photo: Option<&str>,
) -> rusqlite::Result<Option<PublishedCopy>> {
    tx.query_row(
        &format!(
            "SELECT {COPY_COLUMNS}
             FROM sends s JOIN published_copies c ON c.image = s.image
             WHERE s.state = 'finished' AND s.album = ?1 AND s.file_md5 = ?2
               AND (s.settled > ?3 OR COALESCE(s.settled_at, s.started) > ?4)
               AND s.image <> ?5 AND c.photo_uuid IS NOT ?6
               AND NOT EXISTS (SELECT 1 FROM sends later WHERE later.image = s.image
                   AND later.state = 'finished' AND later.settled > s.settled)
             LIMIT 1"
        ),
        params![
            album,
            file_md5,
            listed,
            unix_now() - LISTING_LAG,
            image,
            exclude_photo
        ],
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
             settled = (SELECT COALESCE(MAX(settled), 0) + 1 FROM sends),
             settled_at = ?3
         WHERE id = ?4",
        params![state, image, unix_now(), id],
    )?;
    Ok(true)
}

/// Verifies `catalog` is the currently seeded catalog, neither count went
/// backwards, and its remembered revision matches `revision`.
fn check_remembered_catalog(
    conn: &Connection,
    catalog: &CatalogId,
    revision: i64,
) -> Result<(), LedgerError> {
    let path = path_str(&catalog.path)?;
    let saved: Option<(String, i64, i64, i64)> = conn
        .query_row(
            "SELECT path, collections, photos, revision FROM remembered_catalog WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((saved_path, saved_cols, saved_photos, saved_rev)) = saved else {
        return Err(err("no catalog has been seeded"));
    };
    if saved_rev != revision {
        return Err(Box::new(StaleRevision));
    }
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

/// Checks inside a claim's write transaction that neither the remembered
/// revision nor the catalog file moved since the sync gate validated them.
fn check_gate(tx: &Transaction<'_>, gate: Option<&Gate>) -> Result<(), LedgerError> {
    let Some(gate) = gate else {
        return Ok(());
    };
    check_remembered_catalog(tx, &gate.catalog, gate.revision)?;
    let ready: bool = tx.query_row(
        "SELECT ready FROM remembered_catalog WHERE id = 1",
        [],
        |r| r.get(0),
    )?;
    if !ready {
        return Err(Box::new(StaleRevision));
    }
    let now = view::read_catalog_once(&gate.catalog.path)?;
    if now.view.fingerprint != gate.fingerprint {
        return Err(Box::new(StaleCatalog));
    }
    Ok(())
}

fn uuids_from_read(
    now: &view::CatalogRead,
    catalog: &Path,
    ids: &BTreeSet<i64>,
) -> Result<BTreeMap<i64, String>, LedgerError> {
    let mut resolved = BTreeMap::new();
    for &id in ids {
        let Some(uuid) = now.uuid_of(id) else {
            return Err(err(format!(
                "photo {id} has no UUID in RAWmakase catalog {}",
                catalog.display()
            )));
        };
        resolved.insert(id, uuid.to_owned());
    }
    Ok(resolved)
}

/// Checks remembered catalog identity for `observe`, `resolve_list`, and
/// `resolve_link`, reading the catalog at most once (without waiting or
/// retrying) when needed for a fingerprint check, path move check, or UUID
/// resolution. Returns `(counts_back, resolved_uuids)`.
fn check_and_read(
    tx: &Transaction<'_>,
    catalog: &CatalogId,
    revision: i64,
    fingerprint: Option<&str>,
    ids: &BTreeSet<i64>,
    allow_restore: bool,
) -> Result<(bool, BTreeMap<i64, String>), LedgerError> {
    let path = path_str(&catalog.path)?;
    let saved: Option<(String, i64, i64, i64, i64)> = tx
        .query_row(
            "SELECT path, collections, photos, known, revision FROM remembered_catalog WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((saved_path, saved_cols, saved_photos, known, saved_rev)) = saved else {
        return Err(err("no catalog has been seeded"));
    };
    if saved_rev != revision {
        return Err(Box::new(StaleRevision));
    }
    let path_changed = saved_path != path;
    let counts_back = catalog.collections < saved_cols || catalog.photos < saved_photos;
    if path_changed && (known == 0 || counts_back) {
        return Err(err(format!(
            "catalog {path} is not the seeded catalog ({saved_path})"
        )));
    }
    if !path_changed && counts_back && !allow_restore {
        return Err(err(format!(
            "catalog counts went backwards (got collections={}, photos={}; recorded collections={saved_cols}, photos={saved_photos})",
            catalog.collections, catalog.photos
        )));
    }
    let resolved = if fingerprint.is_some() || path_changed {
        let now = view::read_catalog_once(&catalog.path)?;
        if let Some(fp) = fingerprint
            && now.view.fingerprint != fp
        {
            return Err(Box::new(StaleCatalog));
        }
        if path_changed && !view::matches_moved_catalog(tx, &now.view.collections)? {
            return Err(err(format!(
                "catalog {path} is not the seeded catalog ({saved_path})"
            )));
        }
        uuids_from_read(&now, &catalog.path, ids)?
    } else if !ids.is_empty() {
        view::resolve_photo_uuids_once(&catalog.path, ids)?
    } else {
        BTreeMap::new()
    };
    Ok((counts_back, resolved))
}

fn resolve_checked_uuids(
    catalog: &Path,
    fingerprint: Option<&str>,
    ids: &BTreeSet<i64>,
) -> Result<BTreeMap<i64, String>, LedgerError> {
    if let Some(fp) = fingerprint {
        let now = view::read_catalog_once(catalog)?;
        if now.view.fingerprint != fp {
            return Err(Box::new(StaleCatalog));
        }
        uuids_from_read(&now, catalog, ids)
    } else if !ids.is_empty() {
        view::resolve_photo_uuids_once(catalog, ids)
    } else {
        Ok(BTreeMap::new())
    }
}

fn put_gaps(
    tx: &Transaction<'_>,
    gaps: &Gaps,
    uuids: &BTreeMap<i64, String>,
) -> Result<(), LedgerError> {
    let mut stmt = tx.prepare("INSERT OR IGNORE INTO gaps (photo_uuid, album) VALUES (?1, ?2)")?;
    for (id, albums) in gaps {
        for (uuid, album) in uuids
            .get(id)
            .into_iter()
            .flat_map(|u| albums.iter().map(move |a| (u, a)))
        {
            stmt.execute([uuid, &uri::canonical_api_album(album)?])?;
        }
    }
    Ok(())
}

fn put_list_known(
    tx: &Transaction<'_>,
    collection: i64,
    photos: impl IntoIterator<Item = (i64, bool)>,
) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT OR REPLACE INTO list_known (collection, photo, confirmed) VALUES (?1, ?2, ?3)",
    )?;
    for (photo, confirmed) in photos {
        stmt.execute(params![collection, photo, confirmed])?;
    }
    Ok(())
}

fn bump_after_resolve(
    tx: &Transaction<'_>,
    catalog: &CatalogId,
    revision: i64,
    counts_back: bool,
) -> Result<i64, LedgerError> {
    let next_rev = revision + 1;
    if counts_back {
        tx.execute(
            "UPDATE remembered_catalog SET revision = ?1 WHERE id = 1",
            [next_rev],
        )?;
    } else {
        let path = path_str(&catalog.path)?;
        tx.execute(
            "UPDATE remembered_catalog
             SET file = CASE WHEN path = ?1 THEN file ELSE ?3 END, path = ?1, revision = ?2
             WHERE id = 1",
            params![path, next_rev, view::file_number(&catalog.path)],
        )?;
    }
    Ok(next_rev)
}

fn read_owner(conn: &Connection) -> rusqlite::Result<Option<String>> {
    let sql = "SELECT member FROM owner WHERE id = 1";
    conn.query_row(sql, [], |r| r.get(0)).optional()
}

fn check_owner(conn: &Connection, member: &str) -> Result<(), LedgerError> {
    if let Some(owner) = read_owner(conn)?
        && owner != member
    {
        return Err(Box::new(WrongOwner {
            owner,
            member: member.to_owned(),
        }));
    }
    Ok(())
}

fn ensure_owner(tx: &Transaction<'_>, member: &str) -> Result<(), LedgerError> {
    if member.is_empty() {
        return Err(err("owner member name cannot be empty"));
    }
    check_owner(tx, member)?;
    tx.execute(
        "INSERT OR IGNORE INTO owner (id, member) VALUES (1, ?1)",
        [member],
    )?;
    Ok(())
}

/// Links `collection` and canonical `album` one-to-one. Repeating the exact
/// same link is harmless; either side already linked otherwise, or a collection
/// id that ever was one of the plugin's own lists, is an error.
fn insert_link(
    tx: &Transaction<'_>,
    collection: i64,
    album: &str,
    name: &str,
) -> Result<(), LedgerError> {
    let is_own: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM own_lists WHERE collection = ?1)",
        [collection],
        |r| r.get(0),
    )?;
    if is_own {
        return Err(err(
            "that collection has the id of one of the plugin's own lists",
        ));
    }
    let existing: Option<String> = tx
        .query_row(
            "SELECT album FROM collection_links WHERE collection = ?1",
            [collection],
            |r| r.get(0),
        )
        .optional()?;
    if existing.as_deref() == Some(album) {
        tx.execute(
            "UPDATE collection_links SET name = ?1 WHERE collection = ?2",
            params![name, collection],
        )?;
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
        "INSERT INTO collection_links (collection, album, name) VALUES (?1, ?2, ?3)",
        params![collection, album, name],
    )?;
    tx.execute(
        "DELETE FROM former_links WHERE collection = ?1",
        [collection],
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
                let opened = cur;
                if cur == 0 {
                    tx.execute_batch(BASE_SCHEMA_SQL)?;
                    tx.execute_batch(V5_TABLES_SQL)?;
                    tx.execute_batch(V6_TABLES_SQL)?;
                    cur = SCHEMA_VERSION;
                } else {
                    if cur == 3 {
                        tx.execute_batch(UPGRADE_3_TO_4)?;
                        cur = 4;
                    }
                    if cur == 4 {
                        tx.execute_batch(V5_TABLES_SQL)?;
                        tx.execute_batch(UPGRADE_4_TO_5_ALTERS)?;
                        if opened == 4 {
                            tx.execute("INSERT INTO legacy VALUES (1)", [])?;
                        }
                        cur = 5;
                    }
                    if cur == 5 {
                        tx.execute_batch(V6_TABLES_SQL)?;
                        if opened == 5 {
                            tx.execute(
                                "INSERT INTO old_holds SELECT 1 WHERE EXISTS (SELECT 1 FROM held)",
                                [],
                            )?;
                        }
                        cur = 6;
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
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<Claim, LedgerError> {
        let album_uri = uri::canonical_api_album(&album.uri)?;
        let file_md5 = file_md5.to_ascii_lowercase();
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_owner(&tx, owner)?;
        check_gate(&tx, gate)?;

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
        if let Some(copy) = lately_there(&tx, &album_uri, &file_md5, listed, "", None)? {
            return Ok(Claim::AlreadyThere(copy));
        }

        ensure_owner(&tx, owner)?;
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
                link: safe_url(&album.url).map(str::to_owned),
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
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<Claim, LedgerError> {
        let image = uri::canonical_api_image(image)?;
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_owner(&tx, owner)?;
        check_gate(&tx, gate)?;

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
        if let Some(copy) =
            lately_there(&tx, &album, &file_md5, i64::MAX, &image, Some(photo_uuid))?
        {
            return Ok(Claim::AlreadyThere(copy));
        }

        ensure_owner(&tx, owner)?;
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
                link: link.as_deref().and_then(safe_url).map(str::to_owned),
                started: unix_now(),
            },
        )
    }

    fn finish_upload(&self, id: i64, image: &RemoteImage) -> Result<(), LedgerError> {
        let image_uri = uri::canonical_api_image(&image.uri)?;
        let url = image.url.as_deref().and_then(safe_url);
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
        revision: i64,
        fingerprint: Option<&str>,
        links: &BTreeMap<i64, String>,
        link_names: &BTreeMap<i64, String>,
        held: &BTreeSet<i64>,
        gaps: &Gaps,
        lists: &BTreeMap<i64, OwnList>,
        list_known: &BTreeMap<i64, BTreeMap<i64, bool>>,
    ) -> Result<i64, LedgerError> {
        let path = path_str(&catalog.path)?;
        let canonical_links: Vec<(i64, String, &str)> = links
            .iter()
            .map(|(&col, album)| {
                let name = link_names.get(&col).map(String::as_str).unwrap_or("");
                Ok((col, uri::canonical_api_album(album)?, name))
            })
            .collect::<Result<_, LedgerError>>()?;

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let saved: Option<(String, i64)> = tx
            .query_row(
                "SELECT path, revision FROM remembered_catalog WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let current_rev = saved.as_ref().map_or(0, |(_, rev)| *rev);
        if current_rev != revision {
            return Err(Box::new(StaleRevision));
        }
        let same_path = saved.as_ref().is_some_and(|(p, _)| p == path);
        let ids = held.iter().chain(gaps.keys()).copied().collect();
        let uuids = resolve_checked_uuids(&catalog.path, fingerprint, &ids)?;

        let next_rev = revision + 1;
        let file = view::file_number(&catalog.path);
        tx.execute_batch(
            "DELETE FROM collection_links;
             DELETE FROM list_known;
             DELETE FROM remembered_catalog;",
        )?;
        tx.execute(
            "INSERT INTO remembered_catalog (id, path, collections, photos, revision, file)
             VALUES (1, ?1, ?2, ?3, ?4, ?5)",
            params![path, catalog.collections, catalog.photos, next_rev, file],
        )?;
        if same_path {
            tx.execute("UPDATE own_lists SET active = 0", [])?;
        } else {
            tx.execute_batch("DELETE FROM own_lists; DELETE FROM former_links;")?;
        }
        for (&col, list) in lists {
            tx.execute(
                "INSERT INTO own_lists (collection, name, seen_name, active)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (collection) DO UPDATE
                     SET name = excluded.name, seen_name = excluded.seen_name, active = excluded.active",
                params![col, list.name, list.seen, list.active],
            )?;
        }
        for (col, album, name) in &canonical_links {
            insert_link(&tx, *col, album, name)?;
        }
        for id in held {
            if let Some(uuid) = uuids.get(id) {
                tx.execute(
                    "INSERT OR IGNORE INTO held (photo_uuid) VALUES (?1)",
                    [uuid],
                )?;
            }
        }
        put_gaps(&tx, gaps, &uuids)?;
        for (&col, photos) in list_known {
            put_list_known(&tx, col, photos.iter().map(|(&p, &c)| (p, c)))?;
        }
        tx.commit()?;
        Ok(next_rev)
    }

    fn observe(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        observed: &Observed,
    ) -> Result<i64, LedgerError> {
        let canonical_links: Vec<(i64, String, &str)> = observed
            .links
            .iter()
            .map(|(&col, album)| {
                let name = observed
                    .link_names
                    .get(&col)
                    .map(String::as_str)
                    .unwrap_or("");
                Ok((col, uri::canonical_api_album(album)?, name))
            })
            .collect::<Result<_, LedgerError>>()?;

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let need_uuids: BTreeSet<i64> = observed
            .hold
            .iter()
            .chain(observed.release.iter())
            .chain(observed.ignore.keys())
            .chain(observed.unignore.keys())
            .chain(observed.marked.iter())
            .chain(observed.unmarked.iter())
            .copied()
            .collect();
        let (_, uuids) = check_and_read(
            &tx,
            catalog,
            revision,
            fingerprint,
            &need_uuids,
            observed.restored,
        )?;

        let path = path_str(&catalog.path)?;
        let next_rev = revision + 1;
        tx.execute(
            "UPDATE remembered_catalog
             SET file = CASE WHEN path = ?1 AND NOT ?4 THEN file ELSE ?6 END,
                 path = ?1, collections = ?2, photos = ?3,
                 ready = CASE WHEN ?4 THEN 0 ELSE ready END, revision = ?5
             WHERE id = 1",
            params![
                path,
                catalog.collections,
                catalog.photos,
                observed.restored,
                next_rev,
                view::file_number(&catalog.path)
            ],
        )?;

        for &col in &observed.gone {
            tx.execute(
                "INSERT OR REPLACE INTO former_links (collection, album, name)
                 SELECT collection, album, name FROM collection_links WHERE collection = ?1",
                [col],
            )?;
            tx.execute("DELETE FROM collection_links WHERE collection = ?1", [col])?;
        }
        if observed.restored {
            tx.execute("DELETE FROM former_links", [])?;
        }
        for (col, album, name) in &canonical_links {
            insert_link(&tx, *col, album, name)?;
        }
        for (&col, name) in &observed.link_names {
            if !observed.links.contains_key(&col) && !observed.gone.contains(&col) {
                tx.execute(
                    "UPDATE collection_links SET name = ?1 WHERE collection = ?2",
                    params![name, col],
                )?;
            }
        }
        for &col in &observed.retire_lists {
            tx.execute(
                "UPDATE own_lists SET active = 0 WHERE collection = ?1",
                [col],
            )?;
        }
        for id in &observed.release {
            if let Some(uuid) = uuids.get(id) {
                tx.execute("DELETE FROM held WHERE photo_uuid = ?1", [uuid])?;
            }
        }
        for id in &observed.hold {
            if let Some(uuid) = uuids.get(id) {
                tx.execute(
                    "INSERT OR IGNORE INTO held (photo_uuid) VALUES (?1)",
                    [uuid],
                )?;
            }
        }
        for (id, albums) in &observed.unignore {
            if let Some(uuid) = uuids.get(id) {
                for album in albums {
                    tx.execute(
                        "DELETE FROM gaps WHERE photo_uuid = ?1 AND album = ?2",
                        [uuid, album],
                    )?;
                }
            }
        }
        put_gaps(&tx, &observed.ignore, &uuids)?;
        if observed.sorted {
            tx.execute("DELETE FROM old_holds", [])?;
        }
        for id in &observed.marked {
            if let Some(uuid) = uuids.get(id) {
                tx.execute(
                    "INSERT OR IGNORE INTO marked (photo_uuid) VALUES (?1)",
                    [uuid],
                )?;
            }
        }
        for id in &observed.unmarked {
            if let Some(uuid) = uuids.get(id) {
                tx.execute("DELETE FROM marked WHERE photo_uuid = ?1", [uuid])?;
            }
        }
        tx.execute("DELETE FROM list_known", [])?;
        for (&col, photos) in &observed.list_known {
            if observed.gone.contains(&col) {
                continue;
            }
            put_list_known(&tx, col, photos.iter().map(|(&p, &c)| (p, c)))?;
        }

        tx.commit()?;
        Ok(next_rev)
    }

    fn ready(
        &self,
        catalog: &CatalogId,
        revision: i64,
        finished: Option<&Placed>,
    ) -> Result<i64, LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_remembered_catalog(&tx, catalog, revision)?;
        let next_rev = revision + 1;
        tx.execute(
            "UPDATE remembered_catalog
             SET collections = ?1, photos = ?2, ready = ?3, known = MAX(known, ?3), revision = ?4
             WHERE id = 1",
            params![
                catalog.collections,
                catalog.photos,
                finished.is_some(),
                next_rev
            ],
        )?;
        if let Some(placed) = finished {
            for (list, photos) in &placed.lists {
                tx.execute("DELETE FROM list_known WHERE collection = ?1", [list])?;
                put_list_known(&tx, *list, photos.iter().map(|&p| (p, true)))?;
            }
            tx.execute_batch("DELETE FROM legacy;")?;
        }
        tx.commit()?;
        Ok(next_rev)
    }

    fn placing(
        &self,
        catalog: &CatalogId,
        revision: i64,
        list: i64,
        photos: &BTreeMap<i64, bool>,
    ) -> Result<i64, LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_remembered_catalog(&tx, catalog, revision)?;
        let next_rev = revision + 1;
        tx.execute(
            "UPDATE remembered_catalog
             SET collections = ?1, photos = ?2, revision = ?3
             WHERE id = 1",
            params![catalog.collections, catalog.photos, next_rev],
        )?;
        tx.execute("DELETE FROM list_known WHERE collection = ?1", [list])?;
        put_list_known(&tx, list, photos.iter().map(|(&p, &c)| (p, c)))?;
        tx.commit()?;
        Ok(next_rev)
    }

    fn own(
        &self,
        catalog: &CatalogId,
        revision: i64,
        name: &str,
        collection: i64,
    ) -> Result<i64, LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_remembered_catalog(&tx, catalog, revision)?;
        let next_rev = revision + 1;
        tx.execute(
            "UPDATE remembered_catalog
             SET collections = ?1, photos = ?2, revision = ?3
             WHERE id = 1",
            params![catalog.collections, catalog.photos, next_rev],
        )?;
        tx.execute(
            "INSERT INTO own_lists (collection, name, seen_name, active) VALUES (?1, ?2, ?2, 1)
             ON CONFLICT (collection) DO UPDATE
                 SET name = excluded.name, seen_name = excluded.seen_name, active = 1",
            params![collection, name],
        )?;
        tx.commit()?;
        Ok(next_rev)
    }

    fn link(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        album: &str,
        path: &[String],
        creation: Option<i64>,
        owner: Option<&str>,
    ) -> Result<i64, LedgerError> {
        let album = uri::canonical_api_album(album)?;
        let path_json = serde_json::to_string(path)?;
        let fallback_name = path.last().map(|s| s.trim()).unwrap_or("");
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(member) = owner {
            check_owner(&tx, member)?;
        }
        check_remembered_catalog(&tx, catalog, revision)?;
        let col_name = if let Some(fp) = fingerprint {
            let now = view::read_catalog_once(&catalog.path)?;
            if now.view.fingerprint != fp {
                return Err(Box::new(StaleCatalog));
            }
            now.view
                .collections
                .get(&collection)
                .map(|c| c.name.clone())
                .unwrap_or_else(|| fallback_name.to_owned())
        } else {
            fallback_name.to_owned()
        };
        let next_rev = revision + 1;
        tx.execute(
            "UPDATE remembered_catalog
             SET collections = ?1, photos = ?2, revision = ?3
             WHERE id = 1",
            params![catalog.collections, catalog.photos, next_rev],
        )?;
        insert_link(&tx, collection, &album, &col_name)?;
        if fingerprint.is_none() {
            tx.execute("DELETE FROM gaps WHERE album = ?1", [&album])?;
        }
        tx.execute(
            "INSERT INTO galleries (album, path) VALUES (?1, ?2)
             ON CONFLICT (album) DO UPDATE SET path = excluded.path",
            params![album, path_json],
        )?;
        if let Some(id) = creation {
            settle_creation(&tx, id, true)?;
        }
        if let Some(member) = owner {
            ensure_owner(&tx, member)?;
        }
        tx.commit()?;
        Ok(next_rev)
    }

    fn resolve_list(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        new_name: Option<&str>,
    ) -> Result<i64, LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (counts_back, _) =
            check_and_read(&tx, catalog, revision, fingerprint, &BTreeSet::new(), true)?;
        let updated = match new_name {
            Some(name) => tx.execute(
                "UPDATE own_lists SET seen_name = ?1 WHERE collection = ?2 AND active = 1",
                params![name, collection],
            )?,
            None => {
                let n = tx.execute(
                    "UPDATE own_lists SET active = 0 WHERE collection = ?1 AND active = 1",
                    [collection],
                )?;
                tx.execute("DELETE FROM list_known WHERE collection = ?1", [collection])?;
                n
            }
        };
        if updated == 0 {
            return Err(err("that collection is no longer an active list"));
        }
        let next_rev = bump_after_resolve(&tx, catalog, revision, counts_back)?;
        tx.commit()?;
        Ok(next_rev)
    }

    fn resolve_link(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        new_name: Option<&str>,
        hold: &BTreeSet<i64>,
    ) -> Result<i64, LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let hold_ids = if new_name.is_none() {
            hold
        } else {
            &BTreeSet::new()
        };
        let (counts_back, uuids) =
            check_and_read(&tx, catalog, revision, fingerprint, hold_ids, true)?;
        let updated = match new_name {
            Some(name) => tx.execute(
                "UPDATE collection_links SET name = ?1 WHERE collection = ?2",
                params![name, collection],
            )?,
            None => {
                let n = tx.execute(
                    "DELETE FROM collection_links WHERE collection = ?1",
                    [collection],
                )?;
                if n > 0 {
                    for id in hold {
                        if let Some(uuid) = uuids.get(id) {
                            tx.execute(
                                "INSERT OR IGNORE INTO held (photo_uuid) VALUES (?1)",
                                [uuid],
                            )?;
                        }
                    }
                }
                n
            }
        };
        if updated == 0 {
            return Err(err("that collection is no longer linked"));
        }
        let next_rev = bump_after_resolve(&tx, catalog, revision, counts_back)?;
        tx.commit()?;
        Ok(next_rev)
    }

    fn unmark(&self, photo_uuid: &str) -> Result<(), LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = tx.execute("DELETE FROM marked WHERE photo_uuid = ?1", [photo_uuid])?;
        if deleted > 0 {
            tx.execute(
                "UPDATE remembered_catalog SET revision = revision + 1 WHERE id = 1",
                [],
            )?;
        }
        tx.commit()?;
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
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<CreationClaim, LedgerError> {
        let folder_flag = i64::from(folder);
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_owner(&tx, owner)?;
        check_gate(&tx, gate)?;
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
        ensure_owner(&tx, owner)?;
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
