//! run の永続化 writer と読み取り接続。

use std::sync::{Mutex, PoisonError};

use storage::{
    Database, RunContextRecord, RunLedgerEntry, StorageConfig, StorageError, StorageHandle,
};

use crate::run::ParseRunIdError;
use crate::{Role, RunId};

/// Why [`RunStore::open`] failed. Each cause keeps its concrete type as `source()`, so a
/// database failure and a stored run ID that is not valid stay distinguishable.
#[derive(Debug, thiserror::Error)]
pub enum RunStoreOpenError {
    /// The database could not be opened or read.
    #[error("run store storage failed: {0}")]
    Storage(#[from] StorageError),
    /// The database holds a run ID this build cannot parse.
    #[error("a persisted run ID is invalid: {0}")]
    InvalidPersistedRunId(#[source] ParseRunIdError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum LearningWindowError {
    #[error("run store database lock failed: {0}")]
    Lock(#[source] PoisonError<()>),
    #[error("{0}")]
    Storage(#[from] StorageError),
}

pub struct RunStore {
    pub(crate) db_path: std::path::PathBuf,
    pub(crate) handle: StorageHandle,
    database: Mutex<Database>,
    /// Largest run ID already reserved in storage, so new IDs never reuse it.
    pub(crate) latest_run_id: Option<RunId>,
    /// Reserved before any send, even if a component is activated much later.
    pub(crate) next_recovery_message_id: u64,
    pub(crate) restore_gate: Mutex<()>,
    #[cfg(test)]
    pub(crate) fail_child_snapshot_query: std::sync::atomic::AtomicBool,
    /// How many times the input-receipt query ran, for tests that show a path never reads it.
    #[cfg(test)]
    pub(crate) acceptance_reads: std::sync::atomic::AtomicUsize,
}

#[cfg(feature = "test-support")]
impl crate::AgentRuntime {
    /// Report the state of the connection shared by title and body search,
    /// without being affected by readers on other connections.
    pub fn has_run_store_transaction_for_test(&self) -> Result<bool, StorageError> {
        self.shared
            .run_store
            .get()
            .ok_or_else(|| StorageError::Io("run store unavailable".into()))?
            .with_database(storage::test_support::has_active_transaction)
    }
}

impl RunStore {
    pub(crate) fn direct_child_snapshot_ids(
        &self,
        parent: RunId,
    ) -> Result<Vec<Result<String, StorageError>>, StorageError> {
        #[cfg(test)]
        if self
            .fail_child_snapshot_query
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(StorageError::Io(
                "injected child header query failure".into(),
            ));
        }
        self.with_database(|db| db.direct_child_snapshot_ids(&parent.to_string()))
    }

    /// One read on the shared connection. Thread search composes its scoped
    /// queries here; callers authorize before reading anything.
    pub(crate) fn with_database<T>(
        &self,
        read: impl FnOnce(&Database) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let database = self
            .database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?;
        read(&database)
    }

    /// Thread definition by exact ID; no visibility check is performed here.
    pub(crate) fn thread(
        &self,
        id: &str,
    ) -> Result<Option<storage::threads::ThreadRow>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .thread(id)
    }

    /// Resolve a saved run's conversation, including legacy parent/name fallback.
    pub(crate) fn thread_of_run(
        &self,
        id: &str,
    ) -> Result<Option<storage::threads::ThreadRunRow>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .thread_of_run(id)
    }

    /// Page through exact canonical-project matches, archived threads included.
    #[cfg(test)]
    pub(crate) fn threads_in_project(
        &self,
        root: &str,
        cursor: Option<&storage::threads::ThreadCursor>,
        limit: usize,
    ) -> Result<storage::threads::ThreadPage, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .threads_in_project(root, cursor, limit)
    }

