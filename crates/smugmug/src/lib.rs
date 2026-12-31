//! Blocking SmugMug API v2 client and OAuth 1.0a sign-in implementing `contract::SmugMug`.

mod client;
mod create;
mod errors;
mod listing;
mod original;
mod parse;
mod signin;
mod upload;

pub use client::{Client, Endpoints};
pub use signin::SignIn;

use contract::SmugError;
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
