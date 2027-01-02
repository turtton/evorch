//! GitHub candidates: routes, the waiting limit, the lead budget, adoption, receipts and damaged
//! rows. Every time a caller can give is given explicitly.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use storage::github_binding::{
    GithubBindingIdentity, GithubExpect, GithubObserveOutcome, ObservedBinding, ObservedGithub,
};
use storage::github_candidate::*;
use storage::github_notice::{GithubItemKind, GithubRowDiagnostic, ViewerFence};
use storage::thread_index::*;
use storage::{Database, Storage, StorageConfig, StorageError, StorageHandle};

pub(crate) const HOUR: i64 = 3_600_000_000_000;
pub(crate) const NOW: i64 = 1_000 * HOUR;
pub(crate) const REPO: &str = "o/r";
pub(crate) const LEAD: &str = "lead";
pub(crate) const CORE: &str = "core-1";

pub(crate) fn thread(key: &str) -> String {
    format!("intake-{key}")
}

pub(crate) fn candidate_id(number: u32) -> String {
    format!("gcand-{number:032x}")
}

/// A usable binding with one repository and `lead` as its conversation.
pub(crate) fn bound(key: &str, lead: Option<&str>) -> ObservedBinding {
    with_repos(key, lead, &[REPO])
}

fn with_repos(key: &str, lead: Option<&str>, repos: &[&str]) -> ObservedBinding {
    ObservedBinding {
        binding_key: key.into(),
        identity: Some(GithubBindingIdentity {
            project_root: format!("/projects/{key}"),
            intake_thread: Some(thread(key)),
        }),
        repos: Some(repos.iter().map(|repo| (*repo).to_owned()).collect()),
        lead: lead.map(str::to_owned),
        config_fp: format!("fp {lead:?} {repos:?}"),
    }
}

pub(crate) struct Fixture {
    storage: Storage,
    reader: Database,
    config: StorageConfig,
    _dir: tempfile::TempDir,
}

