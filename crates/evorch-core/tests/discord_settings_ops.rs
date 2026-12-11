//! The Discord form of Project settings on the production core composition: a bot token is
//! stored in a (fake) keyring through the real ingress, the binding is saved, and the token is
//! never observable anywhere except the three places it has to be: the one input frame, the
//! keyring and the check with Discord. No real keyring, no real Discord and no real token is
//! involved, and every wait observes an event or a gate, never a duration (DGUI-10, DGUI-16).
#[path = "support/mcp_traces.rs"]
mod traces;
use async_trait::async_trait;
use config::DiscordId;
use providers::{ChatResponse, Message, ToolSpec};
use runtime::{AgentInvocationContext, AgentModel, Role, RuntimeError};
use sandbox::{CredentialStore, Secret, error::CredentialError};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use workbench_authority::{IngressContext, test_support};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_host::discord::credential::BotToken;
use workbench_host::discord::editor::KeyringOpener;
use workbench_host::discord::identity::{BotIdentity, IdentityFailure};
use workbench_host::subscriptions::Subscription;
use workbench_protocol::{
    commands::{Command, CommandResult},
    envelope::{Provenance, Surface},
    errors::{ErrorCode, WorkbenchError},
    events::{Subscribe, SubscriptionScope, UiEvent},
    ids::{ClientId, OperationId, ProjectId, RequestId, RunId, SessionId},
    namespaces::{
        ProjectionQuery,
        auth::{
            AuthCommand, AuthEvent, AuthOperationView, AuthQuery, AuthReply, AuthResult,
            DiscordTokenState, RemoveProjectDiscordToken, SecretValue, StoreProjectDiscordToken,
        },
        settings::{
            DiscordChannelSettings, DiscordDefinition, DiscordGuildSettings, DiscordWriteScope,
            ResumeProjectDiscordWrites, SaveProjectDiscordSettings, SettingsCommand, SettingsEvent,
            SettingsOperationView, SettingsQuery, SettingsReply, SettingsResult,
        },
    },
    operation::OperationState,
    queries::{Query, QueryReply},
};

const SECRET: &str = "dg-sentinel-token-7f3a91c2.zzzz.must-never-be-observable";
const OTHER_SECRET: &str = "dg-sentinel-token-0b64d8e5.yyyy.must-never-be-observable";
const OLD_VALUE: &str = "dg-sentinel-old-value-5c1e0a77.xxxx.must-never-be-observable";
const BOT: &str = "7001";
const OTHER_BOT: &str = "7002";

/// A keyring in memory that counts what is written to it.
#[derive(Default)]
struct Keyring {
    entries: Mutex<HashMap<String, String>>,
    sets: AtomicUsize,
    deletes: AtomicUsize,
}
impl CredentialStore for Keyring {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        Ok(self
            .entries
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .map(Secret::from))
    }
    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.sets.fetch_add(1, Ordering::SeqCst);
        self.entries
            .lock()
            .unwrap()
            .insert(key.into(), value.expose().into());
        Ok(())
    }
    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        self.entries.lock().unwrap().remove(key);
        Ok(())
    }
}

