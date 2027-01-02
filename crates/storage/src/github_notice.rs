//! GitHub intake polling: the poll state, the body-less notices and the wake budget
//! (migration v132).
//!
//! Only host facts are stored. A notice holds no title, body, comment, author name or URL; the
//! author's login is kept to judge the binding's lists and is never delivered. Every write is
//! fenced by the binding state it was started under ([`GithubExpect`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use crate::github_binding::GithubExpect;
use crate::github_candidate::GithubCandidateOutcome;

/// The most pending notices one binding holds. A full store stops fetching.
pub const GITHUB_PENDING_MAX: usize = 100;
/// The most notices one delivery takes.
pub const GITHUB_CLAIM_MAX: usize = 20;
/// The most claims of one binding in a rolling hour, whatever the configuration says.
pub const GITHUB_WAKES_PER_HOUR_MAX: u32 = 6;
/// The prefix of the host input receipt of an adopted notice.
pub const GITHUB_NOTICE_RECEIPT_PREFIX: &str = "github-notice:";
/// The prefix of an inbox item's ID.
pub const GITHUB_INBOX_PREFIX: &str = "ginb-";
/// The prefix of the host input receipt of a delivered inbox item.
pub const GITHUB_INBOX_RECEIPT_PREFIX: &str = "github-inbox:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GithubItemKind {
    Issue,
    PullRequest,
    Discussion,
}

impl GithubItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::PullRequest => "pull_request",
            Self::Discussion => "discussion",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "issue" => Some(Self::Issue),
            "pull_request" => Some(Self::PullRequest),
            "discussion" => Some(Self::Discussion),
            _ => None,
        }
    }
}

/// The opaque reference of a notice: it names the item of one binding generation.
pub fn github_notice_id(
    binding_key: &str,
    generation: u64,
    repo: &str,
    kind: GithubItemKind,
    number: u32,
) -> String {
    let mut digest = Sha256::new();
    let generation = generation.to_string();
    let number = number.to_string();
    for (index, part) in [binding_key, &generation, repo, kind.as_str(), &number]
        .into_iter()
        .enumerate()
    {
        if index > 0 {
            digest.update([0]);
        }
        digest.update(part.as_bytes());
    }
    let bytes = digest.finalize();
    let hex: String = bytes[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("gnot-{hex}")
}

/// Whether an author is kept from the intake: blocked, ignored, or unknown while something is
/// blocked. `viewer` is who `@me` stands for; `author` carries `[bot]` for a bot. Logins are
/// compared without case.
pub fn github_author_withheld(
    author: Option<&str>,
    ignore: &[String],
    blocked: &[String],
    viewer: Option<&str>,
) -> bool {
    let Some(author) = author else {
        return !blocked.is_empty();
    };
    ignore.iter().chain(blocked).any(|entry| {
        let entry = match entry.as_str() {
            "@me" => viewer,
            other => Some(other),
        };
        entry.is_some_and(|entry| entry.eq_ignore_ascii_case(author))
    })
}

/// How far one repository and kind has been read. A row exists only after the baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubScanRow {
    /// `owner/name` in lower case.
    pub repo: String,
    pub kind: GithubItemKind,
    /// `None` when the repository was empty at the baseline.
    pub cursor: Option<String>,
}

/// A new item found by a round, before it is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubNoticeInput {
    /// `owner/name` in lower case.
    pub repo: String,
    pub kind: GithubItemKind,
    pub number: u32,
    /// RFC 3339.
    pub created_at: Option<String>,
    /// For judging only; never delivered.
    pub author_login: Option<String>,
}

/// A claimed notice: everything that may be delivered about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubNotice {
    pub notice_id: String,
    pub repo: String,
    pub kind: GithubItemKind,
    pub number: u32,
    pub created_at: Option<String>,
}

/// One item of the intake's inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubInboxItem {
    pub item_id: String,
    pub body: GithubInboxBody,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubInboxBody {
    /// The lead's work state of a candidate.
    State {
        candidate_id: String,
        state: GithubCandidateOutcome,
    },
    /// The lead agent's request about a candidate, redacted.
    Instruction { candidate_id: String, text: String },
    /// A host fact: the binding's lead changed, and `lead_set` says whether it has one now.
    RouteChanged { lead_set: bool },
}

/// What a round is planned from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GithubRoundPlan {
    /// Notices of the binding waiting for delivery.
    pub pending: usize,
    /// Where the next round starts among its targets.
    pub rotation: u64,
    /// The targets that have a readable baseline.
    pub scans: Vec<GithubScanRow>,
}

/// Everything one polling round found, committed together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundCommit {
    pub expect: GithubExpect,
    pub intake_thread: String,
    pub scans: Vec<GithubScanRow>,
    pub notices: Vec<GithubNoticeInput>,
    pub rotation: u64,
    pub now_ns: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubRoundOutcome {
    Committed {
        round_seq: u64,
        inserted: usize,
    },
    /// The binding or its thread is no longer what the round started under: nothing was
    /// written.
    Stale,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRoundTx {
    pub outcome: GithubRoundOutcome,
    pub diagnostics: Vec<GithubRowDiagnostic>,
}

/// Damaged rows a transaction repaired or removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRowDiagnostic {
    pub code: &'static str,
    /// `None` for a row whose binding cannot be read.
    pub binding: Option<String>,
    pub rows: usize,
}

