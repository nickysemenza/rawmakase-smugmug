//! Finding or creating SmugMug galleries and folders for deliveries.
use super::gate::Effect;
use super::queue::{Shared, Stop, StopKind};
use super::sync::Galleries;
use super::{AccountError, check_account, lock, smug_begin_error};
use crate::collections;
use crate::galleries::{self, Place, Problem, show};
use contract::{Album, Ledger, LedgerError, SmugError, SmugMug};
use rawmakase_extension::{ErrorCode, RemoteError};
use std::sync::atomic::{AtomicBool, Ordering};

impl Shared {
    /// The collection's gallery, created if it is a new collection.
    pub(super) fn gallery_of(
        &self,
        sync: &Galleries,
        photo_uuid: &str,
        collection: i64,
    ) -> Result<Album, Stop> {
        let path = &sync.work.places[&collection];
        let mut created = lock(&sync.created);
        if let Some(made) = created.get(&collection).cloned() {
            return made.map_err(Stop::failed);
        }
        if let Some(uri) = sync.view.remembered.links.get(&collection) {
            let album = sync.albums.get(uri).cloned();
            return album.ok_or_else(|| {
                Stop::failed(format!("the gallery {} isn't on SmugMug", show(path)))
            });
        }
        let gate = || {
            self.gate(photo_uuid, Effect::Create { collection })
                .map_err(stop_to_problem)
        };
        let keep = |album: &Album, creation| {
            self.link_created_gallery(photo_uuid, collection, path, album, creation)
        };
        let made = galleries::create(
            &*self.client,
            &*self.ledger,
            path,
            &self.member,
            &self.stop,
            gate,
            keep,
        );
        let (result, stop) = match made {
            Ok(album) => (Ok(album.clone()), Ok(album)),
            // Another photo may have more luck.
            Err(Problem::Smug(
                e @ (SmugError::Cancelled | SmugError::Auth(_) | SmugError::Unreachable(_)),
            )) => return Err(e.into()),
            Err(Problem::Gated(why)) => return Err(Stop::failed(why)),
            Err(Problem::Smug(e)) => (Err(e.to_string()), Err(e.into())),
            Err(Problem::Person(why)) => (Err(why.clone()), Err(Stop::failed(why))),
            Err(Problem::Unconfirmed(why)) => (Err(why.clone()), Err(Stop::unconfirmed(why))),
        };
        created.insert(collection, result);
        stop
    }

    fn link_created_gallery(
        &self,
        photo_uuid: &str,
        collection: i64,
        path: &[String],
        album: &Album,
        creation: i64,
    ) -> Result<(), LedgerError> {
        for attempt in 0..collections::MAX_STALE_RETRIES {
            match self.gate(photo_uuid, Effect::Link { collection }) {
                Ok(Some(gate)) => {
                    match self.ledger.link(
                        &gate.catalog,
                        gate.revision,
                        Some(&gate.fingerprint),
                        collection,
                        &album.uri,
                        path,
                        Some(creation),
                        Some(&self.member),
                    ) {
                        Ok(_) => return Ok(()),
                        Err(e)
                            if collections::is_retryable(&e)
                                && attempt + 1 < collections::MAX_STALE_RETRIES =>
                        {
                            collections::stale_backoff(attempt);
                        }
                        Err(_) => return self.ledger.settle_creation(creation, true),
                    }
                }
                _ => return self.ledger.settle_creation(creation, true),
            }
        }
        self.ledger.settle_creation(creation, true)
    }
}

fn stop_to_problem(stop: Stop) -> Problem {
    match stop.kind {
        StopKind::Cancelled => Problem::Smug(SmugError::Cancelled),
        StopKind::Auth => Problem::Smug(SmugError::Auth(stop.why)),
        StopKind::Unreachable => Problem::Smug(SmugError::Unreachable(stop.why)),
        StopKind::Unconfirmed => Problem::Unconfirmed(stop.why),
        StopKind::Failed => Problem::Gated(stop.why),
    }
}

fn begin_error(problem: Problem) -> RemoteError {
    match problem {
        Problem::Smug(e) => smug_begin_error(e),
        Problem::Person(why) | Problem::Gated(why) | Problem::Unconfirmed(why) => {
            RemoteError::new(ErrorCode::Unavailable, why)
        }
    }
}

