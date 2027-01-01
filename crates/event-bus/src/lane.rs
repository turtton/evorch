//! Shared lane vocabulary (ADR 0044 §1, §5, §6).
//!
//! These are the plain data types the lane ledger (`storage`), the runtime tools
//! and the GUI exchange, plus the size limits that make them bounded. Nothing here
//! grants authority: a brief is the lead's agent-authored input and a report is a
//! claim, never a verified completion.
//!
//! Oversized or empty input is reported as a [`LaneValidationError`]; nothing is
//! truncated silently.
#[path = "lane_phase2.rs"]
mod phase2;
pub use phase2::*;

use std::fmt;

use serde::{Deserialize, Serialize};

/// Largest summary of one report, in UTF-8 bytes (not characters).
pub const LANE_SUMMARY_MAX_BYTES: usize = 3072;
/// Largest report as a whole: its serialized JSON form (`LaneReport` as stored and
/// returned, escapes and structure included), not the sum of its texts.
pub const LANE_REPORT_MAX_BYTES: usize = 4096;
/// Most artifact references one report carries.
pub const LANE_ARTIFACT_REFS_MAX: usize = 8;
/// Most question references one report carries.
pub const LANE_QUESTION_REFS_MAX: usize = 8;
/// Largest single artifact or question reference, in UTF-8 bytes.
pub const LANE_REF_MAX_BYTES: usize = 256;
/// Largest reason code, in UTF-8 bytes.
pub const LANE_REASON_CODE_MAX_BYTES: usize = 64;
/// Largest objective of a brief, in UTF-8 bytes.
pub const LANE_OBJECTIVE_MAX_BYTES: usize = 4096;
/// Inputs can carry longer evidence context than the brief's authored output lists.
/// This separate budget is measured in UTF-8 bytes.
pub const LANE_BRIEF_INPUT_MAX_BYTES: usize = 4096;
/// Keeps authored output lists bounded independently of evidence context.
pub const LANE_BRIEF_ITEM_MAX_BYTES: usize = 1024;
/// Most entries one list of a brief carries.
pub const LANE_BRIEF_ITEMS_MAX: usize = 32;
/// Largest branch or worktree declaration, in UTF-8 bytes.
pub const LANE_WORKSPACE_FIELD_MAX_BYTES: usize = 512;
/// Largest workspace note, in UTF-8 bytes.
pub const LANE_WORKSPACE_NOTES_MAX_BYTES: usize = 1024;
/// Largest workspace declaration, serialized. Keeps one `lane_list` entry far below the
/// page budget however many characters the JSON has to escape.
pub const LANE_WORKSPACE_MAX_BYTES: usize = 4096;
/// Largest brief as a whole, serialized.
pub const LANE_BRIEF_MAX_BYTES: usize = 16 * 1024;
/// Most entries one `lane_list` page returns.
pub const LANE_LIST_PAGE_MAX: usize = 20;
/// Largest serialized `lane_list` page, in bytes. A page that would pass it ends
/// early (at least one entry is always returned) and continues through its cursor.
pub const LANE_LIST_PAGE_MAX_BYTES: usize = 16 * 1024;

/// Who the lane reports to (ADR 0044 §1). Detached lanes have no lead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LanePolicy {
    /// Managed by its lead, which receives milestones and the closing report.
    Attached,
    /// Managed by its lead, which receives the closing report only.
    Summary,
    /// Independent: the lead's management ended (or never started).
    Detached,
}

impl LanePolicy {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Attached => "attached",
            Self::Summary => "summary",
            Self::Detached => "detached",
        }
    }

    #[must_use]
    pub fn parse(label: &str) -> Option<Self> {
        [Self::Attached, Self::Summary, Self::Detached]
            .into_iter()
            .find(|policy| policy.as_str() == label)
    }

    /// Whether a lead manages the lane under this policy.
    #[must_use]
    pub const fn is_managed(self) -> bool {
        !matches!(self, Self::Detached)
    }
}

/// What a report says about the lane (ADR 0044 §6). `Ready` is a claim, not a
/// verified completion, and is unrelated to a run's `Done` or a goal's completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneStatus {
    Working,
    Waiting,
    Blocked,
    Ready,
    Failed,
}

impl LaneStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Blocked => "blocked",
            Self::Ready => "ready",
            Self::Failed => "failed",
        }
    }

    #[must_use]
    pub fn parse(label: &str) -> Option<Self> {
        [
            Self::Working,
            Self::Waiting,
            Self::Blocked,
            Self::Ready,
            Self::Failed,
        ]
        .into_iter()
        .find(|status| status.as_str() == label)
    }
}

/// Who produced a report. The runtime sets it; the model cannot choose it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneReportProducer {
    LaneAgent,
    Harness,
}

impl LaneReportProducer {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LaneAgent => "lane_agent",
            Self::Harness => "harness",
        }
    }

    #[must_use]
    pub fn parse(label: &str) -> Option<Self> {
        [Self::LaneAgent, Self::Harness]
            .into_iter()
            .find(|producer| producer.as_str() == label)
    }
}

/// The immutable execution scope the runtime gives a lane root (ADR 0044 §3).
/// It is set by the runtime, stored once, and never changed by a model argument,
/// a policy change or a detach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneScope {
    /// A lane root: it cannot open lanes of its own.
    Lane,
}

impl LaneScope {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lane => "lane",
        }
    }

    #[must_use]
    pub fn parse(label: &str) -> Option<Self> {
        (label == Self::Lane.as_str()).then_some(Self::Lane)
    }

    /// Whether a root with this scope may open lanes. Always `false`.
    #[must_use]
    pub const fn can_open_lanes(self) -> bool {
        false
    }
}

