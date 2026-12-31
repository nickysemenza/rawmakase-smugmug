//! Finds a collection's gallery on SmugMug by its folders and name, and creates
//! the ones that are missing. SmugMug lets two galleries share a name, so a
//! creation is written down first and one that went unanswered isn't repeated.
use crate::collections;
use contract::{
    Album, ChildKind, Creation, CreationClaim, Gate, Ledger, LedgerError, Privacy, SmugError,
    SmugMug, WrongOwner,
};
use std::sync::atomic::AtomicBool;

/// Where a path leads on SmugMug.
pub(crate) enum Found {
    There(Album, Privacy),
    /// It isn't there. This is the deepest folder that is, and what is missing
    /// in it: folders, then the gallery's own name.
    Missing(String, Vec<String>),
}

pub(crate) enum Problem {
    Smug(SmugError),
    /// Nothing was sent, and trying again won't help before the person acts.
    Person(String),
    /// Refused by the pre-claim gate for this photo; other photos may still go.
    Gated(String),
    /// A creation is pending.
    Unconfirmed(String),
}

impl From<SmugError> for Problem {
    fn from(e: SmugError) -> Self {
        Self::Smug(e)
    }
}

pub(crate) fn show(path: &[String]) -> String {
    path.join(" › ")
}

pub(crate) fn say(privacy: Privacy) -> &'static str {
    match privacy {
        Privacy::Public => "public",
        Privacy::Unlisted => "unlisted",
        Privacy::Private => "private",
        Privacy::Unknown => "of unknown privacy",
    }
}

pub(crate) fn find(
    client: &dyn SmugMug,
    ledger: &dyn Ledger,
    path: &[String],
    stop: &AtomicBool,
) -> Result<Found, Problem> {
    let pending = ledger
        .unsettled_creations()
        .map_err(|e| Problem::Person(format!("couldn't read which creations are pending: {e}")))?;
    let mut folder = client.top_folder(stop)?;
    for (depth, name) in path.iter().enumerate() {
        let last = depth + 1 == path.len();
        let children = client.children(&folder, stop)?;
        let mut same = children
            .into_iter()
            .filter(|c| c.name.trim() == name.trim());
        let here = show(&path[..=depth]);
        let Some(child) = same.next() else {
            return Ok(Found::Missing(folder, path[depth..].to_vec()));
        };
        if same.next().is_some() {
            return Err(Problem::Person(format!(
                "SmugMug has more than one {here}; rename one there"
            )));
        }
        // Whether this is the one that was created, only the person can say.
        let is_it = |c: &&Creation| c.parent == folder && c.name.trim() == name.trim();
        if let Some(creation) = pending.iter().find(is_it) {
            return Err(unsettled(creation));
        }
        match child.what {
            ChildKind::Gallery { album, privacy } if last => {
                return Ok(Found::There(album, privacy));
            }
            ChildKind::Folder if !last => folder = child.node,
            _ => {
                let what = if last { "gallery" } else { "folder" };
                return Err(Problem::Person(format!(
                    "{here} on SmugMug isn't a {what}; rename the collection"
                )));
            }
        }
    }
    Err(Problem::Person("the collection has no name".into()))
}

