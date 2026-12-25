//! A role-chain member whose client refuses the run's model or generation settings before
//! anything is sent is passed over to the next member, with the refusal shown; a failure after
//! the send never is. The preparation of a turn does not pass over: it names the refusal.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};

use event_bus::{DiagnosticSeverity, EventKind, ProviderEvent, ProviderFailureKind};
use providers::sdk_boundary::{BoundaryFact, SdkBoundary};

use super::fallback::fixture;
use super::sdk_recovery::{cool_down, invocation, on_sdk, work};
use super::setup_required::fixture as sdk_fixture;
use super::*;

const REFUSAL: &str = "a temperature cannot be honoured";

type Refuses = Box<dyn Fn(&ChatRequest) -> Option<String> + Send + Sync>;

/// A client that says what it refuses before a send, and records everything it is asked.
pub(super) struct RefusingClient {
    refuses: Refuses,
    replies: Mutex<VecDeque<Result<ChatResponse, ProviderError>>>,
    sent: Mutex<Vec<ChatRequest>>,
    probed: Mutex<Vec<ChatRequest>>,
    scopes: AtomicUsize,
    grounded: AtomicUsize,
    set_up: Option<String>,
    hosted: bool,
}

impl RefusingClient {
    pub(super) fn build(
        refuses: impl Fn(&ChatRequest) -> Option<String> + Send + Sync + 'static,
        replies: Vec<Result<ChatResponse, ProviderError>>,
        set_up: Option<&str>,
        hosted: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            refuses: Box::new(refuses),
            replies: Mutex::new(replies.into()),
            sent: Mutex::default(),
            probed: Mutex::default(),
            scopes: AtomicUsize::new(0),
            grounded: AtomicUsize::new(0),
            set_up: set_up.map(str::to_owned),
            hosted,
        })
    }

    pub(super) fn sent(&self) -> usize {
        self.sent.lock().unwrap().len()
    }

    pub(super) fn untouched(&self) -> bool {
        self.sent() == 0 && self.scopes.load(Ordering::SeqCst) == 0
    }
}

/// Refuses whatever carries a temperature (the worker's settings do).
fn refusing(reason: &'static str) -> Arc<RefusingClient> {
    RefusingClient::build(
        move |request| request.temperature.map(|_| reason.to_owned()),
        vec![],
        None,
        false,
    )
}

pub(super) fn accepting(replies: Vec<Result<ChatResponse, ProviderError>>) -> Arc<RefusingClient> {
    RefusingClient::build(|_| None, replies, None, false)
}

#[async_trait]
impl ProviderClient for RefusingClient {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: false,
            tool_use: true,
            reasoning: false,
        }
    }

    async fn supports_tool_choice_none(&self, _request: &ChatRequest) -> bool {
        true
    }

    fn generation_refusal(&self, request: &ChatRequest) -> Option<String> {
        self.probed.lock().unwrap().push(request.clone());
        (self.refuses)(request)
    }

    fn setup_readiness(&self) -> Result<(), providers::SetupProblem> {
        self.set_up
            .clone()
            .map_or(Ok(()), |reason| Err(providers::SetupProblem { reason }))
    }

    async fn resolve_responses_scope(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
    ) -> Result<Option<providers::ResolvedResponsesScope>, ProviderError> {
        self.scopes.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }

    async fn send(
        &self,
        _auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        self.sent.lock().unwrap().push(request.clone());
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(response()))
    }

    async fn stream(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        Err(ProviderError::Request("stream unsupported".to_string()))
    }

    fn summary_boundary_host(&self) -> Option<&dyn providers::SummaryBoundaryHost> {
        self.hosted
            .then_some(self as &dyn providers::SummaryBoundaryHost)
    }
}

#[async_trait]
impl providers::SummaryBoundaryHost for RefusingClient {
    async fn stage_summary_boundary(
        &self,
        _: &ChatRequest,
        _: &[Message],
        _: &SdkBoundary,
    ) -> Result<providers::provider::claude_agent_sdk::StagedCandidate, ProviderError> {
        unreachable!("nothing is staged here")
    }

    async fn stage_summary_boundary_over_open_batch(
        &self,
        _: &ChatRequest,
        _: &[Message],
        _: &SdkBoundary,
    ) -> Result<providers::provider::claude_agent_sdk::StagedCandidate, ProviderError> {
        unreachable!("nothing is staged here")
    }

