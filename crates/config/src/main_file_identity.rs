//! Which file a value of the main user `config.toml` was read from.
//!
//! The text of `sandbox.auto_review_prompt` is only put in effect when the file it came from is
//! known: the identity taken from the very descriptor the text was read through must match the
//! real path the configured path resolves to. A host can then judge the real path (not the
//! configured one) and later detect that the configured path leads somewhere else.

use std::fs::Metadata;
use std::path::{Path, PathBuf};

/// The file a load read the main user configuration from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainFileIdentity {
    /// The configured path of the main file.
    pub path: PathBuf,
    /// The real path of the file whose descriptor was read.
    pub real: PathBuf,
    dev: u64,
    ino: u64,
}

/// `(device, inode)` of an opened file, where the platform provides them.
#[cfg(unix)]
pub(crate) fn file_id(metadata: &Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

/// Without device and inode numbers no identity can be recorded, so no text is put in effect.
#[cfg(not(unix))]
pub(crate) fn file_id(_metadata: &Metadata) -> Option<(u64, u64)> {
    None
}

impl MainFileIdentity {
    /// Records `path` only if it resolves to the file with the identity `id` (taken from the
    /// descriptor that was read). Anything that cannot be confirmed records nothing.
    pub(crate) fn bind(path: &Path, id: (u64, u64)) -> Option<Self> {
        let real = path.canonicalize().ok()?;
        let seen = file_id(&std::fs::metadata(&real).ok()?)?;
        (seen == id).then(|| Self {
            path: path.to_path_buf(),
            real,
            dev: id.0,
            ino: id.1,
        })
    }

    /// Whether the configured path still leads to the file that was read.
    #[must_use]
    pub fn still_holds(&self) -> bool {
        self.path.canonicalize().is_ok_and(|real| real == self.real)
            && std::fs::metadata(&self.real)
                .ok()
                .and_then(|metadata| file_id(&metadata))
                == Some((self.dev, self.ino))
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
