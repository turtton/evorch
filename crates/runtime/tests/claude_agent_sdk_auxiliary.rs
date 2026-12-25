#![cfg(target_os = "linux")]
//! Title, routing and escalation review on the `agent-sdk` backend (ADR 0048, "Auxiliary
//! requests"): each is one answer from a disposable SDK session, through the real routing
//! factory (or the product client) with the pinned bundle and the offline loopback mock as the
//! only upstream.
//!
//! Nothing here waits on a clock except where a test says so: the mock holds a request until
//! released, and each step awaits an event of its own (an arrival at the mock, a slot waiter, a
//! task that ended).
mod claude_agent_sdk_support;
#[path = "../../providers/tests/claude_agent_sdk_bridge/diag.rs"]
mod diag;
#[path = "../../providers/tests/claude_agent_sdk_bridge/profile.rs"]
mod profile;

use std::{path::PathBuf, sync::Arc, time::Duration};

use claude_agent_sdk_support::mock::{MessagesFailure, Mock};
use claude_agent_sdk_support::*;
use config::types::AgentSdkLive;
use event_bus::{EventBus, RequestPurpose};
use providers::{
    ChatRequest, ChatResponse, ContentBlock, JsonSchema, Message, ObservationContext, ProviderAuth,
    ProviderClient, ProviderError, Role as MessageRole,
    provider::claude_agent_sdk::{
        self as sdk, ClaudeAgentSdkClient, OFFLINE_ACCOUNT_ID, ProcSource, ProcStat, SdkLaunch,
        SdkSettings,
    },
};
use runtime::{AgentInvocationContext, AgentModel, Role};
use sandbox::SpawnLedger;
use serde_json::{Value, json};

const OWNER_REVIEW: &str = "run-review";

// ---- the rig through the real routing factory ----------------------------------------------

struct Aux {
    model: Arc<runtime::compose::RoutedModel>,
    mock: Mock,
    second: Option<Mock>,
    ledger: SpawnLedger,
    work_base: PathBuf,
    dir: test_socket_dir::SplitDir,
}

impl Aux {
    async fn start() -> Self {
        Self::build(false, false, |_| {}).await
    }

    /// A rig whose worker route has a second member, on a second mock that counts what reaches it.
    async fn start_with_second() -> Self {
        Self::build(true, false, |_| {}).await
    }

    /// A rig on a dedicated profile (a loopback stand-in of the official hosts).
    async fn start_live() -> (Self, profile::Profile, tempfile::TempDir) {
        let root = profile::private_dir();
        let dedicated = profile::Profile::create(root.path(), "max", false);
        let (store, expected) = (
            dedicated.dir.clone(),
            dedicated.account().as_str().to_owned(),
        );
        let aux = Self::build(false, true, move |config| {
            let entry = config.providers.get_mut(PROFILE).unwrap();
            entry.backend = Some(config::ProviderBackendConfig::AgentSdk {
                offline_mock: None,
                live: Some(AgentSdkLive {
                    bundle: bundle_dir(),
                    store,
                    expected_account: expected,
                }),
                max_resident_sessions: None,
            });
        })
        .await;
        dedicated.serve(&aux.mock);
        let ca = aux.dir.sockets().join("mock-ca.pem");
        sdk::redirect_live_launches_to(Some(
            sdk::LoopbackUpstream::new(aux.mock.addr, ca).unwrap(),
        ));
        (aux, dedicated, root)
    }

    async fn build(second: bool, _live: bool, adjust: impl FnOnce(&mut config::Config)) -> Self {
        let mock = Mock::start().await;
        mock.separate_cli_system_entries();
        mock.user_strings_as_text_blocks();
        let dir = test_socket_dir::SplitDir::new();
        let ca = dir.sockets().join("mock-ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let ledger = SpawnLedger::new();
        let work_base = dir.sockets().join("sdk");
        sdk::install_host_services(ledger.clone(), &work_base).unwrap();
        let bus = Arc::new(EventBus::new(1024));
        let mut config = config_with(sdk_profile(&mock, ca));
        let second =
            if second {
                let other = Mock::start().await;
                other.separate_cli_system_entries();
                other.user_strings_as_text_blocks();
                let ca2 = dir.sockets().join("mock-ca-2.pem");
                std::fs::write(&ca2, &other.ca_pem).unwrap();
                config
                    .providers
                    .insert("second".into(), sdk_profile(&other, ca2));
                config.routing.routes.get_mut("worker").unwrap().push(
                    config::RouteCandidateConfig {
                        profile: "second".into(),
                        model: None,
                        auto: false,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    },
                );
                Some(other)
            } else {
                None
            };
        adjust(&mut config);
        runtime::apply_resident_session_limit(&config);
        let model = compose_model(&config, &bus).expect("the SDK profile composes");
        Self {
            model,
            mock,
            second,
            ledger,
            work_base,
            dir,
        }
    }

    fn invocation(run_id: &str, purpose: RequestPurpose) -> AgentInvocationContext {
        AgentInvocationContext {
            run_id: run_id.to_owned(),
            purpose,
            ..Default::default()
        }
    }

    async fn review(&self, owner: &str) -> Result<ChatResponse, runtime::RuntimeError> {
        self.structured(owner, RequestPurpose::EscalationReview)
            .await
    }

    async fn structured(
        &self,
        owner: &str,
        purpose: RequestPurpose,
    ) -> Result<ChatResponse, runtime::RuntimeError> {
        self.model
            .complete_structured(
                &Self::invocation(owner, purpose),
                Role::Worker,
                &[
                    text(MessageRole::System, "Judge the action."),
                    text(MessageRole::User, "{\"action\":\"read\"}"),
                ],
                &verdict_schema(),
            )
            .await
    }

    async fn title(&self, owner: &str) -> Result<ChatResponse, runtime::RuntimeError> {
        self.model
            .complete(
                &Self::invocation(owner, RequestPurpose::Title),
                Role::Worker,
                &[text(MessageRole::User, "Title this please")],
                &[],
            )
            .await
    }

    /// Every process that descends from this test process.
    fn processes(&self) -> Vec<claude_agent_sdk_support::tree::Proc> {
        let mut all = claude_agent_sdk_support::tree::tree(std::process::id());
        all.retain(|p| p.pid != std::process::id());
        all
    }

    /// The scratch directories this core still holds.
    fn scratch(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.work_base.join(std::process::id().to_string()))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect()
    }

