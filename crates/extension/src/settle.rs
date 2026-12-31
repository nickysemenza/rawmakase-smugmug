//! Settling an unsettled send against SmugMug using positive evidence only.
//!
//! Uploads are never abandoned automatically, however old; replacements are
//! abandoned automatically only when SmugMug is not processing, at least 30
//! minutes have passed, AND SmugMug still holds the exact backed-up MD5.
use contract::{FoundImage, Ledger, SendKind, Sending, SmugError, SmugMug};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// How long an unconfirmed replacement waits before matching-backup-MD5 auto-abandon.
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
    /// Proven untouched (replacement holding backup MD5 after 30 min) and abandoned.
    Abandoned,
    /// Still within the 30-minute window, still processing, or unconfirmed upload.
    Waiting { message: String },
    /// Multiple unowned matches in the gallery; left unsettled for the person.
    Ambiguous { message: String },
    /// SmugMug returned an error; send left unsettled (caller warns it is unconfirmed).
    SmugError(SmugError),
    /// Ledger read/write failed; send left unsettled.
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
        "unconfirmed earlier send, SmugMug is still processing it".into()
    } else {
        format!(
            "an earlier send isn't confirmed yet, try again after {}",
            format_hhmm(retry_at)
        )
    }
}

/// Checks one unsettled send against SmugMug and settles it only on positive
/// evidence, leaving it unsettled otherwise.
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
        SendKind::Replace { image, backup } => match client.held(image, stop) {
            Ok(held) if held.processing => SettleOutcome::Waiting {
                message: waiting_message(now_secs, retry_at, true),
            },
            Ok(held) if held.md5.eq_ignore_ascii_case(&sending.file_md5) => {
                match ledger.finish_replacement(sending.id) {
                    Ok(()) => SettleOutcome::Finished,
                    Err(e) => SettleOutcome::LedgerError(format!(
                        "unconfirmed, replaced but failed to record in ledger: {e}"
                    )),
                }
            }
            Ok(held) if held.md5.eq_ignore_ascii_case(&backup.md5) => {
                if old_enough {
                    match ledger.abandon(sending.id) {
                        Ok(()) => SettleOutcome::Abandoned,
                        Err(e) => SettleOutcome::LedgerError(format!(
                            "unconfirmed earlier replacement, couldn't abandon in ledger: {e}"
                        )),
                    }
                } else {
                    SettleOutcome::Waiting {
                        message: waiting_message(now_secs, retry_at, false),
                    }
                }
            }
            Ok(_) => SettleOutcome::Waiting {
                message: "unconfirmed earlier replacement, SmugMug holds a different version — check the gallery before sending again".into(),
            },
            Err(SmugError::NotFound(_)) => SettleOutcome::Waiting {
                message: "unconfirmed earlier replacement, photo not found on SmugMug — check the gallery before sending again".into(),
            },
            Err(err) => SettleOutcome::SmugError(err),
        },
        SendKind::Upload { album } => match client.find(album, &sending.file_md5, stop) {
            Ok(found) => settle_upload_matches(sending, album, found, ledger, gallery_name),
            Err(err) => SettleOutcome::SmugError(err),
        },
    }
}

fn settle_upload_matches(
    sending: &Sending,
    album: &str,
    found: Vec<FoundImage>,
    ledger: &dyn Ledger,
    gallery_name: Option<&str>,
) -> SettleOutcome {
    let gallery = gallery_name.unwrap_or(album);

    // Filter out images already recorded for another photo or another album;
    // such matches prove nothing about this upload.
    let mut unowned: Vec<FoundImage> = Vec::new();
    for entry in found {
        match ledger.copy_of_image(&entry.image.uri) {
            Ok(Some(copy)) if copy.photo_uuid != sending.photo_uuid || copy.album != album => {
                continue;
            }
            Ok(_) => unowned.push(entry),
            Err(e) => {
                return SettleOutcome::LedgerError(format!(
                    "unconfirmed earlier upload, couldn't check ledger: {e}"
                ));
            }
        }
    }

    // A match that is still processing proves nothing.
    if unowned.iter().any(|c| c.processing) {
        return SettleOutcome::Waiting {
            message: format!(
                "unconfirmed earlier upload, SmugMug is still processing a match in {gallery}"
            ),
        };
    }

    if unowned.len() == 1 {
        return match ledger.finish_upload(sending.id, &unowned[0].image) {
            Ok(()) => SettleOutcome::Finished,
            Err(e) => SettleOutcome::LedgerError(format!(
                "unconfirmed, uploaded but failed to record in ledger — check the gallery ({gallery}): {e}"
            )),
        };
    }

    if unowned.is_empty() {
        // Never abandon an upload automatically, however old.
        return SettleOutcome::Waiting {
            message: format!(
                "unconfirmed earlier upload, not found in {gallery} — check the gallery and clear it in Preferences if it didn't arrive"
            ),
        };
    }

    SettleOutcome::Ambiguous {
        message: format!(
            "unconfirmed earlier upload, more than one matching photo — check the gallery ({gallery})"
        ),
    }
}
