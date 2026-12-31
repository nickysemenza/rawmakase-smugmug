use contract::{Privacy, SmugError};
use smugmug_api::v2::Image;

pub(crate) fn is_valid_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub(crate) fn is_valid_md5_hex(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parses `/api/v2/image/<alphanumeric key>[-<digits>]` into `(key, canonical_uri)`.
pub(crate) fn parse_image_uri(uri: &str) -> Option<(&str, String)> {
    let tail = uri.strip_prefix("/api/v2/image/")?;
    if tail.contains(['/', '?', '#']) {
        return None;
    }
    let key = match tail.split_once('-') {
        Some((key, serial)) => {
            if serial.is_empty() || !serial.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            key
        }
        None => tail,
    };
    if !is_valid_key(key) {
        return None;
    }
    Some((key, format!("/api/v2/image/{key}")))
}

/// Parses `/api/v2/album/<alphanumeric key>` into `<key>`.
pub(crate) fn parse_album_uri(uri: &str) -> Option<&str> {
    let key = uri.strip_prefix("/api/v2/album/")?;
    is_valid_key(key).then_some(key)
}

/// Parses `/api/v2/node/<alphanumeric id>` into `<id>`.
pub(crate) fn parse_node_uri(uri: &str) -> Option<&str> {
    let id = uri.strip_prefix("/api/v2/node/")?;
    is_valid_key(id).then_some(id)
}

pub(crate) fn is_valid_user_albums_uri(uri: &str) -> bool {
    let Some(nick) = uri
        .strip_prefix("/api/v2/user/")
        .and_then(|s| s.strip_suffix("!albums"))
    else {
        return false;
    };
    !nick.is_empty() && !nick.contains(['/', '?', '#', '!'])
}

pub(crate) fn parse_privacy(raw: Option<&str>) -> Privacy {
    match raw {
        Some("Public") => Privacy::Public,
        Some("Unlisted") => Privacy::Unlisted,
        Some("Private") => Privacy::Private,
        _ => Privacy::Unknown,
    }
}

pub(crate) fn as_object<'a>(
    val: &'a serde_json::Value,
    what: &str,
) -> Result<&'a serde_json::Map<String, serde_json::Value>, String> {
    val.as_object()
        .ok_or_else(|| format!("{what} is not a JSON object"))
}

pub(crate) fn req_str<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
    what: &str,
) -> Result<&'a str, String> {
    obj.get(key)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("{what} missing string field {key}"))
}

fn opt_str<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
    what: &str,
) -> Result<Option<&'a str>, String> {
    match obj.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("{what} field {key} is not a string")),
    }
}

fn req_bool(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    what: &str,
) -> Result<bool, String> {
    obj.get(key)
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(|| format!("{what} missing boolean field {key}"))
}

fn opt_bool(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    what: &str,
) -> Result<Option<bool>, String> {
    match obj.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("{what} field {key} is not a boolean")),
    }
}

fn req_u64(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    what: &str,
) -> Result<u64, String> {
    obj.get(key)
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| format!("{what} missing non-negative integer field {key}"))
}

pub(crate) struct ApiPages {
    pub(crate) total: u64,
    pub(crate) start: u64,
    pub(crate) count: u64,
}

pub(crate) struct RawPage {
    pub(crate) uri: String,
    pub(crate) locator: String,
    pub(crate) items: Option<Vec<serde_json::Value>>,
    pub(crate) pages: ApiPages,
}

impl RawPage {
    pub(crate) fn parse(
        response: serde_json::Value,
        list_key: &str,
        kind: &str,
    ) -> Result<Self, String> {
        let mut obj = match response {
            serde_json::Value::Object(map) => map,
            _ => return Err(format!("{kind} listing Response is not a JSON object")),
        };
        let what = format!("{kind} listing");
        let uri = req_str(&obj, "Uri", &what)?.to_string();
        let locator = req_str(&obj, "Locator", &what)?.to_string();
        let items = match obj.remove(list_key) {
            None => None,
            Some(serde_json::Value::Array(arr)) => Some(arr),
            Some(_) => return Err(format!("{what} field {list_key} is not an array")),
        };
        let pages = match obj.remove("Pages") {
            Some(serde_json::Value::Object(p)) => ApiPages {
                total: req_u64(&p, "Total", "Pages")?,
                start: req_u64(&p, "Start", "Pages")?,
                count: req_u64(&p, "Count", "Pages")?,
            },
            None => return Err(format!("{what} missing Pages")),
            Some(_) => return Err(format!("{what} field Pages is not an object")),
        };
        Ok(Self {
            uri,
            locator,
            items,
            pages,
        })
    }
}

#[derive(Default)]
pub(crate) struct ApiNodeUris {
    pub(crate) album: Option<String>,
    pub(crate) parent_node: Option<String>,
}

pub(crate) struct ApiNode {
    pub(crate) uri: String,
    pub(crate) name: String,
    pub(crate) node_type: String,
    pub(crate) privacy: Option<String>,
    pub(crate) node_id: String,
    pub(crate) web_uri: Option<String>,
    pub(crate) is_root: Option<bool>,
    pub(crate) uris: ApiNodeUris,
}

