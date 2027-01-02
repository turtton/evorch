//! The window frame of the core client, laid out as the embedded workbench: a dock with
//! the projects on the left, the conversation in the middle and the areas of the core in
//! tabs around it, over a footer with the menus.
use std::borrow::Cow;
use std::collections::BTreeSet;

use egui::{RichText, Ui};
use egui_dock::{DockState, NodeIndex, TabIndex, TabViewer};
use workbench_protocol::ids::{BodyId, ProjectId, ThreadId};

use super::attention::TabAttention;
use super::branches::{self, BranchView};
use super::connection::Action;
use super::conversation::{self, ConversationIo, ConversationPane};
use super::features::settings::SettingsIntent;
use super::features::{DockPass, FeatureId, Navigation, Selection};
use super::local::{self, LocalPanes, files::FileTabId};
use super::notifications::{self, NotificationLog};
use super::run_tabs::{RunPane, RunTabId, RunTabs};
use super::side_panes::{RailTab, Side, Stashed, ToggleState};
use super::subagent_panes::{SubagentPanes, scope::AgentsAction};
use crate::panes::conversation_plan::plan_panel;
use crate::panes::goal_widgets::GoalAction;
use crate::panes::markdown_render;
use crate::panes::run_card_widgets::working_note_panel;
use crate::panes::sidebar_widgets::{INDENT, ProjectRowView, project_row};
use crate::panes::tab_attention::{self, PaneAttention};
use crate::theme::icons;
use crate::theme::text::{muted, section};
use crate::theme::tokens::*;
use crate::theme::widgets::{
    accessible, compact_row, empty_state, ghost, ghost_icon_button, icon_text, row_title,
    status_dot,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CoreTab {
    Projects,
    Conversation,
    Notifications,
    /// What waits for the person: the lead's and the lanes' questions, the tool approvals and
    /// the lanes that need a person, of the selected thread, with the rest folded. In the
    /// right-hand column of both shells; never closed or moved to a window.
    Decisions,
    /// The selected thread's plan, opened from the composer band.
    Plan,
    /// What the selected thread's run holds of context, opened from the conversation's header
    /// or from a request of the Usage tab. One tab, which follows the selected thread; it is
    /// not saved with the layout.
    Context,
    Feature(FeatureId),
    /// One run's transcript, opened from an Execution row.
    Run(RunTabId),
    /// The changes in the selected thread's working tree.
    Diff,
    /// The selected project's shell.
    Terminal,
    /// The shell jobs of the selected thread, read by the execution feature.
    ShellJobs,
    /// The working note of the selected thread's current root, read by the execution
    /// feature.
    WorkingNote,
    /// A read-only preview of a local file, opened from a link.
    File(FileTabId),
    /// The selected project's Discord connection, opened from the badge on its row.
    Discord,
}

/// What a frame asks the screen to do once the dock is drawn and the shared state is free.
pub enum Effect {
    /// Open the form that reports a problem with evorch.
    ReportProblem,
    Reminder(super::reminders::Intent),
    CoreLifecycle,
    Send(Box<Action>),
    /// Automatic reads from the Web transcript; deduplicate only on queue admission.
    ReadWebBodies(Vec<BodyId>),
    ModelChoice(ThreadId, workbench_protocol::commands::ModelChoice),
    /// The person chose, or reset (`None`), a thread's own sandbox review in its shield
    /// dialog. `seen` is the setting the dialog showed, which the newest detail must still hold.
    SandboxReview {
        thread: ThreadId,
        value: Option<workbench_protocol::namespaces::settings::SandboxEscalationFeature>,
        seen: Option<workbench_protocol::namespaces::workspace::ThreadSandboxReview>,
    },
    /// The model picker is open over these profiles: their model lists (labels, speeds and
    /// Daybreak) are read through the settings feature, as its ACCOUNT card reads them.
    ModelLists(Vec<String>),
    /// A mention started, or a send waits for the skill list: ask the core for the
    /// project's skills again.
    RefreshSkills(ProjectId),
    Reveal(FeatureId),
    /// Dismiss pressed on the one-column Web's notice of a refused Stop.
    DismissStopNotice,
    Open(CoreTab),
    /// Bring Decisions forward at one group or one lane, unfolding what holds it.
    OpenDecision(super::decisions::Target),
    /// The Context tab is to show a thread's latest run, or one run, and come to the front.
    OpenContext(super::features::diagnostics::ContextTarget),
    /// Open pane pressed on an Execution row.
    OpenRun(RunPane),
    /// Open pressed on an image artifact of a conversation's card, for the artifacts feature
    /// ("Open in Artifacts", and "Open" where the card has no View).
    OpenArtifact(super::transcript::artifacts::OpenArtifact),
    /// "Open in View" chosen for a page or an image of a conversation's card: a page opens as
    /// a preview and an image as a tab of the View pane (desktop only).
    OpenInView(super::transcript::artifacts::OpenArtifact),
    /// "Open in default app" chosen for a page or an image of a conversation's card: the
    /// verified page or image is handed to the system's program for it (desktop only; no effect
    /// in the browser build).
    OpenInDefaultApp(super::transcript::artifacts::OpenArtifact),
    /// A signal of the live page of the conversation: a still picture pressed, or what the
    /// live card declared in this frame (taken by the shell right after the conversation is
    /// drawn).
    Inline(super::inline_live::InlineSignal),
    /// A goal control pressed in the composer band, for the execution feature.
    Goal(GoalAction),
    /// A side question was sent from the composer as `operation`, for the execution feature
    /// to read the answer of.
    AskBtw {
        thread: ThreadId,
        operation: workbench_protocol::ids::OperationId,
        question: String,
    },
    /// Close pressed on a thread's side question card.
    CloseBtw(ThreadId),
    /// Resend, Restore to composer or Dismiss pressed on the bubble of a message the Web sent.
    Outbox(super::web_shell::outbox::Intent),
    /// A control pressed on the lane card of a lane's conversation, for the lanes feature.
    Lane(super::features::lanes::LaneCardAction),
    /// A control pressed on the pull request bar of a conversation, for the pull requests
    /// feature.
    PullRequest(super::features::pull_requests::PullRequestBarAction),
    /// "Link PR" or "Ignore" pressed on a suggestion shown on a tool card, for the pull
    /// requests feature.
    PullRequestChip(super::features::pull_requests::PullRequestChipAction),
    /// A card shows the output of a shell job nobody asked the core for in this projection.
    ShellOutput(super::transcript_shell_output::TailKey),
    /// A page card is in view in this frame: its picture is wanted. The newest wanted pages are
    /// taken one at a time (see `features/browser/snapshot.rs`).
    SnapshotCandidate(workbench_protocol::namespaces::artifacts::ArtifactRef),
    /// An image card is in view in this frame: its picture is wanted. The Artifacts feature
    /// takes the newest wanted pictures one at a time (see `features/artifacts/preview.rs`).
    ImageCandidate(workbench_protocol::namespaces::artifacts::ArtifactRef),
    /// Edit or Restore pressed on a queued follow-up, or the failure of one dismissed, for the
    /// execution feature.
    Queue(super::features::execution::queued_input::Intent),
    /// "Branch from here" pressed under a completed turn: reserve a branch of it.
    Branch(super::branches::BranchRequest),
    /// A selection made inside the conversation (a version of a turn chosen): applied as a
    /// click on the selector is.
    Navigate(Navigation),
    ResetLayout,
    /// The footer button of an edge: fold its column to a rail, or give it back.
    ToggleSide(super::side_panes::Side),
    ThemeSettings,
    /// ⚙ → Model Settings, Features or Config file, and what a button elsewhere opens.
    Settings(SettingsIntent),
    Status(String),
    AttachRequested {
        request: String,
        project: ProjectId,
        thread: ThreadId,
    },
    RetryAttachments {
        project: ProjectId,
        thread: ThreadId,
    },
    /// Remove pressed on one pending file of a thread.
    RemoveAttachment {
        thread: ThreadId,
        id: String,
    },
}

impl Effect {
    pub fn send(action: Action) -> Self {
        Self::Send(Box::new(action))
    }
}

const LEFT: [FeatureId; 2] = [FeatureId::Memory, FeatureId::Improvement];
/// The most of a lead's title the Lanes tab names.
const LANES_TITLE_CHARS: usize = 32;
const RIGHT_BOTTOM: [FeatureId; 3] = [
    FeatureId::Artifacts,
    FeatureId::PullRequests,
    FeatureId::Browser,
];

const SIDEBAR_FRACTION: f32 = crate::dock::MIN_SIDEBAR_FRACTION;
/// The conversation's share of the width right of the projects. The rest, about a quarter
/// of the window, holds the right-hand columns: wide enough at the default 1280 pt window
/// for the Subagents, Shell jobs and Working note tabs without the tab bar scrolling.
const CONVERSATION_FRACTION: f32 = 0.67;
/// The conversation's share of the centre column above the Terminal, as in the
/// embedded workbench.
const TERMINAL_FRACTION: f32 = 0.7;

/// The tabs of each leaf of the default layout: the projects, the notifications and the
/// local panes below them, the conversation with the lanes board, the two areas on the right (the subagents
/// with their shell jobs and working note, and below them the artifacts, pull requests and
/// the browser) and the Terminal.
/// A closed tab of a leaf reopens beside the tabs it had there.
pub fn default_leaves() -> [Vec<CoreTab>; 6] {
    let with = |head: &[CoreTab], features: &[FeatureId]| {
        let mut tabs = head.to_vec();
        tabs.extend(features.iter().copied().map(CoreTab::Feature));
        tabs
    };
    [
        vec![CoreTab::Projects],
        with(
            &[
                CoreTab::Notifications,
                #[cfg(not(target_arch = "wasm32"))]
                CoreTab::Diff,
            ],
            &LEFT,
        ),
        vec![CoreTab::Conversation, CoreTab::Feature(FeatureId::Lanes)],
        vec![
            CoreTab::Decisions,
            CoreTab::Feature(FeatureId::Execution),
            CoreTab::ShellJobs,
            CoreTab::WorkingNote,
        ],
        with(&[], &RIGHT_BOTTOM),
        vec![CoreTab::Terminal],
    ]
}

pub fn default_dock() -> DockState<CoreTab> {
    let [
        projects,
        bottom_left,
        centre,
        right_top,
        right_bottom,
        terminal,
    ] = default_leaves();
    let mut dock = DockState::new(centre);
    let surface = dock.main_surface_mut();
    let [middle, left] = surface.split_left(NodeIndex::root(), SIDEBAR_FRACTION, projects);
    surface.split_below(left, 0.65, bottom_left);
    let [conversation, right] = surface.split_right(middle, CONVERSATION_FRACTION, right_top);
    surface.split_below(right, 0.5, right_bottom);
    let [_, terminal] = surface.split_below(conversation, TERMINAL_FRACTION, terminal);
    // Folded to its tab bar until opened, as in the embedded workbench: no shell starts
    // before the person asks for one, and the conversation keeps its height.
    if let Ok(leaf) = surface.leaf_mut(terminal) {
        leaf.collapsed = true;
    }
    dock
}

/// The tabs of each leaf of the Web's default dock, as the desktop's with the panes the Web
/// does not offer left out: the projects, the area tabs under them, the conversation, and the
/// two areas on the right.
/// The Terminal's leaf goes with the Terminal, so the conversation keeps the whole height.
pub fn web_leaves() -> [Vec<CoreTab>; 5] {
    let mut leaves = default_leaves()
        .into_iter()
        .map(|tabs| {
            tabs.into_iter()
                .filter(super::web_shell::allow::tab_allowed)
                .collect::<Vec<_>>()
        })
        .filter(|tabs| !tabs.is_empty());
    let mut next = || leaves.next().unwrap_or_default();
    [next(), next(), next(), next(), next()]
}

/// The dock the Web starts with, laid out as [`default_dock`] is.
pub fn web_default_dock() -> DockState<CoreTab> {
    let [projects, bottom_left, centre, right_top, right_bottom] = web_leaves();
    let mut dock = DockState::new(centre);
    let surface = dock.main_surface_mut();
    let [middle, left] = surface.split_left(NodeIndex::root(), SIDEBAR_FRACTION, projects);
    surface.split_below(left, 0.65, bottom_left);
    let [_, right] = surface.split_right(middle, CONVERSATION_FRACTION, right_top);
    surface.split_below(right, 0.5, right_bottom);
    dock
}

/// Bring `tab` forward. A tab not in the dock goes back to its leaf of the default
/// layout, beside the nearest of that leaf's tabs still in the dock; a tab without one
/// opens at the end of the conversation's leaf.
pub fn focus(dock: &mut DockState<CoreTab>, tab: CoreTab) {
    if dock.find_tab(&tab).is_none() && !place_home(dock, tab) {
        match dock.find_tab(&CoreTab::Conversation) {
            _ if tab == CoreTab::Decisions => place_beside_conversation(dock, tab),
            Some(conversation) => {
                dock.set_focused_node_and_surface(conversation.node_path());
                dock.push_to_focused_leaf(tab);
            }
            None => dock.push_to_first_leaf(tab),
        }
    }
    if let Some(path) = dock.find_tab(&tab) {
        let _ = dock.set_active_tab(path);
        // egui_dock 0.23 also caches collapse on the Tree. Only its toggle
        // updates that private bit. Keep the whole leaf (including sibling
        // tabs), but give it an expanded tree when revealing a floating View.
        if !path.surface.is_main()
            && path.node == NodeIndex::root()
            && let Ok(leaf) = dock.leaf_mut(path.node_path())
            && leaf.collapsed
            && leaf.tabs.contains(&CoreTab::Feature(FeatureId::Browser))
        {
            let mut tree = egui_dock::Tree::new(Vec::new());
            std::mem::swap(&mut tree[NodeIndex::root()], &mut dock[path.node_path()]);
            dock[path.surface] = tree;
        }
        dock.set_focused_node_and_surface(path.node_path());
        if let Ok(leaf) = dock.leaf_mut(path.node_path()) {
            leaf.collapsed = false;
        }
    }
}

/// Only a floating tab group containing View may shrink: a split window
/// shares its width with other panes. Sizes include the window frame.
pub struct FoldedView {
    surface: egui_dock::SurfaceIndex,
    open: egui::Vec2,
    compact: egui::Vec2,
}

fn floating_view(
    dock: &DockState<CoreTab>,
) -> Option<(egui_dock::SurfaceIndex, &egui_dock::LeafNode<CoreTab>)> {
    dock.iter_surfaces_indexed().find_map(|(surface, content)| {
        let egui_dock::Surface::Window(tree, _) = content else {
            return None;
        };
        let leaf = tree.root_node()?.get_leaf()?;
        leaf.tabs
            .contains(&CoreTab::Feature(FeatureId::Browser))
            .then_some((surface, leaf))
    })
}

impl FoldedView {
    /// Apply the measured width while collapsed, and restore both dimensions
    /// once on expansion (whether by toggle or focus), then allow resizing.
    pub fn prepare(dock: &mut DockState<CoreTab>, folded: &mut Option<Self>) -> Option<CoreTab> {
        let previous = folded.take();
        let (surface, leaf) = floating_view(dock)?;
        let last = leaf.tabs.last().copied();
        if let Some(previous) = previous.filter(|state| state.surface == surface) {
            let collapsed = leaf.collapsed;
            dock.get_window_state_mut(surface)?.set_size(if collapsed {
                previous.compact
            } else {
                previous.open
            });
            *folded = collapsed.then_some(previous);
        }
        last
    }

    pub fn measure(
        previous: Option<Self>,
        dock: &DockState<CoreTab>,
        ui: &Ui,
        right: f32,
        bar: &egui_dock::TabBarStyle,
    ) -> Option<Self> {
        let (surface, leaf) = floating_view(dock)?;
        let previous = previous.filter(|state| state.surface == surface);
        if !leaf.collapsed {
            // The toggle can expand during drawing. Keep the open size for prepare.
            return previous;
        }
        let frame = egui::Frame::window(ui.style()).total_margin().sum();
        let open = previous
            .as_ref()
            .map_or(leaf.rect.size() + frame, |state| state.open);
        // The last button's unclipped edge includes the toggle and all gaps.
        // egui_dock clips tabs short of the shared end margin even in windows.
        let width = right - leaf.rect.left() + leaf.scroll + bar.inner_margin.rightf();
        let compact = egui::vec2(width.ceil(), bar.height) + frame;
        if previous.is_none_or(|state| state.compact != compact) {
            ui.ctx().request_repaint();
        }
        Some(Self {
            surface,
            open,
            compact,
        })
    }
}

/// Decisions cannot be closed, so a layout without it (an older one, or a hand-edited one) gets
/// it back: beside the tabs of its default leaf, else in the folded column that holds one of
/// them (which stays folded), else in a column of its own right of the conversation.
pub fn place_decisions(dock: &mut DockState<CoreTab>, side: &mut super::side_panes::SidePanes) {
    let tab = CoreTab::Decisions;
    if dock.find_tab(&tab).is_some() || side.docks().any(|column| column.find_tab(&tab).is_some()) {
        return;
    }
    if place_home(dock, tab)
        || side
            .docks_mut()
            .into_iter()
            .any(|column| place_home(column, tab))
    {
        return;
    }
    place_beside_conversation(dock, tab);
}

/// A column of its own right of the conversation; without one, the first leaf.
fn place_beside_conversation(dock: &mut DockState<CoreTab>, tab: CoreTab) {
    match dock.find_tab(&CoreTab::Conversation) {
        Some(conversation) => {
            dock.split(
                conversation.node_path(),
                egui_dock::Split::Right,
                CONVERSATION_FRACTION,
                egui_dock::Node::leaf(tab),
            );
        }
        None => dock.push_to_first_leaf(tab),
    }
}

/// Put `tab`, not in the dock, back in its default leaf: after the nearest tab before it
/// there that is in the dock, else before the nearest one after it. Returns false when
/// the tab has no default leaf or none of the leaf's other tabs is in the dock.
fn place_home(dock: &mut DockState<CoreTab>, tab: CoreTab) -> bool {
    let Some(group) = default_leaves()
        .into_iter()
        .chain(web_leaves())
        .find(|tabs| tabs.contains(&tab))
    else {
        return false;
    };
    let at = group.iter().position(|other| *other == tab).unwrap_or(0);
    let before = group[..at].iter().rev().map(|anchor| (anchor, true));
    let after = group[at + 1..].iter().map(|anchor| (anchor, false));
    for (anchor, after) in before.chain(after) {
        if insert_near(dock, tab, *anchor, after) {
            return true;
        }
    }
    false
}

/// Insert `tab` right after (or before) `anchor` in the anchor's leaf, leaving the tab in
/// front of the leaf as it was. Returns false, inserting nothing, when `anchor` is not in
/// the dock.
fn insert_near(dock: &mut DockState<CoreTab>, tab: CoreTab, anchor: CoreTab, after: bool) -> bool {
    let Some(path) = dock.find_tab(&anchor) else {
        return false;
    };
    insert_in_leaf(
        dock,
        path.node_path(),
        Some(path.tab.0 + usize::from(after)),
        tab,
    );
    true
}

/// Insert `tab` at `index` of the leaf at `path` (its end when `None`), leaving the tab
/// in front as it was.
fn insert_in_leaf(
    dock: &mut DockState<CoreTab>,
    path: egui_dock::NodePath,
    index: Option<usize>,
    tab: CoreTab,
) {
    if let Ok(leaf) = dock.leaf_mut(path) {
        let index = index.map_or(leaf.tabs.len(), |index| index.min(leaf.tabs.len()));
        leaf.tabs.insert(index, tab);
        if leaf.active.0 >= index && leaf.tabs.len() > 1 {
            leaf.active = TabIndex(leaf.active.0 + 1);
        }
    }
}

/// Bring a local pane forward. A closed Diff opens beside the notifications, and a
/// closed Terminal below the conversation again, where the default layout has them.
pub fn open_local(dock: &mut DockState<CoreTab>, tab: CoreTab) {
    if tab == CoreTab::Terminal
        && dock.find_tab(&tab).is_none()
        && let Some(conversation) = dock.find_tab(&CoreTab::Conversation)
    {
        dock.split(
            conversation.node_path(),
            egui_dock::Split::Below,
            TERMINAL_FRACTION,
            egui_dock::Node::leaf(tab),
        );
    }
    focus_beside(dock, tab, CoreTab::Notifications);
}

/// Put a tab not in the dock right after `anchor` in the anchor's leaf (else at the
/// end of the conversation's leaf), leaving the tab in front of each leaf as it was.
pub fn place_beside(dock: &mut DockState<CoreTab>, tab: CoreTab, anchor: CoreTab) {
    if dock.find_tab(&tab).is_some() || insert_near(dock, tab, anchor, true) {
        return;
    }
    match dock.find_tab(&CoreTab::Conversation) {
        Some(path) => insert_in_leaf(dock, path.node_path(), None, tab),
        None => dock.push_to_first_leaf(tab),
    }
}

/// Bring `tab` forward. A tab not in the dock opens right after `anchor` in the
/// anchor's leaf (else beside the conversation), and the leaf's tab bar scrolls
/// back to its start so the new tab is in sight.
pub fn focus_beside(dock: &mut DockState<CoreTab>, tab: CoreTab, anchor: CoreTab) {
    place_beside(dock, tab, anchor);
    focus(dock, tab);
    if let Some(path) = dock.find_tab(&tab)
        && let Ok(leaf) = dock.leaf_mut(path.node_path())
    {
        leaf.scroll = 0.0;
    }
}

pub fn feature_icon(feature: FeatureId) -> &'static str {
    match feature {
        FeatureId::Workspace => icons::FOLDER_SIMPLE,
        FeatureId::Mcp => icons::PLUGS,
        FeatureId::Execution => icons::ROBOT,
        FeatureId::Lanes => icons::STACK,
        FeatureId::Settings => icons::FILE_TEXT,
        FeatureId::Diagnostics => icons::CHART_BAR,
        FeatureId::Memory => icons::BRAIN,
        FeatureId::Improvement => icons::LIGHTBULB,
        FeatureId::Evaluation => icons::FLASK,
        FeatureId::PullRequests => icons::GIT_PULL_REQUEST,
        FeatureId::Maintenance => icons::WRENCH,
        FeatureId::Artifacts => icons::PACKAGE,
        FeatureId::Browser => icons::BROWSER,
        FeatureId::Restart => icons::ARROWS_CLOCKWISE,
    }
}

