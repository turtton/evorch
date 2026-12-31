use std::collections::HashSet;

use super::*;

fn ids(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

#[test]
fn every_call_of_a_response_gets_an_id_and_none_may_be_sent_for_it() {
    let ledger = CloudInterruptions::default();

    ledger.issue(&ids(&["core", "shell"]));

    let saved = ledger.ledger("run-1").unwrap();
    assert_eq!(saved.run_id, "run-1");
    assert_eq!(saved.calls.len(), 2);
    assert_ne!(saved.calls["core"], saved.calls["shell"]);
    assert_eq!(ledger.take_sendable("core"), None);
    assert_eq!(ledger.take_sendable("shell"), None);
}

#[test]
fn only_an_armed_issued_call_may_be_sent_and_only_once() {
    let ledger = CloudInterruptions::default();
    ledger.issue(&ids(&["core", "shell"]));

    ledger.arm(["shell", "unissued"]);

    assert_eq!(ledger.take_sendable("core"), None);
    assert_eq!(ledger.take_sendable("unissued"), None);
    let sent = ledger.take_sendable("shell").unwrap();
    assert_eq!(sent, ledger.ledger("run-1").unwrap().calls["shell"]);
    assert_eq!(ledger.take_sendable("shell"), None);
}

#[test]
fn a_permission_ends_with_its_batch_and_the_id_stays() {
    let ledger = CloudInterruptions::default();
    ledger.issue(&ids(&["denied"]));
    ledger.arm(["denied"]);
    let before = ledger.ledger("run-1");

    ledger.expire_sendable();

    assert_eq!(ledger.take_sendable("denied"), None);
    assert_eq!(ledger.ledger("run-1"), before);
    // The next response ends the permissions too.
    ledger.arm(["denied"]);
    ledger.issue(&ids(&["next"]));
    assert_eq!(ledger.take_sendable("denied"), None);
}

#[test]
fn an_issued_id_is_never_replaced() {
    let ledger = CloudInterruptions::default();
    ledger.issue(&ids(&["a"]));
    let first = ledger.ledger("run-1").unwrap().calls["a"].clone();

    ledger.issue(&ids(&["a", "b"]));

    assert_eq!(ledger.ledger("run-1").unwrap().calls["a"], first);
}

#[test]
fn a_repeated_used_or_recorded_id_is_named() {
    let ledger = CloudInterruptions::default();
    ledger.issue(&ids(&["recorded"]));
    let used = HashSet::from(["history"]);
    for (response, reused) in [
        (ids(&["a", "b"]), None),
        (ids(&["a", "b", "a"]), Some("a")),
        (ids(&["a", "history"]), Some("history")),
        (ids(&["recorded"]), Some("recorded")),
    ] {
        assert_eq!(ledger.first_reused(&response, &used), reused);
    }
}

#[test]
fn a_saved_ledger_restores_every_id_and_no_permission() {
    let ledger = CloudInterruptions::default();
    assert_eq!(ledger.ledger("run-1"), None);
    ledger.issue(&ids(&["a"]));
    ledger.arm(["a"]);
    let saved = ledger.ledger("run-1").unwrap();
    let text = serde_json::to_string(&saved).unwrap();

    let restored = CloudInterruptions::restore(&serde_json::from_str(&text).unwrap());

    assert_eq!(restored.ledger("run-1"), Some(saved));
    assert_eq!(restored.take_sendable("a"), None);
    assert_eq!(restored.call_ids(), HashSet::from(["a".to_owned()]));
}

#[test]
fn a_child_of_an_armed_parent_takes_its_interruption_once() {
    let ledger = CloudInterruptions::default();
    ledger.issue(&ids(&["js", "other"]));
    let saved = ledger.ledger("run-1").unwrap();
    assert_eq!(ledger.take_child_sendable("js", "js/1"), None);

    ledger.arm_parents(["js", "unissued"]);

    for (parent, child) in [
        ("other", "other/1"),
        ("unissued", "unissued/1"),
        ("js", "other/1"),
        ("js", "js"),
        ("js", "js/"),
        ("js", "js/x"),
        ("js", "js/1/2"),
        ("js", "js1"),
    ] {
        assert_eq!(ledger.take_child_sendable(parent, child), None, "{child}");
    }
    for child in ["js/1", "js/2"] {
        assert_eq!(
            ledger.take_child_sendable("js", child).as_ref(),
            Some(&saved.calls["js"])
        );
        assert_eq!(ledger.take_child_sendable("js", child), None);
    }
    // A child is not a call of the history.
    assert_eq!(ledger.ledger("run-1"), Some(saved));
}

#[test]
fn a_child_permission_ends_with_its_batch_and_is_never_restored() {
    let ledger = CloudInterruptions::default();
    ledger.issue(&ids(&["js"]));
    ledger.arm_parents(["js"]);
    ledger.expire_sendable();
    assert_eq!(ledger.take_child_sendable("js", "js/1"), None);

    ledger.arm_parents(["js"]);
    ledger.issue(&ids(&["next"]));
    assert_eq!(ledger.take_child_sendable("js", "js/1"), None);

    ledger.arm_parents(["js"]);
    let restored = CloudInterruptions::restore(&ledger.ledger("run-1").unwrap());
    assert_eq!(restored.take_child_sendable("js", "js/1"), None);
}
