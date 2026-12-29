//! The Context tab's Preview and Compare roles: what the base context of a new run of a chosen
//! shape would hold, read from the core without starting anything.
//!
//! A shape is a role, a category, the skills it loads and whether it is a root conversation or a
//! run a parent started. The choices come from what the core already tells the desktop: the roles
//! of the Agent Roles screen, the categories of the settings view (`get_binding_settings`) and the
//! project's skills (`list_skills`). The core answers a list of sections and tools without their
//! text (`get_context_preview`); a section's text is read when its row is opened
//! (`get_context_section`), bound to the preview it was chosen from, so a rules file edited
//! meanwhile is answered as changed and never as another section's text.
//!
//! Compare reads the same preview once for each side and sets them against each other here: no
//! read of the core is made for the difference.
use std::collections::{BTreeMap, BTreeSet};

use egui::{RichText, vec2};
use workbench_protocol::{
    errors::ErrorCode,
    ids::{ProjectId, ThreadId},
    namespaces::{
        WorkspaceQuery, WorkspaceReply,
        diagnostics::{
            ContextPreview, ContextPreviewSpec, ContextSectionBody, ContextWindow,
            ContextWindowSource, DiagnosticsQuery, DiagnosticsReply, GetContextPreview,
            GetContextSection, PreviewNote,
        },
        settings::{SettingsQuery, SettingsReply},
        workspace::{ProjectTarget, SkillSummary},
    },
    operation::{OperationState, OperationView},
    queries::{Query, QueryReply},
};

use super::context_body::message_row;
use super::read::{Phase, Read, cut_note, phase_label};
use crate::core_client::features::FeatureError;
use crate::core_client::features::reshown::{Reshown, Shown};
use crate::format::compact_count as compact_tokens;
use crate::model::role_settings::{ROLES, RoleInfo};
use crate::theme::text::{h4, medium, muted, section};
use crate::theme::tokens::{SP_1, SP_3, palette};
use crate::theme::widgets::{reason_label, soft_frame, spinner};

/// Section texts held open at once on one side.
const MAX_OPEN: usize = 8;

/// The height a section's text takes before it scrolls inside its own frame.
const BODY_HEIGHT: f32 = 240.0;

/// The pane width from which Compare puts its two sides in columns; narrower, they are stacked.
const TWO_COLUMNS_FROM: f32 = 720.0;

const NONE: &str = "\u{2014}";

pub(super) const CHANGED: &str =
    "The preview changed since the list was read: a rules file, a skill or a setting was edited.";
pub(super) const FOLLOWING: &str =
    "A rules file, a skill or a setting was edited. The preview is being read again…";
/// Said over a section's text while the one of the preview on screen is not read yet.
pub(super) const BEFORE: &str = "The text below is from before the preview changed.";
const NO_TEXT: &str = "This section has no text.";
const NOT_COMPOSED: &str = "The core cannot compose this shape: the role has no model route in the settings, it names a category or a skill that is unknown, or the thread is outside the project. Change the choice, or turn off the thread's directories.";

/// What the tab shows: a run's saved context, the preview of one shape, or two shapes against
/// each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Mode {
    #[default]
    Run,
    Preview,
    Compare,
}

impl Mode {
    pub(super) const ALL: [Self; 3] = [Self::Run, Self::Preview, Self::Compare];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Run => "Run",
            Self::Preview => "Preview",
            Self::Compare => "Compare roles",
        }
    }
}

/// The project and thread the previews are composed for: the selection of the window.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Scope {
    pub project: Option<ProjectId>,
    pub thread: Option<ThreadId>,
}

/// The roles a preview can be made for: every role of the Agent Roles screen that starts
/// conversations with a base context.
fn previewable() -> impl Iterator<Item = &'static RoleInfo> {
    ROLES
        .iter()
        .filter(|role| !role.is_compactor() && !role.is_image_generator())
}

fn role_info(key: &str) -> Option<&'static RoleInfo> {
    ROLES.iter().find(|role| role.key == key)
}

/// What is chosen of one side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Shape {
    pub role: &'static str,
    pub category: Option<String>,
    pub skills: BTreeSet<String>,
    pub conversation: bool,
    pub child: bool,
}

impl Shape {
    pub(super) fn new(role: &'static str) -> Self {
        Self {
            role,
            category: None,
            skills: BTreeSet::new(),
            conversation: true,
            child: false,
        }
    }

    fn spec(&self, scope: &Scope, use_thread: bool) -> ContextPreviewSpec {
        ContextPreviewSpec {
            role: self.role.to_owned(),
            category: self.category.clone(),
            load_skills: self.skills.iter().cloned().collect(),
            conversation: self.conversation,
            child: self.child,
            project: scope.project.clone(),
            thread: scope
                .project
                .as_ref()
                .and(scope.thread.clone())
                .filter(|_| use_thread),
        }
    }
}

enum Failure {
    /// The preview was composed again with another outcome.
    Changed,
    /// The preview is being read again because of that.
    Following,
    Text(String),
}

struct Slot {
    read: Read,
    request: Option<GetContextSection>,
    /// The first ask, or a retry, is not sent yet.
    wanted: bool,
    body: Option<ContextSectionBody>,
    failure: Option<Failure>,
    /// The preview was already read again for this section: one that changes once more waits for
    /// the person.
    followed: bool,
}

/// The opened sections of one side's preview. What is held belongs to that preview: another shape
/// drops every text, a preview read again keeps open the sections it still has, and an answer to
/// an ask made before that is not applied.
#[derive(Default)]
struct Sections {
    epoch: u64,
    /// The opened sections, oldest first.
    order: Vec<u32>,
    slots: BTreeMap<u32, Slot>,
    /// The latest generation of any section closed: one opened again starts after it, so a late
    /// answer of its earlier opening is not taken for the new one.
    closed_generation: u64,
}

