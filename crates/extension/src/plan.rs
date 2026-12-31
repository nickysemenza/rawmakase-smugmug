//! What a refresh lists and a sync sends, worked out from one reading of the
//! catalog and what the record remembers of it. Nothing here changes anything.
use contract::{CatalogView, CollectionEntry, Observed};
use std::collections::{BTreeMap, BTreeSet};

/// The set the galleries' collections are in.
pub(crate) const ROOT: &str = "SmugMug";
/// The plugin's own lists, directly in it.
pub(crate) const EDITED: &str = "Needs republishing";
pub(crate) const NEW: &str = "Needs publishing";
pub(crate) const NEVER: &str = "Never published";

type Photos = BTreeSet<i64>;

/// What is to be sent. Photos and collections are the catalog's ids.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Work {
    /// Every collection that stands for a gallery, or will: its folders and
    /// its own name, from below the SmugMug set.
    pub(crate) places: BTreeMap<i64, Vec<String>>,
    /// New photos, by collection.
    pub(crate) publish: BTreeMap<i64, Photos>,
    /// The albums to replace each photo in.
    pub(crate) replace: BTreeMap<i64, BTreeSet<String>>,
}

pub(crate) fn work(view: &CatalogView) -> Work {
    let places = places(view);
    let known = &view.remembered;
    let mut publish = BTreeMap::new();
    for &collection in places.keys() {
        let mut photos = unpublished(view, collection, known.links.get(&collection));
        if let Some(aside) = known.aside.get(&collection) {
            photos.retain(|p| !aside.contains(p));
        }
        if !photos.is_empty() {
            publish.insert(collection, photos);
        }
    }
    let mut replace: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
    for gallery in &view.galleries {
        let marked = gallery.photos.iter().filter(|p| known.marked.contains(p));
        for photo in gallery.edited.iter().chain(marked) {
            let albums = replace.entry(*photo).or_default();
            albums.insert(gallery.album.clone());
        }
    }
    Work {
        places,
        publish,
        replace,
    }
}

/// The collection's photos that have no copy in `album`.
fn unpublished(view: &CatalogView, collection: i64, album: Option<&String>) -> Photos {
    let mut photos = view.members.get(&collection).cloned().unwrap_or_default();
    for gallery in view.galleries.iter().filter(|g| Some(&g.album) == album) {
        photos.retain(|p| !gallery.photos.contains(p));
    }
    photos
}

/// The collection called `name` directly in the SmugMug set.
pub(crate) fn own_list(view: &CatalogView, name: &str) -> Option<i64> {
    let is_root = |id: &i64| view.collections.get(id).is_some_and(is_root);
    let found = |c: &CollectionEntry| c.name == name && c.parent.as_ref().is_some_and(is_root);
    let mut entries = view.collections.iter();
    entries.find(|(_, c)| found(c)).map(|(id, _)| *id)
}

fn is_root(c: &CollectionEntry) -> bool {
    c.kind == "set" && c.parent.is_none() && c.name == ROOT
}

fn places(view: &CatalogView) -> BTreeMap<i64, Vec<String>> {
    let mut places = BTreeMap::new();
    for (id, collection) in &view.collections {
        if collection.kind != "collection" {
            continue;
        }
        let mut path = vec![collection.name.clone()];
        let mut parent = collection.parent;
        // A path is never longer than all there is, unless it goes in circles.
        while let Some(set) = parent.and_then(|id| view.collections.get(&id)) {
            if is_root(set) {
                path.reverse();
                let own = path.len() == 1 && [EDITED, NEW, NEVER].contains(&path[0].as_str());
                if !own {
                    places.insert(*id, path);
                }
                break;
            }
            if path.len() > view.collections.len() {
                break;
            }
            path.push(set.name.clone());
            parent = set.parent;
        }
    }
    places
}

/// As the app keeps a name.
pub(crate) fn trimmed(path: &[String]) -> Vec<String> {
    path.iter().map(|name| name.trim().to_string()).collect()
}