    /// Whatever the requests started is gone: no process, no scratch directory, no counted tree.
    async fn assert_clean(&self) {
        sdk::wait_retired().await;
        assert!(self.processes().is_empty(), "{:?}", self.processes());
        assert!(self.scratch().is_empty(), "{:?}", self.scratch());
        assert_eq!(sdk::auxiliary_trees().0, 0);
        self.ledger
            .reap_all_children()
            .await
            .expect("every child is reaped");
    }
}

fn text(role: MessageRole, text: &str) -> Message {
    Message {
        role,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

fn verdict_schema() -> JsonSchema {
    JsonSchema {
        name: "verdict".into(),
        schema: json!({
            "type": "object",
            "properties": {"verdict": {"type": "string"}},
            "required": ["verdict"],
            "additionalProperties": false
        }),
    }
}

fn answer_text(response: &ChatResponse) -> String {
    response
        .message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

use claude_agent_sdk_support::mock;

// ---- AC-A1, AC-A3: the three purposes ------------------------------------------------------

// Given: an SDK profile
// When: an escalation review asks
// Then: one inference carries the structured output as the only tool, the answer is the validated
//       object, and nothing of the run's own session exists afterwards (no record, no process,
//       no scratch directory)
#[tokio::test(flavor = "multi_thread")]
async fn a_review_is_answered_by_one_structured_output_on_a_disposable_session() {
    let aux = Aux::start().await;
    aux.mock.structured_answer(json!({"verdict": "approve"}));
    let response = aux
        .review(OWNER_REVIEW)
        .await
        .expect("the review is answered");
    assert_eq!(
        serde_json::from_str::<Value>(&answer_text(&response)).unwrap(),
        json!({"verdict": "approve"})
    );
    let requests = aux.mock.requests();
    assert_eq!(requests.len(), 1, "one inference");
    assert_eq!(requests[0].tools, vec!["StructuredOutput".to_owned()]);
    assert!(
        aux.mock
            .other_paths()
            .iter()
            .all(|line| line.starts_with("GET ")),
        "only reads of the CLI's own settings reach the mock: {:?}",
        aux.mock.other_paths()
    );
    assert_eq!(
        sdk::session_record_of(OWNER_REVIEW).unwrap(),
        sdk::SessionRecord::Absent
    );
    assert!(
        !aux.work_base.join("runs").exists()
            || std::fs::read_dir(aux.work_base.join("runs"))
                .unwrap()
                .next()
                .is_none()
    );
    aux.assert_clean().await;
}

// Given: an SDK profile
// When: an evaluation's user simulation and judging ask, each under the synthetic run id of its
//       evaluation thread
// Then: each is one inference on a disposable session whose only tool is the structured output (no
//       MCP server), the answer is the validated object, and no session of the owner's remains
#[tokio::test(flavor = "multi_thread")]
async fn a_user_simulation_and_a_judging_are_answered_on_disposable_structured_sessions() {
    let aux = Aux::start().await;
    for (owner, purpose) in [
        ("user-simulator:t1", RequestPurpose::UserSimulation),
        ("judge:t1", RequestPurpose::Judging),
    ] {
        aux.mock.structured_answer(json!({"verdict": "approve"}));
        let response = aux
            .model
            .complete_structured(
                &Aux::invocation(owner, purpose),
                Role::Worker,
                &[
                    text(MessageRole::System, "Decide the next step."),
                    text(MessageRole::User, "{\"replay\":[]}"),
                ],
                &verdict_schema(),
            )
            .await
            .unwrap_or_else(|error| panic!("{purpose:?} is answered: {error}"));
        assert_eq!(
            serde_json::from_str::<Value>(&answer_text(&response)).unwrap(),
            json!({"verdict": "approve"}),
            "{purpose:?}"
        );
        assert_eq!(
            sdk::session_record_of(owner).unwrap(),
            sdk::SessionRecord::Absent,
            "{purpose:?}"
        );
    }
    let requests = aux.mock.requests();
    assert_eq!(requests.len(), 2, "one inference each");
    assert!(
        requests
            .iter()
            .all(|r| r.tools == vec!["StructuredOutput".to_owned()]),
        "{requests:?}"
    );
    assert!(
        aux.mock
            .other_paths()
            .iter()
            .all(|line| line.starts_with("GET ")),
        "{:?}",
        aux.mock.other_paths()
    );
    aux.assert_clean().await;
}

// Given: an SDK profile
// When: a title and a routing question ask
// Then: each is one plain inference with no tool at all, on a session of its own
#[tokio::test(flavor = "multi_thread")]
async fn a_title_and_a_routing_question_are_answered_by_plain_inferences_with_no_tool() {
    let aux = Aux::start().await;
    let title = aux
        .title("auto-title:t1")
        .await
        .expect("the title is answered");
    assert!(answer_text(&title).starts_with("Mock reply"));
    let routing = aux
        .model
        .complete(
            &Aux::invocation("entry-routing", RequestPurpose::Routing),
            Role::Orchestrator,
            &[
                text(MessageRole::System, "Classify the message."),
                text(MessageRole::User, "Please fix the bug"),
            ],
            &[],
        )
        .await
        .expect("the routing question is answered");
    assert!(answer_text(&routing).starts_with("Mock reply"));
    let requests = aux.mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r.tools.is_empty()), "{requests:?}");
    aux.assert_clean().await;
}

// ---- AC-A2: where a review goes ------------------------------------------------------------

// Given: a review the SDK answers with each kind of invalid output
// When: the review asks
// Then: it is refused after one inference of its own; nothing is sent again as a prompt alone
#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_structured_output_refuses_the_review_after_one_inference() {
    for answer in [None, Some(json!({"verdict": 5})), Some(Value::Null)] {
        let aux = Aux::start().await;
        if let Some(answer) = &answer {
            aux.mock.structured_answer(answer.clone());
        }
        let refused = aux
            .review(OWNER_REVIEW)
            .await
            .expect_err("an invalid output is no verdict");
        assert!(!refused.to_string().is_empty());
        let sent = aux.mock.requests();
        assert_eq!(sent.len(), 1, "{answer:?}: {sent:?}");
        assert!(
            sent.iter()
                .all(|r| r.tools == vec!["StructuredOutput".to_owned()]),
            "nothing was sent without the schema: {sent:?}"
        );
        aux.assert_clean().await;
    }
}