/// What an input of a brief refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneInputKind {
    Description,
    Thread,
    Message,
    Artifact,
}

/// One input of a brief: a description or a reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneInput {
    pub kind: LaneInputKind,
    pub value: String,
}

/// The branch and worktree a lane declares (ADR 0044 §14). A declaration only: it
/// reserves nothing, excludes nothing and widens no permission.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneWorkspaceDeclaration {
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

/// The first input of a lane (ADR 0044 §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneBrief {
    /// Explicit evidence requirements. Free-form criteria never imply PR tracking.
    #[serde(default)]
    pub verification_requirements: LaneVerificationRequirements,
    pub objective: String,
    pub inputs: Vec<LaneInput>,
    pub deliverables: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub constraints: Vec<String>,
    #[serde(default)]
    pub workspace: LaneWorkspaceDeclaration,
    /// The lane's policy. When a stored brief is read this is the lane's current
    /// policy, not the one it was created with.
    pub report_policy: LanePolicy,
}

/// Harness-enforced evidence requirements, independent of the Reviewer verdict.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneVerificationRequirements {
    #[serde(default)]
    pub pull_request: bool,
}

/// A typed artifact reference of a lane report. It is a claim: storing, validating or showing
/// it opens, stats, fetches and runs nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LaneArtifactRef {
    /// A stored artifact: `artifact-` and 32 hex digits.
    Artifact { id: String },
    /// A pull request: `owner/name` and a number in `1..=u32::MAX`.
    PullRequest { repo: String, number: u64 },
    /// A file path as the lane wrote it.
    Path { path: String },
    /// An `http://` or `https://` address.
    Url { url: String },
}

/// One stored artifact reference: a typed one, or the plain string an earlier build stored and
/// that is read and written back byte for byte (never produced by this build).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LaneReportArtifactRef {
    Typed(LaneArtifactRef),
    Text(String),
}

impl LaneReportArtifactRef {
    /// The reference as one line of text, for consumers that take strings: the stored text, the
    /// artifact id, `owner/name#N`, or the path or URL.
    #[must_use]
    pub fn display_text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Typed(LaneArtifactRef::Artifact { id }) => id.clone(),
            Self::Typed(LaneArtifactRef::PullRequest { repo, number }) => {
                format!("{repo}#{number}")
            }
            Self::Typed(LaneArtifactRef::Path { path }) => path.clone(),
            Self::Typed(LaneArtifactRef::Url { url }) => url.clone(),
        }
    }

    /// The text a SHA-256 check may treat as a file path: a plain stored string or a `path`
    /// reference. URLs, artifacts and pull requests are never files here.
    #[must_use]
    pub fn verification_path(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Typed(LaneArtifactRef::Path { path }) => Some(path),
            Self::Typed(_) => None,
        }
    }
}

impl From<LaneArtifactRef> for LaneReportArtifactRef {
    fn from(typed: LaneArtifactRef) -> Self {
        Self::Typed(typed)
    }
}

impl LaneArtifactRef {
    /// Every text of the reference, for the secret guard.
    fn texts(&self) -> Vec<&str> {
        match self {
            Self::Artifact { id } => vec![id],
            Self::PullRequest { repo, .. } => vec![repo],
            Self::Path { path } => vec![path],
            Self::Url { url } => vec![url],
        }
    }

    /// Checks the fields of one reference.
    ///
    /// # Errors
    /// The text is empty or too long, or the identifier or address is malformed.
    pub fn validate(&self) -> Result<(), LaneValidationError> {
        let invalid = |reason: &'static str| {
            LaneValidationError::new("artifact_refs", LaneValidationKind::Invalid(reason))
        };
        for text in self.texts() {
            required_text("artifact_refs", text, LANE_REF_MAX_BYTES)?;
        }
        match self {
            Self::Artifact { id } => {
                let valid = id.strip_prefix("artifact-").is_some_and(|hex| {
                    hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
                });
                if !valid {
                    return Err(invalid("artifact id must be artifact- and 32 hex digits"));
                }
            }
            Self::PullRequest { repo, number } => {
                if !(1..=u64::from(u32::MAX)).contains(number) {
                    return Err(invalid("pull request number must be 1 to 4294967295"));
                }
                if !is_repository(repo) {
                    return Err(invalid("pull request repo must be owner/name"));
                }
            }
            Self::Path { .. } => {}
            Self::Url { url } => {
                let rest = ["http://", "https://"].iter().find_map(|scheme| {
                    url.get(..scheme.len())
                        .filter(|head| head.eq_ignore_ascii_case(scheme))
                        .map(|_| &url[scheme.len()..])
                });
                match rest {
                    Some(rest)
                        if !rest.is_empty()
                            && !rest.chars().any(|c| c.is_whitespace() || c.is_control()) => {}
                    _ => return Err(invalid("url must be http:// or https:// without spaces")),
                }
            }
        }
        Ok(())
    }
}

/// `owner/name` with the characters GitHub allows, as written (no trimming, no case folding).
fn is_repository(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    let owner_ok = !owner.is_empty()
        && owner.len() <= 39
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let name_ok = !name.is_empty()
        && name.len() <= 100
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    owner_ok && name_ok
}

/// A report as the runtime accepts it: everything but the identity and sequence the
/// ledger assigns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneReportInput {
    #[serde(default)]
    pub artifact_revision: Option<ArtifactRevision>,
    /// Runtime-held failure episode, not regenerated for every report.
    #[serde(default)]
    pub failure_episode: Option<String>,
    pub status: LaneStatus,
    pub summary: String,
    #[serde(default)]
    pub artifact_refs: Vec<LaneArtifactRef>,
    #[serde(default)]
    pub needs_human: bool,
    #[serde(default)]
    pub question_refs: Vec<String>,
    #[serde(default)]
    pub reason_code: Option<String>,
    pub producer: LaneReportProducer,
}