impl Sections {
    fn reset(&mut self) {
        self.epoch += 1;
        self.order.clear();
        self.slots.clear();
    }

    fn close(&mut self, index: u32) -> bool {
        let Some(slot) = self.slots.remove(&index) else {
            return false;
        };
        self.closed_generation = self.closed_generation.max(slot.read.generation());
        true
    }

    /// Opens a closed section and closes an open one. Opening one past [`MAX_OPEN`] closes the
    /// oldest.
    fn toggle(&mut self, index: u32) {
        if self.close(index) {
            self.order.retain(|open| *open != index);
            return;
        }
        if self.order.len() >= MAX_OPEN {
            let oldest = self.order.remove(0);
            self.close(oldest);
        }
        self.order.push(index);
        self.slots.insert(
            index,
            Slot {
                read: Read::after(self.closed_generation),
                request: None,
                wanted: true,
                body: None,
                failure: None,
                followed: false,
            },
        );
    }

    /// Whether a section was answered as changed and the preview is to be read again for it: true
    /// once per section.
    fn take_changed(&mut self) -> bool {
        let mut found = false;
        for slot in self.slots.values_mut() {
            if matches!(slot.failure, Some(Failure::Changed)) && !slot.followed {
                slot.failure = Some(Failure::Following);
                found = true;
            }
        }
        found
    }

    /// The preview `before` was replaced by `now`. A section of the same kind and source stays
    /// open and is asked for again, its text left on screen until the answer: a preview that is
    /// named the same holds the same texts, and nothing is asked for those already read.
    fn follow(&mut self, before: &ContextPreview, now: &ContextPreview) {
        let same = before.snapshot_ref == now.snapshot_ref;
        let place = |preview: &ContextPreview, index: u32| {
            preview
                .sections
                .iter()
                .find(|part| part.index == index)
                .map(|part| (part.kind.clone(), part.source.clone()))
        };
        self.epoch += 1;
        let gone: Vec<u32> = self
            .slots
            .keys()
            .copied()
            .filter(|index| {
                let held = place(now, *index);
                held.is_none() || held != place(before, *index)
            })
            .collect();
        for index in gone {
            self.close(index);
            self.order.retain(|open| *open != index);
        }
        for slot in self.slots.values_mut() {
            slot.followed |= matches!(slot.failure, Some(Failure::Following));
            if !same || slot.body.is_none() || slot.failure.is_some() {
                slot.failure = None;
                slot.wanted = true;
            }
        }
    }

    fn event(&mut self, view: &OperationView) {
        for slot in self.slots.values_mut() {
            slot.read.event(view);
        }
    }
}

/// One side: its shape, the preview read for it and the sections opened in it.
struct Side {
    shape: Shape,
    read: Read,
    request: Option<GetContextPreview>,
    preview: Option<ContextPreview>,
    /// The preview is to be read for the shape chosen now.
    due: bool,
    /// What it was composed from may have changed: it is read again beside the one on screen.
    outdated: bool,
    sections: Sections,
}

impl Side {
    fn new(shape: Shape) -> Self {
        Self {
            shape,
            read: Read::default(),
            request: None,
            preview: None,
            due: true,
            outdated: false,
            sections: Sections::default(),
        }
    }

    /// What was read is not for what is chosen now, even if its answer is still on the way.
    fn restart(&mut self) {
        self.read.forget();
        self.request = None;
        self.preview = None;
        self.sections.reset();
        self.due = true;
        self.outdated = false;
    }
}

enum Fetch<T> {
    Idle,
    Waiting,
    Ready(T),
    Failed(String),
}

impl<T> Fetch<T> {
    fn data(&self) -> Option<&T> {
        match self {
            Self::Ready(data) => Some(data),
            _ => None,
        }
    }

    /// Takes an answer. What was read before stays when reading it again fails.
    fn settle(&mut self, answer: Self) {
        if self.data().is_none() || answer.data().is_some() {
            *self = answer;
        }
    }
}

struct ProjectSkills {
    project: ProjectId,
    generation: u64,
    fetch: Fetch<Vec<SkillSummary>>,
}

/// What the shapes can be set to.
struct Choices {
    /// The categories of each role, by the role's address in the settings.
    categories: Fetch<BTreeMap<String, Vec<String>>>,
    settings_generation: u64,
    skills: Option<ProjectSkills>,
    skills_generation: u64,
    /// Both are to be read again, beside what is offered now.
    outdated: bool,
}

impl Choices {
    fn categories_of(&self, role: &str) -> &[String] {
        let Some(info) = role_info(role) else {
            return &[];
        };
        self.categories
            .data()
            .and_then(|all| all.get(info.address))
            .map_or(&[], Vec::as_slice)
    }
}

/// Which read an answer is for.
#[derive(Debug, Clone)]
pub(super) enum AskKind {
    Preview {
        side: usize,
        generation: u64,
    },
    Section {
        side: usize,
        epoch: u64,
        index: u32,
        generation: u64,
    },
    Settings {
        generation: u64,
    },
    Skills {
        project: ProjectId,
        generation: u64,
    },
}

pub(super) struct Ask {
    pub kind: AskKind,
    pub query: Query,
}

pub(super) struct PreviewState {
    sides: [Side; 2],
    scope: Scope,
    /// Whether the selected thread's own directories are part of the shape. On by default: the
    /// preview then names the thread's scratch directory the way the run would see it.
    use_thread: bool,
    choices: Choices,
    reshown: Reshown,
}