    /// Page through exact canonical-project matches, archived threads excluded:
    /// the listing behind search candidates and completion. Unknown roots never match.
    pub(crate) fn threads_in_project_visible(
        &self,
        root: &str,
        cursor: Option<&storage::threads::ThreadCursor>,
        limit: usize,
    ) -> Result<storage::threads::ThreadPage, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .threads_in_project_visible(root, cursor, limit)
    }

    pub(crate) fn thread_cursor_token(
        &self,
        cursor: &storage::threads::ThreadCursor,
    ) -> Result<String, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .thread_cursor_token(cursor)
    }

    pub(crate) fn thread_cursor_from_token(
        &self,
        token: &str,
    ) -> Result<Option<storage::threads::ThreadCursor>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .thread_cursor_from_token(token)
    }

    /// Children recorded by fork/rewind/escalation metadata.
    pub(crate) fn thread_children(
        &self,
        id: &str,
    ) -> Result<Vec<storage::threads::ThreadRow>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .thread_children(id)
    }

    /// Saved runs of a conversation, including delegated children.
    pub(crate) fn runs_of_thread(
        &self,
        id: &str,
    ) -> Result<Vec<storage::threads::ThreadRunRow>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .runs_of_thread(id)
    }

    /// Load histories only after the caller has authorized their conversation.
    pub(crate) fn run_contexts_for(
        &self,
        ids: &[String],
    ) -> Result<Vec<RunContextRecord>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .run_contexts_for(ids)
    }

    /// Latest working note revisions; never evidence for visibility.
    pub(crate) fn latest_ledgers(
        &self,
        ids: &[String],
    ) -> Result<Vec<RunLedgerEntry>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .latest_ledgers(ids)
    }

    /// Terminal summaries without decoding full histories.
    pub(crate) fn terminal_summaries(
        &self,
        ids: &[String],
    ) -> Result<Vec<storage::threads::RunTerminalSummary>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .terminal_summaries(ids)
    }

    /// Saved state without parsing configuration or conversation JSON.
    pub(crate) fn run_context_headers(
        &self,
        ids: &[String],
    ) -> Result<Vec<storage::RunContextHeader>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .run_context_headers(ids)
    }

    /// Questions delivered to these runs, deduplicated by durable question ID.
    pub(crate) fn user_questions_for_runs(
        &self,
        ids: &[String],
    ) -> Result<Vec<event_bus::UserQuestion>, StorageError> {
        let db = self
            .database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?;
        let mut seen = std::collections::HashSet::new();
        let mut result = Vec::new();
        for id in ids {
            for question in db.user_questions_for_run(id)? {
                if seen.insert(question.id.clone()) {
                    result.push(question);
                }
            }
        }
        Ok(result)
    }

    pub(crate) fn learning_window(
        &self,
        primary: &str,
        related: &[String],
    ) -> Result<storage::LearningWindow, LearningWindowError> {
        let db = self.database.lock().map_err(|poisoned| {
            // Error::source requires a 'static cause, so it cannot carry the
            // borrowed guard. Retain the poison error with a unit payload.
            drop(poisoned.into_inner());
            LearningWindowError::Lock(PoisonError::new(()))
        })?;
        Ok(db.learning_window(primary, related)?)
    }

    fn learning_database(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, storage::Database>, LearningWindowError> {
        self.database.lock().map_err(|poisoned| {
            drop(poisoned.into_inner());
            LearningWindowError::Lock(PoisonError::new(()))
        })
    }

    /// The window of the listed roots with what admitting it records as seen.
    pub(crate) fn learning_window_with_progress(
        &self,
        primary: &str,
        related: &[String],
    ) -> Result<
        (
            storage::LearningWindow,
            Vec<storage::learning_progress::ProgressWrite>,
        ),
        LearningWindowError,
    > {
        Ok(self
            .learning_database()?
            .learning_window_with_progress(primary, related)?)
    }

    /// What was added to `root` since learning last took from it.
    pub(crate) fn boundary_plan(
        &self,
        root: &str,
        inherit: bool,
    ) -> Result<storage::learning_progress::BoundaryPlan, LearningWindowError> {
        Ok(self
            .learning_database()?
            .learning_boundary_plan(root, inherit)?)
    }

    pub(crate) fn has_learning_progress(&self, root: &str) -> Result<bool, LearningWindowError> {
        Ok(self.learning_database()?.learning_progress_exists(root)?)
    }

    pub(crate) fn user_question(
        &self,
        id: &str,
    ) -> Result<Option<event_bus::UserQuestion>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .user_question(id)
    }
    /// Pending questions whose group is provably whole; a group that lost a member is
    /// never shown as a smaller one.
    pub(crate) fn pending_questions(&self) -> Result<Vec<event_bus::UserQuestion>, StorageError> {
        let pending = self
            .database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .pending_user_questions()?;
        Ok(whole_groups_only(pending))
    }

    pub(crate) fn user_questions(
        &self,
        run: RunId,
    ) -> Result<Vec<event_bus::UserQuestion>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .user_questions_for_run(&run.to_string())
            .map(whole_groups_only)
    }

    pub(crate) fn user_question_group(
        &self,
        group_id: &str,
    ) -> Result<Option<Vec<event_bus::UserQuestion>>, StorageError> {
        self.database
            .lock()
            .map_err(|_| StorageError::Io("run store database lock poisoned".into()))?
            .user_question_group(group_id)
    }

    pub(crate) fn user_question_recipients(&self, id: &str) -> Result<Vec<String>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .user_question_recipients(id)
    }

    pub(crate) fn latest_terminal_named(
        &self,
        name: &str,
    ) -> Result<Option<RunContextRecord>, StorageError> {
        self.database
            .lock()
            .map_err(|error| StorageError::Io(error.to_string()))?
            .latest_terminal_run_context(name)
    }

    pub(crate) fn latest_terminal_chat_for_role(
        &self,
        thread_id: &str,
        role: Role,
    ) -> Result<Option<RunContextRecord>, StorageError> {
        self.with_database(|db| {
            let record =
                db.latest_terminal_run_context(&format!("chat:{}:{thread_id}", role.name()))?;
            if record.is_some() || role != Role::Advisor {
                return Ok(record);
            }
            for legacy in ["Oracle", "oracle"] {
                if let Some(record) =
                    db.latest_terminal_run_context(&format!("chat:{legacy}:{thread_id}"))?
                {
                    return Ok(Some(record));
                }
            }
            Ok(None)
        })
    }

    pub(crate) fn bound_root_terminal(
        &self,
        thread_id: &str,
    ) -> Result<Option<RunContextRecord>, StorageError> {
        self.database
            .lock()
            .map_err(|error| StorageError::Io(error.to_string()))?
            .bound_root_terminal_run_context(thread_id)
    }

    /// 同じ DB を使用する writer handle と読み取り接続を束ねる。
    ///
    /// # Errors
    /// DB を開けない場合に storage のエラーを返す。
    pub fn open(config: &StorageConfig, handle: StorageHandle) -> Result<Self, RunStoreOpenError> {
        let database = Database::open(config)?;
        let mut latest_run_id = None;
        for id in database.persisted_run_ids()? {
            let id = id
                .parse::<RunId>()
                .map_err(RunStoreOpenError::InvalidPersistedRunId)?;
            latest_run_id = latest_run_id.max(Some(id));
        }
        // Invalid/old members are not executable; do not let one corrupt
        // component prevent unrelated components from loading. Include retired
        // manifests as well: completed reply receipts no longer exist in sent.
        let next_recovery_message_id = database
            .recovery_manifests()?
            .into_iter()
            .filter_map(|load| load.record.ok())
            .filter(|manifest| manifest.committed)
            .flat_map(|manifest| manifest.members)
            .filter_map(|member| {
                serde_json::from_str::<crate::quiesce::RunRecoveryRecord>(&member.record_json).ok()
            })
            .map(|record| record.next_message_id)
            .max()
            .unwrap_or(1)
            .max(1);
        Ok(Self {
            db_path: config.db_path.clone(),
            handle,
            database: Mutex::new(database),
            latest_run_id,
            next_recovery_message_id,
            restore_gate: Mutex::new(()),
            #[cfg(test)]
            fail_child_snapshot_query: Default::default(),
            #[cfg(test)]
            acceptance_reads: Default::default(),
        })
    }

    pub(crate) fn restore_record(
        &self,
        run_id: RunId,
    ) -> Result<Option<RunContextRecord>, StorageError> {
        Ok(self.restore_bundle(run_id)?.map(|bundle| bundle.record))
    }

    pub(crate) fn restore_bundle(
        &self,
        run_id: RunId,
    ) -> Result<Option<storage::thread_index::SnapshotBundle>, StorageError> {
        self.database
            .lock()
            .map_err(|error| StorageError::Io(error.to_string()))?
            .snapshot_bundle(&run_id.to_string())
            .map_err(storage::StorageError::from)
    }

    pub(crate) fn restore_parent(
        &self,
        run_id: RunId,
    ) -> Result<Option<Option<String>>, StorageError> {
        self.database
            .lock()
            .map_err(|error| StorageError::Io(error.to_string()))?
            .run_context_parent(&run_id.to_string())
    }

    pub(crate) fn ledger_entries(
        &self,
        run_id: RunId,
    ) -> Result<Vec<RunLedgerEntry>, StorageError> {
        self.database
            .lock()
            .map_err(|error| StorageError::Io(error.to_string()))?
            .run_ledger(&run_id.to_string())
    }
}

