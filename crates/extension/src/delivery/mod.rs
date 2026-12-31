//! Export destination implementation: queues exported files immediately and
//! uploads or replaces them on background worker threads.
//!
//! A send is written down before it goes out. Only SmugMug's direct reply
//! settles it here; anything less leaves it pending for the person, who settles
//! it in the panel. While one is pending, nothing more is sent for its photo.
mod gallery;
mod gate;
mod queue;
mod send;
mod sync;

use crate::exported::Exported;
use crate::locks::{PhotoLocks, ProcessLock};
use crate::redact::Redactor;
use crate::snapshot;
use crate::{AppFactory, LedgerFactory, SmugFactory, read_api_key};
use contract::{Album, Ledger, LedgerError, SmugError, SmugMug};
use gallery::match_or_create_album;
use queue::{Shared, THREADS};
use rawmakase_extension::protocol::method::{ExportBegin, ExportEnd, ExportEnded, ExportFile};
use rawmakase_extension::{Context, ErrorCode, ExportDestination, RemoteError};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sync::Galleries;

#[cfg(test)]
pub(crate) use queue::pack_results;
pub(crate) use queue::{Delivery, FileOutcome};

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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Orders {
    pub(crate) fn is_older(&self, image: &str, order: u64) -> bool {
        lock(&self.images)
            .get(image)
            .is_some_and(|&newest| newest > order)
    }

    pub(crate) fn record_image(&self, image: &str, order: u64) {
        lock(&self.images)
            .entry(image.to_owned())
            .and_modify(|n| *n = (*n).max(order))
            .or_insert(order);
    }

    pub(crate) fn remember_upload(&self, send_id: i64, order: u64) {
        lock(&self.pending).insert(send_id, order);
    }

    pub(crate) fn finish_upload(&self, send_id: i64, image: &str) {
        let order = lock(&self.pending).remove(&send_id);
        if let Some(order) = order {
            self.record_image(image, order);
        }
    }

    pub(crate) fn forget_upload(&self, send_id: i64) {
        lock(&self.pending).remove(&send_id);
    }
}

enum Action {
    Sync(Box<Galleries>),
    UpdatePublished,
    AddToGallery(Album),
}

/// The last export: its `began`, and when it was last heard of.
pub(crate) struct Latest {
    began: i64,
    heard: Instant,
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
}

pub(super) enum AccountError {
    WrongOwner(RemoteError),
    Unread(LedgerError),
}

impl AccountError {
    fn into_remote(self) -> RemoteError {
        match self {
            Self::WrongOwner(err) => err,
            Self::Unread(e) => RemoteError::new(
                ErrorCode::Unavailable,
                format!("couldn't read the record: {e}"),
            ),
        }
    }
}

/// Fails if the record is of another member's galleries, without claiming it.
pub(super) fn check_account(ledger: &dyn Ledger, member: &str) -> Result<(), AccountError> {
    let owner = ledger.owner().map_err(AccountError::Unread)?;
    match owner {
        Some(owner) if owner != member => Err(AccountError::WrongOwner(not_theirs(&owner, member))),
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
    check_account(ledger, &member).map_err(AccountError::into_remote)?;
    Ok(member)
}

pub(crate) fn not_theirs(owner: &str, member: &str) -> RemoteError {
    let why = format!("these galleries belong to {owner}, but {member} is signed in");
    RemoteError::new(ErrorCode::NeedsSetup, why)
}

pub(super) fn smug_begin_error(err: SmugError) -> RemoteError {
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

fn unknown(id: &str) -> RemoteError {
    RemoteError::new(
        ErrorCode::InvalidRequest,
        format!("no delivery {id} has begun"),
    )
}
