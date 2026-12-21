use super::{ApprovalLedger, LEDGER_FILE, LockedLedger, McpErrorKind, State};
use std::{io, path::Path};
use windows_security::installation::Directory;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_ALWAYS,
};

impl ApprovalLedger {
    pub(super) fn locked_file(&self, state: &State) -> Result<LockedLedger<'_>, McpErrorKind> {
        let pin =
            Directory::pin_or_create_private(&self.dir).map_err(|_| McpErrorKind::Unavailable)?;
        let id = windows_security::identity(pin.handle()).map_err(|_| McpErrorKind::Unavailable)?;
        if *state.directory.get_or_init(|| id) != id {
            return Err(McpErrorKind::Unavailable);
        }
        // Other processes may open the lock and wait. None may delete or
        // replace it while an operation holds the file and directory pins.
        let file = windows_security::create_file(
            &pin.path().join(".mcp-approvals.lock"),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            OPEN_ALWAYS,
        )
        .map_err(|_| McpErrorKind::Unavailable)?;
        file.lock().map_err(|_| McpErrorKind::Unavailable)?;
        Ok(LockedLedger {
            _lock: file,
            dir: &self.dir,
            pin,
        })
    }
}

impl LockedLedger<'_> {
    pub(super) fn publish(&self, bytes: &[u8]) -> io::Result<()> {
        windows_security::replace_private_if(self.dir, Path::new(LEDGER_FILE), bytes, || true)
            .map(drop)
    }
}