/// One stored report (ADR 0044 §6). Immutable once appended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneReport {
    #[serde(default)]
    pub artifact_revision: Option<ArtifactRevision>,
    #[serde(default)]
    pub failure_episode: Option<String>,
    pub lane_id: String,
    /// Assigned by the ledger: 1, 2, 3, … per lane, never reused.
    pub report_seq: u64,
    pub status: LaneStatus,
    pub summary: String,
    pub artifact_refs: Vec<LaneReportArtifactRef>,
    pub needs_human: bool,
    pub question_refs: Vec<String>,
    pub reason_code: Option<String>,
    pub producer: LaneReportProducer,
    /// The management revision the lane had when the report was appended.
    pub management_revision: u64,
    /// The brief revision the lane had when the report was appended.
    pub brief_revision: u64,
    pub created_at_ns: i64,
}

/// What was wrong with a field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneValidationKind {
    /// Required and empty.
    Empty,
    /// More bytes than allowed.
    TooLarge { max: usize, actual: usize },
    /// More entries than allowed.
    TooMany { max: usize, actual: usize },
    /// Not acceptable, for the stated reason.
    Invalid(&'static str),
}

/// An input the lane ledger refuses. Carries the field name and limit only, never
/// the offending text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneValidationError {
    pub field: &'static str,
    pub kind: LaneValidationKind,
}

impl LaneValidationError {
    #[must_use]
    pub const fn new(field: &'static str, kind: LaneValidationKind) -> Self {
        Self { field, kind }
    }
}

impl fmt::Display for LaneValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            LaneValidationKind::Empty => write!(formatter, "{} must not be empty", self.field),
            LaneValidationKind::TooLarge { max, actual } if self.field == "inputs" => {
                write!(
                    formatter,
                    "{} is {actual} bytes; at most {max} are allowed\nKeep one lane focused; split larger work across lanes or provide details via a file.",
                    self.field
                )
            }
            LaneValidationKind::TooLarge { max, actual } => write!(
                formatter,
                "{} is {actual} bytes; at most {max} are allowed",
                self.field
            ),
            LaneValidationKind::TooMany { max, actual } => write!(
                formatter,
                "{} has {actual} entries; at most {max} are allowed",
                self.field
            ),
            LaneValidationKind::Invalid(reason) => write!(formatter, "{}: {reason}", self.field),
        }
    }
}

impl std::error::Error for LaneValidationError {}

fn required_text(field: &'static str, text: &str, max: usize) -> Result<(), LaneValidationError> {
    if text.trim().is_empty() {
        return Err(LaneValidationError::new(field, LaneValidationKind::Empty));
    }
    bounded_text(field, text, max)
}

fn bounded_text(field: &'static str, text: &str, max: usize) -> Result<(), LaneValidationError> {
    if text.len() > max {
        return Err(LaneValidationError::new(
            field,
            LaneValidationKind::TooLarge {
                max,
                actual: text.len(),
            },
        ));
    }
    Ok(())
}

fn optional_text(
    field: &'static str,
    text: Option<&String>,
    max: usize,
) -> Result<(), LaneValidationError> {
    text.map_or(Ok(()), |text| required_text(field, text, max))
}

fn text_list(
    field: &'static str,
    list: &[String],
    max_items: usize,
    max_bytes: usize,
) -> Result<(), LaneValidationError> {
    if list.len() > max_items {
        return Err(LaneValidationError::new(
            field,
            LaneValidationKind::TooMany {
                max: max_items,
                actual: list.len(),
            },
        ));
    }
    list.iter()
        .try_for_each(|item| required_text(field, item, max_bytes))
}

impl LaneReportInput {
    /// Checks the report against the size limits (summary at most
    /// [`LANE_SUMMARY_MAX_BYTES`] UTF-8 bytes, 8 artifact references, at most
    /// [`LANE_REPORT_MAX_BYTES`] bytes serialized in all). Nothing is cut: an oversized
    /// report is refused so the producer can shorten it.
    ///
    /// # Errors
    /// Returns the first field that is empty, too large or has too many entries.
    pub fn validate(&self) -> Result<(), LaneValidationError> {
        if self
            .artifact_revision
            .as_ref()
            .is_some_and(|revision| revision.fingerprint().is_none())
        {
            return Err(LaneValidationError::new(
                "artifact_revision",
                LaneValidationKind::Invalid("requires full commit SHA or SHA-256"),
            ));
        }
        if let Some(episode) = &self.failure_episode {
            required_text("failure_episode", episode, 256)?;
        }
        required_text("summary", &self.summary, LANE_SUMMARY_MAX_BYTES)?;
        if self.artifact_refs.len() > LANE_ARTIFACT_REFS_MAX {
            return Err(LaneValidationError::new(
                "artifact_refs",
                LaneValidationKind::TooMany {
                    max: LANE_ARTIFACT_REFS_MAX,
                    actual: self.artifact_refs.len(),
                },
            ));
        }
        self.artifact_refs
            .iter()
            .try_for_each(LaneArtifactRef::validate)?;
        text_list(
            "question_refs",
            &self.question_refs,
            LANE_QUESTION_REFS_MAX,
            LANE_REF_MAX_BYTES,
        )?;
        if let Some(code) = &self.reason_code {
            required_text("reason_code", code, LANE_REASON_CODE_MAX_BYTES)?;
            if code.chars().any(char::is_whitespace) {
                return Err(LaneValidationError::new(
                    "reason_code",
                    LaneValidationKind::Invalid("must not contain whitespace"),
                ));
            }
        }
        // The report body alone must already fit; `LaneReport::validate_size` checks the
        // stored form with its identity and counters.
        let total = serde_json::to_string(self).map_or(usize::MAX, |json| json.len());
        if total > LANE_REPORT_MAX_BYTES {
            return Err(LaneValidationError::new(
                "report",
                LaneValidationKind::TooLarge {
                    max: LANE_REPORT_MAX_BYTES,
                    actual: total,
                },
            ));
        }
        Ok(())
    }