impl Fixture {
    /// Two bindings, `a` and `b`, whose candidates go to the same lead.
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("github.db"),
            ..Default::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        let reader = Database::open(&config).unwrap();
        let fixture = Self {
            storage,
            reader,
            config,
            _dir: dir,
        };
        fixture.observe(&[bound("a", Some(LEAD)), bound("b", Some(LEAD))]);
        fixture
    }

    pub(crate) fn handle(&self) -> StorageHandle {
        self.storage.handle()
    }

    pub(crate) fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.config.db_path).unwrap()
    }

    pub(crate) fn observe(&self, bindings: &[ObservedBinding]) -> Vec<GithubRowDiagnostic> {
        self.observe_as(true, bindings)
    }

    pub(crate) fn observe_as(
        &self,
        enumerable: bool,
        bindings: &[ObservedBinding],
    ) -> Vec<GithubRowDiagnostic> {
        match self
            .handle()
            .github_observe_commit(ObservedGithub {
                enumerable,
                bindings: bindings.to_vec(),
            })
            .unwrap()
        {
            GithubObserveOutcome::Committed { diagnostics, .. } => diagnostics,
            GithubObserveOutcome::StateUnreadable => panic!("the counters are readable"),
        }
    }

    pub(crate) fn expect(&self, key: &str) -> GithubExpect {
        let row = self.reader.github_binding_row(key).unwrap().unwrap();
        GithubExpect {
            binding_key: row.binding_key,
            generation: row.generation,
            config_revision: row.config_revision,
        }
    }

    pub(crate) fn proposal(&self, key: &str, number: u32) -> GithubProposal {
        GithubProposal {
            expect: self.expect(key),
            viewer_fence: None,
            intake_thread: thread(key),
            intake_run_id: format!("intake-run-{key}"),
            project_key: "project".into(),
            lead_thread: LEAD.into(),
            candidate_id: candidate_id(number),
            repo: REPO.into(),
            kind: GithubItemKind::Issue,
            number,
            author_login: Some("alice".into()),
            summary: format!("summary {number}"),
            now_ns: NOW,
        }
    }

    pub(crate) fn propose_as(&self, proposal: GithubProposal) -> GithubProposeOutcome {
        self.handle().github_propose(proposal).unwrap().outcome
    }

    pub(crate) fn propose(&self, key: &str, number: u32) -> GithubProposeOutcome {
        self.propose_as(self.proposal(key, number))
    }

    pub(crate) fn queued(&self, key: &str, number: u32) -> String {
        match self.propose(key, number) {
            GithubProposeOutcome::Queued {
                candidate_id,
                new: true,
            } => candidate_id,
            other => panic!("expected a new candidate, got {other:?}"),
        }
    }

    pub(crate) fn claim(&self, key: &str) -> GithubCandidateClaim {
        GithubCandidateClaim {
            binding_key: key.into(),
            lead_thread: LEAD.into(),
            project_key: "project".into(),
            intake_thread: thread(key),
            core_epoch: CORE.into(),
            expect: self.expect(key),
            viewer_fence: None,
            repos: vec![REPO.into()],
            ignore: Vec::new(),
            blocked: Vec::new(),
            viewer_login: None,
            now_ns: NOW,
        }
    }

    pub(crate) fn reserve_as(&self, claim: GithubCandidateClaim) -> GithubCandidateReservation {
        self.handle().reserve_github_candidate(claim).unwrap()
    }

    pub(crate) fn reserve(&self, key: &str) -> GithubCandidateReserve {
        self.reserve_as(self.claim(key)).result
    }

    pub(crate) fn reserved(&self, key: &str) -> GithubReservedCandidate {
        match self.reserve(key) {
            GithubCandidateReserve::Reserved(candidate) => candidate,
            other => panic!("expected a reservation, got {other:?}"),
        }
    }

    pub(crate) fn release(&self, candidate_id: &str, core: &str, hold: bool) -> bool {
        self.handle()
            .release_github_candidate(candidate_id.into(), core.into(), hold)
            .unwrap()
    }

    pub(crate) fn accept_as(
        &self,
        candidate_id: &str,
        key: &str,
        core: &str,
        run: &str,
    ) -> Result<Option<SnapshotReceipt>, StorageError> {
        let saved: Option<u64> = self
            .sql()
            .query_row(
                "SELECT snapshot_revision FROM run_contexts WHERE run_id = ?1",
                [run],
                |row| row.get(0),
            )
            .ok();
        self.handle().accept_github_candidate(
            GithubCandidateAccept {
                candidate_id: candidate_id.into(),
                core_epoch: core.into(),
                expect: self.expect(key),
                viewer_fence: None,
            },
            write(saved, run, candidate_id),
            NOW,
        )
    }

    pub(crate) fn accept(&self, candidate_id: &str, key: &str, run: &str) {
        assert!(
            self.accept_as(candidate_id, key, CORE, run)
                .unwrap()
                .is_some()
        );
    }

    /// Proposes, reserves and adopts one candidate.
    pub(crate) fn delivered(&self, key: &str, number: u32, run: &str) -> String {
        let id = self.queued(key, number);
        assert_eq!(self.reserved(key).candidate_id, id);
        self.accept(&id, key, run);
        id
    }

    pub(crate) fn row(&self, candidate_id: &str) -> GithubCandidateRow {
        self.reader_candidate(candidate_id).unwrap()
    }

    pub(crate) fn reader_candidate(&self, candidate_id: &str) -> Option<GithubCandidateRow> {
        self.handle().github_candidate(candidate_id.into()).unwrap()
    }

    pub(crate) fn state(&self, candidate_id: &str) -> GithubCandidateState {
        self.row(candidate_id).state
    }

    pub(crate) fn budget(&self, key: &str) -> (u64, u64) {
        let budget = self.handle().github_candidate_budget(key.into()).unwrap();
        (budget.epoch, budget.presented)
    }

    pub(crate) fn intervene(&self) {
        assert!(
            self.handle()
                .note_github_lead_intervention(LEAD.into())
                .unwrap()
        );
    }

    pub(crate) fn read_target(
        &self,
        candidate_id: &str,
        run: &str,
    ) -> Option<GithubLeadReadTarget> {
        self.handle()
            .github_lead_read_target(candidate_id.into(), run.into(), LEAD.into())
            .unwrap()
    }

    pub(crate) fn received(&self, run: &str) -> GithubCandidateReceived {
        self.handle()
            .github_candidate_received_by(run.into())
            .unwrap()
    }

    pub(crate) fn adopted(
        &self,
        candidate_id: &str,
        run: &str,
        generation: u64,
        revision: u64,
    ) -> bool {
        self.handle()
            .github_candidate_adopted(candidate_id.into(), run.into(), generation, revision)
            .unwrap()
    }

    pub(crate) fn count(&self, sql: &str) -> i64 {
        self.sql().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    /// Writes around the table's constraints and triggers.
    pub(crate) fn damage(&self, sql: &str) {
        let connection = self.sql();
        connection
            .pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        assert!(connection.execute(sql, []).unwrap() > 0, "{sql}");
    }

    pub(crate) fn tombstone(&self, thread: &str) {
        self.sql()
            .execute(
                "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) \
                 VALUES (?1,'family',1)",
                [thread],
            )
            .unwrap();
    }
}

