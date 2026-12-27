//! What the enumeration left out, and why.

use std::collections::BTreeMap;

/// Why an entry is not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExcludeReason {
    /// Git metadata.
    GitEntry,
    /// An ignore rule of the project.
    Ignored,
    /// A symbolic link, whatever it points to.
    Symlink,
    /// A FIFO, socket or device.
    Special,
    /// The name cannot be written into a manifest.
    Unrepresentable,
    /// A directory below which nothing is sent.
    EmptyDirectory,
}

/// One excluded entry. An excluded directory stands for everything below it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcludedEntry {
    /// Relative to the root, with bytes that are not UTF-8 written as `\xNN`. For display only.
    pub display_path: String,
    pub reason: ExcludeReason,
    pub is_dir: bool,
}

/// The excluded entries of one enumeration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Excluded {
    /// Always exact.
    pub counts: BTreeMap<ExcludeReason, u64>,
    /// Ordered by path, up to the bounds of the limits.
    pub listed: Vec<ExcludedEntry>,
    /// Whether `listed` holds every counted entry.
    pub listed_complete: bool,
}
