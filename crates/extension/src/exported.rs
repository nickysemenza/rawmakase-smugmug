//! Deletes exported files once SmugMug has them, for Delete after upload.
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// An exported file as the app handed it over.
pub(crate) struct Exported {
    path: PathBuf,
    /// `None` if it wasn't a plain file, so it stays.
    stamp: Option<Stamp>,
}

/// What tells whether a file is still the one the export wrote.
#[derive(PartialEq)]
struct Stamp {
    device: u64,
    inode: u64,
    length: u64,
    modified: SystemTime,
}

impl Stamp {
    /// `None` for what isn't a file, a link among them.
    fn of(path: &Path) -> Option<Self> {
        let file = std::fs::symlink_metadata(path).ok()?;
        file.is_file().then_some(Self {
            device: file.dev(),
            inode: file.ino(),
            length: file.len(),
            modified: file.modified().ok()?,
        })
    }
}

impl Exported {
    pub(crate) fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            stamp: Stamp::of(path),
        }
    }

    fn delete(&self) -> Result<(), String> {
        if self.stamp.is_none() || Stamp::of(&self.path) != self.stamp {
            return Err("it changed since".into());
        }
        std::fs::remove_file(&self.path).map_err(|e| e.to_string())
    }
}

/// Deletes those of `files` that were `sent`, until `stopped`. Answers what to
/// say of the sent ones that stay.
pub(crate) fn clean_up(
    files: &BTreeMap<u32, Exported>,
    sent: impl Fn(u32) -> bool,
    stopped: impl Fn() -> bool,
) -> Option<String> {
    let mut kept = 0;
    let mut first = None;
    for (_, file) in files.iter().filter(|(index, _)| sent(**index)) {
        let deleted = match stopped() {
            true => Err("stopped".into()),
            false => file.delete(),
        };
        if let Err(why) = deleted {
            kept += 1;
            let name = file.path.file_name().unwrap_or_default().to_string_lossy();
            first.get_or_insert_with(|| format!("{name}: {why}"));
        }
    }
    first.map(|first| match kept {
        1 => format!("1 exported file wasn't deleted ({first})"),
        n => format!("{n} exported files weren't deleted ({first})"),
    })
}
