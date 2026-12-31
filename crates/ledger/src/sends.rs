//! Uploads, replacements, settling, abandoning, and recorded published copies.

use std::path::PathBuf;

use contract::{
    Album, Claim, Gate, LedgerError, PublishedCopy, RemoteImage, SendKind, Sending, safe_url,
};
use rusqlite::{OptionalExtension, Params, Row, Transaction, TransactionBehavior, params};

use crate::checks::{check_gate, check_owner, ensure_owner};
use crate::{LISTING_LAG, Store, err, unix_now, uri};

const SEND_COLUMNS: &str = "id, photo_uuid, kind, album, image, backup_path, backup_md5, \
     file_name, file_md5, gallery, link, started";
const COPY_COLUMNS: &str = "c.photo_uuid, c.album, c.image, c.url";

pub(crate) struct Upload<'a> {
    pub(crate) photo_uuid: &'a str,
    pub(crate) album: &'a Album,
    pub(crate) file_name: &'a str,
    pub(crate) file_md5: &'a str,
    pub(crate) listed: i64,
    pub(crate) owner: &'a str,
    pub(crate) gate: Option<&'a Gate>,
}

pub(crate) struct Replacement<'a> {
    pub(crate) photo_uuid: &'a str,
    pub(crate) image: &'a str,
    pub(crate) gallery: Option<&'a str>,
    pub(crate) before: &'a str,
    pub(crate) file_name: &'a str,
    pub(crate) file_md5: &'a str,
    pub(crate) owner: &'a str,
    pub(crate) gate: Option<&'a Gate>,
}

fn sending_from_row(row: &Row<'_>) -> rusqlite::Result<Sending> {
    let what = match row.get_ref("kind")?.as_str()? {
        "upload" => SendKind::Upload,
        _ => SendKind::Replace {
            image: row.get("image")?,
            before: row.get("backup_md5")?,
            backup: row
                .get::<_, Option<String>>("backup_path")?
                .map(PathBuf::from),
        },
    };
    Ok(Sending {
        id: row.get("id")?,
        photo_uuid: row.get("photo_uuid")?,
        album: row.get("album")?,
        what,
        file_name: row.get("file_name")?,
        file_md5: row.get("file_md5")?,
        gallery: row.get("gallery")?,
        link: row
            .get::<_, Option<String>>("link")?
            .and_then(|u| safe_url(&u).map(str::to_owned)),
        started: row.get("started")?,
    })
}

fn copy_from_row(row: &Row<'_>) -> rusqlite::Result<PublishedCopy> {
    Ok(PublishedCopy {
        photo_uuid: row.get(0)?,
        album: row.get(1)?,
        image: row.get(2)?,
        url: row
            .get::<_, Option<String>>(3)?
            .and_then(|u| safe_url(&u).map(str::to_owned)),
    })
}

/// The oldest unsettled send that matches `filter`.
fn unsettled_where(
    tx: &Transaction<'_>,
    filter: &str,
    params: impl Params,
) -> rusqlite::Result<Option<Sending>> {
    tx.query_row(
        &format!(
            "SELECT {SEND_COLUMNS} FROM sends
             WHERE state = 'unsettled' AND ({filter}) ORDER BY id LIMIT 1"
        ),
        params,
        sending_from_row,
    )
    .optional()
}

/// A copy in `album`, other than `image`, that holds these bytes by its last
/// send. Only one from after `listed` or settled within the last hour:
/// SmugMug's listing shows older ones, and knows if they are gone. When
/// `exclude_photo` is set (for a replacement), another recorded image of the
/// same photo in the same gallery does not count as a duplicate.
fn lately_there(
    tx: &Transaction<'_>,
    album: &str,
    file_md5: &str,
    listed: i64,
    image: &str,
    exclude_photo: Option<&str>,
) -> rusqlite::Result<Option<PublishedCopy>> {
    tx.query_row(
        &format!(
            "SELECT {COPY_COLUMNS}
             FROM sends s JOIN published_copies c ON c.image = s.image
             WHERE s.state = 'finished' AND s.album = ?1 AND s.file_md5 = ?2
               AND (s.settled > ?3 OR COALESCE(s.settled_at, s.started) > ?4)
               AND s.image <> ?5 AND c.photo_uuid IS NOT ?6
               AND NOT EXISTS (SELECT 1 FROM sends later WHERE later.image = s.image
                   AND later.state = 'finished' AND later.settled > s.settled)
             LIMIT 1"
        ),
        params![
            album,
            file_md5,
            listed,
            unix_now() - LISTING_LAG,
            image,
            exclude_photo
        ],
        copy_from_row,
    )
    .optional()
}

