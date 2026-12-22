//! Verdict lines the final Reviewers registered for a merge's head declared in their current
//! completed outputs (#1948).
//!
//! The harness only extracts them from this process's registered `RunRegistry` entries; it never
//! reads conversation history, agent-written text, saved children, pending admissions or restored
//! endpoints. The item records what those Reviewers declared for the exact repository, pull
//! request and head the command pins; it is not a GitHub review decision, a CI result, permission
//! or a proof of the goal or safety.

use serde::Serialize;

use super::run_verification::{head_sha, pull_request_number, repo_digest};
use crate::output_attachments::{
    self, MAX_ATTACHMENTS, MAX_OUTPUT_BYTES, MAX_TOTAL_BYTES, OutputKind,
};
use crate::{ReviewBasis, RunId};

const RESERVED: &str = "EVORCH_PR_REVIEW_";
const PREFIX: &str = "EVORCH_PR_REVIEW_V1";
const SOURCE: &str = "harness extraction of the verdict lines in the current completed outputs of the final Reviewers registered under this run's parent for the repository, pull request and head this command merges; the role and verdict are each Reviewer's own declaration, not a GitHub review decision, a CI result, permission or a proof of the goal or safety";
const MAX_REPO_BYTES: usize = 256;

/// The declared review role of one verdict line. Never inferred from a C1 flag or a round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeclaredRole {
    Primary,
    PrimaryWithB,
    B,
}

impl DeclaredRole {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "PRIMARY" => Some(Self::Primary),
            "PRIMARY_WITH_B" => Some(Self::PrimaryWithB),
            "B" => Some(Self::B),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "PRIMARY",
            Self::PrimaryWithB => "PRIMARY_WITH_B",
            Self::B => "B",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Approve,
    RequestChanges,
}

impl Verdict {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "APPROVE" => Some(Self::Approve),
            "REQUEST_CHANGES" => Some(Self::RequestChanges),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "APPROVE",
            Self::RequestChanges => "REQUEST_CHANGES",
        }
    }
}

/// The repository, pull request and head a merge pins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) repo: [u8; 32],
    pub(crate) number: u64,
    pub(crate) head: [u8; 20],
}

/// One line that satisfied the grammar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedLine {
    pub(crate) repo: String,
    pub(crate) repo_digest: [u8; 32],
    pub(crate) number: u64,
    pub(crate) head: [u8; 20],
    pub(crate) declared: DeclaredRole,
    pub(crate) verdict: Verdict,
}

