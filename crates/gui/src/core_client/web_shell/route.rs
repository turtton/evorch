//! Where a Web screen is, as the hash of its address: `#/` (the projects), `#/p/<project>` (a
//! project's threads), `#/t/<thread>` (a conversation), `#/t/<thread>/<pane>` (a pane of the
//! conversation, such as the plan), `#/inbox` and `#/admin`. `#/pane/<pane>` is a pane that
//! belongs to no thread (the usage, the memory). The back button of the browser, or of the phone,
//! goes up one step because each screen is its own entry of the history.
use workbench_protocol::ids::{ProjectId, ThreadId};

use crate::core_client::features::FeatureId;
use crate::core_client::shell::CoreTab;
use crate::core_client::web_shell::allow::tab_allowed;

/// The panes a one-column screen can show, by the word that ends their address.
const PANES: [(&str, CoreTab); 9] = [
    ("notifications", CoreTab::Notifications),
    ("plan", CoreTab::Plan),
    ("context", CoreTab::Context),
    ("agents", CoreTab::Feature(FeatureId::Execution)),
    ("jobs", CoreTab::ShellJobs),
    ("note", CoreTab::WorkingNote),
    ("lanes", CoreTab::Feature(FeatureId::Lanes)),
    ("memory", CoreTab::Feature(FeatureId::Memory)),
    ("usage", CoreTab::Feature(FeatureId::Diagnostics)),
];
const MORE_PANES: [(&str, CoreTab); 2] = [
    ("artifacts", CoreTab::Feature(FeatureId::Artifacts)),
    ("pull-requests", CoreTab::Feature(FeatureId::PullRequests)),
];

fn pane_name(tab: &CoreTab) -> Option<&'static str> {
    PANES
        .iter()
        .chain(MORE_PANES.iter())
        .find(|(_, pane)| pane == tab)
        .map(|(name, _)| *name)
        // A run's transcript has no address of its own: it comes back as the list of runs.
        .or_else(|| matches!(tab, CoreTab::Run(_)).then_some("agents"))
}

fn pane_of(name: &str) -> Option<CoreTab> {
    PANES
        .iter()
        .chain(MORE_PANES.iter())
        .find(|(word, _)| *word == name)
        .map(|(_, tab)| *tab)
}

/// One screen of the one-column shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Projects,
    Threads(ProjectId),
    Conversation(ThreadId),
    /// A pane, of a thread when it has one.
    Pane {
        thread: Option<ThreadId>,
        tab: CoreTab,
    },
    Decisions,
    Admin,
}

