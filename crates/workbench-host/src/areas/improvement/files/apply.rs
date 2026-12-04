//! Writes a confirmed edit into one file without ever replacing bytes it did not read.
//!
//! The file is reached by name from a directory descriptor, never through a link. The result
//! is built beside it, and the name is switched in one step; the file that was there is then
//! read once more, so an edit made by someone else between the first check and the switch is
//! put back rather than lost. Where the filesystem cannot exchange two names in one step the
//! switch is a plain rename after the last check, which leaves a window of a few instructions.
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::Path;

use rustix::fs::{AtFlags, FileType, Mode, OFlags, fchmod, fstat, fsync, openat, unlinkat};
use storage::file_proposals::{FileEditRange, apply_edits, content_hash};

/// The most a file the host will read for an apply may hold; a proposal was only ever made
/// from a file well under it.
const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Written {
    /// The file now holds the previewed bytes.
    Done,
    /// The file was not the one the proposal was made from; nothing was changed.
    Stale(&'static str),
}

struct Seen {
    bytes: Vec<u8>,
    device: u64,
    inode: u64,
    mode: u32,
}

fn open_dir(parent: &Path) -> io::Result<OwnedFd> {
    rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)
}

/// The bytes of the regular file `name` of `dir`. `Ok(None)` when it is missing or is anything
/// but a regular file (a link included).
fn read_regular(dir: &OwnedFd, name: &str) -> io::Result<Option<Seen>> {
    let fd = match openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let stat = fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    std::fs::File::from(fd)
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Ok(None);
    }
    Ok(Some(Seen {
        bytes,
        device: stat.st_dev as u64,
        inode: stat.st_ino as u64,
        mode: stat.st_mode as u32,
    }))
}

/// The digest of the file at `path` as it is now, or `None` when it is not a readable regular
/// file. Used to account for an apply that was interrupted.
pub(super) fn digest_of(path: &Path) -> io::Result<Option<String>> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Ok(None);
    };
    let dir = open_dir(parent)?;
    Ok(read_regular(&dir, name)?.map(|seen| content_hash(&seen.bytes)))
}

/// What the file `path` becomes under `edits`, written only if it still is the file with
/// `base_hash`. `before_switch` runs after the result is built and before the name is
/// switched: the window a test uses to edit the file.
pub(super) fn write_exact(
    path: &Path,
    token: &str,
    base_hash: &str,
    after_hash: &str,
    edits: &[FileEditRange],
    before_switch: impl FnOnce(),
) -> io::Result<Written> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Ok(Written::Stale("the file has no usable name"));
    };
    let dir = open_dir(parent)?;
    let Some(first) = read_regular(&dir, name)? else {
        return Ok(Written::Stale("the file is no longer a regular file"));
    };
    if content_hash(&first.bytes) != base_hash {
        return Ok(Written::Stale("the file changed after it was reviewed"));
    }
    let Ok(text) = String::from_utf8(first.bytes.clone()) else {
        return Ok(Written::Stale("the file is not UTF-8"));
    };
    let Some(after) = apply_edits(&text, edits) else {
        return Ok(Written::Stale("the edits no longer fit the file"));
    };
    if content_hash(after.as_bytes()) != after_hash {
        return Ok(Written::Stale("the edits do not give the previewed result"));
    }

    let temp = format!(".{name}.evorch-{token}.tmp");
    let created = openat(
        &dir,
        temp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?;
    let outcome = (|| -> io::Result<Written> {
        fchmod(&created, Mode::from_raw_mode((first.mode & 0o7777) as _))?;
        let mut file = std::fs::File::from(created);
        file.write_all(after.as_bytes())?;
        file.flush()?;
        fsync(&file)?;
        drop(file);
        before_switch();
        // Last look at the name: someone else may have written to it meanwhile.
        match read_regular(&dir, name)? {
            Some(now)
                if content_hash(&now.bytes) == base_hash
                    && (now.device, now.inode) == (first.device, first.inode) => {}
            _ => {
                return Ok(Written::Stale(
                    "the file changed while it was being written",
                ));
            }
        }
        switch(&dir, &temp, name, base_hash)
    })();
    // The temporary name holds the previous file after a switch and the result otherwise;
    // either way it is ours to remove.
    let _ = unlinkat(&dir, temp.as_str(), AtFlags::empty());
    if matches!(outcome, Ok(Written::Done)) {
        let _ = fsync(&dir);
    }
    outcome
}

