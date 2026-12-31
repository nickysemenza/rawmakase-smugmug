//! Independent-oracle model test running seeded sequences of catalog edits,
//! manual marks, top-level collections, catalog file renames, Undo, backup
//! restores that hand out collection ids again, clean and interrupted
//! refreshes, Sync galleries (with mid-changes, lock races, and unclear
//! replies), Add to gallery, doubt resolution via the panel, and store reopens.
use super::collections::{FakeApp, TRIP};
use super::*;
use crate::collections::{App, refresh};
use crate::plan::{EDITED, NEVER, NEW, OWN, ROOT};
use crate::{LedgerFactory, SmugFactory};
use contract::SendKind;
use rusqlite::{Connection, params};

const PHOTOS: [i64; 6] = [1, 2, 3, 4, 5, 6];
const GALLERY_NAMES: [&str; 6] = ["Trip", "Best", "Friends", "Summer", "Archive", "Draft"];
const USER_TOP_NAMES: [&str; 3] = ["Desk", "Inbox", "Scratch"];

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

enum WriteEvent {
    Bump,
    Own,
    Ready,
}

type WriteHook = Arc<dyn Fn(WriteEvent) + Send + Sync>;

/// Real SQLite ledger that can be closed and reopened mid-sequence, notifying
/// callbacks at transaction commit points (without exposing any ledger state
/// to the oracle).
struct ReopenableLedger {
    path: PathBuf,
    store: Mutex<ledger::Store>,
    _dir: tempfile::TempDir,
    begin_upload_calls: AtomicUsize,
    on_commit_look: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    on_commit_write: Mutex<Option<WriteHook>>,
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
            begin_upload_calls: AtomicUsize::new(0),
            on_commit_look: Mutex::default(),
            on_commit_write: Mutex::default(),
        })
    }

    fn set_on_commit_look(&self, cb: impl Fn() + Send + Sync + 'static) {
        *self.on_commit_look.lock().unwrap() = Some(Arc::new(cb));
    }

    fn set_on_commit_write(&self, cb: impl Fn(WriteEvent) + Send + Sync + 'static) {
        *self.on_commit_write.lock().unwrap() = Some(Arc::new(cb));
    }

    fn fire_look(&self) {
        if let Some(cb) = self.on_commit_look.lock().unwrap().clone() {
            cb();
        }
    }

    fn fire_write(&self, event: WriteEvent) {
        if let Some(cb) = self.on_commit_write.lock().unwrap().clone() {
            cb(event);
        }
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
        link_names: &BTreeMap<i64, String>,
        held: &BTreeSet<i64>,
        gaps: &contract::Gaps,
        lists: &BTreeMap<i64, contract::OwnList>,
        list_known: &BTreeMap<i64, BTreeMap<i64, bool>>,
    ) -> Result<i64, LedgerError> {
        let res = self.with_store(|s| {
            s.seed(
                catalog,
                revision,
                fingerprint,
                links,
                link_names,
                held,
                gaps,
                lists,
                list_known,
            )
        });
        if res.is_ok() {
            self.fire_look();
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
            self.fire_look();
        }
        res
    }
    fn ready(
        &self,
        catalog: &CatalogId,
        revision: i64,
        finished: Option<&Placed>,
    ) -> Result<i64, LedgerError> {
        let res = self.with_store(|s| s.ready(catalog, revision, finished));
        if res.is_ok() {
            self.fire_write(if finished.is_some() {
                WriteEvent::Ready
            } else {
                WriteEvent::Bump
            });
        }
        res
    }
    fn placing(
        &self,
        catalog: &CatalogId,
        revision: i64,
        list: i64,
        photos: &BTreeMap<i64, bool>,
    ) -> Result<i64, LedgerError> {
        let res = self.with_store(|s| s.placing(catalog, revision, list, photos));
        if res.is_ok() {
            self.fire_write(WriteEvent::Bump);
        }
        res
    }
    fn own(
        &self,
        catalog: &CatalogId,
        revision: i64,
        name: &str,
        collection: i64,
    ) -> Result<i64, LedgerError> {
        let res = self.with_store(|s| s.own(catalog, revision, name, collection));
        if res.is_ok() {
            self.fire_write(WriteEvent::Own);
        }
        res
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
        let res = self.with_store(|s| {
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
        });
        if res.is_ok() {
            self.fire_write(WriteEvent::Bump);
        }
        res
    }
    fn resolve_list(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        new_name: Option<&str>,
    ) -> Result<i64, LedgerError> {
        self.with_store(|s| s.resolve_list(catalog, revision, fingerprint, collection, new_name))
    }
    fn resolve_link(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        new_name: Option<&str>,
        hold: &BTreeSet<i64>,
    ) -> Result<i64, LedgerError> {
        self.with_store(|s| {
            s.resolve_link(catalog, revision, fingerprint, collection, new_name, hold)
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

#[derive(Clone, Copy)]
struct Interrupt {
    remaining: usize,
    applied: bool,
}

#[derive(Clone, Debug)]
struct CatalogSnapshot {
    path: PathBuf,
    collections: Vec<(i64, String, Option<i64>, String)>,
    members: Vec<(i64, i64)>,
    meta: Vec<(String, String)>,
    edited: Vec<(i64, Option<String>)>,
    /// Logical identity of each numeric collection id in this snapshot.
    identities: BTreeMap<i64, u64>,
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

    fn in_root(&self, id: i64) -> bool {
        let cols = self.col_map();
        cols.get(&id).is_some_and(|(_, parent, kind)| {
            kind == "collection" && parent.and_then(|p| cols.get(&p)).is_some_and(Self::is_root)
        })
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

/// Independent oracle tracking logical collection identities, user actions,
/// and SmugMug replies — never reading links, lists, holds, or marks from
/// the real ledger.
struct Oracle {
    /// Whether an initial seed has happened on the current catalog.
    known: bool,
    /// Last-seen catalog path and high-water counts.
    last_path: PathBuf,
    high_cols: i64,
    high_photos: i64,
    /// Every numeric collection id ever created by the plugin as an own list
    /// in the current catalog (so `place` will never link it to a gallery).
    ever_list_col_ids: BTreeSet<i64>,
    /// Every logical identity that is or ever was one of the plugin's own lists,
    /// with the numeric col_id it had and its canonical role.
    ever_list: BTreeMap<u64, (i64, String)>,
    /// Currently active own list identities: `identity -> (role, remembered_name)`.
    active_list: BTreeMap<u64, (String, String)>,
    /// Plugin-created empty OWN collections whose reply was lost; if the plugin
    /// later uses them, they become active lists.
    unacked_own: BTreeMap<u64, String>,
    /// Logical identity -> (numeric col_id, SmugMug album URI, last-seen name).
    identity_album: BTreeMap<u64, (i64, String, String)>,
    /// Those that went away, by numeric id: `(identity, album, last-seen name)`.
    former: BTreeMap<i64, (u64, String, String)>,
    /// Every logical identity ever bound to a SmugMug album in this catalog,
    /// with the numeric id it had (handles restoring another backup of the same catalog).
    ever_album: BTreeMap<u64, (i64, String)>,
    /// Numeric collection ids whose link identity was replaced by a different
    /// collection identity after a restore (so the plugin may hold that gallery
    /// in doubt until the person answers or deletes the collection).
    reused_link_albums: BTreeMap<i64, String>,
    /// Known gallery paths (album URI -> path).
    gallery_paths: BTreeMap<String, Vec<String>>,
    /// Published photos per album (album URI -> photo ids).
    published: BTreeMap<String, BTreeSet<i64>>,
    /// Photos currently held back from Sync uploads.
    held: BTreeSet<i64>,
    /// Galleries that lacked a photo when first seen, and don't get it from Sync.
    gaps: BTreeSet<(i64, String)>,
    /// Photos manually marked by hand for republishing (kept until sent or
    /// explicitly taken out of a confirmed `Needs republishing` list).
    marked: BTreeSet<i64>,
    /// Per-identity known list membership (`photo -> confirmed`), tracked from
    /// user actions, plugin `AppOp`s, and observations.
    list_known: BTreeMap<u64, BTreeMap<i64, bool>>,
    /// Uploads that arrived at SmugMug (or were confirmed there).
    arrived_uploads: BTreeSet<(i64, String)>,
    /// Whether an `Add to gallery` export is currently running.
    in_add_to_gallery: bool,
    /// Photos currently being exported by `Sync galleries`.
    sync_photos: BTreeSet<i64>,
    /// Newly created albums when multiple identically-named unlinked
    /// collections under SmugMug had photos in `sync_photos`, resolved on first upload.
    pending_creates: BTreeMap<String, Vec<(i64, u64, Vec<String>)>>,
    /// Invariant violations recorded from callbacks.
    violations: Vec<String>,
    /// Whether `on_look` just reset as another catalog (so older backups belong
    /// to the previous catalog).
    reset_catalog: bool,
    /// Liveness counters.
    uploads: usize,
    replacements: usize,
    add_to_gallery_sends: usize,
    doubts_hit: usize,
}

impl Oracle {
    fn new(initial_path: PathBuf) -> Self {
        Self {
            known: false,
            last_path: initial_path,
            high_cols: 0,
            high_photos: 0,
            ever_list_col_ids: BTreeSet::new(),
            ever_list: BTreeMap::new(),
            active_list: BTreeMap::new(),
            unacked_own: BTreeMap::new(),
            identity_album: BTreeMap::new(),
            former: BTreeMap::new(),
            ever_album: BTreeMap::new(),
            reused_link_albums: BTreeMap::new(),
            gallery_paths: BTreeMap::new(),
            published: BTreeMap::new(),
            held: BTreeSet::new(),
            gaps: BTreeSet::new(),
            marked: BTreeSet::new(),
            list_known: BTreeMap::new(),
            arrived_uploads: BTreeSet::new(),
            in_add_to_gallery: false,
            sync_photos: BTreeSet::new(),
            pending_creates: BTreeMap::new(),
            violations: Vec::new(),
            reset_catalog: false,
            uploads: 0,
            replacements: 0,
            add_to_gallery_sends: 0,
            doubts_hit: 0,
        }
    }

    fn all_published(&self) -> BTreeSet<i64> {
        self.published.values().flatten().copied().collect()
    }

    fn list_is_itself(&self, snap: &CatalogSnapshot, col_id: i64, ident: u64) -> bool {
        let Some((_, seen)) = self.active_list.get(&ident) else {
            return false;
        };
        let cols = snap.col_map();
        snap.in_root(col_id) && cols.get(&col_id).is_some_and(|(name, _, _)| name == seen)
    }

    fn link_is_itself(&self, snap: &CatalogSnapshot, col_id: i64, ident: u64) -> bool {
        let Some((_, album, seen)) = self.identity_album.get(&ident) else {
            return false;
        };
        let cols = snap.col_map();
        let Some((name, _, kind)) = cols.get(&col_id) else {
            return false;
        };
        if kind != "collection" {
            return false;
        }
        if name == seen {
            return true;
        }
        let Some(g_photos) = self.published.get(album).filter(|p| !p.is_empty()) else {
            return false;
        };
        let members = snap.members_map();
        let present = g_photos
            .iter()
            .filter(|p| members.get(&col_id).is_some_and(|m| m.contains(p)))
            .count();
        present * 2 >= g_photos.len()
    }

    fn active_lists_for(&self, snap: &CatalogSnapshot, role: &str) -> Vec<(i64, u64)> {
        let mut out = Vec::new();
        for (&col_id, &ident) in &snap.identities {
            if let Some((r, _)) = self.active_list.get(&ident)
                && r == role
                && self.list_is_itself(snap, col_id, ident)
            {
                out.push((col_id, ident));
            }
        }
        out
    }

    fn current_own_list(&self, snap: &CatalogSnapshot, role: &str) -> Option<(i64, u64)> {
        let cols = snap.col_map();
        let mut ids = self.active_lists_for(snap, role);
        if ids.is_empty() {
            return None;
        }
        ids.iter()
            .copied()
            .filter(|(cid, _)| cols.get(cid).is_some_and(|(n, _, _)| n == role))
            .max_by_key(|(cid, _)| *cid)
            .or_else(|| ids.pop())
    }

    fn matches_moved_by_name(&self, snap: &CatalogSnapshot) -> bool {
        let cols = snap.col_map();
        for (&col_id, &ident) in &snap.identities {
            if self.list_is_itself(snap, col_id, ident) {
                return true;
            }
            if let Some((_, _, seen)) = self.identity_album.get(&ident)
                && !seen.is_empty()
                && cols
                    .get(&col_id)
                    .is_some_and(|(n, _, k)| k == "collection" && n == seen)
            {
                return true;
            }
        }
        false
    }

    /// Runs when the plugin commits a look (`seed` or `observe`) on `snap`.
    /// Decides independently whether this is initial seed, same-catalog move,
    /// unrelated catalog, restored catalog, or normal observe.
    fn on_look(&mut self, snap: &CatalogSnapshot) {
        let (c_high, p_high) = snap.counts();
        let path_changed = snap.path != self.last_path;
        let counts_back = self.known && (c_high < self.high_cols || p_high < self.high_photos);

        if !self.known {
            if path_changed {
                self.ever_list_col_ids.clear();
                self.ever_list.clear();
                self.active_list.clear();
                self.unacked_own.clear();
                self.identity_album.clear();
                self.former.clear();
                self.ever_album.clear();
                self.reused_link_albums.clear();
                self.list_known.clear();
                self.reset_catalog = true;
            }
            self.seed(snap);
            return;
        }
        if path_changed {
            if !counts_back {
                let cols = snap.col_map();
                let live_idents: BTreeSet<u64> = snap
                    .identities
                    .iter()
                    .filter(|(cid, _)| cols.contains_key(cid))
                    .map(|(_, &ident)| ident)
                    .collect();
                self.rebind_branch_identities(snap, &live_idents);
            }
            if !counts_back && self.matches_moved_by_name(snap) {
                self.last_path = snap.path.clone();
                // Same catalog after rename: fall through to normal observe!
            } else {
                // Another catalog: drop links, list_known, and remembered ids; keep holds & marks.
                self.known = false;
                self.ever_list_col_ids.clear();
                self.ever_list.clear();
                self.active_list.clear();
                self.unacked_own.clear();
                self.identity_album.clear();
                self.former.clear();
                self.ever_album.clear();
                self.reused_link_albums.clear();
                self.list_known.clear();
                self.reset_catalog = true;
                self.seed(snap);
                return;
            }
        }
        if counts_back {
            self.observe_restored(snap);
        } else {
            self.observe_normal(snap);
        }
    }

    fn seed(&mut self, snap: &CatalogSnapshot) {
        self.identity_album.clear();
        let keep_lists: BTreeSet<u64> = snap
            .identities
            .iter()
            .filter(|&(&cid, &ident)| self.list_is_itself(snap, cid, ident))
            .map(|(_, &ident)| ident)
            .collect();
        self.active_list
            .retain(|ident, _| keep_lists.contains(ident));
        let cols = snap.col_map();
        let members = snap.members_map();
        let mut seen_paths = BTreeSet::new();
        let mut ambiguous = BTreeSet::new();
        for path in self.gallery_paths.values() {
            let trimmed: Vec<String> = path.iter().map(|s| s.trim().to_string()).collect();
            if !seen_paths.insert(trimmed.clone()) {
                ambiguous.insert(trimmed);
            }
        }
        for &col_id in cols.keys() {
            let Some(&ident) = snap.identities.get(&col_id) else {
                continue;
            };
            if self.ever_list.contains_key(&ident) {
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
                let col_name = cols[&col_id].0.clone();
                self.identity_album
                    .insert(ident, (col_id, album.clone(), col_name));
                self.ever_album.insert(ident, (col_id, album.clone()));
                if let Some(ps) = self.published.get(album) {
                    unpublished.retain(|p| !ps.contains(p));
                }
                let gaps = unpublished.into_iter().map(|p| (p, album.clone()));
                self.gaps.extend(gaps);
            } else {
                self.held.extend(unpublished);
            }
        }
        self.list_known.clear();
        for (&col_id, &ident) in &snap.identities {
            if self.list_is_itself(snap, col_id, ident)
                && let Some(m) = members.get(&col_id).filter(|m| !m.is_empty())
            {
                self.list_known
                    .insert(ident, m.iter().map(|&p| (p, true)).collect());
            }
        }
        self.last_path = snap.path.clone();
        let (c, p) = snap.counts();
        self.high_cols = c;
        self.high_photos = p;
    }

    /// If restoring a backup from another branch brings back an identity that
    /// was legitimately bound to an album or own list at the exact same numeric
    /// id as an absent link/list for that album/role, restore it (moving
    /// ownership off the replaced branch's absent identity).
    fn rebind_branch_identities(&mut self, snap: &CatalogSnapshot, live_idents: &BTreeSet<u64>) {
        let absent_albums: BTreeMap<(i64, String), (u64, String)> = self
            .identity_album
            .iter()
            .filter(|(ident, _)| !live_idents.contains(ident))
            .map(|(&old, (cid, alb, seen))| ((*cid, alb.clone()), (old, seen.clone())))
            .collect();
        for (&col_id, &ident) in &snap.identities {
            if !self.identity_album.contains_key(&ident)
                && let Some((prev_col, alb)) = self.ever_album.get(&ident)
                && *prev_col == col_id
                && let Some((old, seen)) = absent_albums.get(&(col_id, alb.clone()))
            {
                self.identity_album.remove(old);
                self.identity_album
                    .insert(ident, (col_id, alb.clone(), seen.clone()));
            }
        }
        let absent_lists: BTreeMap<(i64, String), (u64, String)> = self
            .active_list
            .iter()
            .filter(|(ident, _)| !live_idents.contains(ident))
            .filter_map(|(&old, (role, seen))| {
                let (cid, _) = self.ever_list.get(&old)?;
                Some(((*cid, role.clone()), (old, seen.clone())))
            })
            .collect();
        for (&col_id, &ident) in &snap.identities {
            if !self.active_list.contains_key(&ident)
                && let Some((prev_col, role)) = self.ever_list.get(&ident)
                && *prev_col == col_id
                && let Some((old, seen)) = absent_lists.get(&(col_id, role.clone()))
            {
                self.active_list.remove(old);
                if let Some(k) = self.list_known.remove(old) {
                    self.list_known.insert(ident, k);
                }
                self.active_list.insert(ident, (role.clone(), seen.clone()));
            }
        }
    }

    fn observe_restored(&mut self, snap: &CatalogSnapshot) {
        let cols = snap.col_map();
        let members = snap.members_map();
        let live_idents: BTreeSet<u64> = snap
            .identities
            .iter()
            .filter(|(cid, _)| cols.contains_key(cid))
            .map(|(_, &ident)| ident)
            .collect();

        self.rebind_branch_identities(snap, &live_idents);

        self.record_reused_links(snap, &cols, &live_idents);
        // Gone links drop; absent active lists retire.
        self.identity_album
            .retain(|ident, _| live_idents.contains(ident));
        self.former.clear();
        self.active_list
            .retain(|ident, _| live_idents.contains(ident));

        // Update remembered names for confirmed-itself links.
        for (&col_id, &ident) in &snap.identities {
            if self.link_is_itself(snap, col_id, ident) {
                let name = cols[&col_id].0.clone();
                if let Some((_, _, seen)) = self.identity_album.get_mut(&ident) {
                    *seen = name;
                }
            }
        }

        // Hold all unpublished photos in galleries' collections and everything in Never published.
        for &col_id in cols.keys() {
            let Some(&ident) = snap.identities.get(&col_id) else {
                continue;
            };
            if self.ever_list.contains_key(&ident) || self.ever_list_col_ids.contains(&col_id) {
                continue;
            }
            let Some(path) = snap.path_under_root(col_id) else {
                continue;
            };
            if path.len() == 1
                && OWN.contains(&path[0].as_str())
                && !self.identity_album.contains_key(&ident)
            {
                continue;
            }
            let mut photos = members.get(&col_id).cloned().unwrap_or_default();
            if self.link_is_itself(snap, col_id, ident)
                && let Some((_, album, _)) = self.identity_album.get(&ident)
            {
                if let Some(ps) = self.published.get(album) {
                    photos.retain(|p| !ps.contains(p));
                }
                photos.retain(|p| !self.held.contains(p));
                let gaps = photos.into_iter().map(|p| (p, album.clone()));
                self.gaps.extend(gaps);
            } else {
                self.held.extend(photos);
            }
        }
        for (col_id, _) in self.active_lists_for(snap, NEVER) {
            if let Some(m) = members.get(&col_id) {
                self.held.extend(m.iter().copied());
            }
        }

        // Take present active lists' current photos as confirmed known.
        let mut next_known = BTreeMap::new();
        for role in OWN {
            for (col_id, ident) in self.active_lists_for(snap, role) {
                if let Some(m) = members.get(&col_id).filter(|m| !m.is_empty()) {
                    next_known.insert(ident, m.iter().map(|&p| (p, true)).collect());
                }
            }
        }
        self.list_known = next_known;
        let (c, p) = snap.counts();
        self.high_cols = c;
        self.high_photos = p;
    }

    fn observe_normal(&mut self, snap: &CatalogSnapshot) {
        let cols = snap.col_map();
        let members = snap.members_map();
        let empty = BTreeSet::new();
        let mem = |cid: i64| members.get(&cid).unwrap_or(&empty);
        let live_idents: BTreeSet<u64> = snap
            .identities
            .iter()
            .filter(|(cid, _)| cols.contains_key(cid))
            .map(|(_, &ident)| ident)
            .collect();

        self.rebind_branch_identities(snap, &live_idents);

        self.record_reused_links(snap, &cols, &live_idents);
        // Gone links drop.
        self.settle_gone_links(snap, &cols, &live_idents);
        // Update remembered name for confirmed-itself links.
        for (&col_id, &ident) in &snap.identities {
            if self.link_is_itself(snap, col_id, ident) {
                let name = cols[&col_id].0.clone();
                if let Some((_, _, seen)) = self.identity_album.get_mut(&ident) {
                    *seen = name;
                }
            }
        }

        let known_all = |ident: u64| -> BTreeSet<i64> {
            self.list_known
                .get(&ident)
                .map(|m| m.keys().copied().collect())
                .unwrap_or_default()
        };
        let known_confirmed = |ident: u64| -> BTreeSet<i64> {
            self.list_known
                .get(&ident)
                .map(|m| m.iter().filter(|&(_, &c)| c).map(|(&p, _)| p).collect())
                .unwrap_or_default()
        };

        let never_ids = self.active_lists_for(snap, NEVER);
        let new_ids = self.active_lists_for(snap, NEW);
        let edited_ids = self.active_lists_for(snap, EDITED);

        let mut fresh_never = BTreeSet::new();
        for &(cid, ident) in &never_ids {
            fresh_never.extend(mem(cid) - &known_all(ident));
        }
        let mut fresh_new = BTreeSet::new();
        for &(cid, ident) in &new_ids {
            fresh_new.extend(mem(cid) - &known_all(ident));
        }
        let released = &fresh_new - &fresh_never;
        for p in released {
            self.held.remove(&p);
            self.gaps.retain(|(photo, _)| *photo != p);
        }
        self.held.extend(fresh_never);
        // Taking a photo out of the gallery's collection ends its gap there.
        for (&col_id, &ident) in &snap.identities {
            if self.link_is_itself(snap, col_id, ident)
                && let Some((_, album, _)) = self.identity_album.get(&ident)
            {
                let there = mem(col_id);
                self.gaps.retain(|(p, a)| a != album || there.contains(p));
            }
        }

        let published = self.all_published();
        let mut fresh_edited = BTreeSet::new();
        let mut all_edited_members = BTreeSet::new();
        let mut all_edited_confirmed = BTreeSet::new();
        for &(cid, ident) in &edited_ids {
            let m = mem(cid);
            fresh_edited.extend(m - &known_all(ident));
            all_edited_members.extend(m);
            all_edited_confirmed.extend(known_confirmed(ident));
        }
        for p in fresh_edited {
            if published.contains(&p) {
                self.marked.insert(p);
            }
        }
        let taken_back = &all_edited_confirmed - &all_edited_members;
        for p in taken_back {
            self.marked.remove(&p);
        }

        let mut next_known = BTreeMap::new();
        for &(cid, ident) in edited_ids.iter().chain(&new_ids).chain(&never_ids) {
            if let Some(m) = members.get(&cid).filter(|m| !m.is_empty()) {
                next_known.insert(ident, m.iter().map(|&p| (p, true)).collect());
            }
        }
        for (&ident, (role, _)) in &self.active_list {
            if role != NEVER
                && !live_idents.contains(&ident)
                && let Some(m) = self.list_known.get(&ident).filter(|m| !m.is_empty())
            {
                next_known.insert(ident, m.clone());
            }
        }
        self.list_known = next_known;
        let (c, p) = snap.counts();
        self.high_cols = self.high_cols.max(c);
        self.high_photos = self.high_photos.max(p);
    }

    /// A linked collection that went away keeps its gallery for when it comes
    /// back, unless another one stands for the gallery by then.
    fn settle_gone_links(
        &mut self,
        snap: &CatalogSnapshot,
        cols: &BTreeMap<i64, (String, Option<i64>, String)>,
        live_idents: &BTreeSet<u64>,
    ) {
        let (live, gone): (BTreeMap<_, _>, BTreeMap<_, _>) =
            std::mem::take(&mut self.identity_album)
                .into_iter()
                .partition(|(ident, _)| live_idents.contains(ident));
        self.identity_album = live;
        for (ident, (cid, album, seen)) in gone {
            if !cols.contains_key(&cid) {
                self.former.insert(cid, (ident, album, seen));
            }
        }
        for (cid, (ident, album, seen)) in self.former.clone() {
            let taken = self.identity_album.values().any(|(_, a, _)| *a == album)
                || self.reused_link_albums.values().any(|a| *a == album);
            if !cols.contains_key(&cid) || taken || self.ever_list_col_ids.contains(&cid) {
                continue;
            }
            self.former.remove(&cid);
            let Some(&now) = snap.identities.get(&cid) else {
                continue;
            };
            // A new one with the old id and name can't be told from the old one.
            if now == ident || cols[&cid].0 == seen {
                self.identity_album.insert(now, (cid, album, seen));
            } else {
                self.reused_link_albums.insert(cid, album);
            }
        }
    }

    fn record_reused_links(
        &mut self,
        snap: &CatalogSnapshot,
        cols: &BTreeMap<i64, (String, Option<i64>, String)>,
        live_idents: &BTreeSet<u64>,
    ) {
        self.reused_link_albums
            .retain(|cid, _| cols.contains_key(cid));
        for (ident, (cid, album, _)) in &self.identity_album {
            if !live_idents.contains(ident)
                && snap.identities.get(cid).is_some_and(|other| other != ident)
            {
                self.reused_link_albums.insert(*cid, album.clone());
            }
        }
    }

    fn note_plugin_create(
        &mut self,
        snap: &CatalogSnapshot,
        col_id: i64,
        ident: u64,
        name: &str,
        kind: &str,
        acked: bool,
    ) {
        if kind != "collection" {
            return;
        }
        if snap.in_root(col_id) && OWN.contains(&name) {
            if acked {
                self.ever_list_col_ids.insert(col_id);
                self.ever_list.insert(ident, (col_id, name.to_owned()));
                self.active_list
                    .insert(ident, (name.to_owned(), name.to_owned()));
            } else {
                self.unacked_own.insert(ident, name.to_owned());
            }
            return;
        }
        if acked
            && !self.ever_list_col_ids.contains(&col_id)
            && let Some(path) = snap.path_under_root(col_id)
            && !self.ever_list.contains_key(&ident)
        {
            // Plugin created a collection for a known gallery that wasn't linked yet.
            let linked_albums: BTreeSet<&str> = self
                .identity_album
                .values()
                .map(|(_, a, _)| a.as_str())
                .collect();
            let trimmed =
                |p: &[String]| -> Vec<String> { p.iter().map(|s| s.trim().to_string()).collect() };
            let matching: Vec<&String> = self
                .gallery_paths
                .iter()
                .filter(|(album, gpath)| {
                    !linked_albums.contains(album.as_str()) && trimmed(gpath) == trimmed(&path)
                })
                .map(|(album, _)| album)
                .collect();
            if matching.len() == 1 {
                self.gaps.retain(|(_, album)| album != matching[0]);
                self.identity_album
                    .insert(ident, (col_id, matching[0].clone(), name.to_owned()));
                self.ever_album.insert(ident, (col_id, matching[0].clone()));
            }
        }
    }

    fn adopt_own_lists(&mut self, snap: &CatalogSnapshot, one_only: bool) {
        let cols = snap.col_map();
        let members = snap.members_map();
        for role in OWN {
            if self.current_own_list(snap, role).is_some() {
                continue;
            }
            let found = snap.identities.iter().rev().find_map(|(&cid, &ident)| {
                if !snap.in_root(cid) || self.ever_list_col_ids.contains(&cid) {
                    return None;
                }
                if self.unacked_own.get(&ident).map(String::as_str) == Some(role)
                    && cols.get(&cid).is_some_and(|(n, _, _)| n == role)
                {
                    return Some((cid, ident));
                }
                if !self.active_list.contains_key(&ident)
                    && !self.identity_album.contains_key(&ident)
                    && members.get(&cid).is_none_or(BTreeSet::is_empty)
                    && cols.get(&cid).is_some_and(|(n, _, _)| n == role)
                {
                    return Some((cid, ident));
                }
                None
            });
            if let Some((cid, ident)) = found {
                self.unacked_own.remove(&ident);
                self.ever_list_col_ids.insert(cid);
                self.ever_list.insert(ident, (cid, role.to_owned()));
                self.active_list
                    .insert(ident, (role.to_owned(), role.to_owned()));
                if one_only {
                    return;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn note_plugin_edit(
        &mut self,
        snap: &CatalogSnapshot,
        col_id: i64,
        ident: u64,
        is_add: bool,
        photos: &BTreeSet<i64>,
        acked: bool,
        applied: bool,
    ) {
        // Adopt an unacked plugin-created own list (or an existing empty OWN
        // collection directly under SmugMug when no active list of that role
        // exists) if the plugin just claimed it via `own()`.
        if let Some(role) = self.unacked_own.remove(&ident)
            && snap.in_root(col_id)
            && !self.ever_list_col_ids.contains(&col_id)
        {
            self.ever_list_col_ids.insert(col_id);
            self.ever_list.insert(ident, (col_id, role.clone()));
            self.active_list.insert(ident, (role.clone(), role));
        } else if !self.active_list.contains_key(&ident)
            && !self.ever_list_col_ids.contains(&col_id)
            && !self.identity_album.contains_key(&ident)
            && snap.in_root(col_id)
            && snap
                .members_map()
                .get(&col_id)
                .is_none_or(BTreeSet::is_empty)
            && let Some((name, _, _)) = snap.col_map().get(&col_id)
            && OWN.contains(&name.as_str())
            && self.current_own_list(snap, name).is_none()
        {
            self.ever_list_col_ids.insert(col_id);
            self.ever_list.insert(ident, (col_id, name.clone()));
            self.active_list.insert(ident, (name.clone(), name.clone()));
        }

        // Invariant: plugin NEVER adds to or removes from a collection that
        // isn't one of its active lists or (for add only) a gallery's own
        // confirmed (not in doubt) collection!
        let is_active_list =
            self.active_list.contains_key(&ident) && self.list_is_itself(snap, col_id, ident);
        let is_gallery =
            self.identity_album.contains_key(&ident) && self.link_is_itself(snap, col_id, ident);
        if !is_add && !is_active_list {
            self.violations.push(format!(
                "INV_TOUCH: plugin removed {photos:?} from col {col_id} (ident={ident}) which is not an active own list"
            ));
        }
        if is_add && !is_active_list && !is_gallery {
            let msg = format!(
                "INV_TOUCH: plugin added {photos:?} to col {col_id} (ident={ident}) which is neither an active own list nor a gallery's collection (cols={:?}, active_list={:?}, identity_album={:?})",
                snap.collections, self.active_list, self.identity_album
            );
            self.violations.push(msg);
        }

        if let Some((role, _)) = self.active_list.get(&ident).cloned() {
            if is_add {
                let entry = self.list_known.entry(ident).or_default();
                for &p in photos {
                    let prev = entry.get(&p).copied().unwrap_or(false);
                    // Confirmed once the app confirmed the addition!
                    entry.insert(p, prev || acked);
                }
            } else if applied
                && (role == NEVER || acked)
                && let Some(entry) = self.list_known.get_mut(&ident)
            {
                for p in photos {
                    entry.remove(p);
                }
                if entry.is_empty() {
                    self.list_known.remove(&ident);
                }
            }
        }
    }
}

/// Wraps `FakeApp` with movable catalog path, logical collection identities,
/// RAWmakase-like id allocation, and optional fault injection.
struct ModelApp {
    catalog: Mutex<PathBuf>,
    db: Mutex<Connection>,
    changes: Mutex<Vec<String>>,
    identities: Mutex<BTreeMap<i64, u64>>,
    next_identity: Mutex<u64>,
    interrupt: Mutex<Option<Interrupt>>,
    oracle: Arc<Mutex<Oracle>>,
}

impl ModelApp {
    fn new(dir: &Path, oracle: Arc<Mutex<Oracle>>) -> Arc<Self> {
        let base = FakeApp::new(dir);
        base.sql(
            "INSERT INTO photos VALUES (5, '5.NEF', '', NULL, '', NULL),
                                       (6, '6.NEF', '', NULL, '', NULL);
             INSERT INTO photo_uuids VALUES (5, 'u5'), (6, 'u6');",
        );
        let catalog = base.catalog.clone();
        drop(base);
        let db = Connection::open(&catalog).unwrap();
        Arc::new(Self {
            catalog: Mutex::new(catalog),
            db: Mutex::new(db),
            changes: Mutex::default(),
            identities: Mutex::default(),
            next_identity: Mutex::new(1),
            interrupt: Mutex::default(),
            oracle,
        })
    }

    fn catalog_path(&self) -> PathBuf {
        self.catalog.lock().unwrap().clone()
    }

    fn alloc_identity(&self) -> u64 {
        let mut next = self.next_identity.lock().unwrap();
        let id = *next;
        *next += 1;
        id
    }

    fn sql(&self, sql: &str) {
        self.db.lock().unwrap().execute_batch(sql).unwrap();
    }

    fn take_changes(&self) -> Vec<String> {
        std::mem::take(&mut self.changes.lock().unwrap())
    }

    fn set_interrupt(&self, interrupt: Option<Interrupt>) {
        *self.interrupt.lock().unwrap() = interrupt;
    }

    /// Creates a collection or set using RAWmakase's id rule (above max(id) and
    /// meta.collection_id_high), assigning a brand new logical identity.
    fn create_user_collection(&self, name: &str, parent: Option<i64>, kind: &str) -> (i64, u64) {
        let db = self.db.lock().unwrap();
        let max_col: i64 = db
            .query_row("SELECT COALESCE(MAX(id), 0) FROM collections", [], |r| {
                r.get(0)
            })
            .unwrap();
        let meta_high: i64 = db
            .query_row(
                "SELECT value FROM meta WHERE key = 'collection_id_high'",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let id = max_col.max(meta_high) + 1;
        db.execute(
            "INSERT INTO collections (id, name, parent, kind) VALUES (?1, ?2, ?3, ?4)",
            params![id, name, parent, kind],
        )
        .unwrap();
        db.execute(
            "INSERT OR REPLACE INTO meta VALUES ('collection_id_high', ?1)",
            [id.to_string()],
        )
        .unwrap();
        let ident = self.alloc_identity();
        self.identities.lock().unwrap().insert(id, ident);
        (id, ident)
    }

    fn move_catalog(&self, new_path: PathBuf) {
        let mut path_guard = self.catalog.lock().unwrap();
        let mut db_guard = self.db.lock().unwrap();
        let old_path = path_guard.clone();
        // Close existing connection before renaming on disk, then reopen.
        let tmp = Connection::open_in_memory().unwrap();
        drop(std::mem::replace(&mut *db_guard, tmp));
        std::fs::rename(&old_path, &new_path).unwrap();
        *db_guard = Connection::open(&new_path).unwrap();
        *path_guard = new_path;
    }

    fn snapshot(&self) -> CatalogSnapshot {
        let path = self.catalog_path();
        let db = self.db.lock().unwrap();
        let mut cstmt = db
            .prepare("SELECT id, name, parent, kind FROM collections ORDER BY id")
            .unwrap();
        let collections: Vec<(i64, String, Option<i64>, String)> = cstmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mut mstmt = db
            .prepare("SELECT collection, photo FROM collection_photos ORDER BY collection, photo")
            .unwrap();
        let members: Vec<(i64, i64)> = mstmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mut metastmt = db
            .prepare("SELECT key, value FROM meta ORDER BY key")
            .unwrap();
        let meta: Vec<(String, String)> = metastmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mut pstmt = db
            .prepare("SELECT id, edited_at FROM photos ORDER BY id")
            .unwrap();
        let edited: Vec<(i64, Option<String>)> = pstmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let identities = self.identities.lock().unwrap().clone();
        CatalogSnapshot {
            path,
            collections,
            members,
            meta,
            edited,
            identities,
        }
    }

    fn restore_snapshot(&self, snap: &CatalogSnapshot, preserve_high: bool) {
        let current_high = if preserve_high {
            let cur = self.snapshot();
            Some(cur.counts().0)
        } else {
            None
        };
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction().unwrap();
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
            let snap_high = snap.counts().0;
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('collection_id_high', ?1)",
                [high.max(snap_high).to_string()],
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
        *self.identities.lock().unwrap() = snap.identities.clone();
    }

    fn exec_app_cmd(&self, request: &Value) -> Result<Value, String> {
        let db = self.db.lock().unwrap();
        let cmd = request["cmd"].as_str().unwrap();
        if !matches!(cmd, "photos" | "collections" | "state") {
            self.changes.lock().unwrap().push(cmd.into());
        }
        match cmd {
            "photos" => {
                let query = request["query"].as_str().unwrap_or("");
                let (skip, limit) = (request["offset"].as_u64(), request["limit"].as_u64());
                let mut stmt = db
                    .prepare("SELECT id, filename FROM photos ORDER BY id")
                    .unwrap();
                let photos: Vec<Value> = stmt
                    .query_map([], |r| {
                        Ok(json!({"id": r.get::<_, i64>(0)?, "filename": r.get::<_, String>(1)?}))
                    })
                    .unwrap()
                    .map(Result::unwrap)
                    .filter(|p| p["filename"].as_str().unwrap().contains(query))
                    .collect();
                let total = photos.len();
                let page: Vec<Value> = photos
                    .into_iter()
                    .skip(skip.unwrap_or(0) as usize)
                    .take(limit.unwrap_or(100).min(500) as usize)
                    .collect();
                Ok(json!({"total": total, "photos": page}))
            }
            "collections" => {
                let mut stmt = db
                    .prepare("SELECT id, name, parent, kind FROM collections")
                    .unwrap();
                let rows: Vec<Value> = stmt
                    .query_map([], |r| {
                        Ok(json!({
                            "id": r.get::<_, i64>(0)?,
                            "name": r.get::<_, String>(1)?,
                            "parent_id": r.get::<_, Option<i64>>(2)?,
                            "kind": r.get::<_, String>(3)?,
                        }))
                    })
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                Ok(json!({"collections": rows}))
            }
            "create_collection" => {
                let name = request["name"].as_str().unwrap().trim();
                let kind = request["kind"].as_str().unwrap();
                let parent = request["parent_id"].as_i64();
                let max_col: i64 = db
                    .query_row("SELECT COALESCE(MAX(id), 0) FROM collections", [], |r| {
                        r.get(0)
                    })
                    .unwrap();
                let meta_high: i64 = db
                    .query_row(
                        "SELECT value FROM meta WHERE key = 'collection_id_high'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let id = max_col.max(meta_high) + 1;
                db.execute(
                    "INSERT INTO collections (id, name, parent, kind) VALUES (?1, ?2, ?3, ?4)",
                    params![id, name, parent, kind],
                )
                .unwrap();
                db.execute(
                    "INSERT OR REPLACE INTO meta VALUES ('collection_id_high', ?1)",
                    [id.to_string()],
                )
                .unwrap();
                let ident = self.alloc_identity();
                self.identities.lock().unwrap().insert(id, ident);
                Ok(json!({"created": {"id": id, "name": name, "parent_id": parent, "kind": kind}}))
            }
            "add_to_collection" | "remove_from_collection" => {
                let sql = if cmd == "add_to_collection" {
                    "INSERT OR IGNORE INTO collection_photos VALUES (?1, ?2)"
                } else {
                    "DELETE FROM collection_photos WHERE collection = ?1 AND photo = ?2"
                };
                let collection = request["collection_id"].as_i64();
                for id in request["photo_ids"].as_array().unwrap() {
                    db.execute(sql, params![collection, id.as_i64()]).unwrap();
                }
                Ok(Value::Null)
            }
            "state" => Ok(json!({"busy": false, "modal": false})),
            other => panic!("unexpected {other}"),
        }
    }
}

impl App for ModelApp {
    fn catalog(&self) -> Result<PathBuf, String> {
        Ok(self.catalog_path())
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

        let snap_before = if matches!(cmd, "add_to_collection" | "remove_from_collection") {
            Some(self.snapshot())
        } else {
            None
        };
        if let Some(applied) = hit_interrupt {
            if applied {
                if let Ok(res) = self.exec_app_cmd(&request) {
                    let snap = snap_before.unwrap_or_else(|| self.snapshot());
                    let mut o = self.oracle.lock().unwrap();
                    match cmd {
                        "create_collection" => {
                            let c = &res["created"];
                            let id = c["id"].as_i64().unwrap();
                            let ident = snap.identities[&id];
                            o.note_plugin_create(
                                &snap,
                                id,
                                ident,
                                c["name"].as_str().unwrap(),
                                c["kind"].as_str().unwrap(),
                                false,
                            );
                        }
                        "add_to_collection" | "remove_from_collection" => {
                            if let Some(&ident) = snap.identities.get(&col) {
                                o.note_plugin_edit(
                                    &snap,
                                    col,
                                    ident,
                                    cmd == "add_to_collection",
                                    &photo_set(),
                                    false,
                                    true,
                                );
                            }
                        }
                        _ => {}
                    }
                }
            } else if matches!(cmd, "add_to_collection" | "remove_from_collection") {
                let snap = snap_before.unwrap_or_else(|| self.snapshot());
                let mut o = self.oracle.lock().unwrap();
                if let Some(&ident) = snap.identities.get(&col) {
                    o.note_plugin_edit(
                        &snap,
                        col,
                        ident,
                        cmd == "add_to_collection",
                        &photo_set(),
                        false,
                        false,
                    );
                }
            }
            return Err(format!("interrupted (applied={applied})"));
        }

        let res = self.exec_app_cmd(&request)?;
        if is_mut {
            let snap = snap_before.unwrap_or_else(|| self.snapshot());
            let mut o = self.oracle.lock().unwrap();
            match cmd {
                "create_collection" => {
                    let c = &res["created"];
                    let id = c["id"].as_i64().unwrap();
                    let ident = snap.identities[&id];
                    o.note_plugin_create(
                        &snap,
                        id,
                        ident,
                        c["name"].as_str().unwrap(),
                        c["kind"].as_str().unwrap(),
                        true,
                    );
                }
                "add_to_collection" | "remove_from_collection" => {
                    if let Some(&ident) = snap.identities.get(&col) {
                        o.note_plugin_edit(
                            &snap,
                            col,
                            ident,
                            cmd == "add_to_collection",
                            &photo_set(),
                            true,
                            true,
                        );
                    }
                }
                _ => {}
            }
        }
        Ok(res)
    }
}

fn photo_id_from_file(path: &Path) -> i64 {
    path.file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or_else(|| panic!("unexpected file name {:?}", path))
}

#[derive(Default, Debug)]
struct RunStats {
    sequences: usize,
    steps: usize,
    uploads: usize,
    replacements: usize,
    add_to_gallery: usize,
    doubts_hit: usize,
    doubts_answered: usize,
    moves: usize,
    restores: usize,
    manual_marks: usize,
}

struct World {
    seed: u64,
    rng: Rng,
    app: Arc<ModelApp>,
    ledger: Arc<ReopenableLedger>,
    smug: Arc<FakeSmug>,
    host: MockHost,
    export_dir: tempfile::TempDir,
    data_dir: tempfile::TempDir,
    oracle: Arc<Mutex<Oracle>>,
    undo_stack: Vec<CatalogSnapshot>,
    backups: Vec<CatalogSnapshot>,
    unclear_next: Arc<AtomicBool>,
    edit_tick: u32,
    move_count: usize,
    restore_count: usize,
    doubts_answered: usize,
    manual_marks: usize,
    steps: Vec<String>,
}

impl World {
    fn new(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let data_dir = tempfile::tempdir().unwrap();
        let export_dir = tempfile::tempdir().unwrap();
        let initial_path = data_dir.path().join("Test.rawmakase");
        let oracle = Arc::new(Mutex::new(Oracle::new(initial_path)));
        let app = ModelApp::new(data_dir.path(), oracle.clone());
        let ledger = ReopenableLedger::new();
        let log = Arc::new(CallLog::default());
        let smug = FakeSmug::new(log);
        let unclear_next = Arc::new(AtomicBool::new(false));

        // Wire oracle observation & write callbacks onto ReopenableLedger.
        {
            let app_cb = app.clone();
            let oracle_cb = oracle.clone();
            ledger.set_on_commit_look(move || {
                let snap = app_cb.snapshot();
                oracle_cb.lock().unwrap().on_look(&snap);
            });
            let app_w = app.clone();
            let oracle_w = oracle.clone();
            ledger.set_on_commit_write(move |event| {
                let snap = app_w.snapshot();
                let (c, p) = snap.counts();
                let mut o = oracle_w.lock().unwrap();
                o.high_cols = c;
                o.high_photos = p;
                match event {
                    WriteEvent::Bump => {}
                    WriteEvent::Own => o.adopt_own_lists(&snap, true),
                    WriteEvent::Ready => {
                        o.known = true;
                        o.adopt_own_lists(&snap, false);
                    }
                }
            });
        }

        // Initial published gallery Trip (photo 1) and half the time Best (photo 2).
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
            let mut o = oracle.lock().unwrap();
            o.gallery_paths.insert(TRIP.into(), vec!["Trip".into()]);
            o.published.entry(TRIP.into()).or_default().insert(1);
            o.arrived_uploads.insert((1, TRIP.into()));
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
            let mut o = oracle.lock().unwrap();
            o.gallery_paths
                .insert("/api/v2/album/Best".into(), vec!["Best".into()]);
            o.published
                .entry("/api/v2/album/Best".into())
                .or_default()
                .insert(2);
            o.arrived_uploads.insert((2, "/api/v2/album/Best".into()));
        }
        smug.set_albums(albums);

        if rng.bool(1, 2) {
            let (root_id, _) = app.create_user_collection("SmugMug", None, "set");
            let (trip_id, _) = app.create_user_collection("Trip", Some(root_id), "collection");
            app.sql(&format!(
                "INSERT INTO collection_photos VALUES ({trip_id}, 1), ({trip_id}, 3);"
            ));
        }

        // Hook FakeSmug callbacks to check invariants purely against Oracle's
        // logical identities (NEVER reading ledger links/lists!).
        {
            let app_u = app.clone();
            let oracle_u = oracle.clone();
            let unclear = unclear_next.clone();
            let next_img = Arc::new(AtomicUsize::new(100));
            smug.on_upload(move |album, file, _| {
                let photo_id = photo_id_from_file(file);
                let snap = app_u.snapshot();
                let members = snap.members_map();
                let mut o = oracle_u.lock().unwrap();

                // No photo twice in a gallery (for both Sync and Add to gallery).
                if o.arrived_uploads.contains(&(photo_id, album.to_owned())) {
                    o.violations.push(format!(
                        "INV_DUP: uploaded photo {photo_id} to {album} a second time"
                    ));
                }

                if !o.in_add_to_gallery {
                    // Resolve an ambiguous identically-named gallery creation on its first upload.
                    if let Some(cands) = o.pending_creates.remove(album)
                        && let Some((col_id, ident, path)) = cands.into_iter().find(|(cid, _, _)| {
                            members.get(cid).is_some_and(|ps| ps.contains(&photo_id))
                        })
                    {
                        let col_name = snap.col_map()[&col_id].0.clone();
                        o.identity_album
                            .insert(ident, (col_id, album.to_owned(), col_name));
                        o.ever_album.insert(ident, (col_id, album.to_owned()));
                        o.gallery_paths.insert(album.to_owned(), path);
                    }
                    // No held photo uploaded by Sync.
                    if o.held.contains(&photo_id) {
                        let msg = format!(
                            "INV_HELD: Sync uploaded held photo {photo_id} to {album} (held={:?})",
                            o.held
                        );
                        o.violations.push(msg);
                    }
                    // Nor one into a gallery that lacked it from the start.
                    if o.gaps.contains(&(photo_id, album.to_owned())) {
                        let msg = format!(
                            "INV_GAP: Sync uploaded photo {photo_id} to {album} (gaps={:?})",
                            o.gaps
                        );
                        o.violations.push(msg);
                    }
                    // Nothing uploaded to a gallery other than that of the confirmed identity it is in.
                    let valid = snap.identities.iter().any(|(&col_id, &ident)| {
                        o.identity_album
                            .get(&ident)
                            .is_some_and(|(_, a, _)| a == album)
                            && o.link_is_itself(&snap, col_id, ident)
                            && !o.ever_list.contains_key(&ident)
                            && snap.path_under_root(col_id).is_some()
                            && members.get(&col_id).is_some_and(|ps| ps.contains(&photo_id))
                    });
                    if !valid {
                        let msg = format!(
                            "INV_DEST: Sync uploaded photo {photo_id} to {album}, but no non-list identity under SmugMug stands for {album} with photo {photo_id} (identity_album={:?}, identities={:?}, members={:?})",
                            o.identity_album, snap.identities, members
                        );
                        o.violations.push(msg);
                    }
                }

                if unclear.swap(false, Ordering::SeqCst) {
                    return Err(SmugError::Uncertain("simulated lost reply".into()));
                }
                let n = next_img.fetch_add(1, Ordering::SeqCst);
                o.arrived_uploads.insert((photo_id, album.to_owned()));
                o.published
                    .entry(album.to_owned())
                    .or_default()
                    .insert(photo_id);
                if o.in_add_to_gallery {
                    o.add_to_gallery_sends += 1;
                } else {
                    o.uploads += 1;
                }
                Ok(RemoteImage {
                    uri: format!("/api/v2/image/M{n}"),
                    url: Some(format!("https://nicky.smugmug.com/i-M{n}")),
                })
            });
        }
        {
            let app_c = app.clone();
            let oracle_c = oracle.clone();
            let smug_c = smug.clone();
            let next_alb = Arc::new(AtomicUsize::new(100));
            smug.on_create_album(move |name, _| {
                let snap = app_c.snapshot();
                let members = snap.members_map();
                let mut o = oracle_c.lock().unwrap();
                // Must come from a non-list, unlinked identity under SmugMug with this name
                // and at least one unheld photo in the current Sync selection.
                let candidates: Vec<(i64, u64, Vec<String>)> = snap
                    .identities
                    .iter()
                    .filter_map(|(&col_id, &ident)| {
                        if o.ever_list.contains_key(&ident)
                            || o.identity_album.contains_key(&ident)
                        {
                            return None;
                        }
                        let path = snap.path_under_root(col_id)?;
                        let last = path.last()?;
                        if last.trim() != name.trim() {
                            return None;
                        }
                        let has_ready = members.get(&col_id).is_some_and(|ps| {
                            ps.iter()
                                .any(|p| !o.held.contains(p) && o.sync_photos.contains(p))
                        });
                        has_ready.then_some((col_id, ident, path))
                    })
                    .collect();
                if candidates.is_empty() {
                    let msg = format!(
                        "INV_LIST_GALLERY: created gallery {name:?} without a valid unlinked non-list identity under SmugMug (ever_list={:?}, cols={:?})",
                        o.ever_list, snap.collections
                    );
                    o.violations.push(msg);
                    let n = next_alb.fetch_add(1, Ordering::SeqCst);
                    return Ok(Album {
                        uri: format!("/api/v2/album/MOD{n}"),
                        name: name.into(),
                        url: format!("https://nicky.smugmug.com/MOD{n}"),
                    });
                }
                let n = next_alb.fetch_add(1, Ordering::SeqCst);
                let album = Album {
                    uri: format!("/api/v2/album/MOD{n}"),
                    name: name.into(),
                    url: format!("https://nicky.smugmug.com/MOD{n}"),
                };
                if candidates.len() == 1 {
                    let (col_id, ident, path) = candidates.into_iter().next().unwrap();
                    let col_name = snap.col_map()[&col_id].0.clone();
                    o.identity_album
                        .insert(ident, (col_id, album.uri.clone(), col_name));
                    o.ever_album.insert(ident, (col_id, album.uri.clone()));
                    o.gallery_paths.insert(album.uri.clone(), path);
                } else {
                    o.pending_creates.insert(album.uri.clone(), candidates);
                }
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
            let oracle_r = oracle.clone();
            smug.on_replace(move |image, file, _| {
                let photo_id = photo_id_from_file(file);
                let snap = app_r.snapshot();
                let members = snap.members_map();
                let copy = ledger_r.copy_of_image(image).unwrap();
                let mut o = oracle_r.lock().unwrap();
                if !o.in_add_to_gallery {
                    if let Some(copy) = copy {
                        let valid = snap.identities.iter().any(|(&col_id, &ident)| {
                            o.identity_album
                                .get(&ident)
                                .is_some_and(|(_, a, _)| *a == copy.album)
                                && o.link_is_itself(&snap, col_id, ident)
                                && !o.ever_list.contains_key(&ident)
                                && snap.path_under_root(col_id).is_some()
                                && members.get(&col_id).is_some_and(|ps| ps.contains(&photo_id))
                        });
                        if !valid {
                            o.violations.push(format!(
                                "INV_REPLACE_DEST: Sync replaced {image} (photo {photo_id}, album {}) without membership in a matching non-list identity",
                                copy.album
                            ));
                        }
                    }
                    o.replacements += 1;
                } else {
                    o.add_to_gallery_sends += 1;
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
            smug,
            host,
            export_dir,
            data_dir,
            oracle,
            undo_stack: vec![initial_snap.clone()],
            backups: vec![initial_snap],
            unclear_next,
            edit_tick: 1,
            move_count: 0,
            restore_count: 0,
            doubts_answered: 0,
            manual_marks: 0,
            steps: Vec::new(),
        };
        // Start most seeds with an initial refresh so steady-state moves,
        // restores, marks, holds, and doubts get deep coverage.
        if world.rng.bool(3, 4) {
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
        let view = self.ledger.view(&self.app.catalog_path()).unwrap();
        let o = self.oracle.lock().unwrap();
        if !o.violations.is_empty() {
            let v = o.violations.join("\n");
            drop(o);
            self.fail(&v);
        }
        // Every hold and every mark by hand is kept until released, sent, or taken back.
        if o.known {
            if !o.held.is_subset(&view.remembered.held) {
                let snap = self.app.snapshot();
                let msg = format!(
                    "INV_HOLD_LOST: oracle held {:?} not subset of ledger held {:?}\nsnap cols={:?}\nsnap members={:?}\nsnap idents={:?}\nview lists={:?}\nview links={:?}\no.active_list={:?}\no.identity_album={:?}",
                    o.held,
                    view.remembered.held,
                    snap.collections,
                    snap.members,
                    snap.identities,
                    view.remembered.lists,
                    view.remembered.links,
                    o.active_list,
                    o.identity_album
                );
                drop(o);
                self.fail(&msg);
            }
            if !o.marked.is_subset(&view.remembered.marked) {
                let snap = self.app.snapshot();
                let msg = format!(
                    "INV_MARK_LOST: oracle marked {:?} not subset of ledger marked {:?}\nsnap cols={:?}\nsnap members={:?}\nsnap idents={:?}\nview lists={:?}\nview list_known={:?}\no.active_list={:?}\no.list_known={:?}",
                    o.marked,
                    view.remembered.marked,
                    snap.collections,
                    snap.members,
                    snap.identities,
                    view.remembered.lists,
                    view.remembered.list_known,
                    o.active_list,
                    o.list_known
                );
                drop(o);
                self.fail(&msg);
            }
        }
    }

    fn note_adopted_own_lists(&self) {
        let snap = self.app.snapshot();
        self.oracle.lock().unwrap().adopt_own_lists(&snap, false);
    }

    fn do_refresh(&mut self, interrupt: Option<Interrupt>) {
        self.push_undo();
        self.app.set_interrupt(interrupt);
        let res = refresh(&*self.app, &*self.ledger);
        self.app.set_interrupt(None);

        if self.oracle.lock().unwrap().reset_catalog {
            self.oracle.lock().unwrap().reset_catalog = false;
            self.backups = vec![self.app.snapshot()];
        }
        if let Err(why) = &res {
            if why.contains("Preferences > Extensions > SmugMug") {
                self.oracle.lock().unwrap().doubts_hit += 1;
            }
            return;
        }
        let done = res.unwrap();
        self.oracle.lock().unwrap().known = true;
        if !done.link_doubts.is_empty() {
            self.oracle.lock().unwrap().doubts_hit += 1;
        }

        if interrupt.is_none() {
            self.note_adopted_own_lists();
            let snap_after = self.app.snapshot();
            let view_after = self.ledger.view(&self.app.catalog_path()).unwrap();
            let (never_id, edited_id, expected_held, expected_marked, published_albums_in_doubt) = {
                let o = self.oracle.lock().unwrap();
                let never_id = o.current_own_list(&snap_after, NEVER).map(|(c, _)| c);
                let edited_id = o.current_own_list(&snap_after, EDITED).map(|(c, _)| c);
                let catalog_photos: BTreeSet<i64> = PHOTOS.into_iter().collect();
                let expected_held: BTreeSet<i64> = &o.held & &catalog_photos;
                let mut doubted_albums: BTreeSet<String> = snap_after
                    .identities
                    .iter()
                    .filter_map(|(&cid, &ident)| {
                        let (_, album, _) = o.identity_album.get(&ident)?;
                        (!o.link_is_itself(&snap_after, cid, ident)).then(|| album.clone())
                    })
                    .collect();
                for (cid, album) in &o.reused_link_albums {
                    if snap_after.col_map().contains_key(cid) {
                        doubted_albums.insert(album.clone());
                    }
                }
                (
                    never_id,
                    edited_id,
                    expected_held,
                    o.marked.clone(),
                    doubted_albums,
                )
            };
            // After a clean refresh, Never published equals the held set exactly.
            // One that the person deleted only comes back once there is a hold.
            let members = snap_after.members_map();
            let actual_held = never_id
                .and_then(|id| members.get(&id).cloned())
                .unwrap_or_default();
            if actual_held != expected_held {
                self.fail(&format!(
                    "INV_CLEAN: Never published (id={never_id:?}) shows {actual_held:?}, oracle expects held={expected_held:?} (ledger held={:?})",
                    view_after.remembered.held
                ));
            }
            // Every manual mark whose gallery is not in doubt must be in Needs republishing.
            if let Some(edited_id) = edited_id {
                let actual_edited = members.get(&edited_id).cloned().unwrap_or_default();
                let o = self.oracle.lock().unwrap();
                for p in &expected_marked {
                    let has_undoubted_gallery = o.published.iter().any(|(alb, ps)| {
                        ps.contains(p) && !published_albums_in_doubt.contains(alb)
                    });
                    if has_undoubted_gallery && !actual_edited.contains(p) {
                        let msg = format!(
                            "INV_MARK_LISTED: marked photo {p} missing from Needs republishing (id={edited_id}, actual={actual_edited:?})\nledger marked={:?}\nview lists={:?}\nview links={:?}\nview list_known={:?}\no.active_list={:?}\no.list_known={:?}\nsnap cols={:?}\nsnap members={:?}",
                            view_after.remembered.marked,
                            view_after.remembered.lists,
                            view_after.remembered.links,
                            view_after.remembered.list_known,
                            o.active_list,
                            o.list_known,
                            snap_after.collections,
                            snap_after.members,
                        );
                        drop(o);
                        self.fail(&msg);
                    }
                }
            }

            // A second refresh immediately afterwards changes nothing.
            self.app.take_changes();
            let second = refresh(&*self.app, &*self.ledger);
            let changes = self.app.take_changes();
            if second.is_err() || !changes.is_empty() {
                self.fail(&format!(
                    "INV_IDEMPOTENT: second refresh wasn't a no-op: result={second:?}, changes={changes:?}"
                ));
            }

            if self.backups.len() < 8 && self.rng.bool(1, 2) {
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
        let set_ids: Vec<i64> = cols
            .iter()
            .filter(|(_, (_, _, k))| k == "set")
            .map(|(&id, _)| id)
            .collect();

        match self.rng.range(12) {
            // Put photo into a collection or own list (including manual marks in EDITED).
            0..=4 if !col_ids.is_empty() => {
                let (col, is_new_list, is_edited_list, held_photos, pub_photos) = {
                    let o = self.oracle.lock().unwrap();
                    let own_cols: Vec<i64> = col_ids
                        .iter()
                        .copied()
                        .filter(|cid| {
                            snap.identities
                                .get(cid)
                                .is_some_and(|id| o.active_list.contains_key(id))
                        })
                        .collect();
                    let edited_col = o.current_own_list(&snap, EDITED).map(|(c, _)| c);
                    let col = if o.marked.is_empty()
                        && let Some(ec) = edited_col
                        && self.rng.bool(1, 3)
                    {
                        ec
                    } else if !own_cols.is_empty() && self.rng.bool(1, 2) {
                        own_cols[self.rng.range(own_cols.len())]
                    } else {
                        col_ids[self.rng.range(col_ids.len())]
                    };
                    let role = snap
                        .identities
                        .get(&col)
                        .and_then(|id| o.active_list.get(id))
                        .map(|(r, _)| r.as_str());
                    let held: Vec<i64> = o.held.iter().copied().collect();
                    let pubs: Vec<i64> = o.all_published().into_iter().collect();
                    (col, role == Some(NEW), role == Some(EDITED), held, pubs)
                };
                let photo = if is_new_list && !held_photos.is_empty() && self.rng.bool(2, 3) {
                    held_photos[self.rng.range(held_photos.len())]
                } else if is_edited_list && !pub_photos.is_empty() && self.rng.bool(3, 4) {
                    pub_photos[self.rng.range(pub_photos.len())]
                } else {
                    PHOTOS[self.rng.range(PHOTOS.len())]
                };
                if members.get(&col).is_some_and(|m| m.contains(&photo)) {
                    return false;
                }
                self.push_undo();
                self.app.sql(&format!(
                    "INSERT OR IGNORE INTO collection_photos VALUES ({col}, {photo})"
                ));
                if is_edited_list {
                    self.manual_marks += 1;
                }
                *label = format!("put photo {photo} in col {col} ({})", cols[&col].0);
                true
            }
            // Take photo out of a collection or own list.
            5 if !snap.members.is_empty() => {
                let (col, photo) = snap.members[self.rng.range(snap.members.len())];
                self.push_undo();
                self.app.sql(&format!(
                    "DELETE FROM collection_photos WHERE collection = {col} AND photo = {photo}"
                ));
                let cname = cols.get(&col).map(|c| c.0.as_str()).unwrap_or("?");
                *label = format!("take photo {photo} from col {col} ({cname})");
                true
            }
            // Rename a collection (triggers list doubts and link doubts).
            6 if !col_ids.is_empty() => {
                let linked_cols: Vec<i64> = {
                    let o = self.oracle.lock().unwrap();
                    col_ids
                        .iter()
                        .copied()
                        .filter(|cid| {
                            snap.identities
                                .get(cid)
                                .is_some_and(|id| o.identity_album.contains_key(id))
                        })
                        .collect()
                };
                let col = if !linked_cols.is_empty() && self.rng.bool(1, 2) {
                    linked_cols[self.rng.range(linked_cols.len())]
                } else {
                    col_ids[self.rng.range(col_ids.len())]
                };
                let new_name = if self.rng.bool(1, 5) {
                    OWN[self.rng.range(OWN.len())]
                } else {
                    GALLERY_NAMES[self.rng.range(GALLERY_NAMES.len())]
                };
                if cols[&col].0 == new_name {
                    return false;
                }
                // Don't accidentally answer "Rename it back" on a different
                // identity that happens to have reused an active list's or link's id.
                {
                    let o = self.oracle.lock().unwrap();
                    let cur_ident = snap.identities.get(&col).copied();
                    let would_confirm_reused_list = snap.in_root(col)
                        && o.active_list.iter().any(|(&id, (_, seen))| {
                            Some(id) != cur_ident
                                && seen == new_name
                                && o.ever_list.get(&id).is_some_and(|(cid, _)| *cid == col)
                        });
                    let would_confirm_reused_link =
                        o.identity_album.iter().any(|(&id, (cid, _, seen))| {
                            Some(id) != cur_ident && *cid == col && seen == new_name
                        });
                    if would_confirm_reused_list || would_confirm_reused_link {
                        return false;
                    }
                }
                self.push_undo();
                {
                    let db = self.app.db.lock().unwrap();
                    db.execute(
                        "UPDATE collections SET name = ?1 WHERE id = ?2",
                        params![new_name, col],
                    )
                    .unwrap();
                }
                let is_list = snap
                    .identities
                    .get(&col)
                    .is_some_and(|id| self.oracle.lock().unwrap().ever_list.contains_key(id));
                if !is_list && self.rng.bool(2, 3) {
                    self.app.sql(&format!(
                        "DELETE FROM collection_photos WHERE collection = {col}"
                    ));
                    *label = format!("rename & empty col {col} ({} -> {new_name})", cols[&col].0);
                } else {
                    *label = format!("rename col {col} ({} -> {new_name})", cols[&col].0);
                }
                true
            }
            // Delete a collection (preserving collection_id_high like RAWmakase).
            7 if !col_ids.is_empty() => {
                // When manual marks exist, often delete Needs republishing
                // so interrupted restoration of a mark gets exercised.
                let edited_col = {
                    let o = self.oracle.lock().unwrap();
                    if !o.marked.is_empty() && self.rng.bool(3, 4) {
                        o.current_own_list(&snap, EDITED).map(|(c, _)| c)
                    } else {
                        None
                    }
                };
                let col = edited_col.unwrap_or_else(|| col_ids[self.rng.range(col_ids.len())]);
                self.push_undo();
                let (c_high, _) = snap.counts();
                self.app.sql(&format!(
                    "INSERT OR REPLACE INTO meta VALUES ('collection_id_high', '{c_high}');
                     DELETE FROM collection_photos WHERE collection = {col};
                     DELETE FROM collections WHERE id = {col};"
                ));
                self.app.identities.lock().unwrap().remove(&col);
                *label = format!("delete col {col} ({})", cols[&col].0);
                true
            }
            // Create a collection (under SmugMug OR top-level personal collection).
            8 => {
                self.push_undo();
                let top_level = set_ids.is_empty() || self.rng.bool(2, 5);
                let parent = if top_level {
                    None
                } else {
                    Some(set_ids[self.rng.range(set_ids.len())])
                };
                let kind = if !top_level && self.rng.bool(1, 5) {
                    "set"
                } else {
                    "collection"
                };
                let mut name = if top_level {
                    USER_TOP_NAMES[self.rng.range(USER_TOP_NAMES.len())]
                } else if kind == "collection" && self.rng.bool(1, 6) {
                    OWN[self.rng.range(OWN.len())]
                } else {
                    GALLERY_NAMES[self.rng.range(GALLERY_NAMES.len())]
                };
                // Avoid accidentally creating a brand-new identity with the exact
                // same numeric id and name as an absent remembered list/link.
                if kind == "collection" {
                    let next_id = snap.counts().0 + 1;
                    let o = self.oracle.lock().unwrap();
                    let collides = o.active_list.iter().any(|(id, (_, seen))| {
                        seen == name && o.ever_list.get(id).is_some_and(|(cid, _)| *cid == next_id)
                    }) || o
                        .identity_album
                        .values()
                        .any(|(cid, _, seen)| *cid == next_id && seen == name);
                    if collides {
                        name = "Scratch";
                    }
                }
                let (id, ident) = self.app.create_user_collection(name, parent, kind);
                *label = format!("create {kind} {id} (ident={ident}, {name:?}, parent={parent:?})");
                true
            }
            // Undo last 1..=2 changes (restoring exact ids & identities, keeping high-water).
            9 if self.undo_stack.len() >= 2 => {
                let back = 1 + self.rng.range(2.min(self.undo_stack.len() - 1));
                for _ in 0..back {
                    self.undo_stack.pop();
                }
                let target = self.undo_stack.last().unwrap().clone();
                self.app.restore_snapshot(&target, true);
                *label = format!("undo {back} step(s)");
                true
            }
            // Edit a photo (drives replacements!).
            10 => {
                let photo = PHOTOS[self.rng.range(PHOTOS.len())];
                self.edit_tick += 1;
                let secs = self.edit_tick;
                self.app.sql(&format!(
                    "UPDATE photos SET edited_at = datetime('2027-01-01 00:00:00', '+{secs} seconds') WHERE id = {photo}"
                ));
                *label = format!("edit photo {photo}");
                true
            }
            // Move a collection to top-level (can move an own list out of SmugMug!).
            _ if !col_ids.is_empty() => {
                let col = col_ids[self.rng.range(col_ids.len())];
                if cols[&col].1.is_none() {
                    return false;
                }
                self.push_undo();
                self.app.sql(&format!(
                    "UPDATE collections SET parent = NULL WHERE id = {col}"
                ));
                *label = format!("move col {col} ({}) to top", cols[&col].0);
                true
            }
            _ => false,
        }
    }

    fn do_rename_catalog(&mut self) {
        self.move_count += 1;
        let new_path = self
            .data_dir
            .path()
            .join(format!("Moved{}.rawmakase", self.move_count));
        self.app.move_catalog(new_path.clone());
        self.steps.push(format!(
            "rename_catalog -> {}",
            new_path.file_name().unwrap().to_string_lossy()
        ));
    }

    fn do_restore_backup(&mut self) {
        let idx = self.rng.range(self.backups.len());
        let backup = self.backups[idx].clone();
        self.backups.truncate(idx + 1);
        self.app.restore_snapshot(&backup, false);
        // Restoring a backup file replaces the catalog on disk; in-memory Undo starts fresh.
        self.undo_stack = vec![self.app.snapshot()];
        self.restore_count += 1;
        let mut note = format!("restore_backup(idx={idx}");
        // Often create a new collection immediately so an old id is handed out
        // again with a brand-new logical identity!
        if self.rng.bool(2, 3) {
            let snap = self.app.snapshot();
            let root = snap
                .collections
                .iter()
                .find(|(_, n, p, k)| n == ROOT && p.is_none() && k == "set")
                .map(|(id, _, _, _)| *id);
            let parent = if self.rng.bool(1, 2) { None } else { root };
            let next_id = snap.counts().0 + 1;
            let (taken_name, prev_album_photos) = {
                let o = self.oracle.lock().unwrap();
                let link = o
                    .identity_album
                    .values()
                    .find(|(cid, _, _)| *cid == next_id);
                let reused_alb = o.reused_link_albums.get(&next_id);
                let name = link
                    .map(|(_, _, seen)| seen.clone())
                    .or_else(|| {
                        reused_alb
                            .and_then(|alb| o.gallery_paths.get(alb))
                            .and_then(|p| p.last().cloned())
                    })
                    .or_else(|| {
                        o.active_list.iter().find_map(|(id, (_, seen))| {
                            o.ever_list
                                .get(id)
                                .filter(|(cid, _)| *cid == next_id)
                                .map(|_| seen.clone())
                        })
                    });
                let album_photos = link
                    .map(|(_, alb, _)| alb)
                    .or(reused_alb)
                    .and_then(|alb| o.published.get(alb).cloned())
                    .unwrap_or_default();
                (name, album_photos)
            };
            let pool: &[&str] = if parent.is_none() {
                &USER_TOP_NAMES
            } else {
                &GALLERY_NAMES
            };
            let mut name = pool[self.rng.range(pool.len())];
            if taken_name.as_deref() == Some(name) {
                name = pool
                    .iter()
                    .copied()
                    .find(|&n| Some(n) != taken_name.as_deref())
                    .unwrap_or("Scratch");
            }
            let (id, ident) = self.app.create_user_collection(name, parent, "collection");
            let other_photos: Vec<i64> = PHOTOS
                .into_iter()
                .filter(|p| !prev_album_photos.contains(p))
                .collect();
            let photo = if !other_photos.is_empty() {
                other_photos[self.rng.range(other_photos.len())]
            } else {
                PHOTOS[self.rng.range(PHOTOS.len())]
            };
            self.app.sql(&format!(
                "INSERT OR IGNORE INTO collection_photos VALUES ({id}, {photo})"
            ));
            note.push_str(&format!(
                ", reused_col={id} ident={ident} {name:?} photo={photo}"
            ));
        }
        note.push(')');
        self.steps.push(note);
    }

    fn do_answer_doubt(&mut self) -> bool {
        let panel = self.host.open_panel(PANEL_ID).unwrap();
        validate_controls(&panel).unwrap();
        let mut buttons = Vec::new();
        collect_buttons(&panel, &mut buttons);
        let doubt_buttons: Vec<(String, String)> = buttons
            .into_iter()
            .filter(|(id, _)| {
                id.starts_with("keep-list-")
                    || id.starts_with("retire-list-")
                    || id.starts_with("keep-link-")
                    || id.starts_with("drop-link-")
            })
            .collect();
        if doubt_buttons.is_empty() {
            return false;
        }
        let (btn_id, title) = &doubt_buttons[self.rng.range(doubt_buttons.len())];
        let snap = self.app.snapshot();
        let cols = snap.col_map();
        let members = snap.members_map();

        let before = count_panel_updates(&self.host.recorded());
        self.host.click(PANEL_ID, btn_id).unwrap();
        self.host.wait_for(|r| count_panel_updates(r) > before);

        // Update oracle for the user's answer (purely from user's click, panel text, & snapshot!).
        let mut o = self.oracle.lock().unwrap();
        let (c_high, p_high) = snap.counts();
        if c_high >= o.high_cols && p_high >= o.high_photos {
            o.last_path = snap.path.clone();
        }
        if let Some(col_id) = btn_id
            .strip_prefix("keep-list-")
            .and_then(|s| s.parse::<i64>().ok())
        {
            if let Some(&ident) = snap.identities.get(&col_id)
                && let Some((name, _, _)) = cols.get(&col_id)
            {
                if let Some((_, seen)) = o.active_list.get_mut(&ident) {
                    *seen = name.clone();
                } else {
                    // User confirmed a collection with a reused id is still the list
                    // named in the panel's question ("<role> is now called <name>.").
                    let mut texts = Vec::new();
                    collect_texts(&panel, &mut texts);
                    let prefix = format!(" is now called {name}.");
                    let role = texts
                        .iter()
                        .find_map(|t| {
                            let before = t.strip_suffix(&prefix)?;
                            OWN.into_iter().find(|r| *r == before).map(str::to_owned)
                        })
                        .or_else(|| o.ever_list.get(&ident).map(|(_, r)| r.clone()))
                        .unwrap_or_else(|| NEW.to_owned());
                    let same_col: Vec<u64> = o
                        .active_list
                        .keys()
                        .copied()
                        .filter(|old| o.ever_list.get(old).is_some_and(|(cid, _)| *cid == col_id))
                        .collect();
                    for old in same_col {
                        o.active_list.remove(&old);
                        if let Some(k) = o.list_known.remove(&old) {
                            o.list_known.entry(ident).or_default().extend(k);
                        }
                    }
                    o.ever_list_col_ids.insert(col_id);
                    o.ever_list.insert(ident, (col_id, role.clone()));
                    o.active_list.insert(ident, (role, name.clone()));
                }
            }
        } else if let Some(col_id) = btn_id
            .strip_prefix("retire-list-")
            .and_then(|s| s.parse::<i64>().ok())
        {
            if let Some(&ident) = snap.identities.get(&col_id) {
                o.active_list.remove(&ident);
                o.list_known.remove(&ident);
            }
            let same_col: Vec<u64> = o
                .active_list
                .keys()
                .copied()
                .filter(|old| o.ever_list.get(old).is_some_and(|(cid, _)| *cid == col_id))
                .collect();
            for old in same_col {
                o.active_list.remove(&old);
                o.list_known.remove(&old);
            }
        } else if let Some(col_id) = btn_id
            .strip_prefix("keep-link-")
            .and_then(|s| s.parse::<i64>().ok())
        {
            o.reused_link_albums.remove(&col_id);
            if let Some(&ident) = snap.identities.get(&col_id)
                && let Some((name, _, _)) = cols.get(&col_id)
            {
                // The user confirmed this collection is still that gallery (even if
                // its numeric id was reused after a restore!).
                let gallery_title = title.strip_prefix("Still ").unwrap_or("");
                let album = o
                    .identity_album
                    .get(&ident)
                    .map(|(_, a, _)| a.clone())
                    .or_else(|| {
                        o.gallery_paths
                            .iter()
                            .find(|(_, p)| p.join(" › ") == gallery_title)
                            .map(|(a, _)| a.clone())
                    });
                if let Some(album) = album {
                    // Drop any earlier identity that held this album.
                    o.identity_album.retain(|_, (_, a, _)| *a != album);
                    o.identity_album
                        .insert(ident, (col_id, album.clone(), name.clone()));
                    o.ever_album.insert(ident, (col_id, album));
                }
            }
        } else if let Some(col_id) = btn_id
            .strip_prefix("drop-link-")
            .and_then(|s| s.parse::<i64>().ok())
        {
            o.reused_link_albums.remove(&col_id);
            if let Some(&ident) = snap.identities.get(&col_id) {
                o.identity_album.remove(&ident);
            }
            o.identity_album.retain(|_, (cid, _, _)| *cid != col_id);
            if let Some(ps) = members.get(&col_id) {
                o.held.extend(ps.iter().copied());
            }
        }
        drop(o);
        self.doubts_answered += 1;
        self.steps
            .push(format!("answer_doubt({btn_id}, {title:?})"));
        true
    }

    fn do_add_to_gallery(&mut self) {
        let albums = self.smug.albums.lock().unwrap().clone();
        if albums.is_empty() {
            return;
        }
        let album = &albums[self.rng.range(albums.len())];
        let photo = {
            let o = self.oracle.lock().unwrap();
            let held: Vec<i64> = o.held.iter().copied().collect();
            if !held.is_empty() && self.rng.bool(2, 3) {
                held[self.rng.range(held.len())]
            } else {
                PHOTOS[self.rng.range(PHOTOS.len())]
            }
        };
        let delivery = format!("add-{}", self.steps.len());
        let updates_before = count_panel_updates(&self.host.recorded());
        let sends_before = {
            let mut o = self.oracle.lock().unwrap();
            o.in_add_to_gallery = true;
            o.uploads + o.replacements + o.add_to_gallery_sends
        };
        let begun = self.host.request(begin_req(
            &delivery,
            self.export_dir.path(),
            1,
            json!({"action": "Add to gallery", "gallery": album.name}),
        ));
        if begun.is_err() {
            self.oracle.lock().unwrap().in_add_to_gallery = false;
            return;
        }
        let path = self.export_dir.path().join(format!("{photo}.jpg"));
        self.edit_tick += 1;
        std::fs::write(&path, format!("add-{photo}-tick-{}", self.edit_tick)).unwrap();
        self.host
            .request(file_req(&delivery, 0, &path, Some(&format!("u{photo}"))))
            .unwrap();
        let ended_val = self.host.request(end_req(&delivery, 1, false)).unwrap();
        let _ended: ExportEnded = serde_json::from_value(ended_val).unwrap();
        let sends_after = {
            let mut o = self.oracle.lock().unwrap();
            o.in_add_to_gallery = false;
            o.uploads + o.replacements + o.add_to_gallery_sends
        };
        if sends_after > sends_before {
            self.host
                .wait_for(|r| count_panel_updates(r) > updates_before);
        }
        self.steps.push(format!(
            "add_to_gallery(photo={photo}, gallery={:?})",
            album.name
        ));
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
        let sends_before = {
            let o = self.oracle.lock().unwrap();
            o.uploads + o.replacements + o.add_to_gallery_sends
        };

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
        if let Err(err) = begun {
            if err.message.contains("Preferences > Extensions > SmugMug") {
                self.oracle.lock().unwrap().doubts_hit += 1;
            }
            note.push_str(", begin_err)");
            self.steps.push(note);
            return;
        }

        // Snapshot which marked photos have all their galleries linked & present
        // when Sync begins (if Sync succeeds for a marked photo with all copies
        // replaced, Sync unmarks it).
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

        self.oracle.lock().unwrap().sync_photos = photos.iter().copied().collect();
        let begin_uploads_before = self.ledger.begin_upload_calls.load(Ordering::SeqCst);
        for (i, &photo) in photos.iter().enumerate() {
            let path = self.export_dir.path().join(format!("{photo}.jpg"));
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
            let start = Instant::now();
            while self.ledger.begin_upload_calls.load(Ordering::SeqCst) == begin_uploads_before
                && start.elapsed() < Duration::from_millis(20)
            {
                std::thread::yield_now();
            }
            if self.apply_catalog_mutation(&mut mid_label) {
                note.push_str(&format!("({mid_label})"));
            }
            writer.execute_batch("COMMIT").unwrap();
        }

        let ended_val = self
            .host
            .request(end_req(&delivery, photos.len() as u32, false))
            .unwrap();
        let ended: ExportEnded = serde_json::from_value(ended_val).unwrap();
        self.unclear_next.store(false, Ordering::SeqCst);
        {
            let mut o = self.oracle.lock().unwrap();
            o.sync_photos.clear();
            o.pending_creates.clear();
        }

        // Omitted indices in `ended.files` mean `Sent::Sent` in the protocol.
        let mut results = vec![Sent::Sent; photos.len()];
        for f in &ended.files {
            if let Some(slot) = results.get_mut(f.index as usize) {
                *slot = f.result;
            }
        }
        // If a marked photo's Sync result was `Sent`, its manual mark was satisfied and cleared.
        {
            let mut o = self.oracle.lock().unwrap();
            for (photo, result) in photos.iter().zip(&results) {
                if *result == Sent::Sent {
                    o.marked.remove(photo);
                }
            }
        }

        let sends_after = {
            let o = self.oracle.lock().unwrap();
            o.uploads + o.replacements + o.add_to_gallery_sends
        };
        if sends_after > sends_before {
            self.host
                .wait_for(|r| count_panel_updates(r) > updates_before);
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
                        let mut o = self.oracle.lock().unwrap();
                        o.arrived_uploads.insert((photo_id, send.album.clone()));
                        o.published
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
        if choice < 32 {
            let mut label = String::new();
            if self.apply_catalog_mutation(&mut label) {
                self.steps.push(label);
            }
        } else if choice < 44 {
            self.steps.push("refresh".into());
            self.do_refresh(None);
        } else if choice < 58 {
            let snap = self.app.snapshot();
            let missing_edited_with_mark = {
                let o = self.oracle.lock().unwrap();
                !o.marked.is_empty() && o.current_own_list(&snap, EDITED).is_none()
            };
            let (fail_at, applied) = if missing_edited_with_mark {
                (1, false)
            } else {
                (self.rng.range(3), self.rng.bool(1, 2))
            };
            self.steps.push(format!(
                "interrupted_refresh(fail_at={fail_at}, applied={applied})"
            ));
            self.do_refresh(Some(Interrupt {
                remaining: fail_at,
                applied,
            }));
        } else if choice < 70 {
            self.do_sync(false);
        } else if choice < 75 {
            self.do_sync(true);
        } else if choice < 80 {
            self.do_add_to_gallery();
        } else if choice < 91 {
            if !self.do_answer_doubt() {
                self.steps.push("refresh".into());
                self.do_refresh(None);
            }
        } else if choice < 95 {
            self.do_rename_catalog();
        } else if choice < 98 {
            self.do_restore_backup();
        } else if choice < 99 {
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

    fn run(mut self, steps: usize) -> RunStats {
        for _ in 0..steps {
            self.step();
        }
        self.host.finish().unwrap();
        let o = self.oracle.lock().unwrap();
        RunStats {
            sequences: 1,
            steps,
            uploads: o.uploads,
            replacements: o.replacements,
            add_to_gallery: o.add_to_gallery_sends,
            doubts_hit: o.doubts_hit,
            doubts_answered: self.doubts_answered,
            moves: self.move_count,
            restores: self.restore_count,
            manual_marks: self.manual_marks,
        }
    }
}

fn run_seeds(seeds: impl Iterator<Item = u64>, steps_per_seed: usize) -> RunStats {
    let mut total = RunStats::default();
    for seed in seeds {
        let world = World::new(seed);
        let s = world.run(steps_per_seed);
        total.sequences += s.sequences;
        total.steps += s.steps;
        total.uploads += s.uploads;
        total.replacements += s.replacements;
        total.add_to_gallery += s.add_to_gallery;
        total.doubts_hit += s.doubts_hit;
        total.doubts_answered += s.doubts_answered;
        total.moves += s.moves;
        total.restores += s.restores;
        total.manual_marks += s.manual_marks;
    }
    total
}

#[test]
fn random_sequences_hold_all_invariants() {
    let stats = run_seeds(1..=16, 60);
    assert_eq!((stats.sequences, stats.steps), (16, 960));
    assert!(stats.uploads > 0, "no Sync uploads happened: {stats:?}");
    assert!(
        stats.replacements > 0,
        "no Sync replacements happened: {stats:?}"
    );
    assert!(
        stats.add_to_gallery > 0,
        "no Add to gallery sends happened: {stats:?}"
    );
    assert!(
        stats.doubts_answered > 0,
        "no doubts were answered: {stats:?}"
    );
    assert!(stats.moves > 0, "no catalog renames happened: {stats:?}");
    assert!(
        stats.restores > 0,
        "no catalog restores happened: {stats:?}"
    );
    assert!(
        stats.manual_marks > 0,
        "no manual marks happened: {stats:?}"
    );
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
    let mut total = RunStats::default();
    while Instant::now() < deadline {
        let s = World::new(seed).run(60);
        total.sequences += s.sequences;
        total.steps += s.steps;
        total.uploads += s.uploads;
        total.replacements += s.replacements;
        total.add_to_gallery += s.add_to_gallery;
        total.doubts_hit += s.doubts_hit;
        total.doubts_answered += s.doubts_answered;
        total.moves += s.moves;
        total.restores += s.restores;
        total.manual_marks += s.manual_marks;
        seed += 1;
    }
    eprintln!("MODEL FUZZ COMPLETE ({secs}s): {total:?}");
    assert!(total.uploads > 0 && total.replacements > 0, "{total:?}");
}
