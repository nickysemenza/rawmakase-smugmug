use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use contract::{LedgerError, MatchReport, PublishedCopy};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params};

use crate::{Store, err};

const MAX_PROBLEMS: usize = 50;
const CATALOG_BUSY_TIMEOUT: Duration = Duration::from_millis(500);
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

struct ProblemList {
    items: Vec<String>,
    omitted: usize,
}

impl ProblemList {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            omitted: 0,
        }
    }

    fn push(&mut self, msg: String) {
        if self.items.len() < MAX_PROBLEMS {
            self.items.push(msg);
        } else {
            self.omitted += 1;
        }
    }

    fn finish(mut self) -> Vec<String> {
        if self.omitted > 0 {
            let noun = if self.omitted == 1 {
                "problem"
            } else {
                "problems"
            };
            self.items
                .push(format!("... and {} more {noun}", self.omitted));
        }
        self.items
    }
}

struct LrRemoteRow {
    photo_id: i64,
    remote_id: Option<String>,
    url: Option<String>,
    remote_collection_id: Option<String>,
    has_image_row: bool,
    idx_filename: Option<String>,
    base_name: Option<String>,
    extension: Option<String>,
}

struct RmkPhoto {
    filename: String,
    uuid: Option<String>,
}

pub(crate) fn run(
    store: &Store,
    lightroom: &Path,
    rawmakase: &Path,
    apply: bool,
) -> Result<MatchReport, LedgerError> {
    let lr_conn = open_catalog_readonly(lightroom, "Lightroom")?;
    validate_lightroom_catalog(&lr_conn)?;

    let mut rmk_conn = open_catalog_readonly(rawmakase, "RAWmakase")?;
    validate_rawmakase_catalog(&rmk_conn)?;

    let lr_rows = read_lightroom_rows(&lr_conn).map_err(|e| map_catalog_err(e, "Lightroom"))?;

    let mut report = MatchReport::default();
    let mut problems = ProblemList::new();
    let mut candidates: Vec<PublishedCopy> = Vec::new();
    let mut rmk_cache: HashMap<i64, Option<RmkPhoto>> = HashMap::new();
    let rmk_tx = rmk_conn
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(|e| map_catalog_err(e, "RAWmakase"))?;
    let mut rmk_stmt = rmk_tx
        .prepare(
            "SELECT p.filename, u.uuid
             FROM photos p
             LEFT JOIN photo_uuids u ON u.photo = p.id
             WHERE p.id = ?1",
        )
        .map_err(|e| map_catalog_err(e, "RAWmakase"))?;

    let mut id_found: usize = 0;
    let mut missing_in_rmk: usize = 0;
    let mut filename_mismatched: usize = 0;

    for row in lr_rows {
        let Some(remote_id) = row.remote_id.as_deref().map(str::trim) else {
            continue;
        };
        if remote_id.is_empty() {
            continue;
        }

        let Some(image_uri) = normalize_image_uri(remote_id) else {
            // Plain numeric IDs (Flickr) and other non-SmugMug services.
            report.other_services += 1;
            continue;
        };

        report.published += 1;

        let Some(album_uri) = row
            .remote_collection_id
            .as_deref()
            .map(str::trim)
            .and_then(normalize_album_uri)
        else {
            problems.push(format!(
                "image {image_uri} (photo {}): missing or unrecognized SmugMug album",
                row.photo_id
            ));
            continue;
        };

        let Some(lr_filename) = lightroom_filename(&row) else {
            problems.push(format!(
                "image {image_uri} (photo {}): missing file name in Lightroom catalog",
                row.photo_id
            ));
            continue;
        };

        let rmk_entry = match rmk_cache.entry(row.photo_id) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let fetched = rmk_stmt
                    .query_row([row.photo_id], |r| {
                        Ok(RmkPhoto {
                            filename: r.get(0)?,
                            uuid: r.get(1)?,
                        })
                    })
                    .optional()
                    .map_err(|err| map_catalog_err(err, "RAWmakase"))?;
                e.insert(fetched)
            }
        };

        let Some(rmk_photo) = rmk_entry.as_ref() else {
            missing_in_rmk += 1;
            problems.push(format!(
                "image {image_uri} (photo {}, {lr_filename}): photo not found in RAWmakase catalog",
                row.photo_id
            ));
            continue;
        };

        id_found += 1;

        if !lr_filename.eq_ignore_ascii_case(&rmk_photo.filename) {
            filename_mismatched += 1;
            problems.push(format!(
                "image {image_uri} (photo {}): file name mismatch (Lightroom {:?}, RAWmakase {:?})",
                row.photo_id, lr_filename, rmk_photo.filename
            ));
            continue;
        }

        let Some(photo_uuid) = rmk_photo
            .uuid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            problems.push(format!(
                "image {image_uri} (photo {}, {lr_filename}): missing UUID in RAWmakase photo_uuids",
                row.photo_id
            ));
            continue;
        };

        let url = row.url.filter(|u| !u.is_empty());
        candidates.push(PublishedCopy {
            photo_uuid: photo_uuid.to_owned(),
            album: album_uri,
            image: image_uri,
            url,
        });
    }

    drop(rmk_stmt);
    drop(rmk_tx);
    drop(rmk_conn);
    drop(lr_conn);

    // Reject catalogs that don't belong together before writing anything.
    let looked_up = id_found + missing_in_rmk;
    let mismatch_majority = id_found > 0 && filename_mismatched * 2 > id_found;
    let all_missing = looked_up >= 2 && id_found == 0;
    if mismatch_majority || all_missing {
        return Err(err(format!(
            "Lightroom and RAWmakase catalogs do not appear to belong together \
             ({filename_mismatched} of {id_found} matched IDs had different file names; \
             {} of {} SmugMug copies matched)",
            candidates.len(),
            report.published
        )));
    }

    reconcile_with_ledger(store, candidates, &mut report, &mut problems, apply)?;
    report.problems = problems.finish();
    Ok(report)
}

