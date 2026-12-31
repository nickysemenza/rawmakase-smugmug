mod cases;
mod collections;
mod decisions;
mod exported;
mod gaps;
mod guards;
mod holds;
mod identity;
mod model;
mod rechecks;
mod redesign;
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
    PanelUpdate, Sent,
};
use rawmakase_extension::{ErrorCode, RemoteError, ServeOptions};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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
}

const TOP: &str = "/api/v2/node/top";

impl FakeSmug {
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
    import_calls: Mutex<Vec<(PathBuf, PathBuf, Option<String>)>>,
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
        Arc::new(Self {
            log,
            store: ledger::Store::open(dir.path().join("published.sqlite")).unwrap(),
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
            import_calls: Mutex::default(),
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
        self.store.observe(catalog, revision, fingerprint, observed)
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
        self.store
            .resolve_link(catalog, revision, fingerprint, collection, new_name, hold)
    }

    fn unmark(&self, photo_uuid: &str) -> Result<(), LedgerError> {
        self.store.unmark(photo_uuid)
    }

    fn owner(&self) -> Result<Option<String>, LedgerError> {
        self.store.owner()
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

    fn with_settings(settings: Value) -> Self {
        let log = Arc::new(CallLog::default());
        let smug = FakeSmug::new(log.clone());
        let ledger = FakeLedger::new(log.clone());
        let sign_in = FakeSignIn::new(Some("nicky"));
        Self::from_parts(settings, log, smug, ledger, sign_in)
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
}

fn default_settings() -> Value {
    json!({
        "api-key": "test-api-key",
        "api-secret": "super-secret-value-xyz",
    })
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

#[test]
fn manifest_parses_and_matches_program() {
    let manifest = Manifest::parse(include_str!("../../../rawmakase-extension.toml")).unwrap();
    assert_eq!(manifest.extension.id, "dev.nickysemenza.smugmug");
    assert_eq!(manifest.extension.name, "SmugMug");
    assert_eq!(manifest.extension.api, 6);
    assert!(manifest.access.network);
    assert_eq!(manifest.access.files, Files::Any);

    let program = manifest.program.as_ref().unwrap();
    assert_eq!(program.path, "rawmakase-smugmug");
    assert_eq!(program.start, Start::OnDemand);

    assert_eq!(manifest.settings.len(), 2);
    assert_eq!(manifest.settings[0].id, "api-key");
    assert_eq!(manifest.settings[0].control, SettingControl::Text);
    assert_eq!(manifest.settings[1].id, "api-secret");
    assert_eq!(manifest.settings[1].control, SettingControl::Secret);

    assert_eq!(manifest.export_destinations.len(), 1);
    let dest = &manifest.export_destinations[0];
    assert_eq!(dest.id, DESTINATION_ID);
    assert_eq!(dest.options.len(), 4);
    assert_eq!(dest.options[0].id, "action");
    assert_eq!(
        dest.options[0].control,
        SettingControl::Segmented(vec![
            "Sync galleries".into(),
            "Update published".into(),
            "Add to gallery".into()
        ])
    );
    assert_eq!(dest.options[0].default, json!("Sync galleries"));
    assert_eq!(dest.options[1].id, "gallery");
    assert_eq!(dest.options[1].control, SettingControl::Text);
    assert_eq!(
        dest.options[1].visible_when.as_ref().unwrap().equals,
        json!("Add to gallery")
    );
    assert_eq!(dest.options[2].id, "create-gallery");
    assert_eq!(dest.options[2].control, SettingControl::Toggle);
    assert_eq!(dest.options[2].default, json!(false));
    assert_eq!(
        dest.options[2].visible_when.as_ref().unwrap().equals,
        json!("Add to gallery")
    );
    assert_eq!(dest.options[3].id, "delete-local");
    assert_eq!(dest.options[3].control, SettingControl::Toggle);
    assert_eq!(dest.options[3].default, json!(false));
    assert!(dest.options[3].visible_when.is_none());

    assert_eq!(manifest.panels.len(), 1);
    assert_eq!(manifest.panels[0].id, PANEL_ID);
    assert_eq!(manifest.panels[0].place, PanelPlace::Preferences);

    let log = Arc::new(CallLog::default());
    let smug = FakeSmug::new(log.clone());
    let ledger = FakeLedger::new(log);
    let sign_in = FakeSignIn::new(None);
    let ext = crate::extension(
        move |_, _| Ok(smug.clone() as Arc<dyn SmugMug>),
        move |_| Ok(ledger.clone() as Arc<dyn Ledger>),
        sign_in,
    );
    let host = MockHost::start_with_options(ext, ServeOptions { api: 6 }, |_, _| Ok(Value::Null));
    let mut got = host.hello().unwrap().implements;
    got.sort();
    let mut want = manifest.contributions();
    want.sort();
    assert_eq!(got, want);
    host.finish().unwrap();
}

// =========================================================================
// Point 1: Send lifecycle, streaming MD5, already up to date, abandon vs
// leave unsettled, and Claim::Changed
// =========================================================================

#[test]
fn point1_replace_order_md5_and_already_up_to_date() {
    // 1. Happy path: exact order held -> begin_replacement (with real file MD5) -> replace -> finish_replacement.
    let h = Harness::new();
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "uuid-1".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/IMG1".into(),
        url: Some("https://nicky.smugmug.com/A/i-IMG1".into()),
    });
    h.begin(1, json!({"action": "Update published"})).unwrap();
    h.file(0, "sunset.jpg", Some("uuid-1")).unwrap();
    let ended = h.end(1, false).unwrap();

    assert_eq!(ended.files[0].result, Sent::Sent);
    assert!(!h.data_dir.path().join("originals").exists());
    assert_eq!(
        *h.ledger.seen_md5s.lock().unwrap(),
        vec![md5_bytes(b"sunset.jpg")]
    );
    assert_eq!(
        h.log.snapshot(),
        vec![
            "smug.held:/api/v2/image/IMG1",
            "ledger.begin_replacement:/api/v2/image/IMG1",
            "smug.replace:/api/v2/image/IMG1",
            "ledger.finish_replacement:2",
        ]
    );
    h.host.finish().unwrap();

    // 2. When SmugMug holds the same file: send nothing, report Sent ("already up to date").
    let h2 = Harness::new();
    h2.ledger.add_copy(PublishedCopy {
        photo_uuid: "uuid-same".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/SAME".into(),
        url: None,
    });
    let same_md5 = md5_bytes(b"same.jpg");
    h2.smug.on_held(move |_, _| {
        Ok(Held {
            md5: same_md5.clone(),
            processing: false,
        })
    });
    h2.begin(1, json!({"action": "Update published"})).unwrap();
    h2.file(0, "same.jpg", Some("uuid-same")).unwrap();
    let ended = h2.end(1, false).unwrap();

    assert_eq!(h2.smug.replace_calls.load(Ordering::SeqCst), 0);
    assert_eq!(ended.files.len(), 1);
    assert_eq!(ended.files[0].result, Sent::Sent);
    assert_eq!(
        ended.files[0].message.as_deref(),
        Some("already up to date")
    );
    assert_eq!(h2.log.snapshot(), vec!["smug.held:/api/v2/image/SAME"]);
    h2.host.finish().unwrap();
}

#[test]
fn point1_abandon_on_definite_failure_leave_unsettled_on_uncertain_panic_or_finish_fail_and_claim_changed()
 {
    // Definite errors after claim -> abandon!
    for err in [
        SmugError::Refused("bad".into()),
        SmugError::NotFound("gone".into()),
        SmugError::Auth("expired".into()),
        SmugError::Unreachable("offline".into()),
        SmugError::Cancelled,
    ] {
        let h = Harness::new();
        h.smug.set_albums(vec![Album {
            uri: "/api/v2/album/A".into(),
            name: "Trip".into(),
            url: "https://nicky.smugmug.com/Trip".into(),
        }]);
        let err_clone = err.clone();
        h.smug.on_upload(move |_, _, _| Err(err_clone.clone()));
        h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
            .unwrap();
        h.file(0, "a.jpg", Some("u1")).unwrap();
        h.end(1, false).unwrap();
        assert!(
            h.ledger.unsettled_list().is_empty(),
            "expected abandon for {err:?}"
        );
        assert_eq!(
            *h.ledger.abandoned_ids.lock().unwrap(),
            vec![1],
            "expected abandon(1) for {err:?}"
        );
        h.host.finish().unwrap();
    }

    // Uncertain -> leave unsettled (no abandon)!
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    h.smug
        .on_upload(|_, _, _| Err(SmugError::Uncertain("lost reply".into())));
    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "u.jpg", Some("u1")).unwrap();
    let ended = h.end(1, false).unwrap();
    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    assert!(h.ledger.abandoned_ids.lock().unwrap().is_empty());
    assert!(
        ended.files[0]
            .message
            .as_deref()
            .unwrap()
            .starts_with("unconfirmed, see Preferences")
    );
    h.host.finish().unwrap();

    // Panic after claim -> leave unsettled!
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    h.smug.on_upload(|_, _, _| panic!("boom during upload"));
    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "p.jpg", Some("u1")).unwrap();
    let ended = h.end(1, false).unwrap();
    assert_eq!(ended.files[0].result, Sent::Failed);
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    assert!(h.ledger.abandoned_ids.lock().unwrap().is_empty());
    h.host.finish().unwrap();

