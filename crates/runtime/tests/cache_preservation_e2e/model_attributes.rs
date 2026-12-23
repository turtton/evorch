//! Per-candidate speed and Daybreak, observed on the Codex wire through the real routing
//! factory and HTTP client. A pass is decided by the requests the mock received and by the
//! pins the run saved, not by events alone.
//!
//! Provenance of the 403 shapes: **source (`rust-v0.171.0`), not observed.** The record in
//! `docs/dev/codex-compatibility.md` says no real denial was captured for any version, so these
//! fixtures show how evorch reads those shapes, not what the subscription backend sends.
use super::*;
use base64::Engine as _;
use mock_openai::{HttpFailure, ReasoningItem};
use runtime::{AgentInvocationContext, ModelPreference, RoutePinRecord};

const CODE: &str = "access_program_not_enabled";

fn candidate(
    speed: config::ModelSpeed,
    daybreak: config::DaybreakAccess,
) -> config::RouteCandidateConfig {
    config::RouteCandidateConfig {
        profile: "local".into(),
        model: None,
        auto: false,
        speed,
        daybreak,
    }
}

fn plain() -> config::RouteCandidateConfig {
    candidate(config::ModelSpeed::Standard, config::DaybreakAccess::Off)
}

fn blue() -> config::RouteCandidateConfig {
    candidate(config::ModelSpeed::Standard, config::DaybreakAccess::Blue)
}

/// The catalog entry of an account whose model lists only Blue (no `standard`) and no tier.
/// Standard/off must still be sent as before, so this is also the X1 fixture.
fn blue_only_catalog() -> Value {
    json!({"service_tiers": [], "available_access_programs": {"cyber": ["daybreak_blue"]}})
}

fn harness_for(
    members: Vec<config::RouteCandidateConfig>,
    catalog: Value,
    script: Vec<ScriptedResponse>,
) -> Harness {
    harness_with_catalog(
        Wire::Codex,
        MODEL,
        Some(catalog),
        script,
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.5,
        |config| {
            config.routing.routes.insert("worker".into(), members);
        },
    )
}

/// Run store the chat turns need; keep the returned storage alive for the test.
fn with_store(mut harness: Harness) -> (Harness, storage::Storage) {
    let config = storage::StorageConfig {
        db_path: harness._directory.path().join("model-attributes.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    harness.runtime = harness
        .runtime
        .with_run_store(runtime::RunStore::open(&config, db.handle()).unwrap());
    (harness, db)
}

fn chat() -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}

/// Bodies of the generation requests in arrival order, whatever the mock answered.
fn posts(harness: &Harness) -> Vec<Value> {
    harness
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.method == "POST" && request.path == Wire::Codex.path())
        .map(|request| request.body)
        .collect()
}

fn pins(harness: &Harness, run: RunId) -> Vec<RoutePinRecord> {
    harness
        .fixed_model
        .as_ref()
        .expect("a Codex harness keeps its routed model")
        .route_pins(&run.to_string())
}

fn program_of(body: &Value) -> Option<&str> {
    body.get("access_programs")?.get("cyber")?.as_str()
}

fn service_unavailable() -> HttpFailure {
    HttpFailure {
        status: "503 Service Unavailable",
        headers: Vec::new(),
        body: json!({"error": {"message": "scripted outage"}}),
    }
}

fn forbidden(body: Value, headers: Vec<(String, String)>) -> HttpFailure {
    HttpFailure {
        status: "403 Forbidden",
        headers,
        body,
    }
}

fn header_code(code: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(json!({"error": {"code": code}}).to_string())
}

async fn first_turn(harness: &mut Harness, name: &str) -> (RunId, Vec<Event>) {
    let run = harness
        .runtime
        .delegate_chat(name, Role::Worker, "first turn".into(), chat())
        .unwrap();
    let events = through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await;
    (run, events)
}

async fn next_turn(harness: &mut Harness, run: RunId, text: &str) -> Vec<Event> {
    harness.runtime.send_message(run, text.into()).unwrap();
    through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await
}

async fn finish(harness: &Harness, run: RunId) {
    harness.runtime.cancel(run).unwrap();
    harness.runtime.wait(run).await.unwrap();
}

// Given: two members of one profile and slug, standard/off then standard/blue, and an outage
// on the first. The provider retries the member three times before the chain moves on.
// Then: Blue serves the turn and the next one, over one model ID, and the run is pinned to it.
#[tokio::test]
async fn a_503_moves_to_the_member_that_differs_only_in_its_attributes_and_stays_there() {
    let (mut harness, _db) = with_store(harness_for(
        vec![plain(), blue()],
        blue_only_catalog(),
        vec![text_response("blue one"), text_response("blue two")],
    ));
    harness.mock.fail_responses(0, 3, service_unavailable());
    let (run, _) = first_turn(&mut harness, "outage").await;
    next_turn(&mut harness, run, "second turn").await;
    let sent = posts(&harness);
    assert_eq!(sent.len(), 5, "three refused attempts, then Blue twice");
    assert!(
        sent[..3].iter().all(|body| program_of(body).is_none()),
        "standard/off asks for no program"
    );
    assert!(
        sent[3..]
            .iter()
            .all(|body| program_of(body) == Some("daybreak_blue"))
    );
    assert!(
        sent.iter().all(|body| body["model"] == MODEL),
        "the model ID never changes"
    );
    let pinned = pins(&harness, run);
    assert_eq!(pinned.len(), 1);
    assert_eq!(pinned[0].position, 1);
    assert_eq!(pinned[0].attributes.daybreak, config::DaybreakAccess::Blue);
    assert_eq!(pinned[0].model, MODEL);
    finish(&harness, run).await;
}