fn write(expected: Option<u64>, run: &str, candidate_id: &str) -> SnapshotWrite {
    SnapshotWrite {
        record: storage::RunContextRecord {
            run_id: run.into(),
            role: "Orchestrator".into(),
            name: "lead".into(),
            parent_run_id: None,
            config_json: serde_json::json!({"thread_id": LEAD}).to_string(),
            messages_json: r#"[{"role":"user","content":[{"type":"text","text":"candidate"}]}]"#
                .into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Checkpoint".into(),
            restorable: false,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        },
        expected_snapshot_revision: expected,
        binding: None,
        status: ProvenanceStatus::Verified {
            evidence: ProvenanceEvidence::CompletePositionMap,
        },
        map: ProvenanceMap {
            version: PROVENANCE_FORMAT_VERSION,
            raw_message_count: 1,
            checkpoint_count: 0,
            messages: vec![MessageProvenance {
                raw_index: 0,
                ordinal: 0,
                blocks: vec![BlockProvenance {
                    block_index: 0,
                    origin: BlockOrigin::GithubCandidate {
                        candidate_id: candidate_id.into(),
                    },
                    excluded_reason: Some(ExcludedReason::GeneratedBoundary),
                }],
            }],
        },
    }
}

fn conflict(result: Result<Option<SnapshotReceipt>, StorageError>) -> &'static str {
    match result {
        Err(StorageError::LaneDeliveryConflict(reason)) => reason,
        other => panic!("expected a conflict, got {other:?}"),
    }
}

// Given: a proposal judged under an older state of the binding, then a deleted intake thread
// When: it is proposed
// Then: nothing is written
#[test]
fn propose_stale_expect_or_tombstoned_writes_nothing() {
    let f = Fixture::new();
    let stale = f.proposal("a", 1);
    f.observe(&[
        with_repos("a", Some(LEAD), &[REPO, "o/other"]),
        bound("b", Some(LEAD)),
    ]);
    assert_eq!(f.propose_as(stale), GithubProposeOutcome::Stale);

    f.tombstone(&thread("a"));
    assert_eq!(f.propose("a", 1), GithubProposeOutcome::Stale);
    assert_eq!(f.count("SELECT count(*) FROM github_candidates"), 0);
}

// Given: a binding without a lead, and a proposal naming another lead than the route
// When: they are proposed
// Then: both are unavailable
#[test]
fn propose_without_route_lead_unavailable() {
    let f = Fixture::new();
    f.observe(&[bound("a", None), bound("b", Some(LEAD))]);
    assert_eq!(f.propose("a", 1), GithubProposeOutcome::Unavailable);

    let mut other = f.proposal("b", 1);
    other.lead_thread = "someone".into();
    assert_eq!(f.propose_as(other), GithubProposeOutcome::Unavailable);
    assert_eq!(f.count("SELECT count(*) FROM github_candidates"), 0);
}

// Given: a proposal judged under one viewer epoch
// When: the viewer is resolved again before the transaction
// Then: nothing is written
#[test]
fn propose_fence_refuses_moved_viewer_epoch_writes_nothing() {
    let f = Fixture::new();
    let epoch = Arc::new(AtomicU64::new(1));
    let mut proposal = f.proposal("a", 1);
    proposal.viewer_fence = Some(ViewerFence::new(epoch.clone(), 1));
    epoch.store(2, Ordering::SeqCst);

    assert_eq!(f.propose_as(proposal), GithubProposeOutcome::Stale);
    assert_eq!(f.count("SELECT count(*) FROM github_candidates"), 0);
}

// Given: a waiting candidate of an item
// When: the same item is proposed again with another summary
// Then: the existing ID is returned and nothing changes
#[test]
fn same_item_returns_existing_id_unchanged() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    let mut again = f.proposal("a", 1);
    again.candidate_id = candidate_id(99);
    again.summary = "another".into();

    assert_eq!(
        f.propose_as(again),
        GithubProposeOutcome::Queued {
            candidate_id: id,
            new: false
        }
    );
    assert_eq!(
        f.count("SELECT count(*) FROM github_candidates WHERE summary = 'summary 1'"),
        1
    );
    assert_eq!(f.count("SELECT count(*) FROM github_candidates"), 1);
}

// Given: a delivered candidate
// When: its item is proposed again
// Then: the existing ID is returned
#[test]
fn delivered_item_returns_existing_id() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, "run-lead");

    assert_eq!(
        f.propose("a", 1),
        GithubProposeOutcome::Queued {
            candidate_id: id,
            new: false
        }
    );
}

// Given: a candidate retired by a change of lead
// When: its item is proposed to the new lead
// Then: a new candidate waits
#[test]
fn retired_item_may_be_proposed_again() {
    let f = Fixture::new();
    let first = f.queued("a", 1);
    f.observe(&[bound("a", Some("other")), bound("b", Some(LEAD))]);
    let mut again = f.proposal("a", 1);
    again.candidate_id = candidate_id(2);
    again.lead_thread = "other".into();

    assert_eq!(
        f.propose_as(again),
        GithubProposeOutcome::Queued {
            candidate_id: candidate_id(2),
            new: true
        }
    );
    assert_eq!(f.state(&first), GithubCandidateState::Retired);
}