    async fn member_summary_grounded(
        &self,
        _: &ChatRequest,
        _: &[Message],
        _: &SdkBoundary,
    ) -> Result<bool, ProviderError> {
        self.grounded.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}

pub(super) fn install(model: &mut RoutedModel, profile: &str, client: &Arc<RefusingClient>) {
    let provider = model.providers.get_mut(profile).unwrap();
    let client: Arc<dyn ProviderClient> = client.clone();
    if let Some(subscription) = provider.subscription.as_mut() {
        subscription.sdk = Arc::clone(&client);
    }
    provider.client = client;
}

pub(super) fn pin(position: usize) -> crate::RoutePinRecord {
    crate::RoutePinRecord {
        chain: "worker".into(),
        position,
        profile: format!("profile-{position}"),
        model: format!("model-{position}"),
        attributes: Default::default(),
    }
}

pub(super) fn switch_to(index: usize, last_failure: Option<&str>) -> RuntimeError {
    RuntimeError::ModelSwitch {
        member: Some(Box::new(routing::member_key(
            &format!("profile-{index}"),
            &format!("model-{index}"),
            Default::default(),
        ))),
        selected: format!("profile-{index}/model-{index}"),
        resummarize: false,
        last_failure: last_failure.map(str::to_owned),
    }
}

pub(super) async fn send(model: &RoutedModel, run: &str) -> Result<ChatResponse, RuntimeError> {
    model
        .complete(&invocation(run), Role::Worker, &work(), &[])
        .await
}

pub(super) fn reason_of(result: Result<ChatResponse, RuntimeError>) -> String {
    match result {
        Err(RuntimeError::Model { reason }) => reason,
        other => panic!("a model error was expected: {other:?}"),
    }
}

/// What the run's events say of the fallbacks and the diagnostics.
#[derive(Default)]
pub(super) struct Observed {
    pub(super) fallbacks: Vec<(String, String, ProviderFailureKind, Option<String>)>,
    pub(super) fallback_events: Vec<EventKind>,
    pub(super) diagnostics: Vec<event_bus::DiagnosticEvent>,
}

pub(super) fn observe(rx: &mut event_bus::EventReceiver) -> Observed {
    let mut seen = Observed::default();
    for event in rx.drain_pending_snapshot() {
        match &event.kind {
            EventKind::Provider(ProviderEvent::FallbackTriggered {
                from_provider,
                from_model,
                to_provider,
                to_model,
                failure,
                detail,
                ..
            }) => {
                seen.fallbacks.push((
                    format!("{from_provider}/{}", from_model.clone().unwrap_or_default()),
                    format!("{to_provider}/{to_model}"),
                    *failure,
                    detail.clone(),
                ));
                seen.fallback_events.push(event.kind.clone());
            }
            EventKind::Diagnostic(diagnostic) => seen.diagnostics.push(diagnostic.clone()),
            _ => {}
        }
    }
    seen
}

pub(super) fn watch(model: &mut RoutedModel) -> event_bus::EventReceiver {
    let bus = Arc::new(EventBus::new(64));
    let rx = bus.subscribe();
    model.event_bus = Some(bus);
    rx
}

#[derive(Clone, Default)]
pub(super) struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;
    fn make_writer(&'a self) -> Logs {
        self.clone()
    }
}

impl Logs {
    pub(super) fn lines_with(&self, needle: &str) -> Vec<String> {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter(|line| line.contains(needle))
            .map(str::to_owned)
            .collect()
    }
}

pub(super) fn capture_logs() -> (Logs, tracing::subscriber::DefaultGuard) {
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    (logs, tracing::subscriber::set_default(subscriber))
}

const SETTINGS_LOG: &str = "refused the request's settings";

pub(super) fn row_text(kind: &EventKind) -> String {
    storage::history::rows::committed(kind, false, None)
        .expect("a fallback is a transcript row")
        .parts
        .into_iter()
        .map(|(text, _)| text)
        .collect()
}

