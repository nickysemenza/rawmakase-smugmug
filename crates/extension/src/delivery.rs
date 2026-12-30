//! Export destination implementation: queues exported files immediately and
//! uploads or replaces them on background worker threads.
use crate::{LedgerFactory, SmugFactory, one_line, read_api_key, redact};
use contract::{Album, ApiKey, Ledger, PublishedCopy, RemoteImage, SmugError, SmugMug};
use rawmakase_extension::protocol::MAX_LINE;
use rawmakase_extension::protocol::method::{
    ExportBegin, ExportEnd, ExportEnded, ExportFile, FileResult, MAX_DELIVERY_TEXT, MAX_FILE_TEXT,
    Sent,
};
use rawmakase_extension::{Context, ErrorCode, ExportDestination, RemoteError};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const OPTION_ACTION: &str = "action";
const OPTION_GALLERY: &str = "gallery";
const OPTION_CREATE_GALLERY: &str = "create-gallery";

const ACTION_UPDATE: &str = "Update published";
const ACTION_ADD: &str = "Add to gallery";

/// Maximum concurrent uploads/replacements per delivery.
const THREADS: usize = 3;
/// Consecutive `SmugError::Unreachable` failures before halting remaining files.
const UNREACHABLE_LIMIT: usize = 3;
/// Poll interval in `export.end` for cancellation.
const LOOK: Duration = Duration::from_millis(50);
/// Keep-alive progress cadence while no file finishes (well under 2 min timeout).
const NEWS: Duration = Duration::from_secs(15);
/// Byte budget for `ExportEnded::files` inside a single protocol line.
const RESULTS_BUDGET: usize = MAX_LINE - 4096;

/// Export destination serving `dev.nickysemenza.smugmug/smugmug`.
pub(crate) struct Destination {
    smugmug: SmugFactory,
    ledger: LedgerFactory,
    image_locks: Arc<ImageLocks>,
    open: BTreeMap<String, Delivery>,
}

impl Destination {
    pub(crate) fn new(smugmug: SmugFactory, ledger: LedgerFactory) -> Self {
        Self {
            smugmug,
            ledger,
            image_locks: Arc::new(ImageLocks::default()),
            open: BTreeMap::new(),
        }
    }
}

#[derive(Clone)]
enum Action {
    UpdatePublished,
    AddToGallery(Album),
}

struct Delivery {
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
    client: Arc<dyn SmugMug>,
    ledger: Arc<dyn Ledger>,
    image_locks: Arc<ImageLocks>,
    originals_dir: PathBuf,
    api_secret: String,
    state: Mutex<State>,
    changed: Condvar,
    stop: AtomicBool,
}

#[derive(Clone)]
pub(crate) struct RecordedResult {
    result: Sent,
    message: Option<String>,
    remote_id: Option<String>,
    url: Option<String>,
}

#[cfg(test)]
pub(crate) fn test_recorded(
    result: Sent,
    message: Option<String>,
    remote_id: Option<String>,
    url: Option<String>,
) -> RecordedResult {
    RecordedResult {
        result,
        message,
        remote_id,
        url,
    }
}

#[derive(Default)]
struct State {
    waiting: VecDeque<ExportFile>,
    working: usize,
    done: usize,
    results: BTreeMap<u32, RecordedResult>,
    unreachable_streak: usize,
    closed: bool,
    /// Set after `SmugError::Auth` or `UNREACHABLE_LIMIT` consecutive `Unreachable`.
    halted: Option<String>,
}

/// Ensures work targeting the same remote SmugMug image URI never overlaps.
#[derive(Default)]
struct ImageLocks {
    in_use: Mutex<BTreeSet<String>>,
    changed: Condvar,
}

struct ImageLockGuard {
    locks: Arc<ImageLocks>,
    image: String,
}

impl Drop for ImageLockGuard {
    fn drop(&mut self) {
        let mut in_use = self.locks.in_use.lock().unwrap_or_else(|e| e.into_inner());
        in_use.remove(&self.image);
        self.locks.changed.notify_all();
    }
}

