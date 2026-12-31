//! What a refresh lists and a sync sends, worked out from one reading of the
//! catalog and what the record remembers of it. Nothing here changes anything.
use crate::galleries::show;
use contract::{CatalogView, CollectionEntry, Gaps, Observed, OwnList, Remembered};
use std::collections::{BTreeMap, BTreeSet};

/// The set the galleries' collections are in.
pub(crate) const ROOT: &str = "SmugMug";
/// The plugin's own lists, directly in it.
pub(crate) const EDITED: &str = "Needs republishing";
pub(crate) const NEW: &str = "Needs publishing";
pub(crate) const NEVER: &str = "Never published";

pub(crate) const OWN: [&str; 3] = [EDITED, NEW, NEVER];

type Photos = BTreeSet<i64>;
type KnownMap = BTreeMap<i64, BTreeMap<i64, bool>>;

/// An active own list whose id exists, but not as a collection with its
/// remembered name directly in the SmugMug set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListDoubt {
    pub(crate) collection: i64,
    pub(crate) role: String,
    pub(crate) seen: String,
    pub(crate) current_name: String,
    pub(crate) current_parent: Option<i64>,
    pub(crate) current_kind: String,
    pub(crate) in_root: bool,
}

/// A linked collection whose id exists, but was renamed without keeping at
/// least half of its gallery's published photos in the catalog (or is no
/// longer a collection).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinkDoubt {
    pub(crate) collection: i64,
    pub(crate) album: String,
    pub(crate) photos: Photos,
    pub(crate) gallery: String,
    pub(crate) seen: String,
    pub(crate) current_name: String,
    pub(crate) current_parent: Option<i64>,
    pub(crate) current_kind: String,
}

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

/// Whether an active remembered own list is still itself.
pub(crate) fn list_is_itself(view: &CatalogView, id: i64, list: &OwnList) -> bool {
    view.collections.get(&id).is_some_and(|c| {
        c.kind == "collection"
            && c.name == list.seen
            && c.parent
                .and_then(|p| view.collections.get(&p))
                .is_some_and(is_root)
    })
}

/// Whether a remembered link is still itself (when its collection exists).
pub(crate) fn link_is_itself(view: &CatalogView, id: i64, album: &str) -> bool {
    let Some(c) = view.collections.get(&id) else {
        return false;
    };
    if c.kind != "collection" {
        return false;
    }
    if view.remembered.link_names.get(&id).map(String::as_str) == Some(c.name.as_str()) {
        return true;
    }
    let Some(gallery) = view.galleries.iter().find(|g| g.album == album) else {
        return false;
    };
    let total = gallery.images.len();
    if total == 0 {
        return false;
    }
    let members = view.members.get(&id);
    let present = gallery
        .images
        .keys()
        .filter(|p| members.is_some_and(|m| m.contains(p)))
        .count();
    present * 2 >= total
}

/// Active own lists that currently exist in the catalog but are in doubt.
pub(crate) fn list_doubts(view: &CatalogView) -> Vec<ListDoubt> {
    let mut out = Vec::new();
    for (&id, list) in &view.remembered.lists {
        if !list.active {
            continue;
        }
        let Some(c) = view.collections.get(&id) else {
            continue;
        };
        if list_is_itself(view, id, list) {
            continue;
        }
        let in_root = c.kind == "collection"
            && c.parent
                .and_then(|p| view.collections.get(&p))
                .is_some_and(is_root);
        out.push(ListDoubt {
            collection: id,
            role: list.name.clone(),
            seen: list.seen.clone(),
            current_name: c.name.clone(),
            current_parent: c.parent,
            current_kind: c.kind.clone(),
            in_root,
        });
    }
    out
}

