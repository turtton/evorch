//! The list of files a sync sends, and its canonical encoding (version 1):
//!
//! ```text
//! "evorch-manifest\0" (16 bytes) | u32be format=1 | u32be rules_version | u64be entry_count
//! entry × entry_count, in strictly increasing byte order of the path:
//!   u8 kind ('f') | u32be mode | u64be size | [32] sha256 | u32be path_len | path (UTF-8)
//! ```
//!
//! The digest is the sha256 of these bytes. Owners and times are not part of it.

use std::fmt;

use super::SYNC_RULES_VERSION;
use crate::RelPath;

const MAGIC: &[u8; 16] = b"evorch-manifest\0";
const FORMAT: u32 = 1;

/// What an entry is. Only regular files are sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
}

impl EntryKind {
    const fn code(self) -> u8 {
        match self {
            Self::File => b'f',
        }
    }
}

/// One file of a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestEntry {
    /// Relative to the project root.
    pub path: RelPath,
    pub kind: EntryKind,
    /// `0o755` when the owner may execute the file, else `0o644`.
    pub mode: u32,
    /// The bytes that were hashed.
    pub size: u64,
    pub sha256: [u8; 32],
}

/// The sha256 of the canonical bytes of a manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ManifestDigest([u8; 32]);

impl ManifestDigest {
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for ManifestDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
            .iter()
            .try_for_each(|byte| write!(formatter, "{byte:02x}"))
    }
}

/// Every file a sync sends, ordered by the bytes of the path. Only an enumeration builds one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    entries: Vec<ManifestEntry>,
    total_bytes: u64,
    digest: ManifestDigest,
}

impl Manifest {
    /// The manifest of `entries`, whose paths are distinct.
    #[cfg(any(unix, test))]
    pub(super) fn from_entries(mut entries: Vec<ManifestEntry>) -> Self {
        use sha2::{Digest, Sha256};

        entries.sort_unstable_by(|left, right| left.path.as_str().cmp(right.path.as_str()));
        let total_bytes = entries.iter().map(|entry| entry.size).sum();
        let mut hasher = Sha256::new();
        encode(&entries, &mut |bytes| hasher.update(bytes));
        Self {
            digest: ManifestDigest(hasher.finalize().into()),
            entries,
            total_bytes,
        }
    }

    #[must_use]
    pub fn entries(&self) -> &[ManifestEntry] {
        &self.entries
    }

    #[must_use]
    pub fn digest(&self) -> ManifestDigest {
        self.digest
    }

    #[must_use]
    pub fn file_count(&self) -> u64 {
        self.entries.len() as u64
    }

    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    #[must_use]
    pub fn rules_version(&self) -> u32 {
        SYNC_RULES_VERSION
    }

    /// The canonical encoding the digest is taken over.
    #[must_use]
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        encode(&self.entries, &mut |bytes| out.extend_from_slice(bytes));
        out
    }
}

fn encode(entries: &[ManifestEntry], sink: &mut impl FnMut(&[u8])) {
    sink(MAGIC);
    sink(&FORMAT.to_be_bytes());
    sink(&SYNC_RULES_VERSION.to_be_bytes());
    sink(&(entries.len() as u64).to_be_bytes());
    for entry in entries {
        let path = entry.path.as_str().as_bytes();
        sink(&[entry.kind.code()]);
        sink(&entry.mode.to_be_bytes());
        sink(&entry.size.to_be_bytes());
        sink(&entry.sha256);
        // A path is at most `max_path_bytes` long, far below `u32::MAX`.
        sink(&u32::try_from(path.len()).unwrap_or(u32::MAX).to_be_bytes());
        sink(path);
    }
}
