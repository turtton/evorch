//! Desktop feature of the `lanes` area: the lanes the selected thread leads,
//! one lane opened for its detail, and the human operations on a lane: set its
//! policy, detach it, reattach it, deliver again the notices held for its
//! lead, and end it by a person's decision (close it as done, unverified, or
//! discard it; see `close`).
//!
//! The lane ledger is the truth. Lists and details are read from the core; an
//! event only names a lane that changed and the reads are repeated, so a late
//! event never moves the screen back. Every operation names the management
//! revision the screen showed, and the lead's current root run where one is
//! needed; the core refuses an older one. Continuing a lane has no gate here.
//!
//! Besides its tab, the feature serves two places outside it: the lane items of a lane
//! thread's menu in the Projects tab ([`LanesFeature::menu`], [`LaneIntent`]) and the lane
//! card of a lane thread's conversation ([`LanesFeature::card`], [`LaneCardAction`]). Both
//! read through a directory of the lanes the core listed or announced, by lane thread. The
//! tab's lists are read only while the tab is shown (the list of managed lanes also while the
//! lead's board is, see [`board`]); what the menu and the card need is read whenever they ask.
use std::collections::{BTreeMap, BTreeSet};

mod board;
mod card;
mod close;
mod details;
mod move_lane;

pub use crate::panes::lane_widgets::CloseChoice;
pub use board::{
    AttentionGroupView, AttentionSummary, BOARD_TICK, BoardView, HeaderView, LaneAttention,
    MAX_EXPANDED, RowView, TreeView, link_phase, run_strip, subtree_runs,
};
pub use card::{CardChoice, CardPlace, LaneCardView, LaneRefs, lane_body};
pub use details::{DetailHolder, DetailView};
pub use move_lane::{LaneObserved, management_refusal_text};

use super::layout::{
    ListWindow, Tail, TailAction, after_reserving, content_height, following, list_area,
    list_height, list_of_height, list_tail, reveal_once, row_pitch,
};
use super::{
    Availability, Feature, FeatureContext, FeatureError, FeatureId, FeatureReply, Navigation,
    Visibility,
};
use crate::core_client::tool_activity::Clock;
use crate::panes::lane_widgets::{
    MEANING, STALE_NOTICE, already_closed_notice, closed_notice, not_recorded, policy_badge,
    policy_word, report_unreadable_badge, status_badge,
};
use crate::theme::icons;
use crate::theme::text::{h3, medium, muted};
use crate::theme::tokens::{ROW_DENSE, SP_1, palette};
use crate::theme::widgets::{accessible, empty_state, ghost, icon_text, soft_frame, surface_frame};
use egui::{Align, Layout};
use workbench_protocol::{
    commands::{Command, CommandResult},
    conversation::ConversationEvent,
    errors::ErrorCode,
    events::UiEvent,
    handshake::Capability,
    ids::{PageCursor, RunId, ThreadId},
    lane_attention::LaneId,
    lane_management::{
        LaneCloseRecordKind, LaneFamilyRevision, LaneManagementAction, LaneManagementOperationId,
        LaneManagementPolicy, LaneManagementRequest, LaneManagementState, ManageLane,
        ManagedLanePolicy,
    },
    namespaces::{
        ExecutionEvent, ExecutionQuery, ExecutionReply, LanesCommand, LanesEvent, LanesQuery,
        LanesReply, LanesResult, QuestionsEvent,
        execution::{RunDetailsQuery, RunScope},
        lanes::{
            LaneDetail, LaneStartState, LaneSummary, ListLanes, ResumeLaneDeliveries,
            UnreadableLanes,
        },
        pull_requests::PullRequestsEvent,
    },
    queries::{PageRequest, Query, QueryReply},
    views::Page,
    wire::Revision,
};

#[derive(Debug, Clone)]
enum Pending {
    /// The read of a lane's detail a screen holds open (see [`details`]).
    HeldDetail {
        lane: LaneId,
    },
    List {
        thread: ThreadId,
        append: bool,
    },
    Detail {
        lane: LaneId,
    },
    /// The lead's root runs, for the tab (`card: false`) or the lane card.
    LeadRoot {
        thread: ThreadId,
        card: bool,
    },
    Detached {
        thread: ThreadId,
        append: bool,
    },
    Management {
        lane: LaneId,
    },
    Command(&'static str),
    /// The reattach of a detached lane from its row, with the names a refusal is told with.
    Reattach {
        lane: String,
        new: String,
    },
    /// The read of the management state of the lane a drag of `generation` carries.
    MoveState {
        generation: u64,
    },
    /// The move or reattach a drop of `generation` sent.
    MoveCommand {
        generation: u64,
        label: &'static str,
    },
    /// A lane operation chosen from a thread menu in the Projects tab: its outcome is shown
    /// there, not in the Lanes tab.
    SidebarCommand(&'static str),
    /// The read of the close preview the open dialog waits for (its `read_seq`).
    ClosePreview {
        generation: u64,
        seq: u64,
    },
    /// A close or discard that was sent, for the dialog of `generation`; at most one is in
    /// flight.
    CloseCommand {
        generation: u64,
    },
    /// A page of the lanes `lead` manages, read to find the lanes a menu or card asked for.
    Lookup {
        lead: ThreadId,
    },
    CardDetail {
        thread: ThreadId,
    },
    /// The read of the lane a conversation link named (`link_seq`).
    LinkLane {
        seq: u64,
    },
    CardCommand {
        thread: ThreadId,
        label: &'static str,
    },
    /// The lead's conversation plan, for the board's header.
    BoardHeader,
    /// A page of the attention of the lead's lanes: the first one, or one after those of
    /// `generation`.
    BoardAttention {
        first: bool,
        generation: u64,
    },
    /// A page of the plan tree of an expanded lane.
    BoardTree {
        lane: LaneId,
    },
}

/// A reattach waits for the lane's management state (its family revision) and
/// the lead's current root run before it is sent.
struct Reattach {
    lane: LaneId,
    state: Option<LaneManagementState>,
    /// How a refusal names the lane: the start of its objective.
    name: String,
}

/// A lead's current root run, read page by page: the last root listed is the current one.
#[derive(Default)]
struct LeadRoot {
    thread: Option<ThreadId>,
    root: Option<RunId>,
    next: Option<PageCursor>,
    stale: bool,
}

impl LeadRoot {
    fn follow(&mut self, thread: Option<ThreadId>) {
        if self.thread != thread {
            *self = Self {
                stale: thread.is_some(),
                thread,
                ..Self::default()
            };
        }
    }

    fn invalidate(&mut self) {
        self.stale = self.thread.is_some();
    }

    fn due(&mut self) -> Option<(ThreadId, Option<PageCursor>)> {
        let thread = self.thread.clone()?;
        if !self.stale && self.next.is_none() {
            return None;
        }
        let cursor = if self.stale { None } else { self.next.take() };
        self.stale = false;
        Some((thread, cursor))
    }

    fn answer(
        &mut self,
        thread: &ThreadId,
        page: Page<workbench_protocol::namespaces::execution::RunDetail>,
    ) {
        if self.thread.as_ref() != Some(thread) {
            return;
        }
        if let Some(last) = page.items.last() {
            self.root = Some(last.summary.id.clone());
        }
        self.next = page.next_cursor;
    }
}

/// What a lane thread's menu or card asked to find among the lanes of one lead.
#[derive(Default)]
struct Lookup {
    wanted: BTreeSet<ThreadId>,
    cursor: Option<PageCursor>,
    due: bool,
    /// Lanes already in the directory that are to be read again: they are found only when a
    /// page of the lead's lanes holds them.
    reread: BTreeSet<ThreadId>,
    /// A reread was asked for while a page was in flight: the read starts again from the
    /// first page once that answer is in.
    again: bool,
}

/// What the directory knows of a lane thread, for the Agents tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneState<'a> {
    /// Not read yet, or being read.
    Unknown,
    /// The core refused the read; it is read again only when asked.
    Unreadable,
    /// No lane its lead manages: not listed, detached, or listed with no lead.
    NotManaged,
    Managed(&'a LaneSummary),
}

/// The lane card of the selected thread, when it is a lane.
struct Card {
    thread: ThreadId,
    lead: ThreadId,
    detail: Option<LaneDetail>,
    detail_stale: bool,
    root: LeadRoot,
    status: String,
}

impl Card {
    fn new(thread: ThreadId, lead: ThreadId) -> Self {
        let mut root = LeadRoot::default();
        root.follow(Some(lead.clone()));
        Self {
            thread,
            lead,
            detail: None,
            detail_stale: true,
            root,
            status: String::new(),
        }
    }
}

/// What the Projects tab's thread menu asked of the lanes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneIntent {
    /// Find the lane of `thread`, a lane of `lead`: its menu is open, or its row is on screen
    /// (for the badge of a lane whose close stands).
    Lookup { thread: ThreadId, lead: ThreadId },
    /// Read the lane of `thread` again from the lead's list, though the directory has it: the
    /// Agents tab saw a root run the lane's entry does not name.
    Reread { thread: ThreadId, lead: ThreadId },
    /// The core refused to read the lane of `thread`; the user asked to read it again.
    Retry { thread: ThreadId, lead: ThreadId },
    /// Change the lane's management, naming the revision the menu showed.
    Manage {
        lane: LaneId,
        revision: Revision,
        action: LaneManagementAction,
    },
    /// Open the confirmation for ending the lane; `title` names it as the menu did.
    Close {
        lane: LaneId,
        title: String,
        choice: CloseChoice,
    },
    /// A lane row was picked up in the sidebar, as it showed its lead.
    DragStarted {
        thread: ThreadId,
        observed: LaneObserved,
    },
    /// The picked-up lane was dropped on the root Orchestrator `target`, whose root run is
    /// `target_root`.
    Drop {
        thread: ThreadId,
        observed: LaneObserved,
        target: ThreadId,
        target_root: RunId,
    },
    /// The picked-up lane was released where it cannot go, for `reason`.
    DropRefused { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneCardAction {
    ResumeNotifications { lane: LaneId },
}

/// How a lane thread's menu reads its lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneMenuEntry {
    /// Its lead manages it: the menu offers the lane's operations at this revision.
    Managed { lane: LaneId, revision: Revision },
    /// The core lists no lane its lead manages for the thread.
    NotManaged,
    /// The core refused the read that looks the lane up; it is read again only when asked.
    Unreadable,
}

/// The lanes the menus can offer operations for, by lane thread. A thread not in it has not
/// been read yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaneMenu {
    entries: BTreeMap<ThreadId, LaneMenuEntry>,
    /// How the close of each managed lane that has one stands.
    closes: BTreeMap<ThreadId, LaneCloseRecordKind>,
    /// Lane threads whose lookup was asked for and is not answered yet.
    requested: BTreeSet<ThreadId>,
    /// Why the last lane operation chosen from a menu was not applied.
    notice: Option<String>,
}

impl LaneMenu {
    pub fn entry(&self, thread: &ThreadId) -> Option<&LaneMenuEntry> {
        self.entries.get(thread)
    }