// The four ways a denial reaches evorch (source-derived, see the module comment).
fn denial_shapes() -> Vec<(&'static str, Option<HttpFailure>, Option<ScriptedResponse>)> {
    vec![
        (
            "detail.code",
            Some(forbidden(json!({"detail": {"code": CODE}}), Vec::new())),
            None,
        ),
        (
            "error.code",
            Some(forbidden(
                json!({"error": {"type": "invalid_request_error", "code": CODE, "message": "no"}}),
                Vec::new(),
            )),
            None,
        ),
        (
            "x-error-json header",
            Some(forbidden(
                json!({"message": "no"}),
                vec![("x-error-json".into(), header_code(CODE))],
            )),
            None,
        ),
        (
            "response.failed in the stream",
            None,
            Some(ScriptedResponse::failed_stream(
                "denied",
                MODEL,
                CODE,
                "not enabled",
            )),
        ),
    ]
}

// Given: Blue first, then standard/off, on one profile. Every denial shape must stop only
// the Blue member: the standard member of the same profile and slug is reached, and serves.
#[tokio::test]
async fn a_denied_blue_member_does_not_stop_the_standard_member_in_any_denial_shape() {
    for (shape, http, stream) in denial_shapes() {
        let script = stream
            .into_iter()
            .chain([text_response("served by standard")])
            .collect();
        let (mut harness, _db) = with_store(harness_for(
            vec![blue(), plain()],
            blue_only_catalog(),
            script,
        ));
        if let Some(failure) = http {
            harness.mock.fail_responses(0, 1, failure);
        }
        let (run, events) = first_turn(&mut harness, "denied").await;
        let sent = posts(&harness);
        assert_eq!(sent.len(), 2, "{shape}: Blue once, then standard");
        assert_eq!(program_of(&sent[0]), Some("daybreak_blue"), "{shape}");
        assert_eq!(program_of(&sent[1]), None, "{shape}");
        let pinned = pins(&harness, run);
        assert_eq!(pinned.len(), 1, "{shape}");
        assert_eq!(pinned[0].position, 1, "{shape}");
        assert!(pinned[0].attributes.is_default(), "{shape}");
        let stops: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Provider(ProviderEvent::CooldownStarted {
                    model, attributes, ..
                }) => Some((model.clone(), attributes.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            stops,
            [(Some(MODEL.to_owned()), Some("blue".to_owned()))],
            "{shape}: only the Blue member stops, never the profile"
        );
        finish(&harness, run).await;
    }
}

// Given: a 403 that is not the exact denial code, from the Blue member of a profile that also
// has a standard member. It is an ordinary authentication failure: the whole profile stops,
// so the standard member of the same profile is never tried and the run fails.
#[tokio::test]
async fn a_general_403_still_stops_the_whole_profile() {
    for body in [
        json!({"error": {"code": "account_deactivated", "message": "no"}}),
        json!({"error": {"code": "forbidden", "message": CODE}}),
        json!({"detail": {"code": format!("{CODE}_extra")}}),
    ] {
        let mut harness = harness_for(
            vec![blue(), plain()],
            blue_only_catalog(),
            vec![text_response("never served")],
        );
        harness
            .mock
            .fail_responses(0, 1, forbidden(body.clone(), Vec::new()));
        let run = harness
            .runtime
            .delegate_chat("general", Role::Worker, "first turn".into(), chat())
            .unwrap();
        let events = through_phase(&mut harness.receiver, run, AgentRunPhase::Error).await;
        assert_eq!(posts(&harness).len(), 1, "{body}: nothing else is sent");
        assert!(
            events.iter().any(|event| matches!(
                &event.kind,
                EventKind::Provider(ProviderEvent::CooldownStarted {
                    model: None,
                    failure: event_bus::ProviderFailureKind::Auth,
                    ..
                })
            )),
            "{body}: the profile cools down"
        );
        harness.runtime.wait(run).await.ok();
    }
}

fn explicit(daybreak: config::DaybreakAccess) -> ModelPreference {
    ModelPreference {
        profile: "local".into(),
        model: None,
        reasoning_effort: None,
        daybreak,
        speed: config::ModelSpeed::Standard,
    }
}

// Given: Blue selected explicitly and denied. An explicit choice is never moved by a fallback,
// so the call returns the error; yet the refusal is recorded first, as the Blue member's stop.
// When the same run goes back to Automatic, the standard member of the same profile and slug
// is reached: the refusal stopped that member, not the profile.
#[tokio::test]
async fn an_explicit_denied_blue_errors_and_automatic_then_reaches_the_standard_member() {
    let harness = harness_for(
        vec![blue(), plain()],
        blue_only_catalog(),
        vec![text_response("served after automatic")],
    );
    harness.mock.fail_responses(
        0,
        1,
        forbidden(json!({"detail": {"code": CODE}}), Vec::new()),
    );
    let model = harness.fixed_model.clone().expect("routed Codex model");
    let invocation = |preference| AgentInvocationContext {
        run_id: "explicit-run".into(),
        model_preference: preference,
        ..Default::default()
    };
    let user = [providers::Message {
        role: providers::Role::User,
        content: vec![providers::ContentBlock::Text {
            text: "hello".into(),
        }],
    }];
    let denied = model
        .complete(
            &invocation(Some(explicit(config::DaybreakAccess::Blue))),
            Role::Worker,
            &user,
            &[],
        )
        .await
        .expect_err("an explicit selection is not moved by a fallback");
    assert!(denied.to_string().contains(CODE), "{denied}");
    assert_eq!(
        posts(&harness).len(),
        1,
        "no automatic switch for an explicit choice"
    );
    model
        .complete(&invocation(None), Role::Worker, &user, &[])
        .await
        .expect("Automatic reaches the standard member");
    let sent = posts(&harness);
    assert_eq!(sent.len(), 2);
    assert_eq!(program_of(&sent[0]), Some("daybreak_blue"));
    assert_eq!(program_of(&sent[1]), None);
    assert!(sent.iter().all(|body| body["model"] == MODEL));
}

fn user_message() -> [providers::Message; 1] {
    [providers::Message {
        role: providers::Role::User,
        content: vec![providers::ContentBlock::Text {
            text: "hello".into(),
        }],
    }]
}

async fn complete_once(
    harness: &Harness,
    run_id: &str,
    preference: Option<ModelPreference>,
) -> Result<providers::ChatResponse, runtime::RuntimeError> {
    let invocation = AgentInvocationContext {
        run_id: run_id.into(),
        model_preference: preference,
        ..Default::default()
    };
    harness
        .fixed_model
        .as_ref()
        .expect("routed Codex model")
        .complete(&invocation, Role::Worker, &user_message(), &[])
        .await
}

// Given: standard/off, whatever the catalog advertises. Standard and off are never judged
// by the catalog, so the body is the one a build without attributes sent: neither
// `service_tier` nor `access_programs` appears, even as a key. The three catalogs are an
// account that lists only Blue with no tier (the case a "needs a `standard` advertisement"
// check would refuse), one that advertises everything, and one with no capability data.
#[tokio::test]
async fn standard_and_off_send_the_legacy_body_whatever_the_catalog_advertises() {
    let catalogs = [
        blue_only_catalog(),
        json!({"service_tiers": [{"id": "priority"}, {"id": "ultrafast"}],
            "available_access_programs": {"cyber": ["standard", "daybreak_blue", "daybreak_red"]}}),
        json!({}),
    ];
    let mut bodies = Vec::new();
    for catalog in catalogs {
        let harness = harness_for(vec![plain()], catalog, vec![text_response("answer")]);
        complete_once(&harness, "x1", None)
            .await
            .expect("standard/off is always sendable");
        let sent = posts(&harness);
        assert_eq!(sent.len(), 1);
        for key in ["service_tier", "access_programs"] {
            assert!(sent[0].get(key).is_none(), "{key} must not be a key at all");
        }
        bodies.push(sent[0].clone());
    }
    assert_eq!(bodies[0], bodies[1]);
    assert_eq!(bodies[0], bodies[2]);
}

enum Outcome {
    /// Sent as asked: the wire carries this `service_tier` and `access_programs.cyber`.
    Sent(Option<&'static str>, Option<&'static str>),
    /// The catalog rules the candidate out: no inference request for it at all.
    Skipped,
}

// Supported, unsupported and unknown, per axis and combined. Unsupported means the catalog was
// read completely and lacks the value (an empty tier list counts); unknown means it says
// nothing usable. Unknown is sent as asked; unsupported never reaches the network.
#[tokio::test]
async fn catalog_support_decides_whether_a_candidate_is_sent_at_all() {
    use config::{DaybreakAccess as D, ModelSpeed as S};
    let cases: Vec<(&str, Value, S, D, Outcome)> = vec![
        (
            "fast, empty tier list",
            json!({"service_tiers": []}),
            S::Fast,
            D::Off,
            Outcome::Skipped,
        ),
        (
            "fast, listed",
            json!({"service_tiers": [{"id": "priority"}]}),
            S::Fast,
            D::Off,
            Outcome::Sent(Some("priority"), None),
        ),
        (
            "fast, tiers absent",
            json!({}),
            S::Fast,
            D::Off,
            Outcome::Sent(Some("priority"), None),
        ),
        (
            "ultrafast, only priority listed",
            json!({"service_tiers": [{"id": "priority"}]}),
            S::Ultrafast,
            D::Off,
            Outcome::Skipped,
        ),
        (
            "ultrafast, listed",
            json!({"service_tiers": [{"id": "ultrafast"}]}),
            S::Ultrafast,
            D::Off,
            Outcome::Sent(Some("ultrafast"), None),
        ),
        (
            "blue, only standard listed",
            json!({"available_access_programs": {"cyber": ["standard"]}}),
            S::Standard,
            D::Blue,
            Outcome::Skipped,
        ),
        (
            "blue, listed",
            json!({"available_access_programs": {"cyber": ["daybreak_blue"]}}),
            S::Standard,
            D::Blue,
            Outcome::Sent(None, Some("daybreak_blue")),
        ),
        (
            "blue, programs absent",
            json!({}),
            S::Standard,
            D::Blue,
            Outcome::Sent(None, Some("daybreak_blue")),
        ),
        (
            "blue, empty list is unknown",
            json!({"available_access_programs": {"cyber": []}}),
            S::Standard,
            D::Blue,
            Outcome::Sent(None, Some("daybreak_blue")),
        ),
        (
            "red, only blue listed",
            json!({"available_access_programs": {"cyber": ["daybreak_blue"]}}),
            S::Standard,
            D::Red,
            Outcome::Skipped,
        ),
        (
            "red, listed",
            json!({"available_access_programs": {"cyber": ["daybreak_red"]}}),
            S::Standard,
            D::Red,
            Outcome::Sent(None, Some("daybreak_red")),
        ),
        (
            "fast+blue, tier missing from a complete list",
            json!({"service_tiers": [], "available_access_programs": {"cyber": ["daybreak_blue"]}}),
            S::Fast,
            D::Blue,
            Outcome::Skipped,
        ),
        (
            "fast+blue, program missing from a complete list",
            json!({"service_tiers": [{"id": "priority"}], "available_access_programs": {"cyber": ["standard"]}}),
            S::Fast,
            D::Blue,
            Outcome::Skipped,
        ),
        (
            "fast+blue, both listed",
            json!({"service_tiers": [{"id": "priority"}], "available_access_programs": {"cyber": ["daybreak_blue"]}}),
            S::Fast,
            D::Blue,
            Outcome::Sent(Some("priority"), Some("daybreak_blue")),
        ),
        (
            "fast+blue, one listed and one unknown",
            json!({"service_tiers": [{"id": "priority"}]}),
            S::Fast,
            D::Blue,
            Outcome::Sent(Some("priority"), Some("daybreak_blue")),
        ),
    ];
    for (name, catalog, speed, daybreak, outcome) in cases {
        let member = candidate(speed, daybreak);
        // In a chain a ruled-out candidate is passed over without an HTTP request.
        let chain = harness_for(
            vec![member.clone(), plain()],
            catalog.clone(),
            vec![text_response("answer")],
        );
        complete_once(&chain, "matrix", None).await.expect(name);
        let sent = posts(&chain);
        assert_eq!(sent.len(), 1, "{name}");
        let pinned = chain.fixed_model.as_ref().unwrap().route_pins("matrix");
        let position = pinned.first().map(|pin| pin.position);
        match outcome {
            Outcome::Sent(tier, program) => {
                assert_eq!(position, Some(0), "{name}");
                assert_eq!(
                    sent[0].get("service_tier").and_then(Value::as_str),
                    tier,
                    "{name}"
                );
                assert_eq!(program_of(&sent[0]), program, "{name}");
            }
            Outcome::Skipped => {
                assert_eq!(position, Some(1), "{name}: the chain moved on");
                assert!(sent[0].get("service_tier").is_none(), "{name}");
                assert!(
                    program_of(&sent[0]).is_none(),
                    "{name}: served by the plain member"
                );
                // Alone, or chosen explicitly, it fails with a reason and still sends nothing.
                let alone = harness_for(vec![member], catalog, vec![text_response("never")]);
                let error = complete_once(&alone, "matrix-alone", None)
                    .await
                    .expect_err(name);
                assert!(!error.to_string().is_empty(), "{name}");
                assert!(posts(&alone).is_empty(), "{name}: no inference request");
            }
        }
    }
}

fn usage_of(events: &[Event], run: RunId) -> Vec<(u64, u64)> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                run_id: Some(id),
                input_tokens,
                cache_read_tokens,
                ..
            }) if id == &run.to_string() => Some((*input_tokens, *cache_read_tokens)),
            _ => None,
        })
        .collect()
}

