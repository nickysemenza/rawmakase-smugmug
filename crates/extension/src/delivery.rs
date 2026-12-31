//! Export destination implementation: queues exported files immediately and
//! uploads or replaces them on background worker threads.
use crate::locks::{KeyedLocks, LockKey, ProcessLock};
use crate::settle::{Clock, SettleOutcome, settle_one};
use crate::{
    LedgerFactory, SmugFactory, collect_secrets, file_md5, one_line, read_api_key, redact_all,
};
use contract::{
    Album, Claim, FoundImage, Ledger, LedgerError, PublishedCopy, RemoteImage, SendKind, Sending,
    SmugError, SmugMug,
};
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
/// Mandatory short warning preserved for every unconfirmed file under compaction.
const SHORT_UNCONFIRMED: &str = "unconfirmed, check the gallery";
const CLAIM_CHANGED_MSG: &str = "the record changed, export again";
/// Brief retry delays when SmugMug accepted a send but ledger finish fails transiently.
const FINISH_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(25), Duration::from_millis(75)];

/// Export destination serving `dev.nickysemenza.smugmug/smugmug`.
pub(crate) struct Destination {
    smugmug: SmugFactory,
    ledger: LedgerFactory,
    process_lock: Arc<ProcessLock>,
    keyed_locks: Arc<KeyedLocks>,
    clock: Clock,
    open: BTreeMap<String, Delivery>,
}

impl Destination {
    pub(crate) fn new(
        smugmug: SmugFactory,
        ledger: LedgerFactory,
        process_lock: Arc<ProcessLock>,
        keyed_locks: Arc<KeyedLocks>,
        clock: Clock,
    ) -> Self {
        Self {
            smugmug,
            ledger,
            process_lock,
            keyed_locks,
            clock,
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

/// Per-delivery gallery image listing, fetched at most once and kept current
/// with this delivery's own uploads.
#[derive(Default)]
struct GalleryCache {
    state: Mutex<GalleryCacheState>,
    ready: Condvar,
}

#[derive(Default)]
enum GalleryCacheState {
    #[default]
    Empty,
    Loading,
    Loaded(Vec<FoundImage>),
}

impl GalleryCache {
    fn snapshot(
        &self,
        album_uri: &str,
        client: &dyn SmugMug,
        stop: &AtomicBool,
    ) -> Result<Vec<FoundImage>, SmugError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*state {
                GalleryCacheState::Loaded(images) => return Ok(images.clone()),
                GalleryCacheState::Loading => {
                    if stop.load(Ordering::Relaxed) {
                        return Err(SmugError::Cancelled);
                    }
                    state = self
                        .ready
                        .wait_timeout(state, Duration::from_millis(25))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                GalleryCacheState::Empty => {
                    *state = GalleryCacheState::Loading;
                    drop(state);
                    struct ResetOnPanic<'a>(&'a GalleryCache, bool);
                    impl Drop for ResetOnPanic<'_> {
                        fn drop(&mut self) {
                            if self.1 {
                                let mut s = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                                if matches!(*s, GalleryCacheState::Loading) {
                                    *s = GalleryCacheState::Empty;
                                    self.0.ready.notify_all();
                                }
                            }
                        }
                    }
                    let mut guard = ResetOnPanic(self, true);
                    let fetched = client.album_images(album_uri, stop);
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.1 = false;
                    match fetched {
                        Ok(images) => {
                            *state = GalleryCacheState::Loaded(images.clone());
                            self.ready.notify_all();
                            return Ok(images);
                        }
                        Err(err) => {
                            *state = GalleryCacheState::Empty;
                            self.ready.notify_all();
                            return Err(err);
                        }
                    }
                }
            }
        }
    }

    fn note_uploaded(&self, image: RemoteImage, md5: String) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let GalleryCacheState::Loaded(images) = &mut *state {
            images.push(FoundImage {
                image,
                md5,
                processing: false,
            });
        }
    }
}

struct Shared {
    action: Action,
    client: Arc<dyn SmugMug>,
    ledger: Arc<dyn Ledger>,
    process_lock: Arc<ProcessLock>,
    keyed_locks: Arc<KeyedLocks>,
    clock: Clock,
    data_dir: PathBuf,
    originals_dir: PathBuf,
    secrets: Vec<String>,
    gallery_cache: GalleryCache,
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
    unconfirmed: bool,
}