    // Failed finish_upload -> leave unsettled and report loudly with image URL!
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    h.smug.on_upload(|_, _, _| {
        Ok(RemoteImage {
            uri: "/api/v2/image/ORPHAN".into(),
            url: Some("https://nicky.smugmug.com/Trip/i-ORPHAN".into()),
        })
    });
    *h.ledger.finish_upload_err.lock().unwrap() = Some("sqlite readonly".into());
    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "f.jpg", Some("u1")).unwrap();
    let ended = h.end(1, false).unwrap();
    assert_eq!(ended.files[0].result, Sent::Failed);
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    assert!(h.ledger.abandoned_ids.lock().unwrap().is_empty());
    let msg = ended.files[0].message.as_deref().unwrap();
    assert!(
        msg.contains("https://nicky.smugmug.com/Trip/i-ORPHAN"),
        "{msg}"
    );
    h.host.finish().unwrap();

    // Claim::Changed -> fail with "the record changed, export again" and send nothing!
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    h.ledger.force_claim_changed.store(true, Ordering::SeqCst);
    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "c.jpg", Some("u1")).unwrap();
    let ended = h.end(1, false).unwrap();
    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 0);
    assert_eq!(ended.files[0].result, Sent::Failed);
    assert_eq!(
        ended.files[0].message.as_deref(),
        Some("the record changed, export again")
    );
    h.host.finish().unwrap();
}

// =========================================================================
// Point 3: "Add to gallery" without a photo_uuid is refused
// =========================================================================

#[test]
fn point3_add_to_gallery_refuses_file_without_photo_uuid() {
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "external.jpg", None).unwrap();
    let ended = h.end(1, false).unwrap();

    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 0);
    assert_eq!(ended.files.len(), 1);
    assert_eq!(ended.files[0].result, Sent::Failed);
    assert!(
        ended.files[0]
            .message
            .as_deref()
            .is_some_and(|m| !m.is_empty())
    );
    h.host.finish().unwrap();
}

// =========================================================================
// Point 4: export.begin passes cx.cancel_flag() to albums() and create_gallery()
// and checks it between them; cancelled begin never creates a gallery
// =========================================================================

#[test]
fn point4_cancelled_export_begin_passes_cancel_flag_and_never_creates_gallery() {
    let h = Harness::new();
    let entered = Arc::new((Mutex::new(false), Condvar::new()));
    let entered_c = entered.clone();
    let saw_stop_in_albums = Arc::new(AtomicBool::new(false));
    let saw_stop_c = saw_stop_in_albums.clone();

    h.smug.on_albums(move |stop| {
        {
            let (lock, cv) = &*entered_c;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if stop.load(Ordering::SeqCst) {
            saw_stop_c.store(true, Ordering::SeqCst);
        }
        // Even if albums() returns Ok(vec![]) after stop is set, begin MUST check stop
        // before calling create_gallery!
        Ok(vec![])
    });

    let id = h.host.send_request(begin_req(
        "1",
        h.export_dir.path(),
        1,
        json!({"action": "Add to gallery", "gallery": "BrandNew", "create-gallery": true}),
    ));
    {
        let (lock, cv) = &*entered;
        let mut ready = lock.lock().unwrap();
        while !*ready {
            ready = cv.wait_timeout(ready, Duration::from_secs(5)).unwrap().0;
        }
    }
    h.host.cancel(id);
    let err = h.host.wait(id).unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);
    assert!(
        saw_stop_in_albums.load(Ordering::SeqCst),
        "albums() must receive cx.cancel_flag()"
    );
    assert_eq!(
        h.smug.create_calls.load(Ordering::SeqCst),
        0,
        "cancelled begin must never create a gallery"
    );
    h.host.finish().unwrap();

    // Also verify create_gallery() receives cx.cancel_flag().
    let h2 = Harness::new();
    let entered2 = Arc::new((Mutex::new(false), Condvar::new()));
    let entered2_c = entered2.clone();
    let saw_stop_in_create = Arc::new(AtomicBool::new(false));
    let saw_stop2_c = saw_stop_in_create.clone();
    h2.smug.on_create_album(move |_, stop| {
        {
            let (lock, cv) = &*entered2_c;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if stop.load(Ordering::SeqCst) {
            saw_stop2_c.store(true, Ordering::SeqCst);
            Err(SmugError::Cancelled)
        } else {
            Ok(Album {
                uri: "/api/v2/album/X".into(),
                name: "X".into(),
                url: "https://nicky.smugmug.com/X".into(),
            })
        }
    });
    let id = h2.host.send_request(begin_req(
        "1",
        h2.export_dir.path(),
        1,
        json!({"action": "Add to gallery", "gallery": "BrandNew", "create-gallery": true}),
    ));
    {
        let (lock, cv) = &*entered2;
        let mut ready = lock.lock().unwrap();
        while !*ready {
            ready = cv.wait_timeout(ready, Duration::from_secs(5)).unwrap().0;
        }
    }
    h2.host.cancel(id);
    let err = h2.host.wait(id).unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);
    assert!(saw_stop_in_create.load(Ordering::SeqCst));
    h2.host.finish().unwrap();
}

