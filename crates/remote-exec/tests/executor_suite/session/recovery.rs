//! Asking a real ledger about interrupted calls. The records are written by the tests.

use std::path::PathBuf;

use remote_exec::protocol::{MAX_ID_TEXT, MAX_LIST_ENTRIES, StateSummary};
use remote_exec::session::ControlError;
use remote_exec::session::recovery::{
    Damage, EnvState, GateReading, InterruptionId, JournalView, ListAttempt, ListFailure,
    ObservedKind, RecoveryInput, RecoveryItem, RecoveryReport, RouteHint, ThreadEnvironment,
    interpret, list_calls, notices, plan, read_gate,
};

use super::*;

/// A ledger that an executor will find, with records written by hand.
struct Records {
    dir: PathBuf,
}

impl Records {
    fn new(env: &Env) -> Self {
        env.ledger().open("instance").unwrap();
        Self {
            dir: env.ledger_dir(),
        }
    }

    fn write(&self, name: &str, record: &str) {
        fs::write(self.dir.join(name), record).unwrap();
    }

    fn start(&self, tool: &str, call_id: &str, parent: Option<&str>) -> String {
        let record = id();
        let start = json!({
            "v": 1, "id": record, "tool": tool, "run_id": RUN, "call_id": call_id,
            "parent_call_id": parent, "instance": "other", "started_at": 0
        });
        self.write(&format!("{record}.start"), &start.to_string());
        record
    }

    fn result(&self, record: &str) {
        let result = json!({
            "v": 1, "id": record, "at": 0, "result": {"content": "out", "is_error": false}
        });
        self.write(&format!("{record}.result"), &result.to_string());
    }

    fn stop(&self, record: &str, outcome: &str) {
        let stop = json!({"v": 1, "id": record, "at": 0, "outcome": outcome});
        self.write(&format!("{record}.stop"), &stop.to_string());
    }

    /// As the executor that runs the call holds it.
    fn hold(&self, record: &str) -> fs::File {
        let file = fs::File::open(self.dir.join(format!("{record}.start"))).unwrap();
        file.lock().unwrap();
        file
    }
}

fn item(call_id: &str, tool: &str, hint: RouteHint) -> RecoveryItem {
    RecoveryItem {
        interruption: InterruptionId::new(format!("interrupted-{call_id}")).unwrap(),
        call_id: call_id.to_owned(),
        tool: tool.to_owned(),
        hint,
    }
}

impl Rig {
    /// What a restarted core knows: one live environment and an empty journal.
    fn restarted(&self, items: Vec<RecoveryItem>) -> RecoveryInput {
        RecoveryInput {
            run_id: RUN.to_owned(),
            items,
            journal: JournalView {
                available: true,
                ..JournalView::default()
            },
            environments: vec![ThreadEnvironment {
                key: SessionKey {
                    env: self.env.id.clone(),
                    incarnation: Incarnation(1),
                },
                state: EnvState::Live,
            }],
            attempts: Vec::new(),
        }
    }

    /// Asks what the plan says.
    async fn observe(&self, pool: &Arc<SessionPool>, mut input: RecoveryInput) -> RecoveryInput {
        for wanted in plan(&input) {
            assert_eq!(wanted.key, input.environments[0].key);
            let control = pool.control(&self.target(1)).await.unwrap();
            input
                .attempts
                .extend(list_calls(&control, RUN, &wanted.call_ids).await);
        }
        input
    }
}

fn failures(attempts: &[ListAttempt]) -> Vec<(usize, ListFailure)> {
    attempts
        .iter()
        .map(|attempt| {
            let failure = attempt.answer.clone().expect_err("a failure");
            (attempt.call_ids.len(), failure)
        })
        .collect()
}

fn kinds(report: &RecoveryReport, index: usize) -> Vec<(ObservedKind, u32)> {
    report.items[index]
        .direct
        .kinds
        .clone()
        .into_iter()
        .collect()
}

