//! Per-invocation Windows AppContainer registration.
//! Only the caller that created this exact profile can delete it. In particular,
//! a test driver survives the helper it deliberately terminates.
use super::token::Package;
use std::{
    io,
    ptr::null_mut,
    time::{Duration, Instant},
};
use uuid::Uuid;
use windows_sys::Win32::Security::{
    EqualSid, FreeSid,
    Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
};

pub(super) struct Profile {
    name: Vec<u16>,
    pub id: Uuid,
    active: bool,
}

impl Profile {
    pub fn new() -> io::Result<Self> {
        Self::create(Uuid::new_v4())
    }

    pub fn create(id: Uuid) -> io::Result<Self> {
        Self::register(id, &Package::derive(id)?)
    }

    pub(super) fn register(id: Uuid, package: &Package) -> io::Result<Self> {
        let name = Package::name(id);
        let caps = package.capabilities();
        let mut sid = null_mut();
        // SAFETY: terminated strings, live package grants and a writable return slot.
        let hr = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                name.as_ptr(),
                name.as_ptr(),
                caps.Capabilities,
                caps.CapabilityCount,
                &mut sid,
            )
        };
        if hr < 0 {
            return Err(io::Error::other(format!(
                "CreateAppContainerProfile: HRESULT {hr:#x}"
            )));
        }
        // Take deletion ownership immediately on success, before verification.
        let owner = Self {
            name,
            id,
            active: true,
        };
        if sid.is_null() {
            return Err(io::Error::other(
                "CreateAppContainerProfile returned no SID",
            ));
        }
        // SAFETY: the registered and derived allocations are both live.
        let matches = unsafe { EqualSid(sid, caps.AppContainerSid) != 0 };
        // SAFETY: the profile API returned a separate SID allocated by Windows.
        unsafe { FreeSid(sid) };
        if !matches {
            return Err(io::Error::other(
                "registered AppContainer differs from derived SID",
            ));
        }
        Ok(owner)
    }

    fn remove(&mut self) -> io::Result<()> {
        if !std::mem::take(&mut self.active) {
            return Ok(());
        }
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: the stored, terminated name belongs to this successful creation.
            let hr = unsafe { DeleteAppContainerProfile(self.name.as_ptr()) };
            if hr >= 0 {
                return Ok(());
            }
            // HRESULT_FROM_WIN32(ERROR_SHARING_VIOLATION or ERROR_BUSY).
            if !matches!(hr as u32, 0x80070020 | 0x800700aa) || Instant::now() >= end {
                return Err(io::Error::other(format!(
                    "DeleteAppContainerProfile: HRESULT {hr:#x}"
                )));
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    pub fn defer(mut self) {
        self.active = false;
    }

    pub fn close(mut self) -> io::Result<()> {
        self.remove()
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        if let Err(error) = self.remove() {
            eprintln!("{error}")
        }
    }
}
