use std::sync::Arc;

use event_bus::{
    CacheBoundary as B, CacheIncomparableReason as R, CacheInputComponent as C,
    CacheInputDiagnosis, CacheInputOutcome as O, EventKind, ProviderEvent, RequestPurpose,
};
use futures_util::FutureExt;
use serde_json::{Value, json};

use super::*;
use crate::cache_observation::{AgentCacheObservation, CacheMarks, CacheObservationSnapshot};

const CHAT: &str = "openai-chat-completions";

struct Wire {
    model: &'static str,
    system: &'static str,
    tools: Vec<&'static str>,
    history: Vec<&'static str>,
    key: &'static str,
}

impl Wire {
    fn new() -> Self {
        Self {
            model: "m1",
            system: "be brief",
            tools: vec!["read"],
            history: vec!["hello"],
            key: "key-1",
        }
    }

    fn json(&self) -> Value {
        let mut messages = vec![json!({"role": "system", "content": self.system})];
        messages.extend(
            self.history
                .iter()
                .map(|text| json!({"role": "user", "content": text})),
        );
        json!({
            "model": self.model,
            "messages": messages,
            "tools": self.tools.iter().map(|name| json!({"name": name})).collect::<Vec<_>>(),
            "prompt_cache_key": self.key,
            "stream": true,
        })
    }

    fn appended(mut self, text: &'static str) -> Self {
        self.history.push(text);
        self
    }
}

fn observer(
    handle: Option<&AgentCacheObservation>,
    purpose: RequestPurpose,
    protocol: &'static str,
    model: &str,
    wire: &Value,
) -> AttemptObserver {
    AttemptObserver::new(
        None,
        "p",
        Some("prof".into()),
        protocol,
        model,
        false,
        Some(ObservationContext {
            attempts: None,
            turn: None,
            run_id: "run".into(),
            purpose,
            cache_observation: handle.cloned(),
            reasoning_pin: None,
        }),
    )
    .with_cache_observation(wire)
}

fn send(handle: &AgentCacheObservation, wire: &Wire) -> CacheInputDiagnosis {
    send_to(handle, CHAT, wire.model, &wire.json())
}

fn send_to(
    handle: &AgentCacheObservation,
    protocol: &'static str,
    model: &str,
    wire: &Value,
) -> CacheInputDiagnosis {
    let mut attempt = observer(Some(handle), RequestPurpose::Agent, protocol, model, wire);
    attempt.emit_started();
    attempt
        .cache_input_diagnosis
        .clone()
        .expect("an Agent attempt with a handle is diagnosed")
}

fn handle() -> AgentCacheObservation {
    AgentCacheObservation::new("run", "boot-1")
}

fn warmed() -> AgentCacheObservation {
    let handle = handle();
    send(&handle, &Wire::new());
    handle
}

#[test]
fn the_first_request_is_not_comparable_and_an_append_is_stable() {
    let handle = handle();
    let first = send(&handle, &Wire::new());
    assert_eq!(first.outcome, O::Incomparable);
    assert_eq!(first.incomparable, [R::NoPreviousRequest]);
    let second = send(&handle, &Wire::new().appended("more"));
    assert_eq!(second.outcome, O::Stable);
    assert!(second.changed.is_empty());
    let third = send(&handle, &Wire::new().appended("more").appended("again"));
    assert_eq!(third.outcome, O::Stable);
}

#[test]
fn every_component_alone_is_named_when_nothing_explains_it() {
    type Edit = fn(&mut Wire);
    let cases: [(C, Edit); 5] = [
        (C::System, |wire| wire.system = "be verbose"),
        (C::Tools, |wire| wire.tools = vec!["read", "write"]),
        (C::History, |wire| wire.history = vec!["rewritten"]),
        (C::ModelSettings, |wire| wire.model = "m2"),
        (C::AffinityKey, |wire| wire.key = "key-2"),
    ];
    for (component, edit) in cases {
        let handle = warmed();
        let mut wire = Wire::new().appended("next");
        edit(&mut wire);
        // A model change moves the member too; no role-chain mark is recorded here.
        let diagnosis = send(&handle, &wire);
        assert_eq!(diagnosis.outcome, O::Unexpected, "{component:?}");
        assert_eq!(diagnosis.unexplained, [component], "{component:?}");
        assert_eq!(diagnosis.changed, [component], "{component:?}");
        assert!(diagnosis.boundaries.is_empty());
    }
}

