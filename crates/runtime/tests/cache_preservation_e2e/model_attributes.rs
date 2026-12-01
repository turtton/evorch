//! Per-candidate speed and Daybreak, observed on the Codex wire through the real routing
//! factory and HTTP client. A pass is decided by the requests the mock received and by the
//! pins the run saved, not by events alone.
//!
//! Provenance of the 403 shapes: **source (`rust-v0.171.0`), not observed.** The record in
//! `docs/codex-compatibility.md` says no real denial was captured for any version, so these
//! fixtures show how evorch reads those shapes, not what the subscription backend sends.
use super::*;
use base64::Engine as _;
use mock_openai::HttpFailure;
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
    let harness = harness_with_catalog(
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
    );
    harness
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