/// Writes a send down; its `id` is given here.
fn insert_send(tx: Transaction<'_>, mut sending: Sending) -> Result<Claim, LedgerError> {
    let (kind, image, backup_path, backup_md5) = match &sending.what {
        SendKind::Upload => ("upload", None, None, None),
        SendKind::Replace {
            image,
            before,
            backup,
        } => (
            "replace",
            Some(image.as_str()),
            backup
                .as_ref()
                .map(|p| p.to_str().ok_or("backup path is not valid UTF-8"))
                .transpose()?,
            Some(before.as_str()),
        ),
    };
    tx.execute(
        "INSERT INTO sends (photo_uuid, kind, album, image, backup_path, backup_md5,
                            file_name, file_md5, gallery, link, started)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            sending.photo_uuid,
            kind,
            sending.album,
            image,
            backup_path,
            backup_md5,
            sending.file_name,
            sending.file_md5,
            sending.gallery,
            sending.link,
            sending.started
        ],
    )?;
    sending.id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(Claim::Go(sending))
}

/// Moves an unsettled send to `state`. Doing it again is harmless and answers
/// `false`; a send already settled another way stays as it is, and is an error.
fn settle(
    tx: &Transaction<'_>,
    id: i64,
    kind: Option<&str>,
    state: &str,
    image: Option<&str>,
) -> Result<bool, LedgerError> {
    let send: Option<(String, String, Option<String>)> = tx
        .query_row(
            "SELECT kind, state, image FROM sends WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((was_kind, was, was_image)) = send else {
        return Err(err(format!("unknown send id {id}")));
    };
    if let Some(kind) = kind.filter(|k| *k != was_kind) {
        return Err(err(format!("send {id} is a {was_kind}, not a {kind}")));
    }
    if was == state && (image.is_none() || image == was_image.as_deref()) {
        return Ok(false);
    }
    if was != "unsettled" {
        return Err(err(format!("send {id} was already {was}")));
    }
    tx.execute(
        "UPDATE sends
         SET state = ?1, image = COALESCE(?2, image),
             settled = (SELECT COALESCE(MAX(settled), 0) + 1 FROM sends),
             settled_at = ?3
         WHERE id = ?4",
        params![state, image, unix_now(), id],
    )?;
    Ok(true)
}

fn settle_alone(
    store: &Store,
    id: i64,
    kind: Option<&str>,
    state: &str,
) -> Result<(), LedgerError> {
    let mut conn = store.lock_conn()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    settle(&tx, id, kind, state, None)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn copies_of(
    store: &Store,
    photo_uuid: &str,
) -> Result<Vec<PublishedCopy>, LedgerError> {
    let conn = store.lock_conn()?;
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {COPY_COLUMNS} FROM published_copies c
         WHERE c.photo_uuid = ?1 ORDER BY c.album, c.image"
    ))?;
    let copies = stmt.query_map([photo_uuid], copy_from_row)?;
    Ok(copies.collect::<Result<_, _>>()?)
}

pub(crate) fn copy_of_image(
    store: &Store,
    image: &str,
) -> Result<Option<PublishedCopy>, LedgerError> {
    let image = uri::canonical_api_image(image)?;
    let conn = store.lock_conn()?;
    Ok(conn
        .query_row(
            &format!("SELECT {COPY_COLUMNS} FROM published_copies c WHERE c.image = ?1"),
            [&image],
            copy_from_row,
        )
        .optional()?)
}

pub(crate) fn published_photos(store: &Store) -> Result<usize, LedgerError> {
    let conn = store.lock_conn()?;
    let count: i64 = conn.query_row(
        "SELECT COUNT(DISTINCT photo_uuid) FROM published_copies",
        [],
        |r| r.get(0),
    )?;
    Ok(count as usize)
}

pub(crate) fn mark(store: &Store) -> Result<i64, LedgerError> {
    let conn = store.lock_conn()?;
    let sql = "SELECT COALESCE(MAX(settled), 0) FROM sends";
    Ok(conn.query_row(sql, [], |r| r.get(0))?)
}

