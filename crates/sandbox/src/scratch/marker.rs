//! Shared opt-in scratch marker and collection policy.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};

pub(super) const MARKER: &str = ".evorch-scratch.json";
// A PATH_MAX-sized Unix path can use four JSON bytes per non-UTF-8 byte.
pub(super) const LIMIT: u64 = 32 * 1024;
pub(super) const TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Fixed,
    Ephemeral,
    Standalone,
    /// `/var/tmp/evo-attachments-<uid>-<sha256 of owner>`, reclaimed with its owner.
    Attachments,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Format {
    pub(super) version: u8,
    pub(super) kind: Kind,
    pub(super) owner: Option<Vec<u8>>,
}
impl Format {
    pub(super) fn new(kind: Kind, owner: Option<&Path>) -> Self {
        Self {
            version: 1,
            kind,
            owner: owner.map(|p| p.as_os_str().as_encoded_bytes().to_vec()),
        }
    }
}
pub(super) fn owner_digest(owner: &[u8]) -> String {
    Sha256::digest(owner)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
