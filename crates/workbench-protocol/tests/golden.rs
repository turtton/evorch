//! JSON golden files for every wire variant.
//!
//! Each `golden/<group>.json` maps a sample name to its exact wire form. A
//! sample must serialize to that JSON and that JSON must deserialize back to
//! the sample, so a change to the wire format shows up as a diff in review.
//! Regenerate deliberately with `WORKBENCH_UPDATE_GOLDEN=1 cargo test -p workbench-protocol --test golden`.

mod common;

use common::*;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use std::fmt::Debug;
use std::path::PathBuf;
use workbench_protocol::envelope::*;
use workbench_protocol::errors::*;
use workbench_protocol::events::*;
use workbench_protocol::handshake::*;
use workbench_protocol::namespaces::{NAMESPACES, NamespaceInfo, ProjectionEvent};
use workbench_protocol::views::*;
use workbench_protocol::wire::*;

fn golden_path(group: &str) -> PathBuf {
    PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/golden")
        .join(format!("{group}.json"))
}

fn check<T>(group: &str, samples: Vec<(String, T)>)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let mut actual = Map::new();
    for (name, sample) in &samples {
        let wire = serde_json::to_value(sample).expect("serialize");
        let back: T = serde_json::from_value(wire.clone())
            .unwrap_or_else(|e| panic!("{group}/{name} does not parse back: {e}"));
        assert_eq!(&back, sample, "{group}/{name} round trip");
        assert!(
            actual.insert(name.clone(), wire).is_none(),
            "duplicate sample {name}"
        );
    }
    let actual = Value::Object(actual);
    let path = golden_path(group);
    if std::env::var_os("WORKBENCH_UPDATE_GOLDEN").is_some() {
        let mut text = serde_json::to_string_pretty(&actual).unwrap();
        text.push('\n');
        std::fs::write(&path, text).unwrap();
    }
    let expected: Value = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("missing golden {}: {e}", path.display())),
    )
    .unwrap();
    assert_eq!(actual, expected, "{group} differs from {}", path.display());
    // The golden JSON, not just our serializer's output, must be accepted.
    for (name, sample) in &samples {
        let from_file: T = serde_json::from_value(expected[name].clone()).unwrap();
        assert_eq!(&from_file, sample, "{group}/{name} from golden file");
    }
}

fn type_of<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value).unwrap()["type"]
        .as_str()
        .expect("adjacently tagged")
        .to_owned()
}

fn named<T: Serialize>(values: Vec<T>) -> Vec<(String, T)> {
    values.into_iter().map(|v| (type_of(&v), v)).collect()
}

/// `<namespace>/<operation>`, the two levels a namespaced value is tagged with.
fn qualified_type_of<T: Serialize>(value: &T) -> String {
    let wire = serde_json::to_value(value).unwrap();
    let level = |v: &Value| v["type"].as_str().expect("adjacently tagged").to_owned();
    format!("{}/{}", level(&wire), level(&wire["payload"]))
}

fn named_in_namespaces<T: Serialize>(values: Vec<T>) -> Vec<(String, T)> {
    values
        .into_iter()
        .map(|v| (qualified_type_of(&v), v))
        .collect()
}

/// Every `<namespace>/<operation>` the protocol declares, per request kind.
fn declared(operations: impl Fn(&NamespaceInfo) -> &'static [&'static str]) -> Vec<String> {
    NAMESPACES
        .iter()
        .flat_map(|n| {
            operations(n)
                .iter()
                .map(move |op| format!("{}/{op}", n.name))
        })
        .collect()
}

fn assert_covers(sample_types: &[String], declared: &[impl AsRef<str>]) {
    let mut sample: Vec<&str> = sample_types.iter().map(String::as_str).collect();
    let mut declared: Vec<&str> = declared.iter().map(AsRef::as_ref).collect();
    sample.sort_unstable();
    declared.sort_unstable();
    assert_eq!(
        sample, declared,
        "samples must cover exactly the declared variants"
    );
}

