//! The review context a restored delegated child gets from its saved lineage (#1538).
use super::*;
use crate::escalation_review::{
    ReviewError, ReviewRunContext, UnsyncedCause, review_probe::ReviewProbe,
};

const TASK: &str = "Update the project notes";
const ANSWER: &str = "docs/notes.md only";
const CHILD_ONLY: &str = "child only";

struct Saved {
    runtime: AgentRuntime,
    storage: storage::Storage,
    root: RunId,
    child: RunId,
    _directory: tempfile::TempDir,
}

impl Saved {
    /// A root with its own input and a host answer, and a child of it, as a previous
    /// process left them. `edge` saves the child's edge to the root.
    fn new(edge: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: directory.path().join("restored-child.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(32));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(ToolExecutor::new(bus)),
            Arc::new(crate::escalation_review::support::ScriptedModel::new([])),
        )
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let root = runtime.reserve_run_id();
        let child = runtime.reserve_run_id();
        let (root_id, child_id) = (root.to_string(), child.to_string());
        let mut answer = crate::run_store::evidence_row(&root_id, &root_id, "user_answer", ANSWER);
        answer.in_reply_to_question_id = Some("question-1".into());
        answer.in_reply_to_title = Some("Notes: which file?".into());
        storage
            .handle()
            .record_review_evidence(&[
                crate::run_store::evidence_row(&root_id, &root_id, "host_chat", TASK),
                answer,
                crate::run_store::evidence_row(&root_id, &child_id, "host_chat", CHILD_ONLY),
            ])
            .unwrap();
        let saved = Self {
            runtime,
            storage,
            root,
            child,
            _directory: directory,
        };
        if edge {
            saved.record_edge(child, root);
        }
        saved
    }

    fn record_edge(&self, child: RunId, parent: RunId) {
        self.storage
            .handle()
            .record_review_lineage_edge(&[storage::LineageEdge {
                child_run_id: child.to_string(),
                parent_run_id: parent.to_string(),
                created_at_ns: 0,
            }])
            .unwrap();
    }

    fn review(&self, run: RunId) -> Option<ReviewRunContext> {
        self.runtime
            .shared
            .review_runs
            .lock()
            .unwrap()
            .get(&run)
            .cloned()
    }

    /// Registers the root as a live run would be: materialized from the saved evidence.
    fn register_root(&self) -> ReviewRunContext {
        let store = self.runtime.shared.run_store.get().unwrap();
        let review = crate::run_store::materialize_review_context(store, self.root).unwrap();
        self.runtime
            .shared
            .review_runs
            .lock()
            .unwrap()
            .insert(self.root, review.clone());
        review
    }

    /// The texts the run can see, in byte order: stored evidence has no stable order.
    fn texts(review: &ReviewRunContext) -> Vec<String> {
        let mut texts: Vec<_> = review
            .requests()
            .0
            .into_iter()
            .map(|request| request.text)
            .collect();
        texts.sort();
        texts
    }
}

fn restored_state() -> RestoredState {
    RestoredState {
        saved_children: Default::default(),
        model_system: None,
        archive_cache_diagnostic: None,
        input_selection_transition: None,
        recovery_waits: Vec::new(),
        tool_descriptions: None,
        mcp_snapshot: None,
        harness_notice_pending: false,
        provenance: Default::default(),
        snapshot_revision: crate::restore::revision::SnapshotRevision::fresh(),
        responses_replay: Default::default(),
        host_inputs: Vec::new(),
        cache_observation: None,
        reasoning_pin: None,
        image_targets: Default::default(),
        sdk_unsent_basis: false,
        cloud_interruptions: None,
        sdk_wake: Default::default(),
        sdk_safe_stop: None,
        sdk_batch_return_unknown: None,
        sdk_stop_proven: false,
        sdk_unattended_boundary: false,
        sdk_user_origin: false,
        previous_end_cause: None,
        admission_reservation: None,
        turn: None,
        boundary_pending: false,
        continuity: Default::default(),
        pending_reference_id: None,
        messages: vec![],
        checkpoints: vec![],
        trigger: None,
        turn_completed: true,
        saved_turn_completed: true,
        saved_run_id: None,
        idle_turn_observed: false,
        sdk_finished: None,
        allowed_directories: Default::default(),
        allowed_instructions: Default::default(),
        project_rule_injections: Default::default(),
        plan_notice: Default::default(),
        plan_reminder: Default::default(),
        loaded_skills: Vec::new(),
    }
}