#[tokio::test]
async fn ri1_the_states_of_a_real_ledger_are_observed() {
    let rig = Rig::new().await;
    let records = Records::new(&rig.env);
    let start = |call_id| records.start("shell", call_id, None);
    let finished = start("finished");
    records.result(&finished);
    records.stop(&finished, "completed");
    let unreadable = start("finished_unreadable");
    records.stop(&unreadable, "completed");
    records.stop(&start("interrupted"), "cancelled");
    records.stop(&start("not_executed"), "not_executed");
    let _running = records.hold(&start("running"));
    let stopping = start("stopping");
    records.result(&stopping);
    let _stopping = records.hold(&stopping);
    records.result(&start("result_unsettled"));
    start("stop_unconfirmed");
    let broken = start("unknown");
    records.write(&format!("{broken}.stop"), "{");
    let inner = records.start("shell", "inner-1", Some("parent"));
    records.stop(&inner, "cancelled");
    records.start("read", "inner-2", Some("parent"));

    let expected = [
        ("finished", ObservedKind::FinishedOk),
        ("finished_unreadable", ObservedKind::FinishedUnreadable),
        ("interrupted", ObservedKind::Interrupted),
        ("not_executed", ObservedKind::NotExecuted),
        ("running", ObservedKind::Running),
        ("stopping", ObservedKind::Stopping),
        ("result_unsettled", ObservedKind::ResultUnsettled),
        ("stop_unconfirmed", ObservedKind::StopUnconfirmed),
        ("unknown", ObservedKind::Unknown),
    ];
    let mut items: Vec<RecoveryItem> = expected
        .iter()
        .map(|(call_id, _)| item(call_id, "shell", RouteHint::Remote))
        .collect();
    items.push(item("parent", "run_js", RouteHint::Parent));
    items.push(item("never", "shell", RouteHint::Remote));

    let input = rig.observe(&rig.pool, rig.restarted(items)).await;
    let report = interpret(&input);
    for (index, (call_id, kind)) in expected.into_iter().enumerate() {
        assert_eq!(kinds(&report, index), [(kind, 1)], "{call_id}");
        assert_eq!(report.items[index].direct.identity_mismatch, 0, "{call_id}");
    }
    let parent = &report.items[expected.len()];
    assert_eq!(parent.direct.records, 0);
    assert_eq!(
        parent
            .children
            .kinds
            .clone()
            .into_iter()
            .collect::<Vec<_>>(),
        [
            (ObservedKind::Interrupted, 1),
            (ObservedKind::StopUnconfirmed, 1)
        ]
    );
    assert!(!report.needs_attention(), "{report:?}");
    let never = &notices(&report)[expected.len() + 1].text;
    assert!(never.contains("Records with this call id: 0."), "{never}");
    assert!(never.contains("may have executed"), "{never}");
}

#[tokio::test]
async fn ri2_damage_in_a_real_ledger_is_counted_as_the_ledger_counts_it() {
    let rig = Rig::new().await;
    let records = Records::new(&rig.env);
    records.result(&id());
    records.write(&format!("{}.start", id()), "{");
    for child in 0..=MAX_LIST_ENTRIES {
        records.start("shell", &format!("inner-{child}"), Some("parent"));
    }
    let listed = rig.env.ledger().list(1, RUN, &["parent".to_owned()]);
    assert!(listed.truncated && !listed.complete);

    let items = vec![item("parent", "run_js", RouteHint::Parent)];
    let input = rig.observe(&rig.pool, rig.restarted(items)).await;
    let report = interpret(&input);
    assert_eq!(
        report.environments[0].damage,
        Damage {
            unreadable: listed.unreadable,
            orphans: listed.orphans,
            truncated: true,
            ..Damage::default()
        }
    );
    assert_eq!((listed.unreadable, listed.orphans), (1, 1));
    assert_eq!(report.items[0].children.records, 256);
    assert!(report.needs_attention());
    let text = &notices(&report)[0].text;
    assert!(
        text.contains("Gaps: unreadable records, orphaned records, truncated answer."),
        "{text}"
    );
}

