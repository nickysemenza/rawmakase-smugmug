use crate::client::{Client, limited};
use crate::errors::map_send_error;
use crate::parse::{album_image_uri_matches, parse_album_uri, parse_image_uri};
use crate::run_cancellable;
use contract::{RemoteImage, SmugError};
use smugmug_api::v2::{SmugMugError, UploadRequest, UploadTarget};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

fn file_name_from_path(path: &Path) -> Result<String, SmugError> {
    path.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| SmugError::Refused(format!("invalid file path: {}", path.display())))
}

impl Client {
    /// Sends `file` once and validates the returned image (and album, for uploads) URIs.
    /// Stopping or giving up part-way is `Uncertain`, since SmugMug may already have the whole file.
    fn send_once(
        &self,
        request: &UploadRequest,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError> {
        self.runtime
            .block_on(async {
                let sent = run_cancellable(stop, async {
                    Ok(limited(self.transfer_limit, self.api.upload_file(request, file)).await)
                })
                .await
                .unwrap_or_else(|_| Err(SmugMugError::Uncertain("stopped while sending".into())))?;

                let (image_key, canonical_uri) =
                    parse_image_uri(&sent.image_uri).ok_or_else(|| {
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
            })
            .map_err(|err| map_send_error(&err))
    }

    pub(crate) fn upload_file(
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
        let req = UploadRequest::to_album(album, file_name_from_path(file)?);
        // Never sent twice: a second go could publish the photo twice.
        self.send_once(&req, file, stop)
    }

    pub(crate) fn replace_file(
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
        // Default UploadMetadata is all None, so no title, caption, or keywords headers are sent.
        let req = UploadRequest::replace_image(image, file_name_from_path(file)?);
        // Sent once, too: during a wait the owner may change the image, and only
        // the caller can check that again.
        self.send_once(&req, file, stop)
    }
}
