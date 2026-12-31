//! SQLite-backed record of which photo is published where.

mod backup;
mod catalog;
mod checks;
mod creations;
mod import;
mod plan_hash;
mod remembered;
mod schema;
mod sends;
mod uri;
mod view;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use checks::{CatalogCheck, ClaimCheck};
use contract::{
    Album, CatalogId, CatalogView, Claim, Creation, CreationClaim, Gaps, Gate, Ledger, LedgerError,
    MatchReport, Observed, OwnList, Placed, PublishedCopy, RemoteImage, Sending,
};
use rusqlite::{Connection, Transaction, TransactionBehavior};

/// How long something sent or created may be missing from SmugMug's listings.
pub(crate) const LISTING_LAG: i64 = 60 * 60;

#[derive(Debug)]
pub(crate) struct MessageError(String);

impl fmt::Display for MessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MessageError {}

pub(crate) fn err(msg: impl Into<String>) -> LedgerError {
    Box::new(MessageError(msg.into()))
}

pub(crate) fn path_str(path: &Path) -> Result<&str, LedgerError> {
    path.to_str()
        .ok_or_else(|| err("catalog path is not valid UTF-8"))
}

pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// SQLite implementation of [`contract::Ledger`].
pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    /// Opens or creates the ledger database at `path`.
    ///
    /// Refuses databases with a `user_version` newer than this build understands.
    /// Before upgrading an existing database, writes a verified copy beside it.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LedgerError> {
        Ok(Self {
            conn: Mutex::new(schema::open(path.as_ref())?),
        })
    }

    /// Once per UTC day, writes `published-YYYY-MM-DD.sqlite` into `folder` via
    /// SQLite's backup API, through a temporary file and rename, and prunes
    /// older files of that exact name pattern beyond `keep`. Calling it again
    /// that day does nothing.
    pub fn copy_daily(&self, folder: &Path, keep: usize) -> Result<(), LedgerError> {
        let today = backup::today_daily_name();
        if folder.join(&today).try_exists()? {
            return Ok(());
        }
        let conn = self.lock_conn()?;
        backup::write_daily_copy(&conn, folder, &today, keep)
    }

    pub(crate) fn lock_conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>, LedgerError> {
        self.conn
            .lock()
            .map_err(|_| err("ledger connection lock poisoned"))
    }

    pub(crate) fn immediate<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, LedgerError>,
    ) -> Result<T, LedgerError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }
}

impl Ledger for Store {
    fn copies_of(&self, photo_uuid: &str) -> Result<Vec<PublishedCopy>, LedgerError> {
        sends::copies_of(self, photo_uuid)
    }

    fn copy_of_image(&self, image: &str) -> Result<Option<PublishedCopy>, LedgerError> {
        sends::copy_of_image(self, image)
    }

    fn published_photos(&self) -> Result<usize, LedgerError> {
        sends::published_photos(self)
    }

    fn mark(&self) -> Result<i64, LedgerError> {
        sends::mark(self)
    }

