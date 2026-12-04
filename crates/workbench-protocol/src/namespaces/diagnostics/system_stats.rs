//! The core machine's load, pushed to subscribers that asked for it
//! (`SubscriptionScope::AllWithSystemStats`).
//!
//! One event carries one whole reading; a receiver replaces what it held. A
//! reading is never stored: it is not part of a snapshot, the core status or
//! the event history that survives a restart. The data directory's path and
//! the mount it sits on are not sent, only how full that file system is.

use crate::validation::ValidationError;
use serde::{Deserialize, Serialize};

/// Most CPU load [`SystemStats::cpu_basis_points`] can hold: 100.00 %.
pub const MAX_CPU_BASIS_POINTS: u16 = 10_000;

/// Bytes in use out of a total.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ByteUsage {
    #[serde(with = "crate::wire")]
    pub used_bytes: u64,
    #[serde(with = "crate::wire")]
    pub total_bytes: u64,
}

impl ByteUsage {
    /// # Errors
    /// A zero total, or more used than the total.
    pub fn validate(&self, field: &'static str) -> Result<(), ValidationError> {
        if self.total_bytes == 0 {
            return Err(ValidationError::OutOfRange {
                field,
                reason: "the total must not be zero",
            });
        }
        if self.used_bytes > self.total_bytes {
            return Err(ValidationError::Inconsistent {
                field,
                reason: "used bytes exceed the total",
            });
        }
        Ok(())
    }
}

/// One reading of the core machine. A part the core could not read is absent
/// (`None`), which is not the same as a measured zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemStats {
    /// Average load over every core in hundredths of a percent, `0..=10_000`
    /// (`3750` is 37.5 %).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_basis_points: Option<u16>,
    /// Memory of the whole machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<ByteUsage>,
    /// The file system holding the core's data directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<ByteUsage>,
}

impl SystemStats {
    /// # Errors
    /// A load over 100 %, or a usage that fails [`ByteUsage::validate`].
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self
            .cpu_basis_points
            .is_some_and(|points| points > MAX_CPU_BASIS_POINTS)
        {
            return Err(ValidationError::OutOfRange {
                field: "cpu_basis_points",
                reason: "must be at most 10000",
            });
        }
        if let Some(memory) = &self.memory {
            memory.validate("memory")?;
        }
        if let Some(disk) = &self.disk {
            disk.validate("disk")?;
        }
        Ok(())
    }
}
