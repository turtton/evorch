//! ADR 0044: a close is the lead's (or a human's) management judgement. These cover what
//! it requires (current lead root, revisions, latest Ready for the current brief), what it
//! never requires (artifact revision, review, PR facts) and what it records.
use super::*;

fn ready_without_artifact(f: &Fixture) {
    let mut ready = report(LaneStatus::Ready);
    ready.artifact_revision = None;
    f.h().append_lane_report("lane-1", 1, ready, 3).unwrap();
}
fn payload(f: &Fixture, close_id: &str) -> LaneCloseResult {
    serde_json::from_str(
        &f.sql()
            .query_row(
                "SELECT payload FROM lane_closes WHERE close_id=?1",
                [close_id],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap()
}
fn closed_notices(f: &Fixture) -> u64 {
    f.sql()
        .query_row(
            "SELECT COUNT(*) FROM lane_notifications WHERE event_kind='closed'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}
fn second_ready() -> LaneReportInput {
    let mut ready = report(LaneStatus::Ready);
    ready.summary = "second ready".into();
    ready
}
fn states(f: &Fixture) -> (LaneReadyState, Vec<LaneAttentionAction>) {
    let item = f
        .h()
        .lane_attention(filter(), None, 20)
        .unwrap()
        .items
        .into_iter()
        .find(|i| matches!(i.kind, LaneAttentionKind::ReadyUnclosed { .. }))
        .unwrap();
    let LaneAttentionKind::ReadyUnclosed { readiness, .. } = item.kind else {
        unreachable!()
    };
    (readiness, item.available_actions)
}
fn revise_brief(f: &Fixture, at: i64) {
    let mut brief = f.db().lane("lane-1").unwrap().unwrap().brief;
    brief.objective = format!("revised objective {at}");
    f.h().revise_lane_brief("lane-1", 1, brief, at).unwrap();
}

#[test]
fn a_ready_without_any_artifact_or_review_closes_on_the_leads_judgement_alone() {
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    let closed = f.h().close_lane(close_now(&f)).unwrap();
    assert_eq!(closed.kind, LaneCloseKind::LeadClosed);
    assert_eq!(closed.outcome, LaneCloseOutcome::Closed);
    assert_eq!(closed.artifact_revision, None);
    assert_eq!(closed.review, None);
    assert_eq!(closed.note, "accepted on my own judgement");
    assert_eq!(closed.ready_seq, Some(1));
    // The deciding root is recorded from the trusted closer, immutably.
    assert_eq!(
        closed.closed_by,
        Some(LaneCloseActor::Lead {
            thread_id: "lead".into(),
            root_run_id: "lead-root".into()
        })
    );
    assert_eq!(
        closed.pr_context.as_ref().unwrap().status,
        LanePrContextStatus::NotLinked
    );
    assert_eq!(payload(&f, &closed.close_id), {
        let mut stored = closed.clone();
        stored.outcome = LaneCloseOutcome::Closed;
        stored
    });
    assert_eq!(f.count("lane_closes"), 1);
    assert_eq!(closed_notices(&f), 0);
}

#[test]
fn a_leads_own_close_is_recorded_without_notifying_it_and_a_human_close_still_notifies() {
    let closed_keys = |f: &Fixture| -> u64 {
        f.sql()
            .query_row(
                "SELECT COUNT(*) FROM lane_delivery_keys WHERE event_kind='closed'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    let request = close_now(&f);
    let closed = f.h().close_lane(request.clone()).unwrap();
    assert_eq!(
        f.h().current_lane_close("lane-1".into()).unwrap(),
        Some(closed)
    );
    assert_eq!(
        f.h().close_lane(request).unwrap().outcome,
        LaneCloseOutcome::AlreadyClosed
    );
    assert_eq!((closed_notices(&f), closed_keys(&f)), (0, 0));

    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    f.h()
        .close_lane(human_close(&f, LaneCloseKind::HumanClosed))
        .unwrap();
    assert_eq!((closed_notices(&f), closed_keys(&f)), (1, 1));
}

#[test]
fn the_record_keeps_the_ready_as_reported_and_the_review_as_it_was_decided() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 3)
        .unwrap();
    let r = begin(&f, 1);
    let mut caveats = r.clone();
    caveats.caveats =
        vec!["artifact differs from the Ready's revision when the review started".into()];
    f.h().begin_lane_verification(caveats).unwrap();
    let closed = f.h().close_lane(close_request(&r)).unwrap();
    let review = closed.review.as_ref().unwrap();
    assert_eq!(review.state, LaneVerificationState::Pending);
    assert_eq!(review.verdict, None);
    assert!(review.targets_this_ready);
    assert!(!review.artifact_rechecked_at_close);
    assert_eq!(review.caveats.len(), 1);
    assert_eq!(
        closed.artifact_revision,
        Some(ArtifactRevision::CommitSha("a".repeat(40)))
    );
    assert_eq!(closed.report_brief_revision, Some(closed.brief_revision));
}

#[test]
fn a_review_of_another_lane_or_an_unknown_one_is_an_input_error() {
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    let mut unknown = close_now(&f);
    unknown.verification_id = Some(VerificationId([9; 16]));
    rejected(
        f.h().close_lane(unknown),
        LaneOperationError::VerificationMissing,
    );
    f.lane(2, LanePolicy::Attached);
    f.h().start_lane_run("lane-2", 0, "run-2", 2).unwrap();
    f.h()
        .append_lane_report("lane-2", 1, report(LaneStatus::Ready), 3)
        .unwrap();
    let mut other = begin(&f, 5);
    other.target = f.h().lane_verification_target("lane-2".into()).unwrap();
    f.h().begin_lane_verification(other.clone()).unwrap();
    let mut attach = close_now(&f);
    attach.verification_id = Some(other.verification_id);
    rejected(f.h().close_lane(attach), LaneOperationError::InvalidInput);
    assert_eq!(f.count("lane_closes"), 0);
}

#[test]
fn a_ready_for_an_older_brief_is_rejected_as_stale_brief() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 3)
        .unwrap();
    revise_brief(&f, 40);
    // The lead looked again after the revision, so every revision matches; only the
    // Ready itself is for the old brief.
    let now = f.h().lane_close_context("lane-1".into()).unwrap();
    assert_eq!(now.latest_ready_seq, Some(1));
    assert!(now.ready_brief_revision < Some(now.brief_revision));
    rejected(
        f.h().close_lane(close_now(&f)),
        LaneOperationError::StaleBrief,
    );
    assert_eq!(f.count("lane_closes"), 0);
    // A human may still end it, and a Ready for the new brief closes normally.
    f.h()
        .append_lane_report("lane-1", 1, second_ready(), 41)
        .unwrap();
    assert_eq!(f.h().close_lane(close_now(&f)).unwrap().ready_seq, Some(2));
}

#[test]
fn only_the_latest_ready_can_be_closed() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 3)
        .unwrap();
    let old = close_now(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Working), 4)
        .unwrap();
    rejected(
        f.h().close_lane(old.clone()),
        LaneOperationError::StaleReady,
    );
    // Working is not a Ready, even for the current revisions.
    let mut working = close_now(&f);
    working.ready_seq = Some(2);
    rejected(f.h().close_lane(working), LaneOperationError::StaleReady);
    f.h()
        .append_lane_report("lane-1", 1, second_ready(), 5)
        .unwrap();
    rejected(f.h().close_lane(old), LaneOperationError::StaleReady);
    f.h().close_lane(close_now(&f)).unwrap();
}

