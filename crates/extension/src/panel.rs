//! Preferences panel: SmugMug account sign-in/out, known published photos,
//! the person's decisions about unconfirmed sends, and dry-run + approved-plan
//! import of Lightroom galleries.
use crate::collections::{self, Refreshed, Unlinked};
use crate::delivery::{Orders, not_theirs, same_account};
use crate::galleries::{self, Found, Problem, say, show};
use crate::locks::{PhotoLocks, ProcessLock};
use crate::plan;
use crate::redact::Redactor;
use crate::{
    AppFactory, BrowserOpener, CompletedSignIn, LedgerFactory, PANEL_ID, SignIn, SmugFactory,
    read_api_key,
};
use contract::{ApiKey, Creation, Ledger, MatchReport, RemoteImage, SendKind, Sending, SmugError};
use rawmakase_extension::protocol::controls::{
    Choice as PageOption, Condition, Control, ControlKind,
};
use rawmakase_extension::protocol::method::Level;
use rawmakase_extension::{Context, ErrorCode, Host, Panel, RemoteError};
use serde_json::Value;
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

const CTRL_SIGN_IN: &str = "sign-in";
const CTRL_CANCEL_SIGN_IN: &str = "cancel-sign-in";
const CTRL_SIGN_OUT: &str = "sign-out";
const CTRL_LIGHTROOM: &str = "lightroom-catalog";
const CTRL_RAWMAKASE: &str = "rawmakase-catalog";
const CTRL_CHECK: &str = "check";
const CTRL_IMPORT: &str = "import";
const CTRL_REFRESH: &str = "refresh";
const CTRL_PAGE: &str = "page";
const PAGE_SYNC: &str = "sync";
const PAGE_SETUP: &str = "setup";

/// Links the collection whose id follows to the gallery of the same name.
const LINK: &str = "link-";
const CTRL_MORE_LINKS: &str = "more-links";
/// Settle the creation whose id follows.
const CREATED: &str = "created-";
const NOT_CREATED: &str = "not-created-";
/// Resolve a list or link in doubt whose collection id follows.
const KEEP_LIST: &str = "keep-list-";
const RETIRE_LIST: &str = "retire-list-";
const KEEP_LINK: &str = "keep-link-";
const DROP_LINK: &str = "drop-link-";

/// The longest message to the app, in bytes.
const MAX_TOLD: usize = 512;

/// Buttons on a pending send are `<verb>-send-<id>`; `record` adds the image key.
const SEND: &str = "-send-";
const VERB_LOOK: &str = "look";
const VERB_RECORD: &str = "record";
const VERB_REPLACED: &str = "replaced";
const VERB_ABANDON: &str = "abandon";

const MAX_SHOWN_PROBLEMS: usize = 5;
const MAX_SHOWN_UNSETTLED: usize = 10;
const MAX_SHOWN_IMAGES: usize = 20;
/// The app refuses a panel of more than 1000 controls, hidden ones included.
const MAX_SHOWN_CREATIONS: usize = 50;
const MAX_SHOWN_LINKS: usize = 50;
const MAX_SHOWN_DOUBTS: usize = 50;

pub(crate) struct AccountPanel(pub(crate) Arc<Inner>);

pub(crate) struct Inner {
    pub(crate) smugmug: SmugFactory,
    pub(crate) ledger: LedgerFactory,
    pub(crate) sign_in: Arc<dyn SignIn>,
    pub(crate) opener: BrowserOpener,
    pub(crate) app: AppFactory,
    pub(crate) process_lock: Arc<ProcessLock>,
    pub(crate) photo_locks: Arc<PhotoLocks>,
    pub(crate) orders: Arc<Orders>,
    pub(crate) redactor: Arc<Redactor>,
    pub(crate) quitting: Arc<AtomicBool>,
    pub(crate) state: Mutex<PanelState>,
}

/// Whether unsettled sends are known, or why they couldn't be read. An
/// unreadable list is never taken for an empty one, and blocks Import.
enum UnsettledState {
    Known(Vec<Sending>),
    Unknown(String),
}

impl Default for UnsettledState {
    fn default() -> Self {
        Self::Unknown("not read yet".into())
    }
}

/// What SmugMug showed when the person asked to look at a pending send. It is
/// there to read; it settles nothing.
struct Look {
    says: String,
    /// Images with the sent file's MD5, and whether each is free to record.
    images: Vec<(RemoteImage, bool)>,
}

/// What the person wants done about one pending send.
enum Choice {
    Look,
    Record(RemoteImage),
    Replaced,
    SendAgain,
}

struct CatalogDoubts {
    catalog: PathBuf,
    lists: Vec<plan::ListDoubt>,
    links: Vec<plan::LinkDoubt>,
}

enum DoubtAction {
    List { seen: plan::ListDoubt, keep: bool },
    Link { seen: plan::LinkDoubt, keep: bool },
}

#[derive(Default)]
pub(crate) struct PanelState {
    /// The page the person chose; until then it depends on whether they are
    /// signed in.
    page: Option<&'static str>,
    signed_in_name: Option<String>,
    signing_in: bool,
    sign_in_gen: u64,
    sign_in_stop: Option<Arc<AtomicBool>>,
    account_error: Option<String>,

    record: Record,
    /// By send id. A send is decided only after a look at it.
    looks: BTreeMap<i64, Look>,
    deciding: bool,
    send_status: Option<String>,

    refreshing: bool,
    /// An export sent something while a refresh was running, which may have
    /// read the record before that.
    refresh_again: bool,
    /// How many of the galleries to link are on earlier pages.
    links_from: usize,
    /// What the last refresh did, or why it stopped.
    refreshed: Option<Result<Refreshed, String>>,
    /// Lists and links in doubt for the open catalog.
    doubts: Option<CatalogDoubts>,

    lightroom_path: Option<PathBuf>,
    /// The open catalog, unless the person chose another.
    rawmakase_path: Option<PathBuf>,
    rawmakase_chosen: bool,
    job: Option<ImportJob>,
    /// The last check's pair and outcome; Import is enabled only when this matches
    /// the currently selected pair, has no blocking error, and unsettled is known empty.
    last_check: Option<CheckedPair>,
    import_result: Option<String>,
    import_error: Option<String>,
}

/// What the panel shows of the ledger.
struct Record {
    /// Photos in the ledger; `None` if it couldn't be read.
    published: Option<usize>,
    unsettled: UnsettledState,
    /// Creations SmugMug never confirmed, or why they couldn't be read.
    creations: Result<Vec<Creation>, String>,
}

impl Default for Record {
    fn default() -> Self {
        Self::unread("not read yet")
    }
}

impl Record {
    fn unread(why: &str) -> Self {
        Self {
            published: None,
            unsettled: UnsettledState::Unknown(why.into()),
            creations: Err(why.into()),
        }
    }

    fn read(ledger: &dyn Ledger) -> Self {
        Self {
            published: ledger.published_photos().ok(),
            unsettled: match ledger.unsettled() {
                Ok(list) => UnsettledState::Known(list),
                Err(e) => UnsettledState::Unknown(e.to_string()),
            },
            creations: ledger.unsettled_creations().map_err(|e| e.to_string()),
        }
    }

