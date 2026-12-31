//! Export destination implementation: queues exported files immediately and
//! uploads or replaces them on background worker threads.
//!
//! A send is written down before it goes out. Only SmugMug's direct reply
//! settles it here; anything less leaves it pending for the person, who settles
//! it in the panel. While one is pending, nothing more is sent for its photo.
use crate::collections::{self, App};
use crate::exported::{self, Exported};
use crate::galleries::{self, Place, Problem, show};
use crate::locks::{PhotoLocks, ProcessLock};
use crate::plan::{self, Work};
use crate::redact::Redactor;
use crate::snapshot::{self, Snapshot};
use crate::{AppFactory, LedgerFactory, SmugFactory, read_api_key};
use contract::{
    Album, CatalogView, Claim, FoundImage, Gate, Ledger, LedgerError, PublishedCopy, RemoteImage,
    SendKind, Sending, SmugError, SmugMug, WrongOwner,
};
use rawmakase_extension::protocol::MAX_LINE;
use rawmakase_extension::protocol::method::{
    ExportBegin, ExportEnd, ExportEnded, ExportFile, FileResult, MAX_DELIVERY_TEXT, MAX_FILE_TEXT,
    Sent,
};
use rawmakase_extension::{Context, ErrorCode, ExportDestination, RemoteError};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// From the app taking the edits to its next step, in seconds.
const SLACK: i64 = 2;
/// How soon the app goes on after starting this program or ending an export.
const JUST_NOW: Duration = Duration::from_secs(10);

const OPTION_ACTION: &str = "action";
const OPTION_GALLERY: &str = "gallery";
const OPTION_CREATE_GALLERY: &str = "create-gallery";
const OPTION_DELETE: &str = "delete-local";

const ACTION_SYNC: &str = "Sync galleries";
const ACTION_UPDATE: &str = "Update published";
const ACTION_ADD: &str = "Add to gallery";

/// How long an export waits for a refresh that is changing the collections, to
/// begin and then before each send.
#[cfg(not(test))]
const REFRESH_TIME: Duration = Duration::from_secs(5);
#[cfg(test)]
const REFRESH_TIME: Duration = Duration::from_millis(50);
#[cfg(not(test))]
const LONG_REFRESH_TIME: Duration = Duration::from_secs(60);
#[cfg(test)]
const LONG_REFRESH_TIME: Duration = Duration::from_millis(500);
/// Maximum concurrent uploads/replacements per delivery.
const THREADS: usize = 3;
/// Files in a row that couldn't reach SmugMug before giving up on the rest.
const UNREACHABLE_LIMIT: usize = 3;
/// Poll interval in `export.end` for cancellation.
const LOOK: Duration = Duration::from_millis(50);
/// Keep-alive progress cadence while no file finishes (well under 2 min timeout).
const NEWS: Duration = Duration::from_secs(15);
/// Byte budget for `ExportEnded::files` inside a single protocol line.
const RESULTS_BUDGET: usize = MAX_LINE - 4096;
/// How every unconfirmed file's message starts, so cutting it can't lose this.
const UNCONFIRMED: &str = "unconfirmed, see Preferences > Extensions > SmugMug";
/// What is left of that when the results don't fit otherwise.
const SHORT_UNCONFIRMED: &str = "unconfirmed, see Preferences";
/// Brief retry delays when the ledger can't settle a send right away.
const SETTLE_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(25), Duration::from_millis(75)];

/// Export destination serving `dev.nickysemenza.smugmug/smugmug`.
pub(crate) struct Destination {
    pub(crate) smugmug: SmugFactory,
    pub(crate) ledger: LedgerFactory,
    pub(crate) app: AppFactory,
    pub(crate) process_lock: Arc<ProcessLock>,
    pub(crate) photo_locks: Arc<PhotoLocks>,
    pub(crate) redactor: Arc<Redactor>,
    pub(crate) open: BTreeMap<String, Delivery>,
    /// When this program started, in seconds since 1970.
    pub(crate) started: i64,
    pub(crate) latest: Option<Latest>,
    /// Exports begun by this program.
    pub(crate) exports: u64,
    pub(crate) orders: Arc<Orders>,
    /// Called after an export that sent something.
    pub(crate) sent: Box<dyn Fn(&Context) + Send + Sync>,
}

/// The latest export that sent each image's file, by the order they began in,
/// plus the export order of each in-process pending upload so settling it by
/// hand in the panel records that order too.
#[derive(Default)]
pub(crate) struct Orders {
    images: Mutex<HashMap<String, u64>>,
    pending: Mutex<HashMap<i64, u64>>,
}

impl Orders {
    pub(crate) fn is_older(&self, image: &str, order: u64) -> bool {
        let images = self.images.lock().unwrap_or_else(|e| e.into_inner());
        images.get(image).is_some_and(|&newest| newest > order)
    }

    pub(crate) fn record_image(&self, image: &str, order: u64) {
        let mut images = self.images.lock().unwrap_or_else(|e| e.into_inner());
        images
            .entry(image.to_owned())
            .and_modify(|n| *n = (*n).max(order))
            .or_insert(order);
    }

    pub(crate) fn remember_upload(&self, send_id: i64, order: u64) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.insert(send_id, order);
    }

    pub(crate) fn finish_upload(&self, send_id: i64, image: &str) {
        let order = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&send_id);
        if let Some(order) = order {
            self.record_image(image, order);
        }
    }

    pub(crate) fn forget_upload(&self, send_id: i64) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&send_id);
    }
}

enum Action {
    Sync(Box<Galleries>),
    UpdatePublished,
    AddToGallery(Album),
}

/// What the collections said when the export began.
struct Galleries {
    app: Arc<dyn App>,
    catalog: PathBuf,
    view: CatalogView,
    work: Work,
    /// Photo ids by UUID.
    ids: HashMap<String, i64>,
    /// The member's galleries, by album URI.
    albums: HashMap<String, Album>,
    /// Galleries created for this export, or why one can't be: tried once.
    /// The lock keeps two photos from creating the same one.
    created: Mutex<HashMap<i64, Result<Album, String>>>,
}

/// One thing to send for a photo.
enum Job {
    Replace(PublishedCopy),
    Publish(i64),
}

/// Every upload, replacement, creation and automatic link passes through
/// `Shared::gate` immediately before its claim is written.
enum Effect<'a> {
    Upload {
        album: &'a Album,
        collection: Option<i64>,
    },
    Replace {
        image: &'a str,
    },
    Create {
        collection: i64,
    },
    Link {
        collection: i64,
    },
}

/// The last export: its `began`, and when it was last heard of.
pub(crate) struct Latest {
    began: i64,
    heard: Instant,
}

pub(crate) struct Delivery {
    shared: Arc<Shared>,
    seen_photos: BTreeSet<String>,
}

impl Drop for Delivery {
    fn drop(&mut self) {
        let _state = self.shared.lock();
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.changed.notify_all();
    }
}

struct Shared {
    action: Action,
    /// Exported files are deleted at the end if they were sent.
    delete: bool,
    client: Arc<dyn SmugMug>,
    ledger: Arc<dyn Ledger>,
    process_lock: Arc<ProcessLock>,
    photo_locks: Arc<PhotoLocks>,
    data_dir: PathBuf,
    redactor: Arc<Redactor>,
    /// The signed-in member.
    member: String,
    /// This export's place in `orders`.
    order: u64,
    orders: Arc<Orders>,
    /// A time before the app took the edits it exports, in seconds since 1970.
    began: i64,
    /// A file turned out to be older than that, so the time isn't known.
    older: AtomicBool,
    /// SmugMug took something, whatever became of the rest of its photo.
    sent: AtomicBool,
    /// Each gallery's images, listed once per delivery, and the ledger's mark
    /// from just before. The ledger knows what was sent there since.
    listings: Mutex<HashMap<String, (i64, Vec<FoundImage>)>>,
    state: Mutex<State>,
    changed: Condvar,
    stop: AtomicBool,
}