#[test]
fn the_callers_root_is_compared_with_the_lead_thread_inside_the_close_transaction() {
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    let before_swap = close_now(&f);
    // A Stop followed by a restart replaced the root of the lead thread after the
    // runtime had authorized the caller and before the close committed.
    f.sql()
        .execute(
            "UPDATE threads SET root_run_id='lead-root-restarted' WHERE thread_id='lead'",
            [],
        )
        .unwrap();
    rejected(
        f.h().close_lane(before_swap),
        LaneOperationError::NotCurrentLead,
    );
    assert_eq!(f.count("lane_closes"), 0);
    assert_eq!(closed_notices(&f), 0);
    let mut restarted = close_now(&f);
    restarted.closer = LaneCloser::Lead {
        thread_id: "lead".into(),
        root_run_id: "lead-root-restarted".into(),
    };
    let closed = f.h().close_lane(restarted).unwrap();
    assert_eq!(
        closed.closed_by,
        Some(LaneCloseActor::Lead {
            thread_id: "lead".into(),
            root_run_id: "lead-root-restarted".into()
        })
    );
    // Not the lead thread at all.
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    let mut other_thread = close_now(&f);
    other_thread.closer = LaneCloser::Lead {
        thread_id: "somebody-else".into(),
        root_run_id: "lead-root".into(),
    };
    rejected(
        f.h().close_lane(other_thread),
        LaneOperationError::NotCurrentLead,
    );
}

#[test]
fn a_retry_returns_the_standing_close_and_never_reopens_a_cleared_one() {
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    let request = close_now(&f);
    let first = f.h().close_lane(request.clone()).unwrap();
    // The response was lost: the same request returns the same record, with the first
    // closer's note, and adds no row or notice.
    let mut retry = request.clone();
    retry.note = "a different wording".into();
    let again = f.h().close_lane(retry).unwrap();
    assert_eq!(again.outcome, LaneCloseOutcome::AlreadyClosed);
    assert_eq!(again.close_id, first.close_id);
    assert_eq!(again.note, first.note);
    assert_eq!(f.count("lane_closes"), 1);
    assert_eq!(closed_notices(&f), 0);
    // New input for the lane clears the close; the old request is stale, not a re-close.
    f.h()
        .accept_lane_user_input("lane-1".into(), user_receipt())
        .unwrap();
    assert_eq!(f.h().current_lane_close("lane-1".into()).unwrap(), None);
    rejected(f.h().close_lane(request), LaneOperationError::StaleRequest);
    assert_eq!(f.h().current_lane_close("lane-1".into()).unwrap(), None);
    assert_eq!(f.count("lane_closes"), 1);
}

