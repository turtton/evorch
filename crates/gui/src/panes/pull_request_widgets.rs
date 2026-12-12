//! Pull request words and widgets shared by the embedded workbench and the core client
//! (ADR 0043, ADR 0045): the bar above the composer, the sidebar badge, the candidate row, the
//! "Link PR…" dialog and the auto fix confirmation, and the rules that turn a pull request's
//! facts into glyphs, words and controls.
//!
//! Pure over protocol types and plain values: nothing here reads the runtime, storage or the
//! event bus. Each side builds the view from what it read (the embedded database, or the
//! core's replies) and gets back what was pressed, for its owner to send. A state that cannot
//! be established (no facts, a failed fetch, no checks, a partial list of checks) is never
//! drawn as success.

use std::time::Duration;

use egui::{Align, Color32, Layout, RichText, Sense, Ui};
use workbench_protocol::namespaces::pull_requests::{PullRequestState, ReviewDecision};

mod body;

use crate::format;
use crate::theme::icons;
use crate::theme::text::{h3, medium, muted};
use crate::theme::tokens::*;
use crate::theme::widgets::{ghost, primary_button, surface_frame};

/// Facts older than this, in a window that tracks the thread, read as stale: the poll
/// interval is at most five minutes, so a snapshot this old means polling is not working.
pub const STALE_AFTER_SECONDS: i64 = 15 * 60;

const NANOS_PER_SECOND: i64 = 1_000_000_000;

/// The wall clock, nanoseconds since the Unix epoch.
#[must_use]
pub fn now_ns() -> i64 {
    web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_nanos()).ok())
        .unwrap_or(0)
}

/// The glyph class of a pull request. Only [`PrGlyph::Passing`] means success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrGlyph {
    Passing,
    Failing,
    Pending,
    Merged,
    Closed,
    /// No facts, a failed fetch, no checks, a partial list or checks that neither passed
    /// nor failed.
    Unknown,
}

impl PrGlyph {
    /// The word that accompanies the glyph; colour is never the only signal.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Passing => "passing",
            Self::Failing => "failing",
            Self::Pending => "running",
            Self::Merged => "merged",
            Self::Closed => "closed",
            Self::Unknown => "unknown",
        }
    }
}

/// How the checks of a pull request stand (the runtime's verdict, over labels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// No check is known, or the list is known to be partial and nothing failed in it.
    Unknown,
    /// Some check has not finished.
    Pending,
    /// A finished check failed.
    Failing,
    /// Every check finished and passed (skipped and neutral ones count as passed).
    Passing,
    /// All finished, none failed, but not all passed (cancelled, stale, needs a person, …).
    Unsettled,
}

/// One check as both sides hold it: the snake_case labels of the facts (`completed`,
/// `failure`, …). A label nobody knows is shown as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckRow<'a> {
    pub name: &'a str,
    pub status: &'a str,
    pub conclusion: Option<&'a str>,
}

const COMPLETED: &str = "completed";

impl CheckRow<'_> {
    fn completed(&self) -> bool {
        self.status == COMPLETED
    }

    /// A finished check that failed (the condition that makes the pull request fail).
    #[must_use]
    pub fn failed(&self) -> bool {
        self.completed()
            && matches!(
                self.conclusion,
                Some("failure" | "timed_out" | "startup_failure")
            )
    }

    fn passed(&self) -> bool {
        matches!(self.conclusion, Some("success" | "neutral" | "skipped"))
    }
}

/// The verdict of a list of checks. A failure counts even when the list is partial: a known
/// failure does not become less true because more checks exist.
#[must_use]
pub fn verdict_of_labels(checks: &[CheckRow<'_>], complete: bool) -> Verdict {
    if checks.iter().any(CheckRow::failed) {
        return Verdict::Failing;
    }
    if checks.iter().any(|check| !check.completed()) {
        return Verdict::Pending;
    }
    if checks.is_empty() || !complete {
        return Verdict::Unknown;
    }
    if checks.iter().all(CheckRow::passed) {
        Verdict::Passing
    } else {
        Verdict::Unsettled
    }
}

/// Whether the next fetch should come soon: a check is still running, or the list is not the
/// whole list.
#[must_use]
pub fn checks_pending(checks: &[CheckRow<'_>], complete: bool) -> bool {
    !complete || checks.iter().any(|check| !check.completed())
}

/// The glyph class of a thread's pull request; `None` without a link. `state` is `None`
/// before the first successful fetch.
#[must_use]
pub fn glyph_from(
    linked: bool,
    state: Option<PullRequestState>,
    fetch_failed: bool,
    verdict: Verdict,
) -> Option<PrGlyph> {
    if !linked {
        return None;
    }
    let Some(state) = state else {
        return Some(PrGlyph::Unknown);
    };
    Some(match state {
        PullRequestState::Merged => PrGlyph::Merged,
        PullRequestState::Closed => PrGlyph::Closed,
        // The newest answer is a failure: what was stored may be old.
        PullRequestState::Open if fetch_failed => PrGlyph::Unknown,
        PullRequestState::Open => match verdict {
            Verdict::Passing => PrGlyph::Passing,
            Verdict::Failing => PrGlyph::Failing,
            Verdict::Pending => PrGlyph::Pending,
            Verdict::Unsettled | Verdict::Unknown => PrGlyph::Unknown,
        },
    })
}

/// What the one-line CI summary counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CiCounts {
    pub open: bool,
    pub verdict: Verdict,
    pub total: usize,
    pub failed: usize,
    pub finished: usize,
}

impl CiCounts {
    #[must_use]
    pub fn of(open: bool, verdict: Verdict, checks: &[CheckRow<'_>]) -> Self {
        Self {
            open,
            verdict,
            total: checks.len(),
            failed: checks.iter().filter(|check| check.failed()).count(),
            finished: checks.iter().filter(|check| check.completed()).count(),
        }
    }
}

/// The one-line CI summary: `CI passing 5/5`, `CI failing 2/5`, `CI running 3/5 done`, …
/// `facts` is `None` before the first successful fetch.
#[must_use]
pub fn ci_words(facts: Option<CiCounts>, fetch_failed: bool) -> String {
    let Some(CiCounts {
        open,
        verdict,
        total,
        failed,
        finished,
    }) = facts
    else {
        return if fetch_failed {
            "Not fetched".to_owned()
        } else {
            "Waiting for the first fetch".to_owned()
        };
    };
    if !open {
        return String::new();
    }
    if fetch_failed && failed == 0 {
        return "CI unknown".to_owned();
    }
    match verdict {
        Verdict::Failing => format!("CI failing {failed}/{total}"),
        Verdict::Pending => format!("CI running {finished}/{total} done"),
        Verdict::Passing => format!("CI passing {total}/{total}"),
        Verdict::Unsettled => format!("CI unsettled {finished}/{total}"),
        Verdict::Unknown if total == 0 => "No checks".to_owned(),
        Verdict::Unknown => format!("CI incomplete {total} checks"),
    }
}

/// The words of a pull request's state.
#[must_use]
pub const fn state_word(state: PullRequestState) -> &'static str {
    match state {
        PullRequestState::Open => "Open",
        PullRequestState::Closed => "Closed",
        PullRequestState::Merged => "Merged",
    }
}

#[must_use]
pub const fn review_word(decision: ReviewDecision) -> &'static str {
    match decision {
        ReviewDecision::Approved => "Approved",
        ReviewDecision::ChangesRequested => "Changes requested",
        ReviewDecision::ReviewRequired => "Review required",
        ReviewDecision::None => "None",
    }
}