    /// How the ledger's close of the thread's lane stands, if the lane was read and it has one.
    pub fn current_close(&self, thread: &ThreadId) -> Option<LaneCloseRecordKind> {
        self.closes.get(thread).copied()
    }

    /// Whether the thread's lane was read, or is being read: nothing more is to be asked.
    pub fn is_known(&self, thread: &ThreadId) -> bool {
        self.entries.contains_key(thread) || self.requested.contains(thread)
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }
}

#[derive(Default)]
pub struct LanesFeature {
    next_tag: u64,
    pending: BTreeMap<u64, Pending>,
    thread: Option<ThreadId>,
    lanes: Vec<LaneSummary>,
    next_cursor: Option<PageCursor>,
    /// Pages of managed lanes loaded now, and how many were shown or asked for: a refresh
    /// re-reads the pages loaded before, as the detached list does.
    managed_pages: usize,
    managed_target_pages: usize,
    /// The board and Decisions read model of the selected lead (see [`board`]).
    board: board::LeadBoard,
    /// The lane details held open (see [`details`]).
    details: details::Details,
    clock: Clock,
    opened: Option<LaneId>,
    detail: Option<LaneDetail>,
    /// The tab lead's latest root run, as the core last listed it.
    lead_root: LeadRoot,
    /// Lanes opened from this thread that no lead manages now, as the core lists them. A
    /// detached lane is not in the lead's list, and is offered here for reattaching.
    detached: Vec<LaneSummary>,
    detached_next: Option<PageCursor>,
    /// Pages of detached lanes loaded now, and how many the screen shows or has asked for: a
    /// refresh re-reads the pages the user had loaded, instead of dropping all but the first.
    detached_pages: usize,
    detached_target_pages: usize,
    reattach: Option<Reattach>,
    /// The confirmation for closing or discarding a lane, while it is open.
    close: Option<close::CloseDialog>,
    /// The drag of a lane that a person is carrying out, from the pick-up to the answer.
    moving: Option<move_lane::MoveFlow>,
    /// Counts the drags, so that an answer for an earlier one is dropped.
    move_generation: u64,
    /// Why the last move or reattach was not applied. Only a new move and its dismissal end it:
    /// a read, a failed list or another thread does not.
    move_notice: Option<String>,
    /// The tag of a move or reattach whose outcome was not known and the text it left in
    /// `move_notice`: the same tag answering with success takes exactly that text away.
    unknown_notice: Option<(u64, String)>,
    /// The generation the next dialog opens with.
    close_generation: u64,
    status: String,
    list_stale: bool,
    detached_stale: bool,
    detail_stale: bool,
    more_requested: bool,
    detached_more_requested: bool,
    /// How many of the lanes held each list shows, and why the last read of each failed.
    managed_window: ListWindow,
    /// Counts the lanes the person opened, so that each opening scrolls its detail into view once.
    reveal_serial: u64,
    detached_window: ListWindow,
    list_failure: Option<String>,
    detached_failure: Option<String>,
    /// The lanes the core named as unreadable in its last reply of each list (#2002): absent
    /// when every lane read, so a later clean reply removes the line.
    list_unreadable: Option<UnreadableLanes>,
    detached_unreadable: Option<UnreadableLanes>,
    /// Every lane the core listed or announced, by its thread.
    directory: BTreeMap<ThreadId, LaneSummary>,
    /// Lane threads a lookup did not find under their lead.
    missing: BTreeSet<ThreadId>,
    /// Lane threads whose lookup the core refused.
    unreadable: BTreeSet<ThreadId>,
    /// Counts the lane events received.
    event_seq: u64,
    /// For each lane read in flight, how many lane events had arrived when it was sent. A
    /// close or a close lifted moves neither the generation nor the management revision,
    /// so only this tells an answer that was read before an event from one read after it.
    sent_at: BTreeMap<u64, u64>,
    /// The event count of the latest event of each lane thread, kept while a read sent
    /// before it is unanswered.
    changed_at: BTreeMap<ThreadId, u64>,
    /// What the read being answered was sent at, while its answer is applied.
    answering: Option<u64>,
    /// The outcome of the last lane operation chosen from a menu, while it was not applied.
    sidebar_notice: Option<String>,
    lookups: BTreeMap<ThreadId, Lookup>,
    card: Option<Card>,
    intents: Vec<LaneIntent>,
    card_actions: Vec<LaneCardAction>,
    /// The lane the latest conversation link named, until the ledger has answered.
    link: Option<LinkAsk>,
    link_seq: u64,
    /// What that ask came to: the selection epoch it was made at, and the lane's thread
    /// (`None`: the ledger has no such lane, or could not say).
    link_outcome: Option<(u64, Option<ThreadId>)>,
}

struct LinkAsk {
    lane: LaneId,
    epoch: u64,
    seq: u64,
    sent: bool,
}

impl LanesFeature {
    /// Moves the clock of the board's tick, for a test.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_clock(&mut self, clock: Clock) {
        self.clock = clock;
    }

    /// The thread of `lane`, when the lane was listed or announced.
    pub fn thread_of_lane(&self, lane: &LaneId) -> Option<&ThreadId> {
        self.directory
            .values()
            .find(|summary| &summary.lane_id == lane)
            .map(|summary| &summary.thread_id)
    }

    /// A conversation link named `lane`, which the directory does not know: ask the ledger at
    /// the next pass. The latest ask wins; `epoch` is the selection it was pressed at.
    pub fn ask_lane_link(&mut self, lane: LaneId, epoch: u64) {
        self.link_seq += 1;
        self.link_outcome = None;
        self.link = Some(LinkAsk {
            lane,
            epoch,
            seq: self.link_seq,
            sent: false,
        });
    }

    /// A newer conversation link supersedes an ask still waiting for the ledger.
    pub fn drop_lane_link(&mut self) {
        self.link = None;
        self.link_outcome = None;
    }

    /// The answer to the latest [`Self::ask_lane_link`], once there is one.
    pub fn take_lane_link_outcome(&mut self) -> Option<(u64, Option<ThreadId>)> {
        self.link_outcome.take()
    }

    fn read_link(&mut self, ctx: &mut FeatureContext<'_>) {
        // Pressed while the cut is replaced, the ask is not sent (it would be refused): it
        // stays unsent, and the first pass after the install makes it.
        if ctx.reads_held() {
            return;
        }
        let Some(ask) = self.link.as_mut().filter(|ask| !ask.sent) else {
            return;
        };
        ask.sent = true;
        let (lane, seq) = (ask.lane.clone(), ask.seq);
        let tag = self.tag(Pending::LinkLane { seq });
        ctx.query(tag, Query::Lanes(LanesQuery::GetLane { lane_id: lane }));
    }

    fn finish_link(&mut self, seq: u64, thread: Option<ThreadId>) {
        if let Some(ask) = self.link.take_if(|ask| ask.seq == seq) {
            self.link_outcome = Some((ask.epoch, thread));
        }
    }
}

impl LanesFeature {
    fn tag(&mut self, pending: Pending) -> u64 {
        self.next_tag += 1;
        self.pending.insert(self.next_tag, pending);
        self.next_tag
    }

    /// The reads of the lane list and of the board are for what the screen held: their
    /// answers are not to be applied any more. Commands keep their tags.
    fn forget_reads(&mut self) {
        let sent_at = &mut self.sent_at;
        self.pending.retain(|tag, pending| {
            let forgotten = matches!(
                pending,
                Pending::List { .. }
                    | Pending::BoardHeader
                    | Pending::BoardAttention { .. }
                    | Pending::BoardTree { .. }
                    | Pending::HeldDetail { .. }
            );
            if forgotten {
                sent_at.remove(tag);
            }
            !forgotten
        });
        self.managed_pages = 0;
        self.managed_target_pages = 0;
        self.board.clear_data();
        self.details.slots.clear();
    }

