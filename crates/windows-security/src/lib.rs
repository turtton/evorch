//! Windows object ownership checks shared by the launcher, Core and private data stores.
//! New private directories have a protected DACL. Files and directories inside inherit it.
#![cfg(windows)]
pub mod appcontainer;
#[cfg(feature = "diff-worker")]
pub mod diff_worker;
mod git_head;
mod git_index;
mod git_patch;
mod git_status;
pub mod installation;
pub mod job;
pub mod measurement;
mod private_file;
pub mod startup;
pub mod terminal;
pub use private_file::{create_file, publish, replace_private_if};
mod executable;
pub use executable::{
    system_directory, system_powershell, validate_executable, validate_installation,
    validate_library,
};

use std::{
    ffi::{OsString, c_void},
    fs::{File, OpenOptions},
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{ERROR_SUCCESS, LocalFree},
    Security::{Authorization::*, *},
    Storage::FileSystem::*,
    System::{
        SystemServices::ACCESS_ALLOWED_ACE_TYPE,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

struct Local(*mut c_void);
impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: Local owns one allocation returned by the security API.
        unsafe {
            LocalFree(self.0);
        }
    }
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "expected a private object owned by the current Windows user",
    )
}

fn user<T>(check: impl FnOnce(PSID) -> io::Result<T>) -> io::Result<T> {
    let mut token = null_mut();
    // SAFETY: valid output storage. A successful call transfers a token handle to us.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut size = 0;
    // SAFETY: first call queries the required buffer size.
    unsafe {
        GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size);
    }
    if size < size_of::<TOKEN_USER>() as u32 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    // SAFETY: aligned and sized for TOKEN_USER and the trailing SID, live for check.
    unsafe {
        let record = buf.as_mut_ptr().cast::<TOKEN_USER>();
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            record.cast(),
            size,
            &mut size,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        check((*record).User.Sid)
    }
}

/// Run a Windows creation call with a non-inheritable handle, an explicit user owner
/// and a protected DACL granting only that user access. Do not retain the pointer.
pub fn with_private_security<T>(
    callback: impl FnOnce(*mut SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    with_directory_security("", callback)
}

/// # Safety
/// The supplied SID must remain valid for the duration of this call.
unsafe fn sid_string(sid: PSID) -> io::Result<String> {
    let mut string = null_mut();
    // SAFETY: valid SID, ownership of the zero-terminated string goes to Local.
    if unsafe { ConvertSidToStringSidW(sid, &mut string) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _text = Local(string.cast());
    let mut len = 0;
    let name = unsafe {
        while *string.add(len) != 0 {
            len += 1;
        }
        OsString::from_wide(std::slice::from_raw_parts(string, len))
    };
    Ok(name.to_string_lossy().into_owned())
}

// The caller may extend this ACL only when creating a new disposable
// staging directory. No existing object ever receives a grant.
fn with_directory_security<T>(
    extra: &str,
    callback: impl FnOnce(*mut SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    user(|sid| {
        // SAFETY: user retains the token information for this callback.
        let name = unsafe { sid_string(sid)? };
        let sddl: Vec<_> = format!("O:{name}D:P(A;OICI;FA;;;{name}){extra}\0")
            .encode_utf16()
            .collect();
        let mut descriptor = null_mut();
        // SAFETY: terminated UTF-16, the descriptor lives through the creation call.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let descriptor = Local(descriptor);
        callback(&mut SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        })
    })
}

fn verify(
    handle: &impl AsRawHandle,
    kind: SE_OBJECT_TYPE,
    private: bool,
    scratch: Option<&appcontainer::ScratchOwner>,
) -> io::Result<()> {
    user(|sid| {
        let mut owner = null_mut();
        let mut dacl = null_mut();
        let mut descriptor = null_mut();
        let info = if private {
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION
        } else {
            OWNER_SECURITY_INFORMATION
        };
        // SAFETY: GetSecurityInfo returns pointers into the same owned descriptor.
        let code = unsafe {
            GetSecurityInfo(
                handle.as_raw_handle(),
                kind,
                info,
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
        // SAFETY: the security descriptor and user token remain live for every ACL access.
        unsafe {
            if owner.is_null()
                || (EqualSid(owner, sid) == 0
                    && (private
                        || scratch.is_none()
                        || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) == 0))
            {
                return Err(denied());
            }
            if !private {
                return Ok(());
            }
            if dacl.is_null() || (*dacl).AceCount != 1 {
                return Err(denied());
            }
            let mut ace = null_mut();
            if GetAce(dacl, 0, &mut ace) == 0 {
                return Err(denied());
            }
            let header = &*ace.cast::<ACE_HEADER>();
            if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
                || u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
            {
                return Err(denied());
            }
            let trustee = checked_trustee(ace)?;
            let allow = ace.cast::<ACCESS_ALLOWED_ACE>();
            if EqualSid(trustee, sid) == 0 || (*allow).Mask != FILE_ALL_ACCESS {
                return Err(denied());
            }
        }
        Ok(())
    })
}

pub fn verify_owner(handle: &impl AsRawHandle) -> io::Result<()> {
    verify(handle, SE_KERNEL_OBJECT, false, None)
}

// Keep hard links distinct from an ACL, reparse or identity error. Importers
// may omit an unrelated build tree, but can never read the linked file.
#[derive(Debug)]
struct MultipleLinks;
impl std::fmt::Display for MultipleLinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("expected a file with exactly one link")
    }
}
impl std::error::Error for MultipleLinks {}

/// Return volume and file index for a regular object, refusing reparse points and hard-linked files.
pub fn identity(file: &File) -> io::Result<(u64, u64)> {
    let info = file_information(file)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 && info.nNumberOfLinks != 1 {
        return Err(if info.nNumberOfLinks > 1 {
            io::Error::new(io::ErrorKind::PermissionDenied, MultipleLinks)
        } else {
            denied()
        });
    }
    Ok(object_id(&info))
}

fn file_information(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: live handle and writable output of the requested type.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE) != 0 {
        return Err(denied());
    }
    Ok(info)
}