#[test]
fn a_changed_system_is_not_also_counted_as_history() {
    let handle = warmed();
    let mut wire = Wire::new().appended("next");
    wire.system = "different instructions";
    assert_eq!(send(&handle, &wire).changed, [C::System]);
}

#[test]
fn compaction_explains_history_only() {
    let handle = warmed();
    handle.commit(&CacheMarks::compaction());
    let mut wire = Wire::new();
    wire.history = vec!["summary"];
    let diagnosis = send(&handle, &wire);
    assert_eq!(diagnosis.outcome, O::Expected);
    assert_eq!(diagnosis.boundaries, [B::Compaction]);
    assert!(send(&handle, &wire.appended("next")).outcome == O::Stable);

    let handle = warmed();
    handle.commit(&CacheMarks::compaction());
    let mut wire = Wire::new();
    wire.history = vec!["summary"];
    wire.tools = vec!["read", "other"];
    let diagnosis = send(&handle, &wire);
    assert_eq!(diagnosis.outcome, O::Unexpected);
    assert_eq!(diagnosis.unexplained, [C::Tools]);
    assert_eq!(diagnosis.boundaries, [B::Compaction]);
}

#[test]
fn a_compaction_and_a_restart_in_one_request_explain_their_own_components() {
    let first = handle();
    send(&first, &Wire::new());
    let mut saved = first.snapshot_with(&CacheMarks::compaction());
    saved.boot_id = "boot-1".into();
    let restored = AgentCacheObservation::restore(Some(&saved), "run", "boot-2", false);
    let mut wire = Wire::new();
    wire.history = vec!["summary"];
    wire.tools = vec!["read", "new-tool"];
    let diagnosis = send(&restored, &wire);
    assert_eq!(diagnosis.outcome, O::Expected);
    assert_eq!(diagnosis.boundaries, [B::Compaction, B::RestartTools]);
    assert_eq!(diagnosis.changed, [C::Tools, C::History]);
    assert_eq!(
        send(&restored, &wire.appended("next")).outcome,
        O::Stable,
        "the next ordinary request reuses the new prefix"
    );
}

#[test]
fn a_restart_explains_tools_only_and_a_handoff_is_its_own_boundary() {
    for (handoff, boundary) in [(false, B::RestartTools), (true, B::HandoffTools)] {
        let first = handle();
        send(&first, &Wire::new());
        let saved = first.snapshot();
        let restored = AgentCacheObservation::restore(Some(&saved), "run", "boot-2", handoff);
        let mut wire = Wire::new().appended("next");
        wire.tools = vec!["read", "added"];
        let diagnosis = send(&restored, &wire);
        assert_eq!(diagnosis.outcome, O::Expected);
        assert_eq!(diagnosis.boundaries, [boundary]);

        let restored = AgentCacheObservation::restore(Some(&saved), "run", "boot-2", handoff);
        let mut wire = Wire::new().appended("next");
        wire.system = "changed too";
        let diagnosis = send(&restored, &wire);
        assert_eq!(diagnosis.outcome, O::Unexpected);
        assert_eq!(diagnosis.unexplained, [C::System]);
    }
}

#[test]
fn a_restart_or_a_reconnect_with_unchanged_tools_is_stable_and_the_same_process_is_no_evidence() {
    let first = handle();
    send(&first, &Wire::new());
    let saved = first.snapshot();
    let restarted = AgentCacheObservation::restore(Some(&saved), "run", "boot-2", false);
    assert_eq!(
        send(&restarted, &Wire::new().appended("next")).outcome,
        O::Stable
    );
    let same_process = AgentCacheObservation::restore(Some(&saved), "run", "boot-1", false);
    let mut wire = Wire::new().appended("next");
    wire.tools = vec!["read", "added"];
    let diagnosis = send(&same_process, &wire);
    assert_eq!(
        diagnosis.outcome,
        O::Unexpected,
        "a continuation is not a restart"
    );
    assert_eq!(diagnosis.unexplained, [C::Tools]);
}