/// A chain of one profile carrying `model-a` then `model-b`.
pub(super) fn same_profile() -> RoutedModel {
    let (mut model, _) = fixture(vec![None]);
    let provider = model.providers.get_mut("profile-0").unwrap();
    provider.profile.models = vec!["model-a".into(), "model-b".into()];
    provider.profile.default_model = "model-a".into();
    let mut catalog = ModelCatalog::new();
    catalog.merge_discovered(provider.profile.models.clone());
    let candidate = |id: &str| RouteCandidateConfig {
        profile: "profile-0".into(),
        model: Some(id.into()),
        auto: false,
        daybreak: Default::default(),
        speed: Default::default(),
    };
    model.router = Router::new(
        vec![provider.profile.clone()],
        &RoutingConfig {
            routes: BTreeMap::from([(
                "worker".into(),
                vec![candidate("model-a"), candidate("model-b")],
            )]),
            ..Default::default()
        },
        catalog,
    )
    .unwrap();
    model.tool_router = model
        .router
        .clone()
        .requiring_capability(Capability::ToolCalling);
    model.verification = tokio::sync::OnceCell::new_with(Some(BTreeMap::from([(
        "profile-0".into(),
        Ok(vec!["model-a".into(), "model-b".into()]),
    )])));
    model
}

// Given: a chain [A, B] whose pinned member A refuses the worker's settings, on an API-key
//        provider and on the resident SDK backend
// When: the run asks for a completion
// Then: nothing reaches A (no send, no scope resolution), the run is switched to B (the pin
//       moves), the switch is shown with A's reason once in an event, a diagnostic and the log,
//       and B then answers with the output limit A was judged with
#[tokio::test]
async fn a_member_that_refuses_its_settings_is_passed_over_before_anything_is_sent() {
    for sdk in [false, true] {
        let (logs, _guard) = capture_logs();
        let (mut model, plain) = if sdk {
            let fx = sdk_fixture(0, true, None);
            (fx.model, fx.plain)
        } else {
            fixture(vec![None, None, None])
        };
        let a = refusing(REFUSAL);
        install(&mut model, "profile-0", &a);
        let mut rx = watch(&mut model);
        model.restore_route_pins("run", &[pin(0)]);

        let switched = send(&model, "run").await;

        assert_eq!(
            switched,
            Err(switch_to(
                1,
                Some("profile=profile-0 model=model-0: provider unavailable")
            )),
            "sdk={sdk}"
        );
        assert!(a.untouched(), "sdk={sdk}");
        let chain_pins: Vec<_> = model
            .route_pins("run")
            .into_iter()
            .filter(|record| record.chain == "worker")
            .collect();
        assert_eq!(chain_pins, [pin(1)], "sdk={sdk}");
        let seen = observe(&mut rx);
        let [(from, to, failure, detail)] = seen.fallbacks.as_slice() else {
            panic!("one fallback expected, sdk={sdk}: {:?}", seen.fallbacks);
        };
        assert_eq!(
            (from.as_str(), to.as_str(), *failure),
            (
                "profile-0/model-0",
                "profile-1/model-1",
                ProviderFailureKind::Other
            )
        );
        assert_eq!(
            detail.as_deref(),
            Some(format!("unsupported: {REFUSAL}").as_str())
        );
        let [diagnostic] = seen.diagnostics.as_slice() else {
            panic!("one diagnostic expected: {:?}", seen.diagnostics);
        };
        assert_eq!(diagnostic.severity, DiagnosticSeverity::Warning);
        assert_eq!(
            diagnostic.code,
            event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE
        );
        assert!(
            diagnostic.detail.contains("model=model-0") && diagnostic.detail.contains(REFUSAL),
            "{}",
            diagnostic.detail
        );
        assert_eq!(logs.lines_with(SETTINGS_LOG).len(), 1, "sdk={sdk}");

        // When: the loop sends again on the new pin.
        assert_eq!(send(&model, "run").await, Ok(response()), "sdk={sdk}");
        // Then: B received the request A was judged with.
        let judged = a.probed.lock().unwrap()[0].clone();
        let b_sent = plain[usize::from(!sdk)].lock().unwrap();
        assert_eq!(b_sent.len(), 1, "sdk={sdk}");
        assert_eq!(judged.max_tokens, b_sent[0].max_tokens);
        assert_eq!(judged.temperature, b_sent[0].temperature);
        assert_eq!(judged.reasoning_effort, b_sent[0].reasoning_effort);
    }
}