/// Discord's answer to `GET /users/@me`: the owner of a token, by its value, and a gate.
#[derive(Default)]
struct Discord {
    owners: Mutex<HashMap<String, String>>,
    asked: Mutex<Vec<String>>,
    gated: Mutex<bool>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[async_trait]
impl BotIdentity for Discord {
    async fn bot_of(&self, token: &BotToken) -> Result<DiscordId, IdentityFailure> {
        let value = token.expose_for_test().to_owned();
        self.asked.lock().unwrap().push(value.clone());
        if *self.gated.lock().unwrap() {
            self.entered.notify_one();
            self.release.notified().await;
        }
        let owner = self.owners.lock().unwrap().get(&value).cloned();
        owner
            .map(|id| DiscordId::try_from(id).unwrap())
            .ok_or(IdentityFailure::Rejected)
    }
}

struct Idle;
#[async_trait]
impl AgentModel for Idle {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        std::future::pending().await
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "discord-settings".into()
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

struct Core {
    boot: BootstrappedHost,
    keyring: Arc<Keyring>,
    discord: Arc<Discord>,
    sub: Subscription,
    /// Every event and reply the client could have seen, as JSON and as Debug text.
    observed: Vec<String>,
    config_dir: PathBuf,
    project_root: PathBuf,
    next: usize,
    _dir: test_socket_dir::SplitDir,
}

fn project() -> ProjectId {
    ProjectId::new("p").unwrap()
}
fn session() -> SessionId {
    SessionId::new("discord-settings").unwrap()
}
fn person() -> Provenance {
    Provenance::human(Surface::Desktop, ClientId::new("operator").unwrap())
}

impl Core {
    async fn open() -> Self {
        traces::capture();
        let dir = test_socket_dir::SplitDir::new();
        let base = dir.path().canonicalize().unwrap();
        let config_dir = base.join("cfg");
        let project_root = base.join("proj");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&project_root).unwrap();
        let mut worker = workspace_state::ThreadRecord::new(
            workspace_state::ThreadId::new("thread-worker"),
            workspace_state::ProjectId::new("p"),
            "Worker",
        );
        worker.chat_role = Some(workspace_state::ThreadChatRole::Worker);
        let threads = [
            workspace_state::ThreadRecord::new(
                workspace_state::ThreadId::new("thread-1"),
                workspace_state::ProjectId::new("p"),
                "Intake",
            ),
            workspace_state::ThreadRecord::new(
                workspace_state::ThreadId::new("thread-chat"),
                workspace_state::ProjectId::new("p"),
                "Chat",
            ),
            worker,
        ];
        std::fs::write(
            config_dir.join("sidebar.json"),
            serde_json::json!({"version":workspace_state::SIDEBAR_SCHEMA_VERSION,"projects":[{"id":"p","name":"p","repo_root":project_root,"allowed_directories":[]}],"threads":threads}).to_string(),
        )
        .unwrap();
        let keyring = Arc::new(Keyring::default());
        let discord = Arc::new(Discord::default());
        discord
            .owners
            .lock()
            .unwrap()
            .insert(SECRET.into(), BOT.into());
        discord
            .owners
            .lock()
            .unwrap()
            .insert(OTHER_SECRET.into(), OTHER_BOT.into());
        let opener: KeyringOpener = {
            let keyring = keyring.clone();
            Arc::new(move |_proof| {
                let keyring = keyring.clone();
                Box::pin(async move { Ok(keyring as Arc<dyn CredentialStore>) })
            })
        };
        let boot = BootstrappedHost::open_with_discord_editor_for_test(
            BootstrapOptions {
                config_dir: config_dir.clone(),
                project_root: base.clone(),
                ownership_root: dir.sockets().to_path_buf(),
            },
            TestSeams {
                model: Arc::new(Idle),
                sandbox: Arc::new(Unisolated),
            },
            discord.clone(),
            opener,
        )
        .await
        .unwrap();
        let rows: Vec<_> = [
            ("thread-1", "Orchestrator"),
            ("thread-chat", "Orchestrator"),
            ("thread-worker", "Worker"),
        ]
        .into_iter()
        .map(|(thread, role)| storage::threads::ThreadUpsert {
            thread_id: thread.into(),
            project_id: Some("p".into()),
            project_root: Some(project_root.to_string_lossy().into_owned()),
            chat_role: Some(role.into()),
            created_at_ns: 1,
            updated_at_ns: 1,
            ..Default::default()
        })
        .collect();
        boot.storage_writer().upsert_threads_host(&rows).unwrap();
        let sub = boot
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
            boot,
            keyring,
            discord,
            sub,
            observed: Vec::new(),
            config_dir,
            project_root,
            next: 0,
            _dir: dir,
        }
    }

    fn id(&mut self, label: &str) -> OperationId {
        self.next += 1;
        OperationId::new(format!("{label}-{}", self.next)).unwrap()
    }

    /// Send a command the way a transport does: with a request id (so a receipt exists) and the
    /// context the transport derived. The reply is kept as the client saw it.
    fn send(
        &mut self,
        command: Command,
        context: &IngressContext,
    ) -> Result<workbench_protocol::commands::CommandReply, WorkbenchError> {
        let request = RequestId::new(format!("req-{}", self.next)).unwrap();
        self.next += 1;
        let (reply, _deferred) = self
            .boot
            .host
            .lock()
            .unwrap()
            .handle_verified_request_preparing_archive(
                &session(),
                &request,
                command,
                context_provenance(context),
                Some(context),
            );
        match &reply {
            Ok(reply) => {
                self.observed.push(serde_json::to_string(reply).unwrap());
                self.observed.push(format!("{reply:?}"));
            }
            Err(error) => {
                self.observed.push(serde_json::to_string(error).unwrap());
                self.observed.push(format!("{error:?}"));
            }
        }
        reply
    }

