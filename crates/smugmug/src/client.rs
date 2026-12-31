use crate::{USER_AGENT, build_runtime, map_error, map_send_error, run_cancellable};
use contract::{
    AccessToken, Album, ApiKey, Child, ChildKind, FoundImage, Held, Privacy, RemoteImage, Saved,
    SmugError, SmugMug,
};
use smugmug_api::v2::{
    API_ORIGIN, Client as ApiClient, ClientOrigins, Creds, Image, RequestOutcome, SmugMugError,
    UPLOAD_ORIGIN, UploadRequest, UploadTarget, User,
};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

const DEFAULT_OAUTH_ORIGIN: &str = "https://secure.smugmug.com";
const MAX_RETRIES: u32 = 3;
const DEFAULT_RETRY_BASE: Duration = Duration::from_millis(200);
/// Waits before fetching an original again that wasn't the file SmugMug says it
/// holds, in units of the retry base: 5, 10, 20 and 40 seconds.
const SETTLING: [u32; 4] = [25, 50, 100, 200];
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
/// Page size requested when walking complete listings with `start` and `count`.
const LIST_PAGE_SIZE: u64 = 200;

/// How long to wait for an answer to a read, or for a whole file to move.
pub(crate) const READ_LIMIT: Duration = Duration::from_secs(120);
const TRANSFER_LIMIT: Duration = Duration::from_secs(15 * 60);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Base URLs for SmugMug's REST API, upload host, and OAuth 1.0a endpoints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoints {
    pub api: String,
    pub upload: String,
    pub oauth: String,
}

impl Endpoints {
    /// SmugMug's production origins (`api.smugmug.com`, `upload.smugmug.com`, `secure.smugmug.com`).
    pub fn production() -> Self {
        Self {
            api: API_ORIGIN.to_string(),
            upload: UPLOAD_ORIGIN.to_string(),
            oauth: DEFAULT_OAUTH_ORIGIN.to_string(),
        }
    }
}

impl Default for Endpoints {
    fn default() -> Self {
        Self::production()
    }
}

/// Blocking SmugMug API v2 client implementing [`contract::SmugMug`].
pub struct Client {
    api: ApiClient,
    runtime: tokio::runtime::Runtime,
    retry_base_delay: Duration,
    read_limit: Duration,
    transfer_limit: Duration,
}

impl Client {
    /// Creates a client targeting SmugMug's production endpoints.
    pub fn new(api_key: ApiKey, token: AccessToken) -> Result<Self, SmugError> {
        Self::with_endpoints(api_key, token, Endpoints::production())
    }

    /// Creates a client with custom endpoints (e.g. a local fake server in tests).
    pub fn with_endpoints(
        api_key: ApiKey,
        token: AccessToken,
        endpoints: Endpoints,
    ) -> Result<Self, SmugError> {
        let creds = Creds::from_tokens(
            &api_key.key,
            Some(&api_key.secret),
            Some(&token.token),
            Some(&token.secret),
        );
        let api = ApiClient::builder(creds)
            .origins(ClientOrigins {
                api: endpoints.api,
                upload: endpoints.upload,
            })
            .user_agent(USER_AGENT)
            .build()
            .map_err(|err| map_error(&err))?;
        let runtime = build_runtime()?;
        Ok(Self {
            api,
            runtime,
            retry_base_delay: DEFAULT_RETRY_BASE,
            read_limit: READ_LIMIT,
            transfer_limit: TRANSFER_LIMIT,
        })
    }

    /// Overrides the base retry backoff duration (useful in tests).
    pub fn with_retry_base_delay(mut self, delay: Duration) -> Self {
        self.retry_base_delay = delay;
        self
    }

    /// Overrides how long reads and transfers may take (useful in tests).
    pub fn with_limits(mut self, read: Duration, transfer: Duration) -> Self {
        self.read_limit = read;
        self.transfer_limit = transfer;
        self
    }

    /// Runs a read, trying again unless SmugMug declined it.
    async fn read<T, F, Fut>(&self, stop: &AtomicBool, mut op: F) -> Result<T, SmugError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, SmugMugError>>,
    {
        let mut attempt = 0;
        loop {
            let result =
                run_cancellable(stop, async { Ok(limited(self.read_limit, op()).await) }).await?;
            let err = match result {
                Ok(value) => return Ok(value),
                Err(err) => err,
            };
            let retryable = err.outcome() != RequestOutcome::Declined && !is_local(&err);
            if !retryable || attempt == MAX_RETRIES {
                return Err(map_error(&err));
            }
            self.back_off(stop, attempt, &err).await?;
            attempt += 1;
        }
    }

