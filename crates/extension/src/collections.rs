//! Keeps a "SmugMug" collection set in the open catalog: a collection for each
//! gallery, and one with the published photos edited since. Extensions can't
//! reach collections, so this goes through RAWmakase's external control, as
//! `rawmakase control` does. It only adds to the galleries' collections.
use contract::{CatalogView, Ledger};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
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

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Refreshed {
    /// Published photos edited since.
    pub(crate) edited: usize,
    /// Photos added to galleries' collections.
    pub(crate) added: usize,
    /// Galleries whose folders aren't known.
    pub(crate) unplaced: usize,
    /// Galleries whose name is taken by something that isn't a collection.
    pub(crate) blocked: usize,
}

/// Waits until the app takes changes: it refuses them while Preferences, with
/// the button that starts a refresh, or another dialog is open.
pub(crate) fn wait_until_ready(app: &dyn App, stop: &AtomicBool) -> Result<(), String> {
    let since = Instant::now();
    loop {
        let state = app.ask(json!({"cmd": "state"}))?;
        if state["busy"] != true && state["modal"] != true {
            return Ok(());
        }
        if since.elapsed() > LONGEST_WAIT {
            return Err("RAWmakase stayed busy, so nothing was changed. Try again.".into());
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
    let mut tree = Tree::read(app)?;
    if !same_catalog(app, &view, &tree)? {
        return Err(
            "The open catalog isn't the one that was read, or it just changed. Try again.".into(),
        );
    }

    let mut done = Refreshed {
        edited: view.edited.len(),
        ..Default::default()
    };
    let root = tree
        .set(ROOT, None)?
        .ok_or_else(|| format!("There is already a collection named {ROOT}; rename it first."))?;
    let edited = tree
        .collection(EDITED, root)?
        .ok_or_else(|| format!("There is already a set named {EDITED}; rename it first."))?;
    let none = BTreeSet::new();
    let listed = view.members.get(&edited).unwrap_or(&none);
    let stale: Vec<i64> = listed.difference(&view.edited).copied().collect();
    let new: Vec<i64> = view.edited.difference(listed).copied().collect();
    tree.change("remove_from_collection", edited, &stale)?;
    tree.change("add_to_collection", edited, &new)?;

    for gallery in view.galleries.iter().filter(|g| !g.photos.is_empty()) {
        let Some((name, folders)) = gallery.path.as_ref().and_then(|p| p.split_last()) else {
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
        let Some(collection) = collection else {
            done.blocked += 1;
            continue;
        };
        let members = view.members.get(&collection).unwrap_or(&none);
        let mut seen = BTreeSet::new();
        let new: Vec<i64> = gallery
            .photos
            .iter()
            .copied()
            .filter(|p| !members.contains(p) && seen.insert(*p))
            .collect();
        tree.change("add_to_collection", collection, &new)?;
        done.added += new.len();
    }
    Ok(done)
}

/// Ids mean nothing in another catalog, so the file that was read has to be the
/// one the app has open: same number of photos, same collections, and a
/// published photo under the same id and name.
fn same_catalog(app: &dyn App, view: &CatalogView, tree: &Tree<'_>) -> Result<bool, String> {
    let all = app.ask(json!({"cmd": "photos", "limit": 1}))?;
    let mut same = all["total"].as_u64() == Some(view.photos as u64)
        && tree.entries.iter().all(|((parent, _), entry)| {
            view.collections.get(&entry.id) == Some(&(entry.name.clone(), *parent))
        });
    if let Some((id, name)) = &view.sample {
        let found = app.ask(json!({"cmd": "photos", "query": name, "limit": 500}))?;
        let photos = found["photos"].as_array();
        same &= photos.is_some_and(|photos| {
            let is_it = |p: &Value| p["id"].as_i64() == Some(*id) && p["filename"] == name.as_str();
            photos.iter().any(is_it)
        });
    }
    Ok(same)
}

struct Entry {
    id: i64,
    name: String,
    kind: String,
}

/// The app's collections, by parent and name.
struct Tree<'a> {
    app: &'a dyn App,
    entries: HashMap<(Option<i64>, String), Entry>,
}

impl<'a> Tree<'a> {
    fn read(app: &'a dyn App) -> Result<Self, String> {
        let listed = app.ask(json!({"cmd": "collections"}))?;
        let mut entries = HashMap::new();
        for c in listed["collections"].as_array().ok_or(UNREADABLE)? {
            let (parent, entry) = entry(c).ok_or(UNREADABLE)?;
            entries.insert((parent, entry.name.clone()), entry);
        }
        Ok(Self { app, entries })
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
        let key = (parent, name.to_string());
        if let Some(there) = self.entries.get(&key) {
            return Ok((there.kind == kind).then_some(there.id));
        }
        let mut request = json!({"cmd": "create_collection", "kind": kind, "name": name});
        if let Some(parent) = parent {
            request["parent_id"] = parent.into();
        }
        let made = self.app.ask(request)?;
        let (_, entry) = entry(&made["created"]).ok_or(UNREADABLE)?;
        let id = entry.id;
        self.entries.insert(key, entry);
        Ok(Some(id))
    }

    fn change(&self, command: &str, collection: i64, photos: &[i64]) -> Result<(), String> {
        for photos in photos.chunks(PHOTOS_PER_REQUEST) {
            let request = json!({"cmd": command, "collection_id": collection, "photo_ids": photos});
            self.app.ask(request)?;
        }
        Ok(())
    }
}

const UNREADABLE: &str = "RAWmakase's answer couldn't be read.";

fn entry(c: &Value) -> Option<(Option<i64>, Entry)> {
    let entry = Entry {
        id: c["id"].as_i64()?,
        name: c["name"].as_str()?.into(),
        kind: c["kind"].as_str()?.into(),
    };
    Some((c["parent_id"].as_i64(), entry))
}