/// The gap before a compact tab; the others keep the theme's `TAB_GAP`.
const COMPACT_TAB_GAP: f32 = SP_2;

/// The tabs of the two right-hand columns use icon-only titles behind the active tab so
/// they fit the default width of their column. They have no ×: they close from their menu
/// or with Shift+click.
fn is_compact(tab: CoreTab) -> bool {
    matches!(
        tab,
        CoreTab::Feature(
            FeatureId::Execution
                | FeatureId::Artifacts
                | FeatureId::PullRequests
                | FeatureId::Browser
        ) | CoreTab::Decisions
            | CoreTab::ShellJobs
            | CoreTab::WorkingNote
    )
}

pub struct Viewer<'v, 'p> {
    pub pass: &'v mut DockPass<'p>,
    pub titles: &'v [(FeatureId, &'static str)],
    pub conversation: &'v mut ConversationPane,
    pub io: ConversationIo<'v>,
    pub selection: &'v Selection,
    pub effects: &'v mut Vec<Effect>,
    pub notifications: &'v mut NotificationLog,
    pub run_tabs: &'v RunTabs,
    pub local: &'v mut LocalPanes,
    pub attention: &'v mut TabAttention,
    pub subagents: &'v mut SubagentPanes,
    /// The tab in front of each leaf of the dock, read before it is drawn.
    pub fronts: &'v [CoreTab],
    pub last_view_tab: Option<CoreTab>,
    pub view_tabs_right: Option<f32>,
    /// The tabs a tab menu's Close asked to close in this pass, which the window closes once
    /// the docks are drawn.
    pub closes: Vec<CoreTab>,
}

