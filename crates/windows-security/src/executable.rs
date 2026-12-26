//! An executable that only trusted principals can change, pinned while it is used
//! (#1954 W8). The file and every directory above it are checked, then held open sharing
//! reads only, so nothing can write, rename, delete or replace what was checked.
use crate::{Local, checked_trustee, file_information, sid_string, user};
use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf, Prefix},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{ERROR_SUCCESS, GENERIC_ALL, GENERIC_WRITE},
    Security::{Authorization::*, *},
    Storage::FileSystem::*,
    System::SystemServices::{
        ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE, ACCESS_DENIED_CALLBACK_ACE_TYPE,
        ACCESS_DENIED_CALLBACK_OBJECT_ACE_TYPE, ACCESS_DENIED_OBJECT_ACE_TYPE,
    },
};

/// Where an object sits between the volume root and the executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    /// Above the executable's directory. Others may add entries here (the default of the
    /// system volume), which changes nothing that exists.
    Ancestor,
    /// The executable's directory: an added entry could be loaded by the executable.
    AppDir,
    File,
}

const WRITE_TYPE: u32 = FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_WRITE_EA
    | FILE_WRITE_ATTRIBUTES
    | FILE_DELETE_CHILD
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER
    | GENERIC_WRITE
    | GENERIC_ALL;

impl Level {
    /// The rights that nobody but a trusted principal may hold at this level.
    fn dangerous(self) -> u32 {
        match self {
            Self::Ancestor => WRITE_TYPE & !(FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY),
            Self::AppDir | Self::File => WRITE_TYPE,
        }
    }
}

/// The current user, SYSTEM, Administrators and TrustedInstaller, as SID strings.
struct Trusted([String; 4]);

impl Trusted {
    fn current() -> io::Result<Self> {
        // SAFETY: user retains the token information for this callback.
        let current = user(|sid| unsafe { sid_string(sid) })?;
        Ok(Self([
            current,
            "S-1-5-18".to_owned(),
            "S-1-5-32-544".to_owned(),
            "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464".to_owned(),
        ]))
    }
}

fn refused(path: &Path, check: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("untrusted executable path: {}: {check}", path.display()),
    )
}

/// An owner or a write grant outside [`Trusted`] is refused. Deny and inherit-only ACEs
/// grant nothing on the object itself; an ACE of another type is judged by its mask alone.
///
/// # Safety
/// `owner` and `dacl` are null or point into a live security descriptor.
unsafe fn judge(
    owner: PSID,
    dacl: *const ACL,
    level: Level,
    trusted: &Trusted,
) -> Result<(), String> {
    let name = |sid: PSID| {
        // SAFETY: the caller keeps the descriptor holding the SID alive.
        unsafe { sid_string(sid) }.map_err(|e| format!("unreadable SID: {e}"))
    };
    if owner.is_null() {
        return Err("no owner".to_owned());
    }
    let owner = name(owner)?;
    if !trusted.0.contains(&owner) {
        return Err(format!("untrusted owner {owner}"));
    }
    if dacl.is_null() {
        return Err("no DACL".to_owned());
    }
    // SAFETY: a non-null DACL of the live descriptor.
    for index in 0..u32::from(unsafe { (*dacl).AceCount }) {
        let mut ace = null_mut();
        // SAFETY: the index is below the ACE count.
        if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
            return Err("an ACE cannot be read".to_owned());
        }
        // SAFETY: every ACE starts with its header.
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        let kind = u32::from(header.AceType);
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
            || matches!(
                kind,
                ACCESS_DENIED_ACE_TYPE
                    | ACCESS_DENIED_OBJECT_ACE_TYPE
                    | ACCESS_DENIED_CALLBACK_ACE_TYPE
                    | ACCESS_DENIED_CALLBACK_OBJECT_ACE_TYPE
            )
        {
            continue;
        }
        if usize::from(header.AceSize) < size_of::<ACE_HEADER>() + size_of::<u32>() {
            return Err("malformed ACE".to_owned());
        }
        // SAFETY: every access ACE type keeps its mask right after the header.
        let mask = unsafe { (*ace.cast::<ACCESS_ALLOWED_ACE>()).Mask };
        if mask & level.dangerous() == 0 {
            continue;
        }
        if kind != ACCESS_ALLOWED_ACE_TYPE {
            return Err(format!("ACE type {kind} with mask {mask:#x}"));
        }
        // SAFETY: an ACCESS_ALLOWED_ACE of the live ACL.
        let sid = unsafe { checked_trustee(ace) }.ok_or("malformed ACE trustee")?;
        let sid = name(sid)?;
        if !trusted.0.contains(&sid) {
            return Err(format!("ACE for trustee {sid} with mask {mask:#x}"));
        }
    }
    Ok(())
}