#[test]
fn close_and_each_user_report_brief_or_management_commit_revoke_cleanup() {
    use storage::{lane_instructions::*, lane_management::*};

    for update in [
        "lane input",
        "host receipt",
        "snapshot receipts",
        "context receipts",
        "context evidence",
        "report",
        "report with delivery",
        "brief",
        "lead brief instruction",
        "management",
    ] {
        let f = Fixture::new();
        started(&f);
        if update == "lead brief instruction" {
            f.h().upsert_run_context(&snapshot().record).unwrap();
        }
        ready_without_artifact(&f);
        let writer = f.h();
        let before = writer.observe_close_cleanup().unwrap();
        writer.close_lane(close_now(&f)).unwrap();
        assert!(!before.is_current(), "close must revoke the previous probe");
        let observed = writer.observe_close_cleanup().unwrap();
        let retained = writer.observe_thread_ledger().unwrap();
        let lane = writer.lane("lane-1").unwrap().unwrap();
        let receipts = storage::HostInputWrite {
            inserts: vec![user_receipt()],
            ..Default::default()
        };
        let mut snapshot = snapshot();
        snapshot.record.run_id = "run-1".into();
        let mut brief = lane.brief;
        brief.objective = "Revised after the close".into();
        match update {
            "lane input" => writer
                .accept_lane_user_input("lane-1".into(), user_receipt())
                .unwrap(),
            "host receipt" => {
                writer
                    .append_host_input_accepted(&[], &[], None, &user_receipt())
                    .unwrap();
            }
            "snapshot receipts" => {
                writer
                    .save_snapshot_bundle_with_host_inputs(&snapshot, &receipts)
                    .unwrap();
            }
            "context receipts" => {
                writer
                    .upsert_run_context_with_receipts(&snapshot.record, &receipts)
                    .unwrap();
            }
            "context evidence" => {
                writer
                    .upsert_run_context_with_evidence_and_host_inputs(
                        &snapshot.record,
                        &[],
                        &[],
                        None,
                        &receipts,
                    )
                    .unwrap();
            }
            "report" => {
                writer
                    .append_lane_report("lane-1", 1, report(LaneStatus::Working), 4)
                    .unwrap();
            }
            "report with delivery" => {
                let mut working = report(LaneStatus::Working);
                working.producer = storage::lane_control::LaneReportProducer::Harness;
                writer
                    .append_lane_report_with_delivery("lane-1".into(), 1, working, 4)
                    .unwrap();
            }
            "brief" => {
                writer.revise_lane_brief("lane-1", 1, brief, 4).unwrap();
            }
            "lead brief instruction" => {
                writer
                    .apply_lane_instruction(
                        LaneInstructionRequest {
                            operation_id: "revise-1".into(),
                            lane_id: "lane-1".into(),
                            expected_management_revision: 1,
                            expected_brief_revision: 1,
                            action: LaneInstructionAction::ReviseBrief { brief },
                        },
                        LaneInstructionActor {
                            thread_id: "lead".into(),
                            root_run_id: "lead-root".into(),
                        },
                        4,
                    )
                    .unwrap();
            }
            "management" => {
                writer
                    .apply_lane_management_transition(
                        LaneManagementRequest {
                            operation_id: "manage-1".into(),
                            lane_id: "lane-1".into(),
                            expected_management_revision: 1,
                            action: LaneManagementAction::SetPolicy {
                                policy: ManagedLanePolicy::Summary,
                            },
                        },
                        LaneManagementActor::User,
                        None,
                        4,
                    )
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert_eq!(
            writer.current_lane_close("lane-1".into()).unwrap(),
            None,
            "{update}"
        );
        assert!(!observed.is_current(), "{update}");
        assert_eq!(retained.is_current(), update != "management", "{update}");
        assert!(
            writer.observe_close_cleanup().unwrap().is_current(),
            "{update}"
        );
    }
}

#[test]
fn close_projection_fences_a_clear_and_reclose_and_is_not_consumed_by_a_regular_mirror() {
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    let writer = f.h();
    let db = f.db();
    let pending = || db.pending_close_projection_after(None).unwrap();
    let reason = || db.close_projection("lane-1").unwrap().unwrap();
    let snapshot = || {
        writer
            .sidebar_projection_snapshot(vec!["thread-1".into()])
            .unwrap()
    };
    assert_eq!(pending(), None);
    let first = writer.close_lane(close_now(&f)).unwrap();
    assert_eq!(
        reason().archive_at_ns,
        None,
        "an explicit close starts a grace period; it archives nothing"
    );
    assert_eq!(pending(), None);
    assert_eq!(
        writer.archive_due_lane_close(first.at_ns - 1, 0).unwrap(),
        None,
        "the grace has not run out"
    );
    let first_archived_at = first.at_ns + 10;
    assert_eq!(
        writer
            .archive_due_lane_close(first.at_ns, first_archived_at)
            .unwrap()
            .as_deref(),
        Some("lane-1")
    );
    assert_eq!(reason().archive_at_ns, Some(first_archived_at));
    assert_eq!(pending().as_deref(), Some("lane-1"));
    let original = snapshot().fence;
    writer
        .project_sidebar_threads(vec![], original.clone(), true)
        .unwrap();
    assert_eq!(pending().as_deref(), Some("lane-1"));

    writer
        .append_lane_report("lane-1", 1, report(LaneStatus::Working), 4)
        .unwrap();
    assert_eq!(reason().archive_at_ns, None);
    writer
        .append_lane_report("lane-1", 1, second_ready(), 5)
        .unwrap();
    let second = writer.close_lane(close_now(&f)).unwrap();
    assert_ne!(first.close_id, second.close_id);
    let second_archived_at = second.at_ns + 10;
    assert_eq!(
        writer
            .archive_due_lane_close(second.at_ns, second_archived_at)
            .unwrap()
            .as_deref(),
        Some("lane-1"),
        "a new close starts a new grace period and is decided again"
    );
    assert!(
        writer
            .project_sidebar_close(vec![], original, "lane-1".into())
            .is_err()
    );
    assert_eq!(pending().as_deref(), Some("lane-1"));
    writer
        .project_sidebar_close(
            vec![storage::threads::ThreadUpsert {
                thread_id: "thread-1".into(),
                archived: Some(true),
                archive_revision: 1,
                ..Default::default()
            }],
            snapshot().fence,
            "lane-1".into(),
        )
        .unwrap();
    assert_eq!(pending(), None);
    let mut retry = close_now(&f);
    retry.at_ns += 1;
    assert_eq!(
        writer.close_lane(retry).unwrap().outcome,
        LaneCloseOutcome::AlreadyClosed
    );
    assert_eq!(reason().archive_at_ns, Some(second_archived_at));
    assert_eq!(pending(), None);
    revise_brief(&f, 7);
    assert_eq!(reason().archive_at_ns, None);
    assert_eq!(pending().as_deref(), Some("lane-1"));
    assert_eq!(closed_notices(&f), 0);
}

#[test]
fn opening_a_v84_close_backfills_the_archive_reason_without_reclosing() {
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    let request = close_now(&f);
    let first = f.h().close_lane(request.clone()).unwrap();
    let Fixture {
        _dir,
        config,
        storage,
    } = f;
    storage.close();
    {
        let conn = Connection::open(&config.db_path).unwrap();
        conn.execute_batch(concat!(
            include_str!("../../undo/undo_v138.sql"),
            include_str!("../../undo/undo_v137.sql"),
            include_str!("../../undo/undo_v135.sql"),
            include_str!("../../undo/undo_v134.sql"),
            include_str!("../../undo/undo_v133.sql"),
            include_str!("../../undo/undo_v132.sql"),
            include_str!("../../undo/undo_v131.sql"),
            include_str!("../../undo/undo_v130.sql"),
            include_str!("../../undo/undo_v129.sql"),
            include_str!("../../undo/undo_v128.sql"),
            include_str!("../../undo/undo_v127.sql"),
            include_str!("../../undo/undo_v126.sql"),
            include_str!("../../undo/undo_v125.sql"),
            include_str!("../../undo/undo_v124.sql"),
            include_str!("../../undo/undo_v123.sql"),
            include_str!("../../undo/undo_v122.sql"),
            include_str!("../../undo/undo_v121.sql"),
            include_str!("../../undo/undo_v120.sql"),
            include_str!("../../undo/undo_v119.sql"),
            include_str!("../../undo/undo_v118.sql"),
            include_str!("../../undo/undo_v117.sql"),
            include_str!("../../undo/undo_v116.sql"),
            include_str!("../../undo/undo_v115.sql"),
            include_str!("../../undo/undo_v114.sql"),
            include_str!("../../undo/undo_v113.sql"),
            include_str!("../../undo/undo_v112.sql"),
            include_str!("../../undo/undo_v111.sql"),
            include_str!("../../undo/undo_v110.sql"),
            include_str!("../../undo/undo_v109.sql"),
            include_str!("../../undo/undo_v108.sql"),
            include_str!("../../undo/undo_v107.sql"),
            include_str!("../../undo/undo_v106.sql"),
            include_str!("../../undo/undo_v105.sql"),
            include_str!("../../undo/undo_v104.sql"),
            include_str!("../../undo/undo_v103.sql"),
            include_str!("../../undo/undo_v102.sql"),
            include_str!("../../undo/undo_v101.sql"),
            include_str!("../../undo/undo_v100.sql"),
            include_str!("../../undo/undo_v99.sql"),
            include_str!("../../undo/undo_v98.sql"),
            include_str!("../../src/migrations/v5.sql"),
            include_str!("../../undo/undo_v96.sql"),
            include_str!("../../undo/undo_v95.sql"),
            include_str!("../../undo/undo_v94.sql"),
            include_str!("../../undo/undo_v93.sql"),
            include_str!("../../undo/undo_v92.sql"),
            include_str!("../../undo/undo_v91.sql"),
            include_str!("../../undo/undo_v89.sql"),
            include_str!("../../undo/undo_v88.sql"),
            include_str!("../../undo/undo_v87.sql"),
            include_str!("../../undo/undo_v86.sql"),
            include_str!("../../undo/undo_v85.sql"),
        ))
        .unwrap();
        conn.pragma_update(None, "user_version", 84).unwrap();
    }
    let storage = Storage::open(config.clone()).unwrap();
    let f = Fixture {
        _dir,
        config,
        storage,
    };
    let observed = f.db().close_projection("lane-1").unwrap().unwrap();
    assert_eq!(observed.current_close_id, Some(first.close_id.clone()));
    assert!(
        observed
            .archive_at_ns
            .is_some_and(|at_ns| at_ns > first.at_ns)
    );
    assert_eq!(
        f.db()
            .pending_close_projection_after(None)
            .unwrap()
            .as_deref(),
        Some("lane-1")
    );
    let replay = f.h().close_lane(request).unwrap();
    assert_eq!(replay.close_id, first.close_id);
    assert_eq!(replay.outcome, LaneCloseOutcome::AlreadyClosed);
    assert_eq!(f.db().close_projection("lane-1").unwrap(), Some(observed));
    assert_eq!(closed_notices(&f), 0);
}

#[test]
fn stale_management_and_request_revisions_are_rejected() {
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    let mut stale_management = close_now(&f);
    stale_management.expected_management_revision += 1;
    rejected(
        f.h().close_lane(stale_management),
        LaneOperationError::StaleManagement,
    );
    let mut stale_request = close_now(&f);
    stale_request.expected_request_revision += 1;
    rejected(
        f.h().close_lane(stale_request),
        LaneOperationError::StaleRequest,
    );
    assert_eq!(f.count("lane_closes"), 0);
}

#[test]
fn the_largest_note_references_review_and_caveats_still_fit_the_close_record() {
    let f = Fixture::new();
    started(&f);
    let mut ready = report(LaneStatus::Ready);
    ready.artifact_refs = (0..LANE_ARTIFACT_REFS_MAX)
        .map(|n| event_bus::LaneArtifactRef::Path {
            path: format!("{n}{}", "\"".repeat(150)),
        })
        .collect();
    f.h().append_lane_report("lane-1", 1, ready, 3).unwrap();
    let mut r = begin(&f, 1);
    r.caveats = (0..LANE_CAVEATS_MAX)
        .map(|n| format!("{n}{}", "\"".repeat(200)))
        .collect();
    f.h().begin_lane_verification(r.clone()).unwrap();
    let mut request = close_request(&r);
    request.note = "\"é".repeat(LANE_CLOSE_NOTE_MAX_BYTES / 3);
    let closed = f.h().close_lane(request).unwrap();
    let stored = payload(&f, &closed.close_id);
    assert_eq!(stored.artifact_refs.len(), LANE_ARTIFACT_REFS_MAX);
    assert_eq!(stored.review.unwrap().caveats.len(), LANE_CAVEATS_MAX);
    // One byte over the note limit, or an empty note, is an input error.
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    let mut long = close_now(&f);
    long.note = "x".repeat(LANE_CLOSE_NOTE_MAX_BYTES + 1);
    rejected(f.h().close_lane(long), LaneOperationError::InvalidInput);
    let mut empty = close_now(&f);
    empty.note = "  ".into();
    rejected(f.h().close_lane(empty), LaneOperationError::InvalidInput);
}

#[test]
fn a_human_close_or_discard_is_recorded_apart_from_a_lead_close() {
    let f = Fixture::new();
    started(&f);
    // No Ready at all: a human can still end the lane's ledger entry.
    let closed = f
        .h()
        .close_lane(human_close(&f, LaneCloseKind::HumanClosed))
        .unwrap();
    assert_eq!(closed.kind, LaneCloseKind::HumanClosed);
    assert_eq!(closed.ready_seq, None);
    assert_eq!(
        closed.closed_by,
        Some(LaneCloseActor::Human {
            surface: "web".into(),
            client_id: Some("client-1".into())
        })
    );
    let discard = f
        .h()
        .close_lane(human_close(&f, LaneCloseKind::Discarded))
        .unwrap();
    // One current close: the first one stands.
    assert_eq!(discard.outcome, LaneCloseOutcome::AlreadyClosed);
    assert_eq!(discard.kind, LaneCloseKind::HumanClosed);
    assert_eq!(f.count("lane_closes"), 1);
    // Nothing stopped or detached: the run, thread and attachment are untouched.
    assert_eq!(
        f.db().lane("lane-1").unwrap().unwrap().policy,
        LanePolicy::Attached
    );
    assert_eq!(
        f.sql()
            .query_row("SELECT kind FROM lane_closes", [], |r| r
                .get::<_, String>(0))
            .unwrap(),
        "human_closed"
    );
}

#[test]
fn a_lead_cannot_claim_a_human_kind_and_a_human_cannot_claim_a_lead_close() {
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    for kind in [LaneCloseKind::HumanClosed, LaneCloseKind::Discarded] {
        let mut request = close_now(&f);
        request.kind = kind;
        rejected(f.h().close_lane(request), LaneOperationError::InvalidInput);
    }
    let mut human = human_close(&f, LaneCloseKind::LeadClosed);
    human.ready_seq = None;
    rejected(f.h().close_lane(human), LaneOperationError::InvalidInput);
    let mut no_ready = close_now(&f);
    no_ready.ready_seq = None;
    rejected(f.h().close_lane(no_ready), LaneOperationError::InvalidInput);
    assert_eq!(f.count("lane_closes"), 0);
}

#[test]
fn ready_attention_says_why_it_waits_and_never_withholds_close() {
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    let (readiness, actions) = states(&f);
    assert_eq!(readiness, LaneReadyState::NoEvidence);
    assert!(actions.contains(&LaneAttentionAction::Close));
    assert!(actions.contains(&LaneAttentionAction::Verify));
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 4)
        .unwrap();
    assert_eq!(states(&f).0, LaneReadyState::Unreviewed);
    let r = begin(&f, 1);
    f.h().begin_lane_verification(r.clone()).unwrap();
    let (readiness, actions) = states(&f);
    assert_eq!(readiness, LaneReadyState::ReviewInProgress);
    assert!(actions.contains(&LaneAttentionAction::Close));
    assert!(!actions.contains(&LaneAttentionAction::Verify));
    let mut rejected_review = submission();
    rejected_review.verdict = LaneVerificationVerdict::Rejected;
    rejected_review.checks[0].passed = false;
    f.h()
        .submit_lane_verification(
            r.verification_id,
            r.reviewer_run_id.clone(),
            rejected_review,
            11,
        )
        .unwrap();
    done(&f, &r.reviewer_run_id, "Reviewer", "Done");
    f.h()
        .complete_lane_verification(r.verification_id, r.reviewer_run_id.clone(), 21)
        .unwrap();
    let (readiness, actions) = states(&f);
    assert_eq!(readiness, LaneReadyState::ReviewRejected);
    assert!(actions.contains(&LaneAttentionAction::Close));
    let approved = verified(&f, 2);
    assert_eq!(states(&f).0, LaneReadyState::AwaitingClose);
    f.h().close_lane(close_request(&approved)).unwrap();
    assert!(
        f.h()
            .lane_attention(filter(), None, 20)
            .unwrap()
            .items
            .is_empty()
    );
}

fn facts() -> storage::pull_requests::PullRequestFacts {
    use storage::pull_requests::*;
    PullRequestFacts {
        state: PullRequestState::Open,
        base_branch: "main".into(),
        head_repository: Some("owner/repo".into()),
        head_branch: "feature".into(),
        head_sha: "a".repeat(40),
        checks: vec![],
        checks_complete: true,
        review_decision: ReviewDecision::Approved,
    }
}
fn link_pr(f: &Fixture) -> storage::pull_requests::PullRequestKey {
    use storage::pull_requests::*;
    let key = PullRequestKey::github("owner/repo", 7).unwrap();
    f.h()
        .link_pull_request(LinkPullRequest {
            thread_id: "thread-1".into(),
            key: key.clone(),
            expected_revision: 0,
            at_ns: 2,
        })
        .unwrap();
    key
}

#[test]
fn a_close_without_a_review_still_records_the_stored_pr_context() {
    use storage::pull_requests::*;
    // Not linked.
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    let status = |f: &Fixture| f.h().close_lane(close_now(f)).unwrap().pr_context.unwrap();
    assert_eq!(status(&f).status, LanePrContextStatus::NotLinked);
    // Linked, nothing fetched yet.
    let f = Fixture::new();
    started(&f);
    link_pr(&f);
    ready_without_artifact(&f);
    let context = status(&f);
    assert_eq!(context.status, LanePrContextStatus::NoSnapshot);
    assert_eq!(context.evidence, None);
    // Fetched: the stored evidence is attached, with no fetch from the close.
    let f = Fixture::new();
    started(&f);
    let key = link_pr(&f);
    let seq = f.h().begin_pull_request_fetch(&key).unwrap();
    f.h()
        .commit_pull_request_fetch(&key, seq, facts(), 5)
        .unwrap();
    ready_without_artifact(&f);
    let stored = f.h().lane_pr_evidence("thread-1".into()).unwrap();
    let context = status(&f);
    assert_eq!(context.status, LanePrContextStatus::Available);
    assert_eq!(context.evidence, stored);
    assert_eq!(
        f.h()
            .pull_request_snapshot(&key)
            .unwrap()
            .unwrap()
            .fetch_seq,
        seq
    );
    // The latest fetch failed: the earlier evidence is kept and the failure is named.
    let f = Fixture::new();
    started(&f);
    let key = link_pr(&f);
    let seq = f.h().begin_pull_request_fetch(&key).unwrap();
    f.h()
        .commit_pull_request_fetch(&key, seq, facts(), 5)
        .unwrap();
    let failed = f.h().begin_pull_request_fetch(&key).unwrap();
    f.h()
        .fail_pull_request_fetch(
            &key,
            failed,
            FetchFailure {
                kind: FetchErrorKind::Network,
                message: "unavailable".into(),
            },
            24,
        )
        .unwrap();
    ready_without_artifact(&f);
    let context = status(&f);
    assert_eq!(context.status, LanePrContextStatus::LastFetchFailed);
    assert!(context.evidence.is_some());
}

#[test]
fn a_reviewer_that_ended_without_a_complete_submission_is_incomplete_not_under_review() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 3)
        .unwrap();
    let r = begin(&f, 1);
    f.h().begin_lane_verification(r.clone()).unwrap();
    assert_eq!(states(&f).0, LaneReadyState::ReviewInProgress);
    // The run ended (failed or cancelled) but nothing wrote that back, e.g. a crash:
    // attention derives it from the Reviewer's own record and changes nothing.
    done(&f, &r.reviewer_run_id, "Reviewer", "Error");
    let (readiness, actions) = states(&f);
    assert_eq!(readiness, LaneReadyState::ReviewIncomplete);
    assert!(actions.contains(&LaneAttentionAction::Verify));
    assert!(actions.contains(&LaneAttentionAction::Close));
    assert_eq!(
        f.h()
            .lane_verification(r.verification_id)
            .unwrap()
            .unwrap()
            .state,
        LaneVerificationState::Pending
    );
    // Writing it back is bound to the reserved run and changes only a running review.
    rejected(
        f.h()
            .incomplete_lane_verification(r.verification_id, "reviewer-2".into()),
        LaneOperationError::NotResponder,
    );
    let marked = f
        .h()
        .incomplete_lane_verification(r.verification_id, r.reviewer_run_id.clone())
        .unwrap();
    assert_eq!(marked.state, LaneVerificationState::Incomplete);
    assert_eq!(states(&f).0, LaneReadyState::ReviewIncomplete);
    // An Incomplete review is not a rejection and a close records it as it was.
    let closed = f.h().close_lane(close_request(&r)).unwrap();
    assert_eq!(
        closed.review.unwrap().state,
        LaneVerificationState::Incomplete
    );
}