// Given: five waiting candidates, one of them reserved and one held
// When: a sixth is proposed, and one for another binding
// Then: the sixth is paused and the other binding is not affected
#[test]
fn sixth_waiting_with_reserved_and_held_is_paused() {
    let f = Fixture::new();
    for number in 1..=5 {
        f.queued("a", number);
    }
    let held = f.reserved("a");
    assert!(f.release(&held.candidate_id, CORE, true));
    f.reserved("a");

    assert_eq!(f.propose("a", 6), GithubProposeOutcome::Paused);
    f.queued("b", 7);
}

// Given: a full binding whose waiting rows are damaged
// When: another item is proposed
// Then: the damaged rows are retired with a diagnostic and their room is free again
#[test]
fn undecodable_waiting_rows_quarantined_room_returns() {
    let f = Fixture::new();
    for number in 1..=5 {
        f.queued("a", number);
    }
    f.damage("UPDATE github_candidates SET summary = x'00' WHERE number = 1");
    f.damage("UPDATE github_candidates SET generation = 'x', route_revision = -1 WHERE number = 2");

    let proposed = f.handle().github_propose(f.proposal("a", 6)).unwrap();

    assert_eq!(
        proposed.diagnostics,
        [GithubRowDiagnostic {
            code: GithubRowDiagnostic::CANDIDATE_SET_ASIDE,
            binding: Some("a".into()),
            rows: 2,
        }]
    );
    assert!(matches!(
        proposed.outcome,
        GithubProposeOutcome::Queued { new: true, .. }
    ));
    assert_eq!(
        f.count("SELECT count(*) FROM github_candidates WHERE state = 'retired'"),
        2
    );
}

// Given: two bindings naming one lead, each with waiting candidates
// When: the waiting pairs and each pair's head are read
// Then: each binding has its own head
#[test]
fn waiting_pairs_and_next_queued_per_binding_and_lead() {
    let f = Fixture::new();
    let a = f.queued("a", 1);
    f.queued("a", 2);
    let b = f.queued("b", 3);

    let pairs = f.handle().github_candidate_leads_waiting(None, 10).unwrap();
    assert_eq!(
        pairs,
        [("a".into(), LEAD.into()), ("b".into(), LEAD.into())]
    );
    assert_eq!(
        f.handle()
            .github_candidate_leads_waiting(Some(pairs[0].clone()), 10)
            .unwrap(),
        pairs[1..]
    );
    let head = |key: &str| {
        f.handle()
            .github_candidate_next_queued(key.into(), LEAD.into())
            .unwrap()
            .unwrap()
            .candidate_id
    };
    assert_eq!(head("a"), a);
    assert_eq!(head("b"), b);
}

// Given: two waiting candidates
// When: one is reserved
// Then: it is the oldest, and one presentation of the binding is counted
#[test]
fn reserve_takes_oldest_unheld_and_counts_room() {
    let f = Fixture::new();
    let first = f.queued("a", 1);
    f.queued("a", 2);

    let reserved = f.reserved("a");

    assert_eq!(reserved.candidate_id, first);
    assert_eq!(reserved.summary, "summary 1");
    assert_eq!(reserved.lead_thread, LEAD);
    assert_eq!(f.state(&first), GithubCandidateState::Reserved);
    assert_eq!(f.budget("a"), (1, 1));
    assert_eq!(f.budget("b"), (1, 0));
}

// Given: a held candidate
// When: a reservation is made before and after the owner acts
// Then: it is offered only after the intervention
#[test]
fn held_not_reservable_until_intervention() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    f.reserved("a");
    assert!(f.release(&id, CORE, true));
    assert_eq!(f.reserve("a"), GithubCandidateReserve::NothingQueued);
    assert_eq!(
        f.handle()
            .github_candidate_next_queued("a".into(), LEAD.into())
            .unwrap(),
        None
    );

    f.intervene();

    assert_eq!(f.reserved("a").candidate_id, id);
}

// Given: five presentations without an intervention
// When: another candidate is reserved
// Then: the unattended limit refuses it until the owner acts
#[test]
fn fifth_presentation_then_unattended_limit() {
    let f = Fixture::new();
    for number in 1..=5 {
        f.delivered("a", number, "run-lead");
    }
    f.queued("a", 6);

    assert_eq!(f.reserve("a"), GithubCandidateReserve::UnattendedLimit);
    f.intervene();
    assert_eq!(f.reserved("a").candidate_id, candidate_id(6));
}

// Given: a reservation, then an intervention
// When: the candidate is adopted
// Then: its room is taken again under the new epoch
#[test]
fn intervention_between_reserve_and_adopt_rebases() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    f.reserved("a");
    f.intervene();
    assert_eq!(f.budget("a"), (2, 0));

    f.accept(&id, "a", "run-lead");

    assert_eq!(f.budget("a"), (2, 1));
}

