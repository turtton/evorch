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

use std::{
    ffi::OsString,
    os::windows::ffi::{OsStrExt, OsStringExt},
    ptr::null_mut,
};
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

#[derive(Debug)]
pub struct Directory {
    original: PathBuf,
    canonical: PathBuf,
    _pins: Vec<File>,
}

impl Directory {
    pub fn pin(path: &Path) -> io::Result<Self> {
        fixed(path)?;
        Self::from_pins(path, relative::pin_directory(path)?)
    }

    /// As for pin, with private creation of missing descendants and a
    /// required user-only ACL on the final directory, including on reuse.
    pub fn pin_or_create_private(path: &Path) -> io::Result<Self> {
        fixed(path)?;
        let root = path.ancestors().last().ok_or_else(denied)?;
        let volume = relative::open_root(root)?;
        if !relative::local_ntfs(path, &volume)? {
            return Err(denied());
        }
        let suffix = path.strip_prefix(root).map_err(|_| denied())?;
        for part in suffix.iter() {
            relative::check_long_name(part.to_str().ok_or_else(denied)?)?;
        }
        let pins = relative::pin_or_create(volume, suffix)?;
        let directory = Self::from_pins(path, pins)?;
        relative::verify_private_directory(directory.handle())?;
        Ok(directory)
    }

    fn from_pins(path: &Path, pins: Vec<File>) -> io::Result<Self> {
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

    /// For Win32 clients such as Git that do not accept verbatim paths.
    /// Strip the prefix only after pinning, and prove the result names the
    /// same directory, with exactly the same long name.
    pub fn dos_path(&self) -> io::Result<&Path> {
        let text = self.canonical.to_str().ok_or_else(denied)?;
        let path = Path::new(text.strip_prefix(r"\\?\").unwrap_or(text));
        local_name(path)?;
        if path.as_os_str().encode_wide().count() >= 260
            || identity(&relative::open_root(path)?)? != identity(self.handle())?
            || path.canonicalize()?.as_os_str() != self.canonical.as_os_str()
        {
            return Err(denied());
        }
        Ok(path)
    }

    pub(crate) fn into_pins(self) -> Vec<File> {
        self._pins
    }

    /// A traversal handle. Keep the directory pinned through the operation.
    pub fn handle(&self) -> &File {
        // pin requires a final handle even for the volume root.
        self._pins.last().expect("pinned directory")
    }

    /// Compare the pinned objects as well as their long names. A volume
    /// can be reachable through more than one local drive.
    pub fn contains_directory(&self, other: &Self) -> io::Result<bool> {
        if self.canonical.components().count() <= other.canonical.components().count()
            && crate::overlap(&self.canonical, &other.canonical)?
        {
            return Ok(true);
        }
        Ok(self.relative_directory(other)?.is_some())
    }

    /// Deny comparison for agent-writable roots, including a lazy scratch
    /// directory below a short TEMP spelling. Never use this to grant access.
    pub fn in_writable_region(&self, region: &Path) -> io::Result<bool> {
        match Self::comparison_root(region)? {
            Some(long) => long.contains_directory(self),
            None => Ok(false),
        }
    }

    /// Exclude an existing protected root in either direction. Only this
    /// deny comparison accepts a TEMP alias. Installations still require
    /// their original long names.
    pub fn overlaps_existing(&self, region: &Path) -> io::Result<bool> {
        let long = Self::comparison_root(region)?.ok_or_else(denied)?;
        Ok(long.contains_directory(self)? || self.contains_directory(&long)?)
    }

    fn comparison_root(region: &Path) -> io::Result<Option<Self>> {
        fixed(region)?;
        let root = region.ancestors().last().ok_or_else(denied)?;
        let volume = relative::open_root(root)?;
        if !relative::local_ntfs(root, &volume)? {
            return Err(denied());
        }
        let suffix = region.strip_prefix(root).map_err(|_| denied())?;
        let pins = match relative::pin_descendants(volume, suffix) {
            Ok(pins) => pins,
            // A missing child under an existing, verified parent cannot
            // contain the already pinned directory. A missing drive failed above.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let long = Self::pin(&region.canonicalize()?)?;
        if identity(pins.last().ok_or_else(denied)?)? != identity(long.handle())? {
            return Err(denied());
        }
        Ok(Some(long))
    }

    /// Return the suffix below this *object* if it is in the other
    /// directory's pinned chain, including an alternate drive mapping.
    pub fn relative_directory<'a>(&self, other: &'a Self) -> io::Result<Option<&'a Path>> {
        let id = identity(self.handle())?;
        for (depth, pin) in other._pins.iter().rev().enumerate() {
            if identity(pin)? == id {
                let ancestor = other.path().ancestors().nth(depth).ok_or_else(denied)?;
                return other
                    .path()
                    .strip_prefix(ancestor)
                    .map(Some)
                    .map_err(|_| denied());
            }
        }
        Ok(None)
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

/// The native Git for Windows executable in the machine installation.
/// Do not search PATH, probe a project directory or invoke the cmd shim.
#[derive(Debug)]
pub struct MachineGit {
    path: PathBuf,
    _directory: Directory,
    _image: File,
}

impl MachineGit {
    pub fn pin() -> io::Result<Self> {
        let base = Directory::pin(&program_files()?.join("Git"))?;
        let bin = if base.original().join("ucrt64").try_exists()? {
            r"ucrt64\bin"
        } else {
            r"mingw64\bin"
        };
        let directory = Directory::pin(&base.original().join(bin))?;
        let path = directory.dos_path()?.join("git.exe");
        // Git for Windows may hard link its own builtins. The ACL applies
        // to the object, including its aliases. Hold the image against
        // writes and deletion from all names, and validate its loader dir.
        let image = File::options()
            .access_mode(FILE_GENERIC_READ | FILE_EXECUTE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        validate_installation(&path)?;
        same_name(&path, &path.canonicalize()?)?;
        Ok(Self {
            path,
            _directory: directory,
            _image: image,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn writable_region_comparison_handles_temp_aliases_and_lazy_creation() {
        let dir = tempfile::tempdir().unwrap();
        let pinned = Directory::pin(&dir.path().canonicalize().unwrap()).unwrap();
        assert!(pinned.in_writable_region(dir.path()).unwrap());
        assert!(
            pinned
                .in_writable_region(dir.path().parent().unwrap())
                .unwrap()
        );
        assert!(!pinned.in_writable_region(&dir.path().join("lazy")).unwrap());
        assert!(pinned.overlaps_existing(&dir.path().join("lazy")).is_err());
        let child = dir.path().join("a child with a long name");
        std::fs::create_dir(&child).unwrap();
        assert!(pinned.overlaps_existing(&child).unwrap());
        assert!(
            pinned
                .overlaps_existing(dir.path().parent().unwrap())
                .unwrap()
        );
        assert!(
            !pinned
                .overlaps_existing(tempfile::tempdir().unwrap().path())
                .unwrap()
        );
        for invalid in [r"\\peer\share", r"C:relative", r"C:\dir\..\other"] {
            assert!(pinned.in_writable_region(Path::new(invalid)).is_err());
        }
    }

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