/// Linked collections that currently exist in the catalog but are in doubt.
pub(crate) fn link_doubts(view: &CatalogView) -> Vec<LinkDoubt> {
    let mut out = Vec::new();
    for (&id, album) in &view.remembered.links {
        let Some(c) = view.collections.get(&id) else {
            continue;
        };
        if link_is_itself(view, id, album) {
            continue;
        }
        let seen = view
            .remembered
            .link_names
            .get(&id)
            .cloned()
            .unwrap_or_default();
        let gallery = view
            .galleries
            .iter()
            .find(|g| g.album == *album)
            .and_then(|g| g.path.as_deref())
            .map(show)
            .filter(|s| !s.is_empty())
            .or_else(|| (!seen.is_empty()).then(|| seen.clone()))
            .unwrap_or_else(|| "the gallery".into());
        out.push(LinkDoubt {
            collection: id,
            album: album.clone(),
            photos: view.members.get(&id).cloned().unwrap_or_default(),
            gallery,
            seen,
            current_name: c.name.clone(),
            current_parent: c.parent,
            current_kind: c.kind.clone(),
        });
    }
    out
}

/// Short description of why a list is in doubt.
pub(crate) fn list_doubt_text(d: &ListDoubt) -> String {
    if d.in_root {
        format!("{} is now called {}.", d.seen, d.current_name)
    } else if d.current_kind == "collection" && d.current_name == d.seen {
        format!("{} was moved out of the SmugMug set.", d.seen)
    } else if d.current_kind == "collection" {
        format!(
            "{} is now called {} outside the SmugMug set.",
            d.seen, d.current_name
        )
    } else {
        format!("{} is no longer a collection.", d.seen)
    }
}

/// Plain message explaining why Refresh or Sync stopped for list doubts.
pub(crate) fn list_doubt_message(doubts: &[ListDoubt]) -> String {
    let Some(first) = doubts.first() else {
        return String::new();
    };
    let action = if first.in_root {
        "Rename it back"
    } else if first.current_kind == "collection" && first.current_name == first.seen {
        "Move it back"
    } else if first.current_kind == "collection" {
        "Move and rename it back"
    } else {
        "Put it back"
    };
    let head = format!(
        "{} {action}, or choose what it is in Preferences > Extensions > SmugMug.",
        list_doubt_text(first)
    );
    if doubts.len() > 1 {
        format!("{head} ({} more lists to confirm.)", doubts.len() - 1)
    } else {
        head
    }
}

