//! Matching a Lightroom Classic catalog's SmugMug galleries to a RAWmakase catalog.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use contract::{LedgerError, MatchReport, PublishedCopy};
use rusqlite::{
    Connection, OptionalExtension, Statement, Transaction, TransactionBehavior, params,
};

use crate::catalog::{LockMode, map_err, open_readonly, validate_lightroom, validate_rawmakase};
use crate::plan_hash::PlanHash;
use crate::uri::{LrImageId, canonical_lightroom_album, classify_lightroom_image};
use crate::{Store, err};

const MAX_PROBLEMS: usize = 50;

#[derive(Default)]
struct ProblemList {
    items: Vec<String>,
    omitted: usize,
}

impl ProblemList {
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

struct ExistingCopies {
    by_image: BTreeMap<String, LedgerCopy>,
    by_uuid: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ImageRemap {
    image: String,
    old_uuid: String,
    new_uuid: String,
}

struct MatchedRows {
    candidates: Vec<PublishedCopy>,
    conflicted_images: BTreeSet<String>,
}

struct RemapPlan {
    image_remaps: Vec<ImageRemap>,
    remapped_images: BTreeMap<String, String>,
    conflicted_old_uuids: BTreeSet<String>,
}

struct ImportPlan {
    report: MatchReport,
    image_remaps: Vec<ImageRemap>,
    inserts: Vec<PublishedCopy>,
    /// Each gallery's folders and name. Only for show, so not in the digest.
    galleries: BTreeMap<String, Vec<String>>,
}

struct RmkCatalog<'a> {
    photo_stmt: Statement<'a>,
    photo_cache: HashMap<i64, Option<RmkPhoto>>,
    uuid_stmt: Statement<'a>,
    uuid_cache: HashMap<String, bool>,
}

impl<'a> RmkCatalog<'a> {
    fn new(tx: &'a Transaction<'_>) -> Result<Self, LedgerError> {
        let to_err = |e| map_err(e, "RAWmakase", LockMode::Wait);
        Ok(Self {
            photo_stmt: tx
                .prepare(
                    "SELECT p.filename, p.original_path, p.master_id, u.uuid
                     FROM photos p LEFT JOIN photo_uuids u ON u.photo = p.id
                     WHERE p.id = ?1",
                )
                .map_err(to_err)?,
            photo_cache: HashMap::new(),
            uuid_stmt: tx
                .prepare("SELECT 1 FROM photo_uuids WHERE uuid = ?1")
                .map_err(to_err)?,
            uuid_cache: HashMap::new(),
        })
    }

    fn photo(&mut self, photo_id: i64) -> Result<Option<&RmkPhoto>, LedgerError> {
        let entry = match self.photo_cache.entry(photo_id) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                let fetched = self
                    .photo_stmt
                    .query_row([photo_id], |r| {
                        Ok(RmkPhoto {
                            filename: r.get(0)?,
                            original_path: r.get(1)?,
                            master_id: r.get(2)?,
                            uuid: r.get(3)?,
                        })
                    })
                    .optional()
                    .map_err(|e| map_err(e, "RAWmakase", LockMode::Wait))?;
                e.insert(fetched)
            }
        };
        Ok(entry.as_ref())
    }

    fn has_uuid(&mut self, uuid: &str) -> Result<bool, LedgerError> {
        if let Some(&present) = self.uuid_cache.get(uuid) {
            return Ok(present);
        }
        let present = self
            .uuid_stmt
            .query_row([uuid], |_| Ok(()))
            .optional()
            .map_err(|e| map_err(e, "RAWmakase", LockMode::Wait))?
            .is_some();
        self.uuid_cache.insert(uuid.to_owned(), present);
        Ok(present)
    }
}

pub(crate) fn run(
    store: &Store,
    lightroom: &Path,
    rawmakase: &Path,
    approved: Option<&str>,
) -> Result<MatchReport, LedgerError> {
    if let Some(expected_plan) = approved {
        store.immediate(|tx| {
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
            let computed = compute_plan(tx, lightroom, rawmakase)?;
            if computed.report.plan != expected_plan {
                return Err(err(format!(
                    "import plan changed since preview (expected {expected_plan}, got {}); run preview again before applying",
                    computed.report.plan
                )));
            }

            apply_plan(tx, &computed)?;
            Ok(computed.report)
        })
    } else {
        let mut conn = store.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        Ok(compute_plan(&tx, lightroom, rawmakase)?.report)
    }
}

