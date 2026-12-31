//! Pure state transitions for seeding a catalog and observing changes since the
//! last look.
use super::identity::{active_lists, link_is_itself, list_is_itself, places, remade_never};
use super::{EDITED, KnownMap, NEVER, NEW, Photos, ambiguous, trimmed, unpublished};
use contract::{CatalogView, Gaps, Observed, OwnList, Remembered};
use std::collections::{BTreeMap, BTreeSet};

/// What to remember of a catalog seen for the first time (or another catalog):
/// links (requiring a shared photo or legacy v4), unpublished photos to hold or,
/// where a gallery is linked, the gaps to leave,
/// and any kept active own lists with their present membership as known.
type Seeded = (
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
