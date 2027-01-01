//! Passive, storage-backed improvement evidence and local drafts (phase A).
//!
//! Opt-in is installing [`ImprovementSettings`], not constructing a default policy.
//! Nothing here files issues, modifies prompts, or writes canonical packets.

mod crash;
mod drafts;
pub(crate) mod lifecycle;
mod normalize;
mod run_errors;

pub(crate) use crash::compact_backtrace;
pub use crash::{
    CrashSpoolGuard, SpooledCrash, install_crash_spool, read_crash_spool, register_crash_spool,
    spool_fault,
};
pub use drafts::{render_issue_draft, render_packet_draft};
pub use normalize::normalize_variable_parts;

use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use event_bus::event::diagnostic_codes;
use event_bus::{
    AgentRunPhase, DiagnosticEvent, DiagnosticSeverity, EventKind, EventReceiver, FaultEvent,
    LifecycleEvent, RecvError,
};
use serde_json::{Value, json};
use storage::improvement::{
    ImprovementCandidate, ImprovementRecordOutcome, ImprovementSeverity, ImprovementSource,
    ImprovementStatus, ImprovementWritePolicy, NewImprovementCandidate,
};

/// Resolved, config-agnostic runtime policy for phase-A self-improvement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImprovementPolicy {
    /// Composition must resolve None to <storage-dir>/self-improvement/drafts.
    /// An unresolved directory fails closed: storage intake works, file output does not.
    pub draft_dir: Option<PathBuf>,
    pub evidence_max_bytes: u32,
    pub daily_limit: u32,
    pub duplicate_cooldown_secs: u64,
    pub max_candidates: u32,
    pub collect_diagnostics: bool,
    pub collect_lessons: bool,
    /// Learn from a lane close and from a long idle (see `learning_boundary`). Off by default.
    pub auto_on_boundaries: bool,
}

impl Default for ImprovementPolicy {
    fn default() -> Self {
        Self {
            draft_dir: None,
            evidence_max_bytes: 2048,
            daily_limit: 20,
            duplicate_cooldown_secs: 86_400,
            max_candidates: 200,
            collect_diagnostics: true,
            collect_lessons: true,
            auto_on_boundaries: false,
        }
    }
}

impl ImprovementPolicy {
    /// Resolves paths; the caller must honor `cfg.enabled` before installing settings.
    pub fn from_config(cfg: &config::SelfImprovementConfig, storage_dir: &Path) -> Self {
        Self {
            draft_dir: Some(
                cfg.draft_dir
                    .as_ref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| storage_dir.join("self-improvement").join("drafts")),
            ),
            evidence_max_bytes: cfg.evidence_max_bytes.min(65_536),
            daily_limit: cfg.daily_limit,
            duplicate_cooldown_secs: cfg.duplicate_cooldown_secs,
            max_candidates: cfg.max_candidates,
            collect_diagnostics: cfg.collect_diagnostics,
            collect_lessons: cfg.collect_lessons,
            auto_on_boundaries: cfg.auto_on_boundaries,
        }
    }

    fn evidence_limit(&self) -> usize {
        self.evidence_max_bytes.min(65_536) as usize
    }

    fn write_policy(&self) -> ImprovementWritePolicy {
        ImprovementWritePolicy {
            duplicate_cooldown: Duration::from_secs(self.duplicate_cooldown_secs),
            daily_limit: self.daily_limit,
            run_error_daily_limit: storage::improvement::DEFAULT_RUN_ERROR_DAILY_LIMIT,
            max_candidates: self.max_candidates,
        }
    }
}