    fn query(&mut self, query: Query) -> Result<QueryReply, WorkbenchError> {
        let reply = self.boot.host.lock().unwrap().handle_query(
            &session(),
            &query,
            &workbench_host::provenance::local_desktop(),
        )?;
        self.observed.push(serde_json::to_string(&reply).unwrap());
        self.observed.push(format!("{reply:?}"));
        Ok(reply)
    }

    async fn auth_completed(&mut self, id: &OperationId) -> AuthOperationView {
        loop {
            let envelope = self.sub.recv().await.expect("the subscription stays open");
            self.observed
                .push(serde_json::to_string(&envelope.event).unwrap());
            self.observed.push(format!("{:?}", envelope.event));
            if let UiEvent::Auth(AuthEvent::AuthOperationCompleted { operation }) = envelope.event
                && &operation.operation.operation_id == id
            {
                return operation;
            }
        }
    }

    async fn settings_completed(&mut self, id: &OperationId) -> SettingsOperationView {
        loop {
            let envelope = self.sub.recv().await.expect("the subscription stays open");
            self.observed
                .push(serde_json::to_string(&envelope.event).unwrap());
            self.observed.push(format!("{:?}", envelope.event));
            if let UiEvent::Settings(SettingsEvent::SettingsOperationCompleted { operation }) =
                envelope.event
                && &operation.operation.operation_id == id
            {
                return operation;
            }
        }
    }

    /// Store `value`, and wait for the operation's `auth_operation_completed`.
    async fn store(&mut self, value: &str, context: &IngressContext) -> AuthOperationView {
        let id = self.id("store");
        let account = self.settings_view().account;
        let command = AuthCommand::StoreProjectDiscordToken(StoreProjectDiscordToken {
            operation_id: id.clone(),
            project: project(),
            value: SecretValue::new(value),
            account,
            shared_with: vec![],
        });
        assert!(
            !format!("{command:?}").contains(value),
            "Debug shows the value"
        );
        assert!(
            serde_json::to_string(&command).unwrap().contains(value),
            "the input frame is the one place that carries the value"
        );
        let reply = self
            .send(Command::Auth(command), context)
            .expect("accepted");
        let Some(CommandResult::Auth(AuthResult::Operation(view))) =
            reply.result.as_deref().cloned()
        else {
            panic!("a store answers with an operation");
        };
        assert_eq!(view.operation.state, OperationState::Pending);
        self.auth_completed(&id).await
    }

    fn settings_view(
        &mut self,
    ) -> workbench_protocol::namespaces::settings::ProjectDiscordSettingsView {
        let QueryReply::Settings(SettingsReply::ProjectDiscordSettings(reply)) = self
            .query(Query::Settings(SettingsQuery::GetProjectDiscordSettings {
                project: project(),
            }))
            .unwrap()
        else {
            panic!("a Discord settings reply");
        };
        reply.view.expect("a view")
    }

    fn credential_state(&mut self) -> DiscordTokenState {
        let QueryReply::Auth(AuthReply::ProjectDiscordCredential(credential)) = self
            .query(Query::Auth(AuthQuery::GetProjectDiscordCredential {
                project: project(),
            }))
            .unwrap()
        else {
            panic!("a credential reply");
        };
        credential.state
    }

    async fn save(&mut self, context: &IngressContext) -> SettingsOperationView {
        self.save_naming(context, "thread-1", None).await
    }

    async fn save_naming(
        &mut self,
        context: &IngressContext,
        intake: &str,
        hand_off: Option<&str>,
    ) -> SettingsOperationView {
        let revision = self.settings_view().revision;
        let id = self.id("save");
        let command = SettingsCommand::SaveProjectDiscordSettings(SaveProjectDiscordSettings {
            operation_id: id.clone(),
            project: project(),
            expected_revision: revision,
            intake_thread: intake.into(),
            lead_thread: hand_off.map(Into::into),
            guilds: vec![DiscordGuildSettings {
                guild_id: "100".into(),
                quarantine_role_id: None,
                channels: vec![DiscordChannelSettings {
                    channel_id: "200".into(),
                    content_disclosure_confirmed: true,
                    auto_reply: false,
                    discover_public_threads: false,
                    thread_auto_reply: true,
                }],
            }],
        });
        let reply = self
            .send(Command::Settings(command), context)
            .expect("accepted");
        let Some(CommandResult::Settings(SettingsResult::Operation(_))) = reply.result.as_deref()
        else {
            panic!("a save answers with an operation");
        };
        self.settings_completed(&id).await
    }