// =========================================================================
// Point 5: Reporting (unconfirmed/not-recorded wins over ordinary error
// with counts; 11,500 unconfirmed keep short warning; overflow fails loudly)
// =========================================================================

#[test]
fn point5_multi_gallery_unconfirmed_wins_over_ordinary_error_with_counts() {
    let h = Harness::new();
    for (alb, img) in [("A", "IMGA"), ("B", "IMGB"), ("C", "IMGC")] {
        h.ledger.add_copy(PublishedCopy {
            photo_uuid: "uuid-multi".into(),
            album: format!("/api/v2/album/{alb}"),
            image: format!("/api/v2/image/{img}"),
            url: None,
        });
    }
    // Gallery A fails with ordinary error FIRST, Gallery B succeeds, Gallery C is Uncertain.
    // The unconfirmed outcome on C MUST win over A's ordinary error in the message, with counts!
    h.smug.on_replace(|image, _, _| match image {
        "/api/v2/image/IMGA" => Err(SmugError::Refused("ordinary refusal".into())),
        "/api/v2/image/IMGC" => Err(SmugError::Uncertain("dropped reply".into())),
        _ => Ok(RemoteImage {
            uri: image.to_string(),
            url: None,
        }),
    });

    h.begin(1, json!({"action": "Update published"})).unwrap();
    h.file(0, "multi.jpg", Some("uuid-multi")).unwrap();
    let ended = h.end(1, false).unwrap();

    assert_eq!(ended.files[0].result, Sent::Failed);
    let msg = ended.files[0].message.as_deref().unwrap();
    assert!(msg.contains("1 of 3"), "expected updated count: {msg}");
    assert!(
        msg.starts_with("unconfirmed") && msg.contains("dropped reply"),
        "unconfirmed must win over ordinary refusal: {msg}"
    );
    assert!(
        !msg.contains("ordinary refusal"),
        "unconfirmed should headline the message instead of ordinary refusal: {msg}"
    );
    h.host.finish().unwrap();

    // "Sent but not recorded" (failed finish_replacement) also wins over an ordinary error.
    let h2 = Harness::new();
    for (alb, img) in [("A", "IMGA"), ("B", "IMGB")] {
        h2.ledger.add_copy(PublishedCopy {
            photo_uuid: "uuid-multi2".into(),
            album: format!("/api/v2/album/{alb}"),
            image: format!("/api/v2/image/{img}"),
            url: Some(format!("https://nicky.smugmug.com/{alb}/i-{img}")),
        });
    }
    h2.smug.on_replace(|image, _, _| match image {
        "/api/v2/image/IMGA" => Err(SmugError::Refused("ordinary refusal".into())),
        _ => Ok(RemoteImage {
            uri: image.to_string(),
            url: Some("https://nicky.smugmug.com/B/i-IMGB".into()),
        }),
    });
    *h2.ledger.finish_repl_err.lock().unwrap() = Some("sqlite busy".into());

    h2.begin(1, json!({"action": "Update published"})).unwrap();
    h2.file(0, "multi2.jpg", Some("uuid-multi2")).unwrap();
    let ended = h2.end(1, false).unwrap();

    assert_eq!(ended.files[0].result, Sent::Failed);
    let msg = ended.files[0].message.as_deref().unwrap();
    assert!(msg.contains("0 of 2"), "{msg}");
    assert!(msg.starts_with("unconfirmed"), "{msg}");
    assert!(msg.contains("not recorded"), "{msg}");
    assert!(!msg.contains("ordinary refusal"), "{msg}");
    h2.host.finish().unwrap();
}

#[test]
fn point5_large_export_keeps_short_warning_for_11500_unconfirmed_and_fails_loudly_when_too_large() {
    let mut all = BTreeMap::new();
    for i in 0..11_500u32 {
        all.insert(
            i,
            FileOutcome::unconfirmed("connection reset after sending the full body"),
        );
    }
    // Add 500 ordinary failures that may lose their messages so unconfirmed ones keep theirs.
    for i in 11_500..12_000u32 {
        all.insert(i, FileOutcome::failed("ordinary error message"));
    }
    let packed = pack_results(&all, MAX_LINE - 4096, &Redactor::default())
        .expect("11,500 unconfirmed files must fit with short warnings");
    assert_eq!(packed.len(), 12_000);
    for file in &packed[..11_500] {
        let msg = file
            .message
            .as_deref()
            .expect("every unconfirmed file must keep at least a short warning");
        assert!(
            msg.starts_with("unconfirmed, see Preferences"),
            "file {} lost warning: {msg}",
            file.index
        );
    }
    let answer = ExportEnded {
        files: packed,
        ..Default::default()
    };
    answer.validate().unwrap();
    assert!(serde_json::to_string(&answer).unwrap().len() < MAX_LINE - 48);

    // If even the short warning for every unconfirmed file cannot fit, fail loudly (return None).
    let mut too_many = BTreeMap::new();
    for i in 0..18_000u32 {
        too_many.insert(i, FileOutcome::unconfirmed("timeout"));
    }
    assert!(
        pack_results(&too_many, MAX_LINE - 4096, &Redactor::default()).is_none(),
        "must refuse to drop an unconfirmed warning"
    );
}

// =========================================================================
// Point 6: Sign-in race safety (split wait from keep under generation lock)
// =========================================================================

