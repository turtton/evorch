//! The shared pull request bar, glyph and badge, built from the core's view of a thread.
//!
//! The core decides; this only says it in the embedded workbench's words. Whether the budget
//! is spent is the core's `limit_reached`, never a count compared here.
//!
//! A thread links several pull requests. The core lists them (`links`, newest first) and
//! describes one of them in detail (`focus`): the bar, its controls and the facts below are
//! about the focus, while the sidebar badge, the hover and the Pull requests tab's list are
//! about the list.
use workbench_protocol::namespaces::pull_requests::{
    ChecksVerdict, FactsView, HeadAttribution, LinkOrigin, LinkSummary, LinkView, PullRequestRef,
    PullRequestState, ThreadPullRequest,
};
use workbench_protocol::wire::{Revision, UnixMillis};

use crate::panes::pull_request_widgets::{
    AutoFixControls, AutoFixInput, BarView, CheckRow, CiCounts, FactsRows, HoverRow, LinkChip,
    PrGlyph, PrTab, PullRequestBadge, Verdict, auto_fix_controls_of, checks_pending, ci_words,
    glyph_from, mismatches_of, state_word, statuses_of, verdict_of_labels,
};

const NANOS_PER_MILLI: i64 = 1_000_000;

/// `owner/repo#number`, the label of a pull request everywhere in the interface.
pub(crate) fn label(reference: &PullRequestRef) -> String {
    format!("{}#{}", reference.repository, reference.number)
}

fn nanos(at: UnixMillis) -> i64 {
    i64::try_from(at.get())
        .unwrap_or(i64::MAX)
        .saturating_mul(NANOS_PER_MILLI)
}

/// The words of where a link came from.
pub(crate) const fn origin_word(origin: LinkOrigin) -> &'static str {
    match origin {
        LinkOrigin::Explicit => "manual",
        LinkOrigin::Inherited => "inherited",
        LinkOrigin::Automatic => "auto",
    }
}

/// The link the focus describes.
pub(crate) fn focus_link(view: &ThreadPullRequest) -> Option<&LinkView> {
    let focus = view.focus.as_ref()?;
    view.links
        .iter()
        .map(|summary| &summary.link)
        .find(|link| link.link_revision == focus.link_revision)
}

/// The revision of the link the focus describes.
pub(crate) fn focus_revision(view: &ThreadPullRequest) -> Option<Revision> {
    view.focus.as_ref().map(|focus| focus.link_revision)
}

fn facts(view: &ThreadPullRequest) -> Option<&FactsView> {
    view.focus.as_ref()?.snapshot.as_ref()?.facts.as_ref()
}

fn fetch_failed(view: &ThreadPullRequest) -> bool {
    view.focus
        .as_ref()
        .and_then(|focus| focus.snapshot.as_ref())
        .is_some_and(|snapshot| snapshot.last_failure.is_some())
}

fn rows(facts: &FactsView) -> Vec<CheckRow<'_>> {
    facts
        .checks
        .iter()
        .map(|check| CheckRow {
            name: &check.name,
            status: &check.status,
            conclusion: check.conclusion.as_deref(),
        })
        .collect()
}

pub(crate) fn glyph(view: &ThreadPullRequest) -> Option<PrGlyph> {
    let facts = facts(view);
    let verdict = facts.map_or(Verdict::Unknown, |f| {
        verdict_of_labels(&rows(f), f.checks_complete)
    });
    glyph_from(
        focus_link(view).is_some(),
        facts.map(|f| f.state),
        fetch_failed(view),
        verdict,
    )
}

pub(crate) fn ci(view: &ThreadPullRequest) -> String {
    let counts = facts(view).map(|facts| {
        let rows = rows(facts);
        CiCounts::of(
            facts.state == PullRequestState::Open,
            verdict_of_labels(&rows, facts.checks_complete),
            &rows,
        )
    });
    ci_words(counts, fetch_failed(view))
}

fn verdict_of(checks: Option<ChecksVerdict>) -> Verdict {
    match checks {
        None | Some(ChecksVerdict::Unknown) => Verdict::Unknown,
        Some(ChecksVerdict::Pending) => Verdict::Pending,
        Some(ChecksVerdict::Failing) => Verdict::Failing,
        Some(ChecksVerdict::Passing) => Verdict::Passing,
        Some(ChecksVerdict::Unsettled) => Verdict::Unsettled,
    }
}

