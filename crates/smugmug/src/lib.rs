//! Blocking SmugMug API v2 client and OAuth 1.0a sign-in implementing `contract::SmugMug`.

mod client;
mod signin;

pub use client::{Client, Endpoints};
pub use signin::SignIn;

use contract::SmugError;
use smugmug_api::v2::{RequestOutcome, SmugMugError};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub(crate) const USER_AGENT: &str = concat!("rawmakase-smugmug/", env!("CARGO_PKG_VERSION"));

const STOP_POLL_INTERVAL: Duration = Duration::from_millis(25);

pub(crate) fn build_runtime() -> Result<tokio::runtime::Runtime, SmugError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| SmugError::Unreachable(format!("failed to start runtime: {err}")))
}

pub(crate) async fn run_cancellable<F, T>(stop: &AtomicBool, fut: F) -> Result<T, SmugError>
where
    F: Future<Output = Result<T, SmugError>>,
{
    if stop.load(Ordering::Relaxed) {
        return Err(SmugError::Cancelled);
    }
    let mut fut = std::pin::pin!(fut);
    let mut tick = tokio::time::interval(STOP_POLL_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // First tick fires immediately; consume it so we don't spin on entry.
    tick.tick().await;
    loop {
        let next_tick = std::pin::pin!(tick.tick());
        match futures::future::select(fut.as_mut(), next_tick).await {
            futures::future::Either::Left((res, _)) => return res,
            futures::future::Either::Right((_, _)) => {
                if stop.load(Ordering::Relaxed) {
                    return Err(SmugError::Cancelled);
                }
            }
        }
    }
}

pub(crate) fn map_error(err: &SmugMugError) -> SmugError {
    match err {
        SmugMugError::Auth(msg) => SmugError::Auth(msg.clone()),
        SmugMugError::ImageArchiveNotFound(name, key) => {
            SmugError::NotFound(format!("archive missing for {name} ({key})"))
        }
        SmugMugError::ApiResponseTooManyRequests(secs) => {
            SmugError::Unreachable(format!("rate limited (retry after {secs}s)"))
        }
        SmugMugError::ServiceUnavailable { .. } => {
            SmugError::Unreachable("service unavailable (503)".to_string())
        }
        SmugMugError::UploadDeclined { code, message } => classify_upload_declined(*code, message),
        SmugMugError::ApiResponse(code, message) => match *code {
            401 | 403 => SmugError::Auth(format!("HTTP {code}: {message}")),
            404 => SmugError::NotFound(format!("HTTP {code}: {message}")),
            429 | 503 => SmugError::Unreachable(format!("HTTP {code}: {message}")),
            400..=499 => SmugError::Refused(format!("HTTP {code}: {message}")),
            _ => SmugError::Uncertain(format!("HTTP {code}: {message}")),
        },
        SmugMugError::Request(req_err) => {
            if let Some(status) = req_err.status() {
                match status.as_u16() {
                    401 | 403 => SmugError::Auth(req_err.to_string()),
                    404 => SmugError::NotFound(req_err.to_string()),
                    429 | 503 => SmugError::Unreachable(req_err.to_string()),
                    400..=499 => SmugError::Refused(req_err.to_string()),
                    _ => SmugError::Uncertain(req_err.to_string()),
                }
            } else if err.outcome() == RequestOutcome::NeverSent {
                SmugError::Unreachable(req_err.to_string())
            } else {
                SmugError::Uncertain(req_err.to_string())
            }
        }
        SmugMugError::Uncertain(msg) => SmugError::Uncertain(msg.clone()),
        SmugMugError::ChecksumMismatch { .. }
        | SmugMugError::SizeMismatch { .. }
        | SmugMugError::ApiResponseMalformed(_)
        | SmugMugError::ResponseMissing()
        | SmugMugError::Deserialization(_)
        | SmugMugError::ApiResponseCode(_) => SmugError::Uncertain(err.to_string()),
        SmugMugError::NotAnAlbum()
        | SmugMugError::NotAFolder()
        | SmugMugError::InvalidInput(_)
        | SmugMugError::Io(_)
        | SmugMugError::UrlParsing(_)
        | SmugMugError::JsonSerialization(_) => SmugError::Refused(err.to_string()),
        SmugMugError::ClientNotFound() => SmugError::Auth("client not configured".to_string()),
    }
}

/// [`map_error`] for a file that was sent. A 503 can come from a gateway after
/// SmugMug has the whole file, so it doesn't say that nothing happened.
pub(crate) fn map_send_error(err: &SmugMugError) -> SmugError {
    let unavailable = match err {
        SmugMugError::ServiceUnavailable { .. } | SmugMugError::ApiResponse(503, _) => true,
        SmugMugError::Request(err) => err.status().is_some_and(|s| s.as_u16() == 503),
        _ => false,
    };
    match map_error(err) {
        SmugError::Unreachable(why) if unavailable => SmugError::Uncertain(why),
        mapped => mapped,
    }
}

fn classify_upload_declined(code: Option<u32>, message: &str) -> SmugError {
    let lower = message.to_ascii_lowercase();
    let detail = match code {
        Some(c) => format!("code {c}: {message}"),
        None => message.to_string(),
    };
    if matches!(code, Some(401 | 403 | 1 | 2 | 18 | 30 | 31))
        || lower.contains("unauthorized")
        || lower.contains("invalid token")
        || lower.contains("invalid oauth")
        || lower.contains("login required")
        || lower.contains("forbidden")
        || lower.contains("permission denied")
    {
        return SmugError::Auth(detail);
    }
    if matches!(code, Some(404 | 4 | 15 | 29))
        || lower.contains("not found")
        || lower.contains("does not exist")
        || lower.contains("invalid album")
        || lower.contains("invalid image")
    {
        return SmugError::NotFound(detail);
    }
    SmugError::Refused(detail)
}