#[cfg(test)]
pub(crate) fn test_recorded(
    result: Sent,
    message: Option<String>,
    remote_id: Option<String>,
    url: Option<String>,
    unconfirmed: bool,
) -> RecordedResult {
    RecordedResult {
        result,
        message,
        remote_id,
        url,
        unconfirmed,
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

enum FileOutcome {
    Done(RecordedResult),
    Auth { msg: String, unconfirmed: bool },
    Unreachable { msg: String, unconfirmed: bool },
    Cancelled,
}

enum ReplaceDone {
    Replaced(RemoteImage),
    UpToDate,
}

enum ReplaceErr {
    Cancelled,
    Smug { err: SmugError, unconfirmed: bool },
    Unconfirmed(String),
    Ordinary(String),
}

fn should_abandon(err: &SmugError) -> bool {
    matches!(
        err,
        SmugError::Refused(_)
            | SmugError::NotFound(_)
            | SmugError::Auth(_)
            | SmugError::Unreachable(_)
            | SmugError::Cancelled
    )
}

fn retry_finish(mut op: impl FnMut() -> Result<(), LedgerError>) -> Result<(), LedgerError> {
    let mut last_err = match op() {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    for delay in FINISH_RETRY_DELAYS {
        std::thread::sleep(delay);
        match op() {
            Ok(()) => return Ok(()),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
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
        redact_all(text, &self.secrets)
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
                    unconfirmed: false,
                }),
                None => {
                    state.working += 1;
                    drop(state);
                    // A panic leaves any claimed send unsettled and marks it unconfirmed.
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.process_file(&file)
                    }))
                    .unwrap_or_else(|_| {
                        FileOutcome::Done(RecordedResult {
                            result: Sent::Failed,
                            message: Some(
                                "unconfirmed, the upload stopped unexpectedly — check the gallery"
                                    .into(),
                            ),
                            remote_id: None,
                            url: None,
                            unconfirmed: true,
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
                FileOutcome::Auth { msg, unconfirmed } => {
                    state.halted.get_or_insert_with(|| msg.clone());
                    state.results.insert(
                        file.index,
                        RecordedResult {
                            result: Sent::Failed,
                            message: Some(msg),
                            remote_id: None,
                            url: None,
                            unconfirmed,
                        },
                    );
                }
                FileOutcome::Unreachable { msg, unconfirmed } => {
                    state.unreachable_streak += 1;
                    if state.unreachable_streak >= UNREACHABLE_LIMIT {
                        state.halted.get_or_insert_with(|| msg.clone());
                    }
                    state.results.insert(
                        file.index,
                        RecordedResult {
                            result: Sent::Failed,
                            message: Some(msg),
                            remote_id: None,
                            url: None,
                            unconfirmed,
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
                            unconfirmed: false,
                        },
                    );
                }
            }
            self.changed.notify_all();
        }
    }

    fn process_file(&self, file: &ExportFile) -> FileOutcome {
        let _proc_lock = match self.process_lock.acquire(&self.data_dir) {
            Ok(guard) => guard,
            Err(why) => {
                return FileOutcome::Done(RecordedResult {
                    result: Sent::Failed,
                    message: Some(self.clean(&why)),
                    remote_id: None,
                    url: None,
                    unconfirmed: false,
                });
            }
        };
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
                unconfirmed: false,
            });
        };

        // Check for any unsettled upload of this photo in ANY gallery: settle
        // what can be confirmed; any that remain unsettled make this file's
        // result unconfirmed even if other published copies update cleanly.
        let (extra_unconfirmed, extra_msg) = match self.settle_photo_uploads(uuid) {
            Ok(res) => res,
            Err(outcome) => return outcome,
        };

        let copies = match self.ledger.copies_of(uuid) {
            Ok(copies) => copies,
            Err(e) => {
                return FileOutcome::Done(RecordedResult {
                    result: Sent::Failed,
                    message: Some(self.clean(&format!("couldn't read ledger: {e}"))),
                    remote_id: None,
                    url: None,
                    unconfirmed: extra_unconfirmed > 0,
                });
            }
        };
        if copies.is_empty() {
            if extra_unconfirmed > 0 {
                return FileOutcome::Done(RecordedResult {
                    result: Sent::Failed,
                    message: Some(extra_msg.unwrap_or_else(|| SHORT_UNCONFIRMED.into())),
                    remote_id: None,
                    url: None,
                    unconfirmed: true,
                });
            }
            return FileOutcome::Done(RecordedResult {
                result: Sent::Skipped,
                message: Some("not published yet".into()),
                remote_id: None,
                url: None,
                unconfirmed: false,
            });
        }
        self.replace_copies(&copies, &file.path, None, extra_unconfirmed, extra_msg)
    }

    fn settle_photo_uploads(
        &self,
        photo_uuid: &str,
    ) -> Result<(usize, Option<String>), FileOutcome> {
        let unsettled = self.ledger.unsettled().map_err(|e| {
            FileOutcome::Done(RecordedResult {
                result: Sent::Failed,
                message: Some(self.clean(&format!(
                    "unconfirmed, couldn't read unconfirmed sends from ledger: {e}"
                ))),
                remote_id: None,
                url: None,
                unconfirmed: true,
            })
        })?;
        let mut unconfirmed_count = 0usize;
        let mut first_msg: Option<String> = None;
        for sending in unsettled {
            if sending.photo_uuid != photo_uuid {
                continue;
            }
            let SendKind::Upload { album } = &sending.what else {
                continue;
            };
            let Some(_key_guard) = self.keyed_locks.acquire(
                LockKey::PhotoAlbum(photo_uuid.to_string(), album.clone()),
                &self.stop,
            ) else {
                return Err(FileOutcome::Cancelled);
            };
            match self.run_settle_upload(&sending, None) {
                Ok(()) => {}
                Err(SettleFileErr::Cancelled) => return Err(FileOutcome::Cancelled),
                Err(SettleFileErr::Auth(msg)) => {
                    return Err(FileOutcome::Auth {
                        msg,
                        unconfirmed: true,
                    });
                }
                Err(SettleFileErr::Unreachable(msg)) => {
                    self.note_error_streak(&SmugError::Unreachable(String::new()));
                    unconfirmed_count += 1;
                    first_msg.get_or_insert(msg);
                }
                Err(SettleFileErr::Unconfirmed(msg)) => {
                    unconfirmed_count += 1;
                    first_msg.get_or_insert(msg);
                }
            }
        }
        Ok((unconfirmed_count, first_msg))
    }

    fn add_to_gallery(&self, album: &Album, file: &ExportFile) -> FileOutcome {
        let Some(uuid) = file.photo_uuid.as_deref() else {
            return FileOutcome::Done(RecordedResult {
                result: Sent::Failed,
                message: Some(
                    "photo has no catalog ID (can't be recorded, so it could be published twice)"
                        .into(),
                ),
                remote_id: None,
                url: None,
                unconfirmed: false,
            });
        };

        // Hold the in-process photo+album lock through settle + pre-check + claim + upload + finish.
        let Some(pa_guard) = self.keyed_locks.acquire(
            LockKey::PhotoAlbum(uuid.to_string(), album.uri.clone()),
            &self.stop,
        ) else {
            return FileOutcome::Cancelled;
        };

        // 1. Settle any unsettled upload for this photo and gallery first.
        if let Err(outcome) = self.settle_for_upload(uuid, album) {
            return outcome;
        }

        let copies = match self.ledger.copies_of(uuid) {
            Ok(copies) => copies,
            Err(e) => {
                return FileOutcome::Done(RecordedResult {
                    result: Sent::Failed,
                    message: Some(self.clean(&format!("couldn't read ledger: {e}"))),
                    remote_id: None,
                    url: None,
                    unconfirmed: false,
                });
            }
        };
        let existing: Vec<PublishedCopy> = copies
            .into_iter()
            .filter(|c| c.album == album.uri)
            .collect();
        if !existing.is_empty() {
            // Release photo+album lock before taking per-image locks in replace_copies.
            drop(pa_guard);
            return self.replace_copies(&existing, &file.path, Some(&album.name), 0, None);
        }

        if self.stopped() {
            return FileOutcome::Cancelled;
        }

        // 2. Stream export file MD5.
        let md5 = match file_md5(&file.path) {
            Ok(md5) => md5,
            Err(e) => {
                return FileOutcome::Done(RecordedResult {
                    result: Sent::Failed,
                    message: Some(self.clean(&format!("couldn't read exported file: {e}"))),
                    remote_id: None,
                    url: None,
                    unconfirmed: false,
                });
            }
        };

        // 3. Refuse if an unsettled upload with the same gallery + MD5 exists under another photo UUID.
        if let Err(outcome) = self.check_cross_uuid_unsettled(uuid, album, &md5) {
            return outcome;
        }

        // 4. List the gallery once per delivery (kept current with this delivery's uploads);
        // refuse if an unrecorded image with these exact bytes is already there.
        if let Err(outcome) = self.check_gallery_for_unrecorded_md5(album, &md5) {
            return outcome;
        }

        // 5. Claim the upload in the ledger.
        let sending = match self.claim_upload(uuid, album, &md5) {
            Ok(sending) => sending,
            Err(outcome) => return outcome,
        };

        // 6. Send; abandon only on definite pre-effect failure. Never abandon after Ok(remote).
        let remote = match self.client.upload(&album.uri, &file.path, &self.stop) {
            Ok(remote) => {
                self.reset_unreachable();
                remote
            }
            Err(err) => {
                if should_abandon(&err) {
                    let _ = self.ledger.abandon(sending.id);
                }
                return match err {
                    SmugError::Cancelled => FileOutcome::Cancelled,
                    SmugError::Auth(_) => FileOutcome::Auth {
                        msg: self.clean(&err.to_string()),
                        unconfirmed: false,
                    },
                    SmugError::Unreachable(_) => FileOutcome::Unreachable {
                        msg: self.clean(&err.to_string()),
                        unconfirmed: false,
                    },
                    SmugError::Uncertain(_) => {
                        self.reset_unreachable();
                        FileOutcome::Done(RecordedResult {
                            result: Sent::Failed,
                            message: Some(self.clean(&err.to_string())),
                            remote_id: None,
                            url: None,
                            unconfirmed: true,
                        })
                    }
                    SmugError::Refused(_) | SmugError::NotFound(_) => {
                        self.reset_unreachable();
                        FileOutcome::Done(RecordedResult {
                            result: Sent::Failed,
                            message: Some(self.clean(&err.to_string())),
                            remote_id: None,
                            url: None,
                            unconfirmed: false,
                        })
                    }
                };
            }
        };

        // Keep the delivery's gallery cache current with this upload immediately.
        self.gallery_cache.note_uploaded(remote.clone(), md5);

        // Retry recording briefly; if it still fails, leave unsettled (never auto-abandonable)
        // and put the warning BEFORE the URL and error text.
        if let Err(e) = retry_finish(|| self.ledger.finish_upload(sending.id, &remote)) {
            let where_url = remote.url.as_deref().unwrap_or(&remote.uri);
            let msg = self.clean(&format!(
                "unconfirmed, uploaded but failed to record in ledger — check the gallery ({where_url}): {e}"
            ));
            return FileOutcome::Done(RecordedResult {
                result: Sent::Failed,
                message: Some(msg),
                remote_id: Some(self.clean(&remote.uri)),
                url: remote.url.as_deref().map(|u| self.clean(u)),
                unconfirmed: true,
            });
        }

        FileOutcome::Done(RecordedResult {
            result: Sent::Sent,
            message: None,
            remote_id: Some(self.clean(&remote.uri)),
            url: remote.url.as_deref().map(|u| self.clean(u)),
            unconfirmed: false,
        })
    }

    fn check_cross_uuid_unsettled(
        &self,
        photo_uuid: &str,
        album: &Album,
        md5: &str,
    ) -> Result<(), FileOutcome> {
        let unsettled = self.ledger.unsettled().map_err(|e| {
            FileOutcome::Done(RecordedResult {
                result: Sent::Failed,
                message: Some(self.clean(&format!(
                    "unconfirmed, couldn't read unconfirmed sends from ledger: {e}"
                ))),
                remote_id: None,
                url: None,
                unconfirmed: true,
            })
        })?;
        for sending in unsettled {
            if sending.photo_uuid != photo_uuid
                && sending.file_md5.eq_ignore_ascii_case(md5)
                && matches!(&sending.what, SendKind::Upload { album: a } if a == &album.uri)
            {
                return Err(FileOutcome::Done(RecordedResult {
                    result: Sent::Failed,
                    message: Some(self.clean(&format!(
                        "unconfirmed earlier upload of these bytes in {} under another photo ID; resolve it in Preferences > Extensions > SmugMug",
                        album.name
                    ))),
                    remote_id: None,
                    url: None,
                    unconfirmed: true,
                }));
            }
        }
        Ok(())
    }

    fn check_gallery_for_unrecorded_md5(
        &self,
        album: &Album,
        md5: &str,
    ) -> Result<(), FileOutcome> {
        let images = match self
            .gallery_cache
            .snapshot(&album.uri, &*self.client, &self.stop)
        {
            Ok(images) => images,
            Err(SmugError::Cancelled) => return Err(FileOutcome::Cancelled),
            Err(e @ SmugError::Auth(_)) => {
                return Err(FileOutcome::Auth {
                    msg: self.clean(&e.to_string()),
                    unconfirmed: false,
                });
            }
            Err(e @ SmugError::Unreachable(_)) => {
                return Err(FileOutcome::Unreachable {
                    msg: self.clean(&e.to_string()),
                    unconfirmed: false,
                });
            }
            Err(e) => {
                self.reset_unreachable();
                return Err(FileOutcome::Done(RecordedResult {
                    result: Sent::Failed,
                    message: Some(self.clean(&format!(
                        "couldn't list gallery {} before upload: {e}",
                        album.name
                    ))),
                    remote_id: None,
                    url: None,
                    unconfirmed: false,
                }));
            }
        };

        for found in &images {
            if !found.md5.eq_ignore_ascii_case(md5) {
                continue;
            }
            match self.ledger.copy_of_image(&found.image.uri) {
                Ok(None) => {
                    return Err(FileOutcome::Done(RecordedResult {
                        result: Sent::Failed,
                        message: Some(self.clean(&format!(
                            "not uploaded, an unrecorded photo with these bytes is already in {} ({})",
                            album.name,
                            found.image.url.as_deref().unwrap_or(&found.image.uri)
                        ))),
                        remote_id: None,
                        url: None,
                        unconfirmed: false,
                    }));
                }
                Ok(Some(_)) => {}
                Err(e) => {
                    return Err(FileOutcome::Done(RecordedResult {
                        result: Sent::Failed,
                        message: Some(self.clean(&format!("couldn't read ledger: {e}"))),
                        remote_id: None,
                        url: None,
                        unconfirmed: false,
                    }));
                }
            }
        }
        Ok(())
    }

    fn settle_for_upload(&self, photo_uuid: &str, album: &Album) -> Result<(), FileOutcome> {
        let unsettled = self.ledger.unsettled().map_err(|e| {
            FileOutcome::Done(RecordedResult {
                result: Sent::Failed,
                message: Some(self.clean(&format!(
                    "unconfirmed, couldn't read unconfirmed sends from ledger: {e}"
                ))),
                remote_id: None,
                url: None,
                unconfirmed: true,
            })
        })?;
        for sending in unsettled {
            if sending.photo_uuid != photo_uuid {
                continue;
            }
            if !matches!(&sending.what, SendKind::Upload { album: a } if a == &album.uri) {
                continue;
            }
            self.run_settle_upload(&sending, Some(&album.name))
                .map_err(|err| match err {
                    SettleFileErr::Cancelled => FileOutcome::Cancelled,
                    SettleFileErr::Auth(msg) => FileOutcome::Auth {
                        msg,
                        unconfirmed: true,
                    },
                    SettleFileErr::Unreachable(msg) => FileOutcome::Unreachable {
                        msg,
                        unconfirmed: true,
                    },
                    SettleFileErr::Unconfirmed(msg) => FileOutcome::Done(RecordedResult {
                        result: Sent::Failed,
                        message: Some(msg),
                        remote_id: None,
                        url: None,
                        unconfirmed: true,
                    }),
                })?;
        }
        Ok(())
    }

    fn run_settle_upload(
        &self,
        sending: &Sending,
        gallery_name: Option<&str>,
    ) -> Result<(), SettleFileErr> {
        if self.stopped() {
            return Err(SettleFileErr::Cancelled);
        }
        match settle_one(
            sending,
            &*self.client,
            &*self.ledger,
            (self.clock)(),
            gallery_name,
            &self.stop,
        ) {
            SettleOutcome::Finished | SettleOutcome::Abandoned => {
                self.reset_unreachable();
                Ok(())
            }
            SettleOutcome::Waiting { message }
            | SettleOutcome::Ambiguous { message }
            | SettleOutcome::LedgerError(message) => {
                self.reset_unreachable();
                Err(SettleFileErr::Unconfirmed(self.clean(&message)))
            }
            SettleOutcome::SmugError(SmugError::Cancelled) => Err(SettleFileErr::Cancelled),
            SettleOutcome::SmugError(e @ SmugError::Auth(_)) => {
                Err(SettleFileErr::Auth(self.clean(&format!(
                    "unconfirmed earlier send, couldn't check SmugMug: {e}"
                ))))
            }
            SettleOutcome::SmugError(e @ SmugError::Unreachable(_)) => {
                Err(SettleFileErr::Unreachable(self.clean(&format!(
                    "unconfirmed earlier send, couldn't check SmugMug: {e}"
                ))))
            }
            SettleOutcome::SmugError(e) => {
                self.reset_unreachable();
                Err(SettleFileErr::Unconfirmed(self.clean(&format!(
                    "unconfirmed earlier send, couldn't check SmugMug: {e}"
                ))))
            }
        }
    }

    fn claim_upload(
        &self,
        photo_uuid: &str,
        album: &Album,
        file_md5: &str,
    ) -> Result<Sending, FileOutcome> {
        for attempt in 0..2 {
            match self.ledger.begin_upload(photo_uuid, &album.uri, file_md5) {
                Ok(Claim::Go(sending)) => return Ok(sending),
                Ok(Claim::Changed) => {
                    return Err(FileOutcome::Done(RecordedResult {
                        result: Sent::Failed,
                        message: Some(CLAIM_CHANGED_MSG.into()),
                        remote_id: None,
                        url: None,
                        unconfirmed: false,
                    }));
                }
                Ok(Claim::Unsettled(existing)) if existing.photo_uuid != photo_uuid => {
                    return Err(FileOutcome::Done(RecordedResult {
                        result: Sent::Failed,
                        message: Some(self.clean(&format!(
                            "unconfirmed earlier upload of these bytes in {} under another photo ID; resolve it in Preferences > Extensions > SmugMug",
                            album.name
                        ))),
                        remote_id: None,
                        url: None,
                        unconfirmed: true,
                    }));
                }
                Ok(Claim::Unsettled(existing)) if attempt == 0 => {
                    self.run_settle_upload(&existing, Some(&album.name))
                        .map_err(|err| match err {
                            SettleFileErr::Cancelled => FileOutcome::Cancelled,
                            SettleFileErr::Auth(msg) => FileOutcome::Auth {
                                msg,
                                unconfirmed: true,
                            },
                            SettleFileErr::Unreachable(msg) => FileOutcome::Unreachable {
                                msg,
                                unconfirmed: true,
                            },
                            SettleFileErr::Unconfirmed(msg) => FileOutcome::Done(RecordedResult {
                                result: Sent::Failed,
                                message: Some(msg),
                                remote_id: None,
                                url: None,
                                unconfirmed: true,
                            }),
                        })?;
                }
                Ok(Claim::Unsettled(_)) => {
                    return Err(FileOutcome::Done(RecordedResult {
                        result: Sent::Failed,
                        message: Some(CLAIM_CHANGED_MSG.into()),
                        remote_id: None,
                        url: None,
                        unconfirmed: false,
                    }));
                }
                Err(e) => {
                    return Err(FileOutcome::Done(RecordedResult {
                        result: Sent::Failed,
                        message: Some(self.clean(&format!("couldn't claim upload: {e}"))),
                        remote_id: None,
                        url: None,
                        unconfirmed: false,
                    }));
                }
            }
        }
        unreachable!("loop returns on second iteration")
    }

    /// Replaces every copy in `copies` sequentially, reporting counts honestly
    /// and prioritizing any unconfirmed / not-recorded outcome over ordinary errors.
    fn replace_copies(
        &self,
        copies: &[PublishedCopy],
        file_path: &Path,
        gallery_name: Option<&str>,
        extra_unconfirmed: usize,
        extra_unconfirmed_msg: Option<String>,
    ) -> FileOutcome {
        let total = copies.len();
        let mut updated = 0usize;
        let mut up_to_date = 0usize;
        let mut last_remote: Option<RemoteImage> = None;
        let mut unconfirmed_count = extra_unconfirmed;
        let mut first_unconfirmed = extra_unconfirmed_msg;
        let mut first_ordinary: Option<String> = None;
        let mut fatal_auth: Option<String> = None;

        for copy in copies {
            if self.stopped() {
                if updated == 0 && unconfirmed_count == 0 {
                    return FileOutcome::Cancelled;
                }
                first_ordinary.get_or_insert_with(|| "stopped".into());
                break;
            }
            if let Some(why) = self.is_halted() {
                first_ordinary.get_or_insert(why);
                break;
            }

            match self.replace_one(copy, file_path, gallery_name) {
                Ok(ReplaceDone::Replaced(remote)) => {
                    self.reset_unreachable();
                    updated += 1;
                    last_remote = Some(remote);
                }
                Ok(ReplaceDone::UpToDate) => {
                    self.reset_unreachable();
                    updated += 1;
                    up_to_date += 1;
                }
                Err(ReplaceErr::Cancelled) => {
                    if updated == 0 && unconfirmed_count == 0 {
                        return FileOutcome::Cancelled;
                    }
                    first_ordinary.get_or_insert_with(|| "stopped".into());
                    break;
                }
                Err(ReplaceErr::Unconfirmed(msg)) => {
                    self.reset_unreachable();
                    unconfirmed_count += 1;
                    first_unconfirmed.get_or_insert(msg);
                }
                Err(ReplaceErr::Smug { err, unconfirmed }) => {
                    let msg = if unconfirmed && !matches!(err, SmugError::Uncertain(_)) {
                        self.clean(&format!(
                            "unconfirmed earlier send, couldn't check SmugMug: {err}"
                        ))
                    } else {
                        self.clean(&err.to_string())
                    };
                    self.note_error_streak(&err);
                    if matches!(err, SmugError::Auth(_)) {
                        fatal_auth = Some(msg.clone());
                    }
                    if unconfirmed || matches!(err, SmugError::Uncertain(_)) {
                        unconfirmed_count += 1;
                        first_unconfirmed.get_or_insert(msg);
                    } else {
                        first_ordinary.get_or_insert(msg);
                    }
                    if fatal_auth.is_some() || self.is_halted().is_some() {
                        break;
                    }
                }
                Err(ReplaceErr::Ordinary(msg)) => {
                    self.reset_unreachable();
                    first_ordinary.get_or_insert(msg);
                }
            }
        }

        if updated == total && unconfirmed_count == 0 {
            if up_to_date == total {
                return FileOutcome::Done(RecordedResult {
                    result: Sent::Sent,
                    message: Some("already up to date".into()),
                    remote_id: None,
                    url: None,
                    unconfirmed: false,
                });
            }
            let remote = (total == 1).then_some(last_remote).flatten();
            return FileOutcome::Done(RecordedResult {
                result: Sent::Sent,
                message: None,
                remote_id: remote.as_ref().map(|r| self.clean(&r.uri)),
                url: remote.and_then(|r| r.url).map(|u| self.clean(&u)),
                unconfirmed: false,
            });
        }

        if unconfirmed_count > 0 {
            let why = first_unconfirmed.unwrap_or_else(|| SHORT_UNCONFIRMED.into());
            // Put warning + counts FIRST so truncation cannot hide them.
            let message = if total > 1 || extra_unconfirmed > 0 {
                format!(
                    "unconfirmed ({unconfirmed_count} unconfirmed, updated {updated} of {total} galleries): {why}"
                )
            } else {
                why
            };
            return FileOutcome::Done(RecordedResult {
                result: Sent::Failed,
                message: Some(message),
                remote_id: None,
                url: None,
                unconfirmed: true,
            });
        }

        let why = first_ordinary
            .or(fatal_auth)
            .unwrap_or_else(|| "replacement failed".into());
        let message = if total > 1 {
            format!("updated {updated} of {total} galleries; {why}")
        } else {
            why
        };
        FileOutcome::Done(RecordedResult {
            result: Sent::Failed,
            message: Some(message),
            remote_id: None,
            url: None,
            unconfirmed: false,
        })
    }

    /// Order: lock -> settle unsettled -> save_original (client creates backup
    /// dir durably) -> stream MD5 (short-circuit if already up to date) ->
    /// begin_replacement -> verify held() still matches backup MD5 -> replace ->
    /// finish_replacement (briefly retried).
    fn replace_one(
        &self,
        copy: &PublishedCopy,
        file_path: &Path,
        gallery_name: Option<&str>,
    ) -> Result<ReplaceDone, ReplaceErr> {
        let Some(_guard) = self
            .keyed_locks
            .acquire(LockKey::Image(copy.image.clone()), &self.stop)
        else {
            return Err(ReplaceErr::Cancelled);
        };
        if self.stopped() {
            return Err(ReplaceErr::Cancelled);
        }

        // 1. Settle anything unsettled for this image (or photo+album) BEFORE downloading backup.
        self.settle_for_replace(copy, gallery_name)?;

        // 2. Back up the current original from SmugMug (client creates folder durably).
        let backup = self
            .client
            .save_original(&copy.image, &self.originals_dir, &self.stop)
            .map_err(|e| match e {
                SmugError::Cancelled => ReplaceErr::Cancelled,
                other => ReplaceErr::Smug {
                    err: other,
                    unconfirmed: false,
                },
            })?;

        // 3. Stream export file MD5; skip sending when SmugMug already holds it.
        let md5 = file_md5(file_path).map_err(|e| {
            ReplaceErr::Ordinary(self.clean(&format!("couldn't read exported file: {e}")))
        })?;
        if backup.md5.eq_ignore_ascii_case(&md5) {
            return Ok(ReplaceDone::UpToDate);
        }

        // 4. Claim the replacement in the ledger.
        let sending = self.claim_replacement(copy, &backup, &md5, gallery_name)?;

        // 5. Right before replace, confirm with held() that SmugMug still holds
        // the exact backed-up MD5; otherwise abandon the claim (nothing was sent).
        match self.client.held(&copy.image, &self.stop) {
            Ok(held) if !held.processing && held.md5.eq_ignore_ascii_case(&backup.md5) => {}
            Ok(held) if held.processing => {
                let _ = self.ledger.abandon(sending.id);
                return Err(ReplaceErr::Ordinary(
                    "SmugMug is processing this photo; nothing was sent, try again later".into(),
                ));
            }
            Ok(_) => {
                let _ = self.ledger.abandon(sending.id);
                return Err(ReplaceErr::Ordinary(
                    "photo changed on SmugMug since backup; nothing was sent, export again".into(),
                ));
            }
            Err(err) => {
                let _ = self.ledger.abandon(sending.id);
                return Err(match err {
                    SmugError::Cancelled => ReplaceErr::Cancelled,
                    other => ReplaceErr::Smug {
                        err: other,
                        unconfirmed: false,
                    },
                });
            }
        }

        // 6. Send replacement; abandon on definite failure, leave unsettled on Uncertain/finish failure.
        let remote = match self.client.replace(&copy.image, file_path, &self.stop) {
            Ok(remote) => remote,
            Err(err) => {
                if should_abandon(&err) {
                    let _ = self.ledger.abandon(sending.id);
                }
                return Err(match err {
                    SmugError::Cancelled => ReplaceErr::Cancelled,
                    SmugError::Uncertain(_) => {
                        ReplaceErr::Unconfirmed(self.clean(&err.to_string()))
                    }
                    other => ReplaceErr::Smug {
                        err: other,
                        unconfirmed: false,
                    },
                });
            }
        };

        if remote.uri != copy.image {
            return Err(ReplaceErr::Unconfirmed(self.clean(&format!(
                "unconfirmed, SmugMug returned a different image — check the gallery (got {}, expected {})",
                remote.uri, copy.image
            ))));
        }

        retry_finish(|| self.ledger.finish_replacement(sending.id)).map_err(|e| {
            let where_url = remote
                .url
                .as_deref()
                .or(copy.url.as_deref())
                .unwrap_or(&remote.uri);
            ReplaceErr::Unconfirmed(self.clean(&format!(
                "unconfirmed, replaced but failed to record in ledger — check the gallery ({where_url}): {e}"
            )))
        })?;

        Ok(ReplaceDone::Replaced(remote))
    }

    fn settle_for_replace(
        &self,
        copy: &PublishedCopy,
        gallery_name: Option<&str>,
    ) -> Result<(), ReplaceErr> {
        let unsettled = self.ledger.unsettled().map_err(|e| {
            ReplaceErr::Unconfirmed(self.clean(&format!(
                "unconfirmed, couldn't read unconfirmed sends from ledger: {e}"
            )))
        })?;
        for sending in unsettled {
            let matches_image =
                matches!(&sending.what, SendKind::Replace { image, .. } if image == &copy.image);
            let matches_photo_album = sending.photo_uuid == copy.photo_uuid
                && matches!(&sending.what, SendKind::Upload { album } if album == &copy.album);
            if !matches_image && !matches_photo_album {
                continue;
            }
            self.run_settle_for_replace(&sending, gallery_name)?;
        }
        Ok(())
    }

    fn run_settle_for_replace(
        &self,
        sending: &Sending,
        gallery_name: Option<&str>,
    ) -> Result<(), ReplaceErr> {
        let _upload_guard = match &sending.what {
            SendKind::Upload { album } => Some(
                self.keyed_locks
                    .acquire(
                        LockKey::PhotoAlbum(sending.photo_uuid.clone(), album.clone()),
                        &self.stop,
                    )
                    .ok_or(ReplaceErr::Cancelled)?,
            ),
            SendKind::Replace { .. } => None,
        };
        if self.stopped() {
            return Err(ReplaceErr::Cancelled);
        }
        match settle_one(
            sending,
            &*self.client,
            &*self.ledger,
            (self.clock)(),
            gallery_name,
            &self.stop,
        ) {
            SettleOutcome::Finished | SettleOutcome::Abandoned => Ok(()),
            SettleOutcome::Waiting { message }
            | SettleOutcome::Ambiguous { message }
            | SettleOutcome::LedgerError(message) => {
                Err(ReplaceErr::Unconfirmed(self.clean(&message)))
            }
            SettleOutcome::SmugError(SmugError::Cancelled) => Err(ReplaceErr::Cancelled),
            SettleOutcome::SmugError(other) => Err(ReplaceErr::Smug {
                err: other,
                unconfirmed: true,
            }),
        }
    }

    fn claim_replacement(
        &self,
        copy: &PublishedCopy,
        backup: &contract::Saved,
        file_md5: &str,
        gallery_name: Option<&str>,
    ) -> Result<Sending, ReplaceErr> {
        for attempt in 0..2 {
            match self
                .ledger
                .begin_replacement(&copy.photo_uuid, &copy.image, backup, file_md5)
            {
                Ok(Claim::Go(sending)) => return Ok(sending),
                Ok(Claim::Changed) => return Err(ReplaceErr::Ordinary(CLAIM_CHANGED_MSG.into())),
                Ok(Claim::Unsettled(existing)) if attempt == 0 => {
                    self.run_settle_for_replace(&existing, gallery_name)?;
                }
                Ok(Claim::Unsettled(_)) => {
                    return Err(ReplaceErr::Ordinary(CLAIM_CHANGED_MSG.into()));
                }
                Err(e) => {
                    return Err(ReplaceErr::Ordinary(
                        self.clean(&format!("couldn't record replacement backup: {e}")),
                    ));
                }
            }
        }
        unreachable!("loop returns on second iteration")
    }
}

