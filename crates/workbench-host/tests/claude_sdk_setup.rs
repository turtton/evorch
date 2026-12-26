//! The Settings assistant on a managed Claude provider, through a real core (ADR 0048): the
//! assistant is refused until the provider is signed in, the sign-in made in that same core is
//! enough to start it (no restart), and the run it starts is served by the Claude Agent SDK. Each
//! scenario runs in a child process with no session bus, so no keychain is reachable.
//!
//! The sign-in and the run go to a loopback TLS stand-in of the official hosts. Like the SDK E2E
//! these need the pinned bundle (`EVORCH_CLAUDE_AGENT_SDK_BUNDLE`) and fail, never skip, without it.

#![cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
))]

#[path = "../../providers/tests/claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "../../providers/tests/claude_agent_sdk_bridge/profile.rs"]
mod profile;

use std::{path::PathBuf, sync::Arc};

use event_bus::{AgentRunPhase, EventKind, LifecycleEvent, WaitingCause};
use mock::Mock;
use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
use profile::Profile;
use providers::provider::claude_agent_sdk::{
    LoopbackUpstream, ManagedProfile, Readiness, managed_root, redirect_live_launches_to,
    set_managed_bundle_for_tests, sign_in_trees,
};
use serde_json::json;
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost};
use workbench_protocol::{
    commands::{Command, CommandResult},
    conversation::{ConversationCommand, ConversationResult, StartSetup},
    errors::{ErrorCode, RetryAdvice},
    events::{Subscribe, SubscriptionScope, UiEvent},
    ids::{OperationId, SubmissionId, ThreadId},
    namespaces::{
        auth::{
            AuthCommand, AuthEvent, AuthQuery, AuthReply, LoginInputOutcome, SecretValue,
            StartLogin, SubmitLoginInput,
        },
        settings::{SettingsQuery, SettingsReply, SettingsRevision, SettingsSnapshot},
    },
    operation::OperationState,
    queries::{Query, QueryReply},
};

const LOCAL_KEY: &str = "EVORCH_CLAUDE_SETUP_TEST_TOKEN";
const LOCAL_MODEL: &str = "local-fixture";
const CLAUDE_MODEL: &str = "claude-sonnet-5-5";

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

fn run_in_a_child(fixture: &str) {
    let dir = tempfile::tempdir().unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", fixture, "--ignored", "--nocapture"])
        .env(LOCAL_KEY, "fixture-token")
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("XDG_CACHE_HOME", dir.path())
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/evorch-test-bus",
        )
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}

const CLAUDE_PROVIDER: &str = "[providers.claude]\n\
type = 'anthropic-subscription'\n\
credential = { type = 'keyring', service = 'evorch', account = 'claude' }\n\
models = ['claude-sonnet-5-5']\n\
default_model = 'claude-sonnet-5-5'\n";

/// The directories of a world: a project, a config directory and the ownership root.
fn prepare_dirs(root: &std::path::Path, config: &str) {
    std::fs::create_dir(root.join("project")).unwrap();
    std::fs::create_dir(root.join("config")).unwrap();
    std::fs::write(root.join("config").join("config.toml"), config).unwrap();
}

fn options_in(root: &std::path::Path, sockets: &std::path::Path) -> BootstrapOptions {
    BootstrapOptions {
        project_root: root.join("project").canonicalize().unwrap(),
        config_dir: root.join("config"),
        ownership_root: sockets.into(),
    }
}

struct World {
    core: Option<BootstrappedHost>,
    stand_in: Mock,
    profile: Profile,
    code: String,
    config_dir: PathBuf,
    events: workbench_host::subscriptions::Subscription,
    _dir: Option<test_socket_dir::SplitDir>,
    _profile_dir: tempfile::TempDir,
}

impl World {
    fn core(&self) -> &BootstrappedHost {
        self.core.as_ref().expect("a running core")
    }

    async fn open(
        options: &BootstrapOptions,
    ) -> (
        BootstrappedHost,
        workbench_host::subscriptions::Subscription,
    ) {
        let core = BootstrappedHost::open_with_test_sandbox(
            options.clone(),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        )
        .await
        .unwrap();
        let events = core
            .host
            .lock()
            .unwrap()
            .projection()
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .unwrap();
        (core, events)
    }

