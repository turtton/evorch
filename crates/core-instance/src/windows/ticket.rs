//! A bounded, anonymous section. Only a read-only duplicate survives
//! construction. The child copies it once and closes it before adoption.
use super::*;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE,
    UnmapViewOfFile,
};
const SIZE: usize = TICKET_LIMIT as usize;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ticket {
    pub version: u32,
    pub record: HandoffRecord,
    pub lifetime: (u64, u64),
    pub predecessor_build: String,
    pub predecessor_image: (u64, u64),
    pub successor_image: (u64, u64),
    pub parent_pid: u32,
    pub parent_started: u64,
    pub parent: i32,
    pub release: i32,
    pub accepted: i32,
}

impl Ticket {
    pub fn seal(&self) -> io::Result<OwnedHandle> {
        let data = serde_json::to_vec(self)?;
        if data.len() > SIZE - 4 {
            return Err(unsafe_path());
        }
        let mapping = windows_security::with_private_security(|security| {
            // SAFETY: an unnamed, pagefile-backed section of fixed size.
            own(unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    security,
                    PAGE_READWRITE,
                    0,
                    SIZE as u32,
                    null(),
                )
            })
        })?;
        // SAFETY: the view covers SIZE writable bytes initialized by the OS.
        // All writes are bounded by the size check above and there is no other
        // handle or view before the data has been copied and unmapped.
        unsafe {
            let view = MapViewOfFile(mapping.as_raw_handle(), FILE_MAP_WRITE, 0, 0, SIZE);
            if view.Value.is_null() {
                return Err(io::Error::last_os_error());
            }
            let buffer = std::slice::from_raw_parts_mut(view.Value.cast::<u8>(), SIZE);
            buffer[..4].copy_from_slice(&(data.len() as u32).to_le_bytes());
            buffer[4..4 + data.len()].copy_from_slice(&data);
            if UnmapViewOfFile(view) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        duplicate(mapping.as_raw_handle(), FILE_MAP_READ)
    }

    pub fn read(mapping: OwnedHandle) -> io::Result<Self> {
        if windows_security::startup::granted_access(&mapping)? != FILE_MAP_READ {
            return Err(unsafe_path());
        }
        // SAFETY: a successful view maps the requested SIZE bytes. Copy
        // an immutable snapshot to owned memory before interpreting any data.
        let mut bytes = [0u8; SIZE];
        unsafe {
            let view = MapViewOfFile(mapping.as_raw_handle(), FILE_MAP_READ, 0, 0, SIZE);
            if view.Value.is_null() {
                return Err(io::Error::last_os_error());
            }
            std::ptr::copy_nonoverlapping(view.Value.cast::<u8>(), bytes.as_mut_ptr(), SIZE);
            if UnmapViewOfFile(view) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let size = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        let data = bytes[4..].get(..size).ok_or_else(unsafe_path)?;
        let ticket: Self = serde_json::from_slice(data)?;
        if ticket.version != HANDOFF_FORMAT_VERSION {
            return Err(unsafe_path());
        }
        ticket.record.validate()?;
        Ok(ticket)
    }
}