fn judge_object(file: &File, level: Level, trusted: &Trusted) -> Result<(), String> {
    let mut owner = null_mut();
    let mut dacl = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: live handle; owner and dacl point into the returned descriptor.
    let code = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code as i32).to_string());
    }
    let _descriptor = Local(descriptor);
    // SAFETY: the descriptor lives until the end of this function.
    unsafe { judge(owner, dacl, level, trusted) }
}

/// Why `name` could mean something else to NT than what it spells, if it could.
fn ambiguous(name: &OsStr) -> Option<&'static str> {
    let wide: Vec<u16> = name.encode_wide().collect();
    if wide.is_empty() {
        return Some("empty name");
    }
    let forbidden: Vec<u16> = "<>:\"/\\|?*".encode_utf16().collect();
    if wide.iter().any(|c| *c < 32 || forbidden.contains(c)) {
        return Some("forbidden character");
    }
    if matches!(wide.last(), Some(&c) if c == u16::from(b'.') || c == u16::from(b' ')) {
        return Some("trailing dot or space");
    }
    let text = String::from_utf16_lossy(&wide);
    let stem = text.split('.').next().unwrap_or_default();
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    let port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|rest| {
            let mut rest = rest.chars();
            matches!(rest.next(), Some('0'..='9' | '¹' | '²' | '³')) && rest.next().is_none()
        });
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    );
    (port || device).then_some("reserved device name")
}

/// The volume root, each directory and the executable, for a `X:\...\name.exe` path whose
/// Win32 spelling reaches NT unchanged. Every other form is refused, never converted.
fn levels(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut components = path.components();
    let drive = match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) => drive,
            _ => return Err(refused(path, "not a drive letter path")),
        },
        _ => return Err(refused(path, "not a drive letter path")),
    };
    if components.next() != Some(Component::RootDir) {
        return Err(refused(path, "not an absolute path"));
    }
    let mut current = PathBuf::from(format!("{}:\\", char::from(drive)));
    let mut levels = vec![current.clone()];
    for component in components {
        let Component::Normal(name) = component else {
            return Err(refused(path, "relative component"));
        };
        if let Some(why) = ambiguous(name) {
            return Err(refused(path, why));
        }
        current.push(name);
        levels.push(current.clone());
    }
    if levels.len() < 2
        || !current
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    {
        return Err(refused(path, "not an .exe file"));
    }
    if current.as_os_str().encode_wide().count() >= 260 {
        return Err(refused(path, "path of 260 characters or more"));
    }
    Ok(levels)
}

