use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use contract::{CatalogBusy, LedgerError, MatchReport, PublishedCopy};
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};

use crate::plan_hash::PlanHash;
use crate::uri::{LrImageId, canonical_lightroom_album, classify_lightroom_image};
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
    master_image: Option<i64>,
    idx_filename: Option<String>,
    base_name: Option<String>,
    extension: Option<String>,
    path_from_root: Option<String>,
    absolute_path: Option<String>,
}

struct RmkPhoto {
    filename: String,
    original_path: String,
    master_id: Option<i64>,
    uuid: Option<String>,
}

struct LedgerCopy {
    photo_uuid: String,
    album: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ImageRemap {
    image: String,
    old_uuid: String,
    new_uuid: String,
}

struct ImportPlan {
    report: MatchReport,
    image_remaps: Vec<ImageRemap>,
    inserts: Vec<PublishedCopy>,
    /// Each gallery's folders and name. Only for show, so not in the digest.
    galleries: BTreeMap<String, Vec<String>>,
}

pub(crate) fn run(
    store: &Store,
    lightroom: &Path,
    rawmakase: &Path,
    approved: Option<&str>,
) -> Result<MatchReport, LedgerError> {
    let mut conn = store.lock_conn()?;
    if let Some(expected_plan) = approved {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let unsettled: i64 = tx.query_row(
            "SELECT COUNT(*) FROM sends WHERE state = 'unsettled'",
            [],
            |r| r.get(0),
        )?;
        if unsettled > 0 {
            return Err(err(format!(
                "cannot apply import while {unsettled} send(s) are unsettled; settle or abandon them first"
            )));
        }

        // Recompute everything inside the write transaction so neither the
        // catalogs nor the ledger can drift between preview and apply.
        let computed = compute_plan(&tx, lightroom, rawmakase)?;
        if computed.report.plan != expected_plan {
            return Err(err(format!(
                "import plan changed since preview (expected {expected_plan}, got {}); run preview again before applying",
                computed.report.plan
            )));
        }

        apply_plan(&tx, &computed)?;
        tx.commit()?;
        Ok(computed.report)
    } else {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let computed = compute_plan(&tx, lightroom, rawmakase)?;
        Ok(computed.report)
    }
}

fn apply_plan(tx: &Transaction<'_>, plan: &ImportPlan) -> Result<(), LedgerError> {
    if !plan.image_remaps.is_empty() {
        let mut remap_stmt = tx.prepare(
            "UPDATE published_copies
             SET photo_uuid = ?1
             WHERE image = ?2 AND photo_uuid = ?3",
        )?;
        let mut moved_uuids: BTreeMap<&str, &str> = BTreeMap::new();
        for remap in &plan.image_remaps {
            let changed =
                remap_stmt.execute(params![remap.new_uuid, remap.image, remap.old_uuid])?;
            if changed != 1 {
                return Err(err(format!(
                    "expected to remap image {} from {}, updated {changed} rows",
                    remap.image, remap.old_uuid
                )));
            }
            moved_uuids.insert(&remap.old_uuid, &remap.new_uuid);
        }
        let mut mark_insert = tx.prepare(
            "INSERT OR IGNORE INTO marked (photo_uuid)
             SELECT ?1 FROM marked WHERE photo_uuid = ?2",
        )?;
        let mut mark_delete = tx.prepare("DELETE FROM marked WHERE photo_uuid = ?1")?;
        let mut hold_insert = tx.prepare(
            "INSERT OR IGNORE INTO held (photo_uuid)
             SELECT ?1 FROM held WHERE photo_uuid = ?2",
        )?;
        let mut hold_delete = tx.prepare("DELETE FROM held WHERE photo_uuid = ?1")?;
        let mut gap_insert = tx.prepare(
            "INSERT OR IGNORE INTO gaps (photo_uuid, album)
             SELECT ?1, album FROM gaps WHERE photo_uuid = ?2",
        )?;
        let mut gap_delete = tx.prepare("DELETE FROM gaps WHERE photo_uuid = ?1")?;
        let mut moved_state = false;
        for (old_uuid, new_uuid) in moved_uuids {
            mark_insert.execute(params![new_uuid, old_uuid])?;
            moved_state |= mark_delete.execute([old_uuid])? > 0;
            hold_insert.execute(params![new_uuid, old_uuid])?;
            moved_state |= hold_delete.execute([old_uuid])? > 0;
            gap_insert.execute(params![new_uuid, old_uuid])?;
            moved_state |= gap_delete.execute([old_uuid])? > 0;
        }
        if moved_state {
            tx.execute(
                "UPDATE remembered_catalog SET revision = revision + 1 WHERE id = 1",
                [],
            )?;
        }
    }

    if !plan.inserts.is_empty() {
        let mut insert_stmt = tx.prepare(
            "INSERT INTO published_copies (image, photo_uuid, album, url)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for copy in &plan.inserts {
            insert_stmt.execute(params![copy.image, copy.photo_uuid, copy.album, copy.url])?;
        }
    }
    let mut gallery_stmt = tx.prepare(
        "INSERT INTO galleries (album, path) VALUES (?1, ?2)
         ON CONFLICT (album) DO UPDATE SET path = excluded.path",
    )?;
    for (album, path) in &plan.galleries {
        gallery_stmt.execute(params![album, serde_json::to_string(path)?])?;
    }
    Ok(())
}

fn compute_plan(
    ledger_tx: &Transaction<'_>,
    lightroom: &Path,
    rawmakase: &Path,
) -> Result<ImportPlan, LedgerError> {
    let lr_conn = open_catalog_readonly(lightroom, "Lightroom")?;
    validate_lightroom_catalog(&lr_conn)?;

    let galleries = read_gallery_paths(&lr_conn).map_err(|e| map_catalog_err(e, "Lightroom"))?;

    let mut rmk_conn = open_catalog_readonly(rawmakase, "RAWmakase")?;
    validate_rawmakase_catalog(&rmk_conn)?;

    let lr_rows = read_lightroom_rows(&lr_conn).map_err(|e| map_catalog_err(e, "Lightroom"))?;

    let mut report = MatchReport::default();
    let mut problems = ProblemList::new();

    // Group Lightroom SmugMug rows by canonical image URI before matching or
    // applying anything so conflicting claims record none of them.
    let mut by_image: BTreeMap<String, Vec<LrRemoteRow>> = BTreeMap::new();
    for row in lr_rows {
        let Some(remote_id) = row.remote_id.as_deref().map(str::trim) else {
            continue;
        };
        if remote_id.is_empty() {
            continue;
        }
        match classify_lightroom_image(remote_id) {
            LrImageId::SmugMug(image_uri) => {
                report.published += 1;
                by_image.entry(image_uri).or_default().push(row);
            }
            LrImageId::MalformedSmugMug => {
                report.published += 1;
                problems.push(format!(
                    "photo {}: malformed SmugMug image URI {remote_id:?}",
                    row.photo_id
                ));
            }
            LrImageId::OtherService => {
                report.other_services += 1;
            }
        }
    }

    let rmk_tx = rmk_conn
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(|e| map_catalog_err(e, "RAWmakase"))?;
    let mut rmk_stmt = rmk_tx
        .prepare(
            "SELECT p.filename, p.original_path, p.master_id, u.uuid
             FROM photos p
             LEFT JOIN photo_uuids u ON u.photo = p.id
             WHERE p.id = ?1",
        )
        .map_err(|e| map_catalog_err(e, "RAWmakase"))?;

    let mut rmk_cache: HashMap<i64, Option<RmkPhoto>> = HashMap::new();
    let mut candidates: Vec<PublishedCopy> = Vec::new();
    let mut conflicted_images: BTreeSet<String> = BTreeSet::new();
    let mut id_found: usize = 0;
    let mut missing_in_rmk: usize = 0;
    let mut path_or_name_mismatched: usize = 0;

    for (image_uri, group) in by_image {
        let first_photo = group[0].photo_id;
        let first_album = group[0]
            .remote_collection_id
            .as_deref()
            .map(str::trim)
            .and_then(canonical_lightroom_album);

        let conflicts = group.iter().skip(1).any(|r| {
            let album = r
                .remote_collection_id
                .as_deref()
                .map(str::trim)
                .and_then(canonical_lightroom_album);
            r.photo_id != first_photo || album != first_album
        });
        if conflicts {
            conflicted_images.insert(image_uri.clone());
            problems.push(format!(
                "image {image_uri}: claimed by multiple Lightroom rows for different photos or albums; skipped"
            ));
            continue;
        }

        let Some(album_uri) = first_album else {
            conflicted_images.insert(image_uri.clone());
            problems.push(format!(
                "image {image_uri} (photo {first_photo}): missing or malformed SmugMug album URI"
            ));
            continue;
        };

        let url = group
            .iter()
            .find_map(|r| r.url.as_deref().and_then(contract::safe_url))
            .map(str::to_owned);
        let row = &group[0];

        let Some(lr_filename) = lightroom_filename(row) else {
            conflicted_images.insert(image_uri.clone());
            problems.push(format!(
                "image {image_uri} (photo {first_photo}): missing file name in Lightroom catalog"
            ));
            continue;
        };
        let Some(lr_original_path) = lightroom_original_path(row, &lr_filename) else {
            conflicted_images.insert(image_uri.clone());
            problems.push(format!(
                "image {image_uri} (photo {first_photo}, {lr_filename}): missing folder path in Lightroom catalog"
            ));
            continue;
        };

        let rmk_entry = match rmk_cache.entry(first_photo) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let fetched = rmk_stmt
                    .query_row([first_photo], |r| {
                        Ok(RmkPhoto {
                            filename: r.get(0)?,
                            original_path: r.get(1)?,
                            master_id: r.get(2)?,
                            uuid: r.get(3)?,
                        })
                    })
                    .optional()
                    .map_err(|err| map_catalog_err(err, "RAWmakase"))?;
                e.insert(fetched)
            }
        };

