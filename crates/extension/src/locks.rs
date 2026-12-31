//! An OS file lock that keeps other extension processes out, and in-process
//! locks per photo, so one process still sends different photos in parallel.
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
    /// Its one holder keeps the rest of this process out as well.
    alone: bool,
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
        self.hold(data_dir, false)
    }

    /// Fails while anything else in this process holds the lock, and keeps
    /// everything else out until it is dropped.
    pub(crate) fn acquire_alone(
        self: &Arc<Self>,
        data_dir: &Path,
    ) -> Result<ProcessLockGuard, String> {
        self.hold(data_dir, true)
    }

    fn hold(self: &Arc<Self>, data_dir: &Path, alone: bool) -> Result<ProcessLockGuard, String> {
        let path = data_dir.join(LOCK_FILE);
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match map.get_mut(&path) {
            Some(active) if active.alone => {
                return Err("galleries are being imported; try again when that is done".into());
            }
            Some(_) if alone => {
                return Err("photos are being sent; try again when that is done".into());
            }
            Some(active) => active.holders += 1,
            None => {
                let file = lock_file(data_dir, &path)?;
                let holders = 1;
                map.insert(
                    path.clone(),
                    ActiveLock {
                        file,
                        holders,
                        alone,
                    },
                );
            }
        }
        Ok(ProcessLockGuard {
            lock: self.clone(),
            path,
        })
    }

    /// Runs `work` if nobody holds the lock, in this process or another, and
    /// keeps everyone out meanwhile. Otherwise does nothing.
    pub(crate) fn if_unused(&self, data_dir: &Path, work: impl FnOnce()) {
        let path = data_dir.join(LOCK_FILE);
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(&path)
            && let Ok(file) = lock_file(data_dir, &path)
        {
            work();
            let _ = file.unlock();
        }
    }
}

fn lock_file(data_dir: &Path, path: &Path) -> Result<File, String> {
    std::fs::create_dir_all(data_dir)
        .map_err(|e| format!("couldn't prepare data folder for lock: {e}"))?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| format!("couldn't open lock file: {e}"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(
            "another RAWmakase SmugMug process is already using this data folder; wait for it to finish and try again"
                .into(),
        ),
        Err(TryLockError::Error(e)) => Err(format!("couldn't lock data folder: {e}")),
    }
}

/// One lock per photo UUID, held from the check for unconfirmed sends until the
/// reply is in and recorded. It covers the photo's images too, since the record
/// has one photo per image. The panel takes it to look at a send and to settle
/// one, so it never judges a send that is still on its way.
#[derive(Default)]
pub(crate) struct PhotoLocks {
    in_use: Mutex<BTreeSet<String>>,
    changed: Condvar,
}

pub(crate) struct PhotoGuard {
    locks: Arc<PhotoLocks>,
    photo_uuid: String,
}

impl Drop for PhotoGuard {
    fn drop(&mut self) {
        let mut in_use = self.locks.in_use.lock().unwrap_or_else(|e| e.into_inner());
        in_use.remove(&self.photo_uuid);
        self.locks.changed.notify_all();
    }
}

impl PhotoLocks {
    /// Waits its turn. `None` once `stop` is set.
    pub(crate) fn acquire(
        self: &Arc<Self>,
        photo_uuid: &str,
        stop: &AtomicBool,
    ) -> Option<PhotoGuard> {
        let mut in_use = self.in_use.lock().unwrap_or_else(|e| e.into_inner());
        while in_use.contains(photo_uuid) {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            in_use = self
                .changed
                .wait_timeout(in_use, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        in_use.insert(photo_uuid.to_string());
        Some(PhotoGuard {
            locks: self.clone(),
            photo_uuid: photo_uuid.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alone_means_no_one_else_in_this_process_either() {
        let folder = tempfile::tempdir().unwrap();
        let lock = Arc::new(ProcessLock::default());
        let sending = lock.acquire(folder.path()).unwrap();
        let also = lock.acquire(folder.path()).unwrap();
        assert!(lock.acquire_alone(folder.path()).is_err());
        drop(sending);
        assert!(lock.acquire_alone(folder.path()).is_err());
        drop(also);
        let importing = lock.acquire_alone(folder.path()).unwrap();
        assert!(lock.acquire(folder.path()).is_err());
        assert!(lock.acquire_alone(folder.path()).is_err());
        drop(importing);
        assert!(lock.acquire(folder.path()).is_ok());
    }
}