/// The current root run of the selected thread, as its detail names it.
pub fn selected_root(
    pass: &DockPass<'_>,
    selection: &Selection,
) -> Option<workbench_protocol::ids::RunId> {
    root_of(pass, selection.thread.as_ref()?)
}

pub fn root_of(pass: &DockPass<'_>, thread: &ThreadId) -> Option<workbench_protocol::ids::RunId> {
    pass.workspace()?
        .model()
        .details
        .get(thread.as_str())?
        .root_run
        .clone()
}

impl Viewer<'_, '_> {
    /// What the local links a tab opens resolve against (see `local::take_links`).
    fn link_base(&self, tab: CoreTab) -> Option<&std::path::Path> {
        match tab {
            CoreTab::File(id) => self.local.file_base(id),
            _ => self.io.link_base,
        }
    }

    fn title_of(&self, feature: FeatureId) -> &'static str {
        self.titles
            .iter()
            .find(|(id, _)| *id == feature)
            .map_or(feature.namespace(), |(_, title)| title)
    }

    /// The whole name of a tab, which its title shortens where the dock column is narrow.
    /// It is the tab's accessible name and its tooltip.
    pub(in crate::core_client) fn name(&self, tab: CoreTab) -> Cow<'_, str> {
        match tab {
            CoreTab::ShellJobs => Cow::Borrowed("Shell jobs"),
            CoreTab::WorkingNote => Cow::Borrowed("Working note"),
            CoreTab::Feature(FeatureId::Lanes) => Cow::Borrowed("Lanes board"),
            _ => self.label(tab).1,
        }
    }

    /// `Lanes`, with the selected thread whose board it is.
    fn lanes_title(&self) -> Cow<'_, str> {
        let title = self.title_of(FeatureId::Lanes);
        let lead = self
            .selection
            .thread
            .as_ref()
            .and_then(|thread| self.io.cache.threads.get(thread.as_str()));
        let Some(lead) = lead else {
            return Cow::Borrowed(title);
        };
        let mut name: String = lead.title.chars().take(LANES_TITLE_CHARS).collect();
        if name.len() < lead.title.len() {
            name.push('…');
        }
        Cow::Owned(format!("{title} · {name}"))
    }

    /// The icon and the title drawn on a tab. The four tabs of the right-hand top leaf
    /// are short so that all of them fit the default width of that column.
    pub(in crate::core_client) fn label(&self, tab: CoreTab) -> (&'static str, Cow<'_, str>) {
        let (icon, title) = match tab {
            CoreTab::Projects => (icons::FOLDER_SIMPLE, "Projects"),
            CoreTab::Conversation => (icons::CHAT_CIRCLE_TEXT, "Conversation"),
            CoreTab::Notifications => (icons::BELL, "Notifications"),
            CoreTab::Decisions => (icons::TRAY, "Decisions"),
            CoreTab::Plan => (icons::LIST_CHECKS, "Plan"),
            CoreTab::Context => (icons::STACK, "Context"),
            CoreTab::Diff => (icons::GIT_DIFF, "Diff"),
            CoreTab::Terminal => (icons::TERMINAL_WINDOW, "Terminal"),
            CoreTab::ShellJobs => (icons::TERMINAL, "Jobs"),
            CoreTab::WorkingNote => (icons::NOTEPAD, "Note"),
            CoreTab::Discord => (icons::CHAT_CIRCLE_DOTS, "Discord"),
            CoreTab::Feature(FeatureId::Execution) => {
                return (feature_icon(FeatureId::Execution), Cow::Borrowed("Agents"));
            }
            CoreTab::Feature(FeatureId::Lanes) => {
                return (feature_icon(FeatureId::Lanes), self.lanes_title());
            }
            CoreTab::Feature(feature) => (feature_icon(feature), self.title_of(feature)),
            CoreTab::Run(id) => {
                let title = self.run_tabs.get(id).map(|tab| tab.title.as_str());
                return (icons::SCROLL, Cow::Borrowed(title.unwrap_or("Transcript")));
            }
            CoreTab::File(id) => {
                let title = self.local.file_title(id).unwrap_or("File");
                return (icons::FILE_TEXT, Cow::Borrowed(title));
            }
        };
        (icon, Cow::Borrowed(title))
    }

    fn selected_root(&self) -> Option<workbench_protocol::ids::RunId> {
        selected_root(self.pass, self.selection)
    }

    fn attention(&self, tab: CoreTab) -> PaneAttention {
        match tab {
            CoreTab::Notifications if self.notifications.unread_count() > 0 => PaneAttention::Info,
            CoreTab::Decisions if super::decisions::counts(self.io.cache).total() > 0 => {
                PaneAttention::Info
            }
            _ => self.attention.of(tab),
        }
    }

    /// The tabs of a folded column as its rail lists them, a list for each leaf.
    pub(super) fn rail_tabs(&self, column: &Stashed) -> Vec<Vec<RailTab>> {
        column
            .dock
            .iter_leaves()
            .map(|(_, leaf)| {
                leaf.tabs
                    .iter()
                    .map(|tab| RailTab {
                        tab: *tab,
                        icon: self.label(*tab).0,
                        name: self.name(*tab).into_owned(),
                        attention: self.attention(*tab),
                    })
                    .collect()
            })
            .collect()
    }

    fn decisions(&mut self, ui: &mut Ui) {
        if let Some(navigation) = super::decisions::show(
            ui,
            self.conversation,
            self.io.cache,
            self.pass,
            self.selection,
            self.io.connected,
            self.effects,
        ) {
            self.pass.navigate(navigation);
            self.effects.push(Effect::Open(CoreTab::Conversation));
        }
    }

    fn notifications(&mut self, ui: &mut Ui) {
        let focused = ui.input(|input| input.viewport().focused == Some(true));
        let Some((project, thread, group)) = notifications::show(ui, self.notifications, focused)
        else {
            return;
        };
        if let Some(group) = group {
            self.conversation.questions.select(&group);
        }
        let project = project.or_else(|| {
            self.pass
                .view()
                .cache
                .threads
                .get(thread.as_str())
                .map(|summary| summary.project.clone())
        });
        if let Some(project) = project {
            self.pass
                .navigate(Navigation::SelectThread { project, thread });
            self.effects.push(Effect::Open(CoreTab::Conversation));
        }
    }

    /// The workspace feature draws the whole tab, its own scroll area included; the
    /// pass maintains it like a feature whose tab is hidden.
    fn projects(&mut self, ui: &mut Ui) {
        ui.add_enabled_ui(self.io.connected, |ui| {
            if !self.pass.render_selector(ui) {
                builtin_selector(ui, self.pass, self.selection);
            }
        });
    }

    fn unavailable(&self, ui: &mut Ui, title: &str) {
        let hint = if !self.io.connected {
            "Connect to the core to use this area."
        } else {
            "The connected core does not offer this area."
        };
        empty_state(ui, title, hint, None);
    }

    /// The Agents tab's list of runs, drawn once a pass. What it was asked to open with Open
    /// pane becomes the effect that opens that run's tab, and a lane's row opens the lane
    /// thread.
    pub(super) fn execution_list(&mut self, ui: &mut Ui) {
        if let Some(execution) = self.pass.execution_mut() {
            execution.set_agents(self.subagents.list_view());
        }
        if !self.pass.render_tab(FeatureId::Execution, ui) {
            self.unavailable(ui, self.title_of(FeatureId::Execution));
            return;
        }
        let Some(execution) = self.pass.execution_mut() else {
            return;
        };
        let pane = execution.take_open_pane();
        let actions = execution.take_agent_actions();
        self.effects.extend(pane.map(Effect::OpenRun));
        for action in actions {
            self.apply_agents_action(action);
            ui.ctx().request_repaint();
        }
    }

    /// What was pressed on the Agents tab: a lane's row or the mark of a lane's pane opens the
    /// lane thread.
    pub(super) fn apply_agents_action(&mut self, action: AgentsAction) {
        match action {
            AgentsAction::OpenLane { project, thread } => {
                self.pass
                    .navigate(Navigation::SelectThread { project, thread });
            }
            AgentsAction::RetryLanes => self.subagents.retry_failed(),
        }
    }

    /// The plan of the thread the execution feature follows. Selecting a task
    /// or paging the history is queued into the feature.
    fn plan(&mut self, ui: &mut Ui) {
        let Some(execution) = self.pass.execution() else {
            self.unavailable(ui, "Plan");
            return;
        };
        let action = plan_panel(ui, execution.plan_state());
        let Some(execution) = self.pass.execution_mut() else {
            return;
        };
        // Reads for a tab shown again leave in the next pass.
        let mut repaint = execution.plan_drawn();
        if let Some(action) = action {
            execution.enqueue_plan(action);
            repaint = true;
        }
        if repaint {
            ui.ctx().request_repaint();
        }
    }

    /// The Context tab: the Context view of the diagnostics feature, whatever tab of it is in front.
    fn context(&mut self, ui: &mut Ui) {
        if !self.pass.render_context_tab(ui) {
            self.unavailable(ui, "Context");
        }
    }

    /// The shell jobs of the selected thread. The execution feature reads them, whichever
    /// of its tabs is in front, so this only draws.
    fn shell_jobs(&mut self, ui: &mut Ui) {
        let view = self.pass.view();
        let Some(execution) = self.pass.execution_mut() else {
            self.unavailable(ui, "Shell jobs");
            return;
        };
        execution.draw_shell_jobs(ui, view.selection.thread.as_ref(), &view.cache.shell_jobs);
    }

    /// The Discord pane of a project, drawn by the workspace feature.
    fn discord(&mut self, ui: &mut Ui) {
        if !self.pass.render_discord_tab(ui) {
            self.unavailable(ui, "Discord");
        }
    }

    /// The working note of the selected thread's current root, as Markdown whose relative
    /// links resolve against the conversation's workspace.
    fn working_note(&mut self, ui: &mut Ui) {
        let Some(execution) = self.pass.execution() else {
            self.unavailable(ui, "Working note");
            return;
        };
        let note = execution.working_note(self.selection.thread.as_ref());
        working_note_panel(ui, note, self.io.link_base);
    }
}