// Given: a worker route with a second member that counts what reaches it, and an SDK that fails
//        a request each way (429, a refused credential, the connection dropped)
// When: a review, a user simulation and a judging ask, and then, as a control, a title asks of the
//       same route
// Then: each is refused and nothing reaches the second member; the title does move to it
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_sdk_review_is_refused_even_when_the_route_names_another_member() {
    let failures = [
        MessagesFailure::Status(
            429,
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#.into(),
        ),
        MessagesFailure::Status(
            401,
            r#"{"type":"error","error":{"type":"authentication_error","message":"no"}}"#.into(),
        ),
        MessagesFailure::Disconnect,
    ];
    for failure in failures {
        let aux = Aux::start_with_second().await;
        let second = aux.second.as_ref().unwrap();
        aux.mock.fail_messages(failure.clone());
        aux.mock.structured_answer(json!({"verdict": "approve"}));
        for (owner, purpose) in [
            (OWNER_REVIEW, RequestPurpose::EscalationReview),
            ("user-simulator:t1", RequestPurpose::UserSimulation),
            ("judge:t1", RequestPurpose::Judging),
        ] {
            let before = aux.mock.requests().len();
            aux.structured(owner, purpose)
                .await
                .expect_err("the request is refused");
            assert!(
                second.requests().is_empty(),
                "{failure:?}: the {purpose:?} request reached the second member"
            );
            assert!(
                aux.mock.requests().len() - before <= 3,
                "{failure:?}: the CLI's own resends are counted apart (at most its three)"
            );
        }
        // The control: a title moves on when the failure is one the route moves on from (a dropped
        // connection is not).
        if !matches!(failure, MessagesFailure::Disconnect) {
            aux.title("auto-title:control")
                .await
                .expect("a title falls back to the second member");
            assert_eq!(second.requests().len(), 1, "{failure:?}");
        }
        aux.assert_clean().await;
    }
}

// Given: a service that refuses the credential once and then accepts the refreshed one (the pinned
//        CLI recovers by itself), on a dedicated profile
// When: a review asks
// Then: it is refused although a later answer would have succeeded, the error holds nothing of what
//       the service said, and the host did not send the request a second time
#[tokio::test(flavor = "multi_thread")]
async fn a_review_the_cli_recovered_from_a_refused_credential_is_still_refused() {
    let (aux, _profile, _root) = Aux::start_live().await;
    aux.mock.structured_answer(json!({"verdict": "approve"}));
    aux.mock.oauth_revoke_message_once(1);
    let refused = aux
        .review(OWNER_REVIEW)
        .await
        .expect_err("a recovered 401 is not adopted");
    let shown = refused.to_string();
    assert!(!shown.contains(mock::REVOKED_MARKER), "{shown}");
    assert!(
        shown.contains("announced a resend"),
        "refused because of the CLI's announced resend, not another failure: {shown}"
    );
    let messages = aux
        .mock
        .arrivals()
        .into_iter()
        .filter(|(kind, _)| *kind == mock::Arrival::Messages)
        .count();
    assert!(
        (1..=2).contains(&messages),
        "the first request reached the refusing service; the CLI's own resend is at most one: {messages}"
    );
    aux.assert_clean().await;
}

// Given: a dedicated profile whose service refuses the credential with an identifying body
// When: a review asks
// Then: it is refused with an error that carries none of the service's text
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_live_review_shows_nothing_the_service_said() {
    let (aux, _profile, _root) = Aux::start_live().await;
    aux.mock.oauth_revoke_messages();
    aux.mock.structured_answer(json!({"verdict": "approve"}));
    let refused = aux.review(OWNER_REVIEW).await.expect_err("refused");
    let shown = format!("{refused} {refused:?}");
    assert!(!shown.contains(mock::REVOKED_MARKER), "{shown}");
    aux.assert_clean().await;
}

// ---- AC-A2: the SDK cannot do a structured output ------------------------------------------

