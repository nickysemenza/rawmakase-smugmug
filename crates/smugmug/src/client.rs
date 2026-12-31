use crate::errors::map_error;
use crate::parse::{is_valid_md5_hex, parse_image_uri, parse_node_uri, verify_image_identity};
use crate::{USER_AGENT, build_runtime, run_cancellable};
use contract::{
    AccessToken, Album, ApiKey, Child, FoundImage, Held, RemoteImage, Saved, SmugError, SmugMug,
};
use smugmug_api::v2::{
    API_ORIGIN, Client as ApiClient, ClientOrigins, Creds, Image, RequestOutcome, SmugMugError,
    UPLOAD_ORIGIN, User,
};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const DEFAULT_OAUTH_ORIGIN: &str = "https://secure.smugmug.com";
pub(crate) const MAX_RETRIES: u32 = 3;
const DEFAULT_RETRY_BASE: Duration = Duration::from_millis(200);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// How long to wait for an answer to a read, or for a whole file to move.
pub(crate) const READ_LIMIT: Duration = Duration::from_secs(120);
const TRANSFER_LIMIT: Duration = Duration::from_secs(15 * 60);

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
    pub(crate) api: ApiClient,
    pub(crate) runtime: tokio::runtime::Runtime,
    pub(crate) retry_base_delay: Duration,
    pub(crate) read_limit: Duration,
    pub(crate) transfer_limit: Duration,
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

    pub(crate) fn api_endpoint(&self, uri: &str) -> String {
        format!("{}{}", self.api.origins().api.trim_end_matches('/'), uri)
    }

    /// Runs a read, trying again unless SmugMug declined it.
    pub(crate) async fn read<T, F, Fut>(&self, stop: &AtomicBool, mut op: F) -> Result<T, SmugError>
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

    /// Reads a JSON API payload with retries. Because nothing is sent, any
    /// `Uncertain` error from the underlying transport is downgraded to `Unreachable`.
    pub(crate) async fn read_json_safe(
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

    pub(crate) async fn back_off(
        &self,
        stop: &AtomicBool,
        attempt: u32,
        err: &SmugMugError,
    ) -> Result<(), SmugError> {
        let delay = compute_backoff(self.retry_base_delay, attempt, err.retry_after_seconds());
        self.pause(stop, delay).await
    }

    pub(crate) async fn pause(&self, stop: &AtomicBool, delay: Duration) -> Result<(), SmugError> {
        run_cancellable(stop, async {
            tokio::time::sleep(delay).await;
            Ok(())
        })
        .await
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

impl SmugMug for Client {
    fn whoami(&self, stop: &AtomicBool) -> Result<String, SmugError> {
        self.runtime.block_on(async {
            let user = self
                .read(stop, || User::authenticated_user_info(self.api.clone()))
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
        self.fetch_albums(stop)
    }

    fn top_folder(&self, stop: &AtomicBool) -> Result<String, SmugError> {
        self.fetch_top_folder(stop)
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
        self.create_gallery_node(parent, name, stop)
    }

    fn create_folder(
        &self,
        parent: &str,
        name: &str,
        stop: &AtomicBool,
    ) -> Result<String, SmugError> {
        self.create_folder_node(parent, name, stop)
    }

    fn upload(
        &self,
        album: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError> {
        self.upload_file(album, file, stop)
    }

    fn replace(
        &self,
        image: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError> {
        self.replace_file(image, file, stop)
    }

    fn save_original(
        &self,
        image: &str,
        folder: &Path,
        stop: &AtomicBool,
    ) -> Result<Saved, SmugError> {
        self.save_original_to(image, folder, stop)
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
