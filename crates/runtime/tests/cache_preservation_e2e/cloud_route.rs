//! A cloud run changes where environment tools run, not what the provider was already sent:
//! the catalog, the System text and each sent result stay as they are.

use super::*;
use runtime::cloud_exec::testing::{self, FixedResolver, ScriptedDispatch};

const PROMPT: &str = "Read the source, then run the tests.";

/// A harness that records its runs, with the writer it records into.
fn recorded_harness(script: Vec<ScriptedResponse>, database: &str) -> (Harness, storage::Storage) {
    let mut harness = harness_with_tools(
        script,
        1_000_000,
        Arc::new(tools::Read),
        vec![Arc::new(tools::Shell::new(Arc::new(
            sandbox::DirectSandbox::new_unchecked(),
        )))],
    );
    let config = storage::StorageConfig {
        db_path: harness._directory.path().join(database),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    harness.runtime = harness
        .runtime
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    (harness, storage)
}

fn start(harness: &Harness) -> RunId {
    harness
        .runtime
        .delegate_chat(
            "cloud-route",
            Role::Worker,
            PROMPT.into(),
            RunConfig::default(),
        )
        .unwrap()
}

fn tool_message<'a>(request: &'a Value, call_id: &str) -> &'a Value {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["tool_call_id"] == call_id)
        .unwrap_or_else(|| panic!("no result for {call_id}"))
}

#[tokio::test]
async fn remote_results_extend_the_sent_prefix_and_leave_the_catalog_as_it_was() {
    let (mut local, _local_store) =
        recorded_harness(vec![text_response("Nothing to do.")], "local.db");
    let run = start(&local);
    through_phase(&mut local.receiver, run, AgentRunPhase::Done).await;
    let local_first = chat_requests(&local)[0].clone();

    let secret = ["gh", "p_", &"a".repeat(36)].concat();
    let file = format!("before\n{secret}\nafter\n");
    let log = "test result: ok, 日本語とASCII\n".repeat(1_400);
    assert!(log.len() > 40 * 1024);
    let (mut harness, _store) = recorded_harness(
        vec![
            ScriptedResponse::tool_call(
                "first",
                MODEL,
                0,
                "read-call",
                "read",
                [json!({"path": "src/lib.rs"}).to_string()],
            ),
            ScriptedResponse::tool_call(
                "second",
                MODEL,
                0,
                "shell-call",
                "shell",
                [json!({"command": "true"}).to_string()],
            ),
            text_response("The tests pass."),
        ],
        "cloud.db",
    );
    let dispatch = ScriptedDispatch::new(move |call| {
        ScriptedDispatch::completed(if call.tool == "read" {
            file.clone()
        } else {
            log.clone()
        })
    });
    assert!(testing::install(
        &harness.runtime,
        FixedResolver::Cloud,
        dispatch.clone()
    ));

    let run = start(&harness);
    let events = through_phase(&mut harness.receiver, run, AgentRunPhase::Done).await;

    let sent: Vec<_> = dispatch
        .sent()
        .into_iter()
        .map(|call| call.call_id)
        .collect();
    assert_eq!(sent, ["read-call", "shell-call"]);
    let requests = chat_requests(&harness);
    assert_eq!(requests.len(), 3);
    // The same catalog, in the same order, and the same System as a run that is local.
    assert_eq!(
        requests[0]["tools"].to_string(),
        local_first["tools"].to_string()
    );
    assert_eq!(requests[0]["messages"][0], local_first["messages"][0]);
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
        let sent = pair[0]["messages"].as_array().unwrap();
        assert!(pair[1]["messages"].as_array().unwrap().starts_with(sent));
    }
    assert_eq!(
        tool_message(&requests[1], "read-call").to_string(),
        tool_message(&requests[2], "read-call").to_string()
    );
    for request in &requests {
        assert!(!request.to_string().contains(&secret));
    }
    let read = tool_message(&requests[1], "read-call").to_string();
    assert!(read.contains("[REDACTED:github-token]"), "{read}");
    // The long output was cut, and the core kept the whole of it.
    let shell = tool_message(&requests[2], "shell-call").to_string();
    assert!(shell.len() < 32 * 1024, "{}", shell.len());
    assert!(shell.contains("artifact"), "{shell}");
    verify_trace(&harness, run, &events, 0);
}
