use crate::client::Client;
use crate::parse::{
    ApiAlbumImage, ApiAlbumSummary, ApiNode, RawPage, album_image_uri_matches, as_object,
    is_valid_key, is_valid_md5_hex, is_valid_user_albums_uri, parse_album_uri, parse_node_uri,
    parse_privacy, req_str,
};
use contract::{Album, Child, ChildKind, FoundImage, RemoteImage, SmugError};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

/// Page size requested when walking complete listings with `start` and `count`.
const LIST_PAGE_SIZE: u64 = 200;

impl Client {
    async fn authuser_uri(&self, key: &str, stop: &AtomicBool) -> Result<String, SmugError> {
        let auth = self
            .read_json_safe(stop, "/api/v2!authuser", &[("_verbosity", "1")])
            .await?;
        let auth_obj = as_object(&auth, "authuser response").map_err(SmugError::Unreachable)?;
        let user_val = auth_obj
            .get("User")
            .ok_or_else(|| SmugError::Unreachable("authuser response missing User".to_string()))?;
        let user_obj = as_object(user_val, "User").map_err(SmugError::Unreachable)?;
        let uris_val = user_obj
            .get("Uris")
            .ok_or_else(|| SmugError::Unreachable("authuser User missing Uris".to_string()))?;
        let uris_obj = as_object(uris_val, "User.Uris").map_err(SmugError::Unreachable)?;
        req_str(uris_obj, key, "User.Uris")
            .map(ToOwned::to_owned)
            .map_err(SmugError::Unreachable)
    }

    /// Walks every page of a listing using explicit `start` and `count` queries,
    /// failing with an `Uncertain`-free error unless every page, offset, count,
    /// total and row checks out.
    async fn fetch_complete_listing<T, F>(
        &self,
        uri: &str,
        list_key: &str,
        kind: &str,
        stop: &AtomicBool,
        mut parse_row: F,
    ) -> Result<Vec<T>, SmugError>
    where
        F: FnMut(serde_json::Value, &mut HashSet<String>) -> Result<Option<T>, SmugError>,
    {
        let count_str = LIST_PAGE_SIZE.to_string();
        let mut expected_start: u64 = 1;
        let mut expected_total: Option<u64> = None;
        let mut seen_rows: u64 = 0;
        let mut seen_keys = HashSet::new();
        let mut out = Vec::new();

        loop {
            if stop.load(Ordering::Relaxed) {
                return Err(SmugError::Cancelled);
            }
            let start_str = expected_start.to_string();
            let params = [
                ("start", start_str.as_str()),
                ("count", count_str.as_str()),
                ("_verbosity", "1"),
            ];
            let payload = self.read_json_safe(stop, uri, &params).await?;
            let RawPage {
                uri: resp_uri,
                locator,
                items,
                pages,
            } = RawPage::parse(payload, list_key, kind).map_err(SmugError::Unreachable)?;

            let resp_path = resp_uri
                .split_once('?')
                .map_or(resp_uri.as_str(), |(path, _)| path);
            if resp_path != uri {
                return Err(SmugError::Unreachable(format!(
                    "{kind} listing answered for {resp_uri} instead of {uri}"
                )));
            }
            if locator != list_key {
                return Err(SmugError::Unreachable(format!(
                    "{kind} listing had Locator {locator} instead of {list_key}"
                )));
            }

            if let Some(prev_total) = expected_total {
                if pages.total != prev_total {
                    return Err(SmugError::Unreachable(format!(
                        "{kind} listing total changed from {prev_total} to {}",
                        pages.total
                    )));
                }
            } else {
                expected_total = Some(pages.total);
            }

            if pages.start != expected_start {
                return Err(SmugError::Unreachable(format!(
                    "{kind} listing page started at {} instead of {expected_start}",
                    pages.start
                )));
            }

            if pages.total == 0 {
                if items.as_ref().is_some_and(|rows| !rows.is_empty()) {
                    return Err(SmugError::Unreachable(format!(
                        "{kind} listing returned rows despite Pages.Total == 0"
                    )));
                }
                if pages.count != 0 {
                    return Err(SmugError::Unreachable(format!(
                        "{kind} listing reported non-zero Pages.Count with Pages.Total == 0"
                    )));
                }
                return Ok(Vec::new());
            }

            let Some(rows) = items else {
                return Err(SmugError::Unreachable(format!(
                    "{kind} listing page at start={expected_start} came back empty early (got {seen_rows} of {})",
                    pages.total
                )));
            };
            if rows.is_empty() || pages.count == 0 {
                return Err(SmugError::Unreachable(format!(
                    "{kind} listing page at start={expected_start} came back empty early (got {seen_rows} of {})",
                    pages.total
                )));
            }
            if rows.len() as u64 != pages.count {
                return Err(SmugError::Unreachable(format!(
                    "{kind} listing page at start={expected_start} had {} rows but Pages.Count was {}",
                    rows.len(),
                    pages.count
                )));
            }

            let new_seen = seen_rows.checked_add(pages.count).ok_or_else(|| {
                SmugError::Unreachable(format!("{kind} listing count overflowed"))
            })?;
            if new_seen > pages.total {
                return Err(SmugError::Unreachable(format!(
                    "{kind} listing returned {new_seen} rows, more than Pages.Total ({})",
                    pages.total
                )));
            }

            for raw in rows {
                if let Some(item) = parse_row(raw, &mut seen_keys)? {
                    out.push(item);
                }
            }

            seen_rows = new_seen;
            if seen_rows == pages.total {
                return Ok(out);
            }

            expected_start = expected_start.checked_add(pages.count).ok_or_else(|| {
                SmugError::Unreachable(format!("{kind} listing start offset overflowed"))
            })?;
        }
    }