        let Some(rmk_photo) = rmk_entry.as_ref() else {
            missing_in_rmk += 1;
            conflicted_images.insert(image_uri.clone());
            problems.push(format!(
                "image {image_uri} (photo {first_photo}, {lr_filename}): photo not found in RAWmakase catalog"
            ));
            continue;
        };

        id_found += 1;

        if lr_filename != rmk_photo.filename {
            path_or_name_mismatched += 1;
            conflicted_images.insert(image_uri.clone());
            problems.push(format!(
                "image {image_uri} (photo {first_photo}): file name mismatch (Lightroom {:?}, RAWmakase {:?})",
                lr_filename, rmk_photo.filename
            ));
            continue;
        }

        if lr_original_path != rmk_photo.original_path {
            path_or_name_mismatched += 1;
            conflicted_images.insert(image_uri.clone());
            problems.push(format!(
                "image {image_uri} (photo {first_photo}): original path mismatch (Lightroom {:?}, RAWmakase {:?})",
                lr_original_path, rmk_photo.original_path
            ));
            continue;
        }

        if row.master_image != rmk_photo.master_id {
            conflicted_images.insert(image_uri.clone());
            problems.push(format!(
                "image {image_uri} (photo {first_photo}, {lr_filename}): master/virtual-copy mismatch (Lightroom {:?}, RAWmakase {:?})",
                row.master_image, rmk_photo.master_id
            ));
            continue;
        }

