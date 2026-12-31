//! Opening the ledger database and upgrading older schemas.

use std::path::Path;
use std::time::Duration;

use contract::LedgerError;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};

use crate::{backup, err};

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

pub(crate) fn open(path: &Path) -> Result<Connection, LedgerError> {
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
                let source = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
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

    Ok(conn)
}
