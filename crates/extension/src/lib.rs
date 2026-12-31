//! RAWmakase extension for publishing exports to SmugMug and updating
//! photos already published there.
pub mod account;
mod clean;
mod collections;
mod delivery;
mod exported;
mod galleries;
mod locks;
mod panel;
mod plan;
mod redact;
mod snapshot;
#[cfg(test)]
mod tests;

use crate::clean::CleanClient;
use crate::locks::{PhotoLocks, ProcessLock};
use crate::redact::Redactor;
use contract::{ApiKey, Ledger, LedgerError, SmugError, SmugMug};
use rawmakase_extension::protocol::method::AppEvent;
use rawmakase_extension::protocol::method::CommandRun;
use rawmakase_extension::{Context, ErrorCode, Extension, RemoteError};
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Export destination id declared in `rawmakase-extension.toml`.
pub const DESTINATION_ID: &str = "smugmug";
/// Preferences panel id declared in `rawmakase-extension.toml`.
pub const PANEL_ID: &str = "account";
/// Command id declared in `rawmakase-extension.toml`.
pub const REFRESH_ID: &str = "refresh-collections";

pub(crate) const SETTING_API_KEY: &str = "api-key";
pub(crate) const SETTING_API_SECRET: &str = "api-secret";

/// Factory creating a SmugMug API client for an extension data directory and API key.
pub type SmugFactory =
    Arc<dyn Fn(&Path, &ApiKey) -> Result<Arc<dyn SmugMug>, SmugError> + Send + Sync>;

/// Factory opening the local published-photo ledger in an extension data directory.
pub type LedgerFactory = Arc<dyn Fn(&Path) -> Result<Arc<dyn Ledger>, LedgerError> + Send + Sync>;

/// Factory connecting to the running app, given the extension data directory.
pub(crate) type AppFactory = Arc<dyn Fn(&Path) -> Arc<dyn collections::App> + Send + Sync>;

/// Browser launcher hook (defaults to `/usr/bin/open`; overridden in tests).
pub(crate) type BrowserOpener = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

type SignInKeep = Box<dyn FnOnce() -> Result<(), SmugError> + Send>;
type SignInWait = Box<dyn FnOnce(&AtomicBool) -> Result<CompletedSignIn, SmugError> + Send>;

/// A completed OAuth sign-in, split into the member name and the save step so
/// the panel persists it only while holding its generation lock.
pub struct CompletedSignIn {
    /// The signed-in member's display name.
    pub name: String,
    keep: SignInKeep,
}

impl CompletedSignIn {
    /// Creates a completed sign-in from the display name and persistence step.
    pub fn new(
        name: impl Into<String>,
        keep: impl FnOnce() -> Result<(), SmugError> + Send + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            keep: Box::new(keep),
        }
    }

    /// Persists the sign-in credentials.
    pub fn keep(self) -> Result<(), SmugError> {
        (self.keep)()
    }
}

/// An in-progress OAuth sign-in: the authorize URL to open in a browser and the
/// blocking wait step that completes authorization.
pub struct PendingSignIn {
    /// Full SmugMug OAuth authorize URL to open in the user's browser.
    pub authorize_url: String,
    wait: SignInWait,
}

impl PendingSignIn {
    /// Creates a pending sign-in with the URL to open and the completion wait closure.
    pub fn new(
        authorize_url: impl Into<String>,
        wait: impl FnOnce(&AtomicBool) -> Result<CompletedSignIn, SmugError> + Send + 'static,
    ) -> Self {
        Self {
            authorize_url: authorize_url.into(),
            wait: Box::new(wait),
        }
    }

    /// Waits until the user authorizes in the browser or `stop` is set, returning
    /// the completed sign-in ready to be persisted.
    pub fn wait(self, stop: &AtomicBool) -> Result<CompletedSignIn, SmugError> {
        (self.wait)(stop)
    }
}

/// OAuth sign-in lifecycle for the SmugMug account panel.
pub trait SignIn: Send + Sync {
    /// Returns the signed-in member's name if signed in, or `None`.
    fn signed_in(&self, data_dir: &Path) -> Result<Option<String>, SmugError>;

    /// Starts OAuth sign-in and returns the authorize URL plus wait handle.
    fn start(&self, data_dir: &Path, api_key: &ApiKey) -> Result<PendingSignIn, SmugError>;

    /// Clears stored sign-in credentials.
    fn sign_out(&self, data_dir: &Path) -> Result<(), SmugError>;
}

impl<T: SignIn + ?Sized> SignIn for Arc<T> {
    fn signed_in(&self, data_dir: &Path) -> Result<Option<String>, SmugError> {
        (**self).signed_in(data_dir)
    }

    fn start(&self, data_dir: &Path, api_key: &ApiKey) -> Result<PendingSignIn, SmugError> {
        (**self).start(data_dir, api_key)
    }

