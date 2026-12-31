//! Verified SQLite copies taken before upgrades and once per UTC day.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use contract::LedgerError;
use rusqlite::Connection;
use rusqlite::backup::Backup;

use crate::err;

const BACKUP_PAGES_PER_STEP: i32 = 100;
const BACKUP_PAUSE: Duration = Duration::from_millis(5);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Removes a temporary copy and any SQLite sidecars if the operation fails.
struct TempGuard {
    path: PathBuf,
    armed: bool,
}

impl TempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.armed {
            remove_with_sidecars(&self.path);
        }
    }
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

fn remove_with_sidecars(path: &Path) {
    let _ = fs::remove_file(path);
    for suffix in ["-wal", "-shm", "-journal"] {
        let _ = fs::remove_file(sidecar_path(path, suffix));
    }
}

fn create_temp_file(dir: &Path, prefix: &str) -> Result<PathBuf, LedgerError> {
    let pid = std::process::id();
    for _ in 0..1024 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".{prefix}.tmp-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return Ok(candidate),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Box::new(e)),
        }
    }
    Err(err("could not allocate a temporary backup file name"))
}

/// Copies `src` into `dest` via SQLite's online backup API and verifies the
/// result is a self-contained, intact database.
fn write_verified_backup(
    src: &Connection,
    dest: &Path,
    expected_version: Option<u32>,
) -> Result<(), LedgerError> {
    let mut dst = Connection::open(dest)?;
    {
        let backup = Backup::new(src, &mut dst)?;
        backup.run_to_completion(BACKUP_PAGES_PER_STEP, BACKUP_PAUSE, None)?;
    }

    // Leave the backup as a single self-contained file without WAL sidecars.
    dst.execute_batch("PRAGMA journal_mode = DELETE;")?;

    let check: String = dst.pragma_query_value(None, "integrity_check", |r| r.get(0))?;
    if !check.eq_ignore_ascii_case("ok") {
        return Err(err(format!("backup integrity check failed: {check}")));
    }

    if let Some(expected) = expected_version {
        let got: u32 = dst.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if got != expected {
            return Err(err(format!(
                "backup user_version mismatch: expected {expected}, got {got}"
            )));
        }
    }

    dst.close().map_err(|(_, e)| e)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let _ = fs::remove_file(sidecar_path(dest, suffix));
    }
    File::open(dest)?.sync_all()?;
    Ok(())
}

/// Saves a verified copy of `src` beside `db_path` as
/// `<stem>-v<old_version>.sqlite` (or `<stem>-v<old_version>-N.sqlite` if that
/// name is already taken) without overwriting any existing file.
pub(crate) fn save_pre_upgrade_copy(
    src: &Connection,
    db_path: &Path,
    old_version: u32,
) -> Result<PathBuf, LedgerError> {
    let dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = db_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("ledger");

    let base_prefix = format!("{stem}-v{old_version}.sqlite");
    let tmp = create_temp_file(dir, &base_prefix)?;
    let mut guard = TempGuard::new(tmp.clone());

    write_verified_backup(src, &tmp, Some(old_version))?;

    for attempt in 1u64..=10_000 {
        let name = if attempt == 1 {
            format!("{stem}-v{old_version}.sqlite")
        } else {
            format!("{stem}-v{old_version}-{attempt}.sqlite")
        };
        let target = dir.join(name);
        match fs::hard_link(&tmp, &target) {
            Ok(()) => {
                let _ = fs::remove_file(&tmp);
                guard.disarm();
                // The upgrade follows, so the copy's name has to last too.
                File::open(dir)?.sync_all()?;
                return Ok(target);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Box::new(e)),
        }
    }

    Err(err(format!(
        "could not find a free pre-upgrade copy name for {stem}-v{old_version}.sqlite"
    )))
}

/// Today's UTC daily backup file name: `published-YYYY-MM-DD.sqlite`.
pub(crate) fn today_daily_name() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (year, month, day) = utc_ymd(secs);
    format!("published-{year:04}-{month:02}-{day:02}.sqlite")
}

