//! Preferences panel: SmugMug account sign-in/out, known published photos,
//! unconfirmed sends settlement & explicit resolution, and dry-run +
//! approved-plan import of Lightroom galleries.
use crate::locks::{KeyedLocks, LockKey, ProcessLock};
use crate::settle::{Clock, SettleOutcome, format_hhmm, settle_one};
use crate::{
    BrowserOpener, LedgerFactory, PANEL_ID, SignIn, SmugFactory, collect_secrets, read_api_key,
    redact_all,
};
use contract::{MatchReport, SendKind, Sending, SmugError};
use rawmakase_extension::protocol::controls::{Control, ControlKind};
use rawmakase_extension::{Context, ErrorCode, Host, Panel, RemoteError};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const CTRL_SIGN_IN: &str = "sign-in";
const CTRL_CANCEL_SIGN_IN: &str = "cancel-sign-in";
const CTRL_SIGN_OUT: &str = "sign-out";
const CTRL_CHECK_UNCONFIRMED: &str = "check-unconfirmed";
const CTRL_ABANDON_PREFIX: &str = "abandon-send-";
const CTRL_LIGHTROOM: &str = "lightroom-catalog";
const CTRL_RAWMAKASE: &str = "rawmakase-catalog";
const CTRL_CHECK: &str = "check";
const CTRL_IMPORT: &str = "import";

const MAX_SHOWN_PROBLEMS: usize = 5;
const MAX_SHOWN_UNSETTLED: usize = 10;

pub(crate) struct AccountPanel {
    smugmug: SmugFactory,
    ledger: LedgerFactory,
    sign_in: Arc<dyn SignIn>,
    opener: BrowserOpener,
    process_lock: Arc<ProcessLock>,
    keyed_locks: Arc<KeyedLocks>,
    clock: Clock,
    quitting: Arc<AtomicBool>,
    state: Arc<Mutex<PanelState>>,
}

#[derive(Clone)]
pub(crate) struct ShutdownHandle {
    state: Arc<Mutex<PanelState>>,
}

impl ShutdownHandle {
    pub(crate) fn cancel_sign_in(&self) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(stop) = &state.sign_in_stop {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

/// Whether unsettled sends are known (`Ok(list)`) or couldn't be read (`Err`).
/// An unreadable state NEVER defaults to empty/zero and ALWAYS blocks Import.
enum UnsettledState {
    Known(Vec<Sending>),
    Unknown(String),
}

impl Default for UnsettledState {
    fn default() -> Self {
        Self::Known(Vec::new())
    }
}

impl UnsettledState {
    fn is_empty_and_known(&self) -> bool {
        matches!(self, Self::Known(list) if list.is_empty())
    }
}

#[derive(Default)]
struct PanelState {
    signed_in_name: Option<String>,
    signing_in: bool,
    sign_in_gen: u64,
    sign_in_stop: Option<Arc<AtomicBool>>,
    account_error: Option<String>,
    /// Photos in the ledger; `None` if it couldn't be read.
    published: Option<usize>,

    unsettled: UnsettledState,
    album_names: HashMap<String, String>,
    image_albums: HashMap<String, String>,
    settling: bool,
    settle_status: Option<String>,

    lightroom_path: Option<PathBuf>,
    rawmakase_path: Option<PathBuf>,
    job: Option<ImportJob>,
    job_gen: u64,
    /// The last check's pair and outcome; Import is enabled only when this matches
    /// the currently selected pair, has no blocking error, and unsettled is known empty.
    last_check: Option<CheckedPair>,
    import_result: Option<String>,
    import_error: Option<String>,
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
        self.shutdown_handle().cancel_sign_in();
    }
}

impl AccountPanel {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        smugmug: SmugFactory,
        ledger: LedgerFactory,
        sign_in: Arc<dyn SignIn>,
        opener: BrowserOpener,
        process_lock: Arc<ProcessLock>,
        keyed_locks: Arc<KeyedLocks>,
        clock: Clock,
        quitting: Arc<AtomicBool>,
    ) -> Self {
        Self {
            smugmug,
            ledger,
            sign_in,
            opener,
            process_lock,
            keyed_locks,
            clock,
            quitting,
            state: Arc::new(Mutex::new(PanelState::default())),
        }
    }

