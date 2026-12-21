//! Check local Windows names before any lookup, and prove containment
//! again using the pinned NTFS directory chain.
use std::{
    io,
    path::{Component, Path, PathBuf},
};
use windows_security::{
    installation::{Directory, local_name, same_name},
    relative,
};

pub(crate) fn local(path: &Path) -> io::Result<()> {
    local_name(path)?;
    for part in path.components() {
        if let Component::Normal(name) = part {
            relative::check_long_name(name.to_str().ok_or(io::ErrorKind::InvalidInput)?)?;
        }
    }
    Ok(())
}

/// A lexical prefilter, never sufficient on its own. Both paths have
/// passed local(), including the ban on traversal and short names.
pub(crate) fn below(root: &Path, path: &Path) -> bool {
    path.components()
        .count()
        .checked_sub(root.components().count())
        .and_then(|n| path.ancestors().nth(n))
        .is_some_and(|ancestor| same_name(root, ancestor).is_ok())
}

/// Return both pins to the observation owner. The parent of an approved
/// root cannot be reused as authority for an unrelated checkout.
pub(crate) fn pin_under(path: &Path, roots: &[PathBuf]) -> io::Result<(Directory, Directory)> {
    local(path)?;
    for root in roots {
        if local(root).is_err() || !below(root, path) {
            continue;
        }
        let Ok(base) = Directory::pin(root) else {
            continue;
        };
        let dir = Directory::pin(path)?;
        if base.relative_directory(&dir)?.is_some() {
            return Ok((base, dir));
        }
    }
    Err(io::ErrorKind::PermissionDenied.into())
}
