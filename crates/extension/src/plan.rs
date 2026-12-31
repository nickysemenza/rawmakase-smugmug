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
        if let Some(aside) = known.aside.get(&collection) {
            work.aside.extend(&photos & aside);
            photos.retain(|p| !aside.contains(p));
        }
        if link.is_none() && names.contains(path) {
            work.unlinked.insert(collection);
        } else if !photos.is_empty() {
            work.publish.insert(collection, photos);
        }
    }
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

/// The plugin's own list that it once named `name`.
pub(crate) fn own_list(view: &CatalogView, name: &str) -> Option<i64> {
    let list = view.remembered.lists.get(name).copied()?;
    let there = view.collections.get(&list);
    there.filter(|c| c.kind == "collection").map(|_| list)
}

fn is_root(c: &CollectionEntry) -> bool {
    c.kind == "set" && c.parent.is_none() && c.name == ROOT
}

fn places(view: &CatalogView) -> BTreeMap<i64, Vec<String>> {
    let mut places = BTreeMap::new();
    for (id, collection) in &view.collections {
        let own = view.remembered.lists.values().any(|list| list == id);
        if collection.kind != "collection" || own {
            continue;
        }
        let mut path = vec![collection.name.clone()];
        let mut parent = collection.parent;
        // A path is never longer than all there is, unless it goes in circles.
        while let Some(set) = parent.and_then(|id| view.collections.get(&id)) {
            if is_root(set) {
                path.reverse();
                // Not known as one of the lists, but it can't be a gallery's
                // either, unless it was linked before it got the name.
                let reserved = path.len() == 1 && OWN.contains(&path[0].as_str());
                if !reserved || view.remembered.links.contains_key(id) {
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
/// refresh finished with. A list is still the plugin's if its id and its name
/// both fit.
pub(crate) fn forget(view: &mut CatalogView) {
    let mut lists = std::mem::take(&mut view.remembered.lists);
    lists.retain(|name, id| {
        view.collections.get(id).is_some_and(|c| {
            let parent = c.parent.and_then(|p| view.collections.get(&p));
            c.kind == "collection" && c.name == *name && parent.is_some_and(is_root)
        })
    });
    view.remembered = Remembered {
        lists,
        legacy: view.remembered.legacy,
        revision: view.remembered.revision,
        ..Default::default()
    };
}

/// What to remember of a catalog seen for the first time: which collections
/// stand for the galleries of the same name, every photo in them that isn't
/// published, and the present membership of any kept own lists (never as news).
/// Those have been there without being published, so a first sync must not send
/// them. A name alone doesn't link a collection: it has to have a photo that is
/// in the gallery, or come from a build that went by the names.
pub(crate) fn seed(
    view: &CatalogView,
) -> (
    BTreeMap<i64, String>,
    BTreeMap<i64, Photos>,
    BTreeMap<i64, Photos>,
) {
    let ambiguous = ambiguous(view);
    let (mut links, mut aside) = (BTreeMap::new(), BTreeMap::new());
    for (collection, path) in places(view) {
        let members = view.members.get(&collection);
        let shares = |photo| members.is_some_and(|m| m.contains(photo));
        let gallery = view.galleries.iter().find(|g| {
            let same = g.path.as_deref().is_some_and(|p| trimmed(p) == path);
            let sure = view.remembered.legacy || g.images.keys().any(shares);
            same && sure && !ambiguous.contains(&path)
        });
        let album = gallery.map(|g| g.album.clone());
        // If it isn't known which gallery this is, all its photos are set aside.
        let photos = unpublished(view, collection, album.as_ref());
        if !photos.is_empty() {
            aside.insert(collection, photos);
        }
        links.extend(album.map(|album| (collection, album)));
    }
    let mut list_known = BTreeMap::new();
    for &list in view.remembered.lists.values() {
        if let Some(photos) = view.members.get(&list).filter(|m| !m.is_empty()) {
            list_known.insert(list, photos.clone());
        }
    }
    (links, aside, list_known)
}

/// Whether this is another catalog than the remembered one, although its path
/// and counts fit: one restored from a backup hands out the same ids again, for
/// other collections. Then a linked one has another name and none of its
/// gallery's photos.
pub(crate) fn is_other(view: &CatalogView) -> bool {
    let known = &view.remembered;
    known.links.iter().any(|(id, album)| {
        let Some(collection) = view.collections.get(id) else {
            return false;
        };
        let gallery = view.galleries.iter().find(|g| g.album == *album);
        gallery.is_some_and(|g| {
            let name = g.path.as_ref().and_then(|path| path.last());
            let renamed = name.is_some_and(|name| name.trim() != collection.name.trim());
            let members = view.members.get(id);
            let has = |photo| members.is_some_and(|m| m.contains(photo));
            renamed && !g.images.is_empty() && !g.images.keys().any(has)
        })
    })
}

/// Applies `now` to the remembered state in memory, matching `Ledger::observe`.
pub(crate) fn apply_observed(known: &mut Remembered, now: Observed) {
    known.links.retain(|id, _| !now.gone.contains(id));
    known.aside.retain(|id, _| !now.gone.contains(id));
    for (id, photos) in &now.released {
        if let Some(aside) = known.aside.get_mut(id) {
            aside.retain(|p| !photos.contains(p));
        }
    }
    known.aside.retain(|_, photos| !photos.is_empty());
    for (id, photos) in now.aside {
        known.aside.entry(id).or_default().extend(photos);
    }
    known.links.extend(now.links);
    known.marked.extend(now.marked);
    known.marked.retain(|p| !now.unmarked.contains(p));
    known.list_known = now.list_known;
}

/// The catalog with what the person changed since the last refresh, as the next
/// one will record it.
pub(crate) fn current(mut view: CatalogView) -> CatalogView {
    let now = observe(&view);
    apply_observed(&mut view.remembered, now);
    view
}

/// What the person changed since the last refresh.
pub(crate) fn observe(view: &CatalogView) -> Observed {
    let known = &view.remembered;
    let none = Photos::new();
    let members = |id: Option<i64>| id.and_then(|id| view.members.get(&id)).unwrap_or(&none);
    let known_in = |id: Option<i64>| id.and_then(|id| known.list_known.get(&id)).unwrap_or(&none);
    let mut now = Observed::default();

    let remembered = known.links.keys().chain(known.aside.keys());
    for id in remembered {
        if !view.collections.contains_key(id) {
            now.gone.insert(*id);
        }
    }

    // An addition to an own list is news exactly when it isn't in that list's
    // known membership. If a photo is newly in both lists, Never published wins.
    let (new, never, edited) = (
        own_list(view, NEW),
        own_list(view, NEVER),
        own_list(view, EDITED),
    );
    let fresh_never = members(never) - known_in(never);
    let fresh_new = members(new) - known_in(new);
    let released = &fresh_new - &fresh_never;

    for (&collection, aside) in &known.aside {
        let drop_aside = aside & &released;
        if !drop_aside.is_empty() && !now.gone.contains(&collection) {
            now.released.insert(collection, drop_aside);
        }
    }
    let places = places(view);
    let mut taken_in = Photos::new();
    for &collection in places.keys() {
        let photos = unpublished(view, collection, known.links.get(&collection));
        let aside = &photos & &fresh_never;
        if !aside.is_empty() {
            taken_in.extend(&aside);
            now.aside.insert(collection, aside);
        }
    }

    let published: Photos = view
        .galleries
        .iter()
        .flat_map(|g| g.images.keys().copied())
        .collect();
    let fresh_edited = members(edited) - known_in(edited);
    for photo in fresh_edited {
        if published.contains(&photo) {
            now.marked.insert(photo);
        }
    }
    let taken_back = known_in(edited) - members(edited);
    now.unmarked = &taken_back & &known.marked;

    for id in [edited, new, never].into_iter().flatten() {
        if let Some(photos) = view.members.get(&id).filter(|m| !m.is_empty()) {
            now.list_known.insert(id, photos.clone());
        }
    }
    // One set aside before it is in any gallery's collection stays news, so it
    // holds for the gallery it joins later.
    if let Some(photos) = never.and_then(|id| now.list_known.get_mut(&id)) {
        photos.retain(|p| !fresh_never.contains(p) || taken_in.contains(p));
    }
    // Undo can bring back a deleted list as it was.
    for id in known.lists.values() {
        if let Some(photos) = known.list_known.get(id)
            && !view.collections.contains_key(id)
        {
            now.list_known.insert(*id, photos.clone());
        }
    }
    now
}
