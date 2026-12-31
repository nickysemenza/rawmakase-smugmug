//! Keeps a "SmugMug" collection set in the open catalog: a collection for each
//! gallery, and lists of the photos to publish and to publish again. Extensions can't
//! reach collections, so this goes through RAWmakase's external control, as
//! `rawmakase control` does. It only adds to the galleries' collections.
use crate::delivery::unix_time;
use crate::galleries::{self, Found, say, show};
use crate::plan::{self, Work};
use crate::redact::Redactor;
use contract::{
    CatalogBusy, CatalogId, CatalogView, CollectionEntry, Ledger, LedgerError, Placed, Remembered,
    SmugMug, StaleCatalog, StaleRevision, safe_url,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

const PROTOCOL: u64 = 1;
/// The app refuses a request of more than 64 KiB.
const PHOTOS_PER_REQUEST: usize = 1000;
/// The most photos the app lists at once.
const PAGE: usize = 500;
/// The app answers within 3 seconds, if only to say that it couldn't.
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REPLY: u64 = 64 * 1024 * 1024;
/// Shorter than the 5 minutes after which the app stops an idle extension.
const LONGEST_WAIT: Duration = Duration::from_secs(4 * 60);
const BETWEEN_LOOKS: Duration = Duration::from_millis(500);
/// How many times a caller rereads and retries after a concurrent revision or
/// catalog change.
pub(crate) const MAX_STALE_RETRIES: usize = 8;
const STALE_BACKOFF: Duration = Duration::from_millis(10);

/// The running app.
pub trait App: Send + Sync {
    /// The catalog file it has open.
    fn catalog(&self) -> Result<PathBuf, String>;
    /// Sends a control request and answers its `result`, or the app's `state`.
    fn ask(&self, request: Value) -> Result<Value, String>;
}

/// RAWmakase's control socket, as `control.json` in its data folder says.
pub(crate) struct Control {
    app_dir: PathBuf,
}

impl Control {
    /// `data_dir` is the extension's own, `<app data>/extension-data/<id>`.
    pub(crate) fn new(data_dir: &Path) -> Self {
        let app_dir = data_dir.ancestors().nth(2).unwrap_or(data_dir);
        Self {
            app_dir: app_dir.to_path_buf(),
        }
    }

    fn read(&self, name: &str) -> Option<Value> {
        serde_json::from_slice(&std::fs::read(self.app_dir.join(name)).ok()?).ok()
    }
}

impl App for Control {
    fn catalog(&self) -> Result<PathBuf, String> {
        let session = self.read("session.json").unwrap_or_default();
        let path = session["last_path"].as_str().map(PathBuf::from);
        path.filter(|p| p.extension().is_some_and(|e| e == "rawmakase"))
            .ok_or_else(|| "Couldn't tell which catalog is open.".into())
    }

    fn ask(&self, mut request: Value) -> Result<Value, String> {
        const OFF: &str = "Turn on Allow local scripts and applications in Preferences > General > Scripting (external control), then try again.";
        let endpoint = self.read("control.json").ok_or(OFF)?;
        let port = endpoint["port"]
            .as_u64()
            .and_then(|p| u16::try_from(p).ok());
        request["protocol"] = PROTOCOL.into();
        request["token"] = endpoint["token"].clone();
        let exchange = || -> std::io::Result<Value> {
            let at = SocketAddr::from((Ipv4Addr::LOCALHOST, port.unwrap_or_default()));
            let mut stream = TcpStream::connect_timeout(&at, TIMEOUT)?;
            stream.set_read_timeout(Some(TIMEOUT))?;
            stream.set_write_timeout(Some(TIMEOUT))?;
            stream.write_all(format!("{request}\n").as_bytes())?;
            let mut line = String::new();
            BufReader::new(stream.take(MAX_REPLY)).read_line(&mut line)?;
            Ok(serde_json::from_str(&line)?)
        };
        let mut reply = exchange().map_err(|e| format!("RAWmakase didn't answer: {e}"))?;
        if reply["ok"] != true {
            let why = reply["error"].as_str().unwrap_or("no reason given");
            return Err(format!("RAWmakase refused: {why}"));
        }
        // Only `state` answers there.
        let part = if request["cmd"] == "state" {
            "state"
        } else {
            "result"
        };
        Ok(reply[part].take())
    }
}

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

/// Waits until the app takes changes: it refuses them while Preferences, with
/// the button that starts a refresh, or another dialog is open.
pub(crate) fn wait_until_ready(app: &dyn App, stop: &AtomicBool) -> Result<(), String> {
    let since = Instant::now();
    loop {
        let state = app.ask(json!({"cmd": "state"}))?;
        // An edit counts once it is in the catalog file.
        let saving = matches!(
            state["save_state"].as_str(),
            Some("pending" | "saving" | "failed")
        );
        if state["busy"] != true && state["modal"] != true && !saving {
            return Ok(());
        }
        if since.elapsed() > LONGEST_WAIT {
            return Err(
                "RAWmakase was busy, or an edit wasn't saved, so nothing was changed. Try again."
                    .into(),
            );
        }
        if stop.load(Ordering::Relaxed) {
            return Err("Stopped before anything was changed.".into());
        }
        std::thread::sleep(BETWEEN_LOOKS);
    }
}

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

fn names<'a>(view: &CatalogView, photos: impl IntoIterator<Item = &'a i64>) -> Vec<String> {
    let name = |id| view.names.get(id).cloned().unwrap_or_default();
    photos.into_iter().map(name).collect()
}

