//! Connection to the running RAWmakase app and its collection tree.
use crate::plan;
use contract::{CatalogId, CatalogView};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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
pub(super) const BETWEEN_LOOKS: Duration = Duration::from_millis(500);

pub(crate) const OTHER_CATALOG: &str =
    "The open catalog isn't the one that was read, or it just changed. Try again.";
const UNREADABLE: &str = "RAWmakase's answer couldn't be read.";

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

/// The collection at `path`, made if need be. `None` if the name is taken by
/// something else.
pub(super) fn place(
    tree: &mut Tree<'_>,
    root: i64,
    path: &[String],
) -> Result<Option<i64>, String> {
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
pub(super) struct Tree<'a> {
    app: &'a dyn App,
    catalog: &'a Path,
    photos: usize,
    /// The id and file name of a photo that is published or in a collection.
    sample: (i64, &'a str),
    entries: Entries,
    /// The collections and sets this run made.
    pub(super) made: BTreeSet<i64>,
}

impl<'a> Tree<'a> {
    /// The catalog with what this run made in it. Its count goes in the record
    /// with every new id, so a catalog from before that is told apart.
    pub(super) fn id(&self, view: &CatalogView) -> CatalogId {
        let made = self.made.last().copied().unwrap_or_default();
        CatalogId {
            collections: view.id.collections.max(made),
            ..view.id.clone()
        }
    }

    pub(super) fn read(
        app: &'a dyn App,
        catalog: &'a Path,
        view: &'a CatalogView,
    ) -> Result<Self, String> {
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

    pub(super) fn set(&mut self, name: &str, parent: Option<i64>) -> Result<Option<i64>, String> {
        self.find_or_make(name, parent, "set")
    }

    pub(super) fn collection(&mut self, name: &str, parent: i64) -> Result<Option<i64>, String> {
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

    pub(super) fn change(
        &self,
        command: &str,
        collection: i64,
        photos: &[i64],
    ) -> Result<(), String> {
        for photos in photos.chunks(PHOTOS_PER_REQUEST) {
            let request = json!({"cmd": command, "collection_id": collection, "photo_ids": photos});
            self.same_catalog()?;
            self.app.ask(request)?;
        }
        Ok(())
    }
}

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
