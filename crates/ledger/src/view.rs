//! What a RAWmakase catalog says about the published photos: which were edited
//! since, which collections they are in, and what the ledger remembers for it.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use contract::{
    CatalogId, CatalogView, CollectionEntry, Gallery, LedgerError, OwnList, Remembered,
};
use rusqlite::{OptionalExtension, Transaction};

use crate::catalog::{
    map_catalog_err_mode, open_catalog_readonly, open_catalog_readonly_nowait,
    validate_rawmakase_catalog_mode,
};
use crate::err;
use crate::plan_hash::PlanHash;

/// The app writes in short bursts, during which its journal bars a reader.
const TRIES: u32 = 10;
const BETWEEN_TRIES: Duration = Duration::from_millis(200);

struct Photo {
    id: i64,
    name: String,
    /// Seconds since 1970; `None` if RAWmakase holds no edit of its own.
    edited: Option<i64>,
}

struct PhotoById {
    uuid: String,
    name: String,
    /// Real file name (without copy name suffix).
    filename: String,
    original: bool,
}

pub(crate) struct CatalogRead {
    pub(crate) view: CatalogView,
    by_uuid: HashMap<String, Photo>,
    by_id: HashMap<i64, PhotoById>,
    fallback_sample: Option<(i64, String)>,
}

impl CatalogRead {
    pub(crate) fn uuid_of(&self, photo_id: i64) -> Option<&str> {
        self.by_id.get(&photo_id).map(|p| p.uuid.as_str())
    }
}

fn retry_catalog<T>(
    path: &Path,
    mut f: impl FnMut() -> Result<T, LedgerError>,
) -> Result<T, LedgerError> {
    let mut tries = 1;
    loop {
        match f() {
            Err(e) if tries < TRIES && path.exists() => {
                tries += 1;
                std::thread::sleep(BETWEEN_TRIES);
                let _ = e;
            }
            read => return read,
        }
    }
}

pub(crate) fn read_catalog_with_retry(rawmakase: &Path) -> Result<CatalogRead, LedgerError> {
    retry_catalog(rawmakase, || read_catalog(rawmakase, false))
}

/// Reads the catalog once without waiting or retrying (for inside ledger write
/// transactions).
pub(crate) fn read_catalog_once(rawmakase: &Path) -> Result<CatalogRead, LedgerError> {
    read_catalog(rawmakase, true)
}

pub(crate) fn read_ledger(
    ledger: &Transaction<'_>,
    catalog: CatalogRead,
) -> Result<CatalogView, LedgerError> {
    let CatalogRead {
        mut view,
        by_uuid,
        by_id,
        fallback_sample,
    } = catalog;

    let mut paths: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut stmt = ledger.prepare("SELECT album, path FROM galleries")?;
    for row in stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))? {
        let (album, path) = row?;
        paths.insert(album, serde_json::from_str(&path)?);
    }

    // The name comes from this plugin's uploads, unless some copy came another
    // way: then the gallery has folders that an import hasn't recorded.
    let mut stmt = ledger.prepare(
        "SELECT c.photo_uuid, c.album, c.exported,
                (SELECT s.gallery FROM sends s
                 WHERE s.image = c.image AND s.kind = 'upload' AND s.state = 'finished'),
                c.image
         FROM published_copies c ORDER BY c.album, c.image",
    )?;
    type Images = BTreeMap<i64, BTreeSet<String>>;
    type GalleryAcc = (Option<String>, Images, Images);
    let mut galleries: BTreeMap<String, GalleryAcc> = BTreeMap::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (uuid, album): (String, String) = (row.get(0)?, row.get(1)?);
        let (exported, uploaded): (Option<i64>, Option<String>) = (row.get(2)?, row.get(3)?);
        let (name, images, edited) = galleries
            .entry(album)
            .or_insert_with(|| (uploaded.clone(), Images::new(), Images::new()));
        *name = uploaded.filter(|_| name.is_some());
        let Some(photo) = by_uuid.get(&uuid) else {
            continue;
        };
        let image: String = row.get(4)?;
        images.entry(photo.id).or_default().insert(image.clone());
        view.names
            .entry(photo.id)
            .or_insert_with(|| photo.name.clone());
        view.uuids.entry(photo.id).or_insert_with(|| uuid.clone());
        // Both are whole seconds, so the same one can hide a later edit.
        if photo.edited.is_some() && photo.edited >= exported {
            edited.entry(photo.id).or_default().insert(image);
        }
    }

    let mut all_galleries: BTreeMap<String, Gallery> = BTreeMap::new();
    for (album, (name, images, edited)) in galleries {
        let path = paths.remove(&album).or(name.map(|n| vec![n]));
        all_galleries.insert(
            album.clone(),
            Gallery {
                album,
                path,
                images,
                edited,
            },
        );
    }
    for (album, path) in paths {
        all_galleries.insert(
            album.clone(),
            Gallery {
                album,
                path: Some(path),
                images: BTreeMap::new(),
                edited: BTreeMap::new(),
            },
        );
    }
    view.galleries = all_galleries.into_values().collect();

    view.remembered = read_remembered(ledger, &view.id, &view.collections, &by_uuid)?;
    let legacy = "SELECT EXISTS (SELECT 1 FROM legacy)";
    view.remembered.legacy = ledger.query_row(legacy, [], |r| r.get(0))?;

    for &pid in view
        .remembered
        .held
        .iter()
        .chain(view.remembered.gaps.keys())
        .chain(view.remembered.marked.iter())
    {
        if let Some(info) = by_id.get(&pid) {
            view.uuids.entry(pid).or_insert_with(|| info.uuid.clone());
            view.names.entry(pid).or_insert_with(|| info.name.clone());
        }
    }
    view.sample = view
        .names
        .keys()
        .find_map(|&id| {
            by_id
                .get(&id)
                .filter(|info| info.original)
                .map(|info| (id, info.filename.clone()))
        })
        .or(fallback_sample);

    Ok(view)
}