// Given: the same chain, but A's profile was not verified
// When: the run asks for a completion
// Then: the existing unavailable path still switches to B, with no reason shown (the text is not
//       the client's own) and no settings line in the log
#[tokio::test]
async fn an_unverified_member_is_passed_over_without_a_settings_reason() {
    let (logs, _guard) = capture_logs();
    let (mut model, _) = fixture(vec![None, None]);
    let a = refusing(REFUSAL);
    install(&mut model, "profile-0", &a);
    model.verification = tokio::sync::OnceCell::new_with(Some(BTreeMap::from([
        (
            "profile-0".into(),
            Err(ProviderError::Request("catalog unreachable".into())),
        ),
        ("profile-1".into(), Ok(vec!["model-1".into()])),
    ])));
    let mut rx = watch(&mut model);
    model.restore_route_pins("run", &[pin(0)]);

    let switched = send(&model, "run").await;

    assert_eq!(
        switched,
        Err(switch_to(
            1,
            Some("profile=profile-0 model=model-0: provider unavailable")
        ))
    );
    let seen = observe(&mut rx);
    let [(_, _, _, detail)] = seen.fallbacks.as_slice() else {
        panic!("one fallback expected: {:?}", seen.fallbacks);
    };
    assert_eq!(detail, &None);
    assert!(a.untouched());
    assert!(logs.lines_with(SETTINGS_LOG).is_empty());
}

// Given: three members that all refuse
// When: the run asks for a completion
// Then: it ends with every refusal listed in scan order, and nothing was sent anywhere
#[tokio::test]
async fn every_member_refusing_ends_with_each_refusal_listed() {
    let (mut model, _) = fixture(vec![None, None, None]);
    let clients = [
        refusing("refusal-0"),
        refusing("refusal-1"),
        refusing("refusal-2"),
    ];
    for (index, client) in clients.iter().enumerate() {
        install(&mut model, &format!("profile-{index}"), client);
    }
    let mut rx = watch(&mut model);

    let reason = reason_of(send(&model, "run").await);

    assert_eq!(
        reason,
        "profile=profile-0 model=model-0: unsupported: refusal-0; \
         fell back to profile=profile-1 model=model-1: unsupported: refusal-1; \
         fell back to profile=profile-2 model=model-2: unsupported: refusal-2"
    );
    assert!(clients.iter().all(|client| client.untouched()));
    let seen = observe(&mut rx);
    let severities: Vec<_> = seen.diagnostics.iter().map(|d| d.severity).collect();
    assert_eq!(
        severities,
        [
            DiagnosticSeverity::Warning,
            DiagnosticSeverity::Warning,
            DiagnosticSeverity::Error
        ]
    );
}

// Given: a chain [A (refuses), B, C (refuses)] on which the run was switched to B
// When: B then fails after the send with an HTTP 400
// Then: the run ends with B's failure and the refusals of C and A, which the final pass
//       judged again, and neither A nor C was sent anything
#[tokio::test]
async fn refusals_are_listed_again_when_the_chain_runs_out_after_a_switch() {
    let (mut model, _) = fixture(vec![None, None, None]);
    let a = refusing("refusal-0");
    let c = refusing("refusal-2");
    let failure = ProviderError::Http {
        status: 400,
        body: "bad".into(),
    };
    let b = accepting(vec![Err(failure.clone())]);
    install(&mut model, "profile-0", &a);
    install(&mut model, "profile-1", &b);
    install(&mut model, "profile-2", &c);
    model.restore_route_pins("run", &[pin(0)]);

    assert_eq!(
        send(&model, "run").await,
        Err(switch_to(
            1,
            Some("profile=profile-0 model=model-0: provider unavailable")
        ))
    );
    let reason = reason_of(send(&model, "run").await);

    assert_eq!(
        reason,
        format!(
            "profile=profile-1 model=model-1: {failure}; \
             fell back to profile=profile-2 model=model-2: unsupported: refusal-2; \
             fell back to profile=profile-0 model=model-0: unsupported: refusal-0"
        )
    );
    assert!(a.untouched() && c.untouched());
    assert_eq!(b.sent(), 1);
}

