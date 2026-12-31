//! Opening and validating external Lightroom and RAWmakase SQLite catalogs read-only.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use contract::{CatalogBusy, LedgerError};
use rusqlite::{Connection, ErrorCode, OpenFlags};

use crate::err;

const CATALOG_BUSY_TIMEOUT: Duration = Duration::from_millis(500);
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockMode {
    Wait,
    /// Return `CatalogBusy` immediately instead of waiting on SQLite locks or
    /// active sidecar journals (for checks inside ledger write transactions).
    NoWait,
}

fn check_sqlite_header(path: &Path, app_name: &str) -> Result<bool, LedgerError> {
    let meta = fs::metadata(path).map_err(|e| {
        err(format!(
            "cannot open {app_name} catalog {}: {e}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(err(format!(
            "{app_name} catalog path is not a file: {}",
            path.display()
        )));
    }

    let mut header = [0u8; 20];
    let mut file = File::open(path).map_err(|e| {
        err(format!(
            "cannot read {app_name} catalog {}: {e}",
            path.display()
        ))
    })?;
    file.read_exact(&mut header).map_err(|_| {
        err(format!(
            "{app_name} catalog is not a valid SQLite database: {}",
            path.display()
        ))
    })?;
    if &header[..16] != SQLITE_MAGIC {
        return Err(err(format!(
            "{app_name} catalog is not a SQLite database: {}",
            path.display()
        )));
    }
    Ok(header[18] == 2 || header[19] == 2)
}

fn check_sidecars(path: &Path, app_name: &str, mode: LockMode) -> Result<bool, LedgerError> {
    if file_is_nonempty(&sidecar_path(path, "-journal")) {
        if mode == LockMode::NoWait {
            return Err(Box::new(CatalogBusy));
        }
        return Err(err(format!(
            "cannot safely read {app_name} catalog read-only while an active journal file exists; \
             close {app_name} and try again"
        )));
    }

    let wal_nonempty = file_is_nonempty(&sidecar_path(path, "-wal"));
    if wal_nonempty && !sidecar_path(path, "-shm").exists() {
        if mode == LockMode::NoWait {
            return Err(Box::new(CatalogBusy));
        }
        return Err(err(format!(
            "cannot safely read {app_name} catalog read-only because an uncheckpointed WAL file \
             exists without a WAL index; close {app_name} and try again"
        )));
    }
    Ok(wal_nonempty)
}

pub(crate) fn open_readonly(
    path: &Path,
    app_name: &str,
    mode: LockMode,
) -> Result<Connection, LedgerError> {
    let is_wal_header = check_sqlite_header(path, app_name)?;
    let wal_nonempty = check_sidecars(path, app_name, mode)?;
    let uri = sqlite_readonly_uri(path, is_wal_header && !wal_nonempty)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    let to_err = |e| map_err(e, app_name, mode);
    let conn = Connection::open_with_flags(&uri, flags).map_err(to_err)?;
    let timeout = match mode {
        LockMode::NoWait => Duration::ZERO,
        LockMode::Wait => CATALOG_BUSY_TIMEOUT,
    };
    conn.busy_timeout(timeout).map_err(to_err)?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(to_err)?;
    let _: i64 = conn
        .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
        .map_err(to_err)?;

    Ok(conn)
}

fn sqlite_readonly_uri(path: &Path, immutable: bool) -> Result<String, LedgerError> {
    let abs: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let raw = abs
        .to_str()
        .ok_or_else(|| err("catalog path is not valid UTF-8"))?;

    let mut encoded = String::with_capacity(raw.len() + 32);
    encoded.push_str("file:");
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            other => encoded.push(other),
        }
    }
    if immutable {
        encoded.push_str("?mode=ro&immutable=1");
    } else {
        encoded.push_str("?mode=ro");
    }
    Ok(encoded)
}

pub(crate) fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

fn file_is_nonempty(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false)
}

pub(crate) fn map_err(e: rusqlite::Error, app_name: &str, mode: LockMode) -> LedgerError {
    if let rusqlite::Error::SqliteFailure(ffi_err, _) = &e {
        if mode == LockMode::NoWait
            && matches!(
                ffi_err.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            )
        {
            return Box::new(CatalogBusy);
        }
        if matches!(
            ffi_err.code,
            ErrorCode::DatabaseBusy
                | ErrorCode::DatabaseLocked
                | ErrorCode::ReadOnly
                | ErrorCode::CannotOpen
                | ErrorCode::FileLockingProtocolFailed
        ) {
            return err(format!(
                "cannot safely read {app_name} catalog read-only ({e}); close {app_name} and try again"
            ));
        }
    }
    err(format!("error reading {app_name} catalog: {e}"))
}

fn table_names(
    conn: &Connection,
    app_name: &str,
    mode: LockMode,
) -> Result<HashSet<String>, LedgerError> {
    let to_err = |e| map_err(e, app_name, mode);
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type IN ('table', 'view')")
        .map_err(to_err)?;
    stmt.query_map([], |r| r.get::<_, String>(0))
        .map_err(to_err)?
        .collect::<Result<_, _>>()
        .map_err(to_err)
}

pub(crate) fn validate_lightroom(conn: &Connection) -> Result<(), LedgerError> {
    let tables = table_names(conn, "Lightroom", LockMode::Wait)?;
    let required = [
        "AgRemotePhoto",
        "AgLibraryPublishedCollection",
        "Adobe_images",
        "AgLibraryFile",
        "AgLibraryFolder",
        "AgLibraryRootFolder",
    ];
    let missing: Vec<&str> = required
        .into_iter()
        .filter(|name| !tables.contains(*name))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    if tables.contains("photos") && (tables.contains("photo_uuids") || tables.contains("sources")) {
        return Err(err(format!(
            "expected a Lightroom catalog, but this looks like a RAWmakase catalog \
             (missing Lightroom tables: {})",
            missing.join(", ")
        )));
    }
    Err(err(format!(
        "not a valid Lightroom catalog: missing required table(s): {}",
        missing.join(", ")
    )))
}

pub(crate) fn validate_rawmakase(conn: &Connection, mode: LockMode) -> Result<(), LedgerError> {
    let tables = table_names(conn, "RAWmakase", mode)?;
    let has_photos = tables.contains("photos");
    let has_uuids = tables.contains("photo_uuids");
    if has_photos && has_uuids {
        return Ok(());
    }
    if !has_photos && tables.contains("Adobe_images") {
        return Err(err(
            "expected a RAWmakase catalog, but this looks like a Lightroom catalog \
             (missing RAWmakase tables: photos, photo_uuids)",
        ));
    }
    if has_photos && !has_uuids {
        return Err(err(
            "RAWmakase catalog is missing the photo_uuids table (required to match photos to plugin UUIDs)",
        ));
    }
    let mut missing = Vec::new();
    if !has_photos {
        missing.push("photos");
    }
    if !has_uuids {
        missing.push("photo_uuids");
    }
    Err(err(format!(
        "not a valid RAWmakase catalog: missing required table(s): {}",
        missing.join(", ")
    )))
}