impl Default for PreviewState {
    fn default() -> Self {
        Self {
            sides: [
                Side::new(Shape::new("orchestrator")),
                Side::new(Shape::new("worker")),
            ],
            scope: Scope::default(),
            use_thread: true,
            choices: Choices {
                categories: Fetch::Idle,
                settings_generation: 0,
                skills: None,
                skills_generation: 0,
                outdated: false,
            },
            reshown: Reshown::default(),
        }
    }
}

impl PreviewState {
    /// A new connection: nothing read before it is shown, and an answer to an earlier ask is
    /// dropped. The shapes the person chose stay.
    pub(super) fn reset(&mut self) {
        for side in &mut self.sides {
            side.restart();
        }
        self.choices.categories = Fetch::Idle;
        self.choices.settings_generation += 1;
        self.choices.skills = None;
        self.choices.skills_generation += 1;
    }

    /// To be called on every drawing: the rules files and skills behind a preview are edited
    /// outside the core, which announces none of it, so they count as changed when the person
    /// turns to the preview again.
    pub(super) fn observe(&mut self, ctx: &egui::Context) {
        let reading = self
            .sides
            .iter()
            .any(|side| *side.read.phase() == Phase::Waiting);
        if self.reshown.observe(ctx, reading) == Shown::Again {
            self.inputs_changed();
        }
    }

    /// What the previews are composed from may have changed: they are read again when they are
    /// drawn, and what is on screen stays until then.
    pub(super) fn inputs_changed(&mut self) {
        for side in &mut self.sides {
            side.outdated = !side.due;
        }
        self.choices.outdated = true;
    }

    pub(super) fn event(&mut self, view: &OperationView) {
        for side in &mut self.sides {
            side.read.event(view);
            side.sections.event(view);
        }
    }

    /// The asks to send now while the Preview (one side) or Compare (two) is drawn: the
    /// choices once, a preview that is due, a section just opened, and the same ask again once
    /// its operation settled.
    pub(super) fn keep(&mut self, mode: Mode, scope: &Scope) -> Vec<Ask> {
        let mut asks = Vec::new();
        if self.scope != *scope {
            self.scope = scope.clone();
            for side in &mut self.sides {
                side.restart();
            }
        }
        self.keep_choices(&mut asks);
        let drawn = if mode == Mode::Compare { 2 } else { 1 };
        for (index, side) in self.sides.iter_mut().take(drawn).enumerate() {
            keep_side(index, side, &self.scope, self.use_thread, &mut asks);
        }
        asks
    }

    fn keep_choices(&mut self, asks: &mut Vec<Ask>) {
        let choices = &mut self.choices;
        let outdated = std::mem::take(&mut choices.outdated);
        let again = outdated && !matches!(choices.categories, Fetch::Waiting);
        if again || matches!(choices.categories, Fetch::Idle) {
            if choices.categories.data().is_none() {
                choices.categories = Fetch::Waiting;
            }
            choices.settings_generation += 1;
            asks.push(Ask {
                kind: AskKind::Settings {
                    generation: choices.settings_generation,
                },
                query: Query::Settings(SettingsQuery::GetBindingSettings { profile: None }),
            });
        }
        let Some(project) = self.scope.project.clone() else {
            choices.skills = None;
            return;
        };
        let fresh = choices
            .skills
            .as_ref()
            .is_none_or(|skills| skills.project != project);
        if fresh {
            choices.skills = Some(ProjectSkills {
                project: project.clone(),
                generation: 0,
                fetch: Fetch::Idle,
            });
        }
        if let Some(skills) = &mut choices.skills
            && (matches!(skills.fetch, Fetch::Idle)
                || outdated && !matches!(skills.fetch, Fetch::Waiting))
        {
            if skills.fetch.data().is_none() {
                skills.fetch = Fetch::Waiting;
            }
            choices.skills_generation += 1;
            skills.generation = choices.skills_generation;
            asks.push(Ask {
                kind: AskKind::Skills {
                    project: project.clone(),
                    generation: skills.generation,
                },
                query: Query::Workspace(WorkspaceQuery::ListSkills(ProjectTarget { project })),
            });
        }
    }