impl TabViewer for Viewer<'_, '_> {
    type Tab = CoreTab;

    fn id(&mut self, tab: &mut CoreTab) -> egui::Id {
        egui::Id::unique(("core-tab", *tab))
    }

    fn title(&mut self, tab: &mut CoreTab) -> egui::WidgetText {
        let (icon, title) = self.label(*tab);
        if is_compact(*tab) {
            return if self.fronts.contains(tab) {
                icons::with_icon(icon, title).into()
            } else {
                icon.into()
            };
        }
        let title = icons::with_icon(icon, &*title);
        // egui_dock paints the title without a widget, so the prefix never reaches the
        // tab's accessible name, which `on_tab_button` sets from the plain label.
        tab_attention::tab_title(title, self.attention(*tab))
    }

    fn tab_style_override(
        &self,
        tab: &CoreTab,
        global_style: &egui_dock::TabStyle,
    ) -> Option<egui_dock::TabStyle> {
        let style = tab_attention::tab_style(global_style, self.attention(*tab));
        if !is_compact(*tab) {
            return style;
        }
        let mut style = style.unwrap_or_else(|| global_style.clone());
        style.spacing = COMPACT_TAB_GAP;
        if !self.fronts.contains(tab) {
            style.minimum_width = Some(INTERACT_MIN_WIDTH);
        }
        Some(style)
    }

