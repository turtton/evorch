//! A Custom provider's Fast follows the `supports_fast` of the provider's settings through the
//! production core composition (`BootstrappedHost`, real `SettingsArea`, real config file and
//! real project model): Routing's view follows a save at once, while the chat picker's choices
//! (the applied project model) change only when the models are reloaded explicitly.
//!
//! Nothing here contacts a provider: the saved provider points at a closed loopback port, the
//! project model is only composed (never asked), and no quota is read because no client asks for
//! it. Every wait observes an event of the core.
use async_trait::async_trait;
use std::sync::Arc;
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::{
    commands::{Command, CommandResult},
    envelope::{ReplyEnvelope, ReplyPayload, ReplyResult, RequestBody, RequestEnvelope},
    events::{Subscribe, SubscriptionScope, UiEvent},
    ids::{OperationId, ProjectId, RequestId, SessionId},
    namespaces::settings::*,
    operation::OperationState,
    queries::{Query, QueryReply},
};

/// The one process-wide variable the saved provider names. Real value never leaves the
/// process, and no request is made with it.
const KEY_ENV: &str = "EVORCH_E2E_CUSTOM_FAST_KEY";

struct Idle;
#[async_trait]
impl runtime::AgentModel for Idle {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        std::future::pending().await
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "custom-fast".into()
    }
}

