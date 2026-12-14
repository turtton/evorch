//! The Settings assistant on a managed Claude provider, through a real core (ADR 0048): the
//! assistant is refused until the provider is signed in, the sign-in made in that same core is
//! enough to start it (no restart), and the run it starts is served by the Claude Agent SDK. Each
//! scenario runs in a child process with no session bus, so no keychain is reachable.
//!
//! The sign-in and the run go to a loopback TLS stand-in of the official hosts. Like the SDK E2E
//! these need the pinned bundle (`EVORCH_CLAUDE_AGENT_SDK_BUNDLE`) and fail, never skip, without it.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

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
    LoopbackUpstream, ManagedProfile, Readiness, redirect_live_launches_to,
    set_managed_bundle_for_tests,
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
        settings::{SettingsQuery, SettingsReply, SettingsRevision},
    },
    operation::OperationState,
    queries::{Query, QueryReply},
};

const LOCAL_KEY: &str = "EVORCH_CLAUDE_SETUP_TEST_TOKEN";
const LOCAL_MODEL: &str = "local-fixture";
const CLAUDE_MODEL: &str = "claude-sonnet-4-6";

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
models = ['claude-sonnet-4-6']\n\
default_model = 'claude-sonnet-4-6'\n";

struct World {
    core: BootstrappedHost,
    stand_in: Mock,
    profile: Profile,
    code: String,
    config_dir: PathBuf,
    events: workbench_host::subscriptions::Subscription,
    _dir: test_socket_dir::SplitDir,
    _profile_dir: tempfile::TempDir,
}

impl World {
    async fn boot(config: &str) -> Self {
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

        let dir = test_socket_dir::SplitDir::new();
        let project = dir.path().join("project");
        let config_dir = dir.path().join("config");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&config_dir).unwrap();
        std::fs::write(config_dir.join("config.toml"), config).unwrap();
        let core = BootstrappedHost::open_with_test_sandbox(
            BootstrapOptions {
                project_root: project.canonicalize().unwrap(),
                config_dir: config_dir.clone(),
                ownership_root: dir.sockets().into(),
            },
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
        Self {
            core,
            stand_in,
            profile,
            code,
            config_dir,
            events,
            _dir: dir,
            _profile_dir: profile_dir,
        }
    }

    fn revision(&self) -> SettingsRevision {
        match self
            .core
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
            QueryReply::Settings(SettingsReply::Settings(snapshot)) => snapshot.revision,
            other => panic!("{other:?}"),
        }
    }

    fn start_setup(
        &self,
        thread: &str,
        provider: &str,
        model: &str,
    ) -> Result<workbench_protocol::commands::CommandReply, workbench_protocol::WorkbenchError>
    {
        let expected_revision = self.revision();
        self.core.host.lock().unwrap().handle_command(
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
        let send = |command: AuthCommand| {
            self.core
                .host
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
            .core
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
            .unwrap()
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
    assert!(world.core.spawn_ledger.children().is_empty());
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
    let mut bus = world.core.runtime.event_bus().subscribe();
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
            done = world.core.runtime.wait(run) => panic!("the run ended early: {done:?}"),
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
