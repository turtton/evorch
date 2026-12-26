//! Names, identities and private files for the storage crate (#1954).
//!
//! Nothing here repairs an ACL or follows the final component of a checked name. The caller
//! supplies a trusted parent directory: only the current user creates or renames entries in it.
use crate::{create_file, file_information, object_id};
use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Component, Path, Prefix},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE},
    Storage::FileSystem::{
        CREATE_NEW, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetDiskFreeSpaceExW, OPEN_ALWAYS, OPEN_EXISTING,
    },
};

/// Volume serial number and file index: equal only for one object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    pub volume: u64,
    pub index: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectInfo {
    pub id: FileId,
    pub links: u32,
    pub directory: bool,
}

/// What the object behind `file` is. Reparse points and devices are refused; the caller
/// decides which link counts it accepts.
pub fn object_info(file: &File) -> io::Result<ObjectInfo> {
    let info = file_information(file)?;
    let (volume, index) = object_id(&info);
    Ok(ObjectInfo {
        id: FileId { volume, index },
        links: info.nNumberOfLinks,
        directory: info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
    })
}

/// Open `path` for its attributes only, without following a final reparse point. The handle
/// takes part in no sharing check, so it can look at a file which another handle holds.
pub fn open_object(path: &Path) -> io::Result<(File, ObjectInfo)> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let info = object_info(&file)?;
    Ok((file, info))
}

/// Accept `path` only when it is the canonical spelling of its object: an absolute drive-letter
/// name in long form, with the case on disk, single `\` separators and no `.`, `..`, alias or
/// link in it. Names derived by appending to it then name the same place for every process.
/// Nothing is converted. `None` means that the final component does not exist yet; its parent
/// must exist.
pub fn exact_path(path: &Path) -> io::Result<Option<ObjectInfo>> {
    let name = lexical_name(path).ok_or_else(|| {
        refused_name(
            path,
            "use an absolute drive-letter path to a plain file name, such as C:\\data\\events.db",
        )
    })?;
    match open_object(path) {
        Ok((_, info)) => {
            let canonical = path.canonicalize()?;
            require_spelling(path, &canonical)?;
            Ok(Some(info))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path
                .parent()
                .ok_or_else(|| refused_name(path, "the path has no parent directory"))?;
            let mut canonical = parent.canonicalize()?.into_os_string();
            if !canonical.as_encoded_bytes().ends_with(b"\\") {
                canonical.push("\\");
            }
            canonical.push(name);
            require_spelling(path, Path::new(&canonical))?;
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// The final component of `path`, when every component is acceptable before the file system
/// is asked.
fn lexical_name(path: &Path) -> Option<&OsStr> {
    let mut components = path.components();
    match components.next() {
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)) => {}
        _ => return None,
    }
    if components.next() != Some(Component::RootDir) {
        return None;
    }
    for component in components {
        let Component::Normal(part) = component else {
            return None;
        };
        if part.to_str()?.chars().any(forbidden_in_component) {
            return None;
        }
    }
    path.file_name().filter(|name| plain_file_name(name))
}

fn forbidden_in_component(character: char) -> bool {
    character.is_control() || "<>:\"/\\|?*".contains(character)
}

/// One name which Windows takes literally: no separator, stream, wildcard or `~` (so it is
/// never the short alias of another name), no trailing dot or space, and no device name.
pub fn plain_file_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|character| character == '~' || forbidden_in_component(character))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    let digit = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    !digit.is_some_and(|digit| {
        let mut characters = digit.chars();
        matches!(characters.next(), Some('0'..='9' | '¹' | '²' | '³'))
            && characters.next().is_none()
    })
}