    /// An answer. One of an earlier ask, another project or an earlier connection is dropped.
    pub(super) fn answer(&mut self, kind: &AskKind, result: Result<QueryReply, FeatureError>) {
        match kind {
            AskKind::Preview { side, generation } => {
                let Some(side) = self.sides.get_mut(*side) else {
                    return;
                };
                match result {
                    Ok(QueryReply::Diagnostics(DiagnosticsReply::ContextPreview(outcome))) => {
                        let current = side
                            .read
                            .matches(*generation, &outcome.operation.operation_id);
                        let state = outcome.operation.state;
                        if let Some(preview) =
                            side.read
                                .accept(*generation, &outcome.operation, outcome.data)
                        {
                            if let Some(before) = &side.preview {
                                side.sections.follow(before, &preview);
                            }
                            side.preview = Some(preview);
                        } else if current && let OperationState::Failed { code } = state {
                            side.read.fail(*generation, preview_failure(code));
                        }
                    }
                    Ok(_) => {}
                    Err(error) => side.read.fail(*generation, error.message),
                }
            }
            AskKind::Section {
                side,
                epoch,
                index,
                generation,
            } => {
                let Some(side) = self.sides.get_mut(*side) else {
                    return;
                };
                if *epoch != side.sections.epoch {
                    return;
                }
                let Some(slot) = side.sections.slots.get_mut(index) else {
                    return;
                };
                match result {
                    Ok(QueryReply::Diagnostics(DiagnosticsReply::ContextSection(outcome))) => {
                        let current = slot
                            .read
                            .matches(*generation, &outcome.operation.operation_id);
                        let state = outcome.operation.state;
                        if let Some(body) =
                            slot.read
                                .accept(*generation, &outcome.operation, outcome.data)
                        {
                            let asked = slot.request.as_ref();
                            if asked.is_some_and(|asked| asked.snapshot_ref == body.snapshot_ref)
                                && body.index == *index
                            {
                                slot.body = Some(body);
                                slot.failure = None;
                                slot.followed = false;
                            } else {
                                slot.failure = Some(Failure::Text(
                                    "The core answered another section than the one asked for."
                                        .into(),
                                ));
                            }
                        } else if current && let OperationState::Failed { code } = state {
                            slot.failure = Some(section_failure(code));
                        }
                    }
                    Ok(_) => {}
                    Err(error) => slot.read.fail(*generation, error.message),
                }
            }
            AskKind::Settings { generation } => {
                if *generation != self.choices.settings_generation {
                    return;
                }
                self.choices.categories.settle(match result {
                    Ok(QueryReply::Settings(SettingsReply::BindingSettings(view))) => Fetch::Ready(
                        view.roles
                            .iter()
                            .map(|role| {
                                (
                                    role.role.clone(),
                                    role.categories
                                        .iter()
                                        .map(|category| category.category.clone())
                                        .collect(),
                                )
                            })
                            .collect(),
                    ),
                    Ok(_) => Fetch::Failed("The settings answered something else.".into()),
                    Err(error) => Fetch::Failed(error.message),
                });
            }
            AskKind::Skills {
                project,
                generation,
            } => {
                let Some(skills) = &mut self.choices.skills else {
                    return;
                };
                if skills.project != *project || skills.generation != *generation {
                    return;
                }
                skills.fetch.settle(match result {
                    Ok(QueryReply::Workspace(WorkspaceReply::Skills(listed))) => {
                        Fetch::Ready(listed)
                    }
                    Ok(_) => Fetch::Failed("The core answered something else.".into()),
                    Err(error) => Fetch::Failed(error.message),
                });
            }
        }
    }
}

fn keep_side(index: usize, side: &mut Side, scope: &Scope, use_thread: bool, asks: &mut Vec<Ask>) {
    side.outdated |= side.sections.take_changed();
    let idle = matches!(side.read.phase(), Phase::Ready | Phase::Failed(_));
    let first = std::mem::take(&mut side.due);
    if first {
        side.preview = None;
        side.sections.reset();
    }
    let ask = if first || (idle && side.outdated) {
        side.outdated = false;
        side.request = Some(GetContextPreview {
            operation_id: side.read.begin("diagnostics-context-preview"),
            spec: side.shape.spec(scope, use_thread),
        });
        true
    } else {
        side.read.take_ask_again()
    };
    if ask && let Some(request) = side.request.clone() {
        asks.push(Ask {
            kind: AskKind::Preview {
                side: index,
                generation: side.read.generation(),
            },
            query: Query::Diagnostics(DiagnosticsQuery::GetContextPreview(request)),
        });
    }
    keep_sections(index, side, asks);
}

fn keep_sections(index: usize, side: &mut Side, asks: &mut Vec<Ask>) {
    let (Some(request), Some(preview)) = (side.request.as_ref(), side.preview.as_ref()) else {
        return;
    };
    let spec = request.spec.clone();
    let snapshot_ref = preview.snapshot_ref.clone();
    let epoch = side.sections.epoch;
    for (section, slot) in &mut side.sections.slots {
        if slot.wanted {
            slot.wanted = false;
            slot.request = Some(GetContextSection {
                operation_id: slot.read.begin("diagnostics-context-section"),
                spec: spec.clone(),
                snapshot_ref: snapshot_ref.clone(),
                index: *section,
            });
        } else if !slot.read.take_ask_again() {
            continue;
        }
        if let Some(request) = slot.request.clone() {
            asks.push(Ask {
                kind: AskKind::Section {
                    side: index,
                    epoch,
                    index: *section,
                    generation: slot.read.generation(),
                },
                query: Query::Diagnostics(DiagnosticsQuery::GetContextSection(request)),
            });
        }
    }
}

fn preview_failure(code: ErrorCode) -> String {
    match code {
        ErrorCode::InvalidRequest | ErrorCode::NotFound => NOT_COMPOSED.to_owned(),
        ErrorCode::StorageUnavailable => "The thread could not be looked up.".to_owned(),
        other => format!("The read failed ({other:?})."),
    }
}

fn section_failure(code: ErrorCode) -> Failure {
    match code {
        ErrorCode::Conflict => Failure::Changed,
        ErrorCode::InvalidRequest | ErrorCode::NotFound => {
            Failure::Text("This section is no longer part of the preview.".into())
        }
        other => Failure::Text(format!("The read failed ({other:?}).")),
    }
}

// ---------------------------------------------------------------------------------------------
// The difference of two previews

/// How one item of two previews stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    Same,
    Differs,
    OnlyA,
    OnlyB,
}

impl Change {
    fn label(self) -> &'static str {
        match self {
            Self::Same => "Same",
            Self::Differs => "Differs",
            Self::OnlyA => "Only in A",
            Self::OnlyB => "Only in B",
        }
    }
}

/// One section or tool of the comparison, with the size each side has of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Row {
    pub name: String,
    pub change: Change,
    pub a: Option<u64>,
    pub b: Option<u64>,
}