fn object_id(info: &BY_HANDLE_FILE_INFORMATION) -> (u64, u64) {
    (
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    )
}

/// NTFS metadata change and content modification times, each expressed
/// as Unix seconds and a nonnegative nanosecond fraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileTimes {
    pub changed: (i64, i64),
    pub modified: (i64, i64),
}

pub fn file_times(fd: &File) -> io::Result<FileTimes> {
    let mut info = FILE_BASIC_INFO::default();
    // SAFETY: a live handle and writable storage matching the selected class.
    if unsafe {
        GetFileInformationByHandleEx(
            fd.as_raw_handle(),
            FileBasicInfo,
            (&mut info as *mut FILE_BASIC_INFO).cast(),
            size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let timestamp = |ticks: i64| {
        (
            ticks.div_euclid(10_000_000) - 11_644_473_600,
            ticks.rem_euclid(10_000_000) * 100,
        )
    };
    Ok(FileTimes {
        changed: timestamp(info.ChangeTime),
        modified: timestamp(info.LastWriteTime),
    })
}

/// Open with FILE_FLAG_OPEN_REPARSE_POINT before calling. Never repair an untrusted ACL.
pub fn verify_private(file: &File) -> io::Result<()> {
    identity(file)?;
    verify(file, SE_FILE_OBJECT, true, None)
}

pub fn validate_private_file(file: &File) -> io::Result<()> {
    if !file.metadata()?.is_file() {
        return Err(denied());
    }
    verify_private(file)
}

/// Pin a directory against deletion or renaming while checking its private ACL.
pub fn open_private(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    if !file.metadata()?.is_dir() {
        return Err(denied());
    }
    verify_private(&file)?;
    Ok(file)
}

/// Create only the final directory. The caller supplies a trusted parent.
pub fn ensure_private(path: &Path) -> io::Result<()> {
    private_directory(path, true)
}

/// Create a fresh private directory, rejecting existing names.
pub fn create_private(path: &Path) -> io::Result<()> {
    private_directory(path, false)
}

fn private_directory(path: &Path, allow_existing: bool) -> io::Result<()> {
    let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    wide.push(0);
    with_private_security(|attrs| {
        // SAFETY: terminated path and valid security attributes from this callback.
        if unsafe { CreateDirectoryW(wide.as_ptr(), attrs) } == 0 {
            let error = io::Error::last_os_error();
            if !allow_existing || error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        open_private(path).map(drop)
    })
}
pub mod relative;

/// Conservative comparison for deny rules only. Do not use for granting access.
// Either path may contain a missing suffix whose spelling cannot be
// canonicalized. Compare whole components with Windows ordinal case folding.
#[cfg(windows)]
pub fn overlap(left: &Path, right: &Path) -> io::Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    for (left, right) in left.iter().zip(right.iter()) {
        let a: Vec<_> = left.encode_wide().collect();
        let b: Vec<_> = right.encode_wide().collect();
        // SAFETY: immutable slices are live for this synchronous API.
        match unsafe {
            CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1)
        } {
            0 => return Err(io::Error::last_os_error()),
            CSTR_EQUAL => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

// SAFETY: ace must point to an ACCESS_ALLOWED_ACE from a live ACL.
unsafe fn checked_trustee(ace: *mut c_void) -> io::Result<PSID> {
    unsafe {
        let header = &*ace.cast::<ACE_HEADER>();
        // The SID has a variable length. Check its fixed header and declared
        // subauthority count against AceSize before passing it to EqualSid.
        let sid_start = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
        let prefix = std::mem::offset_of!(SID, SubAuthority);
        let size = usize::from(header.AceSize);
        if size < sid_start + prefix {
            return Err(denied());
        }
        let trustee = ace.cast::<u8>().add(sid_start).cast::<SID>();
        if size < sid_start + prefix + usize::from((*trustee).SubAuthorityCount) * 4
            || IsValidSid(trustee.cast()) == 0
        {
            return Err(denied());
        }

        Ok(trustee.cast())
    }
}