// Given: a reservation of an earlier epoch, and a full current epoch
// When: it is adopted
// Then: the adoption is refused and nothing is written
#[test]
fn rebase_refused_when_current_epoch_full() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    f.reserved("a");
    f.intervene();
    f.damage("UPDATE github_candidate_budget SET presented = 5 WHERE binding_key = 'a'");

    assert_eq!(
        conflict(f.accept_as(&id, "a", CORE, "run-lead")),
        "unattended_limit"
    );
    assert_eq!(f.state(&id), GithubCandidateState::Reserved);
    assert_eq!(f.count("SELECT count(*) FROM github_candidate_receipts"), 0);
}

// Given: a reservation, then an intervention and a reservation of the new epoch
// When: the earlier one is released without hold
// Then: no room of the new epoch is returned
#[test]
fn release_after_intervention_returns_no_room() {
    let f = Fixture::new();
    let first = f.queued("a", 1);
    let second = f.queued("a", 2);
    assert_eq!(f.reserved("a").candidate_id, first);
    f.intervene();
    assert_eq!(f.reserved("a").candidate_id, second);
    assert_eq!(f.budget("a"), (2, 1));

    assert!(f.release(&first, CORE, false));

    assert_eq!(f.budget("a"), (2, 1));
    assert_eq!(f.state(&first), GithubCandidateState::Queued);
}

// Given: a reserved candidate
// When: it is released with and without hold
// Then: only the release without hold returns the room
#[test]
fn hold_keeps_room_spent() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    f.reserved("a");
    assert!(!f.release(&id, "core-other", false));
    assert!(f.release(&id, CORE, false));
    assert_eq!(f.budget("a"), (1, 0));

    f.reserved("a");
    assert!(f.release(&id, CORE, true));
    assert_eq!(f.budget("a"), (1, 1));
    assert_eq!(f.state(&id), GithubCandidateState::Queued);
}

// Given: a reservation of another core
// When: this core settles orphans
// Then: the candidate is held and its room stays spent
#[test]
fn settle_orphans_holds_without_returning_room() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    f.reserved("a");
    let handle = f.handle();
    assert_eq!(
        handle
            .settle_orphaned_github_candidates(CORE.into())
            .unwrap(),
        0
    );

    assert_eq!(
        handle
            .settle_orphaned_github_candidates("core-2".into())
            .unwrap(),
        1
    );

    assert_eq!(f.state(&id), GithubCandidateState::Queued);
    assert_eq!(f.budget("a"), (1, 1));
    assert_eq!(f.reserve("a"), GithubCandidateReserve::NothingQueued);
}

// Given: queued, reserved and delivered candidates of a binding
// When: its lead changes
// Then: all are retired, their room stays spent and the other binding keeps its candidate
#[test]
fn route_change_retires_queued_reserved_delivered_room_stays_spent() {
    let f = Fixture::new();
    let delivered = f.delivered("a", 1, "run-lead");
    let reserved = f.queued("a", 2);
    f.reserved("a");
    let queued = f.queued("a", 3);
    let other = f.queued("b", 4);

    f.observe(&[bound("a", Some("new-lead")), bound("b", Some(LEAD))]);

    for id in [&delivered, &reserved, &queued] {
        assert_eq!(f.state(id), GithubCandidateState::Retired);
    }
    assert_eq!(f.state(&other), GithubCandidateState::Queued);
    assert_eq!(f.budget("a"), (1, 2));
    assert_eq!(
        f.count("SELECT count(*) FROM github_candidates WHERE summary IS NOT NULL"),
        1
    );
}

// Given: a delivered candidate
// When: the lead changes away and back
// Then: its receipt grants no read any more and still marks the history
#[test]
fn a_b_a_old_receipt_grants_no_read_target_but_marks_history() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, "run-lead");
    assert!(f.read_target(&id, "run-lead").is_some());
    assert_eq!(f.read_target(&id, "run-other"), None);

    f.observe(&[bound("a", Some("other")), bound("b", Some(LEAD))]);
    f.observe(&[bound("a", Some(LEAD)), bound("b", Some(LEAD))]);

    assert_eq!(f.read_target(&id, "run-lead"), None);
    assert!(f.received("run-lead").received);
}

// Given: a delivered candidate whose intake thread is deleted
// When: its lead asks what it may read
// Then: nothing
#[test]
fn lead_read_target_refuses_tombstoned_intake() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, "run-lead");

    f.tombstone(&thread("a"));

    assert_eq!(f.read_target(&id, "run-lead"), None);
}

// Given: candidates of one generation
// When: the binding moves to another intake thread
// Then: they are retired
#[test]
fn generation_change_retires_other_generations() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    let mut moved = bound("a", Some(LEAD));
    moved.identity.as_mut().unwrap().intake_thread = Some("intake-new".into());
    moved.config_fp = "moved".into();

    f.observe(&[moved, bound("b", Some(LEAD))]);

    assert_eq!(f.state(&id), GithubCandidateState::Retired);
}

