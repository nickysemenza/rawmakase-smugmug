//! Finds a collection's gallery on SmugMug by its folders and name, and creates
//! the ones that are missing. SmugMug lets two galleries share a name, so a
//! creation is written down first and one that went unanswered isn't repeated.
use contract::{Album, ChildKind, CreationClaim, Ledger, LedgerError, Privacy, SmugError, SmugMug};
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
    path: &[String],
    stop: &AtomicBool,
) -> Result<Found, Problem> {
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
pub(crate) fn create(
    client: &dyn SmugMug,
    ledger: &dyn Ledger,
    path: &[String],
    stop: &AtomicBool,
    keep: impl FnOnce(&Album) -> Result<(), LedgerError>,
) -> Result<Album, Problem> {
    let (mut folder, missing) = match find(client, path, stop)? {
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
    for name in folders {
        let make = || client.create_folder(&folder, name, stop);
        folder = claimed(ledger, &folder, name, true, make, |_| Ok(()))?;
    }
    let make = || client.create_gallery(&folder, name, stop);
    claimed(ledger, &folder, name, false, make, keep)
}

/// Sends one creation. `keep` records what came of it before it is settled, so
/// a crash in between leaves it pending and not forgotten.
pub(crate) fn claimed<T>(
    ledger: &dyn Ledger,
    parent: &str,
    name: &str,
    folder: bool,
    make: impl FnOnce() -> Result<T, SmugError>,
    keep: impl FnOnce(&T) -> Result<(), LedgerError>,
) -> Result<T, Problem> {
    let what = if folder { "folder" } else { "gallery" };
    let unrecorded = |e: LedgerError| {
        Problem::Unconfirmed(format!("the {what} {name} couldn't be written down: {e}"))
    };
    let creation = match ledger.begin_creation(parent, name, folder) {
        Ok(CreationClaim::Go(creation)) => creation,
        Ok(CreationClaim::Unsettled(_)) => {
            return Err(Problem::Unconfirmed(format!(
                "SmugMug never confirmed creating the {what} {name}; nothing goes there until that is settled"
            )));
        }
        Err(e) => {
            return Err(Problem::Person(format!(
                "nothing was sent, couldn't write it down: {e}"
            )));
        }
    };
    match make() {
        Ok(made) => {
            keep(&made).map_err(unrecorded)?;
            ledger
                .settle_creation(creation.id, true)
                .map_err(unrecorded)?;
            Ok(made)
        }
        Err(SmugError::Uncertain(why)) => Err(Problem::Unconfirmed(format!(
            "SmugMug didn't confirm creating the {what} {name}: {why}"
        ))),
        Err(declined) => {
            ledger
                .settle_creation(creation.id, false)
                .map_err(unrecorded)?;
            Err(declined.into())
        }
    }
}