fn reconcile_with_ledger(
    store: &Store,
    candidates: Vec<PublishedCopy>,
    report: &mut MatchReport,
    problems: &mut ProblemList,
    apply: bool,
) -> Result<(), LedgerError> {
    let mut conn = store.lock_conn()?;
    let tx = if apply {
        conn.transaction_with_behavior(TransactionBehavior::Immediate)?
    } else {
        conn.transaction_with_behavior(TransactionBehavior::Deferred)?
    };

    let mut existing: HashMap<String, (String, String)> = HashMap::new();
    {
        let mut stmt = tx.prepare("SELECT image, photo_uuid, album FROM published_copies")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (image, photo_uuid, album) = row?;
            existing.insert(image, (photo_uuid, album));
        }
    }

    let mut insert_stmt = if apply {
        Some(tx.prepare(
            "INSERT INTO published_copies (image, photo_uuid, album, url)
             VALUES (?1, ?2, ?3, ?4)",
        )?)
    } else {
        None
    };
    let mut repoint_stmt = if apply {
        Some(tx.prepare(
            "UPDATE published_copies
             SET photo_uuid = ?1
             WHERE image = ?2",
        )?)
    } else {
        None
    };

    let mut matched_photos: HashSet<String> = HashSet::new();
    let mut matched_galleries: HashSet<String> = HashSet::new();

    for copy in candidates {
        match existing.get(&copy.image) {
            Some((_, existing_album)) if existing_album != &copy.album => {
                report.already_known += 1;
                problems.push(format!(
                    "image {}: already recorded in album {}, Lightroom has {}; left unchanged",
                    copy.image, existing_album, copy.album
                ));
            }
            Some((existing_uuid, _)) if existing_uuid == &copy.photo_uuid => {
                report.already_known += 1;
                report.matched += 1;
                matched_photos.insert(copy.photo_uuid);
                matched_galleries.insert(copy.album);
            }
            Some(_) => {
                // Same image and album, but RAWmakase UUID changed: repoint to new UUID.
                if let Some(stmt) = repoint_stmt.as_mut() {
                    stmt.execute(params![copy.photo_uuid, copy.image])?;
                }
                existing.insert(
                    copy.image.clone(),
                    (copy.photo_uuid.clone(), copy.album.clone()),
                );
                report.matched += 1;
                matched_photos.insert(copy.photo_uuid);
                matched_galleries.insert(copy.album);
            }
            None => {
                if let Some(stmt) = insert_stmt.as_mut() {
                    stmt.execute(params![copy.image, copy.photo_uuid, copy.album, copy.url])?;
                }
                existing.insert(
                    copy.image.clone(),
                    (copy.photo_uuid.clone(), copy.album.clone()),
                );
                report.matched += 1;
                matched_photos.insert(copy.photo_uuid);
                matched_galleries.insert(copy.album);
            }
        }
    }

    drop(insert_stmt);
    drop(repoint_stmt);

    if apply {
        tx.commit()?;
    }

    report.photos = matched_photos.len();
    report.galleries = matched_galleries.len();
    Ok(())
}