    fn on_tab_button(&mut self, tab: &mut CoreTab, response: &egui::Response) {
        if self.last_view_tab == Some(*tab) {
            self.view_tabs_right = Some(response.rect.right());
        }
        super::side_panes::note_tab(&response.ctx, response.interact_rect);
        // egui_dock paints the title without a widget, so the tab needs its own name.
        let name = self.name(*tab);
        let label = format!("{name} tab");
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &label));
        let closable = is_movable(tab);
        let named = (is_compact(*tab) && !self.fronts.contains(tab)) || name != self.label(*tab).1;
        if named || closable {
            response.clone().on_hover_ui(|ui| {
                if named {
                    ui.label(&*name);
                }
                if closable {
                    ui.label(muted("Shift+Click to close"));
                }
            });
        }
        drop(name);
        if closable {
            let (rect, layer) = (response.interact_rect, response.layer_id);
            super::tab_close::ShiftClose::with(&response.ctx, |close| {
                close.note(*tab, rect, layer)
            });
        }
    }

    fn context_menu(&mut self, ui: &mut Ui, tab: &mut CoreTab, _path: egui_dock::NodePath) {
        // The dock offers Close on a tab that draws a ×, so this one is for the compact tabs.
        if is_movable(tab) && is_compact(*tab) && ui.button("Close").clicked() {
            self.closes.push(*tab);
            ui.close();
        }
    }

    fn ui(&mut self, ui: &mut Ui, tab: &mut CoreTab) {
        let start = ui.ctx().output(|output| output.commands.len());
        let link_base = self.link_base(*tab).map(std::path::Path::to_path_buf);
        markdown_render::set_link_base(ui.ctx(), link_base.as_deref());
        let displayed = self.attention.displayed(*tab);
        let visible = ui.is_visible() && ui.clip_rect().intersects(ui.max_rect());
        match *tab {
            CoreTab::Projects => self.projects(ui),
            CoreTab::Notifications => self.notifications(ui),
            CoreTab::Decisions => self.decisions(ui),
            CoreTab::Conversation => {
                // The live page's newest frame is taken in before anything borrows the pass to read.
                self.pass.inline_begin(ui.ctx());
                let workspace = self.pass.workspace();
                let thread = self.selection.thread.as_ref();
                self.conversation.sync_model_picker(
                    thread,
                    workspace.and_then(|w| {
                        self.selection
                            .project
                            .as_ref()
                            .and_then(|p| w.model_catalog(p.as_str()))
                    }),
                    self.pass
                        .settings()
                        .map(|settings| settings.applied_model_capabilities())
                        .unwrap_or_default(),
                    workspace.and_then(|w| thread.and_then(|t| w.model().details.get(t.as_str()))),
                    (
                        workspace.is_some_and(|w| {
                            thread.is_some_and(|t| w.model_choice_pending(t.as_str()))
                        }),
                        workspace
                            .zip(thread)
                            .map(|(w, t)| w.model_press(t.as_str()))
                            .unwrap_or_default(),
                    ),
                );
                let detail =
                    workspace.and_then(|w| thread.and_then(|t| w.model().details.get(t.as_str())));
                self.conversation.sync_review(
                    detail,
                    workspace.is_some_and(|w| thread.is_some_and(|t| w.review_pending(t.as_str()))),
                    workspace
                        .zip(self.selection.project.as_ref())
                        .and_then(|(w, p)| w.new_thread_default(p.as_str())),
                );
                {
                    let skills = workspace.zip(self.selection.project.as_ref());
                    self.conversation.sync_skills(
                        self.selection.project.as_ref(),
                        skills.and_then(|(w, p)| w.skills(p.as_str())),
                        skills.is_some_and(|(w, p)| w.skills_fetching(p.as_str())),
                    );
                }
                let root = self.selected_root();
                let band = self.pass.execution().and_then(|e| e.band());
                let lane = self.pass.lanes().and_then(|lanes| lanes.card());
                let pull_request = self.pass.pull_requests().and_then(|prs| prs.bar());
                let chips = self.pass.pull_requests().and_then(|prs| prs.chips());
                let btw = self
                    .selection
                    .thread
                    .as_ref()
                    .and_then(|thread| self.pass.execution().and_then(|e| e.btw_card(thread)));
                self.conversation.set_mention_scope(self.local.roots());
                let branch = self.selection.project.as_ref().map(|project| BranchView {
                    project,
                    branching: self.io.branching,
                    details: workspace.map_or(&branches::NO_DETAILS, |workspace| {
                        &workspace.model().details
                    }),
                });
                conversation::show(
                    ui,
                    self.conversation,
                    &mut self.io,
                    self.selection,
                    conversation::Bands {
                        band,
                        lane,
                        pull_request,
                        chips,
                        btw,
                        queue: self
                            .pass
                            .execution()
                            .map(|e| e.queue_view())
                            .unwrap_or_default(),
                        branch,
                        reminders: workspace
                            .filter(|_| !super::web_shell::is_web(ui.ctx()))
                            .map(|workspace| &workspace.reminders),
                        // A build with no local renderer offers no live page.
                        inline: cfg!(not(target_arch = "wasm32")).then(|| {
                            super::inline_live::InlineHost {
                                live: self.pass.browser_inline(),
                                can_run: self.pass.browser_can_run(),
                            }
                        }),
                    },
                    root.as_ref(),
                    self.effects,
                );
                let signals = super::inline_live::take_signals(self.effects);
                self.pass.inline_end(signals);
                if let Some(navigation) = self.conversation.take_navigation() {
                    self.pass.navigate(navigation);
                }
                for navigation in branches::take_navigations(self.effects) {
                    self.pass.navigate(navigation);
                }
            }
            CoreTab::Plan => self.plan(ui),
            CoreTab::Context => self.context(ui),
            CoreTab::ShellJobs => self.shell_jobs(ui),
            CoreTab::Discord => self.discord(ui),
            CoreTab::WorkingNote => self.working_note(ui),
            CoreTab::Diff => self.local.diff_tab(ui),
            CoreTab::Terminal => self.local.terminal_tab(ui),
            CoreTab::File(id) => self.local.file_tab(ui, id),
            CoreTab::Run(id) => {
                let phase = self.attention.run_phase(id);
                let chips = self.pass.pull_requests().and_then(|prs| prs.chips());
                conversation::run_tab(
                    ui,
                    self.conversation,
                    self.io.cache,
                    self.io.connected,
                    self.io.link_base,
                    conversation::RunTabView {
                        tab: self.run_tabs.get(id),
                        phase,
                        chips,
                    },
                    self.effects,
                );
            }
            CoreTab::Feature(FeatureId::Execution) => super::subagent_panes::show(self, ui),
            CoreTab::Feature(feature) => {
                if !self.pass.render_tab(feature, ui) {
                    self.unavailable(ui, self.title_of(feature));
                } else if feature == FeatureId::Diagnostics
                    && self
                        .pass
                        .diagnostics_mut()
                        .is_some_and(|usage| usage.take_open_conversation())
                {
                    self.effects.push(Effect::Open(CoreTab::Conversation));
                }
                if feature == FeatureId::Diagnostics
                    && self
                        .pass
                        .diagnostics_mut()
                        .is_some_and(|usage| usage.take_open_context())
                {
                    self.effects.push(Effect::Open(CoreTab::Context));
                }
                if feature == FeatureId::Evaluation
                    && let Some((pane, project)) = self
                        .pass
                        .evaluation_mut()
                        .and_then(|evaluation| evaluation.take_open_run())
                {
                    // A run tab shows on its own thread only, so the told thread is selected
                    // first, as a lane's row selects its thread.
                    if let Some(project) = project
                        && self.selection.thread.as_ref() != Some(&pane.thread)
                    {
                        self.pass.navigate(Navigation::SelectThread {
                            project,
                            thread: pane.thread.clone(),
                        });
                    }
                    self.effects.push(Effect::OpenRun(pane));
                }
            }
        }
        if visible
            && self
                .attention
                .acknowledge(displayed, ui.input(|input| input.viewport().focused))
        {
            ui.ctx().request_repaint();
        }
        markdown_render::clear_link_base(ui.ctx());
        let base = self.link_base(*tab);
        let links = local::take_links(ui.ctx(), start, base);
        if !links.is_empty() {
            ui.ctx().request_repaint();
        }
        for link in links {
            let file = self.local.open_file(ui.ctx(), link);
            self.effects.push(Effect::Open(CoreTab::File(file)));
        }
    }

    // Whether the × is drawn, which also decides the tab's menu entry and middle-click
    // close. The compact tabs carry none, to fit their column and not be pressed by mistake;
    // `context_menu` and Shift+click close them.
    fn is_closeable(&self, tab: &CoreTab) -> bool {
        is_movable(tab) && !is_compact(*tab)
    }

    // A tab that cannot be closed stays on the main surface, so a saved layout always
    // has a main surface to restore. Whether it is in front does not matter here.
    fn allowed_in_windows(&self, tab: &mut CoreTab) -> bool {
        is_movable(tab)
    }

    fn scroll_bars(&self, _tab: &CoreTab) -> [bool; 2] {
        [false, false]
    }
}

/// Whether a tab may be closed and moved to a window of its own.
fn is_movable(tab: &CoreTab) -> bool {
    matches!(
        tab,
        CoreTab::Feature(_)
            | CoreTab::Plan
            | CoreTab::Context
            | CoreTab::ShellJobs
            | CoreTab::WorkingNote
            | CoreTab::Discord
            | CoreTab::Run(_)
            | CoreTab::Diff
            | CoreTab::Terminal
            | CoreTab::File(_)
    )
}

/// Closes `tabs`, the ones a Shift+click or a tab menu's Close asked for.
pub fn close_tabs(dock: &mut DockState<CoreTab>, tabs: &[CoreTab]) {
    for tab in tabs {
        if let Some(path) = dock.find_tab(tab) {
            dock.remove_tab(path);
        }
    }
}

/// The projects and threads of the snapshot, drawn while the workspace feature is not
/// available (the tab is disabled then).
fn builtin_selector(ui: &mut Ui, pass: &mut DockPass<'_>, selection: &Selection) {
    let view = pass.view();
    let mut navigations = Vec::new();
    egui::ScrollArea::vertical()
        .id_salt("core-projects")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for project in view.cache.projects.values() {
                if pass.project_hidden(&project.id) {
                    continue;
                }
                let id = project.id.as_str();
                let folded = egui::Id::unique(("core-builtin-folded", id));
                let open = !ui.data(|data| data.get_temp::<bool>(folded).unwrap_or(false));
                let threads: Vec<_> = view
                    .cache
                    .threads
                    .values()
                    .filter(|t| t.project == project.id)
                    .collect();
                let clicks = ui
                    .push_id(id, |ui| {
                        project_row(
                            ui,
                            ProjectRowView {
                                name: &project.display_name,
                                hover_root: None,
                                selected: selection.project.as_ref() == Some(&project.id),
                                open,
                                count: threads.len(),
                                search: false,
                                settings: false,
                                discord: None,
                                draggable: false,
                            },
                        )
                    })
                    .inner;
                if clicks.toggle {
                    ui.data_mut(|data| data.insert_temp(folded, open));
                }
                if clicks.new_thread {
                    navigations.push(Navigation::NewConversation(project.id.clone()));
                }
                if !open {
                    continue;
                }
                for thread in threads {
                    let selected = selection.thread.as_ref() == Some(&thread.id);
                    let clicked = ui
                        .push_id(thread.id.as_str(), |ui| {
                            let mut clicked = false;
                            compact_row(ui, selected, |ui| {
                                ui.add_space(SP_2 + INDENT);
                                clicked = row_title(ui, thread.title.as_str()).clicked();
                            });
                            clicked
                        })
                        .inner;
                    if clicked {
                        navigations.push(Navigation::SelectThread {
                            project: project.id.clone(),
                            thread: thread.id.clone(),
                        });
                    }
                }
            }
        });
    for navigation in navigations {
        pass.navigate(navigation);
    }
}