#[test]
fn point6_stale_sign_in_never_saves_after_cancel_sign_out_or_newer_sign_in() {
    let log = Arc::new(CallLog::default());
    let smug = FakeSmug::new(log.clone());
    let ledger = FakeLedger::new(log.clone());
    let sign_in = FakeSignIn::new(None);

    let saved = Arc::new(Mutex::new(Vec::<String>::new()));
    let attempt = Arc::new(AtomicUsize::new(0));
    let gate1 = Arc::new((Mutex::new(false), Condvar::new()));
    let started1 = Arc::new((Mutex::new(false), Condvar::new()));

    let saved_c = saved.clone();
    let attempt_c = attempt.clone();
    let gate1_c = gate1.clone();
    let started1_c = started1.clone();
    sign_in.on_start(move |_, _| {
        let n = attempt_c.fetch_add(1, Ordering::SeqCst) + 1;
        let saved_inner = saved_c.clone();
        if n == 1 {
            let g = gate1_c.clone();
            let s = started1_c.clone();
            Ok(PendingSignIn::new(
                "https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=old",
                move |_stop| {
                    // Signal we're inside wait, then ignore stop and return Ok(CompletedSignIn)
                    // simulating the race where wait() already finished right as Cancel/Sign-out ran!
                    {
                        let (l, cv) = &*s;
                        *l.lock().unwrap() = true;
                        cv.notify_all();
                    }
                    let (l, cv) = &*g;
                    let mut go = l.lock().unwrap();
                    while !*go {
                        go = cv.wait_timeout(go, Duration::from_secs(5)).unwrap().0;
                    }
                    Ok(CompletedSignIn::new("old-user", move || {
                        saved_inner.lock().unwrap().push("old-user".into());
                        Ok(())
                    }))
                },
            ))
        } else {
            Ok(PendingSignIn::new(
                "https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=new",
                move |_stop| {
                    Ok(CompletedSignIn::new("new-user", move || {
                        saved_inner.lock().unwrap().push("new-user".into());
                        Ok(())
                    }))
                },
            ))
        }
    });

    let h = Harness::from_parts(default_settings(), log, smug, ledger, sign_in);
    h.host.open_panel(PANEL_ID).unwrap();
    h.host.click(PANEL_ID, "sign-in").unwrap();

    // Wait until sign-in #1 is blocked in wait().
    {
        let (l, cv) = &*started1;
        let mut r = l.lock().unwrap();
        while !*r {
            r = cv.wait_timeout(r, Duration::from_secs(5)).unwrap().0;
        }
    }
    // Cancel #1 and start #2.
    h.host.click(PANEL_ID, "cancel-sign-in").unwrap();
    h.host.click(PANEL_ID, "sign-in").unwrap();
    h.host.wait_for(|r| count_panel_updates(r) >= 1);

    // Now release #1 so its wait() returns Ok(CompletedSignIn) AFTER #2 succeeded!
    {
        let (l, cv) = &*gate1;
        *l.lock().unwrap() = true;
        cv.notify_all();
    }
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        *saved.lock().unwrap(),
        vec!["new-user"],
        "cancelled/superseded sign-in must NEVER invoke keep()"
    );
    assert_eq!(
        *h.opened_urls.lock().unwrap(),
        vec![
            "https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=old",
            "https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=new",
        ]
    );
    h.host.finish().unwrap();

    // Sign-out also prevents an in-flight sign-in from saving, and a failed keep()
    // reports an error without marking the user signed in.
    let log2 = Arc::new(CallLog::default());
    let smug2 = FakeSmug::new(log2.clone());
    let ledger2 = FakeLedger::new(log2.clone());
    let sign_in2 = FakeSignIn::new(None);
    let saved2 = Arc::new(AtomicBool::new(false));
    let gate2 = Arc::new((Mutex::new(false), Condvar::new()));
    let started2 = Arc::new((Mutex::new(false), Condvar::new()));
    let saved2_c = saved2.clone();
    let gate2_c = gate2.clone();
    let started2_c = started2.clone();
    sign_in2.on_start(move |_, _| {
        let s_flag = saved2_c.clone();
        let g = gate2_c.clone();
        let st = started2_c.clone();
        Ok(PendingSignIn::new(
            "https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=race",
            move |_stop| {
                {
                    let (l, cv) = &*st;
                    *l.lock().unwrap() = true;
                    cv.notify_all();
                }
                let (l, cv) = &*g;
                let mut go = l.lock().unwrap();
                while !*go {
                    go = cv.wait_timeout(go, Duration::from_secs(5)).unwrap().0;
                }
                Ok(CompletedSignIn::new("racer", move || {
                    s_flag.store(true, Ordering::SeqCst);
                    Ok(())
                }))
            },
        ))
    });
    let h2 = Harness::from_parts(default_settings(), log2, smug2, ledger2, sign_in2);
    h2.host.open_panel(PANEL_ID).unwrap();
    h2.host.click(PANEL_ID, "sign-in").unwrap();
    {
        let (l, cv) = &*started2;
        let mut r = l.lock().unwrap();
        while !*r {
            r = cv.wait_timeout(r, Duration::from_secs(5)).unwrap().0;
        }
    }
    h2.host.click(PANEL_ID, "sign-out").unwrap();
    {
        let (l, cv) = &*gate2;
        *l.lock().unwrap() = true;
        cv.notify_all();
    }
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        !saved2.load(Ordering::SeqCst),
        "sign-out must prevent an in-flight sign-in from calling keep()"
    );
    assert_eq!(h2.sign_in.sign_out_calls.load(Ordering::SeqCst), 1);
    h2.host.finish().unwrap();
}

// =========================================================================
// Point 7: Panel import (plan, missing, plan-changed) + "Unconfirmed sends"
// =========================================================================

