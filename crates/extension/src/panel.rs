//! Preferences panel: SmugMug account sign-in/out, known published photos,
//! the person's decisions about unconfirmed sends, and dry-run + approved-plan
//! import of Lightroom galleries.
use crate::collections::{self, Refreshed};
use crate::locks::{PhotoLocks, ProcessLock};
use crate::redact::Redactor;
use crate::{
    AppFactory, BrowserOpener, CompletedSignIn, LedgerFactory, PANEL_ID, SETTING_API_SECRET,
    SignIn, SmugFactory, read_api_key, setting,
};
use contract::{ApiKey, Ledger, MatchReport, RemoteImage, SendKind, Sending, SmugError};
use rawmakase_extension::protocol::controls::{Control, ControlKind};
use rawmakase_extension::protocol::method::Level;
use rawmakase_extension::{Context, ErrorCode, Panel, RemoteError};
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

pub(crate) struct AccountPanel(pub(crate) Arc<Inner>);

pub(crate) struct Inner {
    pub(crate) smugmug: SmugFactory,
    pub(crate) ledger: LedgerFactory,
    pub(crate) sign_in: Arc<dyn SignIn>,
    pub(crate) opener: BrowserOpener,
    pub(crate) app: AppFactory,
    pub(crate) process_lock: Arc<ProcessLock>,
    pub(crate) photo_locks: Arc<PhotoLocks>,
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
    Look(Result<ApiKey, RemoteError>),
    Record(RemoteImage),
    Replaced,
    SendAgain,
}