    fn switch_thread(&mut self, thread: Option<ThreadId>) {
        self.forget_reads();
        self.thread = thread;
        self.lanes.clear();
        self.next_cursor = None;
        self.opened = None;
        self.detail = None;
        self.lead_root = LeadRoot::default();
        self.lead_root.follow(self.thread.clone());
        self.detached.clear();
        self.detached_next = None;
        self.detached_pages = 0;
        self.detached_target_pages = 0;
        self.managed_window.reset();
        self.detached_window.reset();
        self.list_failure = None;
        self.detached_failure = None;
        self.list_unreadable = None;
        self.detached_unreadable = None;
        self.more_requested = false;
        self.detached_more_requested = false;
        self.reattach = None;
        self.close = None;
        self.status.clear();
        self.list_stale = self.thread.is_some();
        self.detached_stale = self.thread.is_some();
    }

    /// A read of the lead's lanes is asked for or on its way: the end of the list asks for
    /// no page meanwhile.
    fn list_reading(&self) -> bool {
        self.list_stale || self.more_requested || self.board.list_restart || self.list_in_flight()
    }

    /// A read of the lead's lanes is sent and not answered: the next one waits for it.
    fn list_in_flight(&self) -> bool {
        self.pending
            .values()
            .any(|pending| matches!(pending, Pending::List { .. }))
    }

    /// Sends the next read of the lead's lanes, one at a time: the next page of a running
    /// refresh, then a refresh from the first page, then a page asked for.
    fn read_managed(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(thread) = self.thread.clone() else {
            return;
        };
        if !(self.list_stale || self.more_requested || self.board.list_restart)
            || self.list_in_flight()
        {
            return;
        }
        // A running walk goes first: a refresh from the first page waits for it.
        let walking = self.more_requested
            && self.managed_pages < self.managed_target_pages
            && !self.board.list_restart;
        let append = !self.board.list_restart && (walking || !self.list_stale);
        if !append {
            // Only a refresh asked for anew may restart after a conflict again.
            if self.list_stale {
                self.board.list_conflict_retried = false;
                self.list_stale = false;
            }
            self.board.list_restart = false;
            self.managed_target_pages = self
                .managed_target_pages
                .max(self.managed_pages.max(1) + usize::from(self.more_requested));
        }
        self.more_requested = false;
        let cursor = append.then(|| self.next_cursor.clone()).flatten();
        // A request for more with no cursor left (the scope changed, a refresh
        // answered) is not a request for the first page.
        if append {
            if cursor.is_none() {
                return;
            }
            self.managed_target_pages = self.managed_target_pages.max(self.managed_pages + 1);
        }
        self.list_failure = None;
        let tag = self.tag(Pending::List {
            thread: thread.clone(),
            append,
        });
        ctx.query(tag, list_query(thread, false, cursor));
    }

    /// Whether the list answer was read before a relation changed; it is then not applied.
    fn discard_voided_list(&mut self) -> bool {
        if !std::mem::take(&mut self.board.list_void) {
            return false;
        }
        self.managed_pages = 0;
        self.more_requested = false;
        self.list_stale = true;
        true
    }

    fn detached_reading(&self) -> bool {
        self.detached_stale
            || self.detached_more_requested
            || self
                .pending
                .values()
                .any(|pending| matches!(pending, Pending::Detached { .. }))
    }

    /// The lead's current root has been read: no root query is in flight or due.
    fn root_settled(&self) -> bool {
        !self.lead_root.stale
            && self.lead_root.next.is_none()
            && !self
                .pending
                .values()
                .any(|pending| matches!(pending, Pending::LeadRoot { card: false, .. }))
    }

    fn command(&mut self, ctx: &mut FeatureContext<'_>, label: &'static str, command: Command) {
        let tag = self.tag(Pending::Command(label));
        ctx.command(tag, command);
    }

    fn manage(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        pending: Pending,
        lane: &LaneId,
        revision: Revision,
        action: LaneManagementAction,
        family: Option<LaneFamilyRevision>,
    ) {
        let operation = format!("gui-lane-{}", uuid::Uuid::new_v4());
        let Ok(operation_id) = LaneManagementOperationId::new(operation) else {
            return;
        };
        let tag = self.tag(pending);
        ctx.command(
            tag,
            Command::Lanes(LanesCommand::ManageLane(ManageLane {
                request: LaneManagementRequest {
                    operation_id,
                    lane_id: lane.clone(),
                    expected_management_revision: revision,
                    action,
                },
                expected_family_revision: family,
            })),
        );
    }

    /// The open close dialog, if `thread` is the one of its lane or the lane is `also` meant. While
    /// neither a list nor the preview has said which thread the lane has, any may be.
    fn close_of(
        &mut self,
        thread: &ThreadId,
        also: impl Fn(&LaneSummary) -> bool,
    ) -> Option<&mut close::CloseDialog> {
        let dialog = self.close.as_mut()?;
        let known = self.directory.values().find(|l| l.lane_id == dialog.lane);
        let of_thread = known
            .map(|l| &l.thread_id)
            .or(dialog.thread())
            .is_none_or(|lane| lane == thread);
        (of_thread || known.is_some_and(also)).then_some(dialog)
    }

    /// The open close dialog, if `thread` leads its lane. While no list has said who does, any may.
    fn close_led_by(&mut self, thread: &ThreadId) -> Option<&mut close::CloseDialog> {
        let dialog = self.close.as_mut()?;
        let known = self.directory.values().find(|l| l.lane_id == dialog.lane);
        known
            .is_none_or(|l| l.lead_thread_id.as_ref() == Some(thread))
            .then_some(dialog)
    }