const MEMBER_A: &str = r#"{"profile":"prof","model":"m1"}"#;
const MEMBER_B: &str = r#"{"profile":"prof","model":"m2"}"#;
const MEMBER_C: &str = r#"{"profile":"prof","model":"m3"}"#;

fn send_as(
    handle: &AgentCacheObservation,
    member: Option<&str>,
    wire: &Wire,
) -> CacheInputDiagnosis {
    let handle = member.map_or_else(|| handle.clone(), |member| handle.for_member(member));
    send_to(&handle, CHAT, wire.model, &wire.json())
}

fn warmed_on(member: &str) -> AgentCacheObservation {
    let handle = handle();
    send_as(&handle, Some(member), &Wire::new());
    handle
}

fn switched_wire() -> Wire {
    let mut wire = Wire::new();
    wire.model = "m2";
    wire.system = "other preset";
    wire.tools = vec!["edit"];
    wire.history = vec!["summary"];
    wire
}

#[test]
fn a_role_chain_switch_explains_everything_but_the_affinity_key() {
    let handle = warmed_on(MEMBER_A);
    handle.commit(&CacheMarks::role_chain(Some(MEMBER_B.into())));
    let diagnosis = send_as(&handle, Some(MEMBER_B), &switched_wire());
    assert_eq!(diagnosis.outcome, O::Expected);
    assert_eq!(diagnosis.boundaries, [B::RoleChain]);

    let handle = warmed_on(MEMBER_A);
    handle.commit(&CacheMarks::role_chain(Some(MEMBER_B.into())));
    let mut wire = switched_wire();
    wire.key = "key-2";
    let diagnosis = send_as(&handle, Some(MEMBER_B), &wire);
    assert_eq!(diagnosis.outcome, O::Unexpected);
    assert_eq!(diagnosis.unexplained, [C::AffinityKey]);
    assert_eq!(diagnosis.boundaries, [B::RoleChain]);
}

// Given: a warm run on member A and a switch to B prepared, the request itself going to a
// model that differs (so the move is plain to see)
// Then: only "prepared for B, sent to B, left A" is a role-chain boundary; a missing or empty
// identity on either side, or another destination, is silent and claims no boundary
#[test]
fn a_role_chain_boundary_needs_both_identities_and_that_they_agree() {
    let cases: [(Option<&str>, Option<&str>, bool); 8] = [
        (Some(MEMBER_B), Some(MEMBER_B), true),
        (Some(MEMBER_B), Some(MEMBER_C), false),
        (None, Some(MEMBER_B), false),
        (Some(MEMBER_B), None, false),
        (None, None, false),
        (Some(""), Some(""), false),
        (Some(""), Some(MEMBER_B), false),
        (Some(MEMBER_B), Some(""), false),
    ];
    for (prepared, sent_to, boundary) in cases {
        let handle = warmed_on(MEMBER_A);
        handle.commit(&CacheMarks::role_chain(prepared.map(str::to_owned)));
        let diagnosis = send_as(&handle, sent_to, &switched_wire());
        if boundary {
            assert_eq!(diagnosis.outcome, O::Expected, "{diagnosis:?}");
            assert_eq!(diagnosis.boundaries, [B::RoleChain]);
        } else {
            let case = format!("prepared {prepared:?}, sent to {sent_to:?}: {diagnosis:?}");
            assert_eq!(diagnosis.outcome, O::Incomparable, "{case}");
            assert_eq!(
                diagnosis.incomparable,
                [R::ModelSwitchWithoutMemberChange],
                "{case}"
            );
            assert!(diagnosis.boundaries.is_empty(), "{case}");
            assert!(diagnosis.unexplained.is_empty(), "{case}");
            assert!(diagnosis.notice().is_none(), "{case}");
        }
    }
}