/// A fact of the two previews that is not the same on both sides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Fact {
    pub label: &'static str,
    pub a: String,
    pub b: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Comparison {
    pub facts: Vec<Fact>,
    pub sections: Vec<Row>,
    pub tools: Vec<Row>,
    /// Sections and tools the previews did not list (a reply keeps to its bound), which the
    /// comparison therefore cannot see.
    pub omitted: u32,
}

impl Comparison {
    fn differing(rows: &[Row]) -> usize {
        rows.iter().filter(|row| row.change != Change::Same).count()
    }

    /// Whether the two previews give the model the same base context.
    pub(super) fn is_same(&self) -> bool {
        self.facts.is_empty()
            && Self::differing(&self.sections) == 0
            && Self::differing(&self.tools) == 0
    }
}

fn window_text(window: Option<ContextWindow>) -> String {
    window_with(window, compact_tokens)
}

fn window_with(window: Option<ContextWindow>, size: fn(u64) -> String) -> String {
    match window {
        Some(window) => format!(
            "{} tokens ({})",
            size(window.tokens),
            match window.source {
                ContextWindowSource::Override => "override",
                ContextWindowSource::Catalog => "catalog",
                _ => "default",
            }
        ),
        None => "not resolved".to_owned(),
    }
}

/// The sections are matched kind by kind in their order, and the tools by name; a part that is
/// on one side only, or whose text or definition has another digest, is a difference. The digest
/// names the text, so no text is read for this.
pub(super) fn compare(a: &ContextPreview, b: &ContextPreview) -> Comparison {
    let mut facts = Vec::new();
    let mut fact = |label, left: String, right: String| {
        if left != right {
            facts.push(Fact {
                label,
                a: left,
                b: right,
            });
        }
    };
    fact("Model", a.selected_model.clone(), b.selected_model.clone());
    fact(
        "Effort",
        a.reasoning_effort.clone().unwrap_or_else(|| NONE.into()),
        b.reasoning_effort.clone().unwrap_or_else(|| NONE.into()),
    );
    // Windows are compared by their exact size, so a small difference is not rounded away.
    let exact = |window| window_with(window, |tokens| tokens.to_string());
    fact("Window", exact(a.window), exact(b.window));
    fact(
        "Category",
        a.category.clone().unwrap_or_else(|| NONE.into()),
        b.category.clone().unwrap_or_else(|| NONE.into()),
    );

    let mut taken = vec![false; b.sections.len()];
    let mut sections = Vec::new();
    for left in &a.sections {
        let found = b
            .sections
            .iter()
            .enumerate()
            .find(|(position, right)| !taken[*position] && right.kind == left.kind);
        sections.push(match found {
            Some((position, right)) => {
                taken[position] = true;
                Row {
                    name: left.kind.clone(),
                    change: if left.digest == right.digest {
                        Change::Same
                    } else {
                        Change::Differs
                    },
                    a: Some(left.tokens),
                    b: Some(right.tokens),
                }
            }
            None => Row {
                name: left.kind.clone(),
                change: Change::OnlyA,
                a: Some(left.tokens),
                b: None,
            },
        });
    }
    for (position, right) in b.sections.iter().enumerate() {
        if !taken[position] {
            sections.push(Row {
                name: right.kind.clone(),
                change: Change::OnlyB,
                a: None,
                b: Some(right.tokens),
            });
        }
    }

    let left: BTreeMap<&str, (&str, u64)> = a
        .tools
        .iter()
        .map(|tool| (tool.name.as_str(), (tool.digest.as_str(), tool.tokens)))
        .collect();
    let right: BTreeMap<&str, (&str, u64)> = b
        .tools
        .iter()
        .map(|tool| (tool.name.as_str(), (tool.digest.as_str(), tool.tokens)))
        .collect();
    let names: BTreeSet<&str> = left.keys().chain(right.keys()).copied().collect();
    let tools = names
        .into_iter()
        .map(|name| {
            let (l, r) = (left.get(name), right.get(name));
            Row {
                name: name.to_owned(),
                change: match (l, r) {
                    (Some((x, _)), Some((y, _))) if x == y => Change::Same,
                    (Some(_), Some(_)) => Change::Differs,
                    (Some(_), None) => Change::OnlyA,
                    _ => Change::OnlyB,
                },
                a: l.map(|(_, tokens)| *tokens),
                b: r.map(|(_, tokens)| *tokens),
            }
        })
        .collect();
    Comparison {
        facts,
        sections,
        tools,
        omitted: a
            .sections_omitted
            .saturating_add(a.tools_omitted)
            .saturating_add(b.sections_omitted)
            .saturating_add(b.tools_omitted),
    }
}

// ---------------------------------------------------------------------------------------------
// Drawing

fn size_text(tokens: Option<u64>) -> String {
    tokens.map_or_else(|| NONE.to_owned(), compact_tokens)
}

/// A share of the window; one that rounds to nothing is "<1%", not "0%".
fn percent_text(part: u64, whole: u64) -> String {
    match part.saturating_mul(100) / whole.max(1) {
        0 if part > 0 => "<1%".to_owned(),
        percent => format!("{percent}%"),
    }
}