        let Some(photo_uuid) = rmk_photo
            .uuid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            conflicted_images.insert(image_uri.clone());
            problems.push(format!(
                "image {image_uri} (photo {first_photo}, {lr_filename}): missing UUID in RAWmakase photo_uuids"
            ));
            continue;
        };

        candidates.push(PublishedCopy {
            photo_uuid: photo_uuid.to_owned(),
            album: album_uri,
            image: image_uri,
            url,
        });
    }

    // Reject catalogs that don't belong together before planning or writing.
    let looked_up = id_found + missing_in_rmk;
    let mismatch_majority = id_found > 0 && path_or_name_mismatched * 2 > id_found;
    let all_missing = looked_up >= 2 && id_found == 0;
    if mismatch_majority || all_missing {
        return Err(err(format!(
            "Lightroom and RAWmakase catalogs do not appear to belong together \
             ({path_or_name_mismatched} of {id_found} matched IDs differed in file name or original path; \
             {} of {} SmugMug copies matched)",
            candidates.len(),
            report.published
        )));
    }

    // Load current ledger state.
    let mut existing: BTreeMap<String, LedgerCopy> = BTreeMap::new();
    let mut existing_by_uuid: BTreeMap<String, Vec<String>> = BTreeMap::new();
    {
        let mut stmt =
            ledger_tx.prepare("SELECT image, photo_uuid, album FROM published_copies")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (image, photo_uuid, album) = row?;
            existing_by_uuid
                .entry(photo_uuid.clone())
                .or_default()
                .push(image.clone());
            existing.insert(image, LedgerCopy { photo_uuid, album });
        }
    }
    for images in existing_by_uuid.values_mut() {
        images.sort();
    }

    // Cache lookup of whether a recorded photo_uuid exists in this RAWmakase catalog.
    let mut uuid_exists_stmt = rmk_tx
        .prepare("SELECT 1 FROM photo_uuids WHERE uuid = ?1")
        .map_err(|e| map_catalog_err(e, "RAWmakase"))?;
    let mut uuid_in_rmk_cache: HashMap<String, bool> = HashMap::new();
    let mut uuid_in_rmk = |uuid: &str| -> Result<bool, LedgerError> {
        if let Some(&present) = uuid_in_rmk_cache.get(uuid) {
            return Ok(present);
        }
        let present = uuid_exists_stmt
            .query_row([uuid], |_| Ok(()))
            .optional()
            .map_err(|e| map_catalog_err(e, "RAWmakase"))?
            .is_some();
        uuid_in_rmk_cache.insert(uuid.to_owned(), present);
        Ok(present)
    };

    // Pass 1: gather UUID remapping evidence. Any conflict on ANY copy of an
    // old UUID disqualifies the entire old UUID so none of its copies move.
    let mut old_to_new: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut new_to_old: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut conflicted_old_uuids: BTreeSet<String> = BTreeSet::new();

    for image in &conflicted_images {
        if let Some(prev) = existing.get(image) {
            conflicted_old_uuids.insert(prev.photo_uuid.clone());
        }
    }

    for copy in &candidates {
        let Some(prev) = existing.get(&copy.image) else {
            continue;
        };
        if prev.album != copy.album {
            conflicted_old_uuids.insert(prev.photo_uuid.clone());
            continue;
        }
        if prev.photo_uuid != copy.photo_uuid && uuid_in_rmk(&prev.photo_uuid)? {
            conflicted_old_uuids.insert(prev.photo_uuid.clone());
            continue;
        }
        old_to_new
            .entry(prev.photo_uuid.clone())
            .or_default()
            .insert(copy.photo_uuid.clone());
        new_to_old
            .entry(copy.photo_uuid.clone())
            .or_default()
            .insert(prev.photo_uuid.clone());
    }

    let mut clean_remaps: BTreeMap<String, String> = BTreeMap::new();
    for (old_uuid, targets) in &old_to_new {
        if conflicted_old_uuids.contains(old_uuid) {
            continue;
        }
        if targets.len() == 1 {
            let new_uuid = targets.iter().next().expect("non-empty set");
            if old_uuid != new_uuid && new_to_old.get(new_uuid).is_some_and(|srcs| srcs.len() == 1)
            {
                clean_remaps.insert(old_uuid.clone(), new_uuid.clone());
            }
        }
    }

    // Enumerate exact per-image remaps from clean old->new pairs so apply_plan
    // updates only the approved image rows, never "every copy of old_uuid".
    let mut image_remaps: Vec<ImageRemap> = Vec::new();
    let mut remapped_images: BTreeMap<String, String> = BTreeMap::new();
    for (old_uuid, new_uuid) in &clean_remaps {
        if let Some(images) = existing_by_uuid.get(old_uuid) {
            for image in images {
                image_remaps.push(ImageRemap {
                    image: image.clone(),
                    old_uuid: old_uuid.clone(),
                    new_uuid: new_uuid.clone(),
                });
                remapped_images.insert(image.clone(), new_uuid.clone());
            }
        }
    }
    image_remaps.sort();

    // Pass 2: reconcile each candidate against the ledger and per-image remaps.
    let mut inserts: Vec<PublishedCopy> = Vec::new();
    let mut matched_photos: HashSet<String> = HashSet::new();
    let mut matched_galleries: HashSet<String> = HashSet::new();

    for copy in candidates {
        match existing.get(&copy.image) {
            Some(prev) if prev.album != copy.album => {
                report.already_known += 1;
                problems.push(format!(
                    "image {}: already recorded in album {}, Lightroom has {}; left unchanged",
                    copy.image, prev.album, copy.album
                ));
            }
            Some(prev) if prev.photo_uuid == copy.photo_uuid => {
                report.already_known += 1;
                report.matched += 1;
                matched_photos.insert(copy.photo_uuid.clone());
                matched_galleries.insert(copy.album.clone());
            }
            Some(prev) => {
                if remapped_images.get(&copy.image).map(String::as_str)
                    == Some(copy.photo_uuid.as_str())
                {
                    report.matched += 1;
                    matched_photos.insert(copy.photo_uuid.clone());
                    matched_galleries.insert(copy.album.clone());
                } else if uuid_in_rmk(&prev.photo_uuid)? {
                    report.already_known += 1;
                    problems.push(format!(
                        "image {}: already recorded for another photo ({}) present in this RAWmakase catalog; left unchanged",
                        copy.image, prev.photo_uuid
                    ));
                } else if conflicted_old_uuids.contains(&prev.photo_uuid) {
                    report.already_known += 1;
                    problems.push(format!(
                        "image {}: cannot remap {} -> {} because another copy of {} is in conflict; left unchanged",
                        copy.image, prev.photo_uuid, copy.photo_uuid, prev.photo_uuid
                    ));
                } else {
                    report.already_known += 1;
                    problems.push(format!(
                        "image {}: ambiguous UUID remapping ({} -> {}); left unchanged",
                        copy.image, prev.photo_uuid, copy.photo_uuid
                    ));
                }
            }
            None => {
                report.matched += 1;
                matched_photos.insert(copy.photo_uuid.clone());
                matched_galleries.insert(copy.album.clone());
                inserts.push(copy);
            }
        }
    }

    // Compute recorded photos after the import whose UUID is not in this RAWmakase catalog.
    let mut post_import_uuids: BTreeSet<String> = BTreeSet::new();
    for (image, prev) in &existing {
        if let Some(new_uuid) = remapped_images.get(image) {
            post_import_uuids.insert(new_uuid.clone());
        } else {
            post_import_uuids.insert(prev.photo_uuid.clone());
        }
    }
    for copy in &inserts {
        post_import_uuids.insert(copy.photo_uuid.clone());
    }

    let mut missing_uuids: Vec<String> = Vec::new();
    for uuid in &post_import_uuids {
        if !uuid_in_rmk(uuid)? {
            missing_uuids.push(uuid.clone());
        }
    }
    report.missing = missing_uuids.len();

    drop(uuid_exists_stmt);
    drop(rmk_stmt);
    drop(rmk_tx);
    drop(rmk_conn);
    drop(lr_conn);

    report.photos = matched_photos.len();
    report.galleries = matched_galleries.len();
    report.problems = problems.finish();
    report.plan = compute_plan_hash(&inserts, &image_remaps);

    Ok(ImportPlan {
        report,
        image_remaps,
        inserts,
        galleries,
    })
}

