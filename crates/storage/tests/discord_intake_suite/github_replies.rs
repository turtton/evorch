//! A lead's replies about GitHub candidates and the intake's inbox: what is recorded, what the
//! intake claims and adopts, and what a change of route tells it.

use storage::StorageError;
use storage::github_candidate::*;
use storage::github_notice::*;
use storage::thread_index::*;

use crate::github_candidates::{Fixture, LEAD, NOW, REPO, bound, thread};

const LEAD_RUN: &str = "run-lead";

fn intake_run(key: &str) -> String {
    format!("intake-run-{key}")
}

impl Fixture {
    fn reply_record(&self, key: &str, candidate_id: &str, reply: GithubReply) -> GithubReplyRecord {
        GithubReplyRecord {
            candidate_id: candidate_id.into(),
            lead_thread: LEAD.into(),
            lead_run_id: LEAD_RUN.into(),
            intake_run_id: intake_run(key),
            reply,
            expect: self.expect(key),
            now_ns: NOW,
        }
    }

    fn reply_as(&self, record: GithubReplyRecord) -> GithubReplyRecorded {
        self.handle().record_github_reply(record).unwrap()
    }

    fn reply(&self, key: &str, candidate_id: &str, reply: GithubReply) -> GithubReplyRecorded {
        self.reply_as(self.reply_record(key, candidate_id, reply))
    }

    fn word(
        &self,
        key: &str,
        candidate_id: &str,
        state: GithubCandidateOutcome,
    ) -> GithubReplyRecorded {
        self.reply(key, candidate_id, GithubReply::State(state))
    }

    fn instruct(&self, key: &str, candidate_id: &str, text: &str) -> GithubReplyRecorded {
        self.reply(key, candidate_id, GithubReply::Instruction(text.into()))
    }

    fn inbox(&self, key: &str, state: &str) -> i64 {
        self.count(&format!(
            "SELECT count(*) FROM github_intake_inbox \
             WHERE binding_key = '{key}' AND state = '{state}'"
        ))
    }

    fn slots(&self) -> i64 {
        self.count("SELECT count(*) FROM github_wake_slots")
    }

    fn claim_request(&self, key: &str) -> ClaimRequest {
        ClaimRequest {
            expect: self.expect(key),
            intake_thread: thread(key),
            run_id: intake_run(key),
            repos: vec![REPO.into()],
            ignore: Vec::new(),
            blocked: Vec::new(),
            viewer_login: None,
            viewer_fence: None,
            wakes_per_hour: 6,
            now_ns: NOW,
        }
    }

    fn claim_notices(&self, request: ClaimRequest) -> GithubClaimTx {
        self.handle().github_claim_notices(request).unwrap()
    }

    /// The claim of `key` as the adoption takes it.
    fn claimed(&self, key: &str) -> GithubNoticeClaim {
        match self.claim_notices(self.claim_request(key)).outcome {
            GithubClaimOutcome::Claimed {
                round_seq,
                notices,
                inbox,
                ..
            } => GithubNoticeClaim {
                expect: self.expect(key),
                intake_thread: thread(key),
                run_id: intake_run(key),
                round_seq,
                viewer_fence: None,
                notices,
                inbox,
            },
            other => panic!("expected a claim, got {other:?}"),
        }
    }

    fn adopt(&self, claim: &GithubNoticeClaim) -> Result<Option<SnapshotReceipt>, StorageError> {
        let saved: Option<u64> = self
            .sql()
            .query_row(
                "SELECT snapshot_revision FROM run_contexts WHERE run_id = ?1",
                [&claim.run_id],
                |row| row.get(0),
            )
            .ok();
        self.handle()
            .adopt_github_batch(claim.clone(), intake_write(saved, claim), NOW)
    }