mod fallback {
    use super::*;
    use config::{
        ApiProtocolConfig, CredentialRefConfig, ProviderProfileConfig, ProviderTypeConfig,
    };
    use mock_openai::ScriptedResponse;
    use routing::{ComposeDeps, MapEnv};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock as Wire, MockServer, ResponseTemplate};

    const Q_MODEL: &str = "q-model";
    const KEY_ENV: &str = "EVORCH_AUX_FALLBACK_KEY";

    struct Rig {
        model: Arc<runtime::compose::RoutedModel>,
        sdk_mock: Mock,
        q: MockServer,
        _dir: test_socket_dir::SplitDir,
    }

    async fn rig(named: Option<&str>) -> Rig {
        sdk::turn_off_structured_output_for_tests(true);
        let sdk_mock = Mock::start().await;
        sdk_mock.separate_cli_system_entries();
        sdk_mock.user_strings_as_text_blocks();
        let dir = test_socket_dir::SplitDir::new();
        let ca = dir.sockets().join("mock-ca.pem");
        std::fs::write(&ca, &sdk_mock.ca_pem).unwrap();
        let ledger = SpawnLedger::new();
        sdk::install_host_services(ledger, &dir.sockets().join("sdk")).unwrap();
        let q = MockServer::start().await;
        Wire::given(method("GET"))
            .and(path("/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":Q_MODEL}]})),
            )
            .mount(&q)
            .await;
        let mut body =
            ScriptedResponse::text_stream("review", Q_MODEL, [r#"{"verdict":"approve"}"#])
                .with_usage(10, 3)
                .to_non_streaming_json();
        body["choices"][0]["message"]["reasoning_content"] = json!("ok");
        Wire::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&q)
            .await;
        let mut config = config_with(sdk_profile(&sdk_mock, ca));
        config.providers.insert(
            "local".into(),
            ProviderProfileConfig {
                provider_type: ProviderTypeConfig::OpenAiCompatible,
                api_protocol: ApiProtocolConfig::OpenAiCompletions,
                base_url: q.uri(),
                credential: CredentialRefConfig::Env {
                    var: KEY_ENV.into(),
                },
                models: vec![config::ModelEntryConfig::enabled(Q_MODEL)],
                default_model: Q_MODEL.into(),
                ..Default::default()
            },
        );
        if let Some(named) = named {
            config.providers.get_mut(PROFILE).unwrap().sdk_fallback =
                Some(config::SdkFallbackConfig {
                    structured_output: Some(named.into()),
                    ..Default::default()
                });
        }
        let bus = Arc::new(EventBus::new(256));
        runtime::apply_resident_session_limit(&config);
        let model = runtime::compose::compose_routed_model(
            &config,
            ComposeDeps {
                credential_store: Arc::new(
                    sandbox::credential::FileCredentialStore::open(
                        tempfile::tempdir().unwrap().keep().join("credentials"),
                    )
                    .unwrap(),
                ),
                event_bus: Some(bus),
                env: Arc::new(MapEnv::from_iter([(KEY_ENV, "test-key")])),
                catalog: model::ModelCatalog::new(),
                factory: routing::factory::FactoryOptions::default(),
            },
            Some(test_support::model_catalog_dir()),
        )
        .expect("composes");
        Rig {
            model,
            sdk_mock,
            q,
            _dir: dir,
        }
    }

    async fn review(rig: &Rig) -> Result<ChatResponse, runtime::RuntimeError> {
        rig.model
            .complete_structured(
                &Aux::invocation(OWNER_REVIEW, RequestPurpose::EscalationReview),
                Role::Worker,
                &[
                    text(MessageRole::System, "Judge the action."),
                    text(MessageRole::User, "{\"action\":\"read\"}"),
                ],
                &verdict_schema(),
            )
            .await
    }

    async fn posts(q: &MockServer) -> Vec<Value> {
        q.received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.method == "POST")
            .map(|request| serde_json::from_slice(&request.body).unwrap())
            .collect()
    }

    // Given: an SDK that cannot answer a structured output and a profile that names the one that can
    // When: a review asks
    // Then: the SDK is never started or reached, and the named profile gets exactly one request
    //       that carries the schema
    #[tokio::test(flavor = "multi_thread")]
    async fn a_review_goes_to_the_named_profile_when_the_sdk_cannot() {
        let rig = rig(Some("local")).await;
        let answer = review(&rig).await.expect("the named profile answers");
        assert!(answer_text(&answer).contains("approve"));
        let sent = posts(&rig.q).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["response_format"]["type"], "json_schema");
        assert_eq!(sent[0]["model"], Q_MODEL);
        assert!(rig.sdk_mock.requests().is_empty());
        assert!(rig.sdk_mock.seen_requests().is_empty());
    }

    // Given: the same SDK and a profile that names nothing
    // When: a review asks
    // Then: nothing is sent anywhere, and the error names the setting that would allow it
    #[tokio::test(flavor = "multi_thread")]
    async fn a_review_is_refused_with_the_setting_to_make_when_nothing_is_named() {
        let rig = rig(None).await;
        let refused = review(&rig).await.expect_err("refused");
        assert!(
            refused
                .to_string()
                .contains("sdk_fallback.structured_output"),
            "{refused}"
        );
        assert!(posts(&rig.q).await.is_empty());
        assert!(rig.sdk_mock.requests().is_empty());
        assert!(rig.sdk_mock.seen_requests().is_empty());
    }

    // Given: a profile that names a profile this configuration does not have
    // When: a review asks
    // Then: nothing is sent anywhere, and the error says the named profile is missing
    #[tokio::test(flavor = "multi_thread")]
    async fn a_review_is_refused_when_the_named_profile_does_not_exist() {
        let rig = rig(Some("nowhere")).await;
        let refused = review(&rig).await.expect_err("refused");
        assert!(refused.to_string().contains("nowhere"), "{refused}");
        assert!(posts(&rig.q).await.is_empty());
        assert!(rig.sdk_mock.requests().is_empty());
    }
}

// ---- AC-A5, M2: slots, deadlines and withdrawal --------------------------------------------

mod slots {
    use super::*;
    use sdk::{
        auxiliary_trees, auxiliary_waiting, hold_spawns_for_tests,
        retire_with_proc_source_for_tests, set_auxiliary_deadline_for_tests,
    };

    struct Direct {
        mock: Mock,
        client: Arc<ClaudeAgentSdkClient>,
        ledger: SpawnLedger,
        auth: ProviderAuth,
        work_base: PathBuf,
        _dir: test_socket_dir::SplitDir,
    }

    impl Direct {
        async fn new() -> Self {
            let mock = Mock::start().await;
            mock.separate_cli_system_entries();
            mock.user_strings_as_text_blocks();
            let dir = test_socket_dir::SplitDir::new();
            let ca = dir.sockets().join("mock-ca.pem");
            std::fs::write(&ca, &mock.ca_pem).unwrap();
            let ledger = SpawnLedger::new();
            let work_base = dir.sockets().join("sdk");
            sdk::install_host_services(ledger.clone(), &work_base).unwrap();
            let settings = SdkSettings {
                profile: PROFILE.into(),
                account_id: OFFLINE_ACCOUNT_ID.into(),
                models: vec![MODEL.into()],
                bundle_dir: bundle_dir(),
                launch: SdkLaunch::Offline {
                    addr: mock.addr,
                    ca,
                },
            };
            Self {
                mock,
                client: Arc::new(ClaudeAgentSdkClient::new(settings, None)),
                ledger,
                auth: ProviderAuth::new(OFFLINE_ACCOUNT_ID),
                work_base,
                _dir: dir,
            }
        }

        fn request(owner: &str, purpose: RequestPurpose, schema: bool) -> ChatRequest {
            let tools = if purpose == RequestPurpose::Agent {
                vec![providers::ToolSpec {
                    name: "read".into(),
                    description: "A host tool".into(),
                    description_overridden: false,
                    codex_nullable_closed_v1: false,
                    input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
                }]
            } else {
                vec![]
            };
            ChatRequest {
                sdk_boundary: None,
                responses_replay: None,
                model: MODEL.into(),
                messages: vec![
                    text(MessageRole::System, "instructions"),
                    text(MessageRole::User, "hello"),
                ],
                tools,
                temperature: None,
                max_tokens: None,
                reasoning_effort: None,
                service_tier: None,
                access_program: None,
                output_schema: schema.then(verdict_schema),
                tool_choice: None,
                observation: Some(ObservationContext {
                    run_id: owner.into(),
                    purpose,
                    ..Default::default()
                }),
            }
        }

        fn title(
            &self,
            owner: &str,
        ) -> tokio::task::JoinHandle<Result<ChatResponse, ProviderError>> {
            let (client, auth) = (Arc::clone(&self.client), self.auth.clone());
            let request = Self::request(owner, RequestPurpose::Title, false);
            tokio::spawn(async move { client.send(&auth, &request).await })
        }

        fn bridges(&self) -> usize {
            self.ledger
                .children()
                .iter()
                .filter(|child| {
                    child.kind == sandbox::ChildKind::ClaudeAgentSdk && child.leader.is_some()
                })
                .count()
        }