#[test]
fn point7_panel_import_plan_missing_plan_changed_and_unconfirmed_sends() {
    let h = Harness::new();
    // Seed one unsettled send so "Unconfirmed sends" section appears!
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "u1".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/I1".into(),
        url: None,
    });
    let id = h
        .ledger
        .pending_replacement("u1", "/api/v2/image/I1", b"old", "newmd5")
        .id;
    h.smug.on_held(|_, _| {
        Ok(Held {
            md5: "newmd5".into(),
            processing: false,
        })
    });

    let plan_changed = Arc::new(AtomicBool::new(true));
    let plan_changed_c = plan_changed.clone();
    h.ledger.on_import(move |_lr, _rm, approved| {
        if let Some(plan) = approved {
            assert_eq!(plan, "plan-hash-abc");
            if plan_changed_c.load(Ordering::SeqCst) {
                return Err("import plan changed since preview (expected plan-hash-abc, got other); run preview again before applying".into());
            }
        }
        Ok(MatchReport {
            published: 12,
            matched: 10,
            photos: 8,
            galleries: 2,
            other_services: 1,
            already_known: 2,
            missing: 3,
            problems: vec!["IMG_0099.CR3: not found".into()],
            plan: "plan-hash-abc".into(),
        })
    });

    // Open panel: "Unconfirmed sends" section must be visible!
    let controls = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&controls).unwrap();
    assert!(
        has_section(&controls, "Unconfirmed sends"),
        "Unconfirmed sends section must appear when unsettled sends exist"
    );

    // Choose catalogs and run Check: report shows matched, missing, problems;
    // Import MUST stay disabled while unconfirmed sends exist, showing that as the reason!
    h.host
        .change(PANEL_ID, "lightroom-catalog", json!("/tmp/one.lrcat"))
        .unwrap();
    h.host
        .change(PANEL_ID, "rawmakase-catalog", json!("/tmp/one.rawmakase"))
        .unwrap();
    h.host.click(PANEL_ID, "check").unwrap();
    let rec = h.host.wait_for(|r| count_panel_updates(r) >= 1);
    let updated = latest_panel_update(&rec).unwrap();
    validate_controls(&updated).unwrap();
    assert!(
        find_control(&updated, "import").unwrap().disabled,
        "Import must be blocked by unconfirmed sends"
    );
    let mut texts = Vec::new();
    collect_texts(&updated, &mut texts);
    assert!(texts.iter().any(|t| t.contains("10")), "matched: {texts:?}");
    assert!(
        texts
            .iter()
            .any(|t| t.contains("3") && t.to_ascii_lowercase().contains("missing")),
        "missing count must be shown: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("IMG_0099.CR3")),
        "problems must be shown: {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.to_ascii_lowercase().contains("unconfirmed")),
        "must show unconfirmed sends as reason Import is blocked: {texts:?}"
    );

    // The person looks, then says it is there: the section goes, Import unlocks.
    h.host.click(PANEL_ID, &format!("look-send-{id}")).unwrap();
    h.host.wait_for(|r| count_panel_updates(r) >= 2);
    h.host
        .click(PANEL_ID, &format!("replaced-send-{id}"))
        .unwrap();
    let rec = h.host.wait_for(|r| count_panel_updates(r) >= 3);
    let updated = latest_panel_update(&rec).unwrap();
    validate_controls(&updated).unwrap();
    assert!(
        !has_section(&updated, "Unconfirmed sends"),
        "Unconfirmed sends section must hide when none remain"
    );
    assert!(
        !find_control(&updated, "import").unwrap().disabled,
        "Import should unlock once unconfirmed sends are settled"
    );

    // Click Import when plan changed -> says so and disables Import (requires a new Check!).
    h.host.click(PANEL_ID, "import").unwrap();
    let rec = h.host.wait_for(|r| count_panel_updates(r) >= 4);
    let updated = latest_panel_update(&rec).unwrap();
    validate_controls(&updated).unwrap();
    assert!(
        find_control(&updated, "import").unwrap().disabled,
        "plan change must require a new Check"
    );
    let mut texts = Vec::new();
    collect_texts(&updated, &mut texts);
    assert!(
        texts
            .iter()
            .any(|t| t.to_ascii_lowercase().contains("changed") && t.contains("Check")),
        "must explain plan changed and require a new Check: {texts:?}"
    );

    // Re-check and Import cleanly -> passes exact plan string!
    plan_changed.store(false, Ordering::SeqCst);
    h.host.click(PANEL_ID, "check").unwrap();
    h.host.wait_for(|r| count_panel_updates(r) >= 5);
    h.host.click(PANEL_ID, "import").unwrap();
    let rec = h.host.wait_for(|r| count_panel_updates(r) >= 6);
    let updated = latest_panel_update(&rec).unwrap();
    validate_controls(&updated).unwrap();
    let calls = h.ledger.import_calls.lock().unwrap();
    assert_eq!(calls.last().unwrap().2.as_deref(), Some("plan-hash-abc"));
    h.host.finish().unwrap();
}

// =========================================================================
// Point 8: Never leak API secret, access token, or token secret
// =========================================================================

#[test]
fn point8_redacts_api_secret_access_token_and_token_secret_everywhere() {
    let h = Harness::with_settings(json!({
        "api-key": "pub-key",
        "api-secret": "API_SECRET_777",
    }));
    // Write a realistic account.json in data_dir containing access token and token secret.
    std::fs::write(
        h.data_dir.path().join("account.json"),
        r#"{"name":"nicky","token":"ACCESS_TOK_999","secret":"TOK_SECRET_888"}"#,
    )
    .unwrap();

    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    h.smug.on_upload(|_, _, _| {
        Err(SmugError::Refused(
            "leak API_SECRET_777 and ACCESS_TOK_999 and TOK_SECRET_888".into(),
        ))
    });

    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "a.jpg", Some("u1")).unwrap();
    let ended = h.end(1, false).unwrap();
    let msg = ended.files[0].message.as_deref().unwrap();
    for secret in ["API_SECRET_777", "ACCESS_TOK_999", "TOK_SECRET_888"] {
        assert!(!msg.contains(secret), "leaked {secret} in delivery: {msg}");
    }

    // Panel sign-out error also redacts all three, and so does the account name,
    // even once the file they were read from is gone.
    *h.sign_in.signed_in.lock().unwrap() = Some("me API_SECRET_777".into());
    h.host.open_panel(PANEL_ID).unwrap();
    std::fs::remove_file(h.data_dir.path().join("account.json")).unwrap();
    *h.sign_in.sign_out_err.lock().unwrap() = Some(SmugError::Auth(
        "err API_SECRET_777 ACCESS_TOK_999 TOK_SECRET_888".into(),
    ));
    let controls = h.host.click(PANEL_ID, "sign-out").unwrap();
    let mut texts = Vec::new();
    collect_texts(&controls, &mut texts);
    let joined = texts.join("\n");
    for secret in ["API_SECRET_777", "ACCESS_TOK_999", "TOK_SECRET_888"] {
        assert!(
            !joined.contains(secret),
            "leaked {secret} in panel: {joined}"
        );
    }
    h.host.finish().unwrap();
}

// =========================================================================
// Existing core behavior tests (format, dedup, concurrency, stop, cancel,
// gallery lookup, failed backup)
// =========================================================================

#[test]
fn a_replacement_that_cant_be_written_down_isnt_sent() {
    let h2 = Harness::new();
    h2.ledger.add_copy(PublishedCopy {
        photo_uuid: "uuid-2".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/IMG2".into(),
        url: None,
    });
    *h2.ledger.begin_repl_err.lock().unwrap() = Some("disk full".into());

    h2.begin(1, json!({"action": "Update published"})).unwrap();
    h2.file(0, "b.jpg", Some("uuid-2")).unwrap();
    let ended = h2.end(1, false).unwrap();

    assert_eq!(ended.files[0].result, Sent::Failed);
    assert_eq!(h2.smug.replace_calls.load(Ordering::SeqCst), 0);
    h2.host.finish().unwrap();
}

#[test]
fn update_published_skips_unpublished_and_missing_photo_uuid() {
    let h = Harness::new();
    h.begin(2, json!({"action": "Update published"})).unwrap();
    h.file(0, "new.jpg", Some("uuid-unknown")).unwrap();
    h.file(1, "external.jpg", None).unwrap();
    let ended = h.end(2, false).unwrap();

    assert_eq!(ended.files.len(), 2);
    assert_eq!(ended.files[0].result, Sent::Skipped);
    assert_eq!(ended.files[0].message.as_deref(), Some("not published yet"));
    assert_eq!(ended.files[1].result, Sent::Skipped);
    assert_eq!(ended.message, None);
    h.host.finish().unwrap();
}