pub(super) fn match_or_create_album(
    albums: &[Album],
    gallery: &str,
    create: bool,
    client: &dyn SmugMug,
    ledger: &dyn Ledger,
    member: &str,
    stop: &AtomicBool,
) -> Result<Album, RemoteError> {
    let pending = ledger.unsettled_creations().map_err(|e| {
        let why = format!("couldn't read which creations are pending: {e}");
        RemoteError::new(ErrorCode::Unavailable, why)
    })?;
    // It might be the one that was created, and only the person can say.
    let settled = |album: &Album| {
        let mut pending = pending.iter().filter(|c| !c.folder);
        match pending.find(|c| c.name.trim() == album.name.trim()) {
            None => Ok(album.clone()),
            Some(creation) => Err(begin_error(galleries::unsettled(creation))),
        }
    };
    for matches in [
        albums
            .iter()
            .filter(|a| urls_match(&a.url, gallery))
            .collect::<Vec<_>>(),
        albums
            .iter()
            .filter(|a| a.name.trim() == gallery)
            .collect::<Vec<_>>(),
    ] {
        match matches.as_slice() {
            [one] => return settled(one),
            [_, _, ..] => return Err(ambiguous_error(gallery, &matches)),
            [] => {}
        }
    }

    if looks_like_url(gallery) {
        return Err(RemoteError::new(
            ErrorCode::InvalidRequest,
            format!("no gallery found at {gallery}"),
        ));
    }
    if create {
        return create_top_gallery(gallery, client, ledger, member, stop);
    }
    Err(RemoteError::new(
        ErrorCode::InvalidRequest,
        format!(
            "no gallery named \"{gallery}\" — turn on Create gallery if missing, or check the name"
        ),
    ))
}

fn create_top_gallery(
    gallery: &str,
    client: &dyn SmugMug,
    ledger: &dyn Ledger,
    member: &str,
    stop: &AtomicBool,
) -> Result<Album, RemoteError> {
    let top = client.top_folder(stop).map_err(smug_begin_error)?;
    let make = || client.create_gallery(&top, gallery, stop);
    let place = Place {
        parent: &top,
        name: gallery,
        folder: false,
        shown: gallery,
    };
    let gate = || {
        if stop.load(Ordering::SeqCst) {
            return Err(Problem::Smug(SmugError::Cancelled));
        }
        check_account(ledger, member)
            .map(|()| None)
            .map_err(|e| match e {
                AccountError::WrongOwner(err) => Problem::Smug(SmugError::Auth(err.message)),
                AccountError::Unread(e) => Problem::Gated(format!("couldn't read the record: {e}")),
            })
    };
    let keep = |_: &Album, id| ledger.settle_creation(id, true);
    galleries::claimed(ledger, place, member, gate, make, keep).map_err(begin_error)
}

fn ambiguous_error(gallery: &str, matches: &[&Album]) -> RemoteError {
    let listed: Vec<&str> = matches
        .iter()
        .map(|a| {
            if a.url.is_empty() {
                a.uri.as_str()
            } else {
                a.url.as_str()
            }
        })
        .collect();
    RemoteError::new(
        ErrorCode::InvalidRequest,
        format!(
            "more than one gallery is named \"{gallery}\" ({}); paste the gallery URL instead",
            listed.join(", ")
        ),
    )
}

fn strip_scheme(url: &str) -> Option<&str> {
    let (scheme, rest) = url.trim().split_once("://")?;
    (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")).then_some(rest)
}

fn looks_like_url(s: &str) -> bool {
    strip_scheme(s).is_some()
}

fn urls_match(album_url: &str, input: &str) -> bool {
    looks_like_url(input)
        && looks_like_url(album_url)
        && normalize_url(album_url) == normalize_url(input)
}

fn normalize_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    let rest = strip_scheme(trimmed).unwrap_or(trimmed);
    match rest.split_once('/') {
        Some((host, path)) => format!("{}/{}", host.to_ascii_lowercase(), path),
        None => rest.to_ascii_lowercase(),
    }
}