    fn notice_round(&self, key: &str, numbers: impl IntoIterator<Item = u32>) {
        let outcome = self
            .handle()
            .github_commit_round(RoundCommit {
                expect: self.expect(key),
                intake_thread: thread(key),
                scans: Vec::new(),
                notices: numbers
                    .into_iter()
                    .map(|number| GithubNoticeInput {
                        repo: REPO.into(),
                        kind: GithubItemKind::Issue,
                        number,
                        created_at: None,
                        author_login: Some("alice".into()),
                    })
                    .collect(),
                rotation: 1,
                now_ns: NOW,
            })
            .unwrap();
        assert!(outcome.diagnostics.is_empty());
    }

    fn pending_for(&self, key: &str) -> bool {
        self.handle().github_delivery_pending(thread(key)).unwrap()
    }
}

fn intake_write(expected: Option<u64>, claim: &GithubNoticeClaim) -> SnapshotWrite {
    SnapshotWrite {
        record: storage::RunContextRecord {
            run_id: claim.run_id.clone(),
            role: "Orchestrator".into(),
            name: "intake".into(),
            parent_run_id: None,
            config_json: serde_json::json!({"thread_id": claim.intake_thread}).to_string(),
            messages_json: r#"[{"role":"user","content":[{"type":"text","text":"inbox"}]}]"#.into(),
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
                    origin: BlockOrigin::GithubInbox {
                        item_ids: claim.inbox.iter().map(|i| i.item_id.clone()).collect(),
                    },
                    excluded_reason: Some(ExcludedReason::GeneratedBoundary),
                }],
            }],
        },
    }
}

fn bodies(claim: &GithubNoticeClaim) -> Vec<GithubInboxBody> {
    claim.inbox.iter().map(|item| item.body.clone()).collect()
}

fn state_item(candidate_id: &str, state: GithubCandidateOutcome) -> GithubInboxBody {
    GithubInboxBody::State {
        candidate_id: candidate_id.into(),
        state,
    }
}

// Given: a delivered candidate
// When: its lead reports accepted, the same word again, completed and then another word
// Then: each new word queues one item, a repeat queues none and an ended state refuses
#[test]
fn state_transitions_conflict_and_same_word_adds_no_inbox() {
    use GithubCandidateOutcome::{Accepted, Completed, Declined};
    let f = Fixture::new();
    let id = f.delivered("a", 1, LEAD_RUN);

    assert_eq!(f.word("a", &id, Accepted), GithubReplyRecorded::Recorded);
    assert_eq!(f.word("a", &id, Accepted), GithubReplyRecorded::Recorded);
    assert_eq!(f.inbox("a", "pending"), 1);
    assert_eq!(f.word("a", &id, Completed), GithubReplyRecorded::Recorded);
    assert_eq!(f.word("a", &id, Declined), GithubReplyRecorded::Conflict);

    assert_eq!(f.row(&id).outcome, Some(Completed));
    assert_eq!(f.inbox("a", "pending"), 2);
    assert!(f.pending_for("a"));
}

// Given: twenty instructions waiting for the intake
// When: one more is sent, and then the intake takes them
// Then: it is refused until they were delivered, and the text is kept whole
#[test]
fn instruction_recorded_until_twenty_pending() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, LEAD_RUN);
    for number in 0..GITHUB_PENDING_INSTRUCTIONS_MAX {
        assert_eq!(
            f.instruct("a", &id, &format!("step {number}")),
            GithubReplyRecorded::Recorded
        );
    }

    assert_eq!(
        f.instruct("a", &id, "one more"),
        GithubReplyRecorded::InstructionLimit
    );
    let claim = f.claimed("a");
    assert_eq!(claim.inbox.len(), GITHUB_PENDING_INSTRUCTIONS_MAX);
    assert_eq!(
        claim.inbox[0].body,
        GithubInboxBody::Instruction {
            candidate_id: id.clone(),
            text: "step 0".into(),
        }
    );
    f.adopt(&claim).unwrap().unwrap();
    assert_eq!(
        f.instruct("a", &id, "one more"),
        GithubReplyRecorded::Recorded
    );
}

