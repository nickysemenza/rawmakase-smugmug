use crate::{USER_AGENT, build_runtime, map_error, map_send_error, run_cancellable};
use contract::{
    AccessToken, Album, ApiKey, FoundImage, Held, RemoteImage, Saved, SmugError, SmugMug,
};
use futures::{StreamExt, pin_mut};
use smugmug_api::v2::{
    API_ORIGIN, Album as ApiAlbum, Client as ApiClient, ClientOrigins, CreateAlbumProps, Creds,
    Image, PrivacyLevel, RequestOutcome, SmugMugError, UPLOAD_ORIGIN, UploadRequest, UploadTarget,
    User,
};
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
    /// Lists non-video photos in `album` whose album-image URI names `album`
    /// and the same image key, optionally filtered by `md5_filter`.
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

        self.runtime.block_on(async {
            self.read(stop, || async {
                let stream = ApiAlbum::images_from_uri(self.api.clone(), album)?;
                pin_mut!(stream);
                let mut found = Vec::new();
                while let Some(item) = stream.next().await {
                    let img = item?;
                    if img.is_video {
                        continue;
                    }
                    if !is_valid_key(&img.image_key)
                        || !album_image_uri_matches(&img.uri, expected_album_key, &img.image_key)
                    {
                        continue;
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
                        continue;
                    }
                    found.push(FoundImage {
                        image: RemoteImage {
                            uri: img.canonical_image_uri(),
                            url: img.web_uri,
                        },
                        md5,
                        processing: img.is_processing,
                    });
                }
                Ok(found)
            })
            .await
        })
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
            self.read(stop, || async {
                let user = User::authenticated_user_info(self.api.clone()).await?;
                let stream = user.albums()?;
                pin_mut!(stream);
                let mut albums = Vec::new();
                while let Some(item) = stream.next().await {
                    let album = item?;
                    albums.push(Album {
                        uri: album.uri,
                        name: album.name,
                        url: album.web_uri,
                    });
                }
                Ok(albums)
            })
            .await
        })
    }

    fn create_album(&self, name: &str, stop: &AtomicBool) -> Result<Album, SmugError> {
        if stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled);
        }
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(SmugError::Refused("album name cannot be empty".to_string()));
        }
        self.runtime.block_on(async {
            let root = self
                .read(stop, || async {
                    let user = User::authenticated_user_info(self.api.clone()).await?;
                    user.node().await
                })
                .await?;

            // Last safe point to cancel before the non-idempotent POST goes out.
            if stop.load(Ordering::Relaxed) {
                return Err(SmugError::Cancelled);
            }

            let props = CreateAlbumProps {
                name: trimmed.to_string(),
                privacy: Some(PrivacyLevel::Unlisted),
                ..Default::default()
            };

            let post_res = run_cancellable(stop, async {
                Ok(limited(self.read_limit, root.create_album_node(props)).await)
            })
            .await
            .unwrap_or_else(|_| {
                Err(SmugMugError::Uncertain(
                    "stopped while creating album".into(),
                ))
            });

            let node = match post_res {
                Ok(node) => node,
                Err(err) if err.outcome() == RequestOutcome::Declined => {
                    return Err(map_error(&err));
                }
                Err(err) => {
                    return Err(SmugError::Uncertain(format!(
                        "album creation was not confirmed: {err}"
                    )));
                }
            };

            let node_url = node.web_uri.clone();
            let Some(expected_uri) = node.album_uri().map(ToOwned::to_owned) else {
                return Err(SmugError::Uncertain(format!(
                    "created album at {node_url} without an album URI"
                )));
            };
            let Some(expected_key) = parse_album_uri(&expected_uri).map(ToOwned::to_owned) else {
                return Err(SmugError::Uncertain(format!(
                    "created album at {node_url} with invalid album URI {expected_uri}"
                )));
            };

            // Read back the album to confirm it is the one just created and is unlisted.
            let readback = run_cancellable(stop, async {
                Ok(limited(
                    self.read_limit,
                    ApiAlbum::from_uri(self.api.clone(), &expected_uri),
                )
                .await)
            })
            .await;

            let album = match readback {
                Ok(Ok(album)) => album,
                Ok(Err(err)) => {
                    return Err(SmugError::Uncertain(format!(
                        "created album at {node_url} but could not confirm it is unlisted: {err}"
                    )));
                }
                Err(_) => {
                    return Err(SmugError::Uncertain(format!(
                        "created album at {node_url} but stopped before confirming it is unlisted"
                    )));
                }
            };

            let report_url = if !album.web_uri.is_empty() {
                album.web_uri.as_str()
            } else {
                node_url.as_str()
            };

            if album.uri != expected_uri || album.album_key != expected_key {
                return Err(SmugError::Uncertain(format!(
                    "read-back album {} at {report_url} did not match created album {expected_uri}",
                    album.uri
                )));
            }
            if !matches!(album.privacy, Some(PrivacyLevel::Unlisted)) {
                return Err(SmugError::Uncertain(format!(
                    "album at {report_url} was not confirmed unlisted (privacy: {:?})",
                    album.privacy
                )));
            }

            Ok(Album {
                uri: album.uri,
                name: album.name,
                url: album.web_uri,
            })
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