#[test]
fn add_to_gallery_lookup_ambiguity_and_creation() {
    let h = Harness::new();
    h.smug.set_albums(vec![
        Album {
            uri: "/api/v2/album/A1".into(),
            name: "Japan".into(),
            url: "https://nicky.smugmug.com/2024/Japan".into(),
        },
        Album {
            uri: "/api/v2/album/A2".into(),
            name: "Japan".into(),
            url: "https://nicky.smugmug.com/2025/Japan".into(),
        },
    ]);

    let err = h
        .begin(
            1,
            json!({"action": "Add to gallery", "gallery": "Japan", "create-gallery": true}),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidRequest);
    assert!(err.message.contains("2024/Japan"));
    assert!(err.message.contains("2025/Japan"));

    h.begin(
        1,
        json!({"action": "Add to gallery", "gallery": "http://nicky.smugmug.com/2025/Japan/"}),
    )
    .unwrap();
    h.file(0, "kyoto.jpg", Some("u1")).unwrap();
    let ended = h.end(1, false).unwrap();
    assert_eq!(
        ended.location.as_deref(),
        Some("https://nicky.smugmug.com/2025/Japan")
    );
    assert_eq!(
        h.ledger.copies_of("u1").unwrap()[0].album,
        "/api/v2/album/A2"
    );
    h.host.finish().unwrap();
}

#[test]
fn format_filter_and_duplicate_photo_uuid() {
    for good in ["a.jpg", "b.JPEG", "c.png", "d.HEIC", "e.gif"] {
        assert!(check_format(good).is_ok(), "{good}");
    }
    for bad in ["a.tif", "b.TIFF", "c.webp", "d.dng", "noext"] {
        assert!(check_format(bad).is_err(), "{bad}");
    }

    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Mix".into(),
        url: "https://nicky.smugmug.com/Mix".into(),
    }]);
    h.begin(3, json!({"action": "Add to gallery", "gallery": "Mix"}))
        .unwrap();
    h.file(0, "ok.jpg", Some("same")).unwrap();
    h.file(1, "dup.jpg", Some("same")).unwrap();
    h.file(2, "bad.tif", Some("u2")).unwrap();
    let ended = h.end(3, false).unwrap();

    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 1);
    let by_idx: BTreeMap<u32, Sent> = ended.files.iter().map(|f| (f.index, f.result)).collect();
    assert_eq!(by_idx[&0], Sent::Sent);
    assert_eq!(by_idx[&1], Sent::Skipped);
    assert_eq!(by_idx[&2], Sent::Failed);
    h.host.finish().unwrap();
}

#[test]
fn background_uploads_cap_at_three_and_same_photo_never_overlaps() {
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Fast".into(),
        url: "https://nicky.smugmug.com/Fast".into(),
    }]);
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let gate_clone = gate.clone();
    let started = Arc::new(AtomicUsize::new(0));
    let started_clone = started.clone();
    h.smug.on_upload(move |_, path, _| {
        started_clone.fetch_add(1, Ordering::SeqCst);
        let (lock, cv) = &*gate_clone;
        let mut open = lock.lock().unwrap();
        while !*open {
            open = cv.wait_timeout(open, Duration::from_secs(5)).unwrap().0;
        }
        Ok(RemoteImage {
            uri: format!(
                "/api/v2/image/X{}",
                path.file_stem().unwrap().to_string_lossy()
            ),
            url: None,
        })
    });

    h.begin(6, json!({"action": "Add to gallery", "gallery": "Fast"}))
        .unwrap();
    let t0 = Instant::now();
    for i in 0..6 {
        h.file(i, &format!("{i}.jpg"), Some(&format!("u{i}")))
            .unwrap();
    }
    assert!(t0.elapsed() < Duration::from_secs(2));
    let deadline = Instant::now() + Duration::from_secs(5);
    while started.load(Ordering::SeqCst) < 3 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(h.smug.peak_total.load(Ordering::SeqCst), 3);
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    h.end(6, false).unwrap();
    h.host.finish().unwrap();

    // Two deliveries never work on the same photo at once.
    let h2 = Harness::new();
    h2.ledger.add_copy(PublishedCopy {
        photo_uuid: "u1".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/SHARED".into(),
        url: None,
    });
    h2.smug.on_replace(|image, _, _| {
        std::thread::sleep(Duration::from_millis(30));
        Ok(RemoteImage {
            uri: image.to_string(),
            url: None,
        })
    });
    for delivery in ["1", "2", "3"] {
        let options = json!({"action": "Update published"});
        let path = h2.write_export(&format!("{delivery}.jpg"));
        h2.host
            .request(begin_req(delivery, h2.export_dir.path(), 1, options))
            .unwrap();
        h2.host
            .request(file_req(delivery, 0, &path, Some("u1")))
            .unwrap();
    }
    let mut sent = 0;
    for delivery in ["1", "2", "3"] {
        let ended = h2.host.request(end_req(delivery, 1, false)).unwrap();
        let ended: ExportEnded = serde_json::from_value(ended).unwrap();
        // Whichever goes first, an older file never follows a newer one.
        let file = &ended.files[0];
        match file.result {
            Sent::Sent => sent += 1,
            _ => assert!(file.message.as_ref().unwrap().contains("later export")),
        }
        assert!(delivery != "3" || file.result == Sent::Sent, "{file:?}");
    }
    assert_eq!(h2.smug.replace_calls.load(Ordering::SeqCst), sent);
    assert_eq!(h2.smug.peak_for_image("/api/v2/image/SHARED"), 1);
    h2.host.finish().unwrap();
}

