//! Keeps a "SmugMug" collection set in the open catalog: a collection for each
//! gallery, and lists of the photos to publish and to publish again. Extensions can't
//! reach collections, so this goes through RAWmakase's external control, as
//! `rawmakase control` does. It only adds to the galleries' collections.
mod app;
mod refresh;
mod summary;

pub use app::App;
pub(crate) use app::{Control, OTHER_CATALOG, wait_until_ready};
pub(crate) use refresh::{
    MAX_STALE_RETRIES, ObserveError, is_retryable, observe, refresh, settled, stale_backoff,
};
pub(crate) use summary::{Refreshed, Unlinked, find_unlinked};
