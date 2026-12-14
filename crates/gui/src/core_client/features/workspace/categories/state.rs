//! What the sidebar knows of the core's project layout, and what it does with an edit.
//!
//! The core holds the layout and numbers it with a revision. An edit is made on a copy of the
//! layout read together with that revision, and sent quoting it; nothing the person changed is
//! shown as saved before the core said so. `Phase` follows one edit from the click to the
//! reading that confirms it. `generation` numbers the reads, so that an answer to a read that
//! was asked before a later one is not taken for the newest.
use super::model::{DragItem, Layout, Section, arrange_display};
use workbench_protocol::{
    namespaces::workspace::{ProjectCategoryInput, ProjectLayoutView, SetProjectLayout},
    wire::Revision,
};

/// A layout read, with the revision it was read at (what an edit quotes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    pub layout: Layout,
    pub revision: Revision,
}

impl Base {
    pub fn from_view(view: ProjectLayoutView) -> Self {
        let categories = view
            .categories
            .into_iter()
            .map(|c| super::model::Category {
                id: c.id,
                name: c.name,
                projects: c.projects,
            })
            .collect();
        Self {
            layout: Layout {
                uncategorized: view.uncategorized,
                categories,
            },
            revision: view.revision,
        }
    }
}

/// Where the one edit that may be on its way stands.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    /// The command was sent; `shown` while the draft may be drawn (a reset ends that).
    Sending { draft: Layout, shown: bool },
    /// The core answered (or its answer is lost); the edit counts as done when a read made
    /// after `after` comes back. `draft` is what the core saved, when it said so.
    Confirming { draft: Option<Layout>, after: u64 },
}

/// What the person asked for on the layout, applied once the frame is drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Drop(DragItem, super::model::Drop),
    NewCategory {
        name: String,
        first: Option<workbench_protocol::ids::ProjectId>,
    },
    Rename {
        id: String,
        name: String,
    },
    Delete(String),
    Retry,
}

/// The inline name field of a category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameTarget {
    /// A category that is made when the name is confirmed, holding `first` when given.
    New(Option<workbench_protocol::ids::ProjectId>),
    Rename(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameEdit {
    pub target: NameTarget,
    pub text: String,
    pub focus: bool,
}

/// How a read of the layout ended, for the notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// The read failed; it can be asked again.
    Read(String),
    /// The core refused to give a layout this large; nothing can be edited.
    Limit(String),
}

#[derive(Debug, Default)]
pub struct LayoutState {
    pub base: Option<Base>,
    /// Why the core could not read the saved order; the base then lists the projects by name.
    pub unreadable: Option<String>,
    pub problem: Option<Problem>,
    pub phase: Phase,
    pub generation: u64,
    pub latest: u64,
    /// What the core said about the last edit, when it was refused or is not known.
    pub notice: Option<String>,
    pub name_edit: Option<NameEdit>,
    /// The category a delete is asked to be confirmed for.
    pub confirm_delete: Option<String>,
    pub actions: Vec<Action>,
    pub slots: super::drag::Slots,
}

impl LayoutState {
    /// The layout the sidebar shows, before it is cut down to the listed projects: an edit
    /// that is on its way or confirmed, else what was read. `None` while nothing was read.
    pub fn shown(&self) -> Option<&Layout> {
        match &self.phase {
            Phase::Sending { draft, shown: true } => Some(draft),
            Phase::Confirming {
                draft: Some(draft), ..
            } => Some(draft),
            _ => self.base.as_ref().map(|base| &base.layout),
        }
    }

    /// The categories and projects as the sidebar lists them.
    pub fn display(&self, listing: &[&workbench_protocol::views::ProjectSummary]) -> Layout {
        arrange_display(listing, self.shown())
    }

    /// Whether a category is being named for the first time.
    pub fn creating(&self) -> bool {
        matches!(
            self.name_edit,
            Some(NameEdit {
                target: NameTarget::New(_),
                ..
            })
        )
    }

    /// Whether an edit may be made now: what it is made on is read and nothing is on its way.
    pub fn editable(&self) -> bool {
        self.phase == Phase::Idle && self.base.is_some() && self.problem.is_none()
    }

