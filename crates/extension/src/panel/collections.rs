use super::Inner;
use super::state::{CatalogDoubts, DoubtAction, PanelState};
use crate::collections::{self, Unlinked};
use crate::delivery::same_account;
use crate::galleries::{self, Found, Problem, say};
use crate::plan;
use crate::read_api_key;
use contract::ApiKey;
use rawmakase_extension::Context;
use std::path::Path;
use std::sync::Arc;

impl Inner {
    /// Links a collection to the gallery the last refresh found for it, if that
    /// is still as the person saw it.
    pub(super) fn start_link(self: &Arc<Self>, cx: &Context, collection: i64) {
        let mut state = self.lock();
        let offer = |state: &PanelState| {
            let done = state.refreshed.as_ref()?.as_ref().ok()?;
            let mut offers = done.unlinked.iter();
            offers.find(|u| u.collection == collection).cloned()
        };
        let Some(seen) = offer(&state).filter(|_| !state.deciding && !state.refreshing) else {
            return;
        };
        state.deciding = true;
        state.send_status = None;
        drop(state);

        let (data_dir, dir) = (cx.data_dir().to_path_buf(), cx.data_dir().to_path_buf());
        let api_key = read_api_key(cx.settings()).map_err(|e| e.message);
        let was = seen.clone();
        let work = move |inner: &Self| inner.link(&data_dir, &api_key?, &was);
        let started = self.spawn(cx.host(), "smugmug-link", work, move |inner, state, outcome| {
            state.deciding = false;
            let now = match outcome {
                Ok(now) => now,
                Err(why) => {
                    state.send_status = Some(why);
                    return true;
                }
            };
            if now.is_some() {
                let why = "That gallery changed on SmugMug, so nothing was linked. Look at it again below.";
                state.send_status = Some(why.into());
            }
            if let Some(Ok(done)) = &mut state.refreshed {
                done.unlinked.retain(|u| *u != seen);
                done.unlinked.extend(now);
                done.save(&dir, &inner.redactor);
            }
            true
        });
        if let Err(why) = started {
            let mut state = self.lock();
            state.deciding = false;
            state.send_status = Some(why);
        }
    }

    /// Answers the gallery as it is now if it isn't as it was `seen`, and links
    /// nothing then.
    fn link(
        &self,
        data_dir: &Path,
        api_key: &ApiKey,
        seen: &Unlinked,
    ) -> Result<Option<Unlinked>, String> {
        const CHANGED: &str = "That collection changed. Refresh and look again.";
        let _process = self.process_lock.acquire(data_dir)?;
        let ledger =
            (self.ledger)(data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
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
        for attempt in 0..collections::MAX_STALE_RETRIES {
            if (self.app)(data_dir).catalog()? != seen.catalog {
                return Err(CHANGED.into());
            }
            let view = ledger.view(&seen.catalog).map_err(|e| e.to_string())?;
            let work = plan::work(&view);
            if !view.remembered.known || work.places.get(&seen.collection) != Some(&seen.path) {
                return Err(CHANGED.into());
            }
            match ledger.link(
                &view.id,
                view.remembered.revision,
                Some(&view.fingerprint),
                seen.collection,
                &album.uri,
                &seen.path,
                None,
                Some(&member),
            ) {
                Ok(_) => return Ok(None),
                Err(e)
                    if collections::is_retryable(&e)
                        && attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(CHANGED.into())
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
        let mut state = self.lock();
        if state.deciding || state.refreshing {
            return;
        }
        let Some((catalog, action)) = state.doubts.as_ref().and_then(|d| {
            let action = if is_list {
                let seen = d.lists.iter().find(|l| l.collection == collection)?.clone();
                if keep && !seen.in_root {
                    return None;
                }
                DoubtAction::List { seen, keep }
            } else {
                let seen = d.links.iter().find(|l| l.collection == collection)?.clone();
                if keep && seen.current_kind != "collection" {
                    return None;
                }
                DoubtAction::Link { seen, keep }
            };
            Some((d.catalog.clone(), action))
        }) else {
            return;
        };
        state.deciding = true;
        state.send_status = None;
        drop(state);

        let (data_dir, dir) = (cx.data_dir().to_path_buf(), cx.data_dir().to_path_buf());
        let work = move |inner: &Self| inner.resolve_doubt(&data_dir, &catalog, &action);
        let started = self.spawn(
            cx.host(),
            "smugmug-doubt",
            work,
            move |inner, state, outcome| {
                state.deciding = false;
                state.doubts = inner.read_doubts(&dir);
                match outcome {
                    Ok(()) if is_list => {
                        if matches!(state.refreshed, Some(Err(_)))
                            && state.doubts.as_ref().is_none_or(|d| d.lists.is_empty())
                        {
                            state.refreshed = None;
                        }
                    }
                    Ok(()) => {}
                    Err(why) => state.send_status = Some(why),
                }
                true
            },
        );
        if let Err(why) = started {
            let mut state = self.lock();
            state.deciding = false;
            state.send_status = Some(why);
        }
    }

    fn resolve_doubt(
        &self,
        data_dir: &Path,
        catalog: &Path,
        action: &DoubtAction,
    ) -> Result<(), String> {
        const CHANGED: &str = "That collection changed. Refresh and look again.";
        let _process = self.process_lock.acquire(data_dir)?;
        let ledger =
            (self.ledger)(data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
        for attempt in 0..collections::MAX_STALE_RETRIES {
            if (self.app)(data_dir).catalog()? != catalog {
                return Err(CHANGED.into());
            }
            let view = ledger.view(catalog).map_err(|e| e.to_string())?;
            let res = match action {
                DoubtAction::List { seen, keep } => {
                    let ok = plan::list_doubts(&view)
                        .into_iter()
                        .find(|d| d.collection == seen.collection)
                        .is_some_and(|now| now == *seen && (!keep || now.in_root));
                    if !ok {
                        return Err(CHANGED.into());
                    }
                    ledger.resolve_list(
                        &view.id,
                        view.remembered.revision,
                        Some(&view.fingerprint),
                        seen.collection,
                        keep.then_some(seen.current_name.as_str()),
                    )
                }
                DoubtAction::Link { seen, keep } => {
                    let ok = plan::link_doubts(&view)
                        .into_iter()
                        .find(|d| d.collection == seen.collection)
                        .is_some_and(|now| {
                            now == *seen && (!keep || now.current_kind == "collection")
                        });
                    if !ok {
                        return Err(CHANGED.into());
                    }
                    let hold = if *keep {
                        std::collections::BTreeSet::new()
                    } else {
                        view.members
                            .get(&seen.collection)
                            .into_iter()
                            .flatten()
                            .copied()
                            .filter(|p| view.uuids.contains_key(p))
                            .collect()
                    };
                    ledger.resolve_link(
                        &view.id,
                        view.remembered.revision,
                        Some(&view.fingerprint),
                        seen.collection,
                        keep.then_some(seen.current_name.as_str()),
                        &hold,
                    )
                }
            };
            match res {
                Ok(_) => return Ok(()),
                Err(e)
                    if collections::is_retryable(&e)
                        && attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(CHANGED.into())
    }
}