        fn processes(&self) -> Vec<claude_agent_sdk_support::tree::Proc> {
            let mut all = claude_agent_sdk_support::tree::tree(std::process::id());
            all.retain(|p| p.pid != std::process::id());
            all
        }

        fn scratch(&self) -> Vec<PathBuf> {
            std::fs::read_dir(self.work_base.join(std::process::id().to_string()))
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .collect()
        }

        async fn assert_clean(&self) {
            sdk::wait_retired().await;
            assert!(self.processes().is_empty(), "{:?}", self.processes());
            assert!(self.scratch().is_empty(), "{:?}", self.scratch());
            assert_eq!(auxiliary_trees().0, 0);
        }

        /// Two requests held at the mock, so that both slots are taken.
        async fn take_both_slots(
            &self,
            owner: &str,
        ) -> [tokio::task::JoinHandle<Result<ChatResponse, ProviderError>>; 2] {
            self.mock.hold_response(1);
            let first = self.title(owner);
            self.mock.wait_requests(1).await;
            self.mock.hold_response(2);
            let second = self.title(owner);
            self.mock.wait_requests(2).await;
            [first, second]
        }
    }

    // Given: the table of resident sessions is full
    // When: a title asks
    // Then: it is answered (the auxiliary slots are not the resident limit), and the resident
    //       count is what it was
    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_table_of_resident_sessions_does_not_refuse_an_auxiliary_request() {
        let rig = Direct::new().await;
        sdk::set_max_resident_sessions(1);
        let agent = Direct::request("run-resident", RequestPurpose::Agent, false);
        rig.client
            .send(&rig.auth, &agent)
            .await
            .expect("the run's own session starts");
        assert_eq!(sdk::resident_trees(), 1, "the table is full");
        rig.title("auto-title:full")
            .await
            .unwrap()
            .expect("a title is answered");
        assert_eq!(sdk::resident_trees(), 1);
        assert_eq!(auxiliary_trees().1, 1);
        sdk::release_run("run-resident");
        rig.mock.release();
        rig.assert_clean().await;
    }

    // Given: both auxiliary slots taken by requests held at the mock
    // When: a third asks, and one of the two is released
    // Then: the third waits (no process, no request of its own) and then goes on; never more than
    //       two trees at once, never more than the resident count plus two
    #[tokio::test(flavor = "multi_thread")]
    async fn a_third_request_waits_for_a_slot_and_goes_on_when_one_is_free() {
        let rig = Direct::new().await;
        let [first, second] = rig.take_both_slots("o-wait").await;
        let mut waiting = auxiliary_waiting();
        let third = rig.title("o-wait");
        waiting.wait_for(|n| *n == 1).await.unwrap();
        assert_eq!(rig.mock.requests().len(), 2, "the third sent nothing");
        assert_eq!(rig.bridges(), 2, "and started nothing");
        assert_eq!(auxiliary_trees().0, 2);
        rig.mock.release();
        for task in [first, second, third] {
            task.await.unwrap().expect("answered");
        }
        assert_eq!(
            auxiliary_trees().1,
            sdk::AUXILIARY_SLOTS,
            "never above the slots"
        );
        assert_eq!(rig.mock.requests().len(), 3);
        rig.assert_clean().await;
    }

    // Given: two auxiliary trees that cannot be confirmed stopped (their process table is blind)
    // When: a third asks, with a short deadline
    // Then: it waits until the deadline and then fails explicitly, with nothing spawned and the
    //       two held slots named; and the two requests themselves were answered
    #[tokio::test(flavor = "multi_thread")]
    async fn unconfirmed_trees_keep_their_slots_and_the_next_request_fails_at_its_deadline() {
        struct Blind;
        impl ProcSource for Blind {
            fn pids(&self) -> Result<Vec<u32>, String> {
                Err("the process table cannot be read".into())
            }
            fn stat(&self, _: u32) -> Result<Option<ProcStat>, String> {
                Err("the process table cannot be read".into())
            }
            fn ns_pids(&self, _: u32) -> Result<Option<Vec<u32>>, String> {
                Err("the process table cannot be read".into())
            }
        }
        let rig = Direct::new().await;
        retire_with_proc_source_for_tests(Some(("o-blind".into(), Arc::new(Blind))));
        let [first, second] = rig.take_both_slots("o-blind").await;
        rig.mock.release();
        for task in [first, second] {
            task.await
                .unwrap()
                .expect("the answer is returned though the stop is unconfirmed");
        }
        sdk::wait_retired().await;
        let (running, _, kept) = auxiliary_trees();
        assert_eq!((running, kept), (2, 2), "the slots stay held");
        let registered = rig.ledger.child_stats().registered;
        let requests = rig.mock.requests().len();
        set_auxiliary_deadline_for_tests(Some(Duration::from_millis(300)));
        let refused = rig
            .title("o-blind")
            .await
            .unwrap()
            .expect_err("no slot is free");
        let shown = refused.to_string();
        assert!(shown.contains("2 of 2 auxiliary slots"), "{shown}");
        assert_eq!(
            rig.ledger.child_stats().registered,
            registered,
            "nothing was spawned"
        );
        assert_eq!(rig.mock.requests().len(), requests, "nothing was sent");
        retire_with_proc_source_for_tests(None);
    }

    // Given: both slots taken and a third request that waits
    // When: the third is withdrawn while it waits
    // Then: it never spawns anything and the slots are as they were
    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_withdrawn_while_it_waits_spawns_nothing() {
        let rig = Direct::new().await;
        let [first, second] = rig.take_both_slots("o-cancel").await;
        let mut waiting = auxiliary_waiting();
        let third = rig.title("o-cancel");
        waiting.wait_for(|n| *n == 1).await.unwrap();
        third.abort();
        let _ = third.await;
        waiting.wait_for(|n| *n == 0).await.unwrap();
        assert_eq!(rig.bridges(), 2);
        rig.mock.release();
        for task in [first, second] {
            task.await.unwrap().expect("answered");
        }
        assert_eq!(
            rig.mock.requests().len(),
            2,
            "the withdrawn request sent nothing"
        );
        rig.assert_clean().await;
    }

