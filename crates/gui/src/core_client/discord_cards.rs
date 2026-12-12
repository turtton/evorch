//! What the conversation a post was handed to shows of it: where it came from and who wrote it,
//! as the owner's Discord screen already shows them (P5 mock, "Discord post" row).
//!
//! The names are the owner's own screen's: the core puts them in the project's Discord status, the
//! Workspace feature copies the handed-on posts of the status here, and the transcript of the
//! conversation the posts were handed to looks a post up by its candidate ID. Nothing here comes
//! from the conversation's text, and nothing of it reaches an agent. A post that is not found is
//! not drawn as a row: the conversation shows the message it always did.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

/// What every candidate ID starts with (the core's `CANDIDATE_ID_PREFIX`; the screen has no
/// other way to tell a handed-on post from one the intake only answered).
pub const CANDIDATE_PREFIX: &str = "dcand-";

/// What the row of one handed-on post says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordPostCard {
    /// The conversation the post was handed to: the only one that draws the row.
    pub conversation: String,
    /// The Discord intake the post came through, which the row's button selects.
    pub intake: String,
    /// "guild › channel" and, for a thread of the channel, "› thread".
    pub place: String,
    /// The author's display name, when the core knows it.
    pub author: Option<String>,
}

/// The handed-on posts of the projects' Discord statuses, by candidate ID. `Clone` copies them.
#[derive(Default)]
pub struct DiscordCards {
    inner: Arc<Mutex<BTreeMap<String, DiscordPostCard>>>,
}

impl Clone for DiscordCards {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::new(Mutex::new(self.lock().clone())),
        }
    }
}

impl DiscordCards {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, DiscordPostCard>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Another hold on the same board, for the feature that fills it.
    pub fn handle(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }

    /// The posts the statuses say now, in place of those it said before.
    pub fn replace(&self, cards: BTreeMap<String, DiscordPostCard>) {
        *self.lock() = cards;
    }

    pub fn clear(&self) {
        self.lock().clear();
    }

    /// The card of `candidate`, when it was handed to `conversation`.
    pub fn card(&self, candidate: &str, conversation: &str) -> Option<DiscordPostCard> {
        self.lock()
            .get(candidate)
            .filter(|card| card.conversation == conversation)
            .cloned()
    }
}