#[derive(Clone)]
pub struct ImprovementSettings {
    pub writer: storage::StorageHandle,
    pub project: String,
    pub policy: ImprovementPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateClass {
    HarnessImprovement,
    TransientOrExternal,
    Ignored,
}

/// Conservative allowlist of actual DiagnosticEvent producers (plus reserved crash intake).
/// Severity alone never establishes a harness fault; unknown codes are ignored.
pub fn classify_diagnostic(event: &DiagnosticEvent) -> CandidateClass {
    known_class(&event.code).unwrap_or(CandidateClass::Ignored)
}

/// The explicit decision for each code in [`diagnostic_codes::ALL`]; `None` for any other.
fn known_class(code: &str) -> Option<CandidateClass> {
    use CandidateClass::*;
    use diagnostic_codes::*;
    Some(match code {
        // identical_calls: repeated calls stopped by the harness's loop detector.
        IDENTICAL_TOOL_CALLS => HarnessImprovement,
        // retracted_delegates: delegate guidance led the parent to a target it undid at once.
        DELEGATION_RETRACTED => HarnessImprovement,
        // budget_tracker / escalation_detector: execution stopped making progress.
        NO_PROGRESS => HarnessImprovement,
        // memory_lifecycle: extraction/review failed; candidates remain unpromoted.
        LEARNING_PIPELINE_FAILED => HarnessImprovement,
        // run_context: failed to persist restoration context; previous checkpoint retained.
        CONTEXT_SNAPSHOT_FAILED => HarnessImprovement,
        // host input receipts: storage refused settling them; the host shows the
        // inputs as of unknown delivery until it reconciles them.
        HOST_INPUT_RECEIPT_FAILED => HarnessImprovement,
        // escalation/handoff: terminal direct -> orchestrator ownership/question transfer failed.
        ESCALATION_HANDOFF_FAILED => HarnessImprovement,
        // The durable panic spool, ingested on the next start rather than emitted on the bus.
        CRASH_RECOVERED => HarnessImprovement,
        // conversation_plan: fenced ownership or failed optional reconciliation is
        // diagnostic only; it does not establish a model/harness improvement.
        CONVERSATION_PLAN_RECONCILE_FAILED => Ignored,
        CONVERSATION_PLAN_LINK_FAILED => Ignored,
        // Explicit Continue refusal includes valid cancellation/fencing; not
        // evidence that the model or harness needs an improvement candidate.
        CHAT_RESUME_FAILED => Ignored,
        // Cold recovery's operator-review notice is not a model or harness fault.
        RESTART_COLD_NEEDS_ATTENTION => Ignored,
        // restore: a saved reasoning-settings record could not be read; a record of data damage
        // for the user (an explicit effort is refused until changed), not an input about the model.
        REASONING_PIN_UNREADABLE => Ignored,
        // restore: a saved delegation marker could not be read; data damage, like the one above.
        SAVED_IMAGE_TARGET_MARKER_UNREADABLE => Ignored,
        // restore: unverifiable cloud recovery state for the user to check; a fact about the
        // environment and stored records, not about the model or harness.
        CLOUD_RECOVERY_ATTENTION => Ignored,
        // runtime: an agent run's task panicked and was moved to Error.
        AGENT_RUN_PANICKED => HarnessImprovement,
        // storage bridge (spooled): the writer stopped accepting events entirely.
        STORAGE_WRITER_HALTED => HarnessImprovement,
        // restore: a legacy child Orchestrator was refused (ADR 0044); a one-time
        // migration notice, not a harness fault.
        NESTED_ORCHESTRATOR_REJECTED => Ignored,
        // run output: the user accepted a review route shared with the Worker chain;
        // a configuration choice, not a harness fault.
        REVIEW_ROUTE_OVERLAP => Ignored,
        // workbench projection: stored rows that did not decode were left out of the GUI
        // models; a record of data damage for the user, not an input about the model.
        WORKBENCH_MODEL_ROW_SKIPPED => Ignored,
        // A removed build-owned description target is expected catalog-change telemetry,
        // not evidence of a model or harness failure.
        SAVED_TOOL_DESCRIPTION_TARGET_REMOVED => Ignored,
        // admission: the provider refused or could not admit the handoff run (quota,
        // credentials, availability); user cancellation is not reported.
        ESCALATION_ADMISSION_FAILED => TransientOrExternal,
        // compose: no verified provider, which is provider/auth/config dependent.
        PROVIDER_UNAVAILABLE => TransientOrExternal,
        // providers/claude_agent_sdk: a session was continued across a restart boundary; a record of
        // what the host did on purpose, not a fault.
        PROVIDER_SESSION_BOUNDARY => Ignored,
        // providers/claude_agent_sdk: the old session of a run is not confirmed stopped (no
        // record, processes that still run or cannot be observed); it depends on the host's
        // process state, like an unavailable provider.
        PROVIDER_STOP_UNCONFIRMED => TransientOrExternal,
        // providers/cursor: the configured effort does not fit the model's fixed
        // variant, or the account catalog was unavailable; config/provider dependent.
        PROVIDER_MODEL_ROUTE => TransientOrExternal,
        // providers/cursor: a record-only tool-call observation of what Cursor sent or
        // wrote; the model and the Cursor backend are indistinguishable, so evidence only.
        CURSOR_TOOL_OBSERVATION => TransientOrExternal,
        // Catalog/version lookups depend on external availability; evidence only.
        PROVIDER_CATALOG_FETCH => TransientOrExternal,
        // providers/stream: the backend omitted terminal usage (Codex allows it); provider dependent.
        PROVIDER_USAGE_MISSING => TransientOrExternal,
        PROVIDER_CONFIG_IGNORED => Ignored,
        // providers/claude_agent_sdk: a record of what the backend did to a user's image
        // (re-encoded or kept); the user's input as such, not a harness fault.
        PROVIDER_USER_IMAGE_DELIVERY => Ignored,
        // providers/claude_agent_sdk: a record of a batch outside the host catalog that the CLI
        // rejected itself (held for its one release, or not continued); evidence only.
        PROVIDER_TOOL_OUTSIDE_CATALOG => Ignored,
        // runtime/review_prompt: the user's own configuration was not applied, with the reason
        // shown to them; not a harness fault.
        AUTO_REVIEW_PROMPT_NOT_APPLIED => Ignored,
        // budget_tracker: user-configured execution limits, not harness defects.
        BUDGET_WARNING | BUDGET_EXHAUSTED => TransientOrExternal,
        // providers/cache: unchanged wire prefix but reduced provider cache retention.
        CACHE_REGRESSION => TransientOrExternal,
        // providers/stream: model output or stream assembly; the two are indistinguishable.
        TOOL_ARGUMENTS_MALFORMED => TransientOrExternal,
        // compaction: every failure comes from the summary model, provider-side
        // compaction, or summary size limits; the structural summarizer cannot fail.
        COMPACTION_FAILED => TransientOrExternal,
        // compaction: no safe cut or a context that cannot fit the window; the run's
        // own terminal reason already reaches the run-error intake, so these are evidence only.
        COMPACTION_NOTHING_TO_COMPACT | CONTEXT_PREFLIGHT_EXHAUSTED => Ignored,
        // run_context: successful checkpoint is routine telemetry.
        CONTEXT_CHECKPOINT_SAVED => Ignored,
        // sandbox/network/MCP: access decisions and scope policy, not internal faults.
        ESCALATION_REVIEW | ESCALATION_REVIEW_MANIFEST | TOOL_CALL_ACCESS | SCOPE_DENIED => Ignored,
        // LSP and MCP: diagnostics from external tools/user code, no harness attribution.
        PUBLISH_DIAGNOSTICS | TOOL_RESULT => Ignored,
        // Browser errors may be site/action/environment dependent; no harness attribution.
        BROWSER_ERROR | BROWSER_CLOSE_ERROR | BROWSER_ACTION_ERROR => Ignored,
        // Browser session/action/DOM/screenshot telemetry is not a fault signal.
        BROWSER_SESSION | BROWSER_STOPPED | BROWSER_ACTION | BROWSER_DOM_DIFF
        | BROWSER_SCREENSHOT => Ignored,
        // eval: a requested evaluation ended; its failures are the replays', not the harness's.
        EVALUATION_FINISHED => Ignored,
        // Lane ledger re-query hints are routine state notifications, not faults.
        LANE_STALL_CHANGED | LANE_NUDGE_ACCEPTED | LANE_INPUT_ACCEPTED | LANE_CLOSED => Ignored,
        // budget_tracker: the lead kept opening lanes without collecting terminal
        // reports and the harness refused further creation; the guidance or
        // threshold may be at fault, so it is a harness improvement candidate.
        LANE_UNCOLLECTED_CREATION_SUPPRESSED => HarnessImprovement,
        // lane_delivery: three failures to restore one stored target. Three failures
        // alone do not show a harness defect (snapshot, disk and provider causes
        // look the same), so it is evidence, not a candidate.
        LANE_RESTORE_RETRY_SUPPRESSED => TransientOrExternal,
        // lane_delivery: a restart left an activated claim whose request outcome is unknown;
        // the harness correctly refused to wake it and asked a human to Resume. Not a candidate.
        LANE_ACTIVATED_CLAIM_NEEDS_RESUME => TransientOrExternal,
        // lane_delivery: storage or descriptor-decode failures of one destination's delivery
        // attempts. Storage and snapshot causes look the same as external faults, so they are
        // evidence only; the end of a stall report is routine.
        LANE_DELIVERY_ATTEMPT_FAILED | LANE_DELIVERY_STALLED => TransientOrExternal,
        LANE_DELIVERY_STALL_CLEARED => Ignored,
        // Includes tool-result codes (unknown_run/run_output_denied), not bus diagnostics.
        _ => return None,
    })
}

#[derive(Debug, thiserror::Error)]
enum SelfImprovementError {
    #[error("draft directory was not resolved by composition")]
    UnresolvedDirectory,
    #[error("improvement identity unavailable")]
    Identity,
    #[error("draft I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("improvement storage operation failed: {0}")]
    Storage(#[from] storage::StorageError),
}

pub struct ImprovementCollector {
    settings: ImprovementSettings,
    observation_key: Option<String>,
}

impl ImprovementCollector {
    pub fn new(settings: ImprovementSettings) -> Self {
        Self {
            settings,
            observation_key: None,
        }
    }