/// How a check ended, in words. A label nobody knows is shown as it is.
#[must_use]
pub fn conclusion_word(conclusion: Option<&str>) -> &str {
    match conclusion {
        Some("timed_out") => "timed out",
        Some("action_required") => "action required",
        Some("startup_failure") => "startup failure",
        Some("other") | None => "unfinished",
        Some(word) => word,
    }
}

/// A warning the linked pull request and the local checkout disagree. Computed from the stored
/// facts and the local HEAD the owner recorded; a warning never blocks anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mismatch {
    /// No single local checkout is on the pull request's head branch.
    NoLocalCheckout { branch: String },
    /// The local checkout's HEAD is not the pull request's head commit.
    LocalHeadDiffers { local: String, remote: String },
}

impl Mismatch {
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::NoLocalCheckout { branch } => {
                format!("No local checkout on branch {branch}")
            }
            Self::LocalHeadDiffers { local, remote } => format!(
                "Local HEAD {} differs from the pull request head {}",
                short_sha(local),
                short_sha(remote)
            ),
        }
    }
}

/// The first seven characters of a commit.
#[must_use]
pub fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// The disagreements between the pull request and the local checkout. Only for an open pull
/// request whose newest fetch worked (`open_and_fetch_ok`): after a merge the branch is
/// expected to move on.
#[must_use]
pub fn mismatches_of(
    open_and_fetch_ok: bool,
    head_branch: &str,
    head_sha: &str,
    local_head: Option<&str>,
) -> Vec<Mismatch> {
    if !open_and_fetch_ok {
        return Vec::new();
    }
    match local_head {
        None => vec![Mismatch::NoLocalCheckout {
            branch: head_branch.to_owned(),
        }],
        Some(local) if local != head_sha => vec![Mismatch::LocalHeadDiffers {
            local: local.to_owned(),
            remote: head_sha.to_owned(),
        }],
        Some(_) => Vec::new(),
    }
}

/// One thing a person should know about how far the shown facts can be trusted. The kinds
/// are independent: each is shown whenever it holds, whatever the others say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Nothing newer than [`STALE_AFTER_SECONDS`] arrived.
    Stale,
    /// The newest fetch failed; the facts shown are the last ones that arrived.
    FetchFailed {
        /// The class of the failure (`unauthenticated`, `network`, …).
        kind: String,
        /// The stored, sanitized message.
        message: String,
    },
    /// Reading the thread again failed: what is shown may be out of date (core client only).
    ReadFailed { message: String },
}

pub const READ_FAILED: &str = "Could not read the latest state";

/// Whether the last successful fetch is older than [`STALE_AFTER_SECONDS`].
#[must_use]
pub fn is_stale_at(fetched_at_ns: Option<i64>, now_ns: i64) -> bool {
    fetched_at_ns
        .is_some_and(|at| now_ns.saturating_sub(at) > STALE_AFTER_SECONDS * NANOS_PER_SECOND)
}

/// Every status that holds, in the order they are shown. `failure` is the kind and the
/// message of the newest fetch, when it failed.
#[must_use]
pub fn statuses_of(
    fetched_at_ns: Option<i64>,
    failure: Option<(&str, &str)>,
    now_ns: i64,
) -> Vec<Status> {
    let mut found = Vec::new();
    if is_stale_at(fetched_at_ns, now_ns) {
        found.push(Status::Stale);
    }
    if let Some((kind, message)) = failure {
        found.push(Status::FetchFailed {
            kind: kind.to_owned(),
            message: message.to_owned(),
        });
    }
    found
}

/// How a chip reads; colour is never the only signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChipTone {
    Muted,
    Good,
    Warning,
}

/// One status of the auto fix, with the hover that says why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoFixChip {
    pub text: String,
    pub tone: ChipTone,
    pub hover: Option<String>,
}

/// A button's state: when it cannot act, `hover` says why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Control {
    pub enabled: bool,
    pub hover: String,
}

impl Control {
    pub(crate) fn on(hover: &str) -> Self {
        Self {
            enabled: true,
            hover: hover.to_owned(),
        }
    }

    pub(crate) fn off(why: &str) -> Self {
        Self {
            enabled: false,
            hover: why.to_owned(),
        }
    }
}

/// The auto fix controls and statuses of one thread's bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoFixControls {
    /// Auto fix is on and this thread is the one it notifies.
    pub on_here: bool,
    pub toggle: Control,
    pub send: Control,
    /// Present only once the limit stopped auto fix.
    pub reset: Option<Control>,
    pub chips: Vec<AutoFixChip>,
    pub link_revision: u64,
    pub policy_revision: u64,
    /// The head the "send" acts on (what the bar shows).
    pub head_sha: Option<String>,
    /// Turning auto fix on here moves it from this thread, which needs the person's
    /// confirmation.
    pub moves_from: Option<String>,
}

/// The phase of the notice reserved for the shown head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeState {
    /// The agent took it.
    Sent,
    /// Reserved or prepared, not taken yet.
    Sending,
}

/// What the auto fix controls are computed from, as plain values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoFixInput<'a> {
    /// The thread whose bar this is.
    pub thread: &'a str,
    /// The revision of the thread's active link.
    pub link_revision: u64,
    /// The pull request is open.
    pub open: bool,
    /// The open pull request has a failed check.
    pub failing: bool,
    /// A check is still running, or the list is partial (or nothing was fetched yet).
    pub checks_pending: bool,
    pub enabled: bool,
    pub destination: Option<&'a str>,
    /// The link revision the policy was made for.
    pub policy_link_revision: Option<u64>,
    pub policy_revision: u64,
    pub used: u32,
    pub reserved: u32,
    pub limit: u32,
    /// The budget is spent and only a reset starts it again.
    pub limit_reached: bool,
    /// The trusted global switch for automatic sends; manual sends do not depend on it.
    pub global_enabled: bool,
    pub cooldown_until_ns: Option<i64>,
    pub stop_reason: Option<&'a str>,
    pub head_notice: Option<NoticeState>,
    /// This thread is stopped (durable Stop): a notice to it needs an explicit Resume.
    pub this_stopped: bool,
    /// Notices are held back after repeated wakes without progress.
    pub suppressed: bool,
    /// The shown head is known to be the agent's push.
    pub head_from_agent: bool,
    pub head_sha: Option<&'a str>,
}

/// The reason stored when the last automatic notice stopped auto fix.
const LIMIT_REACHED: &str = "limit_reached";

/// Whole minutes left of a cooldown, rounded up.
fn minutes_left(now_ns: i64, until_ns: i64) -> i64 {
    let nanos = until_ns.saturating_sub(now_ns).max(0);
    (nanos + 59 * NANOS_PER_SECOND) / (60 * NANOS_PER_SECOND)
}