fn summary(view: &CatalogView, work: &Work) -> Refreshed {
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
        done.blocked_lists.push(format!(
            "{} has the id of an earlier {} list, so nothing is published from it. Move its photos into a new collection to publish them.",
            show(&path),
            former
        ));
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

/// The collection at `path`, made if need be. `None` if the name is taken by
/// something else.
fn place(tree: &mut Tree<'_>, root: i64, path: &[String]) -> Result<Option<i64>, String> {
    let Some((name, folders)) = path.split_last() else {
        return Ok(None);
    };
    let mut parent = root;
    for folder in folders {
        match tree.set(folder, Some(parent))? {
            Some(set) => parent = set,
            None => return Ok(None),
        }
    }
    if parent == root && plan::OWN.contains(&name.as_str()) {
        return Ok(None);
    }
    tree.collection(name, parent)
}

#[derive(PartialEq, Eq)]
struct Entry {
    id: i64,
    name: String,
    kind: String,
}

type Entries = HashMap<(Option<i64>, String), Entry>;

/// The app's collections, by parent and name.
struct Tree<'a> {
    app: &'a dyn App,
    catalog: &'a Path,
    photos: usize,
    /// The id and file name of a photo that is published or in a collection.
    sample: (i64, &'a str),
    entries: Entries,
    /// The collections and sets this run made.
    made: BTreeSet<i64>,
}

impl<'a> Tree<'a> {
    /// The catalog with what this run made in it. Its count goes in the record
    /// with every new id, so a catalog from before that is told apart.
    fn id(&self, view: &CatalogView) -> CatalogId {
        let made = self.made.last().copied().unwrap_or_default();
        CatalogId {
            collections: view.id.collections.max(made),
            ..view.id.clone()
        }
    }

    fn read(app: &'a dyn App, catalog: &'a Path, view: &'a CatalogView) -> Result<Self, String> {
        const NOTHING: &str = "There is nothing to go by yet. Make a collection set named SmugMug with a collection for each gallery and put photos in, or bring in your Lightroom galleries first.";
        if !view.remembered.known && view.names.is_empty() {
            return Err(NOTHING.into());
        }
        let sample = view.sample.as_ref().ok_or(NOTHING)?;
        let tree = Self {
            app,
            catalog,
            photos: view.photos,
            sample: (sample.0, &sample.1),
            entries: Self::entries(app)?,
            made: BTreeSet::new(),
        };
        let as_read = tree.entries.iter().all(|((parent, _), entry)| {
            let read = view.collections.get(&entry.id);
            read.is_some_and(|c| c.name == entry.name && c.parent == *parent)
        });
        if !as_read {
            return Err(OTHER_CATALOG.into());
        }
        tree.same_catalog()?;
        Ok(tree)
    }

    fn entries(app: &dyn App) -> Result<Entries, String> {
        let listed = app.ask(json!({"cmd": "collections"}))?;
        let mut entries = HashMap::new();
        for c in listed["collections"].as_array().ok_or(UNREADABLE)? {
            let (parent, entry) = entry(c).ok_or(UNREADABLE)?;
            entries.insert((parent, entry.name.clone()), entry);
        }
        Ok(entries)
    }

    /// Ids mean nothing in another catalog, and the person can open one at any
    /// moment. The app has no way to tie a change to a catalog, so this is
    /// asked right before each one: same file, number of photos and
    /// collections, and a published photo under the same id and name.
    fn same_catalog(&self) -> Result<(), String> {
        let same = self.app.catalog()? == self.catalog
            && Self::entries(self.app)? == self.entries
            && self.has_sample()?;
        same.then_some(()).ok_or_else(|| OTHER_CATALOG.into())
    }

    fn has_sample(&self) -> Result<bool, String> {
        let (id, name) = self.sample;
        let all = self.app.ask(json!({"cmd": "photos", "limit": 1}))?;
        if all["total"].as_u64() != Some(self.photos as u64) {
            return Ok(false);
        }
        // The app finds every name that contains this one, a page at a time.
        let mut offset = 0;
        loop {
            let request = json!({"cmd": "photos", "query": name, "offset": offset, "limit": PAGE});
            let found = self.app.ask(request)?;
            let photos = found["photos"].as_array().ok_or(UNREADABLE)?;
            let is_it = |p: &Value| p["id"].as_i64() == Some(id) && p["filename"] == name;
            if photos.iter().any(is_it) {
                return Ok(true);
            }
            offset += photos.len();
            if photos.is_empty() || offset as u64 >= found["total"].as_u64().unwrap_or(0) {
                return Ok(false);
            }
        }
    }

    fn set(&mut self, name: &str, parent: Option<i64>) -> Result<Option<i64>, String> {
        self.find_or_make(name, parent, "set")
    }

    fn collection(&mut self, name: &str, parent: i64) -> Result<Option<i64>, String> {
        self.find_or_make(name, Some(parent), "collection")
    }

    /// `None` if the name is taken by something of another kind.
    fn find_or_make(
        &mut self,
        name: &str,
        parent: Option<i64>,
        kind: &str,
    ) -> Result<Option<i64>, String> {
        // As the app itself does with a new name.
        let name = name.trim();
        // The app takes neither.
        if name.is_empty() || name == "quick collection" {
            return Ok(None);
        }
        let key = (parent, name.to_string());
        if let Some(there) = self.entries.get(&key) {
            return Ok((there.kind == kind).then_some(there.id));
        }
        let mut request = json!({"cmd": "create_collection", "kind": kind, "name": name});
        if let Some(parent) = parent {
            request["parent_id"] = parent.into();
        }
        self.same_catalog()?;
        let made = self.app.ask(request)?;
        let (_, entry) = entry(&made["created"]).ok_or(UNREADABLE)?;
        let id = entry.id;
        self.entries.insert(key, entry);
        self.made.insert(id);
        Ok(Some(id))
    }

    fn change(&self, command: &str, collection: i64, photos: &[i64]) -> Result<(), String> {
        for photos in photos.chunks(PHOTOS_PER_REQUEST) {
            let request = json!({"cmd": command, "collection_id": collection, "photo_ids": photos});
            self.same_catalog()?;
            self.app.ask(request)?;
        }
        Ok(())
    }
}

pub(crate) const OTHER_CATALOG: &str =
    "The open catalog isn't the one that was read, or it just changed. Try again.";
const UNREADABLE: &str = "RAWmakase's answer couldn't be read.";

fn entry(c: &Value) -> Option<(Option<i64>, Entry)> {
    // A saved book or slideshow is listed as a collection too.
    let fixed = c["kind"] == "collection" && c["takes_photos"] == false;
    let entry = Entry {
        id: c["id"].as_i64()?,
        name: c["name"].as_str()?.into(),
        kind: if fixed { "fixed" } else { c["kind"].as_str()? }.into(),
    };
    Some((c["parent_id"].as_i64(), entry))
}
