//! Opening the conversation an id in an assistant message names.
//!
//! The text only says which lane, thread or run was pressed; the client's own projection
//! (and, for a lane the client has not listed, the lane ledger) says where it lives. What
//! opens is the history the Projects tab would open: nothing is resumed, reconnected or
//! created, and an id the client cannot place leaves the selection and the draft alone.

use tokio::sync::mpsc::Sender;
use workbench_protocol::{
    ids::{ProjectId, ThreadId},
    lane_attention::LaneId,
};

use super::connection::Action;
use super::features::Navigation;
use super::{Shared, apply_navigation, shell};
use crate::panes::markdown_render::ConversationTarget;

pub(super) const UNAVAILABLE: &str = "This conversation is unavailable.";

/// The selection and layout a link changes.
pub(super) struct Opener<'a> {
    pub tx: &'a Sender<Action>,
    pub shared: &'a mut Shared,
    pub project: &'a mut Option<ProjectId>,
    pub selected: &'a mut Option<ThreadId>,
    pub dock: &'a mut egui_dock::DockState<shell::CoreTab>,
}

impl Opener<'_> {
    /// Opens `target`, or asks the ledger where a lane is when the client does not know.
    pub(super) fn open(&mut self, target: ConversationTarget) {
        if let Some(lanes) = self.shared.features.lanes_mut() {
            lanes.drop_lane_link();
        }
        match target {
            ConversationTarget::Thread(id) => self.open_thread(&id),
            ConversationTarget::Run(id) => {
                let thread = self
                    .shared
                    .cache
                    .runs
                    .get(&id)
                    .map(|run| run.thread.to_string());
                match thread {
                    Some(thread) => self.open_thread(&thread),
                    None => self.unavailable(),
                }
            }
            ConversationTarget::Lane(id) => {
                let Ok(lane) = LaneId::new(id) else {
                    return self.unavailable();
                };
                let epoch = self.shared.conversation_selection_epoch;
                let Some(lanes) = self.shared.features.lanes_mut() else {
                    return self.unavailable();
                };
                match lanes.thread_of_lane(&lane).map(ToString::to_string) {
                    Some(thread) => self.open_thread(&thread),
                    None => lanes.ask_lane_link(lane, epoch),
                }
            }
        }
    }

    /// Finishes a lane link the ledger has answered, unless the person moved on since.
    pub(super) fn settle_lane(&mut self) {
        let Some((epoch, thread)) = self
            .shared
            .features
            .lanes_mut()
            .and_then(|lanes| lanes.take_lane_link_outcome())
        else {
            return;
        };
        if epoch != self.shared.conversation_selection_epoch {
            return;
        }
        match thread {
            Some(thread) => self.open_thread(thread.as_str()),
            None => self.unavailable(),
        }
    }

    fn open_thread(&mut self, thread: &str) {
        let Some(summary) = self.shared.cache.threads.get(thread) else {
            return self.unavailable();
        };
        let navigation = Navigation::SelectThread {
            project: summary.project.clone(),
            thread: summary.id.clone(),
        };
        apply_navigation(
            self.tx,
            self.shared,
            self.project,
            self.selected,
            navigation,
        );
        shell::focus(self.dock, shell::CoreTab::Conversation);
    }

    fn unavailable(&mut self) {
        UNAVAILABLE.clone_into(&mut self.shared.status);
    }
}
