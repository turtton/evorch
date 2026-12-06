use serde_json::json;
use workbench_protocol::{
    namespaces::diagnostics::{ContextWindow, ContextWindowSource, RunContext},
    views::Page,
    wire::Revision,
};

const REF: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn context(window: serde_json::Value, threshold_percent: u32) -> RunContext {
    let mut overview = json!({
        "run": "run-1", "role": "worker", "phase": "after_tool_round",
        "updated_at_ms": 0, "tools": [], "tools_omitted": 0, "message_count": 0,
        "compaction_checkpoints": 0, "segments": [],
        "compaction": {"enabled": true, "threshold_percent": threshold_percent},
        "snapshot_ref": REF,
    });
    if !window.is_null() {
        overview["window"] = window;
    }
    RunContext {
        overview: serde_json::from_value(overview).unwrap(),
        messages: Page {
            items: Vec::new(),
            next_cursor: None,
            snapshot_revision: Revision(1),
        },
    }
}

#[test]
fn a_window_is_a_positive_size_with_its_source_and_may_be_absent() {
    let window = json!({"tokens": 200_000, "source": "catalog"});
    let ok = context(window, 75);
    ok.validate().unwrap();
    let parsed = ok.overview.window.unwrap();
    assert_eq!(
        parsed,
        ContextWindow {
            tokens: 200_000,
            source: ContextWindowSource::Catalog
        }
    );
    assert!(parsed.source.resolved_from_settings());
    assert!(!ContextWindowSource::Observed.resolved_from_settings());

    let unknown = context(serde_json::Value::Null, 75);
    unknown.validate().unwrap();
    assert!(unknown.overview.window.is_none());
    let wire = serde_json::to_value(&unknown.overview).unwrap();
    assert!(
        wire.get("window").is_none(),
        "an unknown window is not sent as null"
    );

    context(json!({"tokens": 0, "source": "default"}), 75)
        .validate()
        .unwrap_err();
}

#[test]
fn the_compaction_threshold_is_a_whole_percent_of_the_window() {
    for percent in [1, 75, 100] {
        context(serde_json::Value::Null, percent)
            .validate()
            .unwrap();
    }
    for percent in [0, 101] {
        context(serde_json::Value::Null, percent)
            .validate()
            .unwrap_err();
    }
}

#[test]
fn a_snapshot_ref_is_a_sha256_digest_in_lowercase_hex_wherever_it_travels() {
    use workbench_protocol::handshake::WireLimits;
    use workbench_protocol::namespaces::diagnostics::{
        ContextMessageBody, DiagnosticsQuery, DiagnosticsReply,
    };

    let bad = [
        "".to_owned(),
        "abc".to_owned(),
        REF.to_uppercase(),
        format!("{REF}0"),
        format!("{}g", &REF[1..]),
    ];
    for snapshot_ref in &bad {
        let mut with = context(serde_json::Value::Null, 75);
        with.overview.snapshot_ref = snapshot_ref.clone();
        with.validate().unwrap_err();

        let query: DiagnosticsQuery = serde_json::from_value(json!({
            "type": "get_context_message",
            "payload": {"operation_id": "op-1", "run": "run-1",
                        "snapshot_ref": snapshot_ref, "index": 0}}))
        .unwrap();
        query.validate(&WireLimits::default()).unwrap_err();

        let body: ContextMessageBody = serde_json::from_value(json!({
            "snapshot_ref": snapshot_ref, "index": 0, "role": "user",
            "text": {"text": "hi", "total_bytes": 2, "truncated": false}}))
        .unwrap();
        body.validate().unwrap_err();
    }
    let query: DiagnosticsQuery = serde_json::from_value(json!({
        "type": "get_context_message",
        "payload": {"operation_id": "op-1", "run": "run-1", "snapshot_ref": REF, "index": 3}}))
    .unwrap();
    query.validate(&WireLimits::default()).unwrap();

    let reply = |text: serde_json::Value| -> DiagnosticsReply {
        serde_json::from_value(json!({"type": "context_message", "payload": {
            "operation": {"operation_id": "op-1", "state": {"type": "ready"}, "revision": "2"},
            "data": {"snapshot_ref": REF, "index": 3, "role": "assistant", "text": text}}}))
        .unwrap()
    };
    reply(json!({"text": "hello", "total_bytes": 5, "truncated": false}))
        .validate(&WireLimits::default())
        .unwrap();
    // A body is bounded and says how much was cut; a lie about the size is refused.
    reply(json!({"text": "hello", "total_bytes": 9, "truncated": false}))
        .validate(&WireLimits::default())
        .unwrap_err();
    let too_long = "x".repeat(64 * 1024 + 1);
    reply(json!({"text": too_long, "total_bytes": 64 * 1024 + 1, "truncated": false}))
        .validate(&WireLimits::default())
        .unwrap_err();
}
