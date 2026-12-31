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
    for (collection, path) in places(view, &BTreeSet::new()) {
        let members = view.members.get(&collection);
        let shares = |photo| members.is_some_and(|m| m.contains(photo));
        let gallery = view.galleries.iter().find(|g| {
            let same = g.path.as_deref().is_some_and(|p| trimmed(p) == path);
            let sure = view.remembered.legacy || g.images.keys().any(shares);
            same && sure && !ambiguous.contains(&path)
        });
        let album = gallery.map(|g| g.album.clone());
        let photos = unpublished(view, collection, album.as_ref())
            .into_iter()
            .filter(|p| view.uuids.contains_key(p));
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
    let mut now = Observed::default();
    observe_links(view, &mut now);

    let lists = ActiveLists::from_view(view);
    let fresh_never = fresh_with_uuid(view, &lists.never);
    let sort = view.remembered.old_holds && view.remembered.known;

    if view.remembered.restored {
        observe_restored(view, &lists, &fresh_never, sort, &mut now);
        return now;
    }

    observe_holds_and_gaps(view, &lists, &fresh_never, sort, &mut now);
    observe_marks(view, &lists.edited, &mut now);
    record_list_known(view, &lists, &mut now);
    now
}

struct ActiveLists {
    edited: Vec<i64>,
    new: Vec<i64>,
    own_never: Vec<i64>,
    never: Vec<i64>,
}

impl ActiveLists {
    fn from_view(view: &CatalogView) -> Self {
        let own_never = active_lists(view, NEVER);
        let mut never = own_never.clone();
        // One the person made again counts before a refresh takes it over, and
        // everything in it is news until then.
        never.extend(remade_never(view));
        Self {
            edited: active_lists(view, EDITED),
            new: active_lists(view, NEW),
            own_never,
            never,
        }
    }
}

/// An addition to any active own list is news when it isn't in that list's
/// known membership (confirmed or not).
fn fresh_additions(view: &CatalogView, ids: &[i64]) -> Photos {
    let mut fresh = Photos::new();
    for &id in ids {
        let Some(members) = view.members.get(&id) else {
            continue;
        };
        let known = view.remembered.list_known.get(&id);
        fresh.extend(
            members
                .iter()
                .copied()
                .filter(|p| !known.is_some_and(|m| m.contains_key(p))),
        );
    }
    fresh
}

fn fresh_with_uuid(view: &CatalogView, ids: &[i64]) -> Photos {
    let mut fresh = fresh_additions(view, ids);
    fresh.retain(|p| view.uuids.contains_key(p));
    fresh
}

fn observe_links(view: &CatalogView, now: &mut Observed) {
    let known = &view.remembered;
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
}

fn observe_restored(
    view: &CatalogView,
    lists: &ActiveLists,
    fresh_never: &Photos,
    sort: bool,
    now: &mut Observed,
) {
    let known = &view.remembered;
    now.restored = true;
    now.unignore = gaps_over(view, &Photos::new());
    for (&id, info) in &known.lists {
        if info.active && !view.collections.contains_key(&id) {
            now.retire_lists.insert(id);
        }
    }
    for (collection, _) in places(view, &BTreeSet::new()) {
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
    let never_photos = lists
        .never
        .iter()
        .filter_map(|id| view.members.get(id))
        .flatten()
        .copied()
        .filter(|p| view.uuids.contains_key(p) && !known.held.contains(p));
    now.hold.extend(never_photos);
    snapshot_own_lists(view, lists, now);
    if sort {
        sort_old_holds(view, fresh_never, now);
    }
}

fn observe_holds_and_gaps(
    view: &CatalogView,
    lists: &ActiveLists,
    fresh_never: &Photos,
    sort: bool,
    now: &mut Observed,
) {
    let known = &view.remembered;
    let fresh_new = fresh_with_uuid(view, &lists.new);
    // Never published wins over Needs publishing.
    let released = &fresh_new - fresh_never;
    now.release = &known.held & &released;
    now.hold = fresh_never - &known.held;
    if sort {
        sort_old_holds(view, fresh_never, now);
    }
    now.unignore = gaps_over(view, &released);
}

fn observe_marks(view: &CatalogView, edited_ids: &[i64], now: &mut Observed) {
    let known = &view.remembered;
    let published: Photos = view
        .galleries
        .iter()
        .flat_map(|g| g.images.keys().copied())
        .collect();
    for photo in fresh_additions(view, edited_ids) {
        if published.contains(&photo) && !known.marked.contains(&photo) {
            now.marked.insert(photo);
        }
    }
    let mut all_members = Photos::new();
    let mut all_confirmed = Photos::new();
    for &id in edited_ids {
        if let Some(m) = view.members.get(&id) {
            all_members.extend(m);
        }
        if let Some(m) = known.list_known.get(&id) {
            all_confirmed.extend(m.iter().filter(|&(_, &c)| c).map(|(&p, _)| p));
        }
    }
    let taken_back = &all_confirmed - &all_members;
    now.unmarked = &taken_back & &known.marked;
}

fn snapshot_own_lists(view: &CatalogView, lists: &ActiveLists, now: &mut Observed) {
    for &id in lists
        .edited
        .iter()
        .chain(&lists.new)
        .chain(&lists.own_never)
    {
        if let Some(photos) = view.members.get(&id).filter(|m| !m.is_empty()) {
            now.list_known
                .insert(id, photos.iter().map(|&p| (p, true)).collect());
        }
    }
}

fn record_list_known(view: &CatalogView, lists: &ActiveLists, now: &mut Observed) {
    snapshot_own_lists(view, lists, now);
    let known = &view.remembered;
    for (&id, info) in &known.lists {
        if info.active
            && info.name != NEVER
            && !view.collections.contains_key(&id)
            && let Some(photos) = known.list_known.get(&id).filter(|m| !m.is_empty())
        {
            now.list_known.insert(id, photos.clone());
        }
    }
}
