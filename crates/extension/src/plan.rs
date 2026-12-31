//! What a refresh lists and a sync sends, worked out from one reading of the
//! catalog and what the record remembers of it. Nothing here changes anything.
use contract::{CatalogView, CollectionEntry, Observed, Remembered};
use std::collections::{BTreeMap, BTreeSet};

/// The set the galleries' collections are in.
pub(crate) const ROOT: &str = "SmugMug";
/// The plugin's own lists, directly in it.
pub(crate) const EDITED: &str = "Needs republishing";
pub(crate) const NEW: &str = "Needs publishing";
pub(crate) const NEVER: &str = "Never published";

pub(crate) const OWN: [&str; 3] = [EDITED, NEW, NEVER];

type Photos = BTreeSet<i64>;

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
    /// Photos that would be published but for being set aside.
    pub(crate) aside: Photos,
    /// Collections with the name of a gallery in the record that none is linked
    /// to. Nothing is published from them until the person links one.
    pub(crate) unlinked: BTreeSet<i64>,
}

pub(crate) fn work(view: &CatalogView) -> Work {
    let places = places(view);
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
        if link.is_none() && names.contains(path) {
            work.unlinked.insert(collection);
        } else if !photos.is_empty() {
            work.publish.insert(collection, photos);
        }
    }
    work.aside = known.held.clone();
    for gallery in &view.galleries {
        let mut links = known.links.iter();
        let linked = links.find(|(id, album)| **album == gallery.album && places.contains_key(id));
        let members = linked.and_then(|(id, _)| view.members.get(id));
        for (photo, images) in &gallery.images {
            let behind = match known.marked.contains(photo) {
                true => Some(images),
                false => gallery.edited.get(photo),
            };
            if let Some(images) = behind {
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
fn unpublished(view: &CatalogView, collection: i64, album: Option<&String>) -> Photos {
    let mut photos = view.members.get(&collection).cloned().unwrap_or_default();
    for gallery in view.galleries.iter().filter(|g| Some(&g.album) == album) {
        photos.retain(|p| !gallery.images.contains_key(p));
    }
    photos
}

/// Every existing active collection id for the plugin's `name` list.
pub(crate) fn active_lists(view: &CatalogView, name: &str) -> Vec<i64> {
    view.remembered
        .lists
        .iter()
        .filter(|(id, list)| {
            list.active
                && list.name == name
                && view
                    .collections
                    .get(id)
                    .is_some_and(|c| c.kind == "collection")
        })
        .map(|(&id, _)| id)
        .collect()
}

/// The plugin's own list that it once named `name`, chosen as current.
/// Prefers one still named `name` directly under the SmugMug set, then the
/// newest id.
pub(crate) fn own_list(view: &CatalogView, name: &str) -> Option<i64> {
    let mut lists = active_lists(view, name);
    if lists.is_empty() {
        return None;
    }
    let exact = |&id: &i64| {
        view.collections.get(&id).is_some_and(|c| {
            let parent = c.parent.and_then(|p| view.collections.get(&p));
            c.name == name && parent.is_some_and(is_root)
        })
    };
    lists
        .iter()
        .copied()
        .filter(exact)
        .max()
        .or_else(|| lists.pop())
}

/// Plugin lists that currently exist more than once in the catalog.
pub(crate) fn duplicate_lists(view: &CatalogView) -> Vec<(String, Vec<String>)> {
    let mut dups = Vec::new();
    for name in OWN {
        let ids = active_lists(view, name);
        if ids.len() > 1 {
            let names = ids
                .into_iter()
                .filter_map(|id| view.collections.get(&id).map(|c| c.name.clone()))
                .collect();
            dups.push((name.to_owned(), names));
        }
    }
    dups
}

/// Collections under the SmugMug set whose id belonged to an earlier retired
/// plugin list, so nothing is published from them silently.
pub(crate) fn blocked_lists(view: &CatalogView) -> Vec<(i64, Vec<String>, String)> {
    let mut blocked = Vec::new();
    for (&id, list) in &view.remembered.lists {
        if list.active {
            continue;
        }
        if let Some(path) = collection_path(view, id) {
            blocked.push((id, path, list.name.clone()));
        }
    }
    blocked
}

fn is_root(c: &CollectionEntry) -> bool {
    c.kind == "set" && c.parent.is_none() && c.name == ROOT
}

fn collection_path(view: &CatalogView, id: i64) -> Option<Vec<String>> {
    let collection = view.collections.get(&id)?;
    if collection.kind != "collection" {
        return None;
    }
    let mut path = vec![collection.name.clone()];
    let mut parent = collection.parent;
    // A path is never longer than all there is, unless it goes in circles.
    while let Some(set) = parent.and_then(|id| view.collections.get(&id)) {
        if is_root(set) {
            path.reverse();
            return Some(path);
        }
        if path.len() > view.collections.len() {
            break;
        }
        path.push(set.name.clone());
        parent = set.parent;
    }
    None
}

fn places(view: &CatalogView) -> BTreeMap<i64, Vec<String>> {
    let mut places = BTreeMap::new();
    for &id in view.collections.keys() {
        if view.remembered.lists.contains_key(&id) {
            continue;
        }
        let Some(path) = collection_path(view, id) else {
            continue;
        };
        // Not known as one of the lists, but it can't be a gallery's
        // either, unless it was linked before it got the name.
        let reserved = path.len() == 1 && OWN.contains(&path[0].as_str());
        if !reserved || view.remembered.links.contains_key(&id) {
            places.insert(id, path);
        }
    }
    places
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

/// Forgets what the record says of a catalog that isn't this one, or that no
/// refresh finished with. Holds and marks survive, and every former list id is kept
/// (active only if it was active and its id, name and parent still fit).
pub(crate) fn forget(view: &mut CatalogView) {
    let mut lists = std::mem::take(&mut view.remembered.lists);
    for (id, list) in &mut lists {
        list.active = list.active
            && view.collections.get(id).is_some_and(|c| {
                let parent = c.parent.and_then(|p| view.collections.get(&p));
                c.kind == "collection" && c.name == list.name && parent.is_some_and(is_root)
            });
    }
    view.remembered = Remembered {
        lists,
        held: std::mem::take(&mut view.remembered.held),
        marked: std::mem::take(&mut view.remembered.marked),
        legacy: view.remembered.legacy,
        revision: view.remembered.revision,
        ..Default::default()
    };
}

/// What to remember of a catalog seen for the first time: which collections
/// stand for the galleries of the same name, every photo in them that isn't
/// published (added to holds), and the present membership of any kept active
/// own lists (never as news). A name alone doesn't link a collection: it has
/// to have a photo that is in the gallery, or come from a build that went by
/// the names.
pub(crate) fn seed(view: &CatalogView) -> (BTreeMap<i64, String>, Photos, BTreeMap<i64, Photos>) {
    let ambiguous = ambiguous(view);
    let (mut links, mut held) = (BTreeMap::new(), BTreeSet::new());
    for (collection, path) in places(view) {
        let members = view.members.get(&collection);
        let shares = |photo| members.is_some_and(|m| m.contains(photo));
        let gallery = view.galleries.iter().find(|g| {
            let same = g.path.as_deref().is_some_and(|p| trimmed(p) == path);
            let sure = view.remembered.legacy || g.images.keys().any(shares);
            same && sure && !ambiguous.contains(&path)
        });
        let album = gallery.map(|g| g.album.clone());
        // If it isn't known which gallery this is, all its photos are held.
        let photos = unpublished(view, collection, album.as_ref());
        held.extend(photos.into_iter().filter(|p| view.uuids.contains_key(p)));
        links.extend(album.map(|album| (collection, album)));
    }
    let mut list_known = BTreeMap::new();
    for (&list, info) in &view.remembered.lists {
        if info.active
            && let Some(photos) = view.members.get(&list).filter(|m| !m.is_empty())
        {
            list_known.insert(list, photos.clone());
        }
    }
    (links, held, list_known)
}

/// Whether this is another catalog than the remembered one, although its path
/// and counts fit: only when at least two links can be judged (the collection
/// exists, the gallery has a name and published photos) and all of them have
/// another name and none of their gallery's photos.
pub(crate) fn is_other(view: &CatalogView) -> bool {
    let known = &view.remembered;
    let mut judged = 0usize;
    let mut against = 0usize;
    for (id, album) in &known.links {
        let Some(collection) = view.collections.get(id) else {
            continue;
        };
        let Some(gallery) = view.galleries.iter().find(|g| g.album == *album) else {
            continue;
        };
        let Some(name) = gallery.path.as_ref().and_then(|path| path.last()) else {
            continue;
        };
        if gallery.images.is_empty() {
            continue;
        }
        judged += 1;
        let renamed = name.trim() != collection.name.trim();
        let members = view.members.get(id);
        let has = |photo| members.is_some_and(|m| m.contains(photo));
        if renamed && !gallery.images.keys().any(has) {
            against += 1;
        }
    }
    judged >= 2 && against == judged
}

/// Applies `now` to the remembered state in memory, matching `Ledger::observe`.
pub(crate) fn apply_observed(known: &mut Remembered, now: Observed) {
    known.links.retain(|id, _| !now.gone.contains(id));
    known.held.retain(|p| !now.release.contains(p));
    known.held.extend(now.hold);
    known.links.extend(now.links);
    known.marked.extend(now.marked);
    known.marked.retain(|p| !now.unmarked.contains(p));
    known.list_known = now.list_known;
}

/// Whether recording `now` would change anything in `known`.
pub(crate) fn has_changes(known: &Remembered, now: &Observed) -> bool {
    !now.gone.is_empty()
        || !now.links.is_empty()
        || !now.hold.is_empty()
        || !now.release.is_empty()
        || !now.marked.is_empty()
        || !now.unmarked.is_empty()
        || now.list_known != known.list_known
}

/// What the person changed since the last refresh.
pub(crate) fn observe(view: &CatalogView) -> Observed {
    let known = &view.remembered;
    let none = Photos::new();
    let members = |id: i64| view.members.get(&id).unwrap_or(&none);
    let known_in = |id: i64| known.list_known.get(&id).unwrap_or(&none);
    let mut now = Observed::default();

    for id in known.links.keys() {
        if !view.collections.contains_key(id) {
            now.gone.insert(*id);
        }
    }

    // An addition to any active own list is news when it isn't in that list's
    // known membership. If a photo is newly in both lists, Never published wins.
    let new_ids = active_lists(view, NEW);
    let never_ids = active_lists(view, NEVER);
    let edited_ids = active_lists(view, EDITED);

    let mut fresh_never = Photos::new();
    for &id in &never_ids {
        fresh_never.extend(members(id) - known_in(id));
    }
    fresh_never.retain(|p| view.uuids.contains_key(p));

    let mut fresh_new = Photos::new();
    for &id in &new_ids {
        fresh_new.extend(members(id) - known_in(id));
    }
    fresh_new.retain(|p| view.uuids.contains_key(p));

    let released = &fresh_new - &fresh_never;
    now.release = &known.held & &released;
    now.hold = &fresh_never - &known.held;

    let published: Photos = view
        .galleries
        .iter()
        .flat_map(|g| g.images.keys().copied())
        .collect();
    let mut fresh_edited = Photos::new();
    let mut all_edited_members = Photos::new();
    let mut all_edited_known = Photos::new();
    for &id in &edited_ids {
        let m = members(id);
        let k = known_in(id);
        fresh_edited.extend(m - k);
        all_edited_members.extend(m);
        all_edited_known.extend(k);
    }
    for photo in fresh_edited {
        if published.contains(&photo) && !known.marked.contains(&photo) {
            now.marked.insert(photo);
        }
    }
    let taken_back = &all_edited_known - &all_edited_members;
    now.unmarked = &taken_back & &known.marked;

    for &id in edited_ids.iter().chain(&new_ids).chain(&never_ids) {
        if let Some(photos) = view.members.get(&id).filter(|m| !m.is_empty()) {
            now.list_known.insert(id, photos.clone());
        }
    }
    // Keep list_known for absent active Needs publishing and Needs republishing
    // lists so Undo bringing one back doesn't falsely release or mark photos.
    // Absent Never published lists are dropped so bringing one back re-holds.
    for (&id, info) in &known.lists {
        if info.active
            && info.name != NEVER
            && !view.collections.contains_key(&id)
            && let Some(photos) = known.list_known.get(&id).filter(|m| !m.is_empty())
        {
            now.list_known.insert(id, photos.clone());
        }
    }
    now
}