/// The controls and statuses of the auto fix, as words. Pure: it says what the controls can
/// do; the operations check their own revisions.
#[must_use]
pub fn auto_fix_controls_of(input: &AutoFixInput<'_>, now_ns: i64) -> AutoFixControls {
    let this = input.thread;
    let limit = input.limit;
    let destination = input.destination;
    let on_here = input.enabled
        && destination == Some(this)
        && input.policy_link_revision == Some(input.link_revision);
    let moves_from = destination.filter(|d| *d != this).map(str::to_owned);
    let open = input.open;
    let failing = open && input.failing;
    let limit_reached = input.limit_reached;
    let mut chips = Vec::new();

    let toggle = if !open {
        Control::off("The pull request is not open")
    } else if limit_reached {
        Control::off("Limit reached; reset the count to turn auto fix on")
    } else if on_here {
        Control::on("Stop sending CI failures to the agent automatically")
    } else if moves_from.is_some() {
        Control::on("Send CI failures to this thread instead of the one that has it now")
    } else {
        Control::on("Send CI failures to the agent automatically")
    };

    if on_here {
        let left = limit.saturating_sub(input.used + input.reserved);
        chips.push(AutoFixChip {
            text: format!("{left} left"),
            tone: if left == 0 {
                ChipTone::Warning
            } else {
                ChipTone::Muted
            },
            hover: Some(format!(
                "{} of {limit} automatic sends used",
                input.used + input.reserved
            )),
        });
    } else if input.enabled && moves_from.is_some() {
        chips.push(AutoFixChip {
            text: "On in another thread".to_owned(),
            tone: ChipTone::Muted,
            hover: Some("Another thread receives this pull request's CI failures".to_owned()),
        });
    }
    if on_here && !input.global_enabled {
        chips.push(AutoFixChip {
            text: "Off by settings".to_owned(),
            tone: ChipTone::Warning,
            hover: Some(
                "Automatic sends are turned off in the settings; Send to agent still works"
                    .to_owned(),
            ),
        });
    }
    if input.enabled
        && let Some(until) = input.cooldown_until_ns.filter(|until| *until > now_ns)
    {
        chips.push(AutoFixChip {
            text: format!("cooldown {}m", minutes_left(now_ns, until)),
            tone: ChipTone::Muted,
            hover: Some("The next automatic send waits for the cooldown".to_owned()),
        });
    }
    if limit_reached {
        let hover = (input.stop_reason == Some(LIMIT_REACHED))
            .then(|| "Auto fix turned itself off".to_owned());
        chips.push(AutoFixChip {
            text: format!("Limit reached {}/{limit}", input.used),
            tone: ChipTone::Warning,
            hover,
        });
    }

    let sent = input.head_notice == Some(NoticeState::Sent);
    let sending = input.head_notice == Some(NoticeState::Sending);
    if sent {
        chips.push(AutoFixChip {
            text: "Sent".to_owned(),
            tone: ChipTone::Good,
            hover: Some("This commit's failure was sent to the agent".to_owned()),
        });
    } else if sending {
        chips.push(AutoFixChip {
            text: "Sending".to_owned(),
            tone: ChipTone::Muted,
            hover: Some("Preparing the failure for the agent".to_owned()),
        });
    } else if on_here && failing {
        if input.checks_pending {
            chips.push(AutoFixChip {
                text: "Waiting for checks".to_owned(),
                tone: ChipTone::Muted,
                hover: Some("Auto fix waits until every check has finished".to_owned()),
            });
        } else if !input.head_from_agent {
            chips.push(AutoFixChip {
                text: "External commit".to_owned(),
                tone: ChipTone::Warning,
                hover: Some(
                    "Not confirmed as the agent's push, so it is not sent automatically".to_owned(),
                ),
            });
        }
    }
    if input.this_stopped {
        chips.push(AutoFixChip {
            text: "Stopped".to_owned(),
            tone: ChipTone::Warning,
            hover: Some("Stopped by you; resume the thread to send again".to_owned()),
        });
    } else if input.suppressed {
        chips.push(AutoFixChip {
            text: "Paused".to_owned(),
            tone: ChipTone::Warning,
            hover: Some("No progress after repeated sends; a message of yours resumes it".into()),
        });
    }

    let send = if sent {
        Control::off("Already sent for this commit")
    } else if sending {
        Control::off("Sending to the agent")
    } else if !failing {
        Control::off("No failed check to send")
    } else if input.this_stopped {
        Control::off("Stopped; resume the thread first")
    } else if input.suppressed {
        Control::off("Paused after repeated sends; a message of yours resumes it")
    } else {
        Control::on("Send this failure to the agent now")
    };

    let reset = limit_reached.then(|| Control::on("Start the count again and turn auto fix on"));

    AutoFixControls {
        on_here,
        toggle,
        send,
        reset,
        chips,
        link_revision: input.link_revision,
        policy_revision: input.policy_revision,
        head_sha: input.head_sha.map(str::to_owned),
        moves_from,
    }
}

/// The memory that makes a failure expand the bar exactly once.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BarMemory {
    /// The link revision the memory below is about.
    link_revision: Option<u64>,
    /// Whether the last view this memory saw was failing; `None` before the first view.
    was_failing: Option<bool>,
}

impl BarMemory {
    /// Takes in a newly read view: its link revision (`None` without a link) and its glyph.
    /// Returns whether the bar expands now. A move into failure expands it once; a failure
    /// that stays (polls that find the same failure, or one that returns after a failed
    /// fetch) never expands it again, so a bar the person closed stays closed. The first view
    /// after a link or a start is a baseline, not a transition.
    pub fn observe(&mut self, link_revision: Option<u64>, glyph: Option<PrGlyph>) -> bool {
        let Some(link_revision) = link_revision else {
            *self = Self::default();
            return false;
        };
        if self.link_revision != Some(link_revision) {
            self.link_revision = Some(link_revision);
            self.was_failing = None;
        }
        // A view that cannot say how the checks stand (a failed fetch, no facts yet, no checks)
        // keeps what was last established: recovering into the same failure is no transition.
        if glyph == Some(PrGlyph::Unknown) {
            return false;
        }
        let failing = glyph == Some(PrGlyph::Failing);
        let expand = failing && self.was_failing == Some(false);
        self.was_failing = Some(failing);
        expand
    }
}

/// What the sidebar row shows: the number and the glyph class of the newest linked pull
/// request, and how many more the thread links (`more`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullRequestBadge {
    pub number: u64,
    pub glyph: PrGlyph,
    pub more: u32,
}

/// One line of the hover of a sidebar badge: a linked pull request, its state in words and
/// where its link came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverRow {
    pub label: String,
    pub state: String,
    pub origin: &'static str,
    /// The core made the link by itself (the origin word is then `auto`).
    pub auto: bool,
}

/// One chip of the bar's pull request switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkChip {
    /// The link revision a press selects.
    pub revision: u64,
    pub number: u64,
    /// `owner/repo#number`, the accessible name of the chip.
    pub label: String,
    /// The glyph the chip shows after the number; `None` when the chip is only the number.
    pub glyph: Option<PrGlyph>,
    /// The core made the link by itself; the chip says `auto` after the glyph.
    pub auto: Option<&'static str>,
}

/// The share of the conversation area the bar may take, expanded.
pub const MAX_HEIGHT_SHARE: f32 = 0.4;

/// The tallest the bar may be for a conversation area of `conversation_height`.
#[must_use]
pub fn max_bar_height(conversation_height: f32) -> f32 {
    conversation_height * MAX_HEIGHT_SHARE
}

pub const REFRESH_LABEL: &str = "Refresh";
pub const UNLINK_LABEL: &str = "Unlink";
pub const AUTO_FIX_LABEL: &str = "Auto fix";
pub const SEND_LABEL: &str = "Send to agent";
pub const RESET_LABEL: &str = "Reset count";
pub const LINK_ANOTHER_LABEL: &str = "Link another PR";
/// The tab's button for the same.
pub const LINK_PR_LABEL: &str = "Link PR…";
/// What the hover of an automatic link says it came from.
pub const AUTO_LINK_NOTE: &str = "Linked automatically: gh pr create in this thread";

