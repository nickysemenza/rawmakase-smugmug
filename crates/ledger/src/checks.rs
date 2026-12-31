//! Shared owner, catalog identity, and sync-gate checks.

use contract::{CatalogId, Gate, LedgerError, StaleCatalog, StaleRevision, WrongOwner};
use rusqlite::{Connection, OptionalExtension, Transaction};

use crate::{Store, err, path_str, view};

pub(crate) struct ClaimCheck<'a> {
    pub(crate) owner: &'a str,
    pub(crate) gate: Option<&'a Gate>,
}

pub(crate) struct CatalogCheck<'a> {
    pub(crate) catalog: &'a CatalogId,
    pub(crate) revision: i64,
    pub(crate) fingerprint: Option<&'a str>,
}

impl<'a> CatalogCheck<'a> {
    pub(crate) fn new(catalog: &'a CatalogId, revision: i64, fingerprint: Option<&'a str>) -> Self {
        Self {
            catalog,
            revision,
            fingerprint,
        }
    }
}

/// Verifies `catalog` is the currently seeded catalog, neither count went
/// backwards, and its remembered revision matches `revision`.
pub(crate) fn check_remembered_catalog(
    conn: &Connection,
    catalog: &CatalogId,
    revision: i64,
) -> Result<(), LedgerError> {
    let path = path_str(&catalog.path)?;
    let saved: Option<(String, i64, i64, i64)> = conn
        .query_row(
            "SELECT path, collections, photos, revision FROM remembered_catalog WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((saved_path, saved_cols, saved_photos, saved_rev)) = saved else {
        return Err(err("no catalog has been seeded"));
    };
    if saved_rev != revision {
        return Err(Box::new(StaleRevision));
    }
    if saved_path != path {
        return Err(err(format!(
            "catalog {path} is not the seeded catalog ({saved_path})"
        )));
    }
    if catalog.collections < saved_cols || catalog.photos < saved_photos {
        return Err(err(format!(
            "catalog counts went backwards (got collections={}, photos={}; recorded collections={saved_cols}, photos={saved_photos})",
            catalog.collections, catalog.photos
        )));
    }
    Ok(())
}

/// Checks inside a claim's write transaction that neither the remembered
/// revision nor the catalog file moved since the sync gate validated them.
pub(crate) fn check_gate(tx: &Transaction<'_>, gate: Option<&Gate>) -> Result<(), LedgerError> {
    let Some(gate) = gate else {
        return Ok(());
    };
    check_remembered_catalog(tx, &gate.catalog, gate.revision)?;
    let ready: bool = tx.query_row(
        "SELECT ready FROM remembered_catalog WHERE id = 1",
        [],
        |r| r.get(0),
    )?;
    if !ready {
        return Err(Box::new(StaleRevision));
    }
    let now = view::read_catalog_once(&gate.catalog.path)?;
    if now.view.fingerprint != gate.fingerprint {
        return Err(Box::new(StaleCatalog));
    }
    Ok(())
}

pub(crate) fn read_owner(conn: &Connection) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT member FROM owner WHERE id = 1", [], |r| r.get(0))
        .optional()
}

pub(crate) fn check_owner(conn: &Connection, member: &str) -> Result<(), LedgerError> {
    if let Some(owner) = read_owner(conn)?
        && owner != member
    {
        return Err(Box::new(WrongOwner {
            owner,
            member: member.to_owned(),
        }));
    }
    Ok(())
}

pub(crate) fn ensure_owner(tx: &Transaction<'_>, member: &str) -> Result<(), LedgerError> {
    if member.is_empty() {
        return Err(err("owner member name cannot be empty"));
    }
    check_owner(tx, member)?;
    tx.execute(
        "INSERT OR IGNORE INTO owner (id, member) VALUES (1, ?1)",
        [member],
    )?;
    Ok(())
}

pub(crate) fn claim_owner(store: &Store, member: &str) -> Result<String, LedgerError> {
    store.immediate(|tx| {
        if let Some(stored) = read_owner(tx)? {
            return Ok(stored);
        }
        if member.is_empty() {
            return Err(err("owner member name cannot be empty"));
        }
        tx.execute("INSERT INTO owner (id, member) VALUES (1, ?1)", [member])?;
        Ok(member.to_owned())
    })
}