    /// Follows what the close dialog shows and no lane event announces: the questions the lane's
    /// runs leave open and whether one of its runs works.
    ///
    /// The core announces a question only once it is for the user. The preview counts every one,
    /// also a child run's that waits for its parent or the lead: for those the committed row of
    /// the call that raised or answered it is the signal, as the question is stored by then. A
    /// call that failed may have stored some of it, so it counts as well.
    fn follow_runs(&mut self, event: &UiEvent) {
        match event {
            UiEvent::Questions(QuestionsEvent::QuestionChanged { question }) => {
                let asker = &question.requester;
                let root = Some(&asker.root_run);
                if let Some(dialog) = self.close_of(&asker.thread, |l| l.root_run.as_ref() == root)
                {
                    dialog.read_again(true);
                }
            }
            UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) => {
                let tool = message.tool.as_ref().map(|tool| tool.tool_name.as_str());
                let dialog = match tool {
                    Some("ask_user" | "answer_subagent_question") => {
                        self.close_of(&message.thread, |_| false)
                    }
                    Some("lane_answer") => self.close_led_by(&message.thread),
                    _ => None,
                };
                if let Some(dialog) = dialog {
                    dialog.read_again(true);
                }
            }
            UiEvent::Execution(ExecutionEvent::RunChanged { run }) => {
                if let Some(dialog) = self.close_of(&run.thread, |_| false) {
                    dialog.run_changed(run.phase);
                }
            }
            _ => {}
        }
    }

    fn refresh_after_command(&mut self) {
        self.list_stale = true;
        self.detached_stale = true;
        self.detail_stale = self.opened.is_some();
        self.lead_root.invalidate();
    }

    fn open_close(&mut self, lane: LaneId, choice: CloseChoice, title: String) {
        self.close_generation += 1;
        self.close = Some(close::CloseDialog::new(
            self.close_generation,
            lane,
            choice,
            title,
        ));
    }

    pub fn menu(&self) -> LaneMenu {
        let mut entries: BTreeMap<ThreadId, LaneMenuEntry> = self
            .missing
            .iter()
            .map(|thread| (thread.clone(), LaneMenuEntry::NotManaged))
            .chain(
                self.unreadable
                    .iter()
                    .map(|thread| (thread.clone(), LaneMenuEntry::Unreadable)),
            )
            .collect();
        let mut closes = BTreeMap::new();
        for (thread, lane) in &self.directory {
            let entry =
                if lane.policy == LaneManagementPolicy::Detached || lane.lead_thread_id.is_none() {
                    LaneMenuEntry::NotManaged
                } else {
                    if let Some(close) = &lane.current_close {
                        closes.insert(thread.clone(), close.kind);
                    }
                    LaneMenuEntry::Managed {
                        lane: lane.lane_id.clone(),
                        revision: lane.management_revision,
                    }
                };
            entries.insert(thread.clone(), entry);
        }
        // What was asked for waits in a lookup or, until the next pass, in the queue: a row
        // must not ask again meanwhile.
        let requested = self
            .lookups
            .values()
            .flat_map(|lookup| lookup.wanted.iter().cloned())
            .chain(self.intents.iter().filter_map(|intent| match intent {
                LaneIntent::Lookup { thread, .. }
                | LaneIntent::Reread { thread, .. }
                | LaneIntent::Retry { thread, .. } => Some(thread.clone()),
                _ => None,
            }))
            .collect();
        LaneMenu {
            entries,
            closes,
            requested,
            notice: self.sidebar_notice.clone(),
        }
    }

    /// Queue what a thread menu asked for; it is applied at the next pass.
    pub fn enqueue_sidebar(&mut self, intent: LaneIntent) {
        self.intents.push(intent);
    }

    /// How many asks of the menu wait for the next pass.
    #[cfg(test)]
    pub(crate) fn queued_sidebar_intents(&self) -> usize {
        self.intents.len()
    }

    /// Queue what was pressed on the lane card; it is sent at the next pass.
    pub fn enqueue_card(&mut self, action: LaneCardAction) {
        self.card_actions.push(action);
    }

    /// The card of the selected thread, once its lane was found.
    pub fn card(&self) -> Option<(&ThreadId, LaneCardView<'_>)> {
        let card = self.card.as_ref()?;
        let summary = self.directory.get(&card.thread)?;
        let detail = card
            .detail
            .as_ref()
            .filter(|detail| detail.summary.lane_id == summary.lane_id);
        Some((
            &card.thread,
            LaneCardView {
                lead: &card.lead,
                summary,
                detail,
                can_resume: card.root.root.is_some(),
                status: &card.status,
            },
        ))
    }

    fn lookup(&mut self, thread: ThreadId, lead: ThreadId) {
        if self.directory.contains_key(&thread)
            || self.missing.contains(&thread)
            || self.unreadable.contains(&thread)
        {
            return;
        }
        let in_flight = self
            .pending
            .values()
            .any(|pending| matches!(pending, Pending::Lookup { lead: l } if *l == lead));
        let lookup = self.lookups.entry(lead).or_default();
        if lookup.wanted.insert(thread) && !in_flight && !lookup.due {
            lookup.cursor = None;
            lookup.due = true;
        }
    }

    fn apply_intent(&mut self, ctx: &mut FeatureContext<'_>, intent: LaneIntent) {
        match intent {
            LaneIntent::Lookup { thread, lead } => self.lookup(thread, lead),
            LaneIntent::Reread { thread, lead } => self.reread_lane(thread, lead),
            LaneIntent::Retry { thread, lead } => {
                self.unreadable.remove(&thread);
                self.lookup(thread, lead);
            }
            LaneIntent::Manage {
                lane,
                revision,
                action,
            } => {
                let label = match action {
                    LaneManagementAction::Detach => "Detach lane",
                    _ => "Lane policy",
                };
                self.sidebar_notice = None;
                self.manage(
                    ctx,
                    Pending::SidebarCommand(label),
                    &lane,
                    revision,
                    action,
                    None,
                );
            }
            LaneIntent::Close {
                lane,
                title,
                choice,
            } => self.open_close(lane, choice, title),
            LaneIntent::DragStarted { thread, observed } => {
                let name = move_lane::name_of(ctx, &thread);
                self.drag_started(thread, observed, name);
            }
            LaneIntent::Drop {
                thread,
                target,
                target_root,
                ..
            } => {
                let name = move_lane::name_of(ctx, &target);
                self.dropped(&thread, (target, target_root, name));
            }
            LaneIntent::DropRefused { reason } => self.drop_refused(reason),
        }
    }

    fn apply_card_action(&mut self, ctx: &mut FeatureContext<'_>, action: LaneCardAction) {
        let LaneCardAction::ResumeNotifications { lane } = action;
        let Some(card) = &self.card else {
            return;
        };
        let (Some(detail), Some(root)) = (&card.detail, card.root.root.clone()) else {
            return;
        };
        if detail.summary.lane_id != lane {
            return;
        }
        let command = Command::Lanes(LanesCommand::ResumeLaneDeliveries(ResumeLaneDeliveries {
            lane_id: lane,
            expected_management_revision: detail.summary.management_revision,
            lead_thread_id: card.lead.clone(),
            expected_lead_root_run_id: root,
        }));
        let thread = card.thread.clone();
        let tag = self.tag(Pending::CardCommand {
            thread,
            label: "Resume notifications",
        });
        ctx.command(tag, command);
    }

    /// The card follows the selected thread when the core says it is a lane.
    fn follow_card(&mut self, ctx: &FeatureContext<'_>) {
        let selected = ctx.selection().thread.clone();
        let lead = selected.as_ref().and_then(|thread| {
            ctx.cache()
                .threads
                .get(thread.as_str())
                .and_then(|summary| summary.lead_thread.clone())
        });
        match (selected, lead) {
            (Some(thread), Some(lead)) => {
                if self
                    .card
                    .as_ref()
                    .is_none_or(|card| card.thread != thread || card.lead != lead)
                {
                    // Selecting the thread again reads a lane the core refused before.
                    self.unreadable.remove(&thread);
                    self.card = Some(Card::new(thread, lead));
                }
            }
            _ => self.card = None,
        }
    }

    fn read_lookups(&mut self, ctx: &mut FeatureContext<'_>) {
        let due: Vec<(ThreadId, Option<PageCursor>)> = self
            .lookups
            .iter_mut()
            .filter(|(_, lookup)| lookup.due)
            .map(|(lead, lookup)| {
                lookup.due = false;
                (lead.clone(), lookup.cursor.take())
            })
            .collect();
        for (lead, cursor) in due {
            let tag = self.tag(Pending::Lookup { lead: lead.clone() });
            ctx.query(tag, list_query(lead, false, cursor));
        }
    }

    fn read_card(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(card) = &self.card else {
            return;
        };
        let (thread, lead) = (card.thread.clone(), card.lead.clone());
        match self.directory.get(&thread).map(|lane| lane.lane_id.clone()) {
            Some(lane) => {
                let in_flight = self.pending.values().any(
                    |pending| matches!(pending, Pending::CardDetail { thread: t } if *t == thread),
                );
                if let Some(card) = self.card.as_mut().filter(|card| card.detail_stale)
                    && !in_flight
                {
                    card.detail_stale = false;
                    let tag = self.tag(Pending::CardDetail { thread });
                    ctx.query(tag, Query::Lanes(LanesQuery::GetLane { lane_id: lane }));
                }
            }
            None => self.lookup(thread, lead),
        }
        if let Some((lead, cursor)) = self.card.as_mut().and_then(|card| card.root.due()) {
            let tag = self.tag(Pending::LeadRoot {
                thread: lead.clone(),
                card: true,
            });
            ctx.query(tag, roots_query(lead, cursor));
        }
    }

    fn read_close(&mut self, ctx: &mut FeatureContext<'_>) {
        if let Some(dialog) = &mut self.close
            && let Some(seq) = dialog.begin_read()
        {
            let (lane, generation) = (dialog.lane.clone(), dialog.generation);
            let tag = self.tag(Pending::ClosePreview { generation, seq });
            ctx.query(
                tag,
                Query::Lanes(LanesQuery::GetLaneClosePreview { lane_id: lane }),
            );
        }
    }

    /// Sends the close the person confirmed, once a read made after the press found the lane to be
    /// what they confirmed.
    fn send_close(&mut self, ctx: &mut FeatureContext<'_>) {
        if let Some(dialog) = &mut self.close
            && let Some(order) = dialog.take_checked()
        {
            let generation = dialog.generation;
            let tag = self.tag(Pending::CloseCommand { generation });
            ctx.command(tag, Command::Lanes(LanesCommand::CloseLane(order)));
        }
    }

    /// The reads of the tab: the lead's lanes, its detached lanes, the opened lane and the
    /// lead's root run.
    fn read_tab(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(thread) = self.thread.clone() else {
            return;
        };
        self.read_managed(ctx);
        if self.detached_stale || self.detached_more_requested {
            let append = self.detached_more_requested && !self.detached_stale;
            if !append {
                // A refresh answers a request for more as well: it reads one page past the
                // ones shown, and the next pages follow its reply.
                self.detached_target_pages = self
                    .detached_target_pages
                    .max(self.detached_pages.max(1) + usize::from(self.detached_more_requested));
            }
            self.detached_stale = false;
            self.detached_more_requested = false;
            let cursor = append.then(|| self.detached_next.clone()).flatten();
            if !append || cursor.is_some() {
                self.detached_failure = None;
                let tag = self.tag(Pending::Detached {
                    thread: thread.clone(),
                    append,
                });
                ctx.query(tag, list_query(thread.clone(), true, cursor));
            }
        }
        if self.detail_stale {
            self.detail_stale = false;
            if let Some(lane) = self.opened.clone() {
                let tag = self.tag(Pending::Detail { lane: lane.clone() });
                ctx.query(tag, Query::Lanes(LanesQuery::GetLane { lane_id: lane }));
            }
        }
        if let Some((lead, cursor)) = self.lead_root.due() {
            let tag = self.tag(Pending::LeadRoot {
                thread: lead.clone(),
                card: false,
            });
            ctx.query(tag, roots_query(lead, cursor));
        }
    }

    /// Draws the open confirmation and runs its answer.
    fn draw_close(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        let sending = self
            .pending
            .values()
            .any(|pending| matches!(pending, Pending::CloseCommand { .. }));
        let Some(dialog) = &mut self.close else {
            return;
        };
        match close::draw(ui.ctx(), dialog, sending) {
            Some(close::DialogAction::Confirm) => {
                dialog.confirm(sending);
                self.read_close(ctx);
            }
            Some(close::DialogAction::Acknowledge) => dialog.acknowledge(),
            Some(close::DialogAction::Retry) => dialog.read_again(false),
            Some(close::DialogAction::Cancel) => self.close = None,
            None => {}
        }
    }

    fn drive_reattach(&mut self, ctx: &mut FeatureContext<'_>) {
        if !self.root_settled() {
            return;
        }
        let (Some(flow), Some(lead), Some(root)) = (
            &self.reattach,
            self.thread.clone(),
            self.lead_root.root.clone(),
        ) else {
            return;
        };
        let Some(state) = flow.state.clone() else {
            return;
        };
        let lane = flow.lane.clone();
        let names = Pending::Reattach {
            lane: flow.name.clone(),
            new: ctx
                .cache()
                .threads
                .get(lead.as_str())
                .map_or_else(|| lead.as_str().to_owned(), |summary| summary.title.clone()),
        };
        self.reattach = None;
        self.manage(
            ctx,
            names,
            &lane,
            state.management_revision,
            LaneManagementAction::Reattach {
                lead_thread_id: lead,
                expected_lead_root_run_id: root,
            },
            state.family_revision,
        );
    }

    fn draw_detached_row(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        detached: LaneSummary,
    ) {
        let lane = detached.lane_id;
        ui.push_id(("detached", lane.as_str()), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Detached: {}", detached.objective_preview));
                if detached.latest_report_unreadable {
                    report_unreadable_badge(ui);
                }
                if self.reattach.is_none()
                    && ui
                        .add(ghost("Reattach"))
                        .on_hover_text("Make this thread the lane's lead again")
                        .clicked()
                {
                    self.move_notice = None;
                    self.reattach = Some(Reattach {
                        lane: lane.clone(),
                        state: None,
                        name: detached.objective_preview.clone(),
                    });
                    let tag = self.tag(Pending::Management { lane: lane.clone() });
                    ctx.query(
                        tag,
                        Query::Lanes(LanesQuery::GetLaneManagement {
                            lane_id: lane.clone(),
                        }),
                    );
                    self.lead_root.root = None;
                    self.lead_root.invalidate();
                }
            });
        });
    }

    fn draw_lane_row(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        lane: &LaneSummary,
    ) {
        ui.push_id(lane.lane_id.as_str(), |ui| {
            soft_frame(palette().SURFACE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let managed = lane.policy != LaneManagementPolicy::Detached;
                let mut opened = false;
                let mut detach = false;
                let mut close_choice = None;
                // The three actions keep the right edge; a long objective wraps in the
                // space they leave instead of pushing them out of the row.
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                        if managed {
                            if action_icon(
                                ui,
                                icons::X_CIRCLE,
                                CloseChoice::Discard.menu_label(),
                                &format!("{} — {MEANING}", CloseChoice::Discard.menu_label()),
                            )
                            .clicked()
                            {
                                close_choice = Some(CloseChoice::Discard);
                            }
                            if action_icon(
                                ui,
                                icons::CHECK_CIRCLE,
                                CloseChoice::Complete.menu_label(),
                                &format!("{} — {MEANING}", CloseChoice::Complete.menu_label()),
                            )
                            .clicked()
                            {
                                close_choice = Some(CloseChoice::Complete);
                            }
                            detach =
                                action_icon(ui, icons::LINK_BREAK, "Detach lane", "Detach lane")
                                    .clicked();
                        }
                        ui.with_layout(Layout::left_to_right(Align::TOP), |ui| {
                            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                            opened = ui.add(ghost(medium(&lane.objective_preview))).clicked();
                        });
                    });
                });
                if opened {
                    self.opened = Some(lane.lane_id.clone());
                    self.reveal_serial += 1;
                    self.detail = None;
                    self.detail_stale = true;
                }
                if detach {
                    self.manage(
                        ctx,
                        Pending::Command("Detach lane"),
                        &lane.lane_id,
                        lane.management_revision,
                        LaneManagementAction::Detach,
                        None,
                    );
                }
                if let Some(choice) = close_choice {
                    self.open_close(lane.lane_id.clone(), choice, lane.objective_preview.clone());
                }
                // The badges keep their text on one line: a narrow tab moves them to the
                // next row instead of breaking a word into letters.
                let mut set_policy = None;
                ui.horizontal_wrapped(|ui| {
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                    if managed {
                        // The selection is the core's policy; a click only asks to change it.
                        for (shown, name, target) in [
                            (
                                "All reports",
                                "Report milestones (attached)",
                                ManagedLanePolicy::Attached,
                            ),
                            (
                                "Summary",
                                "Report completion only (summary)",
                                ManagedLanePolicy::Summary,
                            ),
                        ] {
                            let selected = policy_is(lane.policy, target);
                            if policy_choice(ui, shown, name, selected).clicked() && !selected {
                                set_policy = Some(target);
                            }
                        }
                    } else {
                        policy_badge(ui, policy_word(lane.policy));
                    }
                    ui.label(muted(start_label(lane.start)));
                    if let Some(status) = lane.latest_report_status {
                        status_badge(ui, status);
                    } else if lane.latest_report_unreadable {
                        report_unreadable_badge(ui);
                    }
                    if let Some(current) = &lane.current_close {
                        close::badge(ui, current);
                    }
                });
                if let Some(policy) = set_policy {
                    self.manage(
                        ctx,
                        Pending::Command("Lane policy"),
                        &lane.lane_id,
                        lane.management_revision,
                        LaneManagementAction::SetPolicy { policy },
                        None,
                    );
                }
            });
        });
    }

    fn draw_detail(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        let Some(detail) = self.detail.clone() else {
            return;
        };
        let Some(lead) = self.thread.clone() else {
            return;
        };
        let project = ctx
            .cache()
            .threads
            .get(detail.summary.thread_id.as_str())
            .map(|thread| thread.project.clone());
        let root = self
            .lead_root
            .root
            .clone()
            .filter(|_| detail.summary.lead_thread_id.as_ref() == Some(&lead));
        let mut choice = None;
        let mut open = false;
        let mut asked = Vec::new();
        let lead_project = ctx
            .cache()
            .threads
            .get(lead.as_str())
            .map(|thread| thread.project.clone());
        let top = ui.cursor().min;
        reveal_once(
            ui,
            "lanes-detail",
            self.reveal_serial,
            egui::Rect::from_min_size(top, egui::vec2(1.0, ui.spacing().interact_size.y)),
        );
        surface_frame(palette().SURFACE_RAISED).show(ui, |ui| {
            let objective = detail.summary.objective_preview.trim();
            ui.add(
                egui::Label::new(h3(if objective.is_empty() {
                    "Lane"
                } else {
                    objective
                }))
                .sense(egui::Sense::hover()),
            )
            .on_hover_text(format!(
                "{} · management revision {} · brief revision {} · generation {}",
                detail.summary.lane_id.as_str(),
                detail.summary.management_revision.0,
                detail.summary.brief_revision.0,
                detail.summary.generation.0
            ));
            let view = LaneCardView {
                lead: &lead,
                summary: &detail.summary,
                detail: Some(&detail),
                can_resume: root.is_some(),
                status: "",
            };
            let refs = LaneRefs {
                cache: ctx.cache(),
                selected: lead_project.as_ref().map(|project| (project, &lead)),
                asked: &mut asked,
            };
            choice = lane_body(ui, &view, CardPlace::LanesTab, refs);
            open = project.is_some() && ui.add(ghost("Open lane")).clicked();
        });
        ctx.card_candidates(asked);
        if let (Some(CardChoice::ResumeNotifications), Some(root)) = (choice, root) {
            self.command(
                ctx,
                "Resume notifications",
                Command::Lanes(LanesCommand::ResumeLaneDeliveries(ResumeLaneDeliveries {
                    lane_id: detail.summary.lane_id.clone(),
                    expected_management_revision: detail.summary.management_revision,
                    lead_thread_id: lead,
                    expected_lead_root_run_id: root,
                })),
            );
        }
        if let (true, Some(project)) = (open, project) {
            ctx.navigate(Navigation::SelectThread {
                project,
                thread: detail.summary.thread_id.clone(),
            });
        }
    }

    fn remember(&mut self, lanes: &[LaneSummary]) {
        for lane in lanes {
            self.missing.remove(&lane.thread_id);
            self.unreadable.remove(&lane.thread_id);
            self.directory.insert(lane.thread_id.clone(), lane.clone());
        }
    }

    /// Takes in lanes a read answered. A lane that an event announced after the read was
    /// sent keeps what the event said, and one the directory holds at a later generation is
    /// not taken back to an earlier one; the other lanes of the page are taken in.
    fn remember_read(&mut self, lanes: &[LaneSummary]) {
        let sent = self.answering;
        for lane in lanes {
            let moved_since = sent.is_some_and(|sent| {
                self.changed_at
                    .get(&lane.thread_id)
                    .is_some_and(|changed| *changed > sent)
            });
            let older = self
                .directory
                .get(&lane.thread_id)
                .is_some_and(|held| held.generation.0 > lane.generation.0);
            if moved_since || older {
                continue;
            }
            self.remember(std::slice::from_ref(lane));
        }
    }

    /// What the directory knows of the lane thread `thread`, a lane of `lead`.
    pub fn lane_state(&self, thread: &ThreadId, lead: &ThreadId) -> LaneState<'_> {
        if let Some(summary) = self.directory.get(thread) {
            return if summary.policy == LaneManagementPolicy::Detached
                || summary.lead_thread_id.as_ref() != Some(lead)
            {
                LaneState::NotManaged
            } else {
                LaneState::Managed(summary)
            };
        }
        if self.unreadable.contains(thread) {
            LaneState::Unreadable
        } else if self.missing.contains(thread) {
            LaneState::NotManaged
        } else {
            LaneState::Unknown
        }
    }

    /// Whether a read of the lane of `thread` is asked for and not answered yet.
    pub fn is_asked(&self, thread: &ThreadId) -> bool {
        self.lookups
            .values()
            .any(|lookup| lookup.wanted.contains(thread))
            || self.intents.iter().any(|intent| match intent {
                LaneIntent::Lookup { thread: t, .. }
                | LaneIntent::Reread { thread: t, .. }
                | LaneIntent::Retry { thread: t, .. } => t == thread,
                _ => false,
            })
    }

    /// Reads the lane of `thread` again from the first page of `lead`'s lanes, whatever the
    /// directory holds of it.
    fn reread_lane(&mut self, thread: ThreadId, lead: ThreadId) {
        self.unreadable.remove(&thread);
        self.missing.remove(&thread);
        let in_flight = self
            .pending
            .values()
            .any(|pending| matches!(pending, Pending::Lookup { lead: l } if *l == lead));
        let lookup = self.lookups.entry(lead).or_default();
        lookup.wanted.insert(thread.clone());
        lookup.reread.insert(thread);
        if in_flight {
            lookup.again = true;
        } else if !lookup.due {
            lookup.cursor = None;
            lookup.due = true;
        }
    }

    fn lookup_answered(
        &mut self,
        lead: ThreadId,
        page: Option<(Vec<LaneSummary>, Option<PageCursor>)>,
    ) {
        let Some(mut lookup) = self.lookups.remove(&lead) else {
            return;
        };
        let Some((items, next)) = page else {
            // A refused read is not an answer: the menu says so, and the lane is read again
            // only when the user asks.
            self.unreadable.extend(lookup.wanted);
            return;
        };
        self.remember_read(&items);
        for item in &items {
            lookup.reread.remove(&item.thread_id);
        }
        if lookup.again {
            lookup.again = false;
            lookup.cursor = None;
            lookup.due = true;
            self.lookups.insert(lead, lookup);
            return;
        }
        let directory = &self.directory;
        let reread = &lookup.reread;
        lookup
            .wanted
            .retain(|thread| reread.contains(thread) || !directory.contains_key(thread));
        if lookup.wanted.is_empty() {
            return;
        }
        match next {
            Some(cursor) => {
                lookup.cursor = Some(cursor);
                lookup.due = true;
                self.lookups.insert(lead, lookup);
            }
            None => {
                let missing = lookup
                    .wanted
                    .into_iter()
                    .filter(|thread| !self.directory.contains_key(thread));
                self.missing.extend(missing.collect::<Vec<_>>());
            }
        }
    }
}

