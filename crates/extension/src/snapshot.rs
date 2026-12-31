//! A private copy of an exported file. It is hashed, claimed and sent, retries
//! included, so nothing that happens to the export itself can change what goes
//! out.
use md5::{Digest, Md5};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// In the plugin's data folder. Whoever uses it holds the process lock.
pub(crate) const FOLDER: &str = "sending";

/// Removed from disk when dropped.
pub(crate) struct Snapshot {
    _folder: TempDir,
    pub(crate) path: PathBuf,
    /// The export's own file name, which SmugMug is told.
    pub(crate) name: String,
    /// Lowercase hex.
    pub(crate) md5: String,
}

impl Snapshot {
    pub(crate) fn take(root: &Path, file: &Path) -> io::Result<Self> {
        let name = file.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
        let folder = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(root)?;
        let path = folder.path().join(name);
        std::fs::copy(file, &path)?;
        let mut copy = std::fs::File::open(&path)?;
        let (mut hasher, mut buf) = (Md5::new(), vec![0; 64 * 1024]);
        loop {
            match copy.read(&mut buf)? {
                0 => break,
                n => hasher.update(&buf[..n]),
            }
        }
        let md5 = hasher.finalize().into_iter().map(|b| format!("{b:02x}"));
        Ok(Self {
            md5: md5.collect(),
            name: name.to_string_lossy().into_owned(),
            path,
            _folder: folder,
        })
    }
}