/// The glyph class of one listed pull request, from what the core summarized of it.
pub(crate) fn summary_glyph(summary: &LinkSummary) -> Option<PrGlyph> {
    glyph_from(
        true,
        summary.state,
        summary.fetch_failed,
        verdict_of(summary.checks),
    )
}

/// The sidebar badge: the newest link, and how many more the thread has (those the core
/// listed after it and those it left out).
pub(crate) fn badge(view: &ThreadPullRequest) -> Option<PullRequestBadge> {
    let newest = view.links.first()?;
    let more = view.links.len() - 1;
    Some(PullRequestBadge {
        number: newest.link.pull_request.number,
        glyph: summary_glyph(newest)?,
        more: u32::try_from(more)
            .unwrap_or(u32::MAX)
            .saturating_add(view.omitted_links),
    })
}

/// The lines of the badge's hover: every listed link, newest first. The links the core left
/// out are counted by the badge and are not listed.
pub(crate) fn hover_rows(view: &ThreadPullRequest) -> Vec<HoverRow> {
    view.links
        .iter()
        .map(|summary| HoverRow {
            label: label(&summary.link.pull_request),
            state: state_words(summary).0,
            origin: origin_word(summary.link.origin),
            auto: summary.link.origin == LinkOrigin::Automatic,
        })
        .collect()
}

/// The state of a listed pull request in words, and what is to be said besides it. The word
/// comes from the state the core stored, never from the glyph: a glyph reads `unknown` for a
/// pull request that was not fetched and for an open one whose checks are unknown alike.
fn state_words(summary: &LinkSummary) -> (String, Option<&'static str>) {
    match summary.state {
        Some(state) => (
            state_word(state).to_owned(),
            (state == PullRequestState::Open && summary.fetch_failed).then_some("Fetch failed"),
        ),
        None if summary.fetch_failed => ("Not fetched".to_owned(), None),
        None => ("Waiting for the first fetch".to_owned(), None),
    }
}

/// One row of the Pull requests tab's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TabRow {
    pub revision: Revision,
    /// `owner/repo#number`.
    pub label: String,
    pub title: Option<String>,
    /// `Open`, `Merged`, `Closed`, or why there is no state yet.
    pub state: String,
    /// Said beside the state of an open pull request whose last fetch failed.
    pub note: Option<&'static str>,
    /// For an open pull request that was fetched: the glyph and `CI passing`, `CI unknown`, …
    pub ci: Option<(PrGlyph, String)>,
    pub origin: &'static str,
    pub auto: bool,
    pub unreadable: bool,
}

/// The rows of the tab's list, newest first.
pub(crate) fn tab_rows(view: &ThreadPullRequest) -> Vec<TabRow> {
    view.links
        .iter()
        .map(|summary| {
            let (state, note) = state_words(summary);
            let ci = (summary.state == Some(PullRequestState::Open))
                .then(|| summary_glyph(summary))
                .flatten()
                .map(|glyph| (glyph, format!("CI {}", glyph.word())));
            TabRow {
                revision: summary.link.link_revision,
                label: label(&summary.link.pull_request),
                title: summary.title.clone(),
                state,
                note,
                ci,
                origin: origin_word(summary.link.origin),
                auto: summary.link.origin == LinkOrigin::Automatic,
                unreadable: summary.unreadable,
            }
        })
        .collect()
}

/// The chips of the bar's switch. A merged or closed pull request shows its state; an open
/// one shows its CI glyph only when it is the newest or the one shown, so a long row of chips
/// stays a row of numbers.
fn chips(view: &ThreadPullRequest) -> Vec<LinkChip> {
    let shown = focus_revision(view);
    view.links
        .iter()
        .enumerate()
        .map(|(index, summary)| {
            let glyph = match summary.state {
                None => None,
                Some(PullRequestState::Open) => (index == 0
                    || shown == Some(summary.link.link_revision))
                .then(|| summary_glyph(summary))
                .flatten(),
                Some(_) => summary_glyph(summary),
            };
            LinkChip {
                revision: summary.link.link_revision.get(),
                number: summary.link.pull_request.number,
                label: label(&summary.link.pull_request),
                glyph,
                auto: (summary.link.origin == LinkOrigin::Automatic)
                    .then(|| origin_word(summary.link.origin)),
            }
        })
        .collect()
}

