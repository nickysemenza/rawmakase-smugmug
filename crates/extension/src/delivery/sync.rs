//! Deciding what Sync galleries does for one photo and reading catalog sync state.
use super::queue::{FileOutcome, Shared, Stop};
use super::{Destination, smug_begin_error};
use crate::collections::{self, App};
use crate::plan::{self, Work};
use contract::{Album, CatalogView, Ledger, PublishedCopy, SmugError, SmugMug};
use rawmakase_extension::{Context, ErrorCode, RemoteError};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long an export waits for a refresh that is changing the collections, to
/// begin and then before each send.
#[cfg(not(test))]
const REFRESH_TIME: Duration = Duration::from_secs(5);
#[cfg(test)]
const REFRESH_TIME: Duration = Duration::from_millis(50);
#[cfg(not(test))]
const LONG_REFRESH_TIME: Duration = Duration::from_secs(60);
#[cfg(test)]
const LONG_REFRESH_TIME: Duration = Duration::from_millis(500);

/// What the collections said when the export began.
pub(super) struct Galleries {
    pub(super) app: Arc<dyn App>,
    pub(super) catalog: PathBuf,
    pub(super) view: CatalogView,
    pub(super) work: Work,
    /// Photo ids by UUID.
    pub(super) ids: HashMap<String, i64>,
    /// The member's galleries, by album URI.
    pub(super) albums: HashMap<String, Album>,
    /// Galleries created for this export, or why one can't be: tried once.
    /// The lock keeps two photos from creating the same one.
    pub(super) created: Mutex<HashMap<i64, Result<Album, String>>>,
}

/// One thing to send for a photo.
pub(super) enum Job {
    Replace(PublishedCopy),
    Publish(i64),
}

impl Shared {
    /// Sends what the collections asked for this photo when the export began.
    pub(super) fn sync(
        &self,
        sync: &Galleries,
        photo_uuid: &str,
        copies: Vec<PublishedCopy>,
        file: &Path,
    ) -> Result<FileOutcome, Stop> {
        const NOWHERE: &str = "not in a SmugMug collection";
        let Some(id) = sync.ids.get(photo_uuid) else {
            return Ok(FileOutcome::skipped(NOWHERE));
        };
        let published = !copies.is_empty();
        let images = sync.work.replace.get(id);
        let mut jobs: Vec<Job> = copies
            .into_iter()
            .filter(|c| images.is_some_and(|images| images.contains(&c.image)))
            .map(Job::Replace)
            .collect();
        let wanted = sync.work.publish.iter();
        jobs.extend(
            wanted
                .filter(|(_, photos)| photos.contains(id))
                .map(|(collection, _)| Job::Publish(*collection)),
        );
        let held = sync.work.held.contains(id);
        if jobs.is_empty() && held {
            return Err(Stop::failed(
                "its gallery's collection isn't linked, or the photo isn't in it; refresh, then see Preferences > Extensions > SmugMug",
            ));
        }
        if jobs.is_empty() {
            return Ok(FileOutcome::skipped(match published {
                _ if sync.work.ignored.contains(id) => {
                    "nothing new to send. Some of its galleries never had it; add it to Needs publishing to send it there"
                }
                true => "already up to date",
                false if sync.view.remembered.held.contains(id) => "set aside in Never published",
                false => NOWHERE,
            }));
        }
        let sent = self.send_all(photo_uuid, jobs, None, &self.snapshot(file)?)?;
        if sync.view.remembered.marked.contains(id) && !held {
            // It would only be sent once more.
            let _ = self.ledger.unmark(photo_uuid);
        }
        Ok(sent)
    }

    /// Reads the collections again and stores any decisions found. What the
    /// export was to send is only sent if they still ask for it, whatever
    /// happened since it began.
    pub(super) fn now(&self, sync: &Galleries) -> Result<(CatalogView, Work), Stop> {
        if sync.app.catalog().map_err(Stop::failed)? != sync.catalog {
            return Err(Stop::failed(
                "another catalog is open now, nothing was sent",
            ));
        }
        let (ledger, catalog) = (&*self.ledger, &sync.catalog);
        for attempt in 0..collections::MAX_STALE_RETRIES {
            let view = collections::settled(ledger, catalog, LONG_REFRESH_TIME, &self.stop);
            if self.stop.load(Ordering::Relaxed) {
                return Err(SmugError::Cancelled.into());
            }
            let view = view.map_err(Stop::unread)?.ok_or_else(|| {
                Stop::failed("the catalog changed, nothing was sent; refresh, then export again")
            })?;
            let doubts = plan::list_doubts(&view);
            if !doubts.is_empty() {
                return Err(Stop::failed(plan::list_doubt_message(&doubts)));
            }
            let observed = plan::observe(&view);
            if !plan::has_changes(&view.remembered, &observed) {
                let work = plan::work(&view);
                return Ok((view, work));
            }
            match collections::observe(ledger, view) {
                Ok(view) => {
                    let work = plan::work(&view);
                    return Ok((view, work));
                }
                Err(collections::ObserveError::Stale(_))
                    if attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                    continue;
                }
                Err(e) => return Err(Stop::failed(e.into_message())),
            }
        }
        Err(Stop::failed(collections::OTHER_CATALOG))
    }
}

impl Destination {
    /// Reads what the collections of the open catalog ask for.
    pub(super) fn read_sync(
        &self,
        cx: &Context,
        client: &dyn SmugMug,
        ledger: &dyn Ledger,
    ) -> Result<Box<Galleries>, RemoteError> {
        let unavailable = |why: String| RemoteError::new(ErrorCode::Unavailable, why);
        let setup = |why: String| RemoteError::new(ErrorCode::NeedsSetup, why);
        let app = (self.app)(cx.data_dir());
        let catalog = app.catalog().map_err(unavailable)?;
        let mut observed = None;
        for attempt in 0..collections::MAX_STALE_RETRIES {
            // The refresh after the last export may be changing the collections.
            let view = collections::settled(ledger, &catalog, REFRESH_TIME, cx.cancel_flag())
                .map_err(|e| unavailable(format!("couldn't read the catalog: {e}")))?;
            if cx.is_cancelled() {
                return Err(RemoteError::new(ErrorCode::Cancelled, "stopped"));
            }
            let view = view.ok_or_else(|| {
                setup("refresh first with Extensions > Refresh SmugMug Collections, then check Needs publishing before you export".into())
            })?;
            let doubts = plan::list_doubts(&view);
            if !doubts.is_empty() {
                return Err(setup(plan::list_doubt_message(&doubts)));
            }
            let now = plan::observe(&view);
            if !plan::has_changes(&view.remembered, &now) {
                observed = Some(view);
                break;
            }
            match collections::observe(ledger, view) {
                Ok(view) => {
                    observed = Some(view);
                    break;
                }
                Err(collections::ObserveError::Stale(_))
                    if attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                    continue;
                }
                Err(e) => return Err(unavailable(e.into_message())),
            }
        }
        let view = observed.ok_or_else(|| unavailable(collections::OTHER_CATALOG.into()))?;
        let albums = client.albums(cx.cancel_flag()).map_err(smug_begin_error)?;
        Ok(Box::new(Galleries {
            app,
            catalog,
            work: plan::work(&view),
            ids: view.uuids.iter().map(|(id, u)| (u.clone(), *id)).collect(),
            view,
            albums: albums.into_iter().map(|a| (a.uri.clone(), a)).collect(),
            created: Mutex::default(),
        }))
    }
}