fn move_remapped_photo_state(
    tx: &Transaction<'_>,
    moved_uuids: &BTreeMap<&str, &str>,
) -> rusqlite::Result<()> {
    let tables = [
        (
            "INSERT OR IGNORE INTO marked (photo_uuid) SELECT ?1 FROM marked WHERE photo_uuid = ?2",
            "DELETE FROM marked WHERE photo_uuid = ?1",
        ),
        (
            "INSERT OR IGNORE INTO held (photo_uuid) SELECT ?1 FROM held WHERE photo_uuid = ?2",
            "DELETE FROM held WHERE photo_uuid = ?1",
        ),
        (
            "INSERT OR IGNORE INTO gaps (photo_uuid, album) SELECT ?1, album FROM gaps WHERE photo_uuid = ?2",
            "DELETE FROM gaps WHERE photo_uuid = ?1",
        ),
    ];
    let mut moved_state = false;
    for (old_uuid, new_uuid) in moved_uuids {
        for (insert_sql, delete_sql) in tables {
            tx.prepare_cached(insert_sql)?
                .execute(params![new_uuid, old_uuid])?;
            moved_state |= tx.prepare_cached(delete_sql)?.execute([old_uuid])? > 0;
        }
    }
    if moved_state {
        tx.execute(
            "UPDATE remembered_catalog SET revision = revision + 1 WHERE id = 1",
            [],
        )?;
    }
    Ok(())
}