impl ImageLocks {
    fn acquire(self: &Arc<Self>, image: &str, stop: &AtomicBool) -> Option<ImageLockGuard> {
        let mut in_use = self.in_use.lock().unwrap_or_else(|e| e.into_inner());
        while in_use.contains(image) {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            in_use = self
                .changed
                .wait_timeout(in_use, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        in_use.insert(image.to_string());
        Some(ImageLockGuard {
            locks: self.clone(),
            image: image.to_string(),
        })
    }
}

enum FileOutcome {
    Done(RecordedResult),
    Auth(String),
    Unreachable(String),
    Cancelled,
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

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn clean(&self, text: &str) -> String {
        redact(text, &[&self.api_secret])
    }

    fn is_halted(&self) -> Option<String> {
        self.lock().halted.clone()
    }

    fn note_error_streak(&self, err: &SmugError) {
        let mut state = self.lock();
        match err {
            SmugError::Auth(_) => {
                let why = self.clean(&err.to_string());
                state.halted.get_or_insert(why);
            }
            SmugError::Unreachable(_) => {
                state.unreachable_streak += 1;
                if state.unreachable_streak >= UNREACHABLE_LIMIT {
                    let why = self.clean(&err.to_string());
                    state.halted.get_or_insert(why);
                }
            }
            _ => {
                state.unreachable_streak = 0;
            }
        }
    }

    fn reset_unreachable(&self) {
        self.lock().unreachable_streak = 0;
    }

    fn work(&self) {
        let mut state = self.lock();
        while !self.stopped() {
            let Some(file) = state.waiting.pop_front() else {
                if state.closed {
                    return;
                }
                state = self.wait(state, LOOK);
                continue;
            };
            let outcome = match &state.halted {
                Some(why) => FileOutcome::Done(RecordedResult {
                    result: Sent::Failed,
                    message: Some(why.clone()),
                    remote_id: None,
                    url: None,
                }),
                None => {
                    state.working += 1;
                    drop(state);
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.process_file(&file)
                    }))
                    .unwrap_or_else(|_| {
                        FileOutcome::Done(RecordedResult {
                            result: Sent::Failed,
                            message: Some("the upload stopped unexpectedly".into()),
                            remote_id: None,
                            url: None,
                        })
                    });
                    state = self.lock();
                    state.working -= 1;
                    outcome
                }
            };
            state.done += 1;
            match outcome {
                FileOutcome::Done(recorded) => {
                    state.results.insert(file.index, recorded);
                }
                FileOutcome::Auth(why) => {
                    state.halted.get_or_insert_with(|| why.clone());
                    state.results.insert(
                        file.index,
                        RecordedResult {
                            result: Sent::Failed,
                            message: Some(why),
                            remote_id: None,
                            url: None,
                        },
                    );
                }
                FileOutcome::Unreachable(why) => {
                    state.unreachable_streak += 1;
                    if state.unreachable_streak >= UNREACHABLE_LIMIT {
                        state.halted.get_or_insert_with(|| why.clone());
                    }
                    state.results.insert(
                        file.index,
                        RecordedResult {
                            result: Sent::Failed,
                            message: Some(why),
                            remote_id: None,
                            url: None,
                        },
                    );
                }
                FileOutcome::Cancelled => {
                    state.results.insert(
                        file.index,
                        RecordedResult {
                            result: Sent::Skipped,
                            message: Some("stopped".into()),
                            remote_id: None,
                            url: None,
                        },
                    );
                }
            }
            self.changed.notify_all();
        }
    }

    fn process_file(&self, file: &ExportFile) -> FileOutcome {
        match &self.action {
            Action::UpdatePublished => self.update_published(file),
            Action::AddToGallery(album) => self.add_to_gallery(album, file),
        }
    }

    fn update_published(&self, file: &ExportFile) -> FileOutcome {
        let Some(uuid) = file.photo_uuid.as_deref() else {
            return FileOutcome::Done(RecordedResult {
                result: Sent::Skipped,
                message: Some("photo has no catalog ID".into()),
                remote_id: None,
                url: None,
            });
        };
        let copies = match self.ledger.copies_of(uuid) {
            Ok(copies) => copies,
            Err(e) => {
                return FileOutcome::Done(RecordedResult {
                    result: Sent::Failed,
                    message: Some(self.clean(&format!("couldn't read ledger: {e}"))),
                    remote_id: None,
                    url: None,
                });
            }
        };
        if copies.is_empty() {
            return FileOutcome::Done(RecordedResult {
                result: Sent::Skipped,
                message: Some("not published yet".into()),
                remote_id: None,
                url: None,
            });
        }
        self.replace_copies(&copies, &file.path)
    }

    fn add_to_gallery(&self, album: &Album, file: &ExportFile) -> FileOutcome {
        if let Some(uuid) = file.photo_uuid.as_deref() {
            let copies = match self.ledger.copies_of(uuid) {
                Ok(copies) => copies,
                Err(e) => {
                    return FileOutcome::Done(RecordedResult {
                        result: Sent::Failed,
                        message: Some(self.clean(&format!("couldn't read ledger: {e}"))),
                        remote_id: None,
                        url: None,
                    });
                }
            };
            let existing: Vec<PublishedCopy> = copies
                .into_iter()
                .filter(|c| c.album == album.uri)
                .collect();
            if !existing.is_empty() {
                return self.replace_copies(&existing, &file.path);
            }
        }

        if self.stopped() {
            return FileOutcome::Cancelled;
        }
        let remote = match self.client.upload(&album.uri, &file.path, &self.stop) {
            Ok(remote) => {
                self.reset_unreachable();
                remote
            }
            Err(SmugError::Cancelled) => return FileOutcome::Cancelled,
            Err(e @ SmugError::Auth(_)) => return FileOutcome::Auth(self.clean(&e.to_string())),
            Err(e @ SmugError::Unreachable(_)) => {
                return FileOutcome::Unreachable(self.clean(&e.to_string()));
            }
            Err(e) => {
                self.reset_unreachable();
                return FileOutcome::Done(RecordedResult {
                    result: Sent::Failed,
                    message: Some(self.clean(&e.to_string())),
                    remote_id: None,
                    url: None,
                });
            }
        };

        if let Some(uuid) = file.photo_uuid.as_deref() {
            let copy = PublishedCopy {
                photo_uuid: uuid.to_string(),
                album: album.uri.clone(),
                image: remote.uri.clone(),
                url: remote.url.clone(),
            };
            if let Err(e) = self.ledger.record(&copy) {
                let where_url = remote.url.as_deref().unwrap_or(&remote.uri);
                let msg = self.clean(&format!(
                    "uploaded ({where_url}) but failed to record in ledger: {e}"
                ));
                return FileOutcome::Done(RecordedResult {
                    result: Sent::Failed,
                    message: Some(msg),
                    remote_id: Some(remote.uri),
                    url: remote.url,
                });
            }
        }

        FileOutcome::Done(RecordedResult {
            result: Sent::Sent,
            message: None,
            remote_id: Some(remote.uri),
            url: remote.url,
        })
    }

    /// Replaces every copy in `copies` sequentially, reporting partial success
    /// honestly when a photo lives in multiple galleries.
    fn replace_copies(&self, copies: &[PublishedCopy], file_path: &Path) -> FileOutcome {
        let total = copies.len();
        let mut updated = 0usize;
        let mut last_remote: Option<RemoteImage> = None;
        let mut first_error: Option<String> = None;
        let mut fatal_auth: Option<String> = None;

        for copy in copies {
            if self.stopped() {
                if updated == 0 {
                    return FileOutcome::Cancelled;
                }
                first_error.get_or_insert_with(|| "stopped".into());
                break;
            }
            if let Some(why) = self.is_halted() {
                first_error.get_or_insert(why);
                break;
            }

            match self.replace_one(copy, file_path) {
                Ok(remote) => {
                    self.reset_unreachable();
                    updated += 1;
                    last_remote = Some(remote);
                }
                Err(ReplaceErr::Cancelled) => {
                    if updated == 0 {
                        return FileOutcome::Cancelled;
                    }
                    first_error.get_or_insert_with(|| "stopped".into());
                    break;
                }
                Err(ReplaceErr::Smug(err)) => {
                    let msg = self.clean(&err.to_string());
                    self.note_error_streak(&err);
                    if matches!(err, SmugError::Auth(_)) {
                        fatal_auth = Some(msg.clone());
                    }
                    first_error.get_or_insert(msg);
                    if fatal_auth.is_some() || self.is_halted().is_some() {
                        break;
                    }
                }
                Err(ReplaceErr::Other(msg)) => {
                    self.reset_unreachable();
                    first_error.get_or_insert(msg);
                }
            }
        }

        if updated == total {
            let remote = (total == 1).then_some(last_remote).flatten();
            return FileOutcome::Done(RecordedResult {
                result: Sent::Sent,
                message: None,
                remote_id: remote.as_ref().map(|r| r.uri.clone()),
                url: remote.and_then(|r| r.url),
            });
        }

        let why = first_error
            .or(fatal_auth)
            .unwrap_or_else(|| "replacement failed".into());
        let message = if total > 1 && updated > 0 {
            format!("updated {updated} of {total} galleries; {why}")
        } else {
            why
        };
        FileOutcome::Done(RecordedResult {
            result: Sent::Failed,
            message: Some(message),
            remote_id: None,
            url: None,
        })
    }

    /// Strict order: save_original -> begin_replacement -> replace -> finish_replacement.
    fn replace_one(
        &self,
        copy: &PublishedCopy,
        file_path: &Path,
    ) -> Result<RemoteImage, ReplaceErr> {
        let Some(_guard) = self.image_locks.acquire(&copy.image, &self.stop) else {
            return Err(ReplaceErr::Cancelled);
        };
        if self.stopped() {
            return Err(ReplaceErr::Cancelled);
        }
        if let Err(e) = std::fs::create_dir_all(&self.originals_dir) {
            return Err(ReplaceErr::Other(
                self.clean(&format!("couldn't create originals backup folder: {e}")),
            ));
        }

        let backup = self
            .client
            .save_original(&copy.image, &self.originals_dir, &self.stop)
            .map_err(|e| match e {
                SmugError::Cancelled => ReplaceErr::Cancelled,
                other => ReplaceErr::Smug(other),
            })?;

        let replacement = self
            .ledger
            .begin_replacement(&copy.image, &backup)
            .map_err(|e| {
                ReplaceErr::Other(self.clean(&format!("couldn't record replacement backup: {e}")))
            })?;

        let remote = self
            .client
            .replace(&copy.image, file_path, &self.stop)
            .map_err(|e| match e {
                SmugError::Cancelled => ReplaceErr::Cancelled,
                other => ReplaceErr::Smug(other),
            })?;

        // A different image would leave the record pointing at the old one.
        if remote.uri != copy.image {
            return Err(ReplaceErr::Other(self.clean(&format!(
                "SmugMug answered with a different image ({}) than the one replaced ({}), check the gallery",
                remote.uri, copy.image
            ))));
        }

        self.ledger
            .finish_replacement(replacement.id)
            .map_err(|e| {
                let where_url = remote
                    .url
                    .as_deref()
                    .or(copy.url.as_deref())
                    .unwrap_or(&remote.uri);
                ReplaceErr::Other(self.clean(&format!(
                    "replaced on SmugMug ({where_url}) but failed to finish ledger record: {e}"
                )))
            })?;

        Ok(remote)
    }
}