#[test]
fn a_finished_review_is_never_downgraded_and_a_silent_finish_is_incomplete() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 3)
        .unwrap();
    // Submitted and ended normally, but the completion write was lost (crash): the
    // submission stands, so it is shown by what it says, not as running or incomplete.
    let r = begin(&f, 1);
    f.h().begin_lane_verification(r.clone()).unwrap();
    f.h()
        .submit_lane_verification(
            r.verification_id,
            r.reviewer_run_id.clone(),
            submission(),
            11,
        )
        .unwrap();
    done(&f, &r.reviewer_run_id, "Reviewer", "Done");
    assert_eq!(states(&f).0, LaneReadyState::AwaitingClose);
    f.h()
        .complete_lane_verification(r.verification_id, r.reviewer_run_id.clone(), 21)
        .unwrap();
    let unchanged = f
        .h()
        .incomplete_lane_verification(r.verification_id, r.reviewer_run_id.clone())
        .unwrap();
    assert_eq!(unchanged.state, LaneVerificationState::Completed);
    // A Reviewer that finished normally without submitting is incomplete.
    let silent = begin(&f, 2);
    f.h().begin_lane_verification(silent.clone()).unwrap();
    done(&f, &silent.reviewer_run_id, "Reviewer", "Done");
    assert_eq!(states(&f).0, LaneReadyState::ReviewIncomplete);
}

