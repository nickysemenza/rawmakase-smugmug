use crate::client::{Client, MAX_RETRIES, limited};
use crate::errors::map_error;
use crate::parse::{is_valid_md5_hex, parse_image_uri, verify_image_identity};
use crate::run_cancellable;
use contract::{Saved, SmugError};
use smugmug_api::v2::{Image, RequestOutcome, SmugMugError};
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Waits before fetching an original again that wasn't the file SmugMug says it
/// holds, in units of the retry base: 5, 10, 20 and 40 seconds.
const SETTLING: [u32; 4] = [25, 50, 100, 200];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl Client {
    pub(crate) fn save_original_to(
        &self,
        image: &str,
        folder: &Path,
        stop: &AtomicBool,
    ) -> Result<Saved, SmugError> {
        for wait in SETTLING {
            if let Some(saved) = self.fetch_original(image, folder, stop)? {
                return Ok(saved);
            }
            self.runtime
                .block_on(self.pause(stop, self.retry_base_delay * wait))?;
        }
        self.fetch_original(image, folder, stop)?.ok_or_else(|| {
            SmugError::Uncertain(
                "SmugMug doesn't yet hand out the file it says it has, as happens just after an update; try again in a few minutes".into(),
            )
        })
    }

    /// Saves the original once. `None` if what came isn't the file SmugMug says
    /// it holds.
    fn fetch_original(
        &self,
        image: &str,
        folder: &Path,
        stop: &AtomicBool,
    ) -> Result<Option<Saved>, SmugError> {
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

            if img.is_video {
                return Err(SmugError::Refused(format!(
                    "image {image} is a video, not a photo"
                )));
            }
            if img.is_processing {
                return Err(SmugError::Refused(format!(
                    "image {image} is still processing on SmugMug"
                )));
            }
            if img.archived_uri.as_deref().is_none_or(str::is_empty) {
                return Err(SmugError::NotFound(format!(
                    "image {image} has no ArchivedUri"
                )));
            }
            let Some(expected_size) = img.archived_size.filter(|&s| s > 0) else {
                return Err(SmugError::Uncertain(format!(
                    "image {image} is missing a positive ArchivedSize"
                )));
            };
            let Some(raw_md5) = img.archived_md5.as_deref().filter(|m| is_valid_md5_hex(m)) else {
                return Err(SmugError::Uncertain(format!(
                    "image {image} is missing a valid 32-hex ArchivedMD5"
                )));
            };
            let expected_md5 = raw_md5.to_ascii_lowercase();

            ensure_dir_durable(folder, &mut sync_dir)
                .map_err(|err| SmugError::Refused(format!("preparing the backup folder: {err}")))?;
            let safe_name = sanitize_remote_filename(&img.file_name, &img.image_key, &img.format);

            for attempt in 0..=MAX_RETRIES {
                if stop.load(Ordering::Relaxed) {
                    return Err(SmugError::Cancelled);
                }
                let (tmp_path, std_file) = create_temp_file_in(folder)?;
                let mut guard = TempFileGuard::new(tmp_path.clone());
                let mut async_file = tokio::fs::File::from_std(std_file);

                let dl = run_cancellable(stop, async {
                    let download = img.download_archive_to_writer(&mut async_file);
                    Ok(limited(self.transfer_limit, download).await)
                })
                .await?;

                match dl {
                    Ok(downloaded) => {
                        if downloaded.bytes != expected_size || downloaded.md5 != expected_md5 {
                            return Ok(None);
                        }
                        async_file.sync_all().await.map_err(|err| {
                            SmugError::Refused(format!("syncing downloaded original: {err}"))
                        })?;
                        drop(async_file);
                        let final_path = place_unique_file(&tmp_path, folder, &safe_name)?;
                        guard.disarm();
                        return Ok(Some(Saved {
                            path: final_path,
                            md5: expected_md5,
                        }));
                    }
                    Err(err) => {
                        drop(async_file);
                        drop(guard);
                        let mapped = map_error(&err);
                        let retryable = match err {
                            SmugMugError::ChecksumMismatch { .. }
                            | SmugMugError::SizeMismatch { .. } => return Ok(None),
                            SmugMugError::Io(_) => false,
                            _ => err.outcome() == RequestOutcome::NeverSent,
                        };
                        if !retryable || attempt == MAX_RETRIES {
                            return Err(mapped);
                        }
                        self.back_off(stop, attempt, &err).await?;
                    }
                }
            }
            unreachable!("loop returns on final attempt")
        })
    }
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

fn fsync_dir(dir: &Path) -> Result<(), SmugError> {
    sync_dir(dir)
        .map_err(|err| SmugError::Refused(format!("syncing folder {}: {err}", dir.display())))
}

/// Makes sure `folder` exists and its name is on disk. It syncs the parent on
/// every use, since an earlier try may have made the folder and then failed to
/// sync. A folder is only made once its parent's own name is synced, so one
/// that exists needs no look further up.
fn ensure_dir_durable(
    folder: &Path,
    sync: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let parent = folder.parent().filter(|p| !p.as_os_str().is_empty());
    if !folder.is_dir() {
        if let Some(parent) = parent {
            ensure_dir_durable(parent, sync)?;
        }
        match fs::create_dir(folder) {
            Err(err) if err.kind() != io::ErrorKind::AlreadyExists => return Err(err),
            _ => {}
        }
    }
    parent.map_or(Ok(()), sync)
}

