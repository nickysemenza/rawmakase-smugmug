use contract::{Privacy, SmugError};
use serde_json::{Map, Value};
use smugmug_api::v2::Image;

pub(crate) fn is_valid_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub(crate) fn is_valid_md5_hex(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_image_tail(tail: &str) -> Option<&str> {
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
    is_valid_key(key).then_some(key)
}

/// Parses `/api/v2/image/<alphanumeric key>[-<digits>]` into `(key, canonical_uri)`.
pub(crate) fn parse_image_uri(uri: &str) -> Option<(&str, String)> {
    let key = parse_image_tail(uri.strip_prefix("/api/v2/image/")?)?;
    Some((key, format!("/api/v2/image/{key}")))
}

/// Parses `/api/v2/album/<alphanumeric key>` into `<key>`.
pub(crate) fn parse_album_uri(uri: &str) -> Option<&str> {
    uri.strip_prefix("/api/v2/album/")
        .filter(|key| is_valid_key(key))
}

/// Parses `/api/v2/node/<alphanumeric id>` into `<id>`.
pub(crate) fn parse_node_uri(uri: &str) -> Option<&str> {
    uri.strip_prefix("/api/v2/node/")
        .filter(|id| is_valid_key(id))
}

pub(crate) fn is_valid_user_albums_uri(uri: &str) -> bool {
    uri.strip_prefix("/api/v2/user/")
        .and_then(|s| s.strip_suffix("!albums"))
        .is_some_and(|nick| !nick.is_empty() && !nick.contains(['/', '?', '#', '!']))
}

pub(crate) fn parse_privacy(raw: Option<&str>) -> Privacy {
    match raw {
        Some("Public") => Privacy::Public,
        Some("Unlisted") => Privacy::Unlisted,
        Some("Private") => Privacy::Private,
        _ => Privacy::Unknown,
    }
}

pub(crate) fn as_object<'a>(val: &'a Value, what: &str) -> Result<&'a Map<String, Value>, String> {
    val.as_object()
        .ok_or_else(|| format!("{what} is not a JSON object"))
}

pub(crate) fn req_str(obj: &Map<String, Value>, key: &str, what: &str) -> Result<String, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("{what} missing string field {key}"))
}

fn opt_str(obj: &Map<String, Value>, key: &str, what: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{what} field {key} is not a string")),
    }
}

fn req_bool(obj: &Map<String, Value>, key: &str, what: &str) -> Result<bool, String> {
    obj.get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("{what} missing boolean field {key}"))
}

fn opt_bool(obj: &Map<String, Value>, key: &str, what: &str) -> Result<Option<bool>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("{what} field {key} is not a boolean")),
    }
}

fn req_u64(obj: &Map<String, Value>, key: &str, what: &str) -> Result<u64, String> {
    obj.get(key)
        .and_then(Value::as_u64)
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
    pub(crate) items: Option<Vec<Value>>,
    pub(crate) pages: ApiPages,
}

impl RawPage {
    pub(crate) fn parse(response: Value, list_key: &str, kind: &str) -> Result<Self, String> {
        let mut obj = match response {
            Value::Object(map) => map,
            _ => return Err(format!("{kind} listing Response is not a JSON object")),
        };
        let what = format!("{kind} listing");
        let uri = req_str(&obj, "Uri", &what)?;
        let locator = req_str(&obj, "Locator", &what)?;
        let items = match obj.remove(list_key) {
            None => None,
            Some(Value::Array(arr)) => Some(arr),
            Some(_) => return Err(format!("{what} field {list_key} is not an array")),
        };
        let pages = match obj.remove("Pages") {
            Some(Value::Object(p)) => ApiPages {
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
    pub(crate) fn parse(val: &Value) -> Result<Self, String> {
        let obj = as_object(val, "Node")?;
        let node_type = req_str(obj, "Type", "Node")?;
        if node_type.is_empty() {
            return Err("Node has empty Type".to_string());
        }
        let uris = match obj.get("Uris") {
            None | Some(Value::Null) => ApiNodeUris::default(),
            Some(Value::Object(u)) => ApiNodeUris {
                album: opt_str(u, "Album", "Node.Uris")?,
                // SmugMug mostly gives `<this node>!parent`, which says nothing.
                parent_node: opt_str(u, "ParentNode", "Node.Uris")?
                    .filter(|parent| !parent.ends_with("!parent")),
            },
            Some(_) => return Err("Node.Uris is not a JSON object".to_string()),
        };
        Ok(Self {
            uri: req_str(obj, "Uri", "Node")?,
            name: req_str(obj, "Name", "Node")?,
            node_type,
            privacy: opt_str(obj, "Privacy", "Node")?,
            node_id: req_str(obj, "NodeID", "Node")?,
            web_uri: opt_str(obj, "WebUri", "Node")?,
            is_root: opt_bool(obj, "IsRoot", "Node")?,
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
    pub(crate) fn parse(val: &Value) -> Result<Self, String> {
        let obj = as_object(val, "AlbumImage")?;
        Ok(Self {
            uri: req_str(obj, "Uri", "AlbumImage")?,
            image_key: req_str(obj, "ImageKey", "AlbumImage")?,
            web_uri: opt_str(obj, "WebUri", "AlbumImage")?,
            file_name: opt_str(obj, "FileName", "AlbumImage")?,
            archived_md5: opt_str(obj, "ArchivedMD5", "AlbumImage")?,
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
    pub(crate) fn parse(val: &Value) -> Result<Self, String> {
        let obj = as_object(val, "Album")?;
        Ok(Self {
            uri: req_str(obj, "Uri", "Album")?,
            album_key: req_str(obj, "AlbumKey", "Album")?,
            name: req_str(obj, "Name", "Album")?,
            web_uri: opt_str(obj, "WebUri", "Album")?.unwrap_or_default(),
            privacy: opt_str(obj, "Privacy", "Album")?,
        })
    }
}

/// Checks that `album_image_uri` is `/api/v2/album/<expected_album_key>/image/<expected_image_key>[-<digits>]`.
pub(crate) fn album_image_uri_matches(
    album_image_uri: &str,
    expected_album_key: &str,
    expected_image_key: &str,
) -> bool {
    album_image_uri
        .strip_prefix("/api/v2/album/")
        .and_then(|rest| rest.split_once("/image/"))
        .is_some_and(|(album_key, tail)| {
            album_key == expected_album_key && parse_image_tail(tail) == Some(expected_image_key)
        })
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
