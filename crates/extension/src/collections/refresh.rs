//! Refreshing the catalog's SmugMug collection set and observing user changes.
use super::app::{App, BETWEEN_LOOKS, OTHER_CATALOG, Tree, place};
use super::summary::{Refreshed, names, summary};
use crate::delivery::unix_time;
use crate::galleries::show;
use crate::plan;
use contract::{
    CatalogBusy, CatalogView, CollectionEntry, Ledger, LedgerError, Placed, Remembered,
    StaleCatalog, StaleRevision,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// How many times a caller rereads and retries after a concurrent revision or
/// catalog change.
pub(crate) const MAX_STALE_RETRIES: usize = 8;
const STALE_BACKOFF: Duration = Duration::from_millis(10);

/// Reads the catalog once no refresh is changing its collections, or gives up
/// after `patience`. `None` if a refresh has to finish first.
pub(crate) fn settled(
    ledger: &dyn Ledger,
    path: &Path,
    patience: Duration,
    stop: &AtomicBool,
) -> Result<Option<CatalogView>, LedgerError> {
    let since = Instant::now();
    loop {
        let view = ledger.view(path)?;
        if view.remembered.ready {
            return Ok(Some(view));
        }
        let over = since.elapsed() >= patience || stop.load(Ordering::Relaxed);
        if !view.remembered.known || view.remembered.restored || over {
            return Ok(None);
        }
        std::thread::sleep(BETWEEN_LOOKS / 5);
    }
}

pub(crate) fn is_retryable(err: &LedgerError) -> bool {
    err.is::<StaleRevision>() || err.is::<StaleCatalog>() || err.is::<CatalogBusy>()
}

pub(crate) fn stale_backoff(attempt: usize) {
    std::thread::sleep(STALE_BACKOFF * (attempt as u32 + 1));
}

pub(crate) enum ObserveError {
    Stale(String),
    Other(String),
}

impl ObserveError {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::Stale(s) | Self::Other(s) => s,
        }
    }
}

/// Records what the person changed in the collections since the last look,
/// refusing in the same transaction if the remembered revision or catalog moved.
pub(crate) fn observe(
    ledger: &dyn Ledger,
    mut view: CatalogView,
) -> Result<CatalogView, ObserveError> {
    let now = plan::observe(&view);
    let rev = ledger
        .observe(
            &view.id,
            view.remembered.revision,
            Some(&view.fingerprint),
            &now,
        )
        .map_err(|e| {
            if is_retryable(&e) {
                ObserveError::Stale(e.to_string())
            } else {
                ObserveError::Other(e.to_string())
            }
        })?;
    plan::apply_observed(&mut view.remembered, now);
    view.remembered.revision = rev;
    Ok(view)
}

/// Brings the collections up to date. Running it again finishes what an earlier
/// run left undone.
pub(crate) fn refresh(app: &dyn App, ledger: &dyn Ledger) -> Result<Refreshed, String> {
    for attempt in 0..MAX_STALE_RETRIES {
        match refresh_once(app, ledger) {
            Ok(done) => return Ok(done),
            Err(ObserveError::Stale(_)) if attempt + 1 < MAX_STALE_RETRIES => {
                stale_backoff(attempt);
            }
            Err(e) => return Err(e.into_message()),
        }
    }
    Err(OTHER_CATALOG.into())
}

fn ledger_err(e: LedgerError) -> ObserveError {
    if is_retryable(&e) {
        ObserveError::Stale(e.to_string())
    } else {
        ObserveError::Other(e.to_string())
    }
}