impl PreviewState {
    /// The Preview (one side) or Compare roles (two sides, and what differs between them).
    pub(super) fn render(&mut self, ui: &mut egui::Ui, mode: Mode, scope: &Scope) {
        if scope.thread.is_some()
            && scope.project.is_some()
            && ui
                .checkbox(&mut self.use_thread, "Use the selected thread's directories")
                .on_hover_text(
                    "Names the thread's scratch directory and read-only directories the way a run in it would see them.",
                )
                .changed()
        {
            for side in &mut self.sides {
                side.restart();
            }
        }
        let [a, b] = &mut self.sides;
        let choices = &self.choices;
        if mode == Mode::Preview {
            side_panel(ui, a, 0, choices, "Preview");
            return;
        }
        if ui.available_width() >= TWO_COLUMNS_FROM {
            ui.columns(2, |columns| {
                side_panel(&mut columns[0], a, 0, choices, "A");
                side_panel(&mut columns[1], b, 1, choices, "B");
            });
        } else {
            side_panel(ui, a, 0, choices, "A");
            ui.add_space(SP_3);
            side_panel(ui, b, 1, choices, "B");
        }
        ui.add_space(SP_3);
        comparison_panel(ui, a, b);
    }
}

fn side_panel(ui: &mut egui::Ui, side: &mut Side, id: usize, choices: &Choices, title: &str) {
    ui.push_id(("context-preview-side", id), |ui| {
        ui.label(section(title));
        soft_frame(palette().SURFACE_RAISED).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if editor(ui, side, id, choices) {
                side.restart();
            }
        });
        phase_label(ui, side.read.phase());
        if matches!(side.read.phase(), Phase::Failed(_)) && ui.button("Retry").clicked() {
            side.restart();
        }
        let Some(preview) = side.preview.clone() else {
            if *side.read.phase() == Phase::Waiting {
                spinner(ui);
            }
            return;
        };
        summary(ui, &preview);
        sections_list(ui, side, &preview);
        tools_list(ui, &preview);
        left_out(ui, &preview);
    });
}

/// The role, category, skills and the two toggles. True when one of them changed.
fn editor(ui: &mut egui::Ui, side: &mut Side, id: usize, choices: &Choices) -> bool {
    let mut changed = false;
    egui::Grid::new(("context-preview-shape", id))
        .num_columns(2)
        .spacing(vec2(SP_3, SP_1))
        .show(ui, |ui| {
            ui.label(muted("Role"));
            let current = role_info(side.shape.role).map_or(side.shape.role, |role| role.label);
            egui::ComboBox::from_id_salt(("context-preview-role", id))
                .selected_text(current)
                .show_ui(ui, |ui| {
                    for role in previewable() {
                        if ui
                            .selectable_label(side.shape.role == role.key, role.label)
                            .clicked()
                            && side.shape.role != role.key
                        {
                            side.shape.role = role.key;
                            side.shape.category = None;
                            changed = true;
                        }
                    }
                });
            ui.end_row();

            ui.label(muted("Category"));
            let categories = choices.categories_of(side.shape.role);
            ui.add_enabled_ui(!categories.is_empty(), |ui| {
                egui::ComboBox::from_id_salt(("context-preview-category", id))
                    .selected_text(side.shape.category.as_deref().unwrap_or("None"))
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(side.shape.category.is_none(), "None")
                            .clicked()
                            && side.shape.category.is_some()
                        {
                            side.shape.category = None;
                            changed = true;
                        }
                        for category in categories {
                            let chosen = side.shape.category.as_deref() == Some(category.as_str());
                            if ui.selectable_label(chosen, category).clicked() && !chosen {
                                side.shape.category = Some(category.clone());
                                changed = true;
                            }
                        }
                    });
            });
            ui.end_row();
        });
    match &choices.categories {
        Fetch::Failed(text) => {
            ui.label(muted(format!("The categories could not be read: {text}")));
        }
        Fetch::Idle | Fetch::Waiting => {
            ui.label(muted("Reading the categories\u{2026}"));
        }
        Fetch::Ready(_) => {}
    }
    changed |= skills_picker(ui, side, id, choices);
    changed |= ui
        .checkbox(&mut side.shape.conversation, "Root conversation")
        .on_hover_text(
            "Started the way the composer starts a conversation: a Worker gets the conversation category, which this list does not offer.",
        )
        .changed();
    changed |= ui
        .checkbox(&mut side.shape.child, "Started by a parent run")
        .on_hover_text("A run a parent started never sees handoff_to_lane.")
        .changed();
    changed
}

fn skills_picker(ui: &mut egui::Ui, side: &mut Side, id: usize, choices: &Choices) -> bool {
    let mut changed = false;
    let listed: &[SkillSummary] = match choices.skills.as_ref().map(|skills| &skills.fetch) {
        Some(Fetch::Ready(listed)) => listed,
        _ => &[],
    };
    let header = format!("Skills ({})", side.shape.skills.len());
    egui::CollapsingHeader::new(header)
        .id_salt(("context-preview-skills", id))
        .show(ui, |ui| {
            match choices.skills.as_ref().map(|skills| &skills.fetch) {
                None => {
                    ui.label(muted("Select a project to choose skills."));
                }
                Some(Fetch::Idle | Fetch::Waiting) => {
                    ui.label(muted("Reading the skills\u{2026}"));
                }
                Some(Fetch::Failed(text)) => {
                    ui.label(muted(format!("The skills could not be listed: {text}")));
                }
                Some(Fetch::Ready(_)) => {}
            }
            for skill in listed {
                let mut chosen = side.shape.skills.contains(&skill.name);
                if ui
                    .checkbox(&mut chosen, &skill.name)
                    .on_hover_text(&skill.description)
                    .changed()
                {
                    if chosen {
                        side.shape.skills.insert(skill.name.clone());
                    } else {
                        side.shape.skills.remove(&skill.name);
                    }
                    changed = true;
                }
            }
            // A skill chosen for another project is kept visible so that the refusal it earns
            // can be undone.
            let unlisted: Vec<String> = side
                .shape
                .skills
                .iter()
                .filter(|name| !listed.iter().any(|skill| skill.name == **name))
                .cloned()
                .collect();
            for name in unlisted {
                let mut chosen = true;
                if ui
                    .checkbox(&mut chosen, format!("{name} (not listed)"))
                    .changed()
                {
                    side.shape.skills.remove(&name);
                    changed = true;
                }
            }
        });
    changed
}

