//! What the final-review evidence collector reads from the registry, and what it refuses.

use super::*;
use crate::escalation_review::final_reviews::FinalReviewSource;
use crate::escalation_review::final_reviews::{self, Target};
use crate::{AgentInvocationContext, AgentModel, ReviewBasis, Role, RunConfig};
use config::ChainEntryConfig;
use providers::{ChatResponse, Message, ToolSpec};
use std::sync::Arc;

const THREAD: &str = "thread-1";
const REPO: &str = "turtton/evorch";
const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Pending;
#[async_trait::async_trait]
impl AgentModel for Pending {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        std::future::pending().await
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "pending".into()
    }
}

fn verdict(sha: &str, declared: &str, verdict: &str) -> String {
    format!("Reviewed the change.\n\nEVORCH_PR_REVIEW_V1 {REPO} 12 {sha} {declared} {verdict}\n")
}

fn target() -> Target {
    Target {
        repo: final_reviews::repo_parts_for_test(REPO),
        number: 12,
        head: final_reviews::head_sha_for_test(SHA_A),
    }
}

struct World {
    runtime: AgentRuntime,
    root: RunId,
    worker: RunId,
    merge: RunId,
}

impl World {
    fn new() -> Self {
        let bus = Arc::new(event_bus::EventBus::new(256));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(Pending),
        );
        let root_id = runtime.reserve_run_id();
        runtime.bind_thread_root(THREAD, root_id).unwrap();
        let root = runtime
            .spawn_reserved(
                root_id,
                None,
                Role::Orchestrator,
                "root",
                RunConfig {
                    conversation: true,
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let worker = runtime
            .delegate_background_as_child(root, Role::Worker, "work", RunConfig::default())
            .unwrap();
        let merge = runtime
            .delegate_background_as_child(root, Role::Worker, "merge", RunConfig::default())
            .unwrap();
        Self {
            runtime,
            root,
            worker,
            merge,
        }
    }

    fn reviewer(&self, worker: RunId) -> RunId {
        self.reviewer_with(
            self.root,
            RunConfig {
                review_basis: Some(ReviewBasis {
                    worker,
                    models: vec![ChainEntryConfig::route("reviewer")],
                }),
                ..Default::default()
            },
        )
    }

    fn reviewer_with(&self, parent: RunId, config: RunConfig) -> RunId {
        self.runtime
            .delegate_background_as_child(parent, Role::Reviewer, "review", config)
            .unwrap()
    }

    fn done(&self, run: RunId, output: Option<String>) {
        let mut runs = lock_runs(&self.runtime.shared.runs);
        let entry = runs.get_mut(&run).unwrap();
        entry.phase_tx.send_replace(AgentRunPhase::Done);
        let (_, rx) = tokio::sync::watch::channel(output);
        entry.result_rx = rx;
        entry.idle_turn = None;
    }

    fn turn(&self, run: RunId, output: Option<String>, attachable: bool, generation: u64) {
        let mut runs = lock_runs(&self.runtime.shared.runs);
        let entry = runs.get_mut(&run).unwrap();
        entry.phase_tx.send_replace(AgentRunPhase::Waiting);
        entry.idle_turn = Some(IdleTurn {
            output,
            attachable,
            notice: crate::mailbox::CompletionNotice::new(entry.parent, run, generation),
        });
    }

    fn phase(&self, run: RunId, phase: AgentRunPhase) {
        let mut runs = lock_runs(&self.runtime.shared.runs);
        runs.get_mut(&run).unwrap().phase_tx.send_replace(phase);
    }

    fn candidates(&self) -> Option<Vec<FinalReviewSource>> {
        self.runtime
            .final_review_candidates(self.merge)
            .map(|candidates| candidates.sources)
    }

    fn select(&self) -> Option<final_reviews::FinalReviewsSet> {
        let candidates = self.runtime.final_review_candidates(self.merge)?;
        final_reviews::select(
            candidates.parent,
            &candidates.thread,
            &target(),
            candidates.sources,
        )
    }
}

// Given: a registered Reviewer under the merge's parent with a review_of basis and a completed
// output for the merge's head / When: the item is selected / Then: it carries the declared line
// and the watch names the same run
#[tokio::test]
async fn a_registered_completed_reviewer_supplies_the_item() {
    let world = World::new();
    let reviewer = world.reviewer(world.worker);
    world.done(reviewer, Some(verdict(SHA_A, "PRIMARY", "APPROVE")));
    let set = world.select().expect("a matching approval");
    let json = serde_json::to_value(&set.item).unwrap();
    assert_eq!(json["repo"], REPO);
    assert_eq!(json["pull_request"], 12);
    assert_eq!(json["head_sha"], SHA_A);
    assert_eq!(json["reviews"][0]["worker"], world.worker.to_string());
    assert_eq!(json["reviews"][0]["reviewer"], reviewer.to_string());
    assert_eq!(json["reviews"][0]["declared"], "PRIMARY");
    assert_eq!(json["reviews"][0]["verdict"], "APPROVE");
    assert_eq!(set.watch.reviews.len(), 1);
    assert_eq!(set.watch.reviews[0].reviewer, reviewer);
    let generation = lock_runs(&world.runtime.shared.runs)
        .get(&reviewer)
        .unwrap()
        .completion_notice
        .generation;
    assert_eq!(set.watch.reviews[0].generation, generation);
    assert!(!set.watch.reviews[0].output_ref.is_empty());
}

// Given: the same reviewer as an attachable completed interactive turn / When: selected / Then:
// the item is still presented and its watch records the turn kind and generation
#[tokio::test]
async fn an_attachable_completed_turn_is_a_source() {
    let world = World::new();
    let reviewer = world.reviewer(world.worker);
    world.turn(
        reviewer,
        Some(verdict(SHA_A, "PRIMARY", "APPROVE")),
        true,
        41,
    );
    let set = world.select().expect("a matching approval");
    assert_eq!(set.watch.reviews[0].kind, OutputKind::TurnCompleted);
    assert_eq!(set.watch.reviews[0].generation, 41);
    world.turn(
        reviewer,
        Some(verdict(SHA_A, "PRIMARY", "APPROVE")),
        false,
        42,
    );
    assert!(
        world.candidates().is_none(),
        "a non-attachable turn is not a source"
    );
}

// Given: a registered candidate that is running, failed, cancelled, still waiting, has no
// output or has an unknown provenance / When: collected / Then: nothing is presented, even
// when another candidate would approve
#[tokio::test]
async fn an_unknown_completion_is_not_made_up_by_another_approval() {
    let world = World::new();
    let good = world.reviewer(world.worker);
    let other = world.reviewer(world.worker);
    world.done(good, Some(verdict(SHA_A, "PRIMARY", "APPROVE")));
    for phase in [
        AgentRunPhase::Pending,
        AgentRunPhase::Running,
        AgentRunPhase::Waiting,
        AgentRunPhase::Error,
        AgentRunPhase::Stopped,
    ] {
        world.phase(other, phase);
        assert!(world.candidates().is_none(), "{phase:?}");
    }
    world.done(other, None);
    assert!(world.candidates().is_none(), "no output");
    world.done(other, Some(" \n".into()));
    assert!(world.candidates().is_none(), "blank output");
    world.done(other, Some("no verdict line".into()));
    assert!(world.select().is_none(), "an unreadable target");
    world.done(other, Some(verdict(SHA_B, "PRIMARY", "APPROVE")));
    let set = world.select().expect("the good reviewer still matches");
    assert_eq!(set.item.reviews.len(), 1);
    lock_runs(&world.runtime.shared.runs)
        .get_mut(&other)
        .unwrap()
        .review_source_current = false;
    assert!(world.candidates().is_none(), "a restored endpoint");
    lock_runs(&world.runtime.shared.runs)
        .get_mut(&good)
        .unwrap()
        .review_source_current = false;
    assert!(world.candidates().is_none(), "the only source is restored");
}

// Given: siblings that fail the relation or basis rules / When: collected / Then: they are not
// candidates and do not block a valid one
#[tokio::test]
async fn relation_and_basis_failures_are_not_candidates() {
    let world = World::new();
    let good = world.reviewer(world.worker);
    world.done(good, Some(verdict(SHA_A, "PRIMARY", "APPROVE")));
    // A Reviewer with a category, without a basis, under another parent, or of another role.
    let category = world.reviewer_with(
        world.root,
        RunConfig {
            category: Some("plan-review".into()),
            review_basis: Some(ReviewBasis {
                worker: world.worker,
                models: vec![],
            }),
            ..Default::default()
        },
    );
    world.done(category, Some(verdict(SHA_A, "PRIMARY", "APPROVE")));
    let no_basis = world.reviewer_with(world.root, RunConfig::default());
    world.done(no_basis, Some(verdict(SHA_A, "PRIMARY", "APPROVE")));
    let other_parent = world.reviewer(world.worker);
    lock_runs(&world.runtime.shared.runs)
        .get_mut(&other_parent)
        .unwrap()
        .parent = Some(RunId::new(999));
    world.done(other_parent, Some(verdict(SHA_A, "PRIMARY", "APPROVE")));
    let other_thread = world.reviewer(world.worker);
    lock_runs(&world.runtime.shared.runs)
        .get_mut(&other_thread)
        .unwrap()
        .review_thread = Some("other-thread".into());
    world.done(other_thread, Some(verdict(SHA_A, "PRIMARY", "APPROVE")));
    let planner = world
        .runtime
        .delegate_background_as_child(world.root, Role::Planner, "plan", RunConfig::default())
        .unwrap();
    let invalid_worker = world.reviewer_with(
        world.root,
        RunConfig {
            review_basis: Some(ReviewBasis {
                worker: planner,
                models: vec![],
            }),
            ..Default::default()
        },
    );
    world.done(invalid_worker, Some(verdict(SHA_A, "PRIMARY", "APPROVE")));
    let set = world.select().expect("the valid reviewer alone");
    assert_eq!(set.item.reviews.len(), 1);
    assert_eq!(set.item.reviews[0].reviewer, good.to_string());
}

// Given: a merge run whose parent, thread or worker relation is missing / When: collected /
// Then: no candidate set exists
#[tokio::test]
async fn a_missing_parent_thread_or_worker_relation_yields_nothing() {
    let world = World::new();
    let reviewer = world.reviewer(world.worker);
    world.done(reviewer, Some(verdict(SHA_A, "PRIMARY", "APPROVE")));
    // A lane root-like merge run without a parent.
    lock_runs(&world.runtime.shared.runs)
        .get_mut(&world.merge)
        .unwrap()
        .parent = None;
    assert!(world.candidates().is_none());
    lock_runs(&world.runtime.shared.runs)
        .get_mut(&world.merge)
        .unwrap()
        .parent = Some(world.root);
    // An unknown thread.
    lock_runs(&world.runtime.shared.runs)
        .get_mut(&world.merge)
        .unwrap()
        .review_thread = None;
    assert!(world.candidates().is_none());
    lock_runs(&world.runtime.shared.runs)
        .get_mut(&world.merge)
        .unwrap()
        .review_thread = Some(THREAD.into());
    // A non-Worker caller.
    let other = world
        .runtime
        .delegate_background_as_child(world.root, Role::Reviewer, "x", RunConfig::default())
        .unwrap();
    assert!(world.runtime.final_review_candidates(other).is_none());
    // The basis worker is not an implementation Worker (wrong role).
    lock_runs(&world.runtime.shared.runs)
        .get_mut(&world.worker)
        .unwrap()
        .role = Role::Planner;
    assert!(world.select().is_none());
}

// Given: reviewers over the candidate, single output and total size limits / When: collected /
// Then: exactly at the limit is accepted and one more byte or candidate is refused whole
#[tokio::test]
async fn the_collector_enforces_the_candidate_and_size_limits() {
    let world = World::new();
    let reviewers: Vec<_> = (0..4).map(|_| world.reviewer(world.worker)).collect();
    for reviewer in &reviewers {
        world.done(*reviewer, Some(verdict(SHA_A, "PRIMARY", "APPROVE")));
    }
    assert_eq!(world.candidates().unwrap().len(), 4);
    let fifth = world.reviewer(world.worker);
    world.done(fifth, Some(verdict(SHA_A, "PRIMARY", "APPROVE")));
    assert!(world.candidates().is_none(), "five candidates");

    let world = World::new();
    let reviewer = world.reviewer(world.worker);
    let pad = |size: usize| {
        let line = verdict(SHA_A, "PRIMARY", "APPROVE");
        format!("{}\n\n{line}", "x".repeat(size - line.len() - 2))
    };
    let exact = pad(final_reviews::OUTPUT_LIMIT);
    assert_eq!(exact.len(), final_reviews::OUTPUT_LIMIT);
    world.done(reviewer, Some(exact));
    assert!(world.select().is_some());
    world.done(reviewer, Some(pad(final_reviews::OUTPUT_LIMIT + 1)));
    assert!(world.candidates().is_none(), "one byte over");

    let world = World::new();
    let first = world.reviewer(world.worker);
    let second = world.reviewer(world.worker);
    world.done(first, Some(pad(final_reviews::OUTPUT_LIMIT)));
    world.done(second, Some(pad(final_reviews::OUTPUT_LIMIT)));
    assert!(world.candidates().is_some(), "exactly the total limit");
    world.done(second, Some(pad(final_reviews::OUTPUT_LIMIT + 1)));
    assert!(world.candidates().is_none(), "one byte over the total");
}

// Given: the same Reviewer re-reviewing the same head / When: its old turn is replaced by a
// running phase, then by a new completion / Then: the old verdict disappears and only the new
// verdict is presented
#[tokio::test]
async fn a_rereviewing_reviewer_never_keeps_its_old_verdict() {
    let world = World::new();
    let reviewer = world.reviewer(world.worker);
    world.done(reviewer, Some(verdict(SHA_A, "PRIMARY", "APPROVE")));
    assert!(world.select().is_some());
    world.phase(reviewer, AgentRunPhase::Running);
    assert!(world.candidates().is_none(), "while re-reviewing");
    world.done(reviewer, Some(verdict(SHA_A, "PRIMARY", "REQUEST_CHANGES")));
    let set = world.select().expect("the new verdict");
    assert_eq!(set.item.reviews[0].verdict, "REQUEST_CHANGES");
    world.done(reviewer, Some(verdict(SHA_A, "PRIMARY", "APPROVE")));
    let set = world.select().expect("the new verdict");
    assert_eq!(set.item.reviews[0].verdict, "APPROVE");
}