fn create_temp_file_in(folder: &Path) -> Result<(PathBuf, fs::File), SmugError> {
    let pid = std::process::id();
    for _ in 0..1024 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = folder.join(format!(".smugmug-download-{pid}-{seq}.tmp"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(SmugError::Refused(format!(
                    "creating temporary download file: {err}"
                )));
            }
        }
    }
    Err(SmugError::Refused(
        "could not allocate a unique temporary file".to_string(),
    ))
}

fn place_unique_file(tmp: &Path, folder: &Path, file_name: &str) -> Result<PathBuf, SmugError> {
    place_unique_file_with(tmp, folder, file_name, |src, dst| fs::hard_link(src, dst))
}

fn place_unique_file_with<F>(
    tmp: &Path,
    folder: &Path,
    file_name: &str,
    mut link_fn: F,
) -> Result<PathBuf, SmugError>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let (stem, ext) = split_stem_ext(file_name);
    for idx in 0..10_000u32 {
        let candidate_name = if idx == 0 {
            file_name.to_string()
        } else if ext.is_empty() {
            format!("{stem}-{idx}")
        } else {
            format!("{stem}-{idx}.{ext}")
        };
        let candidate = folder.join(&candidate_name);
        // `hard_link` fails atomically with AlreadyExists instead of overwriting an existing file.
        match link_fn(tmp, &candidate) {
            Ok(()) => {
                fsync_dir(folder)?;
                let _ = fs::remove_file(tmp);
                fsync_dir(folder)?;
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                return Err(SmugError::Refused(format!(
                    "backup folder {} is on a filesystem without hard links; cannot place backup atomically without risking overwrite",
                    folder.display()
                )));
            }
            Err(err) => {
                return Err(SmugError::Refused(format!(
                    "placing downloaded original: {err}"
                )));
            }
        }
    }
    Err(SmugError::Refused(
        "could not choose a unique destination filename".to_string(),
    ))
}

fn split_stem_ext(file_name: &str) -> (&str, &str) {
    match file_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => (stem, ext),
        _ => (file_name, ""),
    }
}

/// Sanitizes a remote SmugMug `FileName` into a single safe local file name component.
pub(crate) fn sanitize_remote_filename(remote_name: &str, image_key: &str, format: &str) -> String {
    let tail = remote_name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = tail
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\' && *c != '\0')
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.');

    let is_safe_single = !trimmed.is_empty() && trimmed != "." && trimmed != ".." && {
        let mut comps = Path::new(trimmed).components();
        matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
    };

    if is_safe_single {
        return trimmed.to_string();
    }

    let safe_key: String = image_key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let safe_key = if safe_key.is_empty() {
        "image".to_string()
    } else {
        safe_key
    };
    let safe_ext: String = format
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if safe_ext.is_empty() {
        format!("{safe_key}.bin")
    } else {
        format!("{safe_key}.{safe_ext}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_untrusted_remote_filenames() {
        assert_eq!(
            sanitize_remote_filename("../../etc/passwd", "K1", "JPG"),
            "passwd"
        );
        assert_eq!(
            sanitize_remote_filename("..\\..\\secret\\photo.jpg", "K1", "JPG"),
            "photo.jpg"
        );
        assert_eq!(sanitize_remote_filename("..", "K1", "JPG"), "K1.jpg");
        assert_eq!(sanitize_remote_filename("/../../", "K1", "PNG"), "K1.png");
        assert_eq!(sanitize_remote_filename(".hidden", "K1", "JPG"), "hidden");
        assert_eq!(sanitize_remote_filename("", "K1", ""), "K1.bin");
    }

    #[test]
    fn backup_placement_refuses_when_hard_links_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("photo.jpg");
        fs::write(&existing, b"keep-me").unwrap();
        let tmp = dir.path().join(".tmp-file");
        fs::write(&tmp, b"new-data").unwrap();

        let err = place_unique_file_with(&tmp, dir.path(), "photo.jpg", |_, _| {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no hard links on this fs",
            ))
        })
        .unwrap_err();
        assert!(matches!(err, SmugError::Refused(_)), "{err:?}");
        assert_eq!(fs::read(&existing).unwrap(), b"keep-me");
        assert!(!dir.path().join("photo-1.jpg").exists());
    }

    #[test]
    fn a_failed_folder_sync_is_tried_again() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let originals = data.join("originals");
        let run = |fail_at: Option<&Path>| {
            let mut synced = Vec::new();
            let done = ensure_dir_durable(&originals, &mut |dir| {
                if fail_at == Some(dir) {
                    return Err(io::Error::other("sync failed"));
                }
                synced.push(dir.to_path_buf());
                Ok(())
            });
            (done.is_ok(), synced)
        };

        // Whichever sync fails, the next try does it before saying yes.
        for parent in [root.path(), &data] {
            assert!(!run(Some(parent)).0);
            let (ok, synced) = run(None);
            assert!(ok && synced.contains(&parent.to_path_buf()), "{synced:?}");
            fs::remove_dir(&originals).unwrap();
        }
        assert!(run(None).0);
        // And every later use syncs the parent once more.
        assert_eq!(run(None), (true, vec![data.clone()]));
    }
}