// Given: a candidate of a binding that is removed and added again unchanged
// When: both are observed
// Then: the candidate stays retired and a new route revision is issued
#[test]
fn removal_then_identical_readd_retires() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    let revision = f.row(&id).route_revision;

    f.observe(&[bound("b", Some(LEAD))]);
    assert_eq!(f.state(&id), GithubCandidateState::Retired);
    assert_eq!(f.propose("a", 1), GithubProposeOutcome::Stale);
    f.observe(&[bound("a", Some(LEAD)), bound("b", Some(LEAD))]);

    assert_eq!(f.state(&id), GithubCandidateState::Retired);
    let mut again = f.proposal("a", 1);
    again.candidate_id = candidate_id(2);
    assert!(matches!(
        f.propose_as(again),
        GithubProposeOutcome::Queued { new: true, .. }
    ));
    assert!(f.row(&candidate_id(2)).route_revision > revision);
}

// Given: candidates of two repositories
// When: one repository is no longer listed
// Then: only its candidates are retired
#[test]
fn repo_removal_retires_only_that_repo() {
    let f = Fixture::new();
    let both = with_repos("a", Some(LEAD), &[REPO, "o/other"]);
    f.observe(&[both, bound("b", Some(LEAD))]);
    let kept = f.queued("a", 1);
    let mut proposal = f.proposal("a", 2);
    proposal.repo = "o/other".into();
    let dropped = proposal.candidate_id.clone();
    f.propose_as(proposal);

    f.observe(&[bound("a", Some(LEAD)), bound("b", Some(LEAD))]);

    assert_eq!(f.state(&kept), GithubCandidateState::Queued);
    assert_eq!(f.state(&dropped), GithubCandidateState::Retired);
}

// Given: a waiting candidate
// When: its binding is switched off, closed or not listed by an unreadable file
// Then: its route and candidate are kept
#[test]
fn off_closed_unobservable_keep_routes_and_candidates() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    let revision = f.row(&id).route_revision;
    let mut off = bound("a", Some(LEAD));
    off.config_fp = "off".into();
    let closed = ObservedBinding {
        identity: None,
        repos: None,
        lead: None,
        config_fp: "closed".into(),
        ..bound("a", None)
    };

    for seen in [off, closed] {
        f.observe(&[seen, bound("b", Some(LEAD))]);
        assert_eq!(f.state(&id), GithubCandidateState::Queued);
    }
    f.observe_as(false, &[bound("b", Some(LEAD))]);

    assert_eq!(f.state(&id), GithubCandidateState::Queued);
    assert_eq!(
        f.count(&format!(
            "SELECT count(*) FROM github_candidate_routes \
             WHERE binding_key = 'a' AND route_revision = {revision} AND lead_thread = 'lead'"
        )),
        1
    );
}

// Given: a damaged route row
// When: the bindings are observed
// Then: a fresh revision replaces it, older candidates are retired and it is reported
#[test]
fn damaged_route_row_gets_fresh_revision_older_retired() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, "run-lead");
    let revision = f.row(&id).route_revision;
    f.damage("UPDATE github_candidate_routes SET route_revision = 'x' WHERE binding_key = 'a'");
    assert_eq!(f.read_target(&id, "run-lead"), None);

    let diagnostics = f.observe(&[bound("a", Some(LEAD)), bound("b", Some(LEAD))]);

    assert_eq!(
        diagnostics,
        [GithubRowDiagnostic {
            code: GithubRowDiagnostic::ROUTE_REPLACED,
            binding: Some("a".into()),
            rows: 1,
        }]
    );
    assert_eq!(f.state(&id), GithubCandidateState::Retired);
    assert!(
        u64::try_from(
            f.count("SELECT route_revision FROM github_candidate_routes WHERE binding_key = 'a'")
        )
        .unwrap()
            > revision
    );
}

// Given: waiting candidates by an ignored author, a blocked one and of an unlisted repository
// When: one is reserved
// Then: they are retired and the first eligible one is reserved
#[test]
fn reserve_retires_ignored_blocked_or_unlisted() {
    let f = Fixture::new();
    f.observe(&[
        with_repos("a", Some(LEAD), &[REPO, "o/other"]),
        bound("b", Some(LEAD)),
    ]);
    for (number, author) in [(1, "ignored"), (2, "blocked")] {
        let mut proposal = f.proposal("a", number);
        proposal.author_login = Some(author.into());
        f.propose_as(proposal);
    }
    let mut unlisted = f.proposal("a", 3);
    unlisted.repo = "o/other".into();
    f.propose_as(unlisted);
    let eligible = f.queued("a", 4);
    let mut claim = f.claim("a");
    claim.ignore = vec!["Ignored".into()];
    claim.blocked = vec!["blocked".into()];

    let reserved = f.reserve_as(claim);

    assert_eq!(reserved.retired, 3);
    assert!(matches!(
        reserved.result,
        GithubCandidateReserve::Reserved(c) if c.candidate_id == eligible
    ));
}