    /// Every free-text field, for the secret guard: `(field, text)`.
    #[must_use]
    pub fn guarded_texts(&self) -> Vec<(&'static str, &str)> {
        let mut texts = vec![("summary", self.summary.as_str())];
        texts.extend(
            self.failure_episode
                .as_deref()
                .map(|s| ("failure_episode", s)),
        );
        texts.extend(
            self.artifact_refs
                .iter()
                .flat_map(LaneArtifactRef::texts)
                .map(|text| ("artifact_refs", text)),
        );
        texts.extend(
            self.question_refs
                .iter()
                .map(|text| ("question_refs", text.as_str())),
        );
        texts.extend(
            self.reason_code
                .as_deref()
                .map(|text| ("reason_code", text)),
        );
        texts
    }
}

impl LaneReport {
    /// Checks the report as it is stored and returned: its serialized form, escapes,
    /// structure, identity and counters included, is at most 4 KiB.
    ///
    /// # Errors
    /// `TooLarge` for the field `report`.
    pub fn validate_size(&self) -> Result<(), LaneValidationError> {
        let total = serde_json::to_string(self).map_or(usize::MAX, |json| json.len());
        if total > LANE_REPORT_MAX_BYTES {
            return Err(LaneValidationError::new(
                "report",
                LaneValidationKind::TooLarge {
                    max: LANE_REPORT_MAX_BYTES,
                    actual: total,
                },
            ));
        }
        Ok(())
    }
}

impl LaneBrief {
    /// Checks the brief: an objective and at least one acceptance criterion are
    /// required, the other lists may be explicitly empty, and every part is bounded.
    ///
    /// # Errors
    /// Returns the first field that is empty, too large or has too many entries.
    pub fn validate(&self) -> Result<(), LaneValidationError> {
        required_text("objective", &self.objective, LANE_OBJECTIVE_MAX_BYTES)?;
        if self.acceptance_criteria.is_empty() {
            return Err(LaneValidationError::new(
                "acceptance_criteria",
                LaneValidationKind::Empty,
            ));
        }
        for (field, list) in [
            ("deliverables", &self.deliverables),
            ("acceptance_criteria", &self.acceptance_criteria),
            ("constraints", &self.constraints),
        ] {
            text_list(field, list, LANE_BRIEF_ITEMS_MAX, LANE_BRIEF_ITEM_MAX_BYTES)?;
        }
        if self.inputs.len() > LANE_BRIEF_ITEMS_MAX {
            return Err(LaneValidationError::new(
                "inputs",
                LaneValidationKind::TooMany {
                    max: LANE_BRIEF_ITEMS_MAX,
                    actual: self.inputs.len(),
                },
            ));
        }
        self.inputs.iter().try_for_each(|input| {
            required_text("inputs", &input.value, LANE_BRIEF_INPUT_MAX_BYTES)
        })?;
        optional_text(
            "workspace.branch",
            self.workspace.branch.as_ref(),
            LANE_WORKSPACE_FIELD_MAX_BYTES,
        )?;
        optional_text(
            "workspace.worktree",
            self.workspace.worktree.as_ref(),
            LANE_WORKSPACE_FIELD_MAX_BYTES,
        )?;
        optional_text(
            "workspace.notes",
            self.workspace.notes.as_ref(),
            LANE_WORKSPACE_NOTES_MAX_BYTES,
        )?;
        let workspace =
            serde_json::to_string(&self.workspace).map_or(usize::MAX, |json| json.len());
        if workspace > LANE_WORKSPACE_MAX_BYTES {
            return Err(LaneValidationError::new(
                "workspace",
                LaneValidationKind::TooLarge {
                    max: LANE_WORKSPACE_MAX_BYTES,
                    actual: workspace,
                },
            ));
        }
        let total = serde_json::to_string(self).map_or(usize::MAX, |json| json.len());
        if total > LANE_BRIEF_MAX_BYTES {
            return Err(LaneValidationError::new(
                "brief",
                LaneValidationKind::TooLarge {
                    max: LANE_BRIEF_MAX_BYTES,
                    actual: total,
                },
            ));
        }
        Ok(())
    }

