//! The recovery notices of interrupted cloud tool calls across real restarts (ADR 0056 §10):
//! adopted once, after what was sent, with their receipts in the same write.

use event_bus::{DiagnosticEvent, event::diagnostic_codes::CLOUD_RECOVERY_ATTENTION};
use remote_exec::session::recovery::NOTICE_HEADER;
use storage::RunContextRecord;

use super::*;
use crate::RuntimeError;
use crate::cloud_exec::recovery::test_hooks::{AFTER_RESTORE_COMMIT, RECEIPT_READ_FAULT};
use crate::cloud_exec::recovery::{Assessment, assess};

/// The texts of `messages` that are recovery notices.
pub(super) fn notices_in(messages: &[Message]) -> Vec<&str> {
    texts(messages)
        .filter(|text| text.starts_with(NOTICE_HEADER))
        .collect()
}

fn texts(messages: &[Message]) -> impl Iterator<Item = &str> {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
}

fn record(harness: &Harness, run: RunId) -> RunContextRecord {
    let store = harness.runtime.shared.run_store.get().unwrap();
    store.restore_record(run).unwrap().unwrap()
}

fn saved_history(harness: &Harness, run: RunId) -> Vec<Message> {
    serde_json::from_str(&record(harness, run).messages_json).unwrap()
}

/// The snapshot and its revision, to see that nothing was written.
fn snapshot(harness: &Harness, run: RunId) -> (RunContextRecord, u64) {
    let store = harness.runtime.shared.run_store.get().unwrap();
    let bundle = store.restore_bundle(run).unwrap().unwrap();
    (bundle.record, bundle.snapshot_revision)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Receipt {
    status: String,
    text: String,
    evidence: Option<String>,
}

fn receipts_of_kind(saved: &Saved, kind: &str) -> Vec<Receipt> {
    let connection = rusqlite::Connection::open(&saved.database).unwrap();
    let mut statement = connection
        .prepare(
            "SELECT status, text, evidence_id FROM host_input_receipts \
             WHERE run_id = ?1 AND json_extract(provenance_json, '$.kind') = ?2",
        )
        .unwrap();
    let rows = statement
        .query_map([saved.run.to_string(), kind.to_owned()], |row| {
            Ok(Receipt {
                status: row.get(0)?,
                text: row.get(1)?,
                evidence: row.get(2)?,
            })
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn human_receipts(saved: &Saved, text: &str) -> Vec<Receipt> {
    let mut receipts = receipts_of_kind(saved, "user");
    receipts.retain(|receipt| receipt.text == text);
    receipts
}

pub(super) fn notice_receipts(saved: &Saved) -> Vec<Receipt> {
    receipts_of_kind(saved, "cloud_recovery_notice")
}

pub(super) fn delivered_bodiless() -> Receipt {
    Receipt {
        status: "delivered".into(),
        text: String::new(),
        evidence: None,
    }
}

/// What a restore of the run would find now.
fn assessment(harness: &Harness, run: RunId) -> Assessment {
    assess(
        &harness.storage.handle(),
        &run.to_string(),
        &harness.descriptor(run),
        Some("thread"),
        None,
        true,
    )
    .unwrap()
    .unwrap()
}

fn lists(harness: &Harness, run: RunId, call_id: &str) -> bool {
    harness
        .descriptor(run)
        .interrupted_tool_calls
        .iter()
        .any(|call| call.call_id == call_id)
}

/// The next restore is refused after its write, as a core that dies there (`crash`) or as
/// an admission refused before registration, which releases the snapshot.
fn refuse_after_commit(crash: bool) {
    AFTER_RESTORE_COMMIT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |reservation| {
            if crash {
                reservation.expect("a reserved snapshot").commit();
            }
            Err(RuntimeError::Model {
                reason: "refused after the restore committed".into(),
            })
        }));
    });
}

