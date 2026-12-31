//! Refreshing the catalog's SmugMug collection set and observing user changes.
use super::app::{App, BETWEEN_LOOKS, OTHER_CATALOG, Tree, place};
use super::summary::{Refreshed, blocked_list_message, names, summary};
use crate::delivery::unix_time;
use crate::galleries::show;
use crate::plan::{self, Work};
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
        .map_err(ledger_err)?;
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
    let view = read_and_seed(app, ledger, &path)?;
    let view = observe(ledger, view)?;
    let rev = ledger
        .ready(&view.id, view.remembered.revision, None)
        .map_err(ledger_err)?;
    let work = plan::work(&view);
    let mut done = summary(&view, &work);
    let mut tree = Tree::read(app, &path, &view).map_err(ObserveError::Other)?;
    let root = tree
        .set(plan::ROOT, None)
        .map_err(ObserveError::Other)?
        .ok_or_else(|| ObserveError::Other(taken("collection", plan::ROOT)))?;
    let mut run = Refresh {
        tree,
        view: &view,
        work: &work,
        ledger,
        path: &path,
        root,
        rev,
    };
    let placed = run.update_own_lists()?;
    run.add_to_galleries(&mut done)?;
    run.ledger
        .ready(&run.tree.id(&view), run.rev, Some(&placed))
        .map_err(ledger_err)?;
    done.at = unix_time(SystemTime::now());
    Ok(done)
}

/// Reads the catalog, checks list identity, and seeds first-seen catalogs
/// before anything is changed so our own additions are never mistaken for the
/// person's.
fn read_and_seed(
    app: &dyn App,
    ledger: &dyn Ledger,
    path: &Path,
) -> Result<CatalogView, ObserveError> {
    let view = ledger
        .view(path)
        .map_err(|e| ObserveError::Other(e.to_string()))?;
    Tree::read(app, path, &view).map_err(ObserveError::Other)?;
    // Stop before changing anything if any active own list is in doubt.
    let list_doubts = plan::list_doubts(&view);
    if !list_doubts.is_empty() {
        return Err(ObserveError::Other(plan::list_doubt_message(&list_doubts)));
    }
    if !view.remembered.known {
        return seed_catalog(ledger, view);
    }
    Ok(view)
}

fn seed_catalog(ledger: &dyn Ledger, mut view: CatalogView) -> Result<CatalogView, ObserveError> {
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
    view.remembered.held.extend(new_held);
    for (photo, albums) in new_gaps {
        view.remembered
            .gaps
            .entry(photo)
            .or_default()
            .extend(albums);
    }
    view.remembered = Remembered {
        known: false,
        ready: false,
        restored: false,
        moved: false,
        revision: rev,
        lists,
        links,
        link_names,
        list_known,
        ..view.remembered
    };
    Ok(view)
}

struct Refresh<'a> {
    tree: Tree<'a>,
    view: &'a CatalogView,
    work: &'a Work,
    ledger: &'a dyn Ledger,
    path: &'a Path,
    root: i64,
    rev: i64,
}

impl<'a> Refresh<'a> {
    fn placing(&mut self, list: i64, photos: &BTreeMap<i64, bool>) -> Result<(), ObserveError> {
        self.rev = self
            .ledger
            .placing(&self.tree.id(self.view), self.rev, list, photos)
            .map_err(ledger_err)?;
        Ok(())
    }