// Given: twenty instructions waiting for an intake that never claimed them
// When: the binding moves to another conversation, which is a new generation, and the lead
//       instructs about a candidate of it
// Then: the old rows are dropped by the observation and the new generation's first instruction
//       is recorded
#[test]
fn new_generation_drops_pending_inbox_and_starts_its_own_instruction_limit() {
    let f = Fixture::new();
    let old = f.delivered("a", 1, LEAD_RUN);
    for number in 0..GITHUB_PENDING_INSTRUCTIONS_MAX {
        assert_eq!(
            f.instruct("a", &old, &format!("step {number}")),
            GithubReplyRecorded::Recorded
        );
    }
    let mut renewed = bound("a", Some(LEAD));
    renewed.identity.as_mut().unwrap().intake_thread = Some("intake-new".into());
    renewed.config_fp = "moved".into();

    f.observe(&[renewed, bound("b", Some(LEAD))]);

    assert_eq!(f.inbox("a", "pending"), 0);
    let mut proposal = f.proposal("a", 2);
    proposal.intake_thread = "intake-new".into();
    let GithubProposeOutcome::Queued {
        candidate_id: new, ..
    } = f.propose_as(proposal)
    else {
        panic!("the new generation takes a proposal");
    };
    let mut claim = f.claim("a");
    claim.intake_thread = "intake-new".into();
    assert!(matches!(
        f.reserve_as(claim).result,
        GithubCandidateReserve::Reserved(c) if c.candidate_id == new
    ));
    f.accept(&new, "a", LEAD_RUN);
    assert_eq!(
        f.instruct("a", &new, "first of the new generation"),
        GithubReplyRecorded::Recorded
    );
    assert_eq!(f.inbox("a", "pending"), 1);
}

// Given: a delivered candidate
// When: a reply names another run, thread, intake run or generation than the candidate's
// Then: every one is refused and nothing is queued
#[test]
fn reply_requires_this_runs_receipt_current_route_generation_and_intake_run() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, LEAD_RUN);
    let queued = f.queued("a", 2);
    let accepted = GithubReply::State(GithubCandidateOutcome::Accepted);
    let record = f.reply_record("a", &id, accepted.clone());

    let mut other_generation = record.clone();
    other_generation.expect.generation += 1;
    for refused in [
        GithubReplyRecord {
            lead_run_id: "run-other".into(),
            ..record.clone()
        },
        GithubReplyRecord {
            lead_thread: "other".into(),
            ..record.clone()
        },
        GithubReplyRecord {
            intake_run_id: "intake-run-b".into(),
            ..record.clone()
        },
        GithubReplyRecord {
            candidate_id: queued,
            ..record.clone()
        },
        GithubReplyRecord {
            expect: f.expect("b"),
            ..record.clone()
        },
        other_generation,
    ] {
        assert_eq!(f.reply_as(refused), GithubReplyRecorded::Refused);
    }
    assert_eq!(f.inbox("a", "pending"), 0);
    f.tombstone(&thread("a"));
    assert_eq!(f.reply_as(record), GithubReplyRecorded::Refused);
}

// Given: delivered candidates of two bindings
// When: one binding's route moves away and back, and the other's intake conversation changes
// Then: replies about both are refused
#[test]
fn reply_refused_for_retired_old_generation_or_old_route() {
    let f = Fixture::new();
    let routed = f.delivered("a", 1, LEAD_RUN);
    let moved = f.delivered("b", 2, LEAD_RUN);
    f.observe(&[bound("a", Some("other")), bound("b", Some(LEAD))]);
    let mut renewed = bound("b", Some(LEAD));
    renewed.identity.as_mut().unwrap().intake_thread = Some("intake-new".into());
    renewed.config_fp = "moved".into();
    f.observe(&[bound("a", Some(LEAD)), renewed]);

    for (key, id) in [("a", &routed), ("b", &moved)] {
        assert_eq!(
            f.word(key, id, GithubCandidateOutcome::Accepted),
            GithubReplyRecorded::Refused,
            "{key}"
        );
        assert_eq!(f.row(id).outcome, None);
    }
}

