//! What the conversations of a Discord hand-off show of a post: where it came from and who wrote
//! it, as the owner's Discord screen already shows them (P5 mock, the "Handed off to" row of the
//! intake and the "Discord post" row of the conversation it went to).
//!
//! The names are the owner's own screen's: the core puts them in the project's Discord status, the
//! Workspace feature copies the posts of the status that were handed to the conversation the intake
//! hands to **now** here (the core marks them in their `post_id`), and a transcript looks a post up
//! by its candidate ID. Nothing here comes from the conversation's text, and nothing of it reaches
//! an agent. A post that is not found is not drawn as a row: the conversation shows the message it
//! always did.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use workbench_protocol::namespaces::settings::DiscordPostOutcome;

/// What every candidate ID starts with (the core's `CANDIDATE_ID_PREFIX`; the screen has no
/// other way to tell a candidate from any other text).
pub const CANDIDATE_PREFIX: &str = "dcand-";

/// Whether `text` has the shape of a candidate ID: its name space and then letters and digits.
pub fn is_candidate_id(text: &str) -> bool {
    text.strip_prefix(CANDIDATE_PREFIX).is_some_and(|rest| {
        !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

/// What the row of one handed-on post says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordPostCard {
    /// The conversation the post was handed to: the only one that draws the post's row.
    pub conversation: String,
    /// The Discord intake the post came through, which the post row's button selects and the only
    /// conversation that draws the intake's rows.
    pub intake: String,
    /// "guild › channel" and, for a thread of the channel, "› thread".
    pub place: String,
    /// The author's display name, when the core knows it.
    pub author: Option<String>,
    /// What the conversation reported of the post.
    pub outcome: DiscordPostOutcome,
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

    /// The card of `candidate`, when it came through `intake`.
    pub fn from_intake(&self, candidate: &str, intake: &str) -> Option<DiscordPostCard> {
        self.lock()
            .get(candidate)
            .filter(|card| card.intake == intake)
            .cloned()
    }
}

/// What the conversation reported of a post, as the screen's word and the color it is drawn in
/// (the Discord pane's chip says the same words).
pub fn outcome_style(outcome: DiscordPostOutcome) -> (&'static str, egui::Color32) {
    use crate::theme::tokens::palette;
    match outcome {
        DiscordPostOutcome::Waiting => ("Waiting", palette().TEXT_MUTED),
        DiscordPostOutcome::InProgress => ("In progress", palette().RUNNING),
        DiscordPostOutcome::Declined => ("Declined", palette().TEXT_MUTED),
        DiscordPostOutcome::Done => ("Done", palette().SUCCESS),
    }
}