    /// A world over directories of its own.
    async fn boot(config: &str) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        prepare_dirs(dir.path(), config);
        let (root, sockets) = (dir.path().to_owned(), dir.sockets().to_owned());
        Self::boot_in(&root, &sockets, Some(dir)).await
    }

    /// A world over directories that exist already (`prepare_dirs`), which another process may
    /// own and a successor will open again.
    async fn boot_in(
        root: &std::path::Path,
        sockets: &std::path::Path,
        keep: Option<test_socket_dir::SplitDir>,
    ) -> Self {
        let bundle = std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE").expect(
            "EVORCH_CLAUDE_AGENT_SDK_BUNDLE must name the output of `nix build .#claude-agent-sdk-bridge`; these tests never skip",
        );
        set_managed_bundle_for_tests(Some(PathBuf::from(bundle)));
        let stand_in = Mock::start().await;
        let profile_dir = tempfile::Builder::new()
            .prefix("sg")
            .tempdir_in("/tmp")
            .unwrap();
        let profile = Profile::create(profile_dir.path(), "max", false);
        let ca = profile_dir.path().join("ca.pem");
        std::fs::write(&ca, &stand_in.ca_pem).unwrap();
        let code = profile::unique("synthetic-code");
        stand_in.enable_oauth("not-issued-yet", "not-issued-yet");
        stand_in.grant_code(&code, &profile.access, &profile.refresh);
        stand_in.oauth_profile(profile.service_profile(json!(false)));
        redirect_live_launches_to(Some(LoopbackUpstream::new(stand_in.addr, ca).unwrap()));

        let options = options_in(root, sockets);
        let config_dir = options.config_dir.clone();
        let (core, events) = Self::open(&options).await;
        Self {
            core: Some(core),
            stand_in,
            profile,
            code,
            config_dir,
            events,
            _dir: keep,
            _profile_dir: profile_dir,
        }
    }

    fn snapshot(&self) -> SettingsSnapshot {
        match self
            .core()
            .host
            .lock()
            .unwrap()
            .handle_query(
                &workbench_protocol::ids::SessionId::new("session").unwrap(),
                &Query::Settings(SettingsQuery::GetSettingsSnapshot {}),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Settings(SettingsReply::Settings(snapshot)) => *snapshot,
            other => panic!("{other:?}"),
        }
    }

    fn revision(&self) -> SettingsRevision {
        self.snapshot().revision
    }

    fn start_setup(
        &self,
        thread: &str,
        provider: &str,
        model: &str,
    ) -> Result<workbench_protocol::commands::CommandReply, workbench_protocol::WorkbenchError>
    {
        let expected_revision = self.revision();
        self.core().host.lock().unwrap().handle_command(
            Command::Conversation(ConversationCommand::StartSetup(StartSetup {
                summary_ref: None,
                thread: ThreadId::new(thread).unwrap(),
                submission_id: SubmissionId::new(format!("start-{thread}")).unwrap(),
                expected_revision,
                provider: provider.into(),
                model: model.into(),
            })),
            workbench_host::provenance::local_desktop(),
        )
    }

    /// Signs the provider `claude` in through the core's own commands, and returns once it is
    /// signed in.
    async fn sign_in(&mut self) {
        let core = self.core.as_ref().expect("a running core");
        let send = |command: AuthCommand| {
            core.host
                .lock()
                .unwrap()
                .handle_command(
                    Command::Auth(command),
                    workbench_host::provenance::local_desktop(),
                )
                .unwrap()
        };
        send(AuthCommand::StartLogin(StartLogin {
            draft: None,
            operation_id: op("login-1"),
            profile: "claude".into(),
        }));
        loop {
            let envelope = self.events.recv().await.expect("the subscription is open");
            if let UiEvent::Auth(AuthEvent::LoginChanged { login_id }) = envelope.event
                && login_id == op("login-1")
            {
                break;
            }
        }
        let url = match self
            .core()
            .host
            .lock()
            .unwrap()
            .handle_query(
                &workbench_protocol::ids::SessionId::new("session").unwrap(),
                &Query::Auth(AuthQuery::GetLogin {
                    login_id: op("login-1"),
                }),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Auth(AuthReply::Login(view)) => view.authorize_url.expect("a page"),
            other => panic!("{other:?}"),
        };
        let state = url
            .split(['?', '&'])
            .find_map(|pair| pair.strip_prefix("state="))
            .unwrap_or("stand-in-state-of-an-opaque-page")
            .to_owned();
        let reply = send(AuthCommand::SubmitLoginInput(SubmitLoginInput {
            login_id: op("login-1"),
            input: SecretValue::new(format!("{}#{state}", self.code)),
        }));
        assert!(matches!(
            reply.result.as_deref(),
            Some(CommandResult::Auth(
                workbench_protocol::namespaces::auth::AuthResult::LoginInput(
                    LoginInputOutcome::Accepted
                )
            ))
        ));
        loop {
            let envelope = self.events.recv().await.expect("the subscription is open");
            if let UiEvent::Auth(AuthEvent::AuthOperationCompleted { operation }) = envelope.event
                && operation.operation.operation_id == op("login-1")
            {
                assert_eq!(operation.operation.state, OperationState::Ready);
                break;
            }
        }
        assert_eq!(
            ManagedProfile::locate(&self.config_dir, "claude").readiness(None),
            Readiness::Ready(self.profile.account())
        );
    }

    fn assert_refused_for_sign_in(&self, thread: &str) {
        let refusal = self
            .start_setup(thread, "claude", CLAUDE_MODEL)
            .unwrap_err();
        assert_eq!(refusal.code, ErrorCode::Conflict);
        assert_eq!(refusal.retry, RetryAdvice::UserActionRequired);
        assert_eq!(
            refusal.message,
            event_bus::setup_required::sign_in_required("claude")
        );
        assert!(!refusal.message.contains("native"), "{refusal:?}");
    }

    /// Starts the assistant on `claude` and returns once the stand-in saw the SDK's request.
    async fn assert_runs_on_the_sdk(&self, thread: &str) {
        let reply = self.start_setup(thread, "claude", CLAUDE_MODEL).unwrap();
        assert!(matches!(
            reply.result.as_deref(),
            Some(CommandResult::Conversation(
                ConversationResult::SetupStarted { .. }
            ))
        ));
        self.stand_in.wait_requests(1).await;
        assert!(
            self.stand_in
                .seen_requests()
                .iter()
                .any(|(_, line)| line.starts_with("GET /api/oauth/profile")),
            "{:?}",
            self.stand_in.seen_requests()
        );
    }
}

