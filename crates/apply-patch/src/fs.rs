//! The file system operations a patch is planned and committed with.
//!
//! The planner works on directory entries named by absolute paths with no link
//! among their parent components. It never asks the file system to resolve a
//! path: it looks at one entry at a time ([`PatchFs::probe`]), follows links
//! itself and, before each link it follows, asks [`PatchFs::within_allowed_area`]
//! where the link lies. A caller that confines file access implements this
//! trait so that every request is checked and performed on the same directory
//! it opens, whatever the names became in between. [`StdFs`] performs the
//! requests on the paths as given.

use std::fmt::Debug;
use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// What a directory entry is, judged without following it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    Absent,
    /// A symbolic link, with the target as written.
    Link(PathBuf),
    Directory,
    File,
    /// A FIFO, socket or device.
    Other,
}

/// The text and permissions of a file that was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContents {
    pub content: String,
    pub mode: Permissions,
}

/// Which location of a path the patch names is being confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetRole {
    /// The directory entry that is unlinked or replaced: the path with its
    /// parent resolved and its own last name left alone. Also the place of a
    /// file written where this patch already removed a link.
    Entry,
    /// The file the contents are read from and written to: the path with every
    /// link, the last one included, followed.
    Content,
}

/// The file system requests of one patch. Every `entry` is an absolute path
/// whose parent components are not links.
pub trait PatchFs: Debug + Send {
    /// Whether `location` is the place the caller fixed for `role` of the
    /// path `input` the patch names (as [`crate::PatchTarget::resolved`]).
    ///
    /// The planner asks right after it resolved `input` and before it uses
    /// what it found there: before reading a file, before reusing contents it
    /// holds for `location`, and before it plans a write or a removal, also of
    /// a file that does not exist yet. It never reads a location the answer
    /// was no for. A caller that fixed its targets before planning answers
    /// from them, so a link that was changed since leads to a refusal. Every
    /// later read, write and removal of `location` then belongs to the target
    /// of the last yes. Without such a caller the answer is always yes.
    fn confirms(&mut self, _input: &Path, _role: TargetRole, _location: &Path) -> bool {
        true
    }

    /// Looks at `entry` without following it. An entry whose parent is absent
    /// is [`Probe::Absent`].
    ///
    /// # Errors
    /// Any failure other than the entry being absent.
    fn probe(&mut self, entry: &Path) -> io::Result<Probe>;

    /// Reads the regular file `entry`.
    ///
    /// # Errors
    /// `InvalidInput` for a directory, `NotFound` for an absent entry, and any
    /// other failure of the read.
    fn read_file(&mut self, entry: &Path) -> io::Result<FileContents>;

    /// Whether a link at `location` lies in the area the caller allows file
    /// access in. The planner refuses a path that follows a link in that area
    /// and afterwards a link outside it. Without confinement every location is
    /// allowed.
    fn within_allowed_area(&mut self, _location: &Path) -> bool {
        true
    }

    /// Creates the directories above `entry` that are missing, one at a time
    /// from the directory that exists. A link is never followed or replaced.
    ///
    /// # Errors
    /// Any failure of a creation, or a name that is not a directory.
    fn create_parent_dirs(&mut self, entry: &Path) -> io::Result<()>;

    /// Replaces `entry` by a file with `content` through a temporary file in
    /// its directory, which has to exist. `mode` is given to the new file when
    /// present. The entry itself is replaced, so a link at `entry` is not
    /// followed.
    ///
    /// # Errors
    /// Any failure; the temporary file is removed.
    fn write_file(
        &mut self,
        entry: &Path,
        content: &str,
        mode: Option<Permissions>,
    ) -> io::Result<()>;

    /// Removes the entry `entry`; a link is removed, not followed.
    ///
    /// # Errors
    /// Any failure of the removal.
    fn remove_file(&mut self, entry: &Path) -> io::Result<()>;
}

/// [`PatchFs`] on the paths as given, with no confinement.
#[derive(Debug, Default, Clone, Copy)]
pub struct StdFs;

impl PatchFs for StdFs {
    fn probe(&mut self, entry: &Path) -> io::Result<Probe> {
        let metadata = match fs::symlink_metadata(entry) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Probe::Absent),
            Err(error) => return Err(error),
        };
        let kind = metadata.file_type();
        Ok(if kind.is_symlink() {
            Probe::Link(fs::read_link(entry)?)
        } else if kind.is_dir() {
            Probe::Directory
        } else if kind.is_file() {
            Probe::File
        } else {
            Probe::Other
        })
    }

    fn read_file(&mut self, entry: &Path) -> io::Result<FileContents> {
        let metadata = fs::metadata(entry)?;
        if metadata.is_dir() {
            return Err(directory_error());
        }
        Ok(FileContents {
            content: fs::read_to_string(entry)?,
            mode: metadata.permissions(),
        })
    }

    fn create_parent_dirs(&mut self, entry: &Path) -> io::Result<()> {
        fs::create_dir_all(parent_of(entry))
    }

    fn write_file(
        &mut self,
        entry: &Path,
        content: &str,
        mode: Option<Permissions>,
    ) -> io::Result<()> {
        let parent = parent_of(entry);
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(content.as_bytes())?;
        temp.flush()?;
        if let Some(mode) = mode {
            temp.as_file().set_permissions(mode)?;
        }
        temp.persist(entry).map_err(|error| error.error)?;
        Ok(())
    }

    fn remove_file(&mut self, entry: &Path) -> io::Result<()> {
        fs::remove_file(entry)
    }
}

fn parent_of(entry: &Path) -> &Path {
    entry
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// The error for reading a directory as a file.
pub fn directory_error() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "path is a directory")
}