pub(crate) fn begin_upload(store: &Store, req: Upload<'_>) -> Result<Claim, LedgerError> {
    let album_uri = uri::canonical_api_album(&req.album.uri)?;
    let file_md5 = req.file_md5.to_ascii_lowercase();
    let mut conn = store.lock_conn()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    check_owner(&tx, req.owner)?;
    check_gate(&tx, req.gate)?;

    let filter = "photo_uuid = ?1 OR (album = ?2 AND file_md5 = ?3)";
    let pending = unsettled_where(&tx, filter, params![req.photo_uuid, album_uri, file_md5])?;
    if let Some(pending) = pending {
        return Ok(Claim::Unsettled(pending));
    }
    let in_album: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM published_copies WHERE photo_uuid = ?1 AND album = ?2)",
        params![req.photo_uuid, album_uri],
        |r| r.get(0),
    )?;
    if in_album {
        return Ok(Claim::Changed);
    }
    if let Some(copy) = lately_there(&tx, &album_uri, &file_md5, req.listed, "", None)? {
        return Ok(Claim::AlreadyThere(copy));
    }

    ensure_owner(&tx, req.owner)?;
    insert_send(
        tx,
        Sending {
            id: 0,
            photo_uuid: req.photo_uuid.to_owned(),
            album: album_uri,
            what: SendKind::Upload,
            file_name: req.file_name.to_owned(),
            file_md5,
            gallery: Some(req.album.name.clone()),
            link: safe_url(&req.album.url).map(str::to_owned),
            started: unix_now(),
        },
    )
}

pub(crate) fn begin_replacement(store: &Store, req: Replacement<'_>) -> Result<Claim, LedgerError> {
    let image = uri::canonical_api_image(req.image)?;
    let mut conn = store.lock_conn()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    check_owner(&tx, req.owner)?;
    check_gate(&tx, req.gate)?;

    let file_md5 = req.file_md5.to_ascii_lowercase();
    let filter = "photo_uuid = ?1 OR image = ?2 OR (file_md5 = ?3 AND album =
         (SELECT album FROM published_copies WHERE image = ?2))";
    let pending = unsettled_where(&tx, filter, params![req.photo_uuid, image, file_md5])?;
    if let Some(pending) = pending {
        return Ok(Claim::Unsettled(pending));
    }
    let recorded: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT album, url FROM published_copies WHERE image = ?1 AND photo_uuid = ?2",
            [&image, req.photo_uuid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((album, link)) = recorded else {
        return Ok(Claim::Changed);
    };
    if let Some(copy) = lately_there(
        &tx,
        &album,
        &file_md5,
        i64::MAX,
        &image,
        Some(req.photo_uuid),
    )? {
        return Ok(Claim::AlreadyThere(copy));
    }

    ensure_owner(&tx, req.owner)?;
    insert_send(
        tx,
        Sending {
            id: 0,
            photo_uuid: req.photo_uuid.to_owned(),
            album,
            what: SendKind::Replace {
                image,
                before: req.before.to_ascii_lowercase(),
                backup: None,
            },
            file_name: req.file_name.to_owned(),
            file_md5,
            gallery: req.gallery.map(str::to_owned),
            link: link.as_deref().and_then(safe_url).map(str::to_owned),
            started: unix_now(),
        },
    )
}

pub(crate) fn finish_upload(
    store: &Store,
    id: i64,
    image: &RemoteImage,
) -> Result<(), LedgerError> {
    let image_uri = uri::canonical_api_image(&image.uri)?;
    let url = image.url.as_deref().and_then(safe_url);
    let mut conn = store.lock_conn()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !settle(&tx, id, Some("upload"), "finished", Some(&image_uri))? {
        return Ok(());
    }
    let recorded = tx.execute(
        "INSERT INTO published_copies (image, photo_uuid, album, url)
         SELECT ?1, photo_uuid, album, ?2 FROM sends WHERE id = ?3
         ON CONFLICT (image) DO UPDATE SET url = COALESCE(excluded.url, url)
         WHERE photo_uuid = excluded.photo_uuid AND album = excluded.album",
        params![image_uri, url, id],
    )?;
    if recorded == 0 {
        return Err(err(format!(
            "image {image_uri} is already recorded for a different photo or album"
        )));
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn finish_replacement(store: &Store, id: i64) -> Result<(), LedgerError> {
    settle_alone(store, id, Some("replace"), "finished")
}

pub(crate) fn abandon(store: &Store, id: i64) -> Result<(), LedgerError> {
    settle_alone(store, id, None, "abandoned")
}

pub(crate) fn unsettled(store: &Store) -> Result<Vec<Sending>, LedgerError> {
    let conn = store.lock_conn()?;
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {SEND_COLUMNS} FROM sends WHERE state = 'unsettled' ORDER BY id"
    ))?;
    let sends = stmt.query_map([], sending_from_row)?;
    Ok(sends.collect::<Result<_, _>>()?)
}

pub(crate) fn note_exported(
    store: &Store,
    photo_uuid: &str,
    image: &str,
    at: i64,
) -> Result<(), LedgerError> {
    let conn = store.lock_conn()?;
    conn.execute(
        "UPDATE published_copies SET exported = ?3 WHERE image = ?1 AND photo_uuid = ?2",
        params![uri::canonical_api_image(image)?, photo_uuid, at],
    )?;
    Ok(())
}
