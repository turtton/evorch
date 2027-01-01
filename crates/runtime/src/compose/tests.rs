use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use config::{GenerationOverridesConfig, RoleBindingConfig, RouteCandidateConfig, RoutingConfig};
use model::{ApiProtocol, ModelCatalog, ProviderType};
use providers::{
    ChatRequest, ChatResponse, ContentBlock, DeltaStream, FinishReason, Message, ProviderAuth,
    ProviderCapabilities, ProviderClient, ProviderError, Role as MessageRole, Usage,
};
use routing::{ComposedProvider, ComposedProviders, CredentialRef, ProviderProfile, Router};

use super::*;

mod additional_roles;
mod anthropic_output_limits;
mod capabilities;
mod category;
mod chains;
mod checkpoint;
mod compaction_window;
mod continuation_sdk;
mod edit_tools;
mod failure_display;
mod fallback;
mod generation_refusal;
mod hosted_search;
mod image_generation;
mod image_input_capability;
mod image_targets;
mod live;
mod model_kinds;
mod official_compaction;
mod output_limit_refresh;
mod output_limits;
mod preference;
mod quota_stop;
mod reasoning_continuation;
mod reasoning_pins;
mod resident_wait;
mod responses_replay;
mod run_backend;
mod sdk_boundary;
mod sdk_recovery;
mod sdk_unsent_refusal;
mod setup_required;
mod slot_mode;
mod speed;
mod structured;
mod switch;
mod tool_input_secret;
mod unavailable_member;

#[derive(Clone)]
struct StubClient {
    result: Result<ChatResponse, ProviderError>,
    requests: Arc<Mutex<Vec<ChatRequest>>>,
}

#[async_trait]
impl ProviderClient for StubClient {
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

    async fn send(
        &self,
        _auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        // What a provider adapter's observer does with the context it is given.
        if let Some(log) = request
            .observation
            .as_ref()
            .and_then(|observation| observation.attempts.as_ref())
        {
            log.started(providers::AttemptRecord {
                request_id: "req-stub".into(),
                provider: "stub".into(),
                profile: None,
                protocol: "stub-protocol".into(),
                model: request.model.clone(),
                streaming: false,
                outcome: providers::AttemptOutcome::Pending,
            });
        }
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request.clone());
        self.result.clone()
    }

    async fn stream(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        Err(ProviderError::Request("stream unsupported".to_string()))
    }
}

fn response() -> ChatResponse {
    ChatResponse {
        usage_reported: true,
        message: Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::Text {
                text: "done".to_string(),
            }],
        },
        usage: Usage::default(),
        finish_reason: FinishReason::Stop,
    }
}

fn profile(default_model: &str, models: &[&str]) -> ProviderProfile {
    ProviderProfile {
        name: "local".to_string(),
        provider_type: ProviderType::OpenAiCompatible,
        api_protocol: ApiProtocol::OpenAiCompletions,
        base_url: "http://127.0.0.1:1/v1".to_string(),
        credential: CredentialRef::Env {
            var: "TEST_KEY".to_string(),
        },
        models: models.iter().map(ToString::to_string).collect(),
        default_model: default_model.to_string(),
        reasoning_replay: Default::default(),
        edit_tool: Default::default(),
        new_run_backend: None,
        backend_explicit: false,
        sdk_setup: None,
    }
}

fn routed_model(
    result: Result<ChatResponse, ProviderError>,
    default_model: &str,
    route_model: Option<&str>,
) -> (RoutedModel, Arc<Mutex<Vec<ChatRequest>>>) {
    routed_model_with_effort(result, default_model, route_model, None)
}