impl RunStore {
    pub(crate) fn host_input_origins(
        &self,
        prompt_ids: &[String],
    ) -> Result<Vec<storage::HostInputOrigin>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .host_input_origins(prompt_ids)
    }

    pub(crate) fn review_attachment_acceptances_for_lineage(
        &self,
        run_ids: &[String],
    ) -> Result<Vec<storage::ReviewEvidenceRow>, StorageError> {
        #[cfg(test)]
        self.acceptance_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .review_attachment_acceptances_for_lineage(run_ids)
    }

    pub(crate) fn review_evidence_for_lineage(
        &self,
        run_ids: &[String],
    ) -> Result<Vec<storage::ReviewEvidenceRow>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .review_evidence_for_lineage(run_ids)
    }

    pub(crate) fn review_lineage_ancestors(
        &self,
        run_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .review_lineage_ancestors(run_id)
    }

    /// Resolve the review root's lane through a runtime thread binding or a saved
    /// binding, then verify the exact root in the thread and lane ledgers. A legacy
    /// name lookup alone (or a claimed lane id in text) cannot establish membership.
    pub(crate) fn review_lane(
        &self,
        root: &str,
        live_thread: Option<&str>,
    ) -> Result<Option<storage::lanes::LaneRecord>, StorageError> {
        self.with_database(|db| {
            let saved = db.thread_of_run(root)?;
            let Some(thread_id) =
                live_thread.or(saved.as_ref().map(|binding| binding.thread_id.as_str()))
            else {
                return Ok(None);
            };
            let thread = db.thread(thread_id)?;
            let lane = db.lane_by_thread(thread_id)?;
            let invalid =
                || StorageError::Serialization("review lane binding cannot be verified".into());
            let Some(lane) = lane else {
                if thread.is_some_and(|thread| {
                    thread.lineage_kind == Some(storage::threads::ThreadLineageKind::Lane)
                        && thread.fork_point_run_id.is_none()
                }) {
                    return Err(invalid());
                }
                return Ok(None);
            };
            if lane.root_run_id.as_deref() != Some(root)
                || !thread.is_some_and(|thread| thread.root_run_id.as_deref() == Some(root))
                || saved.as_ref().is_none_or(|binding| {
                    binding.thread_id != thread_id
                        || binding.root_run_id != root
                        || binding.depth != 0
                })
            {
                return Err(invalid());
            }
            Ok(Some(lane))
        })
    }

    pub(crate) fn review_lineage_edges(
        &self,
        run_id: &str,
    ) -> Result<Vec<storage::LineageEdge>, StorageError> {
        self.database
            .lock()
            .map_err(|e| StorageError::Io(e.to_string()))?
            .review_lineage_edges(run_id)
    }
}