#[test]
fn cancelled_export_and_stop_work() {
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    let saw_stop = Arc::new(AtomicBool::new(false));
    let saw_stop_c = saw_stop.clone();
    let entered = Arc::new(AtomicUsize::new(0));
    let entered_c = entered.clone();
    h.smug.on_upload(move |_, _, stop| {
        entered_c.fetch_add(1, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(5);
        while !stop.load(Ordering::Relaxed) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        if stop.load(Ordering::Relaxed) {
            saw_stop_c.store(true, Ordering::SeqCst);
            Err(SmugError::Cancelled)
        } else {
            Ok(RemoteImage {
                uri: "/api/v2/image/LATE".into(),
                url: None,
            })
        }
    });

    h.begin(5, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    for i in 0..5 {
        h.file(i, &format!("{i}.jpg"), Some(&format!("u{i}")))
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while entered.load(Ordering::SeqCst) < 3 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let end_id = h.host.send_request(end_req("1", 5, false));
    h.host
        .wait_for(|r| r.iter().any(|e| matches!(e, Recorded::Progress { .. })));
    h.host.cancel(end_id);
    let stopped = h.host.wait(end_id).unwrap_err();
    assert_eq!(stopped.code, ErrorCode::Cancelled);
    // Three files were still on their way.
    assert!(stopped.message.starts_with("unconfirmed"), "{stopped:?}");
    h.host.event(AppEvent::ExportStopped(ExportStopped {
        delivery: "1".into(),
        destination: DESTINATION_ID.into(),
    }));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !saw_stop.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    h.host.finish().unwrap();
}

// =========================================================================
// Round 2 review fixes
// =========================================================================

#[test]
fn r2_point1_other_process_and_sends_in_flight_hold_up_the_panel() {
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);

    // Simulate another extension process holding the exclusive OS lock in data_dir.
    let lock_path = h.data_dir.path().join("smugmug.lock");
    let other_proc = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    other_proc.try_lock().unwrap();

    // Delivery file must fail with a clear message without calling SmugMug!
    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "locked.jpg", Some("u-locked")).unwrap();
    let ended = h.end(1, false).unwrap();
    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 0);
    assert_eq!(ended.files[0].result, Sent::Failed);
    let msg = ended.files[0]
        .message
        .as_deref()
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        msg.contains("another") || msg.contains("in use") || msg.contains("lock"),
        "expected clear lock-held message: {msg}"
    );

    // A look in the panel must also fail clearly while another process holds the lock!
    let id = h
        .ledger
        .pending_upload("u-50", "/api/v2/album/A", "x.jpg", &md5_bytes(b"x"))
        .id;
    h.host.open_panel(PANEL_ID).unwrap();
    h.host.click(PANEL_ID, &format!("look-send-{id}")).unwrap();
    let rec = h.host.wait_for(|r| count_panel_updates(r) >= 1);
    let updated = latest_panel_update(&rec).unwrap();
    let mut texts = Vec::new();
    collect_texts(&updated, &mut texts);
    let joined = texts.join("\n").to_ascii_lowercase();
    assert!(
        joined.contains("another") || joined.contains("in use") || joined.contains("lock"),
        "a look must report lock held: {joined}"
    );
    assert!(find_control(&updated, &format!("abandon-send-{id}")).is_none());
    // And must NOT have called smug.find while another process held the lock.
    assert!(h.log.snapshot().iter().all(|e| !e.starts_with("smug.find")));

    // Panel Check (catalog import path) must also fail clearly while another process holds the lock!
    h.host
        .change(PANEL_ID, "lightroom-catalog", json!("/tmp/a.lrcat"))
        .unwrap();
    h.host
        .change(PANEL_ID, "rawmakase-catalog", json!("/tmp/a.rawmakase"))
        .unwrap();
    h.host.click(PANEL_ID, "check").unwrap();
    let rec = h.host.wait_for(|r| count_panel_updates(r) >= 2);
    let updated = latest_panel_update(&rec).unwrap();
    let mut texts = Vec::new();
    collect_texts(&updated, &mut texts);
    let joined = texts.join("\n").to_ascii_lowercase();
    assert!(
        joined.contains("another") || joined.contains("in use") || joined.contains("lock"),
        "panel Check must report lock held: {joined}"
    );

    other_proc.unlock().unwrap();
    drop(other_proc);
    h.host.finish().unwrap();

    // A look at a send that is still going out waits for its reply, then finds it
    // settled and changes nothing.
    let h2 = Harness::new();
    h2.smug.set_albums(vec![album_at("/api/v2/album/A")]);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    h2.smug.on_upload(move |_, _, _| {
        entered_tx.send(()).unwrap();
        release_rx.lock().unwrap().recv().unwrap();
        Ok(RemoteImage {
            uri: "/api/v2/image/SENT".into(),
            url: None,
        })
    });
    h2.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h2.file(0, "race.jpg", Some("u-race")).unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let id = h2.ledger.unsettled_list()[0].id;
    h2.host.open_panel(PANEL_ID).unwrap();
    h2.host.click(PANEL_ID, &format!("look-send-{id}")).unwrap();
    std::thread::sleep(Duration::from_millis(60));
    release_tx.send(()).unwrap();
    assert_eq!(h2.end(1, false).unwrap().files[0].result, Sent::Sent);
    let rec = h2.host.wait_for(|r| count_panel_updates(r) >= 1);
    let updated = latest_panel_update(&rec).unwrap();
    assert!(!has_section(&updated, "Unconfirmed sends"));
    assert!(
        h2.log
            .snapshot()
            .iter()
            .all(|e| !e.starts_with("smug.find"))
    );
    h2.host.finish().unwrap();
}

#[test]
fn the_panel_drops_a_send_that_was_settled_after_it_opened() {
    let h = Harness::new();
    h.smug.set_albums(vec![album_at("/api/v2/album/A")]);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    h.smug.on_upload(move |_, _, _| {
        entered_tx.send(()).unwrap();
        release_rx.lock().unwrap().recv().unwrap();
        Ok(RemoteImage {
            uri: "/api/v2/image/SENT".into(),
            url: None,
        })
    });
    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "open.jpg", Some("u-open")).unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let shown = h.host.open_panel(PANEL_ID).unwrap();
    assert!(has_section(&shown, "Unconfirmed sends"));
    release_tx.send(()).unwrap();
    assert_eq!(h.end(1, false).unwrap().files[0].result, Sent::Sent);
    let rec = h.host.wait_for(|r| count_panel_updates(r) >= 1);
    let updated = latest_panel_update(&rec).unwrap();
    assert!(!has_section(&updated, "Unconfirmed sends"));
    h.host.finish().unwrap();
}

#[test]
fn r2_point2_lists_the_gallery_once_and_refuses_bytes_already_there() {
    let h = Harness::new();
    h.smug.set_albums(vec![album_at("/api/v2/album/A")]);
    h.smug.on_album_images(|_, _| {
        Ok(vec![FoundImage {
            image: RemoteImage {
                uri: "/api/v2/image/UNREC1".into(),
                url: Some("https://nicky.smugmug.com/Trip/i-UNREC1".into()),
            },
            md5: md5_bytes(b"already-there.jpg"),
            processing: false,
            name: "already-there.jpg".into(),
        }])
    });

    h.begin(4, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "already-there.jpg", Some("u-dup")).unwrap();
    h.file(1, "fresh1.jpg", Some("u-f1")).unwrap();
    h.file(2, "fresh2.jpg", Some("u-f2")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.ledger.copies_of("u-f1").unwrap().is_empty() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    // A virtual copy of a photo this delivery just uploaded.
    let twin = h.export_dir.path().join("fresh1-copy.jpg");
    std::fs::write(&twin, b"fresh1.jpg").unwrap();
    h.host
        .request(file_req("1", 3, &twin, Some("u-f1-copy")))
        .unwrap();
    let ended = h.end(4, false).unwrap();

    assert_eq!(h.smug.album_images_calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 2);
    for (index, owner) in [(0, "not recorded for any photo"), (3, "another photo")] {
        let file = ended.files.iter().find(|f| f.index == index).unwrap();
        assert_eq!(file.result, Sent::Failed);
        let msg = file.message.as_deref().unwrap();
        assert!(msg.contains("already in the gallery"), "{msg}");
        assert!(msg.contains(owner) && msg.contains("Trip"), "{msg}");
    }
    assert!(h.ledger.unsettled_list().is_empty());
    h.host.finish().unwrap();
}

#[test]
fn r2_point3_retries_finish_upload_briefly_and_never_abandons_accepted_upload() {
    // Transient finish_upload failure (2 fails then Ok) recovers cleanly via retry!
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    h.ledger.finish_upload_fail_times.store(2, Ordering::SeqCst);

    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "retry.jpg", Some("u1")).unwrap();
    let ended = h.end(1, false).unwrap();

    assert_eq!(ended.files[0].result, Sent::Sent);
    assert_eq!(h.ledger.finish_upload_attempts.load(Ordering::SeqCst), 3);
    assert_eq!(h.ledger.copies_of("u1").unwrap().len(), 1);
    assert!(h.ledger.unsettled_list().is_empty());
    h.host.finish().unwrap();

    // Permanent finish_upload failure retries briefly, leaves unsettled, and is never auto-abandoned.
    let h2 = Harness::new();
    h2.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    *h2.ledger.finish_upload_err.lock().unwrap() = Some("disk full".into());

    h2.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h2.file(0, "perm.jpg", Some("u2")).unwrap();
    let ended = h2.end(1, false).unwrap();

    assert_eq!(ended.files[0].result, Sent::Failed);
    assert!(
        h2.ledger.finish_upload_attempts.load(Ordering::SeqCst) > 1,
        "must retry finish_upload briefly"
    );
    assert_eq!(h2.ledger.unsettled_list().len(), 1);
    assert!(h2.ledger.abandoned_ids.lock().unwrap().is_empty());
    h2.host.finish().unwrap();
}