enum SettleFileErr {
    Cancelled,
    Auth(String),
    Unreachable(String),
    Unconfirmed(String),
}

impl ExportDestination for Destination {
    fn begin(&mut self, cx: &Context, begin: ExportBegin) -> Result<(), RemoteError> {
        if cx.is_cancelled() {
            return Err(RemoteError::new(ErrorCode::Cancelled, "stopped"));
        }
        let api_key = read_api_key(cx.settings())?;
        let secrets = collect_secrets(cx.data_dir(), &api_key.secret);
        let client =
            (self.smugmug)(cx.data_dir(), &api_key).map_err(|e| smug_begin_error(&e, &secrets))?;
        let ledger = (self.ledger)(cx.data_dir()).map_err(|e| {
            RemoteError::new(
                ErrorCode::Unavailable,
                redact_all(&format!("couldn't open ledger: {e}"), &secrets),
            )
        })?;

        let action = resolve_action(cx, &begin, &*client, &secrets)?;
        let shared = Arc::new(Shared {
            action,
            client,
            ledger,
            process_lock: self.process_lock.clone(),
            keyed_locks: self.keyed_locks.clone(),
            clock: self.clock.clone(),
            data_dir: cx.data_dir().to_path_buf(),
            originals_dir: cx.data_dir().join("originals"),
            secrets,
            gallery_cache: GalleryCache::default(),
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
                    unconfirmed: false,
                },
            );
            drop(state);
            delivery.shared.changed.notify_all();
            return Ok(());
        }

