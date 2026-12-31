//! Gallery and folder creation claims.

use contract::{Creation, CreationClaim, LedgerError};
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::checks::{ClaimCheck, check_gate, check_owner, ensure_owner};
use crate::{LISTING_LAG, Store, err, unix_now};

const CREATION_COLUMNS: &str = "id, parent, name, folder, shown, started";

fn creation_from_row(row: &Row<'_>) -> rusqlite::Result<Creation> {
    Ok(Creation {
        id: row.get(0)?,
        parent: row.get(1)?,
        name: row.get(2)?,
        folder: row.get::<_, i64>(3)? != 0,
        shown: row.get(4)?,
        started: row.get(5)?,
    })
}

pub(crate) fn settle_in_tx(
    tx: &Transaction<'_>,
    id: i64,
    created: bool,
) -> Result<(), LedgerError> {
    let target = if created { "created" } else { "abandoned" };
    let was: Option<String> = tx
        .query_row("SELECT state FROM creations WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()?;
    match was.as_deref() {
        None => Err(err(format!("unknown creation id {id}"))),
        Some(was) if was == target => Ok(()),
        Some("unsettled") => {
            tx.execute(
                "UPDATE creations SET state = ?1, settled = ?2 WHERE id = ?3",
                params![target, unix_now(), id],
            )?;
            Ok(())
        }
        Some(was) => Err(err(format!("creation {id} was already {was}"))),
    }
}

pub(crate) fn begin_creation(
    store: &Store,
    parent: &str,
    name: &str,
    folder: bool,
    shown: &str,
    check: ClaimCheck<'_>,
) -> Result<CreationClaim, LedgerError> {
    let folder_flag = i64::from(folder);
    store.immediate(|tx| {
        check_owner(tx, check.owner)?;
        check_gate(tx, check.gate)?;
        let pending: Option<Creation> = tx
            .query_row(
                &format!(
                    "SELECT {CREATION_COLUMNS} FROM creations
                     WHERE state = 'unsettled' AND parent = ?1 AND folder = ?2 AND name = ?3
                     ORDER BY id LIMIT 1"
                ),
                params![parent, folder_flag, name],
                creation_from_row,
            )
            .optional()?;
        if let Some(pending) = pending {
            return Ok(CreationClaim::Unsettled(pending));
        }

        let started = unix_now();
        let recent: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM creations
                 WHERE state = 'created' AND parent = ?1 AND folder = ?2 AND name = ?3
                   AND settled > ?4)",
            params![parent, folder_flag, name, started - LISTING_LAG],
            |r| r.get(0),
        )?;
        if recent {
            return Ok(CreationClaim::Recent);
        }
        ensure_owner(tx, check.owner)?;
        tx.execute(
            "INSERT INTO creations (parent, name, folder, shown, started)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![parent, name, folder_flag, shown, started],
        )?;
        Ok(CreationClaim::Go(Creation {
            id: tx.last_insert_rowid(),
            parent: parent.to_owned(),
            name: name.to_owned(),
            folder,
            shown: shown.to_owned(),
            started,
        }))
    })
}

pub(crate) fn unsettled_creations(store: &Store) -> Result<Vec<Creation>, LedgerError> {
    let conn = store.lock_conn()?;
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {CREATION_COLUMNS} FROM creations WHERE state = 'unsettled' ORDER BY id"
    ))?;
    Ok(stmt
        .query_map([], creation_from_row)?
        .collect::<Result<_, _>>()?)
}