fn repo_parts(value: &str) -> Option<[u8; 32]> {
    if value.len() > MAX_REPO_BYTES {
        return None;
    }
    let (owner, name) = value.split_once('/')?;
    if name.contains('/') {
        return None;
    }
    let valid = |part: &str| {
        part.starts_with(|c: char| c.is_ascii_alphanumeric())
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    (valid(owner) && valid(name))
        .then(|| repo_digest(value))
        .flatten()
}
fn hex(bytes: &[u8; 20]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `text[start..end]` is a top-level standalone Markdown paragraph: a depth-0
/// `Paragraph` whose source range is exactly the line. Quoted, fenced, indented and listed lines
/// are not, and the rendered text is never reconstructed.
fn is_top_level_paragraph(text: &str, start: usize, end: usize) -> bool {
    use pulldown_cmark::{Event, Parser, Tag};
    let mut depth = 0usize;
    for (event, range) in Parser::new(text).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0
                    && matches!(tag, Tag::Paragraph)
                    && range.start == start
                    && range.end == end
                {
                    return true;
                }
                depth += 1;
            }
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// Reads the verdict line of one Reviewer output. `None` for anything that is not exactly one
/// independent top-level paragraph on the last line with one reserved prefix in the whole text.
pub(crate) fn parse(text: &str) -> Option<ParsedLine> {
    let normalized = if text.contains('\r') {
        let replaced = text.replace("\r\n", "\n");
        if replaced.contains('\r') {
            return None;
        }
        replaced
    } else {
        text.to_owned()
    };
    let body = normalized.strip_suffix('\n').unwrap_or(&normalized);
    if body.matches(RESERVED).count() != 1 {
        return None;
    }
    let start = body.rfind('\n').map_or(0, |index| index + 1);
    // A verdict line after other content needs a blank line before it.
    if start > 0 && !body[..start].ends_with("\n\n") {
        return None;
    }
    if !is_top_level_paragraph(body, start, body.len()) {
        return None;
    }
    let mut tokens = body[start..].split(' ');
    let prefix = tokens.next()?;
    let repo = tokens.next()?;
    let number = tokens.next()?;
    let head = tokens.next()?;
    let declared = tokens.next()?;
    let verdict = tokens.next()?;
    if tokens.next().is_some() || prefix != PREFIX {
        return None;
    }
    Some(ParsedLine {
        repo: repo.to_owned(),
        repo_digest: repo_parts(repo)?,
        number: pull_request_number(number)?,
        head: head_sha(head)?,
        declared: DeclaredRole::parse(declared)?,
        verdict: Verdict::parse(verdict)?,
    })
}

/// One registered Reviewer's current completed output, read under the registry lock.
#[derive(Debug, Clone)]
pub(crate) struct FinalReviewSource {
    pub(crate) reviewer: RunId,
    pub(crate) worker: RunId,
    pub(crate) basis: ReviewBasis,
    pub(crate) kind: OutputKind,
    pub(crate) generation: u64,
    pub(crate) output: String,
}

/// What the merge run's parent and fixed thread were when the candidates were collected.
pub(crate) struct FinalReviewCandidates {
    pub(crate) parent: RunId,
    pub(crate) thread: String,
    pub(crate) sources: Vec<FinalReviewSource>,
}

/// The `context.evorch_final_reviews` item: fixed keys, IDs and declared values extracted in
/// code. No output body, finding or log is included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct FinalReviews {
    source: &'static str,
    repo: String,
    pull_request: u64,
    head_sha: String,
    pub(crate) reviews: Vec<FinalReviewItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct FinalReviewItem {
    worker: String,
    pub(crate) reviewer: String,
    declared: &'static str,
    pub(crate) verdict: &'static str,
}

/// What the presented item was built from, kept for the review's duration so an approval is
/// voided when the sources change. Never the output body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FinalReviewsWatch {
    pub(crate) parent: RunId,
    pub(crate) thread: String,
    pub(crate) target: Target,
    pub(crate) reviews: Vec<WatchedReview>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WatchedReview {
    pub(crate) worker: RunId,
    pub(crate) reviewer: RunId,
    pub(crate) basis: ReviewBasis,
    pub(crate) declared: DeclaredRole,
    pub(crate) verdict: Verdict,
    pub(crate) kind: OutputKind,
    pub(crate) generation: u64,
    pub(crate) output_ref: String,
}

/// The presented item and the comparison value of the set it came from.
#[derive(Debug, Clone)]
pub(crate) struct FinalReviewsSet {
    pub(crate) item: FinalReviews,
    pub(crate) watch: FinalReviewsWatch,
}

/// Selects the presented set from the collected candidates. `None` omits the item: a candidate
/// whose line cannot be read leaves the target unknown, and an empty, conflicting or B-only
/// matching set is never presented as an approval.
pub(crate) fn select(
    parent: RunId,
    thread: &str,
    target: &Target,
    sources: Vec<FinalReviewSource>,
) -> Option<FinalReviewsSet> {
    let mut parsed = Vec::with_capacity(sources.len());
    for source in sources {
        let line = parse(&source.output)?;
        parsed.push((source, line));
    }
    let mut matching: Vec<_> = parsed
        .into_iter()
        .filter(|(_, line)| {
            line.repo_digest == target.repo
                && line.number == target.number
                && line.head == target.head
        })
        .collect();
    if matching.is_empty() {
        return None;
    }
    if matching
        .iter()
        .any(|(_, line)| line.verdict == Verdict::RequestChanges)
    {
        matching.retain(|(_, line)| line.verdict == Verdict::RequestChanges);
    } else {
        let basis = &matching[0].0.basis;
        if matching.iter().any(|(source, _)| &source.basis != basis) {
            return None;
        }
        if !matching
            .iter()
            .any(|(_, line)| !matches!(line.declared, DeclaredRole::B))
        {
            return None;
        }
    }
    matching.sort_by_key(|(source, _)| (source.reviewer, source.worker));
    let repo = matching[0].1.repo.clone();
    let head_sha = hex(&target.head);
    let reviews = matching
        .iter()
        .map(|(source, line)| FinalReviewItem {
            worker: source.worker.to_string(),
            reviewer: source.reviewer.to_string(),
            declared: line.declared.as_str(),
            verdict: line.verdict.as_str(),
        })
        .collect();
    let watch = FinalReviewsWatch {
        parent,
        thread: thread.to_owned(),
        target: *target,
        reviews: matching
            .iter()
            .map(|(source, line)| WatchedReview {
                worker: source.worker,
                reviewer: source.reviewer,
                basis: source.basis.clone(),
                declared: line.declared,
                verdict: line.verdict,
                kind: source.kind,
                generation: source.generation,
                output_ref: output_attachments::output_ref(
                    source.reviewer,
                    source.kind,
                    &source.output,
                ),
            })
            .collect(),
    };
    Some(FinalReviewsSet {
        item: FinalReviews {
            source: SOURCE,
            repo,
            pull_request: target.number,
            head_sha,
            reviews,
        },
        watch,
    })
}

/// The limits the collector enforces before any line is read.
pub(crate) const CANDIDATE_LIMIT: usize = MAX_ATTACHMENTS;
pub(crate) const OUTPUT_LIMIT: usize = MAX_OUTPUT_BYTES;
pub(crate) const TOTAL_LIMIT: usize = MAX_TOTAL_BYTES;

#[cfg(test)]
pub(crate) fn repo_parts_for_test(value: &str) -> [u8; 32] {
    repo_parts(value).expect("valid repository")
}

#[cfg(test)]
pub(crate) fn head_sha_for_test(value: &str) -> [u8; 20] {
    head_sha(value).expect("valid head")
}

#[cfg(test)]
#[path = "final_reviews_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "final_reviews_gate_tests.rs"]
mod gate_tests;