fn refresh_once(app: &dyn App, ledger: &dyn Ledger) -> Result<Refreshed, ObserveError> {
    let path = app.catalog().map_err(ObserveError::Other)?;
    let read = || {
        ledger
            .view(&path)
            .map_err(|e| ObserveError::Other(e.to_string()))
    };
    let mut view = read()?;
    Tree::read(app, &path, &view).map_err(ObserveError::Other)?;
    // Stop before changing anything if any active own list is in doubt.
    let list_doubts = plan::list_doubts(&view);
    if !list_doubts.is_empty() {
        return Err(ObserveError::Other(plan::list_doubt_message(&list_doubts)));
    }
    // All of this comes first, so that what this run adds is never taken for
    // something the person did.
    if !view.remembered.known {
        let (links, link_names, new_held, new_gaps, lists, list_known) = plan::seed(&view);
        let rev = ledger
            .seed(
                &view.id,
                view.remembered.revision,
                Some(&view.fingerprint),
                &links,
                &link_names,
                &new_held,
                &new_gaps,
                &lists,
                &list_known,
            )
            .map_err(ledger_err)?;
        let mut held = view.remembered.held;
        held.extend(new_held);
        let mut gaps = view.remembered.gaps;
        for (photo, albums) in new_gaps {
            gaps.entry(photo).or_default().extend(albums);
        }
        view.remembered = Remembered {
            known: false,
            ready: false,
            restored: false,
            moved: false,
            legacy: view.remembered.legacy,
            revision: rev,
            lists,
            links,
            link_names,
            former: view.remembered.former,
            held,
            gaps,
            old_holds: view.remembered.old_holds,
            list_known,
            marked: view.remembered.marked,
        };
    }
    let view = observe(ledger, view)?;
    let mut rev = ledger
        .ready(&view.id, view.remembered.revision, None)
        .map_err(ledger_err)?;
    let mut tree = Tree::read(app, &path, &view).map_err(ObserveError::Other)?;

    let work = plan::work(&view);
    let mut done = summary(&view, &work);
    let root = tree
        .set(plan::ROOT, None)
        .map_err(ObserveError::Other)?
        .ok_or_else(|| ObserveError::Other(taken("collection", plan::ROOT)))?;
    let edited: BTreeSet<i64> = work.albums.keys().copied().collect();
    let new: BTreeSet<i64> = work.publish.values().flatten().copied().collect();
    let mut placed = Placed::default();
    for (name, wanted) in [
        (plan::EDITED, &edited),
        (plan::NEW, &new),
        (plan::NEVER, &work.aside),
    ] {
        // The first refresh made it, so the person deleted it. It comes back
        // once there is something to put in it.
        let there = |c: &CollectionEntry| c.name == name && c.parent == Some(root);
        if name == plan::NEVER
            && wanted.is_empty()
            && view.remembered.known
            && plan::own_list(&view, name).is_none()
            && !view.collections.values().any(there)
        {
            continue;
        }
        let list = own(&mut tree, &view, ledger, &mut rev, name, root)?;
        let none = BTreeSet::new();
        let listed = view.members.get(&list).unwrap_or(&none);
        let stale: Vec<i64> = listed.difference(wanted).copied().collect();
        let missing: Vec<i64> = wanted.difference(listed).copied().collect();
        let confirmed_map = |photos: &BTreeSet<i64>, is_confirmed: &dyn Fn(i64) -> bool| {
            photos
                .iter()
                .map(|&p| (p, is_confirmed(p)))
                .collect::<BTreeMap<i64, bool>>()
        };
        if name == plan::NEVER {
            // Drop removals from list_known BEFORE asking the app so an
            // interrupted removal leaves the photo held if found there again.
            if !stale.is_empty() || !missing.is_empty() {
                let during = confirmed_map(wanted, &|p| listed.contains(&p));
                rev = ledger
                    .placing(&tree.id(&view), rev, list, &during)
                    .map_err(ledger_err)?;
            }
            if let Err(e) = tree.change("remove_from_collection", list, &stale) {
                // What is still there wasn't put back by the person.
                if let Ok(now) = read() {
                    let left = now.members.get(&list).unwrap_or(&none) & listed;
                    let left = confirmed_map(&left, &|_| true);
                    let _ = ledger.placing(&tree.id(&view), rev, list, &left);
                }
                return Err(ObserveError::Other(e));
            }
            tree.change("add_to_collection", list, &missing)
                .map_err(ObserveError::Other)?;
        } else {
            // Keep removals known until the app confirms; mark additions
            // unconfirmed until the app confirms them.
            if !stale.is_empty() || !missing.is_empty() {
                let both: BTreeSet<i64> = listed | wanted;
                let during = confirmed_map(&both, &|p| listed.contains(&p));
                rev = ledger
                    .placing(&tree.id(&view), rev, list, &during)
                    .map_err(ledger_err)?;
            }
            tree.change("remove_from_collection", list, &stale)
                .map_err(ObserveError::Other)?;
            if !stale.is_empty() {
                let after_remove = confirmed_map(wanted, &|p| listed.contains(&p));
                rev = ledger
                    .placing(&tree.id(&view), rev, list, &after_remove)
                    .map_err(ledger_err)?;
            }
            tree.change("add_to_collection", list, &missing)
                .map_err(ObserveError::Other)?;
            if !missing.is_empty() {
                let after_add = confirmed_map(wanted, &|_| true);
                rev = ledger
                    .placing(&tree.id(&view), rev, list, &after_add)
                    .map_err(ledger_err)?;
            }
        }
        placed.lists.insert(list, wanted.clone());
    }

    let doubted_albums: BTreeSet<String> = plan::link_doubts(&view)
        .into_iter()
        .map(|d| d.album)
        .collect();
    let mut linked: BTreeMap<String, i64> = BTreeMap::new();
    for (collection, album) in &view.remembered.links {
        linked.insert(album.clone(), *collection);
    }
    let ambiguous = plan::ambiguous(&view);
    for gallery in view.galleries.iter().filter(|g| !g.images.is_empty()) {
        if doubted_albums.contains(&gallery.album) {
            continue;
        }
        let path = plan::trimmed(gallery.path.as_deref().unwrap_or_default());
        let collection = match linked.get(&gallery.album) {
            Some(collection) => *collection,
            None if path.is_empty() => {
                done.unplaced += 1;
                continue;
            }
            None if ambiguous.contains(&path) => {
                if !done.blocked.contains(&show(&path)) {
                    done.blocked.push(show(&path));
                }
                continue;
            }
            None => match place(&mut tree, root, &path).map_err(ObserveError::Other)? {
                // Only one made just now is surely nobody else's, and never a
                // collection id that once belonged to one of the plugin's lists.
                Some(id)
                    if tree.made.contains(&id)
                        && !linked.values().any(|l| *l == id)
                        && !view.remembered.lists.contains_key(&id) =>
                {
                    rev = ledger
                        .link(
                            &tree.id(&view),
                            rev,
                            None,
                            id,
                            &gallery.album,
                            &path,
                            None,
                            None,
                        )
                        .map_err(ledger_err)?;
                    linked.insert(gallery.album.clone(), id);
                    id
                }
                found => {
                    if let Some(former) = found
                        .and_then(|id| view.remembered.lists.get(&id))
                        .filter(|l| !l.active)
                    {
                        let msg = format!(
                            "{} has the id of an earlier {} list, so nothing is published from it. Move its photos into a new collection to publish them.",
                            show(&path),
                            former.name
                        );
                        if !done.blocked_lists.contains(&msg) {
                            done.blocked_lists.push(msg);
                        }
                    } else if !done.blocked.contains(&show(&path)) {
                        done.blocked.push(show(&path));
                    }
                    let free = |id: &i64| work.unlinked.contains(id);
                    let unknown = done.unknown.iter().any(|(_, known)| *known == path);
                    if let Some(id) = found.filter(free).filter(|_| !unknown) {
                        done.unknown.push((id, path));
                    }
                    continue;
                }
            },
        };
        let none = BTreeSet::new();
        let members = view.members.get(&collection).unwrap_or(&none);
        let photos: BTreeSet<i64> = gallery.images.keys().copied().collect();
        let missing: Vec<i64> = photos.difference(members).copied().collect();
        tree.change("add_to_collection", collection, &missing)
            .map_err(ObserveError::Other)?;
        if !missing.is_empty() {
            let name = work.places.get(&collection).unwrap_or(&path);
            done.added.insert(show(name), names(&view, &missing));
        }
    }
    ledger
        .ready(&tree.id(&view), rev, Some(&placed))
        .map_err(ledger_err)?;
    done.at = unix_time(SystemTime::now());
    Ok(done)
}

