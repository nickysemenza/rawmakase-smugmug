//! Remembered catalog collections, lists, links, holds, gaps, and marks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use contract::{
    CatalogId, Gaps, LedgerError, Observed, OwnList, Placed, StaleCatalog, StaleRevision,
};
use rusqlite::{OptionalExtension, Transaction, params};

use crate::checks::{CatalogCheck, check_owner, check_remembered_catalog, ensure_owner};
use crate::{Store, creations, err, path_str, uri, view};

pub(crate) struct SeedData<'a> {
    pub(crate) links: &'a BTreeMap<i64, String>,
    pub(crate) link_names: &'a BTreeMap<i64, String>,
    pub(crate) held: &'a BTreeSet<i64>,
    pub(crate) gaps: &'a Gaps,
    pub(crate) lists: &'a BTreeMap<i64, OwnList>,
    pub(crate) list_known: &'a BTreeMap<i64, BTreeMap<i64, bool>>,
}

fn canonicalize_links<'a>(
    links: &BTreeMap<i64, String>,
    link_names: &'a BTreeMap<i64, String>,
) -> Result<Vec<(i64, String, &'a str)>, LedgerError> {
    links
        .iter()
        .map(|(&col, album)| {
            let name = link_names.get(&col).map(String::as_str).unwrap_or("");
            Ok((col, uri::canonical_api_album(album)?, name))
        })
        .collect()
}

fn resolve_uuids_from_catalog(
    tx: &Transaction<'_>,
    catalog: &Path,
    fingerprint: Option<&str>,
    ids: &BTreeSet<i64>,
    moved_from: Option<&str>,
) -> Result<BTreeMap<i64, String>, LedgerError> {
    if fingerprint.is_some() || moved_from.is_some() {
        let now = view::read_catalog_once(catalog)?;
        if let Some(fp) = fingerprint
            && now.view.fingerprint != fp
        {
            return Err(Box::new(StaleCatalog));
        }
        if let Some(saved_path) = moved_from
            && !view::matches_moved_catalog(tx, &now.view.collections)?
        {
            return Err(err(format!(
                "catalog {} is not the seeded catalog ({saved_path})",
                path_str(catalog)?
            )));
        }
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
    } else if !ids.is_empty() {
        view::resolve_photo_uuids_once(catalog, ids)
    } else {
        Ok(BTreeMap::new())
    }
}

/// Checks remembered catalog identity for `observe`, `resolve_list`, and
/// `resolve_link`, reading the catalog at most once (without waiting or
/// retrying) when needed for a fingerprint check, path move check, or UUID
/// resolution. Returns `(counts_back, resolved_uuids)`.
fn check_and_read(
    tx: &Transaction<'_>,
    check: &CatalogCheck<'_>,
    ids: &BTreeSet<i64>,
    allow_restore: bool,
) -> Result<(bool, BTreeMap<i64, String>), LedgerError> {
    let path = path_str(&check.catalog.path)?;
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
    if saved_rev != check.revision {
        return Err(Box::new(StaleRevision));
    }
    let path_changed = saved_path != path;
    let counts_back = check.catalog.collections < saved_cols || check.catalog.photos < saved_photos;
    if path_changed && (known == 0 || counts_back) {
        return Err(err(format!(
            "catalog {path} is not the seeded catalog ({saved_path})"
        )));
    }
    if !path_changed && counts_back && !allow_restore {
        return Err(err(format!(
            "catalog counts went backwards (got collections={}, photos={}; recorded collections={saved_cols}, photos={saved_photos})",
            check.catalog.collections, check.catalog.photos
        )));
    }
    let moved_from = path_changed.then_some(saved_path.as_str());
    let resolved =
        resolve_uuids_from_catalog(tx, &check.catalog.path, check.fingerprint, ids, moved_from)?;
    Ok((counts_back, resolved))
}

fn exec_for_uuids(
    tx: &Transaction<'_>,
    sql: &str,
    ids: &BTreeSet<i64>,
    uuids: &BTreeMap<i64, String>,
) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached(sql)?;
    for id in ids {
        if let Some(uuid) = uuids.get(id) {
            stmt.execute([uuid])?;
        }
    }
    Ok(())
}