fn read_lightroom_rows(conn: &Connection) -> rusqlite::Result<Vec<LrRemoteRow>> {
    let mut stmt = conn.prepare(
        "SELECT
            rp.photo,
            CAST(rp.remoteId AS TEXT),
            CAST(rp.url AS TEXT),
            CAST(pc.remoteCollectionId AS TEXT),
            img.id_local IS NOT NULL,
            CAST(f.idx_filename AS TEXT),
            CAST(f.baseName AS TEXT),
            CAST(f.extension AS TEXT)
         FROM AgRemotePhoto rp
         LEFT JOIN AgLibraryPublishedCollection pc ON pc.id_local = rp.collection
         LEFT JOIN Adobe_images img ON img.id_local = rp.photo
         LEFT JOIN AgLibraryFile f ON f.id_local = img.rootFile
         ORDER BY rp.id_local",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(LrRemoteRow {
            photo_id: row.get(0)?,
            remote_id: row.get(1)?,
            url: row.get(2)?,
            remote_collection_id: row.get(3)?,
            has_image_row: row.get(4)?,
            idx_filename: row.get(5)?,
            base_name: row.get(6)?,
            extension: row.get(7)?,
        })
    })?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn lightroom_filename(row: &LrRemoteRow) -> Option<String> {
    if !row.has_image_row {
        return None;
    }
    if let Some(idx) = row
        .idx_filename
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(idx.to_owned());
    }
    let base = row
        .base_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    match row
        .extension
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(ext) => Some(format!("{base}.{ext}")),
        None => Some(base.to_owned()),
    }
}

fn normalize_image_uri(raw: &str) -> Option<String> {
    let key = raw
        .strip_prefix("/api/v2/image/")
        .or_else(|| raw.strip_prefix("/image/"))?;
    if key.is_empty() || key.contains('/') {
        return None;
    }
    Some(format!("/api/v2/image/{key}"))
}

fn normalize_album_uri(raw: &str) -> Option<String> {
    let key = raw
        .strip_prefix("/api/v2/album/")
        .or_else(|| raw.strip_prefix("/album/"))?;
    if key.is_empty() || key.contains('/') {
        return None;
    }
    Some(format!("/api/v2/album/{key}"))
}

fn open_catalog_readonly(path: &Path, app_name: &str) -> Result<Connection, LedgerError> {
    let meta = fs::metadata(path).map_err(|e| {
        err(format!(
            "cannot open {app_name} catalog {}: {e}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(err(format!(
            "{app_name} catalog path is not a file: {}",
            path.display()
        )));
    }

    let mut header = [0u8; 20];
    let mut file = File::open(path).map_err(|e| {
        err(format!(
            "cannot read {app_name} catalog {}: {e}",
            path.display()
        ))
    })?;
    file.read_exact(&mut header).map_err(|_| {
        err(format!(
            "{app_name} catalog is not a valid SQLite database: {}",
            path.display()
        ))
    })?;
    if &header[..16] != SQLITE_MAGIC {
        return Err(err(format!(
            "{app_name} catalog is not a SQLite database: {}",
            path.display()
        )));
    }
    let is_wal_header = header[18] == 2 || header[19] == 2;

    let journal_path = sidecar_path(path, "-journal");
    if file_is_nonempty(&journal_path) {
        return Err(err(format!(
            "cannot safely read {app_name} catalog read-only while an active journal file exists; \
             close {app_name} and try again"
        )));
    }

    let wal_path = sidecar_path(path, "-wal");
    let shm_path = sidecar_path(path, "-shm");
    let wal_nonempty = file_is_nonempty(&wal_path);
    let shm_exists = shm_path.exists();

    if wal_nonempty && !shm_exists {
        return Err(err(format!(
            "cannot safely read {app_name} catalog read-only because an uncheckpointed WAL file \
             exists without a WAL index; close {app_name} and try again"
        )));
    }

    // Use immutable=1 when the database header is WAL-mode and no pending WAL
    // frames exist: otherwise SQLite in mode=ro would create -wal/-shm sidecars.
    // When a non-empty WAL + existing -shm are present (app currently open), or
    // for rollback-journal databases without a hot journal, mode=ro reads safely
    // without creating any new sidecar files.
    let immutable = is_wal_header && !wal_nonempty;
    let uri = sqlite_readonly_uri(path, immutable)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    let conn =
        Connection::open_with_flags(&uri, flags).map_err(|e| map_catalog_err(e, app_name))?;
    conn.busy_timeout(CATALOG_BUSY_TIMEOUT)
        .map_err(|e| map_catalog_err(e, app_name))?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|e| map_catalog_err(e, app_name))?;

    // Verify the catalog is readable right away (catches exclusive locks / unreadable WAL).
    let _: i64 = conn
        .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
        .map_err(|e| map_catalog_err(e, app_name))?;

    Ok(conn)
}