/// Creates the gallery at `path` with the folders it needs, all unlisted. One
/// that is there already is left alone: only the person can say it is meant.
/// `gate` runs after the lookup and immediately before each creation claim.
pub(crate) fn create(
    client: &dyn SmugMug,
    ledger: &dyn Ledger,
    path: &[String],
    owner: &str,
    stop: &AtomicBool,
    mut gate: impl FnMut() -> Result<Option<Gate>, Problem>,
    keep: impl FnOnce(&Album, i64) -> Result<(), LedgerError>,
) -> Result<Album, Problem> {
    let (mut folder, missing) = match find(client, ledger, path, stop)? {
        Found::Missing(folder, missing) => (folder, missing),
        Found::There(_, privacy) => {
            return Err(Problem::Person(format!(
                "SmugMug already has a gallery {}, which is {}; to publish there, refresh and choose Link in Preferences > Extensions > SmugMug",
                show(path),
                say(privacy)
            )));
        }
    };
    let Some((name, folders)) = missing.split_last() else {
        return Err(Problem::Person("the collection has no name".into()));
    };
    let there = path.len() - missing.len();
    for (depth, name) in (there + 1..).zip(folders) {
        let place = Place {
            parent: &folder,
            name,
            folder: true,
            shown: &show(&path[..depth]),
        };
        let make = || client.create_folder(&folder, name, stop);
        let keep = |_: &String, id| ledger.settle_creation(id, true);
        folder = claimed(ledger, place, owner, &mut gate, make, keep)?;
    }
    let place = Place {
        parent: &folder,
        name,
        folder: false,
        shown: &show(path),
    };
    claimed(
        ledger,
        place,
        owner,
        gate,
        || client.create_gallery(&folder, name, stop),
        keep,
    )
}

/// What to create, and where.
pub(crate) struct Place<'a> {
    pub(crate) parent: &'a str,
    pub(crate) name: &'a str,
    pub(crate) folder: bool,
    pub(crate) shown: &'a str,
}

pub(crate) fn unsettled(creation: &Creation) -> Problem {
    let what = if creation.folder { "folder" } else { "gallery" };
    Problem::Unconfirmed(format!(
        "SmugMug never confirmed creating the {what} {}; nothing goes there until you settle that in Preferences > Extensions > SmugMug",
        creation.shown
    ))
}

/// Sends one creation. `gate` runs immediately before the claim is written,
/// and `keep` settles it together with whatever else is to be recorded, so a
/// crash can't leave one without the other.
pub(crate) fn claimed<T>(
    ledger: &dyn Ledger,
    place: Place<'_>,
    owner: &str,
    mut gate: impl FnMut() -> Result<Option<Gate>, Problem>,
    make: impl FnOnce() -> Result<T, SmugError>,
    keep: impl FnOnce(&T, i64) -> Result<(), LedgerError>,
) -> Result<T, Problem> {
    let what = if place.folder { "folder" } else { "gallery" };
    let shown = place.shown;
    let unrecorded = |e: LedgerError| {
        Problem::Unconfirmed(format!("the {what} {shown} couldn't be written down: {e}"))
    };
    let mut claimed_creation = None;
    for attempt in 0..collections::MAX_STALE_RETRIES {
        let checked = gate()?;
        let claim = ledger.begin_creation(
            place.parent,
            place.name,
            place.folder,
            shown,
            owner,
            checked.as_ref(),
        );
        match claim {
            Ok(CreationClaim::Go(creation)) => {
                claimed_creation = Some(creation);
                break;
            }
            Ok(CreationClaim::Unsettled(creation)) => return Err(unsettled(&creation)),
            Ok(CreationClaim::Recent) => {
                return Err(Problem::Person(format!(
                    "the {what} {shown} was created a moment ago, but SmugMug doesn't list it yet; try again later"
                )));
            }
            Err(e)
                if collections::is_retryable(&e)
                    && attempt + 1 < collections::MAX_STALE_RETRIES =>
            {
                collections::stale_backoff(attempt);
                continue;
            }
            Err(e) if e.is::<WrongOwner>() => {
                return Err(Problem::Smug(SmugError::Auth(e.to_string())));
            }
            Err(e) => {
                return Err(Problem::Person(format!(
                    "nothing was sent, couldn't write it down: {e}"
                )));
            }
        }
    }
    let creation =
        claimed_creation.ok_or_else(|| Problem::Gated(collections::OTHER_CATALOG.into()))?;
    match make() {
        Ok(made) => {
            keep(&made, creation.id).map_err(unrecorded)?;
            Ok(made)
        }
        Err(SmugError::Uncertain(why)) => Err(Problem::Unconfirmed(format!(
            "SmugMug didn't confirm creating the {what} {shown}: {why}"
        ))),
        Err(declined) => {
            ledger
                .settle_creation(creation.id, false)
                .map_err(unrecorded)?;
            Err(declined.into())
        }
    }
}