    pub(crate) async fn fetch_children(
        &self,
        node: &str,
        stop: &AtomicBool,
    ) -> Result<Vec<Child>, SmugError> {
        let uri = format!("{node}!children");
        self.fetch_complete_listing(&uri, "Node", "folder children", stop, |raw, seen_keys| {
            let child = ApiNode::parse(&raw).map_err(SmugError::Unreachable)?;
            let Some(uri_id) = parse_node_uri(&child.uri) else {
                return Err(SmugError::Unreachable(format!(
                    "child node has invalid URI: {}",
                    child.uri
                )));
            };
            if !is_valid_key(&child.node_id) || uri_id != child.node_id {
                return Err(SmugError::Unreachable(format!(
                    "child node {} has NodeID {} that does not fit its URI",
                    child.uri, child.node_id
                )));
            }
            if let Some(ref actual_parent) = child.uris.parent_node
                && actual_parent != node
            {
                return Err(SmugError::Unreachable(format!(
                    "child node {} belongs to {actual_parent} instead of {node}",
                    child.uri
                )));
            }
            if !seen_keys.insert(child.node_id.clone()) {
                return Err(SmugError::Unreachable(format!(
                    "child node {} appeared twice in {node}",
                    child.node_id
                )));
            }

            let what = match child.node_type.as_str() {
                "Folder" => ChildKind::Folder,
                "Album" => {
                    let Some(album_uri) = child.uris.album.as_deref() else {
                        return Err(SmugError::Unreachable(format!(
                            "gallery node {} is missing Uris.Album",
                            child.uri
                        )));
                    };
                    if parse_album_uri(album_uri).is_none() {
                        return Err(SmugError::Unreachable(format!(
                            "gallery node {} has invalid album URI: {album_uri}",
                            child.uri
                        )));
                    }
                    ChildKind::Gallery {
                        album: Album {
                            uri: album_uri.to_string(),
                            name: child.name.clone(),
                            url: child.web_uri.unwrap_or_default(),
                        },
                        privacy: parse_privacy(child.privacy.as_deref()),
                    }
                }
                _ => ChildKind::Other,
            };

            Ok(Some(Child {
                node: child.uri,
                name: child.name,
                what,
            }))
        })
        .await
    }

