//! What the intake runs of this process read, so that a proposal is about an item its own run
//! saw. Held in memory only: after a restart an item has to be read again.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use config::GithubGeneration;
use runtime::RunId;
use runtime::github_tools::GithubItemKind;

/// The items kept for one run.
pub(super) const ITEMS_PER_READER: usize = 64;
/// The runs items are kept for.
pub(super) const READERS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ItemKey {
    /// `owner/name` in lower case.
    pub(super) repo: String,
    pub(super) kind: GithubItemKind,
    pub(super) number: u32,
}

/// What a read showed of an item, as far as a proposal of it needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Seen {
    /// `None` for an author that cannot be told.
    pub(super) author_key: Option<String>,
}

/// An intake run under the generation it read with.
type Reader = (RunId, GithubGeneration);
type Items = VecDeque<(ItemKey, Seen)>;

/// Both levels are ordered from the least recently recorded.
#[derive(Default)]
pub(super) struct ReadEvidence {
    readers: Mutex<VecDeque<(Reader, Items)>>,
}

impl ReadEvidence {
    pub(super) fn record(&self, reader: Reader, item: ItemKey, seen: Seen) {
        let mut readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        let mut items = readers
            .iter()
            .position(|(known, _)| *known == reader)
            .and_then(|at| readers.remove(at))
            .map_or_else(Items::new, |(_, items)| items);
        items.retain(|(known, _)| *known != item);
        if items.len() >= ITEMS_PER_READER {
            items.pop_front();
        }
        items.push_back((item, seen));
        if readers.len() >= READERS {
            readers.pop_front();
        }
        readers.push_back((reader, items));
    }

    pub(super) fn seen(&self, reader: Reader, item: &ItemKey) -> Option<Seen> {
        let readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        let (_, items) = readers.iter().find(|(known, _)| *known == reader)?;
        items
            .iter()
            .find(|(known, _)| known == item)
            .map(|(_, seen)| seen.clone())
    }
}
