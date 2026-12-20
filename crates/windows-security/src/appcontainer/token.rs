//! Verify the effective token before the initial thread may execute.
use crate::sid_string;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use windows_sys::Win32::{
    Security::{Isolation::DeriveAppContainerSidFromAppContainerName, *},
    System::Threading::OpenProcessToken,
};

pub(super) struct Package {
    sid: PSID,
    #[cfg(test)]
    internet: Option<InternetClient>,
}

// Only the native qualification fixture can opt into this profile.
#[cfg(test)]
struct InternetClient {
    // The grant points into this stable, DWORD-aligned allocation.
    _sid: Box<[u32]>,
    grant: SID_AND_ATTRIBUTES,
}

#[cfg(test)]
impl InternetClient {
    fn new() -> io::Result<Self> {
        use windows_sys::Win32::System::SystemServices::SE_GROUP_ENABLED;
        let mut size = SECURITY_MAX_SID_SIZE;
        let mut storage =
            vec![0_u32; (size as usize).div_ceil(size_of::<u32>())].into_boxed_slice();
        let sid = storage.as_mut_ptr().cast();
        // SAFETY: sufficient aligned storage for a well-known SID.
        if unsafe { CreateWellKnownSid(WinCapabilityInternetClientSid, null_mut(), sid, &mut size) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            _sid: storage,
            grant: SID_AND_ATTRIBUTES {
                Sid: sid,
                Attributes: SE_GROUP_ENABLED as u32,
            },
        })
    }
}

impl Package {
    #[cfg(test)]
    pub(super) fn new() -> io::Result<Self> {
        Self::derive(uuid::Uuid::new_v4())
    }
    pub(super) fn name(id: uuid::Uuid) -> Vec<u16> {
        format!("evorch.{}\0", id.simple()).encode_utf16().collect()
    }
    pub(super) fn derive(id: uuid::Uuid) -> io::Result<Self> {
        let name = Self::name(id);
        let mut sid = null_mut();
        // SAFETY: terminated package name and valid out pointer. A successful
        // call transfers one FreeSid allocation to Package.
        let hr = unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) };
        if hr < 0 || sid.is_null() {
            return Err(io::Error::other(format!(
                "derive sandbox identity: HRESULT {hr:#x}"
            )));
        }
        Ok(Self {
            sid,
            #[cfg(test)]
            internet: None,
        })
    }

    pub(super) fn string(&self) -> io::Result<String> {
        // SAFETY: this package owns its SID until drop.
        unsafe { sid_string(self.sid) }
    }

    #[cfg(test)]
    pub(super) fn internet_client(id: uuid::Uuid) -> io::Result<Self> {
        let mut package = Self::derive(id)?;
        package.internet = Some(InternetClient::new()?);
        Ok(package)
    }

    pub(super) fn capabilities(&self) -> SECURITY_CAPABILITIES {
        #[cfg(test)]
        if let Some(internet) = &self.internet {
            return SECURITY_CAPABILITIES {
                AppContainerSid: self.sid,
                Capabilities: std::ptr::from_ref(&internet.grant).cast_mut(),
                CapabilityCount: 1,
                ..Default::default()
            };
        }
        SECURITY_CAPABILITIES {
            AppContainerSid: self.sid,
            ..Default::default()
        }
    }

    fn verify_capabilities(&self, token: &OwnedHandle) -> io::Result<bool> {
        #[cfg(test)]
        if self.internet.is_some() {
            use windows_sys::Win32::System::SystemServices::{
                SE_GROUP_ENABLED, SE_GROUP_ENABLED_BY_DEFAULT, SE_GROUP_MANDATORY,
            };
            let info = token_information(token, TokenCapabilities, size_of::<TOKEN_GROUPS>())?;
            // SAFETY: the queried buffer holds the header and first entry.
            // Its SID remains owned by this buffer until the comparison.
            unsafe {
                let groups = &*info.as_ptr().cast::<TOKEN_GROUPS>();
                if groups.GroupCount != 1 {
                    return Ok(false);
                }
                let item = groups.Groups[0];
                let permitted =
                    (SE_GROUP_ENABLED | SE_GROUP_ENABLED_BY_DEFAULT | SE_GROUP_MANDATORY) as u32;
                return Ok(!item.Sid.is_null()
                    && IsWellKnownSid(item.Sid, WinCapabilityInternetClientSid) != 0
                    && item.Attributes & SE_GROUP_ENABLED as u32 != 0
                    && item.Attributes & !permitted == 0);
            }
        }
        let info = token_information(token, TokenCapabilities, size_of::<u32>())?;
        // SAFETY: with no grants, only the GroupCount field is required.
        Ok(unsafe { *info.as_ptr().cast::<u32>() == 0 })
    }

    pub(super) fn verify(&self, process: &OwnedHandle) -> io::Result<Option<ScratchOwner>> {
        let mut raw = null_mut();
        // SAFETY: query the suspended child and create an identification-only
        // duplicate for AccessCheck. Neither token handle is inherited.
        if unsafe {
            OpenProcessToken(
                process.as_raw_handle(),
                TOKEN_QUERY | TOKEN_DUPLICATE,
                &mut raw,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let token = unsafe { OwnedHandle::from_raw_handle(raw) };
        let info = |class, minimum| token_information(&token, class, minimum);
        let app = info(TokenIsAppContainer, size_of::<u32>())?;
        verify_restricted(&token, &self.string()?)?;
        let id = info(
            TokenAppContainerSid,
            size_of::<TOKEN_APPCONTAINER_INFORMATION>(),
        )?;
        let capabilities = self.verify_capabilities(&token)?;
        let integrity = info(TokenIntegrityLevel, size_of::<TOKEN_MANDATORY_LABEL>())?;
        // SAFETY: each buffer is pointer-aligned, contains the required
        // structure, and owns the data pointed to by that structure.
        let verified = unsafe {
            let sid = (*id.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>()).TokenAppContainer;
            let label = (*integrity.as_ptr().cast::<TOKEN_MANDATORY_LABEL>())
                .Label
                .Sid;
            *app.as_ptr().cast::<u32>() == 1
                && capabilities
                && !sid.is_null()
                && EqualSid(sid, self.sid) != 0
                && !label.is_null()
                && IsWellKnownSid(label, WinLowLabelSid) != 0
        };
        if !verified {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unexpected LPAC token",
            ));
        }
        ScratchOwner::for_verified_child(&token)
    }
}

