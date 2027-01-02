//! The ledger of the comments posted as the owner's GitHub account: what an attempt was for,
//! whether it may go out and what came of it. No body, author, title or URL is stored.
//!
//! One permit is the only way a comment goes out. It is recorded before `gh` starts, it counts
//! against the hourly cap whatever becomes of it, and an attempt whose outcome is not known
//! forbids the same text on the same item for good.

use crate::StorageError;
use crate::github_binding::GithubExpect;
use crate::github_notice::{GithubItemKind, GithubRowDiagnostic, ViewerFence};

/// The comments of all bindings together in one window, whatever the settings say.
pub const GITHUB_COMMENT_MAX_PER_HOUR: u32 = 5;
/// The rolling window of the cap.
pub const GITHUB_COMMENT_WINDOW_MS: i64 = 3_600_000;
/// `posted` and `not_sent` rows older than this are removed. `unknown` rows and rows whose
/// target or digest cannot be read are kept.
pub const GITHUB_COMMENT_PRUNE_AFTER_MS: i64 = 86_400_000;

const ATTEMPT_PREFIX: &str = "gcom-";

/// What a comment goes to, in every binding alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentTarget {
    /// `owner/name` in lower case.
    pub repo: String,
    pub kind: GithubItemKind,
    pub number: u32,
}

impl CommentTarget {
    /// Whether the ledger can hold the target and read it back.
    pub fn is_valid(&self) -> bool {
        is_repo(&self.repo) && (1..=i32::MAX.unsigned_abs()).contains(&self.number)
    }
}

/// `owner/name` in lower case.
pub(crate) fn is_repo(repo: &str) -> bool {
    let part = |text: &str, max: usize, extra: &[u8]| {
        (1..=max).contains(&text.len())
            && text.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || extra.contains(&byte)
            })
    };
    repo.split_once('/').is_some_and(|(owner, name)| {
        part(owner, 39, b"-_")
            && !owner.starts_with('-')
            && part(name, 100, b"-_.")
            && !matches!(name, "." | "..")
    })
}

/// The SHA-256 of a body as the ledger holds it.
pub(crate) fn is_body_sha256(digest: &str) -> bool {
    digest.len() == 64 && is_lower_hex(digest)
}

fn is_lower_hex(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// What an attempt became.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentState {
    /// Permitted and not settled: the only one of all bindings in flight.
    Sending,
    Posted,
    /// `gh` was never run.
    NotSent,
    /// It may have been posted.
    Unknown,
}

impl CommentState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sending => "sending",
            Self::Posted => "posted",
            Self::NotSent => "not_sent",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "sending" => Some(Self::Sending),
            "posted" => Some(Self::Posted),
            "not_sent" => Some(Self::NotSent),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// How a `sending` attempt is settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentResult {
    Posted,
    Unknown,
    NotSent,
}

impl CommentResult {
    pub fn state(self) -> CommentState {
        match self {
            Self::Posted => CommentState::Posted,
            Self::Unknown => CommentState::Unknown,
            Self::NotSent => CommentState::NotSent,
        }
    }
}

/// A request to post one comment.
#[derive(Debug, Clone)]
pub struct CommentPermit {
    /// `gcom-` and 32 lower-case hex digits.
    pub attempt_id: String,
    /// The core that sends: a `sending` row of another one is an outcome nobody will learn.
    pub core_epoch: String,
    /// The binding as it was when the item was looked up.
    pub expect: GithubExpect,
    /// Set when `@me` was used to judge the author.
    pub viewer_fence: Option<ViewerFence>,
    pub target: CommentTarget,
    /// The SHA-256 of the body's UTF-8 bytes in lower-case hex.
    pub body_sha256: String,
    /// The owner's limit; never more than [`GITHUB_COMMENT_MAX_PER_HOUR`] is allowed.
    pub cap: u32,
    pub now_ms: i64,
}

impl CommentPermit {
    /// # Errors
    /// Returns an error for a value the ledger could not read back.
    pub fn validate(&self) -> Result<(), StorageError> {
        let attempt = self
            .attempt_id
            .strip_prefix(ATTEMPT_PREFIX)
            .is_some_and(|hex| hex.len() == 32 && is_lower_hex(hex));
        if attempt
            && !self.core_epoch.is_empty()
            && self.target.is_valid()
            && is_body_sha256(&self.body_sha256)
            && self.now_ms >= 0
        {
            Ok(())
        } else {
            Err(StorageError::OutOfRange("github comment permit"))
        }
    }
}

/// What a damaged row stops, as far as it concerns the refused permit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// A row names this target and an unreadable body: every body to it is refused.
    Target,
    /// A row names this body and an unreadable target: it is refused to every target.
    Body,
    /// A row names neither: every comment is refused.
    All,
}

/// What the permit transaction decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermitOutcome {
    /// A `sending` row was written.
    Permitted,
    /// The binding or the viewer is not what the item was judged under.
    NotCurrent,
    Damaged(Scope),
    /// Another attempt is in flight.
    Busy,
    /// The same text on the same item has an unknown outcome.
    Duplicate,
    CapReached,
}

/// A permit decision and the damaged rows it repaired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermitTx {
    pub outcome: PermitOutcome,
    pub diagnostics: Vec<GithubRowDiagnostic>,
}

/// One row of the ledger, column by column: `None` is a value that cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentAttempt {
    pub attempt_id: Option<String>,
    pub binding_key: Option<String>,
    pub target: Option<CommentTarget>,
    pub body_sha256: Option<String>,
    pub state: Option<CommentState>,
    pub core_epoch: Option<String>,
    pub started_at: Option<i64>,
    pub settled_at: Option<i64>,
}
