//! What a RAWmakase catalog says about the published photos: which were edited
//! since, and which collections they are in.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;

use contract::{CatalogView, Gallery, LedgerError};
use rusqlite::Transaction;

use crate::import::{map_catalog_err, open_catalog_readonly, validate_rawmakase_catalog};

/// The app writes in short bursts, during which its journal bars a reader.
const TRIES: u32 = 10;
const BETWEEN_TRIES: Duration = Duration::from_millis(200);

struct Photo {
    id: i64,
    filename: String,
    /// Seconds since 1970; `None` if RAWmakase holds no edit of its own.
    edited: Option<i64>,
}

pub(crate) fn read(ledger: &Transaction<'_>, rawmakase: &Path) -> Result<CatalogView, LedgerError> {
    let mut tries = 1;
    let (mut view, by_uuid) = loop {
        match read_catalog(rawmakase) {
            Err(_) if tries < TRIES => {
                tries += 1;
                std::thread::sleep(BETWEEN_TRIES);
            }
            read => break read?,
        }
    };

    let mut paths: HashMap<String, Vec<String>> = HashMap::new();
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
                 WHERE s.image = c.image AND s.kind = 'upload' AND s.state = 'finished')
         FROM published_copies c ORDER BY c.album, c.image",
    )?;
    let mut galleries: BTreeMap<String, (Option<String>, Vec<i64>)> = BTreeMap::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (uuid, album): (String, String) = (row.get(0)?, row.get(1)?);
        let (exported, uploaded): (Option<i64>, Option<String>) = (row.get(2)?, row.get(3)?);
        let (name, photos) = galleries
            .entry(album)
            .or_insert_with(|| (uploaded.clone(), Vec::new()));
        *name = uploaded.filter(|_| name.is_some());
        let Some(photo) = by_uuid.get(&uuid) else {
            continue;
        };
        photos.push(photo.id);
        view.names
            .entry(photo.id)
            .or_insert_with(|| photo.filename.clone());
        // Both are whole seconds, so the same one can hide a later edit.
        if photo.edited.is_some() && photo.edited >= exported {
            view.edited.insert(photo.id);
        }
    }
    view.galleries = galleries
        .into_iter()
        .map(|(album, (name, photos))| Gallery {
            path: paths.remove(&album).or(name.map(|n| vec![n])),
            album,
            photos,
        })
        .collect();
    Ok(view)
}

fn read_catalog(path: &Path) -> Result<(CatalogView, HashMap<String, Photo>), LedgerError> {
    let mut conn = open_catalog_readonly(path, "RAWmakase")?;
    validate_rawmakase_catalog(&conn)?;
    let read = || -> rusqlite::Result<_> {
        let tx = conn.transaction()?;
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM photos", [], |r| r.get(0))?;
        let mut view = CatalogView {
            photos: count as usize,
            ..Default::default()
        };
        let mut stmt = tx.prepare(
            "SELECT u.uuid, p.id, p.filename, unixepoch(p.edited_at)
             FROM photo_uuids u JOIN photos p ON p.id = u.photo",
        )?;
        let photos = stmt
            .query_map([], |r| {
                let (id, filename, edited) = (r.get(1)?, r.get(2)?, r.get(3)?);
                Ok((
                    r.get(0)?,
                    Photo {
                        id,
                        filename,
                        edited,
                    },
                ))
            })?
            .collect::<Result<_, _>>()?;
        let mut stmt = tx.prepare("SELECT id, name, parent FROM collections")?;
        view.collections = stmt
            .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
            .collect::<Result<_, _>>()?;
        // As the app lists them: one whose set is gone is at the top.
        let ids: BTreeSet<i64> = view.collections.keys().copied().collect();
        for (id, (_, parent)) in &mut view.collections {
            *parent = parent.filter(|p| ids.contains(p) && p != id);
        }
        let mut stmt = tx.prepare("SELECT collection, photo FROM collection_photos")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let members: &mut BTreeSet<i64> = view.members.entry(row.get(0)?).or_default();
            members.insert(row.get(1)?);
        }
        Ok((view, photos))
    };
    let mut read = read;
    read().map_err(|e| map_catalog_err(e, "RAWmakase"))
}