    /// Every other read the client has, then the checks: the secret is nowhere but the three
    /// places it has to be.
    fn assert_secret_absent(&mut self, secrets: &[&str]) {
        let auth_list = self
            .query(Query::Auth(AuthQuery::ListAuthOperations {}))
            .unwrap();
        let settings_list = self
            .query(Query::Settings(SettingsQuery::ListSettingsOperations {}))
            .unwrap();
        let _ = (auth_list, settings_list);
        for request in 0..self.next {
            let receipt = self.boot.host.lock().unwrap().handle_query(
                &session(),
                &Query::Projection(ProjectionQuery::GetCommandReceipt {
                    request_id: RequestId::new(format!("req-{request}")).unwrap(),
                }),
                &workbench_host::provenance::local_desktop(),
            );
            if let Ok(receipt) = receipt {
                self.observed.push(serde_json::to_string(&receipt).unwrap());
                self.observed.push(format!("{receipt:?}"));
            }
        }
        let snapshot = self
            .boot
            .host
            .lock()
            .unwrap()
            .projection()
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .unwrap();
        self.observed
            .push(serde_json::to_string(&snapshot.started).unwrap());
        for secret in secrets {
            for seen in &self.observed {
                assert!(
                    !seen.contains(secret),
                    "a secret reached the client: {seen}"
                );
            }
            traces::assert_redacted(secret);
            for dir in [&self.config_dir, &self.project_root] {
                assert!(
                    !tree_holds(dir, secret),
                    "a secret reached a file under {dir:?}"
                );
            }
        }
    }
}

fn context_provenance(context: &IngressContext) -> Provenance {
    context.provenance().clone()
}

/// Whether any file under `dir` (and the process's temporary directory entries of this test)
/// contains `needle`.
fn tree_holds(dir: &Path, needle: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            tree_holds(&path, needle)
        } else {
            std::fs::read(&path)
                .map(|bytes| String::from_utf8_lossy(&bytes).contains(needle))
                .unwrap_or(false)
        }
    })
}

fn live() -> (IngressContext, test_support::Lease) {
    let (authority, lease) = test_support::local();
    (IngressContext::new(person(), authority), lease)
}

fn failed(view: &AuthOperationView) -> ErrorCode {
    match view.operation.state {
        OperationState::Failed { code } => code,
        ref other => panic!("a failure was expected: {other:?}"),
    }
}

// Given: a registered project, a fake keyring and a fake Discord that names a bot
// When: the owner stores a token, saves the binding, replaces the token with the same bot's and
//       tries another bot's, and every read a client has is taken
// Then: the keyring holds the token under one account, the binding names the bot Discord named,
//       and no reply, event, operation, receipt, snapshot, log line or file holds the value
#[tokio::test]
async fn a_token_is_stored_and_a_binding_saved_and_the_value_is_never_observed() {
    let mut core = Core::open().await;
    let (context, _lease) = live();
    let done = core.store(SECRET, &context).await;
    assert_eq!(done.operation.state, OperationState::Ready, "{done:?}");
    assert_eq!(core.credential_state(), DiscordTokenState::Present);
    let view = core.settings_view();
    assert_eq!(view.definition, DiscordDefinition::None);
    assert_eq!(
        core.keyring
            .entries
            .lock()
            .unwrap()
            .get(&view.account)
            .map(String::as_str),
        Some(SECRET)
    );
    assert_eq!(core.keyring.sets.load(Ordering::SeqCst), 1);

    let saved = core.save(&context).await;
    assert_eq!(saved.operation.state, OperationState::Ready, "{saved:?}");
    let view = core.settings_view();
    let binding = view.binding.expect("the binding was saved");
    assert_eq!(
        (binding.bot_user_id.as_str(), binding.enabled),
        (BOT, false)
    );
    assert_eq!(view.definition, DiscordDefinition::MainFile);

    let refused = core.store(OTHER_SECRET, &context).await;
    assert_eq!(failed(&refused), ErrorCode::InvalidRequest);
    assert!(refused.message.as_deref().unwrap().contains("another bot"));
    assert_eq!(
        core.keyring
            .entries
            .lock()
            .unwrap()
            .get(&view.account)
            .map(String::as_str),
        Some(SECRET),
        "another bot's token leaves the old value"
    );
    assert_eq!(core.keyring.sets.load(Ordering::SeqCst), 1);

    let id = core.id("remove");
    let remove = AuthCommand::RemoveProjectDiscordToken(RemoveProjectDiscordToken {
        operation_id: id.clone(),
        project: project(),
        account: view.account.clone(),
        shared_with: vec![],
    });
    core.send(Command::Auth(remove), &context)
        .expect("accepted");
    assert_eq!(
        core.auth_completed(&id).await.operation.state,
        OperationState::Ready
    );
    assert_eq!(core.credential_state(), DiscordTokenState::Missing);
    assert_eq!(core.keyring.deletes.load(Ordering::SeqCst), 1);

    let asked = core.discord.asked.lock().unwrap().clone();
    assert!(
        asked
            .iter()
            .all(|value| value == SECRET || value == OTHER_SECRET)
    );
    core.assert_secret_absent(&[SECRET, OTHER_SECRET]);
}