#[derive(Default)]
struct State {
    /// Photo UUIDs and their files.
    waiting: VecDeque<(String, ExportFile)>,
    working: usize,
    done: usize,
    results: BTreeMap<u32, FileOutcome>,
    /// The files as they were handed over, kept only to delete them.
    exported: BTreeMap<u32, Exported>,
    unreachable_streak: usize,
    closed: bool,
    /// Why the remaining files aren't tried: signed out, or out of reach.
    halted: Option<String>,
}

/// How a file went, as it will be reported. Its texts still hold secrets.
#[derive(Clone, Debug)]
pub(crate) struct FileOutcome {
    result: Sent,
    message: Option<String>,
    remote: Option<RemoteImage>,
    unconfirmed: bool,
}

impl FileOutcome {
    fn new(result: Sent, message: Option<String>) -> Self {
        Self {
            result,
            message,
            remote: None,
            unconfirmed: false,
        }
    }

    fn skipped(why: &str) -> Self {
        Self::new(Sent::Skipped, Some(why.into()))
    }

    pub(crate) fn failed(why: impl Into<String>) -> Self {
        Self::new(Sent::Failed, Some(why.into()))
    }

    pub(crate) fn unconfirmed(why: &str) -> Self {
        Self {
            unconfirmed: true,
            ..Self::failed(format!("{UNCONFIRMED}: {why}"))
        }
    }
}

/// Why a file, or one copy of it, stopped short.
struct Stop {
    kind: StopKind,
    why: String,
    /// How many of the photo's galleries were updated, of how many.
    updated: Option<(usize, usize)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopKind {
    Cancelled,
    /// Signed out: no other file can do better.
    Auth,
    Unreachable,
    Failed,
    /// A send is pending, from now or from before.
    Unconfirmed,
}

impl Stop {
    fn new(kind: StopKind, why: impl Into<String>) -> Self {
        Self {
            kind,
            why: why.into(),
            updated: None,
        }
    }

    fn failed(why: impl Into<String>) -> Self {
        Self::new(StopKind::Failed, why)
    }

    fn unconfirmed(why: impl Into<String>) -> Self {
        Self::new(StopKind::Unconfirmed, why)
    }

