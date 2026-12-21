//! Atomic conditional writes on local NTFS. TxF is optional. Never
//! retry a failed transaction as an ordinary write.
use super::{check_name, denied, identity, pin_parents};
use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_NOT_SUPPORTED, ERROR_RM_NOT_ACTIVE, ERROR_TRANSACTIONAL_OPEN_NOT_ALLOWED,
        ERROR_TRANSACTIONS_UNSUPPORTED_REMOTE, INVALID_HANDLE_VALUE,
    },
    Storage::FileSystem::*,
    System::WindowsProgramming::DRIVE_FIXED,
};

mod create;
pub(crate) use create::{absent, create_guarded};

#[derive(Debug, PartialEq, Eq)]
pub enum Update {
    Committed,
    Changed,
    Unsupported,
}

struct Transaction(OwnedHandle);
impl Transaction {
    fn begin() -> io::Result<Self> {
        // SAFETY: no optional attributes, description or caller-assigned ID.
        let handle = unsafe { CreateTransaction(null_mut(), null_mut(), 0, 0, 0, 0, null()) };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the successful call returned a new transaction handle.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle) }))
    }

    fn open(&self, path: &Path) -> io::Result<File> {
        self.open_with(path, OPEN_EXISTING)
    }

    fn open_with(&self, path: &Path, disposition: FILE_CREATION_DISPOSITION) -> io::Result<File> {
        let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(denied());
        }
        wide.push(0);
        // SAFETY: live transaction, terminated path, no optional pointers.
        // Do not truncate before checking the identity and original bytes.
        let handle = unsafe {
            CreateFileTransactedW(
                wide.as_ptr(),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                0,
                null(),
                disposition,
                FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
                self.0.as_raw_handle(),
                null(),
                null(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful call transferred ownership of this file handle.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    fn commit(self) -> io::Result<()> {
        // SAFETY: the transaction remains owned until synchronous commit returns.
        if unsafe { CommitTransaction(self.0.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
// Closing the last transaction handle automatically rolls back uncommitted
// work. The file must be dropped first, including when a check returns early.

pub fn local_ntfs(path: &Path, dir: &File) -> io::Result<bool> {
    let root = path.ancestors().last().ok_or_else(denied)?;
    let mut drive: Vec<_> = root.as_os_str().encode_wide().collect();
    if drive.contains(&0) {
        return Err(denied());
    }
    drive.push(0);
    // SAFETY: terminated drive root.
    if unsafe { GetDriveTypeW(drive.as_ptr()) } != DRIVE_FIXED {
        return Ok(false);
    }
    let mut fs = [0u16; 32];
    // SAFETY: valid directory handle and bounded filesystem name buffer.
    if unsafe {
        GetVolumeInformationByHandleW(
            dir.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(fs.starts_with(&[78, 84, 70, 83, 0]))
}

fn matches(file: &mut File, id: (u64, u64), expected: &[u8]) -> io::Result<bool> {
    if identity(file)? != id || !file.metadata()?.is_file() {
        return Ok(false);
    }
    file.rewind()?;
    let mut data = Vec::new();
    file.take(expected.len() as u64 + 1)
        .read_to_end(&mut data)?;
    Ok(data == expected)
}

/// Commit only if the reviewed name, parent, file and contents all agree.
/// A commit error must be reconciled by rereading the destination.
pub fn replace_if_unchanged(
    path: &Path,
    parent: &File,
    id: (u64, u64),
    expected: &[u8],
    replacement: &[u8],
) -> io::Result<Update> {
    replace(path, parent, id, expected, replacement, || Ok(()))
}

fn replace(
    path: &Path,
    parent: &File,
    id: (u64, u64),
    expected: &[u8],
    replacement: &[u8],
    before_commit: impl FnOnce() -> io::Result<()>,
) -> io::Result<Update> {
    replace_guarded(
        &[Replacement {
            path,
            parent,
            id,
            expected,
            replacement,
        }],
        |_, _| Ok(()),
        || Ok(()),
        before_commit,
    )
}

/// One element of an atomic conditional update. The caller keeps each
/// parent open until the whole outcome (including reconciliation) is known.
pub(crate) struct Replacement<'a> {
    pub path: &'a Path,
    pub parent: &'a File,
    pub id: (u64, u64),
    pub expected: &'a [u8],
    pub replacement: &'a [u8],
}

fn unsupported(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error().map(|v| v as u32),
        Some(
            ERROR_NOT_SUPPORTED
                | ERROR_RM_NOT_ACTIVE
                | ERROR_TRANSACTIONS_UNSUPPORTED_REMOTE
                | ERROR_TRANSACTIONAL_OPEN_NOT_ALLOWED
        )
    )
}

/// Acquire files in stable identity order and recheck every original on
/// its exclusive handle before staging anything. Releasing the handles
/// still leaves writer exclusion with the transaction until commit.
pub(crate) fn replace_guarded(
    changes: &[Replacement<'_>],
    validate: impl Fn(usize, &File) -> io::Result<()>,
    mut check: impl FnMut() -> io::Result<()>,
    before_commit: impl FnOnce() -> io::Result<()>,
) -> io::Result<Update> {
    if changes.is_empty() || changes.windows(2).any(|pair| pair[0].id >= pair[1].id) {
        return Err(denied());
    }
    let mut ancestors = Vec::with_capacity(changes.len());
    for change in changes {
        check()?;
        let path = change.path;
        check_name(
            path.file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(denied)?,
        )?;
        let pins = pin_parents(path)?;
        let held = pins.last().ok_or_else(denied)?;
        if identity(held)? != identity(change.parent)? {
            return Ok(Update::Changed);
        }
        if !local_ntfs(path, held)? {
            return Ok(Update::Unsupported);
        }
        ancestors.push(pins);
    }
    let tx = match Transaction::begin() {
        Ok(tx) => tx,
        Err(e) if unsupported(&e) => return Ok(Update::Unsupported),
        Err(e) => return Err(e),
    };
    // Dropped before tx on every early return, including cancellation.
    let mut files = Vec::with_capacity(changes.len());
    for (index, change) in changes.iter().enumerate() {
        check()?;
        let mut file = match tx.open(change.path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Update::Changed),
            Err(e) if unsupported(&e) => return Ok(Update::Unsupported),
            Err(e) => return Err(e),
        };
        if !matches(&mut file, change.id, change.expected)? {
            return Ok(Update::Changed);
        }
        validate(index, &file)?;
        files.push(file);
    }
    for (file, change) in files.iter_mut().zip(changes) {
        check()?;
        file.rewind()?;
        file.write_all(change.replacement)?;
        file.set_len(change.replacement.len() as u64)?;
        if !matches(file, change.id, change.replacement)? {
            return Err(io::Error::other("unverified transaction contents"));
        }
    }
    drop(files);
    before_commit()?;
    tx.commit()?;
    Ok(Update::Committed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relative::open_root;
    use std::fs;

    #[test]
    fn an_exclusive_transaction_can_recheck_the_stream_inventory() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("original.txt");
        fs::write(&path, "initial").unwrap();
        let parent = open_root(tmp.path()).unwrap();
        let id = identity(&File::open(&path).unwrap()).unwrap();
        let control = replace_if_unchanged(&path, &parent, id, b"mismatch", b"no").unwrap();
        if control == Update::Unsupported && std::env::var_os("GITHUB_ACTIONS").is_none() {
            return;
        }
        assert_eq!(control, Update::Changed);
        let inspect = || -> io::Result<()> {
            let tx = Transaction::begin()?;
            let file = tx.open(&path)?;
            crate::relative::require_unnamed_stream(&file)
        };
        inspect().unwrap();
        fs::write(tmp.path().join("original.txt:extra"), "external").unwrap();
        assert_eq!(
            inspect().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(fs::read(&path).unwrap(), b"initial");
        eprintln!("TxF stream inventory: clear accepted, named stream rejected");
    }

    #[test]
    fn ntfs_commits_only_reviewed_bytes_and_excludes_other_writers() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = open_root(tmp.path()).unwrap();
        let path = tmp.path().join("作業 notes.md");
        let base = "短文\r\n".as_bytes();
        let after = "改善しました\r\n".as_bytes();
        fs::write(&path, base).unwrap();
        let id = identity(&File::open(&path).unwrap()).unwrap();
        let update =
            |expected: &[u8], bytes: &[u8]| replace_if_unchanged(&path, &dir, id, expected, bytes);
        let first = replace(&path, &dir, id, base, after, || {
            // After the transacted file closes, the transaction must still
            // prevent non-transacted writers from changing the reviewed file.
            assert!(File::options().write(true).open(&path).is_err());
            assert_eq!(fs::read(&path)?, base);
            Ok(())
        })
        .unwrap();
        if first == Update::Unsupported && std::env::var_os("GITHUB_ACTIONS").is_none() {
            assert_eq!(fs::read(&path).unwrap(), base);
            return;
        }
        assert_eq!(first, Update::Committed);
        assert_eq!(fs::read(&path).unwrap(), after);
        assert_eq!(update(base, b"stale").unwrap(), Update::Changed);
        assert!(
            replace(&path, &dir, id, after, b"x", || Err(io::Error::other(
                "stop before commit"
            )))
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), after);
        assert_eq!(update(after, base).unwrap(), Update::Committed);
        assert_eq!(fs::read(&path).unwrap(), base);
        let writer = File::options().write(true).open(&path).unwrap();
        assert!(update(base, after).is_err());
        drop(writer);
        assert_eq!(fs::read(&path).unwrap(), base);
        fs::rename(&path, tmp.path().join("old")).unwrap();
        fs::write(&path, base).unwrap();
        assert_eq!(update(base, after).unwrap(), Update::Changed);
        assert_eq!(fs::read(&path).unwrap(), base);
    }

    #[test]
    fn rejects_links_and_another_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = open_root(tmp.path()).unwrap();
        let path = tmp.path().join("source");
        fs::write(&path, b"old").unwrap();
        let id = identity(&File::open(&path).unwrap()).unwrap();
        let other = tmp.path().join("other");
        fs::create_dir(&other).unwrap();
        assert_eq!(
            replace_if_unchanged(&path, &open_root(&other).unwrap(), id, b"old", b"new").unwrap(),
            Update::Changed
        );
        let alias = tmp.path().join("alias");
        fs::hard_link(&path, &alias).unwrap();
        assert!(!matches!(
            replace_if_unchanged(&alias, &dir, id, b"old", b"new"),
            Ok(Update::Committed)
        ));
        fs::remove_file(&alias).unwrap();
        if std::os::windows::fs::symlink_file(&path, &alias).is_ok() {
            assert!(!matches!(
                replace_if_unchanged(&alias, &dir, id, b"old", b"new"),
                Ok(Update::Committed)
            ));
        }
        assert_eq!(fs::read(&path).unwrap(), b"old");
    }
}