// Given: queued rows of the binding's current generation, two of which name another project or
//        intake thread than the binding has
// When: a reservation is made
// Then: they are set aside and reported, take no room, and the row that matches is reserved
#[test]
fn reserve_sets_aside_a_row_of_another_project_or_intake_thread() {
    let f = Fixture::new();
    let mut elsewhere = f.proposal("a", 1);
    elsewhere.project_key = "another-project".into();
    f.propose_as(elsewhere);
    f.queued("a", 2);
    f.sql()
        .execute(
            "UPDATE github_candidates SET intake_thread = 'another-thread' WHERE number = 2",
            [],
        )
        .unwrap();
    let eligible = f.queued("a", 3);

    let reserved = f.reserve_as(f.claim("a"));

    assert!(matches!(
        reserved.result,
        GithubCandidateReserve::Reserved(c) if c.candidate_id == eligible
    ));
    assert_eq!(
        reserved
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>(),
        [GithubRowDiagnostic::CANDIDATE_SET_ASIDE]
    );
    assert_eq!(
        f.count("SELECT count(*) FROM github_candidates WHERE state = 'retired'"),
        2
    );
    assert_eq!(f.budget("a"), (1, 1));
}

// Given: lists naming `@me`
// When: no viewer is resolved
// Then: nothing is reserved or written
#[test]
fn reserve_at_me_without_viewer_holds_writes_nothing() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    let mut claim = f.claim("a");
    claim.ignore = vec!["@me".into()];

    assert_eq!(f.reserve_as(claim).result, GithubCandidateReserve::Stale);
    assert_eq!(f.state(&id), GithubCandidateState::Queued);
    assert_eq!(f.budget("a"), (1, 0));
}

// Given: a claim judged under an older binding state or viewer epoch
// When: it reserves
// Then: nothing is written
#[test]
fn reserve_fence_stale_on_revision_or_viewer_epoch_writes_nothing() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    let stale = f.claim("a");
    let mut off = bound("a", Some(LEAD));
    off.config_fp = "off".into();
    f.observe(&[off, bound("b", Some(LEAD))]);
    assert_eq!(f.reserve_as(stale).result, GithubCandidateReserve::Stale);

    let mut moved = f.claim("a");
    moved.viewer_fence = Some(ViewerFence::new(Arc::new(AtomicU64::new(2)), 1));
    assert_eq!(f.reserve_as(moved).result, GithubCandidateReserve::Stale);
    assert_eq!(f.state(&id), GithubCandidateState::Queued);
    assert_eq!(f.budget("a"), (1, 0));
}

// Given: a reserved candidate
// When: the lead run adopts it
// Then: the snapshot, both receipts and the delivered state are committed and the summary is gone
#[test]
fn accept_commits_snapshot_receipt_delivered_clears_summary() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    f.reserved("a");

    f.accept(&id, "a", "run-lead");

    assert_eq!(f.state(&id), GithubCandidateState::Delivered);
    assert_eq!(
        f.count("SELECT count(*) FROM github_candidates WHERE summary IS NOT NULL"),
        0
    );
    assert_eq!(
        f.count("SELECT count(*) FROM run_contexts WHERE run_id = 'run-lead'"),
        1
    );
    assert_eq!(
        f.count(&format!(
            "SELECT count(*) FROM host_input_receipts \
             WHERE prompt_id = 'github-candidate:{id}' AND run_id = 'run-lead' \
             AND status = 'delivered' AND text = ''"
        )),
        1
    );
    let row = f.row(&id);
    assert!(f.adopted(&id, "run-lead", row.generation, row.route_revision));
}

// Given: a committed adoption whose acknowledgement was lost
// When: it is adopted again
// Then: nothing is added
#[test]
fn accept_replay_after_lost_ack_adds_nothing() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, "run-lead");

    assert_eq!(f.accept_as(&id, "a", CORE, "run-lead").unwrap(), None);

    assert_eq!(f.count("SELECT count(*) FROM github_candidate_receipts"), 1);
    assert_eq!(
        conflict(f.accept_as(&id, "a", CORE, "run-other")),
        "stale_candidate"
    );
}

// Given: a candidate reserved by this core
// When: another core adopts it, or its route moved
// Then: the adoption is refused whole
#[test]
fn accept_refused_for_other_core_or_moved_route() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    f.reserved("a");
    assert_eq!(
        conflict(f.accept_as(&id, "a", "core-other", "run-lead")),
        "stale_candidate"
    );

    f.observe(&[bound("a", Some("other")), bound("b", Some(LEAD))]);

    assert_eq!(
        conflict(f.accept_as(&id, "a", CORE, "run-lead")),
        "stale_candidate"
    );
    assert_eq!(f.count("SELECT count(*) FROM github_candidate_receipts"), 0);
    assert_eq!(f.count("SELECT count(*) FROM run_contexts"), 0);
}