fn routed_model_with_effort(
    result: Result<ChatResponse, ProviderError>,
    default_model: &str,
    route_model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> (RoutedModel, Arc<Mutex<Vec<ChatRequest>>>) {
    routed_model_with_speed(
        result,
        default_model,
        route_model,
        reasoning_effort,
        Default::default(),
    )
}

/// Like [`routed_model_with_effort`], with the only candidate of the route running at `speed`.
fn routed_model_with_speed(
    result: Result<ChatResponse, ProviderError>,
    default_model: &str,
    route_model: Option<&str>,
    reasoning_effort: Option<&str>,
    speed: config::ModelSpeed,
) -> (RoutedModel, Arc<Mutex<Vec<ChatRequest>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let profile = profile(
        default_model,
        &[default_model, route_model.unwrap_or(default_model)],
    );
    let mut catalog = ModelCatalog::new();
    catalog.merge_discovered(profile.models.clone());
    let router = Router::new(
        vec![profile.clone()],
        &RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes: BTreeMap::from([(
                "worker".to_string(),
                vec![RouteCandidateConfig {
                    profile: "local".to_string(),
                    model: route_model.map(ToString::to_string),
                    auto: false,
                    daybreak: Default::default(),
                    speed,
                }],
            )]),
        },
        catalog,
    )
    // SAFE-EXPECT: fixture profile, route, and catalog are constructed together above.
    .expect("valid routed model fixture");
    let providers = BTreeMap::from([(
        "local".to_string(),
        ComposedProvider {
            profile,
            client: Arc::new(StubClient {
                result,
                requests: Arc::clone(&requests),
            }),
            auth: ProviderAuth::new("secret-never-rendered"),
            subscription: None,
        },
    )]);
    let model = RoutedModel::new(
        ComposedProviders { router, providers },
        config::AgentsConfig {
            worker: config::WorkerBindingConfig {
                base: RoleBindingConfig {
                    models: reasoning_effort
                        .map(|effort| vec![config::ChainEntryConfig::with_effort("worker", effort)])
                        .unwrap_or_default(),
                    generation: GenerationOverridesConfig {
                        temperature: Some(0.25),
                        max_tokens: Some(321),
                    },
                    ..RoleBindingConfig::default()
                },
                ..config::WorkerBindingConfig::default()
            },
            ..config::AgentsConfig::default()
        },
    );
    model
        .verification
        .set(BTreeMap::from([(
            "local".into(),
            Ok(model.providers["local"].profile.models.clone()),
        )]))
        .unwrap();
    (model, requests)
}

async fn complete(model: &RoutedModel, run_id: &str) -> Result<ChatResponse, RuntimeError> {
    model
        .complete(
            &AgentInvocationContext {
                summary_stage: Default::default(),
                video_history: Default::default(),
                sdk_boundary: None,
                model_system_destination: None,
                review_basis: None,
                btw: None,
                attempts: None,
                turn: None,
                category: None,
                run_id: run_id.to_string(),
                model_preference: None,
                purpose: Default::default(),
                cache_observation: None,
            },
            Role::Worker,
            &[Message {
                role: MessageRole::User,
                content: vec![ContentBlock::Text {
                    text: "work".to_string(),
                }],
            }],
            &[],
        )
        .await
}

// Given: worker binding の生成設定と default model を持つ stub provider
// When: RoutedModel.complete を呼ぶ
// Then: route/model/history/settings/run observation が ChatRequest に写される
#[tokio::test]
async fn complete_builds_request_from_binding_and_route() {
    let (model, requests) = routed_model(Ok(response()), "local-model", None);

    let result = complete(&model, "run-7").await;

    assert_eq!(result, Ok(response()));
    let recorded = requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].model, "local-model");
    assert_eq!(recorded[0].temperature, Some(0.25));
    assert_eq!(recorded[0].max_tokens, Some(321));
    assert_eq!(
        recorded[0]
            .observation
            .as_ref()
            .map(|value| value.run_id.as_str()),
        Some("run-7")
    );
}

#[tokio::test]
async fn complete_forwards_reasoning_effort_when_route_candidate_configures_it() {
    for (configured, expected) in [
        (Some("high"), Some("high".to_owned())),
        (Some("medium"), Some("medium".to_owned())),
        (Some("xhigh"), Some("xhigh".to_owned())),
        (None, None),
    ] {
        // Given: worker のチェーン要素に推論強度を指定または省略する。
        let (model, requests) =
            routed_model_with_effort(Ok(response()), "local-model", None, configured);
        // When: 既存の composition adapter 経由で完了を要求する。
        let result = complete(&model, "run-effort").await;
        // Then: provider に届く request が指定強度を保持する。
        assert_eq!(result, Ok(response()));
        let recorded = requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(recorded[0].reasoning_effort, expected);
    }
}

// Given: secret を含む provider error を返す stub client
// When: RoutedModel.complete が失敗する
// Then: status and route identity survive while the authentication secret is scrubbed.
#[tokio::test]
async fn complete_redacts_provider_error_detail() {
    let (mut model, _) = routed_model(
        Err(ProviderError::Http {
            status: 401,
            body: "bad key sk-secret-value".into(),
        }),
        "local-model",
        None,
    );

    model
        .providers
        .get_mut("local")
        .expect("local profile")
        .auth = ProviderAuth::new("sk-secret-value");
    let error = complete(&model, "run-8")
        .await
        .expect_err("provider failure");

    let RuntimeError::Model { reason } = error else {
        panic!("expected model error");
    };
    assert!(reason.contains("401"), "{reason}");
    assert!(reason.contains("profile=local"), "{reason}");
    assert!(reason.contains("bad key ***"), "{reason}");
    assert!(!reason.contains("sk-secret-value"));
}