fn list_query(lead: ThreadId, detached: bool, cursor: Option<PageCursor>) -> Query {
    Query::Lanes(LanesQuery::ListLanes(ListLanes {
        lead_thread: lead,
        policy: None,
        detached,
        page: PageRequest {
            cursor,
            ..PageRequest::default()
        },
    }))
}

fn roots_query(thread: ThreadId, cursor: Option<PageCursor>) -> Query {
    Query::Execution(ExecutionQuery::ListRunDetails(RunDetailsQuery {
        thread,
        scope: RunScope::Roots,
        page: PageRequest {
            cursor,
            ..PageRequest::default()
        },
    }))
}

/// An icon-only row action named `label` for assistive technology, with `hover` as its tooltip.
fn action_icon(ui: &mut egui::Ui, icon: &str, label: &str, hover: &str) -> egui::Response {
    let side = ROW_DENSE - SP_1;
    let response = ui.add(ghost(icon_text(icon)).min_size(egui::vec2(side, side)));
    accessible(&response, label);
    response.on_hover_text(hover)
}

/// One side of the report-policy choice: `shown` is painted, `name` is what assistive
/// technology reads, together with whether it is the selected one.
fn policy_choice(ui: &mut egui::Ui, shown: &str, name: &str, selected: bool) -> egui::Response {
    let response = ui.add(egui::Button::selectable(selected, shown));
    let enabled = response.enabled();
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, selected, name));
    response.on_hover_text("Who receives this lane's reports")
}