#[test]
fn commands_golden_covers_every_variant() {
    let samples = named_in_namespaces(commands());
    let mut types: Vec<String> = samples.iter().map(|(n, _)| n.clone()).collect();
    types.extend(
        named_in_namespaces(areas::commands())
            .into_iter()
            .map(|(n, _)| n),
    );
    assert_covers(&types, &declared(|n| n.commands));
    check("commands", samples);
}

#[test]
fn queries_golden_covers_every_variant() {
    let samples = named_in_namespaces(queries());
    let mut types: Vec<String> = samples.iter().map(|(n, _)| n.clone()).collect();
    types.extend(
        named_in_namespaces(areas::queries())
            .into_iter()
            .map(|(n, _)| n),
    );
    assert_covers(&types, &declared(|n| n.queries));
    check("queries", samples);
}

#[test]
fn controls_golden_covers_every_variant() {
    let samples = named(controls());
    let types: Vec<String> = samples.iter().map(|(n, _)| n.clone()).collect();
    assert_covers(&types, &Control::TYPES);
    check("controls", samples);
}

#[test]
fn ui_events_golden_covers_every_variant() {
    let samples = named_in_namespaces(ui_events());
    let mut types: Vec<String> = samples.iter().map(|(n, _)| n.clone()).collect();
    types.extend(
        named_in_namespaces(areas::ui_events())
            .into_iter()
            .map(|(n, _)| n),
    );
    assert_covers(&types, &declared(|n| n.events));
    check("ui_events", samples);
}

/// The operations each area added are pinned in `golden/areas/<area>.json`, so
/// an area's PR changes only its own golden file (the shared groups above hold
/// the operations that predate the areas). Names are `<kind>/<namespace>/<operation>`.
#[test]
fn area_samples_golden() {
    fn wires<T: Serialize + DeserializeOwned + PartialEq + Debug>(
        kind: &str,
        values: Vec<T>,
        out: &mut Map<String, Value>,
    ) {
        for value in values {
            let wire = serde_json::to_value(&value).unwrap();
            let back: T = serde_json::from_value(wire.clone())
                .unwrap_or_else(|e| panic!("{kind} sample does not parse back: {e}"));
            assert_eq!(back, value, "{kind} round trip");
            let name = format!("{kind}/{}", qualified_type_of(&value));
            assert!(out.insert(name.clone(), wire).is_none(), "duplicate {name}");
        }
    }
    for area in areas::all() {
        let mut actual = Map::new();
        wires("command", area.commands, &mut actual);
        wires("query", area.queries, &mut actual);
        wires("ui_event", area.ui_events, &mut actual);
        wires("query_reply", area.query_replies, &mut actual);
        if area.name == "lifecycle" {
            for (name, wire) in areas::lifecycle::extra_goldens() {
                assert!(actual.insert(name, wire).is_none());
            }
        }
        if area.name == "improvement" {
            actual.insert(
                "query_reply/improvement/submission_resolution".into(),
                areas::improvement::resolution_golden(),
            );
        }
        let actual = Value::Object(actual);
        let path = golden_path(&format!("areas/{}", area.name));
        if std::env::var_os("WORKBENCH_UPDATE_GOLDEN").is_some() {
            let mut text = serde_json::to_string_pretty(&actual).unwrap();
            text.push('\n');
            std::fs::write(&path, text).unwrap();
        }
        let expected: Value = serde_json::from_str(
            &std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("missing golden {}: {e}", path.display())),
        )
        .unwrap();
        assert_eq!(
            actual,
            expected,
            "{} differs from {}",
            area.name,
            path.display()
        );
    }
}

#[test]
fn query_replies_golden() {
    check("query_replies", named_in_namespaces(query_replies()));
}

#[test]
fn request_envelopes_golden() {
    use workbench_protocol::{namespaces::ProjectionQuery, queries::Query};
    check(
        "request_envelopes",
        vec![
            (
                "command".into(),
                envelope(1, RequestBody::Command(commands().remove(0))),
            ),
            (
                "query".into(),
                envelope(
                    2,
                    RequestBody::Query(
                        queries()
                            .into_iter()
                            .find(|q| matches!(q, Query::Projection(ProjectionQuery::ReadBody(_))))
                            .expect("ReadBody example"),
                    ),
                ),
            ),
            (
                "control".into(),
                envelope(3, RequestBody::Control(controls().remove(0))),
            ),
        ],
    );
}