fn sqlite_readonly_uri(path: &Path, immutable: bool) -> Result<String, LedgerError> {
    let abs: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let raw = abs
        .to_str()
        .ok_or_else(|| err("catalog path is not valid UTF-8"))?;

    let mut encoded = String::with_capacity(raw.len() + 32);
    encoded.push_str("file:");
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            other => encoded.push(other),
        }
    }
    if immutable {
        encoded.push_str("?mode=ro&immutable=1");
    } else {
        encoded.push_str("?mode=ro");
    }
    Ok(encoded)
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

fn file_is_nonempty(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false)
}

fn map_catalog_err(e: rusqlite::Error, app_name: &str) -> LedgerError {
    if let rusqlite::Error::SqliteFailure(ffi_err, _) = &e
        && matches!(
            ffi_err.code,
            ErrorCode::DatabaseBusy
                | ErrorCode::DatabaseLocked
                | ErrorCode::ReadOnly
                | ErrorCode::CannotOpen
                | ErrorCode::FileLockingProtocolFailed
        )
    {
        return err(format!(
            "cannot safely read {app_name} catalog read-only ({e}); close {app_name} and try again"
        ));
    }
    err(format!("error reading {app_name} catalog: {e}"))
}

fn table_names(conn: &Connection, app_name: &str) -> Result<HashSet<String>, LedgerError> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type IN ('table', 'view')")
        .map_err(|e| map_catalog_err(e, app_name))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| map_catalog_err(e, app_name))?;
    let mut names = HashSet::new();
    for row in rows {
        names.insert(row.map_err(|e| map_catalog_err(e, app_name))?);
    }
    Ok(names)
}

fn validate_lightroom_catalog(conn: &Connection) -> Result<(), LedgerError> {
    let tables = table_names(conn, "Lightroom")?;
    let required = [
        "AgRemotePhoto",
        "AgLibraryPublishedCollection",
        "Adobe_images",
        "AgLibraryFile",
    ];
    let missing: Vec<&str> = required
        .into_iter()
        .filter(|name| !tables.contains(*name))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    if tables.contains("photos") && (tables.contains("photo_uuids") || tables.contains("sources")) {
        return Err(err(format!(
            "expected a Lightroom catalog, but this looks like a RAWmakase catalog \
             (missing Lightroom tables: {})",
            missing.join(", ")
        )));
    }
    Err(err(format!(
        "not a valid Lightroom catalog: missing required table(s): {}",
        missing.join(", ")
    )))
}

fn validate_rawmakase_catalog(conn: &Connection) -> Result<(), LedgerError> {
    let tables = table_names(conn, "RAWmakase")?;
    let has_photos = tables.contains("photos");
    let has_uuids = tables.contains("photo_uuids");
    if has_photos && has_uuids {
        return Ok(());
    }
    if !has_photos && tables.contains("Adobe_images") {
        return Err(err(
            "expected a RAWmakase catalog, but this looks like a Lightroom catalog \
             (missing RAWmakase tables: photos, photo_uuids)",
        ));
    }
    if has_photos && !has_uuids {
        return Err(err(
            "RAWmakase catalog is missing the photo_uuids table (required to match photos to plugin UUIDs)",
        ));
    }
    let mut missing = Vec::new();
    if !has_photos {
        missing.push("photos");
    }
    if !has_uuids {
        missing.push("photo_uuids");
    }
    Err(err(format!(
        "not a valid RAWmakase catalog: missing required table(s): {}",
        missing.join(", ")
    )))
}
