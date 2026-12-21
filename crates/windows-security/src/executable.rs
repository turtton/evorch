//! Check the installed binary and the directories used to reach it before launch.
use super::*;
use std::os::windows::fs::MetadataExt;
use windows_sys::Win32::{
    Foundation::{GENERIC_ALL, GENERIC_WRITE},
    System::SystemServices::ACCESS_DENIED_ACE_TYPE,
};

/// Select Windows PowerShell from the OS system directory. Neither the
/// project nor the inherited PATH may select a shell or a profile.
pub fn system_powershell() -> io::Result<std::path::PathBuf> {
    let path = system_directory()?.join(r"WindowsPowerShell\v1.0\powershell.exe");
    validate_executable(&path)?;
    Ok(path)
}

pub fn system_directory() -> io::Result<std::path::PathBuf> {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buffer = [0u16; 1024];
    // SAFETY: writable for the supplied number of UTF-16 units.
    let n = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if n == 0 || n >= buffer.len() {
        return Err(io::Error::last_os_error());
    }
    Ok(OsString::from_wide(&buffer[..n]).into())
}

pub fn validate_executable(path: &Path) -> io::Result<()> {
    validate(path, "exe", false)
}
pub fn validate_library(path: &Path) -> io::Result<()> {
    validate(path, "dll", false)
}
/// An alternate Core also needs a trusted loader directory. Check who
/// can add a DLL or an executable next to the selected image.
pub fn validate_installation(path: &Path) -> io::Result<()> {
    validate_component(path, "exe")
}

pub(crate) fn validate_component(path: &Path, extension: &str) -> io::Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(denied)?;
    relative::check_name(name)?;
    validate(path, extension, true)
}
fn validate(path: &Path, extension: &str, installation: bool) -> io::Result<()> {
    if !path.is_absolute()
        || !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(extension))
    {
        return Err(denied());
    }
    // The Windows system volume and Program Files can belong to TrustedInstaller.
    let installer: Vec<_> = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464\0"
        .encode_utf16()
        .collect();
    let mut sid = null_mut();
    // SAFETY: terminated SID string and writable output pointer. Local frees it.
    if unsafe { ConvertStringSidToSidW(installer.as_ptr(), &mut sid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let installer = Local(sid);
    user(|current| {
        for (index, part) in path.ancestors().enumerate() {
            let file = OpenOptions::new()
                .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                .open(part)?;
            let meta = file.metadata()?;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || (if index == 0 {
                    !meta.is_file()
                } else {
                    !meta.is_dir()
                })
            {
                return Err(denied());
            }
            let mut owner = null_mut();
            let mut dacl = null_mut();
            let mut descriptor = null_mut();
            // SAFETY: file stays open and all output pointers have the required types.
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
                return Err(io::Error::from_raw_os_error(code as i32));
            }
            let _descriptor = Local(descriptor);
            if owner.is_null() || dacl.is_null() {
                return Err(denied());
            }
            // SAFETY: SIDs and ACEs come from the kernel's security descriptor.
            // The descriptor and the current user's token outlive every comparison.
            unsafe {
                let trusted = |sid| {
                    EqualSid(sid, current) != 0
                        || EqualSid(sid, installer.0) != 0
                        || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                        || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
                };
                if !trusted(owner) {
                    return Err(denied());
                }
                // An ancestor may allow users to create unrelated children. Only
                // replacement of our path component or ACL changes are relevant.
                let mut dangerous = DELETE | WRITE_DAC | WRITE_OWNER | GENERIC_ALL;
                if index == 0 {
                    dangerous |= GENERIC_WRITE
                        | FILE_WRITE_DATA
                        | FILE_APPEND_DATA
                        | FILE_WRITE_ATTRIBUTES
                        | FILE_WRITE_EA;
                } else {
                    dangerous |= FILE_DELETE_CHILD;
                    if installation && index == 1 {
                        dangerous |= GENERIC_WRITE
                            | FILE_ADD_FILE
                            | FILE_ADD_SUBDIRECTORY
                            | FILE_WRITE_ATTRIBUTES
                            | FILE_WRITE_EA;
                    }
                }
                for i in 0..(*dacl).AceCount {
                    let mut ace = null_mut();
                    if GetAce(dacl, i.into(), &mut ace) == 0 {
                        return Err(denied());
                    }
                    let header = &*ace.cast::<ACE_HEADER>();
                    let kind = u32::from(header.AceType);
                    if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
                        || kind == ACCESS_DENIED_ACE_TYPE
                    {
                        continue;
                    }
                    if kind != ACCESS_ALLOWED_ACE_TYPE {
                        return Err(denied());
                    }
                    let trustee = checked_trustee(ace)?;
                    let allow = ace.cast::<ACCESS_ALLOWED_ACE>();
                    if (*allow).Mask & dangerous != 0 && !trusted(trustee) {
                        return Err(denied());
                    }
                }
            }
        }
        Ok(())
    })
}

#[test]
fn an_alternate_image_requires_a_trusted_loader_directory() {
    let root = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
    let bin = root.path().join("bin");
    let name: Vec<_> = bin.as_os_str().encode_wide().chain([0]).collect();
    // This disposable directory grants creation only on the immediate
    // parent. Nothing is inherited by the (inert) test file.
    with_directory_security("(A;;0x2;;;BU)", |attrs| {
        // SAFETY: the descriptor and terminated name live through creation.
        if unsafe { CreateDirectoryW(name.as_ptr(), attrs) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
    .unwrap();
    let path = bin.join("test.exe");
    std::fs::write(&path, b"fixture").unwrap();
    validate_executable(&path).unwrap();
    assert_eq!(
        validate_installation(&path).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    let private = bin.join("protected");
    create_private(&private).unwrap();
    let trusted = private.join("test.exe");
    std::fs::write(&trusted, b"fixture").unwrap();
    validate_installation(&trusted).unwrap();
}
