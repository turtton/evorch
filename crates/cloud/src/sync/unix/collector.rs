//! Counts every excluded entry and lists them up to the bounds.

use crate::sync::{ExcludeReason, Excluded, ExcludedEntry, Limits};

pub(super) struct Collector {
    excluded: Excluded,
    listed_bytes: u64,
}

impl Collector {
    pub(super) fn new() -> Self {
        Self {
            excluded: Excluded {
                listed_complete: true,
                ..Excluded::default()
            },
            listed_bytes: 0,
        }
    }

    pub(super) fn add(
        &mut self,
        path: &[u8],
        reason: ExcludeReason,
        is_dir: bool,
        limits: &Limits,
    ) {
        *self.excluded.counts.entry(reason).or_default() += 1;
        if !self.excluded.listed_complete {
            return;
        }
        let display_path = display(path);
        let bytes = self.listed_bytes + display_path.len() as u64;
        if self.excluded.listed.len() as u64 >= limits.max_listed_excluded
            || bytes > limits.max_listed_excluded_bytes
        {
            self.excluded.listed_complete = false;
            return;
        }
        self.listed_bytes = bytes;
        self.excluded.listed.push(ExcludedEntry {
            display_path,
            reason,
            is_dir,
        });
    }

    pub(super) fn finish(mut self) -> Excluded {
        self.excluded
            .listed
            .sort_unstable_by(|left, right| left.display_path.cmp(&right.display_path));
        self.excluded
    }
}

/// The path as text, with every byte that is not UTF-8 written as `\xNN`.
pub(super) fn display(path: &[u8]) -> String {
    let mut text = String::with_capacity(path.len());
    for chunk in path.utf8_chunks() {
        text.push_str(chunk.valid());
        for byte in chunk.invalid() {
            text.push_str(&format!("\\x{byte:02x}"));
        }
    }
    text
}
