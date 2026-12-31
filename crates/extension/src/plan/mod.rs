//! What a refresh lists and a sync sends, worked out from one reading of the
//! catalog and what the record remembers of it. Nothing here changes anything.
mod identity;
mod observe;

use contract::CatalogView;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) use identity::{
    LinkDoubt, ListDoubt, blocked_lists, duplicate_lists, link_doubts, list_doubt_message,
    list_doubt_text, list_doubts, own_list, remade_never, replaced,
};
pub(crate) use observe::{apply_observed, has_changes, observe, seed};

/// The set the galleries' collections are in.
pub(crate) const ROOT: &str = "SmugMug";
/// The plugin's own lists, directly in it.
pub(crate) const EDITED: &str = "Needs republishing";
pub(crate) const NEW: &str = "Needs publishing";
pub(crate) const NEVER: &str = "Never published";

pub(crate) const OWN: [&str; 3] = [EDITED, NEW, NEVER];

pub(super) type Photos = BTreeSet<i64>;
pub(super) type KnownMap = BTreeMap<i64, BTreeMap<i64, bool>>;

/// What is to be sent. Photos and collections are the catalog's ids.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Work {
    /// Every collection that stands for a gallery, or will: its folders and
    /// its own name, from below the SmugMug set.
    pub(crate) places: BTreeMap<i64, Vec<String>>,
    /// New photos, by collection.
    pub(crate) publish: BTreeMap<i64, Photos>,
    /// The published photos that were edited or marked, and their albums.
    pub(crate) albums: BTreeMap<i64, BTreeSet<String>>,
    /// The images of those to replace, by photo: only where the photo is in
    /// the collection linked to the gallery.
    pub(crate) replace: BTreeMap<i64, BTreeSet<String>>,
    /// Those with another image, which stays as it is until there is a link.
    pub(crate) held: Photos,
    /// Photos the person set aside.
    pub(crate) aside: Photos,
    /// Photos left out of a gallery that lacked them from the start.
    pub(crate) ignored: Photos,
    /// Collections with the name of a gallery in the record that none is linked
    /// to. Nothing is published from them until the person links one.
    pub(crate) unlinked: BTreeSet<i64>,
}

pub(crate) fn work(view: &CatalogView) -> Work {
    let doubted = link_doubts(view);
    let doubted_cols: BTreeSet<i64> = doubted.iter().map(|d| d.collection).collect();
    let doubted_albums: BTreeSet<&str> = doubted.iter().map(|d| d.album.as_str()).collect();
    let places = identity::places(view, &doubted_cols);
    let known = &view.remembered;
    let linked: BTreeSet<&String> = known.links.values().collect();
    let unlinked = view.galleries.iter().filter(|g| !linked.contains(&g.album));
    let names: BTreeSet<_> = unlinked
        .filter_map(|g| g.path.as_deref().map(trimmed))
        .collect();
    let mut work = Work::default();
    for (&collection, path) in &places {
        let link = known.links.get(&collection);
        let mut photos = unpublished(view, collection, link);
        photos.retain(|p| !known.held.contains(p));
        if let Some(album) = link {
            let gap = |p: &i64| {
                known
                    .gaps
                    .get(p)
                    .is_some_and(|albums| albums.contains(album))
            };
            work.ignored.extend(photos.iter().copied().filter(gap));
            photos.retain(|p| !gap(p));
        }
        if link.is_none() && names.contains(path) {
            work.unlinked.insert(collection);
        } else if !photos.is_empty() {
            work.publish.insert(collection, photos);
        }
    }
    work.aside = known.held.clone();
    for gallery in &view.galleries {
        let doubted = doubted_albums.contains(gallery.album.as_str());
        let mut links = known.links.iter();
        let linked = links.find(|(id, album)| **album == gallery.album && places.contains_key(id));
        let members = linked.and_then(|(id, _)| view.members.get(id));
        for (photo, images) in &gallery.images {
            let behind = match known.marked.contains(photo) {
                true => Some(images),
                false => gallery.edited.get(photo),
            };
            if behind.is_some() && doubted {
                work.held.insert(*photo);
            } else if let Some(images) = behind {
                let albums = work.albums.entry(*photo).or_default();
                albums.insert(gallery.album.clone());
                if members.is_some_and(|m| m.contains(photo)) {
                    let replace = work.replace.entry(*photo).or_default();
                    replace.extend(images.iter().cloned());
                } else {
                    work.held.insert(*photo);
                }
            }
        }
    }
    work.places = places;
    work
}

/// The collection's photos that have no copy in `album`.
pub(super) fn unpublished(view: &CatalogView, collection: i64, album: Option<&String>) -> Photos {
    let mut photos = view.members.get(&collection).cloned().unwrap_or_default();
    for gallery in view.galleries.iter().filter(|g| Some(&g.album) == album) {
        photos.retain(|p| !gallery.images.contains_key(p));
    }
    photos
}

/// As the app keeps a name.
pub(crate) fn trimmed(path: &[String]) -> Vec<String> {
    path.iter().map(|name| name.trim().to_string()).collect()
}

/// The galleries' paths that more than one has, so a name doesn't tell which.
pub(crate) fn ambiguous(view: &CatalogView) -> BTreeSet<Vec<String>> {
    let mut seen = BTreeSet::new();
    let paths = view.galleries.iter().filter_map(|g| g.path.as_deref());
    paths
        .map(trimmed)
        .filter(|path| !seen.insert(path.clone()))
        .collect()
}