    async fn back_off(
        &self,
        stop: &AtomicBool,
        attempt: u32,
        err: &SmugMugError,
    ) -> Result<(), SmugError> {
        let delay = compute_backoff(self.retry_base_delay, attempt, err.retry_after_seconds());
        self.pause(stop, delay).await
    }

    async fn pause(&self, stop: &AtomicBool, delay: Duration) -> Result<(), SmugError> {
        run_cancellable(stop, async {
            tokio::time::sleep(delay).await;
            Ok(())
        })
        .await
    }

    /// Saves the original once. `None` if what came isn't the file SmugMug says
    /// it holds.
    fn fetch_original(
        &self,
        image: &str,
        folder: &Path,
        stop: &AtomicBool,
    ) -> Result<Option<Saved>, SmugError> {
        if stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled);
        }
        let Some((expected_key, expected_canonical)) = parse_image_uri(image) else {
            return Err(SmugError::Refused(format!("invalid image URI: {image}")));
        };

        self.runtime.block_on(async {
            let img = self
                .read(stop, || Image::from_uri(self.api.clone(), image))
                .await?;

            verify_image_identity(&img, expected_key, &expected_canonical)?;

            if img.is_video {
                return Err(SmugError::Refused(format!(
                    "image {image} is a video, not a photo"
                )));
            }
            if img.is_processing {
                return Err(SmugError::Refused(format!(
                    "image {image} is still processing on SmugMug"
                )));
            }
            if img.archived_uri.as_deref().is_none_or(str::is_empty) {
                return Err(SmugError::NotFound(format!(
                    "image {image} has no ArchivedUri"
                )));
            }
            let Some(expected_size) = img.archived_size.filter(|&s| s > 0) else {
                return Err(SmugError::Uncertain(format!(
                    "image {image} is missing a positive ArchivedSize"
                )));
            };
            let Some(raw_md5) = img.archived_md5.as_deref().filter(|m| is_valid_md5_hex(m)) else {
                return Err(SmugError::Uncertain(format!(
                    "image {image} is missing a valid 32-hex ArchivedMD5"
                )));
            };
            let expected_md5 = raw_md5.to_ascii_lowercase();

            ensure_dir_durable(folder, &mut sync_dir)
                .map_err(|err| SmugError::Refused(format!("preparing the backup folder: {err}")))?;
            let safe_name = sanitize_remote_filename(&img.file_name, &img.image_key, &img.format);

            for attempt in 0..=MAX_RETRIES {
                if stop.load(Ordering::Relaxed) {
                    return Err(SmugError::Cancelled);
                }
                let (tmp_path, std_file) = create_temp_file_in(folder)?;
                let mut guard = TempFileGuard::new(tmp_path.clone());
                let mut async_file = tokio::fs::File::from_std(std_file);

                let dl = run_cancellable(stop, async {
                    let download = img.download_archive_to_writer(&mut async_file);
                    Ok(limited(self.transfer_limit, download).await)
                })
                .await?;

                match dl {
                    Ok(downloaded) => {
                        if downloaded.bytes != expected_size || downloaded.md5 != expected_md5 {
                            return Ok(None);
                        }
                        async_file.sync_all().await.map_err(|err| {
                            SmugError::Refused(format!("syncing downloaded original: {err}"))
                        })?;
                        drop(async_file);
                        let final_path = place_unique_file(&tmp_path, folder, &safe_name)?;
                        guard.disarm();
                        return Ok(Some(Saved {
                            path: final_path,
                            md5: expected_md5,
                        }));
                    }
                    Err(err) => {
                        drop(async_file);
                        drop(guard);
                        let mapped = map_error(&err);
                        let retryable = match err {
                            SmugMugError::ChecksumMismatch { .. }
                            | SmugMugError::SizeMismatch { .. } => return Ok(None),
                            SmugMugError::Io(_) => false,
                            _ => err.outcome() == RequestOutcome::NeverSent,
                        };
                        if !retryable || attempt == MAX_RETRIES {
                            return Err(mapped);
                        }
                        self.back_off(stop, attempt, &err).await?;
                    }
                }
            }
            unreachable!("loop returns on final attempt")
        })
    }

    /// Sends `file` once and validates the returned image (and album, for uploads) URIs.
    /// Stopping or giving up part-way is `Uncertain`, since SmugMug may already have the whole file.
    async fn send(
        &self,
        request: &UploadRequest,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugMugError> {
        let sent = run_cancellable(stop, async {
            Ok(limited(self.transfer_limit, self.api.upload_file(request, file)).await)
        })
        .await
        .unwrap_or_else(|_| Err(SmugMugError::Uncertain("stopped while sending".into())))?;

        let (image_key, canonical_uri) = parse_image_uri(&sent.image_uri).ok_or_else(|| {
            SmugMugError::Uncertain(format!(
                "SmugMug returned malformed ImageUri: {}",
                sent.image_uri
            ))
        })?;

        if let UploadTarget::Album(ref album_uri) = request.target
            && let Some(ref album_image_uri) = sent.album_image_uri
        {
            let expected_album_key = parse_album_uri(album_uri).ok_or_else(|| {
                SmugMugError::InvalidInput(format!("invalid album URI: {album_uri}"))
            })?;
            if !album_image_uri_matches(album_image_uri, expected_album_key, image_key) {
                return Err(SmugMugError::Uncertain(format!(
                    "SmugMug returned AlbumImageUri for a different album: {album_image_uri}"
                )));
            }
        }

        Ok(RemoteImage {
            uri: canonical_uri,
            url: sent.url,
        })
    }
}