// A scratch file created by an elevated child can inherit the local
// Administrators SID as its owner. Accept exactly that well-known SID
// only if both tokens select it and the host is actually elevated. No
// untrusted names or SID pointers survive the query.
pub(crate) struct ScratchOwner(());

impl ScratchOwner {
    fn for_verified_child(child: &OwnedHandle) -> io::Result<Option<Self>> {
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        fn admin_owner(token: &OwnedHandle) -> io::Result<bool> {
            let info = token_information(token, TokenOwner, size_of::<TOKEN_OWNER>())?;
            // SAFETY: the query returned a TOKEN_OWNER and owns its SID.
            unsafe {
                let sid = (*info.as_ptr().cast::<TOKEN_OWNER>()).Owner;
                Ok(!sid.is_null() && IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0)
            }
        }
        if !admin_owner(child)? {
            return Ok(None);
        }
        let mut raw = null_mut();
        // SAFETY: the process pseudo-handle is live and success transfers
        // one query handle to this scope.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let host = unsafe { OwnedHandle::from_raw_handle(raw) };
        let info = token_information(&host, TokenElevation, size_of::<TOKEN_ELEVATION>())?;
        // SAFETY: retained buffer contains the queried elevation structure.
        let elevated = unsafe { (*info.as_ptr().cast::<TOKEN_ELEVATION>()).TokenIsElevated != 0 };
        Ok((elevated && admin_owner(&host)?).then_some(Self(())))
    }
}

impl Drop for Package {
    fn drop(&mut self) {
        // SAFETY: one owned SID returned by DeriveAppContainerSidFromAppContainerName.
        unsafe {
            FreeSid(self.sid);
        }
    }
}