fn is_root(c: &CollectionEntry) -> bool {
    c.kind == "set" && c.parent.is_none() && c.name == "SmugMug"
}

/// After a path change, it is the same catalog if any remembered active own
/// list or link is itself by name.
pub(crate) fn matches_moved_catalog(
    ledger: &Transaction<'_>,
    collections: &BTreeMap<i64, CollectionEntry>,
) -> Result<bool, LedgerError> {
    let lists = read_lists(ledger)?;
    for (id, list) in &lists {
        if list.active
            && collections.get(id).is_some_and(|c| {
                c.kind == "collection"
                    && c.name == list.seen
                    && c.parent
                        .and_then(|p| collections.get(&p))
                        .is_some_and(is_root)
            })
        {
            return Ok(true);
        }
    }
    let mut stmt = ledger.prepare("SELECT collection, name FROM collection_links")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (id, name): (i64, String) = (row.get(0)?, row.get(1)?);
        if !name.is_empty()
            && collections
                .get(&id)
                .is_some_and(|c| c.kind == "collection" && c.name == name)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_remembered(
    ledger: &Transaction<'_>,
    id: &CatalogId,
    collections: &BTreeMap<i64, CollectionEntry>,
    by_uuid: &HashMap<String, Photo>,
) -> Result<Remembered, LedgerError> {
    let mut rem = Remembered::default();

    // Holds, gaps and marks are keyed by photo UUID and survive catalog swaps and restores.
    let mut stmt = ledger.prepare("SELECT photo_uuid FROM held")?;
    for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
        let uuid = row?;
        if let Some(photo) = by_uuid.get(&uuid) {
            rem.held.insert(photo.id);
        }
    }

    let mut stmt = ledger.prepare("SELECT photo_uuid, album FROM gaps")?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))? {
        let (uuid, album) = row?;
        if let Some(photo) = by_uuid.get(&uuid) {
            rem.gaps.entry(photo.id).or_default().insert(album);
        }
    }
    let old_holds = "SELECT EXISTS (SELECT 1 FROM old_holds)";
    rem.old_holds = ledger.query_row(old_holds, [], |r| r.get(0))?;

    let mut stmt = ledger.prepare("SELECT photo_uuid FROM marked")?;
    for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
        let uuid = row?;
        if let Some(photo) = by_uuid.get(&uuid) {
            rem.marked.insert(photo.id);
        }
    }

    let saved: Option<(String, i64, i64, i64, i64, i64, i64)> = ledger
        .query_row(
            "SELECT path, collections, photos, ready, known, revision, file
             FROM remembered_catalog WHERE id = 1",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((saved_path, saved_cols, saved_photos, ready, known, revision, file)) = saved else {
        return Ok(rem);
    };
    rem.revision = revision;
    let Some(path_str) = id.path.to_str() else {
        return Ok(rem);
    };

    let path_changed = saved_path != path_str;
    let counts_back = id.collections < saved_cols || id.photos < saved_photos;
    if path_changed {
        if known == 0 || counts_back || !matches_moved_catalog(ledger, collections)? {
            // Another catalog: drop links, list_known, and remembered ids.
            return Ok(rem);
        }
        rem.moved = true;
    }

    // The app writes in its file and never replaces it.
    let replaced = !path_changed && file != file_number(&id.path);

    rem.lists = read_lists(ledger)?;
    let mut stmt = ledger.prepare("SELECT collection, album, name FROM former_links")?;
    for row in stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))? {
        let (col, gallery) = row?;
        rem.former.insert(col, gallery);
    }
    let mut stmt = ledger.prepare("SELECT collection, album, name FROM collection_links")?;
    for row in stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })? {
        let (col, album, name) = row?;
        rem.links.insert(col, album);
        rem.link_names.insert(col, name);
    }

    let mut stmt = ledger.prepare("SELECT collection, photo, confirmed FROM list_known")?;
    for row in stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)? != 0,
        ))
    })? {
        let (col, photo, confirmed) = row?;
        rem.list_known
            .entry(col)
            .or_default()
            .insert(photo, confirmed);
    }

    rem.known = known != 0;
    if counts_back || replaced {
        rem.ready = false;
        rem.restored = rem.known;
    } else {
        rem.ready = ready != 0;
    }

    Ok(rem)
}