/// Digests the exact mutations `apply_plan` will execute: inserts and per-image remaps.
fn compute_plan_hash(inserts: &[PublishedCopy], image_remaps: &[ImageRemap]) -> String {
    let mut sorted_inserts: Vec<&PublishedCopy> = inserts.iter().collect();
    sorted_inserts.sort_by(|a, b| {
        (&a.image, &a.photo_uuid, &a.album, &a.url).cmp(&(
            &b.image,
            &b.photo_uuid,
            &b.album,
            &b.url,
        ))
    });

    let mut sorted_remaps: Vec<&ImageRemap> = image_remaps.iter().collect();
    sorted_remaps.sort();

    let mut hasher = PlanHash::new();
    hasher.update_str("rawmakase-smugmug-ledger-plan-v2");

    hasher.update_str("inserts");
    hasher.update(&(sorted_inserts.len() as u64).to_be_bytes());
    for c in sorted_inserts {
        hasher.update_str(&c.image);
        hasher.update_str(&c.photo_uuid);
        hasher.update_str(&c.album);
        hasher.update_opt_str(c.url.as_deref());
    }

    hasher.update_str("image_remaps");
    hasher.update(&(sorted_remaps.len() as u64).to_be_bytes());
    for r in sorted_remaps {
        hasher.update_str(&r.image);
        hasher.update_str(&r.old_uuid);
        hasher.update_str(&r.new_uuid);
    }

    hasher.finish_hex()
}