// Given: members that fail after they were sent to, with errors that are not fallback-eligible
// When: the run asks for a completion
// Then: it is not a refusal: no fallback, no diagnostic, the next member is not sent to
#[tokio::test]
async fn a_failure_after_the_send_is_not_a_refusal() {
    for error in [
        ProviderError::Request("rejected after the send".into()),
        ProviderError::InvalidSse {
            detail: "broken stream".into(),
        },
    ] {
        let (mut model, _) = fixture(vec![None, None]);
        let a = accepting(vec![Err(error.clone())]);
        let b = accepting(vec![]);
        install(&mut model, "profile-0", &a);
        install(&mut model, "profile-1", &b);
        let mut rx = watch(&mut model);

        let result = send(&model, "run").await;

        assert!(matches!(result, Err(RuntimeError::Model { .. })), "{error}");
        assert_eq!(a.sent(), 1);
        assert_eq!(b.sent(), 0);
        let seen = observe(&mut rx);
        assert!(
            seen.fallbacks.is_empty() && seen.diagnostics.is_empty(),
            "{error}"
        );
    }
}

// Given: an SDK member that is not set up and also refuses the settings, chosen by name
// When: the run asks for a completion
// Then: the user is asked to set it up; it is neither a refusal nor a fallback
#[tokio::test]
async fn setup_required_wins_over_a_refusal() {
    let mut fx = sdk_fixture(0, true, None);
    let a = RefusingClient::build(
        |request| request.temperature.map(|_| REFUSAL.to_owned()),
        vec![],
        Some("this profile is not set up"),
        false,
    );
    install(&mut fx.model, "profile-0", &a);
    let mut rx = watch(&mut fx.model);
    let named = AgentInvocationContext {
        model_preference: super::setup_required::preference("profile-0"),
        ..invocation("run")
    };

    let result = fx.model.complete(&named, Role::Worker, &work(), &[]).await;

    assert!(
        matches!(&result, Err(RuntimeError::SetupRequired { profile, .. }) if profile == "profile-0"),
        "{result:?}"
    );
    assert!(observe(&mut rx).fallbacks.is_empty());
    assert!(
        fx.plain
            .iter()
            .all(|requests| requests.lock().unwrap().is_empty())
    );
    assert!(a.untouched());
}

// Given: the single request that releases a held SDK rejection, addressed to the held member A
//        of a chain [A, B], when A refuses its settings and when A is not verified
// When: it is made
// Then: it ends before any fallback with the continuation refusal and the reason A is not
//       available; nothing moved and B was neither sent to nor asked
#[tokio::test]
async fn a_release_whose_held_member_refuses_ends_before_any_fallback() {
    for refuses in [true, false] {
        let mut fx = sdk_fixture(0, true, None);
        let a = if refuses {
            refusing(REFUSAL)
        } else {
            accepting(vec![])
        };
        install(&mut fx.model, "profile-0", &a);
        let b = accepting(vec![]);
        install(&mut fx.model, "profile-1", &b);
        let unverified = ProviderError::Request("catalog unreachable".into());
        if !refuses {
            fx.model.verification = tokio::sync::OnceCell::new_with(Some(
                fx.model
                    .providers
                    .iter()
                    .map(|(name, provider)| {
                        let verdict = if name == "profile-0" {
                            Err(unverified.clone())
                        } else {
                            Ok(provider.profile.models.clone())
                        };
                        (name.clone(), verdict)
                    })
                    .collect(),
            ));
        }
        let mut rx = watch(&mut fx.model);
        fx.model.restore_route_pins("run", &[pin(0)]);
        let held = providers::provider::claude_agent_sdk::HeldTarget {
            profile: "profile-0".into(),
            model: "model-0".into(),
        };

        let result = fx
            .model
            .complete_request_attempts(
                &invocation("run"),
                Role::Worker,
                &work(),
                &[],
                None,
                None,
                None,
                None,
                None,
                Some(&held),
                None,
                None,
            )
            .await;

        let reason = reason_of(result);
        assert!(
            reason.starts_with(crate::sdk_rejection::CONTINUATION_REFUSED),
            "{reason}"
        );
        if refuses {
            assert!(reason.contains("unsupported:"), "{reason}");
        } else {
            assert!(reason.contains(&unverified.to_string()), "{reason}");
            assert!(!reason.contains("unsupported:"), "{reason}");
        }
        let seen = observe(&mut rx);
        assert!(seen.fallbacks.is_empty(), "refuses={refuses}");
        let severities: Vec<_> = seen.diagnostics.iter().map(|d| d.severity).collect();
        assert_eq!(severities, [DiagnosticSeverity::Error], "refuses={refuses}");
        assert!(b.untouched(), "refuses={refuses}");
        let chain_pins: Vec<_> = fx
            .model
            .route_pins("run")
            .into_iter()
            .filter(|record| record.chain == "worker")
            .collect();
        assert_eq!(chain_pins, [pin(0)], "refuses={refuses}");
    }
}

