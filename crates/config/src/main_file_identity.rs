//! Which file a value of the main user `config.toml` was read from.
//!
//! The text of `sandbox.auto_review_prompt` is only put in effect when the file it came from is
//! known: the identity taken from the very descriptor the text was read through must match the
//! real path the configured path resolves to. A host can then judge the real path (not the
//! configured one) and later detect that the configured path leads somewhere else.

#[cfg(not(windows))]
use std::fs::Metadata;
use std::path::{Path, PathBuf};

// Trusted Windows reads exclude writers and renames at the OS level. Coordinate
// this process's own publications with those short-lived file handles. One gate
// also covers alternate spellings of the same path. It protects no cached data.
#[cfg(windows)]
pub(crate) static MAIN_FILE_IO: std::sync::RwLock<()> = std::sync::RwLock::new(());

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::resolve;
#[cfg(windows)]
pub(crate) use windows::{ReadId, read};

#[cfg(not(windows))]
pub(crate) type ReadId = (u64, u64);

/// The file a load read the main user configuration from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainFileIdentity {
    /// The configured path of the main file.
    pub path: PathBuf,
    /// The real path of the file whose descriptor was read.
    pub real: PathBuf,
    id: ReadId,
}

/// `(device, inode)` of an opened file, where the platform provides them.
#[cfg(unix)]
pub(crate) fn file_id(metadata: &Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

/// Without device and inode numbers no identity can be recorded, so no text is put in effect.
#[cfg(not(any(unix, windows)))]
pub(crate) fn file_id(_metadata: &Metadata) -> Option<(u64, u64)> {
    None
}

#[cfg(not(windows))]
pub(crate) fn read(path: &Path, read_id: &mut Option<ReadId>) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    *read_id = file_id(&file.metadata()?);
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

#[cfg(not(windows))]
fn resolve(path: &Path) -> Option<(PathBuf, ReadId)> {
    let real = path.canonicalize().ok()?;
    let id = file_id(&std::fs::metadata(&real).ok()?)?;
    Some((real, id))
}

impl MainFileIdentity {
    /// Records `path` only if it resolves to the file with the identity `id` (taken from the
    /// descriptor that was read). Anything that cannot be confirmed records nothing.
    pub(crate) fn bind(path: &Path, id: ReadId) -> Option<Self> {
        let (real, seen) = resolve(path)?;
        (seen == id).then(|| Self {
            path: path.to_path_buf(),
            real,
            id,
        })
    }

    /// Whether the configured path still leads to the file that was read.
    #[must_use]
    pub fn still_holds(&self) -> bool {
        resolve(&self.path).is_some_and(|(real, id)| real == self.real && id == self.id)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn id_of(path: &Path) -> (u64, u64) {
        file_id(&std::fs::metadata(path).unwrap()).unwrap()
    }

    #[test]
    fn bind_records_the_real_path_and_detects_a_swapped_link() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.toml");
        let second = dir.path().join("second.toml");
        let link = dir.path().join("config.toml");
        std::fs::write(&first, "a").unwrap();
        std::fs::write(&second, "b").unwrap();
        std::os::unix::fs::symlink(&first, &link).unwrap();

        let identity = MainFileIdentity::bind(&link, id_of(&first)).unwrap();
        assert_eq!(identity.real, first.canonicalize().unwrap());
        assert!(identity.still_holds());

        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second, &link).unwrap();
        assert!(!identity.still_holds());
    }

    #[test]
    fn bind_refuses_an_identity_that_is_not_the_resolved_file() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.toml");
        let second = dir.path().join("second.toml");
        std::fs::write(&first, "a").unwrap();
        std::fs::write(&second, "b").unwrap();
        assert!(MainFileIdentity::bind(&first, id_of(&second)).is_none());
        assert!(MainFileIdentity::bind(&dir.path().join("missing"), id_of(&first)).is_none());
    }
}