fn read_lightroom_rows(conn: &Connection) -> rusqlite::Result<Vec<LrRemoteRow>> {
    let mut stmt = conn.prepare(
        "SELECT
            rp.photo,
            CAST(rp.remoteId AS TEXT),
            CAST(rp.url AS TEXT),
            CAST(pc.remoteCollectionId AS TEXT),
            img.id_local IS NOT NULL,
            img.masterImage,
            CAST(f.idx_filename AS TEXT),
            CAST(f.baseName AS TEXT),
            CAST(f.extension AS TEXT),
            CAST(d.pathFromRoot AS TEXT),
            CAST(r.absolutePath AS TEXT)
         FROM AgRemotePhoto rp
         LEFT JOIN AgLibraryPublishedCollection pc ON pc.id_local = rp.collection
         LEFT JOIN Adobe_images img ON img.id_local = rp.photo
         LEFT JOIN AgLibraryFile f ON f.id_local = img.rootFile
         LEFT JOIN AgLibraryFolder d ON d.id_local = f.folder
         LEFT JOIN AgLibraryRootFolder r ON r.id_local = d.rootFolder
         ORDER BY rp.id_local",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(LrRemoteRow {
            photo_id: row.get(0)?,
            remote_id: row.get(1)?,
            url: row.get(2)?,
            remote_collection_id: row.get(3)?,
            has_image_row: row.get(4)?,
            master_image: row.get(5)?,
            idx_filename: row.get(6)?,
            base_name: row.get(7)?,
            extension: row.get(8)?,
            path_from_root: row.get(9)?,
            absolute_path: row.get(10)?,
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

fn lightroom_original_path(row: &LrRemoteRow, filename: &str) -> Option<String> {
    let root = row.absolute_path.as_deref()?;
    let rel = row.path_from_root.as_deref()?;
    // Matches RAWmakase's `r.absolutePath || d.pathFromRoot || filename` verbatim.
    Some(format!("{root}{rel}{filename}"))
}

/// The folders and name of each SmugMug gallery in Lightroom's Publish
/// Services panel, without the service's own name.
fn read_gallery_paths(conn: &Connection) -> rusqlite::Result<BTreeMap<String, Vec<String>>> {
    let mut stmt = conn.prepare(
        "SELECT id_local, CAST(name AS TEXT), parent, CAST(remoteCollectionId AS TEXT)
         FROM AgLibraryPublishedCollection",
    )?;
    type Node = (String, Option<i64>, Option<String>);
    let nodes: BTreeMap<i64, Node> = stmt
        .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))?
        .collect::<Result<_, _>>()?;
    let mut paths = BTreeMap::new();
    for (name, parent, remote) in nodes.values() {
        let Some(album) = remote
            .as_deref()
            .and_then(|r| canonical_lightroom_album(r.trim()))
        else {
            continue;
        };
        let mut path = vec![name.clone()];
        let mut above = *parent;
        // The bound ends a loop in a damaged catalog.
        while let Some((name, parent, _)) = above.and_then(|id| nodes.get(&id))
            && path.len() < 64
        {
            if parent.is_some() {
                path.push(name.clone());
            }
            above = *parent;
        }
        path.reverse();
        paths.insert(album, path);
    }
    Ok(paths)
}

