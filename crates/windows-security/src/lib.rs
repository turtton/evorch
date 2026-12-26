//! Windows object ownership checks for the single-instance locks, the endpoint record and the
//! named pipe (#1954). New private directories have a protected DACL. Files and directories
//! inside inherit it.
#![cfg(windows)]
mod executable;
pub use executable::TrustedExecutable;
mod files;
mod private_file;
pub use files::{
    Disposition, FileId, ObjectInfo, available_space, exact_path, object_info, open_object,
    open_private_file, plain_file_name, private_file, volume_serial,
};
pub use private_file::create_file;

use std::{
    ffi::{OsString, c_void},
    fmt,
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

/// What a refused check looked at.
#[derive(Clone, Copy)]
enum Target {
    Pipe,
    File,
    Directory,
}
impl Target {
    fn object_type(self) -> SE_OBJECT_TYPE {
        match self {
            Self::Pipe => SE_KERNEL_OBJECT,
            Self::File | Self::Directory => SE_FILE_OBJECT,
        }
    }
}
impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Pipe => "pipe (kernel object)",
            Self::File => "file",
            Self::Directory => "directory",
        })
    }
}

/// Refuse the object behind `handle`, naming what it is, the failed check, and its owner
/// beside the current user. Only the handle's holder can tell these, so they go in here.
fn denied(handle: &impl AsRawHandle, target: Target, check: impl fmt::Display) -> io::Error {
    // Best effort: an unreadable SID never replaces the refusal.
    let unreadable = |e: io::Error| format!("unreadable: {e}");
    let owner = owner_string(handle, target.object_type()).unwrap_or_else(unreadable);
    // SAFETY: user retains the token information for this callback.
    let current = user(|sid| unsafe { sid_string(sid) }).unwrap_or_else(unreadable);
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "expected a private object owned by the current Windows user: \
             {target}: {check} (owner {owner}, current user {current})"
        ),
    )
}

fn owner_string(handle: &impl AsRawHandle, kind: SE_OBJECT_TYPE) -> io::Result<String> {
    let mut owner = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: live handle and writable outputs; owner points into the returned descriptor.
    let code = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle(),
            kind,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    let _descriptor = Local(descriptor);
    if owner.is_null() {
        return Ok("none".to_owned());
    }
    // SAFETY: the descriptor holding the owner SID lives until the end of this function.
    unsafe { sid_string(owner) }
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

/// Run a Windows creation call with a non-inheritable handle, an explicit user owner
/// and a protected DACL granting only that user access. Do not retain the pointer.
pub fn with_private_security<T>(
    callback: impl FnOnce(*mut SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    user(|sid| {
        // SAFETY: user retains the token information for this callback.
        let name = unsafe { sid_string(sid)? };
        let sddl: Vec<_> = format!("O:{name}D:P(A;OICI;FA;;;{name})\0")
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

fn verify(handle: &impl AsRawHandle, target: Target, private: bool) -> io::Result<()> {
    let refused = |check: &dyn fmt::Display| denied(handle, target, check);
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
                target.object_type(),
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
            if owner.is_null() || EqualSid(owner, sid) == 0 {
                return Err(refused(&"owner is not the current user"));
            }
            if !private {
                return Ok(());
            }
            if dacl.is_null() {
                return Err(refused(&"no DACL"));
            }
            let count = (*dacl).AceCount;
            if count != 1 {
                return Err(refused(&format_args!("DACL has {count} ACEs, expected 1")));
            }
            let mut ace = null_mut();
            if GetAce(dacl, 0, &mut ace) == 0 {
                return Err(refused(&"the ACE cannot be read"));
            }
            let header = &*ace.cast::<ACE_HEADER>();
            if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
                || u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
            {
                return Err(refused(&format_args!(
                    "ACE type {} with flags {:#x}",
                    header.AceType, header.AceFlags
                )));
            }
            let Some(trustee) = checked_trustee(ace) else {
                return Err(refused(&"malformed ACE trustee"));
            };
            let mask = (*ace.cast::<ACCESS_ALLOWED_ACE>()).Mask;
            if EqualSid(trustee, sid) == 0 || mask != FILE_ALL_ACCESS {
                let trustee = sid_string(trustee)?;
                return Err(refused(&format_args!(
                    "ACE for trustee {trustee} with mask {mask:#x}"
                )));
            }
        }
        Ok(())
    })
}

/// Check that the current user owns the kernel object behind an open pipe handle.
pub fn verify_owner(handle: &impl AsRawHandle) -> io::Result<()> {
    verify(handle, Target::Pipe, false)
}

/// Return volume and file index for a regular object, refusing reparse points and hard-linked files.
pub fn identity(file: &File) -> io::Result<(u64, u64)> {
    let info = file_information(file)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 && info.nNumberOfLinks != 1 {
        let links = info.nNumberOfLinks;
        return Err(denied(
            file,
            Target::File,
            format_args!("link count {links}, expected 1"),
        ));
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
        let target = if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
            Target::Directory
        } else {
            Target::File
        };
        let attributes = info.dwFileAttributes;
        return Err(denied(
            file,
            target,
            format_args!("reparse point or device, attributes {attributes:#x}"),
        ));
    }
    Ok(info)
}

fn object_id(info: &BY_HANDLE_FILE_INFORMATION) -> (u64, u64) {
    (
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    )
}

/// Open with FILE_FLAG_OPEN_REPARSE_POINT before calling. Never repair an untrusted ACL.
fn verify_private(file: &File) -> io::Result<()> {
    let target = if file.metadata()?.is_dir() {
        Target::Directory
    } else {
        Target::File
    };
    identity(file)?;
    verify(file, target, true)
}

pub fn validate_private_file(file: &File) -> io::Result<()> {
    if !file.metadata()?.is_file() {
        return Err(denied(file, Target::File, "not a regular file"));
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
        return Err(denied(&file, Target::Directory, "not a directory"));
    }
    verify_private(&file)?;
    Ok(file)
}

/// Create only the final directory, or accept an existing one that is already private.
/// The caller supplies a trusted parent.
pub fn ensure_private(path: &Path) -> io::Result<()> {
    let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    wide.push(0);
    with_private_security(|attrs| {
        // SAFETY: terminated path and valid security attributes from this callback.
        if unsafe { CreateDirectoryW(wide.as_ptr(), attrs) } == 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        open_private(path).map(drop)
    })
}

/// `None` when the ACE is too small for the SID it declares, or the SID is invalid.
///
/// # Safety
/// ace must point to an ACCESS_ALLOWED_ACE from a live ACL.
unsafe fn checked_trustee(ace: *mut c_void) -> Option<PSID> {
    unsafe {
        let header = &*ace.cast::<ACE_HEADER>();
        // The SID has a variable length. Check its fixed header and declared
        // subauthority count against AceSize before passing it to EqualSid.
        let sid_start = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
        let prefix = std::mem::offset_of!(SID, SubAuthority);
        let size = usize::from(header.AceSize);
        if size < sid_start + prefix {
            return None;
        }
        let trustee = ace.cast::<u8>().add(sid_start).cast::<SID>();
        if size < sid_start + prefix + usize::from((*trustee).SubAuthorityCount) * 4
            || IsValidSid(trustee.cast()) == 0
        {
            return None;
        }

        Some(trustee.cast())
    }
}