    fn begin_upload(
        &self,
        photo_uuid: &str,
        album: &Album,
        file_name: &str,
        file_md5: &str,
        listed: i64,
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<Claim, LedgerError> {
        sends::begin_upload(
            self,
            photo_uuid,
            album,
            sends::SentFile {
                name: file_name,
                md5: file_md5,
            },
            listed,
            ClaimCheck { owner, gate },
        )
    }

    fn begin_replacement(
        &self,
        photo_uuid: &str,
        image: &str,
        gallery: Option<&str>,
        before: &str,
        file_name: &str,
        file_md5: &str,
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<Claim, LedgerError> {
        sends::begin_replacement(
            self,
            photo_uuid,
            image,
            gallery,
            before,
            sends::SentFile {
                name: file_name,
                md5: file_md5,
            },
            ClaimCheck { owner, gate },
        )
    }

    fn finish_upload(&self, id: i64, image: &RemoteImage) -> Result<(), LedgerError> {
        sends::finish_upload(self, id, image)
    }

    fn finish_replacement(&self, id: i64) -> Result<(), LedgerError> {
        sends::settle_alone(self, id, Some("replace"), "finished")
    }

    fn abandon(&self, id: i64) -> Result<(), LedgerError> {
        sends::settle_alone(self, id, None, "abandoned")
    }

    fn unsettled(&self) -> Result<Vec<Sending>, LedgerError> {
        sends::unsettled(self)
    }

    fn note_exported(&self, photo_uuid: &str, image: &str, at: i64) -> Result<(), LedgerError> {
        sends::note_exported(self, photo_uuid, image, at)
    }

    fn view(&self, rawmakase: &Path) -> Result<CatalogView, LedgerError> {
        view::read(self, rawmakase)
    }

    fn seed(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        links: &BTreeMap<i64, String>,
        link_names: &BTreeMap<i64, String>,
        held: &BTreeSet<i64>,
        gaps: &Gaps,
        lists: &BTreeMap<i64, OwnList>,
        list_known: &BTreeMap<i64, BTreeMap<i64, bool>>,
    ) -> Result<i64, LedgerError> {
        remembered::seed(
            self,
            CatalogCheck::new(catalog, revision, fingerprint),
            remembered::SeedData {
                links,
                link_names,
                held,
                gaps,
                lists,
                list_known,
            },
        )
    }

    fn observe(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        observed: &Observed,
    ) -> Result<i64, LedgerError> {
        remembered::observe(
            self,
            CatalogCheck::new(catalog, revision, fingerprint),
            observed,
        )
    }

    fn ready(
        &self,
        catalog: &CatalogId,
        revision: i64,
        finished: Option<&Placed>,
    ) -> Result<i64, LedgerError> {
        remembered::ready(self, catalog, revision, finished)
    }

    fn placing(
        &self,
        catalog: &CatalogId,
        revision: i64,
        list: i64,
        photos: &BTreeMap<i64, bool>,
    ) -> Result<i64, LedgerError> {
        remembered::placing(self, catalog, revision, list, photos)
    }

    fn own(
        &self,
        catalog: &CatalogId,
        revision: i64,
        name: &str,
        collection: i64,
    ) -> Result<i64, LedgerError> {
        remembered::own(self, catalog, revision, name, collection)
    }

    fn link(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        album: &str,
        path: &[String],
        creation: Option<i64>,
        owner: Option<&str>,
    ) -> Result<i64, LedgerError> {
        remembered::link(
            self,
            CatalogCheck::new(catalog, revision, fingerprint),
            collection,
            album,
            path,
            creation,
            owner,
        )
    }

    fn resolve_list(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        new_name: Option<&str>,
    ) -> Result<i64, LedgerError> {
        remembered::resolve_list(
            self,
            CatalogCheck::new(catalog, revision, fingerprint),
            collection,
            new_name,
        )
    }

    fn resolve_link(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        new_name: Option<&str>,
        hold: &BTreeSet<i64>,
    ) -> Result<i64, LedgerError> {
        remembered::resolve_link(
            self,
            CatalogCheck::new(catalog, revision, fingerprint),
            collection,
            new_name,
            hold,
        )
    }

    fn unmark(&self, photo_uuid: &str) -> Result<(), LedgerError> {
        remembered::unmark(self, photo_uuid)
    }

    fn owner(&self) -> Result<Option<String>, LedgerError> {
        Ok(checks::read_owner(&*self.lock_conn()?)?)
    }

    fn claim_owner(&self, member: &str) -> Result<String, LedgerError> {
        checks::claim_owner(self, member)
    }

    fn begin_creation(
        &self,
        parent: &str,
        name: &str,
        folder: bool,
        shown: &str,
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<CreationClaim, LedgerError> {
        creations::begin_creation(
            self,
            parent,
            name,
            folder,
            shown,
            ClaimCheck { owner, gate },
        )
    }

    fn settle_creation(&self, id: i64, created: bool) -> Result<(), LedgerError> {
        self.immediate(|tx| creations::settle_in_tx(tx, id, created))
    }

    fn unsettled_creations(&self) -> Result<Vec<Creation>, LedgerError> {
        creations::unsettled_creations(self)
    }

    fn import(
        &self,
        lightroom: &Path,
        rawmakase: &Path,
        approved: Option<&str>,
    ) -> Result<MatchReport, LedgerError> {
        import::run(self, lightroom, rawmakase, approved)
    }
}
