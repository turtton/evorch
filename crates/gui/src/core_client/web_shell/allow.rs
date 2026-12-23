//! What the Web offers of the desktop's panes and features, decided once.
//!
//! The list is what the person approved for the Web (the M1 decision sheet, N1 to N40). What is
//! not on it is not drawn, and is not opened from anywhere: not by the default dock, a saved
//! layout, the ⚙ and Panels menus, a button inside a pane, or a chord. Every one of those ends in
//! a [`CoreTab`], an [`Effect`] or a [`FeatureId`], so the checks sit on those three and the
//! screen applies them at the places where a dock or an effect is taken in (see
//! `CoreClientScreen::draw`).
use egui_dock::DockState;

use crate::core_client::features::FeatureId;
use crate::core_client::shell::{CoreTab, Effect};

/// The features of the core the Web shows. Everything else is the desktop's: the settings, MCP,
/// the problem report, evaluations, the maintenance area, the core's lifecycle and the local
/// browser preview.
pub fn feature_allowed(feature: FeatureId) -> bool {
    matches!(
        feature,
        FeatureId::Workspace
            | FeatureId::Execution
            | FeatureId::Lanes
            | FeatureId::Diagnostics
            | FeatureId::Memory
            | FeatureId::PullRequests
            | FeatureId::Artifacts
    )
}

/// The features the Web leaves out, for the menus that list a feature by its id.
pub fn denied_features() -> Vec<FeatureId> {
    [
        FeatureId::Workspace,
        FeatureId::Mcp,
        FeatureId::Execution,
        FeatureId::Lanes,
        FeatureId::Settings,
        FeatureId::Diagnostics,
        FeatureId::Memory,
        FeatureId::Improvement,
        FeatureId::Evaluation,
        FeatureId::PullRequests,
        FeatureId::Maintenance,
        FeatureId::Artifacts,
        FeatureId::Browser,
        FeatureId::Restart,
    ]
    .into_iter()
    .filter(|feature| !feature_allowed(*feature))
    .collect()
}

/// The panes the Web shows. The Questions pane is the Inbox's (it lists the same questions with
/// the approvals); the Diff, the Terminal and the file preview read this machine's files; the
/// Discord pane edits a project's connection.
pub fn tab_allowed(tab: &CoreTab) -> bool {
    match tab {
        CoreTab::Projects
        | CoreTab::Conversation
        | CoreTab::Notifications
        | CoreTab::Plan
        | CoreTab::Context
        | CoreTab::ShellJobs
        | CoreTab::WorkingNote
        | CoreTab::Run(_)
        | CoreTab::Inbox => true,
        CoreTab::Feature(feature) => feature_allowed(*feature),
        CoreTab::Questions
        | CoreTab::Diff
        | CoreTab::Terminal
        | CoreTab::File(_)
        | CoreTab::Discord => false,
    }
}

/// Whether the Web carries out what a frame asked for. A refused effect is dropped before it is
/// applied, so it neither opens a pane nor a dialog nor starts what the dialog would.
pub fn effect_allowed(effect: &Effect) -> bool {
    match effect {
        // The problem report, the settings dialogs and what they lead to, the core's lifecycle
        // and a thread's own sandbox review are the desktop's.
        Effect::ReportProblem
        | Effect::CoreLifecycle
        | Effect::Settings(_)
        | Effect::SandboxReview { .. } => false,
        // Reminders, and files attached to a message, are not offered.
        Effect::Reminder(_)
        | Effect::AttachRequested { .. }
        | Effect::RetryAttachments { .. }
        | Effect::RemoveAttachment { .. } => false,
        // A page runs in the local renderer, which a tab does not have.
        Effect::Inline(_) | Effect::SnapshotCandidate(_) => false,
        // Nor does it hand a page to an app of the person's machine.
        Effect::OpenInDefaultApp(_) => false,
        // The View pane is not in a tab either.
        Effect::OpenInView(_) => false,
        Effect::OpenArtifact(open) => !open.is_page(),
        Effect::Reveal(feature) => feature_allowed(*feature),
        Effect::Open(tab) => tab_allowed(tab),
        _ => true,
    }
}