#[test]
fn a_close_records_a_reviewer_that_already_ended_as_it_ended_not_as_running() {
    // Stopped by the operator (resumable, so never written back) before it submitted.
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 3)
        .unwrap();
    let r = begin(&f, 1);
    f.h().begin_lane_verification(r.clone()).unwrap();
    done(&f, &r.reviewer_run_id, "Reviewer", "Stopped");
    let closed = f.h().close_lane(close_request(&r)).unwrap();
    assert_eq!(
        closed.review.unwrap().state,
        LaneVerificationState::Incomplete
    );
    // The review itself is untouched: only the close's reference is derived.
    assert_eq!(
        f.h()
            .lane_verification(r.verification_id)
            .unwrap()
            .unwrap()
            .state,
        LaneVerificationState::Pending
    );
    // Submitted, then ended normally, with the completion write lost: it is recorded by
    // what it says.
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 3)
        .unwrap();
    let r = begin(&f, 1);
    f.h().begin_lane_verification(r.clone()).unwrap();
    f.h()
        .submit_lane_verification(
            r.verification_id,
            r.reviewer_run_id.clone(),
            submission(),
            11,
        )
        .unwrap();
    done(&f, &r.reviewer_run_id, "Reviewer", "Done");
    let review = f.h().close_lane(close_request(&r)).unwrap().review.unwrap();
    assert_eq!(review.state, LaneVerificationState::Completed);
    assert_eq!(review.verdict, Some(LaneVerificationVerdict::Approved));
    // A Reviewer still running (only a checkpoint on record) is recorded as running.
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 3)
        .unwrap();
    let r = begin(&f, 1);
    f.h().begin_lane_verification(r.clone()).unwrap();
    done(&f, &r.reviewer_run_id, "Reviewer", "Checkpoint");
    assert_eq!(
        f.h()
            .close_lane(close_request(&r))
            .unwrap()
            .review
            .unwrap()
            .state,
        LaneVerificationState::Pending
    );
}

#[test]
fn the_preview_gives_a_person_what_to_read_and_the_revisions_a_close_compares() {
    let f = Fixture::new();
    started(&f);
    let before = f.db().lane_close_preview("lane-1").unwrap();
    assert_eq!(before.ready, None);
    assert_eq!(before.readiness, None);
    assert_eq!(before.current_close, None);
    assert_eq!(before.pr_context.status, LanePrContextStatus::NotLinked);

    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 3)
        .unwrap();
    let preview = f.db().lane_close_preview("lane-1").unwrap();
    // The same revisions the writer path compares, so a screen built on this read is
    // exactly as current as the ledger was when it was read.
    assert_eq!(
        preview.context,
        f.h().lane_close_context("lane-1".into()).unwrap()
    );
    assert_eq!(preview.context.latest_ready_seq, Some(1));
    assert_eq!(preview.ready.as_ref().unwrap().summary, "result");
    assert_eq!(preview.readiness, Some(LaneReadyState::Unreviewed));
    assert_eq!(
        preview.lane.brief,
        f.db().lane("lane-1").unwrap().unwrap().brief
    );

    let closed = f
        .h()
        .close_lane(human_close(&f, LaneCloseKind::HumanClosed))
        .unwrap();
    let after = f.db().lane_close_preview("lane-1").unwrap();
    assert_eq!(
        after.current_close.as_ref().unwrap().close_id,
        closed.close_id
    );
    assert_eq!(
        f.db().current_lane_close("lane-1").unwrap().unwrap().kind,
        LaneCloseKind::HumanClosed
    );

    // New work clears the close and moves the revision a stale screen would still hold.
    f.h()
        .append_lane_report("lane-1", 1, second_ready(), 5)
        .unwrap();
    let moved = f.db().lane_close_preview("lane-1").unwrap();
    assert_eq!(moved.current_close, None);
    assert!(moved.context.request_revision > preview.context.request_revision);
    assert_eq!(f.db().current_lane_close("lane-1").unwrap(), None);
}

#[test]
fn the_preview_counts_every_unanswered_question_of_the_lane_whether_or_not_it_was_forwarded() {
    let f = Fixture::new();
    started(&f);
    let open = |f: &Fixture| {
        f.db()
            .lane_close_preview("lane-1")
            .unwrap()
            .open_question_count
    };
    assert_eq!(open(&f), 0);

    // A child run asked and nothing was forwarded to the lead yet: there is no route, but the
    // person ending the lane still has to hear about it.
    let route = child_question(&f);
    assert_eq!(f.count("lane_question_routes"), 0);
    assert_eq!(open(&f), 1);

    // Forwarding adds a route for the same question and never a second count.
    f.h()
        .bind_user_questions(
            "child",
            "child-continuation",
            std::slice::from_ref(&route.question_id),
        )
        .unwrap();
    f.h().forward_lane_question(route.clone()).unwrap();
    assert_eq!(f.count("lane_question_routes"), 1);
    assert_eq!(open(&f), 1);

    // Ending the lane by hand without any Ready records the close and nothing else: the
    // question is still waiting for an answer, as the confirmation told the person.
    let questions = f.count("user_questions");
    f.h()
        .close_lane(human_close(&f, LaneCloseKind::HumanClosed))
        .unwrap();
    assert_eq!(open(&f), 1);
    assert_eq!(f.count("user_questions"), questions);
}

#[test]
fn the_preview_counts_an_unanswered_question_from_a_previous_lane_root() {
    let f = Fixture::new();
    started(&f);

    // Persist both roots as roots of this thread, as a restored/restarted thread does.
    let mut old_root = snapshot().record;
    old_root.run_id = "run-1".into();
    old_root.name = "chat:Orchestrator:thread-1".into();
    old_root.parent_run_id = None;
    f.h().upsert_run_context(&old_root).unwrap();

    let q = question(1, 0);
    f.h().create_user_question(&q).unwrap();
    let open = |f: &Fixture| {
        f.db()
            .lane_close_preview("lane-1")
            .unwrap()
            .open_question_count
    };
    assert_eq!(open(&f), 1);

    f.h().start_lane_run("lane-1", 1, "run-2", 4).unwrap();
    let mut new_root = old_root;
    new_root.run_id = "run-2".into();
    new_root.updated_at_ns = 11;
    f.h().upsert_run_context(&new_root).unwrap();

    assert_eq!(open(&f), 1);
    f.h()
        .answer_user_question(
            &q.id,
            "go on",
            &AnswerOrigin::Host {
                channel: Default::default(),
            },
        )
        .unwrap();
    assert_eq!(open(&f), 0);
}