    fn update_own_lists(&mut self) -> Result<Placed, ObserveError> {
        let edited: BTreeSet<i64> = self.work.albums.keys().copied().collect();
        let new: BTreeSet<i64> = self.work.publish.values().flatten().copied().collect();
        let mut placed = Placed::default();
        let none = BTreeSet::new();
        for (name, wanted) in [
            (plan::EDITED, &edited),
            (plan::NEW, &new),
            (plan::NEVER, &self.work.aside),
        ] {
            // The first refresh made it, so the person deleted it. It comes back
            // once there is something to put in it.
            let there = |c: &CollectionEntry| c.name == name && c.parent == Some(self.root);
            if name == plan::NEVER
                && wanted.is_empty()
                && self.view.remembered.known
                && plan::own_list(self.view, name).is_none()
                && !self.view.collections.values().any(there)
            {
                continue;
            }
            let list = self.own(name)?;
            let listed = self.view.members.get(&list).unwrap_or(&none);
            let stale: Vec<i64> = listed.difference(wanted).copied().collect();
            let missing: Vec<i64> = wanted.difference(listed).copied().collect();
            if name == plan::NEVER {
                self.update_never_list(list, listed, wanted, &stale, &missing)?;
            } else {
                self.update_standard_list(list, listed, wanted, &stale, &missing)?;
            }
            placed.lists.insert(list, wanted.clone());
        }
        Ok(placed)
    }

    fn update_never_list(
        &mut self,
        list: i64,
        listed: &BTreeSet<i64>,
        wanted: &BTreeSet<i64>,
        stale: &[i64],
        missing: &[i64],
    ) -> Result<(), ObserveError> {
        // Drop removals from list_known BEFORE asking the app so an
        // interrupted removal leaves the photo held if found there again.
        if !stale.is_empty() || !missing.is_empty() {
            let during = confirmed_map(wanted, |p| listed.contains(&p));
            self.placing(list, &during)?;
        }
        if let Err(e) = self.tree.change("remove_from_collection", list, stale) {
            // What is still there wasn't put back by the person.
            if let Ok(now) = self.ledger.view(self.path) {
                let none = BTreeSet::new();
                let left = now.members.get(&list).unwrap_or(&none) & listed;
                let left = confirmed_map(&left, |_| true);
                let _ = self
                    .ledger
                    .placing(&self.tree.id(self.view), self.rev, list, &left);
            }
            return Err(ObserveError::Other(e));
        }
        self.tree
            .change("add_to_collection", list, missing)
            .map_err(ObserveError::Other)
    }

    fn update_standard_list(
        &mut self,
        list: i64,
        listed: &BTreeSet<i64>,
        wanted: &BTreeSet<i64>,
        stale: &[i64],
        missing: &[i64],
    ) -> Result<(), ObserveError> {
        // Keep removals known until the app confirms; mark additions
        // unconfirmed until the app confirms them.
        if !stale.is_empty() || !missing.is_empty() {
            let both: BTreeSet<i64> = listed | wanted;
            let during = confirmed_map(&both, |p| listed.contains(&p));
            self.placing(list, &during)?;
        }
        self.tree
            .change("remove_from_collection", list, stale)
            .map_err(ObserveError::Other)?;
        if !stale.is_empty() {
            let after_remove = confirmed_map(wanted, |p| listed.contains(&p));
            self.placing(list, &after_remove)?;
        }
        self.tree
            .change("add_to_collection", list, missing)
            .map_err(ObserveError::Other)?;
        if !missing.is_empty() {
            let after_add = confirmed_map(wanted, |_| true);
            self.placing(list, &after_add)?;
        }
        Ok(())
    }

    fn add_to_galleries(&mut self, done: &mut Refreshed) -> Result<(), ObserveError> {
        let doubted_albums: BTreeSet<String> = plan::link_doubts(self.view)
            .into_iter()
            .map(|d| d.album)
            .collect();
        let mut linked: BTreeMap<String, i64> = self
            .view
            .remembered
            .links
            .iter()
            .map(|(&collection, album)| (album.clone(), collection))
            .collect();
        let ambiguous = plan::ambiguous(self.view);
        let none = BTreeSet::new();
        for gallery in self.view.galleries.iter().filter(|g| !g.images.is_empty()) {
            if doubted_albums.contains(&gallery.album) {
                continue;
            }
            let path = plan::trimmed(gallery.path.as_deref().unwrap_or_default());
            let Some(collection) =
                self.gallery_collection(&gallery.album, &path, &mut linked, &ambiguous, done)?
            else {
                continue;
            };
            let members = self.view.members.get(&collection).unwrap_or(&none);
            let photos: BTreeSet<i64> = gallery.images.keys().copied().collect();
            let missing: Vec<i64> = photos.difference(members).copied().collect();
            self.tree
                .change("add_to_collection", collection, &missing)
                .map_err(ObserveError::Other)?;
            if !missing.is_empty() {
                let name = self.work.places.get(&collection).unwrap_or(&path);
                done.added.insert(show(name), names(self.view, &missing));
            }
        }
        Ok(())
    }

