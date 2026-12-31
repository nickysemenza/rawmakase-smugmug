//! Settling an unsettled send against SmugMug, shared by delivery and panel.
use contract::{Ledger, SendKind, Sending, SmugError, SmugMug};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// How long an unconfirmed send waits before it may be abandoned when absent.
pub(crate) const WAIT_SECS: i64 = 30 * 60;

/// Clock returning Unix timestamp in seconds.
pub(crate) type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub(crate) fn system_clock() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug)]
pub(crate) enum SettleOutcome {
    /// Confirmed on SmugMug and marked finished in the ledger.
    Finished,
    /// Confirmed absent (or timed out after 30 minutes) and abandoned.
    Abandoned,
    /// Still within the 30-minute window or still processing on SmugMug.
    Waiting { message: String },
    /// Multiple matching images found in the gallery; left unsettled.
    Ambiguous { message: String },
    /// SmugMug returned an error; send left unsettled.
    SmugError(SmugError),
    /// Ledger write failed; send left unsettled.
    LedgerError(String),
}

/// Formats a Unix timestamp as local `HH:MM` (falling back to UTC if out of range).
pub(crate) fn format_hhmm(unix_secs: i64) -> String {
    if let Ok(ts) = jiff::Timestamp::from_second(unix_secs) {
        let z = jiff::ZonedDateTime::new(ts, jiff::tz::TimeZone::system());
        return format!("{:02}:{:02}", z.hour(), z.minute());
    }
    let secs = unix_secs.rem_euclid(86_400);
    format!("{:02}:{:02}", secs / 3600, (secs % 3600) / 60)
}

fn waiting_message(now_secs: i64, retry_at: i64, processing: bool) -> String {
    if now_secs < retry_at {
        format!(
            "an earlier send isn't confirmed yet, try again after {}",
            format_hhmm(retry_at)
        )
    } else if processing {
        "an earlier send isn't confirmed yet, SmugMug is still processing it".into()
    } else {
        format!(
            "an earlier send isn't confirmed yet, try again after {}",
            format_hhmm(retry_at)
        )
    }
}

/// Checks one unsettled send against SmugMug and finishes or abandons it when
/// safe, leaving it unsettled otherwise.
pub(crate) fn settle_one(
    sending: &Sending,
    client: &dyn SmugMug,
    ledger: &dyn Ledger,
    now_secs: i64,
    gallery_name: Option<&str>,
    stop: &AtomicBool,
) -> SettleOutcome {
    let retry_at = sending.started.saturating_add(WAIT_SECS);
    let old_enough = now_secs >= retry_at;

    match &sending.what {
        SendKind::Replace { image, .. } => match client.held(image, stop) {
            Ok(held) if held.processing => SettleOutcome::Waiting {
                message: waiting_message(now_secs, retry_at, true),
            },
            Ok(held) if held.md5.eq_ignore_ascii_case(&sending.file_md5) => {
                match ledger.finish_replacement(sending.id) {
                    Ok(()) => SettleOutcome::Finished,
                    Err(e) => SettleOutcome::LedgerError(format!(
                        "couldn't record confirmed replacement: {e}"
                    )),
                }
            }
            Ok(_) => {
                if old_enough {
                    match ledger.abandon(sending.id) {
                        Ok(()) => SettleOutcome::Abandoned,
                        Err(e) => SettleOutcome::LedgerError(format!(
                            "couldn't abandon unconfirmed replacement: {e}"
                        )),
                    }
                } else {
                    SettleOutcome::Waiting {
                        message: waiting_message(now_secs, retry_at, false),
                    }
                }
            }
            Err(SmugError::NotFound(_)) => match ledger.abandon(sending.id) {
                Ok(()) => SettleOutcome::Abandoned,
                Err(e) => SettleOutcome::LedgerError(format!(
                    "couldn't abandon replacement for missing image: {e}"
                )),
            },
            Err(err) => SettleOutcome::SmugError(err),
        },
        SendKind::Upload { album } => match client.find(album, &sending.file_md5, stop) {
            Ok(images) if images.len() == 1 => match ledger.finish_upload(sending.id, &images[0]) {
                Ok(()) => SettleOutcome::Finished,
                Err(e) => {
                    SettleOutcome::LedgerError(format!("couldn't record confirmed upload: {e}"))
                }
            },
            Ok(images) if images.is_empty() => {
                if old_enough {
                    match ledger.abandon(sending.id) {
                        Ok(()) => SettleOutcome::Abandoned,
                        Err(e) => SettleOutcome::LedgerError(format!(
                            "couldn't abandon unconfirmed upload: {e}"
                        )),
                    }
                } else {
                    SettleOutcome::Waiting {
                        message: waiting_message(now_secs, retry_at, false),
                    }
                }
            }
            Ok(_) => {
                let gallery = gallery_name.unwrap_or(album);
                SettleOutcome::Ambiguous {
                    message: format!(
                        "more than one matching photo in {gallery}, check the gallery"
                    ),
                }
            }
            Err(err) => SettleOutcome::SmugError(err),
        },
    }
}
