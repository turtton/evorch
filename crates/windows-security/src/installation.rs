//! Paths supplied by a local administrator or by an authorized resolver.
//! Inspect the original spelling before any file API can resolve it. A
//! canonical string on its own does not pin an installation.
use crate::{denied, identity, relative, validate_installation};
use std::{
    fs::File,
    io,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use windows_sys::Win32::{
    Globalization::{CSTR_EQUAL, CompareStringOrdinal},
    Storage::FileSystem::{
        FILE_EXECUTE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_SHARE_READ,
        GetDriveTypeW,
    },
    System::WindowsProgramming::DRIVE_FIXED,
};

use std::{ffi::OsString, os::windows::ffi::OsStringExt, ptr::null_mut};
use windows_sys::Win32::{
    Globalization::lstrlenW,
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath},
};

// Do not trust environment overrides, PATH shims or the worktree.
pub(crate) fn program_files() -> io::Result<PathBuf> {
    let mut name = null_mut();
    // SAFETY: the OS returns an allocated, terminated string on success.
    let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, null_mut(), &mut name) };
    if hr < 0 || name.is_null() {
        // SAFETY: SHGetKnownFolderPath requires freeing even a partial result.
        unsafe { CoTaskMemFree(name.cast()) };
        return Err(io::Error::other(format!("Program Files: {hr:#x}")));
    }
    // SAFETY: copy the terminated string before releasing its allocation.
    let dir = unsafe {
        let units = std::slice::from_raw_parts(name, lstrlenW(name) as usize);
        let dir = OsString::from_wide(units);
        CoTaskMemFree(name.cast());
        dir
    };
    Ok(PathBuf::from(dir))
}

/// The optional CEF bundle has its own DLL search directory beside the
/// installed applications. Resolving a diagnostic path never probes it.
pub fn renderer_for(application: &Path) -> PathBuf {
    application
        .with_file_name("renderer")
        .join("evorch-renderer.exe")
}

/// No filesystem access. Refuse UNC, device names, drive-relative paths,
/// traversal, alternate streams and path components Win32 would normalize.
pub fn local_name(path: &Path) -> io::Result<()> {
    let value = path.to_str().ok_or_else(denied)?;
    let normal = value.strip_prefix(r"\\?\").unwrap_or(value);
    let bytes = normal.as_bytes();
    if bytes.len() <= 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || !matches!(bytes[2], b'/' | b'\\')
        || (value != normal && normal.contains('/'))
    {
        return Err(denied());
    }
    for part in normal[3..].split(['\\', '/']) {
        relative::check_name(part)?;
    }
    Ok(())
}

fn fixed(path: &Path) -> io::Result<()> {
    local_name(path)?;
    let bytes = path
        .to_str()
        .ok_or_else(denied)?
        .trim_start_matches(r"\\?\")
        .as_bytes();
    let drive = [u16::from(bytes[0]), 58, 92, 0];
    // SAFETY: a terminated drive root, before opening a mapped share.
    if unsafe { GetDriveTypeW(drive.as_ptr()) } != DRIVE_FIXED {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(())
}

/// Compare spellings while allowing Win32 separator/case differences and
/// the verbatim disk prefix. Never use a name comparison as an identity check.
pub fn same_name(original: &Path, canonical: &Path) -> io::Result<()> {
    let normalize = |path: &Path| -> io::Result<Vec<u16>> {
        local_name(path)?;
        Ok(path
            .to_str()
            .ok_or_else(denied)?
            .trim_start_matches(r"\\?\")
            .replace('/', r"\")
            .encode_utf16()
            .collect())
    };
    let a = normalize(original)?;
    let b = normalize(canonical)?;
    // SAFETY: both slices are retained for this ordinal comparison.
    if unsafe { CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1) }
        != CSTR_EQUAL
    {
        return Err(denied());
    }
    Ok(())
}

pub struct Directory {
    original: PathBuf,
    canonical: PathBuf,
    _pins: Vec<File>,
}

impl Directory {
    pub fn pin(path: &Path) -> io::Result<Self> {
        fixed(path)?;
        let pins = relative::pin_directory(path)?;
        let directory = pins.last().ok_or_else(denied)?;
        let canonical = path.canonicalize()?;
        same_name(path, &canonical)?;
        if !relative::local_ntfs(path, directory)?
            || identity(directory)? != identity(&relative::open_root(&canonical)?)?
        {
            return Err(denied());
        }
        Ok(Self {
            original: path.to_owned(),
            canonical,
            _pins: pins,
        })
    }

    pub fn path(&self) -> &Path {
        &self.canonical
    }

    pub fn original(&self) -> &Path {
        &self.original
    }

    /// The candidate and all its parents must be pinned independently
    /// before calling this. The original name must descend from this root.
    pub fn require_member(&self, candidate: &Path) -> io::Result<()> {
        local_name(candidate)?;
        if candidate == self.original || !candidate.starts_with(&self.original) {
            return Err(denied());
        }
        let canonical = candidate.canonicalize()?;
        same_name(candidate, &canonical)?;
        if canonical == self.canonical || !canonical.starts_with(&self.canonical) {
            return Err(denied());
        }
        Ok(())
    }
}

/// Retain the returned file and all directory handles through execution.
/// Reject short-name aliases and writable loader directories.
pub fn pin_executable(path: &Path) -> io::Result<(File, Vec<File>)> {
    fixed(path)?;
    let parents = relative::pin_parents(path)?;
    let dir = parents.last().ok_or_else(denied)?;
    if !relative::local_ntfs(path, dir)? {
        return Err(denied());
    }
    let file = File::options()
        .access_mode(FILE_GENERIC_READ | FILE_EXECUTE)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let id = identity(&file)?;
    if !file.metadata()?.is_file() {
        return Err(denied());
    }
    validate_installation(path)?;
    let canonical = path.canonicalize()?;
    same_name(path, &canonical)?;
    if identity(&File::open(&canonical)?)? != id {
        return Err(denied());
    }
    Ok((file, parents))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_unambiguous_local_paths_are_accepted() {
        for input in [
            r"\\peer\share\core.exe",
            r"\\?\UNC\peer\share",
            r"\\.\C:\image",
            r"C:bin\tool.exe",
            r"C:\path\..\tool.exe",
            r"C:\dir.\x",
            r"C:\aux.txt",
            r"C:\path\\x",
            r"C:\x:y",
            r"C:\path\.\a",
            r"C:\path\file ",
        ] {
            assert!(local_name(Path::new(input)).is_err(), "{input}");
        }
        same_name(
            Path::new(r"c:/インストール A/core.exe"),
            Path::new(r"\\?\C:\インストール A\core.exe"),
        )
        .unwrap();
        assert!(
            same_name(
                Path::new(r"C:\PROGRA~1\x"),
                Path::new(r"C:\Program Files\x")
            )
            .is_err()
        );
    }
}