#[test]
fn reply_envelopes_golden() {
    let mut samples: Vec<(String, ReplyEnvelope)> = reply_payloads()
        .into_iter()
        .map(|p| {
            (
                format!("success_{}", type_of(&p)),
                ReplyEnvelope {
                    request_id: request(1),
                    result: ReplyResult::Success(p),
                },
            )
        })
        .collect();
    samples.push((
        "error".into(),
        ReplyEnvelope {
            request_id: request(1),
            result: ReplyResult::Error(error()),
        },
    ));
    check("reply_envelopes", samples);
}

#[test]
fn server_frames_golden() {
    check(
        "server_frames",
        vec![
            (
                "reply".into(),
                ServerFrame::Reply(ReplyEnvelope {
                    request_id: request(1),
                    result: ReplyResult::Success(ReplyPayload::Ack),
                }),
            ),
            (
                "event".into(),
                ServerFrame::Event(Box::new(event_envelope(UiEvent::Projection(
                    ProjectionEvent::ResyncRequired {
                        reason: ResyncReason::CursorTooOld,
                    },
                )))),
            ),
        ],
    );
}

#[test]
fn handshake_golden() {
    check(
        "handshake",
        vec![
            ("accepted".into(), HandshakeReply::Accepted(server_hello())),
            ("rejected".into(), HandshakeReply::Rejected(rejected())),
            (
                "starting_preparing_recovery".into(),
                HandshakeReply::Starting(StartupStep::PreparingRecovery),
            ),
            (
                "starting_restoring_work".into(),
                HandshakeReply::Starting(StartupStep::RestoringWork {
                    current: 3,
                    total: 12,
                }),
            ),
            (
                "starting_services".into(),
                HandshakeReply::Starting(StartupStep::StartingServices),
            ),
        ],
    );
    check("client_hello", vec![("full".into(), client_hello())]);
}

#[test]
fn core_states_and_capabilities_golden() {
    check(
        "core_states",
        [
            CoreState::Starting,
            CoreState::Ready,
            CoreState::Quiescing,
            CoreState::Draining,
            CoreState::Restarting,
            CoreState::Failed,
        ]
        .into_iter()
        .map(|s| {
            (
                serde_json::to_value(s)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned(),
                s,
            )
        })
        .collect(),
    );
    check(
        "capabilities",
        Capability::ALL
            .into_iter()
            .map(|c| (c.name().to_owned(), c))
            .collect(),
    );
}

#[test]
fn errors_golden_covers_every_code_and_retry() {
    let codes = [
        ErrorCode::InvalidRequest,
        ErrorCode::NotFound,
        ErrorCode::Conflict,
        ErrorCode::AlreadyResolved,
        ErrorCode::UnsupportedVersion,
        ErrorCode::UnsupportedCapability,
        ErrorCode::PermissionDenied,
        ErrorCode::StaleRevision,
        ErrorCode::StaleEpoch,
        ErrorCode::ResyncRequired,
        ErrorCode::Busy,
        ErrorCode::Draining,
        ErrorCode::LimitExceeded,
        ErrorCode::StorageUnavailable,
        ErrorCode::RestoreBlocked,
        ErrorCode::Internal,
    ];
    let retries = [
        RetryAdvice::Never,
        RetryAdvice::SameRequest,
        RetryAdvice::AfterResync,
        RetryAdvice::AfterReconnect,
        RetryAdvice::UserActionRequired,
    ];
    let mut samples: Vec<(String, WorkbenchError)> = codes
        .into_iter()
        .zip(retries.into_iter().cycle())
        .map(|(code, retry)| {
            let name = serde_json::to_value(code)
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned();
            (name, WorkbenchError::new(code, "message", retry))
        })
        .collect();
    samples.push(("with_details".into(), error()));
    samples.push((
        "epoch".into(),
        WorkbenchError::stale_epoch(InstanceEpoch(1), InstanceEpoch(2)),
    ));
    samples.push((
        "capability".into(),
        WorkbenchError::unsupported_capability(Capability::Approvals),
    ));
    samples.push((
        "new_thread_review_default_changed".into(),
        WorkbenchError::new_thread_review_default_changed(),
    ));
    samples.push((
        "stop_target_changed".into(),
        WorkbenchError::stop_target_changed(),
    ));
    check("errors", samples);
}

