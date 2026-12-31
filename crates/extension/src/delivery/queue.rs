//! Delivery queue, worker pool, per-file outcomes, and result packing.
use super::{Action, Orders, lock};
use crate::exported::{self, Exported};
use crate::locks::{PhotoLocks, ProcessLock};
use crate::redact::Redactor;
use contract::{
    FoundImage, Ledger, LedgerError, RemoteImage, SendKind, Sending, SmugError, SmugMug,
};
use rawmakase_extension::protocol::MAX_LINE;
use rawmakase_extension::protocol::method::{
    ExportEnd, ExportEnded, ExportFile, FileResult, MAX_DELIVERY_TEXT, MAX_FILE_TEXT, Sent,
};
use rawmakase_extension::{Context, ErrorCode, RemoteError};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Maximum concurrent uploads/replacements per delivery.
pub(super) const THREADS: usize = 3;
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

pub(crate) struct Delivery {
    pub(super) shared: Arc<Shared>,
    pub(super) seen_photos: BTreeSet<String>,
}

impl Drop for Delivery {
    fn drop(&mut self) {
        let _state = self.shared.lock();
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.changed.notify_all();
    }
}

pub(super) struct Shared {
    pub(super) action: Action,
    /// Exported files are deleted at the end if they were sent.
    pub(super) delete: bool,
    pub(super) client: Arc<dyn SmugMug>,
    pub(super) ledger: Arc<dyn Ledger>,
    pub(super) process_lock: Arc<ProcessLock>,
    pub(super) photo_locks: Arc<PhotoLocks>,
    pub(super) data_dir: PathBuf,
    pub(super) redactor: Arc<Redactor>,
    /// The signed-in member.
    pub(super) member: String,
    /// This export's place in `orders`.
    pub(super) order: u64,
    pub(super) orders: Arc<Orders>,
    /// A time before the app took the edits it exports, in seconds since 1970.
    pub(super) began: i64,
    /// A file turned out to be older than that, so the time isn't known.
    pub(super) older: AtomicBool,
    /// SmugMug took something, whatever became of the rest of its photo.
    pub(super) sent: AtomicBool,
    /// Each gallery's images, listed once per delivery, and the ledger's mark
    /// from just before. The ledger knows what was sent there since.
    pub(super) listings: Mutex<HashMap<String, (i64, Vec<FoundImage>)>>,
    pub(super) state: Mutex<State>,
    pub(super) changed: Condvar,
    pub(super) stop: AtomicBool,
}

#[derive(Default)]
pub(super) struct State {
    /// Photo UUIDs and their files.
    pub(super) waiting: VecDeque<(String, ExportFile)>,
    pub(super) working: usize,
    pub(super) done: usize,
    pub(super) results: BTreeMap<u32, FileOutcome>,
    /// The files as they were handed over, kept only to delete them.
    pub(super) exported: BTreeMap<u32, Exported>,
    pub(super) unreachable_streak: usize,
    pub(super) closed: bool,
    /// Why the remaining files aren't tried: signed out, or out of reach.
    pub(super) halted: Option<String>,
}

/// How a file went, as it will be reported. Its texts still hold secrets.
#[derive(Clone, Debug)]
pub(crate) struct FileOutcome {
    pub(super) result: Sent,
    pub(super) message: Option<String>,
    pub(super) remote: Option<RemoteImage>,
    pub(super) unconfirmed: bool,
}

impl FileOutcome {
    pub(super) fn new(result: Sent, message: Option<String>) -> Self {
        Self {
            result,
            message,
            remote: None,
            unconfirmed: false,
        }
    }