    fn unread(e: LedgerError) -> Self {
        Self::failed(format!("couldn't read the record, nothing was sent: {e}"))
    }
}

/// For everything but the reply to a send: here nothing was sent, or SmugMug
/// declined it.
impl From<SmugError> for Stop {
    fn from(err: SmugError) -> Self {
        let kind = match &err {
            SmugError::Cancelled => StopKind::Cancelled,
            SmugError::Auth(_) => StopKind::Auth,
            SmugError::Unreachable(_) => StopKind::Unreachable,
            SmugError::Uncertain(why) => {
                return Self::failed(format!("nothing was sent: {why}"));
            }
            SmugError::NotFound(_) | SmugError::Refused(_) => StopKind::Failed,
        };
        Self::new(kind, err.to_string())
    }
}

/// A photo with a pending send gets no other.
fn blocked(pending: &Sending) -> Stop {
    let kind = match pending.what {
        SendKind::Upload => "upload",
        SendKind::Replace { .. } => "replacement",
    };
    let file = &pending.file_name;
    Stop::unconfirmed(format!(
        "nothing more is sent for this photo until the {kind} of {file} is settled there"
    ))
}

fn retry(mut op: impl FnMut() -> Result<(), LedgerError>) -> Result<(), LedgerError> {
    for delay in SETTLE_RETRY_DELAYS {
        if op().is_ok() {
            return Ok(());
        }
        std::thread::sleep(delay);
    }
    op()
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>, time: Duration) -> MutexGuard<'a, State> {
        self.changed
            .wait_timeout(state, time)
            .unwrap_or_else(|e| e.into_inner())
            .0
    }

    fn record(&self, index: u32, outcome: FileOutcome) {
        let mut state = self.lock();
        state.done += 1;
        state.results.insert(index, outcome);
        self.changed.notify_all();
    }

    fn work(&self) {
        let mut state = self.lock();
        while !self.stop.load(Ordering::Relaxed) {
            let Some((photo_uuid, file)) = state.waiting.pop_front() else {
                if state.closed {
                    return;
                }
                state = self.wait(state, LOOK);
                continue;
            };
            if let Some(why) = state.halted.clone() {
                drop(state);
                self.record(file.index, FileOutcome::failed(why));
                state = self.lock();
                continue;
            }
            state.working += 1;
            drop(state);
            // A panic leaves any claimed send pending.
            let sent = catch_unwind(AssertUnwindSafe(|| self.send_file(&photo_uuid, &file.path)))
                .unwrap_or_else(|_| Err(Stop::unconfirmed("the upload stopped unexpectedly")));
            state = self.lock();
            state.working -= 1;
            state.done += 1;
            state.unreachable_streak = match &sent {
                Err(stop) if stop.kind == StopKind::Unreachable => state.unreachable_streak + 1,
                _ => 0,
            };
            let outcome = sent.unwrap_or_else(|stop| {
                let Stop { kind, why, updated } = stop;
                if kind == StopKind::Auth || state.unreachable_streak >= UNREACHABLE_LIMIT {
                    state.halted.get_or_insert_with(|| why.clone());
                }
                let why = match updated {
                    Some((n, total)) => format!("updated {n} of {total} galleries; {why}"),
                    None => why,
                };
                match kind {
                    StopKind::Cancelled => FileOutcome::skipped("stopped"),
                    StopKind::Unconfirmed => FileOutcome::unconfirmed(&why),
                    _ => FileOutcome::failed(why),
                }
            });
            state.results.insert(file.index, outcome);
            self.changed.notify_all();
        }
    }

    fn send_file(&self, photo_uuid: &str, file: &Path) -> Result<FileOutcome, Stop> {
        let _process = self
            .process_lock
            .acquire(&self.data_dir)
            .map_err(Stop::failed)?;
        let _photo = self
            .photo_locks
            .acquire(photo_uuid, &self.stop)
            .ok_or(SmugError::Cancelled)?;

        // Pending sends come first, so no later failure can hide one.
        self.nothing_pending(photo_uuid, &[])?;
        let mut copies = self.ledger.copies_of(photo_uuid).map_err(Stop::unread)?;
        self.nothing_pending(photo_uuid, &copies)?;

        let gallery = match &self.action {
            Action::Sync(sync) => return self.sync(sync, photo_uuid, copies, file),
            Action::UpdatePublished if copies.is_empty() => {
                return Ok(FileOutcome::skipped("not published yet"));
            }
            Action::UpdatePublished => None,
            Action::AddToGallery(album) => {
                copies.retain(|c| c.album == album.uri);
                Some(album)
            }
        };
        let file = self.snapshot(file)?;
        match gallery {
            Some(album) if copies.is_empty() => Ok(FileOutcome {
                remote: Some(self.upload(photo_uuid, album, None, &file)?),
                ..FileOutcome::new(Sent::Sent, None)
            }),
            _ => {
                let jobs = copies.into_iter().map(Job::Replace).collect();
                self.send_all(photo_uuid, jobs, gallery, &file)
            }
        }
    }

    fn snapshot(&self, file: &Path) -> Result<Snapshot, Stop> {
        Snapshot::take(&self.data_dir.join(snapshot::FOLDER), file)
            .map_err(|e| Stop::failed(format!("couldn't copy the exported file: {e}")))
    }

    /// Sends what the collections asked for this photo when the export began.
    fn sync(
        &self,
        sync: &Galleries,
        photo_uuid: &str,
        copies: Vec<PublishedCopy>,
        file: &Path,
    ) -> Result<FileOutcome, Stop> {
        const NOWHERE: &str = "not in a SmugMug collection";
        let Some(id) = sync.ids.get(photo_uuid) else {
            return Ok(FileOutcome::skipped(NOWHERE));
        };
        let published = !copies.is_empty();
        let images = sync.work.replace.get(id);
        let mut jobs: Vec<Job> = copies
            .into_iter()
            .filter(|c| images.is_some_and(|images| images.contains(&c.image)))
            .map(Job::Replace)
            .collect();
        let wanted = sync.work.publish.iter();
        jobs.extend(
            wanted
                .filter(|(_, photos)| photos.contains(id))
                .map(|(collection, _)| Job::Publish(*collection)),
        );
        let held = sync.work.held.contains(id);
        if jobs.is_empty() && held {
            return Err(Stop::failed(
                "its gallery's collection isn't linked, or the photo isn't in it; refresh, then see Preferences > Extensions > SmugMug",
            ));
        }
        if jobs.is_empty() {
            return Ok(FileOutcome::skipped(match published {
                _ if sync.work.ignored.contains(id) => {
                    "nothing new to send. Some of its galleries never had it; add it to Needs publishing to send it there"
                }
                true => "already up to date",
                false if sync.view.remembered.held.contains(id) => "set aside in Never published",
                false => NOWHERE,
            }));
        }
        let sent = self.send_all(photo_uuid, jobs, None, &self.snapshot(file)?)?;
        if sync.view.remembered.marked.contains(id) && !held {
            // It would only be sent once more.
            let _ = self.ledger.unmark(photo_uuid);
        }
        Ok(sent)
    }

    /// Uploads a photo to its collection's gallery.
    fn publish(
        &self,
        sync: &Galleries,
        photo_uuid: &str,
        collection: i64,
        file: &Snapshot,
    ) -> Result<RemoteImage, Stop> {
        let album = self.gallery_of(sync, photo_uuid, collection)?;
        self.upload(photo_uuid, &album, Some(collection), file)
    }

    /// Reads the collections again and stores any decisions found. What the
    /// export was to send is only sent if they still ask for it, whatever
    /// happened since it began.
    fn now(&self, sync: &Galleries) -> Result<(CatalogView, Work), Stop> {
        if sync.app.catalog().map_err(Stop::failed)? != sync.catalog {
            return Err(Stop::failed(
                "another catalog is open now, nothing was sent",
            ));
        }
        let (ledger, catalog) = (&*self.ledger, &sync.catalog);
        for attempt in 0..collections::MAX_STALE_RETRIES {
            let view = collections::settled(ledger, catalog, LONG_REFRESH_TIME, &self.stop);
            if self.stop.load(Ordering::Relaxed) {
                return Err(SmugError::Cancelled.into());
            }
            let view = view.map_err(Stop::unread)?.ok_or_else(|| {
                Stop::failed("the catalog changed, nothing was sent; refresh, then export again")
            })?;
            let doubts = plan::list_doubts(&view);
            if !doubts.is_empty() {
                return Err(Stop::failed(plan::list_doubt_message(&doubts)));
            }
            let observed = plan::observe(&view);
            if !plan::has_changes(&view.remembered, &observed) {
                let work = plan::work(&view);
                return Ok((view, work));
            }
            match collections::observe(ledger, view) {
                Ok(view) => {
                    let work = plan::work(&view);
                    return Ok((view, work));
                }
                Err(collections::ObserveError::Stale(_))
                    if attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                    continue;
                }
                Err(e) => return Err(Stop::failed(e.into_message())),
            }
        }
        Err(Stop::failed(collections::OTHER_CATALOG))
    }

    /// One gate run immediately before every upload, replacement, creation or
    /// automatic link claim: not cancelled, right account, not older than what
    /// already went, and (for Sync) still wanted at the same destination now.
    fn gate(&self, photo_uuid: &str, effect: Effect<'_>) -> Result<Option<Gate>, Stop> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled.into());
        }
        check_account(&*self.ledger, &self.member)
            .map_err(|e| Stop::new(StopKind::Auth, e.message))?;
        if let Effect::Replace { image } = effect {
            self.check_order(image)?;
        }
        let Action::Sync(sync) = &self.action else {
            return Ok(None);
        };
        let (view, work) = self.now(sync)?;
        match effect {
            Effect::Upload {
                album,
                collection: Some(collection),
            } => {
                let link = still_new(sync, &view, &work, photo_uuid, collection, Some(album))?;
                if link.as_deref() != Some(album.uri.as_str()) {
                    return Err(Stop::failed(
                        "its collection doesn't stand for that gallery any more, nothing was sent",
                    ));
                }
            }
            Effect::Upload {
                collection: None, ..
            } => {}
            Effect::Create { collection } => {
                if still_new(sync, &view, &work, photo_uuid, collection, None)?.is_some() {
                    return Err(Stop::failed(
                        "its collection was renamed, moved or linked since the export began, nothing was sent",
                    ));
                }
            }
            Effect::Link { collection } => {
                let path = sync.work.places.get(&collection);
                let same_place = !view.remembered.links.contains_key(&collection)
                    && work.places.get(&collection) == path;
                let still_wanted = work.publish.get(&collection).is_some_and(|p| !p.is_empty());
                if !same_place || !still_wanted {
                    return Err(Stop::failed(
                        "its collection changed since the export began, nothing was linked",
                    ));
                }
            }
            Effect::Replace { image } => {
                let id = view.uuids.iter().find(|(_, uuid)| **uuid == photo_uuid);
                let images = id.and_then(|(id, _)| work.replace.get(id));
                if !images.is_some_and(|images| images.contains(image)) {
                    return Err(Stop::failed(
                        "taken out of its collection, or already replaced, since the export began; nothing was sent",
                    ));
                }
            }
        }
        Ok(Some(Gate {
            catalog: view.id,
            revision: view.remembered.revision,
            fingerprint: view.fingerprint,
        }))
    }

    /// Fails if a later export already succeeded for `image`.
    fn check_order(&self, image: &str) -> Result<(), Stop> {
        if self.orders.is_older(image, self.order) {
            return Err(Stop::failed(
                "a later export already replaced it, nothing was sent",
            ));
        }
        Ok(())
    }

    /// Records that this export succeeded for `image` (called under the photo lock).
    fn record_order(&self, image: &str) {
        self.orders.record_image(image, self.order);
    }

    /// The collection's gallery, created if it is a new collection.
    fn gallery_of(
        &self,
        sync: &Galleries,
        photo_uuid: &str,
        collection: i64,
    ) -> Result<Album, Stop> {
        let path = &sync.work.places[&collection];
        let mut created = self.lock_of(&sync.created);
        if let Some(made) = created.get(&collection).cloned() {
            return made.map_err(Stop::failed);
        }
        if let Some(uri) = sync.view.remembered.links.get(&collection) {
            let album = sync.albums.get(uri).cloned();
            return album.ok_or_else(|| {
                Stop::failed(format!("the gallery {} isn't on SmugMug", show(path)))
            });
        }
        let gate = || {
            self.gate(photo_uuid, Effect::Create { collection })
                .map_err(stop_to_problem)
        };
        let keep = |album: &Album, creation| {
            for attempt in 0..collections::MAX_STALE_RETRIES {
                match self.gate(photo_uuid, Effect::Link { collection }) {
                    Ok(Some(gate)) => {
                        match self.ledger.link(
                            &gate.catalog,
                            gate.revision,
                            Some(&gate.fingerprint),
                            collection,
                            &album.uri,
                            path,
                            Some(creation),
                            Some(&self.member),
                        ) {
                            Ok(_) => return Ok(()),
                            Err(e)
                                if collections::is_retryable(&e)
                                    && attempt + 1 < collections::MAX_STALE_RETRIES =>
                            {
                                collections::stale_backoff(attempt);
                                continue;
                            }
                            Err(_) => return self.ledger.settle_creation(creation, true),
                        }
                    }
                    _ => return self.ledger.settle_creation(creation, true),
                }
            }
            self.ledger.settle_creation(creation, true)
        };
        let made = galleries::create(
            &*self.client,
            &*self.ledger,
            path,
            &self.member,
            &self.stop,
            gate,
            keep,
        );
        let (result, stop) = match made {
            Ok(album) => (Ok(album.clone()), Ok(album)),
            // Another photo may have more luck.
            Err(Problem::Smug(
                e @ (SmugError::Cancelled | SmugError::Auth(_) | SmugError::Unreachable(_)),
            )) => return Err(e.into()),
            Err(Problem::Gated(why)) => return Err(Stop::failed(why)),
            Err(Problem::Smug(e)) => (Err(e.to_string()), Err(e.into())),
            Err(Problem::Person(why)) => (Err(why.clone()), Err(Stop::failed(why))),
            Err(Problem::Unconfirmed(why)) => (Err(why.clone()), Err(Stop::unconfirmed(why))),
        };
        created.insert(collection, result);
        stop
    }

    fn lock_of<'a, T>(&self, of: &'a Mutex<T>) -> MutexGuard<'a, T> {
        of.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Without this the photo only stays listed as edited, so a failure here
    /// isn't the send's.
    fn note(&self, photo_uuid: &str, image: &str) {
        if !self.older.load(Ordering::Relaxed) {
            let _ = self.ledger.note_exported(photo_uuid, image, self.began);
        }
    }

    /// Fails if a send for the photo, or to one of `copies`, is pending.
    fn nothing_pending(&self, photo_uuid: &str, copies: &[PublishedCopy]) -> Result<(), Stop> {
        let pending = self.ledger.unsettled().map_err(|e| {
            Stop::unconfirmed(format!("couldn't read which sends are unconfirmed: {e}"))
        })?;
        let stops = |s: &&Sending| {
            s.photo_uuid == photo_uuid
                || matches!(&s.what, SendKind::Replace { image, .. }
                    if copies.iter().any(|c| c.image == *image))
        };
        pending
            .iter()
            .find(stops)
            .map_or(Ok(()), |s| Err(blocked(s)))
    }

    fn upload(
        &self,
        photo_uuid: &str,
        album: &Album,
        collection: Option<i64>,
        file: &Snapshot,
    ) -> Result<RemoteImage, Stop> {
        let listed = self.check_gallery(photo_uuid, album, file, None)?;
        let shown = Album {
            name: self.redactor.text(&album.name),
            ..album.clone()
        };
        let mut claimed = None;
        for attempt in 0..collections::MAX_STALE_RETRIES {
            let gate = self.gate(photo_uuid, Effect::Upload { album, collection })?;
            let claim = self.ledger.begin_upload(
                photo_uuid,
                &shown,
                &file.name,
                &file.md5,
                listed,
                &self.member,
                gate.as_ref(),
            );
            match claim {
                Err(e)
                    if collections::is_retryable(&e)
                        && attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                    continue;
                }
                claim => {
                    claimed = Some(self.claimed(claim, photo_uuid, &album.name)?);
                    break;
                }
            }
        }
        let sending = claimed.ok_or_else(|| Stop::failed(collections::OTHER_CATALOG))?;
        self.orders.remember_upload(sending.id, self.order);
        let reply = self.client.upload(&album.uri, &file.path, &self.stop);
        let remote = self.settle(&sending, reply)?;
        self.orders.finish_upload(sending.id, &remote.uri);
        self.note(photo_uuid, &remote.uri);
        Ok(remote)
    }

    /// Refuses bytes the gallery already holds, whoever's they are (except
    /// another recorded image of the same photo when replacing). Otherwise
    /// answers the ledger's mark from before the gallery was listed.
    fn check_gallery(
        &self,
        photo_uuid: &str,
        album: &Album,
        file: &Snapshot,
        replacing: Option<&str>,
    ) -> Result<i64, Stop> {
        let mut listings = self.lock_of(&self.listings);
        let (mark, images) = match listings.entry(album.uri.clone()) {
            Entry::Occupied(listed) => listed.into_mut(),
            Entry::Vacant(new) => {
                let mark = self.ledger.mark().map_err(Stop::unread)?;
                new.insert((mark, self.client.album_images(&album.uri, &self.stop)?))
            }
        };
        for there in images
            .iter()
            .filter(|i| replacing != Some(i.image.uri.as_str()))
        {
            if !there.md5.eq_ignore_ascii_case(&file.md5) {
                continue;
            }
            let image = &there.image;
            let owner = self
                .ledger
                .copy_of_image(&image.uri)
                .map_err(Stop::unread)?;
            if replacing.is_some()
                && owner
                    .as_ref()
                    .is_some_and(|copy| copy.photo_uuid == photo_uuid)
            {
                continue;
            }
            return Err(already_there(
                photo_uuid,
                owner.as_ref(),
                image,
                &album.name,
            ));
        }
        // One that can't be compared yet might be this very file.
        if images
            .iter()
            .any(|i| replacing != Some(i.image.uri.as_str()) && (i.processing || i.md5.is_empty()))
        {
            return Err(Stop::failed(format!(
                "SmugMug hasn't finished processing a photo in {}, which could be this one; nothing was sent, export again later",
                album.name
            )));
        }
        if replacing.is_none() && matches!(self.action, Action::Sync(_)) {
            self.not_known_by_name(images, album, &file.name)?;
        }
        Ok(*mark)
    }

    /// A photo published some other way comes back as different bytes when it is
    /// exported here, but mostly under the same name.
    fn not_known_by_name(
        &self,
        images: &[FoundImage],
        album: &Album,
        file: &str,
    ) -> Result<(), Stop> {
        let stem = |name: &str| {
            let stem = Path::new(name).file_stem().unwrap_or_default();
            stem.to_string_lossy().to_lowercase()
        };
        for there in images.iter().filter(|i| stem(&i.name) == stem(file)) {
            let image = &there.image;
            let owner = self.ledger.copy_of_image(&image.uri);
            if owner.map_err(Stop::unread)?.is_none() {
                let page = image.url.as_deref().unwrap_or(&image.uri);
                return Err(Stop::failed(format!(
                    "not uploaded, {} already has a {} that this plugin doesn't know, which may be this photo: {page}. If it isn't, use Add to gallery",
                    album.name, there.name
                )));
            }
        }
        Ok(())
    }

    /// Does a photo's jobs one by one. Another is tried after an ordinary
    /// failure only.
    fn send_all(
        &self,
        photo_uuid: &str,
        jobs: Vec<Job>,
        gallery: Option<&Album>,
        file: &Snapshot,
    ) -> Result<FileOutcome, Stop> {
        let total = jobs.len();
        let mut updated = 0;
        let mut remote = None;
        let mut stopped: Option<Stop> = None;
        let mut copies = Vec::new();
        for job in jobs {
            let sent = match (&job, &self.action) {
                (Job::Publish(collection), Action::Sync(sync)) => {
                    self.publish(sync, photo_uuid, *collection, file).map(Some)
                }
                (Job::Publish(_), _) => continue,
                (Job::Replace(copy), _) => {
                    copies.push(copy.clone());
                    self.replace(copy, gallery, file)
                }
            };
            match sent {
                Ok(sent) => {
                    updated += 1;
                    remote = sent.or(remote);
                }
                Err(stop) if stop.kind == StopKind::Failed => {
                    stopped.get_or_insert(stop);
                }
                Err(stop) => {
                    stopped = Some(stop);
                    break;
                }
            }
        }
        // Another send may have been left pending meanwhile.
        if stopped.is_none() {
            stopped = self.nothing_pending(photo_uuid, &copies).err();
        }
        let Some(mut stop) = stopped else {
            let message = remote.is_none().then(|| "already up to date".into());
            return Ok(FileOutcome {
                remote: remote.filter(|_| total == 1),
                ..FileOutcome::new(Sent::Sent, message)
            });
        };
        if updated > 0 && stop.kind == StopKind::Cancelled {
            stop.kind = StopKind::Failed;
        }
        if updated > 0 || total > 1 {
            stop.updated = Some((updated, total));
        }
        Err(stop)
    }

    /// Replaces the image, or answers `None` if it already holds the file. What
    /// SmugMug held isn't kept: the photo itself is in the catalog.
    fn replace(
        &self,
        copy: &PublishedCopy,
        gallery: Option<&Album>,
        file: &Snapshot,
    ) -> Result<Option<RemoteImage>, Stop> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled.into());
        }
        const PROCESSING: &str =
            "SmugMug is processing this photo; nothing was sent, try again later";
        let held = self.client.held(&copy.image, &self.stop)?;
        if held.processing {
            return Err(Stop::failed(PROCESSING));
        }
        if held.md5.eq_ignore_ascii_case(&file.md5) {
            self.check_order(&copy.image)?;
            self.record_order(&copy.image);
            self.note(&copy.photo_uuid, &copy.image);
            return Ok(None);
        }
        if let Action::AddToGallery(album) = &self.action {
            self.check_gallery(&copy.photo_uuid, album, file, Some(&copy.image))?;
        }
        let gallery = gallery.map(|album| self.redactor.text(&album.name));
        let shown = gallery.as_deref().unwrap_or("the same gallery");
        let mut claimed = None;
        for attempt in 0..collections::MAX_STALE_RETRIES {
            let gate = self.gate(&copy.photo_uuid, Effect::Replace { image: &copy.image })?;
            let claim = self.ledger.begin_replacement(
                &copy.photo_uuid,
                &copy.image,
                gallery.as_deref(),
                &held.md5,
                &file.name,
                &file.md5,
                &self.member,
                gate.as_ref(),
            );
            match claim {
                Err(e)
                    if collections::is_retryable(&e)
                        && attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                    continue;
                }
                claim => {
                    claimed = Some(self.claimed(claim, &copy.photo_uuid, shown)?);
                    break;
                }
            }
        }
        let sending = claimed.ok_or_else(|| Stop::failed(collections::OTHER_CATALOG))?;
        let reply = self.client.replace(&copy.image, &file.path, &self.stop);
        if matches!(reply, Ok(_) | Err(SmugError::Uncertain(_))) {
            self.record_order(&copy.image);
        }
        let remote = self.settle(&sending, reply)?;
        self.note(&copy.photo_uuid, &copy.image);
        Ok(Some(remote))
    }

    fn claimed(
        &self,
        claim: Result<Claim, LedgerError>,
        photo_uuid: &str,
        gallery: &str,
    ) -> Result<Sending, Stop> {
        Err(match claim {
            Ok(Claim::Go(sending)) => return Ok(sending),
            Ok(Claim::Changed) => Stop::failed("the record changed, export again"),
            Ok(Claim::Unsettled(pending)) if pending.photo_uuid == photo_uuid => blocked(&pending),
            Ok(Claim::Unsettled(pending)) => Stop::unconfirmed(format!(
                "nothing was sent, the same file went out as {} for another photo",
                pending.file_name
            )),
            Ok(Claim::AlreadyThere(copy)) => {
                let image = RemoteImage {
                    uri: copy.image.clone(),
                    url: copy.url.clone(),
                };
                already_there(photo_uuid, Some(&copy), &image, gallery)
            }
            Err(e) if e.is::<WrongOwner>() => Stop::new(StopKind::Auth, e.to_string()),
            Err(e) => Stop::failed(format!("nothing was sent, couldn't write it down: {e}")),
        })
    }

    /// Settles a send by SmugMug's direct reply, or leaves it pending.
    fn settle(
        &self,
        sending: &Sending,
        reply: Result<RemoteImage, SmugError>,
    ) -> Result<RemoteImage, Stop> {
        let remote = match reply {
            Ok(remote) => remote,
            Err(SmugError::Uncertain(why)) => {
                return Err(Stop::unconfirmed(format!("no clear answer: {why}")));
            }
            Err(declined) => return Err(self.call_off(sending, declined.into())),
        };
        let recorded = match &sending.what {
            SendKind::Upload => retry(|| self.ledger.finish_upload(sending.id, &remote)),
            SendKind::Replace { image, .. } if *image != remote.uri => {
                let got = &remote.uri;
                Err(format!("SmugMug answered for {got} instead of {image}").into())
            }
            SendKind::Replace { .. } => retry(|| self.ledger.finish_replacement(sending.id)),
        };
        self.sent.store(true, Ordering::Relaxed);
        recorded.map_err(|e| {
            let page = remote.url.as_deref().unwrap_or(&remote.uri);
            Stop::unconfirmed(format!("sent, but not recorded: {e} ({page})"))
        })?;
        Ok(remote)
    }

    /// Abandons a send that had no effect. If that can't be written down, the
    /// send stays pending and has to be reported so.
    fn call_off(&self, sending: &Sending, stop: Stop) -> Stop {
        match retry(|| self.ledger.abandon(sending.id)) {
            Ok(()) => {
                self.orders.forget_upload(sending.id);
                stop
            }
            Err(e) => Stop::unconfirmed(format!(
                "nothing was sent, but that couldn't be recorded: {e}; {}",
                stop.why
            )),
        }
    }
}