/// The keys that make up a request's cache identity besides its history.
const SETTINGS: [&str; 8] = [
    "instructions",
    "model",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "include",
    "prompt_cache_key",
];

fn assert_same_settings(left: &Value, right: &Value, what: &str) {
    for key in SETTINGS {
        assert_eq!(left.get(key), right.get(key), "{what}: {key}");
    }
}

// Given: one Blue member and no switch. Consecutive turns keep every setting, the tool schemas
// and order, the affinity key and the Blue program, and the second turn reuses the first's
// prefix in the input-derived cache.
#[tokio::test]
async fn consecutive_turns_on_one_attribute_keep_settings_prefix_and_affinity() {
    let (mut harness, _db) = with_store(harness_for(
        vec![blue()],
        blue_only_catalog(),
        vec![text_response("one"), text_response("two")],
    ));
    let (run, mut events) = first_turn(&mut harness, "steady").await;
    events.extend(next_turn(&mut harness, run, "second").await);
    let sent = posts(&harness);
    assert_eq!(sent.len(), 2);
    assert_same_settings(&sent[0], &sent[1], "steady turns");
    assert_eq!(sent[0]["access_programs"], sent[1]["access_programs"]);
    assert_eq!(program_of(&sent[1]), Some("daybreak_blue"));
    assert_append_only(Wire::Codex.protocol(), &sent[0], &sent[1]).unwrap();
    let usage = usage_of(&events, run);
    assert_eq!(usage.len(), 2);
    assert!(usage[0].1 == 0 && usage[0].0 > 0, "{usage:?}");
    assert!(usage[1].1 >= usage[0].0, "the prefix is reused: {usage:?}");
    assert!(!events.iter().any(|event| matches!(
        &event.kind,
        EventKind::Provider(ProviderEvent::FallbackTriggered { .. })
    )));
    finish(&harness, run).await;
}