/// The mark of a link the core made by itself: a sparkle and the origin word, in the info colour
/// (the word is the origin word of the link, `auto`).
#[must_use]
pub fn auto_mark(word: &str) -> RichText {
    RichText::new(icons::with_icon(icons::SPARKLE, word)).color(palette().INFO)
}

/// The colour, icon and word of a glyph class. Colour is never the only signal.
#[must_use]
pub fn glyph_style(glyph: PrGlyph) -> (&'static str, Color32) {
    match glyph {
        PrGlyph::Passing => (icons::CHECK, palette().SUCCESS),
        PrGlyph::Failing => (icons::X, palette().ERROR_FG),
        PrGlyph::Pending => (icons::CIRCLE, palette().RUNNING),
        PrGlyph::Merged => (icons::GIT_MERGE, palette().MERGED_FG),
        PrGlyph::Closed => (icons::PROHIBIT, palette().TEXT_MUTED),
        PrGlyph::Unknown => (icons::QUESTION, palette().TEXT_MUTED),
    }
}

fn age(now_ns: i64, at_ns: i64) -> String {
    let nanos = u64::try_from(now_ns.saturating_sub(at_ns)).unwrap_or(0);
    format::time_ago(Duration::from_nanos(nanos))
}

/// The facts of the newest successful fetch, as the bar's details show them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactsRows<'a> {
    pub state: PullRequestState,
    pub base_branch: &'a str,
    pub head_branch: &'a str,
    pub head_sha: &'a str,
    pub review: ReviewDecision,
    pub checks: Vec<CheckRow<'a>>,
    pub checks_complete: bool,
}

/// The tabs of the expanded bar. Overview (the description) is the first one drawn.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrTab {
    #[default]
    Overview,
    Checks,
    Details,
}

impl PrTab {
    pub const ALL: [Self; 3] = [Self::Overview, Self::Checks, Self::Details];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Checks => "Checks",
            Self::Details => "Details",
        }
    }
}

/// The height of the tab's content, the same for every tab so that switching never moves
/// the controls below it. Bounded by what the bar may take.
pub const TAB_VIEWPORT_HEIGHT: f32 = 120.0;

/// Everything the bar draws, built by its owner from what it read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarView<'a> {
    pub number: Option<u64>,
    /// `owner/repo#number`.
    pub label: Option<String>,
    /// The cleaned title, drawn as plain text.
    pub title: Option<&'a str>,
    /// The cleaned description (Markdown), drawn passively in the Overview tab.
    pub body: Option<&'a str>,
    /// The selected tab of the expanded details.
    pub tab: PrTab,
    /// The linked pull requests the bar switches between, newest first. Drawn as chips from
    /// two on.
    pub links: Vec<LinkChip>,
    /// Whether the chips and the "+" that link another pull request are drawn (the Pull
    /// requests tab draws its own list and button).
    pub switch: bool,
    /// The link revision this bar shows.
    pub selected: Option<u64>,
    pub glyph: PrGlyph,
    pub ci: String,
    pub statuses: Vec<Status>,
    pub fetched_at_ns: Option<i64>,
    /// The message of the newest fetch, when it failed.
    pub failure_message: Option<&'a str>,
    pub facts: Option<FactsRows<'a>>,
    pub local_head: Option<&'a str>,
    pub mismatches: Vec<Mismatch>,
    pub auto_fix: Option<AutoFixControls>,
    pub expanded: bool,
    /// Whether the caret that expands and collapses the bar is drawn.
    pub collapsible: bool,
    /// Wall clock, nanoseconds since the Unix epoch.
    pub now_ns: i64,
    /// `false` greys out every action (another client holds the thread, or an operation runs).
    pub actions_enabled: bool,
}

/// What was pressed on the bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarChoice {
    Refresh,
    Unlink,
    ToggleAutoFix,
    SendToAgent,
    ResetCount,
    ToggleExpanded,
    /// A tab of the expanded details; the selection is the screen's own, no command.
    SelectTab(PrTab),
    /// A chip: show this link. The selection is the screen's own, no command.
    SelectLink(u64),
    /// "+": open the dialog that links another pull request.
    LinkAnother,
}

/// Draws the bar as a bottom panel. `conversation_height` is the height of the area the bar
/// shares with the transcript; the bar never grows past 40% of it.
pub fn bar(ui: &mut Ui, view: &BarView<'_>, conversation_height: f32) -> Option<BarChoice> {
    let mut asked = None;
    let frame = egui::Frame::new()
        .fill(palette().SURFACE)
        .stroke(egui::Stroke::new(1.0, palette().BORDER))
        .corner_radius(egui::CornerRadius::same(R_LG))
        .inner_margin(egui::Margin::symmetric(SP_3 as i8, SP_1 as i8));
    egui::Panel::bottom(ui.scope_id().with("pull-request-bar"))
        .resizable(false)
        .show_separator_line(false)
        .frame(frame)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = SP_1;
            let mut fixed = ui.spacing().interact_size.y + SP_1 * 4.0 + 2.0;
            if ui.available_width() < SUMMARY_ROW_MIN_WIDTH {
                fixed += WRAPPED_SUMMARY_EXTRA;
            }
            if view.switch && view.links.len() >= 2 {
                fixed +=
                    ui.spacing().interact_size.y + SP_1 + ui.spacing().scroll.allocated_width();
            }
            if view.expanded {
                let room = (max_bar_height(conversation_height) - fixed).max(ROW_DENSE);
                egui::ScrollArea::vertical()
                    .id_salt("pull-request-details")
                    .max_height(room)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        details(ui, view, room, TAB_VIEWPORT_HEIGHT, &mut asked)
                    });
                ui.separator();
            }
            link_chips(ui, view, &mut asked);
            summary_row(ui, view, &mut asked);
        });
    asked
}

/// Draws the bar in place for the Pull requests tab: the summary, then the controls, each
/// wrapping, then the details (when expanded) with the tab content filling the height the
/// pane has left, less what `below` says to keep for what follows, given that height.
pub fn bar_inline(
    ui: &mut Ui,
    view: &BarView<'_>,
    below: &dyn Fn(f32) -> f32,
) -> Option<BarChoice> {
    let mut asked = None;
    ui.spacing_mut().item_spacing.y = SP_1;
    link_chips(ui, view, &mut asked);
    summary_wrapped(ui, view, &mut asked);
    if view.expanded {
        ui.separator();
        let left = ui.available_height().max(0.0);
        let room = (left - below(left)).max(ROW_DENSE * 2.0);
        egui::ScrollArea::vertical()
            .id_salt("pull-request-details")
            .max_height(room)
            .auto_shrink([false, true])
            .show(ui, |ui| details(ui, view, room, f32::INFINITY, &mut asked));
    }
    asked
}

/// One line of status: its words, colour and, when there is more to read, the hover.
struct StatusLine {
    text: String,
    color: Color32,
    hover: Option<String>,
}