/// A time before the app took the edits of an export announced at `now`. The
/// app doesn't say when that was. It then starts this program if need be, and
/// holds an export back while an earlier one is sent, so it can be as old as
/// either. Too early a time only lists a photo as edited that isn't. `latest`
/// is the earlier one's own such time, and how long ago it was last heard of.
pub(crate) fn taken_after(now: i64, started: i64, latest: Option<(i64, Duration)>) -> i64 {
    let just_started = now - started < JUST_NOW.as_secs() as i64;
    let earliest = if just_started { started } else { now } - SLACK;
    let queued = latest.filter(|(_, heard)| *heard < JUST_NOW);
    queued.map_or(earliest, |(began, _)| began.min(earliest))
}

pub(crate) fn unix_time(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn already_there(
    photo_uuid: &str,
    owner: Option<&PublishedCopy>,
    image: &RemoteImage,
    gallery: &str,
) -> Stop {
    let owner = match owner {
        Some(copy) if copy.photo_uuid == photo_uuid => "recorded for this photo",
        Some(_) => "recorded for another photo",
        None => "not recorded for any photo",
    };
    let page = image.url.as_deref().unwrap_or(&image.uri);
    Stop::failed(format!(
        "not sent, the same file is already in the gallery, {owner}: {page} in {gallery}"
    ))
}

impl ExportDestination for Destination {
    fn begin(&mut self, cx: &Context, begin: ExportBegin) -> Result<(), RemoteError> {
        let began = self.began();
        self.redactor.learn(cx.data_dir(), cx.settings());
        let started = self.start(cx, begin, began);
        self.heard();
        started.map_err(|e| self.redactor.error(e))
    }

    fn file(&mut self, _: &Context, file: ExportFile) -> Result<(), RemoteError> {
        let delivery = self
            .open
            .get_mut(&file.delivery)
            .ok_or_else(|| unknown(&file.delivery))?;
        let shared = &delivery.shared;
        // As when the app held it back while this program crashed.
        let written = std::fs::metadata(&file.path).and_then(|m| m.modified());
        if written.is_ok_and(|at| unix_time(at) < shared.began) {
            shared.older.store(true, Ordering::Relaxed);
        }
        if shared.delete {
            let exported = Exported::new(&file.path);
            shared.lock().exported.insert(file.index, exported);
        }
        let refused = match &file.photo_uuid {
            None => Some(match shared.action {
                Action::Sync(_) | Action::UpdatePublished => {
                    FileOutcome::skipped("photo has no catalog ID")
                }
                Action::AddToGallery(_) => FileOutcome::failed(
                    "photo has no catalog ID (can't be recorded, so it could be published twice)",
                ),
            }),
            Some(uuid) if !delivery.seen_photos.insert(uuid.clone()) => Some(FileOutcome::skipped(
                "another file for this photo is already in this export",
            )),
            Some(_) => check_format(&file.name).err().map(FileOutcome::failed),
        };
        if let Some(outcome) = refused {
            shared.record(file.index, outcome);
        } else if let Some(uuid) = file.photo_uuid.clone() {
            shared.lock().waiting.push_back((uuid, file));
            shared.changed.notify_all();
        }
        Ok(())
    }

    fn end(&mut self, cx: &Context, end: ExportEnd) -> Result<ExportEnded, RemoteError> {
        let delivery = self
            .open
            .remove(&end.delivery)
            .ok_or_else(|| unknown(&end.delivery))?;
        let shared = delivery.shared.clone();
        let ended = delivery.finish(cx, &end, &self.redactor);
        self.heard();
        if shared.sent.load(Ordering::Relaxed) {
            (self.sent)(cx);
        }
        ended.map_err(|e| self.redactor.error(e))
    }

    fn stopped(&mut self, delivery: &str) {
        self.open.remove(delivery);
        self.heard();
    }
}

impl Destination {
    fn began(&mut self) -> i64 {
        let latest = self.latest.as_ref().map(|l| (l.began, l.heard.elapsed()));
        let began = taken_after(unix_time(SystemTime::now()), self.started, latest);
        self.latest = Some(Latest {
            began,
            heard: Instant::now(),
        });
        began
    }

    fn heard(&mut self) {
        if let Some(latest) = &mut self.latest {
            latest.heard = Instant::now();
        }
    }

    fn start(&mut self, cx: &Context, begin: ExportBegin, began: i64) -> Result<(), RemoteError> {
        if cx.is_cancelled() {
            return Err(RemoteError::new(ErrorCode::Cancelled, "stopped"));
        }
        let api_key = read_api_key(cx.settings())?;
        let client = (self.smugmug)(cx.data_dir(), &api_key).map_err(smug_begin_error)?;
        let ledger = (self.ledger)(cx.data_dir()).map_err(|e| {
            RemoteError::new(ErrorCode::Unavailable, format!("couldn't open ledger: {e}"))
        })?;
        // A crash can leave copies behind. One that can't be removed now is
        // tried again next time.
        self.process_lock.if_unused(cx.data_dir(), || {
            let _ = std::fs::remove_dir_all(cx.data_dir().join(snapshot::FOLDER));
        });

        let member = same_account(&*client, &*ledger, cx.cancel_flag())?;
        self.exports += 1;

        let shared = Arc::new(Shared {
            action: self.resolve_action(cx, &begin, &*client, &*ledger, &member)?,
            delete: begin.option_bool(OPTION_DELETE).unwrap_or(false),
            client,
            ledger,
            process_lock: self.process_lock.clone(),
            photo_locks: self.photo_locks.clone(),
            data_dir: cx.data_dir().to_path_buf(),
            redactor: self.redactor.clone(),
            member,
            order: self.exports,
            orders: self.orders.clone(),
            began,
            older: AtomicBool::new(false),
            sent: AtomicBool::new(false),
            listings: Mutex::default(),
            state: Mutex::default(),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let delivery = Delivery {
            shared: shared.clone(),
            seen_photos: BTreeSet::new(),
        };

        let threads = THREADS.min(begin.count.max(1) as usize);
        for n in 0..threads {
            let shared = shared.clone();
            let started = std::thread::Builder::new()
                .name(format!("smugmug-upload-{n}"))
                .spawn(move || shared.work());
            if let Err(e) = started
                && n == 0
            {
                return Err(RemoteError::new(
                    ErrorCode::Unavailable,
                    format!("the upload didn't start: {e}"),
                ));
            }
        }
        self.open.insert(begin.delivery, delivery);
        Ok(())
    }
}

impl Delivery {
    /// Waits for the files still being sent. Dropping the delivery stops them.
    fn finish(
        self,
        cx: &Context,
        end: &ExportEnd,
        redactor: &Redactor,
    ) -> Result<ExportEnded, RemoteError> {
        let shared = &self.shared;
        let mut state = shared.lock();
        state.closed = true;
        if end.cancelled {
            for (_, file) in std::mem::take(&mut state.waiting) {
                state.done += 1;
                let outcome = FileOutcome::skipped("the export was cancelled");
                state.results.insert(file.index, outcome);
            }
        }
        shared.changed.notify_all();

        let total = end.files as usize;
        let mut told: Option<(usize, Instant)> = None;
        loop {
            if cx.is_cancelled() {
                // Before the lock goes, so no waiting file starts after this.
                shared.stop.store(true, Ordering::Relaxed);
                // A file still on its way is cut off, and left unconfirmed.
                let unsure = state.working > 0 || state.results.values().any(|r| r.unconfirmed);
                let message = match unsure {
                    true => format!("{UNCONFIRMED}: the upload was stopped part-way"),
                    false => "upload stopped".into(),
                };
                return Err(RemoteError::new(ErrorCode::Cancelled, message));
            }
            if state.waiting.is_empty() && state.working == 0 {
                break;
            }
            let done = state.done;
            if told.is_none_or(|(n, at)| n != done || at.elapsed() >= NEWS) {
                told = Some((done, Instant::now()));
                drop(state);
                cx.progress(
                    Some(done as f64 / total.max(1) as f64),
                    Some(&format!("SmugMug: {done} of {total} done")),
                );
                state = shared.lock();
                continue;
            }
            state = shared.wait(state, LOOK);
        }

        let results = &state.results;
        let sent = results.values().filter(|r| r.result == Sent::Sent).count();
        let unconfirmed = results.values().filter(|r| r.unconfirmed).count();
        let Some(files) = pack_results(results, RESULTS_BUDGET, redactor) else {
            let unsent = total.saturating_sub(sent);
            let first = results
                .values()
                .find(|r| r.unconfirmed)
                .or_else(|| results.values().find(|r| r.result != Sent::Sent))
                .and_then(|r| r.message.as_deref())
                .unwrap_or("");
            let mut msg = format!("{unsent} of {total} files weren't sent: {first}");
            if unconfirmed > 0 {
                msg = format!("{UNCONFIRMED}: {unconfirmed} unconfirmed, {msg}");
            }
            return Err(RemoteError::new(ErrorCode::TooLarge, msg));
        };

        let (message, location) = match &shared.action {
            _ if sent == 0 => (None, None),
            Action::Sync(_) => (Some("Synced with SmugMug".into()), None),
            Action::UpdatePublished => (Some("Updated on SmugMug".into()), None),
            Action::AddToGallery(album) => (
                Some(format!("Uploaded to {}", album.name)),
                Some(album.url.clone()).filter(|url| !url.is_empty()),
            ),
        };
        let message = match unconfirmed {
            0 => message,
            n => Some(format!("{UNCONFIRMED}: {n} of {total} files")),
        };
        let was_sent = |index| results.get(&index).is_some_and(|r| r.result == Sent::Sent);
        let kept = exported::clean_up(&state.exported, was_sent, || cx.is_cancelled());
        let message = match (message, kept) {
            (Some(message), Some(kept)) => Some(format!("{message}. {kept}")),
            (message, kept) => message.or(kept),
        };
        let shown = |text: String| redactor.line(&text, MAX_DELIVERY_TEXT);
        Ok(ExportEnded {
            files,
            message: message.map(shown),
            location: location.map(shown),
        })
    }
}

impl Destination {
    fn resolve_action(
        &self,
        cx: &Context,
        begin: &ExportBegin,
        client: &dyn SmugMug,
        ledger: &dyn Ledger,
        member: &str,
    ) -> Result<Action, RemoteError> {
        let action = begin.option_str(OPTION_ACTION).unwrap_or(ACTION_SYNC);
        match action {
            ACTION_SYNC => self.read_sync(cx, client, ledger).map(Action::Sync),
            ACTION_UPDATE => Ok(Action::UpdatePublished),
            ACTION_ADD => {
                let gallery = begin.option_str(OPTION_GALLERY).unwrap_or("").trim();
                if gallery.is_empty() {
                    return Err(RemoteError::new(
                        ErrorCode::InvalidRequest,
                        "enter a gallery name or SmugMug URL",
                    ));
                }
                let create = begin.option_bool(OPTION_CREATE_GALLERY).unwrap_or(false);
                let stop = cx.cancel_flag();
                if cx.is_cancelled() {
                    return Err(RemoteError::new(ErrorCode::Cancelled, "stopped"));
                }
                let albums = client.albums(stop).map_err(smug_begin_error)?;
                if cx.is_cancelled() {
                    return Err(RemoteError::new(ErrorCode::Cancelled, "stopped"));
                }
                // Until its reply is in, the panel can't settle a creation.
                let _process = match create {
                    true => Some(self.process_lock.acquire(cx.data_dir())),
                    false => None,
                }
                .transpose()
                .map_err(|e| RemoteError::new(ErrorCode::Unavailable, e))?;
                let album =
                    match_or_create_album(&albums, gallery, create, client, ledger, member, stop)?;
                Ok(Action::AddToGallery(album))
            }
            other => Err(RemoteError::new(
                ErrorCode::InvalidRequest,
                format!("unknown action {other:?}"),
            )),
        }
    }

    /// Reads what the collections of the open catalog ask for.
    fn read_sync(
        &self,
        cx: &Context,
        client: &dyn SmugMug,
        ledger: &dyn Ledger,
    ) -> Result<Box<Galleries>, RemoteError> {
        let unavailable = |why: String| RemoteError::new(ErrorCode::Unavailable, why);
        let setup = |why: String| RemoteError::new(ErrorCode::NeedsSetup, why);
        let app = (self.app)(cx.data_dir());
        let catalog = app.catalog().map_err(unavailable)?;
        let mut observed = None;
        for attempt in 0..collections::MAX_STALE_RETRIES {
            // The refresh after the last export may be changing the collections.
            let view = collections::settled(ledger, &catalog, REFRESH_TIME, cx.cancel_flag())
                .map_err(|e| unavailable(format!("couldn't read the catalog: {e}")))?;
            if cx.is_cancelled() {
                return Err(RemoteError::new(ErrorCode::Cancelled, "stopped"));
            }
            let view = view.ok_or_else(|| {
                setup("refresh first with Extensions > Refresh SmugMug Collections, then check Needs publishing before you export".into())
            })?;
            let doubts = plan::list_doubts(&view);
            if !doubts.is_empty() {
                return Err(setup(plan::list_doubt_message(&doubts)));
            }
            let now = plan::observe(&view);
            if !plan::has_changes(&view.remembered, &now) {
                observed = Some(view);
                break;
            }
            match collections::observe(ledger, view) {
                Ok(view) => {
                    observed = Some(view);
                    break;
                }
                Err(collections::ObserveError::Stale(_))
                    if attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                    continue;
                }
                Err(e) => return Err(unavailable(e.into_message())),
            }
        }
        let view = observed.ok_or_else(|| unavailable(collections::OTHER_CATALOG.into()))?;
        let albums = client.albums(cx.cancel_flag()).map_err(smug_begin_error)?;
        Ok(Box::new(Galleries {
            app,
            catalog,
            work: plan::work(&view),
            ids: view.uuids.iter().map(|(id, u)| (u.clone(), *id)).collect(),
            view,
            albums: albums.into_iter().map(|a| (a.uri.clone(), a)).collect(),
            created: Mutex::default(),
        }))
    }
}

/// Fails unless the photo is still to be published from the collection, and
/// that would still go to the same place. Answers its gallery, if it has one;
/// `made` is the one this export made for it.
fn still_new(
    sync: &Galleries,
    view: &CatalogView,
    work: &Work,
    photo_uuid: &str,
    collection: i64,
    made: Option<&Album>,
) -> Result<Option<String>, Stop> {
    let gone = |what: &str| {
        let why = format!("{what} since the export began, nothing was sent");
        Err(Stop::failed(why))
    };
    let id = view.uuids.iter().find(|(_, uuid)| *uuid == photo_uuid);
    let among = |photos: Option<&BTreeSet<i64>>| {
        id.is_some_and(|(id, _)| photos.is_some_and(|p| p.contains(id)))
    };
    if !among(view.members.get(&collection)) {
        return gone("taken out of its collection");
    }
    let link = view.remembered.links.get(&collection).cloned();
    let was = sync.view.remembered.links.get(&collection);
    let moved = match (was, &link) {
        (Some(was), now) => now.as_ref() != Some(was),
        (None, Some(now)) => made.is_none_or(|album| album.uri != *now),
        (None, None) => work.places.get(&collection) != sync.work.places.get(&collection),
    };
    if moved {
        return gone("its collection was renamed, moved or linked");
    }
    if !among(work.publish.get(&collection)) {
        return gone("set aside in Never published, or already published,");
    }
    Ok(link)
}

fn stop_to_problem(stop: Stop) -> Problem {
    match stop.kind {
        StopKind::Cancelled => Problem::Smug(SmugError::Cancelled),
        StopKind::Auth => Problem::Smug(SmugError::Auth(stop.why)),
        StopKind::Unreachable => Problem::Smug(SmugError::Unreachable(stop.why)),
        StopKind::Unconfirmed => Problem::Unconfirmed(stop.why),
        StopKind::Failed => Problem::Gated(stop.why),
    }
}

/// Fails if the record is of another member's galleries, without claiming it.
pub(crate) fn check_account(ledger: &dyn Ledger, member: &str) -> Result<(), RemoteError> {
    match ledger.owner().map_err(unread)? {
        Some(owner) if owner != member => Err(not_theirs(&owner, member)),
        _ => Ok(()),
    }
}

/// Fails if the record is of another member's galleries, or answers who is
/// signed in. That alone doesn't make them the owner.
pub(crate) fn same_account(
    client: &dyn SmugMug,
    ledger: &dyn Ledger,
    stop: &AtomicBool,
) -> Result<String, RemoteError> {
    let member = client.whoami(stop).map_err(smug_begin_error)?;
    check_account(ledger, &member)?;
    Ok(member)
}

fn unread(e: LedgerError) -> RemoteError {
    let why = format!("couldn't read the record: {e}");
    RemoteError::new(ErrorCode::Unavailable, why)
}

pub(crate) fn not_theirs(owner: &str, member: &str) -> RemoteError {
    let why = format!("these galleries belong to {owner}, but {member} is signed in");
    RemoteError::new(ErrorCode::NeedsSetup, why)
}

fn begin_error(problem: Problem) -> RemoteError {
    match problem {
        Problem::Smug(e) => smug_begin_error(e),
        Problem::Person(why) | Problem::Gated(why) | Problem::Unconfirmed(why) => {
            RemoteError::new(ErrorCode::Unavailable, why)
        }
    }
}

fn match_or_create_album(
    albums: &[Album],
    gallery: &str,
    create: bool,
    client: &dyn SmugMug,
    ledger: &dyn Ledger,
    member: &str,
    stop: &AtomicBool,
) -> Result<Album, RemoteError> {
    let pending = ledger.unsettled_creations().map_err(|e| {
        let why = format!("couldn't read which creations are pending: {e}");
        RemoteError::new(ErrorCode::Unavailable, why)
    })?;
    // It might be the one that was created, and only the person can say.
    let settled = |album: &Album| {
        let mut pending = pending.iter().filter(|c| !c.folder);
        match pending.find(|c| c.name.trim() == album.name.trim()) {
            None => Ok(album.clone()),
            Some(creation) => Err(begin_error(galleries::unsettled(creation))),
        }
    };
    let by_url: Vec<&Album> = albums
        .iter()
        .filter(|a| urls_match(&a.url, gallery))
        .collect();
    if by_url.len() == 1 {
        return settled(by_url[0]);
    }
    if by_url.len() > 1 {
        return Err(ambiguous_error(gallery, &by_url));
    }

    let by_name: Vec<&Album> = albums.iter().filter(|a| a.name.trim() == gallery).collect();
    if by_name.len() == 1 {
        return settled(by_name[0]);
    }
    if by_name.len() > 1 {
        return Err(ambiguous_error(gallery, &by_name));
    }

    if looks_like_url(gallery) {
        return Err(RemoteError::new(
            ErrorCode::InvalidRequest,
            format!("no gallery found at {gallery}"),
        ));
    }
    if create {
        let top = client.top_folder(stop).map_err(smug_begin_error)?;
        let make = || client.create_gallery(&top, gallery, stop);
        let place = Place {
            parent: &top,
            name: gallery,
            folder: false,
            shown: gallery,
        };
        let gate = || {
            if stop.load(Ordering::SeqCst) {
                return Err(Problem::Smug(SmugError::Cancelled));
            }
            check_account(ledger, member)
                .map(|()| None)
                .map_err(|e| Problem::Smug(SmugError::Auth(e.message)))
        };
        let keep = |_: &Album, id| ledger.settle_creation(id, true);
        return galleries::claimed(ledger, place, member, gate, make, keep).map_err(begin_error);
    }
    Err(RemoteError::new(
        ErrorCode::InvalidRequest,
        format!(
            "no gallery named \"{gallery}\" — turn on Create gallery if missing, or check the name"
        ),
    ))
}

fn ambiguous_error(gallery: &str, matches: &[&Album]) -> RemoteError {
    let listed: Vec<String> = matches
        .iter()
        .map(|a| {
            if a.url.is_empty() {
                a.uri.clone()
            } else {
                a.url.clone()
            }
        })
        .collect();
    RemoteError::new(
        ErrorCode::InvalidRequest,
        format!(
            "more than one gallery is named \"{gallery}\" ({}); paste the gallery URL instead",
            listed.join(", ")
        ),
    )
}

fn looks_like_url(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

fn urls_match(album_url: &str, input: &str) -> bool {
    if !looks_like_url(input) || !looks_like_url(album_url) {
        return false;
    }
    normalize_url(album_url) == normalize_url(input)
}

fn normalize_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("HTTPS://"))
        .or_else(|| trimmed.strip_prefix("http://"))
        .or_else(|| trimmed.strip_prefix("HTTP://"))
        .unwrap_or(trimmed);
    match rest.split_once('/') {
        Some((host, path)) => format!("{}/{}", host.to_ascii_lowercase(), path),
        None => rest.to_ascii_lowercase(),
    }
}

fn smug_begin_error(err: SmugError) -> RemoteError {
    let code = match &err {
        SmugError::Auth(_) => ErrorCode::NeedsSetup,
        SmugError::Unreachable(_) | SmugError::Uncertain(_) => ErrorCode::Unavailable,
        SmugError::NotFound(_) | SmugError::Refused(_) => ErrorCode::InvalidRequest,
        SmugError::Cancelled => ErrorCode::Cancelled,
    };
    let msg = match &err {
        SmugError::Auth(why) if why.trim().is_empty() => {
            "sign in to SmugMug in Preferences > Extensions > SmugMug".into()
        }
        SmugError::Auth(why) => {
            format!("sign in to SmugMug in Preferences > Extensions > SmugMug ({why})")
        }
        other => other.to_string(),
    };
    RemoteError::new(code, msg)
}

/// Checks whether SmugMug accepts this file's format (JPEG, PNG, HEIC, GIF).
pub(crate) fn check_format(file_name: &str) -> Result<(), String> {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("jpg" | "jpeg" | "png" | "heic" | "gif") => Ok(()),
        Some(other) => Err(format!(
            "SmugMug doesn't accept {} files (use JPEG, PNG, HEIC or GIF)",
            other.to_ascii_uppercase()
        )),
        None => Err("SmugMug only accepts JPEG, PNG, HEIC or GIF files".into()),
    }
}