fn summary(ui: &mut egui::Ui, preview: &ContextPreview) {
    let system: u64 = preview
        .sections
        .iter()
        .filter(|section| section.in_system_message)
        .map(|section| section.tokens)
        .sum();
    let user: u64 = preview
        .sections
        .iter()
        .filter(|section| !section.in_system_message)
        .map(|section| section.tokens)
        .sum();
    let tools: u64 = preview.tools.iter().map(|tool| tool.tokens).sum();
    let total = system + user + tools;
    egui::Grid::new(("context-preview-summary", preview.snapshot_ref.clone()))
        .num_columns(2)
        .spacing(vec2(SP_3, SP_1))
        .show(ui, |ui| {
            ui.label(muted("Model"));
            ui.horizontal_wrapped(|ui| {
                ui.label(medium(&preview.selected_model));
                if let Some(effort) = &preview.reasoning_effort {
                    ui.label(muted(format!("effort {effort}")));
                }
            });
            ui.end_row();
            ui.label(muted("Window"));
            ui.horizontal_wrapped(|ui| match preview.window {
                Some(window) => {
                    ui.label(medium(format!("{} tokens", compact_tokens(window.tokens))));
                    ui.label(muted(format!(
                        "{} \u{b7} {} taken by the base context",
                        window_text(Some(window))
                            .split_once('(')
                            .map_or("", |(_, source)| source.trim_end_matches(')')),
                        percent_text(total, window.tokens)
                    )));
                }
                None => {
                    ui.label(medium(NONE));
                    ui.label(muted(
                        "Not resolved: the model catalog is not loaded yet, or the model is unresolved",
                    ));
                }
            });
            ui.end_row();
            ui.label(muted("Base context"));
            ui.horizontal_wrapped(|ui| {
                ui.label(medium(format!("{} tokens", compact_tokens(total))));
                ui.label(muted(format!(
                    "system {} \u{b7} first user message {} \u{b7} tools {} \u{b7} estimate: bytes / 4",
                    compact_tokens(system),
                    compact_tokens(user),
                    compact_tokens(tools),
                )));
            });
            ui.end_row();
        });
}

fn sections_list(ui: &mut egui::Ui, side: &mut Side, preview: &ContextPreview) {
    let omitted = if preview.sections_omitted > 0 {
        format!(" (+{} not listed)", preview.sections_omitted)
    } else {
        String::new()
    };
    ui.label(section(format!(
        "Sections ({}){omitted}",
        preview.sections.len()
    )));
    if preview.sections.is_empty() {
        ui.label(muted("This shape has no base context sections."));
    }
    let width = ui.available_width();
    for part in &preview.sections {
        let open = side.sections.slots.contains_key(&part.index);
        let place = if part.in_system_message {
            ""
        } else {
            " \u{b7} first user message"
        };
        let label = format!(
            "{} \u{b7} {} \u{b7} {}{place}",
            part.kind,
            compact_tokens(part.tokens),
            part.source
        );
        if message_row(ui, &label, open) {
            side.sections.toggle(part.index);
        }
        if open {
            section_text(ui, &mut side.sections, part.index, width);
        }
    }
}

/// The text under a row.
fn section_text(ui: &mut egui::Ui, sections: &mut Sections, index: u32, width: f32) {
    let mut retry = false;
    let Some(slot) = sections.slots.get(&index) else {
        return;
    };
    soft_frame(palette().SURFACE_RAISED).show(ui, |ui| {
        ui.set_width((width - 2.0 * SP_3).max(1.0));
        match (&slot.failure, &slot.body, slot.read.phase()) {
            (Some(failure), _, _) => {
                ui.horizontal_wrapped(|ui| match failure {
                    Failure::Following => {
                        spinner(ui);
                        ui.label(muted(FOLLOWING));
                    }
                    Failure::Changed => {
                        reason_label(ui, palette().ERROR_FG, CHANGED);
                        retry = ui.button("Retry").clicked();
                    }
                    Failure::Text(text) => {
                        reason_label(ui, palette().ERROR_FG, text);
                        retry = ui.button("Retry").clicked();
                    }
                });
            }
            (None, Some(body), phase) => {
                // The row above is the preview's of now; this text may be from the one before it.
                match phase {
                    Phase::Failed(text) => {
                        ui.horizontal_wrapped(|ui| {
                            reason_label(ui, palette().ERROR_FG, text);
                            retry = ui.button("Retry").clicked();
                        });
                        ui.label(muted(BEFORE));
                    }
                    _ if slot.wanted || *phase == Phase::Waiting => {
                        ui.horizontal_wrapped(|ui| {
                            spinner(ui);
                            ui.label(muted(BEFORE));
                        });
                    }
                    _ => {}
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(h4(format!("Section {index}")));
                    ui.label(muted(format!("{} bytes", body.text.total_bytes)));
                });
                if body.text.text.is_empty() {
                    ui.label(muted(NO_TEXT));
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt(("context-preview-section", index))
                        .max_height(BODY_HEIGHT)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(&body.text.text).monospace()).wrap(),
                            );
                        });
                }
                if body.text.truncated {
                    ui.label(muted(cut_note(body.text.text.len(), body.text.total_bytes)));
                }
            }
            (None, None, Phase::Failed(text)) => {
                ui.horizontal_wrapped(|ui| {
                    reason_label(ui, palette().ERROR_FG, text);
                    retry = ui.button("Retry").clicked();
                });
            }
            (None, None, _) => {
                ui.horizontal(|ui| {
                    spinner(ui);
                    ui.label(muted("Reading the section\u{2026}"));
                });
            }
        }
    });
    if retry && let Some(slot) = sections.slots.get_mut(&index) {
        slot.wanted = true;
        slot.failure = None;
        slot.body = None;
        slot.followed = false;
    }
}