    pub(crate) fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle {
            state: self.state.clone(),
        }
    }

    fn render_controls(&self) -> Vec<Control> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        build_controls(&state)
    }

    fn start_sign_in(&self, cx: &Context) -> Vec<Control> {
        let api_key = match read_api_key(cx.settings()) {
            Ok(key) => key,
            Err(err) => {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.account_error = Some(err.message);
                return build_controls(&state);
            }
        };

        let stop = Arc::new(AtomicBool::new(false));
        let my_gen = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.signing_in {
                return build_controls(&state);
            }
            state.sign_in_gen += 1;
            state.signing_in = true;
            state.sign_in_stop = Some(stop.clone());
            state.account_error = None;
            state.sign_in_gen
        };

        let data_dir = cx.data_dir().to_path_buf();
        let host = cx.host().clone();
        let sign_in = self.sign_in.clone();
        let opener = self.opener.clone();
        let quitting = self.quitting.clone();
        let state_ref = self.state.clone();
        let api_secret = api_key.secret.clone();

        let spawned = std::thread::Builder::new()
            .name("smugmug-sign-in".into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let pending = sign_in.start(&data_dir, &api_key)?;
                    if let Err(why) = opener(&pending.authorize_url) {
                        return Err(SmugError::Refused(why));
                    }
                    pending.wait(&stop)
                }));

                // Check generation and run `keep()` under the same lock as
                // cancel_sign_in, sign_out, and newer start_sign_in calls.
                let mut state = state_ref.lock().unwrap_or_else(|e| e.into_inner());
                if state.sign_in_gen != my_gen {
                    return;
                }
                state.signing_in = false;
                state.sign_in_stop = None;
                let secrets = collect_secrets(&data_dir, &api_secret);
                match outcome {
                    Ok(Ok(completed)) => {
                        let name = completed.name.clone();
                        match completed.keep() {
                            Ok(()) => {
                                state.signed_in_name = Some(name);
                                state.account_error = None;
                            }
                            Err(e) => {
                                let secrets = collect_secrets(&data_dir, &api_secret);
                                state.account_error = Some(redact_all(&e.to_string(), &secrets));
                            }
                        }
                    }
                    Ok(Err(SmugError::Cancelled)) => {}
                    Ok(Err(e)) => {
                        state.account_error = Some(redact_all(&e.to_string(), &secrets));
                    }
                    Err(_) => {
                        state.account_error = Some("sign-in stopped unexpectedly".into());
                    }
                }
                let controls = build_controls(&state);
                drop(state);
                if !quitting.load(Ordering::Relaxed) {
                    let _ = host.panel_update(PANEL_ID, controls);
                }
            });

        if let Err(e) = spawned {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.sign_in_gen == my_gen {
                state.signing_in = false;
                state.sign_in_stop = None;
                state.account_error = Some(format!("couldn't start sign-in: {e}"));
            }
        }
        self.render_controls()
    }

    fn cancel_sign_in(&self) -> Vec<Control> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.sign_in_gen += 1;
        if let Some(stop) = state.sign_in_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        state.signing_in = false;
        build_controls(&state)
    }

    fn sign_out(&self, cx: &Context) -> Vec<Control> {
        let secrets = collect_secrets(cx.data_dir(), &secret_from_settings(cx));
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.sign_in_gen += 1;
        if let Some(stop) = state.sign_in_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        state.signing_in = false;
        match self.sign_in.sign_out(cx.data_dir()) {
            Ok(()) => {
                state.signed_in_name = None;
                state.account_error = None;
            }
            Err(e) => {
                state.account_error = Some(redact_all(&e.to_string(), &secrets));
            }
        }
        build_controls(&state)
    }

    fn start_settle_unconfirmed(&self, cx: &Context) -> Vec<Control> {
        let api_key = match read_api_key(cx.settings()) {
            Ok(key) => key,
            Err(err) => {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.settle_status = Some(err.message);
                return build_controls(&state);
            }
        };

        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.settling {
                return build_controls(&state);
            }
            state.settling = true;
            state.settle_status = None;
        }

        let data_dir = cx.data_dir().to_path_buf();
        let host = cx.host().clone();
        let smugmug = self.smugmug.clone();
        let ledger_factory = self.ledger.clone();
        let process_lock = self.process_lock.clone();
        let keyed_locks = self.keyed_locks.clone();
        let clock = self.clock.clone();
        let quitting = self.quitting.clone();
        let state_ref = self.state.clone();
        let api_secret = api_key.secret.clone();

        let spawned = std::thread::Builder::new()
            .name("smugmug-settle".into())
            .spawn(move || {
                let secrets = collect_secrets(&data_dir, &api_secret);
                type SettleJobResult = Result<
                    (
                        UnsettledState,
                        Option<usize>,
                        HashMap<String, String>,
                        HashMap<String, String>,
                        Option<String>,
                    ),
                    String,
                >;
                let result: SettleJobResult =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _proc_lock = process_lock.acquire(&data_dir)?;
                        let ledger = ledger_factory(&data_dir)
                            .map_err(|e| format!("Couldn't open ledger: {e}"))?;
                        let client = smugmug(&data_dir, &api_key)
                            .map_err(|e| format!("unconfirmed sends couldn't be checked: {e}"))?;
                        let pending = ledger
                            .unsettled()
                            .map_err(|e| format!("Couldn't read unconfirmed sends: {e}"))?;

                        let need_albums = pending
                            .iter()
                            .any(|s| matches!(s.what, SendKind::Upload { .. }));
                        let album_names: HashMap<String, String> = if need_albums {
                            client
                                .albums(&quitting)
                                .unwrap_or_default()
                                .into_iter()
                                .map(|a| (a.uri, a.name))
                                .collect()
                        } else {
                            HashMap::new()
                        };

                        let mut first_note: Option<String> = None;
                        for sending in &pending {
                            if quitting.load(Ordering::Relaxed) {
                                break;
                            }
                            let key = lock_key_for_send(sending);
                            let Some(_guard) = keyed_locks.acquire(key, &quitting) else {
                                break;
                            };

                            // Re-read after acquiring the keyed lock; skip if already settled.
                            let current = match ledger.unsettled() {
                                Ok(list) => list.into_iter().find(|s| s.id == sending.id),
                                Err(e) => {
                                    first_note.get_or_insert_with(|| {
                                        format!("unconfirmed, couldn't re-read ledger: {e}")
                                    });
                                    break;
                                }
                            };
                            let Some(fresh) = current else {
                                continue;
                            };

                            let gallery_name = match &fresh.what {
                                SendKind::Upload { album } => {
                                    album_names.get(album).map(String::as_str)
                                }
                                SendKind::Replace { .. } => None,
                            };
                            match settle_one(
                                &fresh,
                                &*client,
                                &*ledger,
                                (clock)(),
                                gallery_name,
                                &quitting,
                            ) {
                                SettleOutcome::Finished | SettleOutcome::Abandoned => {}
                                SettleOutcome::Waiting { message }
                                | SettleOutcome::Ambiguous { message }
                                | SettleOutcome::LedgerError(message) => {
                                    first_note.get_or_insert(message);
                                }
                                SettleOutcome::SmugError(SmugError::Auth(why)) => {
                                    first_note = Some(format!(
                                        "unconfirmed earlier send, couldn't check SmugMug: {}",
                                        SmugError::Auth(why)
                                    ));
                                    break;
                                }
                                SettleOutcome::SmugError(e) => {
                                    first_note.get_or_insert_with(|| {
                                        format!(
                                            "unconfirmed earlier send, couldn't check SmugMug: {e}"
                                        )
                                    });
                                }
                            }
                        }

                        let remaining = match ledger.unsettled() {
                            Ok(list) => UnsettledState::Known(list),
                            Err(e) => UnsettledState::Unknown(redact_all(&e.to_string(), &secrets)),
                        };
                        let image_albums = collect_image_albums(&*ledger, &remaining);
                        let published = ledger.published_photos().ok();
                        Ok((remaining, published, album_names, image_albums, first_note))
                    }))
                    .unwrap_or_else(|_| {
                        Err("Checking unconfirmed sends stopped unexpectedly.".into())
                    });

                let mut state = state_ref.lock().unwrap_or_else(|e| e.into_inner());
                state.settling = false;
                match result {
                    Ok((remaining, published, album_names, image_albums, note)) => {
                        let cleared = remaining.is_empty_and_known();
                        state.unsettled = remaining;
                        state.published = published;
                        state.image_albums = image_albums;
                        if !album_names.is_empty() {
                            state.album_names = album_names;
                        }
                        state.settle_status = note.map(|m| redact_all(&m, &secrets));
                        if cleared
                            && state
                                .import_error
                                .as_deref()
                                .is_some_and(is_unsettled_error)
                        {
                            state.import_error = None;
                        }
                    }
                    Err(err) => {
                        state.settle_status = Some(redact_all(&err, &secrets));
                    }
                }
                let controls = build_controls(&state);
                drop(state);
                if !quitting.load(Ordering::Relaxed) {
                    let _ = host.panel_update(PANEL_ID, controls);
                }
            });

        if let Err(e) = spawned {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.settling = false;
            state.settle_status = Some(format!("Couldn't start check: {e}"));
        }
        self.render_controls()
    }

    fn start_abandon_send(&self, cx: &Context, id: i64) -> Vec<Control> {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.settling {
                return build_controls(&state);
            }
            state.settling = true;
            state.settle_status = None;
        }

        let data_dir = cx.data_dir().to_path_buf();
        let api_secret = secret_from_settings(cx);
        let host = cx.host().clone();
        let ledger_factory = self.ledger.clone();
        let process_lock = self.process_lock.clone();
        let keyed_locks = self.keyed_locks.clone();
        let quitting = self.quitting.clone();
        let state_ref = self.state.clone();

        let spawned = std::thread::Builder::new()
            .name("smugmug-abandon".into())
            .spawn(move || {
                let secrets = collect_secrets(&data_dir, &api_secret);
                type AbandonJobResult =
                    Result<(UnsettledState, Option<usize>, HashMap<String, String>), String>;
                let result: AbandonJobResult =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _proc_lock = process_lock.acquire(&data_dir)?;
                        let ledger = ledger_factory(&data_dir)
                            .map_err(|e| format!("Couldn't open ledger: {e}"))?;
                        let target = ledger
                            .unsettled()
                            .map_err(|e| format!("Couldn't read unconfirmed sends: {e}"))?
                            .into_iter()
                            .find(|s| s.id == id);
                        if let Some(sending) = target {
                            let key = lock_key_for_send(&sending);
                            if let Some(_guard) = keyed_locks.acquire(key, &quitting) {
                                // Re-read after locking; skip if already settled.
                                let still_there = ledger
                                    .unsettled()
                                    .map_err(|e| format!("Couldn't re-read ledger: {e}"))?
                                    .into_iter()
                                    .any(|s| s.id == id);
                                if still_there {
                                    ledger
                                        .abandon(id)
                                        .map_err(|e| format!("Couldn't clear send: {e}"))?;
                                }
                            }
                        }
                        let remaining = match ledger.unsettled() {
                            Ok(list) => UnsettledState::Known(list),
                            Err(e) => UnsettledState::Unknown(redact_all(&e.to_string(), &secrets)),
                        };
                        let image_albums = collect_image_albums(&*ledger, &remaining);
                        let published = ledger.published_photos().ok();
                        Ok((remaining, published, image_albums))
                    }))
                    .unwrap_or_else(|_| Err("Clearing send stopped unexpectedly.".into()));

                let mut state = state_ref.lock().unwrap_or_else(|e| e.into_inner());
                state.settling = false;
                match result {
                    Ok((remaining, published, image_albums)) => {
                        let cleared = remaining.is_empty_and_known();
                        state.unsettled = remaining;
                        state.published = published;
                        state.image_albums = image_albums;
                        if cleared
                            && state
                                .import_error
                                .as_deref()
                                .is_some_and(is_unsettled_error)
                        {
                            state.import_error = None;
                        }
                    }
                    Err(err) => {
                        state.settle_status = Some(redact_all(&err, &secrets));
                    }
                }
                let controls = build_controls(&state);
                drop(state);
                if !quitting.load(Ordering::Relaxed) {
                    let _ = host.panel_update(PANEL_ID, controls);
                }
            });

        if let Err(e) = spawned {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.settling = false;
            state.settle_status = Some(format!("Couldn't start clear: {e}"));
        }
        self.render_controls()
    }

    fn start_check(&self, cx: &Context) -> Vec<Control> {
        let (lightroom, rawmakase, my_gen) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.job.is_some() {
                return build_controls(&state);
            }
            let (Some(lr), Some(rm)) = (state.lightroom_path.clone(), state.rawmakase_path.clone())
            else {
                state.import_error = Some("Choose both catalog files first.".into());
                return build_controls(&state);
            };
            state.job_gen += 1;
            state.job = Some(ImportJob::Checking);
            state.last_check = None;
            state.import_result = None;
            state.import_error = None;
            (lr, rm, state.job_gen)
        };

        self.spawn_ledger_job(
            cx.data_dir().to_path_buf(),
            secret_from_settings(cx),
            cx.host().clone(),
            lightroom,
            rawmakase,
            None,
            my_gen,
        );
        self.render_controls()
    }

    fn start_import(&self, cx: &Context) -> Vec<Control> {
        let (lightroom, rawmakase, plan, my_gen) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.job.is_some() || !can_import(&state) {
                return build_controls(&state);
            }
            let (Some(lr), Some(rm)) = (state.lightroom_path.clone(), state.rawmakase_path.clone())
            else {
                return build_controls(&state);
            };
            let Some(plan) = state
                .last_check
                .as_ref()
                .and_then(|c| c.report.as_ref().ok())
                .map(|r| r.plan.clone())
            else {
                return build_controls(&state);
            };
            state.job_gen += 1;
            state.job = Some(ImportJob::Importing);
            state.import_result = None;
            state.import_error = None;
            (lr, rm, plan, state.job_gen)
        };

        self.spawn_ledger_job(
            cx.data_dir().to_path_buf(),
            secret_from_settings(cx),
            cx.host().clone(),
            lightroom,
            rawmakase,
            Some(plan),
            my_gen,
        );
        self.render_controls()
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_ledger_job(
        &self,
        data_dir: PathBuf,
        api_secret: String,
        host: Host,
        lightroom: PathBuf,
        rawmakase: PathBuf,
        approved_plan: Option<String>,
        my_gen: u64,
    ) {
        let ledger_factory = self.ledger.clone();
        let process_lock = self.process_lock.clone();
        let quitting = self.quitting.clone();
        let state_ref = self.state.clone();
        let applying = approved_plan.is_some();

        let spawned = std::thread::Builder::new()
            .name(if applying {
                "smugmug-import".into()
            } else {
                "smugmug-check".into()
            })
            .spawn(move || {
                let secrets = collect_secrets(&data_dir, &api_secret);
                type ImportOutcome = Result<
                    (MatchReport, Option<usize>, UnsettledState),
                    (String, Option<UnsettledState>),
                >;
                let outcome: ImportOutcome =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _proc_lock = process_lock
                            .acquire(&data_dir)
                            .map_err(|e| (e, None))?;
                        let ledger = ledger_factory(&data_dir)
                            .map_err(|e| (format!("Couldn't open ledger: {e}"), None))?;
                        let read_unsettled = || match ledger.unsettled() {
                            Ok(list) => UnsettledState::Known(list),
                            Err(e) => UnsettledState::Unknown(redact_all(&e.to_string(), &secrets)),
                        };
                        match ledger.import(&lightroom, &rawmakase, approved_plan.as_deref()) {
                            Ok(mut report) => {
                                report.problems = report
                                    .problems
                                    .into_iter()
                                    .map(|p| redact_all(&p, &secrets))
                                    .collect();
                                let published = ledger.published_photos().ok();
                                let unsettled = read_unsettled();
                                Ok((report, published, unsettled))
                            }
                            Err(e) => Err((e.to_string(), Some(read_unsettled()))),
                        }
                    }))
                    .unwrap_or_else(|_| {
                        Err(("Catalog operation stopped unexpectedly.".into(), None))
                    });

                let mut state = state_ref.lock().unwrap_or_else(|e| e.into_inner());
                if state.job_gen != my_gen {
                    return;
                }
                state.job = None;
                if applying {
                    match outcome {
                        Ok((report, published, unsettled)) => {
                            state.published = published;
                            state.unsettled = unsettled;
                            state.last_check = None;
                            state.import_result = Some(format_import_done(&report));
                            state.import_error = None;
                        }
                        Err((err, maybe_unsettled)) => {
                            if let Some(u) = maybe_unsettled {
                                state.unsettled = u;
                            }
                            let clean = redact_all(&err, &secrets);
                            if is_plan_changed_error(&clean) {
                                state.last_check = None;
                                state.import_error = Some(
                                    "The catalogs or record changed since Check — run Check again before importing."
                                        .into(),
                                );
                            } else if is_unsettled_error(&clean)
                                || !state.unsettled.is_empty_and_known()
                            {
                                state.import_error = Some(
                                    "Import is blocked by unconfirmed sends — resolve them above first."
                                        .into(),
                                );
                            } else {
                                state.import_error = Some(clean);
                            }
                        }
                    }
                } else {
                    match outcome {
                        Ok((report, published, unsettled)) => {
                            state.published = published;
                            state.unsettled = unsettled;
                            state.last_check = Some(CheckedPair {
                                lightroom,
                                rawmakase,
                                report: Ok(report),
                            });
                        }
                        Err((err, maybe_unsettled)) => {
                            if let Some(u) = maybe_unsettled {
                                state.unsettled = u;
                            }
                            state.last_check = Some(CheckedPair {
                                lightroom,
                                rawmakase,
                                report: Err(redact_all(&err, &secrets)),
                            });
                        }
                    }
                }
                let controls = build_controls(&state);
                drop(state);
                if !quitting.load(Ordering::Relaxed) {
                    let _ = host.panel_update(PANEL_ID, controls);
                }
            });

        if let Err(e) = spawned {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.job_gen == my_gen {
                state.job = None;
                state.import_error = Some(format!("Couldn't start catalog task: {e}"));
            }
        }
    }
}