pub(crate) fn open_catalog_readonly(
    path: &Path,
    app_name: &str,
) -> Result<Connection, LedgerError> {
    open_catalog_readonly_inner(path, app_name, false)
}

/// Opens a catalog read-only without waiting on SQLite locks; returns
/// `CatalogBusy` immediately if a writer holds the catalog or its journal.
pub(crate) fn open_catalog_readonly_nowait(
    path: &Path,
    app_name: &str,
) -> Result<Connection, LedgerError> {
    open_catalog_readonly_inner(path, app_name, true)
}

fn open_catalog_readonly_inner(
    path: &Path,
    app_name: &str,
    nowait: bool,
) -> Result<Connection, LedgerError> {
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
        if nowait {
            return Err(Box::new(CatalogBusy));
        }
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
        if nowait {
            return Err(Box::new(CatalogBusy));
        }
        return Err(err(format!(
            "cannot safely read {app_name} catalog read-only because an uncheckpointed WAL file \
             exists without a WAL index; close {app_name} and try again"
        )));
    }

    let immutable = is_wal_header && !wal_nonempty;
    let uri = sqlite_readonly_uri(path, immutable)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    let map_err = |e| map_catalog_err_mode(e, app_name, nowait);
    let conn = Connection::open_with_flags(&uri, flags).map_err(map_err)?;
    conn.busy_timeout(if nowait {
        Duration::ZERO
    } else {
        CATALOG_BUSY_TIMEOUT
    })
    .map_err(map_err)?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(map_err)?;

    let _: i64 = conn
        .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
        .map_err(map_err)?;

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