    /// Every free-text field, for the secret guard: `(field, text)`.
    #[must_use]
    pub fn guarded_texts(&self) -> Vec<(&'static str, &str)> {
        let mut texts = vec![("objective", self.objective.as_str())];
        texts.extend(
            self.inputs
                .iter()
                .map(|input| ("inputs", input.value.as_str())),
        );
        for (field, list) in [
            ("deliverables", &self.deliverables),
            ("acceptance_criteria", &self.acceptance_criteria),
            ("constraints", &self.constraints),
        ] {
            texts.extend(list.iter().map(|text| (field, text.as_str())));
        }
        texts.extend(
            self.workspace
                .branch
                .as_deref()
                .map(|text| ("workspace.branch", text)),
        );
        texts.extend(
            self.workspace
                .worktree
                .as_deref()
                .map(|text| ("workspace.worktree", text)),
        );
        texts.extend(
            self.workspace
                .notes
                .as_deref()
                .map(|text| ("workspace.notes", text)),
        );
        texts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> LaneReportInput {
        LaneReportInput {
            artifact_revision: None,
            failure_episode: None,
            status: LaneStatus::Working,
            summary: "step done".into(),
            artifact_refs: vec![],
            needs_human: false,
            question_refs: vec![],
            reason_code: None,
            producer: LaneReportProducer::LaneAgent,
        }
    }

    const ARTIFACT: &str = "artifact-0123456789abcdef0123456789ABCDEF";

    fn path(path: &str) -> LaneArtifactRef {
        LaneArtifactRef::Path { path: path.into() }
    }

    fn brief() -> LaneBrief {
        LaneBrief {
            verification_requirements: Default::default(),
            objective: "ship it".into(),
            inputs: vec![],
            deliverables: vec![],
            acceptance_criteria: vec!["it works".into()],
            constraints: vec![],
            workspace: LaneWorkspaceDeclaration::default(),
            report_policy: LanePolicy::Attached,
        }
    }

    #[test]
    fn report_limits_are_errors_not_truncation() {
        // Given: reports one step past each limit.
        let mut long_summary = report();
        long_summary.summary = "x".repeat(LANE_SUMMARY_MAX_BYTES + 1);
        let mut many_refs = report();
        many_refs.artifact_refs = vec![path("a"); LANE_ARTIFACT_REFS_MAX + 1];
        let mut whole = report();
        whole.summary = "x".repeat(LANE_SUMMARY_MAX_BYTES);
        whole.artifact_refs = vec![path(&"y".repeat(LANE_REF_MAX_BYTES)); LANE_ARTIFACT_REFS_MAX];
        whole.question_refs = vec!["q".repeat(LANE_REF_MAX_BYTES); LANE_QUESTION_REFS_MAX];

        // Then: each is refused with the field that overflowed.
        assert_eq!(long_summary.validate().unwrap_err().field, "summary");
        assert!(matches!(
            many_refs.validate().unwrap_err().kind,
            LaneValidationKind::TooMany { max: 8, actual: 9 }
        ));
        let error = whole.validate().unwrap_err();
        assert_eq!(error.field, "report");
        assert!(matches!(
            error.kind,
            LaneValidationKind::TooLarge {
                max: LANE_REPORT_MAX_BYTES,
                ..
            }
        ));

        // And: the limits themselves are accepted.
        let mut at_limit = report();
        at_limit.summary = "x".repeat(LANE_SUMMARY_MAX_BYTES);
        at_limit.artifact_refs = vec![path("y"); LANE_ARTIFACT_REFS_MAX];
        assert_eq!(at_limit.validate(), Ok(()));
    }

    #[test]
    fn each_artifact_ref_kind_round_trips_as_json_and_a_stored_string_is_text() {
        for (typed, json) in [
            (
                LaneArtifactRef::Artifact {
                    id: ARTIFACT.into(),
                },
                format!(r#"{{"kind":"artifact","id":"{ARTIFACT}"}}"#),
            ),
            (
                LaneArtifactRef::PullRequest {
                    repo: "turtton/evorch".into(),
                    number: 1930,
                },
                r#"{"kind":"pull_request","repo":"turtton/evorch","number":1930}"#.into(),
            ),
            (
                path("out/report.html"),
                r#"{"kind":"path","path":"out/report.html"}"#.into(),
            ),
            (
                LaneArtifactRef::Url {
                    url: "https://example.test/a".into(),
                },
                r#"{"kind":"url","url":"https://example.test/a"}"#.into(),
            ),
        ] {
            assert_eq!(serde_json::to_string(&typed).unwrap(), json);
            assert_eq!(
                serde_json::from_str::<LaneArtifactRef>(&json).unwrap(),
                typed
            );
            let stored: LaneReportArtifactRef = serde_json::from_str(&json).unwrap();
            assert_eq!(stored, LaneReportArtifactRef::Typed(typed));
            assert_eq!(serde_json::to_string(&stored).unwrap(), json);
        }
        // An earlier build's plain string is read as text and written back byte for byte.
        let old = r#"["artifact:one","https://example.test/pull/1"]"#;
        let stored: Vec<LaneReportArtifactRef> = serde_json::from_str(old).unwrap();
        assert_eq!(
            stored,
            vec![
                LaneReportArtifactRef::Text("artifact:one".into()),
                LaneReportArtifactRef::Text("https://example.test/pull/1".into()),
            ]
        );
        assert_eq!(serde_json::to_string(&stored).unwrap(), old);
    }

    #[test]
    fn an_artifact_ref_that_is_not_one_of_the_four_kinds_does_not_decode() {
        // Writing takes typed references only.
        for bad in [
            r#""plain string""#,
            r#"{"kind":"video","url":"https://example.test"}"#,
            r#"{"kind":"path","path":"a","extra":1}"#,
            r#"{"kind":"pull_request","repo":"o/n","number":"7"}"#,
            r#"{"kind":"pull_request","repo":"o/n"}"#,
        ] {
            assert!(
                serde_json::from_str::<LaneArtifactRef>(bad).is_err(),
                "{bad}"
            );
        }
        // Reading stored references has no catch-all for an unknown kind or a bad number.
        for bad in [
            r#"{"kind":"video","url":"https://example.test"}"#,
            r#"{"kind":"pull_request","repo":"o/n","number":"7"}"#,
            r#"{"kind":"path","path":"a","extra":1}"#,
            "7",
        ] {
            assert!(
                serde_json::from_str::<LaneReportArtifactRef>(bad).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn each_artifact_ref_violation_is_refused_on_the_artifact_refs_field() {
        let pr = |repo: &str, number: u64| LaneArtifactRef::PullRequest {
            repo: repo.into(),
            number,
        };
        let url = |url: &str| LaneArtifactRef::Url { url: url.into() };
        let bad = [
            LaneArtifactRef::Artifact {
                id: "artifact-123".into(),
            },
            LaneArtifactRef::Artifact {
                id: format!("artifact-{}", "g".repeat(32)),
            },
            pr("turtton/evorch", 0),
            pr("turtton/evorch", u64::from(u32::MAX) + 1),
            pr("no-slash", 1),
            pr(" turtton/evorch", 1),
            pr("turtton/evorch ", 1),
            pr("a/b/c", 1),
            pr("o/..", 1),
            pr(&format!("{}/n", "o".repeat(40)), 1),
            url("ftp://example.test/a"),
            url("https://"),
            url("https://exa mple.test"),
            url("https://example.test/\u{7}"),
            path(""),
            path("  "),
            path(&"p".repeat(LANE_REF_MAX_BYTES + 1)),
        ];
        for typed in bad {
            let mut input = report();
            input.artifact_refs = vec![typed.clone()];
            let error = input.validate().unwrap_err();
            assert_eq!(error.field, "artifact_refs", "{typed:?}");
        }
        let good = [
            LaneArtifactRef::Artifact {
                id: ARTIFACT.into(),
            },
            pr("turtton/evorch", 1),
            pr("Turtton/Evorch.rs", u64::from(u32::MAX)),
            url("HTTPS://example.test/a?b=c#d"),
            url("http://127.0.0.1:8080/x"),
            path("relative/out.bin"),
            path(&"p".repeat(LANE_REF_MAX_BYTES)),
        ];
        for typed in good {
            let mut input = report();
            input.artifact_refs = vec![typed.clone()];
            assert_eq!(input.validate(), Ok(()), "{typed:?}");
        }
    }

    #[test]
    fn display_text_and_the_verification_path_follow_the_kind() {
        let text = |s: &str| LaneReportArtifactRef::Text(s.into());
        let typed = |t: LaneArtifactRef| LaneReportArtifactRef::Typed(t);
        let artifact = typed(LaneArtifactRef::Artifact {
            id: ARTIFACT.into(),
        });
        let pr = typed(LaneArtifactRef::PullRequest {
            repo: "o/n".into(),
            number: 7,
        });
        let url = typed(LaneArtifactRef::Url {
            url: "https://example.test".into(),
        });
        assert_eq!(text("legacy").display_text(), "legacy");
        assert_eq!(artifact.display_text(), ARTIFACT);
        assert_eq!(pr.display_text(), "o/n#7");
        assert_eq!(typed(path("p")).display_text(), "p");
        assert_eq!(url.display_text(), "https://example.test");
        assert_eq!(text("legacy").verification_path(), Some("legacy"));
        assert_eq!(typed(path("p")).verification_path(), Some("p"));
        for not_a_file in [artifact, pr, url] {
            assert_eq!(not_a_file.verification_path(), None);
        }
    }

    #[test]
    fn every_artifact_ref_text_reaches_the_secret_guard() {
        let mut input = report();
        input.artifact_refs = vec![
            path("a"),
            LaneArtifactRef::PullRequest {
                repo: "o/n".into(),
                number: 7,
            },
        ];
        let guarded: Vec<_> = input
            .guarded_texts()
            .into_iter()
            .filter(|(field, _)| *field == "artifact_refs")
            .collect();
        assert_eq!(
            guarded,
            vec![("artifact_refs", "a"), ("artifact_refs", "o/n")]
        );
    }

    #[test]
    fn summary_limit_counts_utf8_bytes_not_characters() {
        let mut input = report();
        // 513 characters, 1,025 bytes.
        input.summary = "é".repeat(512) + "a";
        assert_eq!(input.validate(), Ok(()));

        let full = "あ".repeat(LANE_SUMMARY_MAX_BYTES / 3);
        assert_eq!(full.len(), LANE_SUMMARY_MAX_BYTES);
        input.summary = full.clone();
        assert_eq!(input.validate(), Ok(()));

        input.summary = full + "a";
        let error = input.validate().unwrap_err();
        assert_eq!(error.field, "summary");
        assert_eq!(
            error.kind,
            LaneValidationKind::TooLarge {
                max: LANE_SUMMARY_MAX_BYTES,
                actual: LANE_SUMMARY_MAX_BYTES + 1,
            }
        );
        assert_eq!(
            error.to_string(),
            "summary is 3073 bytes; at most 3072 are allowed"
        );
    }

    #[test]
    fn the_report_limit_counts_the_serialized_report_not_the_sum_of_its_texts() {
        // Given: texts that each fit and sum to 3,712 bytes, below the 4 KiB sum.
        let mut sum_fits = report();
        sum_fits.summary = "x".repeat(1024);
        sum_fits.artifact_refs = vec![path(&"y".repeat(232)); LANE_ARTIFACT_REFS_MAX];
        sum_fits.question_refs = vec!["q".repeat(LANE_REF_MAX_BYTES); 3];
        let texts: usize = sum_fits.summary.len()
            + sum_fits
                .guarded_texts()
                .iter()
                .filter(|(field, _)| *field != "summary")
                .map(|(_, text)| text.len())
                .sum::<usize>();
        assert!(texts < LANE_REPORT_MAX_BYTES);
        // Then: the report body alone still fits, but the report as stored and returned
        // (with its identity and counters) is over 4 KiB, so that form is refused.
        assert_eq!(sum_fits.validate(), Ok(()));

        // And: escapes count. 1,024 quotes are 2,048 bytes once serialized.
        let mut escaped = report();
        escaped.summary = "\"".repeat(1024);
        escaped.question_refs = vec!["\"".repeat(LANE_REF_MAX_BYTES); 4];
        assert!(
            escaped
                .guarded_texts()
                .iter()
                .map(|(_, t)| t.len())
                .sum::<usize>()
                < LANE_REPORT_MAX_BYTES
        );
        assert_eq!(escaped.validate().unwrap_err().field, "report");

        // And: the stored form, with its identity and counters, is checked too.
        let stored = |summary: String| LaneReport {
            artifact_revision: None,
            failure_episode: None,
            lane_id: "lane".into(),
            report_seq: 1,
            status: LaneStatus::Working,
            summary,
            artifact_refs: vec![],
            needs_human: false,
            question_refs: vec![],
            reason_code: None,
            producer: LaneReportProducer::LaneAgent,
            management_revision: 1,
            brief_revision: 1,
            created_at_ns: 1,
        };
        assert_eq!(stored("s".into()).validate_size(), Ok(()));
        let mut big = stored(sum_fits.summary.clone());
        big.artifact_refs = sum_fits
            .artifact_refs
            .iter()
            .cloned()
            .map(LaneReportArtifactRef::Typed)
            .collect();
        big.question_refs = sum_fits.question_refs.clone();
        assert_eq!(big.validate_size().unwrap_err().field, "report");
    }

    #[test]
    fn a_workspace_that_escapes_to_a_large_form_is_refused() {
        let mut brief = brief();
        brief.workspace = LaneWorkspaceDeclaration {
            branch: Some("\u{1}".repeat(LANE_WORKSPACE_FIELD_MAX_BYTES)),
            worktree: Some("\u{1}".repeat(LANE_WORKSPACE_FIELD_MAX_BYTES)),
            notes: None,
        };
        let error = brief.validate().unwrap_err();
        assert_eq!(error.field, "workspace");
    }

    #[test]
    fn report_requires_a_summary_and_a_plain_reason_code() {
        let mut empty = report();
        empty.summary = "  ".into();
        assert_eq!(
            empty.validate().unwrap_err().kind,
            LaneValidationKind::Empty
        );
        let mut spaced = report();
        spaced.reason_code = Some("two words".into());
        assert_eq!(spaced.validate().unwrap_err().field, "reason_code");
    }

    #[test]
    fn brief_needs_objective_and_criteria_but_allows_empty_lists() {
        assert_eq!(brief().validate(), Ok(()));
        let mut no_objective = brief();
        no_objective.objective = String::new();
        assert_eq!(no_objective.validate().unwrap_err().field, "objective");
        let mut no_criteria = brief();
        no_criteria.acceptance_criteria.clear();
        assert_eq!(
            no_criteria.validate().unwrap_err().field,
            "acceptance_criteria"
        );
        let mut too_many = brief();
        too_many.constraints = vec!["c".into(); LANE_BRIEF_ITEMS_MAX + 1];
        assert!(matches!(
            too_many.validate().unwrap_err().kind,
            LaneValidationKind::TooMany { .. }
        ));
    }

    #[test]
    fn brief_objective_accepts_4096_bytes_and_refuses_4097() {
        for exact in ["x".repeat(4096), "あ".repeat(1365) + "a"] {
            assert_eq!(exact.len(), LANE_OBJECTIVE_MAX_BYTES);
            let mut brief = brief();
            brief.objective = exact;
            assert_eq!(brief.validate(), Ok(()));

            brief.objective.push('a');
            let error = brief.validate().unwrap_err();
            assert_eq!(error.field, "objective");
            assert_eq!(
                error.kind,
                LaneValidationKind::TooLarge {
                    max: LANE_OBJECTIVE_MAX_BYTES,
                    actual: LANE_OBJECTIVE_MAX_BYTES + 1,
                }
            );
        }
    }

    #[test]
    fn brief_input_accepts_4096_bytes_and_refuses_4097_with_guidance() {
        let mut brief = brief();
        brief.inputs = vec![LaneInput {
            kind: LaneInputKind::Description,
            value: "x".repeat(LANE_BRIEF_INPUT_MAX_BYTES),
        }];
        assert_eq!(brief.validate(), Ok(()));

        brief.inputs[0].value.push('x');
        let error = brief.validate().unwrap_err();
        assert_eq!(error.field, "inputs");
        assert!(matches!(
            error.kind,
            LaneValidationKind::TooLarge { max, actual }
                if max == LANE_BRIEF_INPUT_MAX_BYTES && actual == LANE_BRIEF_INPUT_MAX_BYTES + 1
        ));
        assert_eq!(
            error.to_string(),
            "inputs is 4097 bytes; at most 4096 are allowed\nKeep one lane focused; split larger work across lanes or provide details via a file."
        );
    }

    #[test]
    fn brief_as_a_whole_is_bounded() {
        let mut brief = brief();
        brief.deliverables = vec!["d".repeat(LANE_BRIEF_ITEM_MAX_BYTES); LANE_BRIEF_ITEMS_MAX];
        brief.constraints = vec!["c".repeat(LANE_BRIEF_ITEM_MAX_BYTES); LANE_BRIEF_ITEMS_MAX];
        assert_eq!(brief.validate().unwrap_err().field, "brief");
    }

    #[test]
    fn labels_round_trip() {
        for policy in [
            LanePolicy::Attached,
            LanePolicy::Summary,
            LanePolicy::Detached,
        ] {
            assert_eq!(LanePolicy::parse(policy.as_str()), Some(policy));
        }
        for status in [
            LaneStatus::Working,
            LaneStatus::Waiting,
            LaneStatus::Blocked,
            LaneStatus::Ready,
            LaneStatus::Failed,
        ] {
            assert_eq!(LaneStatus::parse(status.as_str()), Some(status));
        }
        assert!(!LaneScope::Lane.can_open_lanes());
    }
}

/// Immutable provenance of the original question, independent of its responder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionRequester {
    pub run_id: String,
    pub thread_id: String,
    pub root_run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum QuestionResponder {
    User,
    Lead { thread_id: String },
}

/// Bound only after a durable lane-delivery host adapter is installed. The default
/// is deliberately fail-safe: Phase 1b's user routing survives partial rollout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LaneDeliveryBinding {
    #[default]
    Unbound,
    Bound,
}
impl LaneDeliveryBinding {
    pub fn responder(self, policy: LanePolicy, lead: Option<&str>) -> QuestionResponder {
        match (self, policy, lead) {
            // Summary changes how often the lead hears of progress, not who answers
            // a lane root's question (ADR 0044 §7/§8 as revised).
            (Self::Bound, LanePolicy::Attached | LanePolicy::Summary, Some(thread_id)) => {
                QuestionResponder::Lead {
                    thread_id: thread_id.into(),
                }
            }
            _ => QuestionResponder::User,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionRouting {
    pub question_id: String,
    pub lane_id: String,
    pub requester: QuestionRequester,
    pub responder: QuestionResponder,
    pub management_revision: u64,
    pub routing_revision: u64,
    /// The lead explicitly handed the question to the user (`route_to_user`), as
    /// opposed to the user being the responder from the start or by fallback.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub routed_by_lead: bool,
    /// The lead's note for the user, saved with the same write as the route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_note: Option<String>,
}

/// A verifiable immutable artifact identifier, not a report sequence or mutable path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ArtifactRevision {
    CommitSha(String),
    Sha256(String),
}
impl ArtifactRevision {
    pub fn fingerprint(&self) -> Option<String> {
        let (prefix, value, lengths): (&str, &str, &[usize]) = match self {
            Self::CommitSha(v) => ("commit", v, &[40, 64]),
            Self::Sha256(v) => ("sha256", v, &[64]),
        };
        (lengths.contains(&value.len()) && value.bytes().all(|c| c.is_ascii_hexdigit()))
            .then(|| format!("{prefix}:{}", value.to_ascii_lowercase()))
    }
}

/// Why undelivered instructions of a lane were withdrawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WithdrawalCause {
    ManagementChange,
    UpdateClosedLane,
    UpdateEarlierManagement,
}

impl WithdrawalCause {
    /// The serialized name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ManagementChange => "management_change",
            Self::UpdateClosedLane => "update_closed_lane",
            Self::UpdateEarlierManagement => "update_earlier_management",
        }
    }
}

/// Both lead-bound notices and lead answers addressed to the lane use this outbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum LaneNotificationKind {
    /// For a local lead, one per question group and routing revision: `question_id` names
    /// the group's first member. Rows written by earlier builds, and a remote lead's
    /// journal, have one per question.
    Question {
        question_id: String,
        routing_revision: u64,
    },
    Answer {
        question_id: String,
        routing_revision: u64,
    },
    /// Addressed to the current lead after the user answered a question that the lead
    /// had routed to the user. A body-less reference; the answer can be resolved for
    /// informational presentation to the routing lead. The lead is not a recipient
    /// of the question and gains no `user_answers` or trusted-user evidence from it.
    /// This notice never wakes a completed lead by itself.
    UserAnswered {
        question_id: String,
        routing_revision: u64,
    },
    Ready {
        revision: Option<ArtifactRevision>,
        /// The lane's `request_revision` once this report was appended: the value
        /// `lane_close` takes as `expected_request_revision`. A snapshot: later lane
        /// input or a newer report makes it stale.
        request_revision: u64,
    },
    Failed {
        episode: String,
        revision: Option<ArtifactRevision>,
    },
    Closed {
        close_id: String,
    },
    Nudge {
        episode_id: String,
    },
    Milestone,
    Intervention {
        input_id: String,
    },
    /// A lead's supplement or brief revision addressed to the lane. The full text is
    /// an immutable `lane_instructions` row, never the outbox payload; `instruction_seq`
    /// is the lane-local order in which instructions must be presented.
    Instruction {
        instruction_seq: u64,
    },
    /// Addressed to the lane's new lead when a person moved or reattached the lane (one per
    /// management relation). The only kind that carries a bounded copy of the lane's latest
    /// report as it was at hand-over: `report_seq`, `status`, `needs_human` and a truncated
    /// `summary`. It is a notice, never evidence for `lane_close`, never wakes a completed
    /// lead by itself, and never advances the wake guard. The lead reads `lane_list` for the
    /// lane's latest report.
    Handover {
        report_seq: u64,
        status: LaneStatus,
        needs_human: bool,
        summary: String,
    },
    /// Tells a lane's lead that undelivered instructions of the lane were withdrawn; sent by
    /// the lane's thread to the lead's, with no report. It is a notice, never evidence for
    /// `lane_close`, never wakes a completed lead by itself, never advances the wake guard and
    /// leaves nothing that restores a lead.
    InstructionsWithdrawn {
        withdrawn_instructions: u64,
        cause: WithdrawalCause,
        /// The management revision right after the change that withdrew them; for a
        /// collection at an update, the lane's revision when they were collected.
        change_revision: u64,
    },
}

impl LaneNotificationKind {
    /// Kinds that only inform: none of them wakes a completed lead by itself, advances the
    /// wake guard or, received alone, leaves a presentation to restore the lead for.
    #[must_use]
    pub const fn is_passive(&self) -> bool {
        matches!(
            self,
            Self::Handover { .. } | Self::InstructionsWithdrawn { .. }
        )
    }
}

/// References only: input text and full question/report bodies are not duplicated, except
/// the short, bounded hand-over summary of [`LaneNotificationKind::Handover`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneNotification {
    pub notification_id: String,
    pub lane_id: String,
    pub management_revision: u64,
    pub source_thread_id: String,
    pub destination_thread_id: String,
    pub kind: LaneNotificationKind,
    pub report_seq: Option<u64>,
    pub created_at_ns: i64,
}
