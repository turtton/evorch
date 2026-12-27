//! The check of the root itself, before anything below it is read.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use sandbox::pinned::{PinnedDirectory, is_path_changed, open_absolute_directory};

use super::marker::is_git_marker;
use crate::sync::{EnumerateError, ProjectKey, RootError, RootIdentity};

const MAX_ROOT_BYTES: usize = 4096;

pub(super) struct Root {
    pub(super) identity: RootIdentity,
    pub(super) directory: PinnedDirectory,
}

pub(super) fn open(path: &Path) -> Result<Root, EnumerateError> {
    let refused = |error| Err(EnumerateError::Root(error));
    if !path.is_absolute() {
        return refused(RootError::NotAbsolute);
    }
    let Some(text) = path.to_str() else {
        return refused(RootError::NotUtf8);
    };
    if text.len() > MAX_ROOT_BYTES {
        return refused(RootError::TooLong);
    }
    // `Path::components` drops `.`, `//` and a trailing `/`, so the text is checked: one
    // directory has one key.
    let names: Vec<&str> = match text.strip_prefix('/') {
        Some("") => Vec::new(),
        Some(rest) => rest.split('/').collect(),
        None => return refused(RootError::NotPlain),
    };
    if names.iter().any(|name| matches!(*name, "" | "." | "..")) {
        return refused(RootError::NotPlain);
    }
    let mut parent = PathBuf::from("/");
    for name in names {
        if name.eq_ignore_ascii_case(".git") && is_metadata_component(&parent, name)? {
            return Err(EnumerateError::RootInsideGitMetadata {
                metadata: parent.join(name).display().to_string(),
            });
        }
        parent.push(name);
    }
    let directory = pinned(path)?;
    let identity = RootIdentity {
        key: ProjectKey(text.to_owned()),
        dev: directory.meta.dev,
        ino: directory.meta.ino,
    };
    Ok(Root {
        identity,
        directory,
    })
}

fn is_metadata_component(parent: &Path, name: &str) -> Result<bool, EnumerateError> {
    if name == ".git" {
        return Ok(true);
    }
    let parent = pinned(parent)?;
    is_git_marker(&parent.fd, OsStr::new(name))
        .map_err(|error| EnumerateError::Root(RootError::Io(error.kind())))
}

fn pinned(path: &Path) -> Result<PinnedDirectory, EnumerateError> {
    open_absolute_directory(path).map_err(|error| {
        EnumerateError::Root(if is_path_changed(&error) {
            RootError::NotPlain
        } else {
            RootError::Io(error.kind())
        })
    })
}