    pub(super) fn skipped(why: &str) -> Self {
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
pub(super) struct Stop {
    pub(super) kind: StopKind,
    pub(super) why: String,
    /// How many of the photo's galleries were updated, of how many.
    pub(super) updated: Option<(usize, usize)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StopKind {
    Cancelled,
    /// Signed out: no other file can do better.
    Auth,
    Unreachable,
    Failed,
    /// A send is pending, from now or from before.
    Unconfirmed,
}

impl Stop {
    pub(super) fn new(kind: StopKind, why: impl Into<String>) -> Self {
        Self {
            kind,
            why: why.into(),
            updated: None,
        }
    }

    pub(super) fn failed(why: impl Into<String>) -> Self {
        Self::new(StopKind::Failed, why)
    }

    pub(super) fn unconfirmed(why: impl Into<String>) -> Self {
        Self::new(StopKind::Unconfirmed, why)
    }

    pub(super) fn unread(e: LedgerError) -> Self {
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
pub(super) fn blocked(pending: &Sending) -> Stop {
    let kind = match pending.what {
        SendKind::Upload => "upload",
        SendKind::Replace { .. } => "replacement",
    };
    let file = &pending.file_name;
    Stop::unconfirmed(format!(
        "nothing more is sent for this photo until the {kind} of {file} is settled there"
    ))
}

impl Shared {
    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub(super) fn wait<'a>(
        &self,
        state: MutexGuard<'a, State>,
        time: Duration,
    ) -> MutexGuard<'a, State> {
        self.changed
            .wait_timeout(state, time)
            .unwrap_or_else(|e| e.into_inner())
            .0
    }

    pub(super) fn record(&self, index: u32, outcome: FileOutcome) {
        let mut state = self.lock();
        state.done += 1;
        state.results.insert(index, outcome);
        self.changed.notify_all();
    }

    pub(super) fn work(&self) {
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
}

impl Delivery {
    /// Closes the queue and waits for workers to finish, returning the locked
    /// final state. Dropping the delivery stops any remaining work.
    fn drain(&self, cx: &Context, end: &ExportEnd) -> Result<MutexGuard<'_, State>, RemoteError> {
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
                return Ok(state);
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
    }

    /// Waits for the files still being sent and packs the delivery outcome.
    pub(super) fn finish(
        self,
        cx: &Context,
        end: &ExportEnd,
        redactor: &Redactor,
    ) -> Result<ExportEnded, RemoteError> {
        let state = self.drain(cx, end)?;
        let total = end.files as usize;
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

        let (message, location) = match &self.shared.action {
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

    fit_unsent_messages(&unsent, most, shown)
}

/// Mandatory baseline: every unsent file's index & status, plus at least
/// `SHORT_UNCONFIRMED` on every unconfirmed file. Returns `None` if even that
/// doesn't fit, so the delivery fails loudly rather than dropping a warning.
fn fit_unsent_messages(
    unsent: &[(u32, &FileOutcome)],
    most: usize,
    shown: impl Fn(&str) -> String,
) -> Option<Vec<FileResult>> {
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

    // Upgrade unconfirmed files from the short warning to their full message while room remains.
    let short_len = json_length(&SHORT_UNCONFIRMED);
    for (file, (_, rec)) in files
        .iter_mut()
        .zip(unsent)
        .filter(|(_, (_, r))| r.unconfirmed)
    {
        let Some(msg) = rec.message.as_deref().map(&shown) else {
            continue;
        };
        let new_len = json_length(&msg);
        if new_len <= short_len {
            left += short_len - new_len;
            file.message = Some(msg);
        } else if let Some(rest) = left.checked_sub(new_len - short_len) {
            left = rest;
            file.message = Some(msg);
        }
    }

    // Fill messages on ordinary unsent files while room remains.
    for (file, (_, rec)) in files
        .iter_mut()
        .zip(unsent)
        .filter(|(_, (_, r))| !r.unconfirmed)
    {
        let Some(msg) = rec.message.as_deref().map(&shown) else {
            continue;
        };
        let Some(rest) = left.checked_sub(json_length(&msg) + "\"message\":,".len()) else {
            break;
        };
        left = rest;
        file.message = Some(msg);
    }
    Some(files)
}