fn policy_is(policy: LaneManagementPolicy, target: ManagedLanePolicy) -> bool {
    matches!(
        (policy, target),
        (LaneManagementPolicy::Attached, ManagedLanePolicy::Attached)
            | (LaneManagementPolicy::Summary, ManagedLanePolicy::Summary)
    )
}

fn start_label(start: LaneStartState) -> &'static str {
    match start {
        LaneStartState::NotStarted => "not started",
        LaneStartState::StartBlocked => "start blocked",
        LaneStartState::OperatorStopped => "stopped (can resume)",
        LaneStartState::Started => "started",
    }
}

fn failure(label: &str, error: &FeatureError) -> String {
    if error.outcome_unknown {
        format!("{label}: outcome unknown, not resent — {}", error.message)
    } else {
        format!("{label}: {}", error.message)
    }
}

impl LanesFeature {
    fn answer(&mut self, tag: u64, reply: FeatureReply) {
        let Some(pending) = self.pending.remove(&tag) else {
            return;
        };
        match (pending, reply) {
            (Pending::HeldDetail { lane }, reply) => self.detail_answered(tag, &lane, reply),
            (Pending::BoardHeader, reply) => self.header_answered(tag, reply),
            (Pending::BoardAttention { first, generation }, reply) => {
                self.attention_answered(tag, first, generation, reply);
            }
            (Pending::BoardTree { lane }, reply) => self.tree_answered(tag, &lane, reply),
            (Pending::Reattach { .. }, FeatureReply::Command(Ok(_))) => {
                self.clear_unknown_notice(tag);
                self.status = "Reattach lane: accepted".to_owned();
                self.refresh_after_command();
            }
            (Pending::Reattach { lane, new }, FeatureReply::Command(Err(error))) => {
                self.move_notice = Some(if error.outcome_unknown {
                    self.pending.insert(tag, Pending::Reattach { lane, new });
                    let text = failure("Reattach lane", &error);
                    self.unknown_notice = Some((tag, text.clone()));
                    text
                } else {
                    management_refusal_text(&error.message, &lane, &new)
                        .unwrap_or_else(|| failure("Reattach lane", &error))
                });
                self.refresh_after_command();
            }
            (Pending::MoveCommand { generation, label }, FeatureReply::Command(result)) => {
                self.move_command_answered(tag, (generation, label), result.map(|_| ()));
            }
            (Pending::MoveState { generation }, reply) => {
                if let Some(state) = move_lane::state_of(reply) {
                    self.move_state_answered(generation, state);
                }
            }
            (Pending::Command(label), FeatureReply::Command(Ok(_))) => {
                self.status = format!("{label}: accepted");
                self.refresh_after_command();
            }
            (Pending::Command(label), FeatureReply::Command(Err(error))) => {
                self.status = failure(label, &error);
                if error.outcome_unknown {
                    self.pending.insert(tag, Pending::Command(label));
                }
                self.refresh_after_command();
            }
            (Pending::SidebarCommand(label), FeatureReply::Command(result)) => {
                self.sidebar_notice = match &result {
                    Ok(_) => None,
                    Err(error) => {
                        if error.outcome_unknown {
                            self.pending.insert(tag, Pending::SidebarCommand(label));
                        }
                        Some(failure(label, error))
                    }
                };
                self.refresh_after_command();
            }
            (Pending::CardCommand { thread, label }, FeatureReply::Command(result)) => {
                if let Err(error) = &result
                    && error.outcome_unknown
                {
                    self.pending.insert(
                        tag,
                        Pending::CardCommand {
                            thread: thread.clone(),
                            label,
                        },
                    );
                }
                if let Some(card) = self.card.as_mut().filter(|card| card.thread == thread) {
                    card.status = match &result {
                        Ok(_) => format!("{label}: accepted"),
                        Err(error) => failure(label, error),
                    };
                    card.detail_stale = true;
                    card.root.invalidate();
                }
            }
            (Pending::CloseCommand { generation }, FeatureReply::Command(Ok(reply))) => {
                let closed = match reply.result.as_deref() {
                    Some(CommandResult::Lanes(LanesResult::Closed(result))) => Some(result.clone()),
                    _ => None,
                };
                self.status = match closed {
                    Some(result) if result.already_closed => {
                        already_closed_notice(close::close_label(result.kind))
                    }
                    Some(result) => closed_notice(close::close_label(result.kind)),
                    None => "Close lane: accepted".to_owned(),
                };
                // Only the confirmation that sent it is finished by the answer.
                if self
                    .close
                    .as_ref()
                    .is_some_and(|dialog| dialog.generation == generation)
                {
                    self.close = None;
                }
                self.refresh_after_command();
            }
            (Pending::CloseCommand { generation }, FeatureReply::Command(Err(error))) => {
                let mine = self
                    .close
                    .as_ref()
                    .is_some_and(|dialog| dialog.generation == generation);
                if error.outcome_unknown {
                    // Not a success: the same tag answers again with what the core resolved.
                    self.pending
                        .insert(tag, Pending::CloseCommand { generation });
                    self.status = failure("Close lane", &error);
                    if let Some(dialog) = self.close.as_mut().filter(|_| mine) {
                        dialog.notice = Some(
                            "The outcome is unknown. It is not taken as recorded; the ledger is read again."
                                .to_owned(),
                        );
                        dialog.start_over();
                    }
                } else if let Some(dialog) = self.close.as_mut().filter(|_| mine) {
                    let stale = error.code == Some(ErrorCode::StaleRevision)
                        || error.message.starts_with("stale");
                    if stale {
                        // The ledger knows more than this screen: it is read again for the
                        // person to decide on, and the close is not sent again.
                        dialog.read_again(true);
                    }
                    dialog.notice = Some(if stale {
                        STALE_NOTICE.to_owned()
                    } else {
                        not_recorded(&error.message)
                    });
                } else {
                    self.status = failure("Close lane", &error);
                }
                self.refresh_after_command();
            }
            (
                Pending::ClosePreview { generation, seq },
                FeatureReply::Query(Ok(QueryReply::Lanes(LanesReply::LaneClosePreview(preview)))),
            ) => {
                if let Some(dialog) = &mut self.close
                    && dialog.generation == generation
                    && dialog.read_seq == seq
                {
                    dialog.read_ended(Ok(preview));
                }
            }
            (Pending::ClosePreview { generation, seq }, FeatureReply::Query(Err(error))) => {
                if let Some(dialog) = &mut self.close
                    && dialog.generation == generation
                    && dialog.read_seq == seq
                {
                    dialog.read_ended(Err(error.message));
                }
            }
            (
                Pending::Lookup { lead },
                FeatureReply::Query(Ok(QueryReply::Lanes(LanesReply::Lanes(page)))),
            ) => self.lookup_answered(lead, Some((page.items, page.next_cursor))),
            (Pending::Lookup { lead }, FeatureReply::Query(reply)) => {
                if let Err(error) = &reply {
                    tracing::warn!(error = %error.message, "looking up the lanes of a lead failed");
                }
                self.lookup_answered(lead, None);
            }
            (
                Pending::LinkLane { seq },
                FeatureReply::Query(Ok(QueryReply::Lanes(LanesReply::Lane(detail)))),
            ) => {
                self.remember_read(std::slice::from_ref(&detail.summary));
                self.finish_link(seq, Some(detail.summary.thread_id));
            }
            (Pending::LinkLane { seq }, _) => self.finish_link(seq, None),
            (
                Pending::CardDetail { thread },
                FeatureReply::Query(Ok(QueryReply::Lanes(LanesReply::Lane(detail)))),
            ) => {
                if let Some(card) = self.card.as_mut().filter(|card| card.thread == thread) {
                    card.detail = Some(*detail);
                }
            }
            (Pending::CardDetail { thread }, FeatureReply::Query(Err(error))) => {
                if let Some(card) = self.card.as_mut().filter(|card| card.thread == thread) {
                    card.status = error.message;
                }
            }
            (
                Pending::LeadRoot { thread, card: true },
                FeatureReply::Query(Ok(QueryReply::Execution(ExecutionReply::RunDetails(page)))),
            ) => {
                if let Some(card) = &mut self.card {
                    card.root.answer(&thread, page);
                }
            }
            // The card's own read: its refusal is the card's to show, not the tab's.
            (Pending::LeadRoot { thread, card: true }, FeatureReply::Query(Err(error))) => {
                if let Some(card) = self.card.as_mut().filter(|card| card.lead == thread) {
                    card.status = error.message;
                }
            }
            // A page of a list that failed: the list says so at its end, with a button that
            // reads it again from the start, and asks for nothing more by itself. A conflict
            // (the listing changed under the walk) starts the refresh once more first.
            (Pending::List { thread, .. }, FeatureReply::Query(Err(error))) => {
                if self.thread.as_ref() == Some(&thread) && !self.discard_voided_list() {
                    self.more_requested = false;
                    if self.board_list_failed(error.code) {
                        return;
                    }
                    if self.lanes.is_empty() {
                        self.status.clone_from(&error.message);
                    }
                    self.list_failure = Some(error.message);
                }
            }
            (Pending::Detached { thread, .. }, FeatureReply::Query(Err(error))) => {
                if self.thread.as_ref() == Some(&thread) {
                    if self.detached.is_empty() {
                        self.status.clone_from(&error.message);
                    }
                    self.detached_failure = Some(error.message);
                }
            }
            (Pending::Management { lane }, FeatureReply::Query(Err(error))) => {
                // The reattach waits for this state: without it nothing is sent.
                if let Some(flow) = self.reattach.take_if(|flow| flow.lane == lane) {
                    let new = self
                        .thread
                        .as_ref()
                        .map_or_else(String::new, |t| t.as_str().to_owned());
                    self.move_notice = Some(
                        management_refusal_text(&error.message, &flow.name, &new)
                            .unwrap_or_else(|| failure("Reattach lane", &error)),
                    );
                } else {
                    self.status = error.message;
                }
            }
            (_, FeatureReply::Query(Err(error))) => self.status = error.message,
            (
                Pending::List { thread, append },
                FeatureReply::Query(Ok(QueryReply::Lanes(LanesReply::Lanes(page)))),
            ) => {
                if self.thread.as_ref() != Some(&thread) || self.discard_voided_list() {
                    return;
                }
                self.remember_read(&page.items);
                let rows = page
                    .items
                    .iter()
                    .map(|lane| {
                        let thread = lane.thread_id.clone();
                        (lane.lane_id.clone(), thread, lane.management_revision)
                    })
                    .collect();
                if append {
                    for lane in page.items {
                        if !self.lanes.iter().any(|l| l.lane_id == lane.lane_id) {
                            self.lanes.push(lane);
                        }
                    }
                    self.managed_pages += 1;
                } else {
                    self.lanes = page.items;
                    self.managed_pages = 1;
                }
                self.next_cursor = page.next_cursor;
                self.list_unreadable = page.unreadable_lanes;
                self.board_list_applied(!append, rows);
                // Pages loaded before a refresh are read again, one at a time.
                if self.managed_pages < self.managed_target_pages && self.next_cursor.is_some() {
                    self.more_requested = true;
                } else {
                    self.board.list_conflict_retried = false;
                }
            }
            (
                Pending::Detached { thread, append },
                FeatureReply::Query(Ok(QueryReply::Lanes(LanesReply::Lanes(page)))),
            ) => {
                if self.thread.as_ref() != Some(&thread) {
                    return;
                }
                self.remember_read(&page.items);
                if append {
                    for lane in page.items {
                        if !self.detached.iter().any(|l| l.lane_id == lane.lane_id) {
                            self.detached.push(lane);
                        }
                    }
                    self.detached_pages += 1;
                } else {
                    self.detached = page.items;
                    self.detached_pages = 1;
                }
                self.detached_next = page.next_cursor;
                self.detached_unreadable = page.unreadable_lanes;
                // Pages the user had loaded before a refresh are read again, one at a time.
                if self.detached_pages < self.detached_target_pages && self.detached_next.is_some()
                {
                    self.detached_more_requested = true;
                }
            }
            (
                Pending::Detail { lane },
                FeatureReply::Query(Ok(QueryReply::Lanes(LanesReply::Lane(detail)))),
            ) => {
                if self.opened.as_ref() == Some(&lane) {
                    self.detail = Some(*detail);
                }
            }
            (
                Pending::Management { lane },
                FeatureReply::Query(Ok(QueryReply::Lanes(LanesReply::LaneManagement(state)))),
            ) => {
                if let Some(flow) = &mut self.reattach
                    && flow.lane == lane
                {
                    flow.state = Some(state);
                }
            }
            (
                Pending::LeadRoot {
                    thread,
                    card: false,
                },
                FeatureReply::Query(Ok(QueryReply::Execution(ExecutionReply::RunDetails(page)))),
            ) => self.lead_root.answer(&thread, page),
            _ => {}
        }
    }
}