/// Tells a file from another one that took its place.
pub(crate) fn file_number(path: &Path) -> i64 {
    std::fs::metadata(path).map_or(0, |m| m.ino() as i64)
}

/// Every collection id that ever was one of the plugin's lists in the remembered catalog.
fn read_lists(ledger: &Transaction<'_>) -> Result<BTreeMap<i64, OwnList>, LedgerError> {
    let mut stmt = ledger.prepare("SELECT collection, name, seen_name, active FROM own_lists")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get(0)?,
            OwnList {
                name: r.get(1)?,
                seen: r.get(2)?,
                active: r.get::<_, i64>(3)? != 0,
            },
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Resolves catalog photo ids to their UUIDs once, without waiting or retrying.
pub(crate) fn resolve_photo_uuids_once(
    rawmakase: &Path,
    photo_ids: &BTreeSet<i64>,
) -> Result<BTreeMap<i64, String>, LedgerError> {
    let mut conn = open_catalog_readonly_nowait(rawmakase, "RAWmakase")?;
    validate_rawmakase_catalog_mode(&conn, true)?;
    let tx = conn
        .transaction()
        .map_err(|e| map_catalog_err_mode(e, "RAWmakase", true))?;
    let mut stmt = tx
        .prepare("SELECT uuid FROM photo_uuids WHERE photo = ?1")
        .map_err(|e| map_catalog_err_mode(e, "RAWmakase", true))?;
    let mut out = BTreeMap::new();
    for &id in photo_ids {
        let uuid: Option<String> = stmt
            .query_row([id], |r| r.get(0))
            .optional()
            .map_err(|e| map_catalog_err_mode(e, "RAWmakase", true))?;
        let Some(uuid) = uuid.filter(|u| !u.trim().is_empty()) else {
            return Err(err(format!(
                "photo {id} has no UUID in RAWmakase catalog {}",
                rawmakase.display()
            )));
        };
        out.insert(id, uuid);
    }
    Ok(out)
}

fn read_catalog(path: &Path, nowait: bool) -> Result<CatalogRead, LedgerError> {
    let mut conn = if nowait {
        open_catalog_readonly_nowait(path, "RAWmakase")?
    } else {
        open_catalog_readonly(path, "RAWmakase")?
    };
    validate_rawmakase_catalog_mode(&conn, nowait)?;
    let mut read = || -> rusqlite::Result<_> {
        let tx = conn.transaction()?;

        let count: i64 = tx.query_row("SELECT COUNT(*) FROM photos", [], |r| r.get(0))?;
        let id = catalog_id(&tx, path)?;

        let mut view = CatalogView {
            photos: count as usize,
            id,
            ..Default::default()
        };

        let has_copy_name = table_has_column(&tx, "photos", "copy_name")?;
        let photo_sql = if has_copy_name {
            "SELECT u.uuid, p.id, p.filename, p.master_id, p.copy_name, unixepoch(p.edited_at)
             FROM photo_uuids u JOIN photos p ON p.id = u.photo"
        } else {
            "SELECT u.uuid, p.id, p.filename, p.master_id, '', unixepoch(p.edited_at)
             FROM photo_uuids u JOIN photos p ON p.id = u.photo"
        };
        let mut stmt = tx.prepare(photo_sql)?;
        let mut by_uuid: HashMap<String, Photo> = HashMap::new();
        let mut by_id: HashMap<i64, PhotoById> = HashMap::new();
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let uuid: String = r.get(0)?;
            let pid: i64 = r.get(1)?;
            let filename: String = r.get(2)?;
            let master_id: Option<i64> = r.get(3)?;
            let copy_name: Option<String> = r.get(4)?;
            let edited: Option<i64> = r.get(5)?;
            let name = display_name(&filename, master_id, copy_name.as_deref());
            by_id.insert(
                pid,
                PhotoById {
                    uuid: uuid.clone(),
                    name: name.clone(),
                    filename,
                    original: master_id.is_none(),
                },
            );
            by_uuid.insert(
                uuid,
                Photo {
                    id: pid,
                    name,
                    edited,
                },
            );
        }
        drop(rows);
        drop(stmt);

        let fallback_sample: Option<(i64, String)> = tx
            .query_row(
                "SELECT id, filename FROM photos WHERE master_id IS NULL ORDER BY id LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        let has_kind = table_has_column(&tx, "collections", "kind")?;
        let col_sql = if has_kind {
            "SELECT id, name, parent, COALESCE(kind, '') FROM collections"
        } else {
            "SELECT id, name, parent, '' FROM collections"
        };
        let mut stmt = tx.prepare(col_sql)?;
        view.collections = stmt
            .query_map([], |r| {
                let raw_kind: String = r.get(3)?;
                Ok((
                    r.get(0)?,
                    CollectionEntry {
                        name: r.get(1)?,
                        parent: r.get(2)?,
                        kind: collection_kind(&raw_kind),
                    },
                ))
            })?
            .collect::<Result<_, _>>()?;
        drop(stmt);

        // As the app lists them: one whose set is gone is at the top.
        let ids: BTreeSet<i64> = view.collections.keys().copied().collect();
        for (cid, entry) in &mut view.collections {
            entry.parent = entry.parent.filter(|p| ids.contains(p) && p != cid);
        }

        let mut stmt = tx.prepare("SELECT collection, photo FROM collection_photos")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let col: i64 = row.get(0)?;
            let photo: i64 = row.get(1)?;
            view.members.entry(col).or_default().insert(photo);
            if let Some(info) = by_id.get(&photo) {
                view.uuids.entry(photo).or_insert_with(|| info.uuid.clone());
                view.names.entry(photo).or_insert_with(|| info.name.clone());
            }
        }
        drop(rows);
        drop(stmt);

        view.fingerprint = catalog_fingerprint(&view);
        Ok(CatalogRead {
            view,
            by_uuid,
            by_id,
            fallback_sample,
        })
    };
    read().map_err(|e| map_catalog_err_mode(e, "RAWmakase", nowait))
}