pub(crate) async fn limited<T>(
    limit: Duration,
    work: impl Future<Output = Result<T, SmugMugError>>,
) -> Result<T, SmugMugError> {
    tokio::time::timeout(limit, work).await.unwrap_or_else(|_| {
        Err(SmugMugError::Uncertain(format!(
            "no answer after {} seconds",
            limit.as_secs()
        )))
    })
}

/// Failures on this side, which trying again won't change.
fn is_local(err: &SmugMugError) -> bool {
    matches!(
        err,
        SmugMugError::Io(_)
            | SmugMugError::InvalidInput(_)
            | SmugMugError::UrlParsing(_)
            | SmugMugError::JsonSerialization(_)
    )
}

fn compute_backoff(base: Duration, attempt: u32, retry_after_secs: Option<u64>) -> Duration {
    if let Some(secs) = retry_after_secs {
        return Duration::from_secs(secs).min(MAX_RETRY_AFTER);
    }
    let factor = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
    base.saturating_mul(factor).min(MAX_RETRY_AFTER)
}

fn file_name_from_path(path: &Path) -> Result<String, SmugError> {
    path.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| SmugError::Refused(format!("invalid file path: {}", path.display())))
}

fn is_valid_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn is_valid_md5_hex(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parses `/api/v2/image/<alphanumeric key>[-<digits>]` into `(key, canonical_uri)`.
fn parse_image_uri(uri: &str) -> Option<(&str, String)> {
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
fn parse_album_uri(uri: &str) -> Option<&str> {
    let key = uri.strip_prefix("/api/v2/album/")?;
    is_valid_key(key).then_some(key)
}

/// Parses `/api/v2/node/<alphanumeric id>` into `<id>`.
fn parse_node_uri(uri: &str) -> Option<&str> {
    let id = uri.strip_prefix("/api/v2/node/")?;
    is_valid_key(id).then_some(id)
}

fn is_valid_user_albums_uri(uri: &str) -> bool {
    let Some(nick) = uri
        .strip_prefix("/api/v2/user/")
        .and_then(|s| s.strip_suffix("!albums"))
    else {
        return false;
    };
    !nick.is_empty() && !nick.contains(['/', '?', '#', '!'])
}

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

fn parse_privacy(raw: Option<&str>) -> Privacy {
    match raw {
        Some("Public") => Privacy::Public,
        Some("Unlisted") => Privacy::Unlisted,
        Some("Private") => Privacy::Private,
        _ => Privacy::Unknown,
    }
}

fn as_object<'a>(
    val: &'a serde_json::Value,
    what: &str,
) -> Result<&'a serde_json::Map<String, serde_json::Value>, String> {
    val.as_object()
        .ok_or_else(|| format!("{what} is not a JSON object"))
}

fn req_str<'a>(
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

struct ApiPages {
    total: u64,
    start: u64,
    count: u64,
}