fn put_gaps(
    tx: &Transaction<'_>,
    gaps: &Gaps,
    uuids: &BTreeMap<i64, String>,
) -> Result<(), LedgerError> {
    let mut stmt = tx.prepare("INSERT OR IGNORE INTO gaps (photo_uuid, album) VALUES (?1, ?2)")?;
    for (id, albums) in gaps {
        if let Some(uuid) = uuids.get(id) {
            for album in albums {
                stmt.execute([uuid, &uri::canonical_api_album(album)?])?;
            }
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

fn update_catalog_counts(
    tx: &Transaction<'_>,
    catalog: &CatalogId,
    next_rev: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE remembered_catalog
         SET collections = ?1, photos = ?2, revision = ?3
         WHERE id = 1",
        params![catalog.collections, catalog.photos, next_rev],
    )?;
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

pub(crate) fn seed(
    store: &Store,
    check: CatalogCheck<'_>,
    data: SeedData<'_>,
) -> Result<i64, LedgerError> {
    let path = path_str(&check.catalog.path)?;
    let canonical_links = canonicalize_links(data.links, data.link_names)?;

    store.immediate(|tx| {
        let saved: Option<(String, i64)> = tx
            .query_row(
                "SELECT path, revision FROM remembered_catalog WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if saved.as_ref().map_or(0, |(_, rev)| *rev) != check.revision {
            return Err(Box::new(StaleRevision));
        }
        let same_path = saved.as_ref().is_some_and(|(p, _)| p == path);
        let ids = data.held.iter().chain(data.gaps.keys()).copied().collect();
        let uuids =
            resolve_uuids_from_catalog(tx, &check.catalog.path, check.fingerprint, &ids, None)?;

        let next_rev = check.revision + 1;
        // Read right after the check, so a file put in its place later is noticed.
        let file = view::file_number(&check.catalog.path);
        tx.execute_batch(
            "DELETE FROM collection_links;
             DELETE FROM list_known;
             DELETE FROM remembered_catalog;",
        )?;
        tx.execute(
            "INSERT INTO remembered_catalog (id, path, collections, photos, revision, file)
             VALUES (1, ?1, ?2, ?3, ?4, ?5)",
            params![
                path,
                check.catalog.collections,
                check.catalog.photos,
                next_rev,
                file
            ],
        )?;
        if same_path {
            tx.execute("UPDATE own_lists SET active = 0", [])?;
        } else {
            tx.execute_batch("DELETE FROM own_lists; DELETE FROM former_links;")?;
        }
        for (&col, list) in data.lists {
            tx.execute(
                "INSERT INTO own_lists (collection, name, seen_name, active)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (collection) DO UPDATE
                     SET name = excluded.name, seen_name = excluded.seen_name, active = excluded.active",
                params![col, list.name, list.seen, list.active],
            )?;
        }
        for (col, album, name) in &canonical_links {
            insert_link(tx, *col, album, name)?;
        }
        exec_for_uuids(
            tx,
            "INSERT OR IGNORE INTO held (photo_uuid) VALUES (?1)",
            data.held,
            &uuids,
        )?;
        put_gaps(tx, data.gaps, &uuids)?;
        for (&col, photos) in data.list_known {
            put_list_known(tx, col, photos.iter().map(|(&p, &c)| (p, c)))?;
        }
        Ok(next_rev)
    })
}

fn update_catalog_for_observe(
    tx: &Transaction<'_>,
    catalog: &CatalogId,
    restored: bool,
    next_rev: i64,
) -> Result<(), LedgerError> {
    let path = path_str(&catalog.path)?;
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
            restored,
            next_rev,
            view::file_number(&catalog.path)
        ],
    )?;
    Ok(())
}

fn apply_link_and_list_changes(
    tx: &Transaction<'_>,
    observed: &Observed,
    canonical_links: &[(i64, String, &str)],
) -> Result<(), LedgerError> {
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
    for (col, album, name) in canonical_links {
        insert_link(tx, *col, album, name)?;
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
    Ok(())
}

fn apply_photo_flags(
    tx: &Transaction<'_>,
    observed: &Observed,
    uuids: &BTreeMap<i64, String>,
) -> Result<(), LedgerError> {
    exec_for_uuids(
        tx,
        "DELETE FROM held WHERE photo_uuid = ?1",
        &observed.release,
        uuids,
    )?;
    exec_for_uuids(
        tx,
        "INSERT OR IGNORE INTO held (photo_uuid) VALUES (?1)",
        &observed.hold,
        uuids,
    )?;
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
    put_gaps(tx, &observed.ignore, uuids)?;
    if observed.sorted {
        tx.execute("DELETE FROM old_holds", [])?;
    }
    exec_for_uuids(
        tx,
        "INSERT OR IGNORE INTO marked (photo_uuid) VALUES (?1)",
        &observed.marked,
        uuids,
    )?;
    exec_for_uuids(
        tx,
        "DELETE FROM marked WHERE photo_uuid = ?1",
        &observed.unmarked,
        uuids,
    )?;
    Ok(())
}

fn replace_list_known(tx: &Transaction<'_>, observed: &Observed) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM list_known", [])?;
    for (&col, photos) in &observed.list_known {
        if !observed.gone.contains(&col) {
            put_list_known(tx, col, photos.iter().map(|(&p, &c)| (p, c)))?;
        }
    }
    Ok(())
}

pub(crate) fn observe(
    store: &Store,
    check: CatalogCheck<'_>,
    observed: &Observed,
) -> Result<i64, LedgerError> {
    let canonical_links = canonicalize_links(&observed.links, &observed.link_names)?;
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

    store.immediate(|tx| {
        let (_, uuids) = check_and_read(tx, &check, &need_uuids, observed.restored)?;
        let next_rev = check.revision + 1;
        update_catalog_for_observe(tx, check.catalog, observed.restored, next_rev)?;
        apply_link_and_list_changes(tx, observed, &canonical_links)?;
        apply_photo_flags(tx, observed, &uuids)?;
        replace_list_known(tx, observed)?;
        Ok(next_rev)
    })
}

pub(crate) fn ready(
    store: &Store,
    catalog: &CatalogId,
    revision: i64,
    finished: Option<&Placed>,
) -> Result<i64, LedgerError> {
    store.immediate(|tx| {
        check_remembered_catalog(tx, catalog, revision)?;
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
                put_list_known(tx, *list, photos.iter().map(|&p| (p, true)))?;
            }
            tx.execute_batch("DELETE FROM legacy;")?;
        }
        Ok(next_rev)
    })
}

