//! A cloud run is told of an interrupted call by appending to what was sent (ADR 0056 §10):
//! each core that restores it keeps the earlier requests as their prefix, with the same
//! catalog, and reads all of them from the cache.

use super::recovery_activation_cache::{process_with_rule_tools, settings};
use super::*;
use runtime::cloud_exec::testing::{self, FixedResolver, ScriptedDispatch, Stop};

const PROMPT: &str = "Run the tests.";
const NOTICE_HEADER: &str = "[Runtime notice: CloudToolRecovery]";

/// One core over the database, on a Tokio runtime of its own that dies with it.
fn on_a_core<T>(work: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(work)
}

struct Core {
    runtime: AgentRuntime,
    events: EventReceiver,
    dispatch: Arc<ScriptedDispatch>,
    storage: storage::Storage,
}

fn core(h: &Harness, config: &storage::StorageConfig) -> Core {
    let storage = storage::Storage::open(config.clone()).unwrap();
    let shell: Arc<dyn Tool> = Arc::new(tools::Shell::new(Arc::new(
        sandbox::DirectSandbox::new_unchecked(),
    )));
    let (runtime, _, events) = process_with_rule_tools(
        h,
        &settings(h),
        &storage,
        config,
        Arc::new(tools::Read),
        vec![shell],
    );
    let dispatch = ScriptedDispatch::new(|_| ScriptedDispatch::completed("remote body"));
    assert!(testing::install(
        &runtime,
        FixedResolver::Cloud,
        dispatch.clone()
    ));
    Core {
        runtime,
        events,
        dispatch,
        storage,
    }
}

fn chat() -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}

fn notices(request: &Value) -> usize {
    wire_texts(request, "user")
        .iter()
        .filter(|text| text.contains(NOTICE_HEADER))
        .count()
}

fn notice_receipts(database: &std::path::Path) -> u64 {
    rusqlite::Connection::open(database)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM host_input_receipts WHERE status = 'delivered' \
             AND json_extract(provenance_json, '$.kind') = 'cloud_recovery_notice'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

/// Every request read the whole of the one before from the cache.
fn assert_read_from_cache(events: &[Event]) {
    let usage: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                ..
            }) => Some((*input_tokens, *cache_read_tokens)),
            EventKind::Diagnostic(diagnostic) => {
                assert_ne!(diagnostic.code, "CacheRegression", "{diagnostic:?}");
                None
            }
            _ => None,
        })
        .collect();
    assert_eq!(usage.len(), 3, "{usage:?}");
    for pair in usage.windows(2) {
        assert!(pair[1].1 >= pair[0].0, "{usage:?}");
    }
}

#[test]
fn a_recovery_notice_extends_the_sent_prefix_across_restarts() {
    let h = harness_with_tools(
        vec![
            ScriptedResponse::tool_call(
                "call",
                MODEL,
                0,
                "shell-call",
                "shell",
                [json!({"command": "true"}).to_string()],
            ),
            text_response("I will check the state first."),
            text_response("Nothing else to do."),
        ],
        1_000_000,
        Arc::new(tools::Read),
        Vec::new(),
    );
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("cloud-recovery.db"),
        ..Default::default()
    };
    let mut events = Vec::new();

    // The core dies with the call sent and no result.
    let run = on_a_core(async {
        let mut core = core(&h, &config);
        core.dispatch.stop_at("shell-call", Stop::AfterSend);
        let run = core
            .runtime
            .delegate_chat("cloud-recovery", Role::Worker, PROMPT.into(), chat())
            .unwrap();
        core.dispatch.stopped().await;
        events.extend(core.events.drain_pending_snapshot());
        assert_eq!(core.dispatch.sent().len(), 1);
        run
    });
    for message in ["continue", "again"] {
        on_a_core(async {
            let mut core = core(&h, &config);
            core.runtime
                .continue_goal(run, message.into(), chat())
                .unwrap();
            events.extend(through_phase(&mut core.events, run, AgentRunPhase::Waiting).await);
            assert_eq!(core.dispatch.attempts(), [], "{message}");
            core.storage.close();
        });
    }

    let requests = chat_requests(&h);
    assert_eq!(requests.len(), 3);
    assert_eq!(h.mock.remaining_scripts(), 0);
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
        let sent = pair[0]["messages"].as_array().unwrap();
        assert!(pair[1]["messages"].as_array().unwrap().starts_with(sent));
        assert_eq!(pair[0]["tools"].to_string(), pair[1]["tools"].to_string());
    }
    assert_eq!(requests.iter().map(notices).collect::<Vec<_>>(), [0, 1, 1]);
    assert_eq!(notice_receipts(&config.db_path), 1);
    assert_read_from_cache(&events);
}