// Given: a switch to B that was proved and sent
// When: the same wire is sent again
// Then: a re-send to B repeats the verdict; one that cannot be tied to B, or goes to the
// member it came from, is classified on its own and never inherits the boundary
#[test]
fn a_re_send_inherits_the_role_chain_boundary_only_when_it_is_provably_to_the_same_member() {
    let proved = || {
        let handle = warmed_on(MEMBER_A);
        handle.commit(&CacheMarks::role_chain(Some(MEMBER_B.into())));
        let first = send_as(&handle, Some(MEMBER_B), &switched_wire());
        assert_eq!(first.boundaries, [B::RoleChain]);
        handle
    };
    let again = send_as(&proved(), Some(MEMBER_B), &switched_wire());
    assert_eq!(again.outcome, O::Expected);
    assert_eq!(again.boundaries, [B::RoleChain]);
    for unproven in [None, Some(MEMBER_C), Some("")] {
        let other = send_as(&proved(), unproven, &switched_wire());
        assert!(other.boundaries.is_empty(), "{unproven:?}: {other:?}");
        assert_eq!(other.outcome, O::Stable, "{unproven:?}: {other:?}");
    }
}

// Given: a complete snapshot saved after the switch was prepared and before its first request
// Then: the run restored from it still explains that request; the same snapshot without the
// prepared destination does not
#[test]
fn a_restored_role_chain_evidence_needs_its_destination() {
    let restored = |marks: &CacheMarks| {
        let source = warmed_on(MEMBER_A);
        let saved = serde_json::to_string(&source.snapshot_with(marks)).unwrap();
        let snapshot: CacheObservationSnapshot = serde_json::from_str(&saved).unwrap();
        AgentCacheObservation::restore(Some(&snapshot), "run", "boot-1", false)
    };
    let diagnosis = send_as(
        &restored(&CacheMarks::role_chain(Some(MEMBER_B.into()))),
        Some(MEMBER_B),
        &switched_wire(),
    );
    assert_eq!(diagnosis.outcome, O::Expected, "{diagnosis:?}");
    assert_eq!(diagnosis.boundaries, [B::RoleChain]);
    let diagnosis = send_as(
        &restored(&CacheMarks::role_chain(None)),
        Some(MEMBER_B),
        &switched_wire(),
    );
    assert_eq!(diagnosis.outcome, O::Incomparable);
    assert_eq!(diagnosis.incomparable, [R::ModelSwitchWithoutMemberChange]);
    assert!(diagnosis.boundaries.is_empty());
}

// Given: two members of one profile and model that differ only in an attribute the router
// distinguishes them by (speed), so provider, profile and model are identical
// When: a role-chain switch to the second member is prepared and the first request goes there
// Then: it is a role-chain boundary and the setting that changed is explained; a request that
// reaches another member than the prepared one, or the member it came from, is not
#[test]
fn members_that_differ_only_in_an_attribute_are_told_apart_by_their_full_identity() {
    let standard = r#"{"profile":"prof","model":"m1"}"#;
    let fast = r#"{"profile":"prof","model":"m1","attributes":{"speed":"fast"}}"#;
    let send_as = |handle: &AgentCacheObservation, member: &str, wire: &Wire| {
        send_to(&handle.for_member(member), CHAT, wire.model, &wire.json())
    };
    let warmed_on_standard = || {
        let handle = handle();
        send_as(&handle, standard, &Wire::new());
        handle
    };
    let mut switched = Wire::new();
    switched.tools = vec!["edit"];
    switched.history = vec!["summary"];

    let handle = warmed_on_standard();
    handle.commit(&CacheMarks::role_chain(Some(fast.into())));
    let diagnosis = send_as(&handle, fast, &switched);
    assert_eq!(diagnosis.outcome, O::Expected, "{diagnosis:?}");
    assert_eq!(diagnosis.boundaries, [B::RoleChain]);
    assert!(diagnosis.changed.contains(&C::Tools));

    let handle = warmed_on_standard();
    handle.commit(&CacheMarks::role_chain(Some(fast.into())));
    let diagnosis = send_as(&handle, "some-other-member", &switched);
    assert_eq!(diagnosis.outcome, O::Incomparable);
    assert_eq!(diagnosis.incomparable, [R::ModelSwitchWithoutMemberChange]);

    let handle = warmed_on_standard();
    handle.commit(&CacheMarks::role_chain(Some(standard.into())));
    let diagnosis = send_as(&handle, standard, &switched);
    assert_eq!(diagnosis.outcome, O::Incomparable);
    assert_eq!(diagnosis.incomparable, [R::ModelSwitchWithoutMemberChange]);
}