// Given: a compaction, and an explicit model selection that has no chain, toward a refusing member
// When: they are sent
// Then: the compaction never asks the client; the explicit selection stops with the refusal
//       named, after nothing was sent
#[tokio::test]
async fn only_agent_requests_ask_and_an_explicit_selection_stops_with_the_refusal() {
    let (mut model, _) = fixture(vec![None]);
    let a = RefusingClient::build(|_| Some(REFUSAL.to_owned()), vec![], None, false);
    install(&mut model, "profile-0", &a);

    let compaction = model
        .complete(
            &AgentInvocationContext {
                run_id: "run".into(),
                purpose: event_bus::RequestPurpose::Compaction,
                ..Default::default()
            },
            Role::Worker,
            &work(),
            &[],
        )
        .await;

    assert_eq!(compaction, Ok(response()));
    assert_eq!(a.sent(), 1);
    assert!(
        a.probed.lock().unwrap().is_empty(),
        "a compaction is not asked"
    );

    let explicit = model
        .complete(
            &AgentInvocationContext {
                run_id: "run-explicit".into(),
                model_preference: Some(crate::ModelPreference {
                    profile: "profile-0".into(),
                    model: None,
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }),
                ..Default::default()
            },
            Role::Worker,
            &work(),
            &[],
        )
        .await;

    let reason = reason_of(explicit);
    assert!(
        reason.contains("profile=profile-0 model=model-0: unsupported: ")
            && reason.contains(REFUSAL),
        "{reason}"
    );
    assert_eq!(a.sent(), 1, "nothing more was sent");
}

// Given: a client the capacity wrapper wraps, which refuses a request's settings
// When: the wrapper and the placed client of a launch are asked
// Then: both answer with what the client answers
#[tokio::test]
async fn wrappers_delegate_generation_refusal() {
    let inner = refusing(REFUSAL);
    let request = ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        output_schema: None,
        model: "model".into(),
        messages: Vec::new(),
        tools: Vec::new(),
        temperature: Some(0.5),
        max_tokens: None,
        reasoning_effort: None,
        service_tier: None,
        access_program: None,
        observation: None,
    };
    let wrapped = crate::compose::provider_capacity::CapacityClient::new(
        inner.clone(),
        "profile-0",
        crate::ProviderCapacity::from_config(&config::Config::default()),
    );
    assert_eq!(
        wrapped.generation_refusal(&request).as_deref(),
        Some(REFUSAL)
    );
    struct Nothing;
    let placed = crate::compose::resident_launch::PlacedClient::new(
        inner,
        providers::PreparedLaunch {
            guard: providers::LaunchPart::new(Nothing),
            place: providers::LaunchPart::new(Nothing),
        },
    );
    assert_eq!(
        placed.generation_refusal(&request).as_deref(),
        Some(REFUSAL)
    );
}

