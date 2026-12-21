//! Native checks for the existing mention index. All filesystem operations
//! here run on the index worker, never in completion or revocation.
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, Prefix};

/// Compare ordinary and verbatim drive paths without changing the roots
/// supplied by Core for indexing, stale-result checks and revocation.
pub(super) fn comparable(path: &Path) -> &Path {
    if matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::VerbatimDisk(_)))
        && let Some(drive) = path.to_str().and_then(|p| p.strip_prefix(r"\\?\"))
        && Path::new(drive).is_absolute()
    {
        return Path::new(drive);
    }
    path
}

fn regular(metadata: &std::fs::Metadata) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

pub(super) fn directory(path: &Path) -> bool {
    path.is_absolute()
        && matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        // Windows follows intermediate links even for symlink_metadata.
        // Check from the drive down, stopping before the first redirected child.
        && path.ancestors().collect::<Vec<_>>().into_iter().rev().all(|dir| {
            dir.symlink_metadata()
                .is_ok_and(|meta| meta.is_dir() && regular(&meta))
        })
}

pub(super) fn ordinary_entry(entry: &std::fs::DirEntry) -> bool {
    entry.metadata().is_ok_and(|meta| regular(&meta))
}

/// Git can list tracked names even after a directory was replaced by a
/// junction. Inspect each component without following the final link.
pub(super) fn listed_file(root: &Path, name: &str) -> bool {
    let mut path = root.to_path_buf();
    for part in name.split('/') {
        if part.is_empty() || part.contains(['\\', ':']) || part.ends_with([' ', '.']) {
            return false;
        }
        path.push(part);
        if !path.symlink_metadata().is_ok_and(|meta| regular(&meta)) {
            return false;
        }
    }
    true
}