#[test]
fn a_model_switch_without_a_member_change_is_not_a_role_chain_boundary() {
    for marks in [CacheMarks::role_chain(None), CacheMarks::other_switch()] {
        let handle = warmed();
        handle.commit(&marks);
        let mut wire = Wire::new();
        wire.tools = vec!["edit"];
        let diagnosis = send(&handle, &wire);
        assert_eq!(diagnosis.outcome, O::Incomparable);
        assert_eq!(diagnosis.incomparable, [R::ModelSwitchWithoutMemberChange]);
        assert!(diagnosis.boundaries.is_empty());
        assert!(diagnosis.unexplained.is_empty());
    }
}

#[test]
fn applied_user_selection_and_a_scope_change_are_never_warned_about() {
    for (marks, reason) in [
        (CacheMarks::user_selection(), R::UserSelectionChanged),
        (CacheMarks::responses_scope(), R::ResponsesScopeChanged),
    ] {
        let handle = warmed();
        handle.commit(&marks);
        handle.commit(&CacheMarks::compaction());
        let mut wire = Wire::new().appended("next");
        wire.model = "m2";
        wire.system = "x";
        let diagnosis = send(&handle, &wire);
        assert_eq!(diagnosis.outcome, O::Incomparable);
        assert_eq!(diagnosis.incomparable, [reason]);
        assert_eq!(diagnosis.boundaries, [B::Compaction], "evidence is kept");
        assert!(diagnosis.notice().is_none());
        assert_eq!(send(&handle, &wire.appended("more")).outcome, O::Stable);
    }
}

#[test]
fn another_protocol_is_incomparable_and_the_next_request_compares_within_it() {
    let handle = warmed();
    let responses = json!({
        "model": "m1", "instructions": "be brief",
        "input": [{"role": "user", "content": "hello"}], "prompt_cache_key": "key-1",
    });
    let diagnosis = send_to(&handle, "openai-responses", "m1", &responses);
    assert_eq!(diagnosis.incomparable, [R::ProtocolChanged]);
    let mut next = responses.clone();
    next["input"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "user", "content": "next"}));
    assert_eq!(
        send_to(&handle, "openai-responses", "m1", &next).outcome,
        O::Stable
    );
}

#[test]
fn an_uninterpretable_wire_clears_the_baseline_without_guessing() {
    let handle = warmed();
    let odd = json!({"model": "m1", "messages": ["not an object"]});
    let diagnosis = send_to(&handle, CHAT, "m1", &odd);
    assert_eq!(diagnosis.outcome, O::Incomparable);
    assert!(diagnosis.incomparable.contains(&R::UnsupportedWireShape));
    let next = send(&handle, &Wire::new());
    assert_eq!(next.incomparable, [R::NoPreviousRequest]);
}

#[test]
fn responses_lite_tools_inside_the_input_are_tools_not_history_or_system() {
    let lite = |tools: &[&str], history: &[&str]| {
        let mut input = Vec::new();
        if !tools.is_empty() {
            input.push(json!({"type": "additional_tools", "tools": tools}));
        }
        input.push(json!({"role": "developer", "content": "rules"}));
        input.extend(
            history
                .iter()
                .map(|text| json!({"role": "user", "content": text})),
        );
        json!({"model": "m1", "input": input, "prompt_cache_key": "k"})
    };
    let protocol = "openai-responses";
    let handle = handle();
    send_to(&handle, protocol, "m1", &lite(&["a"], &["one"]));
    for (tools, expected) in [(vec!["a", "b"], C::Tools), (vec![], C::Tools)] {
        let handle =
            AgentCacheObservation::restore(Some(&handle.snapshot()), "run", "boot-1", false);
        let diagnosis = send_to(&handle, protocol, "m1", &lite(&tools, &["one", "two"]));
        assert_eq!(diagnosis.changed, [expected], "{tools:?}");
    }
    let diagnosis = send_to(&handle, protocol, "m1", &lite(&["a"], &["one", "two"]));
    assert_eq!(diagnosis.outcome, O::Stable);
}