    /// Synchronous intake. All persistence/draft/identity errors are warn-only.
    pub fn handle_diagnostic(&self, event: &DiagnosticEvent) {
        self.diagnostic_observed_at(event, SystemTime::now());
    }

    /// `observed` is the bus event's wall clock, which storage keeps as `events.wall_clock_ns`.
    fn diagnostic_observed_at(&self, event: &DiagnosticEvent, observed: SystemTime) {
        if !self.settings.policy.collect_diagnostics
            || classify_diagnostic(event) != CandidateClass::HarnessImprovement
        {
            return;
        }
        let severity = match event.severity {
            DiagnosticSeverity::Info => ImprovementSeverity::Info,
            DiagnosticSeverity::Warning => ImprovementSeverity::Warning,
            DiagnosticSeverity::Error => ImprovementSeverity::Error,
        };
        self.intake(
            "diag",
            NewImprovementCandidate {
                id: String::new(),
                source: ImprovementSource::Diagnostic,
                code: event.code.clone(),
                severity,
                title: title(&format!(
                    "{}: {}",
                    event.code,
                    normalize_variable_parts(first_line(&event.detail))
                )),
                evidence: self.json_evidence(json!({
                    "source": event.source, "code": event.code, "severity": severity.as_str(),
                    "detail": bound_text(&event.detail, self.settings.policy.evidence_limit()),
                    "fields": diagnostic_fields(&event.detail),
                    "run_id": event.run_id, "thread_id": event.thread_id, "call_id": event.call_id,
                    "observed_at_ns": unix_ns(observed),
                })),
                // Same code from different emitters (e.g. two NoProgress detectors) or
                // different fault sites (e.g. two panic locations) stays apart.
                dedup_key: match diagnostic_site(&event.detail) {
                    Some(site) => format!("diag:{}:{}:{site}", event.source, event.code),
                    None => format!("diag:{}:{}", event.source, event.code),
                },
                run_id: event.run_id.clone(),
            },
        );
    }

