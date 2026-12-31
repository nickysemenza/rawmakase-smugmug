use crate::client::Client;
use crate::parse::{
    ApiAlbumImage, ApiAlbumSummary, ApiNode, RawPage, album_image_uri_matches, as_object,
    is_valid_key, is_valid_md5_hex, is_valid_user_albums_uri, parse_album_uri, parse_node_uri,
    parse_privacy, req_str,
};
use contract::{Album, Child, ChildKind, FoundImage, RemoteImage, SmugError};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

const LIST_PAGE_SIZE: u64 = 200;

struct PageCursor<'a> {
    uri: &'a str,
    list_key: &'a str,
    kind: &'a str,
    expected_start: u64,
    expected_total: Option<u64>,
    seen_rows: u64,
}

impl<'a> PageCursor<'a> {
    fn err(&self, detail: impl std::fmt::Display) -> SmugError {
        SmugError::Unreachable(format!("{} listing {detail}", self.kind))
    }

    fn check_header(&mut self, page: &RawPage) -> Result<(), SmugError> {
        let resp_path = page
            .uri
            .split_once('?')
            .map_or(page.uri.as_str(), |(p, _)| p);
        if resp_path != self.uri {
            return Err(self.err(format!("answered for {} instead of {}", page.uri, self.uri)));
        }
        if page.locator != self.list_key {
            return Err(self.err(format!(
                "had Locator {} instead of {}",
                page.locator, self.list_key
            )));
        }
        if let Some(prev) = self.expected_total {
            if page.pages.total != prev {
                return Err(self.err(format!("total changed from {prev} to {}", page.pages.total)));
            }
        } else {
            self.expected_total = Some(page.pages.total);
        }
        if page.pages.start != self.expected_start {
            return Err(self.err(format!(
                "page started at {} instead of {}",
                page.pages.start, self.expected_start
            )));
        }
        Ok(())
    }

    /// Validates one page and returns its rows and reported count, or `None` for
    /// a confirmed empty listing (`Pages.Total == 0`).
    fn take_rows(&mut self, page: RawPage) -> Result<Option<(Vec<Value>, u64)>, SmugError> {
        self.check_header(&page)?;
        let pages = page.pages;
        if pages.total == 0 {
            if page.items.as_ref().is_some_and(|rows| !rows.is_empty()) {
                return Err(self.err("returned rows despite Pages.Total == 0"));
            }
            if pages.count != 0 {
                return Err(self.err("reported non-zero Pages.Count with Pages.Total == 0"));
            }
            return Ok(None);
        }

        let rows = match page.items {
            Some(rows) if !rows.is_empty() && pages.count != 0 => rows,
            _ => {
                return Err(self.err(format!(
                    "page at start={} came back empty early (got {} of {})",
                    self.expected_start, self.seen_rows, pages.total
                )));
            }
        };
        if rows.len() as u64 != pages.count {
            return Err(self.err(format!(
                "page at start={} had {} rows but Pages.Count was {}",
                self.expected_start,
                rows.len(),
                pages.count
            )));
        }
        let new_seen = self
            .seen_rows
            .checked_add(pages.count)
            .ok_or_else(|| self.err("count overflowed"))?;
        if new_seen > pages.total {
            return Err(self.err(format!(
                "returned {new_seen} rows, more than Pages.Total ({})",
                pages.total
            )));
        }
        Ok(Some((rows, pages.count)))
    }

    /// Advances past `count` processed rows. Returns `true` when all rows are seen.
    fn advance(&mut self, count: u64) -> Result<bool, SmugError> {
        self.seen_rows += count;
        if self.seen_rows == self.expected_total.unwrap_or(0) {
            return Ok(true);
        }
        self.expected_start = self
            .expected_start
            .checked_add(count)
            .ok_or_else(|| self.err("start offset overflowed"))?;
        Ok(false)
    }
}

