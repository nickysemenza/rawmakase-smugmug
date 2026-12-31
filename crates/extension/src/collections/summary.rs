//! Summary of what the last refresh found and changed, shown in the panel.
use crate::galleries::{self, Found, say, show};
use crate::plan::{self, Work};
use crate::redact::Redactor;
use contract::{CatalogView, Ledger, SmugMug, safe_url};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// What a refresh did and found, kept until the next one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Refreshed {
    /// Published photos to send again, each with its galleries.
    pub(crate) edited: Vec<(String, Vec<String>)>,
    /// Photos to publish, by gallery.
    pub(crate) publish: BTreeMap<String, Vec<String>>,
    /// Which of those galleries are to be created.
    pub(crate) create: Vec<String>,
    /// Collections with a gallery's name that aren't linked to it.
    pub(crate) unlinked: Vec<Unlinked>,
    /// Photos the person set aside.
    pub(crate) aside: usize,
    /// Photos left out of a gallery that lacked them from the start.
    pub(crate) ignored: usize,
    /// Photos added to galleries' collections, by gallery.
    pub(crate) added: BTreeMap<String, Vec<String>>,
    /// Galleries whose folders aren't known.
    pub(crate) unplaced: usize,
    /// Galleries whose name is taken by something else.
    pub(crate) blocked: Vec<String>,
    /// Collections under SmugMug blocked because their id belonged to an earlier
    /// plugin list.
    pub(crate) blocked_lists: Vec<String>,
    /// Plugin lists that currently exist more than once in the catalog.
    pub(crate) duplicate_lists: Vec<String>,
    /// Linked collections left out because their identity is in doubt.
    pub(crate) link_doubts: Vec<String>,
    /// When it finished, in seconds since 1970.
    pub(crate) at: i64,
    /// The collections behind `create`, to look for on SmugMug.
    #[serde(skip)]
    pub(crate) unknown: Vec<(i64, Vec<String>)>,
    #[serde(skip)]
    pub(crate) catalog: PathBuf,
}

/// A collection the person may link to the gallery of the same name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Unlinked {
    pub(crate) catalog: PathBuf,
    pub(crate) collection: i64,
    pub(crate) path: Vec<String>,
    pub(crate) album: String,
    pub(crate) url: String,
    pub(crate) privacy: String,
}

const LAST: &str = "last-refresh.json";

impl Refreshed {
    /// The app stops this program when idle, so what the panel shows is kept
    /// in a file. It is only for show: one that can't be written is no loss.
    pub(crate) fn save(&self, data_dir: &Path, redactor: &Redactor) {
        if let Ok(json) = serde_json::to_string(self) {
            let _ = std::fs::write(data_dir.join(LAST), redactor.text(&json));
        }
    }

    pub(crate) fn last(data_dir: &Path) -> Option<Self> {
        let mut done: Self =
            serde_json::from_slice(&std::fs::read(data_dir.join(LAST)).ok()?).ok()?;
        for u in &mut done.unlinked {
            u.url = safe_url(&u.url).unwrap_or_default().to_owned();
        }
        Some(done)
    }
}

pub(super) fn blocked_list_message(path: &[String], former: &str) -> String {
    format!(
        "{} has the id of an earlier {} list, so nothing is published from it. Move its photos into a new collection to publish them.",
        show(path),
        former
    )
}

pub(super) fn names<'a>(
    view: &CatalogView,
    photos: impl IntoIterator<Item = &'a i64>,
) -> Vec<String> {
    let name = |id| view.names.get(id).cloned().unwrap_or_default();
    photos.into_iter().map(name).collect()
}

pub(super) fn summary(view: &CatalogView, work: &Work) -> Refreshed {
    let album_name = |album: &String| {
        let links = &view.remembered.links;
        let linked = links.iter().find(|(_, linked)| *linked == album);
        let place = linked.and_then(|(collection, _)| work.places.get(collection));
        let gallery = view.galleries.iter().find(|g| g.album == *album);
        let path = place.or(gallery.and_then(|g| g.path.as_ref()));
        path.map_or_else(|| "a gallery without a name".into(), |path| show(path))
    };
    let mut done = Refreshed {
        catalog: view.id.path.clone(),
        ..Default::default()
    };
    for collection in &work.unlinked {
        let path = work.places[collection].clone();
        done.blocked.push(show(&path));
        done.unknown.push((*collection, path));
    }
    for (photo, albums) in &work.albums {
        let name = view.names.get(photo).cloned().unwrap_or_default();
        let galleries = albums.iter().map(album_name).collect();
        done.edited.push((name, galleries));
    }
    for (collection, photos) in &work.publish {
        let gallery = show(&work.places[collection]);
        if !view.remembered.links.contains_key(collection) {
            done.create.push(gallery.clone());
            let path = work.places[collection].clone();
            done.unknown.push((*collection, path));
        }
        done.publish.insert(gallery, names(view, photos));
    }
    done.aside = work.aside.len();
    done.ignored = work.ignored.len();
    for path in plan::replaced(view) {
        done.blocked_lists.push(format!(
            "{}'s gallery has another collection now, so nothing is published from this one. Move its photos there, or into a new collection.",
            show(&path)
        ));
    }
    for (_, path, former) in plan::blocked_lists(view) {
        done.blocked_lists
            .push(blocked_list_message(&path, &former));
    }
    for (name, names) in plan::duplicate_lists(view) {
        done.duplicate_lists.push(format!(
            "There are {} {} lists ({}). Additions to either count; delete the extra one.",
            names.len(),
            name,
            names.join(", ")
        ));
    }
    for d in plan::link_doubts(view) {
        done.link_doubts.push(format!(
            "{} (was {}) was left out — choose what it is in Preferences > Extensions > SmugMug.",
            d.current_name, d.gallery
        ));
    }
    done
}

/// Looks on SmugMug for galleries that new collections share a name with.
pub(crate) fn find_unlinked(
    client: &dyn SmugMug,
    ledger: &dyn Ledger,
    done: &mut Refreshed,
    stop: &AtomicBool,
) {
    for (collection, path) in std::mem::take(&mut done.unknown) {
        // A sync looks again before it creates one, so a failure only means
        // that the panel can't offer the link yet.
        let Ok(Found::There(album, privacy)) = galleries::find(client, ledger, &path, stop) else {
            continue;
        };
        let name = show(&path);
        done.create.retain(|new| *new != name);
        done.blocked.retain(|blocked| *blocked != name);
        done.unlinked.push(Unlinked {
            catalog: done.catalog.clone(),
            collection,
            path,
            album: album.uri,
            url: album.url,
            privacy: say(privacy).into(),
        });
    }
}
