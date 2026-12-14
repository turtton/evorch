//! The project categories of the sidebar: the core's saved layout of the project list, how an
//! edit of it is sent, and how it is drawn and dragged.
//!
//! The core owns the layout. This feature reads it (`get_project_layout`), shows it cut down to
//! the projects it lists, and sends a whole new layout (`set_project_layout`) made from the layout
//! it read and the revision that came with it. See [`state`] for how an edit is followed to the
//! reading that confirms it.
mod drag;
pub(super) mod draw;
pub(super) mod model;
pub(super) mod state;

use super::{Inflight, MAX_BUSY_RETRIES, Outgoing, WorkspaceFeature, rejection_text};
use crate::core_client::features::FeatureError;
use model::Layout;
use state::{Action, Phase, Problem};
use workbench_protocol::{
    commands::Command,
    errors::ErrorCode,
    namespaces::workspace::{ProjectLayoutView, WorkspaceCommand, WorkspaceQuery, WorkspaceResult},
    queries::Query,
};

impl WorkspaceFeature {
    /// Asks the core for the layout again; what was asked before is no longer the newest.
    pub(super) fn request_layout(&mut self) {
        let generation = self.layout.next_read();
        self.request_layout_numbered(generation, 0);
    }

    pub(super) fn request_layout_numbered(&mut self, generation: u64, retries: u8) {
        let tag = self.tag(Inflight::Layout(generation, retries));
        self.outbox.push(Outgoing::Query(
            tag,
            Query::Workspace(WorkspaceQuery::GetProjectLayout {}),
        ));
    }

    /// Asks again a read the core refused as busy, unless a newer one was asked for meanwhile.
    pub(super) fn retry_layout_read(&mut self, generation: u64, retries: u8) -> bool {
        if retries >= MAX_BUSY_RETRIES {
            return false;
        }
        if generation == self.layout.latest {
            self.request_layout_numbered(generation, retries + 1);
        }
        true
    }

    pub(super) fn layout_read(&mut self, generation: u64, view: ProjectLayoutView) {
        self.layout.read_done(generation, view);
    }

    pub(super) fn layout_read_failed(&mut self, generation: u64, error: &FeatureError) {
        let problem = if error.code == Some(ErrorCode::LimitExceeded) {
            Problem::Limit(error.message.clone())
        } else {
            Problem::Read(error.message.clone())
        };
        self.layout.read_failed(generation, problem);
    }

    /// The core answered the edit that was sent.
    pub(super) fn layout_command_result(&mut self, result: Option<&WorkspaceResult>) {
        match result {
            Some(WorkspaceResult::Applied(_)) => self.layout.command_done(true, None),
            Some(WorkspaceResult::Rejected(rejection)) => self
                .layout
                .command_done(false, Some(rejection_text(rejection))),
            _ => self
                .layout
                .command_done(false, Some("the core answered something unexpected".into())),
        }
        self.request_layout();
    }

    /// The edit was not answered. It is never sent again; the layout is read to see what became
    /// of it.
    pub(super) fn layout_command_failed(&mut self, error: &FeatureError) {
        let notice = if error.outcome_unknown {
            format!("not known whether it was applied: {}", error.message)
        } else {
            error.message.clone()
        };
        self.layout.command_done(false, Some(notice));
        self.request_layout();
    }

    fn send_layout(&mut self, draft: Layout) {
        let Some(command) = self.layout.command(&draft) else {
            return;
        };
        self.layout.notice = None;
        self.layout.phase = Phase::Sending { draft, shown: true };
        let tag = self.tag(Inflight::LayoutCommand);
        self.outbox.push(Outgoing::Command(
            tag,
            Command::Workspace(WorkspaceCommand::SetProjectLayout(command)),
        ));
    }

    /// Does what the last frame of the sidebar asked for on the layout.
    pub(super) fn apply_layout_actions(&mut self, held: bool) {
        let actions = std::mem::take(&mut self.layout.actions);
        for action in actions {
            let draft = match action {
                Action::Retry => {
                    self.request_layout();
                    continue;
                }
                _ if held => continue,
                Action::Drop(item, drop) => self
                    .layout
                    .edited(|layout| *layout = layout.dropped(&item, &drop)),
                Action::NewCategory { name, first } => self.layout.edited(|layout| {
                    layout.add_category(&name, first.as_ref());
                }),
                Action::Rename { id, name } => self
                    .layout
                    .edited(|layout| layout.rename_category(&id, &name)),
                Action::Delete(id) => self.layout.edited(|layout| layout.delete_category(&id)),
            };
            if let Some(draft) = draft {
                self.send_layout(draft);
            }
        }
    }

    /// What to tell about the saved order outside the sidebar (the compact Web screen).
    pub fn layout_notice(&self) -> Option<String> {
        self.layout.notice_text()
    }

    /// The categories whose heading the person folded, for the session file; ids the core does
    /// not have (after what was read) are dropped.
    pub fn collapsed_categories(&self) -> Vec<String> {
        let known = self.layout.base.as_ref().map(|base| &base.layout);
        self.view
            .collapsed_categories
            .iter()
            .filter(|id| known.is_none_or(|layout| layout.category(id).is_some()))
            .cloned()
            .collect()
    }

    /// Folds the categories the session file kept folded.
    pub fn restore_collapsed_categories(&mut self, ids: impl IntoIterator<Item = String>) {
        self.view.collapsed_categories = ids.into_iter().collect();
    }

    /// The category name of every listed project, for a screen that shows no headings.
    pub fn category_of(&self, project: &workbench_protocol::ids::ProjectId) -> Option<&str> {
        let layout = self.layout.shown()?;
        layout
            .categories
            .iter()
            .find(|c| c.projects.contains(project))
            .map(|c| c.name.as_str())
    }

    /// The projects as the compact screen lists them: in the order of the sidebar's display.
    pub fn display_order<'a>(
        &'a self,
        listing: &[&'a workbench_protocol::views::ProjectSummary],
    ) -> Vec<&'a workbench_protocol::views::ProjectSummary> {
        let display = self.layout.display(listing);
        let by_id: std::collections::BTreeMap<_, _> = listing.iter().map(|p| (&p.id, *p)).collect();
        display
            .uncategorized
            .iter()
            .chain(display.categories.iter().flat_map(|c| &c.projects))
            .filter_map(|id| by_id.get(id).copied())
            .collect()
    }
}