#[tokio::test]
async fn ri3_lists_go_out_in_chunks_and_nothing_follows_a_lost_control() {
    let rig = Rig::new().await;
    let control = rig.pool.control(&rig.target(1)).await.unwrap();
    let link = rig.switch.link(0).await;
    let mut ids: Vec<String> = (0..65).map(|call| format!("call-{call:02}")).collect();
    let long = "x".repeat(MAX_ID_TEXT + 1);
    // Given twice, asked once.
    ids.extend([long.clone(), ids[0].clone()]);

    let attempts = list_calls(&control, RUN, &ids).await;
    assert_eq!(attempts[0].call_ids, [long]);
    assert_eq!(attempts[0].answer, Err(ListFailure::InvalidId));
    let asked: Vec<usize> = attempts[1..]
        .iter()
        .map(|attempt| {
            assert!(attempt.answer.as_ref().unwrap().complete(), "{attempt:?}");
            assert_eq!(attempt.key, *control.key());
            attempt.call_ids.len()
        })
        .collect();
    assert_eq!(asked, [64, 1]);
    let sent = |input: &[CoreFrame]| {
        assert!(matches!(input[0], CoreFrame::Hello { .. }), "{input:?}");
        let lists: Vec<usize> = input[1..]
            .iter()
            .map(|frame| match frame {
                CoreFrame::List { call_ids, .. } => call_ids.len(),
                other => panic!("{other:?}"),
            })
            .collect();
        lists
    };
    assert_eq!(sent(&link.input()), [64, 1]);

    let invalid = ListFailure::Control(ControlError::InvalidRequest);
    let long_run = list_calls(&control, &"r".repeat(MAX_ID_TEXT + 1), &ids[..65]).await;
    assert_eq!(failures(&long_run), [(64, invalid.clone()), (1, invalid)]);

    rig.close(1);
    let retired = ListFailure::Control(ControlError::Retired);
    let closed = list_calls(&control, RUN, &ids[..65]).await;
    assert_eq!(
        failures(&closed),
        [(64, retired.clone()), (1, retired.clone())]
    );
    assert_eq!(read_gate(&control).await, Err(retired));
    assert_eq!(sent(&link.input()), [64, 1]);
}

#[tokio::test]
async fn ri4_the_gate_is_read_as_it_is_now() {
    let rig = Rig::new().await;
    let records = Records::new(&rig.env);
    let control = rig.pool.control(&rig.target(1)).await.unwrap();
    let link = rig.switch.link(0).await;
    assert_eq!(read_gate(&control).await, Ok(GateReading::Free));

    let holder = records.start("shell", "call", None);
    let _running = records.hold(&holder);
    let gate = json!({"v": 1, "instance": "other", "holder": holder, "at": 0});
    records.write("gate", &gate.to_string());
    let held = read_gate(&control).await.unwrap();
    assert_eq!(
        held,
        GateReading::Held {
            holder,
            state: Some(StateSummary {
                state: StateKind::Running,
                is_error: None
            }),
        }
    );
    assert!(held.blocks_new_calls());

    records.write("gate", "{");
    let unreadable = read_gate(&control).await.unwrap();
    assert_eq!(unreadable, GateReading::Unreadable);
    assert!(unreadable.blocks_new_calls());
    assert!(
        link.input()[1..]
            .iter()
            .all(|frame| matches!(frame, CoreFrame::List { call_ids, .. } if call_ids.is_empty()))
    );
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn ri5_a_restarted_core_only_asks_about_the_running_call() {
    let mut rig = Rig::new().await;
    let (mut call, release) = rig.waiting().await;
    rig.switch.link(0).await.cut();
    // The old pool's own question is answered before the new one connects.
    call.outcome().await;

    let (handoffs, _handoffs) = mpsc::unbounded_channel();
    let (blocked, _blocked) = mpsc::unbounded_channel();
    let restarted = pool_over(handoffs, blocked);
    let items = vec![item("call-0", "test_wait", RouteHint::Remote)];
    let input = rig.observe(&restarted, rig.restarted(items)).await;
    let report = interpret(&input);
    assert_eq!(kinds(&report, 0), [(ObservedKind::Running, 1)]);

    let asked = rig.switch.link(2).await.input();
    assert!(matches!(asked[0], CoreFrame::Hello { .. }), "{asked:?}");
    assert!(matches!(asked[1..], [CoreFrame::List { .. }]), "{asked:?}");
    assert_eq!(starts(&rig.env), 1);
    release.release();
    rig.drops.wait(1).await;
}