pub(crate) fn placing(
    store: &Store,
    catalog: &CatalogId,
    revision: i64,
    list: i64,
    photos: &BTreeMap<i64, bool>,
) -> Result<i64, LedgerError> {
    store.immediate(|tx| {
        check_remembered_catalog(tx, catalog, revision)?;
        let next_rev = revision + 1;
        update_catalog_counts(tx, catalog, next_rev)?;
        tx.execute("DELETE FROM list_known WHERE collection = ?1", [list])?;
        put_list_known(tx, list, photos.iter().map(|(&p, &c)| (p, c)))?;
        Ok(next_rev)
    })
}

pub(crate) fn own(
    store: &Store,
    catalog: &CatalogId,
    revision: i64,
    name: &str,
    collection: i64,
) -> Result<i64, LedgerError> {
    store.immediate(|tx| {
        check_remembered_catalog(tx, catalog, revision)?;
        let next_rev = revision + 1;
        update_catalog_counts(tx, catalog, next_rev)?;
        tx.execute(
            "INSERT INTO own_lists (collection, name, seen_name, active) VALUES (?1, ?2, ?2, 1)
             ON CONFLICT (collection) DO UPDATE
                 SET name = excluded.name, seen_name = excluded.seen_name, active = 1",
            params![collection, name],
        )?;
        Ok(next_rev)
    })
}

pub(crate) fn link(
    store: &Store,
    check: CatalogCheck<'_>,
    collection: i64,
    album: &str,
    path: &[String],
    creation: Option<i64>,
    owner: Option<&str>,
) -> Result<i64, LedgerError> {
    let album = uri::canonical_api_album(album)?;
    let path_json = serde_json::to_string(path)?;
    let fallback_name = path.last().map(|s| s.trim()).unwrap_or("");
    store.immediate(|tx| {
        if let Some(member) = owner {
            check_owner(tx, member)?;
        }
        check_remembered_catalog(tx, check.catalog, check.revision)?;
        let col_name = if let Some(fp) = check.fingerprint {
            let now = view::read_catalog_once(&check.catalog.path)?;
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
        let next_rev = check.revision + 1;
        update_catalog_counts(tx, check.catalog, next_rev)?;
        insert_link(tx, collection, &album, &col_name)?;
        if check.fingerprint.is_none() {
            tx.execute("DELETE FROM gaps WHERE album = ?1", [&album])?;
        }
        tx.execute(
            "INSERT INTO galleries (album, path) VALUES (?1, ?2)
             ON CONFLICT (album) DO UPDATE SET path = excluded.path",
            params![album, path_json],
        )?;
        if let Some(id) = creation {
            creations::settle_in_tx(tx, id, true)?;
        }
        if let Some(member) = owner {
            ensure_owner(tx, member)?;
        }
        Ok(next_rev)
    })
}

pub(crate) fn resolve_list(
    store: &Store,
    check: CatalogCheck<'_>,
    collection: i64,
    new_name: Option<&str>,
) -> Result<i64, LedgerError> {
    store.immediate(|tx| {
        let (counts_back, _) = check_and_read(tx, &check, &BTreeSet::new(), true)?;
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
        bump_after_resolve(tx, check.catalog, check.revision, counts_back)
    })
}

pub(crate) fn resolve_link(
    store: &Store,
    check: CatalogCheck<'_>,
    collection: i64,
    new_name: Option<&str>,
    hold: &BTreeSet<i64>,
) -> Result<i64, LedgerError> {
    store.immediate(|tx| {
        let hold_ids = if new_name.is_none() {
            hold
        } else {
            &BTreeSet::new()
        };
        let (counts_back, uuids) = check_and_read(tx, &check, hold_ids, true)?;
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
                    exec_for_uuids(
                        tx,
                        "INSERT OR IGNORE INTO held (photo_uuid) VALUES (?1)",
                        hold,
                        &uuids,
                    )?;
                }
                n
            }
        };
        if updated == 0 {
            return Err(err("that collection is no longer linked"));
        }
        bump_after_resolve(tx, check.catalog, check.revision, counts_back)
    })
}

pub(crate) fn unmark(store: &Store, photo_uuid: &str) -> Result<(), LedgerError> {
    store.immediate(|tx| {
        if tx.execute("DELETE FROM marked WHERE photo_uuid = ?1", [photo_uuid])? > 0 {
            tx.execute(
                "UPDATE remembered_catalog SET revision = revision + 1 WHERE id = 1",
                [],
            )?;
        }
        Ok(())
    })
}