#[derive(Default)]
pub(crate) struct PanelState {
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
    /// What the last refresh did, or why it stopped.
    refreshed: Option<Result<Refreshed, String>>,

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
#[derive(Default)]
struct Record {
    /// Photos in the ledger; `None` if it couldn't be read.
    published: Option<usize>,
    unsettled: UnsettledState,
}

impl Record {
    fn read(ledger: &dyn Ledger) -> Self {
        Self {
            published: ledger.published_photos().ok(),
            unsettled: match ledger.unsettled() {
                Ok(list) => UnsettledState::Known(list),
                Err(e) => UnsettledState::Unknown(e.to_string()),
            },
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
        cx: &Context,
        name: &str,
        work: impl FnOnce(&Self) -> Result<T, String> + Send + 'static,
        done: impl FnOnce(&Self, &mut PanelState, Result<T, String>) -> bool + Send + 'static,
    ) -> Result<(), String> {
        let (inner, host) = (self.clone(), cx.host().clone());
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
        let (dir, secret) = (data_dir.clone(), api_key.secret.clone());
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
        let started = self.spawn(cx, "smugmug-sign-in", work, move |inner, state, outcome| {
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
            inner.redactor.learn(&dir, &secret);
            match kept {
                Ok(Ok(name)) => state.signed_in_name = Some(name),
                Ok(Err(SmugError::Cancelled)) => {}
                Ok(Err(e)) => state.account_error = Some(e.to_string()),
                Err(why) => state.account_error = Some(why),
            }
            true
        });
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
    fn choice(&self, cx: &Context, control: &str) -> Option<(i64, Choice)> {
        let (verb, rest) = control.split_once(SEND)?;
        let (id, key) = rest.split_once('-').unwrap_or((rest, ""));
        let id = id.parse().ok()?;
        if verb == VERB_LOOK {
            return Some((id, Choice::Look(read_api_key(cx.settings()))));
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
        let work = move |inner: &Self| inner.choose(&data_dir, id, choice);
        let started = self.spawn(cx, "smugmug-send", work, move |_, state, outcome| {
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
        id: i64,
        choice: Choice,
    ) -> Result<(Option<Look>, Record), String> {
        let _process = self.process_lock.acquire(data_dir)?;
        let ledger =
            (self.ledger)(data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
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
                    Choice::Look(api_key) => {
                        look = Some(self.look(data_dir, api_key, &*ledger, &sending));
                        Ok(())
                    }
                    Choice::Record(image) => ledger.finish_upload(id, &image),
                    Choice::Replaced => ledger.finish_replacement(id),
                    Choice::SendAgain => ledger.abandon(id),
                };
                settled.map_err(|e| format!("Couldn't write that down: {e}"))?;
            }
        }
        Ok((look, Record::read(&*ledger)))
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
                SendKind::Replace { image, backup } => {
                    let held = client
                        .held(image, &self.quitting)
                        .map_err(|e| e.to_string())?;
                    let says = if held.processing {
                        "SmugMug is still processing this photo. Look again later.".into()
                    } else if held.md5.eq_ignore_ascii_case(&sending.file_md5) {
                        "SmugMug now holds the new file.".into()
                    } else if held.md5.eq_ignore_ascii_case(&backup.md5) {
                        let name = backup.path.file_name().unwrap_or_default();
                        format!(
                            "SmugMug now holds the file that was backed up before, {}.",
                            name.to_string_lossy()
                        )
                    } else {
                        "SmugMug now holds something else: not the new file, and not the one that was backed up.".into()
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
        let secret = setting(cx.settings(), SETTING_API_SECRET);
        self.redactor.learn(cx.data_dir(), &secret);
        let mut state = self.lock();
        if state.refreshing {
            return;
        }
        state.refreshing = true;
        state.refreshed = None;
        drop(state);

        let data_dir = cx.data_dir().to_path_buf();
        let work = move |inner: &Self| {
            let app = (inner.app)(&data_dir);
            collections::wait_until_ready(&*app, &inner.quitting)?;
            let _process = inner.process_lock.acquire(&data_dir)?;
            let ledger =
                (inner.ledger)(&data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
            let done = collections::refresh(&*app, &*ledger)?;
            done.save(&data_dir);
            Ok(done)
        };
        let host = cx.host().clone();
        let started = self.spawn(cx, "smugmug-refresh", work, move |inner, state, outcome| {
            state.refreshing = false;
            let (level, text) = match &outcome {
                Ok(done) => (Level::Info, format_refreshed(done)),
                Err(why) => (Level::Error, why.clone()),
            };
            let text = inner.redactor.line(&text, MAX_TOLD);
            // Sent apart: the app may answer only once the state is free.
            if tell && !inner.quitting.load(Ordering::Relaxed) {
                std::thread::spawn(move || host.notify(level, &text));
            }
            state.refreshed = Some(outcome);
            true
        });
        if let Err(why) = started {
            let mut state = self.lock();
            state.refreshing = false;
            state.refreshed = Some(Err(why));
        }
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
        let started = self.spawn(cx, "smugmug-import", work, move |_, state, outcome| {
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
        let secret = setting(cx.settings(), SETTING_API_SECRET);
        self.0.redactor.learn(cx.data_dir(), &secret);
    }
}

impl Panel for AccountPanel {
    fn open(&mut self, cx: &Context) -> Result<Vec<Control>, RemoteError> {
        self.learn(cx);
        let record = match (self.0.ledger)(cx.data_dir()) {
            Ok(ledger) => Record::read(&*ledger),
            Err(e) => Record {
                published: None,
                unsettled: UnsettledState::Unknown(e.to_string()),
            },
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
            CTRL_CHECK => self.0.start_import(cx, ImportJob::Checking),
            CTRL_IMPORT => self.0.start_import(cx, ImportJob::Importing),
            _ if control.contains(SEND) => {
                if let Some((id, choice)) = self.0.choice(cx, control) {
                    self.0.start_choice(cx, id, choice);
                }
            }
            _ => return Err(invalid(format!("{control} is not a button"))),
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

fn format_refreshed(done: &Refreshed) -> String {
    let mut says = match done.edited.len() {
        0 => "Nothing needs republishing".to_string(),
        n => format!(
            "{n} {} republishing",
            plural(n, "photo needs", "photos need")
        ),
    };
    let n: usize = done.added.values().map(Vec::len).sum();
    if n > 0 {
        says += &format!(
            " · {n} {} to galleries",
            plural(n, "photo added", "photos added")
        );
    }
    if done.unplaced > 0 {
        let n = done.unplaced;
        let galleries = plural(n, "gallery", "galleries");
        says += &format!(
            " · {n} {galleries} skipped: run Check and Import once more to learn their folders"
        );
    }
    let n = done.blocked.len();
    if n > 0 {
        let galleries = plural(n, "gallery", "galleries");
        says += &format!(" · {n} {galleries} skipped: something else has the name");
    }
    says
}

/// The most photos or galleries a list in the panel names.
const MAX_ROWS: usize = 50;
const MAX_NAMES: usize = 10;

/// The photos and galleries behind [`format_refreshed`]'s counts.
fn refreshed_details(done: &Refreshed) -> Vec<Control> {
    let mut lists = Vec::new();
    let mut list = |title: &str, count: usize, rows: Vec<Control>| {
        let more = rows.len().saturating_sub(MAX_ROWS);
        let mut rows: Vec<Control> = rows.into_iter().take(MAX_ROWS).collect();
        if more > 0 {
            rows.push(help_control(&format!("and {more} more")));
        }
        if !rows.is_empty() {
            lists.push(section_control(&format!("{title} ({count})"), rows));
        }
    };
    let edited = done.edited.iter();
    let edited = edited.map(|(photo, galleries)| label_control(photo, &named(galleries)));
    list("Needs republishing", done.edited.len(), edited.collect());
    let added = done.added.iter();
    let added = added.map(|(gallery, photos)| label_control(gallery, &named(photos)));
    let count = done.added.values().map(Vec::len).sum();
    list("Added to galleries", count, added.collect());
    let blocked = done.blocked.iter().map(|gallery| help_control(gallery));
    list("Skipped galleries", done.blocked.len(), blocked.collect());
    lists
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

    let mut sections = vec![section_control("Account", account)];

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
        sections.push(section_control("Unconfirmed sends", unconfirmed));
    }

    let mut collections = vec![help_control(
        "Puts your galleries in the Library's Collections, under SmugMug, with the photos to publish again in Needs republishing.",
    )];
    collections.push(button_control(
        CTRL_REFRESH,
        "Refresh collections",
        state.refreshing,
    ));
    if state.refreshing {
        collections.push(help_control("Close Preferences and it goes ahead."));
    }
    match &state.refreshed {
        Some(Ok(done)) => {
            collections.push(label_control("Last refresh", &format_refreshed(done)));
            collections.extend(refreshed_details(done));
        }
        Some(Err(why)) => collections.push(help_control(why)),
        None => {}
    }
    sections.push(section_control("Collections", collections));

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

    sections.push(section_control("Bring in Lightroom galleries", lightroom));
    sections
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
