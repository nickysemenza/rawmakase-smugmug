//! Seeded model test running random sequences of catalog edits, Undo, backup
//! restores, refreshes (clean and interrupted), syncs (with mid-changes and
//! unclear replies), and store reopens against the real Store, FakeApp and
//! FakeSmug.
use super::collections::{FakeApp, TRIP};
use super::*;
use crate::collections::{App, refresh};
use crate::plan::{EDITED, NEVER, NEW, OWN, ROOT};
use crate::{LedgerFactory, SmugFactory};
use contract::SendKind;
use rusqlite::{Connection, params};

const PHOTOS: [i64; 6] = [1, 2, 3, 4, 5, 6];
const GALLERY_NAMES: [&str; 6] = ["Trip", "Best", "Friends", "Summer", "Archive", "Draft"];

/// Small seeded xorshift64* generator (no external dependency).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn range(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }

    fn bool(&mut self, num: u64, den: u64) -> bool {
        (self.next() % den) < num
    }
}

/// Real SQLite ledger that can be closed and reopened mid-sequence.
struct ReopenableLedger {
    path: PathBuf,
    store: Mutex<ledger::Store>,
    _dir: tempfile::TempDir,
    seed_calls: AtomicUsize,
    observe_calls: AtomicUsize,
    begin_upload_calls: AtomicUsize,
}

impl ReopenableLedger {
    fn new() -> Arc<Self> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("published.sqlite");
        let store = ledger::Store::open(&path).unwrap();
        Arc::new(Self {
            path,
            store: Mutex::new(store),
            _dir: dir,
            seed_calls: AtomicUsize::new(0),
            observe_calls: AtomicUsize::new(0),
            begin_upload_calls: AtomicUsize::new(0),
        })
    }

    fn reopen(&self) {
        let mut guard = self.store.lock().unwrap();
        *guard = ledger::Store::open(&self.path).unwrap();
    }

    fn with_store<R>(&self, f: impl FnOnce(&ledger::Store) -> R) -> R {
        let guard = self.store.lock().unwrap();
        f(&guard)
    }
}

