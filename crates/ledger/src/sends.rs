//! Uploads, replacements, settling, abandoning, and recorded published copies.

use std::path::PathBuf;

use contract::{
    Album, Claim, LedgerError, PublishedCopy, RemoteImage, SendKind, Sending, safe_url,
};
use rusqlite::{OptionalExtension, Params, Row, Transaction, params};

use crate::checks::{ClaimCheck, check_gate, check_owner, ensure_owner};
use crate::{LISTING_LAG, Store, err, unix_now, uri};

const SEND_COLUMNS: &str = "id, photo_uuid, kind, album, image, backup_path, backup_md5, \
     file_name, file_md5, gallery, link, started";
const COPY_COLUMNS: &str = "c.photo_uuid, c.album, c.image, c.url";

pub(crate) struct SentFile<'a> {
    pub(crate) name: &'a str,
    pub(crate) md5: &'a str,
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

fn insert_send(tx: &Transaction<'_>, mut sending: Sending) -> Result<Claim, LedgerError> {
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

pub(crate) fn settle_alone(
    store: &Store,
    id: i64,
    kind: Option<&str>,
    state: &str,
) -> Result<(), LedgerError> {
    store.immediate(|tx| {
        settle(tx, id, kind, state, None)?;
        Ok(())
    })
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
    Ok(stmt
        .query_map([photo_uuid], copy_from_row)?
        .collect::<Result<_, _>>()?)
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
    Ok(
        conn.query_row("SELECT COALESCE(MAX(settled), 0) FROM sends", [], |r| {
            r.get(0)
        })?,
    )
}

pub(crate) fn begin_upload(
    store: &Store,
    photo_uuid: &str,
    album: &Album,
    file: SentFile<'_>,
    listed: i64,
    check: ClaimCheck<'_>,
) -> Result<Claim, LedgerError> {
    let album_uri = uri::canonical_api_album(&album.uri)?;
    let file_md5 = file.md5.to_ascii_lowercase();
    store.immediate(|tx| {
        check_owner(tx, check.owner)?;
        check_gate(tx, check.gate)?;

        let filter = "photo_uuid = ?1 OR (album = ?2 AND file_md5 = ?3)";
        if let Some(pending) =
            unsettled_where(tx, filter, params![photo_uuid, album_uri, file_md5])?
        {
            return Ok(Claim::Unsettled(pending));
        }
        let in_album: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM published_copies WHERE photo_uuid = ?1 AND album = ?2)",
            params![photo_uuid, album_uri],
            |r| r.get(0),
        )?;
        if in_album {
            return Ok(Claim::Changed);
        }
        if let Some(copy) = lately_there(tx, &album_uri, &file_md5, listed, "", None)? {
            return Ok(Claim::AlreadyThere(copy));
        }

        ensure_owner(tx, check.owner)?;
        insert_send(
            tx,
            Sending {
                id: 0,
                photo_uuid: photo_uuid.to_owned(),
                album: album_uri,
                what: SendKind::Upload,
                file_name: file.name.to_owned(),
                file_md5,
                gallery: Some(album.name.clone()),
                link: safe_url(&album.url).map(str::to_owned),
                started: unix_now(),
            },
        )
    })
}

pub(crate) fn begin_replacement(
    store: &Store,
    photo_uuid: &str,
    image: &str,
    gallery: Option<&str>,
    before: &str,
    file: SentFile<'_>,
    check: ClaimCheck<'_>,
) -> Result<Claim, LedgerError> {
    let image = uri::canonical_api_image(image)?;
    let file_md5 = file.md5.to_ascii_lowercase();
    store.immediate(|tx| {
        check_owner(tx, check.owner)?;
        check_gate(tx, check.gate)?;

        let filter = "photo_uuid = ?1 OR image = ?2 OR (file_md5 = ?3 AND album =
             (SELECT album FROM published_copies WHERE image = ?2))";
        if let Some(pending) = unsettled_where(tx, filter, params![photo_uuid, image, file_md5])? {
            return Ok(Claim::Unsettled(pending));
        }
        let recorded: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT album, url FROM published_copies WHERE image = ?1 AND photo_uuid = ?2",
                [&image, photo_uuid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((album, link)) = recorded else {
            return Ok(Claim::Changed);
        };
        if let Some(copy) = lately_there(tx, &album, &file_md5, i64::MAX, &image, Some(photo_uuid))?
        {
            return Ok(Claim::AlreadyThere(copy));
        }

        ensure_owner(tx, check.owner)?;
        insert_send(
            tx,
            Sending {
                id: 0,
                photo_uuid: photo_uuid.to_owned(),
                album,
                what: SendKind::Replace {
                    image,
                    before: before.to_ascii_lowercase(),
                    backup: None,
                },
                file_name: file.name.to_owned(),
                file_md5,
                gallery: gallery.map(str::to_owned),
                link: link.as_deref().and_then(safe_url).map(str::to_owned),
                started: unix_now(),
            },
        )
    })
}

pub(crate) fn finish_upload(
    store: &Store,
    id: i64,
    image: &RemoteImage,
) -> Result<(), LedgerError> {
    let image_uri = uri::canonical_api_image(&image.uri)?;
    let url = image.url.as_deref().and_then(safe_url);
    store.immediate(|tx| {
        if !settle(tx, id, Some("upload"), "finished", Some(&image_uri))? {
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
        Ok(())
    })
}

pub(crate) fn unsettled(store: &Store) -> Result<Vec<Sending>, LedgerError> {
    let conn = store.lock_conn()?;
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {SEND_COLUMNS} FROM sends WHERE state = 'unsettled' ORDER BY id"
    ))?;
    Ok(stmt
        .query_map([], sending_from_row)?
        .collect::<Result<_, _>>()?)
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
