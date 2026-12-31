use super::Inner;
use super::state::{CatalogDoubts, DoubtAction, SyncWork};
use crate::collections::{self, Unlinked};
use crate::delivery::same_account;
use crate::galleries::{self, Found, Problem, say};
use crate::plan;
use crate::read_api_key;
use contract::{ApiKey, CatalogView, Ledger, LedgerError};
use rawmakase_extension::Context;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

const COLLECTION_CHANGED: &str = "That collection changed. Refresh and look again.";

impl Inner {
    /// Links a collection to the gallery the last refresh found for it, if that
    /// is still as the person saw it.
    pub(super) fn start_link(self: &Arc<Self>, cx: &Context, collection: i64) {
        let state = self.lock();
        let Some(seen) = (!state.busy_sending())
            .then(|| state.refreshed.as_ref()?.as_ref().ok())
            .flatten()
            .and_then(|done| done.unlinked.iter().find(|u| u.collection == collection))
            .cloned()
        else {
            return;
        };
        let (data_dir, dir) = (cx.data_dir().to_path_buf(), cx.data_dir().to_path_buf());
        let api_key = read_api_key(cx.settings()).map_err(|e| e.message);
        let was = seen.clone();
        self.spawn_decision(
            state,
            cx.host(),
            SyncWork::Link,
            "smugmug-link",
            move |inner| inner.link(&data_dir, &api_key?, &was),
            move |inner, state, outcome| {
                let now = outcome?;
                if now.is_some() {
                    state.sync_error = Some((
                        SyncWork::Link,
                        "That gallery changed on SmugMug, so nothing was linked. Look at it again."
                            .into(),
                    ));
                }
                if let Some(Ok(done)) = &mut state.refreshed {
                    done.unlinked.retain(|u| *u != seen);
                    done.unlinked.extend(now);
                    done.save(&dir, &inner.redactor);
                }
                Ok(())
            },
        );
    }

    /// Answers the gallery as it is now if it isn't as it was `seen`, and links
    /// nothing then.
    fn link(
        &self,
        data_dir: &Path,
        api_key: &ApiKey,
        seen: &Unlinked,
    ) -> Result<Option<Unlinked>, String> {
        let _process = self.process_lock.acquire(data_dir)?;
        let ledger = self.open_ledger(data_dir)?;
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
        self.retry_catalog(data_dir, &seen.catalog, &*ledger, |view| {
            let work = plan::work(view);
            if !view.remembered.known || work.places.get(&seen.collection) != Some(&seen.path) {
                return Err(COLLECTION_CHANGED.into());
            }
            Ok(ledger
                .link(
                    &view.id,
                    view.remembered.revision,
                    Some(&view.fingerprint),
                    seen.collection,
                    &album.uri,
                    &seen.path,
                    None,
                    Some(&member),
                )
                .map(drop))
        })?;
        Ok(None)
    }

    pub(super) fn read_doubts(&self, data_dir: &Path) -> Option<CatalogDoubts> {
        let catalog = (self.app)(data_dir).catalog().ok()?;
        let ledger = (self.ledger)(data_dir).ok()?;
        let view = ledger.view(&catalog).ok()?;
        Some(CatalogDoubts {
            catalog,
            lists: plan::list_doubts(&view),
            links: plan::link_doubts(&view),
        })
    }

    pub(super) fn start_resolve_doubt(
        self: &Arc<Self>,
        cx: &Context,
        collection: i64,
        is_list: bool,
        keep: bool,
    ) {
        let state = self.lock();
        if state.busy_sending() {
            return;
        }
        let Some((catalog, action)) = state.doubts.as_ref().and_then(|d| {
            let action = if is_list {
                let seen = d
                    .lists
                    .iter()
                    .find(|l| l.collection == collection && (!keep || l.in_root))?
                    .clone();
                DoubtAction::List { seen, keep }
            } else {
                let seen = d
                    .links
                    .iter()
                    .find(|l| {
                        l.collection == collection && (!keep || l.current_kind == "collection")
                    })?
                    .clone();
                DoubtAction::Link { seen, keep }
            };
            Some((d.catalog.clone(), action))
        }) else {
            return;
        };
        let (data_dir, dir) = (cx.data_dir().to_path_buf(), cx.data_dir().to_path_buf());
        self.spawn_decision(
            state,
            cx.host(),
            SyncWork::Doubt,
            "smugmug-doubt",
            move |inner| inner.resolve_doubt(&data_dir, &catalog, &action),
            move |inner, state, outcome| {
                state.doubts = inner.read_doubts(&dir);
                outcome?;
                if is_list
                    && matches!(state.refreshed, Some(Err(_)))
                    && state.doubts.as_ref().is_none_or(|d| d.lists.is_empty())
                {
                    state.refreshed = None;
                }
                Ok(())
            },
        );
    }

    fn resolve_doubt(
        &self,
        data_dir: &Path,
        catalog: &Path,
        action: &DoubtAction,
    ) -> Result<(), String> {
        let _process = self.process_lock.acquire(data_dir)?;
        let ledger = self.open_ledger(data_dir)?;
        self.retry_catalog(data_dir, catalog, &*ledger, |view| match action {
            DoubtAction::List { seen, keep } => {
                let ok = plan::list_doubts(view)
                    .into_iter()
                    .find(|d| d.collection == seen.collection)
                    .is_some_and(|now| now == *seen && (!keep || now.in_root));
                if !ok {
                    return Err(COLLECTION_CHANGED.into());
                }
                Ok(ledger
                    .resolve_list(
                        &view.id,
                        view.remembered.revision,
                        Some(&view.fingerprint),
                        seen.collection,
                        keep.then_some(seen.current_name.as_str()),
                    )
                    .map(drop))
            }
            DoubtAction::Link { seen, keep } => {
                let ok = plan::link_doubts(view)
                    .into_iter()
                    .find(|d| d.collection == seen.collection)
                    .is_some_and(|now| now == *seen && (!keep || now.current_kind == "collection"));
                if !ok {
                    return Err(COLLECTION_CHANGED.into());
                }
                let hold = if *keep {
                    BTreeSet::new()
                } else {
                    view.members
                        .get(&seen.collection)
                        .into_iter()
                        .flatten()
                        .copied()
                        .filter(|p| view.uuids.contains_key(p))
                        .collect()
                };
                Ok(ledger
                    .resolve_link(
                        &view.id,
                        view.remembered.revision,
                        Some(&view.fingerprint),
                        seen.collection,
                        keep.then_some(seen.current_name.as_str()),
                        &hold,
                    )
                    .map(drop))
            }
        })
    }

    fn retry_catalog(
        &self,
        data_dir: &Path,
        catalog: &Path,
        ledger: &dyn Ledger,
        mut apply: impl FnMut(&CatalogView) -> Result<Result<(), LedgerError>, String>,
    ) -> Result<(), String> {
        for attempt in 0..collections::MAX_STALE_RETRIES {
            if (self.app)(data_dir).catalog()? != catalog {
                return Err(COLLECTION_CHANGED.into());
            }
            let view = ledger.view(catalog).map_err(|e| e.to_string())?;
            match apply(&view)? {
                Ok(()) => return Ok(()),
                Err(e)
                    if collections::is_retryable(&e)
                        && attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(COLLECTION_CHANGED.into())
    }
}
