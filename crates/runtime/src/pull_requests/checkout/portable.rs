//! Unix checkout discovery accepts symlink aliases and deduplicates by
//! canonical path. Windows pins directory handles for the same observation.
use super::{CheckoutMiss, Path, PathBuf};

#[derive(Default)]
pub(crate) struct Observation {}

impl Observation {
    pub(crate) fn authorized(&mut self, path: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
        let path = path.canonicalize().ok()?;
        let allowed = dirs
            .iter()
            .filter_map(|dir| dir.canonicalize().ok())
            .any(|dir| path.starts_with(dir));
        (allowed && path.is_dir()).then_some(path)
    }

    pub(super) fn root(&mut self, path: &Path) -> Result<Option<PathBuf>, CheckoutMiss> {
        Ok(path.canonicalize().ok().filter(|dir| dir.is_dir()))
    }

    pub(super) fn top(
        &mut self,
        _root: &Path,
        path: &Path,
    ) -> Result<Option<PathBuf>, CheckoutMiss> {
        Ok(path.canonicalize().ok())
    }

    pub(super) fn linked(
        &mut self,
        root: &Path,
        path: &Path,
    ) -> Result<Option<PathBuf>, CheckoutMiss> {
        Ok(path.canonicalize().ok().filter(|dir| dir.starts_with(root)))
    }
}