#[test]
fn answered_questions_and_those_of_a_deleted_run_are_not_counted_and_other_lanes_are_not_mixed_in()
{
    let f = Fixture::new();
    started(&f);
    let open = |f: &Fixture| {
        f.db()
            .lane_close_preview("lane-1")
            .unwrap()
            .open_question_count
    };
    let first = child_question(&f);
    // A second question from another child run of the same lane root.
    let mut record = snapshot().record;
    record.run_id = "child-2".into();
    record.parent_run_id = Some("run-1".into());
    f.h().upsert_run_context(&record).unwrap();
    let mut second = question(1, 1);
    second.run_id = "child-2".into();
    second.root_run_id = "run-1".into();
    f.h().create_user_question(&second).unwrap();
    // A question of an unrelated root belongs to no lane here.
    f.h().create_user_question(&question(9, 0)).unwrap();
    assert_eq!(open(&f), 2);

    // An answer closes one; the run that was deleted takes the other with it.
    f.h()
        .answer_user_question(
            &first.question_id,
            "go on",
            &AnswerOrigin::Host {
                channel: Default::default(),
            },
        )
        .unwrap();
    assert_eq!(open(&f), 1);
    f.sql()
        .execute(
            "INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES ('child-2','thread-1','thread-1')",
            [],
        )
        .unwrap();
    assert_eq!(open(&f), 0);
}

#[test]
fn a_blocked_lane_a_person_discarded_no_longer_asks_for_attention() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Blocked), 3)
        .unwrap();
    let listed = || {
        f.h()
            .lane_attention(filter(), None, 20)
            .unwrap()
            .items
            .into_iter()
            .filter(|i| matches!(i.kind, LaneAttentionKind::Blocked { .. }))
            .count()
    };
    assert_eq!(listed(), 1);
    f.h()
        .close_lane(human_close(&f, LaneCloseKind::Discarded))
        .unwrap();
    assert_eq!(listed(), 0);
}

fn lead_kinds(f: &Fixture) -> Vec<&'static str> {
    let mut kinds = f
        .h()
        .lane_lead_inbox("lead".into(), String::new())
        .unwrap()
        .iter()
        .map(|n| match n.kind {
            LaneNotificationKind::Ready { .. } => "ready",
            LaneNotificationKind::Closed { .. } => "closed",
            _ => "other",
        })
        .collect::<Vec<_>>();
    kinds.sort_unstable();
    kinds
}
fn deliver(f: &Fixture, now: i64) {
    let batch = claim(&f.h(), now);
    let observed = f.h().observe_close_cleanup().unwrap();
    f.h()
        .accept_lane_delivery(batch.clone(), snapshot(), now + 1)
        .unwrap();
    assert!(!observed.is_current(), "adoption may carry lane input");
    f.h().ack_lane_delivery(batch, now + 2).unwrap();
}

#[test]
fn closing_a_lane_drops_its_read_notices_from_the_leads_listing_but_never_an_unread_one() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 3)
        .unwrap();
    deliver(&f, 10);
    // An open lane keeps listing what was already read.
    assert_eq!(lead_kinds(&f), ["ready"]);

    f.h()
        .close_lane(human_close(&f, LaneCloseKind::HumanClosed))
        .unwrap();
    // The read Ready of the now closed lane leaves the listing; the unread Closed stays.
    assert_eq!(lead_kinds(&f), ["closed"]);

    deliver(&f, 20);
    assert!(lead_kinds(&f).is_empty());
    // The durable ledger itself is untouched: the full inbox still holds both.
    assert_eq!(
        f.h()
            .lane_inbox("lead".into(), String::new())
            .unwrap()
            .len(),
        2
    );

    // The lead's own close queues nothing, so nothing is left to list.
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 3)
        .unwrap();
    deliver(&f, 10);
    f.h().close_lane(close_now(&f)).unwrap();
    assert!(lead_kinds(&f).is_empty());
}

/// The revisions one observation gives a lead: `(lane_id, ready_seq, management, request)`.
type Observed = (String, u64, u64, u64);

/// A lead close built only from what the lead observed, never from the close context.
fn close_from(observed: &Observed) -> CloseLane {
    let (lane_id, ready_seq, management, request) = observed.clone();
    CloseLane {
        closer: lead(),
        kind: LaneCloseKind::LeadClosed,
        lane_id,
        ready_seq: Some(ready_seq),
        expected_management_revision: management,
        expected_request_revision: request,
        note: "accepted on my own judgement".into(),
        verification_id: None,
        at_ns: 30,
    }
}
/// What the lead reads in its Ready notification.
fn notified(f: &Fixture) -> Observed {
    let notice = f
        .h()
        .lane_lead_inbox("lead".into(), String::new())
        .unwrap()
        .into_iter()
        .find(|n| matches!(n.kind, LaneNotificationKind::Ready { .. }))
        .expect("a Ready notification for the lead");
    let LaneNotificationKind::Ready {
        request_revision, ..
    } = notice.kind
    else {
        unreachable!()
    };
    // The lead reads these as JSON through `lane_list`.
    assert_eq!(
        serde_json::to_value(&notice).unwrap()["kind"]["request_revision"],
        request_revision
    );
    (
        notice.lane_id,
        notice.report_seq.unwrap(),
        notice.management_revision,
        request_revision,
    )
}
/// What the lead reads in the lane's `lane_list` entry.
fn listed(f: &Fixture) -> Observed {
    let page = f
        .h()
        .lane_list(LaneListRequest {
            lead_thread_id: "lead".into(),
            policy: None,
            cursor: None,
            limit: 20,
            include_closed: false,
        })
        .unwrap();
    let entry = &page.items[0];
    assert_eq!(
        serde_json::to_value(entry).unwrap()["request_revision"],
        entry.request_revision
    );
    (
        entry.lane_id.clone(),
        entry.latest_report.as_ref().unwrap().report_seq,
        entry.management_revision,
        entry.request_revision,
    )
}

#[test]
fn the_ready_notification_carries_the_revisions_a_first_close_needs() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 3)
        .unwrap();
    let observed = notified(&f);
    assert!(
        observed.3 > 0,
        "a report moves the request revision off zero"
    );
    let closed = f.h().close_lane(close_from(&observed)).unwrap();
    assert_eq!(closed.outcome, LaneCloseOutcome::Closed);
}

#[test]
fn the_lane_list_entry_alone_carries_what_a_first_close_needs() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 3)
        .unwrap();
    // lane_id, ready_seq and both revisions come from the one entry; neither the
    // notification nor the close context is read.
    let closed = f.h().close_lane(close_from(&listed(&f))).unwrap();
    assert_eq!(closed.outcome, LaneCloseOutcome::Closed);
}

#[test]
fn lane_input_after_the_ready_makes_the_notified_request_revision_stale() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 3)
        .unwrap();
    let before = notified(&f);
    assert_eq!(listed(&f), before);
    f.h()
        .accept_lane_user_input("lane-1".into(), user_receipt())
        .unwrap();
    let after = listed(&f);
    assert!(after.3 > before.3, "the listing follows the lane");
    rejected(
        f.h().close_lane(close_from(&before)),
        LaneOperationError::StaleRequest,
    );
    assert_eq!(f.count("lane_closes"), 0);
    // Reading the lane again gives a value that closes.
    let closed = f.h().close_lane(close_from(&after)).unwrap();
    assert_eq!(closed.outcome, LaneCloseOutcome::Closed);
}

fn list_lane_1(f: &Fixture, include_closed: bool) -> Vec<LaneListItem> {
    f.h()
        .lane_list(LaneListRequest {
            lead_thread_id: "lead".into(),
            policy: None,
            cursor: None,
            limit: 20,
            include_closed,
        })
        .unwrap()
        .items
}

#[test]
fn a_standing_close_of_any_kind_hides_the_lane_from_the_default_list_only() {
    for kind in [
        LaneCloseKind::LeadClosed,
        LaneCloseKind::HumanClosed,
        LaneCloseKind::Discarded,
    ] {
        let f = Fixture::new();
        started(&f);
        ready_without_artifact(&f);
        // A Ready that nobody closed is not a close: the lane stays in the default list.
        let open = list_lane_1(&f, false);
        assert_eq!(open.len(), 1, "{kind:?}");
        assert!(!open[0].closed, "{kind:?}");
        assert_eq!(serde_json::to_value(&open[0]).unwrap()["closed"], false);

        let request = if kind == LaneCloseKind::LeadClosed {
            close_now(&f)
        } else {
            human_close(&f, kind)
        };
        f.h().close_lane(request).unwrap();

        assert!(list_lane_1(&f, false).is_empty(), "{kind:?}");
        let all = list_lane_1(&f, true);
        assert_eq!(all.len(), 1, "{kind:?}");
        assert!(all[0].closed, "{kind:?}");
        assert_eq!(serde_json::to_value(&all[0]).unwrap()["closed"], true);
        // What the lead needs to read the lane is still on the entry.
        assert_eq!(
            all[0].latest_report.as_ref().unwrap().status,
            LaneStatus::Ready
        );
    }
}

