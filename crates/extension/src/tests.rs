mod collections;
mod delivery;
mod exported;
mod gaps;
mod identity;
mod model;
mod panel;
mod sync;

use crate::collections::Control as AppControl;
use crate::delivery::{FileOutcome, check_format, pack_results};
use crate::panel::format_time;
use crate::redact::Redactor;
use crate::{
    CompletedSignIn, DESTINATION_ID, PANEL_ID, PendingSignIn, SignIn, extension_with_hooks,
};
use contract::{
    Album, ApiKey, CatalogId, CatalogView, Child, ChildKind, Claim, Creation, CreationClaim,
    FoundImage, Gate, Held, Ledger, LedgerError, MatchReport, Observed, Placed, Privacy,
    PublishedCopy, RemoteImage, Saved, Sending, SmugError, SmugMug,
};
use md5::{Digest, Md5};
use rawmakase_extension::mock::{MockHost, Recorded};
use rawmakase_extension::protocol::MAX_LINE;
use rawmakase_extension::protocol::controls::{
    Control, ControlKind, validate as validate_controls,
};
use rawmakase_extension::protocol::manifest::{Files, Manifest, PanelPlace, SettingControl, Start};
use rawmakase_extension::protocol::method::{
    AppEvent, AppRequest, ExportBegin, ExportEnd, ExportEnded, ExportFile, ExportStopped,
    FileResult, PanelUpdate, Sent,
};
use rawmakase_extension::{ErrorCode, RemoteError, ServeOptions};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const TOP: &str = "/api/v2/node/top";

