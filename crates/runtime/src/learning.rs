//! Internal lesson extraction/review submissions and immutable, scoped source snapshots.
//! Tool calls only stage data. The learning pipeline commits it after successful runs.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use providers::{ContentBlock, Message, ToolResultContent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use storage::memory::LessonScope;

use crate::{AgentRunPhase, AgentRuntime, RunConfig, RunId, RunPurpose};

pub const MAX_LESSON_CANDIDATES: usize = 8;
const MAX_CONTENT_BYTES: usize = 2_000;
const MAX_RATIONALE_BYTES: usize = 1_000;
const MAX_EVIDENCE_REFS: usize = 8;
const SOURCE_CHUNK_BYTES: usize = 1_024;
const MAX_SOURCE_PAGE: usize = 4;
const MAX_TOOL_OUTPUT_BYTES: usize = 32_768;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LessonCandidate {
    pub id: String,
    pub content: String,
    pub evidence_refs: Vec<String>,
    pub scope: LessonScope,
    /// What the candidate does; `Add` unless a boundary or manual job proposed a subtraction.
    #[serde(default)]
    pub change: operations::LessonChange,
    /// The lessons a Retire, Replace or Merge consumes, at the revision the extractor read.
    #[serde(default)]
    pub sources: Vec<storage::learning_jobs::LessonSourceRef>,
    /// Why the change is right. Audit text: it is never lesson content.
    #[serde(default)]
    pub reason: String,
    /// The proposal a `file_edit` or `advisory` candidate becomes, as the host computed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<storage::file_proposals::FileProposalDraft>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LessonVerdict {
    Approve,
    Reject,
    RequestUpdate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LessonReview {
    pub candidate_id: String,
    pub verdict: LessonVerdict,
    pub rationale: String,
    pub evidence_refs: Vec<String>,
    /// What shows a user-scope change holds in every project. Required to approve one.
    #[serde(default)]
    pub cross_project_basis: Option<String>,
}

#[derive(Default)]
pub(crate) struct LearningStaging {
    extractions: HashMap<RunId, Extraction>,
    reviews: HashMap<RunId, ReviewStaging>,
}

struct Extraction {
    source_run_id: RunId,
    snapshot: Arc<SourceSnapshot>,
    source_inspected: bool,
    inspected: BTreeSet<String>,
    pages: files::FilePages,
    candidates: Vec<LessonCandidate>,
}

#[derive(Default)]
struct ReviewStaging {
    inspected: BTreeSet<String>,
    pages: files::FilePages,
    listed: BTreeSet<String>,
    submissions: BTreeMap<String, LessonReview>,
}

/// Evidence frozen for an admission and the progress that admission records.
pub(crate) struct FrozenLearning {
    pub(crate) snapshot: Arc<SourceSnapshot>,
    pub(crate) progress: Vec<storage::learning_progress::ProgressWrite>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SourceSnapshot {
    runs: BTreeMap<String, SourceRun>,
    omitted_runs: usize,
    /// The lessons a boundary or manual job may retire, replace or merge. A job without
    /// it can only add lessons.
    #[serde(default)]
    pub(crate) subtraction: Option<operations::SubtractionScope>,
    /// The instruction files a boundary or manual job may propose edits to.
    #[serde(default)]
    pub(crate) files: Option<files::FileScopeSnapshot>,
}

#[derive(Serialize, Deserialize)]
struct SourceRun {
    parent_run_id: Option<String>,
    phase: String,
    revision: u64,
    message_count: usize,
    selected_count: usize,
    // Inclusive ordinal ranges, independent of the visible-block filter.
    selected_ordinals: Vec<[usize; 2]>,
    records: Vec<SourceRecord>,
}

#[derive(Serialize, Deserialize)]
struct SourceRecord {
    ordinal: usize,
    block: usize,
    role: providers::Role,
    content: ContentBlock,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InspectSourceArgs {
    pub run_id: Option<String>,
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_source_limit")]
    pub limit: usize,
    #[serde(default)]
    pub content_offset: usize,
}
fn default_source_limit() -> usize {
    MAX_SOURCE_PAGE
}

#[derive(Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct StackCandidateArgs {
    #[serde(default)]
    pub operation: operations::LessonChange,
    #[serde(default)]
    pub content: String,
    pub evidence_refs: Vec<String>,
    /// Required to add a lesson or to write a replacement body; a Retire takes its source's.
    #[serde(default)]
    pub scope: Option<LessonScope>,
    /// The lessons a Retire, Replace or Merge consumes, as listed by `inspect_lesson_snapshot`.
    #[serde(default)]
    pub source_ids: Vec<String>,
    #[serde(default)]
    pub reason: String,
    /// The handle of the file a `file_edit` or `advisory` is about.
    #[serde(default)]
    pub target: Option<String>,
    /// The paragraph edits of a `file_edit`.
    #[serde(default)]
    pub edits: Vec<files::ParagraphEdit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InspectLessonsArgs {
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_lesson_limit")]
    pub limit: usize,
}
fn default_lesson_limit() -> usize {
    2
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListCandidatesArgs {
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_candidate_limit")]
    pub limit: usize,
}
fn default_candidate_limit() -> usize {
    2
}

impl AgentRuntime {
    /// Successful extraction submissions; final assistant text is never parsed.
    pub fn learning_candidates(&self, extraction: RunId) -> Result<Vec<LessonCandidate>, String> {
        self.require_learning_done(extraction)?;
        let staging = self
            .shared
            .lesson_staging
            .lock()
            .map_err(|error| error.to_string())?;
        Ok(staging
            .extractions
            .get(&extraction)
            .filter(|entry| entry.source_inspected)
            .ok_or("extraction did not inspect a persisted learning source")?
            .candidates
            .clone())
    }

    /// Successful review submissions. Missing candidates have no implicit approval.
    pub fn learning_reviews(&self, reviewer: RunId) -> Result<Vec<LessonReview>, String> {
        self.require_learning_done(reviewer)?;
        let staging = self
            .shared
            .lesson_staging
            .lock()
            .map_err(|error| error.to_string())?;
        Ok(staging
            .reviews
            .get(&reviewer)
            .map(|entry| entry.submissions.values().cloned().collect())
            .unwrap_or_default())
    }

    /// Release temporary evidence snapshots and submissions after pipeline completion/failure.
    pub fn clear_learning_run(&self, run: RunId) {
        let mut staging = self
            .shared
            .lesson_staging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        staging.extractions.remove(&run);
        staging.reviews.remove(&run);
    }

    /// Freeze the evidence of a completed root run when its learning job is admitted,
    /// so a job that runs later (or elsewhere) reads exactly what was admitted.
    pub(crate) fn freeze_run_learning(&self, source: RunId) -> Result<Arc<SourceSnapshot>, String> {
        let store = self
            .shared
            .run_store
            .get()
            .ok_or("persisted run context is required for learning")?;
        let window = store
            .learning_window(&source.to_string(), &[])
            .map_err(|error| error.to_string())?;
        if window.primary_phase != "Done" {
            return Err("learning source must be a successfully completed root run".into());
        }
        Ok(Arc::new(SourceSnapshot::from_window(window)?))
    }

    /// The evidence of a completed root for a Done admission, with what it records as seen.
    /// A root that learning already took from at a boundary offers only what was added since.
    pub(crate) fn freeze_done_learning(
        &self,
        source: RunId,
    ) -> Result<Option<FrozenLearning>, String> {
        let store = self
            .shared
            .run_store
            .get()
            .ok_or("persisted run context is required for learning")?;
        let root = source.to_string();
        let (window, progress) = if store
            .has_learning_progress(&root)
            .map_err(|error| error.to_string())?
        {
            match store
                .boundary_plan(&root, false)
                .map_err(|error| error.to_string())?
            {
                storage::learning_progress::BoundaryPlan::Diff(diff) => {
                    let mut progress = diff.progress;
                    // A Done admission merges: it never lowers what another pass recorded.
                    progress.expected_revision = None;
                    (diff.window, vec![progress])
                }
                _ => return Ok(None),
            }
        } else {
            store
                .learning_window_with_progress(&root, &[])
                .map_err(|error| error.to_string())?
        };
        if window.primary_phase != "Done" {
            return Err("learning source must be a successfully completed root run".into());
        }
        Ok(Some(FrozenLearning {
            snapshot: Arc::new(SourceSnapshot::from_window(window)?),
            progress,
        }))
    }

    /// Captured before the completed conversation can accept another turn: the goal's
    /// evidence with what admitting it records as seen.
    pub(crate) fn freeze_goal_learning_with_progress(
        &self,
        goal: &event_bus::ThreadGoalSnapshot,
    ) -> Result<FrozenLearning, String> {
        let store = self
            .shared
            .run_store
            .get()
            .ok_or("persisted run context is required for learning")?;
        let (window, progress) = store
            .learning_window_with_progress(&goal.root_run_id, &goal.related_root_run_ids)
            .map_err(|error| error.to_string())?;
        Ok(FrozenLearning {
            snapshot: Arc::new(SourceSnapshot::from_window(window)?),
            progress,
        })
    }

    pub(crate) fn seed_learning_snapshot(
        &self,
        extraction: RunId,
        source: RunId,
        snapshot: Arc<SourceSnapshot>,
    ) {
        self.shared
            .lesson_staging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extractions
            .insert(
                extraction,
                Extraction {
                    source_run_id: source,
                    snapshot,
                    source_inspected: false,
                    inspected: BTreeSet::new(),
                    pages: files::FilePages::default(),
                    candidates: Vec::new(),
                },
            );
    }

    fn require_learning_done(&self, run: RunId) -> Result<(), String> {
        if self
            .inspect_agent(run)
            .map_err(|error| error.to_string())?
            .phase
            != AgentRunPhase::Done
        {
            return Err(
                "learning submissions are unavailable until the run completes successfully".into(),
            );
        }
        Ok(())
    }

    fn learning_snapshot(
        &self,
        caller: RunId,
        config: &RunConfig,
    ) -> Result<Arc<SourceSnapshot>, String> {
        let (source, extraction, review) = purpose(caller, config)?;
        if review {
            self.require_learning_done(extraction)?;
        }
        {
            let staging = self
                .shared
                .lesson_staging
                .lock()
                .map_err(|error| error.to_string())?;
            if let Some(entry) = staging.extractions.get(&extraction) {
                if entry.source_run_id != source {
                    return Err("learning source authority mismatch".into());
                }
                return Ok(Arc::clone(&entry.snapshot));
            }
        }
        if review {
            return Err("extraction source snapshot is unavailable".into());
        }
        let snapshot = self.freeze_run_learning(source)?;
        let mut staging = self
            .shared
            .lesson_staging
            .lock()
            .map_err(|error| error.to_string())?;
        let entry = staging
            .extractions
            .entry(extraction)
            .or_insert_with(|| Extraction {
                source_run_id: source,
                snapshot,
                source_inspected: false,
                inspected: BTreeSet::new(),
                pages: files::FilePages::default(),
                candidates: Vec::new(),
            });
        Ok(Arc::clone(&entry.snapshot))
    }

    pub(crate) fn inspect_learning_source(
        &self,
        caller: RunId,
        config: &RunConfig,
        args: InspectSourceArgs,
    ) -> Result<Value, String> {
        let (_, extraction, review) = purpose(caller, config)?;
        let snapshot = self.learning_snapshot(caller, config)?;
        let (output, references) = snapshot.page(args)?;
        let mut staging = self
            .shared
            .lesson_staging
            .lock()
            .map_err(|error| error.to_string())?;
        let inspected = if review {
            &mut staging.reviews.entry(caller).or_default().inspected
        } else {
            let entry = staging
                .extractions
                .get_mut(&extraction)
                .ok_or("extraction stage is unavailable")?;
            // A prepared snapshot grants authority, not proof of inspection.
            // Successful listings count even though they return no evidence refs.
            entry.source_inspected = true;
            &mut entry.inspected
        };
        inspected.extend(references);
        Ok(output)
    }

    pub(crate) fn stack_lesson_candidate(
        &self,
        caller: RunId,
        config: &RunConfig,
        args: StackCandidateArgs,
    ) -> Result<Value, String> {
        let (_, extraction, review) = purpose(caller, config)?;
        if review {
            return Err("only lesson extraction can stack candidates".into());
        }
        validate_refs(&args.evidence_refs, false)?;
        let mut staging = self
            .shared
            .lesson_staging
            .lock()
            .map_err(|error| error.to_string())?;
        let entry = staging
            .extractions
            .get_mut(&extraction)
            .ok_or("inspect source evidence before stacking a candidate")?;
        if args
            .evidence_refs
            .iter()
            .any(|reference| !entry.inspected.contains(reference))
        {
            return Err(
                "candidate evidence must reference source records inspected by this extraction run"
                    .into(),
            );
        }
        let change = operations::validate_candidate(
            entry.snapshot.subtraction.as_ref(),
            entry.snapshot.files.as_ref(),
            &entry.candidates,
            &args,
        )?;
        if let Some(existing) = entry.candidates.iter().find(|candidate| {
            candidate.content == change.content
                && candidate.evidence_refs == args.evidence_refs
                && candidate.scope == change.scope
                && candidate.change == args.operation
                && candidate.sources == change.sources
                && candidate.reason == args.reason
                && candidate.file == change.file
        }) {
            return Ok(json!({"candidate_id":existing.id,"status":"staged"}));
        }
        if entry.candidates.len() >= MAX_LESSON_CANDIDATES {
            return Err("at most 8 lesson candidates may be staged".into());
        }
        let id = format!("lesson-{}-{}", extraction, entry.candidates.len() + 1);
        entry.candidates.push(LessonCandidate {
            id: id.clone(),
            content: change.content,
            evidence_refs: args.evidence_refs,
            scope: change.scope,
            change: args.operation,
            sources: change.sources,
            reason: args.reason,
            file: change.file,
        });
        Ok(json!({"candidate_id":id,"status":"staged"}))
    }

    pub(crate) fn list_lesson_candidates(
        &self,
        caller: RunId,
        config: &RunConfig,
        args: ListCandidatesArgs,
    ) -> Result<Value, String> {
        let (_, extraction, review) = purpose(caller, config)?;
        if !review {
            return Err("only lesson review can list staged candidates".into());
        }
        self.learning_snapshot(caller, config)?;
        if !(1..=2).contains(&args.limit) {
            return Err("limit must be between 1 and 2".into());
        }
        let mut staging = self
            .shared
            .lesson_staging
            .lock()
            .map_err(|error| error.to_string())?;
        let candidates = &staging
            .extractions
            .get(&extraction)
            .ok_or("extraction stage is unavailable")?
            .candidates;
        if args.offset > candidates.len() {
            return Err("offset exceeds candidate count".into());
        }
        let selected: Vec<_> = candidates
            .iter()
            .skip(args.offset)
            .take(args.limit)
            .cloned()
            .collect();
        let next = args.offset + selected.len();
        let output = json!({"candidates":selected,"next_offset":(next < candidates.len()).then_some(next),"total":candidates.len()});
        bound_output(&output)?;
        staging
            .reviews
            .entry(caller)
            .or_default()
            .listed
            .extend(selected.into_iter().map(|candidate| candidate.id));
        Ok(output)
    }

    pub(crate) fn submit_lesson_review(
        &self,
        caller: RunId,
        config: &RunConfig,
        review: LessonReview,
    ) -> Result<Value, String> {
        let (_, extraction, is_review) = purpose(caller, config)?;
        if !is_review {
            return Err("only lesson review can submit a verdict".into());
        }
        self.require_learning_done(extraction)?;
        bounded_text(&review.rationale, MAX_RATIONALE_BYTES, "rationale")?;
        bounded_text(&review.candidate_id, 128, "candidate_id")?;
        validate_refs(
            &review.evidence_refs,
            review.verdict != LessonVerdict::Approve,
        )?;
        let mut staging = self
            .shared
            .lesson_staging
            .lock()
            .map_err(|error| error.to_string())?;
        let candidate = staging
            .extractions
            .get(&extraction)
            .and_then(|entry| {
                entry
                    .candidates
                    .iter()
                    .find(|candidate| candidate.id == review.candidate_id)
            })
            .ok_or("candidate does not belong to this extraction")?
            .clone();
        let entry = staging.reviews.entry(caller).or_default();
        if !entry.listed.contains(&candidate.id) {
            return Err("list this candidate before reviewing it".into());
        }
        if review
            .evidence_refs
            .iter()
            .any(|reference| !entry.inspected.contains(reference))
        {
            return Err("review evidence must be inspected independently by the review run".into());
        }
        if review.verdict == LessonVerdict::Approve
            && candidate
                .evidence_refs
                .iter()
                .any(|reference| !review.evidence_refs.contains(reference))
        {
            return Err("approval must verify every candidate evidence reference".into());
        }
        if review.verdict == LessonVerdict::Approve {
            operations::require_cross_project_basis(&candidate, &review)?;
        }
        if let Some(existing) = entry.submissions.get(&candidate.id) {
            if existing != &review {
                return Err("a verdict is already staged for this candidate".into());
            }
        } else {
            entry.submissions.insert(candidate.id.clone(), review);
        }
        Ok(json!({"candidate_id":candidate.id,"status":"staged"}))
    }
}

fn purpose(caller: RunId, config: &RunConfig) -> Result<(RunId, RunId, bool), String> {
    if !config.learning_internal {
        return Err("internal learning authority is required".into());
    }
    match config.purpose {
        RunPurpose::LaneVerification { .. }
        | RunPurpose::Setup { .. }
        | RunPurpose::DiscordIntake { .. }
        | RunPurpose::GithubIntake { .. } => Err("this run has no learning authority".into()),
        RunPurpose::LessonExtract { source_run_id } => Ok((source_run_id, caller, false)),
        RunPurpose::LessonReview {
            source_run_id,
            extraction_run_id,
        } => Ok((source_run_id, extraction_run_id, true)),
        RunPurpose::General | RunPurpose::ThreadGoalReview { .. } => {
            Err("this run has no learning authority".into())
        }
    }
}

impl SourceSnapshot {
    /// No conversation at all: the evidence of a manual review.
    pub(crate) fn empty() -> Self {
        Self {
            runs: BTreeMap::new(),
            omitted_runs: 0,
            subtraction: None,
            files: None,
        }
    }

    pub(crate) fn to_json(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }

    pub(crate) fn from_json(json: &str) -> Result<Self, String> {
        serde_json::from_str(json).map_err(|error| error.to_string())
    }

    pub(crate) fn has_evidence(&self) -> bool {
        self.runs.values().any(|run| !run.records.is_empty())
    }

    pub(crate) fn from_window(window: storage::LearningWindow) -> Result<Self, String> {
        let mut runs = BTreeMap::new();
        for run in window.runs {
            let selected_count = run.messages.len();
            let mut selected_ordinals: Vec<[usize; 2]> = Vec::new();
            let mut visible = Vec::new();
            for (ordinal, value) in run.messages {
                if let Some(range) = selected_ordinals
                    .last_mut()
                    .filter(|range| range[1] + 1 == ordinal)
                {
                    range[1] = ordinal;
                } else {
                    selected_ordinals.push([ordinal, ordinal]);
                }
                let message: Message =
                    serde_json::from_value(value).map_err(|error| error.to_string())?;
                if message.role == providers::Role::System {
                    continue;
                }
                for (block, mut content) in message.content.into_iter().enumerate() {
                    match &mut content {
                        ContentBlock::Text { .. } | ContentBlock::ToolUse { .. } => {}
                        ContentBlock::ToolResult { content, .. } => {
                            for part in content {
                                if matches!(
                                    part,
                                    ToolResultContent::Image { .. }
                                        | ToolResultContent::Video { .. }
                                ) {
                                    *part = ToolResultContent::Text {
                                        text: part.text_or_image_note().into_owned(),
                                    };
                                }
                            }
                        }
                        ContentBlock::Compaction { .. }
                        | ContentBlock::Reasoning { .. }
                        | ContentBlock::Anthropic { .. }
                        | ContentBlock::ResponsesReasoning { .. }
                        | ContentBlock::Image { .. } => continue,
                    }
                    visible.push(SourceRecord {
                        ordinal,
                        block,
                        role: message.role,
                        content,
                    });
                }
            }
            runs.insert(
                run.run_id,
                SourceRun {
                    parent_run_id: run.parent_run_id,
                    phase: run.phase,
                    revision: run.revision,
                    message_count: run.message_count,
                    selected_count,
                    selected_ordinals,
                    records: visible,
                },
            );
        }
        Ok(Self {
            runs,
            omitted_runs: window.omitted_runs,
            subtraction: None,
            files: None,
        })
    }

    fn page(&self, args: InspectSourceArgs) -> Result<(Value, Vec<String>), String> {
        if !(1..=MAX_SOURCE_PAGE).contains(&args.limit) {
            return Err("limit must be between 1 and 4".into());
        }
        let Some(run_id) = args.run_id else {
            if args.content_offset != 0 {
                return Err("content_offset requires run_id".into());
            }
            if args.offset > self.runs.len() {
                return Err("offset exceeds run count".into());
            }
            let runs: Vec<_> = self
                .runs
                .iter()
                .skip(args.offset)
                .take(args.limit)
                .map(|(id, run)| {
                    json!({
                        "run_id":id,"parent_run_id":run.parent_run_id,"phase":run.phase,
                        "record_count":run.records.len(),"message_window":run.window_summary(),
                    })
                })
                .collect();
            let next = args.offset + runs.len();
            let output = json!({"runs":runs,"omitted_runs":self.omitted_runs,
                "next_offset":(next < self.runs.len()).then_some(next),"total":self.runs.len()});
            bound_output(&output)?;
            return Ok((output, Vec::new()));
        };
        let run = self
            .runs
            .get(&run_id)
            .ok_or("run is outside this learning source snapshot")?;
        if args.offset > run.records.len() {
            return Err("offset exceeds record count".into());
        }
        let mut selected = Vec::new();
        let mut references = Vec::new();
        let limit = if args.content_offset > 0 {
            1
        } else {
            args.limit
        };
        for (index, record) in run.records.iter().enumerate().skip(args.offset).take(limit) {
            let (kind, text) = match &record.content {
                ContentBlock::Text { text } => ("text", std::borrow::Cow::Borrowed(text.as_str())),
                ContentBlock::ToolUse { id, name, input } => (
                    "tool_use",
                    json!({"id":id,"name":name,"input":input})
                        .to_string()
                        .into(),
                ),
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                } => (
                    "tool_result",
                    json!({"tool_call_id":tool_call_id,"content":content,"is_error":is_error})
                        .to_string()
                        .into(),
                ),
                _ => return Err("unexpected content in learning snapshot".into()),
            };
            let reference = format!(
                "{run_id}@{}:m{}:b{}",
                run.revision, record.ordinal, record.block
            );
            let (content, next_content_offset) =
                byte_slice(&text, args.content_offset, SOURCE_CHUNK_BYTES)?;
            selected.push(json!({"offset":index,"reference":reference,"role":record.role,"kind":kind,
                "content":content,"content_offset":args.content_offset,"next_content_offset":next_content_offset}));
            references.push(reference);
        }
        let next = args.offset + selected.len();
        let output = json!({"run_id":run_id,"records":selected,"message_window":run.window_summary(),
            "omitted_runs":self.omitted_runs,"next_offset":(next < run.records.len()).then_some(next),"total":run.records.len()});
        bound_output(&output)?;
        Ok((output, references))
    }
}

impl SourceRun {
    fn window_summary(&self) -> Value {
        json!({
            "selected_messages": self.selected_count,
            "omitted_messages": self.message_count.saturating_sub(self.selected_count),
            "first_ordinal": self.selected_ordinals.first().map(|range| range[0]),
            "last_ordinal": self.selected_ordinals.last().map(|range| range[1]),
            "range_count": self.selected_ordinals.len(),
        })
    }
}

fn byte_slice(text: &str, start: usize, maximum: usize) -> Result<(&str, Option<usize>), String> {
    if start > text.len() || !text.is_char_boundary(start) {
        return Err("content_offset must be a valid UTF-8 byte boundary".into());
    }
    let mut end = start.saturating_add(maximum).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Ok((&text[start..end], (end < text.len()).then_some(end)))
}
fn bounded_text(text: &str, maximum: usize, field: &str) -> Result<(), String> {
    if text.trim().is_empty() || text.len() > maximum {
        return Err(format!("{field} must contain 1..={maximum} UTF-8 bytes"));
    }
    Ok(())
}
fn validate_refs(references: &[String], allow_empty: bool) -> Result<(), String> {
    if (!allow_empty && references.is_empty()) || references.len() > MAX_EVIDENCE_REFS {
        return Err(
            "evidence_refs must contain 1..=8 references (empty allowed for non-approval)".into(),
        );
    }
    let mut seen = BTreeSet::new();
    for reference in references {
        bounded_text(reference, 128, "evidence reference")?;
        if !seen.insert(reference) {
            return Err("duplicate evidence reference".into());
        }
    }
    Ok(())
}
fn bound_output(value: &Value) -> Result<(), String> {
    if value.to_string().len() > MAX_TOOL_OUTPUT_BYTES {
        return Err("learning output exceeds page limit; request a smaller limit".into());
    }
    Ok(())
}

/// The largest `end <= max` that lies on a character boundary of `text`.
fn floor_boundary(text: &str, max: usize) -> usize {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

impl AgentRuntime {
    /// Notes that `pages` of `file` were read by `caller`; the file's reference counts as
    /// inspected once every paragraph has been.
    fn record_file_pages(
        &self,
        caller: RunId,
        config: &RunConfig,
        file: &files::SnapshotFile,
        pages: std::ops::Range<usize>,
        total: usize,
    ) -> Result<(), String> {
        let (_, extraction, review) = purpose(caller, config)?;
        let mut staging = self
            .shared
            .lesson_staging
            .lock()
            .map_err(|error| error.to_string())?;
        let (pages_read, inspected) = if review {
            let entry = staging.reviews.entry(caller).or_default();
            (&mut entry.pages, &mut entry.inspected)
        } else {
            let entry = staging
                .extractions
                .get_mut(&extraction)
                .ok_or("extraction stage is unavailable")?;
            entry.source_inspected = true;
            (&mut entry.pages, &mut entry.inspected)
        };
        if pages_read.record(&file.handle, pages, total) {
            inspected.insert(file.reference());
        }
        Ok(())
    }
}

mod files;
mod operations;
pub(crate) use files::{
    FileScopeSnapshot, extractor_instructions as file_extractor_instructions,
    reviewer_instructions as file_reviewer_instructions,
};
pub use files::{FileSelection, ReviewTarget};
pub(crate) use operations::{
    SubtractionScope, extractor_instructions, operation, ordered, reviewer_instructions,
    stored_refs,
};
#[cfg(test)]
mod subtraction_tests;
#[cfg(test)]
mod tests;