/// Writes `published-YYYY-MM-DD.sqlite` into `folder` via the backup API, a
/// temporary file and a rename, then prunes older daily copies beyond `keep`.
/// Does nothing if today's copy is already there.
pub(crate) fn write_daily_copy(
    src: &Connection,
    folder: &Path,
    today_name: &str,
    keep: usize,
) -> Result<(), LedgerError> {
    fs::create_dir_all(folder)?;
    let target = folder.join(today_name);
    if target.try_exists()? {
        return Ok(());
    }

    if keep == 0 {
        prune_daily(folder, 0)?;
        return Ok(());
    }

    let tmp = create_temp_file(folder, today_name)?;
    let mut guard = TempGuard::new(tmp.clone());

    write_verified_backup(src, &tmp, None)?;

    fs::rename(&tmp, &target)?;
    guard.disarm();
    if let Ok(d) = File::open(folder) {
        let _ = d.sync_all();
    }

    prune_daily(folder, keep)?;
    Ok(())
}

fn prune_daily(folder: &Path, keep: usize) -> Result<(), LedgerError> {
    let mut names: Vec<String> = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if is_daily_backup_name(&name) {
            names.push(name);
        }
    }
    names.sort();
    let excess = names.len().saturating_sub(keep);
    for old in &names[..excess] {
        match fs::remove_file(folder.join(old)) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(Box::new(e)),
        }
    }
    Ok(())
}

/// Civil `(year, month, day)` in UTC from Unix seconds (Howard Hinnant's formula).
fn utc_ymd(secs: i64) -> (i64, u32, u32) {
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

fn is_daily_backup_name(name: &str) -> bool {
    let Some(date) = name
        .strip_prefix("published-")
        .and_then(|s| s.strip_suffix(".sqlite"))
    else {
        return false;
    };
    let bytes = date.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !date[0..4].bytes().all(|b| b.is_ascii_digit())
        || !date[5..7].bytes().all(|b| b.is_ascii_digit())
        || !date[8..10].bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let Ok(year) = date[0..4].parse::<i32>() else {
        return false;
    };
    let Ok(month) = date[5..7].parse::<u32>() else {
        return false;
    };
    let Ok(day) = date[8..10].parse::<u32>() else {
        return false;
    };
    is_valid_ymd(year, month, day)
}

fn is_valid_ymd(year: i32, month: u32, day: u32) -> bool {
    if !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => unreachable!(),
    };
    day <= max_day
}

#[cfg(test)]
mod tests {
    use super::{is_daily_backup_name, utc_ymd};

    #[test]
    fn utc_ymd_handles_epoch_leap_days_and_year_boundaries() {
        assert_eq!(utc_ymd(0), (1970, 1, 1));
        assert_eq!(utc_ymd(951_782_400), (2000, 2, 29));
        assert_eq!(utc_ymd(1_709_164_800), (2024, 2, 29));
        assert_eq!(utc_ymd(1_709_251_199), (2024, 2, 29));
        assert_eq!(utc_ymd(1_709_251_200), (2024, 3, 1));
        assert_eq!(utc_ymd(1_798_588_800), (2026, 12, 30));
        assert_eq!(utc_ymd(1_798_761_600), (2027, 1, 1));
    }

    #[test]
    fn daily_backup_name_matching_is_strict() {
        assert!(is_daily_backup_name("published-2026-12-30.sqlite"));
        assert!(is_daily_backup_name("published-2024-02-29.sqlite"));
        assert!(!is_daily_backup_name("published-2025-02-29.sqlite"));
        assert!(!is_daily_backup_name("published-2026-13-01.sqlite"));
        assert!(!is_daily_backup_name("published-2026-00-10.sqlite"));
        assert!(!is_daily_backup_name("published-v4.sqlite"));
        assert!(!is_daily_backup_name("published-2026-12-30-2.sqlite"));
        assert!(!is_daily_backup_name("other-2026-12-30.sqlite"));
        assert!(!is_daily_backup_name("published-2026-1-1.sqlite"));
    }
}