enum ReplaceErr {
    Cancelled,
    Smug(SmugError),
    Other(String),
}

impl ExportDestination for Destination {
    fn begin(&mut self, cx: &Context, begin: ExportBegin) -> Result<(), RemoteError> {
        let api_key = read_api_key(cx.settings())?;
        let client =
            (self.smugmug)(cx.data_dir(), &api_key).map_err(|e| smug_begin_error(&e, &api_key))?;
        let ledger = (self.ledger)(cx.data_dir()).map_err(|e| {
            RemoteError::new(
                ErrorCode::Unavailable,
                redact(&format!("couldn't open ledger: {e}"), &[&api_key.secret]),
            )
        })?;

        let action = resolve_action(&begin, &*client, &api_key)?;
        let shared = Arc::new(Shared {
            action,
            client,
            ledger,
            image_locks: self.image_locks.clone(),
            originals_dir: cx.data_dir().join("originals"),
            api_secret: api_key.secret,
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

    fn file(&mut self, _: &Context, file: ExportFile) -> Result<(), RemoteError> {
        let delivery = self
            .open
            .get_mut(&file.delivery)
            .ok_or_else(|| unknown(&file.delivery))?;

        if let Some(uuid) = file.photo_uuid.as_deref()
            && !delivery.seen_photos.insert(uuid.to_string())
        {
            let mut state = delivery.shared.lock();
            state.done += 1;
            state.results.insert(
                file.index,
                RecordedResult {
                    result: Sent::Skipped,
                    message: Some("another file for this photo is already in this export".into()),
                    remote_id: None,
                    url: None,
                },
            );
            drop(state);
            delivery.shared.changed.notify_all();
            return Ok(());
        }

        if matches!(delivery.shared.action, Action::UpdatePublished) && file.photo_uuid.is_none() {
            let mut state = delivery.shared.lock();
            state.done += 1;
            state.results.insert(
                file.index,
                RecordedResult {
                    result: Sent::Skipped,
                    message: Some("photo has no catalog ID".into()),
                    remote_id: None,
                    url: None,
                },
            );
            drop(state);
            delivery.shared.changed.notify_all();
            return Ok(());
        }

        if let Err(why) = check_format(&file.name) {
            let mut state = delivery.shared.lock();
            state.done += 1;
            state.results.insert(
                file.index,
                RecordedResult {
                    result: Sent::Failed,
                    message: Some(why),
                    remote_id: None,
                    url: None,
                },
            );
            drop(state);
            delivery.shared.changed.notify_all();
            return Ok(());
        }

        let mut state = delivery.shared.lock();
        state.waiting.push_back(file);
        drop(state);
        delivery.shared.changed.notify_all();
        Ok(())
    }

    fn end(&mut self, cx: &Context, end: ExportEnd) -> Result<ExportEnded, RemoteError> {
        let delivery = self
            .open
            .remove(&end.delivery)
            .ok_or_else(|| unknown(&end.delivery))?;
        let shared = delivery.shared.clone();
        let mut state = shared.lock();
        state.closed = true;
        if end.cancelled {
            for file in std::mem::take(&mut state.waiting) {
                state.done += 1;
                state.results.insert(
                    file.index,
                    RecordedResult {
                        result: Sent::Skipped,
                        message: Some("the export was cancelled".into()),
                        remote_id: None,
                        url: None,
                    },
                );
            }
        }
        shared.changed.notify_all();

        let total = end.files as usize;
        let mut told: Option<(usize, Instant)> = None;
        while !state.waiting.is_empty() || state.working > 0 {
            if cx.is_cancelled() {
                drop(state);
                drop(delivery);
                return Err(RemoteError::new(ErrorCode::Cancelled, "upload stopped"));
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
        if cx.is_cancelled() {
            drop(state);
            drop(delivery);
            return Err(RemoteError::new(ErrorCode::Cancelled, "upload stopped"));
        }

        let sent = state
            .results
            .values()
            .filter(|r| r.result == Sent::Sent)
            .count();
        let Some(files) = pack_results(&state.results, RESULTS_BUDGET) else {
            let unsent = total.saturating_sub(sent);
            let first = state
                .results
                .values()
                .find(|r| r.result != Sent::Sent)
                .and_then(|r| r.message.as_deref())
                .unwrap_or("");
            let error = RemoteError::new(
                ErrorCode::TooLarge,
                format!("{unsent} of {total} files weren't sent: {first}"),
            );
            drop(state);
            drop(delivery);
            return Err(error);
        };
        drop(state);

        let (message, location) = match &shared.action {
            Action::UpdatePublished => (
                (sent > 0).then(|| one_line("Updated on SmugMug", MAX_DELIVERY_TEXT)),
                None,
            ),
            Action::AddToGallery(album) => (
                (sent > 0)
                    .then(|| one_line(&format!("Uploaded to {}", album.name), MAX_DELIVERY_TEXT)),
                (sent > 0 && !album.url.is_empty())
                    .then(|| one_line(&album.url, MAX_DELIVERY_TEXT)),
            ),
        };
        Ok(ExportEnded {
            files,
            message,
            location,
        })
    }

    fn stopped(&mut self, delivery: &str) {
        self.open.remove(delivery);
    }
}

fn resolve_action(
    begin: &ExportBegin,
    client: &dyn SmugMug,
    api_key: &ApiKey,
) -> Result<Action, RemoteError> {
    let action = begin.option_str(OPTION_ACTION).unwrap_or(ACTION_UPDATE);
    match action {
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
            let albums = client.albums().map_err(|e| smug_begin_error(&e, api_key))?;
            let album = match_or_create_album(&albums, gallery, create, client, api_key)?;
            Ok(Action::AddToGallery(album))
        }
        other => Err(RemoteError::new(
            ErrorCode::InvalidRequest,
            format!("unknown action {other:?}"),
        )),
    }
}

fn match_or_create_album(
    albums: &[Album],
    gallery: &str,
    create: bool,
    client: &dyn SmugMug,
    api_key: &ApiKey,
) -> Result<Album, RemoteError> {
    let by_url: Vec<&Album> = albums
        .iter()
        .filter(|a| urls_match(&a.url, gallery))
        .collect();
    if by_url.len() == 1 {
        return Ok(by_url[0].clone());
    }
    if by_url.len() > 1 {
        return Err(ambiguous_error(gallery, &by_url));
    }

    let by_name: Vec<&Album> = albums.iter().filter(|a| a.name == gallery).collect();
    if by_name.len() == 1 {
        return Ok(by_name[0].clone());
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
        return client
            .create_album(gallery)
            .map_err(|e| smug_begin_error(&e, api_key));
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

fn smug_begin_error(err: &SmugError, api_key: &ApiKey) -> RemoteError {
    let code = match err {
        SmugError::Auth(_) => ErrorCode::NeedsSetup,
        SmugError::Unreachable(_) | SmugError::Uncertain(_) => ErrorCode::Unavailable,
        SmugError::NotFound(_) | SmugError::Refused(_) => ErrorCode::InvalidRequest,
        SmugError::Cancelled => ErrorCode::Cancelled,
    };
    let msg = match err {
        SmugError::Auth(why) if why.trim().is_empty() => {
            "sign in to SmugMug in Preferences > Extensions > SmugMug".into()
        }
        SmugError::Auth(why) => {
            format!("sign in to SmugMug in Preferences > Extensions > SmugMug ({why})")
        }
        other => other.to_string(),
    };
    RemoteError::new(code, redact(&msg, &[&api_key.secret]))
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

fn to_file_result(index: u32, r: &RecordedResult) -> FileResult {
    FileResult {
        index,
        result: r.result,
        message: r.message.as_deref().map(|m| one_line(m, MAX_FILE_TEXT)),
        remote_id: r.remote_id.as_deref().map(|s| one_line(s, MAX_FILE_TEXT)),
        url: r.url.as_deref().map(|s| one_line(s, MAX_FILE_TEXT)),
    }
}

/// Packs delivery results inside `most` JSON bytes while never dropping an unsent file.
pub(crate) fn pack_results(
    all: &BTreeMap<u32, RecordedResult>,
    most: usize,
) -> Option<Vec<FileResult>> {
    // 1. Try keeping all unsent files plus sent files that have a URL or remote id.
    let full: Vec<FileResult> = all
        .iter()
        .filter(|(_, r)| r.result != Sent::Sent || r.url.is_some() || r.remote_id.is_some())
        .map(|(&index, r)| to_file_result(index, r))
        .collect();
    if json_length(&full) <= most {
        return Some(full);
    }

    // 2. Drop sent files (omitted files mean sent in the protocol).
    let unsent: Vec<(u32, &RecordedResult)> = all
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

    // 3. Keep every unsent file's index and status, filling messages while room remains.
    let mut files: Vec<FileResult> = unsent
        .iter()
        .map(|&(index, r)| FileResult {
            index,
            result: r.result,
            message: None,
            remote_id: None,
            url: None,
        })
        .collect();
    let mut left = most.checked_sub(json_length(&files))?;
    for (file, (_, rec)) in files.iter_mut().zip(unsent.iter()) {
        let Some(msg) = rec.message.as_deref() else {
            continue;
        };
        let msg = one_line(msg, MAX_FILE_TEXT);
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