// Given: an undecodable state row of `a` that carries the candidate and word of `b`
// When: `b` reports that word twice
// Then: both are recorded and one item of `b` waits
#[test]
fn damaged_state_row_of_a_with_b_candidate_id_does_not_block_b() {
    let f = Fixture::new();
    let a = f.delivered("a", 1, LEAD_RUN);
    let b = f.delivered("b", 2, LEAD_RUN);
    f.word("a", &a, GithubCandidateOutcome::Accepted);
    f.damage(&format!(
        "UPDATE github_intake_inbox SET candidate_id = '{b}', generation = 'x' \
         WHERE binding_key = 'a'"
    ));

    for _ in 0..2 {
        assert_eq!(
            f.word("b", &b, GithubCandidateOutcome::Accepted),
            GithubReplyRecorded::Recorded
        );
    }

    assert_eq!(f.inbox("b", "pending"), 1);
}

// Given: 25 notices and two replies
// When: the intake claims
// Then: the replies come first in one claim of twenty that uses one slot
#[test]
fn mixed_claim_inbox_first_one_slot_at_most_twenty() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, LEAD_RUN);
    f.word("a", &id, GithubCandidateOutcome::Accepted);
    f.instruct("a", &id, "check the tests");
    f.notice_round("a", 10..35);

    let claim = f.claimed("a");

    assert_eq!(claim.inbox.len(), 2);
    assert_eq!(claim.notices.len(), 18);
    assert!(claim.round_seq.is_some());
    assert_eq!(f.slots(), 1);
    f.adopt(&claim).unwrap().unwrap();
    assert_eq!(f.inbox("a", "delivered"), 2);
}

// Given: a reply and no polling round
// When: the intake claims
// Then: the claim uses a wake slot and no round, and adopting it moves no round token
#[test]
fn inbox_only_claim_skips_round_token_takes_slot() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, LEAD_RUN);
    f.word("a", &id, GithubCandidateOutcome::Accepted);

    let claim = f.claimed("a");

    assert_eq!(claim.round_seq, None);
    assert!(claim.notices.is_empty());
    assert_eq!(
        bodies(&claim),
        [state_item(&id, GithubCandidateOutcome::Accepted)]
    );
    assert_eq!(f.slots(), 1);
    f.adopt(&claim).unwrap().unwrap();
    assert_eq!(
        f.count("SELECT count(*) FROM github_poll_state WHERE delivered_round_seq > 0"),
        0
    );
}

// Given: a binding that used its wakes of the hour
// When: a reply waits
// Then: it is held and no slot is added
#[test]
fn wake_cap_holds_inbox_only_claims() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, LEAD_RUN);
    f.word("a", &id, GithubCandidateOutcome::Accepted);
    let mut request = f.claim_request("a");
    request.wakes_per_hour = 1;
    assert!(matches!(
        f.claim_notices(request.clone()).outcome,
        GithubClaimOutcome::Claimed { .. }
    ));

    assert_eq!(
        f.claim_notices(request).outcome,
        GithubClaimOutcome::WakeCap {
            next_free_at_ns: NOW + 3_600_000_000_000,
        }
    );

    assert_eq!(f.slots(), 1);
    assert_eq!(f.inbox("a", "pending"), 1);
}

// Given: a waiting reply about a candidate whose route then moves
// When: the intake claims
// Then: it is obsolete and keeps no text, and only the route change is told
#[test]
fn inbox_items_of_retired_or_old_route_candidates_obsolete() {
    let f = Fixture::new();
    let retired = f.delivered("a", 1, LEAD_RUN);
    f.instruct("a", &retired, "look again");
    f.observe(&[bound("a", Some("other")), bound("b", Some(LEAD))]);

    let claim = f.claimed("a");

    assert_eq!(
        bodies(&claim),
        [GithubInboxBody::RouteChanged { lead_set: true }]
    );
    assert_eq!(f.inbox("a", "obsolete"), 1);
    assert_eq!(
        f.count("SELECT count(*) FROM github_intake_inbox WHERE text IS NOT NULL"),
        0
    );
}