#[test]
fn views_golden() {
    check(
        "views",
        vec![
            ("thread_summary".into(), thread_summary()),
            ("branched_thread".into(), branched_thread()),
            ("lane_thread".into(), lane_thread()),
            ("planned_thread".into(), planned_thread()),
            ("thread_reminders".into(), {
                use workbench_protocol::conversation::*;
                let mut view = thread_summary();
                view.reminders = Some(Box::new(ThreadReminderSummary {
                    active_count: 2,
                    next_due_at: Some(UnixMillis(1_793_799_134_000)),
                    held_count: 2,
                    held: Some(ReminderHold::Archived),
                    failed_count: 1,
                    has_history: true,
                    can_schedule: false,
                }));
                view
            }),
            ("stalled_thread".into(), stalled_thread()),
        ],
    );
    check(
        "reminder_history",
        vec![("delivery".into(), {
            use workbench_protocol::conversation::*;
            let mut row = message(MessageContent::Inline {
                text: "Review the results".into(),
            });
            row.role = MessageRole::Reminder;
            row.reminder = Some(Box::new(ReminderDeliveryView {
                id: workbench_protocol::ids::ReminderId::new("reminder-1-3").unwrap(),
                management_id: workbench_protocol::ids::ReminderId::new("reminder-1").unwrap(),
                creator: ReminderCreator::Human,
                due_at: UnixMillis(1_793_799_134_000),
                delivered_at: UnixMillis(1_793_799_135_200),
                late_ms: 1_200,
                delay_reason: Some(ReminderDelayReason::TurnBoundary),
                receiver_run: row.run.clone(),
                wake: ReminderWake::Running,
                occurrences: Some(ReminderOccurrences {
                    first_index: 3,
                    last_index: 4,
                    covered_count: 2,
                    last_due_at: UnixMillis(1_793_799_194_000),
                }),
            }));
            row.validate().unwrap();
            workbench_protocol::queries::QueryReply::Conversation(
                ConversationReply::CommittedHistory(Page {
                    items: vec![row],
                    next_cursor: None,
                    snapshot_revision: Revision(1),
                }),
            )
        })],
    );
    check("reminder_recurrence", reminder_recurrence_samples());
    check(
        "branch_events",
        vec![
            (
                "turn_boundary".into(),
                UiEvent::Conversation(
                    workbench_protocol::namespaces::ConversationEvent::MessageCommitted {
                        message: boundary_message(),
                    },
                ),
            ),
            (
                "branch_summary".into(),
                UiEvent::Workspace(
                    workbench_protocol::namespaces::WorkspaceEvent::ThreadChanged {
                        thread: branched_thread(),
                    },
                ),
            ),
        ],
    );
    check(
        "provenance",
        vec![("human".into(), human()), ("agent".into(), agent())],
    );
    check(
        "question_targets",
        vec![
            ("answered_source_unknown".into(), {
                let mut q = question(QuestionTarget::User);
                q.answer.as_mut().unwrap().answered_by = None;
                q
            }),
            ("user".into(), question(QuestionTarget::User)),
            (
                "lead".into(),
                question(QuestionTarget::Lead {
                    lead_thread: thread(),
                    lead_run: run(),
                }),
            ),
        ],
    );
    check(
        "messages",
        vec![
            (
                "inline".into(),
                message(MessageContent::Inline { text: "hi".into() }),
            ),
            ("body".into(), message(MessageContent::Body(body_ref()))),
            ("tool".into(), tool_message()),
            ("artifacts".into(), artifacts_message()),
            ("turn_boundary".into(), boundary_message()),
            ("agent_input".into(), agent_input_message()),
            (
                "compaction_manual".into(),
                compaction_message(CompactionOrigin::Manual),
            ),
            (
                "compaction_idle".into(),
                compaction_message(CompactionOrigin::Idle { delay_minutes: 55 }),
            ),
            (
                "compaction_automatic".into(),
                compaction_message(CompactionOrigin::Automatic),
            ),
            (
                "reasoning".into(),
                CommittedMessage {
                    role: MessageRole::Reasoning,
                    ..message(MessageContent::Inline {
                        text: "think".into(),
                    })
                },
            ),
        ],
    );
}