fn json_length(value: &impl serde::Serialize) -> usize {
    serde_json::to_string(value).map_or(usize::MAX, |json| json.len())
}

/// Packs delivery results inside `most` JSON bytes. Never drops an unsent file,
/// and never drops the short warning from any unconfirmed file (returns `None`
/// so the caller fails loudly instead).
pub(crate) fn pack_results(
    all: &BTreeMap<u32, FileOutcome>,
    most: usize,
    redactor: &Redactor,
) -> Option<Vec<FileResult>> {
    let shown = |text: &str| redactor.line(text, MAX_FILE_TEXT);
    let to_file_result = |index: u32, r: &FileOutcome| FileResult {
        index,
        result: r.result,
        message: r.message.as_deref().map(shown),
        remote_id: r.remote.as_ref().map(|i| shown(&i.uri)),
        url: r.remote.as_ref().and_then(|i| i.url.as_deref()).map(shown),
    };
    // 1. Keep all unsent files plus sent files that have a message, URL, or remote id.
    let full: Vec<FileResult> = all
        .iter()
        .filter(|(_, r)| r.result != Sent::Sent || r.message.is_some() || r.remote.is_some())
        .map(|(&index, r)| to_file_result(index, r))
        .collect();
    if json_length(&full) <= most {
        return Some(full);
    }

    // 2. Drop sent files (omitted files mean sent in the protocol).
    let unsent: Vec<(u32, &FileOutcome)> = all
        .iter()
        .filter(|(_, r)| r.result != Sent::Sent)
        .map(|(&index, r)| (index, r))
        .collect();
    let unsent_full: Vec<FileResult> = unsent
        .iter()
        .map(|&(index, r)| to_file_result(index, r))
        .collect();
    if json_length(&unsent_full) <= most {
        return Some(unsent_full);
    }

    // 3. Mandatory baseline: every unsent file's index & status, PLUS at least
    // `SHORT_UNCONFIRMED` on every unconfirmed file. If even this doesn't fit,
    // return `None` so the delivery fails loudly rather than dropping a warning.
    let mut files: Vec<FileResult> = unsent
        .iter()
        .map(|&(index, r)| FileResult {
            index,
            result: r.result,
            message: r.unconfirmed.then(|| SHORT_UNCONFIRMED.to_string()),
            remote_id: None,
            url: None,
        })
        .collect();
    let mut left = most.checked_sub(json_length(&files))?;

    // 3a. Upgrade unconfirmed files from the short warning to their full message while room remains.
    let short_len = json_length(&SHORT_UNCONFIRMED);
    for (file, (_, rec)) in files.iter_mut().zip(unsent.iter()) {
        if !rec.unconfirmed {
            continue;
        }
        let Some(msg) = rec.message.as_deref() else {
            continue;
        };
        let msg = shown(msg);
        let new_len = json_length(&msg);
        if new_len <= short_len {
            left += short_len - new_len;
            file.message = Some(msg);
        } else if let Some(rest) = left.checked_sub(new_len - short_len) {
            left = rest;
            file.message = Some(msg);
        }
    }

    // 3b. Fill messages on ordinary unsent files while room remains.
    for (file, (_, rec)) in files.iter_mut().zip(unsent.iter()) {
        if rec.unconfirmed {
            continue;
        }
        let Some(msg) = rec.message.as_deref() else {
            continue;
        };
        let msg = shown(msg);
        let Some(rest) = left.checked_sub(json_length(&msg) + "\"message\":,".len()) else {
            break;
        };
        left = rest;
        file.message = Some(msg);
    }
    Some(files)
}

fn unknown(id: &str) -> RemoteError {
    RemoteError::new(
        ErrorCode::InvalidRequest,
        format!("no delivery {id} has begun"),
    )
}