fn tools_list(ui: &mut egui::Ui, preview: &ContextPreview) {
    let count = preview.tools.len() + preview.tools_omitted as usize;
    egui::CollapsingHeader::new(format!("Tools ({count})"))
        .id_salt(("context-preview-tools", preview.snapshot_ref.clone()))
        .show(ui, |ui| {
            if count == 0 {
                ui.label(muted("This shape has no tools."));
            }
            for tool in &preview.tools {
                ui.label(format!(
                    "{} \u{b7} {}",
                    tool.name,
                    compact_tokens(tool.tokens)
                ));
            }
            if preview.tools_omitted > 0 {
                ui.label(muted(format!("{} more not listed", preview.tools_omitted)));
            }
        });
}

fn notes(ui: &mut egui::Ui, notes: &[PreviewNote]) {
    for note in notes {
        ui.horizontal_wrapped(|ui| {
            ui.label(&note.item);
            ui.label(muted(&note.reason));
        });
    }
}

/// What the shape could have and does not, with the reason.
fn left_out(ui: &mut egui::Ui, preview: &ContextPreview) {
    let count = preview.excluded_tools.len() + preview.exclusions.len();
    egui::CollapsingHeader::new(format!("Left out ({count})"))
        .id_salt(("context-preview-left-out", preview.snapshot_ref.clone()))
        .show(ui, |ui| {
            if count == 0 {
                ui.label(muted("Nothing is left out."));
            }
            if !preview.excluded_tools.is_empty() {
                ui.label(muted("Tools"));
                notes(ui, &preview.excluded_tools);
            }
            if !preview.exclusions.is_empty() {
                ui.label(muted("Other"));
                notes(ui, &preview.exclusions);
            }
        });
}

fn side_state(side: &Side) -> Option<&ContextPreview> {
    side.preview.as_ref()
}

fn comparison_panel(ui: &mut egui::Ui, a: &Side, b: &Side) {
    ui.label(section("Difference"));
    let (Some(left), Some(right)) = (side_state(a), side_state(b)) else {
        let why = |name: &str, side: &Side| match side.read.phase() {
            Phase::Failed(_) => Some(format!("{name} could not be read")),
            Phase::Waiting | Phase::Idle if side.preview.is_none() => {
                Some(format!("{name} is still being read"))
            }
            _ => None,
        };
        let reasons: Vec<String> = [why("A", a), why("B", b)].into_iter().flatten().collect();
        ui.label(muted(format!(
            "The difference needs both previews: {}.",
            reasons.join(" and ")
        )));
        return;
    };
    let comparison = compare(left, right);
    soft_frame(palette().SURFACE_RAISED).show(ui, |ui| {
        ui.set_width(ui.available_width());
        if comparison.is_same() {
            ui.label(medium(if comparison.omitted == 0 {
                "No difference"
            } else {
                "No difference among the listed parts"
            }));
            ui.label(muted(if comparison.omitted == 0 {
                "Both give the model the same model, window, sections and tools.".to_owned()
            } else {
                format!(
                    "{} sections or tools are beyond what a reply lists and were not compared.",
                    comparison.omitted
                )
            }));
            return;
        }
        if !comparison.facts.is_empty() {
            egui::Grid::new("context-compare-facts")
                .num_columns(3)
                .spacing(vec2(SP_3, SP_1))
                .show(ui, |ui| {
                    ui.label(muted(""));
                    ui.label(muted("A"));
                    ui.label(muted("B"));
                    ui.end_row();
                    for fact in &comparison.facts {
                        ui.label(muted(fact.label));
                        ui.label(&fact.a);
                        ui.label(&fact.b);
                        ui.end_row();
                    }
                });
        }
        rows_table(
            ui,
            "Sections",
            "context-compare-sections",
            &comparison.sections,
        );
        rows_table(ui, "Tools", "context-compare-tools", &comparison.tools);
    });
}

fn rows_table(ui: &mut egui::Ui, title: &str, id: &str, rows: &[Row]) {
    let differing: Vec<&Row> = rows
        .iter()
        .filter(|row| row.change != Change::Same)
        .collect();
    let same = rows.len() - differing.len();
    ui.label(section(format!("{title}: {} differ", differing.len())));
    if !differing.is_empty() {
        egui::Grid::new(id)
            .num_columns(4)
            .spacing(vec2(SP_3, SP_1))
            .show(ui, |ui| {
                ui.label(muted("Name"));
                ui.label(muted("A"));
                ui.label(muted("B"));
                ui.label(muted("Result"));
                ui.end_row();
                for row in differing {
                    ui.label(&row.name);
                    ui.label(size_text(row.a));
                    ui.label(size_text(row.b));
                    ui.label(medium(row.change.label()));
                    ui.end_row();
                }
            });
    }
    if same > 0 {
        ui.label(muted(format!("{same} identical, not listed.")));
    }
}

#[cfg(test)]
mod tests;