    fn all_settled(&self) -> bool {
        matches!(&self.unsettled, UnsettledState::Known(list) if list.is_empty())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImportJob {
    Checking,
    Importing,
}

struct CheckedPair {
    lightroom: PathBuf,
    rawmakase: PathBuf,
    report: Result<MatchReport, String>,
}

impl Drop for AccountPanel {
    fn drop(&mut self) {
        self.0.stop_sign_in();
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, PanelState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The only way controls leave the panel.
    fn render(&self, state: &PanelState) -> Vec<Control> {
        self.redactor.controls(build_controls(state))
    }

    pub(crate) fn stop_sign_in(&self) {
        if let Some(stop) = &self.lock().sign_in_stop {
            stop.store(true, Ordering::Relaxed);
        }
    }

    /// Runs `work` on a thread of its own, then `done` with the state locked,
    /// and shows the result unless `done` answers `false`.
    fn spawn<T>(
        self: &Arc<Self>,
        host: &Host,
        name: &str,
        work: impl FnOnce(&Self) -> Result<T, String> + Send + 'static,
        done: impl FnOnce(&Self, &mut PanelState, Result<T, String>) -> bool + Send + 'static,
    ) -> Result<(), String> {
        let (inner, host) = (self.clone(), host.clone());
        let thread = std::thread::Builder::new().name(name.into());
        let started = thread.spawn(move || {
            let outcome = catch_unwind(AssertUnwindSafe(|| work(&inner)))
                .unwrap_or_else(|_| Err("It stopped unexpectedly.".into()));
            let mut state = inner.lock();
            if !done(&inner, &mut state, outcome) {
                return;
            }
            let controls = inner.render(&state);
            drop(state);
            if !inner.quitting.load(Ordering::Relaxed) {
                let _ = host.panel_update(PANEL_ID, controls);
            }
        });
        started
            .map(drop)
            .map_err(|e| format!("Couldn't start: {e}"))
    }

    fn start_sign_in(self: &Arc<Self>, cx: &Context) {
        let mut state = self.lock();
        if state.signing_in {
            return;
        }
        let api_key = match read_api_key(cx.settings()) {
            Ok(key) => key,
            Err(err) => {
                state.account_error = Some(err.message);
                return;
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        state.sign_in_gen += 1;
        state.signing_in = true;
        state.sign_in_stop = Some(stop.clone());
        state.account_error = None;
        let my_gen = state.sign_in_gen;
        drop(state);

        let data_dir = cx.data_dir().to_path_buf();
        let (dir, settings) = (data_dir.clone(), cx.settings().clone());
        let work = move |inner: &Self| {
            let signed_in = || -> Result<CompletedSignIn, SmugError> {
                let pending = inner.sign_in.start(&data_dir, &api_key)?;
                (inner.opener)(&pending.authorize_url).map_err(SmugError::Refused)?;
                pending.wait(&stop)
            };
            Ok(signed_in())
        };
        // The generation check and `keep()` run under the same lock as
        // cancel_sign_in, sign_out and newer start_sign_in calls.
        let started = self.spawn(
            cx.host(),
            "smugmug-sign-in",
            work,
            move |inner, state, outcome| {
                if state.sign_in_gen != my_gen {
                    return false;
                }
                state.signing_in = false;
                state.sign_in_stop = None;
                let kept = outcome.map(|signed_in| {
                    signed_in.and_then(|completed| {
                        let name = completed.name.clone();
                        completed.keep().map(|()| name)
                    })
                });
                inner.redactor.learn(&dir, &settings);
                match kept {
                    Ok(Ok(name)) => state.signed_in_name = Some(name),
                    Ok(Err(SmugError::Cancelled)) => {}
                    Ok(Err(e)) => state.account_error = Some(e.to_string()),
                    Err(why) => state.account_error = Some(why),
                }
                true
            },
        );
        if let Err(why) = started {
            let mut state = self.lock();
            if state.sign_in_gen == my_gen {
                state.signing_in = false;
                state.sign_in_stop = None;
                state.account_error = Some(why);
            }
        }
    }

    fn cancel_sign_in(&self) {
        self.stop_sign_in();
        let mut state = self.lock();
        state.sign_in_gen += 1;
        state.sign_in_stop = None;
        state.signing_in = false;
    }

    fn sign_out(&self, data_dir: &Path) {
        self.stop_sign_in();
        let mut state = self.lock();
        state.sign_in_gen += 1;
        state.sign_in_stop = None;
        state.signing_in = false;
        match self.sign_in.sign_out(data_dir) {
            Ok(()) => {
                state.signed_in_name = None;
                state.account_error = None;
            }
            Err(e) => state.account_error = Some(e.to_string()),
        }
    }

    /// Reads a click on a pending send's button. `None` if the button isn't
    /// shown, such as a decision without a look before it.
    fn choice(&self, control: &str) -> Option<(i64, Choice)> {
        let (verb, rest) = control.split_once(SEND)?;
        let (id, key) = rest.split_once('-').unwrap_or((rest, ""));
        let id = id.parse().ok()?;
        if verb == VERB_LOOK {
            return Some((id, Choice::Look));
        }
        let state = self.lock();
        let look = state.looks.get(&id)?;
        let choice = match verb {
            VERB_RECORD => {
                let mut free = look.images.iter().filter(|(_, free)| *free);
                Choice::Record(free.find(|(i, _)| image_key(i) == key)?.0.clone())
            }
            VERB_REPLACED => Choice::Replaced,
            VERB_ABANDON => Choice::SendAgain,
            _ => return None,
        };
        Some((id, choice))
    }

    fn start_choice(self: &Arc<Self>, cx: &Context, id: i64, choice: Choice) {
        let mut state = self.lock();
        if state.deciding {
            return;
        }
        state.deciding = true;
        state.send_status = None;
        drop(state);

        let data_dir = cx.data_dir().to_path_buf();
        let api_key = read_api_key(cx.settings());
        let work = move |inner: &Self| inner.choose(&data_dir, api_key, id, choice);
        let started = self.spawn(cx.host(), "smugmug-send", work, move |_, state, outcome| {
            state.deciding = false;
            match outcome {
                Ok((look, record)) => {
                    state.looks.remove(&id);
                    state.looks.extend(look.map(|look| (id, look)));
                    state.record = record;
                    state.import_error = None;
                }
                Err(why) => state.send_status = Some(why),
            }
            true
        });
        if let Err(why) = started {
            let mut state = self.lock();
            state.deciding = false;
            state.send_status = Some(why);
        }
    }

    /// Looks at a pending send or settles it as the person chose. A send holds
    /// both locks until its reply is in, so a look always comes after that, and
    /// so does the choice that follows the look.
    fn choose(
        &self,
        data_dir: &Path,
        api_key: Result<ApiKey, RemoteError>,
        id: i64,
        choice: Choice,
    ) -> Result<(Option<Look>, Record), String> {
        let _process = self.process_lock.acquire(data_dir)?;
        let ledger =
            (self.ledger)(data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
        self.no_other_account(data_dir, &api_key, &*ledger)?;
        let pending = || match ledger.unsettled() {
            Ok(list) => Ok(list.into_iter().find(|s| s.id == id)),
            Err(e) => Err(format!("Couldn't read unconfirmed sends: {e}")),
        };
        let mut look = None;
        if let Some(sending) = pending()? {
            let _photo = self
                .photo_locks
                .acquire(&sending.photo_uuid, &self.quitting)
                .ok_or("Stopped.")?;
            // Its reply, or another click, may have settled it by now.
            if let Some(sending) = pending()? {
                let settled = match choice {
                    Choice::Look => {
                        look = Some(self.look(data_dir, api_key, &*ledger, &sending));
                        Ok(())
                    }
                    Choice::Record(image) => ledger.finish_upload(id, &image).inspect(|()| {
                        self.orders.finish_upload(id, &image.uri);
                    }),
                    Choice::Replaced => ledger.finish_replacement(id),
                    Choice::SendAgain => ledger.abandon(id).inspect(|()| {
                        self.orders.forget_upload(id);
                    }),
                };
                settled.map_err(|e| format!("Couldn't write that down: {e}"))?;
            }
        }
        Ok((look, Record::read(&*ledger)))
    }

    /// Fails if somebody else than the record's owner is signed in, or if
    /// someone is signed in and the account check fails (even when the record
    /// has no known owner yet). Explicitly signed out: the person's word is
    /// enough.
    fn no_other_account(
        &self,
        data_dir: &Path,
        api_key: &Result<ApiKey, RemoteError>,
        ledger: &dyn Ledger,
    ) -> Result<(), String> {
        let owner = ledger
            .owner()
            .map_err(|e| format!("Couldn't read the record: {e}"))?;
        let signed_in = self.sign_in.signed_in(data_dir).map_err(|e| {
            format!("Couldn't check which SmugMug account is signed in ({e}). Try again.")
        })?;
        if signed_in.is_none() {
            return Ok(());
        }
        let api_key = api_key.as_ref().map_err(|e| {
            format!(
                "Couldn't check which SmugMug account is signed in ({}). Try again.",
                e.message
            )
        })?;
        let member = (self.smugmug)(data_dir, api_key)
            .and_then(|c| c.whoami(&self.quitting))
            .map_err(|e| {
                format!("Couldn't check which SmugMug account is signed in ({e}). Try again.")
            })?;
        if let Some(owner) = owner
            && member != owner
        {
            return Err(not_theirs(&owner, &member).message);
        }
        Ok(())
    }

    fn look(
        &self,
        data_dir: &Path,
        api_key: Result<ApiKey, RemoteError>,
        ledger: &dyn Ledger,
        sending: &Sending,
    ) -> Look {
        let look = || -> Result<Look, String> {
            let api_key = api_key.map_err(|e| e.message)?;
            let client = (self.smugmug)(data_dir, &api_key).map_err(|e| e.to_string())?;
            match &sending.what {
                SendKind::Upload => {
                    let found = client
                        .find(&sending.album, &sending.file_md5, &self.quitting)
                        .map_err(|e| e.to_string())?;
                    let mut images: Vec<(RemoteImage, bool)> = Vec::new();
                    for found in found {
                        // Paging can list an image twice; its button may not.
                        if images.iter().any(|(i, _)| i.uri == found.image.uri) {
                            continue;
                        }
                        let owner = ledger
                            .copy_of_image(&found.image.uri)
                            .map_err(|e| e.to_string())?;
                        let free = owner.is_none_or(|copy| {
                            copy.photo_uuid == sending.photo_uuid && copy.album == sending.album
                        });
                        images.push((found.image, free));
                    }
                    let says = match images.len() {
                        0 => "SmugMug lists no image with exactly this file in the gallery. A new one can take a while to be listed, so check the page too.".into(),
                        n => format!(
                            "SmugMug lists {n} {} with exactly this file in the gallery. It may be older than this send, so check the page.",
                            plural(n, "image", "images")
                        ),
                    };
                    Ok(Look { says, images })
                }
                SendKind::Replace { image, before, .. } => {
                    let held = client
                        .held(image, &self.quitting)
                        .map_err(|e| e.to_string())?;
                    let says = if held.processing {
                        "SmugMug is still processing this photo. Look again later.".into()
                    } else if held.md5.eq_ignore_ascii_case(&sending.file_md5) {
                        "SmugMug now holds the new file.".into()
                    } else if held.md5.eq_ignore_ascii_case(before) {
                        "SmugMug still holds the file from before.".into()
                    } else {
                        "SmugMug now holds something else: not the new file, and not the one from before.".into()
                    };
                    let images = Vec::new();
                    Ok(Look { says, images })
                }
            }
        };
        look().unwrap_or_else(|why| Look {
            says: format!("Couldn't look ({why}). Check the page yourself."),
            images: Vec::new(),
        })
    }

    /// Brings the open catalog's SmugMug collections up to date, once
    /// Preferences is closed. With `tell`, the app then says how it went; after
    /// an export that would hide what the app says of the export.
    pub(crate) fn start_refresh(self: &Arc<Self>, cx: &Context, tell: bool) {
        self.redactor.learn(cx.data_dir(), cx.settings());
        let mut state = self.lock();
        if state.refreshing {
            // One the person asks for tells what it finds when it is done.
            state.refresh_again |= !tell;
            return;
        }
        state.refreshing = true;
        state.refreshed = None;
        drop(state);
        let data_dir = cx.data_dir().to_path_buf();
        let api_key = read_api_key(cx.settings()).ok();
        self.run_refresh(cx.host(), data_dir, api_key, tell);
    }

    fn run_refresh(
        self: &Arc<Self>,
        host: &Host,
        data_dir: PathBuf,
        api_key: Option<ApiKey>,
        tell: bool,
    ) {
        self.lock().refresh_again = false;
        let (me, next) = (self.clone(), (data_dir.clone(), api_key.clone()));
        let dir = data_dir.clone();
        let (after, host) = (host.clone(), host);
        let work = move |inner: &Self| {
            let app = (inner.app)(&data_dir);
            collections::wait_until_ready(&*app, &inner.quitting)?;
            let _process = inner.process_lock.acquire(&data_dir)?;
            let ledger =
                (inner.ledger)(&data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
            let mut done = collections::refresh(&*app, &*ledger)?;
            let client = api_key.and_then(|key| (inner.smugmug)(&data_dir, &key).ok());
            if let Some(client) = client.filter(|_| !done.unknown.is_empty())
                && same_account(&*client, &*ledger, &inner.quitting).is_ok()
            {
                collections::find_unlinked(&*client, &*ledger, &mut done, &inner.quitting);
            }
            done.save(&data_dir, &inner.redactor);
            Ok(done)
        };
        let started = self.spawn(
            host,
            "smugmug-refresh",
            work,
            move |inner, state, outcome| {
                let quitting = inner.quitting.load(Ordering::Relaxed);
                state.refreshing = state.refresh_again && !quitting;
                state.links_from = 0;
                // The export before this may have settled what the panel shows.
                if let Ok(ledger) = (inner.ledger)(&dir) {
                    state.record = Record::read(&*ledger);
                }
                state.doubts = inner.read_doubts(&dir);
                let (level, text) = match &outcome {
                    Ok(done) => (Level::Info, format_refreshed(done)),
                    Err(why) => (Level::Error, why.clone()),
                };
                let text = inner.redactor.line(&text, MAX_TOLD);
                // Sent apart: the app may answer only once the state is free.
                let again = state.refreshing;
                std::thread::spawn(move || {
                    if tell && !quitting {
                        let _ = after.notify(level, &text);
                    }
                    if again {
                        let (data_dir, api_key) = next;
                        me.run_refresh(&after, data_dir, api_key, false);
                    }
                });
                state.refreshed = Some(outcome);
                true
            },
        );
        if let Err(why) = started {
            let mut state = self.lock();
            state.refreshing = false;
            state.refreshed = Some(Err(why));
        }
    }

    /// Links a collection to the gallery the last refresh found for it, if that
    /// is still as the person saw it.
    fn start_link(self: &Arc<Self>, cx: &Context, collection: i64) {
        let mut state = self.lock();
        let offer = |state: &PanelState| {
            let done = state.refreshed.as_ref()?.as_ref().ok()?;
            let mut offers = done.unlinked.iter();
            offers.find(|u| u.collection == collection).cloned()
        };
        let Some(seen) = offer(&state).filter(|_| !state.deciding && !state.refreshing) else {
            return;
        };
        state.deciding = true;
        state.send_status = None;
        drop(state);

        let (data_dir, dir) = (cx.data_dir().to_path_buf(), cx.data_dir().to_path_buf());
        let api_key = read_api_key(cx.settings()).map_err(|e| e.message);
        let was = seen.clone();
        let work = move |inner: &Self| inner.link(&data_dir, &api_key?, &was);
        let started = self.spawn(cx.host(), "smugmug-link", work, move |inner, state, outcome| {
            state.deciding = false;
            let now = match outcome {
                Ok(now) => now,
                Err(why) => {
                    state.send_status = Some(why);
                    return true;
                }
            };
            if now.is_some() {
                let why = "That gallery changed on SmugMug, so nothing was linked. Look at it again below.";
                state.send_status = Some(why.into());
            }
            if let Some(Ok(done)) = &mut state.refreshed {
                done.unlinked.retain(|u| *u != seen);
                done.unlinked.extend(now);
                done.save(&dir, &inner.redactor);
            }
            true
        });
        if let Err(why) = started {
            let mut state = self.lock();
            state.deciding = false;
            state.send_status = Some(why);
        }
    }

    /// Answers the gallery as it is now if it isn't as it was `seen`, and links
    /// nothing then.
    fn link(
        &self,
        data_dir: &Path,
        api_key: &ApiKey,
        seen: &Unlinked,
    ) -> Result<Option<Unlinked>, String> {
        const CHANGED: &str = "That collection changed. Refresh and look again.";
        let _process = self.process_lock.acquire(data_dir)?;
        let ledger =
            (self.ledger)(data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
        let client = (self.smugmug)(data_dir, api_key).map_err(|e| e.to_string())?;
        let member = same_account(&*client, &*ledger, &self.quitting).map_err(|e| e.message)?;
        let found = galleries::find(&*client, &*ledger, &seen.path, &self.quitting);
        let (album, privacy) = match found {
            Ok(Found::There(album, privacy)) => (album, say(privacy)),
            Ok(Found::Missing(..)) => {
                return Err("SmugMug has no such gallery any more. Refresh again.".into());
            }
            Err(Problem::Smug(e)) => return Err(e.to_string()),
            Err(Problem::Person(why) | Problem::Gated(why) | Problem::Unconfirmed(why)) => {
                return Err(why);
            }
        };
        if album.uri != seen.album || privacy != seen.privacy {
            return Ok(Some(Unlinked {
                album: album.uri,
                url: album.url,
                privacy: privacy.into(),
                ..seen.clone()
            }));
        }
        for attempt in 0..collections::MAX_STALE_RETRIES {
            if (self.app)(data_dir).catalog()? != seen.catalog {
                return Err(CHANGED.into());
            }
            let view = ledger.view(&seen.catalog).map_err(|e| e.to_string())?;
            let work = plan::work(&view);
            if !view.remembered.known || work.places.get(&seen.collection) != Some(&seen.path) {
                return Err(CHANGED.into());
            }
            match ledger.link(
                &view.id,
                view.remembered.revision,
                Some(&view.fingerprint),
                seen.collection,
                &album.uri,
                &seen.path,
                None,
                Some(&member),
            ) {
                Ok(_) => return Ok(None),
                Err(e)
                    if collections::is_retryable(&e)
                        && attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(CHANGED.into())
    }

    fn read_doubts(&self, data_dir: &Path) -> Option<CatalogDoubts> {
        let catalog = (self.app)(data_dir).catalog().ok()?;
        let ledger = (self.ledger)(data_dir).ok()?;
        let view = ledger.view(&catalog).ok()?;
        Some(CatalogDoubts {
            catalog,
            lists: plan::list_doubts(&view),
            links: plan::link_doubts(&view),
        })
    }

    fn start_resolve_doubt(
        self: &Arc<Self>,
        cx: &Context,
        collection: i64,
        is_list: bool,
        keep: bool,
    ) {
        let mut state = self.lock();
        if state.deciding || state.refreshing {
            return;
        }
        let Some((catalog, action)) = state.doubts.as_ref().and_then(|d| {
            let action = if is_list {
                let seen = d.lists.iter().find(|l| l.collection == collection)?.clone();
                if keep && !seen.in_root {
                    return None;
                }
                DoubtAction::List { seen, keep }
            } else {
                let seen = d.links.iter().find(|l| l.collection == collection)?.clone();
                if keep && seen.current_kind != "collection" {
                    return None;
                }
                DoubtAction::Link { seen, keep }
            };
            Some((d.catalog.clone(), action))
        }) else {
            return;
        };
        state.deciding = true;
        state.send_status = None;
        drop(state);

        let (data_dir, dir) = (cx.data_dir().to_path_buf(), cx.data_dir().to_path_buf());
        let work = move |inner: &Self| inner.resolve_doubt(&data_dir, &catalog, &action);
        let started = self.spawn(
            cx.host(),
            "smugmug-doubt",
            work,
            move |inner, state, outcome| {
                state.deciding = false;
                state.doubts = inner.read_doubts(&dir);
                match outcome {
                    Ok(()) if is_list => {
                        if matches!(state.refreshed, Some(Err(_)))
                            && state.doubts.as_ref().is_none_or(|d| d.lists.is_empty())
                        {
                            state.refreshed = None;
                        }
                    }
                    Ok(()) => {}
                    Err(why) => state.send_status = Some(why),
                }
                true
            },
        );
        if let Err(why) = started {
            let mut state = self.lock();
            state.deciding = false;
            state.send_status = Some(why);
        }
    }

    fn resolve_doubt(
        &self,
        data_dir: &Path,
        catalog: &Path,
        action: &DoubtAction,
    ) -> Result<(), String> {
        const CHANGED: &str = "That collection changed. Refresh and look again.";
        let _process = self.process_lock.acquire(data_dir)?;
        let ledger =
            (self.ledger)(data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
        for attempt in 0..collections::MAX_STALE_RETRIES {
            if (self.app)(data_dir).catalog()? != catalog {
                return Err(CHANGED.into());
            }
            let view = ledger.view(catalog).map_err(|e| e.to_string())?;
            let res = match action {
                DoubtAction::List { seen, keep } => {
                    let ok = plan::list_doubts(&view)
                        .into_iter()
                        .find(|d| d.collection == seen.collection)
                        .is_some_and(|now| now == *seen && (!keep || now.in_root));
                    if !ok {
                        return Err(CHANGED.into());
                    }
                    ledger.resolve_list(
                        &view.id,
                        view.remembered.revision,
                        Some(&view.fingerprint),
                        seen.collection,
                        keep.then_some(seen.current_name.as_str()),
                    )
                }
                DoubtAction::Link { seen, keep } => {
                    let ok = plan::link_doubts(&view)
                        .into_iter()
                        .find(|d| d.collection == seen.collection)
                        .is_some_and(|now| {
                            now == *seen && (!keep || now.current_kind == "collection")
                        });
                    if !ok {
                        return Err(CHANGED.into());
                    }
                    let hold = if *keep {
                        std::collections::BTreeSet::new()
                    } else {
                        view.members
                            .get(&seen.collection)
                            .into_iter()
                            .flatten()
                            .copied()
                            .filter(|p| view.uuids.contains_key(p))
                            .collect()
                    };
                    ledger.resolve_link(
                        &view.id,
                        view.remembered.revision,
                        Some(&view.fingerprint),
                        seen.collection,
                        keep.then_some(seen.current_name.as_str()),
                        &hold,
                    )
                }
            };
            match res {
                Ok(_) => return Ok(()),
                Err(e)
                    if collections::is_retryable(&e)
                        && attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(CHANGED.into())
    }

    /// Settles a creation as the person said.
    fn start_settle(self: &Arc<Self>, cx: &Context, id: i64, created: bool) {
        let mut state = self.lock();
        if state.deciding {
            return;
        }
        state.deciding = true;
        state.send_status = None;
        drop(state);
        let data_dir = cx.data_dir().to_path_buf();
        let api_key = read_api_key(cx.settings());
        let work = move |inner: &Self| inner.settle_creation(&data_dir, &api_key, id, created);
        let started = self.spawn(cx.host(), "smugmug-creation", work, |_, state, outcome| {
            state.deciding = false;
            match outcome {
                Ok(record) => state.record = record,
                Err(why) => state.send_status = Some(why),
            }
            true
        });
        if let Err(why) = started {
            let mut state = self.lock();
            state.deciding = false;
            state.send_status = Some(why);
        }
    }

    fn settle_creation(
        &self,
        data_dir: &Path,
        api_key: &Result<ApiKey, RemoteError>,
        id: i64,
        created: bool,
    ) -> Result<Record, String> {
        // A creation holds this lock until its reply is in.
        let _process = self.process_lock.acquire_alone(data_dir)?;
        let ledger =
            (self.ledger)(data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
        self.no_other_account(data_dir, api_key, &*ledger)?;
        ledger
            .settle_creation(id, created)
            .map_err(|e| e.to_string())?;
        Ok(Record::read(&*ledger))
    }

    /// Checks the chosen catalogs, or imports what the last check showed.
    fn start_import(self: &Arc<Self>, cx: &Context, job: ImportJob) {
        let mut state = self.lock();
        if state.job.is_some() {
            return;
        }
        let (Some(lightroom), Some(rawmakase)) =
            (state.lightroom_path.clone(), state.rawmakase_path.clone())
        else {
            state.import_error = Some("Choose both catalog files first.".into());
            return;
        };
        let approved = match job {
            ImportJob::Checking => {
                state.last_check = None;
                None
            }
            ImportJob::Importing => match approved_plan(&state) {
                Some(plan) => Some(plan.to_string()),
                None => return,
            },
        };
        state.job = Some(job);
        state.import_result = None;
        state.import_error = None;
        drop(state);

        let data_dir = cx.data_dir().to_path_buf();
        let (lr, rm) = (lightroom.clone(), rawmakase.clone());
        let work = move |inner: &Self| {
            // An import may add or move copies a delivery has already read.
            let _process = match job {
                ImportJob::Checking => inner.process_lock.acquire(&data_dir)?,
                ImportJob::Importing => inner.process_lock.acquire_alone(&data_dir)?,
            };
            let ledger =
                (inner.ledger)(&data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
            let report = ledger
                .import(&lr, &rm, approved.as_deref())
                .map_err(|e| e.to_string());
            Ok((report, Record::read(&*ledger)))
        };
        let started = self.spawn(cx.host(), "smugmug-import", work, move |_, state, outcome| {
            state.job = None;
            let report = outcome.and_then(|(report, record)| {
                state.record = record;
                report
            });
            match (job, report) {
                (ImportJob::Checking, report) => {
                    state.last_check = Some(CheckedPair {
                        lightroom,
                        rawmakase,
                        report,
                    });
                }
                (ImportJob::Importing, Ok(report)) => {
                    state.last_check = None;
                    state.import_result = Some(format_import_done(&report));
                }
                (ImportJob::Importing, Err(why)) if why.contains("plan changed") => {
                    state.last_check = None;
                    state.import_error = Some(
                        "The catalogs or record changed since Check — run Check again before importing."
                            .into(),
                    );
                }
                (ImportJob::Importing, Err(why)) => state.import_error = Some(why),
            }
            true
        });
        if let Err(why) = started {
            let mut state = self.lock();
            state.job = None;
            state.import_error = Some(why);
        }
    }
}

impl AccountPanel {
    fn learn(&self, cx: &Context) {
        self.0.redactor.learn(cx.data_dir(), cx.settings());
    }
}

impl Panel for AccountPanel {
    fn open(&mut self, cx: &Context) -> Result<Vec<Control>, RemoteError> {
        self.learn(cx);
        let record = match (self.0.ledger)(cx.data_dir()) {
            Ok(ledger) => Record::read(&*ledger),
            Err(e) => Record::unread(&e.to_string()),
        };
        let mut state = self.0.lock();
        state.record = record;
        state.looks.clear();
        if !state.signing_in {
            match self.0.sign_in.signed_in(cx.data_dir()) {
                Ok(name) => {
                    state.signed_in_name = name;
                    state.account_error = None;
                }
                Err(e) => state.account_error = Some(e.to_string()),
            }
        }
        if state.refreshed.is_none() && !state.refreshing {
            state.refreshed = Refreshed::last(cx.data_dir()).map(Ok);
        }
        state.doubts = self.0.read_doubts(cx.data_dir());
        if !state.rawmakase_chosen && state.job.is_none() {
            let open = (self.0.app)(cx.data_dir()).catalog().ok();
            if state.rawmakase_path != open {
                state.rawmakase_path = open;
                state.import_result = None;
                state.import_error = None;
            }
        }
        Ok(self.0.render(&state))
    }

    fn changed(
        &mut self,
        cx: &Context,
        control: &str,
        value: Value,
    ) -> Result<Vec<Control>, RemoteError> {
        self.learn(cx);
        if control == CTRL_PAGE {
            let page = [PAGE_SYNC, PAGE_SETUP].into_iter().find(|p| value == *p);
            let mut state = self.0.lock();
            state.page = Some(page.ok_or_else(|| invalid(format!("no page {value}")))?);
            return Ok(self.0.render(&state));
        }
        let path = match value {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) => Some(PathBuf::from(s)),
            _ => return Err(invalid(format!("{control} expects a file path"))),
        };
        let mut state = self.0.lock();
        if control == CTRL_RAWMAKASE {
            state.rawmakase_chosen = path.is_some();
        }
        let chosen = match control {
            CTRL_LIGHTROOM => &mut state.lightroom_path,
            CTRL_RAWMAKASE => &mut state.rawmakase_path,
            _ => return Err(invalid(format!("unknown control {control}"))),
        };
        if *chosen != path {
            *chosen = path;
            state.import_result = None;
            state.import_error = None;
        }
        Ok(self.0.render(&state))
    }

    fn clicked(&mut self, cx: &Context, control: &str) -> Result<Vec<Control>, RemoteError> {
        self.learn(cx);
        match control {
            CTRL_SIGN_IN => self.0.start_sign_in(cx),
            CTRL_CANCEL_SIGN_IN => self.0.cancel_sign_in(),
            CTRL_SIGN_OUT => self.0.sign_out(cx.data_dir()),
            CTRL_REFRESH => self.0.start_refresh(cx, true),
            CTRL_MORE_LINKS => {
                let mut state = self.0.lock();
                let links = match &state.refreshed {
                    Some(Ok(done)) => done.unlinked.len(),
                    _ => 0,
                };
                let next = state.links_from + MAX_SHOWN_LINKS;
                state.links_from = if next < links { next } else { 0 };
            }
            CTRL_CHECK => self.0.start_import(cx, ImportJob::Checking),
            CTRL_IMPORT => self.0.start_import(cx, ImportJob::Importing),
            _ if control.contains(SEND) => {
                if let Some((id, choice)) = self.0.choice(control) {
                    self.0.start_choice(cx, id, choice);
                }
            }
            _ => {
                let id = |verb: &str| control.strip_prefix(verb)?.parse().ok();
                if let Some(collection) = id(LINK) {
                    self.0.start_link(cx, collection);
                } else if let Some(collection) = id(KEEP_LIST) {
                    self.0.start_resolve_doubt(cx, collection, true, true);
                } else if let Some(collection) = id(RETIRE_LIST) {
                    self.0.start_resolve_doubt(cx, collection, true, false);
                } else if let Some(collection) = id(KEEP_LINK) {
                    self.0.start_resolve_doubt(cx, collection, false, true);
                } else if let Some(collection) = id(DROP_LINK) {
                    self.0.start_resolve_doubt(cx, collection, false, false);
                } else if let Some(creation) = id(CREATED) {
                    self.0.start_settle(cx, creation, true);
                } else if let Some(creation) = id(NOT_CREATED) {
                    self.0.start_settle(cx, creation, false);
                } else {
                    return Err(invalid(format!("{control} is not a button")));
                }
            }
        }
        Ok(self.0.render(&self.0.lock()))
    }
}

fn invalid(why: String) -> RemoteError {
    RemoteError::new(ErrorCode::InvalidRequest, why)
}

/// The plan Import may apply: from a check of the chosen catalogs, with nothing
/// running and no send unsettled.
fn approved_plan(state: &PanelState) -> Option<&str> {
    let checked = state.last_check.as_ref()?;
    let report = checked.report.as_ref().ok()?;
    let ready = state.job.is_none()
        && !state.deciding
        && state.record.all_settled()
        && state.lightroom_path.as_ref() == Some(&checked.lightroom)
        && state.rawmakase_path.as_ref() == Some(&checked.rawmakase)
        && report.matched > 0;
    ready.then_some(&report.plan)
}

/// Which galleries got no collection, and why.
fn skipped(done: &Refreshed) -> Vec<String> {
    let mut says = Vec::new();
    let galleries = |n: usize| format!("{n} {}", plural(n, "gallery", "galleries"));
    if done.unplaced > 0 {
        says.push(format!(
            "{} skipped: run Check and Import once more to learn their folders",
            galleries(done.unplaced)
        ));
    }
    if !done.blocked.is_empty() {
        says.push(format!(
            "{} skipped: something else has the name",
            galleries(done.blocked.len())
        ));
    }
    says
}

fn format_refreshed(done: &Refreshed) -> String {
    let count = |n: usize, one: &str, many: &str| format!("{n} {}", plural(n, one, many));
    let mut says = Vec::new();
    let new: usize = done.publish.values().map(Vec::len).sum();
    if new > 0 {
        says.push(count(new, "photo to publish", "photos to publish"));
    }
    match done.edited.len() {
        0 if new > 0 => {}
        0 => says.push("Nothing needs publishing".into()),
        n => says.push(count(n, "photo to republish", "photos to republish")),
    }
    let added: usize = done.added.values().map(Vec::len).sum();
    if added > 0 {
        let added = count(added, "photo", "photos");
        says.push(format!("{added} added to collections"));
    }
    says.extend(skipped(done));
    says.extend(done.duplicate_lists.iter().cloned());
    says.extend(done.blocked_lists.iter().cloned());
    says.extend(done.link_doubts.iter().cloned());
    says.join(" · ")
}

/// The most photos or galleries a list in the panel names.
const MAX_ROWS: usize = 50;
const MAX_NAMES: usize = 10;

/// What waits for an export, and what the last refresh did. The app gives the
/// labels on the left little room, so gallery names go on the right.
fn refreshed_controls(done: &Refreshed, links_from: usize, busy: bool) -> Vec<Control> {
    let mut out = Vec::new();
    let mut row = |label: &str, total: String, lines: Vec<String>| {
        let more = lines.len().saturating_sub(MAX_ROWS);
        let mut text = std::iter::once(total)
            .chain(lines.into_iter().take(MAX_ROWS))
            .collect::<Vec<_>>();
        if more > 0 {
            text.push(format!("and {more} more"));
        }
        out.push(label_control(label, &text.join("\n")));
    };
    let photos = |n: usize| format!("{n} {}", plural(n, "photo", "photos"));
    let by_gallery = |list: &BTreeMap<String, Vec<String>>| {
        let total = photos(list.values().map(Vec::len).sum());
        let line = |(gallery, names): (&String, &Vec<String>)| {
            let new = if done.create.contains(gallery) {
                " (new, unlisted)"
            } else {
                ""
            };
            format!("{gallery}{new}: {}", named(names))
        };
        (total, list.iter().map(line).collect::<Vec<_>>())
    };

    let (total, lines) = by_gallery(&done.publish);
    row("To publish", total, lines);
    let edited = done.edited.iter();
    let edited = edited.map(|(photo, galleries)| format!("{photo}: {}", named(galleries)));
    row("To republish", photos(done.edited.len()), edited.collect());
    if done.aside > 0 {
        let help = "Held back from new Sync uploads. To publish one, add it to Needs publishing.";
        row(plan::NEVER, photos(done.aside), vec![help.into()]);
    }
    if done.ignored > 0 {
        let help = "Already missing from a gallery when syncing began, so left that way. Nothing to do. To send one, add it to Needs publishing.";
        row("Old gaps", photos(done.ignored), vec![help.into()]);
    }
    if !done.link_doubts.is_empty() {
        let total = format!("{} left out", done.link_doubts.len(),);
        row("In doubt", total, done.link_doubts.clone());
    }
    if !done.duplicate_lists.is_empty() {
        let total = format!(
            "{} duplicate {}",
            done.duplicate_lists.len(),
            plural(done.duplicate_lists.len(), "list", "lists")
        );
        row("Lists", total, done.duplicate_lists.clone());
    }
    if !done.blocked_lists.is_empty() {
        let total = format!(
            "{} blocked {}",
            done.blocked_lists.len(),
            plural(done.blocked_lists.len(), "collection", "collections")
        );
        row("Blocked", total, done.blocked_lists.clone());
    }
    if !done.added.is_empty() {
        let (total, lines) = by_gallery(&done.added);
        row("Added", total, lines);
    }
    let skipped = skipped(done);
    if !skipped.is_empty() {
        row("Skipped", skipped.join("\n"), done.blocked.clone());
    }
    // Linking some can leave none on the last page.
    let unlinked = done.unlinked.len();
    let from = if links_from < unlinked { links_from } else { 0 };
    for found in done.unlinked.iter().skip(from).take(MAX_SHOWN_LINKS) {
        let gallery = show(&found.path);
        out.push(label_control(
            "Same name",
            &format!(
                "SmugMug already has a gallery {gallery}, which is {}. Nothing is published there unless you link it.\n{}",
                found.privacy, found.url
            ),
        ));
        let id = format!("{LINK}{}", found.collection);
        out.push(button_control(&id, "Link to this gallery", busy));
    }
    if unlinked > MAX_SHOWN_LINKS {
        let last = unlinked.min(from + MAX_SHOWN_LINKS);
        let shown = format!("{}–{last} of {unlinked} galleries to link", from + 1);
        out.push(label_control("Same name", &shown));
        out.push(button_control(CTRL_MORE_LINKS, "Show others", false));
    }
    if done.at > 0 {
        out.push(label_control("Refreshed", &format_time(done.at)));
    }
    out
}

fn named(names: &[String]) -> String {
    let mut text = names[..names.len().min(MAX_NAMES)].join(", ");
    if names.len() > MAX_NAMES {
        text += &format!(" and {} more", names.len() - MAX_NAMES);
    }
    text
}

fn image_key(image: &RemoteImage) -> &str {
    image.uri.rsplit('/').next().unwrap_or_default()
}

/// Local date and time.
pub(crate) fn format_time(unix_secs: i64) -> String {
    jiff::Timestamp::from_second(unix_secs).map_or_else(
        |_| "at an unknown time".into(),
        |at| {
            let at = at.to_zoned_datetime(jiff::tz::TimeZone::system());
            at.strftime("%Y-%m-%d %H:%M").to_string()
        },
    )
}

/// One pending send: what it was, what a look showed, and the decisions.
fn send_controls(sending: &Sending, look: Option<&Look>, busy: bool, out: &mut Vec<Control>) {
    let button = |verb: &str, key: &str, title: &str| {
        button_control(&format!("{verb}{SEND}{}{key}", sending.id), title, busy)
    };
    let kind = match sending.what {
        SendKind::Upload => "Upload",
        SendKind::Replace { .. } => "Replacement",
    };
    let gallery = sending.gallery.as_ref().unwrap_or(&sending.album);
    let time = format_time(sending.started);
    let file = &sending.file_name;
    out.push(label_control(kind, &format!("{gallery} · {file} · {time}")));
    if let Some(link) = &sending.link {
        out.push(label_control("Page", link));
    } else if let SendKind::Replace { image, .. } = &sending.what {
        out.push(label_control("Image", image));
    }
    out.push(button(VERB_LOOK, "", "Look on SmugMug"));
    let Some(look) = look else { return };

    out.push(help_control(&look.says));
    match sending.what {
        SendKind::Upload => {
            for (image, free) in look.images.iter().take(MAX_SHOWN_IMAGES) {
                let page = image.url.as_ref().unwrap_or(&image.uri);
                out.push(label_control("Image", page));
                out.push(if *free {
                    button(VERB_RECORD, &format!("-{}", image_key(image)), "This is it")
                } else {
                    help_control("Already recorded for another photo or gallery.")
                });
            }
            if let Some(more) = look.images.len().checked_sub(MAX_SHOWN_IMAGES + 1) {
                out.push(help_control(&format!("…and {} more", more + 1)));
            }
            out.push(help_control(
                "Open the gallery and check first. If the photo did arrive, sending it again can publish it twice.",
            ));
            out.push(button(
                VERB_ABANDON,
                "",
                "It isn't there, allow sending again",
            ));
        }
        SendKind::Replace { .. } => {
            out.push(help_control(
                "Open the photo's page and check which version it shows first.",
            ));
            out.push(button(VERB_REPLACED, "", "The new version is there"));
            out.push(button(
                VERB_ABANDON,
                "",
                "It wasn't replaced, allow sending again",
            ));
        }
    }
}

fn build_controls(state: &PanelState) -> Vec<Control> {
    let mut account = Vec::new();
    if state.signing_in {
        account.push(label_control(
            "Account",
            "Signing in — finish in your browser",
        ));
        account.push(progress_control());
        account.push(button_control(CTRL_CANCEL_SIGN_IN, "Cancel", false));
    } else if let Some(name) = &state.signed_in_name {
        account.push(label_control("Signed in as", name));
        account.push(button_control(CTRL_SIGN_OUT, "Sign out", false));
    } else {
        account.push(label_control("Account", "Not signed in"));
        account.push(button_control(CTRL_SIGN_IN, "Sign in", false));
    }
    if let Some(err) = &state.account_error {
        account.push(help_control(err));
    }
    account.push(label_control(
        "Published photos",
        &format_published(state.record.published),
    ));

    let mut sync = Vec::new();
    let busy_sending = state.deciding || state.refreshing;
    if !state.record.all_settled() {
        let mut unconfirmed = Vec::new();
        match &state.record.unsettled {
            UnsettledState::Unknown(why) => {
                unconfirmed.push(label_control(
                    "Pending",
                    "Unknown — couldn't read unconfirmed sends",
                ));
                unconfirmed.push(help_control(why));
            }
            UnsettledState::Known(list) => {
                let n = list.len();
                unconfirmed.push(label_control(
                    "Pending",
                    &format!("{n} unconfirmed {}", plural(n, "send", "sends")),
                ));
                unconfirmed.push(help_control(
                    "SmugMug never confirmed these, so nothing more is sent for their photos until you say what happened. Look on SmugMug, check the page, then choose.",
                ));
                for sending in list.iter().take(MAX_SHOWN_UNSETTLED) {
                    let look = state.looks.get(&sending.id);
                    send_controls(sending, look, state.deciding, &mut unconfirmed);
                }
                if n > MAX_SHOWN_UNSETTLED {
                    let more = n - MAX_SHOWN_UNSETTLED;
                    unconfirmed.push(help_control(&format!("…and {more} more")));
                }
            }
        }
        if state.deciding {
            unconfirmed.push(progress_control());
        }
        if let Some(status) = &state.send_status {
            unconfirmed.push(help_control(status));
        }
        sync.push(section_control("Unconfirmed sends", unconfirmed));
    }
    if let Err(why) = &state.record.creations
        && matches!(state.record.unsettled, UnsettledState::Known(_))
    {
        let why = format!("Couldn't read which galleries are unconfirmed: {why}");
        sync.push(help_control(&why));
    }
    let pending = state.record.creations.as_deref().unwrap_or_default();
    if !pending.is_empty() {
        let mut creations = vec![help_control(
            "SmugMug never confirmed creating these. Look for them on your site first: after you say it isn't there, the next export creates it once more. If it is there, refresh afterwards and link it.",
        )];
        for creation in pending.iter().take(MAX_SHOWN_CREATIONS) {
            let what = if creation.folder { "Folder" } else { "Gallery" };
            let time = format_time(creation.started);
            creations.push(label_control(what, &format!("{} · {time}", creation.shown)));
            let id = creation.id;
            creations.push(button_control(
                &format!("{CREATED}{id}"),
                "It's there",
                busy_sending,
            ));
            creations.push(button_control(
                &format!("{NOT_CREATED}{id}"),
                "It isn't there",
                busy_sending,
            ));
        }
        if let Some(more) = pending.len().checked_sub(MAX_SHOWN_CREATIONS + 1) {
            creations.push(help_control(&format!("…and {} more", more + 1)));
        }
        sync.push(section_control("Unconfirmed galleries", creations));
    }
    if state.record.all_settled()
        && let Some(status) = &state.send_status
    {
        sync.push(help_control(status));
    }

    if let Some(doubts) = &state.doubts
        && (!doubts.lists.is_empty() || !doubts.links.is_empty())
    {
        let mut items = Vec::new();
        let mut shown = 0usize;
        let total = doubts.lists.len() + doubts.links.len();
        for d in &doubts.lists {
            if shown >= MAX_SHOWN_DOUBTS {
                break;
            }
            items.push(label_control("List", &plan::list_doubt_text(d)));
            if d.in_root {
                items.push(button_control(
                    &format!("{KEEP_LIST}{}", d.collection),
                    "It's still the list",
                    busy_sending,
                ));
            }
            items.push(button_control(
                &format!("{RETIRE_LIST}{}", d.collection),
                "It's my own collection",
                busy_sending,
            ));
            shown += 1;
        }
        for d in &doubts.links {
            if shown >= MAX_SHOWN_DOUBTS {
                break;
            }
            let text = if d.current_kind == "collection" {
                format!(
                    "{} used to be {}. Nothing is sent for it until you choose.",
                    d.current_name, d.gallery
                )
            } else {
                format!(
                    "{} (was {}) is no longer a collection.",
                    d.current_name, d.gallery
                )
            };
            items.push(label_control("Gallery", &text));
            if d.current_kind == "collection" {
                items.push(button_control(
                    &format!("{KEEP_LINK}{}", d.collection),
                    &format!("Still {}", d.gallery),
                    busy_sending,
                ));
            }
            items.push(button_control(
                &format!("{DROP_LINK}{}", d.collection),
                "Something else",
                busy_sending,
            ));
            shown += 1;
        }
        if total > MAX_SHOWN_DOUBTS {
            items.push(help_control(&format!(
                "…and {} more",
                total - MAX_SHOWN_DOUBTS
            )));
        }
        sync.push(section_control("Collections to confirm", items));
    }

    match &state.refreshed {
        Some(Ok(done)) => sync.extend(refreshed_controls(done, state.links_from, busy_sending)),
        Some(Err(why)) => sync.push(help_control(why)),
        None => {}
    }
    sync.push(button_control(CTRL_REFRESH, "Refresh", state.refreshing));
    sync.push(help_control(if state.refreshing {
        "Close Preferences and it goes ahead."
    } else {
        "Lists what changed in the Library's collections under SmugMug. Then select Needs publishing and Needs republishing there, and export with Sync galleries."
    }));
    let busy = state.job.is_some();
    let have_both = state.lightroom_path.is_some() && state.rawmakase_path.is_some();
    let mut lightroom = vec![
        Control {
            id: Some(CTRL_LIGHTROOM.into()),
            label: Some("Lightroom catalog".into()),
            help: None,
            visible_when: None,
            disabled: busy,
            kind: ControlKind::File {
                value: state
                    .lightroom_path
                    .as_ref()
                    .map(|p| p.display().to_string()),
                extensions: vec!["lrcat".into()],
            },
        },
        Control {
            id: Some(CTRL_RAWMAKASE.into()),
            label: Some("RAWmakase catalog".into()),
            help: None,
            visible_when: None,
            disabled: busy,
            kind: ControlKind::File {
                value: state
                    .rawmakase_path
                    .as_ref()
                    .map(|p| p.display().to_string()),
                extensions: vec!["rawmakase".into()],
            },
        },
        button_control(CTRL_CHECK, "Check", busy || !have_both),
        button_control(CTRL_IMPORT, "Import", approved_plan(state).is_none()),
    ];

    match &state.record.unsettled {
        UnsettledState::Unknown(_) => {
            lightroom.push(help_control(
                "Import is blocked because unconfirmed sends couldn't be read.",
            ));
        }
        UnsettledState::Known(list) if !list.is_empty() => {
            lightroom.push(help_control(
                "Import is blocked by unconfirmed sends — resolve them above first.",
            ));
        }
        UnsettledState::Known(_) => {}
    }

    match state.job {
        Some(ImportJob::Checking) => {
            lightroom.push(label_control("Status", "Checking catalogs…"));
            lightroom.push(progress_control());
        }
        Some(ImportJob::Importing) => {
            lightroom.push(label_control("Status", "Importing galleries…"));
            lightroom.push(progress_control());
        }
        None => {}
    }

    if let Some(done) = &state.import_result {
        lightroom.push(label_control("Result", done));
    }
    if let Some(err) = &state.import_error {
        lightroom.push(help_control(err));
    }

    let check_matches_current = state.last_check.as_ref().is_some_and(|c| {
        state.lightroom_path.as_ref() == Some(&c.lightroom)
            && state.rawmakase_path.as_ref() == Some(&c.rawmakase)
    });
    if check_matches_current && let Some(checked) = &state.last_check {
        match &checked.report {
            Ok(report) => {
                lightroom.push(label_control("Check", &format_check_report(report)));
                for problem in report.problems.iter().take(MAX_SHOWN_PROBLEMS) {
                    lightroom.push(help_control(problem));
                }
                if report.problems.len() > MAX_SHOWN_PROBLEMS {
                    let more = report.problems.len() - MAX_SHOWN_PROBLEMS;
                    lightroom.push(help_control(&format!("…and {more} more")));
                }
            }
            Err(err) => {
                lightroom.push(help_control(&format!("Check failed: {err}")));
            }
        }
    }

    let setup = vec![
        section_control("Account", account),
        section_control("Bring in Lightroom galleries", lightroom),
    ];
    let first = match state.signed_in_name.is_some() {
        true => PAGE_SYNC,
        false => PAGE_SETUP,
    };
    let page = state.page.unwrap_or(first);
    let option = |id: &str, title: &str| PageOption {
        id: id.into(),
        title: title.into(),
    };
    let mut controls = vec![Control {
        id: Some(CTRL_PAGE.into()),
        kind: ControlKind::Segmented {
            options: vec![option(PAGE_SYNC, "Sync"), option(PAGE_SETUP, "Setup")],
            value: page.into(),
        },
        ..help_control("")
    }];
    for (id, page) in [(PAGE_SYNC, sync), (PAGE_SETUP, setup)] {
        controls.extend(page.into_iter().map(|control| Control {
            visible_when: Some(Condition {
                control: CTRL_PAGE.into(),
                equals: id.into(),
            }),
            ..control
        }));
    }
    controls
}

fn section_control(title: &str, controls: Vec<Control>) -> Control {
    Control {
        id: None,
        label: None,
        help: None,
        visible_when: None,
        disabled: false,
        kind: ControlKind::Section {
            title: title.into(),
            controls,
            collapsed: false,
        },
    }
}

fn format_published(count: Option<usize>) -> String {
    match count {
        None => "Couldn't read the record".into(),
        Some(0) => "None yet".into(),
        Some(1) => "1 photo".into(),
        Some(n) => format!("{n} photos"),
    }
}

fn format_check_report(report: &MatchReport) -> String {
    let mut parts = vec![format!(
        "Matched {} {} of {} {} in {} {} ({} in Lightroom)",
        report.matched,
        plural(report.matched, "copy", "copies"),
        report.photos,
        plural(report.photos, "photo", "photos"),
        report.galleries,
        plural(report.galleries, "gallery", "galleries"),
        report.published,
    )];
    if report.already_known > 0 {
        parts.push(format!("{} already known", report.already_known));
    }
    if report.missing > 0 {
        parts.push(format!("{} missing from this catalog", report.missing));
    }
    if report.other_services > 0 {
        parts.push(format!("{} on other services", report.other_services));
    }
    parts.join(" · ")
}

fn format_import_done(report: &MatchReport) -> String {
    format!(
        "Imported {} {} of {} {} across {} {}",
        report.matched,
        plural(report.matched, "copy", "copies"),
        report.photos,
        plural(report.photos, "photo", "photos"),
        report.galleries,
        plural(report.galleries, "gallery", "galleries"),
    )
}

fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 { one } else { many }
}

fn label_control(label: &str, text: &str) -> Control {
    Control {
        id: None,
        label: Some(label.into()),
        help: None,
        visible_when: None,
        disabled: false,
        kind: ControlKind::Label { text: text.into() },
    }
}

fn help_control(text: &str) -> Control {
    Control {
        id: None,
        label: None,
        help: None,
        visible_when: None,
        disabled: false,
        kind: ControlKind::Help { text: text.into() },
    }
}

fn button_control(id: &str, title: &str, disabled: bool) -> Control {
    Control {
        id: Some(id.into()),
        label: None,
        help: None,
        visible_when: None,
        disabled,
        kind: ControlKind::Button {
            title: title.into(),
        },
    }
}

fn progress_control() -> Control {
    Control {
        id: None,
        label: None,
        help: None,
        visible_when: None,
        disabled: false,
        kind: ControlKind::Progress { value: None },
    }
}