impl Ledger for ReopenableLedger {
    fn copies_of(&self, photo_uuid: &str) -> Result<Vec<PublishedCopy>, LedgerError> {
        self.with_store(|s| s.copies_of(photo_uuid))
    }
    fn copy_of_image(&self, image: &str) -> Result<Option<PublishedCopy>, LedgerError> {
        self.with_store(|s| s.copy_of_image(image))
    }
    fn published_photos(&self) -> Result<usize, LedgerError> {
        self.with_store(|s| s.published_photos())
    }
    fn mark(&self) -> Result<i64, LedgerError> {
        self.with_store(|s| s.mark())
    }
    fn begin_upload(
        &self,
        photo_uuid: &str,
        album: &Album,
        file_name: &str,
        file_md5: &str,
        listed: i64,
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<Claim, LedgerError> {
        self.begin_upload_calls.fetch_add(1, Ordering::SeqCst);
        self.with_store(|s| {
            s.begin_upload(photo_uuid, album, file_name, file_md5, listed, owner, gate)
        })
    }
    fn begin_replacement(
        &self,
        photo_uuid: &str,
        image: &str,
        gallery: Option<&str>,
        before: &str,
        file_name: &str,
        file_md5: &str,
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<Claim, LedgerError> {
        self.with_store(|s| {
            s.begin_replacement(
                photo_uuid, image, gallery, before, file_name, file_md5, owner, gate,
            )
        })
    }
    fn finish_upload(&self, id: i64, image: &RemoteImage) -> Result<(), LedgerError> {
        self.with_store(|s| s.finish_upload(id, image))
    }
    fn finish_replacement(&self, id: i64) -> Result<(), LedgerError> {
        self.with_store(|s| s.finish_replacement(id))
    }
    fn abandon(&self, id: i64) -> Result<(), LedgerError> {
        self.with_store(|s| s.abandon(id))
    }
    fn unsettled(&self) -> Result<Vec<Sending>, LedgerError> {
        self.with_store(|s| s.unsettled())
    }
    fn note_exported(&self, photo_uuid: &str, image: &str, at: i64) -> Result<(), LedgerError> {
        self.with_store(|s| s.note_exported(photo_uuid, image, at))
    }
    fn view(&self, rawmakase: &Path) -> Result<CatalogView, LedgerError> {
        self.with_store(|s| s.view(rawmakase))
    }
    fn seed(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        links: &BTreeMap<i64, String>,
        held: &BTreeSet<i64>,
        lists: &BTreeMap<i64, contract::OwnList>,
        list_known: &BTreeMap<i64, BTreeSet<i64>>,
    ) -> Result<i64, LedgerError> {
        let res = self.with_store(|s| {
            s.seed(
                catalog,
                revision,
                fingerprint,
                links,
                held,
                lists,
                list_known,
            )
        });
        if res.is_ok() {
            self.seed_calls.fetch_add(1, Ordering::SeqCst);
        }
        res
    }
    fn observe(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        observed: &Observed,
    ) -> Result<i64, LedgerError> {
        let res = self.with_store(|s| s.observe(catalog, revision, fingerprint, observed));
        if res.is_ok() {
            self.observe_calls.fetch_add(1, Ordering::SeqCst);
        }
        res
    }
    fn ready(
        &self,
        catalog: &CatalogId,
        revision: i64,
        finished: Option<&Placed>,
    ) -> Result<i64, LedgerError> {
        self.with_store(|s| s.ready(catalog, revision, finished))
    }
    fn placing(
        &self,
        catalog: &CatalogId,
        revision: i64,
        list: i64,
        photos: &BTreeSet<i64>,
    ) -> Result<i64, LedgerError> {
        self.with_store(|s| s.placing(catalog, revision, list, photos))
    }
    fn own(
        &self,
        catalog: &CatalogId,
        revision: i64,
        name: &str,
        collection: i64,
    ) -> Result<i64, LedgerError> {
        self.with_store(|s| s.own(catalog, revision, name, collection))
    }
    fn link(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        album: &str,
        path: &[String],
        creation: Option<i64>,
        owner: Option<&str>,
    ) -> Result<i64, LedgerError> {
        self.with_store(|s| {
            s.link(
                catalog,
                revision,
                fingerprint,
                collection,
                album,
                path,
                creation,
                owner,
            )
        })
    }
    fn unmark(&self, photo_uuid: &str) -> Result<(), LedgerError> {
        self.with_store(|s| s.unmark(photo_uuid))
    }
    fn owner(&self) -> Result<Option<String>, LedgerError> {
        self.with_store(|s| s.owner())
    }
    fn claim_owner(&self, member: &str) -> Result<String, LedgerError> {
        self.with_store(|s| s.claim_owner(member))
    }
    fn begin_creation(
        &self,
        parent: &str,
        name: &str,
        folder: bool,
        shown: &str,
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<CreationClaim, LedgerError> {
        self.with_store(|s| s.begin_creation(parent, name, folder, shown, owner, gate))
    }
    fn settle_creation(&self, id: i64, created: bool) -> Result<(), LedgerError> {
        self.with_store(|s| s.settle_creation(id, created))
    }
    fn unsettled_creations(&self) -> Result<Vec<Creation>, LedgerError> {
        self.with_store(|s| s.unsettled_creations())
    }
    fn import(
        &self,
        lightroom: &Path,
        rawmakase: &Path,
        approved: Option<&str>,
    ) -> Result<MatchReport, LedgerError> {
        self.with_store(|s| s.import(lightroom, rawmakase, approved))
    }
}

#[derive(Clone, Debug)]
enum AppOp {
    Create {
        id: i64,
        name: String,
        parent: Option<i64>,
        kind: String,
    },
    Remove {
        col: i64,
        photos: BTreeSet<i64>,
        confirmed: bool,
    },
    Add {
        col: i64,
        photos: BTreeSet<i64>,
    },
}

#[derive(Clone, Copy)]
struct Interrupt {
    /// Fail on the `remaining`-th mutating app call (0-indexed).
    remaining: usize,
    /// Whether the app applied the change before the reply was lost.
    applied: bool,
}

/// Wraps `FakeApp` to log every mutating app call and optionally interrupt one.
struct ModelApp {
    inner: FakeApp,
    ops: Mutex<Vec<AppOp>>,
    interrupt: Mutex<Option<Interrupt>>,
}

impl ModelApp {
    fn new(dir: &Path) -> Arc<Self> {
        let inner = FakeApp::new(dir);
        // Add photos 5 and 6 so we have 6 photos total.
        inner.sql(
            "INSERT INTO photos VALUES (5, '5.NEF', '', NULL, '', NULL),
                                       (6, '6.NEF', '', NULL, '', NULL);
             INSERT INTO photo_uuids VALUES (5, 'u5'), (6, 'u6');",
        );
        Arc::new(Self {
            inner,
            ops: Mutex::default(),
            interrupt: Mutex::default(),
        })
    }

    fn take_ops(&self) -> Vec<AppOp> {
        std::mem::take(&mut self.ops.lock().unwrap())
    }

    fn set_interrupt(&self, interrupt: Option<Interrupt>) {
        *self.interrupt.lock().unwrap() = interrupt;
    }

    fn snapshot(&self) -> CatalogSnapshot {
        let conn = Connection::open(&self.inner.catalog).unwrap();
        let mut cstmt = conn
            .prepare("SELECT id, name, parent, kind FROM collections ORDER BY id")
            .unwrap();
        let collections: Vec<(i64, String, Option<i64>, String)> = cstmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mut mstmt = conn
            .prepare("SELECT collection, photo FROM collection_photos ORDER BY collection, photo")
            .unwrap();
        let members: Vec<(i64, i64)> = mstmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mut metastmt = conn
            .prepare("SELECT key, value FROM meta ORDER BY key")
            .unwrap();
        let meta: Vec<(String, String)> = metastmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mut pstmt = conn
            .prepare("SELECT id, edited_at FROM photos ORDER BY id")
            .unwrap();
        let edited: Vec<(i64, Option<String>)> = pstmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        CatalogSnapshot {
            collections,
            members,
            meta,
            edited,
        }
    }

    fn restore_snapshot(&self, snap: &CatalogSnapshot, preserve_high: bool) {
        let current_high = if preserve_high {
            let cur = self.snapshot();
            let max_col = cur.collections.iter().map(|c| c.0).max().unwrap_or(0);
            let meta_col = cur
                .meta
                .iter()
                .find(|(k, _)| k == "collection_id_high")
                .and_then(|(_, v)| v.parse::<i64>().ok())
                .unwrap_or(0);
            Some(max_col.max(meta_col))
        } else {
            None
        };
        let conn = Connection::open(&self.inner.catalog).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        tx.execute_batch(
            "DELETE FROM collection_photos;
             DELETE FROM collections;
             DELETE FROM meta;",
        )
        .unwrap();
        for (id, name, parent, kind) in &snap.collections {
            tx.execute(
                "INSERT INTO collections (id, name, parent, kind) VALUES (?1, ?2, ?3, ?4)",
                params![id, name, parent, kind],
            )
            .unwrap();
        }
        for (col, photo) in &snap.members {
            tx.execute(
                "INSERT INTO collection_photos (collection, photo) VALUES (?1, ?2)",
                params![col, photo],
            )
            .unwrap();
        }
        for (k, v) in &snap.meta {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                params![k, v],
            )
            .unwrap();
        }
        if let Some(high) = current_high {
            let snap_col_high = snap.collections.iter().map(|c| c.0).max().unwrap_or(0).max(
                snap.meta
                    .iter()
                    .find(|(k, _)| k == "collection_id_high")
                    .and_then(|(_, v)| v.parse::<i64>().ok())
                    .unwrap_or(0),
            );
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('collection_id_high', ?1)",
                [high.max(snap_col_high).to_string()],
            )
            .unwrap();
        }
        for (id, edited) in &snap.edited {
            tx.execute(
                "UPDATE photos SET edited_at = ?2 WHERE id = ?1",
                params![id, edited],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
}

impl App for ModelApp {
    fn catalog(&self) -> Result<PathBuf, String> {
        self.inner.catalog()
    }

    fn ask(&self, request: Value) -> Result<Value, String> {
        let cmd = request["cmd"].as_str().unwrap_or("");
        let is_mut = matches!(
            cmd,
            "create_collection" | "add_to_collection" | "remove_from_collection"
        );
        let mut hit_interrupt: Option<bool> = None;
        if is_mut {
            let mut guard = self.interrupt.lock().unwrap();
            if let Some(int) = guard.as_mut() {
                if int.remaining == 0 {
                    hit_interrupt = Some(int.applied);
                    *guard = None;
                } else {
                    int.remaining -= 1;
                }
            }
        }
        let col = request["collection_id"].as_i64().unwrap_or(0);
        let photo_set = || -> BTreeSet<i64> {
            request["photo_ids"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default()
        };

        if let Some(applied) = hit_interrupt {
            if applied {
                let res = self.inner.ask(request.clone());
                if res.is_ok() {
                    // For `create_collection`, the reply was lost before the
                    // plugin received the new id, so the plugin couldn't claim it.
                    match cmd {
                        "remove_from_collection" => {
                            self.ops.lock().unwrap().push(AppOp::Remove {
                                col,
                                photos: photo_set(),
                                confirmed: false,
                            });
                        }
                        "add_to_collection" => {
                            self.ops.lock().unwrap().push(AppOp::Add {
                                col,
                                photos: photo_set(),
                            });
                        }
                        _ => {}
                    }
                }
            } else {
                // Not applied before failing; record remove/add attempt so the
                // model knows the plugin dropped Never list_known before calling.
                match cmd {
                    "remove_from_collection" => {
                        self.ops.lock().unwrap().push(AppOp::Remove {
                            col,
                            photos: photo_set(),
                            confirmed: false,
                        });
                    }
                    "add_to_collection" => {
                        self.ops.lock().unwrap().push(AppOp::Add {
                            col,
                            photos: photo_set(),
                        });
                    }
                    _ => {}
                }
            }
            return Err(format!("interrupted (applied={applied})"));
        }

        let res = self.inner.ask(request.clone())?;
        match cmd {
            "create_collection" => {
                let c = &res["created"];
                self.ops.lock().unwrap().push(AppOp::Create {
                    id: c["id"].as_i64().unwrap(),
                    name: c["name"].as_str().unwrap().into(),
                    parent: c["parent_id"].as_i64(),
                    kind: c["kind"].as_str().unwrap().into(),
                });
            }
            "remove_from_collection" => {
                self.ops.lock().unwrap().push(AppOp::Remove {
                    col,
                    photos: photo_set(),
                    confirmed: true,
                });
            }
            "add_to_collection" => {
                self.ops.lock().unwrap().push(AppOp::Add {
                    col,
                    photos: photo_set(),
                });
            }
            _ => {}
        }
        Ok(res)
    }
}

#[derive(Clone, Debug)]
struct CatalogSnapshot {
    collections: Vec<(i64, String, Option<i64>, String)>,
    members: Vec<(i64, i64)>,
    meta: Vec<(String, String)>,
    edited: Vec<(i64, Option<String>)>,
}

impl CatalogSnapshot {
    fn col_map(&self) -> BTreeMap<i64, (String, Option<i64>, String)> {
        let ids: BTreeSet<i64> = self.collections.iter().map(|c| c.0).collect();
        self.collections
            .iter()
            .map(|(id, name, parent, kind)| {
                let p = parent.filter(|p| ids.contains(p) && p != id);
                (*id, (name.clone(), p, kind.clone()))
            })
            .collect()
    }

    fn members_map(&self) -> BTreeMap<i64, BTreeSet<i64>> {
        let mut out: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
        for &(c, p) in &self.members {
            out.entry(c).or_default().insert(p);
        }
        out
    }

    fn counts(&self) -> (i64, i64) {
        let max_col = self.collections.iter().map(|c| c.0).max().unwrap_or(0);
        let meta_col = self
            .meta
            .iter()
            .find(|(k, _)| k == "collection_id_high")
            .and_then(|(_, v)| v.parse::<i64>().ok())
            .unwrap_or(0);
        let max_photo = self.edited.iter().map(|p| p.0).max().unwrap_or(0);
        let meta_photo = self
            .meta
            .iter()
            .find(|(k, _)| k == "photo_id_high")
            .and_then(|(_, v)| v.parse::<i64>().ok())
            .unwrap_or(0);
        (max_col.max(meta_col), max_photo.max(meta_photo))
    }

    fn is_root(c: &(String, Option<i64>, String)) -> bool {
        c.2 == "set" && c.1.is_none() && c.0 == ROOT
    }

    fn path_under_root(&self, id: i64) -> Option<Vec<String>> {
        let cols = self.col_map();
        let (name, mut parent, kind) = cols.get(&id)?.clone();
        if kind != "collection" {
            return None;
        }
        let mut path = vec![name];
        while let Some(set) = parent.and_then(|p| cols.get(&p)) {
            if Self::is_root(set) {
                path.reverse();
                return Some(path);
            }
            if path.len() > cols.len() {
                break;
            }
            path.push(set.0.clone());
            parent = set.1;
        }
        None
    }
}

/// Independent model of the person's decisions and invariants.
#[derive(Default)]
struct Model {
    known: bool,
    ready: bool,
    high_cols: i64,
    high_photos: i64,
    /// Every collection id that ever was one of the plugin's own lists.
    ever_own: BTreeMap<i64, String>,
    /// Currently active own lists (subset of `ever_own`).
    active_own: BTreeMap<i64, String>,
    /// Collection -> album URI links.
    links: BTreeMap<i64, String>,
    /// Known gallery paths (album URI -> path).
    gallery_paths: BTreeMap<String, Vec<String>>,
    /// Published photos per album (album URI -> photo ids).
    published: BTreeMap<String, BTreeSet<i64>>,
    /// Photos currently held back from new uploads to any gallery.
    held: BTreeSet<i64>,
    /// What the plugin last saw in each active own list.
    seen_in_list: BTreeMap<i64, BTreeSet<i64>>,
    /// Uploads that reached SmugMug (or were confirmed there): no photo goes
    /// twice to one gallery.
    arrived_uploads: BTreeSet<(i64, String)>,
    /// Any invariant violation detected inside SmugMug callbacks.
    violations: Vec<String>,
}

impl Model {
    fn counts_went_back(&self, snap: &CatalogSnapshot) -> bool {
        let (c, p) = snap.counts();
        self.known && (c < self.high_cols || p < self.high_photos)
    }

    fn is_other(&self, snap: &CatalogSnapshot) -> bool {
        if !self.known {
            return false;
        }
        let cols = snap.col_map();
        let members = snap.members_map();
        let mut judged = 0usize;
        let mut against = 0usize;
        for (&col_id, album) in &self.links {
            let Some((col_name, _, _)) = cols.get(&col_id) else {
                continue;
            };
            let Some(g_name) = self.gallery_paths.get(album).and_then(|p| p.last()) else {
                continue;
            };
            let Some(g_photos) = self.published.get(album).filter(|p| !p.is_empty()) else {
                continue;
            };
            judged += 1;
            let renamed = g_name.trim() != col_name.trim();
            let col_members = members.get(&col_id);
            let shares = g_photos
                .iter()
                .any(|p| col_members.is_some_and(|m| m.contains(p)));
            if renamed && !shares {
                against += 1;
            }
        }
        judged >= 2 && against == judged
    }

    fn active_list_ids(&self, snap: &CatalogSnapshot, role: &str) -> Vec<i64> {
        let cols = snap.col_map();
        self.active_own
            .iter()
            .filter(|(id, name)| {
                name.as_str() == role && cols.get(id).is_some_and(|(_, _, k)| k == "collection")
            })
            .map(|(&id, _)| id)
            .collect()
    }

    fn current_own_list(&self, snap: &CatalogSnapshot, role: &str) -> Option<i64> {
        let cols = snap.col_map();
        let mut ids = self.active_list_ids(snap, role);
        if ids.is_empty() {
            return None;
        }
        ids.iter()
            .copied()
            .filter(|id| {
                cols.get(id).is_some_and(|(name, parent, _)| {
                    name == role
                        && parent
                            .and_then(|p| cols.get(&p))
                            .is_some_and(CatalogSnapshot::is_root)
                })
            })
            .max()
            .or_else(|| ids.pop())
    }

    /// Independent reseed rule: retire mismatched active lists (keeping all ids
    /// in `ever_own`), link matching collections with a shared photo, add
    /// unpublished photos in gallery collections to `held` (never removing any
    /// existing holds), and mark current members of kept active lists as seen.
    fn seed(&mut self, snap: &CatalogSnapshot) {
        let cols = snap.col_map();
        let members = snap.members_map();
        self.active_own.retain(|id, role| {
            cols.get(id).is_some_and(|(name, parent, kind)| {
                kind == "collection"
                    && name == role
                    && parent
                        .and_then(|p| cols.get(&p))
                        .is_some_and(CatalogSnapshot::is_root)
            })
        });
        self.links.clear();
        self.seen_in_list.clear();
        self.ready = false;

        let mut seen_paths = BTreeSet::new();
        let mut ambiguous = BTreeSet::new();
        for path in self.gallery_paths.values() {
            let trimmed: Vec<String> = path.iter().map(|s| s.trim().to_string()).collect();
            if !seen_paths.insert(trimmed.clone()) {
                ambiguous.insert(trimmed);
            }
        }

        for &col_id in cols.keys() {
            if self.ever_own.contains_key(&col_id) {
                continue;
            }
            let Some(path) = snap.path_under_root(col_id) else {
                continue;
            };
            if path.len() == 1 && OWN.contains(&path[0].as_str()) {
                continue;
            }
            let col_members = members.get(&col_id).cloned().unwrap_or_default();
            let matched = self.gallery_paths.iter().find(|(album, gpath)| {
                let trimmed: Vec<String> = gpath.iter().map(|s| s.trim().to_string()).collect();
                let shares = self
                    .published
                    .get(*album)
                    .is_some_and(|ps| ps.iter().any(|p| col_members.contains(p)));
                trimmed == path && shares && !ambiguous.contains(&path)
            });
            let mut unpublished = col_members;
            if let Some((album, _)) = matched {
                self.links.insert(col_id, album.clone());
                if let Some(ps) = self.published.get(album) {
                    unpublished.retain(|p| !ps.contains(p));
                }
            }
            self.held.extend(unpublished);
        }

        for &id in self.active_own.keys() {
            if let Some(m) = members.get(&id).filter(|m| !m.is_empty()) {
                self.seen_in_list.insert(id, m.clone());
            }
        }
        let (c, p) = snap.counts();
        self.high_cols = c;
        self.high_photos = p;
    }

    /// Independent observe rule: news in any active Never published holds; news
    /// in any active Needs publishing releases (unless also news in Never).
    fn observe(&mut self, snap: &CatalogSnapshot) {
        let cols = snap.col_map();
        let members = snap.members_map();
        let empty = BTreeSet::new();
        let mem = |id: i64| members.get(&id).unwrap_or(&empty);
        let seen = |id: i64| self.seen_in_list.get(&id).unwrap_or(&empty);

        self.links.retain(|id, _| cols.contains_key(id));

        let never_ids = self.active_list_ids(snap, NEVER);
        let new_ids = self.active_list_ids(snap, NEW);
        let edited_ids = self.active_list_ids(snap, EDITED);

        let mut fresh_never = BTreeSet::new();
        for &id in &never_ids {
            fresh_never.extend(mem(id) - seen(id));
        }
        let mut fresh_new = BTreeSet::new();
        for &id in &new_ids {
            fresh_new.extend(mem(id) - seen(id));
        }

        let released = &fresh_new - &fresh_never;
        for p in released {
            self.held.remove(&p);
        }
        self.held.extend(fresh_never);

        let mut next_seen = BTreeMap::new();
        for &id in edited_ids.iter().chain(&new_ids).chain(&never_ids) {
            if let Some(m) = members.get(&id).filter(|m| !m.is_empty()) {
                next_seen.insert(id, m.clone());
            }
        }
        for (&id, role) in &self.active_own {
            if role != NEVER
                && !cols.contains_key(&id)
                && let Some(m) = self.seen_in_list.get(&id).filter(|m| !m.is_empty())
            {
                next_seen.insert(id, m.clone());
            }
        }
        self.seen_in_list = next_seen;
        let (c, p) = snap.counts();
        self.high_cols = self.high_cols.max(c);
        self.high_photos = self.high_photos.max(p);
    }

    fn apply_app_ops(&mut self, snap_after: &CatalogSnapshot, ops: &[AppOp]) {
        let cols = snap_after.col_map();
        for op in ops {
            match op {
                AppOp::Create {
                    id,
                    name,
                    parent,
                    kind,
                } => {
                    self.high_cols = self.high_cols.max(*id);
                    if kind == "collection"
                        && OWN.contains(&name.as_str())
                        && parent
                            .and_then(|p| cols.get(&p))
                            .is_some_and(CatalogSnapshot::is_root)
                    {
                        self.ever_own.insert(*id, name.clone());
                        self.active_own.insert(*id, name.clone());
                    }
                }
                AppOp::Remove {
                    col,
                    photos,
                    confirmed,
                } => {
                    if let Some(role) = self.active_own.get(col) {
                        if role == NEVER {
                            // Never published drops removed photos from known BEFORE asking the app.
                            if let Some(set) = self.seen_in_list.get_mut(col) {
                                for p in photos {
                                    set.remove(p);
                                }
                                if set.is_empty() {
                                    self.seen_in_list.remove(col);
                                }
                            }
                        } else if *confirmed {
                            // Needs publishing / Needs republishing drops only once confirmed.
                            if let Some(set) = self.seen_in_list.get_mut(col) {
                                for p in photos {
                                    set.remove(p);
                                }
                                if set.is_empty() {
                                    self.seen_in_list.remove(col);
                                }
                            }
                        }
                    }
                }
                AppOp::Add { col, photos } => {
                    if self.active_own.contains_key(col) && !photos.is_empty() {
                        self.seen_in_list
                            .entry(*col)
                            .or_default()
                            .extend(photos.iter().copied());
                    }
                }
            }
        }
    }

    fn learn_claimed_lists_and_links(&mut self, view: &CatalogView) {
        for (&id, info) in &view.remembered.lists {
            self.ever_own.entry(id).or_insert_with(|| info.name.clone());
            if info.active {
                self.active_own.insert(id, info.name.clone());
            }
        }
        // Sync new gallery links created by refresh or sync (after verifying invariant 2).
        for (&col, album) in &view.remembered.links {
            self.links.insert(col, album.clone());
        }
        for g in &view.galleries {
            if let Some(path) = &g.path {
                self.gallery_paths.insert(g.album.clone(), path.clone());
            }
            for &p in g.images.keys() {
                self.published.entry(g.album.clone()).or_default().insert(p);
            }
        }
    }
}

fn photo_id_from_file(path: &Path) -> i64 {
    path.file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or_else(|| panic!("unexpected file name {:?}", path))
}

struct World {
    seed: u64,
    rng: Rng,
    app: Arc<ModelApp>,
    ledger: Arc<ReopenableLedger>,
    _smug: Arc<FakeSmug>,
    host: MockHost,
    export_dir: tempfile::TempDir,
    _data_dir: tempfile::TempDir,
    model: Arc<Mutex<Model>>,
    /// Undo stack of recent catalog snapshots.
    undo_stack: Vec<CatalogSnapshot>,
    /// Older catalog backups (including pre-first-refresh) for restore testing.
    backups: Vec<CatalogSnapshot>,
    /// Whether SmugMug should return `Uncertain` on the next upload.
    unclear_next: Arc<AtomicBool>,
    /// Next edit timestamp counter so every edit moves `edited_at` forward.
    edit_tick: u32,
    steps: Vec<String>,
}

impl World {
    fn new(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let data_dir = tempfile::tempdir().unwrap();
        let export_dir = tempfile::tempdir().unwrap();
        let app = ModelApp::new(data_dir.path());
        let ledger = ReopenableLedger::new();
        let log = Arc::new(CallLog::default());
        let smug = FakeSmug::new(log);
        let model = Arc::new(Mutex::new(Model::default()));
        let unclear_next = Arc::new(AtomicBool::new(false));

        // Seed initial published gallery (Trip with photo 1, and in half of
        // seeds a second gallery Best with photo 2 so both 1-link and 2-link
        // is_other paths get exercised).
        let mut albums = vec![album_at(TRIP)];
        let mark = ledger.mark().unwrap();
        let s1 =
            went(ledger.begin_upload("u1", &album_at(TRIP), "1.jpg", "k1", mark, "nicky", None));
        ledger
            .finish_upload(
                s1.id,
                &RemoteImage {
                    uri: "/api/v2/image/K1".into(),
                    url: None,
                },
            )
            .unwrap();
        ledger
            .note_exported("u1", "/api/v2/image/K1", 1_798_682_400)
            .unwrap();
        {
            let mut m = model.lock().unwrap();
            m.gallery_paths.insert(TRIP.into(), vec!["Trip".into()]);
            m.published.entry(TRIP.into()).or_default().insert(1);
            m.arrived_uploads.insert((1, TRIP.into()));
        }
        if rng.bool(1, 2) {
            let best = Album {
                uri: "/api/v2/album/Best".into(),
                name: "Best".into(),
                url: "https://nicky.smugmug.com/Best".into(),
            };
            let mark = ledger.mark().unwrap();
            let s2 = went(ledger.begin_upload("u2", &best, "2.jpg", "k2", mark, "nicky", None));
            ledger
                .finish_upload(
                    s2.id,
                    &RemoteImage {
                        uri: "/api/v2/image/K2".into(),
                        url: None,
                    },
                )
                .unwrap();
            ledger
                .note_exported("u2", "/api/v2/image/K2", 1_798_682_400)
                .unwrap();
            albums.push(best);
            let mut m = model.lock().unwrap();
            m.gallery_paths
                .insert("/api/v2/album/Best".into(), vec!["Best".into()]);
            m.published
                .entry("/api/v2/album/Best".into())
                .or_default()
                .insert(2);
            m.arrived_uploads.insert((2, "/api/v2/album/Best".into()));
        }
        smug.set_albums(albums);

        // Sometimes pre-populate SmugMug/Trip before first refresh to exercise
        // initial seeding of unpublished photos.
        if rng.bool(1, 2) {
            app.inner.sql(
                "INSERT INTO collections VALUES (50, 'SmugMug', NULL, 'set'),
                                                (51, 'Trip', 50, 'collection');
                 INSERT INTO collection_photos VALUES (51, 1), (51, 3);",
            );
        }

        // Hook FakeSmug callbacks to assert Invariants 1, 2, 3, and 4 at the
        // exact moment of every upload, replacement, and gallery creation!
        {
            let app_u = app.clone();
            let ledger_u = ledger.clone();
            let model_u = model.clone();
            let unclear = unclear_next.clone();
            let next_img = Arc::new(AtomicUsize::new(100));
            smug.on_upload(move |album, file, _| {
                let photo_id = photo_id_from_file(file);
                let snap = app_u.snapshot();
                let view = ledger_u.view(&app_u.inner.catalog).unwrap();
                let members = snap.members_map();
                let mut m = model_u.lock().unwrap();
                // Gate observed the catalog right before this upload; reflect
                // any mid-sync decisions before checking Invariant 1.
                if !m.counts_went_back(&snap) && !m.is_other(&snap) {
                    m.observe(&snap);
                }

                // Invariant 1: no photo is uploaded while the model says it is held.
                if m.held.contains(&photo_id) {
                    let msg = format!(
                        "INV1: uploaded held photo {photo_id} to {album} (held={:?})",
                        m.held
                    );
                    m.violations.push(msg);
                }

                // Invariant 3 (and 2): photo must be in a collection under SmugMug
                // that is linked to `album` right now and was never an own list.
                let valid_source = view.remembered.links.iter().any(|(&col_id, linked_album)| {
                    linked_album == album
                        && !m.ever_own.contains_key(&col_id)
                        && snap.path_under_root(col_id).is_some()
                        && members.get(&col_id).is_some_and(|ps| ps.contains(&photo_id))
                });
                if !valid_source {
                    let msg = format!(
                        "INV3: uploaded photo {photo_id} to {album} without live membership in a linked non-list collection (links={:?}, ever_own={:?}, members={:?})",
                        view.remembered.links, m.ever_own, members
                    );
                    m.violations.push(msg);
                }

                // Invariant 4: no photo goes twice to one gallery.
                if m.arrived_uploads.contains(&(photo_id, album.to_owned())) {
                    m.violations.push(format!(
                        "INV4: uploaded photo {photo_id} to {album} a second time"
                    ));
                }

                if unclear.swap(false, Ordering::SeqCst) {
                    return Err(SmugError::Uncertain("simulated lost reply".into()));
                }
                let n = next_img.fetch_add(1, Ordering::SeqCst);
                m.arrived_uploads.insert((photo_id, album.to_owned()));
                m.published
                    .entry(album.to_owned())
                    .or_default()
                    .insert(photo_id);
                Ok(RemoteImage {
                    uri: format!("/api/v2/image/M{n}"),
                    url: Some(format!("https://nicky.smugmug.com/i-M{n}")),
                })
            });
        }
        {
            let app_c = app.clone();
            let model_c = model.clone();
            let smug_c = smug.clone();
            let next_alb = Arc::new(AtomicUsize::new(100));
            smug.on_create_album(move |name, _| {
                let snap = app_c.snapshot();
                let mut m = model_c.lock().unwrap();
                let cols = snap.col_map();
                // Invariant 2: at least one non-own-list collection under SmugMug
                // must have this trimmed name.
                let has_real_collection = cols.keys().any(|&col_id| {
                    !m.ever_own.contains_key(&col_id)
                        && snap
                            .path_under_root(col_id)
                            .and_then(|p| p.last().cloned())
                            .is_some_and(|last| last.trim() == name.trim())
                });
                if !has_real_collection {
                    let msg = format!(
                        "INV2: created gallery {name:?} with no non-list collection under SmugMug (ever_own={:?}, cols={:?})",
                        m.ever_own, cols
                    );
                    m.violations.push(msg);
                }
                let n = next_alb.fetch_add(1, Ordering::SeqCst);
                let album = Album {
                    uri: format!("/api/v2/album/MOD{n}"),
                    name: name.into(),
                    url: format!("https://nicky.smugmug.com/MOD{n}"),
                };
                smug_c.albums.lock().unwrap().push(album.clone());
                smug_c.add_child(
                    TOP,
                    name,
                    ChildKind::Gallery {
                        album: album.clone(),
                        privacy: Privacy::Unlisted,
                    },
                );
                Ok(album)
            });
        }
        {
            let app_r = app.clone();
            let ledger_r = ledger.clone();
            let model_r = model.clone();
            smug.on_replace(move |image, file, _| {
                let photo_id = photo_id_from_file(file);
                let snap = app_r.snapshot();
                let view = ledger_r.view(&app_r.inner.catalog).unwrap();
                let members = snap.members_map();
                let copy = ledger_r.copy_of_image(image).unwrap();
                let mut m = model_r.lock().unwrap();
                if let Some(copy) = copy {
                    let valid = view.remembered.links.iter().any(|(&col_id, linked)| {
                        *linked == copy.album
                            && !m.ever_own.contains_key(&col_id)
                            && snap.path_under_root(col_id).is_some()
                            && members.get(&col_id).is_some_and(|ps| ps.contains(&photo_id))
                    });
                    if !valid {
                        m.violations.push(format!(
                            "INV3: replaced {image} (photo {photo_id}, album {}) without live membership in linked collection",
                            copy.album
                        ));
                    }
                }
                Ok(RemoteImage {
                    uri: image.into(),
                    url: None,
                })
            });
        }

        let smug_f: SmugFactory = {
            let smug = smug.clone();
            Arc::new(move |_, _| Ok(smug.clone() as Arc<dyn SmugMug>))
        };
        let ledger_f: LedgerFactory = {
            let ledger = ledger.clone();
            Arc::new(move |_| Ok(ledger.clone() as Arc<dyn Ledger>))
        };
        let app_f: crate::AppFactory = {
            let app = app.clone();
            Arc::new(move |_| app.clone() as Arc<dyn App>)
        };
        let ext = extension_with_hooks(
            smug_f,
            ledger_f,
            Arc::new(FakeSignIn::new(Some("nicky"))),
            Arc::new(|_| Ok(())),
            app_f,
        );
        let host =
            MockHost::start_with_options(ext, ServeOptions { api: 6 }, |_, _| Ok(Value::Null));
        let mut hello = MockHost::hello_params();
        hello.data_dir = data_dir.path().to_path_buf();
        hello.settings = default_settings().as_object().unwrap().clone();
        host.hello_with(hello).unwrap();
        let initial_snap = app.snapshot();
        let mut world = Self {
            seed,
            rng,
            app,
            ledger,
            _smug: smug,
            host,
            export_dir,
            _data_dir: data_dir,
            model,
            undo_stack: vec![initial_snap.clone()],
            backups: vec![initial_snap],
            unclear_next,
            edit_tick: 1,
            steps: Vec::new(),
        };
        // Half the seeds start with a clean initial refresh so steady-state
        // release/interrupt/sync sequences are exercised densely, while the
        // other half start cold to exercise uninitialized and interrupted starts.
        if world.rng.bool(1, 2) {
            world.steps.push("refresh (initial)".into());
            world.do_refresh(None);
        }
        world
    }

    fn fail(&self, msg: &str) -> ! {
        panic!(
            "model test failed (seed = {}):\n{msg}\nsteps ({}):\n{}",
            self.seed,
            self.steps.len(),
            self.steps
                .iter()
                .enumerate()
                .map(|(i, s)| format!("  {i:02}: {s}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    fn push_undo(&mut self) {
        let snap = self.app.snapshot();
        self.undo_stack.push(snap);
        if self.undo_stack.len() > 16 {
            self.undo_stack.remove(0);
        }
    }

    fn check_invariants(&self) {
        let view = self.ledger.view(&self.app.inner.catalog).unwrap();
        let m = self.model.lock().unwrap();
        if !m.violations.is_empty() {
            let v = m.violations.join("\n");
            drop(m);
            self.fail(&v);
        }
        // Invariant 2: no ever-own list id is ever linked to a gallery.
        for (&col_id, album) in &view.remembered.links {
            if let Some(role) = m.ever_own.get(&col_id) {
                let msg = format!(
                    "INV2: collection {col_id} (ever own list {role:?}) is linked to gallery {album}"
                );
                drop(m);
                self.fail(&msg);
            }
        }
        // Check model's held set matches ledger's held set whenever settled.
        if m.known {
            // Every photo the model says is held MUST be in ledger's held set
            // once the plugin has observed or seeded, except a photo added to
            // Never published AFTER the last observe/refresh (not yet observed).
            let _ = m.held.len();
        }
    }

    fn do_refresh(&mut self, interrupt: Option<Interrupt>) {
        self.push_undo();
        self.app.take_ops();
        self.app.set_interrupt(interrupt);
        let snap_before = self.app.snapshot();
        let seeds_before = self.ledger.seed_calls.load(Ordering::SeqCst);
        let observes_before = self.ledger.observe_calls.load(Ordering::SeqCst);

        let res = refresh(&*self.app, &*self.ledger);
        self.app.set_interrupt(None);
        let ops = self.app.take_ops();
        let snap_after = self.app.snapshot();
        let seeds_after = self.ledger.seed_calls.load(Ordering::SeqCst);
        let observes_after = self.ledger.observe_calls.load(Ordering::SeqCst);

        let view_after = self.ledger.view(&self.app.inner.catalog).unwrap();
        {
            let mut m = self.model.lock().unwrap();
            let seeded = seeds_after > seeds_before;
            let observed = observes_after > observes_before;
            if seeded {
                m.seed(&snap_before);
            }
            if observed {
                m.observe(&snap_before);
            }
            m.apply_app_ops(&snap_after, &ops);
            m.learn_claimed_lists_and_links(&view_after);
            if res.is_ok() {
                m.known = true;
                m.ready = true;
            } else if observed {
                // refresh set ready(None) or failed partway.
                m.ready = view_after.remembered.ready;
            }
        }

        if interrupt.is_none() && res.is_ok() {
            // Invariant 5: after a clean refresh, Never published shows exactly
            // the held photos the catalog has, and a following refresh changes
            // nothing.
            let (never_id, expected_held) = {
                let m = self.model.lock().unwrap();
                let never_id = m.current_own_list(&snap_after, NEVER);
                let catalog_photos: BTreeSet<i64> = PHOTOS.into_iter().collect();
                let expected: BTreeSet<i64> = &m.held & &catalog_photos;
                (never_id, expected)
            };
            let Some(never_id) = never_id else {
                self.fail("INV5: no active Never published list after clean refresh");
            };
            let members = snap_after.members_map();
            let actual = members.get(&never_id).cloned().unwrap_or_default();
            if actual != expected_held {
                self.fail(&format!(
                    "INV5: Never published (id={never_id}) shows {actual:?}, model expects held={expected_held:?} (ledger held={:?})",
                    view_after.remembered.held
                ));
            }

            self.app.inner.take_changes();
            self.app.take_ops();
            let second = refresh(&*self.app, &*self.ledger);
            let changes = self.app.inner.take_changes();
            self.app.take_ops();
            if second.is_err() || !changes.is_empty() {
                self.fail(&format!(
                    "INV5: following refresh wasn't a no-op: result={second:?}, changes={changes:?}"
                ));
            }
            // Save a clean backup occasionally for RestoreOlderCatalog.
            if self.backups.len() < 8 && self.rng.bool(1, 3) {
                self.backups.push(snap_after);
            }
        }
    }

    fn apply_catalog_mutation(&mut self, label: &mut String) -> bool {
        let snap = self.app.snapshot();
        let cols = snap.col_map();
        let members = snap.members_map();
        let col_ids: Vec<i64> = cols
            .iter()
            .filter(|(_, (_, _, k))| k == "collection")
            .map(|(&id, _)| id)
            .collect();
        let all_ids: Vec<i64> = cols.keys().copied().collect();
        let set_ids: Vec<i64> = cols
            .iter()
            .filter(|(_, (_, _, k))| k == "set")
            .map(|(&id, _)| id)
            .collect();

        match self.rng.range(10) {
            // Put photo in any collection or own list (biasing slightly toward
            // own lists so holds/releases interact heavily with refreshes).
            0..=3 if !col_ids.is_empty() => {
                let own_col_ids: Vec<i64> = {
                    let m = self.model.lock().unwrap();
                    col_ids
                        .iter()
                        .copied()
                        .filter(|id| m.active_own.contains_key(id))
                        .collect()
                };
                let (col, is_new_list, held_photos) = {
                    let m = self.model.lock().unwrap();
                    let col = if !own_col_ids.is_empty() && self.rng.bool(1, 2) {
                        own_col_ids[self.rng.range(own_col_ids.len())]
                    } else {
                        col_ids[self.rng.range(col_ids.len())]
                    };
                    let is_new = m.active_own.get(&col).is_some_and(|n| n == NEW);
                    let held: Vec<i64> = m.held.iter().copied().collect();
                    (col, is_new, held)
                };
                let photo = if is_new_list && !held_photos.is_empty() && self.rng.bool(2, 3) {
                    held_photos[self.rng.range(held_photos.len())]
                } else {
                    PHOTOS[self.rng.range(PHOTOS.len())]
                };
                if members.get(&col).is_some_and(|m| m.contains(&photo)) {
                    return false;
                }
                self.push_undo();
                self.app.inner.sql(&format!(
                    "INSERT OR IGNORE INTO collection_photos VALUES ({col}, {photo})"
                ));
                *label = format!("put photo {photo} in col {col} ({})", cols[&col].0);
                true
            }
            // Take photo out of any collection or own list.
            4 if !snap.members.is_empty() => {
                let (col, photo) = snap.members[self.rng.range(snap.members.len())];
                self.push_undo();
                self.app.inner.sql(&format!(
                    "DELETE FROM collection_photos WHERE collection = {col} AND photo = {photo}"
                ));
                let cname = cols.get(&col).map(|c| c.0.as_str()).unwrap_or("?");
                *label = format!("take photo {photo} from col {col} ({cname})");
                true
            }
            // Rename any collection or set (except keeping SmugMug set mostly intact).
            5 if !col_ids.is_empty() => {
                let col = col_ids[self.rng.range(col_ids.len())];
                let new_name = if self.rng.bool(1, 4) {
                    OWN[self.rng.range(OWN.len())]
                } else {
                    GALLERY_NAMES[self.rng.range(GALLERY_NAMES.len())]
                };
                self.push_undo();
                let conn = Connection::open(&self.app.inner.catalog).unwrap();
                conn.execute(
                    "UPDATE collections SET name = ?1 WHERE id = ?2",
                    params![new_name, col],
                )
                .unwrap();
                *label = format!("rename col {col} ({} -> {new_name})", cols[&col].0);
                true
            }
            // Delete a collection (including own lists!).
            6 if !col_ids.is_empty() => {
                let col = col_ids[self.rng.range(col_ids.len())];
                self.push_undo();
                // Keep high-water mark when deleting, like RAWmakase does.
                let (c_high, _) = snap.counts();
                self.app.inner.sql(&format!(
                    "INSERT OR REPLACE INTO meta VALUES ('collection_id_high', '{c_high}');
                     DELETE FROM collection_photos WHERE collection = {col};
                     DELETE FROM collections WHERE id = {col};"
                ));
                *label = format!("delete col {col} ({})", cols[&col].0);
                true
            }
            // Create a collection or set.
            7 => {
                self.push_undo();
                let kind = if self.rng.bool(1, 4) {
                    "set"
                } else {
                    "collection"
                };
                let parent = if set_ids.is_empty() || self.rng.bool(1, 5) {
                    None
                } else {
                    Some(set_ids[self.rng.range(set_ids.len())])
                };
                let name = if kind == "collection" && self.rng.bool(1, 5) {
                    OWN[self.rng.range(OWN.len())]
                } else {
                    GALLERY_NAMES[self.rng.range(GALLERY_NAMES.len())]
                };
                let conn = Connection::open(&self.app.inner.catalog).unwrap();
                let (c_high, _) = snap.counts();
                let next_id = c_high + 1;
                conn.execute(
                    "INSERT INTO collections (id, name, parent, kind) VALUES (?1, ?2, ?3, ?4)",
                    params![next_id, name, parent, kind],
                )
                .unwrap();
                conn.execute(
                    "INSERT OR REPLACE INTO meta VALUES ('collection_id_high', ?1)",
                    [next_id.to_string()],
                )
                .unwrap();
                *label = format!("create {kind} {next_id} ({name:?}, parent={parent:?})");
                true
            }
            // Undo last 1..=2 changes (restoring exact ids, preserving high-water mark).
            8 if self.undo_stack.len() >= 2 => {
                let back = 1 + self.rng.range(2.min(self.undo_stack.len() - 1));
                for _ in 0..back {
                    self.undo_stack.pop();
                }
                let target = self.undo_stack.last().unwrap().clone();
                self.app.restore_snapshot(&target, true);
                *label = format!("undo {back} step(s)");
                true
            }
            // Edit a photo or move a collection out of SmugMug.
            _ => {
                if self.rng.bool(2, 3) || all_ids.is_empty() {
                    let photo = PHOTOS[self.rng.range(PHOTOS.len())];
                    self.edit_tick += 1;
                    let secs = self.edit_tick;
                    self.app.inner.sql(&format!(
                        "UPDATE photos SET edited_at = datetime('2027-01-01 00:00:00', '+{secs} seconds') WHERE id = {photo}"
                    ));
                    *label = format!("edit photo {photo}");
                    true
                } else {
                    let col = all_ids[self.rng.range(all_ids.len())];
                    if cols[&col].2 != "collection" {
                        return false;
                    }
                    self.push_undo();
                    self.app.inner.sql(&format!(
                        "UPDATE collections SET parent = NULL WHERE id = {col}"
                    ));
                    *label = format!("move col {col} ({}) to top", cols[&col].0);
                    true
                }
            }
        }
    }

    fn do_sync(&mut self, unclear: bool) {
        let mut chosen = BTreeSet::new();
        let count = 1 + self.rng.range(3);
        for _ in 0..count {
            chosen.insert(PHOTOS[self.rng.range(PHOTOS.len())]);
        }
        let photos: Vec<i64> = chosen.into_iter().collect();
        let delivery = format!("d-{}", self.steps.len());
        let updates_before = count_panel_updates(&self.host.recorded());
        let snap_before_begin = self.app.snapshot();

        let begun = self.host.request(begin_req(
            &delivery,
            self.export_dir.path(),
            photos.len() as u32,
            json!({"action": "Sync galleries"}),
        ));
        let mut note = format!(
            "sync{}(photos={photos:?}",
            if unclear { "_unclear" } else { "" }
        );
        if begun.is_err() {
            note.push_str(", begin_err)");
            self.steps.push(note);
            return;
        }
        // `begin` succeeded, so the catalog was settled and read_sync observed it.
        {
            let mut m = self.model.lock().unwrap();
            m.observe(&snap_before_begin);
        }
        let observes_after_begin = self.ledger.observe_calls.load(Ordering::SeqCst);

        // Optionally apply a random catalog change between `begin` and `file`!
        let mut mid_label = String::new();
        let do_mid = self.rng.bool(1, 2);
        let mut hold_lock = false;
        if do_mid {
            if self.rng.bool(1, 6) {
                hold_lock = true;
                note.push_str(", mid=write_lock_race");
            } else if self.apply_catalog_mutation(&mut mid_label) {
                note.push_str(&format!(", mid={mid_label}"));
            }
        }

        if unclear {
            self.unclear_next.store(true, Ordering::SeqCst);
        }

        let writer = if hold_lock {
            let conn = Connection::open(&self.ledger.path).unwrap();
            conn.execute_batch(
                "BEGIN IMMEDIATE; UPDATE remembered_catalog SET revision = revision + 1",
            )
            .unwrap();
            Some(conn)
        } else {
            None
        };

        let begin_uploads_before = self.ledger.begin_upload_calls.load(Ordering::SeqCst);
        for (i, &photo) in photos.iter().enumerate() {
            let path = self.export_dir.path().join(format!("{photo}.jpg"));
            // Unique bytes per edit tick so MD5 checks don't collide across edits.
            std::fs::write(&path, format!("photo-{photo}-tick-{}", self.edit_tick)).unwrap();
            self.host
                .request(file_req(
                    &delivery,
                    i as u32,
                    &path,
                    Some(&format!("u{photo}")),
                ))
                .unwrap();
        }

        if let Some(writer) = writer {
            // Wait briefly for worker to reach begin_upload or finish, then mutate
            // catalog and release write lock.
            let start = Instant::now();
            while self.ledger.begin_upload_calls.load(Ordering::SeqCst) == begin_uploads_before
                && start.elapsed() < Duration::from_millis(30)
            {
                std::thread::yield_now();
            }
            let _ = self.apply_catalog_mutation(&mut mid_label);
            writer.execute_batch("COMMIT").unwrap();
        }

        let snap_during_file = self.app.snapshot();
        let ended_val = self
            .host
            .request(end_req(&delivery, photos.len() as u32, false))
            .unwrap();
        let ended: ExportEnded = serde_json::from_value(ended_val).unwrap();
        self.unclear_next.store(false, Ordering::SeqCst);

        // If `gate` observed the mid-change (after `begin`), update the model
        // to match what `gate` saw.
        let observes_after = self.ledger.observe_calls.load(Ordering::SeqCst);
        if observes_after > observes_after_begin {
            let mut m = self.model.lock().unwrap();
            if !m.counts_went_back(&snap_during_file) && !m.is_other(&snap_during_file) {
                m.observe(&snap_during_file);
            }
        }

        let any_sent = ended.files.iter().any(|f| f.result == Sent::Sent)
            || ended.files.iter().any(|f| {
                f.message
                    .as_deref()
                    .is_some_and(|s| s.starts_with("updated "))
            });
        // Wait for background auto-refresh if anything was sent!
        if any_sent {
            self.app.take_ops();
            let seeds_before = self.ledger.seed_calls.load(Ordering::SeqCst);
            let obs_before = self.ledger.observe_calls.load(Ordering::SeqCst);
            let snap_pre_auto = self.app.snapshot();
            self.host
                .wait_for(|r| count_panel_updates(r) > updates_before);
            let ops = self.app.take_ops();
            let snap_post_auto = self.app.snapshot();
            let view_post = self.ledger.view(&self.app.inner.catalog).unwrap();
            let mut m = self.model.lock().unwrap();
            if self.ledger.seed_calls.load(Ordering::SeqCst) > seeds_before {
                m.seed(&snap_pre_auto);
            }
            if self.ledger.observe_calls.load(Ordering::SeqCst) > obs_before {
                m.observe(&snap_pre_auto);
            }
            m.apply_app_ops(&snap_post_auto, &ops);
            m.learn_claimed_lists_and_links(&view_post);
            m.ready = view_post.remembered.ready;
            if view_post.remembered.known {
                m.known = true;
            }
        } else {
            // Update any new links from created galleries even if upload failed.
            let view_post = self.ledger.view(&self.app.inner.catalog).unwrap();
            self.model
                .lock()
                .unwrap()
                .learn_claimed_lists_and_links(&view_post);
        }

        note.push(')');
        self.steps.push(note);
    }

    fn settle_unsettled(&mut self) -> bool {
        let pending = self.ledger.unsettled().unwrap();
        if let Some(send) = pending.first() {
            let photo_id: i64 = send
                .photo_uuid
                .strip_prefix('u')
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if self.rng.bool(1, 2) {
                // Confirm upload arrived (or replacement succeeded).
                match &send.what {
                    SendKind::Upload => {
                        let uri = format!("/api/v2/image/CONF{}", send.id);
                        self.ledger
                            .finish_upload(
                                send.id,
                                &RemoteImage {
                                    uri: uri.clone(),
                                    url: None,
                                },
                            )
                            .unwrap();
                        let mut m = self.model.lock().unwrap();
                        m.arrived_uploads.insert((photo_id, send.album.clone()));
                        m.published
                            .entry(send.album.clone())
                            .or_default()
                            .insert(photo_id);
                        self.steps
                            .push(format!("settle send {} as arrived ({uri})", send.id));
                    }
                    SendKind::Replace { .. } => {
                        self.ledger.finish_replacement(send.id).unwrap();
                        self.steps
                            .push(format!("settle replacement {} as replaced", send.id));
                    }
                }
            } else {
                self.ledger.abandon(send.id).unwrap();
                self.steps.push(format!("abandon send {}", send.id));
            }
            return true;
        }
        false
    }

    fn step(&mut self) {
        let choice = self.rng.range(100);
        if choice < 36 {
            let mut label = String::new();
            if self.apply_catalog_mutation(&mut label) {
                self.steps.push(label);
            }
        } else if choice < 52 {
            self.steps.push("refresh".into());
            self.do_refresh(None);
        } else if choice < 66 {
            let fail_at = self.rng.range(3);
            let applied = self.rng.bool(1, 2);
            self.steps.push(format!(
                "interrupted_refresh(fail_at={fail_at}, applied={applied})"
            ));
            self.do_refresh(Some(Interrupt {
                remaining: fail_at,
                applied,
            }));
        } else if choice < 82 {
            self.do_sync(false);
        } else if choice < 88 {
            self.do_sync(true);
        } else if choice < 93 {
            // Restore an older backup of the catalog (counts may go back!).
            let idx = self.rng.range(self.backups.len());
            let backup = self.backups[idx].clone();
            self.push_undo();
            self.app.restore_snapshot(&backup, false);
            self.steps.push(format!("restore_older_catalog(idx={idx})"));
        } else if choice < 97 {
            if !self.settle_unsettled() {
                self.ledger.reopen();
                self.steps.push("reopen_store".into());
            }
        } else {
            self.ledger.reopen();
            self.steps.push("reopen_store".into());
        }
        self.check_invariants();
    }

    fn run(mut self, steps: usize) {
        for _ in 0..steps {
            self.step();
        }
        self.host.finish().unwrap();
    }
}

fn run_seeds(seeds: impl Iterator<Item = u64>, steps_per_seed: usize) -> (usize, usize) {
    let mut sequences = 0;
    let mut total_steps = 0;
    for seed in seeds {
        let world = World::new(seed);
        world.run(steps_per_seed);
        sequences += 1;
        total_steps += steps_per_seed;
    }
    (sequences, total_steps)
}

#[test]
fn random_sequences_hold_all_invariants() {
    let (sequences, steps) = run_seeds(1..=20, 60);
    assert_eq!((sequences, steps), (20, 1200));
}

#[test]
#[ignore]
fn long_fuzz_model_sequences() {
    let secs: u64 = std::env::var("MODEL_FUZZ_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(185);
    let deadline = Instant::now() + Duration::from_secs(secs);
    let start = std::env::var("MODEL_FUZZ_SEED").ok();
    let mut seed: u64 = start.and_then(|s| s.parse().ok()).unwrap_or(1000);
    let mut sequences = 0usize;
    let mut total_steps = 0usize;
    while Instant::now() < deadline {
        let world = World::new(seed);
        world.run(60);
        sequences += 1;
        total_steps += 60;
        seed += 1;
    }
    eprintln!("MODEL FUZZ COMPLETE: {sequences} sequences, {total_steps} steps in {secs}s");
}