#[test]
fn r2_point4_panel_lists_unconfirmed_sends_up_to_a_cap() {
    let h = Harness::new();
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "u0".into(),
        album: "/api/v2/album/ALB0".into(),
        image: "/api/v2/image/IMG0".into(),
        url: Some("https://nicky.smugmug.com/i-IMG0".into()),
    });
    let mut sends =
        vec![
            h.ledger
                .pending_replacement("u0", "/api/v2/image/IMG0", b"old", "newmd5"),
        ];
    for n in 1..12 {
        let (uuid, name) = (format!("u{n}"), format!("photo{n}.jpg"));
        let md5 = md5_bytes(name.as_bytes());
        sends.push(
            h.ledger
                .pending_upload(&uuid, "/api/v2/album/ALB1", &name, &md5),
        );
    }
    let controls = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&controls).unwrap();
    for (n, sending) in sends.iter().enumerate() {
        let look = find_control(&controls, &format!("look-send-{}", sending.id));
        assert_eq!(look.is_some(), n < 10, "{n}");
        // Nothing can be decided without a look.
        let abandon = format!("abandon-send-{}", sending.id);
        assert!(find_control(&controls, &abandon).is_none());
        h.host.click(PANEL_ID, &abandon).unwrap();
    }
    let mut texts = Vec::new();
    collect_texts(&controls, &mut texts);
    let joined = texts.join("\n");
    for shown in [
        "12 unconfirmed sends",
        "and 2 more",
        "/api/v2/album/ALB0",
        "edit.jpg",
        "https://nicky.smugmug.com/i-IMG0",
        "Trip",
        "photo1.jpg",
        "https://nicky.smugmug.com/Trip",
        &format_time(sends[1].started),
    ] {
        assert!(joined.contains(shown), "{shown} is not in {joined}");
    }
    assert_eq!(h.ledger.unsettled_list().len(), 12);
    h.host.finish().unwrap();
}

#[test]
fn r2_point6_cross_uuid_unsettled_upload_blocks_new_upload_with_clear_message() {
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    let same_md5 = md5_bytes(b"same-photo.jpg");
    h.ledger
        .pending_upload("uuid-old", "/api/v2/album/A", "first.jpg", &same_md5);

    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "same-photo.jpg", Some("uuid-new")).unwrap();
    let ended = h.end(1, false).unwrap();

    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 0);
    assert_eq!(ended.files[0].result, Sent::Failed);
    let msg = ended.files[0]
        .message
        .as_deref()
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        msg.starts_with("unconfirmed") && msg.contains("first.jpg for another photo"),
        "expected clear cross-UUID block message: {msg}"
    );
    h.host.finish().unwrap();
}

#[test]
fn r2_point10_update_published_is_unconfirmed_when_photo_has_unsettled_upload_in_any_gallery() {
    let h = Harness::new();
    // Photo has a published copy in Gallery A AND an unsettled upload in Gallery B!
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "u-both".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/IMGA".into(),
        url: None,
    });
    h.ledger.pending_upload(
        "u-both",
        "/api/v2/album/B",
        "earlier.jpg",
        &md5_bytes(b"earlier"),
    );

    h.begin(1, json!({"action": "Update published"})).unwrap();
    h.file(0, "edit.jpg", Some("u-both")).unwrap();
    let ended = h.end(1, false).unwrap();

    // IMGA isn't touched before the upload to Gallery B is settled.
    assert_eq!(ended.files[0].result, Sent::Failed);
    let msg = ended.files[0]
        .message
        .as_deref()
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        msg.contains("unconfirmed"),
        "unsettled upload in another gallery must make Update published unconfirmed: {msg}"
    );
    h.host.finish().unwrap();
}

#[test]
fn r2_point12_warning_comes_first_and_unreadable_pending_blocks_import() {
    // 1. Long URL in finish_upload error cannot push warning off the 256-byte limit!
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    let long_url = format!("https://nicky.smugmug.com/{}/i-ABC", "x".repeat(260));
    h.smug.on_upload(move |_, _, _| {
        Ok(RemoteImage {
            uri: "/api/v2/image/ABC".into(),
            url: Some(long_url.clone()),
        })
    });
    *h.ledger.finish_upload_err.lock().unwrap() = Some("sqlite readonly".into());

    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "long.jpg", Some("u-long")).unwrap();
    let ended = h.end(1, false).unwrap();
    let msg = ended.files[0]
        .message
        .as_deref()
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        msg.starts_with("unconfirmed") && msg.contains("not recorded"),
        "warning must come BEFORE long URL: {msg}"
    );
    h.host.finish().unwrap();

    // 2. Pending count that can't be read shows as unknown and blocks Import (never treated as 0)!
    let h3 = Harness::new();
    *h3.ledger.unsettled_err.lock().unwrap() = Some("database is locked".into());
    h3.ledger.on_import(|_, _, _| {
        Ok(MatchReport {
            published: 5,
            matched: 5,
            photos: 5,
            galleries: 1,
            plan: "p1".into(),
            ..Default::default()
        })
    });

    let controls = h3.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&controls).unwrap();
    assert!(
        has_section(&controls, "Unconfirmed sends"),
        "unreadable pending count must show Unconfirmed sends section, never hide as 0"
    );
    let mut texts = Vec::new();
    collect_texts(&controls, &mut texts);
    let joined = texts.join("\n").to_ascii_lowercase();
    assert!(
        joined.contains("unknown") || joined.contains("couldn't read"),
        "{joined}"
    );

    h3.host
        .change(PANEL_ID, "lightroom-catalog", json!("/tmp/a.lrcat"))
        .unwrap();
    h3.host
        .change(PANEL_ID, "rawmakase-catalog", json!("/tmp/a.rawmakase"))
        .unwrap();
    h3.host.click(PANEL_ID, "check").unwrap();
    let rec = h3.host.wait_for(|r| count_panel_updates(r) >= 1);
    let updated = latest_panel_update(&rec).unwrap();
    assert!(
        find_control(&updated, "import").unwrap().disabled,
        "unreadable pending count MUST block Import"
    );
    h3.host.finish().unwrap();
}