/// The plugin's own list `name`, made if need be. Refuses a collection of that
/// name that the person may have made, since the list would lose its photos.
fn own(
    tree: &mut Tree<'_>,
    view: &CatalogView,
    ledger: &dyn Ledger,
    rev: &mut i64,
    name: &str,
    root: i64,
) -> Result<i64, ObserveError> {
    if let Some(list) = plan::own_list(view, name) {
        return Ok(list);
    }
    let list = tree
        .collection(name, root)
        .map_err(ObserveError::Other)?
        .ok_or_else(|| ObserveError::Other(taken("set", name)))?;
    // Earlier builds had this list and no record of it.
    let earlier = name == plan::EDITED && view.remembered.legacy;
    let remade = plan::remade_never(view) == Some(list) && name == plan::NEVER;
    let free = !view.members.contains_key(&list) || earlier || remade;
    let known_other = !tree.made.contains(&list) && view.remembered.lists.contains_key(&list);
    if !free || view.remembered.links.contains_key(&list) || known_other {
        return Err(ObserveError::Other(taken("collection", name)));
    }
    *rev = ledger
        .own(&tree.id(view), *rev, name, list)
        .map_err(ledger_err)?;
    Ok(list)
}

fn taken(what: &str, name: &str) -> String {
    format!("There is already a {what} named {name}; rename it first.")
}
