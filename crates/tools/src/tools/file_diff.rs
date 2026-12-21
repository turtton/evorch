//! Unified text diff returned by file-mutating tools to the agent and GUI.

use std::fs::Permissions;
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use sandbox::pinned::{ChildKind, TargetSelection, is_path_changed, open_child_file, stat_child};
use similar::TextDiff;

use crate::file_scope::{before_leaf, open_entry_selected};

pub(super) const MAX_DIFF_INPUT_BYTES: usize = 2 * 1024 * 1024;

/// Why the previous contents of a file were not read.
pub(super) enum PreviousError {
    /// The file is larger than the limit the caller gave.
    TooLarge,
    Io(io::Error),
}

/// What an approved target held before it is replaced.
pub(super) struct Referent {
    /// The text it held: `None` when it did not exist.
    pub previous: Result<Option<String>, PreviousError>,
    /// The permissions the existing file has, to be kept by its replacement.
    pub mode: Option<Permissions>,
}

/// Reads the target `selection` approved, from the directory its walk opens:
/// the type, permissions and text come from that directory and the descriptor
/// opened in it, never from the path again.
///
/// A target that cannot be read for its own reasons (no permission, a
/// directory, too large) is reported in [`Referent::previous`]: the caller may
/// go on without the text. A name that is a link now, or a component that
/// changed since it was approved, is a refusal and the error.
///
/// # Errors
/// The path changed after it was approved (see
/// [`sandbox::pinned::is_path_changed`]).
pub(super) fn read_referent(
    selection: &TargetSelection,
    limit: Option<u64>,
) -> io::Result<Referent> {
    let unreadable = |error: io::Error| {
        if is_path_changed(&error) {
            Err(error)
        } else {
            Ok(Referent {
                previous: Err(PreviousError::Io(error)),
                mode: None,
            })
        }
    };
    let absent = || {
        Ok(Referent {
            previous: Ok(None),
            mode: None,
        })
    };
    let held = match open_entry_selected(selection) {
        Ok(held) => held,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return absent(),
        Err(error) => return unreadable(error),
    };
    before_leaf(&selection.location());
    let stat = match stat_child(held.parent(), held.name()) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return absent(),
        Err(error) => return unreadable(error),
    };
    #[cfg(unix)]
    let mode = Some(Permissions::from_mode(stat.mode));
    #[cfg(windows)]
    let mode: Option<Permissions> = None;
    let fail = |error: PreviousError| {
        Ok(Referent {
            previous: Err(error),
            mode: mode.clone(),
        })
    };
    match stat.kind {
        ChildKind::Directory => {
            #[cfg(unix)]
            let error = io::Error::from(rustix::io::Errno::ISDIR);
            #[cfg(windows)]
            let error = io::ErrorKind::IsADirectory.into();
            return fail(PreviousError::Io(error));
        }
        ChildKind::Other => {
            return fail(PreviousError::Io(io::Error::other("not a regular file")));
        }
        ChildKind::File | ChildKind::Symlink => {}
    }
    // A link where the checked path named a file is refused by this open.
    let file = match open_child_file(held.parent(), held.name()) {
        Ok(file) => file,
        Err(error) if is_path_changed(&error) => return Err(error),
        Err(error) => return fail(PreviousError::Io(error)),
    };
    let is_file = file.metadata().map(|metadata| metadata.is_file());
    if !is_file.as_ref().is_ok_and(|is_file| *is_file) {
        return fail(PreviousError::Io(
            is_file
                .err()
                .unwrap_or_else(|| io::Error::other("not a regular file")),
        ));
    }
    #[cfg(windows)]
    let mode = Some(file.metadata()?.permissions());
    let mut text = String::new();
    let read = match limit {
        Some(limit) => file.take(limit + 1).read_to_string(&mut text),
        None => {
            let mut file = file;
            file.read_to_string(&mut text)
        }
    };
    match read {
        Err(error) => fail(PreviousError::Io(error)),
        Ok(_) if limit.is_some_and(|limit| text.len() as u64 > limit) => {
            fail(PreviousError::TooLarge)
        }
        Ok(_) => Ok(Referent {
            previous: Ok(Some(text)),
            mode,
        }),
    }
}

pub(super) fn read_previous(path: &Path) -> Result<Option<String>, String> {
    if let Ok(metadata) = std::fs::metadata(path)
        && metadata.len() > MAX_DIFF_INPUT_BYTES as u64
    {
        return Err(format!(
            "previous file exceeds {MAX_DIFF_INPUT_BYTES} bytes"
        ));
    }
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not read previous contents: {error}")),
    }
}

pub(super) fn changed_file(path: &str, before: Option<&str>, after: &str) -> String {
    if before == Some(after) {
        return format!("No changes to {path}");
    }
    if before.is_none() && after.is_empty() {
        return format!("Created empty file {path}");
    }
    if before.is_some_and(|content| content.len() > MAX_DIFF_INPUT_BYTES)
        || after.len() > MAX_DIFF_INPUT_BYTES
    {
        return format!(
            "Changed {path}; diff omitted because the file exceeds {MAX_DIFF_INPUT_BYTES} bytes"
        );
    }

    let old_label = before.map_or_else(|| "/dev/null".to_owned(), |_| format!("a/{path}"));
    let new_label = format!("b/{path}");
    TextDiff::from_lines(before.unwrap_or(""), after)
        .unified_diff()
        .header(&old_label, &new_label)
        .to_string()
}