/// Every status that holds, each on its own (never one hiding another), then when the facts
/// were last fetched.
fn status_lines(view: &BarView<'_>) -> Vec<StatusLine> {
    let mut lines: Vec<StatusLine> = view
        .statuses
        .iter()
        .map(|status| match status {
            Status::Stale => StatusLine {
                text: "Stale".to_owned(),
                color: palette().WARNING_FG,
                hover: Some("The facts are older than the polling interval allows".into()),
            },
            Status::FetchFailed { kind, message } => StatusLine {
                text: format!("Fetch failed ({kind})"),
                color: palette().WARNING_FG,
                hover: Some(message.clone()),
            },
            Status::ReadFailed { message } => StatusLine {
                text: READ_FAILED.to_owned(),
                color: palette().ERROR_FG,
                hover: Some(message.clone()),
            },
        })
        .collect();
    if !lines.is_empty() {
        lines.push(StatusLine {
            text: view.fetched_at_ns.map_or_else(
                || "never fetched".to_owned(),
                |at| format!("last fetched {}", age(view.now_ns, at)),
            ),
            color: palette().TEXT_MUTED,
            hover: None,
        });
    }
    lines
}

/// A ghost button with an icon, named `label` for accessibility.
fn icon_action(ui: &mut Ui, enabled: bool, icon: &str, label: &str, hover: &str) -> bool {
    let response = ui.add_enabled(enabled, ghost(RichText::new(icons::with_icon(icon, label))));
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    response
        .on_hover_text(hover)
        .on_disabled_hover_text(hover)
        .clicked()
}

/// The direction a row adds its controls in. A right-to-left row adds the rightmost first,
/// so both read Auto fix, Send to agent, Reset count, Refresh, Unlink from the left.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlOrder {
    RightToLeft,
    LeftToRight,
}

fn refresh_and_unlink(
    ui: &mut Ui,
    view: &BarView<'_>,
    asked: &mut Option<BarChoice>,
    order: ControlOrder,
) {
    let enabled = view.actions_enabled;
    let unlink = |ui: &mut Ui| {
        icon_action(
            ui,
            enabled,
            icons::LINK_BREAK,
            UNLINK_LABEL,
            "Stop tracking this pull request for the thread",
        )
    };
    let refresh = |ui: &mut Ui| {
        icon_action(
            ui,
            enabled,
            icons::ARROWS_CLOCKWISE,
            REFRESH_LABEL,
            "Fetch the pull request now",
        )
    };
    // With one link the "+" ends the controls; from two on it ends the row of chips.
    let plus = view.switch && view.links.len() < 2;
    let link_another = |ui: &mut Ui| plus && link_another_button(ui, enabled);
    let (refreshed, unlinked, linking) = match order {
        ControlOrder::RightToLeft => {
            let linking = link_another(ui);
            let unlinked = unlink(ui);
            (refresh(ui), unlinked, linking)
        }
        ControlOrder::LeftToRight => {
            let refreshed = refresh(ui);
            let unlinked = unlink(ui);
            (refreshed, unlinked, link_another(ui))
        }
    };
    if refreshed {
        *asked = Some(BarChoice::Refresh);
    }
    if unlinked {
        *asked = Some(BarChoice::Unlink);
    }
    if linking {
        *asked = Some(BarChoice::LinkAnother);
    }
}

/// The "+" that opens the dialog linking another pull request.
fn link_another_button(ui: &mut Ui, enabled: bool) -> bool {
    let response = ui.add_enabled(enabled, ghost(RichText::new(icons::PLUS)));
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, LINK_ANOTHER_LABEL));
    response
        .on_hover_text("Link another pull request to this thread")
        .on_disabled_hover_text("Link another pull request to this thread")
        .clicked()
}

/// The chips of the linked pull requests, from two links on: one per link, the shown one
/// selected, and the "+" after them. A chip is the number, then the glyph it was given.
fn link_chips(ui: &mut Ui, view: &BarView<'_>, asked: &mut Option<BarChoice>) {
    if !view.switch || view.links.len() < 2 {
        return;
    }
    // One row of a fixed height, whatever the number of links or the width: the chips scroll
    // sideways and the "+" stays after them, outside the scroll, so it is always in reach.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = SP_1;
        let reserve = ui.spacing().interact_size.x + ui.spacing().item_spacing.x * 2.0;
        let width = (ui.available_width() - reserve).max(ROW_DENSE);
        egui::ScrollArea::horizontal()
            .id_salt("pull-request-chips")
            .max_width(width)
            .auto_shrink([true, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = SP_1;
                    chip_buttons(ui, view, asked);
                });
            });
        if link_another_button(ui, view.actions_enabled) {
            *asked = Some(BarChoice::LinkAnother);
        }
    });
}

/// The chip of each link. The chip of the shown link is scrolled into view until it is
/// seen once (the first frame does not know the width of the row yet), then left alone so the
/// row can be scrolled by hand.
fn chip_buttons(ui: &mut Ui, view: &BarView<'_>, asked: &mut Option<BarChoice>) {
    let scrolled_to = ui.scope_id().with("scrolled-to");
    for chip in &view.links {
        let selected = view.selected == Some(chip.revision);
        let (text, color) = match chip.glyph {
            Some(PrGlyph::Merged) => (
                format!("#{} merged", chip.number),
                glyph_style(PrGlyph::Merged).1,
            ),
            Some(PrGlyph::Closed) => (
                format!("#{} closed", chip.number),
                glyph_style(PrGlyph::Closed).1,
            ),
            Some(glyph) => {
                let (icon, color) = glyph_style(glyph);
                (format!("#{} {icon}", chip.number), color)
            }
            None => (format!("#{}", chip.number), palette().TEXT),
        };
        let mut label = egui::text::LayoutJob::default();
        let font = egui::TextStyle::Button.resolve(ui.style());
        label.append(&text, 0.0, egui::TextFormat::simple(font.clone(), color));
        let mut name = match chip.glyph {
            Some(glyph) => format!("{}: {}", chip.label, glyph.word()),
            None => chip.label.clone(),
        };
        if let Some(word) = chip.auto {
            label.append(
                &icons::with_icon(icons::SPARKLE, word),
                SP_1,
                egui::TextFormat::simple(font, palette().INFO),
            );
            name = format!("{name}, {word}");
        }
        let response = ui.selectable_label(selected, label);
        response
            .widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, &name));
        if selected && ui.data(|d| d.get_temp::<u64>(scrolled_to)) != Some(chip.revision) {
            if ui.clip_rect().contains_rect(response.rect) {
                ui.data_mut(|d| d.insert_temp(scrolled_to, chip.revision));
            } else {
                response.scroll_to_me(None);
            }
        }
        let hover = if chip.auto.is_some() {
            format!("{name}\n{AUTO_LINK_NOTE}")
        } else {
            name.clone()
        };
        if response.on_hover_text(hover).clicked() && !selected {
            *asked = Some(BarChoice::SelectLink(chip.revision));
        }
    }
}

fn send_and_reset(
    ui: &mut Ui,
    view: &BarView<'_>,
    asked: &mut Option<BarChoice>,
    order: ControlOrder,
) {
    let Some(controls) = &view.auto_fix else {
        return;
    };
    let enabled = view.actions_enabled;
    let reset = |ui: &mut Ui| {
        controls
            .reset
            .as_ref()
            .is_some_and(|reset| control_button(ui, RESET_LABEL, reset, enabled).clicked())
    };
    let send = |ui: &mut Ui| control_button(ui, SEND_LABEL, &controls.send, enabled).clicked();
    let (reset, send) = match order {
        ControlOrder::RightToLeft => {
            let reset = reset(ui);
            (reset, send(ui))
        }
        ControlOrder::LeftToRight => {
            let send = send(ui);
            (reset(ui), send)
        }
    };
    if reset {
        *asked = Some(BarChoice::ResetCount);
    }
    if send {
        *asked = Some(BarChoice::SendToAgent);
    }
}