fn md5_bytes(bytes: &[u8]) -> String {
    let digest = Md5::digest(bytes);
    let mut hex = String::with_capacity(32);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

#[derive(Default)]
struct CallLog {
    events: Mutex<Vec<String>>,
}

impl CallLog {
    fn push(&self, entry: impl Into<String>) {
        self.events.lock().unwrap().push(entry.into());
    }

    fn snapshot(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

type AlbumsFn = Arc<dyn Fn(&AtomicBool) -> Result<Vec<Album>, SmugError> + Send + Sync>;
type CreateAlbumFn = Arc<dyn Fn(&str, &AtomicBool) -> Result<Album, SmugError> + Send + Sync>;
type CreateFolderFn =
    Arc<dyn Fn(&str, &str, &AtomicBool) -> Result<String, SmugError> + Send + Sync>;
type UploadFn =
    Arc<dyn Fn(&str, &Path, &AtomicBool) -> Result<RemoteImage, SmugError> + Send + Sync>;
type ReplaceFn =
    Arc<dyn Fn(&str, &Path, &AtomicBool) -> Result<RemoteImage, SmugError> + Send + Sync>;
type HeldFn = Arc<dyn Fn(&str, &AtomicBool) -> Result<Held, SmugError> + Send + Sync>;
type AlbumImagesFn =
    Arc<dyn Fn(&str, &AtomicBool) -> Result<Vec<FoundImage>, SmugError> + Send + Sync>;
type FindFn =
    Arc<dyn Fn(&str, &str, &AtomicBool) -> Result<Vec<FoundImage>, SmugError> + Send + Sync>;
type ImportFn =
    Arc<dyn Fn(&Path, &Path, Option<&str>) -> Result<MatchReport, LedgerError> + Send + Sync>;
type OwnerFn = Arc<dyn Fn() -> Result<Option<String>, LedgerError> + Send + Sync>;
type BeforeObserveFn = Arc<dyn Fn() + Send + Sync>;

struct FakeSmug {
    log: Arc<CallLog>,
    albums: Mutex<Vec<Album>>,
    next_id: AtomicUsize,
    albums_fn: Mutex<Option<AlbumsFn>>,
    create_album_fn: Mutex<Option<CreateAlbumFn>>,
    create_folder_fn: Mutex<Option<CreateFolderFn>>,
    upload_fn: Mutex<Option<UploadFn>>,
    replace_fn: Mutex<Option<ReplaceFn>>,
    /// What each folder holds, by its node. `/api/v2/node/top` is the top one.
    folders: Mutex<HashMap<String, Vec<Child>>>,
    offline: AtomicBool,
    held_fn: Mutex<Option<HeldFn>>,
    album_images_fn: Mutex<Option<AlbumImagesFn>>,
    find_fn: Mutex<Option<FindFn>>,
    active_total: AtomicUsize,
    peak_total: AtomicUsize,
    active_per_image: Mutex<HashMap<String, usize>>,
    peak_per_image: Mutex<HashMap<String, usize>>,
    upload_calls: AtomicUsize,
    replace_calls: AtomicUsize,
    create_calls: AtomicUsize,
    album_images_calls: AtomicUsize,
    held_calls: AtomicUsize,
}

impl FakeSmug {
    fn new(log: Arc<CallLog>) -> Arc<Self> {
        Arc::new(Self {
            log,
            albums: Mutex::new(Vec::new()),
            next_id: AtomicUsize::new(1),
            albums_fn: Mutex::new(None),
            create_album_fn: Mutex::new(None),
            create_folder_fn: Mutex::new(None),
            upload_fn: Mutex::new(None),
            replace_fn: Mutex::new(None),
            folders: Mutex::default(),
            offline: AtomicBool::new(false),
            held_fn: Mutex::new(None),
            album_images_fn: Mutex::new(None),
            find_fn: Mutex::new(None),
            active_total: AtomicUsize::new(0),
            peak_total: AtomicUsize::new(0),
            active_per_image: Mutex::new(HashMap::new()),
            peak_per_image: Mutex::new(HashMap::new()),
            upload_calls: AtomicUsize::new(0),
            replace_calls: AtomicUsize::new(0),
            create_calls: AtomicUsize::new(0),
            album_images_calls: AtomicUsize::new(0),
            held_calls: AtomicUsize::new(0),
        })
    }

    fn set_albums(&self, albums: Vec<Album>) {
        *self.albums.lock().unwrap() = albums;
    }

    fn on_albums(
        &self,
        f: impl Fn(&AtomicBool) -> Result<Vec<Album>, SmugError> + Send + Sync + 'static,
    ) {
        *self.albums_fn.lock().unwrap() = Some(Arc::new(f));
    }

    fn on_create_album(
        &self,
        f: impl Fn(&str, &AtomicBool) -> Result<Album, SmugError> + Send + Sync + 'static,
    ) {
        *self.create_album_fn.lock().unwrap() = Some(Arc::new(f));
    }

    fn on_create_folder(
        &self,
        f: impl Fn(&str, &str, &AtomicBool) -> Result<String, SmugError> + Send + Sync + 'static,
    ) {
        *self.create_folder_fn.lock().unwrap() = Some(Arc::new(f));
    }

    fn on_upload(
        &self,
        f: impl Fn(&str, &Path, &AtomicBool) -> Result<RemoteImage, SmugError> + Send + Sync + 'static,
    ) {
        *self.upload_fn.lock().unwrap() = Some(Arc::new(f));
    }

    fn on_replace(
        &self,
        f: impl Fn(&str, &Path, &AtomicBool) -> Result<RemoteImage, SmugError> + Send + Sync + 'static,
    ) {
        *self.replace_fn.lock().unwrap() = Some(Arc::new(f));
    }

    fn on_held(
        &self,
        f: impl Fn(&str, &AtomicBool) -> Result<Held, SmugError> + Send + Sync + 'static,
    ) {
        *self.held_fn.lock().unwrap() = Some(Arc::new(f));
    }

    fn on_album_images(
        &self,
        f: impl Fn(&str, &AtomicBool) -> Result<Vec<FoundImage>, SmugError> + Send + Sync + 'static,
    ) {
        *self.album_images_fn.lock().unwrap() = Some(Arc::new(f));
    }

    fn on_find(
        &self,
        f: impl Fn(&str, &str, &AtomicBool) -> Result<Vec<FoundImage>, SmugError>
        + Send
        + Sync
        + 'static,
    ) {
        *self.find_fn.lock().unwrap() = Some(Arc::new(f));
    }

    fn enter_total(&self) {
        let now = self.active_total.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak_total.fetch_max(now, Ordering::SeqCst);
    }

    fn leave_total(&self) {
        self.active_total.fetch_sub(1, Ordering::SeqCst);
    }

    fn enter_image(&self, image: &str) {
        let mut active = self.active_per_image.lock().unwrap();
        let now = {
            let e = active.entry(image.to_string()).or_insert(0);
            *e += 1;
            *e
        };
        let mut peak = self.peak_per_image.lock().unwrap();
        let p = peak.entry(image.to_string()).or_insert(0);
        *p = (*p).max(now);
    }

    fn leave_image(&self, image: &str) {
        let mut active = self.active_per_image.lock().unwrap();
        if let Some(e) = active.get_mut(image) {
            *e = e.saturating_sub(1);
        }
    }

    fn peak_for_image(&self, image: &str) -> usize {
        self.peak_per_image
            .lock()
            .unwrap()
            .get(image)
            .copied()
            .unwrap_or(0)
    }

    /// Puts something in a folder and answers its node.
    fn add_child(&self, parent: &str, name: &str, what: ChildKind) -> String {
        let node = format!("/api/v2/node/{}", name.replace(' ', ""));
        let child = Child {
            node: node.clone(),
            name: name.into(),
            what,
        };
        let mut folders = self.folders.lock().unwrap();
        folders.entry(parent.into()).or_default().push(child);
        node
    }
}

impl SmugMug for FakeSmug {
    fn whoami(&self, _: &AtomicBool) -> Result<String, SmugError> {
        if self.offline.load(Ordering::SeqCst) {
            return Err(SmugError::Unreachable("offline".into()));
        }
        Ok("nicky".into())
    }

    fn albums(&self, stop: &AtomicBool) -> Result<Vec<Album>, SmugError> {
        self.log.push("smug.albums");
        let cb = self.albums_fn.lock().unwrap().clone();
        match cb {
            Some(f) => f(stop),
            None => Ok(self.albums.lock().unwrap().clone()),
        }
    }

    fn top_folder(&self, _: &AtomicBool) -> Result<String, SmugError> {
        Ok(TOP.into())
    }

    fn children(&self, node: &str, _: &AtomicBool) -> Result<Vec<Child>, SmugError> {
        self.log.push(format!("smug.children {node}"));
        let folders = self.folders.lock().unwrap();
        Ok(folders.get(node).cloned().unwrap_or_default())
    }

    fn create_gallery(
        &self,
        parent: &str,
        name: &str,
        stop: &AtomicBool,
    ) -> Result<Album, SmugError> {
        self.create_calls.fetch_add(1, Ordering::SeqCst);
        self.log
            .push(format!("smug.create_gallery:{parent}:{name}"));
        let cb = self.create_album_fn.lock().unwrap().clone();
        if let Some(f) = cb {
            return f(name, stop);
        }
        let n = self.next_id.fetch_add(1, Ordering::SeqCst);
        let album = Album {
            uri: format!("/api/v2/album/NEW{n}"),
            name: name.into(),
            url: format!("https://nicky.smugmug.com/{name}"),
        };
        self.albums.lock().unwrap().push(album.clone());
        let what = ChildKind::Gallery {
            album: album.clone(),
            privacy: Privacy::Unlisted,
        };
        self.add_child(parent, name, what);
        Ok(album)
    }

    fn create_folder(
        &self,
        parent: &str,
        name: &str,
        stop: &AtomicBool,
    ) -> Result<String, SmugError> {
        self.log.push(format!("smug.create_folder:{parent}:{name}"));
        let cb = self.create_folder_fn.lock().unwrap().clone();
        if let Some(f) = cb {
            return f(parent, name, stop);
        }
        Ok(self.add_child(parent, name, ChildKind::Folder))
    }

    fn upload(
        &self,
        album: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError> {
        self.upload_calls.fetch_add(1, Ordering::SeqCst);
        self.log.push(format!(
            "smug.upload:{album}:{}",
            file.file_name().unwrap_or_default().to_string_lossy()
        ));
        self.enter_total();
        let cb = self.upload_fn.lock().unwrap().clone();
        let result = match cb {
            Some(f) => f(album, file, stop),
            None => {
                let n = self.next_id.fetch_add(1, Ordering::SeqCst);
                Ok(RemoteImage {
                    uri: format!("/api/v2/image/UP{n}"),
                    url: Some(format!("https://nicky.smugmug.com/i-UP{n}")),
                })
            }
        };
        self.leave_total();
        result
    }

    fn replace(
        &self,
        image: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError> {
        self.replace_calls.fetch_add(1, Ordering::SeqCst);
        self.log.push(format!("smug.replace:{image}"));
        self.enter_total();
        self.enter_image(image);
        let cb = self.replace_fn.lock().unwrap().clone();
        let result = match cb {
            Some(f) => f(image, file, stop),
            None => Ok(RemoteImage {
                uri: image.to_string(),
                url: Some(format!("https://nicky.smugmug.com{image}")),
            }),
        };
        self.leave_image(image);
        self.leave_total();
        result
    }

    fn save_original(
        &self,
        image: &str,
        folder: &Path,
        _: &AtomicBool,
    ) -> Result<Saved, SmugError> {
        panic!("nothing saves {image} in {}", folder.display())
    }

    fn held(&self, image: &str, stop: &AtomicBool) -> Result<Held, SmugError> {
        self.held_calls.fetch_add(1, Ordering::SeqCst);
        self.log.push(format!("smug.held:{image}"));
        let cb = self.held_fn.lock().unwrap().clone();
        match cb {
            Some(f) => f(image, stop),
            None => Ok(Held {
                md5: md5_bytes(b"original-on-smugmug"),
                processing: false,
            }),
        }
    }

    fn album_images(&self, album: &str, stop: &AtomicBool) -> Result<Vec<FoundImage>, SmugError> {
        self.album_images_calls.fetch_add(1, Ordering::SeqCst);
        self.log.push(format!("smug.album_images:{album}"));
        let cb = self.album_images_fn.lock().unwrap().clone();
        match cb {
            Some(f) => f(album, stop),
            None => Ok(Vec::new()),
        }
    }

    fn find(
        &self,
        album: &str,
        md5: &str,
        stop: &AtomicBool,
    ) -> Result<Vec<FoundImage>, SmugError> {
        self.log.push(format!("smug.find:{album}:{md5}"));
        let cb = self.find_fn.lock().unwrap().clone();
        match cb {
            Some(f) => f(album, md5, stop),
            None => Ok(Vec::new()),
        }
    }
}

/// The real ledger, with failures to order and a log of the calls that write.
struct FakeLedger {
    log: Arc<CallLog>,
    store: ledger::Store,
    _dir: tempfile::TempDir,
    finished_ids: Mutex<Vec<i64>>,
    abandoned_ids: Mutex<Vec<i64>>,
    seen_md5s: Mutex<Vec<String>>,
    force_claim_changed: AtomicBool,
    begin_repl_err: Mutex<Option<String>>,
    finish_upload_err: Mutex<Option<String>>,
    finish_upload_fail_times: AtomicUsize,
    finish_upload_attempts: AtomicUsize,
    finish_repl_err: Mutex<Option<String>>,
    abandon_err: Mutex<Option<String>>,
    unsettled_err: Mutex<Option<String>>,
    copies_err: Mutex<Option<String>>,
    import_fn: Mutex<Option<ImportFn>>,
    owner_fn: Mutex<Option<OwnerFn>>,
    import_calls: Mutex<Vec<(PathBuf, PathBuf, Option<String>)>>,
    before_observe: Mutex<Option<BeforeObserveFn>>,
    stale_observe_hits: AtomicUsize,
    pause: Mutex<()>,
}

fn failure(ordered: &Mutex<Option<String>>) -> Result<(), LedgerError> {
    let ordered = ordered.lock().unwrap().clone();
    ordered.map_or(Ok(()), |err| Err(err.into()))
}

fn album_at(uri: &str) -> Album {
    Album {
        uri: uri.into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }
}

fn went(claim: Result<Claim, LedgerError>) -> Sending {
    match claim.unwrap() {
        Claim::Go(sending) => sending,
        other => panic!("expected Go, got {other:?}"),
    }
}

impl FakeLedger {
    fn new(log: Arc<CallLog>) -> Arc<Self> {
        let dir = tempfile::tempdir().unwrap();
        let store = ledger::Store::open(dir.path().join("published.sqlite")).unwrap();
        Self::with_store(log, dir, store)
    }

    fn with_store(log: Arc<CallLog>, dir: tempfile::TempDir, store: ledger::Store) -> Arc<Self> {
        Arc::new(Self {
            log,
            store,
            _dir: dir,
            finished_ids: Mutex::default(),
            abandoned_ids: Mutex::default(),
            seen_md5s: Mutex::default(),
            force_claim_changed: AtomicBool::default(),
            begin_repl_err: Mutex::default(),
            finish_upload_err: Mutex::default(),
            finish_upload_fail_times: AtomicUsize::default(),
            finish_upload_attempts: AtomicUsize::default(),
            finish_repl_err: Mutex::default(),
            abandon_err: Mutex::default(),
            unsettled_err: Mutex::default(),
            copies_err: Mutex::default(),
            import_fn: Mutex::default(),
            owner_fn: Mutex::default(),
            import_calls: Mutex::default(),
            before_observe: Mutex::default(),
            stale_observe_hits: AtomicUsize::default(),
            pause: Mutex::default(),
        })
    }

    fn add_copy(&self, copy: PublishedCopy) {
        let had_owner = self.store.owner().unwrap().is_some();
        let seed = md5_bytes(copy.image.as_bytes());
        let sending = self.pending_upload(&copy.photo_uuid, &copy.album, "seed.jpg", &seed);
        let image = RemoteImage {
            uri: copy.image,
            url: copy.url,
        };
        self.store.finish_upload(sending.id, &image).unwrap();
        if !had_owner {
            let db = rusqlite::Connection::open(self._dir.path().join("published.sqlite")).unwrap();
            db.execute("DELETE FROM owner", []).unwrap();
        }
    }

    fn pending_upload(&self, photo_uuid: &str, album: &str, name: &str, md5: &str) -> Sending {
        let mark = self.store.mark().unwrap();
        let owner = self
            .store
            .owner()
            .unwrap()
            .unwrap_or_else(|| "nicky".into());
        went(
            self.store
                .begin_upload(photo_uuid, &album_at(album), name, md5, mark, &owner, None),
        )
    }

    /// A pending replacement of a recorded image that held `before`.
    fn pending_replacement(
        &self,
        photo_uuid: &str,
        image: &str,
        before: &[u8],
        md5: &str,
    ) -> Sending {
        let before = md5_bytes(before);
        let owner = self
            .store
            .owner()
            .unwrap()
            .unwrap_or_else(|| "nicky".into());
        went(self.store.begin_replacement(
            photo_uuid, image, None, &before, "edit.jpg", md5, &owner, None,
        ))
    }

    fn unsettled_list(&self) -> Vec<Sending> {
        self.store.unsettled().unwrap()
    }

    fn on_import(
        &self,
        f: impl Fn(&Path, &Path, Option<&str>) -> Result<MatchReport, LedgerError>
        + Send
        + Sync
        + 'static,
    ) {
        *self.import_fn.lock().unwrap() = Some(Arc::new(f));
    }

    fn on_owner(
        &self,
        f: impl Fn() -> Result<Option<String>, LedgerError> + Send + Sync + 'static,
    ) {
        *self.owner_fn.lock().unwrap() = Some(Arc::new(f));
    }

    fn on_before_observe(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.before_observe.lock().unwrap() = Some(Arc::new(f));
    }
}

impl Ledger for FakeLedger {
    fn copies_of(&self, photo_uuid: &str) -> Result<Vec<PublishedCopy>, LedgerError> {
        failure(&self.copies_err)?;
        self.store.copies_of(photo_uuid)
    }

    fn copy_of_image(&self, image: &str) -> Result<Option<PublishedCopy>, LedgerError> {
        self.store.copy_of_image(image)
    }

    fn published_photos(&self) -> Result<usize, LedgerError> {
        self.store.published_photos()
    }

    fn mark(&self) -> Result<i64, LedgerError> {
        self.store.mark()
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
        self.seen_md5s.lock().unwrap().push(file_md5.to_string());
        self.log.push(format!("ledger.begin_upload:{}", album.uri));
        if self.force_claim_changed.load(Ordering::SeqCst) {
            return Ok(Claim::Changed);
        }
        self.store
            .begin_upload(photo_uuid, album, file_name, file_md5, listed, owner, gate)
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
        self.seen_md5s.lock().unwrap().push(file_md5.to_string());
        self.log.push(format!("ledger.begin_replacement:{image}"));
        failure(&self.begin_repl_err)?;
        self.store.begin_replacement(
            photo_uuid, image, gallery, before, file_name, file_md5, owner, gate,
        )
    }

    fn finish_upload(&self, id: i64, image: &RemoteImage) -> Result<(), LedgerError> {
        self.finish_upload_attempts.fetch_add(1, Ordering::SeqCst);
        self.log
            .push(format!("ledger.finish_upload:{id}:{}", image.uri));
        if self.finish_upload_fail_times.load(Ordering::SeqCst) > 0 {
            self.finish_upload_fail_times.fetch_sub(1, Ordering::SeqCst);
            return Err("transient sqlite busy".into());
        }
        failure(&self.finish_upload_err)?;
        self.store.finish_upload(id, image)?;
        self.finished_ids.lock().unwrap().push(id);
        Ok(())
    }

    fn finish_replacement(&self, id: i64) -> Result<(), LedgerError> {
        self.log.push(format!("ledger.finish_replacement:{id}"));
        failure(&self.finish_repl_err)?;
        self.store.finish_replacement(id)?;
        self.finished_ids.lock().unwrap().push(id);
        Ok(())
    }

    fn abandon(&self, id: i64) -> Result<(), LedgerError> {
        self.log.push(format!("ledger.abandon:{id}"));
        failure(&self.abandon_err)?;
        self.store.abandon(id)?;
        self.abandoned_ids.lock().unwrap().push(id);
        Ok(())
    }

    fn note_exported(&self, photo_uuid: &str, image: &str, at: i64) -> Result<(), LedgerError> {
        self.store.note_exported(photo_uuid, image, at)
    }

    fn view(&self, rawmakase: &Path) -> Result<CatalogView, LedgerError> {
        self.store.view(rawmakase)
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
        self.store.seed(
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
    }

    fn observe(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        observed: &Observed,
    ) -> Result<i64, LedgerError> {
        if let Some(cb) = self.before_observe.lock().unwrap().clone() {
            cb();
        }
        let res = self.store.observe(catalog, revision, fingerprint, observed);
        if let Err(e) = &res
            && e.is::<contract::StaleRevision>()
        {
            self.stale_observe_hits.fetch_add(1, Ordering::SeqCst);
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
        self.store.own(catalog, revision, name, collection)
    }

    fn ready(
        &self,
        catalog: &CatalogId,
        revision: i64,
        finished: Option<&Placed>,
    ) -> Result<i64, LedgerError> {
        self.store.ready(catalog, revision, finished)
    }

    fn placing(
        &self,
        catalog: &CatalogId,
        revision: i64,
        list: i64,
        photos: &BTreeMap<i64, bool>,
    ) -> Result<i64, LedgerError> {
        self.store.placing(catalog, revision, list, photos)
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
        self.store.link(
            catalog,
            revision,
            fingerprint,
            collection,
            album,
            path,
            creation,
            owner,
        )
    }

    fn resolve_list(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        new_name: Option<&str>,
    ) -> Result<i64, LedgerError> {
        drop(self.pause.lock().unwrap_or_else(|e| e.into_inner()));
        self.store
            .resolve_list(catalog, revision, fingerprint, collection, new_name)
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
        drop(self.pause.lock().unwrap_or_else(|e| e.into_inner()));
        self.store
            .resolve_link(catalog, revision, fingerprint, collection, new_name, hold)
    }

    fn unmark(&self, photo_uuid: &str) -> Result<(), LedgerError> {
        self.store.unmark(photo_uuid)
    }

    fn owner(&self) -> Result<Option<String>, LedgerError> {
        let cb = self.owner_fn.lock().unwrap().clone();
        match cb {
            Some(f) => f(),
            None => self.store.owner(),
        }
    }

    fn claim_owner(&self, member: &str) -> Result<String, LedgerError> {
        self.store.claim_owner(member)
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
        self.store
            .begin_creation(parent, name, folder, shown, owner, gate)
    }

    fn settle_creation(&self, id: i64, created: bool) -> Result<(), LedgerError> {
        drop(self.pause.lock().unwrap_or_else(|e| e.into_inner()));
        self.store.settle_creation(id, created)
    }

    fn unsettled_creations(&self) -> Result<Vec<Creation>, LedgerError> {
        self.store.unsettled_creations()
    }

    fn unsettled(&self) -> Result<Vec<Sending>, LedgerError> {
        failure(&self.unsettled_err)?;
        self.store.unsettled()
    }

    fn import(
        &self,
        lightroom: &Path,
        rawmakase: &Path,
        approved: Option<&str>,
    ) -> Result<MatchReport, LedgerError> {
        self.import_calls.lock().unwrap().push((
            lightroom.to_path_buf(),
            rawmakase.to_path_buf(),
            approved.map(str::to_string),
        ));
        let cb = self.import_fn.lock().unwrap().clone();
        match cb {
            Some(f) => f(lightroom, rawmakase, approved),
            None => Ok(MatchReport::default()),
        }
    }
}

type StartSignInFn = Arc<dyn Fn(&Path, &ApiKey) -> Result<PendingSignIn, SmugError> + Send + Sync>;

struct FakeSignIn {
    signed_in: Mutex<Option<String>>,
    start_fn: Mutex<Option<StartSignInFn>>,
    sign_out_err: Mutex<Option<SmugError>>,
    sign_out_calls: AtomicUsize,
}

impl FakeSignIn {
    fn new(initial: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            signed_in: Mutex::new(initial.map(str::to_string)),
            start_fn: Mutex::new(None),
            sign_out_err: Mutex::new(None),
            sign_out_calls: AtomicUsize::new(0),
        })
    }

    fn on_start(
        &self,
        f: impl Fn(&Path, &ApiKey) -> Result<PendingSignIn, SmugError> + Send + Sync + 'static,
    ) {
        *self.start_fn.lock().unwrap() = Some(Arc::new(f));
    }
}

impl SignIn for FakeSignIn {
    fn signed_in(&self, _data_dir: &Path) -> Result<Option<String>, SmugError> {
        Ok(self.signed_in.lock().unwrap().clone())
    }

    fn start(&self, data_dir: &Path, api_key: &ApiKey) -> Result<PendingSignIn, SmugError> {
        let cb = self.start_fn.lock().unwrap().clone();
        match cb {
            Some(f) => f(data_dir, api_key),
            None => Ok(PendingSignIn::new(
                "https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=req123",
                |_stop| Ok(CompletedSignIn::new("nicky", || Ok(()))),
            )),
        }
    }

    fn sign_out(&self, _data_dir: &Path) -> Result<(), SmugError> {
        self.sign_out_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(err) = self.sign_out_err.lock().unwrap().clone() {
            return Err(err);
        }
        *self.signed_in.lock().unwrap() = None;
        Ok(())
    }
}

struct Harness {
    host: MockHost,
    data_dir: tempfile::TempDir,
    export_dir: tempfile::TempDir,
    smug: Arc<FakeSmug>,
    ledger: Arc<FakeLedger>,
    sign_in: Arc<FakeSignIn>,
    log: Arc<CallLog>,
    opened_urls: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    fn new() -> Self {
        Self::with_settings(default_settings())
    }

    fn with_trip() -> Self {
        let h = Self::new();
        h.smug.set_albums(vec![album_at(collections::TRIP)]);
        h
    }

    fn with_settings(settings: Value) -> Self {
        let log = Arc::new(CallLog::default());
        let smug = FakeSmug::new(log.clone());
        let ledger = FakeLedger::new(log.clone());
        let sign_in = FakeSignIn::new(Some("nicky"));
        Self::from_parts(settings, log, smug, ledger, sign_in)
    }

    /// Creates a Harness whose ledger was upgraded on open from a v3 or v4 SQLite file.
    fn with_legacy_ledger(version: u32, extra_sql: &str) -> Self {
        let log = Arc::new(CallLog::default());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("published.sqlite");
        let header = match version {
            3 => "CREATE TABLE published_copies (image TEXT PRIMARY KEY, photo_uuid TEXT NOT NULL, album TEXT NOT NULL, url TEXT);",
            4 => "CREATE TABLE published_copies (image TEXT PRIMARY KEY, photo_uuid TEXT NOT NULL, album TEXT NOT NULL, url TEXT, exported INTEGER);
                  CREATE TABLE galleries (album TEXT PRIMARY KEY, path TEXT NOT NULL);",
            other => panic!("unexpected legacy version {other}"),
        };
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(&format!(
            "{header}
            CREATE INDEX idx_published_copies_photo_album ON published_copies (photo_uuid, album);
            CREATE TABLE sends (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                photo_uuid TEXT NOT NULL,
                kind TEXT NOT NULL CHECK(kind IN ('upload', 'replace')),
                album TEXT NOT NULL,
                image TEXT,
                backup_path TEXT,
                backup_md5 TEXT,
                file_name TEXT NOT NULL,
                file_md5 TEXT NOT NULL,
                gallery TEXT,
                link TEXT,
                started INTEGER NOT NULL,
                state TEXT NOT NULL DEFAULT 'unsettled' CHECK(state IN ('unsettled', 'finished', 'abandoned')),
                settled INTEGER
            );
            CREATE UNIQUE INDEX idx_sends_unsettled_photo ON sends (photo_uuid) WHERE state = 'unsettled';
            CREATE UNIQUE INDEX idx_sends_unsettled_image ON sends (image) WHERE state = 'unsettled' AND image IS NOT NULL;
            CREATE UNIQUE INDEX idx_sends_unsettled_upload_album_md5 ON sends (album, file_md5) WHERE state = 'unsettled' AND kind = 'upload';
            CREATE INDEX idx_sends_album_md5 ON sends (album, file_md5);
            CREATE INDEX idx_sends_settled ON sends (settled);
            PRAGMA user_version = {version};
            {extra_sql}"
        ))
        .unwrap();
        drop(db);
        let store = ledger::Store::open(&path).unwrap();
        let ledger = FakeLedger::with_store(log.clone(), dir, store);
        Self::from_parts(
            default_settings(),
            log.clone(),
            FakeSmug::new(log),
            ledger,
            FakeSignIn::new(Some("nicky")),
        )
    }

    fn from_parts(
        settings: Value,
        log: Arc<CallLog>,
        smug: Arc<FakeSmug>,
        ledger: Arc<FakeLedger>,
        sign_in: Arc<FakeSignIn>,
    ) -> Self {
        let data_dir = tempfile::tempdir().unwrap();
        let export_dir = tempfile::tempdir().unwrap();
        let opened_urls = Arc::new(Mutex::new(Vec::new()));

        let smug_clone = smug.clone();
        let ledger_clone = ledger.clone();
        let opener_urls = opened_urls.clone();
        let ext = extension_with_hooks(
            Arc::new(move |_dir, _key| Ok(smug_clone.clone() as Arc<dyn SmugMug>)),
            Arc::new(move |_dir| Ok(ledger_clone.clone() as Arc<dyn Ledger>)),
            sign_in.clone(),
            Arc::new(move |url| {
                opener_urls.lock().unwrap().push(url.to_string());
                Ok(())
            }),
            // The app's own folder is the harness's data folder.
            Arc::new(|dir| Arc::new(AppControl::new(&dir.join("extension-data/id")))),
        );

        let host =
            MockHost::start_with_options(ext, ServeOptions { api: 6 }, |_, _| Ok(Value::Null));
        let mut hello = MockHost::hello_params();
        hello.data_dir = data_dir.path().to_path_buf();
        hello.settings = settings.as_object().unwrap().clone();
        let reply = host.hello_with(hello).unwrap();
        assert!(reply.implements.contains(&format!("panel/{PANEL_ID}")));
        assert!(
            reply
                .implements
                .contains(&format!("export-destination/{DESTINATION_ID}"))
        );

        Self {
            host,
            data_dir,
            export_dir,
            smug,
            ledger,
            sign_in,
            log,
            opened_urls,
        }
    }

    fn write_export(&self, name: &str) -> PathBuf {
        let path = self.export_dir.path().join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, name).unwrap();
        path
    }

    fn begin(&self, count: u32, options: Value) -> Result<Value, RemoteError> {
        self.host
            .request(begin_req("1", self.export_dir.path(), count, options))
    }

    fn file(&self, index: u32, name: &str, photo_uuid: Option<&str>) -> Result<Value, RemoteError> {
        let path = self.write_export(name);
        self.host.request(file_req("1", index, &path, photo_uuid))
    }

    fn end(&self, files: u32, cancelled: bool) -> Result<ExportEnded, RemoteError> {
        let val = self.host.request(end_req("1", files, cancelled))?;
        Ok(serde_json::from_value(val).unwrap())
    }

    fn begin_as(&self, delivery: &str, options: Value) {
        self.host
            .request(begin_req(delivery, self.export_dir.path(), 9, options))
            .unwrap();
    }

    fn file_bytes(&self, delivery: &str, index: u32, name: &str, bytes: &[u8], uuid: &str) {
        let path = self.export_dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        self.host
            .request(file_req(delivery, index, &path, Some(uuid)))
            .unwrap();
    }

    fn end_as(&self, delivery: &str, files: u32) -> Vec<FileResult> {
        let ended = self.host.request(end_req(delivery, files, false)).unwrap();
        serde_json::from_value::<ExportEnded>(ended).unwrap().files
    }

    /// Exports one file with exact `bytes` as a delivery of its own.
    fn export_one(&self, options: Value, name: &str, bytes: &[u8], uuid: &str) -> FileResult {
        self.begin_as("solo", options);
        self.file_bytes("solo", 0, name, bytes, uuid);
        self.end_as("solo", 1).remove(0)
    }

    /// Clicks a panel button and waits for the next `panel-update`, validating its controls.
    fn click_and_wait(&self, button: &str) -> Vec<Control> {
        let seen = count_panel_updates(&self.host.recorded());
        self.host.click(PANEL_ID, button).unwrap();
        let recorded = self.host.wait_for(|r| count_panel_updates(r) > seen);
        let controls = latest_panel_update(&recorded).unwrap();
        validate_controls(&controls).unwrap();
        controls
    }
}

fn default_settings() -> Value {
    json!({
        "api-key": "test-api-key",
        "api-secret": "super-secret-value-xyz",
    })
}

fn redactor() -> Redactor {
    let redactor = Redactor::default();
    let settings = default_settings();
    redactor.learn(Path::new("/nowhere"), settings.as_object().unwrap());
    redactor
}

fn add_to(gallery: &str) -> Value {
    json!({"action": "Add to gallery", "gallery": gallery})
}

fn update() -> Value {
    json!({"action": "Update published"})
}

fn file_msg(result: &FileResult) -> &str {
    result.message.as_deref().unwrap_or("")
}

fn assert_unconfirmed(result: &FileResult) {
    assert_eq!(result.result, Sent::Failed, "{result:?}");
    assert!(file_msg(result).starts_with("unconfirmed"), "{result:?}");
    assert!(file_msg(result).contains("Preferences"), "{result:?}");
}

fn image(key: &str) -> RemoteImage {
    RemoteImage {
        uri: format!("/api/v2/image/{key}"),
        url: Some(format!("https://nicky.smugmug.com/Trip/i-{key}")),
    }
}

fn copy(uuid: &str, album: &str, key: &str) -> PublishedCopy {
    PublishedCopy {
        photo_uuid: uuid.into(),
        album: album.into(),
        image: image(key).uri,
        url: image(key).url,
    }
}

fn found(key: &str, bytes: &[u8]) -> FoundImage {
    FoundImage {
        image: image(key),
        md5: md5_bytes(bytes),
        processing: false,
        name: format!("{key}.jpg"),
    }
}

fn lose_replies(h: &Harness) {
    h.smug
        .on_upload(|_, _, _| Err(SmugError::Uncertain("reply lost".into())));
    h.smug
        .on_replace(|_, _, _| Err(SmugError::Uncertain("reply lost".into())));
}

fn begin_req(delivery: &str, folder: &Path, count: u32, options: Value) -> AppRequest {
    AppRequest::ExportBegin(ExportBegin {
        delivery: delivery.into(),
        destination: DESTINATION_ID.into(),
        folder: Some(folder.to_path_buf()),
        count,
        options: options.as_object().unwrap().clone(),
    })
}

fn file_req(delivery: &str, index: u32, path: &Path, photo_uuid: Option<&str>) -> AppRequest {
    let name = path.file_name().unwrap().to_str().unwrap().to_string();
    AppRequest::ExportFile(ExportFile {
        delivery: delivery.into(),
        destination: DESTINATION_ID.into(),
        index,
        path: path.to_path_buf(),
        name,
        width: Some(1000),
        height: Some(800),
        captured: None,
        photo_uuid: photo_uuid.map(str::to_string),
        catalog: None,
    })
}

fn end_req(delivery: &str, files: u32, cancelled: bool) -> AppRequest {
    AppRequest::ExportEnd(ExportEnd {
        delivery: delivery.into(),
        destination: DESTINATION_ID.into(),
        files,
        cancelled,
    })
}

fn find_control<'a>(controls: &'a [Control], id: &str) -> Option<&'a Control> {
    for c in controls {
        if c.id.as_deref() == Some(id) {
            return Some(c);
        }
        if let ControlKind::Section { controls, .. } = &c.kind
            && let Some(found) = find_control(controls, id)
        {
            return Some(found);
        }
    }
    None
}

fn has_section(controls: &[Control], title: &str) -> bool {
    controls.iter().any(|c| {
        matches!(
            &c.kind,
            ControlKind::Section { title: t, .. } if t == title
        )
    })
}

fn collect_texts(controls: &[Control], out: &mut Vec<String>) {
    for c in controls {
        if let Some(l) = &c.label {
            out.push(l.clone());
        }
        if let Some(h) = &c.help {
            out.push(h.clone());
        }
        match &c.kind {
            ControlKind::Section {
                title, controls, ..
            } => {
                out.push(title.clone());
                collect_texts(controls, out);
            }
            ControlKind::Label { text } | ControlKind::Help { text } => out.push(text.clone()),
            ControlKind::Button { title } => out.push(title.clone()),
            _ => {}
        }
    }
}

fn texts(controls: &[Control]) -> String {
    let mut out = Vec::new();
    collect_texts(controls, &mut out);
    out.join("\n")
}

fn collect_buttons(controls: &[Control], out: &mut Vec<(String, String)>) {
    for c in controls {
        match &c.kind {
            ControlKind::Section { controls, .. } => collect_buttons(controls, out),
            ControlKind::Button { title } => {
                if let Some(id) = &c.id {
                    out.push((id.clone(), title.clone()));
                }
            }
            _ => {}
        }
    }
}

fn answer_doubt(h: &Harness, prefix: &str, expected_title: &str) {
    let panel = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&panel).unwrap();
    let mut buttons = Vec::new();
    collect_buttons(&panel, &mut buttons);
    let (id, title) = buttons
        .iter()
        .find(|(id, _)| id.starts_with(prefix))
        .unwrap_or_else(|| panic!("no button starting with {prefix} in {buttons:?}"));
    assert_eq!(title, expected_title, "{buttons:?}");
    let before = count_panel_updates(&h.host.recorded());
    h.host.click(PANEL_ID, id).unwrap();
    h.host.wait_for(|r| count_panel_updates(r) > before);
}

fn latest_panel_update(recorded: &[Recorded]) -> Option<Vec<Control>> {
    recorded.iter().rev().find_map(|r| match r {
        Recorded::Event { name, params } if name == "panel-update" => {
            let update: PanelUpdate = serde_json::from_value(params.clone()).ok()?;
            (update.panel == PANEL_ID).then_some(update.controls)
        }
        _ => None,
    })
}

fn count_panel_updates(recorded: &[Recorded]) -> usize {
    recorded
        .iter()
        .filter(|r| matches!(r, Recorded::Event { name, .. } if name == "panel-update"))
        .count()
}