    /// Only already-promoted harness-scoped lessons enter this passive intake; project
    /// and user lessons are task memory, not harness feedback. Lesson evidence stays an
    /// opaque string inside the candidate JSON. `source_run_id` is the run the lessons
    /// were extracted from. Failure never changes the learning pipeline's outcome.
    pub fn ingest_lessons(&self, lessons: &[storage::memory::Lesson], source_run_id: Option<&str>) {
        if !self.settings.policy.collect_lessons {
            return;
        }
        for lesson in lessons
            .iter()
            .filter(|lesson| lesson.scope == storage::memory::LessonScope::Harness)
        {
            self.intake(
                "lesson",
                NewImprovementCandidate {
                    id: String::new(),
                    source: ImprovementSource::Lesson,
                    code: "LessonPromoted".into(),
                    severity: ImprovementSeverity::Info,
                    title: title(&lesson.content),
                    evidence: self.json_evidence(json!({
                        "lesson_id": lesson.id, "source_run_id": source_run_id,
                        "content": lesson.content, "evidence_refs": lesson.evidence,
                    })),
                    dedup_key: format!("lesson:{}", lesson.id),
                    run_id: source_run_id.map(str::to_owned),
                },
            );
        }
    }

    pub fn ingest_crashes(&self, crashes: Vec<SpooledCrash>) {
        if !self.settings.policy.collect_diagnostics {
            return;
        }
        for crash in crashes {
            if let Err(error) = self.ingest_crash(crash) {
                tracing::warn!(%error, "crash intake failed; spool retained by its owner");
            }
        }
    }