#[test]
fn only_agent_requests_with_a_handle_are_diagnosed_and_auxiliary_ones_leave_it_alone() {
    let handle = warmed();
    let wire = Wire::new().appended("next").json();
    let mut compaction = observer(
        Some(&handle),
        RequestPurpose::Compaction,
        CHAT,
        "m1",
        &Wire::new().json(),
    );
    compaction.emit_started();
    assert!(compaction.cache_input_diagnosis.is_none());
    let mut search = observer(None, RequestPurpose::Agent, CHAT, "m1", &wire);
    search.emit_started();
    assert!(search.cache_input_diagnosis.is_none());
    for _ in 0..2 {
        let mut other = observer(
            Some(&handle),
            RequestPurpose::Btw,
            CHAT,
            "m2",
            &json!({"model": "m2", "messages": [{"role": "user", "content": "side"}]}),
        );
        other.emit_started();
        assert!(other.cache_input_diagnosis.is_none());
    }
    assert_eq!(
        send(&handle, &Wire::new().appended("next")).outcome,
        O::Stable
    );
}

#[test]
fn a_retry_of_the_same_input_repeats_the_verdict_instead_of_passing_as_stable() {
    let handle = warmed();
    let mut wire = Wire::new().appended("next");
    wire.system = "changed";
    let wire = wire.json();
    let mut attempt = observer(Some(&handle), RequestPurpose::Agent, CHAT, "m1", &wire);
    attempt.emit_started();
    let first = attempt.cache_input_diagnosis.clone().unwrap();
    assert_eq!(first.outcome, O::Unexpected);
    attempt.restart_attempt();
    attempt.emit_started();
    assert_eq!(attempt.cache_input_diagnosis.clone().unwrap(), first);
    let after = send(&handle, &Wire::new().appended("next").appended("third"));
    assert_eq!(
        after.outcome,
        O::Unexpected,
        "reverting the system is a change as well"
    );
}

#[test]
fn a_late_request_cannot_roll_the_baseline_back() {
    let handle = warmed();
    let mut early = observer(
        Some(&handle),
        RequestPurpose::Agent,
        CHAT,
        "m1",
        &Wire::new().appended("a").json(),
    );
    early.emit_started();
    let mut late = observer(
        Some(&handle),
        RequestPurpose::Agent,
        CHAT,
        "m1",
        &Wire::new().appended("a").appended("b").json(),
    );
    late.emit_started();
    early.emit_completed(&Usage::default(), FinishReason::Stop);
    assert_eq!(
        send(
            &handle,
            &Wire::new().appended("a").appended("b").appended("c")
        )
        .outcome,
        O::Stable
    );
}

#[test]
fn committed_evidence_reaches_a_snapshot_before_the_handle_and_never_holds_content() {
    let handle = warmed();
    let candidate = handle.snapshot_with(&CacheMarks::compaction());
    assert!(
        handle.snapshot() != candidate,
        "the live handle is unchanged until commit"
    );
    let mut wire = Wire::new();
    wire.history = vec!["summary"];
    let probe = AgentCacheObservation::restore(Some(&handle.snapshot()), "run", "boot-1", false);
    assert_eq!(send(&probe, &wire).outcome, O::Unexpected);
    handle.commit(&CacheMarks::compaction());
    assert_eq!(send(&handle, &wire).outcome, O::Expected);
    let text = serde_json::to_string(&candidate).unwrap();
    for secret in ["be brief", "hello", "key-1", "read"] {
        assert!(!text.contains(secret), "{secret} leaked into {text}");
    }
}

#[test]
fn a_missing_foreign_corrupt_or_other_version_observation_is_reported_unusable_not_fatal() {
    let source = warmed();
    let mut other_version = source.snapshot();
    other_version.version += 1;
    let foreign = source.snapshot();
    let corrupt: Option<CacheObservationSnapshot> = {
        let mut deserializer = serde_json::Deserializer::from_str("{\"version\": \"bad\"}");
        providers_lenient(&mut deserializer)
    };
    assert!(corrupt.as_ref().unwrap().is_unusable());
    for (snapshot, run) in [
        (Some(other_version), "run"),
        (Some(foreign), "another-run"),
        (corrupt, "run"),
    ] {
        let restored = AgentCacheObservation::restore(snapshot.as_ref(), run, "boot-1", false);
        let diagnosis = send(&restored, &Wire::new().appended("next"));
        assert_eq!(diagnosis.outcome, O::Incomparable);
        assert_eq!(diagnosis.incomparable, [R::RestoredStateUnusable]);
    }
    let none = AgentCacheObservation::restore(None, "run", "boot-1", false);
    assert_eq!(
        send(&none, &Wire::new()).incomparable,
        [R::NoPreviousRequest]
    );
}