fn auto_fix_toggle(ui: &mut Ui, view: &BarView<'_>, asked: &mut Option<BarChoice>) {
    let Some(controls) = &view.auto_fix else {
        return;
    };
    let toggle_enabled = controls.toggle.enabled && view.actions_enabled;
    let mut on = controls.on_here;
    let toggle = ui.add_enabled(toggle_enabled, egui::Checkbox::new(&mut on, AUTO_FIX_LABEL));
    toggle.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::CheckBox,
            toggle_enabled,
            controls.on_here,
            AUTO_FIX_LABEL,
        )
    });
    if hover(toggle, &controls.toggle.hover).clicked() {
        *asked = Some(BarChoice::ToggleAutoFix);
    }
}

/// Narrower than this the one-row summary has no room for its facts and its controls, so they
/// wrap (as in the Pull requests tab) instead of running over one another.
const SUMMARY_ROW_MIN_WIDTH: f32 = 640.0;
/// What the wrapped summary takes beyond one row, when the bar limits its height.
const WRAPPED_SUMMARY_EXTRA: f32 = 64.0;

/// The summary, then the controls, each wrapping within the width.
fn summary_wrapped(ui: &mut Ui, view: &BarView<'_>, asked: &mut Option<BarChoice>) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = SP_2;
        summary_facts(ui, view, asked);
    });
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = SP_2;
        auto_fix_toggle(ui, view, asked);
        send_and_reset(ui, view, asked, ControlOrder::LeftToRight);
        refresh_and_unlink(ui, view, asked, ControlOrder::LeftToRight);
    });
}

fn summary_row(ui: &mut Ui, view: &BarView<'_>, asked: &mut Option<BarChoice>) {
    if ui.available_width() < SUMMARY_ROW_MIN_WIDTH {
        summary_wrapped(ui, view, asked);
        return;
    }
    // One row tall. `with_layout` alone fills all the height left, which a panel keeps from
    // the last frame, so a bar that was expanded would stay as tall after collapsing.
    let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(row, Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = SP_2;
        refresh_and_unlink(ui, view, asked, ControlOrder::RightToLeft);
        send_and_reset(ui, view, asked, ControlOrder::RightToLeft);
        auto_fix_toggle(ui, view, asked);
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = SP_2;
            summary_facts(ui, view, asked);
        });
    });
}

fn summary_facts(ui: &mut Ui, view: &BarView<'_>, asked: &mut Option<BarChoice>) {
    if view.collapsible {
        let caret = if view.expanded {
            icons::CARET_DOWN
        } else {
            icons::CARET_UP
        };
        let toggle = ui.add(ghost(RichText::new(caret)));
        toggle.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::Button,
                true,
                if view.expanded {
                    "Collapse pull request"
                } else {
                    "Expand pull request"
                },
            )
        });
        if toggle.clicked() {
            *asked = Some(BarChoice::ToggleExpanded);
        }
    }
    let (icon, color) = glyph_style(view.glyph);
    if let Some(number) = view.number {
        ui.label(medium(format!("#{number}")));
    }
    ui.label(RichText::new(icon).color(color));
    let state = view
        .facts
        .as_ref()
        .map_or("Unknown", |facts| state_word(facts.state));
    ui.label(RichText::new(state).color(color));
    if !view.ci.is_empty() {
        ui.label(RichText::new(&view.ci).color(color));
    }
    for line in status_lines(view) {
        let label = ui.label(RichText::new(line.text).size(FONT_SMALL).color(line.color));
        if let Some(hover) = line.hover {
            label.on_hover_text(hover);
        }
    }
    if let Some(controls) = &view.auto_fix {
        for chip in &controls.chips {
            let color = match chip.tone {
                ChipTone::Muted => palette().TEXT_MUTED,
                ChipTone::Good => palette().SUCCESS,
                ChipTone::Warning => palette().WARNING_FG,
            };
            let label = ui.label(RichText::new(&chip.text).size(FONT_SMALL).color(color));
            if let Some(text) = &chip.hover {
                label.on_hover_text(text);
            }
        }
    }
    // Last, so the title takes the room that is left and is cut at the end. It is
    // plain text from a third party. egui shows the whole text of a label it had to
    // cut when the pointer rests on it (a second hover text would stack on that one).
    if let Some(title) = view.title {
        ui.add(egui::Label::new(title).truncate());
    } else if let Some(facts) = &view.facts {
        // No title was fetched (yet): the branch says which pull request this is.
        ui.add(egui::Label::new(muted(facts.head_branch)).truncate())
            .on_hover_text("Title not fetched");
    }
}

/// A button whose hover says why it cannot act while it cannot.
fn control_button(ui: &mut Ui, label: &str, control: &Control, actions: bool) -> egui::Response {
    let enabled = control.enabled && actions;
    let button = ui.add_enabled(enabled, ghost(RichText::new(label)));
    button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    hover(button, &control.hover)
}

/// The hover of a control, shown also while it is disabled (egui keeps the two apart).
fn hover(response: egui::Response, text: &str) -> egui::Response {
    response
        .on_hover_text(text.to_owned())
        .on_disabled_hover_text(text.to_owned())
}

/// The expanded part of the bar, within `room`: what identifies the pull request and whatever
/// needs attention, then the tab row, then the selected tab in a viewport of a fixed height.
/// The status lines and the checkout warnings sit between the two and stay in view whichever tab
/// is open.
fn details(
    ui: &mut Ui,
    view: &BarView<'_>,
    room: f32,
    tab_cap: f32,
    asked: &mut Option<BarChoice>,
) {
    ui.spacing_mut().item_spacing.y = SP_1;
    let top = ui.cursor().top();
    let Some(facts) = &view.facts else {
        ui.label(muted(match view.failure_message {
            Some(message) => format!("Not fetched yet: {message}"),
            None => "Waiting for the first fetch".to_owned(),
        }));
        return;
    };
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = SP_2;
        if let Some(label) = &view.label {
            ui.label(medium(label));
        }
        ui.label(muted(format!("Review: {}", review_word(facts.review))));
    });
    if let Some(title) = view.title {
        // Two lines at most, so a long title cannot push the tabs out of reach; the summary row
        // and the hover of a cut title carry the rest.
        let mut job = egui::text::LayoutJob::simple(
            title.to_owned(),
            egui::TextStyle::Body.resolve(ui.style()),
            ui.visuals().text_color(),
            ui.available_width(),
        );
        job.wrap.max_rows = 2;
        ui.add(egui::Label::new(job).wrap()).on_hover_text(title);
    }
    tab_row(ui, view, facts, asked);
    for line in status_lines(view) {
        ui.label(RichText::new(line.text).color(line.color));
    }
    for mismatch in &view.mismatches {
        ui.label(
            RichText::new(icons::with_icon(icons::WARNING, mismatch.text()))
                .color(palette().WARNING_FG),
        );
    }
    // What the header took is off the room; the rest is the content, the same on every tab
    // because the header is.
    let viewport = (room - (ui.cursor().top() - top) - SP_1).clamp(ROW_DENSE * 2.0, tab_cap);
    tab_content(ui, view, facts, viewport);
}