// Given: a profile whose model-a refuses the settings and whose model-b is the next member,
//        the run pinned to model-a
// When: it is switched to model-b, and model-b then answers HTTP 401 (which pauses the whole
//       profile, so model-a is not looked at again)
// Then: the run ends with model-b's failure; model-a's refusal is not in that reason (it cannot
//       be judged again) but stays visible in the fallback event, the transcript row, the
//       diagnostic and the log, and model-a was never sent to
#[tokio::test]
async fn a_refusal_before_a_switch_stays_visible_when_the_chain_runs_out_after_it() {
    let (logs, _guard) = capture_logs();
    let mut model = same_profile();
    let client = RefusingClient::build(
        |request| (request.model == "model-a").then(|| REFUSAL.to_owned()),
        vec![Err(ProviderError::Http {
            status: 401,
            body: "unauthorized".into(),
        })],
        None,
        false,
    );
    install(&mut model, "profile-0", &client);
    let mut rx = watch(&mut model);
    model.restore_route_pins(
        "run",
        &[crate::RoutePinRecord {
            chain: "worker".into(),
            position: 0,
            profile: "profile-0".into(),
            model: "model-a".into(),
            attributes: Default::default(),
        }],
    );

    let first = send(&model, "run").await;
    assert!(
        matches!(&first, Err(RuntimeError::ModelSwitch { selected, .. }) if selected == "profile-0/model-b"),
        "{first:?}"
    );
    let reason = reason_of(send(&model, "run").await);

    assert!(
        reason.contains("profile=profile-0 model=model-b: http error (status 401)"),
        "{reason}"
    );
    assert!(
        client
            .sent
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.model == "model-b")
    );
    let seen = observe(&mut rx);
    let [(from, to, failure, detail)] = seen.fallbacks.as_slice() else {
        panic!("one fallback expected: {:?}", seen.fallbacks);
    };
    assert_eq!(
        (from.as_str(), to.as_str(), *failure),
        (
            "profile-0/model-a",
            "profile-0/model-b",
            ProviderFailureKind::Other
        )
    );
    assert!(detail.as_deref().is_some_and(|text| text.contains(REFUSAL)));
    assert_eq!(
        row_text(&seen.fallback_events[0]),
        format!(
            "Switched from profile-0/model-a to profile-0/model-b after unclassified failure: unsupported: {REFUSAL}"
        )
    );
    let warnings: Vec<_> = seen
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Warning)
        .collect();
    let [warning] = warnings.as_slice() else {
        panic!("one warning expected: {:?}", seen.diagnostics);
    };
    assert!(warning.detail.contains("model-a") && warning.detail.contains(REFUSAL));
    let lines = logs.lines_with(SETTINGS_LOG);
    assert!(
        lines.len() == 1 && lines[0].contains("model-a") && lines[0].contains(REFUSAL),
        "{lines:?}"
    );
}

// Given: a run pinned to A, A unavailable (paused), and the next member B refusing its settings
// When: the turn is prepared
// Then: the preparation still switches to B (it does not pass over), with no fallback event and
//       no diagnostic; the send path judges B afterwards
#[tokio::test]
async fn preparation_still_switches_to_a_member_that_refuses() {
    let (mut model, _) = fixture(vec![None, None]);
    let b = refusing(REFUSAL);
    install(&mut model, "profile-1", &b);
    let mut rx = watch(&mut model);
    model.restore_route_pins("run", &[pin(0)]);
    cool_down(&model, "run", 0);

    let result = model
        .prepare_replay_context(
            &invocation("run"),
            Role::Worker,
            &work(),
            &[],
            &crate::ResponsesReplayState::default(),
        )
        .await;

    assert_eq!(result, Err(switch_to(1, None)));
    let seen = observe(&mut rx);
    assert!(seen.fallbacks.is_empty() && seen.diagnostics.is_empty());
    assert!(b.untouched());
}

/// The boundary of a role-chain switch to `profile-1/model-1`, named as the runtime names a
/// member, with `more` facts beside it.
fn member_boundary(more: Vec<BoundaryFact>) -> SdkBoundary {
    let to = crate::cache_boot::member_identity(&routing::member_key(
        "profile-1",
        "model-1",
        Default::default(),
    ));
    let mut facts = vec![BoundaryFact::Member { to }];
    facts.extend(more);
    SdkBoundary::new("boundary-1", "run", facts).unwrap()
}

async fn asked(
    model: &RoutedModel,
    boundary: &SdkBoundary,
    invocation: &AgentInvocationContext,
) -> Result<bool, crate::SdkBoundaryRefusal> {
    let before = work();
    model
        .sdk_member_summary_grounded(crate::SdkBoundaryRequest {
            invocation,
            role: Role::Worker,
            boundary,
            before: &before,
            after: &before,
            tools: &[],
            open_batch: false,
            recovery: false,
        })
        .await
}

