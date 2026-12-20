//! Single-file publication into an existing, pinned project directory.
//! A creation is never retried as a replacement, even after a collision.
use super::*;
use crate::relative::{check_long_name, open_source, require_unnamed_stream};
use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;

fn ordinary_parent(parent: &File) -> io::Result<()> {
    let mut info = FILE_CASE_SENSITIVE_INFO::default();
    // SAFETY: the open directory and correctly sized output live for the call.
    if unsafe {
        GetFileInformationByHandleEx(
            parent.as_raw_handle(),
            FileCaseSensitiveInfo,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if info.Flags != 0 {
        return Err(denied());
    }
    Ok(())
}

// Only a missing final component qualifies. This NT open resolves aliases
// under the same directory as the subsequent exclusive creation.
pub(crate) fn absent(parent: &File, name: &Path) -> io::Result<bool> {
    check_long_name(name.to_str().ok_or_else(denied)?)?;
    // A present name is already a conflict. No need to read it or
    // enumerate its data streams just to decline creation.
    match super::super::child(
        parent,
        name,
        FILE_READ_ATTRIBUTES,
        0,
        windows_sys::Wdk::Storage::FileSystem::FILE_OPEN,
    ) {
        Ok(_) => Ok(false),
        Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
            ordinary_parent(parent)?;
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

pub(crate) fn create_guarded(
    path: &Path,
    parent: &File,
    bytes: &[u8],
    before_commit: impl FnOnce() -> io::Result<()>,
) -> io::Result<Update> {
    let name = Path::new(path.file_name().ok_or_else(denied)?);
    let pins = pin_parents(path)?;
    let held = pins.last().ok_or_else(denied)?;
    if identity(held)? != identity(parent)? {
        return Ok(Update::Changed);
    }
    if !local_ntfs(path, held)? {
        return Ok(Update::Unsupported);
    }
    if !absent(held, name)? {
        return Ok(Update::Changed);
    }
    let tx = match Transaction::begin() {
        Ok(tx) => tx,
        Err(e) if unsupported(&e) => return Ok(Update::Unsupported),
        Err(e) => return Err(e),
    };
    // CREATE_NEW decides the race against a writer after the absence check.
    // Use the destination's inherited ACL, never the private copy's ACL.
    let mut file = match tx.open_with(path, CREATE_NEW) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(Update::Changed),
        Err(e) if unsupported(&e) => return Ok(Update::Unsupported),
        Err(e) => return Err(e),
    };
    let id = identity(&file)?;
    file.write_all(bytes)?;
    require_unnamed_stream(&file)?;
    if !matches(&mut file, id, bytes)? {
        return Err(io::Error::other("unverified new file in transaction"));
    }
    drop(file);
    ordinary_parent(held)?;
    before_commit()?;
    if let Err(error) = tx.commit() {
        return reconcile(held, name, id, bytes, error);
    }
    Ok(Update::Committed)
}

fn reconcile(
    parent: &File,
    name: &Path,
    id: (u64, u64),
    bytes: &[u8],
    error: io::Error,
) -> io::Result<Update> {
    if let Ok(mut file) = open_source(parent, name)
        && matches(&mut file, id, bytes).unwrap_or(false)
    {
        return Ok(Update::Committed);
    }
    Err(io::Error::other(format!(
        "project file creation outcome unknown after commit failure ({error}), inspect the destination before continuing"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relative::open_root;
    use std::fs;

    #[test]
    fn create_never_overwrites_or_accepts_an_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = open_root(tmp.path()).unwrap();
        let name = Path::new("既存 notes.txt");
        let path = tmp.path().join(name);
        let bytes = b"verified";
        fs::write(&path, bytes).unwrap();
        for conflict in [&path, &tmp.path().join("既存 NOTES.txt")] {
            assert_eq!(
                create_guarded(conflict, &parent, b"no", || panic!("unexpected gate")).unwrap(),
                Update::Changed
            );
        }
        assert!(absent(&parent, Path::new("NOTES~1.TXT")).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn uncertain_creation_requires_the_same_identity_and_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = open_root(tmp.path()).unwrap();
        let name = Path::new("output.txt");
        let path = tmp.path().join(name);
        let bytes = b"verified";
        fs::write(&path, bytes).unwrap();
        let id = identity(&File::open(&path).unwrap()).unwrap();
        let failure = || io::Error::other("commit failed");
        assert_eq!(
            reconcile(&parent, name, id, bytes, failure()).unwrap(),
            Update::Committed
        );
        for (expected, contents) in [((id.0, id.1 ^ 1), bytes.as_slice()), (id, &b"other"[..])] {
            assert!(reconcile(&parent, name, expected, contents, failure()).is_err());
        }
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_file(&path).unwrap();
        assert!(reconcile(&parent, name, id, bytes, failure()).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn cancelled_creation_stays_invisible_until_the_single_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = open_root(tmp.path()).unwrap();
        let path = tmp.path().join("新規 data.rs");
        let bytes = b"let n = 1;\r\n";
        let check = || {
            assert!(File::open(&path).is_err());
            assert!(File::create_new(&path).is_err());
        };
        let cancelled = create_guarded(&path, &parent, bytes, || {
            check();
            Err(io::ErrorKind::Interrupted.into())
        });
        if matches!(cancelled, Ok(Update::Unsupported))
            && std::env::var_os("GITHUB_ACTIONS").is_none()
        {
            return;
        }
        assert_eq!(cancelled.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(!path.try_exists().unwrap());
        let start = std::time::Instant::now();
        let committed = create_guarded(&path, &parent, bytes, || {
            check();
            Ok(())
        })
        .unwrap();
        assert_eq!(committed, Update::Committed);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        eprintln!("TxF single create: {:?}", start.elapsed());
    }
}