/// Takes every pane the Web does not offer out of `dock`, windows included. A leaf left empty
/// goes with its split, so a saved layout that had only such tabs in a column loses the column.
pub fn retain_allowed(dock: &mut DockState<CoreTab>) {
    dock.retain_tabs(|tab| tab_allowed(tab));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_client::features::settings::SettingsIntent;

    fn every_tab() -> Vec<CoreTab> {
        let mut tabs = vec![
            CoreTab::Projects,
            CoreTab::Conversation,
            CoreTab::Notifications,
            CoreTab::Questions,
            CoreTab::Plan,
            CoreTab::Context,
            CoreTab::Diff,
            CoreTab::Terminal,
            CoreTab::ShellJobs,
            CoreTab::WorkingNote,
            CoreTab::Discord,
            CoreTab::Inbox,
        ];
        tabs.extend(
            [
                FeatureId::Workspace,
                FeatureId::Mcp,
                FeatureId::Execution,
                FeatureId::Lanes,
                FeatureId::Settings,
                FeatureId::Diagnostics,
                FeatureId::Memory,
                FeatureId::Improvement,
                FeatureId::Evaluation,
                FeatureId::PullRequests,
                FeatureId::Maintenance,
                FeatureId::Artifacts,
                FeatureId::Browser,
                FeatureId::Restart,
            ]
            .map(CoreTab::Feature),
        );
        tabs
    }

    // Given: every pane and feature the desktop has
    // Then: the approved ones are on the list and the rest are not, one by one
    #[test]
    fn the_list_is_what_the_person_approved() {
        let shown: Vec<_> = every_tab().into_iter().filter(tab_allowed).collect();
        let approved = [
            CoreTab::Projects,
            CoreTab::Conversation,
            CoreTab::Notifications,
            CoreTab::Plan,
            CoreTab::Context,
            CoreTab::ShellJobs,
            CoreTab::WorkingNote,
            CoreTab::Inbox,
            CoreTab::Feature(FeatureId::Workspace),
            CoreTab::Feature(FeatureId::Execution),
            CoreTab::Feature(FeatureId::Lanes),
            CoreTab::Feature(FeatureId::Diagnostics),
            CoreTab::Feature(FeatureId::Memory),
            CoreTab::Feature(FeatureId::PullRequests),
            CoreTab::Feature(FeatureId::Artifacts),
        ];
        assert_eq!(shown, approved);
    }

    // Given: the effects that open a dialog, a pane or a local renderer the Web does not have
    // Then: none is carried out, and the ones the approved panes use are
    #[test]
    fn effects_of_panes_that_are_not_offered_are_refused() {
        for refused in [
            Effect::ReportProblem,
            Effect::CoreLifecycle,
            Effect::Settings(SettingsIntent::Features),
            Effect::Settings(SettingsIntent::ConfigFile),
            Effect::Open(CoreTab::Terminal),
            Effect::Open(CoreTab::Diff),
            Effect::Open(CoreTab::Questions),
            Effect::Open(CoreTab::Feature(FeatureId::Settings)),
            Effect::Open(CoreTab::Feature(FeatureId::Browser)),
            Effect::Reveal(FeatureId::Mcp),
        ] {
            assert!(!effect_allowed(&refused));
        }
        for allowed in [
            Effect::Open(CoreTab::Plan),
            Effect::Open(CoreTab::Inbox),
            Effect::Open(CoreTab::Conversation),
            Effect::Reveal(FeatureId::Lanes),
            Effect::ThemeSettings,
            Effect::ResetLayout,
        ] {
            assert!(effect_allowed(&allowed));
        }
    }
}