pub struct FooterState<'a> {
    pub quotas: &'a [workbench_protocol::namespaces::diagnostics::ProviderQuota],
    pub stats: Option<&'a workbench_protocol::namespaces::diagnostics::SystemStats>,
    pub today_cost: Option<String>,
    pub status: &'a str,
    pub status_detail: Option<&'a str>,
    pub connected: bool,
    pub outcome_unknown: &'a BTreeSet<String>,
    pub unsupported: &'a [(&'static str, &'static str)],
    pub titles: &'a [(FeatureId, &'static str)],
    pub placeholders: &'a [FeatureId],
    pub(super) sides: super::side_panes::SideToggles,
    /// The mark at the right of "Report a problem…", with the reason it cannot be used.
    pub report_mark: super::features::improvement::ReportMark,
}

pub fn footer(ui: &mut Ui, state: FooterState<'_>, effects: &mut Vec<Effect>) {
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            side_toggle(ui, Side::Right, &state.sides.right, effects);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                crate::panes::system_footer::with_right_stats(
                    ui,
                    state.stats,
                    effects,
                    |ui, effects| connection_status(ui, &state, effects),
                    |ui, effects| footer_content(ui, &state, effects),
                );
            });
        });
    });
}

/// The button of an edge in the footer: it hides the column there, or shows it again. Without a
/// column to hide it says why.
fn side_toggle(ui: &mut Ui, side: Side, toggle: &ToggleState, effects: &mut Vec<Effect>) {
    let icon = match side {
        Side::Left => icons::SIDEBAR,
        Side::Right => icons::SQUARE_HALF,
    };
    let name = format!(
        "{} {} panels",
        if toggle.shown { "Hide" } else { "Show" },
        side.name()
    );
    let response = ui.add_enabled(
        toggle.unavailable.is_none(),
        ghost(icon_text(icon)).selected(toggle.shown),
    );
    accessible(&response, &format!("Toggle {} panels", side.name()));
    let response = match &toggle.unavailable {
        Some(reason) => response.on_disabled_hover_text(reason),
        None => response.on_hover_text(&name),
    };
    if response.clicked() {
        effects.push(Effect::ToggleSide(side));
    }
}

/// The widest the status text grows before it is cut with an ellipsis; its full text, and the
/// failure it names, are in its tooltip.
const STATUS_MAX_WIDTH: f32 = 360.0;

/// One entry of the ⚙ menu: an icon before its name, which is also its accessible name and its
/// tooltip, and an optional hint at the right.
fn menu_item(ui: &mut Ui, icon: &str, name: &str, hint: Option<&str>) -> bool {
    menu_item_tip(ui, icon, name, hint, None)
}

/// A menu entry whose tooltip says why it cannot be used, when it cannot.
fn menu_item_tip(
    ui: &mut Ui,
    icon: &str,
    name: &str,
    hint: Option<&str>,
    reason: Option<&str>,
) -> bool {
    let mut button = egui::Button::new(icons::with_icon(icon, name));
    if let Some(hint) = hint {
        button = button.right_text(muted(hint).size(FONT_SMALL));
    }
    let response = ui.add(button);
    accessible(&response, name);
    let clicked = response.clicked();
    response.on_hover_text(match (hint, reason) {
        (_, Some(reason)) => format!("{name} ({reason})"),
        (Some(hint), None) => format!("{name} ({hint})"),
        (None, None) => name.to_owned(),
    });
    if clicked {
        ui.close();
    }
    clicked
}

fn menu_heading(ui: &mut Ui, title: &str) {
    ui.label(section(title.to_uppercase()));
}

/// The ⚙ menu: Configure, Core and View, each entry with its icon. Model Settings is the one way
/// into Providers, Routing and Agent Roles.
fn settings_menu(ui: &mut Ui, state: &FooterState<'_>, effects: &mut Vec<Effect>) {
    let shown = |feature: FeatureId| !state.placeholders.contains(&feature);
    let open = |effects: &mut Vec<Effect>, feature: FeatureId| {
        effects.push(Effect::Open(CoreTab::Feature(feature)));
    };
    menu_heading(ui, "Configure");
    if shown(FeatureId::Settings)
        && menu_item(
            ui,
            icons::STACK_SIMPLE,
            "Model Settings",
            Some("Providers \u{b7} Routing \u{b7} Agent Roles"),
        )
    {
        effects.push(Effect::Settings(SettingsIntent::ModelSettings(
            crate::panes::settings::SettingsTab::Providers,
        )));
    }
    if shown(FeatureId::Settings)
        && menu_item(
            ui,
            icons::SLIDERS_HORIZONTAL,
            "Features",
            Some("PR view \u{b7} Web tools \u{b7} Browser \u{b7} Web access"),
        )
    {
        effects.push(Effect::Settings(SettingsIntent::Features));
    }
    if shown(FeatureId::Mcp) && menu_item(ui, feature_icon(FeatureId::Mcp), "MCP servers", None) {
        open(effects, FeatureId::Mcp);
    }
    if menu_item(ui, icons::PALETTE, "Appearance", None) {
        effects.push(Effect::ThemeSettings);
    }
    // The core's own settings and lifecycle are the desktop's; the Web has no Core section.
    if !super::web_shell::is_web(ui.ctx()) {
        ui.separator();
        menu_heading(ui, "Core");
        if shown(FeatureId::Settings)
            && menu_item(
                ui,
                feature_icon(FeatureId::Settings),
                "Config file",
                Some("config.toml"),
            )
        {
            effects.push(Effect::Settings(SettingsIntent::ConfigFile));
        }
        if menu_item(ui, feature_icon(FeatureId::Restart), "Update…", None) {
            effects.push(Effect::CoreLifecycle);
        }
        if shown(FeatureId::Maintenance)
            && menu_item(
                ui,
                feature_icon(FeatureId::Maintenance),
                "Maintenance",
                None,
            )
        {
            open(effects, FeatureId::Maintenance);
        }
    }
    ui.separator();
    menu_heading(ui, "View");
    if shown(FeatureId::Diagnostics)
        && menu_item(ui, feature_icon(FeatureId::Diagnostics), "Usage", None)
    {
        open(effects, FeatureId::Diagnostics);
    }
    if shown(FeatureId::Diagnostics)
        && menu_item(ui, icons::STACK, "Agent context", Some("Preview"))
    {
        effects.push(Effect::OpenContext(
            super::features::diagnostics::ContextTarget::Preview,
        ));
    }
    if shown(FeatureId::Evaluation)
        && menu_item(ui, feature_icon(FeatureId::Evaluation), "Evaluations", None)
    {
        open(effects, FeatureId::Evaluation);
    }
    if shown(FeatureId::Settings)
        && menu_item(ui, icons::STACK_SIMPLE, "Settings assistant…", Some("Help"))
    {
        effects.push(Effect::Settings(SettingsIntent::SetupAssistant));
    }
    if shown(FeatureId::Improvement)
        && menu_item_tip(
            ui,
            icons::STACK_SIMPLE,
            "Report a problem…",
            Some(state.report_mark.text()),
            state.report_mark.reason(),
        )
    {
        effects.push(Effect::ReportProblem);
    }
    panels_menu(ui, state, effects);
    if menu_item(ui, icons::ARROW_COUNTER_CLOCKWISE, "Reset layout", None) {
        effects.push(Effect::ResetLayout);
    }
}

fn panels_menu(ui: &mut Ui, state: &FooterState<'_>, effects: &mut Vec<Effect>) {
    let web = super::web_shell::is_web(ui.ctx());
    let response = ui.menu_button(icons::with_icon(icons::LAYOUT, "Panels"), |ui| {
        for tab in [
            CoreTab::Projects,
            CoreTab::Conversation,
            CoreTab::Decisions,
            CoreTab::Notifications,
            CoreTab::Plan,
            CoreTab::ShellJobs,
            CoreTab::WorkingNote,
            CoreTab::Diff,
            CoreTab::Terminal,
        ] {
            // The Diff and the Terminal are not on the Web.
            if web && !super::web_shell::allow::tab_allowed(&tab) {
                continue;
            }
            let label = match tab {
                CoreTab::Projects => "Projects",
                CoreTab::Decisions => "Decisions",
                CoreTab::Notifications => "Notifications",
                CoreTab::Plan => "Plan",
                CoreTab::ShellJobs => "Shell jobs",
                CoreTab::WorkingNote => "Working note",
                CoreTab::Diff => "Diff",
                CoreTab::Terminal => "Terminal",
                _ => "Conversation",
            };
            if ui.button(label).clicked() {
                effects.push(Effect::Open(tab));
                ui.close();
            }
        }
        for (feature, name) in state.titles {
            // Config file and Update have their own entries above.
            if matches!(
                feature,
                FeatureId::Workspace | FeatureId::Settings | FeatureId::Restart
            ) || state.placeholders.contains(feature)
            {
                continue;
            }
            if ui
                .button(icons::with_icon(feature_icon(*feature), *name))
                .clicked()
            {
                effects.push(Effect::Open(CoreTab::Feature(*feature)));
                ui.close();
            }
        }
    });
    accessible(&response.response, "Panels");
}