// Given: a waiting reply about an item of `alice`, and `@me` listed
// When: the viewer is someone else, and then `alice`
// Then: it is claimed for the first and obsolete for the second
#[test]
fn inbox_author_judged_only_after_viewer_known() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, LEAD_RUN);
    f.word("a", &id, GithubCandidateOutcome::Accepted);
    let mut request = f.claim_request("a");
    request.ignore = vec!["@me".into()];

    request.viewer_login = Some("someone".into());
    assert!(matches!(
        f.claim_notices(request.clone()).outcome,
        GithubClaimOutcome::Claimed { .. }
    ));
    request.viewer_login = Some("alice".into());
    assert_eq!(
        f.claim_notices(request).outcome,
        GithubClaimOutcome::RoundSpent
    );
    assert_eq!(f.inbox("a", "obsolete"), 1);
}

// Given: a valid reply and `@me` listed in a process that has not resolved it
// When: the intake claims before and after it is resolved
// Then: the claim is held with the reply pending, and then it is taken
#[test]
fn cold_start_without_viewer_keeps_valid_inbox_pending() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, LEAD_RUN);
    f.word("a", &id, GithubCandidateOutcome::Accepted);
    let mut request = f.claim_request("a");
    request.ignore = vec!["@me".into()];

    assert_eq!(
        f.claim_notices(request.clone()).outcome,
        GithubClaimOutcome::Held
    );
    assert_eq!(f.inbox("a", "pending"), 1);
    assert_eq!(f.slots(), 0);

    request.viewer_login = Some("someone".into());
    let GithubClaimOutcome::Claimed { inbox, .. } = f.claim_notices(request).outcome else {
        panic!("expected a claim");
    };
    assert_eq!(inbox.len(), 1);
}

// Given: a binding whose lead changes twice before the intake runs
// When: it claims and adopts, and claims again
// Then: one change is told, the newest, and only once
#[test]
fn route_changed_coalesced_and_delivered_once() {
    let f = Fixture::new();
    f.observe(&[bound("a", Some("other")), bound("b", Some(LEAD))]);
    f.observe(&[bound("a", None), bound("b", Some(LEAD))]);

    let claim = f.claimed("a");

    assert_eq!(
        bodies(&claim),
        [GithubInboxBody::RouteChanged { lead_set: false }]
    );
    f.adopt(&claim).unwrap().unwrap();
    assert_eq!(f.inbox("a", "pending"), 0);
    assert!(!f.pending_for("a"));
    assert_eq!(
        f.claim_notices(f.claim_request("a")).outcome,
        GithubClaimOutcome::RoundSpent
    );
}

// Given: a deleted intake thread whose lead changes while another binding is switched off or
//        removed
// When: that is observed
// Then: the observation commits what it says of the other binding, and nothing is queued for
//       the deleted conversation
#[test]
fn deleted_intake_route_change_with_b_off_or_removed_commits_b_notifies_no_one() {
    let f = Fixture::new();
    let b = f.queued("b", 1);
    let before = f.expect("b").config_revision;
    f.tombstone(&thread("a"));
    let told_a = "SELECT count(*) FROM github_intake_inbox WHERE binding_key = 'a'";

    // `b` switched off: its revision moves and its route and candidate are kept.
    let mut off = bound("b", Some(LEAD));
    off.config_fp = "off".into();
    f.observe(&[bound("a", Some("other")), off]);

    assert!(f.expect("b").config_revision > before);
    assert_eq!(f.state(&b), GithubCandidateState::Queued);
    assert_eq!(f.count(told_a), 0);

    // `b` removed.
    f.observe(&[bound("a", Some(LEAD))]);

    assert_eq!(f.state(&b), GithubCandidateState::Retired);
    assert_eq!(f.count(told_a), 0);
}