    /// Lists non-video photos in `album` across every page, verifying the listing
    /// is complete and optionally filtering by `md5_filter`.
    pub(crate) fn list_album_images(
        &self,
        album: &str,
        md5_filter: Option<&str>,
        stop: &AtomicBool,
    ) -> Result<Vec<FoundImage>, SmugError> {
        if stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled);
        }
        let Some(expected_album_key) = parse_album_uri(album) else {
            return Err(SmugError::Refused(format!("invalid album URI: {album}")));
        };
        if let Some(md5) = md5_filter
            && !is_valid_md5_hex(md5)
        {
            return Err(SmugError::Refused(format!(
                "invalid 32-hex MD5 for find: {md5}"
            )));
        }

        let uri = format!("{album}!images");
        self.runtime.block_on(self.fetch_complete_listing(
            &uri,
            "AlbumImage",
            "album images",
            stop,
            |raw, seen_keys| {
                let img = ApiAlbumImage::parse(&raw).map_err(SmugError::Unreachable)?;
                if !is_valid_key(&img.image_key)
                    || !album_image_uri_matches(&img.uri, expected_album_key, &img.image_key)
                {
                    return Err(SmugError::Unreachable(format!(
                        "album image {} ({}) does not match album {album}",
                        img.uri, img.image_key
                    )));
                }
                if !seen_keys.insert(img.image_key.clone()) {
                    return Err(SmugError::Unreachable(format!(
                        "image {} appeared twice in {album}",
                        img.image_key
                    )));
                }
                // Videos count toward `Pages.Total` above, then stay out of the answer.
                if img.is_video {
                    return Ok(None);
                }
                let md5 = img
                    .archived_md5
                    .as_deref()
                    .filter(|m| is_valid_md5_hex(m))
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                if let Some(want) = md5_filter
                    && !md5.eq_ignore_ascii_case(want)
                {
                    return Ok(None);
                }
                Ok(Some(FoundImage {
                    image: RemoteImage {
                        uri: format!("/api/v2/image/{}", img.image_key),
                        url: img.web_uri,
                    },
                    md5,
                    processing: img.is_processing,
                    name: img.file_name.unwrap_or_default(),
                }))
            },
        ))
    }

    pub(crate) fn fetch_albums(&self, stop: &AtomicBool) -> Result<Vec<Album>, SmugError> {
        if stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled);
        }
        self.runtime.block_on(async {
            let albums_uri = self.authuser_uri("UserAlbums", stop).await?;
            if !is_valid_user_albums_uri(&albums_uri) {
                return Err(SmugError::Unreachable(format!(
                    "authuser returned invalid UserAlbums URI: {albums_uri}"
                )));
            }
            self.fetch_complete_listing(&albums_uri, "Album", "albums", stop, |raw, seen_keys| {
                let album = ApiAlbumSummary::parse(&raw).map_err(SmugError::Unreachable)?;
                let Some(uri_key) = parse_album_uri(&album.uri) else {
                    return Err(SmugError::Unreachable(format!(
                        "album has invalid URI: {}",
                        album.uri
                    )));
                };
                if !is_valid_key(&album.album_key) || uri_key != album.album_key {
                    return Err(SmugError::Unreachable(format!(
                        "album {} has AlbumKey {} that does not fit its URI",
                        album.uri, album.album_key
                    )));
                }
                if !seen_keys.insert(album.album_key) {
                    return Err(SmugError::Unreachable(format!(
                        "album {} appeared twice",
                        album.uri
                    )));
                }
                Ok(Some(Album {
                    uri: album.uri,
                    name: album.name,
                    url: album.web_uri,
                }))
            })
            .await
        })
    }

    pub(crate) fn fetch_top_folder(&self, stop: &AtomicBool) -> Result<String, SmugError> {
        if stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled);
        }
        self.runtime.block_on(async {
            let node_uri = self.authuser_uri("Node", stop).await?;
            let Some(expected_id) = parse_node_uri(&node_uri) else {
                return Err(SmugError::Unreachable(format!(
                    "authuser returned invalid root node URI: {node_uri}"
                )));
            };

            let node_payload = self
                .read_json_safe(stop, &node_uri, &[("_verbosity", "1")])
                .await?;
            let node_obj =
                as_object(&node_payload, "root node response").map_err(SmugError::Unreachable)?;
            let node_val = node_obj.get("Node").ok_or_else(|| {
                SmugError::Unreachable("root node response missing Node".to_string())
            })?;
            let node = ApiNode::parse(node_val).map_err(SmugError::Unreachable)?;
            if node.uri != node_uri || node.node_id != expected_id {
                return Err(SmugError::Unreachable(format!(
                    "root node {} ({}) did not match {node_uri}",
                    node.uri, node.node_id
                )));
            }
            if node.node_type != "Folder" || node.is_root != Some(true) {
                return Err(SmugError::Unreachable(format!(
                    "node {node_uri} is not the root folder (Type={}, IsRoot={:?})",
                    node.node_type, node.is_root
                )));
            }
            Ok(node_uri)
        })
    }
}