/// What to remember of a catalog seen for the first time: which collections
/// stand for the galleries of the same name, and every photo in them that isn't
/// published. Those have been there without being published, so a first sync
/// must not send them.
pub(crate) fn seed(view: &CatalogView) -> (BTreeMap<i64, String>, BTreeMap<i64, Photos>) {
    let mut by_path: BTreeMap<Vec<String>, Vec<&str>> = BTreeMap::new();
    for gallery in &view.galleries {
        if let Some(path) = &gallery.path {
            by_path
                .entry(trimmed(path))
                .or_default()
                .push(&gallery.album);
        }
    }
    let (mut links, mut aside) = (BTreeMap::new(), BTreeMap::new());
    for (collection, path) in places(view) {
        let album = match by_path.get(&path).map(Vec::as_slice) {
            Some([album]) => Some(album.to_string()),
            _ => None,
        };
        let mut photos = unpublished(view, collection, album.as_ref());
        // Two galleries share the name, so it isn't known which one this is.
        if let Some(albums) = by_path.get(&path).filter(|_| album.is_none()) {
            for gallery in &view.galleries {
                if albums.contains(&gallery.album.as_str()) {
                    photos.retain(|p| !gallery.photos.contains(p));
                }
            }
        }
        if !photos.is_empty() {
            aside.insert(collection, photos);
        }
        links.extend(album.map(|album| (collection, album)));
    }
    (links, aside)
}

/// What the person changed since the last refresh, and the photos whose mark
/// they took back.
pub(crate) fn observe(view: &CatalogView) -> (Observed, Photos) {
    let known = &view.remembered;
    let none = Photos::new();
    let members = |id: Option<i64>| id.and_then(|id| view.members.get(&id)).unwrap_or(&none);
    let seen = |id: Option<i64>| id.and_then(|id| known.seen.get(&id)).unwrap_or(&none);
    let mut now = Observed::default();

    let remembered = known.links.keys().chain(known.aside.keys());
    for id in remembered.chain(known.seen.keys()) {
        if !view.collections.contains_key(id) {
            now.gone.insert(*id);
        }
    }

    // Taken out of the list by hand, where an earlier refresh had found it.
    let never = own_list(view, NEVER);
    let wanted: Photos = (seen(never) - members(never)).into_iter().collect();
    for (collection, aside) in &known.aside {
        if now.gone.contains(collection) {
            continue;
        }
        let there = members(Some(*collection));
        let released: Photos = aside
            .iter()
            .filter(|p| wanted.contains(p) || !there.contains(p))
            .copied()
            .collect();
        if !released.is_empty() {
            now.released.insert(*collection, released);
        }
    }

    let edited: Photos = view
        .galleries
        .iter()
        .flat_map(|g| g.edited.iter().copied())
        .collect();
    let published: Photos = view
        .galleries
        .iter()
        .flat_map(|g| g.photos.iter().copied())
        .collect();
    let list = own_list(view, EDITED);
    // The list from before this catalog was known holds only edited photos.
    if known.ready {
        for photo in members(list) {
            let by_hand = !known.listed.contains(photo) && !edited.contains(photo);
            if by_hand && published.contains(photo) {
                now.marked.insert(*photo);
            }
        }
    }
    let taken_back = seen(list) - members(list);
    let unmarked = &taken_back & &known.marked;

    // One that no longer has to be sent stays known until it is off the list, or
    // it would pass for one added by hand.
    let listed = &(&known.listed | &known.marked) | &now.marked;
    now.listed = &edited | &(&listed & members(list));

    let own = [EDITED, NEW, NEVER].map(|name| own_list(view, name));
    for id in places(view).into_keys().chain(own.into_iter().flatten()) {
        if let Some(photos) = view.members.get(&id).filter(|m| !m.is_empty()) {
            now.seen.insert(id, photos.clone());
        }
    }
    (now, unmarked)
}