    fn gallery_collection(
        &mut self,
        album: &str,
        path: &[String],
        linked: &mut BTreeMap<String, i64>,
        ambiguous: &BTreeSet<Vec<String>>,
        done: &mut Refreshed,
    ) -> Result<Option<i64>, ObserveError> {
        if let Some(&collection) = linked.get(album) {
            return Ok(Some(collection));
        }
        if path.is_empty() {
            done.unplaced += 1;
            return Ok(None);
        }
        if ambiguous.contains(path) {
            push_unique(&mut done.blocked, show(path));
            return Ok(None);
        }
        match place(&mut self.tree, self.root, path).map_err(ObserveError::Other)? {
            // Only one made just now is surely nobody else's, and never a
            // collection id that once belonged to one of the plugin's lists.
            Some(id)
                if self.tree.made.contains(&id)
                    && !linked.values().any(|l| *l == id)
                    && !self.view.remembered.lists.contains_key(&id) =>
            {
                let cat = self.tree.id(self.view);
                self.rev = self
                    .ledger
                    .link(&cat, self.rev, None, id, album, path, None, None)
                    .map_err(ledger_err)?;
                linked.insert(album.to_owned(), id);
                Ok(Some(id))
            }
            found => {
                if let Some(former) = found
                    .and_then(|id| self.view.remembered.lists.get(&id))
                    .filter(|l| !l.active)
                {
                    push_unique(
                        &mut done.blocked_lists,
                        blocked_list_message(path, &former.name),
                    );
                } else {
                    push_unique(&mut done.blocked, show(path));
                }
                let free = |id: &i64| self.work.unlinked.contains(id);
                let unknown = done.unknown.iter().any(|(_, known)| known == path);
                if let Some(id) = found.filter(free).filter(|_| !unknown) {
                    done.unknown.push((id, path.to_vec()));
                }
                Ok(None)
            }
        }
    }

    /// The plugin's own list `name`, made if need be. Refuses a collection of that
    /// name that the person may have made, since the list would lose its photos.
    fn own(&mut self, name: &str) -> Result<i64, ObserveError> {
        if let Some(list) = plan::own_list(self.view, name) {
            return Ok(list);
        }
        let list = self
            .tree
            .collection(name, self.root)
            .map_err(ObserveError::Other)?
            .ok_or_else(|| ObserveError::Other(taken("set", name)))?;
        // Earlier builds had this list and no record of it.
        let earlier = name == plan::EDITED && self.view.remembered.legacy;
        let remade = plan::remade_never(self.view) == Some(list) && name == plan::NEVER;
        let free = !self.view.members.contains_key(&list) || earlier || remade;
        let known_other =
            !self.tree.made.contains(&list) && self.view.remembered.lists.contains_key(&list);
        if !free || self.view.remembered.links.contains_key(&list) || known_other {
            return Err(ObserveError::Other(taken("collection", name)));
        }
        self.rev = self
            .ledger
            .own(&self.tree.id(self.view), self.rev, name, list)
            .map_err(ledger_err)?;
        Ok(list)
    }
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

fn confirmed_map(
    photos: &BTreeSet<i64>,
    is_confirmed: impl Fn(i64) -> bool,
) -> BTreeMap<i64, bool> {
    photos.iter().map(|&p| (p, is_confirmed(p))).collect()
}

fn taken(what: &str, name: &str) -> String {
    format!("There is already a {what} named {name}; rename it first.")
}