/// The explicitly recorded lineage of a run and the stored evidence targeting it.
/// Input receipts are not read here.
pub(crate) struct LineageEvidence {
    pub(crate) root_run_id: String,
    pub(crate) lineage: Vec<String>,
    pub(crate) rows: Vec<storage::ReviewEvidenceRow>,
}

/// Read the lineage of `run_id` (its ancestors, then itself), the single root it
/// has, and the stored evidence of that lineage in `created_at_ns, id` order.
pub(crate) fn review_lineage_evidence(
    store: &RunStore,
    run_id: &str,
) -> Result<LineageEvidence, StorageError> {
    let mut lineage = store.review_lineage_ancestors(run_id)?;
    lineage.push(run_id.to_owned());
    let rows = store.review_evidence_for_lineage(&lineage)?;
    let mut roots = Vec::new();
    for ancestor in &lineage {
        if store.review_lineage_edges(ancestor)?.is_empty() {
            roots.push(ancestor.clone());
        }
    }
    if roots.len() != 1 {
        return Err(StorageError::Serialization(
            "review lineage has no unique root".into(),
        ));
    }
    Ok(LineageEvidence {
        root_run_id: roots.remove(0),
        lineage,
        rows,
    })
}

/// Rebuild only explicitly recorded ancestry, never inferred message roles or summaries.
pub(crate) fn materialize_review_context(
    store: &RunStore,
    run_id: RunId,
) -> Result<crate::escalation_review::ReviewRunContext, StorageError> {
    use crate::escalation_review::{ReviewRunContext, SharedUserRequests};
    let LineageEvidence {
        root_run_id,
        lineage,
        rows,
    } = review_lineage_evidence(store, &run_id.to_string())?;
    let acceptances = store.review_attachment_acceptances_for_lineage(&lineage)?;
    if lineage.len() == 1 && rows.is_empty() && store.review_lane(&root_run_id, None)?.is_none() {
        return Err(StorageError::Serialization(
            "review lineage is unavailable for legacy run".into(),
        ));
    }
    Ok(ReviewRunContext {
        root_run_id,
        lineage_run_ids: lineage,
        user_requests: std::sync::Arc::new(Mutex::new(SharedUserRequests::restored(
            rows.into_iter().map(request_from_evidence).collect(),
            acceptances.into_iter().map(request_from_evidence).collect(),
        ))),
        delegation_chain: Vec::new(),
        loaded_skills: Vec::new(),
    })
}