// Given: an adopted candidate whose route then changed
// When: the adoption is checked and the candidate released
// Then: the exact receipt is found whatever the route is, and the retired row does not move
#[test]
fn adopted_check_ignores_current_route_and_release_never_revives_retired() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, "run-lead");
    let row = f.row(&id);

    f.observe(&[bound("a", Some("other")), bound("b", Some(LEAD))]);

    let (generation, revision) = (row.generation, row.route_revision);
    assert!(f.adopted(&id, "run-lead", generation, revision));
    assert!(!f.adopted(&id, "run-other", generation, revision));
    assert!(!f.adopted(&id, "run-lead", generation + 1, revision));
    assert!(!f.adopted(&id, "run-lead", generation, revision + 1));
    assert!(!f.adopted(&candidate_id(9), "run-lead", generation, revision));
    assert!(!f.release(&id, CORE, false));
    assert_eq!(f.state(&id), GithubCandidateState::Retired);
}

// Given: damaged rows of one binding
// When: the other one proposes, reserves and is observed
// Then: it is not affected
#[test]
fn damaged_rows_of_a_do_not_block_b() {
    let f = Fixture::new();
    f.queued("a", 1);
    f.queued("a", 2);
    f.damage(
        "UPDATE github_candidates SET state = 'x', held_epoch = 'y', outcome = 'z' \
         WHERE number = 1",
    );
    f.damage("UPDATE github_candidates SET number = 'n', repo = x'00' WHERE number = 2");
    f.damage("UPDATE github_candidate_routes SET lead_thread = x'00' WHERE binding_key = 'a'");

    f.observe(&[bound("a", Some(LEAD)), bound("b", Some(LEAD))]);
    let b = f.queued("b", 3);

    assert_eq!(f.reserved("b").candidate_id, b);
    assert_eq!(
        f.count("SELECT count(*) FROM github_candidates WHERE state = 'retired'"),
        2
    );
}

// Given: a budget row that cannot be read
// When: a candidate is reserved before and after an intervention
// Then: nothing is reserved until the intervention replaces the row
#[test]
fn unreadable_budget_reserves_nothing_until_intervention_replaces_it() {
    let f = Fixture::new();
    let id = f.queued("a", 1);
    f.reserved("a");
    assert!(f.release(&id, CORE, true));
    f.damage("UPDATE github_candidate_budget SET presented = 'x' WHERE binding_key = 'a'");
    let second = f.queued("a", 2);

    let refused = f.reserve_as(f.claim("a"));

    assert_eq!(refused.result, GithubCandidateReserve::UnattendedLimit);
    assert_eq!(
        refused.diagnostics,
        [GithubRowDiagnostic {
            code: GithubRowDiagnostic::CANDIDATE_BUDGET_UNREADABLE,
            binding: Some("a".into()),
            rows: 1,
        }]
    );
    assert_eq!(f.state(&second), GithubCandidateState::Queued);

    f.intervene();

    assert_eq!(f.budget("a"), (2, 0));
    assert_eq!(f.reserved("a").candidate_id, id);
}

// Given: a run that took a candidate later retired
// When: its history is judged
// Then: it counts as received, and another run does not
#[test]
fn received_by_marks_any_past_receipt() {
    let f = Fixture::new();
    f.delivered("a", 1, "run-lead");
    f.observe(&[bound("b", Some(LEAD))]);

    assert_eq!(
        f.received("run-lead"),
        GithubCandidateReceived {
            received: true,
            unreadable: 0
        }
    );
    assert_eq!(f.received("run-other"), GithubCandidateReceived::default());
}

// Given: a candidate receipt whose run ID is damaged
// When: the run's history is judged
// Then: the host input receipt still marks it and the damage is reported
#[test]
fn received_by_from_host_input_receipt_when_candidate_receipt_damaged() {
    let f = Fixture::new();
    f.delivered("a", 1, "run-lead");
    f.sql()
        .execute_batch("DROP TRIGGER github_candidate_receipts_kept")
        .unwrap();
    f.damage("UPDATE github_candidate_receipts SET lead_run_id = x'00'");

    assert_eq!(
        f.received("run-lead"),
        GithubCandidateReceived {
            received: true,
            unreadable: 1
        }
    );
    assert_eq!(f.received("run-other"), GithubCandidateReceived::default());
}

// Given: a receipt query that cannot run
// When: a history is judged
// Then: it is an error, never "not received"
#[test]
fn received_by_query_error_is_an_error() {
    let f = Fixture::new();
    f.sql()
        .execute_batch("DROP TABLE github_candidate_receipts")
        .unwrap();

    assert!(
        f.handle()
            .github_candidate_received_by("run-lead".into())
            .is_err()
    );
}