pub(crate) fn map_catalog_err(e: rusqlite::Error, app_name: &str) -> LedgerError {
    map_catalog_err_mode(e, app_name, false)
}

pub(crate) fn map_catalog_err_mode(
    e: rusqlite::Error,
    app_name: &str,
    nowait: bool,
) -> LedgerError {
    if let rusqlite::Error::SqliteFailure(ffi_err, _) = &e {
        if nowait
            && matches!(
                ffi_err.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            )
        {
            return Box::new(CatalogBusy);
        }
        if matches!(
            ffi_err.code,
            ErrorCode::DatabaseBusy
                | ErrorCode::DatabaseLocked
                | ErrorCode::ReadOnly
                | ErrorCode::CannotOpen
                | ErrorCode::FileLockingProtocolFailed
        ) {
            return err(format!(
                "cannot safely read {app_name} catalog read-only ({e}); close {app_name} and try again"
            ));
        }
    }
    err(format!("error reading {app_name} catalog: {e}"))
}

fn table_names(
    conn: &Connection,
    app_name: &str,
    nowait: bool,
) -> Result<HashSet<String>, LedgerError> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type IN ('table', 'view')")
        .map_err(|e| map_catalog_err_mode(e, app_name, nowait))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| map_catalog_err_mode(e, app_name, nowait))?;
    let mut names = HashSet::new();
    for row in rows {
        names.insert(row.map_err(|e| map_catalog_err_mode(e, app_name, nowait))?);
    }
    Ok(names)
}

fn validate_lightroom_catalog(conn: &Connection) -> Result<(), LedgerError> {
    let tables = table_names(conn, "Lightroom", false)?;
    let required = [
        "AgRemotePhoto",
        "AgLibraryPublishedCollection",
        "Adobe_images",
        "AgLibraryFile",
        "AgLibraryFolder",
        "AgLibraryRootFolder",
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

pub(crate) fn validate_rawmakase_catalog(conn: &Connection) -> Result<(), LedgerError> {
    validate_rawmakase_catalog_mode(conn, false)
}

pub(crate) fn validate_rawmakase_catalog_mode(
    conn: &Connection,
    nowait: bool,
) -> Result<(), LedgerError> {
    let tables = table_names(conn, "RAWmakase", nowait)?;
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