#[tokio::test]
async fn complete_reports_timeout_reason() {
    // Given: a provider that times out.
    let (model, _) = routed_model(Err(ProviderError::Timeout), "local-model", None);
    // When: completing a request.
    let error = complete(&model, "run-timeout").await.expect_err("timeout");
    // Then: the timeout kind remains visible.
    assert!(error.to_string().contains("timed out"), "{error}");
}

// Given: worker logical model が local profile の default model に解決される adapter
// When: selected_model を呼ぶ
// Then: profile/model_id 形式の identity を返す
#[test]
fn selected_model_formats_profile_and_model() {
    let (model, _) = routed_model(Ok(response()), "local-model", None);

    assert_eq!(
        model.selected_model(Role::Worker, None),
        "local/local-model"
    );
}

// Given: 推論強度を持つ worker のチェーン要素 / When: 選択中の推論強度を問い合わせる
// Then: 要素の値を返し、未指定の要素では None になる
#[test]
fn selected_reasoning_effort_reports_route_candidate() {
    let (model, _) = routed_model_with_effort(Ok(response()), "local-model", None, Some("high"));
    assert_eq!(
        model
            .selected_reasoning_effort(Role::Worker, None)
            .as_deref(),
        Some("high")
    );
    let (model, _) = routed_model(Ok(response()), "local-model", None);
    assert_eq!(model.selected_reasoning_effort(Role::Worker, None), None);
}

// Given: route candidate の model override と別 default model を持つ profile
// When: 同じ run を二度、別 run を一度 complete する
// Then: 同一 run はピンした override を維持し、別 run も候補の override を使う
#[tokio::test]
async fn complete_keeps_affinity_per_run_id() {
    let (model, requests) = routed_model(Ok(response()), "default-model", Some("route-model"));

    assert_eq!(complete(&model, "run-a").await, Ok(response()));
    assert_eq!(complete(&model, "run-a").await, Ok(response()));
    assert_eq!(complete(&model, "run-b").await, Ok(response()));

    let models = requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(|request| request.model.clone())
        .collect::<Vec<_>>();
    assert_eq!(models, ["route-model", "route-model", "route-model"]);
}

#[tokio::test]
async fn preflight_chain_preserves_live_affinity_without_inference() {
    let (model, requests) = routed_model(Ok(response()), "default-model", Some("route-model"));
    assert_eq!(complete(&model, "live-run").await, Ok(response()));
    let before = model.affinity.lock().unwrap().clone();

    let routes = model
        .preflight_chain("worker", &[config::ChainEntryConfig::route("worker")])
        .unwrap();

    assert_eq!(
        routes,
        [routing::ResolvedRoute {
            profile: "local".into(),
            model_id: "route-model".into(),
            attributes: Default::default(),
        }]
    );
    assert_eq!(*model.affinity.lock().unwrap(), before);
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[test]
fn sdk_rejection_release_wraps_control_errors_without_exposing_their_text() {
    let causes = [
        RuntimeError::ModelSwitch {
            selected: "private-model".to_owned(),
            resummarize: false,
            member: None,
            last_failure: Some("private upstream detail".to_owned()),
        },
        RuntimeError::ResponsesScopeChanged {
            actual: None,
            selected: "private-scope".to_owned(),
        },
    ];

    for cause in causes {
        let error = sdk_rejection_release_error(cause.clone());
        assert!(matches!(
            &error,
            RuntimeError::SdkRejectionReleaseFailed { .. }
        ));
        assert_eq!(
            error.to_string(),
            "the rejected SDK tool batch could not be safely released"
        );
        assert!(!error.to_string().contains("private"));
        let source = std::error::Error::source(&error).expect("control result stays typed");
        let source = source
            .downcast_ref::<Box<RuntimeError>>()
            .expect("boxed RuntimeError is the source");
        assert_eq!(source.as_ref(), &cause);
    }

    let model = RuntimeError::Model {
        reason: "ordinary model failure".to_owned(),
    };
    assert_eq!(
        sdk_rejection_release_error(model.clone()),
        model,
        "Model errors retain their existing behavior"
    );
}
