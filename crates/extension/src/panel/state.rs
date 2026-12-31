use crate::collections::Refreshed;
use crate::plan;
use contract::{Creation, Ledger, MatchReport, RemoteImage, Sending};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Whether unsettled sends are known, or why they couldn't be read. An
/// unreadable list is never taken for an empty one, and blocks Import.
pub(super) enum UnsettledState {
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
pub(super) struct Look {
    pub(super) says: String,
    /// Images with the sent file's MD5, and whether each is free to record.
    pub(super) images: Vec<(RemoteImage, bool)>,
}

/// What the person wants done about one pending send.
pub(super) enum Choice {
    Look,
    Record(RemoteImage),
    Replaced,
    SendAgain,
}

pub(super) struct CatalogDoubts {
    pub(super) catalog: PathBuf,
    pub(super) lists: Vec<plan::ListDoubt>,
    pub(super) links: Vec<plan::LinkDoubt>,
}

pub(super) enum DoubtAction {
    List { seen: plan::ListDoubt, keep: bool },
    Link { seen: plan::LinkDoubt, keep: bool },
}

#[derive(Default)]
pub(crate) struct PanelState {
    /// The page the person chose; until then it depends on whether they are
    /// signed in.
    pub(super) page: Option<&'static str>,
    pub(super) signed_in_name: Option<String>,
    pub(super) signing_in: bool,
    pub(super) sign_in_gen: u64,
    pub(super) sign_in_stop: Option<Arc<AtomicBool>>,
    pub(super) account_error: Option<String>,

    pub(super) record: Record,
    /// By send id. A send is decided only after a look at it.
    pub(super) looks: BTreeMap<i64, Look>,
    pub(super) deciding: bool,
    pub(super) send_status: Option<String>,

    pub(super) refreshing: bool,
    /// An export sent something while a refresh was running, which may have
    /// read the record before that.
    pub(super) refresh_again: bool,
    /// How many of the galleries to link are on earlier pages.
    pub(super) links_from: usize,
    /// What the last refresh did, or why it stopped.
    pub(super) refreshed: Option<Result<Refreshed, String>>,
    /// Lists and links in doubt for the open catalog.
    pub(super) doubts: Option<CatalogDoubts>,

    pub(super) lightroom_path: Option<PathBuf>,
    /// The open catalog, unless the person chose another.
    pub(super) rawmakase_path: Option<PathBuf>,
    pub(super) rawmakase_chosen: bool,
    pub(super) job: Option<ImportJob>,
    /// The last check's pair and outcome; Import is enabled only when this matches
    /// the currently selected pair, has no blocking error, and unsettled is known empty.
    pub(super) last_check: Option<CheckedPair>,
    pub(super) import_result: Option<String>,
    pub(super) import_error: Option<String>,
}

/// What the panel shows of the ledger.
pub(super) struct Record {
    /// Photos in the ledger; `None` if it couldn't be read.
    pub(super) published: Option<usize>,
    pub(super) unsettled: UnsettledState,
    /// Creations SmugMug never confirmed, or why they couldn't be read.
    pub(super) creations: Result<Vec<Creation>, String>,
}

impl Default for Record {
    fn default() -> Self {
        Self::unread("not read yet")
    }
}

impl Record {
    pub(super) fn unread(why: &str) -> Self {
        Self {
            published: None,
            unsettled: UnsettledState::Unknown(why.into()),
            creations: Err(why.into()),
        }
    }

    pub(super) fn read(ledger: &dyn Ledger) -> Self {
        Self {
            published: ledger.published_photos().ok(),
            unsettled: match ledger.unsettled() {
                Ok(list) => UnsettledState::Known(list),
                Err(e) => UnsettledState::Unknown(e.to_string()),
            },
            creations: ledger.unsettled_creations().map_err(|e| e.to_string()),
        }
    }

    pub(super) fn all_settled(&self) -> bool {
        matches!(&self.unsettled, UnsettledState::Known(list) if list.is_empty())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ImportJob {
    Checking,
    Importing,
}

pub(super) struct CheckedPair {
    pub(super) lightroom: PathBuf,
    pub(super) rawmakase: PathBuf,
    pub(super) report: Result<MatchReport, String>,
}

/// The plan Import may apply: from a check of the chosen catalogs, with nothing
/// running and no send unsettled.
pub(super) fn approved_plan(state: &PanelState) -> Option<&str> {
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
