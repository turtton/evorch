use serde_json::json;
use workbench_protocol::{commands::Command, handshake::Capability};

#[test]
fn start_setup_accepts_identifiers_and_selection_but_not_execution_authority() {
    let wire = json!({"type": "conversation", "payload": {"type": "start_setup", "payload": {
        "thread":"setup-thread", "submission_id":"test-start", "expected_revision":"0".repeat(64),
        "provider":"local", "model":"chat-model"
    }}});
    let cmd: Command = serde_json::from_value(wire.clone()).unwrap();
    cmd.validate().unwrap();
    assert_eq!(cmd.required_capability(), Capability::SetupAssistant);
    assert_eq!(serde_json::to_value(cmd).unwrap(), wire);
    let mut extended = wire.clone();
    extended["payload"]["payload"]["summary_ref"] = json!("host-summary-ref");
    let command: Command = serde_json::from_value(extended.clone()).unwrap();
    command.validate().unwrap();
    assert_eq!(serde_json::to_value(command).unwrap(), extended);
    for field in [
        "project",
        "path",
        "role",
        "purpose",
        "tools",
        "skill",
        "initial_prompt",
        "approved",
        "topic",
        "summary",
        "summary_text",
        "project_root",
    ] {
        let mut smuggled = wire.clone();
        smuggled["payload"]["payload"][field] = json!("not-authority");
        assert!(
            serde_json::from_value::<Command>(smuggled).is_err(),
            "accepted {field}"
        );
    }
}