pub(crate) fn request_from_evidence(
    row: storage::ReviewEvidenceRow,
) -> crate::escalation_review::UserRequest {
    use crate::escalation_review::{UserQuestionContext, UserRequest};
    UserRequest {
        target_run_id: row.target_run_id,
        text: row.text,
        in_reply_to: row.in_reply_to_question_id.map(|id| UserQuestionContext {
            id,
            title: row.in_reply_to_title.unwrap_or_default(),
        }),
        // This optional assistant-authored annotation cannot invalidate user evidence.
        reference_context: row
            .reference_context
            .and_then(|json| serde_json::from_str(&json).ok()),
        evidence: crate::escalation_review::EvidenceRef {
            id: Some(row.id),
            kind: Some(row.kind),
        },
        attachments: row.attachments,
    }
}

/// Replace the contents, not the Arc: all live descendants retain the same fence.
/// The caller serializes materialization and host writes with review_runs.
pub(crate) fn resync_review_context(
    store: &RunStore,
    run: &crate::escalation_review::ReviewRunContext,
    lineage_run_ids: &[String],
) -> Result<(), StorageError> {
    let mut shared = run
        .user_requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let result = (|| {
        let mut lineage = Vec::new();
        for id in lineage_run_ids {
            lineage.extend(store.review_lineage_ancestors(id)?);
            lineage.push(id.clone());
        }
        lineage.sort();
        lineage.dedup();
        let rows = store.review_evidence_for_lineage(&lineage)?;
        let acceptances = store.review_attachment_acceptances_for_lineage(&lineage)?;
        Ok((rows, acceptances))
    })();
    shared.evidence_revision += 1;
    match result {
        Ok((rows, acceptances)) => {
            shared.requests = rows.into_iter().map(request_from_evidence).collect();
            shared.attached = acceptances.into_iter().map(request_from_evidence).collect();
            shared.synced = true;
            Ok(())
        }
        Err(error) => {
            shared.synced = false;
            Err(error)
        }
    }
}

/// ID of the evidence row recording `answer` to `question_id`, as the question
/// flow stores it.
pub(crate) fn answer_evidence_id(
    root: &str,
    recipient: &str,
    answer: &str,
    question_id: &str,
) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{:x}",
        Sha256::digest(format!(
            "{root}|{recipient}|user_answer|{answer}|{question_id}"
        ))
    )
}

pub(crate) fn evidence_row(
    root: &str,
    target: &str,
    kind: &str,
    text: &str,
) -> storage::ReviewEvidenceRow {
    evidence_row_with_attachments(root, target, kind, text, Vec::new())
}

/// Evidence for a user message with the skill bodies expanded from its `@name`
/// mentions. Without attachments the row is the one [`evidence_row`] gives, so
/// existing keys do not move; with them the key also covers the canonical JSON
/// of the attachments, so the same words with different skills are different
/// evidence.
pub(crate) fn evidence_row_with_attachments(
    root: &str,
    target: &str,
    kind: &str,
    text: &str,
    attachments: Vec<storage::EvidenceAttachment>,
) -> storage::ReviewEvidenceRow {
    use sha2::{Digest, Sha256};
    let mut key = format!("{root}|{target}|{kind}|{text}|");
    if !attachments.is_empty() {
        // Serializing plain strings cannot fail.
        let canonical = serde_json::to_string(&attachments).unwrap_or_default();
        key.push_str(&format!("{:x}", Sha256::digest(canonical)));
    }
    storage::ReviewEvidenceRow {
        id: format!("{:x}", Sha256::digest(key)),
        root_run_id: root.into(),
        target_run_id: target.into(),
        kind: kind.into(),
        text: text.into(),
        in_reply_to_question_id: None,
        in_reply_to_title: None,
        reference_kind: None,
        reference_context: None,
        attachments,
        created_at_ns: review_time_ns(),
    }
}