#[test]
fn new_lane_input_after_a_close_lists_the_lane_again_and_keeps_the_close_history() {
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    let before = list_lane_1(&f, false)[0].request_revision;
    f.h().close_lane(close_now(&f)).unwrap();
    assert!(list_lane_1(&f, false).is_empty());

    f.h()
        .accept_lane_user_input("lane-1".into(), user_receipt())
        .unwrap();

    assert_eq!(f.h().current_lane_close("lane-1".into()).unwrap(), None);
    assert_eq!(f.count("lane_closes"), 1, "the history stays");
    let listed = list_lane_1(&f, false);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].lane_id, "lane-1");
    assert!(!listed[0].closed);
    assert!(listed[0].request_revision > before);
    assert_eq!(list_lane_1(&f, true).len(), 1);
}

#[test]
fn a_new_report_after_a_close_lists_the_lane_again_and_keeps_the_close_history() {
    let f = Fixture::new();
    started(&f);
    ready_without_artifact(&f);
    f.h().close_lane(close_now(&f)).unwrap();
    assert!(list_lane_1(&f, false).is_empty());

    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Working), 40)
        .unwrap();

    assert_eq!(f.h().current_lane_close("lane-1".into()).unwrap(), None);
    assert_eq!(f.count("lane_closes"), 1, "the history stays");
    let listed = list_lane_1(&f, false);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].lane_id, "lane-1");
    assert!(!listed[0].closed);
    let latest = listed[0].latest_report.as_ref().unwrap();
    assert_eq!((latest.status, latest.report_seq), (LaneStatus::Working, 2));
    assert_eq!(list_lane_1(&f, true).len(), 1);
}

mod reminders {
    use super::*;
    use storage::reminders::*;

    fn agent(run: &str) -> ReminderCreator {
        ReminderCreator::Agent {
            run_id: run.into(),
            role: "Orchestrator".into(),
        }
    }
    fn add(f: &Fixture, thread: &str, key: &str, creator: ReminderCreator) -> Reminder {
        add_due(f, thread, key, creator, REMINDER_MIN_DELAY_NS + 1)
    }
    fn add_due(
        f: &Fixture,
        thread: &str,
        key: &str,
        creator: ReminderCreator,
        due: i64,
    ) -> Reminder {
        let h = f.h();
        h.create_reminder(
            NewReminder {
                project_id: "project".into(),
                thread_id: thread.into(),
                creator,
                creation_key: key.into(),
                time: ReminderTime::Absolute(due),
                body: format!("note {key}"),
            },
            0,
            h.observe_reminder_archive().unwrap(),
        )
        .unwrap()
    }
    fn read(f: &Fixture, thread: &str, id: &str) -> Reminder {
        f.h().reminder(thread.into(), id.into()).unwrap().unwrap()
    }
    fn outbox(f: &Fixture, id: &str) -> Option<String> {
        f.sql()
            .query_row(
                "SELECT state FROM lane_notifications WHERE reminder_id=?1",
                [id],
                |r| r.get(0),
            )
            .ok()
    }

    #[test]
    fn closing_a_lane_cancels_only_its_threads_undelivered_agent_reminders_atomically() {
        let f = Fixture::new();
        started(&f);
        ready_without_artifact(&f);
        f.lane(2, LanePolicy::Attached);
        let scheduled = add_due(
            &f,
            "thread-1",
            "scheduled",
            agent("run-1"),
            2 * REMINDER_MIN_DELAY_NS,
        );
        let waiting = add(&f, "thread-1", "waiting", agent("run-1"));
        let received = add(&f, "thread-1", "received", agent("run-1"));
        let human = add(&f, "thread-1", "human", ReminderCreator::Human);
        let elsewhere = add(&f, "thread-2", "elsewhere", agent("run-2"));
        // Everything due by `promoted` is waiting to be delivered, with an outbox row.
        let promoted = REMINDER_MIN_DELAY_NS + 1;
        assert_eq!(
            f.h().promote_due_reminders_page(promoted, false).unwrap(),
            4
        );
        let waiting = read(&f, "thread-1", &waiting.id);
        assert_eq!(waiting.state, ReminderState::Pending);
        f.sql()
            .execute(
                "UPDATE reminders SET state='delivered',delivered_at_ns=?2,receiver_run_id='run-1',wake_kind='running' WHERE id=?1",
                rusqlite::params![&received.id, promoted],
            )
            .unwrap();

        let (closed, cancelled) = f.h().close_lane_with_reminders(close_now(&f)).unwrap();
        assert_eq!(closed.outcome, LaneCloseOutcome::Closed);

        let mut announced: Vec<_> = cancelled
            .iter()
            .map(|c| (c.thread_id.as_str(), c.id.as_str(), c.revision))
            .collect();
        announced.sort();
        let mut expected = vec![
            ("thread-1", scheduled.id.as_str(), scheduled.revision + 1),
            ("thread-1", waiting.id.as_str(), waiting.revision + 1),
        ];
        expected.sort();
        assert_eq!(announced, expected);
        // The record stays, as Cancelled, and an unread outbox row is obsolete with it.
        for id in [&scheduled.id, &waiting.id] {
            assert_eq!(read(&f, "thread-1", id).state, ReminderState::Cancelled);
        }
        assert_eq!(outbox(&f, &waiting.id).as_deref(), Some("obsolete"));
        // A receipt that committed first stands; a user's reminder and other threads stay.
        assert_eq!(
            read(&f, "thread-1", &received.id).state,
            ReminderState::Delivered
        );
        assert_eq!(
            read(&f, "thread-1", &human.id).state,
            ReminderState::Pending
        );
        assert_eq!(outbox(&f, &human.id).as_deref(), Some("pending"));
        assert_eq!(
            read(&f, "thread-2", &elsewhere.id).state,
            ReminderState::Pending
        );
        // Cancelling it again is the existing idempotent answer, not a second change.
        let again = f
            .h()
            .cancel_reminder(
                "project".into(),
                "thread-1".into(),
                waiting.id.clone(),
                false,
            )
            .unwrap();
        assert_eq!(again.revision, waiting.revision + 1);
        // A retried close that already stands announces nothing.
        let (retried, none) = f
            .h()
            .close_lane_with_reminders(close_now(&f))
            .unwrap_or_else(|_| panic!("a retry of the standing close is answered, not refused"));
        assert_eq!(retried.outcome, LaneCloseOutcome::AlreadyClosed);
        assert!(none.is_empty());
    }