impl Route {
    /// The screen an address names; an address that names nothing known is the projects.
    pub fn parse(hash: &str) -> Self {
        let path = hash.trim_start_matches('#').trim_matches('/');
        let mut parts = path.split('/');
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some("p"), Some(project), None, _) => ProjectId::new(project)
                .map(Self::Threads)
                .unwrap_or(Self::Projects),
            (Some("t"), Some(thread), None, _) => ThreadId::new(thread)
                .map(Self::Conversation)
                .unwrap_or(Self::Projects),
            (Some("t"), Some(thread), Some(pane), None) => {
                match (ThreadId::new(thread), pane_of(pane)) {
                    (Ok(thread), Some(tab)) if tab_allowed(&tab) => Self::Pane {
                        thread: Some(thread),
                        tab,
                    },
                    (Ok(thread), _) => Self::Conversation(thread),
                    _ => Self::Projects,
                }
            }
            (Some("pane"), Some(pane), None, _) => pane_of(pane)
                .filter(tab_allowed)
                .map_or(Self::Projects, |tab| Self::Pane { thread: None, tab }),
            // `inbox` is the address this pane had before.
            (Some("decisions" | "inbox"), None, ..) => Self::Decisions,
            (Some("admin"), None, ..) => Self::Admin,
            _ => Self::Projects,
        }
    }

    /// The hash that names this screen.
    pub fn hash(&self) -> String {
        match self {
            Self::Projects => "#/".to_owned(),
            Self::Threads(project) => format!("#/p/{project}"),
            Self::Conversation(thread) => format!("#/t/{thread}"),
            Self::Pane {
                thread: Some(thread),
                tab,
            } => match pane_name(tab) {
                Some(name) => format!("#/t/{thread}/{name}"),
                None => format!("#/t/{thread}"),
            },
            Self::Pane { thread: None, tab } => match pane_name(tab) {
                Some(name) => format!("#/pane/{name}"),
                None => "#/".to_owned(),
            },
            Self::Decisions => "#/decisions".to_owned(),
            Self::Admin => "#/admin".to_owned(),
        }
    }

    /// The screen one step up, which the ‹ button goes to: a pane to its conversation, a
    /// conversation to its project's threads, the rest to the projects.
    pub fn parent(&self, project_of: impl Fn(&ThreadId) -> Option<ProjectId>) -> Option<Self> {
        match self {
            Self::Projects => None,
            Self::Threads(_) | Self::Decisions | Self::Admin => Some(Self::Projects),
            Self::Conversation(thread) => {
                Some(project_of(thread).map_or(Self::Projects, Self::Threads))
            }
            Self::Pane {
                thread: Some(thread),
                ..
            } => Some(Self::Conversation(thread.clone())),
            Self::Pane { thread: None, .. } => Some(Self::Projects),
        }
    }

    /// The pane this screen is, for the one-column shell to draw.
    pub fn tab(&self) -> Option<CoreTab> {
        match self {
            Self::Conversation(_) => Some(CoreTab::Conversation),
            Self::Pane { tab, .. } => Some(*tab),
            Self::Decisions => Some(CoreTab::Decisions),
            _ => None,
        }
    }

    pub fn thread(&self) -> Option<&ThreadId> {
        match self {
            Self::Conversation(thread) => Some(thread),
            Self::Pane { thread, .. } => thread.as_ref(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(id: &str) -> ThreadId {
        ThreadId::new(id).unwrap()
    }

    // Given: each address the old Web page took, and the one a pane adds
    // Then: it names its screen, and the screen's own hash names it back
    #[test]
    fn the_addresses_of_the_old_page_and_of_a_pane_round_trip() {
        for (hash, route) in [
            ("#/", Route::Projects),
            (
                "#/p/proj-1",
                Route::Threads(ProjectId::new("proj-1").unwrap()),
            ),
            ("#/t/thr-1", Route::Conversation(thread("thr-1"))),
            (
                "#/t/thr-1/plan",
                Route::Pane {
                    thread: Some(thread("thr-1")),
                    tab: CoreTab::Plan,
                },
            ),
            (
                "#/t/thr-1/agents",
                Route::Pane {
                    thread: Some(thread("thr-1")),
                    tab: CoreTab::Feature(FeatureId::Execution),
                },
            ),
            ("#/decisions", Route::Decisions),
            ("#/admin", Route::Admin),
            (
                "#/pane/usage",
                Route::Pane {
                    thread: None,
                    tab: CoreTab::Feature(FeatureId::Diagnostics),
                },
            ),
        ] {
            assert_eq!(Route::parse(hash), route, "{hash}");
            assert_eq!(route.hash(), hash);
        }
    }

    // Given: an address with no thread, no pane the Web offers, or nothing known
    // Then: it opens the conversation or the projects, never a pane that is not offered
    #[test]
    fn an_address_that_names_nothing_the_web_offers_falls_back() {
        assert_eq!(Route::parse(""), Route::Projects);
        assert_eq!(Route::parse("#/nowhere"), Route::Projects);
        assert_eq!(
            Route::parse("#/t/thr-1/terminal"),
            Route::Conversation(thread("thr-1"))
        );
        assert_eq!(Route::parse("#/pane/terminal"), Route::Projects);
        assert_eq!(Route::parse("#/t/"), Route::Projects);
    }

    // Given: a pane, a conversation and the screens beside them
    // Then: ‹ goes up one step at a time, to the thread's project when it is known
    #[test]
    fn back_goes_up_one_step() {
        let project = |_: &ThreadId| Some(ProjectId::new("proj-1").unwrap());
        let pane = Route::Pane {
            thread: Some(thread("thr-1")),
            tab: CoreTab::Plan,
        };
        let conversation = pane.parent(project).unwrap();
        assert_eq!(conversation, Route::Conversation(thread("thr-1")));
        let threads = conversation.parent(project).unwrap();
        assert_eq!(threads, Route::Threads(ProjectId::new("proj-1").unwrap()));
        assert_eq!(threads.parent(project), Some(Route::Projects));
        assert_eq!(Route::Projects.parent(project), None);
        assert_eq!(
            Route::Conversation(thread("thr-1")).parent(|_| None),
            Some(Route::Projects)
        );
    }
}