impl Panel for AccountPanel {
    fn open(&mut self, cx: &Context) -> Result<Vec<Control>, RemoteError> {
        let secrets = collect_secrets(cx.data_dir(), &secret_from_settings(cx));
        let (published, unsettled, image_albums) = match (self.ledger)(cx.data_dir()) {
            Ok(ledger) => {
                let published = ledger.published_photos().ok();
                let unsettled = match ledger.unsettled() {
                    Ok(list) => UnsettledState::Known(list),
                    Err(e) => UnsettledState::Unknown(redact_all(&e.to_string(), &secrets)),
                };
                let image_albums = collect_image_albums(&*ledger, &unsettled);
                (published, unsettled, image_albums)
            }
            Err(e) => (
                None,
                UnsettledState::Unknown(redact_all(&e.to_string(), &secrets)),
                HashMap::new(),
            ),
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.published = published;
        state.unsettled = unsettled;
        state.image_albums = image_albums;
        if !state.signing_in {
            match self.sign_in.signed_in(cx.data_dir()) {
                Ok(name) => {
                    state.signed_in_name = name;
                    state.account_error = None;
                }
                Err(e) => {
                    state.account_error = Some(redact_all(&e.to_string(), &secrets));
                }
            }
        }
        Ok(build_controls(&state))
    }

    fn changed(
        &mut self,
        _cx: &Context,
        control: &str,
        value: Value,
    ) -> Result<Vec<Control>, RemoteError> {
        let path = match value {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) => Some(PathBuf::from(s)),
            _ => {
                return Err(RemoteError::new(
                    ErrorCode::InvalidRequest,
                    format!("{control} expects a file path"),
                ));
            }
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match control {
            CTRL_LIGHTROOM => {
                if state.lightroom_path != path {
                    state.lightroom_path = path;
                    state.import_result = None;
                    state.import_error = None;
                }
            }
            CTRL_RAWMAKASE => {
                if state.rawmakase_path != path {
                    state.rawmakase_path = path;
                    state.import_result = None;
                    state.import_error = None;
                }
            }
            _ => {
                return Err(RemoteError::new(
                    ErrorCode::InvalidRequest,
                    format!("unknown control {control}"),
                ));
            }
        }
        Ok(build_controls(&state))
    }

    fn clicked(&mut self, cx: &Context, control: &str) -> Result<Vec<Control>, RemoteError> {
        if let Some(raw_id) = control.strip_prefix(CTRL_ABANDON_PREFIX) {
            let id: i64 = raw_id.parse().map_err(|_| {
                RemoteError::new(
                    ErrorCode::InvalidRequest,
                    format!("invalid send id {raw_id}"),
                )
            })?;
            return Ok(self.start_abandon_send(cx, id));
        }
        let controls = match control {
            CTRL_SIGN_IN => self.start_sign_in(cx),
            CTRL_CANCEL_SIGN_IN => self.cancel_sign_in(),
            CTRL_SIGN_OUT => self.sign_out(cx),
            CTRL_CHECK_UNCONFIRMED => self.start_settle_unconfirmed(cx),
            CTRL_CHECK => self.start_check(cx),
            CTRL_IMPORT => self.start_import(cx),
            _ => {
                return Err(RemoteError::new(
                    ErrorCode::InvalidRequest,
                    format!("{control} is not a button"),
                ));
            }
        };
        Ok(controls)
    }
}

fn lock_key_for_send(sending: &Sending) -> LockKey {
    match &sending.what {
        SendKind::Replace { image, .. } => LockKey::Image(image.clone()),
        SendKind::Upload { album } => {
            LockKey::PhotoAlbum(sending.photo_uuid.clone(), album.clone())
        }
    }
}

fn secret_from_settings(cx: &Context) -> String {
    cx.settings()
        .get(crate::SETTING_API_SECRET)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

fn is_plan_changed_error(msg: &str) -> bool {
    msg.to_ascii_lowercase().contains("plan changed")
}

fn is_unsettled_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("unsettled") || lower.contains("unconfirmed")
}

fn can_import(state: &PanelState) -> bool {
    if state.job.is_some() || state.settling || !state.unsettled.is_empty_and_known() {
        return false;
    }
    let (Some(lr), Some(rm), Some(checked)) = (
        &state.lightroom_path,
        &state.rawmakase_path,
        &state.last_check,
    ) else {
        return false;
    };
    checked.lightroom == *lr
        && checked.rawmakase == *rm
        && matches!(&checked.report, Ok(report) if report.matched > 0)
}

fn collect_image_albums(
    ledger: &dyn contract::Ledger,
    unsettled: &UnsettledState,
) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let UnsettledState::Known(list) = unsettled else {
        return map;
    };
    for sending in list {
        if let SendKind::Replace { image, .. } = &sending.what
            && let Ok(Some(copy)) = ledger.copy_of_image(image)
        {
            map.insert(image.clone(), copy.album);
        }
    }
    map
}