    // Given: thread-1 holds an agent series (its second row open), a human series and a
    //        pending agent series, and thread-2 holds an agent series
    // When: the lane of thread-1 is closed explicitly
    // Then: each agent series loses its one open row (the delivered row stands), a human
    //       series and other threads are untouched, and nothing can be created afterwards
    #[test]
    fn closing_a_lane_ends_the_agent_series_of_its_thread_only() {
        let f = Fixture::new();
        started(&f);
        ready_without_artifact(&f);
        f.lane(2, LanePolicy::Attached);
        let hour = 3_600_000_000_000;
        let series = |thread: &str, key: &str, creator: ReminderCreator| {
            let h = f.h();
            h.create_reminder_series(
                NewReminderSeries {
                    project_id: "project".into(),
                    thread_id: thread.into(),
                    creator,
                    creation_key: key.into(),
                    body: format!("note {key}"),
                    pattern: ReminderPattern::parse("every 1h").unwrap(),
                    timezone: None,
                    host_zone: None,
                    end: ReminderEnd::Count(5),
                },
                0,
                h.observe_reminder_archive().unwrap(),
            )
            .unwrap()
        };
        let delivered_from = series("thread-1", "delivered", agent("run-1"));
        let pending = series("thread-1", "pending", agent("run-1"));
        let human = series("thread-1", "human", ReminderCreator::Human);
        let elsewhere = series("thread-2", "elsewhere", agent("run-2"));
        f.h().promote_due_reminders_page(hour, false).unwrap();
        // The first row of `delivered_from` was received before the close; its next row waits.
        f.sql()
            .execute_batch(&format!(
                "UPDATE reminders SET state='delivered',delivered_at_ns={hour},receiver_run_id='run-1',wake_kind='running',covered_end_index=1,covered_last_due_ns={hour} WHERE id='{id}';
                 INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creator_run_id,creator_role,creation_key,time_spec,series_id,series_index)
                  SELECT id||'-2',project_id,thread_id,created_at_ns,{next},body,creator_kind,creator_run_id,creator_role,id||'-2',time_spec,series_id,2 FROM reminders WHERE id='{id}';",
                id = delivered_from.id,
                next = 2 * hour,
            ))
            .unwrap();

        let (_, cancelled) = f.h().close_lane_with_reminders(close_now(&f)).unwrap();
        let mut announced: Vec<_> = cancelled.iter().map(|c| c.id.clone()).collect();
        announced.sort();
        let mut expected = vec![format!("{}-2", delivered_from.id), pending.id.clone()];
        expected.sort();
        assert_eq!(announced, expected);
        let state = |thread: &str, id: &str| read(&f, thread, id).state;
        assert_eq!(
            state("thread-1", &delivered_from.id),
            ReminderState::Delivered
        );
        assert_eq!(
            state("thread-1", &format!("{}-2", delivered_from.id)),
            ReminderState::Cancelled
        );
        assert_eq!(state("thread-1", &pending.id), ReminderState::Cancelled);
        assert_eq!(outbox(&f, &pending.id).as_deref(), Some("obsolete"));
        assert_eq!(state("thread-1", &human.id), ReminderState::Pending);
        assert_eq!(state("thread-2", &elsewhere.id), ReminderState::Pending);
        // The closed series cancel idempotently by their ids, and nothing is left to promote.
        let again = f
            .h()
            .cancel_reminder(
                "project".into(),
                "thread-1".into(),
                delivered_from.id.clone(),
                false,
            )
            .unwrap();
        assert_eq!(again.state, ReminderState::Cancelled);
        assert_eq!(
            f.sql()
                .query_row(
                    "SELECT COUNT(*) FROM reminders WHERE thread_id='thread-1' AND creator_kind='agent' AND state IN ('scheduled','pending')",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn a_close_that_commits_first_refuses_a_claimed_agent_reminder() {
        let f = Fixture::new();
        let owner = started(&f);
        ready_without_artifact(&f);
        let r = add(&f, "thread-1", "claimed", agent("run-1"));
        let now = REMINDER_MIN_DELAY_NS + 1;
        assert_eq!(f.h().promote_due_reminders_page(now, false).unwrap(), 1);
        let storage::lane_delivery::LaneClaimResult::Claimed(claim) = f
            .h()
            .claim_reminder(storage::lane_delivery::LaneClaimRequest {
                destination_thread_id: "thread-1".into(),
                owner,
                expected_destination_epoch: f
                    .h()
                    .lane_delivery_destination("thread-1".into())
                    .unwrap()
                    .unwrap()
                    .epoch,
                token: "claim".into(),
                now_ns: now,
                lease_until_ns: now + 1_000,
                allow_non_waking: false,
            })
            .unwrap()
        else {
            panic!("the pending reminder is claimable before the close")
        };
        f.h().validate_reminder_claim(claim.clone(), now).unwrap();

        let (_, cancelled) = f.h().close_lane_with_reminders(close_now(&f)).unwrap();

        assert_eq!(cancelled.len(), 1);
        assert_eq!(read(&f, "thread-1", &r.id).state, ReminderState::Cancelled);
        assert!(f.h().validate_reminder_claim(claim, now).is_err());
    }
}

// Given: a lane thread that links two pull requests, the newer one not fetched yet
// When: the lane is closed
// Then: the close records the context of the primary (newest) link, whatever the state of the
//       older one, and does not read the older link's facts
#[test]
fn a_close_records_the_pr_context_of_the_primary_link_only() {
    use storage::pull_requests::*;
    let f = Fixture::new();
    started(&f);
    let key = link_pr(&f);
    let seq = f.h().begin_pull_request_fetch(&key).unwrap();
    f.h()
        .commit_pull_request_fetch(&key, seq, facts(), 5)
        .unwrap();
    f.h()
        .link_pull_request(LinkPullRequest {
            thread_id: "thread-1".into(),
            key: PullRequestKey::github("owner/repo", 8).unwrap(),
            expected_revision: 1,
            at_ns: 6,
        })
        .unwrap();
    ready_without_artifact(&f);
    let context = f.h().close_lane(close_now(&f)).unwrap().pr_context.unwrap();
    assert_eq!(context.status, LanePrContextStatus::NoSnapshot);
    assert_eq!(context.evidence, None);
}

// Given: a Ready whose references are typed, and one an earlier build stored as strings
// When: each is closed, and the typed close is retried
// Then: the stored close carries the references as they were reported (objects, or the strings
//       byte for byte), a retry returns the same record, and a close an earlier build stored
//       still reads
#[test]
fn a_close_records_the_references_as_reported_and_an_earlier_close_still_reads() {
    let f = Fixture::new();
    started(&f);
    let mut ready = report(LaneStatus::Ready);
    ready.artifact_refs = vec![
        LaneArtifactRef::PullRequest {
            repo: "turtton/evorch".into(),
            number: 1930,
        },
        LaneArtifactRef::Path {
            path: "out/report.html".into(),
        },
    ];
    f.h().append_lane_report("lane-1", 1, ready, 3).unwrap();
    let request = close_now(&f);
    let closed = f.h().close_lane(request.clone()).unwrap();
    let raw = |f: &Fixture, close_id: &str| -> serde_json::Value {
        serde_json::from_str(
            &f.sql()
                .query_row(
                    "SELECT payload FROM lane_closes WHERE close_id=?1",
                    [close_id],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
        )
        .unwrap()
    };
    let expected = serde_json::json!([
        {"kind": "pull_request", "repo": "turtton/evorch", "number": 1930},
        {"kind": "path", "path": "out/report.html"}
    ]);
    assert_eq!(raw(&f, &closed.close_id)["artifact_refs"], expected);
    let again = f.h().close_lane(request).unwrap();
    assert_eq!(again.outcome, LaneCloseOutcome::AlreadyClosed);
    assert_eq!(again.artifact_refs, closed.artifact_refs);
    assert_eq!(
        serde_json::to_value(&again.artifact_refs).unwrap(),
        expected
    );

    // A close an earlier build stored: strings, which are read as text.
    let older = Fixture::new();
    started(&older);
    ready_without_artifact(&older);
    let closed = older.h().close_lane(close_now(&older)).unwrap();
    let mut stored = raw(&older, &closed.close_id);
    stored["artifact_refs"] = serde_json::json!(["artifact:one", "https://example.test/pull/1"]);
    let bytes = stored.to_string();
    // The immutability trigger is dropped and restored in one transaction, as another build's
    // row would have been written.
    let mut conn = older.sql();
    let tx = conn.transaction().unwrap();
    let trigger: String = tx
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='lane_close_immutable'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    tx.execute_batch("DROP TRIGGER lane_close_immutable")
        .unwrap();
    tx.execute(
        "UPDATE lane_closes SET payload=?2 WHERE close_id=?1",
        rusqlite::params![closed.close_id, bytes],
    )
    .unwrap();
    tx.execute_batch(&trigger).unwrap();
    tx.commit().unwrap();
    let read = payload(&older, &closed.close_id);
    assert_eq!(
        serde_json::to_string(&read.artifact_refs).unwrap(),
        r#"["artifact:one","https://example.test/pull/1"]"#
    );
}
