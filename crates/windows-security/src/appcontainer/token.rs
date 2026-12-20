//! Verify the effective token before the initial thread may execute.
use crate::sid_string;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use windows_sys::Win32::{
    Security::{Isolation::DeriveAppContainerSidFromAppContainerName, *},
    System::Threading::OpenProcessToken,
};

pub(super) struct Package(PSID);
impl Package {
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
        Ok(Self(sid))
    }

    pub(super) fn string(&self) -> io::Result<String> {
        // SAFETY: this package owns its SID until drop.
        unsafe { sid_string(self.0) }
    }

    pub(super) fn capabilities(&self) -> SECURITY_CAPABILITIES {
        SECURITY_CAPABILITIES {
            AppContainerSid: self.0,
            ..Default::default()
        }
    }

    pub(super) fn verify(&self, process: &OwnedHandle) -> io::Result<()> {
        let mut raw = null_mut();
        // SAFETY: borrow the suspended child, taking only its token query right.
        if unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = unsafe { OwnedHandle::from_raw_handle(raw) };
        let info = |class, minimum| token_information(&token, class, minimum);
        let app = info(TokenIsAppContainer, size_of::<u32>())?;
        let lpac = info(TokenIsLessPrivilegedAppContainer, size_of::<u32>())?;
        let id = info(
            TokenAppContainerSid,
            size_of::<TOKEN_APPCONTAINER_INFORMATION>(),
        )?;
        let capabilities = info(TokenCapabilities, size_of::<u32>())?;
        let integrity = info(TokenIntegrityLevel, size_of::<TOKEN_MANDATORY_LABEL>())?;
        // SAFETY: each buffer is pointer-aligned, contains the required
        // structure, and owns the data pointed to by that structure. For
        // zero capabilities, only the initial GroupCount field is present.
        let verified = unsafe {
            let sid = (*id.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>()).TokenAppContainer;
            let label = (*integrity.as_ptr().cast::<TOKEN_MANDATORY_LABEL>())
                .Label
                .Sid;
            *app.as_ptr().cast::<u32>() == 1
                && *lpac.as_ptr().cast::<u32>() == 1
                && *capabilities.as_ptr().cast::<u32>() == 0
                && !sid.is_null()
                && EqualSid(sid, self.0) != 0
                && !label.is_null()
                && IsWellKnownSid(label, WinLowLabelSid) != 0
        };
        if !verified {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unexpected LPAC token",
            ));
        }
        Ok(())
    }
}
impl Drop for Package {
    fn drop(&mut self) {
        // SAFETY: one owned SID returned by DeriveAppContainerSidFromAppContainerName.
        unsafe {
            FreeSid(self.0);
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
