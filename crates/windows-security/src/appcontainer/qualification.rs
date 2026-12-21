//! Test-only grants for the native socket controls. No arbitrary names
//! or credentials. Each candidate has its own registered identity.
use super::*;
use crate::Local;
use windows_sys::Win32::System::SystemServices::{
    SE_GROUP_ENABLED, SE_GROUP_ENABLED_BY_DEFAULT, SE_GROUP_MANDATORY,
};

#[derive(Clone, Copy, Debug)]
pub(in crate::appcontainer) enum Mode {
    Offline,
    Internet,
    Registry,
    RegistryInternet,
}
impl Mode {
    pub(in crate::appcontainer) fn internet(self) -> bool {
        matches!(self, Self::Internet | Self::RegistryInternet)
    }
}

pub(super) struct Grants {
    // Each grant points at a separate stable allocation, never a
    // vector element. Both outlive the profile and process API calls.
    _internet: Option<Box<[u32]>>,
    _registry: Option<Local>,
    items: Vec<SID_AND_ATTRIBUTES>,
}

impl Grants {
    pub(super) fn new(mode: Mode) -> io::Result<Self> {
        let mut items = Vec::new();
        let mut internet = None;
        if mode.internet() {
            let mut size = SECURITY_MAX_SID_SIZE;
            let mut storage =
                vec![0u32; (size as usize).div_ceil(size_of::<u32>())].into_boxed_slice();
            let sid = storage.as_mut_ptr().cast();
            // SAFETY: sufficient aligned storage for a well-known SID.
            if unsafe {
                CreateWellKnownSid(WinCapabilityInternetClientSid, null_mut(), sid, &mut size)
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            internet = Some(storage);
            items.push(SID_AND_ATTRIBUTES {
                Sid: sid,
                Attributes: SE_GROUP_ENABLED as u32,
            });
        }
        let mut registry = None;
        if matches!(mode, Mode::Registry | Mode::RegistryInternet) {
            let sid = registry_read()?;
            items.push(SID_AND_ATTRIBUTES {
                Sid: sid.0,
                Attributes: SE_GROUP_ENABLED as u32,
            });
            registry = Some(sid);
        }
        Ok(Self {
            _internet: internet,
            _registry: registry,
            items,
        })
    }

    pub(super) fn capabilities(&self, package: PSID) -> SECURITY_CAPABILITIES {
        SECURITY_CAPABILITIES {
            AppContainerSid: package,
            Capabilities: self.items.as_ptr().cast_mut(),
            CapabilityCount: self.items.len() as u32,
            ..Default::default()
        }
    }

    pub(super) fn verify(&self, token: &OwnedHandle) -> io::Result<bool> {
        let count = self.items.len();
        let offset = std::mem::offset_of!(TOKEN_GROUPS, Groups);
        let data = token_information(
            token,
            TokenCapabilities,
            offset + count * size_of::<SID_AND_ATTRIBUTES>(),
        )?;
        // SAFETY: The size query covers the aligned header and all the
        // expected entries. Only inspect that many after comparing counts.
        let valid = unsafe {
            let groups = data.as_ptr().cast::<TOKEN_GROUPS>();
            if (*groups).GroupCount as usize != count {
                return Ok(false);
            }
            let first = data
                .as_ptr()
                .cast::<u8>()
                .add(offset)
                .cast::<SID_AND_ATTRIBUTES>();
            let actual = std::slice::from_raw_parts(first, count);
            let permitted =
                (SE_GROUP_ENABLED | SE_GROUP_ENABLED_BY_DEFAULT | SE_GROUP_MANDATORY) as u32;
            actual.iter().all(|item| {
                !item.Sid.is_null()
                    && item.Attributes & SE_GROUP_ENABLED as u32 != 0
                    && item.Attributes & !permitted == 0
            }) && self.items.iter().all(|expected| {
                actual
                    .iter()
                    .filter(|item| EqualSid(item.Sid, expected.Sid) != 0)
                    .count()
                    == 1
            })
        };
        Ok(valid)
    }
}

fn registry_read() -> io::Result<Local> {
    let name: Vec<_> = "registryRead".encode_utf16().chain([0]).collect();
    let (mut groups, mut sids) = (null_mut(), null_mut());
    let (mut group_count, mut count) = (0, 0);
    // SAFETY: terminated input, writable output parameters. A successful
    // call transfers both arrays and each SID as separate LocalFree objects.
    if unsafe {
        DeriveCapabilitySidsFromName(
            name.as_ptr(),
            &mut groups,
            &mut group_count,
            &mut sids,
            &mut count,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let (_groups, _items) = (Local(groups.cast()), Local(sids.cast()));
    let mut capabilities = Vec::new();
    // SAFETY: the returned lengths describe the two arrays held above.
    // Group SIDs are not capability SIDs and must never be granted.
    unsafe {
        for i in 0..group_count as usize {
            drop(Local(*groups.add(i)));
        }
        for i in 0..count as usize {
            capabilities.push(Local(*sids.add(i)));
        }
    }
    if capabilities.len() != 1 || capabilities[0].0.is_null() {
        return Err(crate::denied());
    }
    Ok(capabilities.pop().unwrap())
}