fn parse_child_row(
    node: &str,
    raw: Value,
    seen_keys: &mut HashSet<String>,
) -> Result<Option<Child>, String> {
    let child = ApiNode::parse(&raw)?;
    let Some(uri_id) = parse_node_uri(&child.uri) else {
        return Err(format!("child node has invalid URI: {}", child.uri));
    };
    if uri_id != child.node_id {
        return Err(format!(
            "child node {} has NodeID {} that does not fit its URI",
            child.uri, child.node_id
        ));
    }
    if let Some(ref actual_parent) = child.uris.parent_node
        && actual_parent != node
    {
        return Err(format!(
            "child node {} belongs to {actual_parent} instead of {node}",
            child.uri
        ));
    }
    if !seen_keys.insert(child.node_id.clone()) {
        return Err(format!(
            "child node {} appeared twice in {node}",
            child.node_id
        ));
    }

    let what = match child.node_type.as_str() {
        "Folder" => ChildKind::Folder,
        "Album" => {
            let album_uri = child
                .uris
                .album
                .as_deref()
                .ok_or_else(|| format!("gallery node {} is missing Uris.Album", child.uri))?;
            if parse_album_uri(album_uri).is_none() {
                return Err(format!(
                    "gallery node {} has invalid album URI: {album_uri}",
                    child.uri
                ));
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
}

fn parse_album_image_row(
    album: &str,
    expected_album_key: &str,
    md5_filter: Option<&str>,
    raw: Value,
    seen_keys: &mut HashSet<String>,
) -> Result<Option<FoundImage>, String> {
    let img = ApiAlbumImage::parse(&raw)?;
    if !is_valid_key(&img.image_key)
        || !album_image_uri_matches(&img.uri, expected_album_key, &img.image_key)
    {
        return Err(format!(
            "album image {} ({}) does not match album {album}",
            img.uri, img.image_key
        ));
    }
    if !seen_keys.insert(img.image_key.clone()) {
        return Err(format!("image {} appeared twice in {album}", img.image_key));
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
}

fn parse_album_row(raw: Value, seen_keys: &mut HashSet<String>) -> Result<Option<Album>, String> {
    let album = ApiAlbumSummary::parse(&raw)?;
    let Some(uri_key) = parse_album_uri(&album.uri) else {
        return Err(format!("album has invalid URI: {}", album.uri));
    };
    if uri_key != album.album_key {
        return Err(format!(
            "album {} has AlbumKey {} that does not fit its URI",
            album.uri, album.album_key
        ));
    }
    if !seen_keys.insert(album.album_key) {
        return Err(format!("album {} appeared twice", album.uri));
    }
    Ok(Some(Album {
        uri: album.uri,
        name: album.name,
        url: album.web_uri,
    }))
}

impl Client {
    async fn authuser_uri(&self, key: &str, stop: &AtomicBool) -> Result<String, SmugError> {
        let auth = self
            .read_json_safe(stop, "/api/v2!authuser", &[("_verbosity", "1")])
            .await?;
        as_object(&auth, "authuser response")
            .and_then(|o| {
                o.get("User")
                    .ok_or_else(|| "authuser response missing User".into())
            })
            .and_then(|v| as_object(v, "User"))
            .and_then(|o| {
                o.get("Uris")
                    .ok_or_else(|| "authuser User missing Uris".into())
            })
            .and_then(|v| as_object(v, "User.Uris"))
            .and_then(|o| req_str(o, key, "User.Uris"))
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
        F: FnMut(Value, &mut HashSet<String>) -> Result<Option<T>, String>,
    {
        let count_str = LIST_PAGE_SIZE.to_string();
        let mut cursor = PageCursor {
            uri,
            list_key,
            kind,
            expected_start: 1,
            expected_total: None,
            seen_rows: 0,
        };
        let mut seen_keys = HashSet::new();
        let mut out = Vec::new();

        loop {
            if stop.load(Ordering::Relaxed) {
                return Err(SmugError::Cancelled);
            }
            let start_str = cursor.expected_start.to_string();
            let params = [
                ("start", start_str.as_str()),
                ("count", count_str.as_str()),
                ("_verbosity", "1"),
            ];
            let payload = self.read_json_safe(stop, uri, &params).await?;
            let page = RawPage::parse(payload, list_key, kind).map_err(SmugError::Unreachable)?;
            let Some((rows, count)) = cursor.take_rows(page)? else {
                return Ok(Vec::new());
            };
            for raw in rows {
                if let Some(item) =
                    parse_row(raw, &mut seen_keys).map_err(SmugError::Unreachable)?
                {
                    out.push(item);
                }
            }
            if cursor.advance(count)? {
                return Ok(out);
            }
        }
    }

    pub(crate) async fn fetch_children(
        &self,
        node: &str,
        stop: &AtomicBool,
    ) -> Result<Vec<Child>, SmugError> {
        let uri = format!("{node}!children");
        self.fetch_complete_listing(&uri, "Node", "folder children", stop, |raw, seen| {
            parse_child_row(node, raw, seen)
        })
        .await
    }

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
            |raw, seen| parse_album_image_row(album, expected_album_key, md5_filter, raw, seen),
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
            self.fetch_complete_listing(&albums_uri, "Album", "albums", stop, parse_album_row)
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

            let payload = self
                .read_json_safe(stop, &node_uri, &[("_verbosity", "1")])
                .await?;
            let node = as_object(&payload, "root node response")
                .and_then(|o| {
                    o.get("Node")
                        .ok_or_else(|| "root node response missing Node".to_string())
                })
                .and_then(ApiNode::parse)
                .map_err(SmugError::Unreachable)?;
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