#[tokio::test]
async fn registered_restored_child_shares_its_roots_requests_before_it_runs() {
    let saved = Saved::new(true);
    let runtime = &saved.runtime;
    let root = saved.register_root();
    let (child, parent) = (saved.child, saved.root);
    let trigger = AgentMessage {
        message_id: "trigger".into(),
        sender_run_id: parent.to_string(),
        recipient_run_id: child.to_string(),
        kind: AgentMessageKind::Send,
        content: "continue".into(),
        reply_to: None,
    };
    let scratch_key = runtime.scratch_key(child);
    {
        let mut intents = runtime.shared.spawn_intents.lock().unwrap();
        let mut admissions = runtime.shared.admissions.lock().unwrap();
        let execution =
            AgentRuntime::prepare_restored_execution(child, Some(parent), &intents).unwrap();
        AgentRuntime::install_restored_execution(
            child,
            Some(parent),
            &mut intents,
            &mut admissions,
            &execution,
        );
        runtime
            .register_restored(
                &mut lock_runs(&runtime.shared.runs),
                scratch_key,
                &intents,
                execution,
                (
                    child,
                    Some(parent),
                    Role::Worker,
                    RunConfig::default(),
                    parent,
                ),
                restored_state(),
                &trigger,
                None,
                false,
            )
            .unwrap();
    }
    // The context is made on the child's own task before the run loop starts, so it is
    // there once the child, cancelled before it ever ran, has ended.
    runtime.cancel(child).unwrap();
    runtime.wait(child).await.unwrap();
    let review = saved
        .review(child)
        .expect("the restored child has a review context");
    assert!(Arc::ptr_eq(&review.user_requests, &root.user_requests));
    assert!(review.stamp().synced);
    assert_eq!(Saved::texts(&review), [TASK, CHILD_ONLY, ANSWER]);
    assert_eq!(
        Saved::texts(&root),
        [TASK, ANSWER],
        "input addressed to the child is not visible to the root"
    );
}

#[tokio::test]
async fn without_a_live_root_entry_the_saved_evidence_alone_builds_a_synced_context() {
    let saved = Saved::new(true);
    assert!(saved.runtime.shared.review_runs.lock().unwrap().is_empty());
    saved
        .runtime
        .prepare_restored_child_review(saved.child, saved.root);
    let review = saved.review(saved.child).expect("context for the child");
    assert_eq!(review.root_run_id, saved.root.to_string());
    assert!(review.stamp().synced);
    assert_eq!(Saved::texts(&review), [TASK, CHILD_ONLY, ANSWER]);
    assert!(saved.review(saved.root).is_none());
}

#[tokio::test]
async fn child_without_a_saved_edge_to_its_parent_gets_no_context_even_with_its_own_evidence() {
    let saved = Saved::new(false);
    saved
        .runtime
        .prepare_restored_child_review(saved.child, saved.root);
    assert!(saved.review(saved.child).is_none());
    let probe = ReviewProbe::auto(&saved.runtime, saved.child).await;
    assert!(probe.requests.is_empty(), "{}", probe.outcome());
    assert_eq!(
        probe.denial(),
        ReviewError::Unsynced(UnsyncedCause::NoContext).to_string()
    );
}

#[tokio::test]
async fn failed_resync_of_the_shared_requests_leaves_the_child_on_them_unsynced() {
    let saved = Saved::new(true);
    let root = saved.register_root();
    // Another run shares the root's requests and has a cyclic saved lineage: only the
    // resync over the union of lineages fails, the child's own lineage is valid.
    let other = saved.runtime.reserve_run_id();
    saved.record_edge(other, other);
    saved.runtime.shared.review_runs.lock().unwrap().insert(
        other,
        ReviewRunContext {
            lineage_run_ids: vec![root.root_run_id.clone(), other.to_string()],
            ..root.clone()
        },
    );
    saved
        .runtime
        .prepare_restored_child_review(saved.child, saved.root);
    let review = saved.review(saved.child).expect("context for the child");
    assert!(Arc::ptr_eq(&review.user_requests, &root.user_requests));
    assert!(!review.stamp().synced);
    assert!(!root.stamp().synced);
    let probe = ReviewProbe::auto(&saved.runtime, saved.child).await;
    assert!(probe.requests.is_empty(), "{}", probe.outcome());
    assert_eq!(
        probe.denial(),
        ReviewError::Unsynced(UnsyncedCause::ResyncFailed).to_string()
    );
}

#[tokio::test]
async fn existing_child_context_is_neither_replaced_nor_resynced_by_another_restore() {
    let saved = Saved::new(true);
    saved.register_root();
    saved
        .runtime
        .prepare_restored_child_review(saved.child, saved.root);
    let before = saved.review(saved.child).unwrap();
    before.mark_unsynced();
    let stamp = before.stamp();
    saved
        .runtime
        .prepare_restored_child_review(saved.child, saved.root);
    let after = saved.review(saved.child).unwrap();
    assert!(Arc::ptr_eq(&before.user_requests, &after.user_requests));
    assert_eq!(after.stamp(), stamp);
    assert!(!after.stamp().synced);
}
