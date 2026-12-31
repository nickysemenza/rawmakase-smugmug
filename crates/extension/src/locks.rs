//! Cross-process exclusive OS file lock and in-process keyed locks so two
//! extension processes can never interleave while one process keeps parallel
//! sends to different images/photos.
use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const LOCK_FILE: &str = "smugmug.lock";

/// Reference-counted exclusive OS lock per data folder. Held once per process
/// so multiple threads inside one process run in parallel while other processes
/// are immediately refused instead of blocking indefinitely.
#[derive(Default)]
pub(crate) struct ProcessLock {
    inner: Mutex<HashMap<PathBuf, ActiveLock>>,
}

struct ActiveLock {
    file: File,
    holders: usize,
}

pub(crate) struct ProcessLockGuard {
    lock: Arc<ProcessLock>,
    path: PathBuf,
}

impl Drop for ProcessLockGuard {
    fn drop(&mut self) {
        let mut map = self.lock.inner.lock().unwrap_or_else(|e| e.into_inner());
        let release = match map.get_mut(&self.path) {
            Some(active) if active.holders > 1 => {
                active.holders -= 1;
                false
            }
            Some(_) => true,
            None => false,
        };
        if release && let Some(active) = map.remove(&self.path) {
            let _ = active.file.unlock();
        }
    }
}

impl ProcessLock {
    pub(crate) fn acquire(self: &Arc<Self>, data_dir: &Path) -> Result<ProcessLockGuard, String> {
        let path = data_dir.join(LOCK_FILE);
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = map.get_mut(&path) {
            active.holders += 1;
            return Ok(ProcessLockGuard {
                lock: self.clone(),
                path,
            });
        }

        if let Err(e) = std::fs::create_dir_all(data_dir) {
            return Err(format!("couldn't prepare data folder for lock: {e}"));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("couldn't open lock file: {e}"))?;

        match file.try_lock() {
            Ok(()) => {
                map.insert(path.clone(), ActiveLock { file, holders: 1 });
                Ok(ProcessLockGuard {
                    lock: self.clone(),
                    path,
                })
            }
            Err(TryLockError::WouldBlock) => Err(
                "another RAWmakase SmugMug process is already using this data folder; wait for it to finish and try again"
                    .into(),
            ),
            Err(TryLockError::Error(e)) => Err(format!("couldn't lock data folder: {e}")),
        }
    }
}

/// Key for in-process mutual exclusion on an image URI or a photo+album pair.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LockKey {
    Image(String),
    PhotoAlbum(String, String),
}

/// Serializes in-process work targeting the same remote image URI or the same
/// `(photo_uuid, album_uri)` pair.
#[derive(Default)]
pub(crate) struct KeyedLocks {
    in_use: Mutex<BTreeSet<LockKey>>,
    changed: Condvar,
}

pub(crate) struct KeyGuard {
    locks: Arc<KeyedLocks>,
    key: LockKey,
}

impl Drop for KeyGuard {
    fn drop(&mut self) {
        let mut in_use = self.locks.in_use.lock().unwrap_or_else(|e| e.into_inner());
        in_use.remove(&self.key);
        self.locks.changed.notify_all();
    }
}

impl KeyedLocks {
    pub(crate) fn acquire(self: &Arc<Self>, key: LockKey, stop: &AtomicBool) -> Option<KeyGuard> {
        let mut in_use = self.in_use.lock().unwrap_or_else(|e| e.into_inner());
        while in_use.contains(&key) {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            in_use = self
                .changed
                .wait_timeout(in_use, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        in_use.insert(key.clone());
        Some(KeyGuard {
            locks: self.clone(),
            key,
        })
    }
}