/// `canonical` is a verbatim (`\\?\`) name; `path` must equal it code unit for code unit.
/// `Path` equality would normalize separators and `.`, so it is not used.
fn require_spelling(path: &Path, canonical: &Path) -> io::Result<()> {
    let mut expected = OsString::from(r"\\?\");
    expected.push(path.as_os_str());
    if canonical.as_os_str() == expected.as_os_str() {
        return Ok(());
    }
    let shown = canonical.to_string_lossy();
    let shown = shown.strip_prefix(r"\\?\").unwrap_or(&shown);
    Err(refused_name(
        path,
        &format!("the accepted spelling is {shown}"),
    ))
}

fn refused_name(path: &Path, reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("path {} is refused: {reason}", path.display()),
    )
}

/// The volume which holds what is written under `directory` (links are followed).
pub fn volume_serial(directory: &Path) -> io::Result<u64> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(directory)?;
    Ok(object_info(&file)?.id.volume)
}

/// Bytes the current user can still write on the volume of `directory`.
pub fn available_space(directory: &Path) -> io::Result<u64> {
    let mut wide: Vec<_> = directory.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    wide.push(0);
    let mut available = 0;
    // SAFETY: terminated path and one writable output; the other outputs are optional.
    if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, null_mut(), null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

/// How [`private_file`] treats an existing file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    CreateNew,
    OpenOrCreate,
}

/// A read-write handle on a file only the current user may use, created that way or accepted
/// as it is. Nothing can delete or rename the file while the handle is open.
pub fn private_file(path: &Path, disposition: Disposition) -> io::Result<File> {
    let creation = match disposition {
        Disposition::CreateNew => CREATE_NEW,
        Disposition::OpenOrCreate => OPEN_ALWAYS,
    };
    create_file(
        path,
        GENERIC_READ | GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        creation,
    )
}

/// A read-only handle on an existing private file, which cannot be deleted or renamed while it
/// is open.
pub fn open_private_file(path: &Path) -> io::Result<File> {
    create_file(
        path,
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        OPEN_EXISTING,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_file_names_are_taken_literally_by_windows() {
        for name in [
            "events.db",
            "space #% 日本語.db",
            ".maintenance-lock",
            "console.db",
            "com10.db",
            "events.db.before-vacuum-1.db",
        ] {
            assert!(plain_file_name(OsStr::new(name)), "{name}");
        }
        for name in [
            "",
            ".",
            "..",
            "events.db.",
            "events.db ",
            "a:x",
            "a\\b",
            "a/b",
            "a?b",
            "a*b",
            "a<b",
            "a>b",
            "a|b",
            "a\"b",
            "a\u{1}b",
            "EVENTS~1.DB",
            "NUL",
            "nul.db",
            "Aux .txt",
            "COM1.db",
            "lpt9",
            "COM¹",
            "CONIN$",
        ] {
            assert!(!plain_file_name(OsStr::new(name)), "{name:?}");
        }
    }

    #[test]
    fn exact_path_accepts_only_the_canonical_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let root = root.to_str().unwrap().strip_prefix(r"\\?\").unwrap();
        let existing = format!("{root}\\Events.db");
        std::fs::write(&existing, b"x").unwrap();

        let found = exact_path(Path::new(&existing)).unwrap().unwrap();
        assert!(!found.directory);
        assert_eq!(found.links, 1);
        let missing = format!("{root}\\missing.db");
        assert!(exact_path(Path::new(&missing)).unwrap().is_none());

        for name in ["Events.db", "missing.db"] {
            for spelled in [
                format!("{root}/{name}"),
                format!("{root}\\\\{name}"),
                format!("{root}\\.\\{name}"),
                format!("{root}\\{name}\\"),
                format!(r"\\?\{root}\{name}"),
                name.to_owned(),
                format!("file:{root}\\{name}"),
            ] {
                assert!(exact_path(Path::new(&spelled)).is_err(), "{spelled}");
            }
        }
        for spelled in [
            format!("{root}\\events.db"),
            format!("{root}\\Events.db:x"),
            format!("{root}\\Events.db."),
        ] {
            assert!(exact_path(Path::new(&spelled)).is_err(), "{spelled}");
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