fn tab_row(ui: &mut Ui, view: &BarView<'_>, facts: &FactsRows<'_>, asked: &mut Option<BarChoice>) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = SP_1;
        for tab in PrTab::ALL {
            let selected = view.tab == tab;
            let mut text = RichText::new(tab.label());
            if tab == PrTab::Checks && facts.checks.iter().any(CheckRow::failed) {
                text = text.color(palette().ERROR_FG);
            }
            if ui.selectable_label(selected, text).clicked() && !selected {
                *asked = Some(BarChoice::SelectTab(tab));
            }
        }
    });
}

/// Where a test finds the viewport of the tab content: its rect and the size of what it holds.
#[cfg(test)]
pub(crate) const VIEWPORT_PROBE: &str = "pull-request-tab-viewport";

/// The selected tab, in a scroll area of the same height for every tab. Lines wrap at the
/// width of the card; only what cannot (a wide table or code line) scrolls sideways, inside
/// the viewport, so the card never grows wider than the room it was given.
fn tab_content(ui: &mut Ui, view: &BarView<'_>, facts: &FactsRows<'_>, viewport: f32) {
    let width = (ui.available_width() - ui.spacing().scroll.allocated_width()).max(0.0);
    let area = egui::ScrollArea::both()
        .id_salt(("pull-request-tab", view.number, view.tab))
        .auto_shrink([false, false])
        .max_height(viewport)
        .show(ui, |ui| {
            ui.set_max_width(width);
            match view.tab {
                PrTab::Overview => match view.body {
                    Some(body) => body::show(ui, body, width),
                    None => {
                        ui.label(muted("No description"));
                    }
                },
                PrTab::Checks => {
                    if !checks(ui, facts, view.failure_message.is_none()) {
                        ui.label(muted("No checks reported"));
                    }
                }
                PrTab::Details => facts_grid(ui, view, facts),
            }
        });
    #[cfg(test)]
    ui.ctx().data_mut(|data| {
        data.insert_temp(
            egui::Id::unique(VIEWPORT_PROBE),
            (area.inner_rect, area.content_size),
        );
    });
    #[cfg(not(test))]
    let _ = area;
}

/// A value that may have no break in it (a hash, a branch): it wraps anywhere.
fn breakable(ui: &mut Ui, text: &str, monospace: bool) {
    let font = if monospace {
        egui::FontId::monospace(FONT_SMALL)
    } else {
        egui::TextStyle::Body.resolve(ui.style())
    };
    let mut job = egui::text::LayoutJob::simple(
        text.to_owned(),
        font,
        ui.visuals().text_color(),
        ui.available_width(),
    );
    job.wrap.break_anywhere = true;
    ui.add(egui::Label::new(job).wrap());
}

fn facts_grid(ui: &mut Ui, view: &BarView<'_>, facts: &FactsRows<'_>) {
    egui::Grid::new(("pull-request-facts", view.number))
        .num_columns(2)
        .spacing([SP_3, SP_1])
        .show(ui, |ui| {
            ui.label(muted("State"));
            ui.label(state_word(facts.state));
            ui.end_row();
            ui.label(muted("Branch"));
            breakable(
                ui,
                &format!("{} ← {}", facts.base_branch, facts.head_branch),
                false,
            );
            ui.end_row();
            ui.label(muted("Head"));
            breakable(ui, facts.head_sha, true);
            ui.end_row();
            if let Some(local) = view.local_head {
                ui.label(muted("Local HEAD"));
                breakable(ui, local, true);
                ui.end_row();
            }
            if let Some(at) = view.fetched_at_ns {
                ui.label(muted("Fetched"));
                ui.label(age(view.now_ns, at))
                    .on_hover_text(format::utc_timestamp(
                        chrono::DateTime::from_timestamp_nanos(at),
                    ));
                ui.end_row();
            }
        });
}

/// Failures one by one, the checks still running one by one, and everything that passed on one
/// line. Returns whether anything was drawn.
fn checks(ui: &mut Ui, facts: &FactsRows<'_>, fetch_worked: bool) -> bool {
    if facts.state != PullRequestState::Open && facts.checks.is_empty() {
        return false;
    }
    let mut drawn = false;
    let mut passed = 0;
    for check in &facts.checks {
        if check.failed() {
            drawn = true;
            ui.label(
                RichText::new(icons::with_icon(
                    icons::X,
                    format!("{} · {}", check.name, conclusion_word(check.conclusion)),
                ))
                .color(palette().ERROR_FG),
            );
        } else if !check.completed() {
            drawn = true;
            ui.label(
                RichText::new(icons::with_icon(
                    icons::CIRCLE,
                    format!("{} · running", check.name),
                ))
                .color(palette().RUNNING),
            );
        } else if check.passed() {
            passed += 1;
        } else {
            drawn = true;
            ui.label(
                RichText::new(icons::with_icon(
                    icons::QUESTION,
                    format!("{} · {}", check.name, conclusion_word(check.conclusion)),
                ))
                .color(palette().TEXT_MUTED),
            );
        }
    }
    if passed > 0 {
        drawn = true;
        // A pass is only drawn as success while the list is the whole list and the newest fetch
        // worked; otherwise it is a count, in neutral.
        let (icon, color) = if fetch_worked && facts.checks_complete {
            (icons::CHECK, palette().SUCCESS)
        } else {
            (icons::MINUS, palette().TEXT_MUTED)
        };
        ui.label(RichText::new(icons::with_icon(icon, format!("{passed} passed"))).color(color));
    }
    if !facts.checks_complete {
        drawn = true;
        ui.label(muted("The list of checks is incomplete"));
    }
    drawn
}

/// `#12 ✓ +2`: the newest pull request's number and its glyph, then how many more the thread
/// links. The glyph class also has a word, in the accessible name and the hover; merged reads
/// `merged` outright. With more than one link the hover lists them (`rows`, at most what the
/// core listed), in a scrolling tooltip that stays open under the pointer.
pub fn pull_request_badge(ui: &mut Ui, badge: PullRequestBadge, rows: &[HoverRow]) {
    let (icon, color) = glyph_style(badge.glyph);
    let mut text = match badge.glyph {
        PrGlyph::Merged => format!("#{} merged", badge.number),
        _ => format!("#{} {icon}", badge.number),
    };
    let mut label = format!("Pull request #{}: {}", badge.number, badge.glyph.word());
    if badge.more > 0 {
        text.push_str(&format!(" +{}", badge.more));
        label.push_str(&format!(", and {} more", badge.more));
    }
    let response = ui.add(
        egui::Label::new(RichText::new(text).size(FONT_SMALL).color(color)).sense(Sense::hover()),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &label));
    if badge.more == 0 {
        response.on_hover_text(label);
        return;
    }
    response.on_hover_ui(|ui| hover_list(ui, rows, badge.more));
}

/// The most the hover list shows before it scrolls.
const HOVER_LIST_HEIGHT: f32 = 240.0;

fn hover_list(ui: &mut Ui, rows: &[HoverRow], more: u32) {
    let listed = u32::try_from(rows.len().saturating_sub(1)).unwrap_or(u32::MAX);
    let beyond = more.saturating_sub(listed);
    egui::ScrollArea::vertical()
        .id_salt("pull-request-hover")
        .max_height(HOVER_LIST_HEIGHT)
        .auto_shrink([true, true])
        .show(ui, |ui| {
            for row in rows {
                if row.auto {
                    ui.label(auto_hover_text(ui, row));
                } else {
                    ui.label(format!("{} · {} · {}", row.label, row.state, row.origin));
                }
            }
            if beyond > 0 {
                ui.label(muted(format!("and {beyond} more")));
            }
        });
}

