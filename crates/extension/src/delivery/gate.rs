//! Pre-send re-checks (`gate`), send claims, settlement, and pending-send guards.
use super::queue::{Shared, Stop, StopKind, blocked};
use super::send::already_there;
use super::sync::Galleries;
use super::{AccountError, Action, check_account};
use crate::collections;
use crate::plan::Work;
use contract::{
    Album, CatalogView, Claim, Gate, LedgerError, PublishedCopy, RemoteImage, SendKind, Sending,
    SmugError, WrongOwner,
};
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Brief retry delays when the ledger can't settle a send right away.
const SETTLE_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(25), Duration::from_millis(75)];

/// Every upload, replacement, creation and automatic link passes through
/// `Shared::gate` immediately before its claim is written.
#[derive(Clone, Copy)]
pub(super) enum Effect<'a> {
    Upload {
        album: &'a Album,
        collection: Option<i64>,
    },
    Replace {
        image: &'a str,
    },
    Create {
        collection: i64,
    },
    Link {
        collection: i64,
    },
}

fn retry(mut op: impl FnMut() -> Result<(), LedgerError>) -> Result<(), LedgerError> {
    for delay in SETTLE_RETRY_DELAYS {
        if op().is_ok() {
            return Ok(());
        }
        std::thread::sleep(delay);
    }
    op()
}

impl Shared {
    /// One gate run immediately before every upload, replacement, creation or
    /// automatic link claim: not cancelled, right account, not older than what
    /// already went, and (for Sync) still wanted at the same destination now.
    pub(super) fn gate(&self, photo_uuid: &str, effect: Effect<'_>) -> Result<Option<Gate>, Stop> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled.into());
        }
        check_account(&*self.ledger, &self.member).map_err(|e| match e {
            AccountError::WrongOwner(err) => Stop::new(StopKind::Auth, err.message),
            AccountError::Unread(e) => Stop::unread(e),
        })?;
        if let Effect::Replace { image } = effect {
            self.check_order(image)?;
        }
        let Action::Sync(sync) = &self.action else {
            return Ok(None);
        };
        let (view, work) = self.now(sync)?;
        match effect {
            Effect::Upload {
                album,
                collection: Some(collection),
            } => {
                let link = still_new(sync, &view, &work, photo_uuid, collection, Some(album))?;
                if link.as_deref() != Some(album.uri.as_str()) {
                    return Err(Stop::failed(
                        "its collection doesn't stand for that gallery any more, nothing was sent",
                    ));
                }
            }
            Effect::Upload {
                collection: None, ..
            } => {}
            Effect::Create { collection } => {
                if still_new(sync, &view, &work, photo_uuid, collection, None)?.is_some() {
                    return Err(Stop::failed(
                        "its collection was renamed, moved or linked since the export began, nothing was sent",
                    ));
                }
            }
            Effect::Link { collection } => {
                let path = sync.work.places.get(&collection);
                let same_place = !view.remembered.links.contains_key(&collection)
                    && work.places.get(&collection) == path;
                let still_wanted = work.publish.get(&collection).is_some_and(|p| !p.is_empty());
                if !same_place || !still_wanted {
                    return Err(Stop::failed(
                        "its collection changed since the export began, nothing was linked",
                    ));
                }
            }
            Effect::Replace { image } => {
                let id = view.uuids.iter().find(|(_, uuid)| **uuid == photo_uuid);
                let images = id.and_then(|(id, _)| work.replace.get(id));
                if !images.is_some_and(|images| images.contains(image)) {
                    return Err(Stop::failed(
                        "taken out of its collection, or already replaced, since the export began; nothing was sent",
                    ));
                }
            }
        }
        Ok(Some(Gate {
            catalog: view.id,
            revision: view.remembered.revision,
            fingerprint: view.fingerprint,
        }))
    }

    /// Fails if a later export already succeeded for `image`.
    pub(super) fn check_order(&self, image: &str) -> Result<(), Stop> {
        if self.orders.is_older(image, self.order) {
            return Err(Stop::failed(
                "a later export already replaced it, nothing was sent",
            ));
        }
        Ok(())
    }

    /// Records that this export succeeded for `image` (called under the photo lock).
    pub(super) fn record_order(&self, image: &str) {
        self.orders.record_image(image, self.order);
    }

    /// Fails if a send for the photo, or to one of `copies`, is pending.
    pub(super) fn nothing_pending(
        &self,
        photo_uuid: &str,
        copies: &[PublishedCopy],
    ) -> Result<(), Stop> {
        let pending = self.ledger.unsettled().map_err(|e| {
            Stop::unconfirmed(format!("couldn't read which sends are unconfirmed: {e}"))
        })?;
        let stops = |s: &&Sending| {
            s.photo_uuid == photo_uuid
                || matches!(&s.what, SendKind::Replace { image, .. }
                    if copies.iter().any(|c| c.image == *image))
        };
        pending
            .iter()
            .find(stops)
            .map_or(Ok(()), |s| Err(blocked(s)))
    }

    /// Runs `gate` and writes a send claim, retrying transient catalog/revision
    /// races before giving up.
    pub(super) fn claim_send(
        &self,
        photo_uuid: &str,
        gallery: &str,
        effect: Effect<'_>,
        mut begin: impl FnMut(Option<&Gate>) -> Result<Claim, LedgerError>,
    ) -> Result<Sending, Stop> {
        for attempt in 0..collections::MAX_STALE_RETRIES {
            let gate = self.gate(photo_uuid, effect)?;
            match begin(gate.as_ref()) {
                Err(e)
                    if collections::is_retryable(&e)
                        && attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                }
                claim => return self.claimed(claim, photo_uuid, gallery),
            }
        }
        Err(Stop::failed(collections::OTHER_CATALOG))
    }

    fn claimed(
        &self,
        claim: Result<Claim, LedgerError>,
        photo_uuid: &str,
        gallery: &str,
    ) -> Result<Sending, Stop> {
        Err(match claim {
            Ok(Claim::Go(sending)) => return Ok(sending),
            Ok(Claim::Changed) => Stop::failed("the record changed, export again"),
            Ok(Claim::Unsettled(pending)) if pending.photo_uuid == photo_uuid => blocked(&pending),
            Ok(Claim::Unsettled(pending)) => Stop::unconfirmed(format!(
                "nothing was sent, the same file went out as {} for another photo",
                pending.file_name
            )),
            Ok(Claim::AlreadyThere(copy)) => {
                let image = RemoteImage {
                    uri: copy.image.clone(),
                    url: copy.url.clone(),
                };
                already_there(photo_uuid, Some(&copy), &image, gallery)
            }
            Err(e) if e.is::<WrongOwner>() => Stop::new(StopKind::Auth, e.to_string()),
            Err(e) => Stop::failed(format!("nothing was sent, couldn't write it down: {e}")),
        })
    }

    /// Settles a send by SmugMug's direct reply, or leaves it pending.
    pub(super) fn settle(
        &self,
        sending: &Sending,
        reply: Result<RemoteImage, SmugError>,
    ) -> Result<RemoteImage, Stop> {
        let remote = match reply {
            Ok(remote) => remote,
            Err(SmugError::Uncertain(why)) => {
                return Err(Stop::unconfirmed(format!("no clear answer: {why}")));
            }
            Err(declined) => return Err(self.call_off(sending, declined.into())),
        };
        let recorded = match &sending.what {
            SendKind::Upload => retry(|| self.ledger.finish_upload(sending.id, &remote)),
            SendKind::Replace { image, .. } if *image != remote.uri => {
                let got = &remote.uri;
                Err(format!("SmugMug answered for {got} instead of {image}").into())
            }
            SendKind::Replace { .. } => retry(|| self.ledger.finish_replacement(sending.id)),
        };
        self.sent.store(true, Ordering::Relaxed);
        recorded.map_err(|e| {
            let page = remote.url.as_deref().unwrap_or(&remote.uri);
            Stop::unconfirmed(format!("sent, but not recorded: {e} ({page})"))
        })?;
        Ok(remote)
    }

    /// Abandons a send that had no effect. If that can't be written down, the
    /// send stays pending and has to be reported so.
    fn call_off(&self, sending: &Sending, stop: Stop) -> Stop {
        match retry(|| self.ledger.abandon(sending.id)) {
            Ok(()) => {
                self.orders.forget_upload(sending.id);
                stop
            }
            Err(e) => Stop::unconfirmed(format!(
                "nothing was sent, but that couldn't be recorded: {e}; {}",
                stop.why
            )),
        }
    }
}