/// A run stopped while its environment call was pending: the call is told the fixed cloud
/// text and stays listed as interrupted in every later snapshot.
fn stopped_at_an_environment_call() -> Saved {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let database = base.join("cloud.db");
    let run = on_a_core(async {
        let harness = Harness::open(
            &base,
            &database,
            Setup {
                responses: vec![
                    text("First turn."),
                    calls(&[("c1", "shell", json!({"command": "true"}))]),
                ],
                ..Default::default()
            },
        );
        harness.dispatch.stop_at("c1", Stop::AfterSend);
        let mut events = harness.runtime.shared.bus.subscribe();
        let interactive = RunConfig {
            interactive: true,
            ..lane_config(&harness)
        };
        let run = harness
            .runtime
            .delegate_chat("thread", Role::Worker, "go".into(), interactive)
            .unwrap();
        waiting(&mut events, run).await;
        harness
            .runtime
            .send_message(run, "use the shell".into())
            .unwrap();
        harness.dispatch.stopped().await;
        harness.runtime.stop(run, StopScope::SelfOnly).unwrap();
        let _ = harness.end(run).await;
        assert!(lists(&harness, run, "c1"));
        run
    });
    Saved {
        _dir: dir,
        base,
        database,
        run,
    }
}

#[test]
fn a_notice_is_adopted_once_after_what_was_sent_and_before_the_new_message() {
    for (stop, dispatch) in [
        (Stop::BeforeJournal, "hold no entry for it"),
        (Stop::AfterCommit, "recorded environment incarnation 1"),
        (Stop::AfterSend, "recorded environment incarnation 1"),
    ] {
        let saved = crash_at(stop);
        on_a_core(async {
            let harness = saved.open(Setup::default());
            let mut events = harness.runtime.shared.bus.subscribe();

            continued(&harness, saved.run).await;

            let request = &harness.requests()[0];
            let [notice] = notices_in(request)[..] else {
                panic!("{stop:?}: {request:?}");
            };
            assert!(notice.contains("Tool call B (tool shell)"), "{notice}");
            assert!(notice.contains(dispatch), "{stop:?}: {notice}");
            let position = |matches: &dyn Fn(&str) -> bool| {
                texts(request).position(matches).expect("the message")
            };
            let generic = position(&|text| {
                text.contains("ToolExecutionOutcomeUnknown") && text.contains("\"B\"")
            });
            let cloud = position(&|text| text.starts_with(NOTICE_HEADER));
            let input = position(&|text| text == "continue");
            assert!(
                generic < cloud && cloud < input,
                "{generic} {cloud} {input}"
            );
            assert_eq!(notices_in(&saved_history(&harness, saved.run)), [notice]);
            assert_eq!(notice_receipts(&saved), [delivered_bodiless()]);
            // Only the human input stands on evidence.
            let [user] = &human_receipts(&saved, "continue")[..] else {
                panic!("one receipt of the new message");
            };
            assert!(user.evidence.is_some(), "{user:?}");
            assert_eq!(count(&harness.dispatch.attempts(), "B"), 0);
            // Without an environment source the lead and user are told they are unknown.
            let warned = events.drain_pending_snapshot().iter().any(|event| {
                matches!(&event.kind, EventKind::Diagnostic(DiagnosticEvent { code, detail, .. })
                    if code == CLOUD_RECOVERY_ATTENTION && detail.contains("environments unknown"))
            });
            assert!(warned);
        });
    }
}

#[test]
fn an_interruption_listed_again_after_a_restart_is_not_told_again() {
    let saved = stopped_at_an_environment_call();
    on_a_core(async {
        let harness = saved.open(Setup::default());
        continued(&harness, saved.run).await;
        assert_eq!(notices_in(&harness.history()).len(), 1);
    });

    on_a_core(async {
        let harness = saved.open(Setup::default());
        // The premise: the interruption is still there to be judged.
        assert!(lists(&harness, saved.run, "c1"));
        let found = assessment(&harness, saved.run);
        assert_eq!((found.already_adopted, found.fresh.len()), (1, 0));

        continued(&harness, saved.run).await;

        assert_eq!(notices_in(&harness.history()).len(), 1);
        assert_eq!(notice_receipts(&saved), [delivered_bodiless()]);
    });
}

