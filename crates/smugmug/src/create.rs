use crate::client::{Client, limited};
use crate::errors::map_error;
use crate::parse::{ApiAlbumSummary, ApiNode, as_object, parse_album_uri, parse_node_uri};
use crate::run_cancellable;
use contract::{Album, ChildKind, SmugError};
use serde_json::Value;
use smugmug_api::v2::{RequestOutcome, SmugMugError};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy)]
struct CreateSpec {
    kind: &'static str,
    node_type: &'static str,
    readback_field: &'static str,
    readback_label: &'static str,
}

const GALLERY: CreateSpec = CreateSpec {
    kind: "gallery",
    node_type: "Album",
    readback_field: "Album",
    readback_label: "album read-back",
};

const FOLDER: CreateSpec = CreateSpec {
    kind: "folder",
    node_type: "Folder",
    readback_field: "Node",
    readback_label: "folder read-back",
};

struct CreatedNode<'a> {
    spec: CreateSpec,
    parent: &'a str,
    name: &'a str,
    node: ApiNode,
    url: String,
}

fn non_empty_or<'a>(primary: Option<&'a str>, fallback: &'a str) -> &'a str {
    primary.filter(|s| !s.is_empty()).unwrap_or(fallback)
}

fn parse_created_node<'a>(
    payload: &Value,
    parent: &'a str,
    spec: CreateSpec,
    name: &'a str,
) -> Result<CreatedNode<'a>, SmugError> {
    let kind = spec.kind;
    let node = as_object(payload, &format!("{kind} creation response"))
        .and_then(|o| {
            o.get("Node")
                .ok_or_else(|| format!("{kind} creation reply was missing Node"))
        })
        .and_then(ApiNode::parse)
        .map_err(SmugError::Uncertain)?;
    let url = non_empty_or(node.web_uri.as_deref(), &node.uri).to_string();
    let bad = |msg: String| SmugError::Uncertain(format!("created {kind} at {url} {msg}"));

    if parse_node_uri(&node.uri) != Some(node.node_id.as_str()) {
        return Err(bad(format!(
            "with invalid node URI {} ({})",
            node.uri, node.node_id
        )));
    }
    if node.node_type != spec.node_type {
        return Err(SmugError::Uncertain(format!(
            "created node at {url} had Type {} instead of {}",
            node.node_type, spec.node_type
        )));
    }
    if node.name.trim() != name {
        return Err(bad(format!("had name {:?} instead of {name:?}", node.name)));
    }
    if let Some(ref actual_parent) = node.uris.parent_node
        && actual_parent != parent
    {
        return Err(bad(format!("in {actual_parent} instead of {parent}")));
    }
    Ok(CreatedNode {
        spec,
        parent,
        name,
        node,
        url,
    })
}

fn confirm_name_and_unlisted(
    created: &CreatedNode<'_>,
    report_url: &str,
    actual_name: &str,
    privacy: Option<&str>,
) -> Result<(), SmugError> {
    let kind = created.spec.kind;
    if actual_name.trim() != created.name {
        return Err(SmugError::Uncertain(format!(
            "read-back {kind} at {report_url} had name {actual_name:?} instead of {:?}",
            created.name
        )));
    }
    if privacy != Some("Unlisted") {
        return Err(SmugError::Uncertain(format!(
            "{kind} at {report_url} was not confirmed unlisted (privacy: {privacy:?})"
        )));
    }
    Ok(())
}