/// The connection dot and its status text, for a row laid out right to left (so the text is
/// added first and the dot ends up before it). The text is cut at [`STATUS_MAX_WIDTH`]; a right
/// click on it offers Reconnect.
fn connection_status(ui: &mut Ui, state: &FooterState<'_>, effects: &mut Vec<Effect>) {
    // The text yields to what the left part of the footer keeps (see `left_reserved_width`), so
    // a narrow window cuts the text, whose whole text is in its tooltip, and not a control.
    let max_width = (ui.available_width() - left_reserved_width(ui, state) - DOT_SIZE)
        .clamp(0.0, STATUS_MAX_WIDTH);
    let text = muted(state.status).size(FONT_SMALL);
    let cut = egui::WidgetText::from(text.clone())
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_width,
            egui::TextStyle::Body,
        )
        .elided;
    let status = ui
        .scope(|ui| {
            ui.set_max_width(max_width);
            ui.add(
                egui::Label::new(text)
                    .truncate()
                    .show_tooltip_when_elided(false)
                    .sense(egui::Sense::click()),
            )
        })
        .inner;
    accessible(&status, state.status);
    let hint = state.status_detail.unwrap_or("Right-click to reconnect");
    let status = if cut {
        status.on_hover_ui(|ui| {
            ui.label(state.status);
            ui.label(hint);
        })
    } else {
        status.on_hover_text(hint)
    };
    status.context_menu(|ui| {
        if ui.button("Reconnect").clicked() {
            effects.push(Effect::send(Action::Reconnect));
            ui.close();
        }
    });
    let color = if state.connected {
        palette().SUCCESS
    } else {
        palette().WARNING
    };
    status_dot(ui, color);
}

/// The narrowest the quota strip is kept, when there is one: room for a service name and the
/// start of its bars, which the strip then scrolls.
const QUOTA_MIN_WIDTH: f32 = 96.0;

/// The width of `text` laid out on one line in `style`.
fn text_width(ui: &Ui, text: impl Into<egui::WidgetText>, style: egui::TextStyle) -> f32 {
    text.into()
        .into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, style)
        .size()
        .x
}