    // Given: a request whose answer is held at the mock
    // When: its caller goes away
    // Then: the tree is killed and confirmed gone, the scratch directory is removed and the slot
    //       is back (the next request is answered)
    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_withdrawn_after_it_started_is_killed_and_cleaned_up() {
        let rig = Direct::new().await;
        rig.mock.hold_response(1);
        let held = rig.title("o-after");
        rig.mock.wait_requests(1).await;
        held.abort();
        let _ = held.await;
        rig.assert_clean().await;
        rig.mock.release();
        rig.title("o-after")
            .await
            .unwrap()
            .expect("the slot is back");
        rig.assert_clean().await;
    }

    // Given: a launch held just before its child is spawned
    // When: the caller goes away, and, in another process, the deadline passes
    // Then: the spawn is vetoed either way: no child, no request, nothing left
    #[tokio::test(flavor = "multi_thread")]
    async fn a_withdrawal_in_the_middle_of_a_launch_leaves_no_child() {
        let rig = Direct::new().await;
        let hold = hold_spawns_for_tests(true).unwrap();
        let task = rig.title("o-launch");
        hold.reached().await;
        let registered = rig.ledger.child_stats().registered;
        task.abort();
        let _ = task.await;
        hold.release();
        sdk::wait_retired().await;
        assert_eq!(
            rig.ledger.child_stats().registered,
            registered,
            "no child was spawned"
        );
        assert!(rig.mock.requests().is_empty());
        rig.assert_clean().await;
        hold_spawns_for_tests(false);
    }

    // Given: a launch held just before its child is spawned, and a deadline that passes while it is
    // When: the launch is let go
    // Then: the spawn is vetoed by the deadline: an explicit error, no child, no request
    //
    // The clock is the runtime's own and paused (a launch before its spawn waits on nothing real),
    // so the deadline passes exactly when the test advances it, not after a wait.
    #[tokio::test(start_paused = true)]
    async fn a_deadline_in_the_middle_of_a_launch_leaves_no_child() {
        let rig = Direct::new().await;
        let hold = hold_spawns_for_tests(true).unwrap();
        set_auxiliary_deadline_for_tests(Some(Duration::from_secs(30)));
        let task = rig.title("o-deadline");
        hold.reached().await;
        let registered = rig.ledger.child_stats().registered;
        tokio::time::advance(Duration::from_secs(31)).await;
        hold.release();
        let refused = task.await.unwrap().expect_err("the deadline passed");
        assert!(
            refused.to_string().contains("did not finish within"),
            "{refused}"
        );
        assert_eq!(
            rig.ledger.child_stats().registered,
            registered,
            "no child was spawned"
        );
        assert!(rig.mock.requests().is_empty());
        rig.assert_clean().await;
        hold_spawns_for_tests(false);
    }

    // Given: a request whose answer never comes (held at the mock) and a deadline
    // When: the deadline passes while it runs
    // Then: the tree is killed and confirmed gone, and the error says the request did not finish
    #[tokio::test(flavor = "multi_thread")]
    async fn a_deadline_while_the_request_runs_kills_the_tree_and_says_so() {
        let rig = Direct::new().await;
        set_auxiliary_deadline_for_tests(Some(Duration::from_secs(8)));
        rig.mock.hold_response(1);
        let refused = rig
            .title("o-run")
            .await
            .unwrap()
            .expect_err("the deadline passed");
        assert!(
            refused.to_string().contains("did not finish within"),
            "{refused}"
        );
        assert_eq!(rig.mock.requests().len(), 1);
        rig.assert_clean().await;
    }

    // Given: a review held at the mock
    // When: the run it belongs to is deleted
    // Then: the review is withdrawn, its tree is gone, and nothing more reaches the upstream
    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_the_run_withdraws_its_review() {
        let rig = Direct::new().await;
        rig.mock.structured_answer(json!({"verdict": "approve"}));
        rig.mock.hold_response(1);
        let (client, auth) = (Arc::clone(&rig.client), rig.auth.clone());
        let request = Direct::request("run-forgotten", RequestPurpose::EscalationReview, true);
        let review = tokio::spawn(async move { client.send(&auth, &request).await });
        rig.mock.wait_requests(1).await;
        sdk::forget_run("run-forgotten");
        review.await.unwrap().expect_err("withdrawn");
        rig.assert_clean().await;
        assert_eq!(rig.mock.requests().len(), 1);
    }

    // Given: a run whose own session waits for its next input, and a review of that run
    // When: the review is answered and the run's next turn is sent
    // Then: the run's session is the same process, nothing was written to it by the review, and
    //       the next turn reuses the whole previous input (input-derived cache)
    #[tokio::test(flavor = "multi_thread")]
    async fn a_review_in_the_middle_of_a_run_leaves_its_session_and_its_prefix_alone() {
        let rig = Direct::new().await;
        rig.mock.structured_answer(json!({"verdict": "approve"}));
        let mut first = Direct::request("run-owned", RequestPurpose::Agent, false);
        first.messages = vec![
            text(MessageRole::System, "run system"),
            text(
                MessageRole::User,
                &format!("hello {}", "shared paragraph ".repeat(80)),
            ),
        ];
        let answered = rig
            .client
            .send(&rig.auth, &first)
            .await
            .expect("the run's turn");
        let leaders = |rig: &Direct| {
            let mut ids: Vec<_> = rig
                .ledger
                .children()
                .iter()
                .filter_map(|c| c.leader)
                .collect();
            ids.sort_unstable();
            ids
        };
        let before = leaders(&rig);
        let sent = rig.mock.requests().len();
        let review = Direct::request("run-owned", RequestPurpose::EscalationReview, true);
        rig.client
            .send(&rig.auth, &review)
            .await
            .expect("the review");
        sdk::wait_retired().await;
        assert_eq!(
            leaders(&rig),
            before,
            "the run's session is the same process"
        );
        assert_eq!(rig.mock.requests().len(), sent + 1);

        let mut next = first.clone();
        next.messages.push(answered.message);
        next.messages.push(text(MessageRole::User, "and again"));
        rig.client
            .send(&rig.auth, &next)
            .await
            .expect("the next turn");
        let requests = rig.mock.requests();
        let (previous, follow_up) = (&requests[0], &requests[sent + 1]);
        let tolerance = 32 * mock::BYTES_PER_TOKEN;
        assert!(
            follow_up.cached_bytes + tolerance >= previous.prompt_bytes,
            "the next turn reused {} of {} input bytes",
            follow_up.cached_bytes,
            previous.prompt_bytes
        );
        assert_eq!(leaders(&rig), before, "still the same session");
        sdk::release_run("run-owned");
        rig.mock.release();
        rig.assert_clean().await;
    }

