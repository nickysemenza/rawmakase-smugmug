use crate::client::{Client, limited};
use crate::errors::map_error;
use crate::parse::{ApiAlbumSummary, ApiNode, as_object, parse_album_uri, parse_node_uri};
use crate::run_cancellable;
use contract::{Album, Child, ChildKind, SmugError};
use smugmug_api::v2::{RequestOutcome, SmugMugError};
use std::sync::atomic::{AtomicBool, Ordering};

fn validate_create_args<'a>(
    parent: &str,
    name: &'a str,
    kind: &str,
    stop: &AtomicBool,
) -> Result<&'a str, SmugError> {
    if stop.load(Ordering::Relaxed) {
        return Err(SmugError::Cancelled);
    }
    if parse_node_uri(parent).is_none() {
        return Err(SmugError::Refused(format!("invalid node URI: {parent}")));
    }
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(SmugError::Refused(format!("{kind} name cannot be empty")));
    }
    Ok(trimmed)
}

impl Client {
    /// Sends one non-idempotent POST to create a child node under `parent`.
    /// Never retried; any failure SmugMug didn't answer as a refusal is `Uncertain`.
    async fn post_child_node(
        &self,
        parent: &str,
        node_type: &str,
        name: &str,
        kind: &str,
        stop: &AtomicBool,
    ) -> Result<(ApiNode, String), SmugError> {
        let url = self.api_endpoint(&format!("{parent}!children"));
        let body = serde_json::to_vec(&serde_json::json!({
            "Type": node_type,
            "Name": name,
            "Privacy": "Unlisted",
        }))
        .map_err(|err| SmugError::Refused(format!("encoding {kind} creation request: {err}")))?;

        // Last safe point to cancel before the non-idempotent POST goes out.
        if stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled);
        }

        let post_res = run_cancellable(stop, async {
            Ok(limited(
                self.read_limit,
                self.api
                    .post::<serde_json::Value>(&url, body, Some(&[("_verbosity", "1")])),
            )
            .await)
        })
        .await
        .unwrap_or_else(|_| {
            Err(SmugMugError::Uncertain(format!(
                "stopped while creating {kind}"
            )))
        });

        let payload = match post_res {
            Ok(resp) => resp.payload.ok_or_else(|| {
                SmugError::Uncertain(format!("{kind} creation reply was missing Response"))
            })?,
            Err(err) if err.outcome() == RequestOutcome::Declined => {
                return Err(map_error(&err));
            }
            Err(err) => {
                return Err(SmugError::Uncertain(format!(
                    "{kind} creation was not confirmed: {err}"
                )));
            }
        };

        let obj = as_object(&payload, &format!("{kind} creation response"))
            .map_err(SmugError::Uncertain)?;
        let node_val = obj.get("Node").ok_or_else(|| {
            SmugError::Uncertain(format!("{kind} creation reply was missing Node"))
        })?;
        let node = ApiNode::parse(node_val).map_err(SmugError::Uncertain)?;

        let node_url = node
            .web_uri
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(node.uri.as_str())
            .to_string();

        if parse_node_uri(&node.uri) != Some(node.node_id.as_str()) {
            return Err(SmugError::Uncertain(format!(
                "created {kind} at {node_url} with invalid node URI {} ({})",
                node.uri, node.node_id
            )));
        }
        if node.node_type != node_type {
            return Err(SmugError::Uncertain(format!(
                "created node at {node_url} had Type {} instead of {node_type}",
                node.node_type
            )));
        }
        if node.name.trim() != name {
            return Err(SmugError::Uncertain(format!(
                "created {kind} at {node_url} had name {:?} instead of {:?}",
                node.name, name
            )));
        }
        if let Some(ref actual_parent) = node.uris.parent_node
            && actual_parent != parent
        {
            return Err(SmugError::Uncertain(format!(
                "created {kind} at {node_url} in {actual_parent} instead of {parent}"
            )));
        }

        Ok((node, node_url))
    }

    async fn confirm_parent(
        &self,
        parent: &str,
        reported_parent: Option<&str>,
        kind: &str,
        report_url: &str,
        stop: &AtomicBool,
        matches_child: impl Fn(&Child) -> bool,
    ) -> Result<(), SmugError> {
        match reported_parent {
            Some(actual) if actual == parent => Ok(()),
            Some(actual) => Err(SmugError::Uncertain(format!(
                "created {kind} at {report_url} has parent {actual} instead of {parent}"
            ))),
            None => {
                let siblings = self.fetch_children(parent, stop).await.map_err(|err| {
                    SmugError::Uncertain(format!(
                        "created {kind} at {report_url} but could not confirm it is in {parent}: {err}"
                    ))
                })?;
                if siblings.iter().any(matches_child) {
                    Ok(())
                } else {
                    Err(SmugError::Uncertain(format!(
                        "created {kind} at {report_url} was not found in {parent}"
                    )))
                }
            }
        }
    }

    /// Reads back a single JSON object after a creation POST; stopping or any
    /// failure is `Uncertain` because the POST already went out.
    async fn read_back_once(
        &self,
        uri: &str,
        stop: &AtomicBool,
        what: &str,
        report_url: &str,
    ) -> Result<serde_json::Value, SmugError> {
        let url = self.api_endpoint(uri);
        let readback = run_cancellable(stop, async {
            Ok(limited(self.read_limit, async {
                self.api
                    .get::<serde_json::Value>(&url, Some(&[("_verbosity", "1")]))
                    .await?
                    .payload
                    .ok_or(SmugMugError::ResponseMissing())
            })
            .await)
        })
        .await;

        match readback {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err)) => Err(SmugError::Uncertain(format!(
                "created {what} at {report_url} but could not confirm it is unlisted: {err}"
            ))),
            Err(_) => Err(SmugError::Uncertain(format!(
                "created {what} at {report_url} but stopped before confirming it is unlisted"
            ))),
        }
    }

    pub(crate) fn create_gallery_node(
        &self,
        parent: &str,
        name: &str,
        stop: &AtomicBool,
    ) -> Result<Album, SmugError> {
        let trimmed = validate_create_args(parent, name, "gallery", stop)?;
        self.runtime.block_on(async {
            let (created, created_url) = self
                .post_child_node(parent, "Album", trimmed, "gallery", stop)
                .await?;

            let Some(expected_uri) = created.uris.album.clone() else {
                return Err(SmugError::Uncertain(format!(
                    "created gallery at {created_url} without an album URI"
                )));
            };
            let Some(expected_key) = parse_album_uri(&expected_uri).map(ToOwned::to_owned) else {
                return Err(SmugError::Uncertain(format!(
                    "created gallery at {created_url} with invalid album URI {expected_uri}"
                )));
            };

            // Read back the album to confirm it is the one just created and is unlisted.
            let payload = self
                .read_back_once(&expected_uri, stop, "gallery", &created_url)
                .await?;
            let obj = as_object(&payload, "album read-back").map_err(|why| {
                SmugError::Uncertain(format!(
                    "created gallery at {created_url} but could not read it back: {why}"
                ))
            })?;
            let album_val = obj.get("Album").ok_or_else(|| {
                SmugError::Uncertain(format!(
                    "created gallery at {created_url} but read-back missed Album"
                ))
            })?;
            let album = ApiAlbumSummary::parse(album_val).map_err(|why| {
                SmugError::Uncertain(format!(
                    "created gallery at {created_url} but could not read it back: {why}"
                ))
            })?;

            let report_url = if !album.web_uri.is_empty() {
                album.web_uri.as_str()
            } else {
                created_url.as_str()
            };

            if album.uri != expected_uri || album.album_key != expected_key {
                return Err(SmugError::Uncertain(format!(
                    "read-back gallery {} at {report_url} did not match created gallery {expected_uri}",
                    album.uri
                )));
            }
            if album.name.trim() != trimmed {
                return Err(SmugError::Uncertain(format!(
                    "read-back gallery at {report_url} had name {:?} instead of {:?}",
                    album.name, trimmed
                )));
            }
            if album.privacy.as_deref() != Some("Unlisted") {
                return Err(SmugError::Uncertain(format!(
                    "gallery at {report_url} was not confirmed unlisted (privacy: {:?})",
                    album.privacy
                )));
            }

            self.confirm_parent(
                parent,
                created.uris.parent_node.as_deref(),
                "gallery",
                report_url,
                stop,
                |child| {
                    child.node == created.uri
                        && child.name.trim() == trimmed
                        && matches!(
                            &child.what,
                            ChildKind::Gallery { album, .. } if album.uri == expected_uri
                        )
                },
            )
            .await?;

            Ok(Album {
                uri: album.uri,
                name: album.name,
                url: album.web_uri,
            })
        })
    }

    pub(crate) fn create_folder_node(
        &self,
        parent: &str,
        name: &str,
        stop: &AtomicBool,
    ) -> Result<String, SmugError> {
        let trimmed = validate_create_args(parent, name, "folder", stop)?;
        self.runtime.block_on(async {
            let (created, created_url) = self
                .post_child_node(parent, "Folder", trimmed, "folder", stop)
                .await?;

            // Read back the node to confirm its id, kind, name, parent and unlisted privacy.
            let payload = self
                .read_back_once(&created.uri, stop, "folder", &created_url)
                .await?;
            let obj = as_object(&payload, "folder read-back").map_err(|why| {
                SmugError::Uncertain(format!(
                    "created folder at {created_url} but could not read it back: {why}"
                ))
            })?;
            let node_val = obj.get("Node").ok_or_else(|| {
                SmugError::Uncertain(format!(
                    "created folder at {created_url} but read-back missed Node"
                ))
            })?;
            let node = ApiNode::parse(node_val).map_err(|why| {
                SmugError::Uncertain(format!(
                    "created folder at {created_url} but could not read it back: {why}"
                ))
            })?;

            let report_url = node
                .web_uri
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(created_url.as_str());

            if node.uri != created.uri || node.node_id != created.node_id {
                return Err(SmugError::Uncertain(format!(
                    "read-back folder {} ({}) at {report_url} did not match created folder {}",
                    node.uri, node.node_id, created.uri
                )));
            }
            if node.node_type != "Folder" {
                return Err(SmugError::Uncertain(format!(
                    "read-back node at {report_url} had Type {} instead of Folder",
                    node.node_type
                )));
            }
            if node.name.trim() != trimmed {
                return Err(SmugError::Uncertain(format!(
                    "read-back folder at {report_url} had name {:?} instead of {:?}",
                    node.name, trimmed
                )));
            }
            if node.privacy.as_deref() != Some("Unlisted") {
                return Err(SmugError::Uncertain(format!(
                    "folder at {report_url} was not confirmed unlisted (privacy: {:?})",
                    node.privacy
                )));
            }

            self.confirm_parent(
                parent,
                node.uris.parent_node.as_deref(),
                "folder",
                report_url,
                stop,
                |child| {
                    child.node == created.uri
                        && child.name.trim() == trimmed
                        && matches!(child.what, ChildKind::Folder)
                },
            )
            .await?;

            Ok(created.uri)
        })
    }
}