fn apply_plan(tx: &Transaction<'_>, plan: &ImportPlan) -> Result<(), LedgerError> {
    if !plan.image_remaps.is_empty() {
        let mut remap_stmt = tx.prepare(
            "UPDATE published_copies SET photo_uuid = ?1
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
        move_remapped_photo_state(tx, &moved_uuids)?;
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

/// Groups Lightroom SmugMug rows by canonical image URI before matching or
/// applying anything so conflicting claims record none of them.
fn group_lightroom_rows(
    lr_rows: Vec<LrRemoteRow>,
    report: &mut MatchReport,
    problems: &mut ProblemList,
) -> BTreeMap<String, Vec<LrRemoteRow>> {
    let mut by_image: BTreeMap<String, Vec<LrRemoteRow>> = BTreeMap::new();
    for row in lr_rows {
        let Some(remote_id) = row
            .remote_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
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
    by_image
}

#[derive(Default)]
struct MatchCounts {
    id_found: usize,
    missing_in_rmk: usize,
    path_or_name_mismatched: usize,
}

struct LrCandidate {
    photo_id: i64,
    album: String,
    filename: String,
    original_path: String,
    master_image: Option<i64>,
    url: Option<String>,
}

fn extract_lightroom_candidate(
    image_uri: &str,
    group: &[LrRemoteRow],
) -> Result<LrCandidate, String> {
    let row = &group[0];
    let first_photo = row.photo_id;
    let album_of = |r: &LrRemoteRow| {
        r.remote_collection_id
            .as_deref()
            .map(str::trim)
            .and_then(canonical_lightroom_album)
    };
    let first_album = album_of(row);
    if group
        .iter()
        .skip(1)
        .any(|r| r.photo_id != first_photo || album_of(r) != first_album)
    {
        return Err(format!(
            "image {image_uri}: claimed by multiple Lightroom rows for different photos or albums; skipped"
        ));
    }
    let Some(album) = first_album else {
        return Err(format!(
            "image {image_uri} (photo {first_photo}): missing or malformed SmugMug album URI"
        ));
    };
    let Some(filename) = lightroom_filename(row) else {
        return Err(format!(
            "image {image_uri} (photo {first_photo}): missing file name in Lightroom catalog"
        ));
    };
    let Some(original_path) = lightroom_original_path(row, &filename) else {
        return Err(format!(
            "image {image_uri} (photo {first_photo}, {filename}): missing folder path in Lightroom catalog"
        ));
    };
    let url = group
        .iter()
        .find_map(|r| r.url.as_deref().and_then(contract::safe_url))
        .map(str::to_owned);
    Ok(LrCandidate {
        photo_id: first_photo,
        album,
        filename,
        original_path,
        master_image: row.master_image,
        url,
    })
}

fn match_image_group(
    image_uri: String,
    group: &[LrRemoteRow],
    rmk: &mut RmkCatalog<'_>,
    counts: &mut MatchCounts,
) -> Result<Result<PublishedCopy, String>, LedgerError> {
    let lr = match extract_lightroom_candidate(&image_uri, group) {
        Ok(lr) => lr,
        Err(problem) => return Ok(Err(problem)),
    };
    let Some(rmk_photo) = rmk.photo(lr.photo_id)? else {
        counts.missing_in_rmk += 1;
        return Ok(Err(format!(
            "image {image_uri} (photo {}, {}): photo not found in RAWmakase catalog",
            lr.photo_id, lr.filename
        )));
    };
    counts.id_found += 1;

    if lr.filename != rmk_photo.filename {
        counts.path_or_name_mismatched += 1;
        return Ok(Err(format!(
            "image {image_uri} (photo {}): file name mismatch (Lightroom {:?}, RAWmakase {:?})",
            lr.photo_id, lr.filename, rmk_photo.filename
        )));
    }
    if lr.original_path != rmk_photo.original_path {
        counts.path_or_name_mismatched += 1;
        return Ok(Err(format!(
            "image {image_uri} (photo {}): original path mismatch (Lightroom {:?}, RAWmakase {:?})",
            lr.photo_id, lr.original_path, rmk_photo.original_path
        )));
    }
    if lr.master_image != rmk_photo.master_id {
        return Ok(Err(format!(
            "image {image_uri} (photo {}, {}): master/virtual-copy mismatch (Lightroom {:?}, RAWmakase {:?})",
            lr.photo_id, lr.filename, lr.master_image, rmk_photo.master_id
        )));
    }
    let Some(uuid) = rmk_photo
        .uuid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(Err(format!(
            "image {image_uri} (photo {}, {}): missing UUID in RAWmakase photo_uuids",
            lr.photo_id, lr.filename
        )));
    };
    Ok(Ok(PublishedCopy {
        photo_uuid: uuid.to_owned(),
        album: lr.album,
        image: image_uri,
        url: lr.url,
    }))
}

fn match_lightroom_rows(
    rmk: &mut RmkCatalog<'_>,
    by_image: BTreeMap<String, Vec<LrRemoteRow>>,
    published: usize,
    problems: &mut ProblemList,
) -> Result<MatchedRows, LedgerError> {
    let mut candidates = Vec::new();
    let mut conflicted_images = BTreeSet::new();
    let mut counts = MatchCounts::default();

    for (image_uri, group) in by_image {
        match match_image_group(image_uri.clone(), &group, rmk, &mut counts)? {
            Ok(copy) => candidates.push(copy),
            Err(problem) => {
                conflicted_images.insert(image_uri);
                problems.push(problem);
            }
        }
    }

    // Reject catalogs that don't belong together before planning or writing.
    let looked_up = counts.id_found + counts.missing_in_rmk;
    let mismatch_majority =
        counts.id_found > 0 && counts.path_or_name_mismatched * 2 > counts.id_found;
    if mismatch_majority || (looked_up >= 2 && counts.id_found == 0) {
        return Err(err(format!(
            "Lightroom and RAWmakase catalogs do not appear to belong together \
             ({} of {} matched IDs differed in file name or original path; \
             {} of {published} SmugMug copies matched)",
            counts.path_or_name_mismatched,
            counts.id_found,
            candidates.len(),
        )));
    }
    Ok(MatchedRows {
        candidates,
        conflicted_images,
    })
}

fn read_existing_copies(ledger_tx: &Transaction<'_>) -> rusqlite::Result<ExistingCopies> {
    let mut by_image = BTreeMap::new();
    let mut by_uuid: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut stmt = ledger_tx.prepare("SELECT image, photo_uuid, album FROM published_copies")?;
    for row in stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))? {
        let (image, photo_uuid, album): (String, String, String) = row?;
        by_uuid
            .entry(photo_uuid.clone())
            .or_default()
            .push(image.clone());
        by_image.insert(image, LedgerCopy { photo_uuid, album });
    }
    for images in by_uuid.values_mut() {
        images.sort();
    }
    Ok(ExistingCopies { by_image, by_uuid })
}

/// Gathers UUID remapping evidence. Any conflict on any copy of an old UUID
/// disqualifies the entire old UUID so none of its copies move.
fn plan_uuid_remaps(
    matched: &MatchedRows,
    existing: &ExistingCopies,
    rmk: &mut RmkCatalog<'_>,
) -> Result<RemapPlan, LedgerError> {
    let mut old_to_new: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut new_to_old: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut conflicted_old_uuids: BTreeSet<String> = BTreeSet::new();

    for image in &matched.conflicted_images {
        if let Some(prev) = existing.by_image.get(image) {
            conflicted_old_uuids.insert(prev.photo_uuid.clone());
        }
    }
    for copy in &matched.candidates {
        let Some(prev) = existing.by_image.get(&copy.image) else {
            continue;
        };
        if prev.album != copy.album
            || (prev.photo_uuid != copy.photo_uuid && rmk.has_uuid(&prev.photo_uuid)?)
        {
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

    // Enumerate exact per-image remaps from clean old->new pairs so apply_plan
    // updates only the approved image rows, never "every copy of old_uuid".
    let mut image_remaps = Vec::new();
    let mut remapped_images = BTreeMap::new();
    for (old_uuid, targets) in &old_to_new {
        if conflicted_old_uuids.contains(old_uuid) || targets.len() != 1 {
            continue;
        }
        let new_uuid = targets.iter().next().expect("non-empty set");
        if old_uuid == new_uuid || !new_to_old.get(new_uuid).is_some_and(|s| s.len() == 1) {
            continue;
        }
        for image in existing.by_uuid.get(old_uuid).into_iter().flatten() {
            image_remaps.push(ImageRemap {
                image: image.clone(),
                old_uuid: old_uuid.clone(),
                new_uuid: new_uuid.clone(),
            });
            remapped_images.insert(image.clone(), new_uuid.clone());
        }
    }
    image_remaps.sort();

    Ok(RemapPlan {
        image_remaps,
        remapped_images,
        conflicted_old_uuids,
    })
}

fn reconcile_candidates(
    candidates: Vec<PublishedCopy>,
    existing: &ExistingCopies,
    remaps: &RemapPlan,
    rmk: &mut RmkCatalog<'_>,
    report: &mut MatchReport,
    problems: &mut ProblemList,
) -> Result<Vec<PublishedCopy>, LedgerError> {
    let mut inserts = Vec::new();
    let mut matched_photos = HashSet::new();
    let mut matched_galleries = HashSet::new();
    let mut count_match = |copy: &PublishedCopy, report: &mut MatchReport| {
        report.matched += 1;
        matched_photos.insert(copy.photo_uuid.clone());
        matched_galleries.insert(copy.album.clone());
    };

    for copy in candidates {
        let Some(prev) = existing.by_image.get(&copy.image) else {
            count_match(&copy, report);
            inserts.push(copy);
            continue;
        };
        if prev.album != copy.album {
            report.already_known += 1;
            problems.push(format!(
                "image {}: already recorded in album {}, Lightroom has {}; left unchanged",
                copy.image, prev.album, copy.album
            ));
        } else if prev.photo_uuid == copy.photo_uuid {
            report.already_known += 1;
            count_match(&copy, report);
        } else if remaps.remapped_images.get(&copy.image).map(String::as_str)
            == Some(copy.photo_uuid.as_str())
        {
            count_match(&copy, report);
        } else {
            report.already_known += 1;
            let problem = if rmk.has_uuid(&prev.photo_uuid)? {
                format!(
                    "image {}: already recorded for another photo ({}) present in this RAWmakase catalog; left unchanged",
                    copy.image, prev.photo_uuid
                )
            } else if remaps.conflicted_old_uuids.contains(&prev.photo_uuid) {
                format!(
                    "image {}: cannot remap {} -> {} because another copy of {} is in conflict; left unchanged",
                    copy.image, prev.photo_uuid, copy.photo_uuid, prev.photo_uuid
                )
            } else {
                format!(
                    "image {}: ambiguous UUID remapping ({} -> {}); left unchanged",
                    copy.image, prev.photo_uuid, copy.photo_uuid
                )
            };
            problems.push(problem);
        }
    }

    report.photos = matched_photos.len();
    report.galleries = matched_galleries.len();
    Ok(inserts)
}

fn count_missing_uuids(
    existing: &ExistingCopies,
    remapped_images: &BTreeMap<String, String>,
    inserts: &[PublishedCopy],
    rmk: &mut RmkCatalog<'_>,
) -> Result<usize, LedgerError> {
    let mut post_import: BTreeSet<&str> = BTreeSet::new();
    for (image, prev) in &existing.by_image {
        let uuid = remapped_images
            .get(image)
            .map(String::as_str)
            .unwrap_or(&prev.photo_uuid);
        post_import.insert(uuid);
    }
    for copy in inserts {
        post_import.insert(&copy.photo_uuid);
    }
    let mut missing = 0;
    for uuid in post_import {
        if !rmk.has_uuid(uuid)? {
            missing += 1;
        }
    }
    Ok(missing)
}

fn compute_plan(
    ledger_tx: &Transaction<'_>,
    lightroom: &Path,
    rawmakase: &Path,
) -> Result<ImportPlan, LedgerError> {
    let lr_conn = open_readonly(lightroom, "Lightroom", LockMode::Wait)?;
    validate_lightroom(&lr_conn)?;
    let galleries =
        read_gallery_paths(&lr_conn).map_err(|e| map_err(e, "Lightroom", LockMode::Wait))?;

    let mut rmk_conn = open_readonly(rawmakase, "RAWmakase", LockMode::Wait)?;
    validate_rawmakase(&rmk_conn, LockMode::Wait)?;

    let lr_rows =
        read_lightroom_rows(&lr_conn).map_err(|e| map_err(e, "Lightroom", LockMode::Wait))?;
    let mut report = MatchReport::default();
    let mut problems = ProblemList::default();
    let by_image = group_lightroom_rows(lr_rows, &mut report, &mut problems);

    let rmk_tx = rmk_conn
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(|e| map_err(e, "RAWmakase", LockMode::Wait))?;
    let mut rmk = RmkCatalog::new(&rmk_tx)?;
    let matched = match_lightroom_rows(&mut rmk, by_image, report.published, &mut problems)?;
    let existing = read_existing_copies(ledger_tx)?;
    let remaps = plan_uuid_remaps(&matched, &existing, &mut rmk)?;
    let inserts = reconcile_candidates(
        matched.candidates,
        &existing,
        &remaps,
        &mut rmk,
        &mut report,
        &mut problems,
    )?;
    report.missing = count_missing_uuids(&existing, &remaps.remapped_images, &inserts, &mut rmk)?;
    drop(rmk);
    drop(rmk_tx);

    report.problems = problems.finish();
    report.plan = compute_plan_hash(&inserts, &remaps.image_remaps);

    Ok(ImportPlan {
        report,
        image_remaps: remaps.image_remaps,
        inserts,
        galleries,
    })
}

/// Digests the exact mutations `apply_plan` will execute: inserts and per-image remaps.
fn compute_plan_hash(inserts: &[PublishedCopy], image_remaps: &[ImageRemap]) -> String {
    let mut sorted_inserts: Vec<&PublishedCopy> = inserts.iter().collect();
    sorted_inserts.sort_by_key(|c| (&c.image, &c.photo_uuid, &c.album, &c.url));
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
    stmt.query_map([], |row| {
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
    })?
    .collect()
}

fn lightroom_filename(row: &LrRemoteRow) -> Option<String> {
    if !row.has_image_row {
        return None;
    }
    fn trim(s: &Option<String>) -> Option<&str> {
        s.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }
    if let Some(idx) = trim(&row.idx_filename) {
        return Some(idx.to_owned());
    }
    let base = trim(&row.base_name)?;
    match trim(&row.extension) {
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