/// Fails unless the photo is still to be published from the collection, and
/// that would still go to the same place. Answers its gallery, if it has one;
/// `made` is the one this export made for it.
fn still_new(
    sync: &Galleries,
    view: &CatalogView,
    work: &Work,
    photo_uuid: &str,
    collection: i64,
    made: Option<&Album>,
) -> Result<Option<String>, Stop> {
    let gone = |what: &str| {
        let why = format!("{what} since the export began, nothing was sent");
        Err(Stop::failed(why))
    };
    let id = view.uuids.iter().find(|(_, uuid)| *uuid == photo_uuid);
    let among = |photos: Option<&BTreeSet<i64>>| {
        id.is_some_and(|(id, _)| photos.is_some_and(|p| p.contains(id)))
    };
    if !among(view.members.get(&collection)) {
        return gone("taken out of its collection");
    }
    let link = view.remembered.links.get(&collection).cloned();
    let was = sync.view.remembered.links.get(&collection);
    let moved = match (was, &link) {
        (Some(was), now) => now.as_ref() != Some(was),
        (None, Some(now)) => made.is_none_or(|album| album.uri != *now),
        (None, None) => work.places.get(&collection) != sync.work.places.get(&collection),
    };
    if moved {
        return gone("its collection was renamed, moved or linked");
    }
    if !among(work.publish.get(&collection)) {
        return gone("set aside in Never published, or already published,");
    }
    Ok(link)
}