    // Unlike live diagnostics, the spool owner needs a persistence acknowledgement.
    // A durable receipt also covers a process exit or unlink failure after commit.
    fn ingest_crash(&self, crash: SpooledCrash) -> Result<(), SelfImprovementError> {
        use sha2::Digest;
        let bytes = serde_json::to_vec(&crash).map_err(std::io::Error::other)?;
        let mut hash = sha2::Sha256::new();
        hash.update(b"crash-spool\0");
        hash.update(bytes);
        let collector = Self {
            settings: self.settings.clone(),
            observation_key: Some(format!("{:x}", hash.finalize())),
        };
        let code = crash
            .code
            .clone()
            .unwrap_or_else(|| diagnostic_codes::CRASH_RECOVERED.into());
        // A spooled fault bypasses the bus, so it must pass the same allowlist.
        if known_class(&code) != Some(CandidateClass::HarnessImprovement) {
            tracing::warn!(code, "ignoring spooled fault with a non-harness code");
            return Ok(());
        }
        let site = crash
            .location
            .as_deref()
            .unwrap_or_else(|| first_line(&crash.message));
        let (title_text, dedup_key) = if crash.code.is_some() {
            (
                format!("{code}: {}", first_line(&crash.message)),
                format!("spool:{code}:{site}"),
            )
        } else {
            (
                format!("Recovered crash: {}", first_line(&crash.message)),
                // The same panic site folds into one candidate's occurrences
                // instead of one candidate per spool file.
                format!("crash:{site}"),
            )
        };
        collector.record(NewImprovementCandidate {
            id: new_id("crash")?,
            source: ImprovementSource::Diagnostic,
            code,
            severity: ImprovementSeverity::Error,
            title: title(&title_text),
            evidence: self.json_evidence(json!({
                "file_name": crash.file_name,
                "message": bound_text(&crash.message, self.settings.policy.evidence_limit()),
                "location": crash.location, "thread": crash.thread,
                "timestamp_unix": crash.timestamp_unix,
                // The crashed build, which may differ from the recovering one.
                "build": crash.build.clone().unwrap_or_else(|| "unknown".into()),
                "backtrace": crash.backtrace,
            })),
            dedup_key,
            run_id: None,
        })
    }

    /// Legacy observer, with the same intake as the managed host service.
    pub async fn run(self, receiver: EventReceiver) {
        if let Err(error) = self
            .run_until(receiver, std::future::pending(), |_| true)
            .await
        {
            tracing::warn!(%error, "self-improvement writer drain failed");
        }
    }

