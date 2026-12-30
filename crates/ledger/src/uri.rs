use contract::LedgerError;

use crate::err;

pub(crate) enum LrImageId {
    SmugMug(String),
    MalformedSmugMug,
    OtherService,
}

fn is_valid_key(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn strip_image_key(rest: &str) -> Option<&str> {
    if let Some((key, serial)) = rest.split_once('-') {
        if is_valid_key(key) && !serial.is_empty() && serial.bytes().all(|b| b.is_ascii_digit()) {
            Some(key)
        } else {
            None
        }
    } else if is_valid_key(rest) {
        Some(rest)
    } else {
        None
    }
}

/// Canonicalizes a SmugMug API image URI (`/api/v2/image/<key>` or
/// `/api/v2/image/<key>-<digits>`), dropping any `-<digits>` serial.
pub(crate) fn canonical_api_image(raw: &str) -> Result<String, LedgerError> {
    let rest = raw
        .strip_prefix("/api/v2/image/")
        .ok_or_else(|| err(format!("malformed SmugMug image URI: {raw:?}")))?;
    let key = strip_image_key(rest)
        .ok_or_else(|| err(format!("malformed SmugMug image URI: {raw:?}")))?;
    Ok(format!("/api/v2/image/{key}"))
}

/// Canonicalizes a SmugMug API album URI (`/api/v2/album/<key>`).
pub(crate) fn canonical_api_album(raw: &str) -> Result<String, LedgerError> {
    let key = raw
        .strip_prefix("/api/v2/album/")
        .filter(|k| is_valid_key(k))
        .ok_or_else(|| err(format!("malformed SmugMug album URI: {raw:?}")))?;
    Ok(format!("/api/v2/album/{key}"))
}

/// Classifies a non-empty Lightroom `AgRemotePhoto.remoteId`.
pub(crate) fn classify_lightroom_image(raw: &str) -> LrImageId {
    let Some(rest) = raw
        .strip_prefix("/api/v2/image/")
        .or_else(|| raw.strip_prefix("/image/"))
    else {
        return LrImageId::OtherService;
    };
    match strip_image_key(rest) {
        Some(key) => LrImageId::SmugMug(format!("/api/v2/image/{key}")),
        None => LrImageId::MalformedSmugMug,
    }
}

/// Canonicalizes a Lightroom `AgLibraryPublishedCollection.remoteCollectionId`.
pub(crate) fn canonical_lightroom_album(raw: &str) -> Option<String> {
    let key = raw
        .strip_prefix("/api/v2/album/")
        .or_else(|| raw.strip_prefix("/album/"))?;
    if is_valid_key(key) {
        Some(format!("/api/v2/album/{key}"))
    } else {
        None
    }
}