pub(crate) fn review_time_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod review_tests {
    use super::*;

    #[test]
    fn resync_keeps_shared_arc_and_lineage_on_failure_then_recovers_full_reference() {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("review.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let store = RunStore::open(&config, storage.handle()).unwrap();
        let root = crate::run_ids::RunIds::default().next();
        let mut row = evidence_row(
            &root.to_string(),
            &root.to_string(),
            "host_chat",
            "real reply",
        );
        let reference = crate::escalation_review::ReferenceContext {
            text: "assistant context".into(),
            source_run_id: root.to_string(),
            turn_end: 12,
        };
        row.reference_kind = Some("assistant_context_v1".into());
        row.reference_context = Some(serde_json::to_string(&reference).unwrap());
        store.handle.record_review_evidence(&[row]).unwrap();
        let review = materialize_review_context(&store, root).unwrap();
        let shared = review.user_requests.clone();
        let lineage = review.lineage_run_ids.clone();
        review.mark_unsynced();
        let before = review.stamp();
        resync_review_context(&store, &review, &lineage).unwrap();
        assert!(std::sync::Arc::ptr_eq(&shared, &review.user_requests));
        assert!(review.stamp().synced);
        assert!(review.stamp().revision > before.revision);
        assert_eq!(review.requests().0[0].reference_context, Some(reference));
        store
            .handle
            .record_review_lineage_edge(&[storage::LineageEdge {
                child_run_id: root.to_string(),
                parent_run_id: root.to_string(),
                created_at_ns: 0,
            }])
            .unwrap();
        assert!(resync_review_context(&store, &review, &lineage).is_err());
        assert!(!review.stamp().synced);
        assert_eq!(review.lineage_run_ids, lineage);
        assert!(std::sync::Arc::ptr_eq(&shared, &review.user_requests));
    }

    #[test]
    fn materialize_uses_edges_not_cached_root_or_evidence_kind_and_keeps_bad_reference_text() {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("review.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let store = RunStore::open(&config, storage.handle()).unwrap();
        let root = crate::run_ids::RunIds::default().next();
        let child = crate::run_ids::RunIds::default().next();
        let mut row = evidence_row(
            "untrusted-cache",
            &root.to_string(),
            "unknown-kind",
            "real human text",
        );
        row.reference_context = Some("invalid JSON".into());
        store.handle.record_review_evidence(&[row]).unwrap();
        store
            .handle
            .record_review_lineage_edge(&[storage::LineageEdge {
                child_run_id: child.to_string(),
                parent_run_id: root.to_string(),
                created_at_ns: 0,
            }])
            .unwrap();
        let review = materialize_review_context(&store, child).unwrap();
        assert_eq!(review.root_run_id, root.to_string());
        assert_eq!(review.requests().0[0].text, "real human text");
        assert!(review.requests().0[0].reference_context.is_none());
        assert!(
            materialize_review_context(&store, crate::run_ids::RunIds::default().next()).is_err()
        );
    }

    fn attachment(name: &str, body: &str) -> storage::EvidenceAttachment {
        storage::EvidenceAttachment {
            name: name.into(),
            scope: "user".into(),
            body: body.into(),
        }
    }

    #[test]
    fn evidence_without_attachments_keeps_its_key_and_attachments_change_it() {
        let plain = evidence_row("root", "run", "host_chat", "use @review");
        assert_eq!(
            plain.id,
            evidence_row_with_attachments("root", "run", "host_chat", "use @review", Vec::new()).id
        );
        let review = evidence_row_with_attachments(
            "root",
            "run",
            "host_chat",
            "use @review",
            vec![attachment("review", "steps")],
        );
        let again = evidence_row_with_attachments(
            "root",
            "run",
            "host_chat",
            "use @review",
            vec![attachment("review", "steps")],
        );
        let other_body = evidence_row_with_attachments(
            "root",
            "run",
            "host_chat",
            "use @review",
            vec![attachment("review", "other steps")],
        );
        assert_ne!(plain.id, review.id);
        assert_eq!(review.id, again.id);
        assert_ne!(review.id, other_body.id);
        assert_eq!(review.attachments, vec![attachment("review", "steps")]);
    }

    #[test]
    fn a_request_restored_from_evidence_carries_its_attachments() {
        let row = evidence_row_with_attachments(
            "root",
            "run",
            "host_chat",
            "use @review",
            vec![attachment("review", "steps")],
        );
        let request = request_from_evidence(row);
        assert_eq!(request.text, "use @review");
        assert_eq!(request.attachments, vec![attachment("review", "steps")]);
    }

    #[test]
    fn acceptances_keep_order_and_repeats_of_one_immutable_evidence_row() {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("acceptances.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let store = RunStore::open(&config, storage.handle()).unwrap();
        let root = crate::run_ids::RunIds::default().next();
        let target = root.to_string();
        let row = |body: &str| {
            evidence_row_with_attachments(
                &target,
                &target,
                "host_chat",
                "use @demo",
                vec![attachment("demo", body)],
            )
        };
        // The same words and skill, then the skill changed, then the first again.
        for (index, body) in ["first", "second", "first"].into_iter().enumerate() {
            let row = row(body);
            let receipt = storage::HostInputReceipt {
                provenance: storage::HostInputProvenance::User,
                prompt_id: format!("prompt-{index}"),
                run_id: target.clone(),
                root_run_id: target.clone(),
                text: "use @demo".into(),
                status: storage::HostInputStatus::Accepted,
                reason: None,
                accepted_at_ns: 1,
                status_at_ns: 1,
                evidence_id: Some(row.id.clone()),
            };
            store
                .handle
                .append_host_input_accepted(&[row], &[], None, &receipt)
                .unwrap();
        }
        let review = materialize_review_context(&store, root).unwrap();
        // Evidence is immutable and keyed by content: the repeat is not a new row.
        assert_eq!(review.requests().0.len(), 2);
        let bodies: Vec<_> = review
            .attached_requests()
            .iter()
            .map(|request| request.attachments[0].body.clone())
            .collect();
        assert_eq!(bodies, ["first", "second", "first"]);
    }
}

#[cfg(test)]
mod open_tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn open_reports_a_stored_run_id_that_does_not_parse_with_its_concrete_cause() {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("invalid-run-id.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let valid = crate::run_ids::RunIds::default().next().to_string();
        storage
            .handle()
            .record_review_evidence(&[evidence_row(&valid, "not-a-run-id", "host_chat", "text")])
            .unwrap();
        let error = RunStore::open(&config, storage.handle())
            .err()
            .expect("an unparseable stored run ID must fail the open");
        let RunStoreOpenError::InvalidPersistedRunId(parse) = &error else {
            panic!("expected InvalidPersistedRunId, got {error:?}");
        };
        assert_eq!(parse, &"not-a-run-id".parse::<RunId>().unwrap_err());
        let source = error.source().expect("the parse error is the source");
        assert!(source.downcast_ref::<ParseRunIdError>().is_some());
        assert!(
            !matches!(error, RunStoreOpenError::Storage(_)),
            "a bad stored ID is not a database failure"
        );
    }

    #[test]
    fn open_keeps_a_database_failure_as_the_storage_error_source() {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("kept.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        std::fs::remove_file(&config.db_path).unwrap();
        std::fs::create_dir(&config.db_path).unwrap();
        let error = RunStore::open(&config, storage.handle())
            .err()
            .expect("a directory in place of the database must fail the open");
        assert!(matches!(error, RunStoreOpenError::Storage(_)), "{error:?}");
        let source = error.source().expect("the storage error is the source");
        assert!(source.downcast_ref::<StorageError>().is_some());
    }
}

#[cfg(test)]
mod learning_window_tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn learning_window_preserves_storage_and_lock_causes() {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("learning.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let store = RunStore::open(&config, storage.handle()).unwrap();
        let missing = "missing-root";
        let Err(error) = store.learning_window(missing, &[]) else {
            panic!("a missing root must not yield a window");
        };
        assert!(
            error
                .source()
                .is_some_and(|source| source.is::<StorageError>())
        );

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = store.database.lock().unwrap();
            panic!("poison the run store lock");
        }));
        assert!(panic.is_err());
        let Err(error) = store.learning_window(missing, &[]) else {
            panic!("a poisoned lock must not yield a window");
        };
        assert!(
            error
                .source()
                .is_some_and(|source| source.is::<PoisonError<()>>())
        );
    }
}

/// Which outside source a hidden history message came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoticeKind {
    Discord,
    Github,
    GithubCandidate,
    GithubInbox,
}