    /// Stop after the producer drain, consume the bounded pending snapshot, then
    /// acknowledge all queued writer commands. Subscribe before spawning this future.
    pub async fn run_until(
        self,
        receiver: EventReceiver,
        stopped: impl std::future::Future<Output = ()>,
        accepts: impl Fn(&event_bus::Event) -> bool,
    ) -> Result<(), storage::StorageError> {
        self.run_until_gated(
            receiver,
            stopped,
            accepts,
            crate::producer::ProducerGate::default(),
        )
        .await
    }

    pub async fn run_until_gated(
        self,
        mut receiver: EventReceiver,
        stopped: impl std::future::Future<Output = ()>,
        accepts: impl Fn(&event_bus::Event) -> bool,
        gate: crate::producer::ProducerGate,
    ) -> Result<(), storage::StorageError> {
        tokio::pin!(stopped);
        let mut pending = std::collections::VecDeque::new();
        let mut lagging = false;
        loop {
            let received = tokio::select! {
                biased;
                () = &mut stopped => break,
                permit = gate.enter(), if !pending.is_empty() => {
                    if let Some(_permit) = permit {
                        if let Some(event) = pending.pop_front()
                            && accepts(&event) { self.observe(event); }
                    } else { (&mut stopped).await; break; }
                    continue;
                }
                received = receiver.recv() => received,
            };
            match received {
                Ok(event) => {
                    lagging = false;
                    if let Some(_permit) = gate.try_enter() {
                        if accepts(&event) {
                            self.observe(event);
                        }
                    } else {
                        pending.push_back(event);
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    if !lagging {
                        self.handle_lag(skipped);
                    }
                    lagging = true;
                }
                Err(RecvError::Closed) => break,
            }
        }
        let (events, lagged) = receiver.drain_pending_snapshot_counting_lag();
        if lagged > 0 {
            self.handle_lag(lagged);
        }
        for event in pending.into_iter().chain(events) {
            if accepts(&event) {
                self.observe(event);
            }
        }
        self.settings.writer.flush_usage_now()
    }

    fn observe(&self, event: event_bus::Event) {
        if !matches!(
            &event.kind,
            EventKind::Diagnostic(_)
                | EventKind::Fault(FaultEvent::SkillDiagnostic { .. })
                | EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    to: AgentRunPhase::Error,
                    ..
                })
        ) {
            return;
        }
        use sha2::Digest;
        // Fingerprint the ORIGINAL immutable event, including provenance/timestamps,
        // not the normalized candidate key: independent occurrences still count.
        // A lane suppression names its own episode, which a re-emission after a
        // restore repeats with a new timestamp: that is one occurrence.
        let key = match stable_diagnostic_observation_key(&event) {
            Some(key) => key,
            None => match serde_json::to_vec(&event) {
                Ok(bytes) => format!("{:x}", sha2::Sha256::digest(bytes)),
                Err(error) => {
                    tracing::warn!(%error, "cannot identify improvement observation");
                    return;
                }
            },
        };
        let collector = Self {
            settings: self.settings.clone(),
            observation_key: Some(key),
        };
        collector.observe_once(event);
    }