#[test]
fn an_adopted_interruption_is_not_told_again_once_compacted_away() {
    let saved = stopped_at_an_environment_call();
    // Only the newest message is kept word for word by a compaction.
    let compacting = || Setup {
        compaction: Some(config::CompactionConfig {
            keep_recent_tokens: 1,
            ..Default::default()
        }),
        ..Default::default()
    };
    on_a_core(async {
        let harness = saved.open(compacting());
        continued(&harness, saved.run).await;
        let mut events = harness.runtime.shared.bus.subscribe();
        harness.runtime.compact(saved.run).unwrap();
        harness
            .runtime
            .send_message(saved.run, "after the boundary".into())
            .unwrap();
        waiting(&mut events, saved.run).await;
    });

    on_a_core(async {
        let harness = saved.open(compacting());
        assert!(lists(&harness, saved.run, "c1"));
        let found = assessment(&harness, saved.run);
        assert_eq!((found.already_adopted, found.fresh.len()), (1, 0));

        continued(&harness, saved.run).await;

        // The premise: the notice is no longer in the active context word for word.
        assert_eq!(notices_in(&harness.history()), Vec::<&str>::new());
        assert_eq!(notices_in(&saved_history(&harness, saved.run)).len(), 1);
        assert_eq!(notice_receipts(&saved), [delivered_bodiless()]);
    });
}

#[test]
fn a_crash_after_a_resume_wrote_leaves_the_notice_and_its_receipt_together() {
    let saved = crash_at(Stop::AfterSend);
    on_a_core(async {
        let harness = saved.open(Setup::default());
        refuse_after_commit(true);

        let refused = harness
            .runtime
            .resume_chat(saved.run, lane_config(&harness));

        assert!(refused.is_err(), "{refused:?}");
    });

    on_a_core(async {
        let harness = saved.open(Setup::default());
        assert_eq!(notices_in(&saved_history(&harness, saved.run)).len(), 1);
        assert_eq!(notice_receipts(&saved), [delivered_bodiless()]);
        assert_eq!(
            harness
                .descriptor(saved.run)
                .non_restorable_reason
                .as_deref(),
            Some("snapshot_consumed")
        );

        let refused = harness
            .runtime
            .continue_goal(saved.run, "continue".into(), lane_config(&harness))
            .unwrap_err()
            .to_string();

        assert!(refused.contains("snapshot_consumed"), "{refused}");
        assert_eq!(harness.requests(), Vec::<Vec<Message>>::new());
    });
}

#[test]
fn a_retry_after_an_admission_was_refused_does_not_tell_again() {
    let saved = crash_at(Stop::AfterSend);
    on_a_core(async {
        let harness = saved.open(Setup::default());
        refuse_after_commit(false);
        harness
            .runtime
            .resume_chat(saved.run, lane_config(&harness))
            .unwrap_err();
        assert_eq!(notices_in(&saved_history(&harness, saved.run)).len(), 1);
        assert_eq!(notice_receipts(&saved), [delivered_bodiless()]);
        assert!(lists(&harness, saved.run, "B"));
        let found = assessment(&harness, saved.run);
        assert_eq!((found.already_adopted, found.fresh.len()), (1, 0));
        let mut events = harness.runtime.shared.bus.subscribe();

        harness
            .runtime
            .resume_chat(saved.run, lane_config(&harness))
            .unwrap();
        waiting(&mut events, saved.run).await;

        assert_eq!(notices_in(&harness.history()).len(), 1);
        assert_eq!(notice_receipts(&saved), [delivered_bodiless()]);
    });
}

#[test]
fn unreadable_receipts_refuse_the_restore_before_anything_is_written() {
    let saved = crash_at(Stop::AfterSend);
    on_a_core(async {
        let harness = saved.open(Setup::default());
        let before = snapshot(&harness, saved.run);
        RECEIPT_READ_FAULT.set(true);

        let refused = harness
            .runtime
            .continue_goal(saved.run, "continue".into(), lane_config(&harness))
            .unwrap_err()
            .to_string();

        assert!(
            refused.contains("records of adopted cloud recovery notices cannot be read"),
            "{refused}"
        );
        assert_eq!(snapshot(&harness, saved.run), before);
        assert_eq!(notice_receipts(&saved), []);
        assert_eq!(harness.requests(), Vec::<Vec<Message>>::new());

        // Once readable it is adopted, and a released admission does not add another.
        refuse_after_commit(false);
        harness
            .runtime
            .continue_goal(saved.run, "continue".into(), lane_config(&harness))
            .unwrap_err();
        assert_eq!(notice_receipts(&saved), [delivered_bodiless()]);
        continued(&harness, saved.run).await;
        assert_eq!(notices_in(&harness.history()).len(), 1);
        assert_eq!(notice_receipts(&saved), [delivered_bodiless()]);
    });
}