impl Client {
    /// Validates arguments and sends one non-idempotent POST to create a child
    /// node under `parent`. Never retried; any failure SmugMug didn't answer as
    /// a refusal is `Uncertain`.
    async fn post_child_node<'a>(
        &self,
        parent: &'a str,
        spec: CreateSpec,
        name: &'a str,
        stop: &AtomicBool,
    ) -> Result<CreatedNode<'a>, SmugError> {
        let kind = spec.kind;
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

        let url = self.api_endpoint(&format!("{parent}!children"));
        let body = serde_json::to_vec(&serde_json::json!({
            "Type": spec.node_type,
            "Name": trimmed,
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
                    .post::<Value>(&url, body, Some(&[("_verbosity", "1")])),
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
            Err(err) if err.outcome() == RequestOutcome::Declined => return Err(map_error(&err)),
            Err(err) => {
                return Err(SmugError::Uncertain(format!(
                    "{kind} creation was not confirmed: {err}"
                )));
            }
        };

        parse_created_node(&payload, parent, spec, trimmed)
    }

    /// Reads back the created resource once and parses its entity field.
    /// Any stop, transport failure, or malformed payload is `Uncertain` because
    /// the creation POST already went out.
    async fn read_back_entity<T>(
        &self,
        created: &CreatedNode<'_>,
        uri: &str,
        stop: &AtomicBool,
        parse: impl FnOnce(&Value) -> Result<T, String>,
    ) -> Result<T, SmugError> {
        let fail = |msg: String| {
            SmugError::Uncertain(format!(
                "created {} at {} {msg}",
                created.spec.kind, created.url
            ))
        };
        let url = self.api_endpoint(uri);
        let readback = run_cancellable(stop, async {
            Ok(limited(self.read_limit, async {
                self.api
                    .get::<Value>(&url, Some(&[("_verbosity", "1")]))
                    .await?
                    .payload
                    .ok_or(SmugMugError::ResponseMissing())
            })
            .await)
        })
        .await;

        let payload = match readback {
            Ok(Ok(val)) => val,
            Ok(Err(err)) => {
                return Err(fail(format!("but could not confirm it is unlisted: {err}")));
            }
            Err(_) => return Err(fail("but stopped before confirming it is unlisted".into())),
        };
        let val = as_object(&payload, created.spec.readback_label)
            .map_err(|why| fail(format!("but could not read it back: {why}")))?
            .get(created.spec.readback_field)
            .ok_or_else(|| {
                fail(format!(
                    "but read-back missed {}",
                    created.spec.readback_field
                ))
            })?;
        parse(val).map_err(|why| fail(format!("but could not read it back: {why}")))
    }

    async fn confirm_parent(
        &self,
        created: &CreatedNode<'_>,
        reported_parent: Option<&str>,
        report_url: &str,
        stop: &AtomicBool,
        matches_kind: impl Fn(&ChildKind) -> bool,
    ) -> Result<(), SmugError> {
        let parent = created.parent;
        let fail = |msg: String| {
            SmugError::Uncertain(format!(
                "created {} at {report_url} {msg}",
                created.spec.kind
            ))
        };
        match reported_parent {
            Some(actual) if actual == parent => Ok(()),
            Some(actual) => Err(fail(format!("has parent {actual} instead of {parent}"))),
            None => {
                let siblings = self.fetch_children(parent, stop).await.map_err(|err| {
                    fail(format!("but could not confirm it is in {parent}: {err}"))
                })?;
                if siblings.iter().any(|c| {
                    c.node == created.node.uri
                        && c.name.trim() == created.name
                        && matches_kind(&c.what)
                }) {
                    Ok(())
                } else {
                    Err(fail(format!("was not found in {parent}")))
                }
            }
        }
    }

    pub(crate) fn create_gallery_node(
        &self,
        parent: &str,
        name: &str,
        stop: &AtomicBool,
    ) -> Result<Album, SmugError> {
        self.runtime.block_on(async {
            let created = self.post_child_node(parent, GALLERY, name, stop).await?;
            let expected_uri = created.node.uris.album.clone().ok_or_else(|| {
                SmugError::Uncertain(format!(
                    "created gallery at {} without an album URI",
                    created.url
                ))
            })?;
            let expected_key = parse_album_uri(&expected_uri).ok_or_else(|| {
                SmugError::Uncertain(format!(
                    "created gallery at {} with invalid album URI {expected_uri}",
                    created.url
                ))
            })?;

            let album = self
                .read_back_entity(&created, &expected_uri, stop, ApiAlbumSummary::parse)
                .await?;
            let report_url = non_empty_or(Some(album.web_uri.as_str()), &created.url);

            if album.uri != expected_uri || album.album_key != expected_key {
                return Err(SmugError::Uncertain(format!(
                    "read-back gallery {} at {report_url} did not match created gallery {expected_uri}",
                    album.uri
                )));
            }
            confirm_name_and_unlisted(&created, report_url, &album.name, album.privacy.as_deref())?;
            self.confirm_parent(
                &created,
                created.node.uris.parent_node.as_deref(),
                report_url,
                stop,
                |what| matches!(what, ChildKind::Gallery { album, .. } if album.uri == expected_uri),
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
        self.runtime.block_on(async {
            let created = self.post_child_node(parent, FOLDER, name, stop).await?;
            let node = self
                .read_back_entity(&created, &created.node.uri, stop, ApiNode::parse)
                .await?;
            let report_url = non_empty_or(node.web_uri.as_deref(), &created.url);

            if node.uri != created.node.uri || node.node_id != created.node.node_id {
                return Err(SmugError::Uncertain(format!(
                    "read-back folder {} ({}) at {report_url} did not match created folder {}",
                    node.uri, node.node_id, created.node.uri
                )));
            }
            if node.node_type != FOLDER.node_type {
                return Err(SmugError::Uncertain(format!(
                    "read-back node at {report_url} had Type {} instead of Folder",
                    node.node_type
                )));
            }
            confirm_name_and_unlisted(&created, report_url, &node.name, node.privacy.as_deref())?;
            self.confirm_parent(
                &created,
                node.uris.parent_node.as_deref(),
                report_url,
                stop,
                |what| matches!(what, ChildKind::Folder),
            )
            .await?;

            Ok(created.node.uri)
        })
    }
}