#[test]
fn the_assistant_is_refused_until_the_managed_provider_signs_in_and_then_starts_without_a_restart()
{
    run_in_a_child("assistant_fixture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "invoked with an isolated environment by the parent test"]
async fn assistant_fixture() {
    let mut world = World::boot(&format!("version = 3\n{CLAUDE_PROVIDER}")).await;
    world.assert_refused_for_sign_in("setup-1");
    assert!(world.stand_in.seen_requests().is_empty());
    assert!(world.core().spawn_ledger.children().is_empty());
    world.sign_in().await;
    world.assert_runs_on_the_sdk("setup-2").await;
    assert_eq!(world.stand_in.requests().len(), 1, "one Messages request");
}

#[test]
fn a_verification_made_for_another_provider_does_not_hold_the_managed_provider_back() {
    run_in_a_child("another_provider_fixture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "invoked with an isolated environment by the parent test"]
async fn another_provider_fixture() {
    let local = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![ScriptedResponse::text_stream(
            "local-reply",
            LOCAL_MODEL,
            ["Hello from the other provider."],
        )],
        vec![LOCAL_MODEL.into()],
    );
    let config = format!(
        "version = 3\n[providers.local]\ntype = 'openai-compatible'\nbase_url = '{}'\napi_key_env = '{LOCAL_KEY}'\nmodels = ['{LOCAL_MODEL}']\ndefault_model = '{LOCAL_MODEL}'\n{CLAUDE_PROVIDER}",
        local.base_url()
    );
    let mut world = World::boot(&config).await;
    // A run on the other provider is admitted: every candidate is verified once and the answers
    // are kept until the configuration changes.
    let mut bus = world.core().runtime.event_bus().subscribe();
    let reply = world
        .start_setup("setup-local", "local", LOCAL_MODEL)
        .unwrap();
    let run = reply
        .run_id
        .unwrap()
        .as_str()
        .parse::<runtime::RunId>()
        .unwrap();
    let id = run.to_string();
    loop {
        let event = tokio::select! {
            done = world.core().runtime.wait(run) => panic!("the run ended early: {done:?}"),
            event = bus.recv() => event.unwrap(),
        };
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id,
            to: AgentRunPhase::Waiting,
            waiting: Some(WaitingCause::TurnCompleted),
            ..
        }) = event.kind
            && run_id == id
        {
            break;
        }
    }
    world.assert_refused_for_sign_in("setup-claude-1");
    world.sign_in().await;
    world.assert_runs_on_the_sdk("setup-claude-2").await;
}

// ---- the whole first-run path: empty config, draft sign-in, fetch, save (applied by the save), assistant ----

#[path = "../../runtime/tests/claude_agent_sdk_support/continuity.rs"]
#[allow(dead_code)]
mod continuity;

use mock::{BYTES_PER_TOKEN, Recorded};
use workbench_protocol::{
    commands::SendChat,
    namespaces::settings::{
        FetchProviderModels, ModelInput, ProviderInput, SaveProvider, SettingsCommand,
        SettingsEvent, SubscriptionKind,
    },
};

fn subscription(name: &str, base_url: &str, models: &[String]) -> ProviderInput {
    ProviderInput::Subscription {
        name: name.into(),
        kind: SubscriptionKind::AnthropicSubscription,
        account: String::new(),
        base_url: base_url.into(),
        models: models
            .iter()
            .map(|id| ModelInput {
                id: id.clone(),
                enabled: true,
                kind: None,
                context_override: None,
            })
            .collect(),
        excluded_models: vec![],
        default_model: models[0].clone(),
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
    }
}

impl World {
    fn command(&self, command: Command) -> workbench_protocol::commands::CommandReply {
        self.core()
            .host
            .lock()
            .unwrap()
            .handle_command(command, workbench_host::provenance::local_desktop())
            .unwrap()
    }

    /// Waits for the end of the settings operation `id`.
    async fn settings_done(
        &mut self,
        id: &str,
    ) -> workbench_protocol::namespaces::settings::SettingsOperationView {
        loop {
            let envelope = self.events.recv().await.expect("the subscription is open");
            if let UiEvent::Settings(SettingsEvent::SettingsOperationCompleted { operation }) =
                envelope.event
                && operation.operation.operation_id == op(id)
            {
                return operation;
            }
        }
    }

    /// A draft sign-in of `name` (an Add form): returns once it is signed in and kept.
    async fn draft_sign_in(&mut self, login: &str, name: &str, base_url: &str) {
        let draft = subscription(name, base_url, &[CLAUDE_MODEL.to_owned()]);
        self.command(Command::Auth(AuthCommand::StartLogin(StartLogin {
            draft: Some(Box::new(draft)),
            operation_id: op(login),
            profile: name.into(),
        })));
        loop {
            let envelope = self.events.recv().await.expect("the subscription is open");
            if let UiEvent::Auth(AuthEvent::LoginChanged { login_id }) = envelope.event
                && login_id == op(login)
            {
                break;
            }
        }
        let url = match self
            .core()
            .host
            .lock()
            .unwrap()
            .handle_query(
                &workbench_protocol::ids::SessionId::new("session").unwrap(),
                &Query::Auth(AuthQuery::GetLogin {
                    login_id: op(login),
                }),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Auth(AuthReply::Login(view)) => view.authorize_url.expect("a page"),
            other => panic!("{other:?}"),
        };
        let state = url
            .split(['?', '&'])
            .find_map(|pair| pair.strip_prefix("state="))
            .unwrap_or("stand-in-state-of-an-opaque-page")
            .to_owned();
        self.command(Command::Auth(AuthCommand::SubmitLoginInput(
            SubmitLoginInput {
                login_id: op(login),
                input: SecretValue::new(format!("{}#{state}", self.code)),
            },
        )));
        loop {
            let envelope = self.events.recv().await.expect("the subscription is open");
            if let UiEvent::Auth(AuthEvent::AuthOperationCompleted { operation }) = envelope.event
                && operation.operation.operation_id == op(login)
            {
                assert_eq!(operation.operation.state, OperationState::Ready);
                return;
            }
        }
    }
}

/// Why `next` does not carry what the host owns of `previous`, judged on the recorded request
/// bodies alone (not on the mock's cache numbers): the host's instruction blocks, the ordered
/// tool catalog, and every earlier message as a prefix.
fn host_prefix_broken(previous: &Recorded, next: &Recorded) -> Option<String> {
    let instructions = |request: &Recorded| -> Vec<String> {
        request.body["system"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| block["text"].as_str())
            .filter(|text| {
                !text.starts_with("x-anthropic-billing-header")
                    && !text.starts_with("You are Claude Code")
            })
            .map(str::to_owned)
            .collect()
    };
    if instructions(previous).is_empty() || instructions(previous) != instructions(next) {
        return Some("the host's instruction blocks are missing or changed".into());
    }
    if continuity::catalog(previous).is_empty()
        || continuity::catalog(previous) != continuity::catalog(next)
    {
        return Some("the tool catalog is missing or changed".into());
    }
    let (before, after) = (
        continuity::host_messages(previous),
        continuity::host_messages(next),
    );
    if after.len() <= before.len() || after[..before.len()] != before[..] {
        return Some("an earlier message is not the same prefix of the next request".into());
    }
    None
}

/// Whether the cache the mock answered `next` with covers `previous`'s whole input, within the
/// counting tolerance of ADR 0048. The mock derives it from the bytes of the two requests (its
/// `count_string_content_as_text_blocks` only makes the CLI's two spellings of one message count as
/// the same bytes), so a follow-up that does not reuse the input shows as a lower number.
fn mock_cache_broken(previous: &Recorded, next: &Recorded) -> Option<String> {
    let allowed = 32 * BYTES_PER_TOKEN;
    (next.cached_bytes + allowed < previous.prompt_bytes).then(|| {
        format!(
            "the mock cached {} of the previous input's {} bytes",
            next.cached_bytes, previous.prompt_bytes
        )
    })
}

#[test]
fn a_new_user_goes_from_an_empty_config_to_a_follow_up_that_reuses_the_whole_input() {
    run_in_a_child("first_run_fixture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "invoked with an isolated environment by the parent test"]
async fn first_run_fixture() {
    use wiremock::{Mock as Wire, MockServer, ResponseTemplate, matchers::any};
    // Where a native client of the profile would send: it must stay silent.
    let native = MockServer::start().await;
    Wire::given(any())
        .respond_with(ResponseTemplate::new(500))
        .mount(&native)
        .await;

    // An empty config: the core starts with no provider at all.
    let mut world = World::boot("version = 3\n").await;
    world.stand_in.count_string_content_as_text_blocks();
    world
        .draft_sign_in("login-1", "claude", &native.uri())
        .await;

    // The form lists what the sign-in offers without asking anybody.
    let revision = world.revision();
    world.command(Command::Settings(SettingsCommand::FetchProviderModels(
        FetchProviderModels {
            operation_id: op("fetch-1"),
            expected_revision: revision,
            provider: "claude".into(),
            draft: None,
            sign_in: Some(op("login-1")),
        },
    )));
    assert_eq!(
        world.settings_done("fetch-1").await.operation.state,
        OperationState::Ready
    );
    let offered = match world
        .core()
        .host
        .lock()
        .unwrap()
        .handle_query(
            &workbench_protocol::ids::SessionId::new("session").unwrap(),
            &Query::Settings(SettingsQuery::GetProviderModels {
                operation_id: op("fetch-1"),
            }),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap()
    {
        QueryReply::Settings(SettingsReply::ProviderModels(found)) => found.models,
        other => panic!("{other:?}"),
    };
    assert!(!offered.is_empty(), "the sign-in offers models");
    let model = offered
        .iter()
        .find(|id| id.contains("sonnet"))
        .unwrap_or(&offered[0])
        .clone();
    let config_before = std::fs::read(world.config_dir.join("config.toml")).unwrap();
    assert!(
        !String::from_utf8_lossy(&config_before).contains("claude"),
        "nothing is saved before the save"
    );

    // Save: the provider is written and the sign-in becomes its own.
    let revision = world.revision();
    world.command(Command::Settings(SettingsCommand::SaveProvider(Box::new(
        SaveProvider {
            sign_in: Some(op("login-1")),
            api_key: None,
            operation_id: op("save-1"),
            expected_revision: revision,
            original_name: None,
            provider: subscription("claude", &native.uri(), std::slice::from_ref(&model)),
            management_key: None,
        },
    ))));
    let saved = world.settings_done("save-1").await;
    assert_eq!(saved.operation.state, OperationState::Ready, "{saved:?}");
    assert_eq!(saved.message, None);
    assert_eq!(
        ManagedProfile::locate(&world.config_dir, "claude").readiness(None),
        Readiness::Ready(world.profile.account())
    );

    // The save applied itself to this core, started without a provider: no reload is needed
    // before the assistant starts on the new provider (#1750).
    let snapshot = world.snapshot();
    assert_eq!(saved.revision.as_ref(), Some(&snapshot.revision));
    assert_eq!(snapshot.applied_revision.as_ref(), Some(&snapshot.revision));
    assert!(!snapshot.pending_apply());
    assert!(snapshot.apply_failure.is_none());
    let mut bus = world.core().runtime.event_bus().subscribe();
    let reply = world.start_setup("setup-1", "claude", &model).unwrap();
    let Some(CommandResult::Conversation(ConversationResult::SetupStarted { project, thread })) =
        reply.result.as_deref()
    else {
        panic!("{reply:?}");
    };
    let (project, thread) = (project.clone(), thread.clone());
    let run = reply
        .run_id
        .unwrap()
        .as_str()
        .parse::<runtime::RunId>()
        .unwrap();
    let run_id = run.to_string();
    async fn turn_completed(
        world: &World,
        bus: &mut event_bus::EventReceiver,
        run: runtime::RunId,
        id: &str,
    ) {
        loop {
            let event = tokio::select! {
                done = world.core().runtime.wait(run) => panic!("the run ended early: {done:?}"),
                event = bus.recv() => event.unwrap(),
            };
            if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Waiting,
                waiting: Some(WaitingCause::TurnCompleted),
                ..
            }) = event.kind
                && run_id == id
            {
                return;
            }
        }
    }
    turn_completed(&world, &mut bus, run, &run_id).await;
    for (index, topic) in ["first", "second"].into_iter().enumerate() {
        let unique = format!(
            "{} {topic} follow-up. {}",
            profile::unique("distinct"),
            "A harmless shared paragraph. ".repeat(100)
        );
        world.command(Command::Conversation(ConversationCommand::SendChat(
            SendChat {
                thread: thread.clone(),
                project: project.clone(),
                submission_id: SubmissionId::new(format!("follow-up-{index}")).unwrap(),
                composer_role: Default::default(),
                text: unique,
                skills: Vec::new(),
                attachments: Vec::new(),
                model_preference: None,
                fork_seed: None,
                thread_review: None,
            },
        )));
        turn_completed(&world, &mut bus, run, &run_id).await;
    }

    let requests = world.stand_in.requests();
    assert_eq!(requests.len(), 3, "the opening turn and two follow-ups");
    for pair in requests.windows(2) {
        assert_eq!(mock_cache_broken(&pair[0], &pair[1]), None);
        assert_eq!(host_prefix_broken(&pair[0], &pair[1]), None);
    }
    // The check is not vacuous: a follow-up the mock did not serve from cache is caught.
    let mut cold = requests[2].clone();
    cold.cached_bytes = 0;
    assert!(mock_cache_broken(&requests[1], &cold).is_some());
    // Every request carried the token the sign-in exchanged, and the native side stayed silent.
    assert!(
        world
            .stand_in
            .bearers()
            .iter()
            .all(|bearer| bearer.as_deref() == Some(world.profile.access.as_str())),
        "{:?}",
        world.stand_in.bearers()
    );
    assert!(native.received_requests().await.unwrap().is_empty());
}

// ---- where a kept sign-in ends: the host's shutdown, and a core that is killed ----

fn managed_names(config_dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(managed_root(config_dir))
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// A staging area of a sign-in that is not a saved provider's own directory.
fn staging_areas(config_dir: &std::path::Path) -> Vec<String> {
    managed_names(config_dir)
        .into_iter()
        .filter(|name| name.starts_with("signin-"))
        .collect()
}

// Given: a core with a complete draft sign-in kept for a save (its staging area on disk)
// When: the host shuts down through its own `shutdown`, before any restart
// Then: the staging area is gone already, the config is as it was, no sign-in process is left,
//       and nothing is in the spawn ledger
#[test]
fn a_kept_sign_in_is_gone_when_the_host_shuts_down() {
    run_in_a_child("shutdown_fixture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "invoked with an isolated environment by the parent test"]
async fn shutdown_fixture() {
    let mut world = World::boot("version = 3\n").await;
    let config_path = world.config_dir.join("config.toml");
    let before = std::fs::read(&config_path).unwrap();
    world
        .draft_sign_in("login-1", "claude", "https://api.anthropic.com")
        .await;
    assert_eq!(
        staging_areas(&world.config_dir).len(),
        1,
        "{:?}",
        managed_names(&world.config_dir)
    );

    let mut core = world.core.take().expect("a running core");
    core.shutdown().await.unwrap();
    assert!(
        managed_names(&world.config_dir).is_empty(),
        "{:?}",
        managed_names(&world.config_dir)
    );
    assert_eq!(std::fs::read(&config_path).unwrap(), before);
    assert_eq!(sign_in_trees().0, 0);
    assert!(
        core.spawn_ledger.children().is_empty(),
        "{:?}",
        core.spawn_ledger.children()
    );
}

// Given: a core, in a process of its own, with a complete draft sign-in kept for a save
// When: that process is killed (SIGKILL) and a core is opened over the same directories
// Then: the killed core left its staging area, and the successor's bootstrap removes it: the
//       managed root is empty, the config is as it was, no sign-in process runs and nothing is in
//       the successor's spawn ledger
#[test]
fn a_core_killed_with_a_kept_sign_in_is_cleaned_by_the_next_bootstrap() {
    run_in_a_child("killed_fixture");
}

const KILL_ROOT: &str = "EVORCH_TEST_KILLED_ROOT";
const KILL_SOCKETS: &str = "EVORCH_TEST_KILLED_SOCKETS";
const KEPT_LINE: &str = "EVORCH-TEST-KEPT";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "invoked with an isolated environment by the parent test"]
async fn killed_fixture() {
    use std::io::BufRead;
    use std::os::unix::process::ExitStatusExt;
    let dir = test_socket_dir::SplitDir::new();
    prepare_dirs(dir.path(), "version = 3\n");
    let options = options_in(dir.path(), dir.sockets());
    let config_path = options.config_dir.join("config.toml");
    let before = std::fs::read(&config_path).unwrap();

    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "killed_worker", "--ignored", "--nocapture"])
        .env(KILL_ROOT, dir.path())
        .env(KILL_SOCKETS, dir.sockets())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .unwrap();
    let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
    loop {
        let line = lines
            .next()
            .expect("the core exited before it kept the sign-in")
            .unwrap();
        if line == KEPT_LINE {
            break;
        }
    }
    assert_eq!(
        staging_areas(&options.config_dir).len(),
        1,
        "{:?}",
        managed_names(&options.config_dir)
    );
    child.kill().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(9), "killed, not ended");
    assert_eq!(
        staging_areas(&options.config_dir).len(),
        1,
        "the killed core left its staging area"
    );

    let (core, _events) = World::open(&options).await;
    assert!(
        managed_names(&options.config_dir).is_empty(),
        "{:?}",
        managed_names(&options.config_dir)
    );
    assert_eq!(std::fs::read(&config_path).unwrap(), before);
    assert_eq!(sign_in_trees().0, 0);
    assert!(
        core.spawn_ledger.children().is_empty(),
        "{:?}",
        core.spawn_ledger.children()
    );
}

/// The core that is killed: it keeps a draft sign-in and waits for the parent's signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "invoked by the killed fixture"]
async fn killed_worker() {
    use std::io::Write;
    let root = PathBuf::from(std::env::var_os(KILL_ROOT).expect("the fixture's directory"));
    let sockets = PathBuf::from(std::env::var_os(KILL_SOCKETS).expect("the fixture's sockets"));
    let mut world = World::boot_in(&root, &sockets, None).await;
    world
        .draft_sign_in("login-1", "claude", "https://api.anthropic.com")
        .await;
    println!("{KEPT_LINE}");
    std::io::stdout().flush().unwrap();
    // Kept alive without running any shutdown, until the parent kills this process.
    std::future::pending::<()>().await;
}
