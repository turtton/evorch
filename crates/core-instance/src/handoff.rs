//! Process handoff. A ticket binds the durable transaction to physical
//! ownership. An invalid planned entry may never fall back to cold boot.
use crate::{ConfigIdentity, Instance, unsafe_path};
use serde::{Deserialize, Serialize};
use std::io;

#[cfg_attr(target_os = "linux", path = "handoff_linux.rs")]
#[cfg_attr(windows, path = "windows/handoff.rs")]
mod platform;
pub use platform::*;

#[path = "handoff_boot.rs"]
pub mod boot;
#[path = "handoff_entry.rs"]
pub mod entry;
#[path = "handoff_receipt.rs"]
pub mod receipt;

const TICKET_LIMIT: u64 = 8192;

pub use crate::HANDOFF_FORMAT_VERSION;

/// Values read back from the durable transaction by the integrator. A serialized
/// record alone grants no authority: the inherited read-only ticket and lock are required.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffRecord {
    pub restart_id: String,
    pub config_identity: String,
    pub predecessor_epoch: u64,
    pub successor_epoch: u64,
    pub nonce_hash: String,
    pub successor_build: String,
    pub boot_deadline: boot::BootDeadline,
}
impl HandoffRecord {
    fn validate(&self) -> io::Result<()> {
        self.boot_deadline.validate()?;
        if self.successor_epoch <= self.predecessor_epoch
            || [
                &self.restart_id,
                &self.config_identity,
                &self.nonce_hash,
                &self.successor_build,
            ]
            .iter()
            .any(|s| s.is_empty() || s.len() > 256 || s.contains('\0'))
        {
            return Err(unsafe_path());
        }
        Ok(())
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum ShutdownSignal {
    Interrupt,
    Terminate,
}
impl Instance {
    pub fn config_identity(&self) -> &ConfigIdentity {
        &self.config
    }
}