/// Whether the handle is the root directory of its volume (a `subst` drive is not).
fn is_volume_root(directory: &File) -> io::Result<bool> {
    // FILE_NAME_INFO: a byte length, then that much UTF-16.
    let mut buffer = [0u32; 131];
    // SAFETY: live handle and an aligned, writable buffer of the given size.
    if unsafe {
        GetFileInformationByHandleEx(
            directory.as_raw_handle(),
            FileNameInfo,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // The only answer accepted is a single `\`.
    Ok(buffer[0] == 2 && buffer[1] as u16 == u16::from(b'\\'))
}

/// An executable file that was checked and cannot be changed until this value is dropped.
pub struct TrustedExecutable {
    path: PathBuf,
    _file: File,
    _ancestors: Vec<File>,
}

impl TrustedExecutable {
    /// Check `path` from the volume root down and pin every level.
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut levels = levels(path)?;
        let path = levels.pop().ok_or_else(|| refused(path, "empty path"))?;
        let trusted = Trusted::current()?;
        let context = |at: &Path, e: io::Error| {
            io::Error::new(e.kind(), format!("cannot pin {}: {e}", at.display()))
        };
        let mut ancestors = Vec::with_capacity(levels.len());
        for (index, directory) in levels.iter().enumerate() {
            let handle = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                .open(directory)
                .map_err(|e| context(directory, e))?;
            if index == 0 && !is_volume_root(&handle).map_err(|e| context(directory, e))? {
                return Err(refused(directory, "not the root of a volume"));
            }
            file_information(&handle).map_err(|e| context(directory, e))?;
            if !handle.metadata()?.is_dir() {
                return Err(refused(directory, "not a directory"));
            }
            let level = if index + 1 == levels.len() {
                Level::AppDir
            } else {
                Level::Ancestor
            };
            judge_object(&handle, level, &trusted).map_err(|why| refused(directory, why))?;
            ancestors.push(handle);
        }
        let file = OpenOptions::new()
            .access_mode(FILE_GENERIC_READ | FILE_EXECUTE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
            .map_err(|e| context(&path, e))?;
        file_information(&file).map_err(|e| context(&path, e))?;
        if !file.metadata()?.is_file() {
            return Err(refused(&path, "not a regular file"));
        }
        judge_object(&file, Level::File, &trusted).map_err(|why| refused(&path, why))?;
        Ok(Self {
            path,
            _file: file,
            _ancestors: ancestors,
        })
    }

    /// The path that was checked; use it, not the one given to [`Self::open`].
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;

    fn verdict(sddl: &str, level: Level) -> Result<(), String> {
        let wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut descriptor = null_mut();
        // SAFETY: terminated UTF-16 and a writable output.
        assert_ne!(
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    null_mut(),
                )
            },
            0,
            "{sddl}: {}",
            io::Error::last_os_error()
        );
        let _descriptor = Local(descriptor);
        let (mut owner, mut dacl, mut present, mut defaulted) = (null_mut(), null_mut(), 0, 0);
        // SAFETY: the converted descriptor is live; the outputs point into it.
        unsafe {
            assert_ne!(
                GetSecurityDescriptorOwner(descriptor, &mut owner, &mut defaulted),
                0
            );
            assert_ne!(
                GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted),
                0
            );
            if present == 0 {
                dacl = null_mut();
            }
            judge(owner, dacl, level, &Trusted::current().unwrap())
        }
    }

    #[test]
    fn only_trusted_principals_may_change_what_exists() {
        let trusted = Trusted::current().unwrap();
        let levels = [Level::Ancestor, Level::AppDir, Level::File];
        for owner in &trusted.0 {
            let full = trusted
                .0
                .iter()
                .map(|sid| format!("(A;;FA;;;{sid})"))
                .collect::<String>();
            // Read and execute for others, a deny entry and an inherit-only grant.
            let sddl = format!("O:{owner}D:{full}(A;;0x1200a9;;;BU)(D;;FA;;;WD)(A;OICIIO;FA;;;WD)");
            for level in levels {
                verdict(&sddl, level).unwrap();
            }
        }
        let me = &trusted.0[0];
        let with = |mask: u32| format!("O:{me}D:(A;;FA;;;{me})(A;;{mask:#x};;;AU)");
        // Adding entries is allowed above the executable's directory only.
        for mask in [0x2, 0x4, 0x6] {
            verdict(&with(mask), Level::Ancestor).unwrap();
        }
        // Delete child, WRITE_DAC, WRITE_OWNER, DELETE, Modify and generic write.
        for mask in [
            0x40,
            0x0004_0000,
            0x0008_0000,
            0x0001_0000,
            0x0013_01bf,
            0x4000_0000,
        ] {
            verdict(&with(mask), Level::Ancestor).unwrap_err();
        }
        for mask in [0x4, 0x2, 0x100, 0x10, 0x40, 0x0001_0000] {
            verdict(&with(mask), Level::AppDir).unwrap_err();
            verdict(&with(mask), Level::File).unwrap_err();
        }
        for level in levels {
            verdict(&format!("O:WDD:(A;;FA;;;{me})"), level).unwrap_err();
            verdict(&format!("O:{me}D:NO_ACCESS_CONTROL"), level).unwrap_err();
        }
    }

    #[test]
    fn only_unambiguous_drive_paths_are_accepted() {
        let long = format!(r"C:\{}\a.exe", "d".repeat(260));
        for bad in [
            r"C:\dir.\a.exe",
            r"C:\dir \a.exe",
            r"C:\dir\a.exe.",
            r"C:\dir\a.exe ",
            r"C:\dir\CON.exe",
            r"C:\nul\x.exe",
            r"C:\dir\com1.exe",
            r"C:\dir\LPT¹.exe",
            r"\\?\C:\dir\a.exe",
            r"\\?\UNC\server\share\a.exe",
            r"\\server\share\a.exe",
            r"\\.\C:\a.exe",
            r"C:a.exe",
            r"dir\a.exe",
            r"\dir\a.exe",
            r"C:\dir\a.exe:stream",
            r"C:\dir\a.txt:s.exe",
            r"C:\dir\a<b.exe",
            r"C:\dir\a>b.exe",
            r"C:\dir\a|b.exe",
            r"C:\dir\a?.exe",
            r"C:\dir\a*.exe",
            "C:\\dir\\a\".exe",
            "C:\\dir\\a\u{1}.exe",
            r"C:\dir\..\a.exe",
            r"C:\dir\a.txt",
            r"C:\dir\a",
            r"C:\",
            long.as_str(),
        ] {
            let error = levels(Path::new(bad)).expect_err(bad);
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{bad}");
        }
        for good in [
            r"C:\dir\a.exe",
            r"C:/dir with space/日本.EXE",
            r"C:\console\com10.exe",
        ] {
            levels(Path::new(good)).expect(good);
        }
    }

    /// `<temp>\outer\app\core.exe`, owned by the current user or Administrators.
    fn tree() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let outer = temp.path().join("outer");
        let app = outer.join("app");
        fs::create_dir_all(&app).unwrap();
        let exe = app.join("core.exe");
        fs::write(&exe, b"MZ").unwrap();
        (temp, outer, app, exe)
    }

    #[test]
    fn what_was_checked_cannot_change_until_dropped() {
        let (temp, outer, app, exe) = tree();
        let write = || OpenOptions::new().write(true).open(&exe);
        let add_file = |directory: &Path| {
            OpenOptions::new()
                .access_mode(FILE_ADD_FILE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(directory)
        };
        let sharing = |error: io::Error| {
            assert_eq!(
                error.raw_os_error(),
                Some(ERROR_SHARING_VIOLATION as i32),
                "{error}"
            );
        };
        let pinned = TrustedExecutable::open(&exe).unwrap();
        sharing(write().unwrap_err());
        sharing(add_file(&app).unwrap_err());
        sharing(add_file(&outer).unwrap_err());
        fs::rename(&exe, app.join("moved.exe")).unwrap_err();
        fs::rename(&outer, temp.path().join("moved")).unwrap_err();
        drop(pinned);
        drop(write().unwrap());
        drop(add_file(&app).unwrap());
        drop(add_file(&outer).unwrap());
        fs::rename(&exe, app.join("moved.exe")).unwrap();
        fs::rename(&outer, temp.path().join("moved")).unwrap();
    }

    fn icacls(path: &Path, rights: &str) {
        let status = Command::new("icacls")
            .arg(path)
            .arg("/grant")
            .arg(format!("*S-1-1-0:{rights}"))
            .status()
            .unwrap();
        assert!(status.success(), "icacls {rights}: {status}");
    }

    #[test]
    fn real_access_lists_and_junctions_are_judged() {
        let (_temp, outer, _app, exe) = tree();
        icacls(&outer, "(AD,WD)");
        TrustedExecutable::open(&exe).unwrap();
        let denied = |exe: &Path| {
            let error = TrustedExecutable::open(exe)
                .map(|_| ())
                .expect_err("must be refused");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        };
        for rights in ["(DC)", "(WDAC)"] {
            let (_temp, outer, _app, exe) = tree();
            icacls(&outer, rights);
            denied(&exe);
        }
        let (_temp, _outer, app, exe) = tree();
        icacls(&app, "(AD)");
        denied(&exe);
        let (_temp, _outer, _app, exe) = tree();
        icacls(&exe, "(W)");
        denied(&exe);

        let (temp, outer, _app, _exe) = tree();
        let link = temp.path().join("link");
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outer)
            .status()
            .unwrap();
        assert!(status.success(), "mklink: {status}");
        denied(&link.join("app").join("core.exe"));
    }

    /// Removes the `subst` drive it made.
    struct Subst(String);
    impl Drop for Subst {
        fn drop(&mut self) {
            let _ = Command::new("subst").arg(&self.0).arg("/D").status();
        }
    }

    #[test]
    fn a_substituted_drive_is_not_a_volume_root() {
        let (_temp, outer, _app, exe) = tree();
        TrustedExecutable::open(&exe).unwrap();
        let letter = ('D'..='Z')
            .rev()
            .find(|letter| !Path::new(&format!("{letter}:\\")).exists())
            .expect("a free drive letter");
        let drive = format!("{letter}:");
        let status = Command::new("subst")
            .arg(&drive)
            .arg(&outer)
            .status()
            .unwrap();
        assert!(status.success(), "subst: {status}");
        let _subst = Subst(drive.clone());
        let through = PathBuf::from(format!(r"{drive}\app\core.exe"));
        assert!(through.is_file());
        let error = TrustedExecutable::open(&through)
            .map(|_| ())
            .expect_err("must be refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        assert!(error.to_string().contains("root of a volume"), "{error}");
    }
}