impl Feature for LanesFeature {
    fn id(&self) -> FeatureId {
        FeatureId::Lanes
    }

    fn title(&self) -> &'static str {
        "Lanes"
    }

    fn availability(&self) -> Availability {
        Availability::Implemented {
            required: &[Capability::Queries, Capability::Commands],
        }
    }

    fn as_lanes(&self) -> Option<&LanesFeature> {
        Some(self)
    }

    fn as_lanes_mut(&mut self) -> Option<&mut LanesFeature> {
        Some(self)
    }

    fn disconnected(&mut self) {
        // A lost connection finishes a conversation link that was not answered, as a refusal
        // would: the reset of the next session keeps links (they survive a resync), so one left
        // here would be sent after the reconnect.
        if let Some(seq) = self.link.as_ref().map(|ask| ask.seq) {
            self.finish_link(seq, None);
        }
        self.pending
            .retain(|_, pending| !matches!(pending, Pending::LinkLane { .. }));
        // Nor is a close that was confirmed but not sent carried over to the next session.
        if let Some(dialog) = &mut self.close {
            dialog.drop_intent();
        }
    }

    fn reset(&mut self) {
        self.forget_reads();
        self.lanes.clear();
        self.next_cursor = None;
        self.detail = None;
        self.lead_root = LeadRoot::default();
        self.lead_root.follow(self.thread.clone());
        self.detached.clear();
        self.detached_next = None;
        self.detached_pages = 0;
        self.detached_target_pages = 0;
        self.managed_window.reset();
        self.detached_window.reset();
        self.list_failure = None;
        self.detached_failure = None;
        self.list_unreadable = None;
        self.detached_unreadable = None;
        self.more_requested = false;
        self.detached_more_requested = false;
        self.list_stale = self.thread.is_some();
        self.detached_stale = self.thread.is_some();
        self.detail_stale = self.opened.is_some();
        self.directory.clear();
        self.missing.clear();
        self.unreadable.clear();
        self.lookups.clear();
        // What a drag read came from the core before the cut was replaced: it is not sent.
        self.moving = None;
        // A conversation link the person pressed is kept, sent or not (and so is its answer
        // once it came): it asks the ledger about one lane, and its outcome is checked
        // against the selection it was pressed at. A refusal or a lost connection finishes
        // it as before.
        if let Some(card) = &mut self.card {
            card.detail = None;
            card.detail_stale = true;
            card.root = LeadRoot::default();
            card.root.follow(Some(card.lead.clone()));
        }
        // What the dialog showed came from the core: it is read again, and nothing is sent
        // from the old reading, confirmed or not. A close that was sent keeps its tag.
        if let Some(dialog) = &mut self.close {
            dialog.start_over();
        }
    }

    /// The board also reads what questions, plans and runs change. The close dialog reads the
    /// runs' calls too: it shows what a lane's runs leave open and whether one works, and neither
    /// moves the lane.
    fn listens_to(&self, namespace: &str) -> bool {
        matches!(
            namespace,
            "lanes" | "questions" | "execution" | "conversation" | "pull_requests"
        )
    }

    fn event(&mut self, event: &UiEvent) {
        let (lane, also_for) = match event {
            UiEvent::Lanes(LanesEvent::LaneChanged { lane, also_for }) => (lane, also_for),
            _ => {
                self.follow_runs(event);
                match event {
                    UiEvent::Questions(QuestionsEvent::QuestionChanged { question }) => {
                        self.board_question(question);
                    }
                    UiEvent::Execution(ExecutionEvent::ConversationPlanChanged {
                        thread, ..
                    }) => self.board_plan_changed(thread),
                    UiEvent::Execution(ExecutionEvent::RunChanged { run }) => {
                        self.board_tree_changed(&run.thread);
                    }
                    UiEvent::PullRequests(PullRequestsEvent::PullRequestChanged {
                        thread, ..
                    }) => self.details_pull_request_changed(thread),
                    _ => {}
                }
                return;
            }
        };
        self.event_seq += 1;
        if !self.sent_at.is_empty() {
            self.changed_at
                .insert(lane.thread_id.clone(), self.event_seq);
        }
        self.remember(std::slice::from_ref(lane));
        self.details.lane_changed(&lane.lane_id);
        if let Some(card) = &mut self.card
            && card.thread == lane.thread_id
        {
            card.detail_stale = true;
        }
        // A lane another client moved to a lead that is not ours has no tie to us in the
        // event except `also_for`, or the row we already show for it.
        let ours = self.thread.is_some()
            && (lane.lead_thread_id == self.thread
                || self.thread.as_ref().is_some_and(|t| also_for.contains(t))
                || self.lanes.iter().any(|l| l.lane_id == lane.lane_id)
                || self.detached.iter().any(|l| l.lane_id == lane.lane_id));
        if ours {
            self.list_stale = true;
        }
        // A detached lane has no lead: it is told apart only by asking the core again.
        if self.thread.is_some() && (ours || lane.lead_thread_id.is_none()) {
            self.detached_stale = true;
        }
        if self.opened.as_ref() == Some(&lane.lane_id) {
            self.detail_stale = true;
        }
        if let Some(dialog) = &mut self.close
            && dialog.lane == lane.lane_id
        {
            dialog.lane_changed(lane);
        }
        self.move_event(lane);
        self.board_lane_changed(lane, ours);
    }

    /// Notes how many lane events had arrived when a lane read was sent, so that an answer
    /// read before a later event does not undo it.
    fn query_sending(&mut self, tag: u64) {
        if matches!(
            self.pending.get(&tag),
            Some(
                Pending::List { .. }
                    | Pending::Detached { .. }
                    | Pending::Lookup { .. }
                    | Pending::LinkLane { .. }
                    | Pending::MoveState { .. }
                    | Pending::BoardHeader
                    | Pending::BoardAttention { .. }
                    | Pending::BoardTree { .. }
                    | Pending::HeldDetail { .. }
            )
        ) {
            self.sent_at.insert(tag, self.event_seq);
        }
    }

    fn reply(&mut self, tag: u64, reply: FeatureReply) {
        self.answering = self.sent_at.remove(&tag);
        self.answer(tag, reply);
        self.answering = None;
        if self.sent_at.is_empty() {
            self.changed_at.clear();
            self.board.lane_changed_at.clear();
        }
    }

    fn maintain(&mut self, ctx: &mut FeatureContext<'_>, visibility: Visibility) {
        let selected = ctx.selection().thread.clone();
        if selected != self.thread {
            self.switch_thread(selected);
        }
        self.follow_card(ctx);
        self.board_pass(ctx, visibility);
        if !visibility.available {
            self.intents.clear();
            self.card_actions.clear();
            if let Some(seq) = self.link.as_ref().map(|ask| ask.seq) {
                self.finish_link(seq, None);
            }
            return;
        }
        self.read_link(ctx);
        for intent in std::mem::take(&mut self.intents) {
            self.apply_intent(ctx, intent);
        }
        for action in std::mem::take(&mut self.card_actions) {
            self.apply_card_action(ctx, action);
        }
        self.drive_move(ctx);
        // The reads that show something are made once the cut is replaced: what makes them due
        // (a stale list, a lookup, a card, the dialog) stays, and the install makes it due again.
        if !ctx.reads_held() {
            self.read_card(ctx);
            self.read_lookups(ctx);
            self.send_close(ctx);
            self.read_close(ctx);
        }
        if visibility.is_visible() {
            if !ctx.reads_held() {
                self.read_tab(ctx);
            }
            self.drive_reattach(ctx);
        }
    }

    fn render(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        self.draw_move_notice(ui);
        if self.thread.is_none() {
            empty_state(
                ui,
                "No thread selected",
                "Select a lead thread to see the lanes it manages.",
                None,
            );
            self.draw_close(ui, ctx);
            self.draw_move_dialog(ui, ctx);
            return;
        }
        if !self.status.is_empty() {
            ui.label(&self.status);
        }
        for (warning, what) in [
            (&self.list_unreadable, "lanes"),
            (&self.detached_unreadable, "detached lanes"),
        ] {
            if let Some(warning) = warning {
                ui.label(
                    egui::RichText::new(unreadable_line(what, warning)).color(palette().WARNING_FG),
                );
            }
        }
        // A failed first read says why in the status above; the list has no end to hold the
        // button that reads it again, so it is here, and no empty-list claim is made.
        if self.lanes.is_empty() {
            if self.list_failure.is_some() {
                if ui.button("Retry loading lanes").clicked() {
                    self.list_failure = None;
                    self.list_stale = true;
                }
            } else if self.list_unreadable.is_none() {
                ui.label(muted("This thread manages no lanes."));
            }
        }
        if self.detached.is_empty()
            && self.detached_failure.is_some()
            && ui.button("Retry loading detached lanes").clicked()
        {
            self.detached_failure = None;
            self.detached_stale = true;
        }
        let detail_here = self.detail.is_some();
        let follows: &[&str] = if detail_here { &["lanes-detail"] } else { &[] };
        // Each list scrolls in its own area, which takes what the pane has left once the
        // detail below it has its own height. Two lists share that: the shorter one keeps
        // what it needs, up to half, and the other takes the rest.
        if !self.lanes.is_empty() {
            let mut height = list_height(ui, follows);
            if !self.detached.is_empty() {
                let wanted = content_height(ui, "lanes-detached").unwrap_or(f32::INFINITY);
                let reserved = wanted.min(height / 2.0) + ui.spacing().item_spacing.y;
                height = after_reserving(height, reserved);
            }
            let pitch = row_pitch(ui, 3);
            let mut window = std::mem::take(&mut self.managed_window);
            let shown = window.visible(self.lanes.len(), pitch);
            let list_failure = self.list_failure.clone();
            let tail = Tail {
                unshown: shown < self.lanes.len(),
                more: self.next_cursor.is_some() && self.list_failure.is_none(),
                reading: self.list_reading(),
                failure: list_failure.as_deref(),
                finished: true,
                end_note: None,
                retry: "Retry loading lanes",
            };
            let mut action = TailAction::None;
            let lanes = self.lanes[..shown].to_vec();
            list_of_height(ui, "lanes-managed", height, Some(&mut window), |ui| {
                for lane in &lanes {
                    self.draw_lane_row(ui, ctx, lane);
                }
                action = list_tail(ui, &tail);
            });
            match action {
                TailAction::Reveal => window.reveal(pitch),
                TailAction::Next => self.more_requested = true,
                TailAction::Retry => {
                    self.list_failure = None;
                    self.list_stale = true;
                }
                TailAction::None => {}
            }
            self.managed_window = window;
        }
        if !self.detached.is_empty() {
            let pitch = row_pitch(ui, 1);
            let mut window = std::mem::take(&mut self.detached_window);
            let shown = window.visible(self.detached.len(), pitch);
            let detached_failure = self.detached_failure.clone();
            let tail = Tail {
                unshown: shown < self.detached.len(),
                more: self.detached_next.is_some() && self.detached_failure.is_none(),
                reading: self.detached_reading(),
                failure: detached_failure.as_deref(),
                finished: true,
                end_note: None,
                retry: "Retry loading detached lanes",
            };
            let mut action = TailAction::None;
            let detached = self.detached[..shown].to_vec();
            list_area(ui, "lanes-detached", follows, Some(&mut window), |ui| {
                for lane in detached {
                    self.draw_detached_row(ui, ctx, lane);
                }
                action = list_tail(ui, &tail);
            });
            match action {
                TailAction::Reveal => window.reveal(pitch),
                TailAction::Next => self.detached_more_requested = true,
                TailAction::Retry => {
                    self.detached_failure = None;
                    self.detached_stale = true;
                }
                TailAction::None => {}
            }
            self.detached_window = window;
        }
        if detail_here {
            following(ui, "lanes-detail", |ui| self.draw_detail(ui, ctx));
        }
        self.draw_close(ui, ctx);
        self.draw_move_dialog(ui, ctx);
    }
}

/// The warning line of a list that left lanes out: the lanes the core named and how many more
/// it only counted.
fn unreadable_line(what: &str, warning: &UnreadableLanes) -> String {
    let names = warning
        .lane_ids
        .iter()
        .map(LaneId::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match (names.is_empty(), warning.omitted) {
        (false, 0) => format!("Some {what} could not be read and are not listed: {names}."),
        (false, more) => {
            format!("Some {what} could not be read and are not listed: {names} (and {more} more).")
        }
        (true, count) => format!("Some {what} could not be read and are not listed ({count})."),
    }
}

#[cfg(test)]
mod tests;