// Given: a boundary that declares profile-1 as the member it is for, and two SDK profiles that
//        would each take a summary
// When: the next request is routed to profile-0 (the run's pin, or an explicit selection made
//       after the switch was decided), and when it is routed to the declared member
// Then: the question and the staging are refused before any host is asked, with the declared
//       member named; the declared member's host is asked once
#[tokio::test]
async fn a_member_boundary_is_refused_when_the_next_request_is_routed_to_another_member() {
    let (mut model, _) = fixture(vec![None, None]);
    let hosts: Vec<_> = ["profile-0", "profile-1"]
        .into_iter()
        .map(|profile| {
            on_sdk(&mut model, profile);
            let host = RefusingClient::build(|_| None, vec![], None, true);
            install(&mut model, profile, &host);
            host
        })
        .collect();
    let before = work();
    let selects_profile_0 = AgentInvocationContext {
        model_preference: Some(crate::ModelPreference {
            profile: "profile-0".into(),
            model: Some("model-0".into()),
            speed: Default::default(),
            daybreak: Default::default(),
            reasoning_effort: None,
        }),
        ..invocation("run")
    };

    model.restore_route_pins("run", &[pin(0)]);
    let boundary = member_boundary(vec![]);
    for invocation in [&invocation("run"), &selects_profile_0] {
        let refusal = asked(&model, &boundary, invocation)
            .await
            .expect_err("routed to another member");
        assert!(
            refusal.0.contains("was declared for member")
                && refusal.0.contains("nothing was staged"),
            "{}",
            refusal.0
        );
    }
    let staged = member_boundary(vec![BoundaryFact::Compaction {
        checkpoint: "ckpt-1".into(),
    }]);
    let request = crate::SdkBoundaryRequest {
        invocation: &invocation("run"),
        role: Role::Worker,
        boundary: &staged,
        before: &before,
        after: &before,
        tools: &[],
        open_batch: false,
        recovery: false,
    };
    let refused = model.prepare_sdk_boundary(request).await;
    assert!(
        refused
            .as_ref()
            .err()
            .is_some_and(|refusal| refusal.0.contains("was declared for member")),
        "staging is refused, never reaching a host that would stage it"
    );
    assert!(
        hosts
            .iter()
            .all(|host| host.grounded.load(Ordering::SeqCst) == 0)
    );

    model.restore_route_pins("run", &[pin(1)]);
    assert!(
        asked(&model, &boundary, &selects_profile_0).await.is_err(),
        "the selection routes elsewhere"
    );
    assert_eq!(
        asked(&model, &boundary, &invocation("run"))
            .await
            .map_err(|error| error.0),
        Ok(true)
    );
    assert_eq!(hosts[0].grounded.load(Ordering::SeqCst), 0);
    assert_eq!(hosts[1].grounded.load(Ordering::SeqCst), 1);
}

// Given: an SDK member whose settings are refused, and one that are not
// When: the boundary toward it is grounded
// Then: the refusing member is named with the refusal and the host is never asked; the other
//       member asks the host once
#[tokio::test]
async fn a_member_summary_toward_a_refusing_member_names_the_refusal() {
    for refuses in [true, false] {
        let (mut model, _) = fixture(vec![None, None]);
        on_sdk(&mut model, "profile-1");
        let b = RefusingClient::build(
            move |request| (refuses && request.temperature.is_some()).then(|| REFUSAL.to_owned()),
            vec![],
            None,
            true,
        );
        install(&mut model, "profile-1", &b);
        model.restore_route_pins("run", &[pin(1)]);
        let boundary = member_boundary(vec![]);
        let before = work();

        let result = model
            .sdk_member_summary_grounded(crate::SdkBoundaryRequest {
                invocation: &invocation("run"),
                role: Role::Worker,
                boundary: &boundary,
                before: &before,
                after: &before,
                tools: &[],
                open_batch: false,
                recovery: false,
            })
            .await;

        if refuses {
            let refusal = result.expect_err("the member refuses its settings");
            assert!(
                refusal
                    .0
                    .contains("profile=profile-1 model=model-1: unsupported: ")
                    && refusal.0.contains(REFUSAL),
                "{}",
                refusal.0
            );
            assert_eq!(b.grounded.load(Ordering::SeqCst), 0);
        } else {
            assert_eq!(result.map_err(|e| e.0), Ok(true));
            assert_eq!(b.grounded.load(Ordering::SeqCst), 1);
        }
    }
}