// Given: no connection context, an unverified one, a system one, an agent's, and a verified one
//        that has been revoked
// When: each stores a token and saves the form
// Then: each is denied, the keyring, Discord and the file are untouched, and the value is nowhere
#[tokio::test]
async fn a_forged_or_lapsed_connection_never_reaches_the_keyring_discord_or_the_file() {
    let mut core = Core::open().await;
    let (verified_authority, lease) = test_support::local();
    let agent = IngressContext::new(
        Provenance::agent(RunId::new("agent").unwrap()),
        verified_authority.clone(),
    );
    lease.revoke();
    let lapsed = IngressContext::new(person(), verified_authority);
    for context in [
        IngressContext::unverified(person()),
        IngressContext::system(person()),
        agent,
        lapsed,
    ] {
        let command = AuthCommand::StoreProjectDiscordToken(StoreProjectDiscordToken {
            operation_id: core.id("store"),
            project: project(),
            value: SecretValue::new(SECRET),
            account: core.settings_view().account,
            shared_with: vec![],
        });
        let error = core.send(Command::Auth(command), &context).unwrap_err();
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        let revision = {
            // Reading the form needs no authority, and it names the revision a save would quote.
            core.settings_view().revision
        };
        let command = SettingsCommand::SaveProjectDiscordSettings(SaveProjectDiscordSettings {
            operation_id: core.id("save"),
            project: project(),
            expected_revision: revision,
            intake_thread: "thread-1".into(),
            lead_thread: None,
            guilds: vec![DiscordGuildSettings {
                guild_id: "100".into(),
                quarantine_role_id: None,
                channels: vec![DiscordChannelSettings {
                    channel_id: "200".into(),
                    content_disclosure_confirmed: true,
                    auto_reply: false,
                    discover_public_threads: false,
                    thread_auto_reply: true,
                }],
            }],
        });
        let error = core.send(Command::Settings(command), &context).unwrap_err();
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        let command = SettingsCommand::ResumeProjectDiscordWrites(ResumeProjectDiscordWrites {
            operation_id: core.id("resume"),
            project: project(),
            channel_id: "200".into(),
            scope: DiscordWriteScope::Deletes,
        });
        let error = core.send(Command::Settings(command), &context).unwrap_err();
        assert_eq!(error.code, ErrorCode::PermissionDenied);
    }
    assert_eq!(core.keyring.sets.load(Ordering::SeqCst), 0);
    assert!(core.discord.asked.lock().unwrap().is_empty());
    assert!(!core.config_dir.join("config.toml").exists());
    core.assert_secret_absent(&[SECRET]);
}

