use super::*;
use event_bus::{LaneBrief, LanePolicy, LaneReportInput, LaneReportProducer, LaneStatus};
use storage::lane_management::*;

#[test]
fn uncollected_presentation_requires_current_full_terminal_report_not_a_reference() {
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("presentation.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config).unwrap();
    let handle = storage.handle();
    let brief = LaneBrief {
        objective: "artifact".into(),
        inputs: vec![],
        deliverables: vec!["artifact".into()],
        acceptance_criteria: vec!["review".into()],
        constraints: vec![],
        workspace: Default::default(),
        report_policy: LanePolicy::Attached,
        verification_requirements: Default::default(),
    };
    handle
        .create_lane(storage::lanes::NewLane {
            lane_id: "lane".into(),
            thread_id: "thread-lane".into(),
            origin_thread_id: "lead".into(),
            origin_run_id: "root".into(),
            creation_key: "key".into(),
            brief,
            start_seed: "seed".into(),
            project_id: None,
            project_root: None,
            title: None,
            at_ns: 1,
        })
        .unwrap();
    let report = |status| LaneReportInput {
        status,
        summary: "artifact".into(),
        artifact_revision: None,
        failure_episode: None,
        artifact_refs: vec![event_bus::LaneArtifactRef::Path {
            path: "artifact:one".into(),
        }],
        needs_human: false,
        question_refs: vec![],
        reason_code: None,
        producer: LaneReportProducer::LaneAgent,
    };
    let ready = handle
        .append_lane_report("lane", 1, report(LaneStatus::Ready), 2)
        .unwrap()
        .report;
    let page = serde_json::json!({"items":[{"latest_report":ready}]}).to_string();
    let delivery = format!(
        "[Agent-authored notifications]\n{}\n",
        serde_json::json!({"report":ready})
    );
    assert!(presentation_is_current(&handle, "lead", "lane", &page).unwrap());
    assert!(presentation_is_current(&handle, "lead", "lane", &delivery).unwrap());
    assert!(!presentation_is_current(&handle, "other", "lane", &page).unwrap());
    assert!(
        !presentation_is_current(
            &handle,
            "lead",
            "lane",
            r#"{"notification":{"lane_id":"lane","report_seq":1}}"#
        )
        .unwrap()
    );
    handle
        .append_lane_report("lane", 1, report(LaneStatus::Working), 3)
        .unwrap();
    assert!(!presentation_is_current(&handle, "lead", "lane", &page).unwrap());
    handle
        .append_lane_report("lane", 1, report(LaneStatus::Ready), 4)
        .unwrap();
    handle
        .apply_lane_management_transition(
            LaneManagementRequest {
                operation_id: "policy".into(),
                lane_id: "lane".into(),
                expected_management_revision: 1,
                action: LaneManagementAction::SetPolicy {
                    policy: ManagedLanePolicy::Summary,
                },
            },
            LaneManagementActor::User,
            None,
            5,
        )
        .unwrap();
    // Restored pending input from an older management revision earns no credit.
    assert!(!presentation_is_current(&handle, "lead", "lane", &page).unwrap());
    let current = handle
        .append_lane_report("lane", 2, report(LaneStatus::Ready), 6)
        .unwrap()
        .report;
    let current = serde_json::json!({"items":[{"latest_report":current}]}).to_string();
    assert!(presentation_is_current(&handle, "lead", "lane", &current).unwrap());
    handle
        .apply_lane_management_transition(
            LaneManagementRequest {
                operation_id: "detach".into(),
                lane_id: "lane".into(),
                expected_management_revision: 2,
                action: LaneManagementAction::Detach,
            },
            LaneManagementActor::User,
            None,
            7,
        )
        .unwrap();
    assert!(!presentation_is_current(&handle, "lead", "lane", &current).unwrap());
}

/// A refusal's notice is a terminal Failed report the lead presented; once a human's chat
/// continuation used it up it is no longer a current report to present, and presenting it
/// earns no credit toward a later terminal report either.
#[test]
fn a_used_up_resume_notice_earns_no_presentation_credit() {
    use storage::lane_delivery::{
        LaneDeliveryOwner, LaneDestinationAction, LaneRecoveryFailureKind, LaneRecoveryReportTarget,
    };
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("notice.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config).unwrap();
    let handle = storage.handle();
    handle
        .create_lane(storage::lanes::NewLane {
            lane_id: "lane".into(),
            thread_id: "thread-lane".into(),
            origin_thread_id: "lead".into(),
            origin_run_id: "root".into(),
            creation_key: "key".into(),
            brief: LaneBrief {
                objective: "artifact".into(),
                inputs: vec![],
                deliverables: vec!["artifact".into()],
                acceptance_criteria: vec!["review".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: LanePolicy::Attached,
                verification_requirements: Default::default(),
            },
            start_seed: "seed".into(),
            project_id: None,
            project_root: None,
            title: None,
            at_ns: 1,
        })
        .unwrap();
    handle.start_lane_run("lane", 0, "run-1", 2).unwrap();
    handle
        .upsert_run_context(&storage::RunContextRecord {
            run_id: "run-1".into(),
            role: "Orchestrator".into(),
            name: "chat:Orchestrator:thread-lane".into(),
            parent_run_id: None,
            config_json: "{}".into(),
            messages_json: "[]".into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Checkpoint".into(),
            restorable: true,
            updated_at_ns: 3,
            host_inputs_json: "[]".into(),
        })
        .unwrap();
    let owner = LaneDeliveryOwner {
        root_run_id: "run-1".into(),
        generation: 1,
    };
    let epoch = handle
        .bind_lane_delivery_destination(
            "thread-lane".into(),
            0,
            owner.clone(),
            LaneDestinationAction::Bind,
        )
        .unwrap();
    let mut attempt = handle
        .prepare_lane_destination_recovery(
            "thread-lane".into(),
            epoch,
            owner.clone(),
            "notice".into(),
        )
        .unwrap();
    let lane = handle.lane("lane").unwrap().unwrap();
    attempt.report_target = Some(LaneRecoveryReportTarget {
        lane_id: lane.lane_id,
        management_revision: lane.management_revision,
        generation: lane.generation,
        report_seq: lane.latest_report_seq,
    });
    let notice = handle
        .record_lane_destination_recovery_failure_of(
            attempt,
            4,
            LaneRecoveryFailureKind::ActivatedClaimRequiresChatResume,
        )
        .unwrap()
        .report
        .unwrap()
        .report;
    let presented = serde_json::json!({"report": notice}).to_string();
    assert!(presentation_is_current(&handle, "lead", "lane", &presented).unwrap());
    let epoch = handle
        .lane_delivery_destination("thread-lane".into())
        .unwrap()
        .unwrap()
        .epoch;
    handle
        .bind_lane_delivery_destination(
            "thread-lane".into(),
            epoch,
            owner,
            LaneDestinationAction::ExplicitChatContinuation,
        )
        .unwrap();
    assert!(!presentation_is_current(&handle, "lead", "lane", &presented).unwrap());
    let later = handle
        .append_lane_report(
            "lane",
            1,
            LaneReportInput {
                status: LaneStatus::Failed,
                summary: "later".into(),
                artifact_revision: None,
                failure_episode: Some("episode-later".into()),
                artifact_refs: vec![],
                needs_human: false,
                question_refs: vec![],
                reason_code: None,
                producer: LaneReportProducer::LaneAgent,
            },
            5,
        )
        .unwrap()
        .report;
    assert!(
        !presentation_is_current(&handle, "lead", "lane", &presented).unwrap(),
        "the used-up notice is not a presentation of the report that follows it"
    );
    let later = serde_json::json!({"report": later}).to_string();
    assert!(presentation_is_current(&handle, "lead", "lane", &later).unwrap());
}

/// A Ready earns its collection credit from the report in the batch, whatever form the report's
/// references are in: typed ones, and the plain strings an earlier build stored.
#[test]
fn a_ready_earns_its_presentation_credit_with_typed_or_earlier_references() {
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("refs.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config).unwrap();
    let handle = storage.handle();
    handle
        .create_lane(storage::lanes::NewLane {
            lane_id: "lane".into(),
            thread_id: "thread-lane".into(),
            origin_thread_id: "lead".into(),
            origin_run_id: "root".into(),
            creation_key: "key".into(),
            brief: LaneBrief {
                objective: "artifact".into(),
                inputs: vec![],
                deliverables: vec!["artifact".into()],
                acceptance_criteria: vec!["review".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: LanePolicy::Attached,
                verification_requirements: Default::default(),
            },
            start_seed: "seed".into(),
            project_id: None,
            project_root: None,
            title: None,
            at_ns: 1,
        })
        .unwrap();
    let ready = handle
        .append_lane_report(
            "lane",
            1,
            LaneReportInput {
                status: LaneStatus::Ready,
                summary: "artifact".into(),
                artifact_revision: None,
                failure_episode: None,
                artifact_refs: vec![
                    event_bus::LaneArtifactRef::PullRequest {
                        repo: "turtton/evorch".into(),
                        number: 1930,
                    },
                    event_bus::LaneArtifactRef::Path {
                        path: "out/report.html".into(),
                    },
                ],
                needs_human: false,
                question_refs: vec![],
                reason_code: None,
                producer: LaneReportProducer::LaneAgent,
            },
            2,
        )
        .unwrap()
        .report;
    let mut earlier = ready.clone();
    earlier.artifact_refs = vec![
        event_bus::LaneReportArtifactRef::Text("artifact:one".into()),
        event_bus::LaneReportArtifactRef::Text("https://example.test/pull/1".into()),
    ];
    for report in [ready, earlier] {
        let delivery = format!(
            "[Agent-authored notifications]\n{}\n",
            serde_json::json!({"report": report})
        );
        assert!(presentation_is_current(&handle, "lead", "lane", &delivery).unwrap());
    }
}