struct RawPage {
    uri: String,
    locator: String,
    items: Option<Vec<serde_json::Value>>,
    pages: ApiPages,
}

impl RawPage {
    fn parse(response: serde_json::Value, list_key: &str, kind: &str) -> Result<Self, String> {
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
struct ApiNodeUris {
    album: Option<String>,
    parent_node: Option<String>,
}

struct ApiNode {
    uri: String,
    name: String,
    node_type: String,
    privacy: Option<String>,
    node_id: String,
    web_uri: Option<String>,
    is_root: Option<bool>,
    uris: ApiNodeUris,
}

impl ApiNode {
    fn parse(val: &serde_json::Value) -> Result<Self, String> {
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

struct ApiAlbumImage {
    uri: String,
    image_key: String,
    web_uri: Option<String>,
    file_name: Option<String>,
    archived_md5: Option<String>,
    is_processing: bool,
    is_video: bool,
}

impl ApiAlbumImage {
    fn parse(val: &serde_json::Value) -> Result<Self, String> {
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

struct ApiAlbumSummary {
    uri: String,
    album_key: String,
    name: String,
    web_uri: String,
    privacy: Option<String>,
}

impl ApiAlbumSummary {
    fn parse(val: &serde_json::Value) -> Result<Self, String> {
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
fn album_image_uri_matches(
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

fn verify_image_identity(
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

impl Client {
    fn api_endpoint(&self, uri: &str) -> String {
        format!("{}{}", self.api.origins().api.trim_end_matches('/'), uri)
    }

    /// Reads a JSON API payload with retries. Because nothing is sent, any
    /// `Uncertain` error from the underlying transport is downgraded to `Unreachable`.
    async fn read_json_safe(
        &self,
        stop: &AtomicBool,
        uri: &str,
        params: &[(&str, &str)],
    ) -> Result<serde_json::Value, SmugError> {
        let url = self.api_endpoint(uri);
        let resp = self
            .read(stop, || async {
                self.api
                    .get::<serde_json::Value>(&url, Some(params))
                    .await?
                    .payload
                    .ok_or(SmugMugError::ResponseMissing())
            })
            .await;
        match resp {
            Ok(val) => Ok(val),
            Err(SmugError::Uncertain(why)) => Err(SmugError::Unreachable(why)),
            Err(err) => Err(err),
        }
    }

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

    async fn fetch_children(&self, node: &str, stop: &AtomicBool) -> Result<Vec<Child>, SmugError> {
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

    /// Lists non-video photos in `album` across every page, verifying the listing
    /// is complete and optionally filtering by `md5_filter`.
    fn list_album_images(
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
}

impl SmugMug for Client {
    fn whoami(&self) -> Result<String, SmugError> {
        let never_stop = AtomicBool::new(false);
        self.runtime.block_on(async {
            let user = self
                .read(&never_stop, || {
                    User::authenticated_user_info(self.api.clone())
                })
                .await?;
            user.nick_name
                .filter(|s| !s.is_empty())
                .or_else(|| (!user.name.is_empty()).then_some(user.name))
                .ok_or_else(|| {
                    SmugError::Uncertain("authuser response missing NickName".to_string())
                })
        })
    }

    fn albums(&self, stop: &AtomicBool) -> Result<Vec<Album>, SmugError> {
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

    fn top_folder(&self, stop: &AtomicBool) -> Result<String, SmugError> {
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

    fn children(&self, node: &str, stop: &AtomicBool) -> Result<Vec<Child>, SmugError> {
        if stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled);
        }
        if parse_node_uri(node).is_none() {
            return Err(SmugError::Refused(format!("invalid node URI: {node}")));
        }
        self.runtime.block_on(self.fetch_children(node, stop))
    }

    fn create_gallery(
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

    fn create_folder(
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

    fn upload(
        &self,
        album: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError> {
        if stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled);
        }
        if parse_album_uri(album).is_none() {
            return Err(SmugError::Refused(format!("invalid album URI: {album}")));
        }
        let file_name = file_name_from_path(file)?;
        let req = UploadRequest::to_album(album, file_name);
        // Never sent twice: a second go could publish the photo twice.
        self.runtime
            .block_on(self.send(&req, file, stop))
            .map_err(|err| map_send_error(&err))
    }

    fn replace(
        &self,
        image: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError> {
        if stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled);
        }
        if parse_image_uri(image).is_none() {
            return Err(SmugError::Refused(format!("invalid image URI: {image}")));
        }
        let file_name = file_name_from_path(file)?;
        // Default UploadMetadata is all None, so no title, caption, or keywords headers are sent.
        let req = UploadRequest::replace_image(image, file_name);
        // Sent once, too: during a wait the owner may change the image, and only
        // the caller can check that again.
        self.runtime
            .block_on(self.send(&req, file, stop))
            .map_err(|err| map_send_error(&err))
    }

    fn save_original(
        &self,
        image: &str,
        folder: &Path,
        stop: &AtomicBool,
    ) -> Result<Saved, SmugError> {
        for wait in SETTLING {
            if let Some(saved) = self.fetch_original(image, folder, stop)? {
                return Ok(saved);
            }
            self.runtime
                .block_on(self.pause(stop, self.retry_base_delay * wait))?;
        }
        self.fetch_original(image, folder, stop)?.ok_or_else(|| {
            SmugError::Uncertain(
                "SmugMug doesn't yet hand out the file it says it has, as happens just after an update; try again in a few minutes".into(),
            )
        })
    }

    fn held(&self, image: &str, stop: &AtomicBool) -> Result<Held, SmugError> {
        if stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled);
        }
        let Some((expected_key, expected_canonical)) = parse_image_uri(image) else {
            return Err(SmugError::Refused(format!("invalid image URI: {image}")));
        };

        self.runtime.block_on(async {
            let img = self
                .read(stop, || Image::from_uri(self.api.clone(), image))
                .await?;
            verify_image_identity(&img, expected_key, &expected_canonical)?;

            let md5 = match img.archived_md5.as_deref() {
                Some(m) if is_valid_md5_hex(m) => m.to_ascii_lowercase(),
                None | Some("") if img.is_processing => String::new(),
                _ => {
                    return Err(SmugError::Uncertain(format!(
                        "image {image} is missing a valid 32-hex ArchivedMD5"
                    )));
                }
            };

            Ok(Held {
                md5,
                processing: img.is_processing,
            })
        })
    }

    fn album_images(&self, album: &str, stop: &AtomicBool) -> Result<Vec<FoundImage>, SmugError> {
        self.list_album_images(album, None, stop)
    }

    fn find(
        &self,
        album: &str,
        md5: &str,
        stop: &AtomicBool,
    ) -> Result<Vec<FoundImage>, SmugError> {
        self.list_album_images(album, Some(md5), stop)
    }
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

fn fsync_dir(dir: &Path) -> Result<(), SmugError> {
    sync_dir(dir)
        .map_err(|err| SmugError::Refused(format!("syncing folder {}: {err}", dir.display())))
}

/// Makes sure `folder` exists and its name is on disk. It syncs the parent on
/// every use, since an earlier try may have made the folder and then failed to
/// sync. A folder is only made once its parent's own name is synced, so one
/// that exists needs no look further up.
fn ensure_dir_durable(
    folder: &Path,
    sync: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let parent = folder.parent().filter(|p| !p.as_os_str().is_empty());
    if !folder.is_dir() {
        if let Some(parent) = parent {
            ensure_dir_durable(parent, sync)?;
        }
        match fs::create_dir(folder) {
            Err(err) if err.kind() != io::ErrorKind::AlreadyExists => return Err(err),
            _ => {}
        }
    }
    parent.map_or(Ok(()), sync)
}

fn create_temp_file_in(folder: &Path) -> Result<(PathBuf, fs::File), SmugError> {
    let pid = std::process::id();
    for _ in 0..1024 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = folder.join(format!(".smugmug-download-{pid}-{seq}.tmp"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(SmugError::Refused(format!(
                    "creating temporary download file: {err}"
                )));
            }
        }
    }
    Err(SmugError::Refused(
        "could not allocate a unique temporary file".to_string(),
    ))
}

fn place_unique_file(tmp: &Path, folder: &Path, file_name: &str) -> Result<PathBuf, SmugError> {
    place_unique_file_with(tmp, folder, file_name, |src, dst| fs::hard_link(src, dst))
}

fn place_unique_file_with<F>(
    tmp: &Path,
    folder: &Path,
    file_name: &str,
    mut link_fn: F,
) -> Result<PathBuf, SmugError>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let (stem, ext) = split_stem_ext(file_name);
    for idx in 0..10_000u32 {
        let candidate_name = if idx == 0 {
            file_name.to_string()
        } else if ext.is_empty() {
            format!("{stem}-{idx}")
        } else {
            format!("{stem}-{idx}.{ext}")
        };
        let candidate = folder.join(&candidate_name);
        // `hard_link` fails atomically with AlreadyExists instead of overwriting an existing file.
        match link_fn(tmp, &candidate) {
            Ok(()) => {
                fsync_dir(folder)?;
                let _ = fs::remove_file(tmp);
                fsync_dir(folder)?;
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                return Err(SmugError::Refused(format!(
                    "backup folder {} is on a filesystem without hard links; cannot place backup atomically without risking overwrite",
                    folder.display()
                )));
            }
            Err(err) => {
                return Err(SmugError::Refused(format!(
                    "placing downloaded original: {err}"
                )));
            }
        }
    }
    Err(SmugError::Refused(
        "could not choose a unique destination filename".to_string(),
    ))
}

fn split_stem_ext(file_name: &str) -> (&str, &str) {
    match file_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => (stem, ext),
        _ => (file_name, ""),
    }
}

/// Sanitizes a remote SmugMug `FileName` into a single safe local file name component.
pub(crate) fn sanitize_remote_filename(remote_name: &str, image_key: &str, format: &str) -> String {
    let tail = remote_name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = tail
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\' && *c != '\0')
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.');

    let is_safe_single = !trimmed.is_empty() && trimmed != "." && trimmed != ".." && {
        let mut comps = Path::new(trimmed).components();
        matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
    };

    if is_safe_single {
        return trimmed.to_string();
    }

    let safe_key: String = image_key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let safe_key = if safe_key.is_empty() {
        "image".to_string()
    } else {
        safe_key
    };
    let safe_ext: String = format
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if safe_ext.is_empty() {
        format!("{safe_key}.bin")
    } else {
        format!("{safe_key}.{safe_ext}")
    }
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

    #[test]
    fn sanitizes_untrusted_remote_filenames() {
        assert_eq!(
            sanitize_remote_filename("../../etc/passwd", "K1", "JPG"),
            "passwd"
        );
        assert_eq!(
            sanitize_remote_filename("..\\..\\secret\\photo.jpg", "K1", "JPG"),
            "photo.jpg"
        );
        assert_eq!(sanitize_remote_filename("..", "K1", "JPG"), "K1.jpg");
        assert_eq!(sanitize_remote_filename("/../../", "K1", "PNG"), "K1.png");
        assert_eq!(sanitize_remote_filename(".hidden", "K1", "JPG"), "hidden");
        assert_eq!(sanitize_remote_filename("", "K1", ""), "K1.bin");
    }

    #[test]
    fn backup_placement_refuses_when_hard_links_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("photo.jpg");
        fs::write(&existing, b"keep-me").unwrap();
        let tmp = dir.path().join(".tmp-file");
        fs::write(&tmp, b"new-data").unwrap();

        let err = place_unique_file_with(&tmp, dir.path(), "photo.jpg", |_, _| {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no hard links on this fs",
            ))
        })
        .unwrap_err();
        assert!(matches!(err, SmugError::Refused(_)), "{err:?}");
        assert_eq!(fs::read(&existing).unwrap(), b"keep-me");
        assert!(!dir.path().join("photo-1.jpg").exists());
    }

    #[test]
    fn a_failed_folder_sync_is_tried_again() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let originals = data.join("originals");
        let run = |fail_at: Option<&Path>| {
            let mut synced = Vec::new();
            let done = ensure_dir_durable(&originals, &mut |dir| {
                if fail_at == Some(dir) {
                    return Err(io::Error::other("sync failed"));
                }
                synced.push(dir.to_path_buf());
                Ok(())
            });
            (done.is_ok(), synced)
        };

        // Whichever sync fails, the next try does it before saying yes.
        for parent in [root.path(), &data] {
            assert!(!run(Some(parent)).0);
            let (ok, synced) = run(None);
            assert!(ok && synced.contains(&parent.to_path_buf()), "{synced:?}");
            fs::remove_dir(&originals).unwrap();
        }
        assert!(run(None).0);
        // And every later use syncs the parent once more.
        assert_eq!(run(None), (true, vec![data.clone()]));
    }
}