struct Unisolated;
impl runtime::SandboxFactory for Unisolated {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

async fn ask(http: &reqwest::Client, root: &str, id: &str, body: RequestBody) -> ReplyEnvelope {
    http.post(format!("{root}/api/v1/request"))
        .header("Origin", root)
        .json(&RequestEnvelope {
            request_id: RequestId::new(id).unwrap(),
            session_id: SessionId::new("custom-fast").unwrap(),
            body,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn query(reply: ReplyEnvelope) -> SettingsReply {
    match reply.result {
        ReplyResult::Success(ReplyPayload::Query(QueryReply::Settings(reply))) => reply,
        other => panic!("{other:?}"),
    }
}

fn snapshot(reply: ReplyEnvelope) -> SettingsSnapshot {
    match query(reply) {
        SettingsReply::Settings(snapshot) => *snapshot,
        other => panic!("{other:?}"),
    }
}

fn accepted(reply: ReplyEnvelope) -> OperationId {
    match reply.result {
        ReplyResult::Success(ReplyPayload::Command(reply)) => match reply.result.map(|b| *b) {
            Some(CommandResult::Settings(SettingsResult::Operation(view))) => {
                view.operation.operation_id
            }
            other => panic!("{other:?}"),
        },
        other => panic!("the command was not accepted: {other:?}"),
    }
}

async fn ended(
    events: &mut workbench_host::subscriptions::Subscription,
    id: &OperationId,
) -> OperationState {
    loop {
        let envelope = events.recv().await.expect("the subscription is open");
        if let UiEvent::Settings(SettingsEvent::SettingsOperationCompleted { operation }) =
            envelope.event
            && &operation.operation.operation_id == id
        {
            return operation.operation.state;
        }
    }
}

fn model(id: &str) -> ModelInput {
    ModelInput {
        id: id.into(),
        enabled: true,
        kind: None,
        context_override: None,
    }
}

fn provider(supports_fast: bool) -> ProviderInput {
    ProviderInput::OpenaiCompatible {
        name: "local".into(),
        kind: OpenaiCompatibleKind::OpenaiCompatible,
        base_url: "http://127.0.0.1:9/v1".into(),
        credential: CredentialRef::Env {
            var: KEY_ENV.into(),
        },
        models: vec![model("m")],
        excluded_models: vec![],
        default_model: "m".into(),
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
        supports_fast,
    }
}

/// The chat picker's reach for `local`: what the applied project model says.
async fn picker_reach(
    http: &reqwest::Client,
    url: &str,
    id: &str,
) -> workbench_protocol::model_attributes::AttributeReach {
    let choices = match query(
        ask(
            http,
            url,
            id,
            RequestBody::Query(Query::Settings(SettingsQuery::ModelChoices {
                project: ProjectId::new("custom").unwrap(),
            })),
        )
        .await,
    ) {
        SettingsReply::ModelChoices(choices) => choices,
        other => panic!("{other:?}"),
    };
    choices
        .profiles
        .iter()
        .find(|profile| profile.name == "local")
        .unwrap_or_else(|| panic!("local is offered: {choices:?}"))
        .attributes
}

/// Routing's reach for `local`: what the settings view of the saved file says.
async fn routing_reach(
    http: &reqwest::Client,
    url: &str,
    id: &str,
) -> workbench_protocol::model_attributes::AttributeReach {
    let view = match query(
        ask(
            http,
            url,
            id,
            RequestBody::Query(Query::Settings(SettingsQuery::GetBindingSettings {
                profile: None,
            })),
        )
        .await,
    ) {
        SettingsReply::BindingSettings(view) => *view,
        other => panic!("{other:?}"),
    };
    view.providers
        .iter()
        .find(|provider| provider.name == "local")
        .expect("local is listed")
        .attributes
}

async fn current(http: &reqwest::Client, url: &str, id: &str) -> SettingsSnapshot {
    snapshot(
        ask(
            http,
            url,
            id,
            RequestBody::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {})),
        )
        .await,
    )
}

// Given: a real core with a project whose model is composed from a Custom provider that has not
//        turned Fast on
// When: Fast is turned on in the provider's settings and saved, and then the models are reloaded
// Then: after the save the file and Routing say it is on, the snapshot says the save is not
//       applied yet, and the project's picker choices still say it is not enabled; after the
//       reload the picker choices say it is on and the save is applied
#[tokio::test(flavor = "multi_thread")]
async fn the_picker_follows_a_custom_fast_save_only_after_the_models_are_reloaded() {
    // SAFETY: Category 13 — library contract. This dedicated test binary has one test, so no
    // other thread reads or writes KEY_ENV while the host composes the project's model.
    unsafe { std::env::set_var(KEY_ENV, "fixture-custom-fast-key") };

    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    let project_root = root.join("project");
    std::fs::create_dir(&project_root).unwrap();
    let mut document = workspace_state::SidebarDocument::default();
    document
        .sidebar
        .add_project(
            workspace_state::ProjectId::new("custom"),
            "custom",
            &project_root,
        )
        .unwrap();
    let store = workspace_state::SidebarStore::new(root.join("sidebar.json"));
    let lock = store.lock().unwrap();
    store.write(&lock, &document).unwrap();
    drop(lock);
    std::fs::write(
        root.join("config.toml"),
        format!(
            "version = 3\n\
[providers.local]\n\
type = 'openai-compatible'\n\
base_url = 'http://127.0.0.1:9/v1'\n\
api_key_env = '{KEY_ENV}'\n\
models = ['m']\n\
default_model = 'm'\n"
        ),
    )
    .unwrap();

    let mut boot = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: dir.sockets().to_path_buf(),
        },
        TestSeams {
            model: Arc::new(Idle),
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    let mut events = boot
        .host
        .lock()
        .unwrap()
        .projection()
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .unwrap();
    let identity = core_instance::ConfigIdentity::new(&root.join("identity")).unwrap();
    let instance = evorch_core::instance::Instance::acquire(
        &core_instance::LaunchGuard::acquire(&identity).unwrap(),
        dir.sockets(),
    )
    .unwrap();
    let backend = Arc::new(evorch_core::backend::HostBackend::new(
        boot.host.clone(),
        instance.identity.clone(),
    ));
    let web = workbench_web::WebServer::start(
        workbench_web::WebServerConfig {
            enabled: true,
            bind: ([127, 0, 0, 1], 0).into(),
            ..Default::default()
        },
        backend,
    )
    .await
    .unwrap()
    .unwrap();
    let url = format!("http://{}", web.local_addr());
    let http = reqwest::Client::new();

    // The project's model is composed by this first question: Fast is not enabled.
    let before = picker_reach(&http, &url, "choices-before").await;
    assert!(before.fast && before.fast_not_enabled, "{before:?}");
    assert!(
        routing_reach(&http, &url, "routing-before")
            .await
            .fast_not_enabled
    );

    // Fast is turned on and saved: the file and Routing follow, the applied model does not.
    let snapshot = current(&http, &url, "snapshot-before").await;
    let id = OperationId::new("save-fast").unwrap();
    let saved = ask(
        &http,
        &url,
        "save-fast",
        RequestBody::Command(Command::Settings(SettingsCommand::SaveProvider(Box::new(
            SaveProvider {
                sign_in: None,
                api_key: None,
                operation_id: id.clone(),
                expected_revision: snapshot.revision,
                original_name: Some("local".into()),
                provider: provider(true),
                management_key: None,
            },
        )))),
    )
    .await;
    assert_eq!(accepted(saved), id);
    assert_eq!(ended(&mut events, &id).await, OperationState::Ready);

    let after_save = current(&http, &url, "snapshot-saved").await;
    assert!(after_save.pending_apply(), "the save is not applied yet");
    assert_ne!(
        after_save.applied_revision,
        Some(after_save.revision.clone())
    );
    assert!(
        after_save
            .providers
            .iter()
            .any(|view| view.name == "local" && view.supports_fast)
    );
    assert!(
        !routing_reach(&http, &url, "routing-saved")
            .await
            .fast_not_enabled
    );
    assert!(
        picker_reach(&http, &url, "choices-saved")
            .await
            .fast_not_enabled,
        "the applied project model is the one of before the save"
    );

    // The explicit reload moves the picker to the saved value.
    let reload = OperationId::new("reload").unwrap();
    let accepted_reload = ask(
        &http,
        &url,
        "reload",
        RequestBody::Command(Command::Settings(SettingsCommand::ReloadModels(
            ReloadModels {
                operation_id: reload.clone(),
            },
        ))),
    )
    .await;
    assert_eq!(accepted(accepted_reload), reload);
    assert_eq!(ended(&mut events, &reload).await, OperationState::Ready);
    let after_reload = current(&http, &url, "snapshot-reloaded").await;
    assert_eq!(
        after_reload.applied_revision,
        Some(after_reload.revision.clone())
    );
    assert!(
        !picker_reach(&http, &url, "choices-reloaded")
            .await
            .fast_not_enabled
    );

    drop(web);
    boot.shutdown().await.unwrap();
    // SAFETY: Category 13 — library contract. Same single-test binary; the host is shut down.
    unsafe { std::env::remove_var(KEY_ENV) };
}