#[test]
fn u64_values_are_decimal_strings_beyond_2_pow_53() {
    let wire = serde_json::to_value(Revision(u64::MAX)).unwrap();
    assert_eq!(wire, Value::String("18446744073709551615".into()));
    for bad in [
        "01",
        "+1",
        "-1",
        " 1",
        "1 ",
        "",
        "1e3",
        "18446744073709551616",
        "0x10",
    ] {
        assert!(
            serde_json::from_value::<Revision>(Value::String(bad.into())).is_err(),
            "{bad:?} must be rejected"
        );
    }
    assert!(serde_json::from_value::<Revision>(serde_json::json!(5)).is_err());
    assert_eq!(
        serde_json::from_value::<Revision>(Value::String("0".into())).unwrap(),
        Revision(0)
    );
}

/// The two timings and the recurrence a listed row can carry: each kind of end, a zone
/// that came from the host or from the UTC fallback, and a row whose data does not read.
fn reminder_recurrence_samples() -> Vec<(String, Value)> {
    use workbench_protocol::{conversation::*, ids::ReminderId};
    let view = |repeat| ReminderView {
        id: ReminderId::new("reminder-1-2").unwrap(),
        management_id: ReminderId::new("reminder-1").unwrap(),
        body: "Review the results".into(),
        creator: ReminderCreator::Human,
        due_at: UnixMillis(1_793_799_134_000),
        state: ReminderState::Scheduled,
        revision: Revision(3),
        held: None,
        failure: None,
        delivery: None,
        repeat: Some(repeat),
    };
    let until = ReminderEnd::Until {
        until: UnixMillis(1_794_000_000_000),
    };
    fn to(value: &impl Serialize) -> Value {
        serde_json::to_value(value).unwrap()
    }
    vec![
        (
            "timing_once".into(),
            to(&ReminderTiming::Once {
                due_at: UnixMillis(1_793_799_134_000),
            }),
        ),
        (
            "timing_repeat_count_default_zone".into(),
            to(&ReminderTiming::Repeat {
                rule: "0 9 * * 1-5".into(),
                timezone: None,
                end: ReminderEnd::Count { count: 10 },
            }),
        ),
        (
            "timing_repeat_until_zone".into(),
            to(&ReminderTiming::Repeat {
                rule: "every 3h".into(),
                timezone: Some("Asia/Tokyo".into()),
                end: until,
            }),
        ),
        (
            "view_interval".into(),
            to(&view(ReminderRepeatView::Valid {
                rule: "every 3h".into(),
                timezone: None,
                zone_origin: None,
                end: ReminderEnd::Count { count: 6 },
                occurrence: 2,
            })),
        ),
        (
            "view_weekday_utc_fallback".into(),
            to(&view(ReminderRepeatView::Valid {
                rule: "Mon-Fri 09:00".into(),
                timezone: Some("UTC".into()),
                zone_origin: Some(ReminderZoneOrigin::UtcFallback),
                end: until,
                occurrence: 2,
            })),
        ),
        (
            "view_invalid_recurrence".into(),
            to(&view(ReminderRepeatView::Invalid)),
        ),
        (
            "preview_valid".into(),
            to(&ReminderSchedulePreview::Valid {
                rule: "Mon-Fri 09:00".into(),
                timezone: Some("Asia/Tokyo".into()),
                zone_origin: Some(ReminderZoneOrigin::Host),
                occurrences: 10,
                upcoming: vec![UnixMillis(1_793_799_134_000), UnixMillis(1_793_885_534_000)],
                last: UnixMillis(1_794_000_000_000),
                now: UnixMillis(1_793_700_000_000),
            }),
        ),
        (
            "preview_invalid".into(),
            to(&ReminderSchedulePreview::Invalid {
                code: "invalid_rule".into(),
                message: "the shortest interval is 60 minutes (`every 1h`)".into(),
            }),
        ),
    ]
}
