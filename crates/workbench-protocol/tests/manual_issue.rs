use serde_json::json;
use workbench_protocol::{
    commands::Command, handshake::Capability, namespaces::settings::FeatureSettingsPatch,
    queries::QueryReply,
};

fn prepare() -> serde_json::Value {
    json!({"type": "improvement", "payload": {"type": "prepare_manual_issue", "payload": {
        "operation_id": "manual-1", "title": "Quota card is blank", "body": "Empty after restart.\nSecond line.",
        "include_environment": true, "setup_summary": "summary-1", "expected_settings": "e".repeat(64)
    }}})
}

fn validated(edit: impl FnOnce(&mut serde_json::Value)) -> bool {
    let mut wire = prepare();
    edit(&mut wire["payload"]["payload"]);
    serde_json::from_value::<Command>(wire).is_ok_and(|command| command.validate().is_ok())
}

#[test]
fn a_manual_report_round_trips_and_refuses_what_the_core_would_not_render() {
    let command: Command = serde_json::from_value(prepare()).unwrap();
    command.validate().unwrap();
    assert_eq!(command.required_capability(), Capability::Commands);
    assert_eq!(serde_json::to_value(command).unwrap(), prepare());

    assert!(validated(|_| {}));
    assert!(!validated(|p| p["title"] = json!("two\nlines")));
    assert!(!validated(|p| p["title"] = json!("")));
    assert!(!validated(|p| p["title"] = json!("   ")));
    assert!(!validated(|p| p["title"] = json!("t".repeat(161))));
    assert!(validated(|p| p["title"] = json!("t".repeat(160))));
    assert!(!validated(|p| p["body"] = json!(" \n ")));
    assert!(!validated(|p| p["body"] = json!("b".repeat(4097))));
    assert!(validated(|p| p["body"] = json!("b".repeat(4096))));
    assert!(!validated(|p| p["body"] = json!("bell\u{7}")));
    assert!(!validated(
        |p| p["expected_settings"] = json!("not-a-digest")
    ));
    for smuggled in [
        "project",
        "repository",
        "mode",
        "draft_ref",
        "expected_digest",
        "producer",
    ] {
        let mut wire = prepare();
        wire["payload"]["payload"][smuggled] = json!("not-authority");
        assert!(
            serde_json::from_value::<Command>(wire).is_err(),
            "accepted {smuggled}"
        );
    }
}

#[test]
fn the_confirmed_account_is_a_bounded_login() {
    let confirm = |account: serde_json::Value| {
        let mut payload = json!({"operation_id": "c-1", "project": "evorch-report",
            "draft_ref": "manual-1", "expected_digest": "b".repeat(64)});
        payload["expected_account"] = account;
        serde_json::from_value::<Command>(json!({"type": "improvement", "payload": {
            "type": "confirm_issue_submission", "payload": payload}}))
        .is_ok_and(|command| command.validate().is_ok())
    };
    assert!(confirm(json!("alice-1_x")));
    assert!(!confirm(json!("")));
    assert!(!confirm(json!("al ice")));
    assert!(!confirm(json!("a".repeat(65))));
    assert!(!confirm(json!("alice\n")));
}

#[test]
fn reporting_status_carries_a_validated_login_and_the_gh_state() {
    let status = |gh: serde_json::Value| {
        let wire = json!({"type": "improvement", "payload": {"type": "issue_reporting", "payload": {"gh": gh}}});
        serde_json::from_value::<QueryReply>(wire)
    };
    for state in [
        "not_checked",
        "checking",
        "missing",
        "outdated",
        "signed_out",
        "unconfirmed",
    ] {
        let reply = status(json!({"state": state})).unwrap();
        assert!(reply.validate(&Default::default()).is_ok(), "{state}");
    }
    let named = status(json!({"state": "signed_in", "account": "alice"})).unwrap();
    assert!(named.validate(&Default::default()).is_ok());
    assert!(
        status(json!({"state": "signed_in"}))
            .unwrap()
            .validate(&Default::default())
            .is_ok()
    );
    let bad = status(json!({"state": "signed_in", "account": "al/ice"})).unwrap();
    assert!(bad.validate(&Default::default()).is_err());
    assert!(status(json!({"state": "signed_in", "token": "x"})).is_err());
}

#[test]
fn no_screen_can_switch_automatic_sending_on() {
    let save = |patch: serde_json::Value| {
        serde_json::from_value::<FeatureSettingsPatch>(patch).map(|changes| changes.validate())
    };
    assert!(save(json!({"issue_reporting": "confirm"})).unwrap().is_ok());
    assert!(
        save(json!({"issue_reporting": "disabled"}))
            .unwrap()
            .is_ok()
    );
    assert!(save(json!({"issue_reporting": "auto"})).unwrap().is_err());
    assert!(save(json!({"self_improvement": true})).unwrap().is_ok());
}