fn describe_sending(
    sending: &Sending,
    album_names: &HashMap<String, String>,
    image_albums: &HashMap<String, String>,
) -> String {
    let time = format_hhmm(sending.started);
    match &sending.what {
        SendKind::Upload { album } => {
            let gallery = album_names.get(album).map(String::as_str).unwrap_or(album);
            format!(
                "Upload to {gallery} · photo {} · {time}",
                sending.photo_uuid
            )
        }
        SendKind::Replace { image, backup } => {
            let file = backup
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(image);
            let gallery = image_albums
                .get(image)
                .map(|alb| album_names.get(alb).map(String::as_str).unwrap_or(alb));
            match gallery {
                Some(g) => format!(
                    "Replace {file} in {g} · photo {} · {time}",
                    sending.photo_uuid
                ),
                None => format!(
                    "Replace {file} ({image}) · photo {} · {time}",
                    sending.photo_uuid
                ),
            }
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
        &format_published(state.published),
    ));

    let mut sections = vec![section_control("Account", account)];

    if !state.unsettled.is_empty_and_known() || state.settling {
        let mut unconfirmed = Vec::new();
        match &state.unsettled {
            UnsettledState::Unknown(why) => {
                unconfirmed.push(label_control(
                    "Pending",
                    "Unknown — couldn't read unconfirmed sends",
                ));
                unconfirmed.push(help_control(why));
                unconfirmed.push(button_control(
                    CTRL_CHECK_UNCONFIRMED,
                    "Check now",
                    state.settling,
                ));
            }
            UnsettledState::Known(list) => {
                unconfirmed.push(label_control(
                    "Pending",
                    &format!(
                        "{} unconfirmed {}",
                        list.len(),
                        plural(list.len(), "send", "sends")
                    ),
                ));
                unconfirmed.push(help_control(
                    "Check the gallery on SmugMug first. Only clear a send if the photo is not there.",
                ));
                unconfirmed.push(button_control(
                    CTRL_CHECK_UNCONFIRMED,
                    "Check now",
                    state.settling,
                ));
                for sending in list.iter().take(MAX_SHOWN_UNSETTLED) {
                    unconfirmed.push(label_control(
                        "Send",
                        &describe_sending(sending, &state.album_names, &state.image_albums),
                    ));
                    unconfirmed.push(button_control(
                        &format!("{CTRL_ABANDON_PREFIX}{}", sending.id),
                        "Not in the gallery, allow sending again",
                        state.settling,
                    ));
                }
                if list.len() > MAX_SHOWN_UNSETTLED {
                    let more = list.len() - MAX_SHOWN_UNSETTLED;
                    unconfirmed.push(help_control(&format!("…and {more} more")));
                }
            }
        }
        if state.settling {
            unconfirmed.push(label_control("Status", "Updating unconfirmed sends…"));
            unconfirmed.push(progress_control());
        }
        if let Some(status) = &state.settle_status {
            unconfirmed.push(help_control(status));
        }
        sections.push(section_control("Unconfirmed sends", unconfirmed));
    }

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
        button_control(CTRL_IMPORT, "Import", !can_import(state)),
    ];

    match &state.unsettled {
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