// Given: a run that used standard/off, then an outage that moves it to the Blue member of the
// same profile and slug. The move is the one cache boundary: the Blue request carries the same
// history, settings and affinity key (only the program differs) and the cache does not reuse
// the standard member's prefix. The next turn on Blue is append-only and reuses the Blue prefix.
#[tokio::test]
async fn moving_to_another_attribute_crosses_the_cache_boundary_once() {
    let (mut harness, _db) = with_store(harness_for(
        vec![plain(), blue()],
        blue_only_catalog(),
        vec![
            text_response("one"),
            text_response("two"),
            text_response("three"),
        ],
    ));
    let (run, mut events) = first_turn(&mut harness, "boundary").await;
    harness.mock.fail_responses(0, 3, service_unavailable());
    events.extend(next_turn(&mut harness, run, "second").await);
    events.extend(next_turn(&mut harness, run, "third").await);
    let sent = posts(&harness);
    assert_eq!(sent.len(), 6, "one standard turn, 3 refused, 2 Blue turns");
    let (standard_turn, refused, blue_first, blue_next) = (&sent[0], &sent[3], &sent[4], &sent[5]);
    assert_eq!(program_of(refused), None);
    assert_eq!(program_of(blue_first), Some("daybreak_blue"));
    assert_eq!(program_of(blue_next), Some("daybreak_blue"));
    let mut without_program = blue_first.clone();
    without_program
        .as_object_mut()
        .unwrap()
        .remove("access_programs");
    assert_eq!(
        &without_program, refused,
        "only the program differs at the boundary"
    );
    assert_same_settings(standard_turn, blue_first, "across the boundary");
    assert_append_only(Wire::Codex.protocol(), blue_first, blue_next).unwrap();
    assert_same_settings(blue_first, blue_next, "after the boundary");
    let usage = usage_of(&events, run);
    assert_eq!(usage.len(), 3, "{usage:?}");
    assert!(usage[0].1 == 0, "{usage:?}");
    assert!(
        usage[1].1 < usage[0].0,
        "the standard member's prefix is not reused across the boundary: {usage:?}"
    );
    assert!(
        usage[2].1 >= usage[1].0,
        "the next turn reuses the new prefix: {usage:?}"
    );
    let fallbacks = events
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                EventKind::Provider(ProviderEvent::FallbackTriggered { .. })
            )
        })
        .count();
    assert_eq!(fallbacks, 1);
    // Provider, profile and model are the same on both sides of the move, so only the full
    // member identity (speed, Daybreak) can tell the first Blue request is the role-chain
    // boundary: it is explained with the program that changed, the next one is ordinary.
    let diagnoses: Vec<_> = support::agent_diagnoses(&events)
        .into_iter()
        .map(|diagnosis| diagnosis.expect("every Agent request is diagnosed"))
        .collect();
    assert_eq!(diagnoses.len(), 6, "{diagnoses:?}");
    for retried in &diagnoses[1..4] {
        assert_eq!(retried.outcome, event_bus::CacheInputOutcome::Stable);
    }
    let moved = &diagnoses[4];
    assert_eq!(
        moved.outcome,
        event_bus::CacheInputOutcome::Expected,
        "{moved:?}"
    );
    assert_eq!(moved.boundaries, [event_bus::CacheBoundary::RoleChain]);
    assert_eq!(
        moved.changed,
        [event_bus::CacheInputComponent::ModelSettings]
    );
    assert_eq!(diagnoses[5].outcome, event_bus::CacheInputOutcome::Stable);
    finish(&harness, run).await;
}