fn providers_lenient<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Option<CacheObservationSnapshot> {
    crate::cache_observation::deserialize_lenient(deserializer).unwrap()
}

#[test]
fn restart_evidence_without_a_saved_baseline_claims_nothing() {
    let snapshot = handle().snapshot();
    let restored = AgentCacheObservation::restore(Some(&snapshot), "run", "boot-2", true);
    let diagnosis = send(&restored, &Wire::new());
    assert_eq!(diagnosis.outcome, O::Incomparable);
    assert!(diagnosis.boundaries.is_empty());
}

#[tokio::test]
async fn the_started_and_reuse_events_carry_the_diagnosis_for_agent_requests_only() {
    let bus = Arc::new(EventBus::new(64));
    let mut receiver = bus.subscribe();
    let handle = warmed();
    let usage = Usage {
        input_tokens: 100,
        cache_read_tokens: 0,
        ..Usage::default()
    };
    let run = |purpose, handle: Option<&AgentCacheObservation>| {
        let bus = bus.clone();
        let wire = Wire::new().appended("next").json();
        let handle = handle.cloned();
        async move {
            let mut attempt = AttemptObserver::new(
                Some(bus),
                "p",
                Some("prof".into()),
                CHAT,
                "m1",
                false,
                Some(ObservationContext {
                    attempts: None,
                    turn: None,
                    run_id: "run".into(),
                    purpose,
                    cache_observation: handle,
                    reasoning_pin: None,
                }),
            )
            .with_cache_observation(&wire);
            attempt.emit_started();
            attempt.emit_completed(&usage, FinishReason::Stop);
        }
    };
    run(RequestPurpose::Agent, Some(&handle)).await;
    run(RequestPurpose::Compaction, Some(&handle)).await;
    let mut started = Vec::new();
    let mut reuse = Vec::new();
    while let Some(Ok(event)) = receiver.recv().now_or_never() {
        match event.kind {
            EventKind::Provider(ProviderEvent::RequestStarted {
                purpose,
                cache_input,
                ..
            }) => started.push((purpose, cache_input)),
            EventKind::Provider(ProviderEvent::CacheReuseObserved {
                purpose, diagnosis, ..
            }) => reuse.push((purpose, diagnosis)),
            _ => {}
        }
    }
    assert_eq!(started.len(), 2);
    assert_eq!(started[0].0, Some(RequestPurpose::Agent));
    assert_eq!(started[0].1.as_ref().unwrap().outcome, O::Stable);
    assert_eq!(started[1].0, Some(RequestPurpose::Compaction));
    assert!(started[1].1.is_none());
    assert_eq!(
        reuse[0].1.as_ref().unwrap().input,
        started[0].1.clone().unwrap()
    );
    assert!(reuse[1].1.is_none());
}

// Given: the context of a live request (with the run's handle) and the same context rebuilt
// after a restore (without one)
// Then: they are equal, so comparing contexts (the input-selection transition does) never
// depends on the observation, and the handle never reaches the serialized form
#[test]
fn a_live_context_and_a_restored_one_are_equal_whatever_the_handle() {
    let live = ObservationContext {
        attempts: None,
        turn: None,
        run_id: "run".into(),
        purpose: RequestPurpose::Agent,
        cache_observation: Some(handle()),
        reasoning_pin: None,
    };
    let restored = ObservationContext {
        cache_observation: None,
        reasoning_pin: None,
        ..live.clone()
    };
    assert_eq!(live, restored);
    assert_eq!(
        serde_json::to_value(&live).unwrap(),
        serde_json::to_value(&restored).unwrap()
    );
    let other_run = ObservationContext {
        run_id: "other".into(),
        ..live.clone()
    };
    assert_ne!(live, other_run);
}