    fn sign_out(&self, data_dir: &Path) -> Result<(), SmugError> {
        (**self).sign_out(data_dir)
    }
}

/// Builds the RAWmakase [`Extension`] wired to the given SmugMug client factory,
/// ledger factory, and OAuth sign-in handler.
pub fn extension(
    smugmug: impl Fn(&Path, &ApiKey) -> Result<Arc<dyn SmugMug>, SmugError> + Send + Sync + 'static,
    ledger: impl Fn(&Path) -> Result<Arc<dyn Ledger>, LedgerError> + Send + Sync + 'static,
    sign_in: impl SignIn + 'static,
) -> Extension {
    extension_with_hooks(
        Arc::new(smugmug),
        Arc::new(ledger),
        Arc::new(sign_in),
        Arc::new(open_in_browser),
        Arc::new(|data_dir| Arc::new(collections::Control::new(data_dir))),
    )
}

pub(crate) fn extension_with_hooks(
    smugmug: SmugFactory,
    ledger: LedgerFactory,
    sign_in: Arc<dyn SignIn>,
    opener: BrowserOpener,
    app: AppFactory,
) -> Extension {
    let quitting = Arc::new(AtomicBool::new(false));
    let process_lock = Arc::new(ProcessLock::default());
    let photo_locks = Arc::new(PhotoLocks::default());
    let orders = Arc::new(delivery::Orders::default());
    let redactor = Arc::new(Redactor::default());
    let smugmug: SmugFactory = Arc::new({
        let redactor = redactor.clone();
        move |data_dir: &Path, api_key: &ApiKey| {
            redactor.learn_key(data_dir, api_key);
            let clean = |e| redactor.smug_error(e);
            let inner = smugmug(data_dir, api_key).map_err(clean)?;
            Ok(Arc::new(CleanClient::new(inner, redactor.clone())) as Arc<dyn SmugMug>)
        }
    });
    let panel = Arc::new(panel::Inner {
        smugmug: smugmug.clone(),
        ledger: ledger.clone(),
        sign_in,
        opener,
        app: app.clone(),
        process_lock: process_lock.clone(),
        photo_locks: photo_locks.clone(),
        orders: orders.clone(),
        redactor: redactor.clone(),
        quitting: quitting.clone(),
        state: Default::default(),
    });
    let destination = delivery::Destination {
        smugmug,
        ledger,
        app,
        process_lock,
        photo_locks,
        redactor,
        open: Default::default(),
        started: delivery::unix_time(std::time::SystemTime::now()),
        latest: None,
        exports: 0,
        orders,
        sent: Box::new({
            let panel = panel.clone();
            move |cx| panel.start_refresh(cx, false)
        }),
    };
    Extension::new()
        .export_destination(DESTINATION_ID, destination)
        .panel(PANEL_ID, panel::AccountPanel(panel.clone()))
        .command(REFRESH_ID, {
            let panel = panel.clone();
            move |cx: &Context, _: CommandRun| {
                panel.start_refresh(cx, true);
                Ok(Value::Null)
            }
        })
        .on_event(move |event, _host| {
            if matches!(event, AppEvent::Quitting(_)) {
                quitting.store(true, Ordering::Relaxed);
                panel.stop_sign_in();
            }
        })
}

/// A text setting without the spaces around it; empty when it isn't set.
pub(crate) fn setting(settings: &Map<String, Value>, id: &str) -> String {
    let value = settings.get(id).and_then(Value::as_str);
    value.unwrap_or("").trim().to_string()
}

/// Reads and validates the SmugMug API key and secret from extension settings.
pub(crate) fn read_api_key(settings: &Map<String, Value>) -> Result<ApiKey, RemoteError> {
    let key = setting(settings, SETTING_API_KEY);
    let secret = setting(settings, SETTING_API_SECRET);
    match (key.is_empty(), secret.is_empty()) {
        (false, false) => Ok(ApiKey { key, secret }),
        (true, true) => Err(RemoteError::new(
            ErrorCode::NeedsSetup,
            "set the SmugMug API key and API secret in Preferences > Extensions > SmugMug",
        )),
        (true, false) => Err(RemoteError::new(
            ErrorCode::NeedsSetup,
            "set the SmugMug API key in Preferences > Extensions > SmugMug",
        )),
        (false, true) => Err(RemoteError::new(
            ErrorCode::NeedsSetup,
            "set the SmugMug API secret in Preferences > Extensions > SmugMug",
        )),
    }
}

/// Opens `url` in the system browser using `/usr/bin/open`.
fn open_in_browser(url: &str) -> Result<(), String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("refused to open a non-HTTP sign-in URL".into());
    }
    let status = std::process::Command::new("/usr/bin/open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("couldn't open browser: {e}"))?;
    if !status.success() {
        return Err(format!("couldn't open browser (exit {status})"));
    }
    Ok(())
}