// Given: a store waiting for Discord to name the owner of the token
// When: the connection that asked is revoked, and Discord then answers
// Then: the store ends denied with the keyring untouched, the operation can be read by its ID
//       after the disconnect, and the value is nowhere
#[tokio::test]
async fn a_connection_that_goes_while_discord_answers_leaves_the_keyring_alone() {
    let mut core = Core::open().await;
    *core.discord.gated.lock().unwrap() = true;
    let (context, lease) = live();
    let id = core.id("store");
    let command = AuthCommand::StoreProjectDiscordToken(StoreProjectDiscordToken {
        operation_id: id.clone(),
        project: project(),
        value: SecretValue::new(SECRET),
        account: core.settings_view().account,
        shared_with: vec![],
    });
    core.send(Command::Auth(command), &context)
        .expect("accepted");
    core.discord.entered.notified().await;
    lease.revoke();
    core.discord.release.notify_one();
    let done = core.auth_completed(&id).await;
    assert_eq!(failed(&done), ErrorCode::PermissionDenied);
    assert_eq!(core.keyring.sets.load(Ordering::SeqCst), 0);

    let QueryReply::Auth(AuthReply::Operation(again)) = core
        .query(Query::Auth(AuthQuery::GetAuthOperation {
            operation_id: id.clone(),
        }))
        .unwrap()
    else {
        panic!("an operation reply");
    };
    assert_eq!(again.operation.state, done.operation.state);
    core.assert_secret_absent(&[SECRET]);
}

// Given: a value somebody else left under the keyring account the core names
// When: the owner stores a token, then removes it, with every read a client has taken
// Then: both work without any other step, the old value is never sent to Discord, and no reply,
//       event, operation, receipt, snapshot, log line or file holds it
#[tokio::test]
async fn an_old_value_is_replaced_and_removed_without_ever_being_observed() {
    let mut core = Core::open().await;
    let (context, _lease) = live();
    let account = core.settings_view().account;
    core.keyring
        .entries
        .lock()
        .unwrap()
        .insert(account.clone(), OLD_VALUE.into());
    assert_eq!(core.credential_state(), DiscordTokenState::Unchecked);

    let done = core.store(SECRET, &context).await;
    assert_eq!(done.operation.state, OperationState::Ready, "{done:?}");
    assert_eq!(
        core.keyring
            .entries
            .lock()
            .unwrap()
            .get(&account)
            .map(String::as_str),
        Some(SECRET)
    );
    let id = core.id("remove");
    let remove = AuthCommand::RemoveProjectDiscordToken(RemoveProjectDiscordToken {
        operation_id: id.clone(),
        project: project(),
        account: account.clone(),
        shared_with: vec![],
    });
    core.send(Command::Auth(remove), &context)
        .expect("accepted");
    assert_eq!(
        core.auth_completed(&id).await.operation.state,
        OperationState::Ready
    );
    assert!(core.keyring.entries.lock().unwrap().get(&account).is_none());
    assert_eq!(*core.discord.asked.lock().unwrap(), [SECRET]);
    core.assert_secret_absent(&[SECRET, OLD_VALUE]);
}

// Given: a core with an ordinary conversation, a Worker conversation and a stored token
// When: a save names a thread that does not exist as the intake, then a Worker conversation to
//       hand off to, and finally an ordinary conversation
// Then: the first two are refused with a reason and write nothing (no binding appears), the last
//       one is saved, and a later save that changes nothing about the threads is not judged again
#[tokio::test]
async fn a_save_naming_a_thread_the_core_does_not_accept_is_refused_and_writes_nothing() {
    let mut core = Core::open().await;
    let (context, _lease) = live();
    let done = core.store(SECRET, &context).await;
    assert_eq!(done.operation.state, OperationState::Ready, "{done:?}");

    let missing = core.save_naming(&context, "thread-missing", None).await;
    assert_eq!(
        missing.operation.state,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        }
    );
    assert!(
        missing
            .message
            .as_deref()
            .unwrap()
            .contains("cannot be the intake thread"),
        "{missing:?}"
    );
    let worker = core
        .save_naming(&context, "thread-1", Some("thread-worker"))
        .await;
    assert_eq!(
        worker.operation.state,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        }
    );
    assert!(
        worker
            .message
            .as_deref()
            .unwrap()
            .contains("cannot be the conversation to hand off to"),
        "{worker:?}"
    );
    let view = core.settings_view();
    assert!(view.binding.is_none(), "a refused save wrote nothing");
    assert_eq!(
        view.hand_off_candidates,
        ["thread-1", "thread-chat"],
        "no Worker conversation is offered (the form leaves out the intake it holds)"
    );

    let saved = core
        .save_naming(&context, "thread-1", Some("thread-chat"))
        .await;
    assert_eq!(saved.operation.state, OperationState::Ready, "{saved:?}");
    assert_eq!(
        core.settings_view().binding.unwrap().lead_thread.as_deref(),
        Some("thread-chat")
    );
    let again = core
        .save_naming(&context, "thread-1", Some("thread-chat"))
        .await;
    assert_eq!(again.operation.state, OperationState::Ready, "{again:?}");
}