        if file.photo_uuid.is_none() {
            let (result, message) = match delivery.shared.action {
                Action::UpdatePublished => (Sent::Skipped, "photo has no catalog ID"),
                Action::AddToGallery(_) => (
                    Sent::Failed,
                    "photo has no catalog ID (can't be recorded, so it could be published twice)",
                ),
            };
            let mut state = delivery.shared.lock();
            state.done += 1;
            state.results.insert(
                file.index,
                RecordedResult {
                    result,
                    message: Some(message.into()),
                    remote_id: None,
                    url: None,
                    unconfirmed: false,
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
                    unconfirmed: false,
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
                        unconfirmed: false,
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
        let unconfirmed_total = state.results.values().filter(|r| r.unconfirmed).count();
        let Some(files) = pack_results(&state.results, RESULTS_BUDGET) else {
            let unsent = total.saturating_sub(sent);
            let first = state
                .results
                .values()
                .find(|r| r.unconfirmed)
                .or_else(|| state.results.values().find(|r| r.result != Sent::Sent))
                .and_then(|r| r.message.as_deref())
                .unwrap_or("");
            let msg = if unconfirmed_total > 0 {
                format!(
                    "unconfirmed ({unconfirmed_total} unconfirmed, {unsent} of {total} files weren't sent) — check the gallery: {first}"
                )
            } else {
                format!("{unsent} of {total} files weren't sent: {first}")
            };
            let error = RemoteError::new(ErrorCode::TooLarge, shared.clean(&msg));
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
                (sent > 0).then(|| {
                    one_line(
                        &shared.clean(&format!("Uploaded to {}", album.name)),
                        MAX_DELIVERY_TEXT,
                    )
                }),
                (sent > 0 && !album.url.is_empty())
                    .then(|| one_line(&shared.clean(&album.url), MAX_DELIVERY_TEXT)),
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
    cx: &Context,
    begin: &ExportBegin,
    client: &dyn SmugMug,
    secrets: &[String],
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
            let stop = cx.cancel_flag();
            if cx.is_cancelled() {
                return Err(RemoteError::new(ErrorCode::Cancelled, "stopped"));
            }
            let albums = client
                .albums(stop)
                .map_err(|e| smug_begin_error(&e, secrets))?;
            if cx.is_cancelled() {
                return Err(RemoteError::new(ErrorCode::Cancelled, "stopped"));
            }
            let album = match_or_create_album(&albums, gallery, create, client, stop, secrets)?;
            Ok(Action::AddToGallery(album))
        }
        other => Err(RemoteError::new(
            ErrorCode::InvalidRequest,
            redact_all(&format!("unknown action {other:?}"), secrets),
        )),
    }
}

fn match_or_create_album(
    albums: &[Album],
    gallery: &str,
    create: bool,
    client: &dyn SmugMug,
    stop: &AtomicBool,
    secrets: &[String],
) -> Result<Album, RemoteError> {
    let by_url: Vec<&Album> = albums
        .iter()
        .filter(|a| urls_match(&a.url, gallery))
        .collect();
    if by_url.len() == 1 {
        return Ok(by_url[0].clone());
    }
    if by_url.len() > 1 {
        return Err(ambiguous_error(gallery, &by_url, secrets));
    }

    let by_name: Vec<&Album> = albums.iter().filter(|a| a.name == gallery).collect();
    if by_name.len() == 1 {
        return Ok(by_name[0].clone());
    }
    if by_name.len() > 1 {
        return Err(ambiguous_error(gallery, &by_name, secrets));
    }

    if looks_like_url(gallery) {
        return Err(RemoteError::new(
            ErrorCode::InvalidRequest,
            redact_all(&format!("no gallery found at {gallery}"), secrets),
        ));
    }
    if create {
        if stop.load(Ordering::SeqCst) {
            return Err(RemoteError::new(ErrorCode::Cancelled, "stopped"));
        }
        return client
            .create_album(gallery, stop)
            .map_err(|e| smug_begin_error(&e, secrets));
    }
    Err(RemoteError::new(
        ErrorCode::InvalidRequest,
        redact_all(
            &format!(
                "no gallery named \"{gallery}\" — turn on Create gallery if missing, or check the name"
            ),
            secrets,
        ),
    ))
}

fn ambiguous_error(gallery: &str, matches: &[&Album], secrets: &[String]) -> RemoteError {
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
        redact_all(
            &format!(
                "more than one gallery is named \"{gallery}\" ({}); paste the gallery URL instead",
                listed.join(", ")
            ),
            secrets,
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

fn smug_begin_error(err: &SmugError, secrets: &[String]) -> RemoteError {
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
    RemoteError::new(code, redact_all(&msg, secrets))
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

/// Packs delivery results inside `most` JSON bytes. Never drops an unsent file,
/// and never drops the short warning from any unconfirmed file (returns `None`
/// so the caller fails loudly instead).
pub(crate) fn pack_results(
    all: &BTreeMap<u32, RecordedResult>,
    most: usize,
) -> Option<Vec<FileResult>> {
    // 1. Keep all unsent files plus sent files that have a message, URL, or remote id.
    let full: Vec<FileResult> = all
        .iter()
        .filter(|(_, r)| {
            r.result != Sent::Sent
                || r.message.is_some()
                || r.url.is_some()
                || r.remote_id.is_some()
        })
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
        let msg = one_line(msg, MAX_FILE_TEXT);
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
