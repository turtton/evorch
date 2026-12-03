use serde_json::json;
use workbench_protocol::{commands::Command, handshake::Capability, queries::QueryReply};

fn wire() -> serde_json::Value {
    json!({"type": "improvement", "payload": {"type": "prepare_setup_issue", "payload": {
        "operation_id": "prepare-1", "summary_ref": "summary-1", "expected_settings": "e".repeat(64)
    }}})
}

#[test]
fn prepare_setup_issue_names_only_the_summary_and_displayed_settings() {
    let cmd: Command = serde_json::from_value(wire()).unwrap();
    cmd.validate().unwrap();
    assert_eq!(cmd.required_capability(), Capability::Commands);
    assert_eq!(serde_json::to_value(cmd).unwrap(), wire());
    for field in [
        "project",
        "repository",
        "title",
        "body",
        "topic",
        "producer",
        "binding",
        "root",
        "mode",
        "draft_ref",
        "expected_digest",
    ] {
        let mut smuggled = wire();
        smuggled["payload"]["payload"][field] = json!("not-authority");
        assert!(
            serde_json::from_value::<Command>(smuggled).is_err(),
            "accepted {field}"
        );
    }
    let mut malformed = wire();
    malformed["payload"]["payload"]["expected_settings"] = json!("not-a-digest");
    let cmd: Command = serde_json::from_value(malformed).unwrap();
    assert!(cmd.validate().is_err());
}

#[test]
fn setup_summary_reporting_settings_are_optional() {
    let without = json!({"type": "diagnostics", "payload": {"type": "setup_summary", "payload": {
        "summary_ref": "summary-1", "text": "Host rendered summary"
    }}});
    let reply: QueryReply = serde_json::from_value(without.clone()).unwrap();
    assert_eq!(serde_json::to_value(reply).unwrap(), without);
    let mut extra = without;
    extra["payload"]["payload"]["issue_reporting"] =
        json!({"mode": "confirm", "repository": "github.com/o/r", "settings_digest": "short"});
    let reply: QueryReply = serde_json::from_value(extra).unwrap();
    assert!(reply.validate(&Default::default()).is_err());
}