    fn host_specs() -> Vec<providers::ToolSpec> {
        [FAIL, SHOT, READ, BIG]
            .into_iter()
            .map(|name| providers::ToolSpec {
                name: name.into(),
                description: HOST_TOOL_DESCRIPTION.into(),
                description_overridden: false,
                codex_nullable_closed_v1: false,
                input_schema: host_tool_schema(),
            })
            .collect()
    }

    // Given: a run whose own session is held in a tool call (the host has not answered it yet)
    // When: a review of that run is answered in the middle of the wait, then the tool result and
    //       a normal question follow
    // Then, on the requests the Claude Code really sent (not on the cache numbers alone): the run
    //       is the same process and session throughout; the review's request is the only one that
    //       offers the structured-output tool and none of the run's requests carries any of it;
    //       the run's instructions, its ordered catalog with the host's schemas, its messages and
    //       the call/result pair (same ID) are what the host sent, each request keeping every
    //       earlier one as an unchanged prefix; and each follow-up reuses the previous input
    #[tokio::test(flavor = "multi_thread")]
    async fn a_review_while_the_run_waits_for_a_tool_result_leaves_the_run_wire_alone() {
        use claude_agent_sdk_support::continuity::{
            HOST_INSTRUCTIONS, catalog, host_continuity_broken, host_messages, message_ids,
        };
        const REVIEW_TEXT: &str = "REVIEW-MARKER-7f3a the action under review";
        let rig = Direct::new().await;
        rig.mock.structured_answer(json!({"verdict": "approve"}));
        let owner = "run-waiting";
        let mut first = Direct::request(owner, RequestPurpose::Agent, false);
        first.tools = host_specs();
        first.messages = vec![
            text(MessageRole::System, HOST_INSTRUCTIONS),
            text(
                MessageRole::User,
                &format!(
                    r#"go [call-tool:{READ}:{{"path":"a.txt"}}] {}"#,
                    "A harmless shared paragraph. ".repeat(100)
                ),
            ),
        ];
        let called = rig
            .client
            .send(&rig.auth, &first)
            .await
            .expect("the run's call");
        let call_id = called
            .message
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            })
            .expect("the model asked for the tool");
        let leaders = |rig: &Direct| {
            let mut ids: Vec<_> = rig
                .ledger
                .children()
                .iter()
                .filter_map(|c| c.leader)
                .collect();
            ids.sort_unstable();
            ids
        };
        let before = (leaders(&rig), sdk::session_record_of(owner).unwrap());
        assert_ne!(
            before.1,
            sdk::SessionRecord::Absent,
            "the run holds its session"
        );

        // The review, in the middle of the wait.
        let mut review = Direct::request(owner, RequestPurpose::EscalationReview, true);
        review.messages = vec![
            text(MessageRole::System, "Judge the action."),
            text(MessageRole::User, REVIEW_TEXT),
        ];
        rig.client
            .send(&rig.auth, &review)
            .await
            .expect("the review");
        sdk::wait_retired().await;
        assert_eq!(
            (leaders(&rig), sdk::session_record_of(owner).unwrap()),
            before,
            "the run's process and session are the same"
        );

        // The tool result, then a normal question.
        let mut step = first.clone();
        step.messages.push(called.message.clone());
        step.messages.push(Message {
            role: MessageRole::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: call_id.clone(),
                content: vec![providers::ToolResultContent::Text {
                    text: "contents of a.txt".into(),
                }],
                is_error: false,
            }],
        });
        let stepped = rig
            .client
            .send(&rig.auth, &step)
            .await
            .expect("the step after the result");
        let mut normal = step.clone();
        normal.messages.push(stepped.message.clone());
        normal
            .messages
            .push(text(MessageRole::User, "second question"));
        rig.client
            .send(&rig.auth, &normal)
            .await
            .expect("the normal turn");
        assert_eq!(leaders(&rig), before.0, "still the same process");

        // What the Claude Code sent: the review sits between the call and the step.
        let all = rig.mock.requests();
        assert_eq!(all.len(), 4, "call, review, step, normal turn");
        let structured = |r: &mock::Recorded| r.tools.iter().any(|t| t == "StructuredOutput");
        assert_eq!(
            all.iter().map(structured).collect::<Vec<_>>(),
            [false, true, false, false],
            "the review arrived during the tool wait, and only it offers the structured output"
        );
        let run: Vec<&mock::Recorded> = [0, 2, 3].iter().map(|i| &all[*i]).collect();
        for request in &run {
            let wire = serde_json::to_string(&request.body).unwrap();
            assert!(
                !wire.contains("REVIEW-MARKER"),
                "the review's input is in a run request"
            );
            assert!(
                !wire.contains("StructuredOutput"),
                "the review's tool is in a run request"
            );
        }
        let review_wire = serde_json::to_string(&all[1].body).unwrap();
        assert!(!review_wire.contains(&call_id) && !review_wire.contains("a.txt"));

        // The host-owned input: instructions, ordered catalog with the host's schemas.
        let names = |r: &mock::Recorded| r.tools.clone();
        assert_eq!(
            names(run[0]),
            [FAIL, SHOT, READ, BIG].map(|n| format!("mcp__evorch__{n}")),
            "the host's order, as it sent it"
        );
        for request in &run {
            assert_eq!(names(request), names(run[0]));
            for tool in catalog(request) {
                assert_eq!(tool["description"], HOST_TOOL_DESCRIPTION);
                assert_eq!(tool["input_schema"], host_tool_schema());
            }
        }
        // The call and its result, with the one call ID, and the question after them.
        let expected = [
            ("user:text", ""),
            ("assistant:tool_use", call_id.as_str()),
            ("user:tool_result", call_id.as_str()),
            ("assistant:text", ""),
            ("user:text", ""),
        ];
        assert_eq!(
            message_ids(run[2]),
            expected.map(|(kind, id)| (kind.to_owned(), id.to_owned()))
        );
        let messages = host_messages(run[2]);
        assert_eq!(messages[1]["content"][0]["name"], "mcp__evorch__read");
        assert_eq!(messages[1]["content"][0]["input"], json!({"path": "a.txt"}));
        assert_eq!(
            messages[2]["content"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .trim_end(),
            "contents of a.txt"
        );
        assert_eq!(messages[4]["content"][0]["text"], "second question");

        // Each request keeps every earlier one as a prefix, and the cache covers it.
        let allowed = 32 * mock::BYTES_PER_TOKEN;
        let reused = |previous: &mock::Recorded, next: &mock::Recorded| {
            next.cached_bytes + allowed >= previous.prompt_bytes
        };
        for pair in run.windows(2) {
            assert_eq!(host_continuity_broken(pair[0], pair[1]), None);
            assert!(
                reused(pair[0], pair[1]),
                "the follow-up reused {} of {} input bytes",
                pair[1].cached_bytes,
                pair[0].prompt_bytes
            );
        }

        // The oracle is not vacuous: each way the wait could have disturbed the run is caught.
        let mutate = |change: &dyn Fn(&mut Value)| {
            let mut broken = run[2].clone();
            change(&mut broken.body);
            host_continuity_broken(run[1], &broken)
        };
        assert!(
            mutate(&|b| b["messages"].as_array_mut().unwrap().insert(
                1,
                json!({"role": "user", "content": [{"type": "text", "text": REVIEW_TEXT}]})
            ))
            .is_some(),
            "the review's input inserted into the run's history"
        );
        assert!(mutate(&|b| b["tools"].as_array_mut().unwrap().reverse()).is_some());
        assert!(
            mutate(&|b| b["tools"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name": "StructuredOutput"})))
            .is_some(),
            "the review's tool in the run's catalog"
        );
        assert!(
            mutate(&|b| b["messages"][2]["content"][0]["tool_use_id"] = json!("toolu_other"))
                .is_some()
        );
        assert!(
            mutate(&|b| b["messages"][2]["content"][0]["content"][0]["text"] = json!("x"))
                .is_some()
        );
        let mut cold = run[2].clone();
        cold.cached_bytes = 0;
        assert!(!reused(run[1], &cold), "a cold follow-up");
        sdk::release_run(owner);
        rig.mock.release();
        rig.assert_clean().await;
    }

    // Given: a search whose result lists no hit (the CLI still spent its inference)
    // When: the SDK client searches
    // Then: the search is an error, and the usage the SDK reported was handed to the caller once
    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_without_a_hit_is_an_error_that_still_counts_its_usage() {
        let rig = Direct::new().await;
        rig.mock.web_search(mock::SearchScript::new(
            "rust async",
            Vec::new(),
            "Nothing found.",
        ));
        let counted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&counted);
        let request = providers::HostedWebSearchRequest {
            model: MODEL.into(),
            query: "rust async".into(),
            max_results: None,
            reasoning_effort: None,
            observation: Some(ObservationContext {
                run_id: "run-search-usage".into(),
                purpose: RequestPurpose::WebSearch,
                ..Default::default()
            }),
            usage_sink: Some(Arc::new(move |usage| sink.lock().unwrap().push(usage))),
        };
        let search = rig.client.hosted_web_search().expect("the SDK can search");
        let refused = search
            .search(&rig.auth, &request)
            .await
            .expect_err("no hit is no answer");
        assert!(
            matches!(refused, providers::HostedWebSearchError::Provider(_)),
            "{refused:?}"
        );
        let counted = std::mem::take(&mut *counted.lock().unwrap());
        assert_eq!(counted.len(), 1, "the usage is counted once: {counted:?}");
        assert!(
            counted[0].input_tokens > 0 && counted[0].output_tokens > 0,
            "{counted:?}"
        );
        rig.assert_clean().await;
    }

    // Given: a search session that answers without making a search, with reported usage
    // When: the SDK client searches
    // Then: the search is a tool error, and the usage is still handed to the caller once
    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_without_search_is_an_error_that_still_counts_its_usage() {
        let rig = Direct::new().await;
        let mut script = mock::SearchScript::new(
            "rust async",
            vec![("https://example.test/source".into(), "Source".into())],
            "I know this already.",
        );
        script.skip_search = true;
        rig.mock.web_search(script);
        let counted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&counted);
        let request = providers::HostedWebSearchRequest {
            model: MODEL.into(),
            query: "rust async".into(),
            max_results: None,
            reasoning_effort: None,
            observation: Some(ObservationContext {
                run_id: "run-search-no-tool-usage".into(),
                purpose: RequestPurpose::WebSearch,
                ..Default::default()
            }),
            usage_sink: Some(Arc::new(move |usage| sink.lock().unwrap().push(usage))),
        };
        let search = rig.client.hosted_web_search().expect("the SDK can search");
        let refused = search
            .search(&rig.auth, &request)
            .await
            .expect_err("answer without search is not accepted");
        assert!(
            matches!(refused, providers::HostedWebSearchError::Provider(_)),
            "{refused:?}"
        );
        let counted = std::mem::take(&mut *counted.lock().unwrap());
        assert_eq!(counted.len(), 1, "usage is counted once: {counted:?}");
        assert!(
            counted[0].input_tokens > 0 && counted[0].output_tokens > 0,
            "{counted:?}"
        );
        rig.assert_clean().await;
    }
}

