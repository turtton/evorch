use serde_json::json;
use workbench_protocol::{
    namespaces::diagnostics::{ContextWindow, ContextWindowSource, RunContext},
    views::Page,
    wire::Revision,
};

fn context(window: serde_json::Value, threshold_percent: u32) -> RunContext {
    let mut overview = json!({
        "run": "run-1", "role": "worker", "phase": "after_tool_round",
        "updated_at_ms": 0, "tools": [], "tools_omitted": 0, "message_count": 0,
        "compaction_checkpoints": 0, "segments": [],
        "compaction": {"enabled": true, "threshold_percent": threshold_percent},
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