/// The auto fix controls; `None` without a link or the core's auto fix view. What the
/// protocol does not carry (the head notice, a stopped or paused thread) reads as absent.
pub(crate) fn controls(view: &ThreadPullRequest, now_ns: i64) -> Option<AutoFixControls> {
    let focus = view.focus.as_ref()?;
    let link = focus_link(view)?;
    let auto = focus.auto_fix.as_ref()?;
    let facts = facts(view);
    let open = facts.is_some_and(|facts| facts.state == PullRequestState::Open);
    let input = AutoFixInput {
        thread: view.thread.as_str(),
        link_revision: link.link_revision.get(),
        open,
        failing: glyph(view) == Some(PrGlyph::Failing),
        checks_pending: facts.is_none_or(|f| checks_pending(&rows(f), f.checks_complete)),
        enabled: auto.enabled,
        destination: auto.destination.as_ref().map(|thread| thread.as_str()),
        policy_link_revision: auto.link_revision.map(|revision| revision.get()),
        policy_revision: auto.policy_revision.get(),
        used: auto.used,
        reserved: auto.reserved,
        limit: auto.limit,
        limit_reached: auto.limit_reached,
        global_enabled: auto.globally_enabled,
        cooldown_until_ns: auto.cooldown_until.map(nanos),
        stop_reason: auto.stop_reason.as_deref(),
        head_notice: None,
        this_stopped: false,
        suppressed: false,
        head_from_agent: focus.head_attribution == HeadAttribution::Agent,
        head_sha: facts.map(|facts| facts.head_sha.as_str()),
    };
    Some(auto_fix_controls_of(&input, now_ns))
}

pub(crate) struct BarShape {
    pub expanded: bool,
    pub collapsible: bool,
    /// Whether the bar switches between the thread's links (chips and "+"). The Pull requests
    /// tab lists them itself.
    pub switch: bool,
    pub actions_enabled: bool,
    pub now_ns: i64,
    pub tab: PrTab,
}

pub(crate) fn bar_view(view: &ThreadPullRequest, shape: BarShape) -> Option<BarView<'_>> {
    let focus = view.focus.as_ref()?;
    let link = focus_link(view)?;
    let snapshot = focus.snapshot.as_ref();
    let failure = snapshot.and_then(|snapshot| snapshot.last_failure.as_ref());
    let fetched_at_ns = snapshot.and_then(|snapshot| snapshot.fetched_at.map(nanos));
    let facts = facts(view);
    Some(BarView {
        number: Some(link.pull_request.number),
        label: Some(label(&link.pull_request)),
        title: snapshot.and_then(|snapshot| snapshot.title.as_deref()),
        body: snapshot.and_then(|snapshot| snapshot.body.as_deref()),
        tab: shape.tab,
        links: if shape.switch {
            chips(view)
        } else {
            Vec::new()
        },
        switch: shape.switch,
        selected: Some(link.link_revision.get()),
        glyph: glyph(view).unwrap_or(PrGlyph::Unknown),
        ci: ci(view),
        statuses: statuses_of(
            fetched_at_ns,
            failure.map(|failure| (failure.kind.as_str(), failure.message.as_str())),
            shape.now_ns,
        ),
        fetched_at_ns,
        failure_message: failure.map(|failure| failure.message.as_str()),
        facts: facts.map(|facts| FactsRows {
            state: facts.state,
            base_branch: &facts.base_branch,
            head_branch: &facts.head_branch,
            head_sha: &facts.head_sha,
            review: facts.review_decision,
            checks: rows(facts),
            checks_complete: facts.checks_complete,
        }),
        local_head: focus.local_head.as_deref(),
        mismatches: facts.map_or_else(Vec::new, |facts| {
            mismatches_of(
                facts.state == PullRequestState::Open && failure.is_none(),
                &facts.head_branch,
                &facts.head_sha,
                focus.local_head.as_deref(),
            )
        }),
        auto_fix: controls(view, shape.now_ns),
        expanded: shape.expanded,
        collapsible: shape.collapsible,
        now_ns: shape.now_ns,
        actions_enabled: shape.actions_enabled,
    })
}