    fn observe_once(&self, event: event_bus::Event) {
        match event.kind {
            EventKind::Diagnostic(diagnostic) => {
                self.diagnostic_observed_at(&diagnostic, event.meta.wall_clock)
            }
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Error,
                reason: Some(reason),
                ..
            }) if self.settings.policy.collect_diagnostics => {
                self.run_error_observed_at(&run_id, &reason, event.meta.wall_clock);
            }
            EventKind::Fault(FaultEvent::SkillDiagnostic {
                kind,
                skill,
                scope,
                detail,
            }) if self.settings.policy.collect_diagnostics => {
                // SkillDiagnosticKind has Debug, not Display; stable variant spellings.
                let kind = format!("{kind:?}");
                self.intake(
                    "diag",
                    NewImprovementCandidate {
                        id: String::new(),
                        source: ImprovementSource::Diagnostic,
                        code: format!("SkillDiagnostic:{kind}"),
                        severity: ImprovementSeverity::Warning,
                        title: title(&format!("Skill diagnostic: {skill}")),
                        evidence: self.json_evidence(json!({
                            "kind": kind, "skill": skill, "scope": scope,
                            "detail": bound_text(&detail, self.settings.policy.evidence_limit()),
                        })),
                        dedup_key: format!("skill-diag:{skill}:{kind}"),
                        run_id: None,
                    },
                );
            }
            _ => {}
        }
    }

    /// Skipped events may have held harness diagnostics, so the gap itself is a candidate.
    /// Later episodes fold into it as occurrences; `skipped` is the first lag of an episode.
    fn handle_lag(&self, skipped: u64) {
        tracing::warn!(skipped, "self-improvement observer lagged; continuing");
        if !self.settings.policy.collect_diagnostics {
            return;
        }
        self.intake(
            "diag",
            NewImprovementCandidate {
                id: String::new(),
                source: ImprovementSource::Diagnostic,
                code: "ObserverLagged".into(),
                severity: ImprovementSeverity::Warning,
                title: title(&format!(
                    "ObserverLagged: self-improvement observer skipped {skipped} events"
                )),
                evidence: self.json_evidence(json!({
                    "skipped_events": skipped, "observed_at_ns": unix_ns(SystemTime::now()),
                })),
                dedup_key: "diag:self_improvement:ObserverLagged".into(),
                run_id: None,
            },
        );
    }

    /// Every object also records the recording build unless the caller supplied one.
    fn json_evidence(&self, mut value: Value) -> String {
        if let Some(object) = value.as_object_mut() {
            object
                .entry("build")
                .or_insert_with(|| Value::String(build_info()));
        }
        let limit = self.settings.policy.evidence_limit();
        // Bound the whole serialized object, including escaping and metadata, not just detail.
        // Keep valid JSON and all keys where possible; shrink the largest text field first.
        loop {
            let text = value.to_string();
            if text.len() <= limit {
                return text;
            }
            let Some(field) = longest_text_field(&mut value) else {
                // Manually supplied policies can be smaller than the JSON key overhead.
                return match limit {
                    0 => String::new(),
                    1 => "0".into(),
                    _ => "{}".into(),
                };
            };
            if let Some(string) = field.as_str() {
                *field = Value::String(bound_text(
                    string,
                    string.len().saturating_sub(text.len() - limit),
                ));
            }
        }
    }

    fn intake(&self, prefix: &str, mut candidate: NewImprovementCandidate) {
        let result = new_id(prefix).and_then(|id| {
            candidate.id = id;
            self.record(candidate)
        });
        if let Err(error) = result {
            // Do not log the evidence (including SecretGuard-rejected material).
            tracing::warn!(%error, "self-improvement intake failed; execution result retained");
        }
    }

    fn record(&self, candidate: NewImprovementCandidate) -> Result<(), SelfImprovementError> {
        let outcome = match &self.observation_key {
            Some(key) => self.settings.writer.record_improvement_observation(
                &self.settings.project,
                candidate.clone(),
                self.settings.policy.write_policy(),
                key,
            )?,
            None => self.settings.writer.record_improvement_candidate(
                &self.settings.project,
                candidate.clone(),
                self.settings.policy.write_policy(),
            )?,
        };
        if let ImprovementRecordOutcome::Stored { id } | ImprovementRecordOutcome::Reopened { id } =
            outcome
        {
            // StorageHandle intentionally exposes no read connection. Render only the guarded
            // intake fields; the authoritative creation timestamp/status live in the database.
            let c = ImprovementCandidate {
                id: id.clone(),
                project: self.settings.project.clone(),
                created_at_ns: 0,
                source: candidate.source,
                code: candidate.code,
                severity: candidate.severity,
                title: candidate.title,
                evidence: candidate.evidence,
                dedup_key: candidate.dedup_key,
                status: ImprovementStatus::New,
                draft_path: None,
                recent_run_ids: candidate.run_id.iter().cloned().collect(),
                run_id: candidate.run_id,
                occurrences: 1,
                last_seen_at_ns: 0,
                reopened_count: 0,
                reopened_at_ns: None,
            };
            let (issue, _) =
                self.write_drafts(&id, &render_issue_draft(&c), &render_packet_draft(&c))?;
            if !self.settings.writer.attach_improvement_draft(&id, &issue)? {
                tracing::warn!("improvement candidate evicted before draft attachment");
            }
        }
        Ok(())
    }
}

