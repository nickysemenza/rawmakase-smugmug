//! Preferences panel: SmugMug account sign-in/out, known published photos, and
//! dry-run + apply import of Lightroom galleries.
use crate::{BrowserOpener, LedgerFactory, PANEL_ID, SignIn, read_api_key, redact};
use contract::{MatchReport, SmugError};
use rawmakase_extension::protocol::controls::{Control, ControlKind};
use rawmakase_extension::{Context, ErrorCode, Host, Panel, RemoteError};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const CTRL_SIGN_IN: &str = "sign-in";
const CTRL_CANCEL_SIGN_IN: &str = "cancel-sign-in";
const CTRL_SIGN_OUT: &str = "sign-out";
const CTRL_LIGHTROOM: &str = "lightroom-catalog";
const CTRL_RAWMAKASE: &str = "rawmakase-catalog";
const CTRL_CHECK: &str = "check";
const CTRL_IMPORT: &str = "import";

const MAX_SHOWN_PROBLEMS: usize = 5;

pub(crate) struct AccountPanel {
    ledger: LedgerFactory,
    sign_in: Arc<dyn SignIn>,
    opener: BrowserOpener,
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

#[derive(Default)]
struct PanelState {
    signed_in_name: Option<String>,
    signing_in: bool,
    sign_in_gen: u64,
    sign_in_stop: Option<Arc<AtomicBool>>,
    account_error: Option<String>,
    /// Photos in the ledger; `None` if it couldn't be read.
    published: Option<usize>,

    lightroom_path: Option<PathBuf>,
    rawmakase_path: Option<PathBuf>,
    job: Option<ImportJob>,
    job_gen: u64,
    /// The last check's pair and outcome; Import is enabled only when this matches
    /// the currently selected pair and has no blocking error.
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
    pub(crate) fn new(
        ledger: LedgerFactory,
        sign_in: Arc<dyn SignIn>,
        opener: BrowserOpener,
        quitting: Arc<AtomicBool>,
    ) -> Self {
        Self {
            ledger,
            sign_in,
            opener,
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
        let secret = api_key.secret.clone();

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

                let mut state = state_ref.lock().unwrap_or_else(|e| e.into_inner());
                if state.sign_in_gen != my_gen {
                    return;
                }
                state.signing_in = false;
                state.sign_in_stop = None;
                match outcome {
                    Ok(Ok(name)) => {
                        state.signed_in_name = Some(name);
                        state.account_error = None;
                    }
                    Ok(Err(SmugError::Cancelled)) => {}
                    Ok(Err(e)) => {
                        state.account_error = Some(redact(&e.to_string(), &[&secret]));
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
        let secret = secret_from_settings(cx);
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
                state.account_error = Some(redact(&e.to_string(), &[&secret]));
            }
        }
        build_controls(&state)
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
            cx.host().clone(),
            lightroom,
            rawmakase,
            false,
            my_gen,
        );
        self.render_controls()
    }

    fn start_import(&self, cx: &Context) -> Vec<Control> {
        let (lightroom, rawmakase, my_gen) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.job.is_some() || !can_import(&state) {
                return build_controls(&state);
            }
            let (Some(lr), Some(rm)) = (state.lightroom_path.clone(), state.rawmakase_path.clone())
            else {
                return build_controls(&state);
            };
            state.job_gen += 1;
            state.job = Some(ImportJob::Importing);
            state.import_result = None;
            state.import_error = None;
            (lr, rm, state.job_gen)
        };

        self.spawn_ledger_job(
            cx.data_dir().to_path_buf(),
            cx.host().clone(),
            lightroom,
            rawmakase,
            true,
            my_gen,
        );
        self.render_controls()
    }

    fn spawn_ledger_job(
        &self,
        data_dir: PathBuf,
        host: Host,
        lightroom: PathBuf,
        rawmakase: PathBuf,
        apply: bool,
        my_gen: u64,
    ) {
        let ledger_factory = self.ledger.clone();
        let quitting = self.quitting.clone();
        let state_ref = self.state.clone();

        let spawned = std::thread::Builder::new()
            .name(if apply {
                "smugmug-import".into()
            } else {
                "smugmug-check".into()
            })
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let ledger = ledger_factory(&data_dir)
                        .map_err(|e| format!("Couldn't open ledger: {e}"))?;
                    let report = ledger
                        .import(&lightroom, &rawmakase, apply)
                        .map_err(|e| e.to_string())?;
                    Ok((report, ledger.published_photos().ok()))
                }))
                .unwrap_or_else(|_| Err("Catalog operation stopped unexpectedly.".into()));

                let mut state = state_ref.lock().unwrap_or_else(|e| e.into_inner());
                if state.job_gen != my_gen {
                    return;
                }
                state.job = None;
                if apply {
                    match outcome {
                        Ok((report, published)) => {
                            state.published = published;
                            state.last_check = None;
                            state.import_result = Some(format_import_done(&report));
                            state.import_error = None;
                        }
                        Err(err) => {
                            state.import_error = Some(err);
                        }
                    }
                } else {
                    state.last_check = Some(CheckedPair {
                        lightroom,
                        rawmakase,
                        report: outcome.map(|(report, _)| report),
                    });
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
        let secret = secret_from_settings(cx);
        let published = (self.ledger)(cx.data_dir())
            .and_then(|ledger| ledger.published_photos())
            .ok();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.published = published;
        if !state.signing_in {
            match self.sign_in.signed_in(cx.data_dir()) {
                Ok(name) => {
                    state.signed_in_name = name;
                    state.account_error = None;
                }
                Err(e) => {
                    state.account_error = Some(redact(&e.to_string(), &[&secret]));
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
        let controls = match control {
            CTRL_SIGN_IN => self.start_sign_in(cx),
            CTRL_CANCEL_SIGN_IN => self.cancel_sign_in(),
            CTRL_SIGN_OUT => self.sign_out(cx),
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

fn secret_from_settings(cx: &Context) -> String {
    cx.settings()
        .get(crate::SETTING_API_SECRET)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

fn can_import(state: &PanelState) -> bool {
    if state.job.is_some() {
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

    vec![
        Control {
            id: None,
            label: None,
            help: None,
            visible_when: None,
            disabled: false,
            kind: ControlKind::Section {
                title: "Account".into(),
                controls: account,
                collapsed: false,
            },
        },
        Control {
            id: None,
            label: None,
            help: None,
            visible_when: None,
            disabled: false,
            kind: ControlKind::Section {
                title: "Bring in Lightroom galleries".into(),
                controls: lightroom,
                collapsed: false,
            },
        },
    ]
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