/// Rewrites what a build before the attributes saved for a standard/off run: the System
/// preset snapshot names every member as the two-element `[profile, model]`. Returns how many
/// keys were rewritten, so a test can tell the rewrite did something.
fn age_model_system(db_path: &std::path::Path, run: RunId) -> usize {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    let json: String = conn
        .query_row(
            "SELECT CAST(config_json AS TEXT) FROM run_contexts WHERE run_id = ?1",
            [run.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let mut descriptor: Value = serde_json::from_str(&json).unwrap();
    let system = descriptor
        .get_mut("model_system")
        .expect("a Codex chat saves its System preset snapshot");
    let mut aged = 0;
    let mut legacy = |key: &mut Value| {
        if key.is_null() {
            return;
        }
        assert!(
            key.get("attributes").is_none(),
            "only standard/off members can be aged: {key}"
        );
        *key = json!([key["profile"], key["model"]]);
        aged += 1;
    };
    legacy(&mut system["applied"]);
    legacy(&mut system["e1_destination"]);
    for member in system["table"]["members"].as_array_mut().unwrap() {
        legacy(&mut member[0]);
    }
    let aged_json = descriptor.to_string();
    let changed = conn
        .execute(
            "UPDATE run_contexts SET config_json = ?2, config_len = ?3 WHERE run_id = ?1",
            rusqlite::params![run.to_string(), aged_json, aged_json.len()],
        )
        .unwrap();
    assert_eq!(changed, 1);
    aged
}

/// The process a restart moves to: a new runtime and routed model over the same mock backend,
/// credentials and run database, with the routes the harness was configured with.
fn restarted_process(
    harness: &Harness,
    db: &storage::Storage,
    members: Vec<config::RouteCandidateConfig>,
) -> (AgentRuntime, EventReceiver, Arc<dyn runtime::AgentModel>) {
    let directory = harness._directory.path();
    let mut settings = Config::load(&LoadOptions {
        project_dir: Some(directory.into()),
        user_config_dir: Some(directory.join(config::PROJECT_CONFIG_DIR)),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    settings.routing.routes.insert("worker".into(), members);
    let bus = Arc::new(EventBus::new(1024));
    let receiver = bus.subscribe();
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(Arc::new(BulkRead)).unwrap();
    let credentials = Arc::new(FileCredentialStore::open(directory.join("credentials")).unwrap());
    let catalog_cache = Arc::new(providers::CodexCatalogCache::new());
    let model = codex_model_with_cache(
        &settings,
        &credentials,
        &bus,
        &harness.mock.codex_base_url(),
        catalog_cache.clone(),
    );
    let storage_config = storage::StorageConfig {
        db_path: directory.join("model-attributes.db"),
        ..Default::default()
    };
    let runtime = runtime::compose_runtime_with_catalog_cache(
        RuntimeComposition {
            model_catalog_dir: Some(test_support::model_catalog_dir()),
            user_config_dir: Some(directory.join("empty-user-config")),
            config: &settings,
            bus,
            executor: Arc::new(executor),
            credential_store: credentials,
            env: Arc::new(MapEnv::default()),
            model_source: ModelSource::Fixed(model.clone()),
            workspace: None,
        },
        catalog_cache,
    )
    .unwrap()
    .runtime
    .with_sequential_run_ids()
    .with_system_prompts(contract_prompts())
    .with_compaction(settings.compaction.clone())
    .with_run_store(runtime::RunStore::open(&storage_config, db.handle()).unwrap());
    (runtime, receiver, model)
}

// Given: a standard/off run that the previous build sent and saved, with a reasoning item
// the backend encrypted, then a restart into this build. The previous build's wire is the first
// request recorded below (standard/off sends the same body in both builds, see the X1 test) and
// its saved snapshot is rewritten to the old form: two-element member keys.
// Then: the build update alone is no cache boundary. The new process's request carries the
// previous request's history as its prefix with the encrypted reasoning kept, the same
// settings, tools and affinity key, and the same pins; it does not fall back, and the cache
// reuses the saved prefix.
#[tokio::test]
async fn a_run_saved_before_the_attributes_resumes_without_a_cache_boundary() {
    let reasoned_answer = ScriptedResponse::text_stream("reply", MODEL, ["one"])
        .with_text_output_index(1)
        .with_reasoning(ReasoningItem::new(0, "rs-before", "enc:rs-before:final"));
    let (mut harness, db) = with_store(harness_for(
        vec![plain()],
        blue_only_catalog(),
        vec![reasoned_answer, text_response("two")],
    ));
    let (run, previous_events) = first_turn(&mut harness, "legacy").await;
    let pins_before = pins(&harness, run);
    harness.runtime.cancel(run).unwrap();
    through_phase(&mut harness.receiver, run, AgentRunPhase::Error).await;
    harness.runtime.wait(run).await.unwrap();
    let aged = age_model_system(&harness._directory.path().join("model-attributes.db"), run);
    assert!(aged > 0, "the saved snapshot must have held member keys");

    let (restarted, mut receiver, model) = restarted_process(&harness, &db, vec![plain()]);
    assert_eq!(restarted.resume_chat(run, chat()).unwrap(), run);
    through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;
    assert_eq!(model.route_pins(&run.to_string()), pins_before);
    restarted
        .send_message(run, "after the build update".into())
        .unwrap();
    let events = through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;

    let sent = posts(&harness);
    assert_eq!(sent.len(), 2);
    let (previous, resumed) = (&sent[0], &sent[1]);
    assert!(previous.get("service_tier").is_none() && program_of(previous).is_none());
    assert!(resumed.get("service_tier").is_none() && program_of(resumed).is_none());
    assert_same_settings(previous, resumed, "across the restart");
    assert_append_only(Wire::Codex.protocol(), previous, resumed).unwrap();
    let reasoning_kept = resumed["input"].as_array().unwrap().iter().any(|item| {
        item["type"] == "reasoning" && item["encrypted_content"] == "enc:rs-before:final"
    });
    assert!(
        reasoning_kept,
        "the encrypted reasoning stays in the prefix"
    );
    let before = usage_of(&previous_events, run);
    let after = usage_of(&events, run);
    assert_eq!((before.len(), after.len()), (1, 1), "{before:?} {after:?}");
    assert!(
        after[0].1 >= before[0].0,
        "the restarted run reuses the saved prefix: {before:?} {after:?}"
    );
    assert!(!events.iter().any(|event| matches!(
        &event.kind,
        EventKind::Provider(ProviderEvent::FallbackTriggered { .. })
    )));
    restarted.cancel(run).unwrap();
    restarted.wait(run).await.unwrap();
}

// Given: the adapters other than Codex that carry a service tier (the official Responses API
// and Chat Completions). A fast member is sent as `service_tier = "priority"` over the same
// model ID, and a standard member sends no tier. Neither carries Daybreak: `access_programs`
// is a Codex field and must not leak into another dialect.
#[tokio::test]
async fn fast_reaches_the_other_dialects_as_a_priority_tier_and_never_as_a_program() {
    for wire in [Wire::Responses, Wire::ChatCompletions] {
        for (speed, tier) in [
            (config::ModelSpeed::Fast, Some("priority")),
            (config::ModelSpeed::Standard, None),
        ] {
            let member = candidate(speed, config::DaybreakAccess::Off);
            let (mut harness, _db) = with_store(harness_with_catalog(
                wire,
                MODEL,
                None,
                vec![text_response("answer")],
                1_000_000,
                Arc::new(BulkRead),
                Vec::new(),
                None,
                0.5,
                |config| {
                    config.routing.routes.insert("worker".into(), vec![member]);
                },
            ));
            let (run, _) = first_turn(&mut harness, "other-dialect").await;
            let bodies: Vec<Value> = harness
                .mock
                .recorded_requests()
                .into_iter()
                .filter(|request| request.method == "POST" && request.path == wire.path())
                .map(|request| request.body)
                .collect();
            assert_eq!(bodies.len(), 1);
            assert_eq!(bodies[0]["model"], MODEL);
            assert_eq!(
                bodies[0].get("service_tier").and_then(Value::as_str),
                tier,
                "{speed:?}"
            );
            assert!(bodies[0].get("access_programs").is_none());
            finish(&harness, run).await;
        }
    }
}

async fn compact_once(harness: &Harness) -> Result<Option<providers::CompactionResult>, String> {
    let invocation = AgentInvocationContext {
        run_id: "compaction-run".into(),
        purpose: event_bus::RequestPurpose::Compaction,
        ..Default::default()
    };
    harness
        .fixed_model
        .as_ref()
        .expect("routed Codex model")
        .compact_context(&invocation, Role::Worker, &user_message(), &[], &[])
        .await
        .map_err(|error| error.to_string())
}

// Given: members the account's catalog rules out (a tier missing from a complete list, a
// program missing from a complete list). The official compaction is judged like an ordinary
// generation, before any scope resolution: no request reaches the backend, and the reason is
// returned for the summarizer path. A member the catalog lists is sent, so the judgement is
// what held the others back.
#[tokio::test]
async fn an_official_compaction_of_an_unsupported_member_sends_nothing() {
    use config::{DaybreakAccess as D, ModelSpeed as S};
    let cases = [
        (json!({"service_tiers": []}), S::Fast, D::Off, false),
        (
            json!({"service_tiers": [{"id": "priority"}]}),
            S::Ultrafast,
            D::Off,
            false,
        ),
        (
            json!({"available_access_programs": {"cyber": ["standard"]}}),
            S::Standard,
            D::Blue,
            false,
        ),
        (
            json!({"service_tiers": [{"id": "priority"}]}),
            S::Fast,
            D::Off,
            true,
        ),
        (
            json!({"available_access_programs": {"cyber": ["daybreak_blue"]}}),
            S::Standard,
            D::Blue,
            true,
        ),
    ];
    for (catalog, speed, daybreak, listed) in cases {
        let harness = harness_for(
            vec![candidate(speed, daybreak)],
            catalog.clone(),
            vec![text_response("not a compaction")],
        );
        let outcome = compact_once(&harness).await;
        let label = format!("{catalog} {speed:?} {daybreak:?}");
        if listed {
            assert_eq!(posts(&harness).len(), 1, "{label}: a listed member is sent");
        } else {
            let reason = outcome.expect_err(&label);
            assert!(reason.contains("unsupported"), "{label}: {reason}");
            assert!(posts(&harness).is_empty(), "{label}: no request is sent");
        }
    }
}

// Given: Blue first, then standard/off, and an official compaction that the backend refuses
// with the exact denial code (in each shape). The compaction itself fails and goes to the
// summarizer as before; the refusal also stops the Blue member for the run, so the next
// compaction of the same run goes to the standard member without trying Blue again.
// A 403 that is not the exact code stops nothing.
#[tokio::test]
async fn a_denied_official_compaction_stops_only_the_blue_member() {
    for (shape, http, stream) in denial_shapes() {
        let script = stream
            .into_iter()
            .chain([text_response("served by standard")])
            .collect();
        let harness = harness_for(vec![blue(), plain()], blue_only_catalog(), script);
        if let Some(failure) = http {
            harness.mock.fail_responses(0, 1, failure);
        }
        compact_once(&harness).await.expect_err(shape);
        let _ = compact_once(&harness).await;
        let sent = posts(&harness);
        assert_eq!(sent.len(), 2, "{shape}: the compaction, then standard");
        assert_eq!(program_of(&sent[0]), Some("daybreak_blue"), "{shape}");
        assert_eq!(
            program_of(&sent[1]),
            None,
            "{shape}: Blue is not tried again"
        );
    }

    let harness = harness_for(
        vec![blue(), plain()],
        blue_only_catalog(),
        vec![text_response("still Blue")],
    );
    harness.mock.fail_responses(
        0,
        1,
        forbidden(
            json!({"error": {"code": "account_deactivated"}}),
            Vec::new(),
        ),
    );
    compact_once(&harness).await.expect_err("a general 403");
    let _ = compact_once(&harness).await;
    let sent = posts(&harness);
    assert_eq!(program_of(&sent[1]), Some("daybreak_blue"));
}

fn provider_unavailable(events: &[Event]) -> Vec<&event_bus::DiagnosticEvent> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Diagnostic(diagnostic)
                if diagnostic.code == event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE =>
            {
                Some(diagnostic)
            }
            _ => None,
        })
        .collect()
}

// Given: no provider limit, and a new run whose first member (Blue) the catalog rules out while
// the second member (standard/off) is usable. The ruled-out member is the one the resolver picks
// first, so the run is built for it and the refusal is only found when the first request is
// prepared.
// Then: from the very start of the run the refusal is reported (one PROVIDER_UNAVAILABLE
// warning that names the Blue member and says why), one FallbackTriggered moves the run to the
// standard member, the first wire request is that member's (the Blue member gets no HTTP), and
// the run is pinned to the standard member. Whatever the provider-capacity feature adds, a run
// whose first member is the ruled-out one must keep exactly this shape.
#[tokio::test]
async fn a_first_member_the_catalog_rules_out_is_diagnosed_and_passed_over_from_the_run_start() {
    let (mut harness, _db) = with_store(harness_for(
        vec![blue(), plain()],
        json!({"available_access_programs": {"cyber": ["standard"]}}),
        vec![text_response("answer")],
    ));
    let (run, events) = first_turn(&mut harness, "ruled-out-first").await;

    let sent = posts(&harness);
    assert_eq!(sent.len(), 1, "only the standard member is sent anything");
    assert_eq!(program_of(&sent[0]), None);
    assert!(sent[0].get("service_tier").is_none());
    assert_eq!(sent[0]["model"], MODEL);
    let tool_names: Vec<&str> = sent[0]["tools"]
        .as_array()
        .expect("the first request carries the tool catalog")
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    assert!(!tool_names.is_empty(), "the worker's tools are offered");

    let diagnostics = provider_unavailable(&events);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(
        diagnostics[0].severity,
        event_bus::DiagnosticSeverity::Warning
    );
    assert_eq!(diagnostics[0].source, "runtime::compose");
    assert_eq!(
        diagnostics[0].run_id.as_deref(),
        Some(run.to_string().as_str())
    );
    assert!(
        diagnostics[0].detail.contains("profile=local")
            && diagnostics[0].detail.contains("unsupported:"),
        "{}",
        diagnostics[0].detail
    );

    let fallbacks: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::FallbackTriggered {
                from_attributes,
                to_attributes,
                detail,
                ..
            }) => Some((
                from_attributes.clone(),
                to_attributes.clone(),
                detail.clone(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(fallbacks.len(), 1, "{fallbacks:?}");
    assert!(fallbacks[0].0.is_some(), "the move leaves the Blue member");
    assert_eq!(fallbacks[0].1, None, "the move lands on standard/off");
    // The refusal is shown with the move: in the event and in the transcript row it becomes.
    let reason = fallbacks[0]
        .2
        .as_deref()
        .expect("the fallback carries its reason");
    assert!(
        reason.starts_with("unsupported: ") && reason.contains("does not list `daybreak_blue`"),
        "{reason}"
    );
    let row = events
        .iter()
        .find_map(|event| match &event.kind {
            kind @ EventKind::Provider(ProviderEvent::FallbackTriggered { .. }) => {
                storage::history::rows::committed(kind, false, None)
            }
            _ => None,
        })
        .expect("the fallback is a transcript row");
    let row: String = row.parts.into_iter().map(|(text, _)| text).collect();
    assert!(row.contains("does not list `daybreak_blue`"), "{row}");

    let pinned = pins(&harness, run);
    assert_eq!(pinned.len(), 1);
    assert_eq!(pinned[0].position, 1);
    assert_eq!(pinned[0].attributes.daybreak, config::DaybreakAccess::Off);
    finish(&harness, run).await;
}