    /// What to tell the person about the saved order, when it is not as it should be.
    pub fn notice_text(&self) -> Option<String> {
        if let Some(Problem::Limit(message)) = &self.problem {
            return Some(message.clone());
        }
        if let Some(notice) = &self.notice {
            return Some(notice.clone());
        }
        if let Some(Problem::Read(error)) = &self.problem {
            return Some(format!("Could not read the project order: {error}"));
        }
        self.unreadable.as_ref().map(|reason| {
            format!(
                "Saved project order could not be read ({reason}). Projects are listed by name; \
                 rearranging saves a new order."
            )
        })
    }

    /// Whether the notice offers to read again.
    pub fn can_retry(&self) -> bool {
        matches!(self.problem, Some(Problem::Read(_)))
    }

    /// The command for `draft`, quoting the revision of what it was made from.
    pub fn command(&self, draft: &Layout) -> Option<SetProjectLayout> {
        let base = self.base.as_ref()?;
        Some(SetProjectLayout {
            uncategorized: draft.uncategorized.clone(),
            categories: draft
                .categories
                .iter()
                .map(|c| ProjectCategoryInput {
                    id: (!c.id.starts_with(super::model::NEW_PREFIX)).then(|| c.id.clone()),
                    name: c.name.clone(),
                    projects: c.projects.clone(),
                })
                .collect(),
            expected_revision: base.revision,
        })
    }

    /// Forgets what was read (a new connection): only an edit the core already confirmed
    /// stays drawn, and what is on its way is no longer.
    pub fn reset(&mut self) {
        self.base = None;
        self.unreadable = None;
        self.problem = None;
        self.generation += 1;
        self.latest = self.generation;
        match &mut self.phase {
            Phase::Idle => {}
            Phase::Sending { shown, .. } => *shown = false,
            Phase::Confirming { after, .. } => *after = self.generation + 1,
        }
    }

    /// A read is asked for: its number, and the one the confirmation waits for.
    pub fn next_read(&mut self) -> u64 {
        self.generation += 1;
        self.latest = self.generation;
        if let Phase::Confirming { after, .. } = &mut self.phase {
            *after = self.generation;
        }
        self.generation
    }

    /// The core answered a read numbered `generation`. An answer older than the newest read
    /// is dropped.
    pub fn read_done(&mut self, generation: u64, view: ProjectLayoutView) {
        if generation < self.latest {
            return;
        }
        self.unreadable = view.unreadable.clone();
        self.base = Some(Base::from_view(view));
        self.problem = None;
        self.settle(generation);
    }

    /// A read numbered `generation` failed (`limit`: the core refused a layout this large).
    pub fn read_failed(&mut self, generation: u64, problem: Problem) {
        if generation < self.latest {
            return;
        }
        if matches!(problem, Problem::Limit(_)) {
            self.base = None;
            self.unreadable = None;
            self.settle(generation);
        }
        self.problem = Some(problem);
    }

    fn settle(&mut self, generation: u64) {
        if let Phase::Confirming { after, .. } = &self.phase
            && generation >= *after
        {
            self.phase = Phase::Idle;
        }
    }

    /// The core said the edit was saved, refused it, or its outcome is not known. A refusal or
    /// an unknown outcome is shown as `notice`; the layout is read again either way.
    pub fn command_done(&mut self, saved: bool, notice: Option<String>) {
        let draft = match std::mem::take(&mut self.phase) {
            Phase::Sending { draft, .. } => saved.then_some(draft),
            Phase::Confirming { draft, .. } => draft.filter(|_| saved),
            Phase::Idle => None,
        };
        self.phase = Phase::Confirming { draft, after: 0 };
        self.notice = notice;
    }

    /// Where `project` is in the layout shown, for a menu.
    pub fn section_of(&self, project: &workbench_protocol::ids::ProjectId) -> Option<Section> {
        self.shown()?.section_of(project)
    }

    /// The categories to offer in a "move to" menu.
    pub fn category_names(&self) -> Vec<(String, String)> {
        self.shown()
            .map(|layout| {
                layout
                    .categories
                    .iter()
                    .map(|c| (c.id.clone(), c.name.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The edit that puts `project` at `place`, made on what was read.
    pub fn edited(&self, edit: impl FnOnce(&mut Layout)) -> Option<Layout> {
        if !self.editable() {
            return None;
        }
        let base = self.base.as_ref()?;
        let mut draft = base.layout.clone();
        edit(&mut draft);
        (draft != base.layout).then_some(draft)
    }
}