impl GithubRowDiagnostic {
    /// A row was repaired or removed.
    pub const QUARANTINED: &'static str = "github_row_quarantined";
    /// A scan position was lost: items created in the gap are not noticed.
    pub const SYNC_INCOMPLETE: &'static str = "github_sync_incomplete";
    /// A candidate row that cannot be read was retired.
    pub const CANDIDATE_SET_ASIDE: &'static str = "github_candidate_set_aside";
    /// A route row that cannot be read was replaced under a new revision.
    pub const ROUTE_REPLACED: &'static str = "github_route_row_replaced";
    /// An inbox row that cannot be read was removed.
    pub const INBOX_QUARANTINED: &'static str = "github_inbox_row_quarantined";
    /// A candidate budget that cannot be read: nothing is reserved until an intervention.
    pub const CANDIDATE_BUDGET_UNREADABLE: &'static str = "github_candidate_budget_unreadable";
    /// A comment ledger row was repaired: an unreadable state or time, or an attempt another
    /// core left unsettled.
    pub const COMMENT_ROW_REPAIRED: &'static str = "github_comment_row_repaired";

    /// The binding and the row count, as text for a diagnostic event.
    pub fn detail(&self) -> String {
        format!(
            "binding={} rows={}",
            self.binding.as_deref().unwrap_or("unattributed"),
            self.rows
        )
    }
}

/// The epoch of the account `@me` stood for when a delivery was judged. The claim and adoption
/// transactions compare it again: a viewer resolved in between makes the work stale.
#[derive(Debug, Clone)]
pub struct ViewerFence {
    current: Arc<AtomicU64>,
    expected: u64,
}

impl ViewerFence {
    pub fn new(current: Arc<AtomicU64>, expected: u64) -> Self {
        Self { current, expected }
    }

    pub fn expected(&self) -> u64 {
        self.expected
    }

    pub fn holds(&self) -> bool {
        self.current.load(Ordering::SeqCst) == self.expected
    }
}

/// A request to take the pending notices of a binding for one live intake run.
#[derive(Debug, Clone)]
pub struct ClaimRequest {
    pub expect: GithubExpect,
    pub intake_thread: String,
    pub run_id: String,
    pub repos: Vec<String>,
    pub ignore: Vec<String>,
    pub blocked: Vec<String>,
    /// Who `@me` stands for, when it is known.
    pub viewer_login: Option<String>,
    /// Present when the lists name `@me`.
    pub viewer_fence: Option<ViewerFence>,
    pub wakes_per_hour: u32,
    pub now_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubClaimOutcome {
    /// A wake slot was used for these. They stay pending until adoption.
    Claimed {
        claim_id: String,
        /// The polling round the notices use; `None` for a claim without notices.
        round_seq: Option<u64>,
        notices: Vec<GithubNotice>,
        inbox: Vec<GithubInboxItem>,
    },
    Empty,
    /// `@me` is listed and this process has not resolved it yet.
    Held,
    /// This polling round has already been delivered.
    RoundSpent,
    WakeCap {
        next_free_at_ns: i64,
    },
    Stale,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubClaimTx {
    pub outcome: GithubClaimOutcome,
    pub diagnostics: Vec<GithubRowDiagnostic>,
}

/// What one live intake root is about to adopt.
#[derive(Debug, Clone)]
pub struct GithubNoticeClaim {
    pub expect: GithubExpect,
    pub intake_thread: String,
    pub run_id: String,
    /// `Some` exactly when there are notices.
    pub round_seq: Option<u64>,
    pub viewer_fence: Option<ViewerFence>,
    pub notices: Vec<GithubNotice>,
    pub inbox: Vec<GithubInboxItem>,
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: lists naming a login, a bot and `@me`
    // When: authors are judged, with and without a resolved viewer
    // Then: listed and unknown authors are withheld as the lists say; case is ignored
    #[test]
    fn authors_are_withheld_by_the_lists() {
        let list = |entries: &[&str]| entries.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>();
        let ignore = list(&["@me", "dependabot[bot]"]);
        let blocked = list(&["Mallory"]);
        let judged = |author, viewer| github_author_withheld(author, &ignore, &blocked, viewer);

        assert!(judged(Some("mallory"), Some("me")));
        assert!(judged(Some("Dependabot[bot]"), Some("me")));
        assert!(judged(Some("Me"), Some("me")));
        assert!(judged(None, Some("me")));
        assert!(!judged(Some("dependabot"), Some("me")));
        assert!(!judged(Some("alice"), Some("me")));
        assert!(!judged(Some("me"), None));
        assert!(!github_author_withheld(None, &ignore, &[], Some("me")));
    }

    // Given: notices that differ in one part of their identity
    // Then: every part changes the ID, and parts cannot run into each other
    #[test]
    fn notice_ids_name_one_item_of_one_generation() {
        let id = |key, generation, repo, kind, number| {
            github_notice_id(key, generation, repo, kind, number)
        };
        let base = id("a", 1, "o/r", GithubItemKind::Issue, 2);
        assert_eq!(base, id("a", 1, "o/r", GithubItemKind::Issue, 2));
        assert!(base.starts_with("gnot-") && base.len() == 37);
        for other in [
            id("b", 1, "o/r", GithubItemKind::Issue, 2),
            id("a", 2, "o/r", GithubItemKind::Issue, 2),
            id("a", 1, "o/s", GithubItemKind::Issue, 2),
            id("a", 1, "o/r", GithubItemKind::Discussion, 2),
            id("a", 1, "o/r", GithubItemKind::Issue, 3),
            id("a1", 1, "o/r", GithubItemKind::Issue, 2),
        ] {
            assert_ne!(base, other);
        }
    }
}