impl ApiNode {
    pub(crate) fn parse(val: &serde_json::Value) -> Result<Self, String> {
        let obj = as_object(val, "Node")?;
        let uri = req_str(obj, "Uri", "Node")?.to_string();
        let name = req_str(obj, "Name", "Node")?.to_string();
        let node_type = req_str(obj, "Type", "Node")?.to_string();
        if node_type.is_empty() {
            return Err("Node has empty Type".to_string());
        }
        let node_id = req_str(obj, "NodeID", "Node")?.to_string();
        let privacy = opt_str(obj, "Privacy", "Node")?.map(ToOwned::to_owned);
        let web_uri = opt_str(obj, "WebUri", "Node")?.map(ToOwned::to_owned);
        let is_root = opt_bool(obj, "IsRoot", "Node")?;
        let uris = match obj.get("Uris") {
            None | Some(serde_json::Value::Null) => ApiNodeUris::default(),
            Some(serde_json::Value::Object(u)) => ApiNodeUris {
                album: opt_str(u, "Album", "Node.Uris")?.map(ToOwned::to_owned),
                // SmugMug mostly gives `<this node>!parent`, which says nothing.
                parent_node: opt_str(u, "ParentNode", "Node.Uris")?
                    .filter(|parent| !parent.ends_with("!parent"))
                    .map(ToOwned::to_owned),
            },
            Some(_) => return Err("Node.Uris is not a JSON object".to_string()),
        };
        Ok(Self {
            uri,
            name,
            node_type,
            privacy,
            node_id,
            web_uri,
            is_root,
            uris,
        })
    }
}

pub(crate) struct ApiAlbumImage {
    pub(crate) uri: String,
    pub(crate) image_key: String,
    pub(crate) web_uri: Option<String>,
    pub(crate) file_name: Option<String>,
    pub(crate) archived_md5: Option<String>,
    pub(crate) is_processing: bool,
    pub(crate) is_video: bool,
}

impl ApiAlbumImage {
    pub(crate) fn parse(val: &serde_json::Value) -> Result<Self, String> {
        let obj = as_object(val, "AlbumImage")?;
        Ok(Self {
            uri: req_str(obj, "Uri", "AlbumImage")?.to_string(),
            image_key: req_str(obj, "ImageKey", "AlbumImage")?.to_string(),
            web_uri: opt_str(obj, "WebUri", "AlbumImage")?.map(ToOwned::to_owned),
            file_name: opt_str(obj, "FileName", "AlbumImage")?.map(ToOwned::to_owned),
            archived_md5: opt_str(obj, "ArchivedMD5", "AlbumImage")?.map(ToOwned::to_owned),
            is_processing: req_bool(obj, "Processing", "AlbumImage")?,
            is_video: req_bool(obj, "IsVideo", "AlbumImage")?,
        })
    }
}

pub(crate) struct ApiAlbumSummary {
    pub(crate) uri: String,
    pub(crate) album_key: String,
    pub(crate) name: String,
    pub(crate) web_uri: String,
    pub(crate) privacy: Option<String>,
}

impl ApiAlbumSummary {
    pub(crate) fn parse(val: &serde_json::Value) -> Result<Self, String> {
        let obj = as_object(val, "Album")?;
        Ok(Self {
            uri: req_str(obj, "Uri", "Album")?.to_string(),
            album_key: req_str(obj, "AlbumKey", "Album")?.to_string(),
            name: req_str(obj, "Name", "Album")?.to_string(),
            web_uri: opt_str(obj, "WebUri", "Album")?
                .unwrap_or_default()
                .to_string(),
            privacy: opt_str(obj, "Privacy", "Album")?.map(ToOwned::to_owned),
        })
    }
}

/// Checks that `album_image_uri` is `/api/v2/album/<expected_album_key>/image/<expected_image_key>[-<digits>]`.
pub(crate) fn album_image_uri_matches(
    album_image_uri: &str,
    expected_album_key: &str,
    expected_image_key: &str,
) -> bool {
    let Some(rest) = album_image_uri.strip_prefix("/api/v2/album/") else {
        return false;
    };
    let Some((album_key, image_tail)) = rest.split_once("/image/") else {
        return false;
    };
    if album_key != expected_album_key || image_tail.contains(['/', '?', '#']) {
        return false;
    }
    let image_key = match image_tail.split_once('-') {
        Some((key, serial)) => {
            if serial.is_empty() || !serial.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            key
        }
        None => image_tail,
    };
    image_key == expected_image_key
}

pub(crate) fn verify_image_identity(
    img: &Image,
    expected_key: &str,
    expected_canonical: &str,
) -> Result<(), SmugError> {
    let Some((uri_key, uri_canonical)) = parse_image_uri(&img.uri) else {
        return Err(SmugError::Uncertain(format!(
            "SmugMug returned malformed image URI: {}",
            img.uri
        )));
    };
    if uri_key != expected_key
        || uri_canonical != expected_canonical
        || img.image_key != expected_key
    {
        return Err(SmugError::Uncertain(format!(
            "SmugMug answered for {} ({}) instead of {}",
            img.uri, img.image_key, expected_canonical
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_node_uris() {
        assert_eq!(parse_node_uri("/api/v2/node/Root1"), Some("Root1"));
        assert_eq!(parse_node_uri("/api/v2/node/abc123XYZ"), Some("abc123XYZ"));
        for bad in [
            "",
            "/api/v2/node/",
            "/api/v2/album/Alb1",
            "/api/v2/node/a/b",
            "/api/v2/node/a?x=1",
            "/api/v2/node/a-1",
            "/api/v2/node/a!children",
            "https://api.smugmug.com/api/v2/node/Root1",
        ] {
            assert_eq!(parse_node_uri(bad), None, "{bad}");
        }
    }
}
