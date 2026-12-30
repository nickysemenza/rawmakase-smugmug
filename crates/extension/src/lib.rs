//! RAWmakase extension for publishing exports to SmugMug and updating
//! photos already published there.
pub mod account;
mod delivery;
mod panel;
#[cfg(test)]
mod tests;

use contract::{ApiKey, Ledger, LedgerError, SmugError, SmugMug};
use rawmakase_extension::protocol::method::AppEvent;
use rawmakase_extension::{ErrorCode, Extension, RemoteError};
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Export destination id declared in `rawmakase-extension.toml`.
pub const DESTINATION_ID: &str = "smugmug";
/// Preferences panel id declared in `rawmakase-extension.toml`.
pub const PANEL_ID: &str = "account";

pub(crate) const SETTING_API_KEY: &str = "api-key";
pub(crate) const SETTING_API_SECRET: &str = "api-secret";

/// Factory creating a SmugMug API client for an extension data directory and API key.
pub type SmugFactory =
    Arc<dyn Fn(&Path, &ApiKey) -> Result<Arc<dyn SmugMug>, SmugError> + Send + Sync>;

/// Factory opening the local published-photo ledger in an extension data directory.
pub type LedgerFactory = Arc<dyn Fn(&Path) -> Result<Arc<dyn Ledger>, LedgerError> + Send + Sync>;

/// Browser launcher hook (defaults to `/usr/bin/open`; overridden in tests).
pub(crate) type BrowserOpener = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

type SignInWait = Box<dyn FnOnce(&AtomicBool) -> Result<String, SmugError> + Send>;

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
        wait: impl FnOnce(&AtomicBool) -> Result<String, SmugError> + Send + 'static,
    ) -> Self {
        Self {
            authorize_url: authorize_url.into(),
            wait: Box::new(wait),
        }
    }

    /// Waits until the user authorizes in the browser or `stop` is set, returning
    /// the signed-in member's display name.
    pub fn wait(self, stop: &AtomicBool) -> Result<String, SmugError> {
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
    extension_with_opener(
        Arc::new(smugmug),
        Arc::new(ledger),
        Arc::new(sign_in),
        Arc::new(open_in_browser),
    )
}

pub(crate) fn extension_with_opener(
    smugmug: SmugFactory,
    ledger: LedgerFactory,
    sign_in: Arc<dyn SignIn>,
    opener: BrowserOpener,
) -> Extension {
    let quitting = Arc::new(AtomicBool::new(false));
    let destination = delivery::Destination::new(smugmug, ledger.clone());
    let account_panel = panel::AccountPanel::new(ledger, sign_in, opener, quitting.clone());
    let panel_handle = account_panel.shutdown_handle();
    Extension::new()
        .export_destination(DESTINATION_ID, destination)
        .panel(PANEL_ID, account_panel)
        .on_event(move |event, _host| {
            if matches!(event, AppEvent::Quitting(_)) {
                quitting.store(true, Ordering::Relaxed);
                panel_handle.cancel_sign_in();
            }
        })
}

/// Reads and validates the SmugMug API key and secret from extension settings.
pub(crate) fn read_api_key(settings: &Map<String, Value>) -> Result<ApiKey, RemoteError> {
    let key = settings
        .get(SETTING_API_KEY)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let secret = settings
        .get(SETTING_API_SECRET)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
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

/// Strips any secret values from text so secrets never appear in errors or UI.
pub(crate) fn redact(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[redacted]");
        }
    }
    out
}

/// Collapses `text` to one control-free line of at most `max` UTF-8 bytes.
pub(crate) fn one_line(text: &str, max: usize) -> String {
    let mut line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    line.retain(|c| !c.is_control());
    if line.len() > max {
        let end = (0..=max.saturating_sub('…'.len_utf8()))
            .rev()
            .find(|&i| line.is_char_boundary(i))
            .unwrap_or(0);
        line.truncate(end);
        line.push('…');
    }
    line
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
