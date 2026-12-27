//! Which directory entries are git's `.git`.

use std::ffi::OsStr;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;

use sandbox::pinned::{ChildMeta, stat_child_meta};

/// Whether the entry `name` of `parent` is the git entry of that directory: `.git` itself,
/// or a name that differs from it in ASCII case only and is the very same file, as on a
/// case-insensitive volume. Another entry called `.GIT` on a case-sensitive volume is not one.
pub(super) fn is_git_marker(parent: &impl AsFd, name: &OsStr) -> io::Result<bool> {
    if name.as_bytes() == b".git" {
        return Ok(true);
    }
    if !name.as_bytes().eq_ignore_ascii_case(b".git") {
        return Ok(false);
    }
    let (Some(this), Some(git)) = (meta(parent, name)?, meta(parent, OsStr::new(".git"))?) else {
        return Ok(false);
    };
    Ok((this.dev, this.ino) == (git.dev, git.ino))
}

fn meta(parent: &impl AsFd, name: &OsStr) -> io::Result<Option<ChildMeta>> {
    match stat_child_meta(parent, name) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