pub(crate) fn work(view: &CatalogView) -> Work {
    let doubted = link_doubts(view);
    let doubted_cols: BTreeSet<i64> = doubted.iter().map(|d| d.collection).collect();
    let doubted_albums: BTreeSet<&str> = doubted.iter().map(|d| d.album.as_str()).collect();
    let places = places(view, &doubted_cols);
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
fn unpublished(view: &CatalogView, collection: i64, album: Option<&String>) -> Photos {
    let mut photos = view.members.get(&collection).cloned().unwrap_or_default();
    for gallery in view.galleries.iter().filter(|g| Some(&g.album) == album) {
        photos.retain(|p| !gallery.images.contains_key(p));
    }
    photos
}

/// Every existing active collection id for the plugin's `name` list that is itself.
pub(crate) fn active_lists(view: &CatalogView, name: &str) -> Vec<i64> {
    view.remembered
        .lists
        .iter()
        .filter(|(id, list)| list.active && list.name == name && list_is_itself(view, **id, list))
        .map(|(&id, _)| id)
        .collect()
}

/// The plugin's own list for role `name`, chosen as current.
/// Prefers one still named `name`, then the newest id.
pub(crate) fn own_list(view: &CatalogView, name: &str) -> Option<i64> {
    let mut lists = active_lists(view, name);
    if lists.is_empty() {
        return None;
    }
    lists
        .iter()
        .copied()
        .filter(|id| view.collections.get(id).is_some_and(|c| c.name == name))
        .max()
        .or_else(|| lists.pop())
}

/// The Never published list the person made again after deleting the plugin's.
/// Nothing else can be meant by that name there.
pub(crate) fn remade_never(view: &CatalogView) -> Option<i64> {
    let known = &view.remembered;
    if !known.known || !active_lists(view, NEVER).is_empty() {
        return None;
    }
    let taken = |id| known.lists.contains_key(id) || known.links.contains_key(id);
    let remade = view.collections.iter().find(|(id, c)| {
        let parent = c.parent.and_then(|p| view.collections.get(&p));
        let there = c.name == NEVER && parent.is_some_and(is_root);
        c.kind == "collection" && there && !taken(id)
    });
    remade.map(|(&id, _)| id)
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

/// Collections that came back after their gallery got another one.
pub(crate) fn replaced(view: &CatalogView) -> Vec<Vec<String>> {
    let known = &view.remembered;
    let former = known
        .former
        .keys()
        .filter(|id| !known.lists.contains_key(id));
    former.filter_map(|&id| collection_path(view, id)).collect()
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

fn places(view: &CatalogView, doubted_cols: &BTreeSet<i64>) -> BTreeMap<i64, Vec<String>> {
    let mut places = BTreeMap::new();
    let known = &view.remembered;
    for &id in view.collections.keys() {
        let not_its =
            known.lists.contains_key(&id) || (known.former.contains_key(&id) && !known.restored);
        if not_its || doubted_cols.contains(&id) {
            continue;
        }
        let Some(path) = collection_path(view, id) else {
            continue;
        };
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

/// What to remember of a catalog seen for the first time (or another catalog):
/// links (requiring a shared photo or legacy v4), unpublished photos to hold or,
/// where a gallery is linked, the gaps to leave,
/// and any kept active own lists with their present membership as known.
pub(crate) type Seeded = (
    BTreeMap<i64, String>,
    BTreeMap<i64, String>,
    Photos,
    Gaps,
    BTreeMap<i64, OwnList>,
    KnownMap,
);

pub(crate) fn seed(view: &CatalogView) -> Seeded {
    let mut lists = view.remembered.lists.clone();
    for (&id, list) in &mut lists {
        list.active = list.active && list_is_itself(view, id, list);
    }
    let ambiguous = ambiguous(view);
    let (mut links, mut link_names) = (BTreeMap::new(), BTreeMap::new());
    let (mut held, mut gaps) = (Photos::new(), Gaps::new());
    let no_doubts = BTreeSet::new();
    for (collection, path) in places(view, &no_doubts) {
        let members = view.members.get(&collection);
        let shares = |photo| members.is_some_and(|m| m.contains(photo));
        let gallery = view.galleries.iter().find(|g| {
            let same = g.path.as_deref().is_some_and(|p| trimmed(p) == path);
            let sure = view.remembered.legacy || g.images.keys().any(shares);
            same && sure && !ambiguous.contains(&path)
        });
        let album = gallery.map(|g| g.album.clone());
        let photos = unpublished(view, collection, album.as_ref());
        let photos = photos.into_iter().filter(|p| view.uuids.contains_key(p));
        match &album {
            Some(album) => photos.for_each(|p| add_gap(&mut gaps, p, album)),
            None => held.extend(photos),
        }
        if let Some(album) = album {
            links.insert(collection, album);
            if let Some(c) = view.collections.get(&collection) {
                link_names.insert(collection, c.name.clone());
            }
        }
    }
    let mut list_known = KnownMap::new();
    for (&list, info) in &lists {
        if info.active
            && let Some(photos) = view.members.get(&list).filter(|m| !m.is_empty())
        {
            list_known.insert(list, photos.iter().map(|&p| (p, true)).collect());
        }
    }
    (links, link_names, held, gaps, lists, list_known)
}

fn add_gap(gaps: &mut Gaps, photo: i64, album: &str) {
    gaps.entry(photo).or_default().insert(album.to_owned());
}

/// Tells the photos version 5 set aside by itself from the person's own, once:
/// those a gallery lacks although they are in its collection become old gaps.
/// Any other stays held, as does one the person just put in Never published
/// (`fresh`), so that nothing is sent on a guess.
fn sort_old_holds(view: &CatalogView, fresh: &Photos, now: &mut Observed) {
    let known = &view.remembered;
    now.sorted = true;
    let old = &(&known.held - &now.release) - fresh;
    let mut gaps = Gaps::new();
    let mut seen = BTreeSet::new();
    for (collection, _) in places(view, &BTreeSet::new()) {
        let link = known.links.get(&collection);
        let Some(album) = link.filter(|a| link_is_itself(view, collection, a)) else {
            continue;
        };
        seen.insert(album);
        for photo in &unpublished(view, collection, Some(album)) & &old {
            add_gap(&mut gaps, photo, album);
        }
    }
    // A collection that is elsewhere for now may have them too. If it comes back
    // without one, that gap is over.
    let former = known.former.values().map(|(album, _)| album);
    let elsewhere = known.links.values().chain(former);
    let elsewhere: BTreeSet<&String> = elsewhere.filter(|a| !seen.contains(a)).collect();
    for (photo, mut albums) in gaps {
        albums.extend(elsewhere.iter().map(|a| (*a).clone()));
        now.ignore.entry(photo).or_default().extend(albums);
        now.release.insert(photo);
    }
}

/// The gaps that are over: the person asked for the photo, or took it out of
/// the collection, so that putting it back is news.
fn gaps_over(view: &CatalogView, asked: &Photos) -> Gaps {
    let known = &view.remembered;
    let mut lacking: BTreeMap<&String, Photos> = BTreeMap::new();
    for (&id, album) in &known.links {
        if link_is_itself(view, id, album) {
            lacking.insert(album, unpublished(view, id, Some(album)));
        }
    }
    let mut over = Gaps::new();
    for (&photo, albums) in &known.gaps {
        for album in albums {
            let left = lacking.get(album).is_some_and(|l| !l.contains(&photo));
            if left || asked.contains(&photo) {
                add_gap(&mut over, photo, album);
            }
        }
    }
    over
}

/// Applies `now` to the remembered state in memory, matching `Ledger::observe`.
pub(crate) fn apply_observed(known: &mut Remembered, now: Observed) {
    for id in now.gone {
        if let Some(album) = known.links.remove(&id) {
            let name = known.link_names.remove(&id).unwrap_or_default();
            known.former.insert(id, (album, name));
        }
    }
    known.former.retain(|id, _| !now.links.contains_key(id));
    known.held.retain(|p| !now.release.contains(p));
    known.held.extend(now.hold);
    for (photo, albums) in &now.unignore {
        if let Some(gaps) = known.gaps.get_mut(photo) {
            gaps.retain(|album| !albums.contains(album));
        }
    }
    for (photo, albums) in now.ignore {
        known.gaps.entry(photo).or_default().extend(albums);
    }
    known.gaps.retain(|_, albums| !albums.is_empty());
    known.links.extend(now.links);
    known.link_names.extend(now.link_names);
    known.marked.extend(now.marked);
    known.marked.retain(|p| !now.unmarked.contains(p));
    for id in now.retire_lists {
        if let Some(list) = known.lists.get_mut(&id) {
            list.active = false;
        }
    }
    known.list_known = now.list_known;
    known.moved = false;
    known.old_holds &= !now.sorted;
    if now.restored {
        known.former.clear();
        known.restored = false;
        known.ready = false;
    }
}

/// Whether recording `now` would change anything in `known`.
pub(crate) fn has_changes(known: &Remembered, now: &Observed) -> bool {
    known.moved
        || now.restored
        || now.sorted
        || !now.gone.is_empty()
        || !now.links.is_empty()
        || !now.link_names.is_empty()
        || !now.hold.is_empty()
        || !now.release.is_empty()
        || !now.ignore.is_empty()
        || !now.unignore.is_empty()
        || !now.marked.is_empty()
        || !now.unmarked.is_empty()
        || !now.retire_lists.is_empty()
        || now.list_known != known.list_known
}

/// What the person changed since the last look (or, when `remembered.restored`,
/// holds all unpublished photos and everything in Never published and takes the
/// other two lists' current photos as known).
pub(crate) fn observe(view: &CatalogView) -> Observed {
    let known = &view.remembered;
    let none = Photos::new();
    let members = |id: i64| view.members.get(&id).unwrap_or(&none);
    let mut now = Observed::default();

    for (&id, album) in &known.links {
        if !view.collections.contains_key(&id) {
            now.gone.insert(id);
        } else if link_is_itself(view, id, album) {
            let name = &view.collections[&id].name;
            if known.link_names.get(&id).map(String::as_str) != Some(name.as_str()) {
                now.link_names.insert(id, name.clone());
            }
        }
    }
    // Undo brought it back: it stands for its gallery again, if none does now.
    // It doesn't reach back past a restored catalog.
    for (&id, (album, name)) in &known.former {
        let kept = |(other, linked): (&i64, &String)| linked == album && !now.gone.contains(other);
        let taken = known.links.iter().any(kept) || now.links.values().any(|a| a == album);
        let list = known.lists.contains_key(&id);
        if view.collections.contains_key(&id) && !taken && !list && !known.restored {
            now.links.insert(id, album.clone());
            now.link_names.insert(id, name.clone());
        }
    }

    let new_ids = active_lists(view, NEW);
    let mut never_ids = active_lists(view, NEVER);
    let edited_ids = active_lists(view, EDITED);

    // One the person made again counts before a refresh takes it over, and
    // everything in it is news until then.
    let remade = remade_never(view);
    let own_never = never_ids.clone();
    never_ids.extend(remade);

    let known_all = |id: i64| -> Photos {
        known
            .list_known
            .get(&id)
            .map(|m| m.keys().copied().collect())
            .unwrap_or_default()
    };

    // An addition to any active own list is news when it isn't in that list's
    // known membership (confirmed or not). Never published wins over Needs publishing.
    let mut fresh_never = Photos::new();
    for &id in &never_ids {
        fresh_never.extend(members(id) - &known_all(id));
    }
    fresh_never.retain(|p| view.uuids.contains_key(p));

    let sort = known.old_holds && known.known;
    if known.restored {
        now.restored = true;
        now.unignore = gaps_over(view, &none);
        for (&id, info) in &known.lists {
            if info.active && !view.collections.contains_key(&id) {
                now.retire_lists.insert(id);
            }
        }
        let no_doubts = BTreeSet::new();
        for (collection, _) in places(view, &no_doubts) {
            let album = known
                .links
                .get(&collection)
                .filter(|a| link_is_itself(view, collection, a));
            for p in unpublished(view, collection, album) {
                if !view.uuids.contains_key(&p) || known.held.contains(&p) {
                    continue;
                }
                match album {
                    Some(album) => add_gap(&mut now.ignore, p, album),
                    None => {
                        now.hold.insert(p);
                    }
                }
            }
        }
        for &id in &never_ids {
            for &p in members(id) {
                if view.uuids.contains_key(&p) && !known.held.contains(&p) {
                    now.hold.insert(p);
                }
            }
        }
        for &id in edited_ids.iter().chain(&new_ids).chain(&own_never) {
            if let Some(photos) = view.members.get(&id).filter(|m| !m.is_empty()) {
                now.list_known
                    .insert(id, photos.iter().map(|&p| (p, true)).collect());
            }
        }
        if sort {
            sort_old_holds(view, &fresh_never, &mut now);
        }
        return now;
    }

    let known_confirmed = |id: i64| -> Photos {
        known
            .list_known
            .get(&id)
            .map(|m| m.iter().filter(|&(_, &c)| c).map(|(&p, _)| p).collect())
            .unwrap_or_default()
    };

    let mut fresh_new = Photos::new();
    for &id in &new_ids {
        fresh_new.extend(members(id) - &known_all(id));
    }
    fresh_new.retain(|p| view.uuids.contains_key(p));

    let released = &fresh_new - &fresh_never;
    now.release = &known.held & &released;
    now.hold = &fresh_never - &known.held;
    if sort {
        sort_old_holds(view, &fresh_never, &mut now);
    }
    now.unignore = gaps_over(view, &released);

    let published: Photos = view
        .galleries
        .iter()
        .flat_map(|g| g.images.keys().copied())
        .collect();
    let mut fresh_edited = Photos::new();
    let mut all_edited_members = Photos::new();
    let mut all_edited_confirmed = Photos::new();
    for &id in &edited_ids {
        let m = members(id);
        fresh_edited.extend(m - &known_all(id));
        all_edited_members.extend(m);
        all_edited_confirmed.extend(known_confirmed(id));
    }
    for photo in fresh_edited {
        if published.contains(&photo) && !known.marked.contains(&photo) {
            now.marked.insert(photo);
        }
    }
    let taken_back = &all_edited_confirmed - &all_edited_members;
    now.unmarked = &taken_back & &known.marked;

    for &id in edited_ids.iter().chain(&new_ids).chain(&own_never) {
        if let Some(photos) = view.members.get(&id).filter(|m| !m.is_empty()) {
            now.list_known
                .insert(id, photos.iter().map(|&p| (p, true)).collect());
        }
    }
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