// ---- the reasoning effort of an auxiliary session -------------------------------------------

// Given: a model the launched Claude Code reports as taking no effort (a budgeted-thinking
//        model), listed by the profile, and a title that names it together with an effort
// When: the title is asked for
// Then: the session that was started for it is judged by its own report before the question: the
//       request is refused with the model and the effort named, nothing reaches the upstream, and
//       no process, scratch directory or counted tree is left
#[tokio::test(flavor = "multi_thread")]
async fn an_auxiliary_session_whose_report_does_not_take_the_effort_is_refused_and_retired() {
    const BUDGETED: &str = "claude-haiku-4-5";
    let aux = Aux::build(false, false, |config| {
        let profile = config.providers.get_mut(PROFILE).unwrap();
        profile
            .models
            .push(config::ModelEntryConfig::enabled(BUDGETED));
    })
    .await;
    let invocation = AgentInvocationContext {
        model_preference: Some(runtime::ModelPreference {
            profile: PROFILE.into(),
            model: Some(BUDGETED.into()),
            reasoning_effort: Some("high".into()),
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        ..Aux::invocation("auto-title:effort", RequestPurpose::Title)
    };

    let refused = aux
        .model
        .complete(
            &invocation,
            Role::Worker,
            &[text(MessageRole::User, "Title this please")],
            &[],
        )
        .await
        .expect_err("the session's own report does not take the effort");

    let reason = refused.to_string();
    assert!(
        reason.contains("reasoning effort \"high\"") && reason.contains(BUDGETED),
        "{reason}"
    );
    assert!(
        aux.mock.requests().is_empty(),
        "nothing reached the upstream"
    );
    aux.assert_clean().await;
}