// Given: a readable and an unreadable inbox row
// When: the intake claims
// Then: the unreadable one is removed and reported and the other is taken
#[test]
fn damaged_inbox_row_quarantined_others_delivered_diagnostic_returned() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, LEAD_RUN);
    f.instruct("a", &id, "first");
    f.instruct("a", &id, "second");
    f.damage("UPDATE github_intake_inbox SET kind = 'x' WHERE text = 'first'");

    let tx = f.claim_notices(f.claim_request("a"));

    assert_eq!(
        tx.diagnostics,
        [GithubRowDiagnostic {
            code: GithubRowDiagnostic::INBOX_QUARANTINED,
            binding: Some("a".into()),
            rows: 1,
        }]
    );
    let GithubClaimOutcome::Claimed { inbox, .. } = tx.outcome else {
        panic!("expected a claim");
    };
    assert_eq!(inbox.len(), 1);
    assert_eq!(f.count("SELECT count(*) FROM github_intake_inbox"), 1);
}

// Given: a claimed instruction
// When: it is adopted twice
// Then: the first marks it delivered with its receipt and no text, the second changes nothing
#[test]
fn adoption_marks_delivered_clears_text_replay_safe_token_only_with_notices() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, LEAD_RUN);
    f.instruct("a", &id, "look again");
    let claim = f.claimed("a");
    let item = claim.inbox[0].item_id.clone();

    f.adopt(&claim).unwrap().unwrap();
    assert_eq!(f.adopt(&claim).unwrap(), None);

    assert_eq!(
        f.handle()
            .adopted_github_inbox_ids(vec![item.clone()])
            .unwrap(),
        std::slice::from_ref(&item)
    );
    assert_eq!(
        f.count("SELECT count(*) FROM github_intake_inbox WHERE text IS NULL"),
        1
    );
    assert_eq!(
        f.count(&format!(
            "SELECT count(*) FROM host_input_receipts WHERE prompt_id = 'github-inbox:{item}'"
        )),
        1
    );
}

// Given: a delivered row of `a` that carries the receipt ID `b`'s item needs
// When: `b` claims and adopts
// Then: `b` commits
#[test]
fn damaged_inbox_receipt_of_a_does_not_block_b() {
    let f = Fixture::new();
    let a = f.delivered("a", 1, LEAD_RUN);
    let b = f.delivered("b", 2, LEAD_RUN);
    f.word("a", &a, GithubCandidateOutcome::Accepted);
    f.word("b", &b, GithubCandidateOutcome::Accepted);
    let claim = f.claimed("b");
    f.damage(&format!(
        "UPDATE github_intake_inbox SET state = 'delivered', \
         receipt_prompt_id = 'github-inbox:{}' WHERE binding_key = 'a'",
        claim.inbox[0].item_id
    ));

    f.adopt(&claim).unwrap().unwrap();

    assert_eq!(f.inbox("b", "delivered"), 1);
}

// Given: a claimed reply whose candidate the route then moves away from
// When: it is adopted
// Then: it is refused and stays pending
#[test]
fn adoption_refuses_a_reply_whose_route_moved_after_the_claim() {
    let f = Fixture::new();
    let id = f.delivered("a", 1, LEAD_RUN);
    f.word("a", &id, GithubCandidateOutcome::Accepted);
    let mut claim = f.claimed("a");
    f.observe(&[bound("a", Some("other")), bound("b", Some(LEAD))]);
    claim.expect = f.expect("a");

    assert!(matches!(
        f.adopt(&claim),
        Err(StorageError::LaneDeliveryConflict("stale_inbox"))
    ));
    assert_eq!(f.inbox("a", "delivered"), 0);
}