impl RunStore {
    /// Raw message indexes of `messages_json` that the stored provenance says are Discord or
    /// GitHub notices, and which. The provenance must belong to exactly these bytes: a saved history whose
    /// sidecar is missing, unverified or from another revision is refused rather than shown
    /// without it.
    ///
    /// `github` is the runtime when it has a GitHub delivery sink; without one no GitHub receipt
    /// is looked up.
    pub(crate) fn notice_messages(
        &self,
        run_id: &str,
        messages_json: &str,
        github: Option<&crate::AgentRuntime>,
    ) -> Result<std::collections::BTreeMap<usize, NoticeKind>, String> {
        use storage::thread_index::BlockOrigin;
        fn notice_kind(origin: &BlockOrigin) -> Option<NoticeKind> {
            match origin {
                BlockOrigin::DiscordNotice { .. }
                | BlockOrigin::DiscordCandidate { .. }
                | BlockOrigin::DiscordOutcome { .. } => Some(NoticeKind::Discord),
                BlockOrigin::GithubNotice { .. } => Some(NoticeKind::Github),
                BlockOrigin::GithubCandidate { .. } => Some(NoticeKind::GithubCandidate),
                BlockOrigin::GithubInbox { .. } => Some(NoticeKind::GithubInbox),
                BlockOrigin::ForkCopy {
                    original_origin, ..
                } => notice_kind(original_origin),
                _ => None,
            }
        }
        let bundle = self
            .database
            .lock()
            .map_err(|_| "store unavailable".to_owned())?
            .snapshot_bundle(run_id)
            .map_err(|_| "snapshot unavailable".to_owned())?
            .ok_or_else(|| "snapshot missing".to_owned())?;
        if bundle.record.messages_json != messages_json {
            return Err("snapshot changed".into());
        }
        // A history without a usable sidecar predates provenance and holds no notice, except
        // an intake conversation's and a lead's that took a candidate: those cannot be shown
        // without knowing which messages are outside activity. A saved history that never took
        // one stays readable as it was. A receipt that cannot be looked up is not taken for one.
        let intake = serde_json::from_str::<serde_json::Value>(&bundle.record.config_json)
            .ok()
            .is_none_or(|config| {
                ["discord_intake", "github_intake"]
                    .iter()
                    .any(|marker| config.get(marker).is_some_and(|value| !value.is_null()))
            });
        let intake = intake
            || self
                .handle
                .discord_candidate_received_by(run_id.to_owned())
                .unwrap_or(false);
        let intake = match github {
            None => intake,
            Some(runtime) => {
                // Unlike a missing answer, a failed lookup is never "not received".
                let found = self
                    .handle
                    .github_candidate_received_by(run_id.to_owned())
                    .map_err(|_| "receipts unavailable".to_owned())?;
                if found.unreadable > 0 {
                    runtime.lane_delivery_diagnostic(
                        run_id.parse().ok(),
                        "github_candidate_receipt_unreadable",
                        &found.unreadable.to_string(),
                    );
                }
                intake || found.received
            }
        };
        let Some(sidecar) = bundle.provenance else {
            return if intake {
                Err("provenance missing".into())
            } else {
                Ok(Default::default())
            };
        };
        if intake
            && matches!(
                sidecar.status,
                storage::thread_index::ProvenanceStatus::Unknown { .. }
            )
        {
            return Err("provenance unverified".into());
        }
        Ok(sidecar
            .map
            .messages
            .iter()
            .filter_map(|message| {
                let kind = message
                    .blocks
                    .iter()
                    .find_map(|block| notice_kind(&block.origin))?;
                Some((message.raw_index, kind))
            })
            .collect())
    }
}

/// Keeps the questions of groups that are provably whole, in their original order. A
/// group missing a member (a row that no longer reads) is dropped as a unit, so no
/// consumer sees part of a group as a complete one.
pub(crate) fn whole_groups_only(
    questions: Vec<event_bus::UserQuestion>,
) -> Vec<event_bus::UserQuestion> {
    let order: std::collections::HashMap<String, usize> = questions
        .iter()
        .enumerate()
        .map(|(position, question)| (question.id.clone(), position))
        .collect();
    let mut whole: Vec<event_bus::UserQuestion> = event_bus::QuestionGroups::assemble(questions)
        .complete
        .into_iter()
        .flatten()
        .collect();
    whole.sort_by_key(|question| order[&question.id]);
    whole
}