/// An automatic row of the hover: one label of three colours, so that it wraps in a narrow
/// window and `auto` and where the link came from are never pushed out of view.
fn auto_hover_text(ui: &Ui, row: &HoverRow) -> egui::text::LayoutJob {
    let body = egui::TextStyle::Body.resolve(ui.style());
    let small = egui::FontId::proportional(FONT_SMALL);
    let mut job = egui::text::LayoutJob::default();
    let mut add = |text: String, font: &egui::FontId, color: Color32| {
        job.append(&text, 0.0, egui::TextFormat::simple(font.clone(), color));
    };
    add(
        format!("{} · {} ", row.label, row.state),
        &body,
        ui.visuals().text_color(),
    );
    add(
        icons::with_icon(icons::SPARKLE, row.origin),
        &body,
        palette().INFO,
    );
    add(
        " gh pr create in this thread".to_owned(),
        &small,
        palette().TEXT_MUTED,
    );
    job
}

pub const LINK_LABEL: &str = "Link PR";
pub const IGNORE_LABEL: &str = "Ignore";

/// The row of a pull request the core linked from this call by itself: `Linked owner/repo#N`,
/// the `auto` mark and "Unlink" (named "Unlink {label}"). Returns whether Unlink was pressed.
/// The label is built from the parsed key, never the tool output's own text.
pub fn linked_notice(ui: &mut Ui, label: &str, word: &str, enabled: bool) -> bool {
    ui.label(
        RichText::new(icons::with_icon(icons::LINK, format!("Linked {label}")))
            .color(palette().INFO),
    );
    ui.label(auto_mark(word).size(FONT_SMALL))
        .on_hover_text(AUTO_LINK_NOTE);
    let unlink = ui.add_enabled(enabled, ghost(muted(UNLINK_LABEL)));
    unlink.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Button,
            enabled,
            format!("{UNLINK_LABEL} {label}"),
        )
    });
    unlink.clicked()
}

/// What was pressed on a suggested pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateChoice {
    Link,
    Ignore,
}

/// A suggested pull request: its `owner/repo#number`, "Link PR" (named "Link PR {label}") and
/// "Ignore". The label is built from the parsed key, never the tool output's own text.
pub fn candidate_offer(ui: &mut Ui, label: &str, enabled: bool) -> Option<CandidateChoice> {
    let mut choice = None;
    ui.label(label);
    let link = ui.add_enabled(
        enabled,
        ghost(RichText::new(LINK_LABEL).color(palette().ACCENT)),
    );
    link.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, enabled, format!("{LINK_LABEL} {label}"))
    });
    if link.clicked() {
        choice = Some(CandidateChoice::Link);
    }
    let ignore = ui.add_enabled(enabled, ghost(muted(IGNORE_LABEL)));
    if ignore.clicked() {
        choice = Some(CandidateChoice::Ignore);
    }
    choice
}

pub const INPUT_LABEL: &str = "Pull request (URL or owner/repo#N)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkDialogAction {
    Link(String),
    Close,
}

/// What the dialog says about the typed locator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reading {
    /// Nothing typed yet.
    Empty,
    /// Text that the core reads when it is sent: the core decides whether it names a pull
    /// request, and says why not.
    Unchecked,
}

impl Reading {
    /// The reading of text nobody parses here.
    #[must_use]
    pub fn unchecked(input: &str) -> Self {
        if input.trim().is_empty() {
            Self::Empty
        } else {
            Self::Unchecked
        }
    }
}

/// The "Link PR…" dialog. `ready` says the thread can be linked now; `note` is a line under
/// the field (the core's answer, or why the dialog waits) in its colour.
pub fn link_dialog_view(
    ctx: &egui::Context,
    input: &mut String,
    reading: &Reading,
    ready: bool,
    note: Option<(&str, Color32)>,
) -> Option<LinkDialogAction> {
    let mut action = None;
    let modal = egui::Modal::new(egui::Id::unique("pull-request-link-dialog"))
        .backdrop_color(palette().OVERLAY)
        .frame(surface_frame(palette().SURFACE_RAISED))
        .show(ctx, |ui| {
            // The Web is a phone's width as often as not: the dialog takes the window's width,
            // and the address is typed in the edit sheet (a text edit takes no focus there).
            let web = crate::core_client::web_shell::is_web(ctx);
            ui.set_width(if web {
                ctx.viewport_rect().width() - SP_4 * 4.0
            } else {
                (ctx.viewport_rect().width() * 0.5).min(PROVIDER_MODAL_MAX_WIDTH) - SP_4 * 4.0
            });
            ui.spacing_mut().item_spacing = egui::vec2(SP_2, SP_2);
            ui.label(h3("Link pull request"));
            ui.label(muted(INPUT_LABEL));
            let mut submitted = false;
            if web {
                crate::core_client::web_shell::edit_through_sheet(
                    ui,
                    "pull-request-link-url",
                    "Link pull request",
                    "https://github.com/owner/repo/pull/123",
                    input,
                );
            } else {
                let edit = ui.add(
                    egui::TextEdit::singleline(input)
                        .hint_text("https://github.com/owner/repo/pull/123")
                        .desired_width(f32::INFINITY),
                );
                edit.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::TextInput, true, INPUT_LABEL)
                });
                if !edit.has_focus() && input.is_empty() {
                    edit.request_focus();
                }
                submitted =
                    edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            }
            if let Some((note, color)) = note {
                ui.colored_label(color, note);
            }
            let ready = ready && matches!(reading, Reading::Unchecked);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let link = ui
                    .add_enabled_ui(ready, |ui| primary_button(ui, "Link"))
                    .inner;
                if (link.clicked() || submitted) && ready {
                    action = Some(LinkDialogAction::Link(input.trim().to_owned()));
                }
                if ui.add(ghost("Cancel")).clicked() {
                    action = Some(LinkDialogAction::Close);
                }
            });
        });
    if action.is_none() && modal.should_close() {
        action = Some(LinkDialogAction::Close);
    }
    action
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestinationDialogAction {
    Move,
    Cancel,
}

pub const MOVE_LABEL: &str = "Move here";

/// The confirmation before auto fix moves to this thread from the one that has it, named
/// `previous_label` (its title, or its ID when unknown).
pub fn destination_dialog_view(
    ctx: &egui::Context,
    previous_label: &str,
) -> Option<DestinationDialogAction> {
    let mut action = None;
    let modal = egui::Modal::new(egui::Id::unique("pull-request-destination-dialog"))
        .backdrop_color(palette().OVERLAY)
        .frame(surface_frame(palette().SURFACE_RAISED))
        .show(ctx, |ui| {
            ui.set_width(
                (ctx.viewport_rect().width() * 0.5).min(PROVIDER_MODAL_MAX_WIDTH) - SP_4 * 4.0,
            );
            ui.spacing_mut().item_spacing = egui::vec2(SP_2, SP_2);
            ui.label(h3("Move auto fix here?"));
            ui.label(format!(
                "This pull request's CI failures go to \u{201c}{previous_label}\u{201d}. Turning \
                 auto fix on here sends them to this thread instead."
            ));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if primary_button(ui, MOVE_LABEL).clicked() {
                    action = Some(DestinationDialogAction::Move);
                }
                if ui.add(ghost("Cancel")).clicked() {
                    action = Some(DestinationDialogAction::Cancel);
                }
            });
        });
    if action.is_none() && modal.should_close() {
        action = Some(DestinationDialogAction::Cancel);
    }
    action
}

#[cfg(test)]
mod tests;
