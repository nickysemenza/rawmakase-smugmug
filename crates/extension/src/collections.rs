//! Keeps a "SmugMug" collection set in the open catalog: a collection for each
//! gallery, and one with the published photos edited since. Extensions can't
//! reach collections, so this goes through RAWmakase's external control, as
//! `rawmakase control` does. It only adds to the galleries' collections.
use contract::{CatalogView, Ledger};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const ROOT: &str = "SmugMug";
const EDITED: &str = "Needs republishing";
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

/// What a refresh did, kept until the next one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Refreshed {
    /// Published photos edited since, each with its galleries.
    pub(crate) edited: Vec<(String, Vec<String>)>,
    /// Photos added to galleries' collections, by gallery.
    pub(crate) added: BTreeMap<String, Vec<String>>,
    /// Galleries whose folders aren't known.
    pub(crate) unplaced: usize,
    /// Galleries whose name is taken by something that isn't a collection.
    pub(crate) blocked: Vec<String>,
}

const LAST: &str = "last-refresh.json";

impl Refreshed {
    /// The app stops this program when idle, so what the panel shows is kept
    /// in a file. It is only for show: one that can't be written is no loss.
    pub(crate) fn save(&self, data_dir: &Path) {
        if let Ok(json) = serde_json::to_vec(self) {
            let _ = std::fs::write(data_dir.join(LAST), json);
        }
    }

    pub(crate) fn last(data_dir: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(data_dir.join(LAST)).ok()?).ok()
    }
}

fn gallery_name(path: &[String]) -> String {
    path.join(" › ")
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

/// Brings the collections up to date. Running it again finishes what an earlier
/// run left undone.
pub(crate) fn refresh(app: &dyn App, ledger: &dyn Ledger) -> Result<Refreshed, String> {
    let path = app.catalog()?;
    let view = ledger.view(&path).map_err(|e| e.to_string())?;
    let mut tree = Tree::read(app, &path, &view)?;

    let name_of = |id: &i64| view.names.get(id).cloned().unwrap_or_default();
    let mut done = Refreshed::default();
    for id in &view.edited {
        let galleries = view.galleries.iter().filter(|g| g.photos.contains(id));
        let galleries = galleries.filter_map(|g| g.path.as_deref().map(gallery_name));
        done.edited.push((name_of(id), galleries.collect()));
    }
    let root = tree
        .set(ROOT, None)?
        .ok_or_else(|| format!("There is already a collection named {ROOT}; rename it first."))?;
    let edited = tree
        .collection(EDITED, root)?
        .ok_or_else(|| format!("There is already a set named {EDITED}; rename it first."))?;
    let none = BTreeSet::new();
    // Two galleries can share a name, and so a collection.
    let mut added = BTreeSet::new();
    let listed = view.members.get(&edited).unwrap_or(&none);
    let stale: Vec<i64> = listed.difference(&view.edited).copied().collect();
    let new: Vec<i64> = view.edited.difference(listed).copied().collect();
    tree.change("remove_from_collection", edited, &stale)?;
    tree.change("add_to_collection", edited, &new)?;

    for gallery in view.galleries.iter().filter(|g| !g.photos.is_empty()) {
        let path = gallery.path.as_deref().unwrap_or_default();
        let Some((name, folders)) = path.split_last() else {
            done.unplaced += 1;
            continue;
        };
        let mut parent = Some(root);
        for folder in folders {
            parent = match parent {
                Some(set) => tree.set(folder, Some(set))?,
                None => None,
            };
        }
        let collection = match parent {
            Some(set) => tree.collection(name, set)?,
            None => None,
        };
        let Some(collection) = collection.filter(|c| *c != edited) else {
            done.blocked.push(gallery_name(path));
            continue;
        };
        let members = view.members.get(&collection).unwrap_or(&none);
        let new: Vec<i64> = gallery
            .photos
            .iter()
            .copied()
            .filter(|p| !members.contains(p) && added.insert((collection, *p)))
            .collect();
        tree.change("add_to_collection", collection, &new)?;
        if !new.is_empty() {
            let names = done.added.entry(gallery_name(path)).or_default();
            names.extend(new.iter().map(name_of));
        }
    }
    Ok(done)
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
    /// The id and file name of a published photo.
    sample: (i64, &'a str),
    entries: Entries,
}

impl<'a> Tree<'a> {
    fn read(app: &'a dyn App, catalog: &'a Path, view: &'a CatalogView) -> Result<Self, String> {
        let sample = view.names.iter().next().ok_or(
            "None of the published photos are in the open catalog. Run Check and Import first.",
        )?;
        let tree = Self {
            app,
            catalog,
            photos: view.photos,
            sample: (*sample.0, sample.1),
            entries: Self::entries(app)?,
        };
        let as_read = tree.entries.iter().all(|((parent, _), entry)| {
            view.collections.get(&entry.id) == Some(&(entry.name.clone(), *parent))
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

const OTHER_CATALOG: &str =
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