/// The width of a button with `text`, as the theme lays it out.
fn button_width(ui: &Ui, text: impl Into<egui::WidgetText>) -> f32 {
    (text_width(ui, text, egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.x)
        .max(ui.spacing().interact_size.x)
}

fn usage_text(state: &FooterState<'_>) -> String {
    crate::panes::system_footer::usage_label(state.today_cost.clone())
}

fn decisions_text(count: usize) -> String {
    if count == 0 {
        "Decisions".to_owned()
    } else {
        format!("Decisions {count}")
    }
}

fn outcome_unknown_text(state: &FooterState<'_>) -> Option<String> {
    let count = state.outcome_unknown.len();
    (count > 0).then(|| {
        icons::with_icon(
            icons::WARNING,
            format!(
                "{count} outcome{} unknown",
                if count == 1 { "" } else { "s" }
            ),
        )
    })
}

fn unsupported_text() -> String {
    icons::with_icon(icons::INFO, "Unsupported")
}

fn has_warnings(state: &FooterState<'_>) -> bool {
    !state.outcome_unknown.is_empty() || !state.unsupported.is_empty()
}

/// The width of the warnings at the right end of the footer's left part, with the divider
/// before them.
fn warnings_width(ui: &Ui, state: &FooterState<'_>) -> f32 {
    if !has_warnings(state) {
        return 0.0;
    }
    let gap = ui.spacing().item_spacing.x;
    let mut width = 2.0 * gap;
    if let Some(text) = outcome_unknown_text(state) {
        width += text_width(
            ui,
            RichText::new(text).size(FONT_SMALL),
            egui::TextStyle::Body,
        ) + gap;
    }
    if !state.unsupported.is_empty() {
        width += button_width(ui, muted(unsupported_text()).size(FONT_SMALL)) + gap;
    }
    width
}

/// What the footer's left part keeps whatever the window's width: the ⚙ menu, the Usage button,
/// the warnings and, when there are quotas, a strip of [`QUOTA_MIN_WIDTH`] for them. Only the
/// connection text, which is cut with its whole text on hover, gives way to it.
fn left_reserved_width(ui: &Ui, state: &FooterState<'_>) -> f32 {
    let gap = ui.spacing().item_spacing.x;
    let mut width = button_width(ui, "⚙")
        + gap
        + button_width(ui, icons::with_icon(icons::CHART_BAR, usage_text(state)))
        + gap
        + warnings_width(ui, state)
        + gap;
    if let Some(count) = super::web_shell::dock_decisions_count(ui.ctx()) {
        width += button_width(ui, icons::with_icon(icons::TRAY, decisions_text(count))) + gap;
    }
    if super::features::diagnostics::quota::any_in_footer(state.quotas) {
        width += QUOTA_MIN_WIDTH + gap;
    }
    width
}

/// The left part of the footer, on one row: the ⚙ menu and Usage at the left, the warnings at
/// the right end (before the connection status), and between them the quota strip, which is the
/// only part that scrolls, sideways, when the window is too narrow for every service.
fn footer_content(ui: &mut Ui, state: &FooterState<'_>, effects: &mut Vec<Effect>) {
    ui.menu_button("⚙", |ui| {
        settings_menu(ui, state, effects);
    })
    .response
    .on_hover_text("Settings");
    if ghost_icon_button(ui, icons::CHART_BAR, &usage_text(state))
        .on_hover_text("Token usage")
        .clicked()
    {
        effects.push(Effect::Open(CoreTab::Feature(FeatureId::Diagnostics)));
    }
    // The Web's footer counts what waits in Decisions, which the desktop's footer has no
    // counterpart of.
    if let Some(count) = super::web_shell::dock_decisions_count(ui.ctx())
        && ghost_icon_button(ui, icons::TRAY, &decisions_text(count)).clicked()
    {
        effects.push(Effect::Open(CoreTab::Decisions));
    }
    let gap = ui.spacing().item_spacing.x;
    let rest = ui.available_rect_before_wrap();
    let mut quota_right = rest.right();
    if has_warnings(state) {
        // Added right to left from the right end of the row, so that their position does not
        // depend on how wide they are measured to be.
        let mut warnings = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("core-footer-warnings")
                .max_rect(rest)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        warnings_row(&mut warnings, state);
        quota_right = warnings.min_rect().left() - gap;
    }
    let strip = egui::Rect::from_min_max(rest.min, egui::pos2(quota_right, rest.max.y));
    if super::features::diagnostics::quota::any_in_footer(state.quotas) && strip.width() > 0.0 {
        let mut quota = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("core-footer-quota")
                .max_rect(strip)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        quota_strip(&mut quota, state);
    }
}

/// The quota bars of every service on one row, scrolled sideways inside `ui`'s width. The
/// ids of the strip and of its scroll area do not depend on the other footer items, so the
/// offset and each service's chosen profile outlive a warning or the machine bars coming and
/// going.
fn quota_strip(ui: &mut Ui, state: &FooterState<'_>) {
    // egui keeps only the offset its last frame could show, so a window made wider and narrow
    // again would not give the person back the place they had reached. The place they chose
    // is kept here, apart from what the width allows, and handed to the scroll area each frame.
    let view_id = ui.scope_id().with("core-footer-quota-view");
    let view = ui.data(|data| data.get_temp::<QuotaView>(view_id));
    let mut area = egui::ScrollArea::horizontal()
        .id_salt("core-footer-quota-scroll")
        .min_scrolled_width(0.0)
        .auto_shrink([true, false]);
    let offered = view.map(|view| {
        let room = (view.content - ui.available_width()).max(0.0);
        view.chosen.min(room)
    });
    if let Some(offered) = offered {
        area = area.horizontal_scroll_offset(offered);
    }
    let output = area.show(ui, |ui| {
        ui.horizontal(|ui| {
            super::features::diagnostics::quota::footer(ui, state.quotas);
        });
    });
    // The area may be wider than the bars in it; only the bars are the quotas' place.
    let mut bars = output.inner_rect;
    bars.set_width(bars.width().min(output.content_size.x));
    super::drawn::record(ui, super::drawn::Part::Quota, bars);
    let shown = output.state.unclamped_offset().x;
    // What the offered place becomes once the width and content just measured have cut it: if
    // that is what is shown, nothing moved it, and the place chosen before stays. Whatever else
    // is shown, however little it differs, is the person's move (the wheel, a drag of the bar)
    // and is the new choice as it is, not added to the old one. The small margin only absorbs
    // rounding of the same arithmetic.
    let measured_room = (output.content_size.x - output.inner_rect.width()).max(0.0);
    let chosen = match (view, offered) {
        (Some(view), Some(offered)) if (shown - offered.min(measured_room)).abs() <= 0.01 => {
            view.chosen
        }
        _ => shown,
    };
    ui.data_mut(|data| {
        data.insert_temp(
            view_id,
            QuotaView {
                chosen,
                content: output.content_size.x,
            },
        );
    });
}

/// Where the person scrolled the quota strip to, and how wide its content was last drawn.
#[derive(Clone, Copy)]
struct QuotaView {
    chosen: f32,
    content: f32,
}

/// The warnings, for a row laid out right to left: Unsupported, then the outcomes unknown, then
/// the divider that sets them off from the quotas.
fn warnings_row(ui: &mut Ui, state: &FooterState<'_>) {
    if !state.unsupported.is_empty() {
        ui.menu_button(muted(unsupported_text()).size(FONT_SMALL), |ui| {
            ui.label("Not available with this core.");
            for (title, note) in state.unsupported {
                ui.label(format!("{title}: {note}"));
            }
        });
    }
    if let Some(text) = outcome_unknown_text(state) {
        ui.label(
            RichText::new(text)
                .size(FONT_SMALL)
                .color(palette().WARNING_FG),
        )
        .on_hover_text("Sent, but no reply. Not sent again.");
    }
    ui.separator();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remove(dock: &mut DockState<CoreTab>, tab: CoreTab) {
        let path = dock.find_tab(&tab).expect("the tab is in the dock");
        dock.remove_tab(path);
    }

    fn leaf_of(dock: &DockState<CoreTab>, tab: CoreTab) -> Vec<CoreTab> {
        let path = dock.find_tab(&tab).expect("the tab is in the dock");
        dock.leaf(path.node_path()).unwrap().tabs.clone()
    }

    fn front(dock: &DockState<CoreTab>, tab: CoreTab) -> CoreTab {
        let path = dock.find_tab(&tab).expect("the tab is in the dock");
        let leaf = dock.leaf(path.node_path()).unwrap();
        leaf.tabs[leaf.active.0]
    }

    // Given: a dock without Decisions whose other tabs of that leaf are gone too, with and
    //        without the conversation
    // When: Decisions is placed
    // Then: it gets a column of its own right of the conversation, else the first leaf
    #[test]
    fn decisions_without_its_neighbours_goes_beside_the_conversation() {
        let gone = [
            CoreTab::Decisions,
            CoreTab::Feature(FeatureId::Execution),
            CoreTab::ShellJobs,
            CoreTab::WorkingNote,
        ];
        let mut side = super::super::side_panes::SidePanes::default();
        let mut dock = default_dock();
        for tab in gone {
            remove(&mut dock, tab);
        }
        place_decisions(&mut dock, &mut side);
        assert_eq!(leaf_of(&dock, CoreTab::Decisions), [CoreTab::Decisions]);
        assert_eq!(
            leaf_of(&dock, CoreTab::Conversation),
            [CoreTab::Conversation, CoreTab::Feature(FeatureId::Lanes)]
        );

        let mut dock = DockState::new(vec![CoreTab::Projects]);
        place_decisions(&mut dock, &mut side);
        assert_eq!(
            leaf_of(&dock, CoreTab::Decisions),
            [CoreTab::Projects, CoreTab::Decisions]
        );
    }

    // Given: the right column folded, without Decisions
    // When: Decisions is placed, then asked for
    // Then: it goes into the folded column, which stays folded until then
    #[test]
    fn decisions_is_placed_in_a_folded_column_without_unfolding_it() {
        use super::super::side_panes::{Side, SidePanes};
        let mut dock = default_dock();
        let mut side = SidePanes::default();
        assert!(side.fold(&mut dock, Side::Right).is_ok());
        for column in side.docks_mut() {
            if let Some(path) = column.find_tab(&CoreTab::Decisions) {
                column.remove_tab(path);
            }
        }

        place_decisions(&mut dock, &mut side);

        assert!(dock.find_tab(&CoreTab::Decisions).is_none());
        assert_eq!(
            side.docks()
                .filter(|column| column.find_tab(&CoreTab::Decisions).is_some())
                .count(),
            1
        );
        assert!(side.reveal(&mut dock, CoreTab::Decisions));
        assert!(dock.find_tab(&CoreTab::Decisions).is_some());
    }

    // Given: the Decisions tab
    // Then: a person can neither close it nor take it out into a window
    #[test]
    fn decisions_cannot_be_closed_or_moved_out() {
        assert!(!is_movable(&CoreTab::Decisions));
    }

    #[test]
    fn the_default_dock_has_the_default_leaves() {
        let dock = default_dock();
        let mut leaves: Vec<_> = dock
            .iter_leaves()
            .map(|(_, leaf)| leaf.tabs.clone())
            .collect();
        let mut expected = default_leaves().to_vec();
        leaves.sort_by_key(|tabs| format!("{tabs:?}"));
        expected.sort_by_key(|tabs| format!("{tabs:?}"));
        assert_eq!(leaves, expected);
    }

    // Given: the default dock
    // When: its right-hand top leaf is read
    // Then: Decisions, Subagents, Shell jobs and Working note are there in that order, with
    //       Decisions in front
    #[test]
    fn the_subagents_leaf_holds_shell_jobs_and_the_working_note_before_teams() {
        let dock = default_dock();
        let execution = CoreTab::Feature(FeatureId::Execution);

        assert_eq!(
            leaf_of(&dock, execution),
            [
                CoreTab::Decisions,
                execution,
                CoreTab::ShellJobs,
                CoreTab::WorkingNote,
            ]
        );
        assert_eq!(front(&dock, execution), CoreTab::Decisions);
    }

    // Given: the default dock with Shell jobs closed, then Working note too
    // When: each is focused again
    // Then: Shell jobs is back right after Subagents and Working note right after it,
    //       each in front
    #[test]
    fn a_closed_shell_jobs_or_working_note_tab_reopens_before_teams() {
        let mut dock = default_dock();
        remove(&mut dock, CoreTab::ShellJobs);
        remove(&mut dock, CoreTab::WorkingNote);

        focus(&mut dock, CoreTab::WorkingNote);
        focus(&mut dock, CoreTab::ShellJobs);

        let execution = CoreTab::Feature(FeatureId::Execution);
        assert_eq!(
            leaf_of(&dock, execution),
            [
                CoreTab::Decisions,
                execution,
                CoreTab::ShellJobs,
                CoreTab::WorkingNote,
            ]
        );
        assert_eq!(front(&dock, execution), CoreTab::ShellJobs);
    }

    // Given: the default dock with Memory closed, and a dock saved without Lanes
    // When: each is focused again
    // Then: Memory is back in the notifications' leaf after Diff, and Lanes beside the
    //       conversation, each in front
    #[test]
    fn a_closed_default_tab_reopens_in_its_leaf() {
        let mut dock = default_dock();
        let memory = CoreTab::Feature(FeatureId::Memory);
        let lanes = CoreTab::Feature(FeatureId::Lanes);
        remove(&mut dock, memory);
        remove(&mut dock, lanes);

        focus(&mut dock, memory);
        focus(&mut dock, lanes);

        assert_eq!(
            leaf_of(&dock, memory),
            [
                CoreTab::Notifications,
                CoreTab::Diff,
                memory,
                CoreTab::Feature(FeatureId::Improvement),
            ]
        );
        assert_eq!(front(&dock, memory), memory);
        assert_eq!(leaf_of(&dock, lanes), [CoreTab::Conversation, lanes]);
        assert_eq!(front(&dock, lanes), lanes);
    }

    // Given: the default dock, which has no Discord tab
    // When: the Discord tab is opened from a project row's badge, twice
    // Then: it opens right after Notifications and in front, the second opening adds no second
    //       tab, and the tab is one a person may close and move
    #[test]
    fn the_discord_tab_opens_beside_notifications_once() {
        let notifications = CoreTab::Notifications;
        let mut dock = default_dock();
        assert!(dock.find_tab(&CoreTab::Discord).is_none());
        for _ in 0..2 {
            focus_beside(&mut dock, CoreTab::Discord, notifications);
        }
        let leaf = leaf_of(&dock, CoreTab::Discord);
        let at = leaf.iter().position(|tab| *tab == notifications).unwrap();
        assert_eq!(leaf[at + 1], CoreTab::Discord);
        assert_eq!(
            leaf.iter().filter(|tab| **tab == CoreTab::Discord).count(),
            1
        );
        assert_eq!(front(&dock, CoreTab::Discord), CoreTab::Discord);
        assert!(is_movable(&CoreTab::Discord));
    }

    // Given: Working note closed, and then the other tabs of its leaf too
    // When: Working note is focused each time
    // Then: it goes back after the tabs it had before it; without them, to the
    //       conversation's leaf
    #[test]
    fn a_tab_whose_leaf_is_gone_opens_beside_the_conversation() {
        let note = CoreTab::WorkingNote;
        let execution = CoreTab::Feature(FeatureId::Execution);
        let mut dock = default_dock();
        remove(&mut dock, note);
        focus(&mut dock, note);
        assert_eq!(
            leaf_of(&dock, note),
            [CoreTab::Decisions, execution, CoreTab::ShellJobs, note]
        );

        // A person cannot close Decisions; it goes too, so that the whole leaf is gone.
        for tab in [CoreTab::Decisions, note, execution, CoreTab::ShellJobs] {
            remove(&mut dock, tab);
        }
        focus(&mut dock, note);
        let lanes = CoreTab::Feature(FeatureId::Lanes);
        assert_eq!(leaf_of(&dock, note), [CoreTab::Conversation, lanes, note]);
    }

    // Given: the default dock
    // When: Settings, which has no default leaf, is focused
    // Then: it opens at the end of the conversation's leaf
    #[test]
    fn an_on_demand_tab_opens_beside_the_conversation() {
        let settings = CoreTab::Feature(FeatureId::Settings);
        let mut dock = default_dock();

        focus(&mut dock, settings);

        let lanes = CoreTab::Feature(FeatureId::Lanes);
        assert_eq!(
            leaf_of(&dock, settings),
            [CoreTab::Conversation, lanes, settings]
        );
    }
}