#[cfg(target_os = "linux")]
fn switch(dir: &OwnedFd, temp: &str, name: &str, base_hash: &str) -> io::Result<Written> {
    use rustix::fs::{RenameFlags, renameat_with};
    match renameat_with(dir, temp, dir, name, RenameFlags::EXCHANGE) {
        Ok(()) => {
            // The name now holds the result and the temporary name the file that was there.
            match read_regular(dir, temp)? {
                Some(previous) if content_hash(&previous.bytes) == base_hash => Ok(Written::Done),
                _ => {
                    // Someone wrote in the last instant: give their file its name back.
                    renameat_with(dir, temp, dir, name, RenameFlags::EXCHANGE)?;
                    Ok(Written::Stale(
                        "the file changed while it was being written",
                    ))
                }
            }
        }
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP) => {
            plain_rename(dir, temp, name)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(target_os = "linux"))]
fn switch(dir: &OwnedFd, temp: &str, name: &str, _base_hash: &str) -> io::Result<Written> {
    plain_rename(dir, temp, name)
}

fn plain_rename(dir: &OwnedFd, temp: &str, name: &str) -> io::Result<Written> {
    rustix::fs::renameat(dir, temp, dir, name)?;
    Ok(Written::Done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use storage::file_proposals::FileEditRange;

    fn edit(original: &str, text: &str) -> FileEditRange {
        FileEditRange {
            start: 0,
            end: original.len(),
            original: original.into(),
            text: text.into(),
        }
    }

    struct Case {
        dir: tempfile::TempDir,
        base: String,
        after: String,
        edits: Vec<FileEditRange>,
    }

    fn case(content: &str, original: &str, text: &str) -> Case {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), content).unwrap();
        let edits = vec![edit(original, text)];
        let after = apply_edits(content, &edits).unwrap();
        Case {
            dir,
            base: content_hash(content.as_bytes()),
            after: content_hash(after.as_bytes()),
            edits,
        }
    }

    impl Case {
        fn path(&self) -> std::path::PathBuf {
            self.dir.path().join("AGENTS.md")
        }
        fn write(&self, hook: impl FnOnce()) -> Written {
            write_exact(
                &self.path(),
                "t1",
                &self.base,
                &self.after,
                &self.edits,
                hook,
            )
            .unwrap()
        }
        fn leftovers(&self) -> Vec<String> {
            std::fs::read_dir(self.dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| name != "AGENTS.md")
                .collect()
        }
    }

    #[test]
    fn the_previewed_bytes_replace_the_file_and_nothing_is_left_behind() {
        let case = case("old rule\n\nkeep\n", "old rule", "new rule");
        assert_eq!(case.write(|| {}), Written::Done);
        assert_eq!(
            std::fs::read_to_string(case.path()).unwrap(),
            "new rule\n\nkeep\n"
        );
        assert!(case.leftovers().is_empty(), "{:?}", case.leftovers());
    }

    #[test]
    fn a_file_changed_before_the_write_is_left_alone() {
        let case = case("old rule\n", "old rule", "new rule");
        std::fs::write(case.path(), "someone else's edit\n").unwrap();
        assert!(matches!(case.write(|| {}), Written::Stale(_)));
        assert_eq!(
            std::fs::read_to_string(case.path()).unwrap(),
            "someone else's edit\n"
        );
        assert!(case.leftovers().is_empty());
    }

    #[test]
    fn an_edit_made_while_the_result_is_built_is_kept() {
        let case = case("old rule\n", "old rule", "new rule");
        let path = case.path();
        let written = case.write(|| std::fs::write(&path, "typed meanwhile\n").unwrap());
        assert!(matches!(written, Written::Stale(_)));
        assert_eq!(
            std::fs::read_to_string(case.path()).unwrap(),
            "typed meanwhile\n"
        );
        assert!(case.leftovers().is_empty());
    }

    #[test]
    fn a_link_in_place_of_the_file_is_never_followed_or_replaced() {
        let case = case("old rule\n", "old rule", "new rule");
        let elsewhere = case.dir.path().join("elsewhere");
        std::fs::write(&elsewhere, "old rule\n").unwrap();
        std::fs::remove_file(case.path()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, case.path()).unwrap();
        assert!(matches!(case.write(|| {}), Written::Stale(_)));
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "old rule\n");
        assert!(std::fs::symlink_metadata(case.path()).unwrap().is_symlink());
    }

    #[test]
    fn the_mode_of_the_file_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let case = case("old rule\n", "old rule", "new rule");
        std::fs::set_permissions(case.path(), std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(case.write(|| {}), Written::Done);
        let mode = std::fs::metadata(case.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o640);
    }

    #[test]
    fn the_digest_of_a_missing_or_linked_file_is_none() {
        let case = case("x\n", "x", "y");
        assert!(digest_of(&case.path()).unwrap().is_some());
        std::fs::remove_file(case.path()).unwrap();
        assert!(digest_of(&case.path()).unwrap().is_none());
    }
}