/// Version, VCS revision (when the build provides `EVORCH_BUILD_REV`) and platform.
pub fn build_info() -> String {
    format!(
        "evorch {} ({}) {}/{}",
        env!("CARGO_PKG_VERSION"),
        option_env!("EVORCH_BUILD_REV").unwrap_or("unknown revision"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

fn unix_ns(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
    })
}

fn new_id(prefix: &str) -> Result<String, SelfImprovementError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| SelfImprovementError::Identity)?;
    Ok(format!("{prefix}-{:032x}", u128::from_le_bytes(bytes)))
}

// Structured fields share the evidence cap with detail; oversized nested values must
// shrink too, rather than causing the whole evidence object to fall back to `{}`.
fn longest_text_field(value: &mut Value) -> Option<&mut Value> {
    match value {
        Value::String(text) if !text.is_empty() => Some(value),
        Value::Object(fields) => fields
            .values_mut()
            .filter_map(longest_text_field)
            .max_by_key(|value| value.as_str().map_or(0, str::len)),
        Value::Array(values) => values
            .iter_mut()
            .filter_map(longest_text_field)
            .max_by_key(|value| value.as_str().map_or(0, str::len)),
        _ => None,
    }
}

fn diagnostic_fields(detail: &str) -> serde_json::Map<String, Value> {
    detail
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            let mut bytes = key.bytes();
            if !bytes
                .next()
                .is_some_and(|byte| byte.is_ascii_lowercase() || byte == b'_')
                || !bytes
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
            {
                return None;
            }
            Some((key.to_owned(), Value::String(value.to_owned())))
        })
        .collect()
}

/// Observation identity of a lane suppression diagnostic: its code, the thread it
/// names (the lead's, for an uncollected cohort) and the `identity` detail line
/// (cohort or recovery episode). Independent of timestamps and wording.
fn stable_diagnostic_observation_key(event: &event_bus::Event) -> Option<String> {
    use diagnostic_codes::{LANE_RESTORE_RETRY_SUPPRESSED, LANE_UNCOLLECTED_CREATION_SUPPRESSED};
    use sha2::Digest;
    let EventKind::Diagnostic(diagnostic) = &event.kind else {
        return None;
    };
    if !matches!(
        diagnostic.code.as_str(),
        LANE_UNCOLLECTED_CREATION_SUPPRESSED | LANE_RESTORE_RETRY_SUPPRESSED
    ) {
        return None;
    }
    let fields = diagnostic_fields(&diagnostic.detail);
    let identity = fields.get("identity")?.as_str()?;
    let mut hash = sha2::Sha256::new();
    hash.update(format!(
        "lane-suppression\0{}\0{}\0{identity}",
        diagnostic.code,
        diagnostic.thread_id.as_deref().unwrap_or_default()
    ));
    Some(format!("{:x}", hash.finalize()))
}

fn diagnostic_site(detail: &str) -> Option<&str> {
    detail
        .lines()
        .find_map(|line| line.strip_prefix(event_bus::event::DIAGNOSTIC_SITE_PREFIX))
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

fn title(text: &str) -> String {
    first_line(text).chars().take(120).collect()
}

/// UTF-8-safe byte bound, including the truncation marker. For caps smaller than
/// the marker itself, only its fitting UTF-8 prefix is returned (zero stays empty).
pub(crate) fn bound_text(text: &str, max_bytes: usize) -> String {
    const MARKER: &str = "…[truncated]";
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    fn prefix(text: &str, mut end: usize) -> &str {
        end = end.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        &text[..end]
    }
    if max_bytes < MARKER.len() {
        return prefix(MARKER, max_bytes).to_owned();
    }
    format!("{}{MARKER}", prefix(text, max_bytes - MARKER.len()))
}

#[cfg(test)]
mod tests;
