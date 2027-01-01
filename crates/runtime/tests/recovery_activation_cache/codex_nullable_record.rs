//! The state of a Codex run that the previous build saved.
//!
//! `predecessor-codex-nullable-run/` holds the database of a run that `origin/main` 8b5ddf5f
//! carried to the point a planned restart is armed (it had sent a tool call and its ToolResult,
//! then a final answer), and the two HTTP bodies it sent. This build opens that database as it
//! is: the saved `ProviderInput` and the saved `ToolSnapshot` are never rebuilt here.
use super::*;

const RESTART: &str = "routed-wire";

fn fixture(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-codex-nullable-run")
        .join(name)
}

/// A column of the saved database, as the previous build's writer stored it.
fn stored(db: &std::path::Path, sql: &str) -> String {
    rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

fn mentions_the_mark(value: &Value) -> bool {
    value.to_string().contains("codex_nullable_closed_v1")
}

// Read the actual predecessor rows independently of any right to activate the run.
#[test]
fn previous_codex_sqlite_preserves_provider_input_result_and_tool_snapshot() {
    let sent: [Value; 2] =
        serde_json::from_slice(&std::fs::read(fixture("requests.json")).unwrap()).unwrap();
    let [first, last] = &sent;
    assert_append_only(Wire::Codex.protocol(), first, last).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("activation.db"),
        ..Default::default()
    };
    std::fs::copy(fixture("activation.sqlite"), &config.db_path).unwrap();
    let db = storage::Database::open(&config).unwrap();
    let tx = db.restart_transaction(RESTART).unwrap().unwrap();
    assert_eq!(tx.expected.len(), 1);
    let member = &tx.expected[0];
    let row = db.resume_intent(&member.run_id).unwrap().unwrap();
    assert_eq!(row.incarnation, member.incarnation);
    let intent: Value = serde_json::from_str(&row.payload).unwrap();
    let saved = &intent["provider_input"];
    assert!(!mentions_the_mark(saved));
    let input: runtime::quiesce::ProviderInput = serde_json::from_value(saved.clone()).unwrap();
    let tools = &saved["request"]["tools"];
    assert!(input.request.tools.len() > 10);
    assert_eq!(serde_json::to_value(&input.request.tools).unwrap(), *tools);
    assert_eq!(
        input.request.tools.len(),
        last["tools"].as_array().unwrap().len()
    );
    let messages = serde_json::to_value(&input.request.messages).unwrap();
    assert_eq!(messages, saved["request"]["messages"]);
    assert!(messages.as_array().unwrap().len() >= 3);
    assert!(messages.to_string().contains("tool_use"));
    let result = messages
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap())
        .find(|part| part["type"] == "tool_result")
        .unwrap();
    let output = last["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .unwrap();
    assert_eq!(result["tool_call_id"], output["call_id"]);
    assert_eq!(result["content"][0]["text"], output["output"]);
    assert!(output["output"].as_str().unwrap().contains("result-0"));

    let raw = stored(
        &config.db_path,
        &format!(
            "SELECT old_snapshot_json FROM restart_run_tools WHERE run_id = '{}' AND incarnation = '{}'",
            member.run_id, member.incarnation
        ),
    );
    let snapshot = db
        .restart_tool_snapshot(RESTART, &member.run_id, &member.incarnation)
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.stable_context.len(), 64);
    let decoded = serde_json::to_value(snapshot).unwrap();
    assert_eq!(decoded, serde_json::from_str::<Value>(&raw).unwrap());
    assert!(!mentions_the_mark(&decoded));
    assert_eq!(decoded["effective"], *tools);
}
