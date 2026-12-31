//! Preferences panel: SmugMug account sign-in/out, known published photos,
//! the person's decisions about unconfirmed sends, and dry-run + approved-plan
//! import of Lightroom galleries.
mod collections;
mod controls;
mod import;
mod refresh;
mod settle;
mod setup_page;
mod sign_in;
mod state;
mod sync_page;

#[cfg(test)]
pub(crate) use controls::format_time;

use crate::collections::Refreshed;
use crate::delivery::Orders;
use crate::locks::{PhotoLocks, ProcessLock};
use crate::redact::Redactor;
use crate::{AppFactory, BrowserOpener, LedgerFactory, PANEL_ID, SignIn, SmugFactory};
use contract::Ledger;
use rawmakase_extension::protocol::controls::Control;
use rawmakase_extension::{Context, ErrorCode, Host, Panel, RemoteError};
use serde_json::Value;
use state::{ImportJob, PanelState, Record, SyncWork};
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

/// Buttons on a pending send are `<verb>-send-<id>`; `record` adds the image key.
const SEND: &str = "-send-";
const VERB_LOOK: &str = "look";
const VERB_RECORD: &str = "record";
const VERB_REPLACED: &str = "replaced";
const VERB_ABANDON: &str = "abandon";

/// The app refuses a panel of more than 1000 controls, hidden ones included.
const MAX_SHOWN_LINKS: usize = 50;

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

impl Drop for AccountPanel {
    fn drop(&mut self) {
        self.0.stop_sign_in();
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, PanelState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn open_ledger(&self, data_dir: &Path) -> Result<Arc<dyn Ledger>, String> {
        (self.ledger)(data_dir).map_err(|e| format!("Couldn't open the record: {e}"))
    }

    /// The only way controls leave the panel.
    fn render(&self, state: &PanelState) -> Vec<Control> {
        self.redactor.controls(controls::build_controls(state))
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

    /// Runs a Sync-page decision job under `deciding`, clearing `sync_error`
    /// first and recording any failure against `which`.
    fn spawn_decision<T: Send + 'static>(
        self: &Arc<Self>,
        mut state: MutexGuard<'_, PanelState>,
        host: &Host,
        which: SyncWork,
        name: &str,
        work: impl FnOnce(&Self) -> Result<T, String> + Send + 'static,
        finish: impl FnOnce(&Self, &mut PanelState, Result<T, String>) -> Result<(), String>
        + Send
        + 'static,
    ) {
        state.deciding = Some(which);
        state.sync_error = None;
        drop(state);
        if let Err(why) = self.spawn(host, name, work, move |inner, state, outcome| {
            state.deciding = None;
            if let Err(why) = finish(inner, state, outcome) {
                state.sync_error = Some((which, why));
            }
            true
        }) {
            let mut state = self.lock();
            state.deciding = None;
            state.sync_error = Some((which, why));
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
        if !state.signing_in() {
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