fn token_information(
    token: &OwnedHandle,
    class: TOKEN_INFORMATION_CLASS,
    minimum: usize,
) -> io::Result<Vec<usize>> {
    let mut bytes = 0;
    // SAFETY: sizing query on a retained token, then a pointer-aligned buffer
    // of at least the requested size. The token remains suspended throughout.
    unsafe {
        GetTokenInformation(token.as_raw_handle(), class, null_mut(), 0, &mut bytes);
        if (bytes as usize) < minimum || bytes > 64 * 1024 {
            return Err(io::Error::other(format!(
                "query token class {class}: {}",
                io::Error::last_os_error()
            )));
        }
        let mut data = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        if GetTokenInformation(
            token.as_raw_handle(),
            class,
            data.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        if (bytes as usize) < minimum {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(data)
    }
}

// Class 46 is not implemented on all Windows releases. A successful
// response must explicitly say LPAC. In all cases require that the OS
// distinguishes an ordinary app-package grant from restricted grants.
fn verify_restricted(token: &OwnedHandle, package: &str) -> io::Result<()> {
    use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
    let mut lpac = 0u32;
    let mut got = 0;
    // SAFETY: fixed DWORD query on a retained token with writable outputs.
    let available = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenIsLessPrivilegedAppContainer,
            (&raw mut lpac).cast(),
            size_of_val(&lpac) as u32,
            &mut got,
        )
    };
    if available == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_INVALID_PARAMETER as i32) {
            return Err(err);
        }
    } else if got != size_of_val(&lpac) as u32 || lpac != 1 {
        return Err(io::Error::other("token did not report LPAC"));
    }
    let mut raw = null_mut();
    // SAFETY: a successful call transfers the new token handle to us.
    if unsafe { DuplicateToken(token.as_raw_handle(), SecurityIdentification, &mut raw) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let check = unsafe { OwnedHandle::from_raw_handle(raw) };
    let own = allows_read(&check, package)?;
    let ordinary = allows_read(&check, "S-1-15-2-1")?;
    let restricted = allows_read(&check, "S-1-15-2-2")?;
    if !own || ordinary || !restricted {
        return Err(io::Error::other(format!(
            "unexpected package grants: own={own}, ordinary={ordinary}, restricted={restricted}"
        )));
    }
    Ok(())
}

fn allows_read(token: &OwnedHandle, grantee: &str) -> io::Result<bool> {
    use windows_sys::Win32::{Security::Authorization::*, Storage::FileSystem::*};
    let user = crate::user(|sid| {
        // SAFETY: the caller retains the user SID throughout conversion.
        unsafe { crate::sid_string(sid) }
    })?;
    let sddl: Vec<u16> = format!("O:SYG:SYD:P(A;;FR;;;{user})(A;;FR;;;{grantee})\0")
        .encode_utf16()
        .collect();
    let mut raw = null_mut();
    // SAFETY: terminated security descriptor string and writable out parameter.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut raw,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let descriptor = crate::Local(raw);
    let mapping = GENERIC_MAPPING {
        GenericRead: FILE_GENERIC_READ,
        GenericWrite: FILE_GENERIC_WRITE,
        GenericExecute: FILE_GENERIC_EXECUTE,
        GenericAll: FILE_ALL_ACCESS,
    };
    let mut privileges = PRIVILEGE_SET::default();
    let mut size = size_of_val(&privileges) as u32;
    let mut granted = 0;
    let mut allowed = 0;
    // SAFETY: all storage is live and the output capacity is exact. A
    // short buffer or failed query is an error, never evidence of denial.
    if unsafe {
        AccessCheck(
            descriptor.0,
            token.as_raw_handle(),
            FILE_READ_DATA,
            &mapping,
            &mut privileges,
            &mut size,
            &mut granted,
            &mut allowed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    match (allowed != 0, granted) {
        (true, FILE_READ_DATA) => Ok(true),
        (false, 0) => Ok(false),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}