fn catalog_fingerprint(view: &CatalogView) -> String {
    let mut h = PlanHash::new();
    h.update(&view.id.collections.to_be_bytes());
    h.update(&view.id.photos.to_be_bytes());
    h.update(&(view.collections.len() as u64).to_be_bytes());
    for (&id, c) in &view.collections {
        h.update(&id.to_be_bytes());
        h.update_str(&c.name);
        h.update(&[u8::from(c.parent.is_some())]);
        if let Some(p) = c.parent {
            h.update(&p.to_be_bytes());
        }
        h.update_str(&c.kind);
    }
    h.update(&(view.members.len() as u64).to_be_bytes());
    for (&col, photos) in &view.members {
        h.update(&col.to_be_bytes());
        h.update(&(photos.len() as u64).to_be_bytes());
        for &p in photos {
            h.update(&p.to_be_bytes());
        }
    }
    h.finish_hex()
}

fn catalog_id(tx: &Transaction<'_>, path: &Path) -> rusqlite::Result<CatalogId> {
    let has_meta: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
        [],
        |r| r.get(0),
    )?;
    let meta_high = |key: &str| -> rusqlite::Result<Option<i64>> {
        if !has_meta {
            return Ok(None);
        }
        let val: Option<String> = tx
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?;
        Ok(val.and_then(|v| v.parse::<i64>().ok()))
    };
    let max_collections: i64 =
        tx.query_row("SELECT COALESCE(MAX(id), 0) FROM collections", [], |r| {
            r.get(0)
        })?;
    let max_photos: i64 =
        tx.query_row("SELECT COALESCE(MAX(id), 0) FROM photos", [], |r| r.get(0))?;
    Ok(CatalogId {
        path: path.to_path_buf(),
        collections: max_collections.max(meta_high("collection_id_high")?.unwrap_or(0)),
        photos: max_photos.max(meta_high("photo_id_high")?.unwrap_or(0)),
    })
}

fn table_has_column(tx: &Transaction<'_>, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut stmt = tx.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn display_name(filename: &str, master_id: Option<i64>, copy_name: Option<&str>) -> String {
    if master_id.is_some() {
        let copy = copy_name.map(str::trim).unwrap_or("");
        if copy.is_empty() {
            format!("{filename} (copy)")
        } else {
            format!("{filename} ({copy})")
        }
    } else {
        filename.to_owned()
    }
}

fn collection_kind(raw: &str) -> String {
    match raw {
        "com.adobe.ag.library.group" => "set".into(),
        "com.adobe.ag.library.collection" => "collection".into(),
        "com.adobe.ag.library.smart_collection" => "smart".into(),
        other => other.into(),
    }
}