#[test]
fn a_reserved_message_id_is_refused_for_a_cloud_run_before_anything_is_written() {
    let saved = crash_at(Stop::AfterSend);
    on_a_core(async {
        let harness = saved.open(Setup::default());
        let before = snapshot(&harness, saved.run);
        let config = RunConfig {
            initial_prompt_id: Some("cloud-recovery-x".into()),
            ..lane_config(&harness)
        };

        let refused = harness
            .runtime
            .continue_goal(saved.run, "continue".into(), config)
            .unwrap_err()
            .to_string();

        assert!(refused.contains("reserved for cloud recovery"), "{refused}");
        assert_eq!(snapshot(&harness, saved.run), before);
        assert_eq!(human_receipts(&saved, "continue"), []);
        assert_eq!(notice_receipts(&saved), []);
    });
}

#[test]
fn a_ledger_the_loop_would_drop_refuses_the_restore() {
    let crashed = crash_at(Stop::AfterSend);
    type Change = fn(&mut crate::cloud_exec::CloudInterruptionLedger);
    let changes: [(&str, Change); 2] = [
        ("another run", |ledger| ledger.run_id = "run-other".into()),
        ("empty", |ledger| ledger.calls.clear()),
    ];
    for (what, change) in changes {
        for resolver in [None, Some(FixedResolver::Local), Some(FixedResolver::Cloud)] {
            let saved = crashed.copy("ledger.db");
            on_a_core(async {
                let harness = saved.open(Setup {
                    resolver,
                    ..read_call("c2")
                });
                let mut record = record(&harness, saved.run);
                let mut descriptor = harness.descriptor(saved.run);
                change(descriptor.cloud_interruptions.as_mut().unwrap());
                record.config_json = serde_json::to_string(&descriptor).unwrap();
                harness
                    .storage
                    .handle()
                    .upsert_run_context(&record)
                    .unwrap();
                let before = snapshot(&harness, saved.run);

                let refused = harness
                    .runtime
                    .continue_goal(saved.run, "continue".into(), lane_config(&harness))
                    .unwrap_err()
                    .to_string();

                assert!(
                    refused.contains("saved cloud tool call record"),
                    "{what}: {refused}"
                );
                assert_eq!(snapshot(&harness, saved.run), before, "{what}");
                assert_eq!(harness.requests(), Vec::<Vec<Message>>::new(), "{what}");
                assert_eq!(harness.dispatch.attempts(), [], "{what}");
                assert_eq!(notice_receipts(&saved), [], "{what}");
            });
        }
    }
}

#[test]
fn a_run_forked_from_before_the_interruption_is_told_nothing() {
    let saved = stopped_at_an_environment_call();
    on_a_core(async {
        let harness = saved.open(Setup::default());
        let fork = harness
            .runtime
            .delegate_chat_seeded(
                "fork",
                Role::Worker,
                "branch".into(),
                harness.config(),
                Some(crate::restore::ChatForkSeed {
                    source_run_id: saved.run.to_string(),
                    context_len: 2,
                }),
            )
            .unwrap();
        assert_eq!(harness.end(fork).await, Ok(AgentRunPhase::Done));

        assert_ne!(fork, saved.run);
        assert!(texts(&harness.history()).any(|text| text == "go"));
        assert_eq!(notices_in(&harness.history()), Vec::<&str>::new());
        assert_eq!(notice_receipts(&saved), []);
    });
}

#[test]
fn a_restore_without_a_cloud_execution_adopts_the_notice_and_still_runs_nowhere() {
    let saved = crash_at(Stop::AfterSend);
    on_a_core(async {
        let mut harness = saved.open(Setup {
            resolver: None,
            ..Default::default()
        });

        harness
            .runtime
            .continue_goal(saved.run, "continue".into(), lane_config(&harness))
            .unwrap();
        let (error, events) = harness.failure(saved.run).await;

        assert!(error.contains(RAN_IN_CLOUD), "{error}");
        assert_eq!(harness.requests(), Vec::<Vec<Message>>::new());
        assert_eq!(harness.dispatch.attempts(), []);
        assert_eq!(notices_in(&saved_history(&harness, saved.run)).len(), 1);
        assert_eq!(notice_receipts(&saved), [delivered_bodiless()]);
        assert!(events.iter().any(|event| matches!(
            &event.kind,
            EventKind::Diagnostic(DiagnosticEvent { code, detail, .. })
                if code == CLOUD_RECOVERY_ATTENTION && detail.contains("environments unknown")
        )));
    });
}
