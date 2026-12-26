//! A Claude sign-in made before its provider is saved (an Add form), through the production
//! command path of the `settings` area: it is judged before anything is written, made the
//! provider's in the same save, and a save that is refused or fails writes no sign-in.
//!
//! The sign-in itself is a fake that records what the save asks of it; the real one (the pinned
//! Claude Code in its sandbox) is `claude_sdk_sign_in.rs`.
use crate::common;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use workbench_host::{
    CommandHost,
    areas::{
        AreaTasks, Areas,
        auth::{DraftSignIns, HeldSignIn, KeepRefusal},
        settings::{SettingsArea, SettingsParts},
    },
    commands::CommandService,
};
use workbench_protocol::{
    commands::Command,
    errors::ErrorCode,
    ids::{OperationId, SessionId},
    namespaces::{auth::LoginMethod, settings::*},
    operation::OperationState,
    queries::{Query, QueryReply},
};

const NOT_KEPT: &str = "The sign-in is no longer kept. Sign in again.";
const OTHER_ACCOUNT: &str =
    "A sign-in for another account is kept under this name. Choose another name.";
const NOT_SAVED: &str = "Saved. The sign-in could not be kept; sign in again.";

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

/// What the fake sign-ins did to the profile directories they are made permanent in.
#[derive(Default)]
struct Disk {
    /// The account each name is bound to.
    bound: Mutex<HashMap<String, &'static str>>,
    /// Names whose record is gone or unreadable.
    unusable: Mutex<Vec<String>>,
    /// Every name a sign-in was made permanent under, in order.
    committed: Mutex<Vec<String>>,
    /// The next commit fails.
    fail_commit: Mutex<bool>,
    dropped: AtomicUsize,
}

struct Fake {
    account: &'static str,
    models: Vec<String>,
    disk: Arc<Disk>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.disk.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

impl HeldSignIn for Fake {
    fn method(&self) -> LoginMethod {
        LoginMethod::ClaudeAgentSdk
    }

    fn models(&self) -> &[String] {
        &self.models
    }

    fn precheck(&self, name: &str) -> Result<(), KeepRefusal> {
        if self.disk.unusable.lock().unwrap().iter().any(|n| n == name) {
            return Err(KeepRefusal::Unusable);
        }
        match self.disk.bound.lock().unwrap().get(name) {
            Some(bound) if *bound != self.account => Err(KeepRefusal::OtherAccount),
            _ => Ok(()),
        }
    }

    fn commit(self: Box<Self>, name: &str) -> Result<(), KeepRefusal> {
        self.precheck(name)?;
        if std::mem::take(&mut *self.disk.fail_commit.lock().unwrap()) {
            return Err(KeepRefusal::Failed);
        }
        self.disk
            .bound
            .lock()
            .unwrap()
            .insert(name.to_owned(), self.account);
        self.disk.committed.lock().unwrap().push(name.to_owned());
        Ok(())
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    host: CommandHost,
    settings: SettingsArea,
    drafts: Arc<DraftSignIns>,
    disk: Arc<Disk>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "version = 3\n").unwrap();
        let service = CommandService::new(common::runtime(), tokio::runtime::Handle::current());
        let host = CommandHost::new(service);
        let source = host.projection().source("settings").unwrap();
        let tasks = AreaTasks::new(tokio::runtime::Handle::current());
        let settings = SettingsArea::with_parts(SettingsParts {
            config_dir: dir.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            reload_models: Arc::new(|| Ok(())),
            tasks: tasks.clone(),
            source,
            features: Arc::new(workbench_host::areas::settings::feature_options::Unwired),
            model_fetch: workbench_host::areas::settings::provider_models::ModelFetch::unsupported(
            ),
        });
        let areas = Areas {
            settings: settings.clone(),
            ..Default::default()
        };
        let drafts = areas
            .bind_sign_in(tasks)
            .expect("the settings area is wired");
        let host = host.with_areas(areas);
        Self {
            dir,
            host,
            settings,
            drafts,
            disk: Arc::default(),
        }
    }

    fn keep(&self, login: &str, account: &'static str, models: &[&str]) {
        let held = Fake {
            account,
            models: models.iter().map(|m| (*m).to_owned()).collect(),
            disk: self.disk.clone(),
        };
        assert!(self.drafts.hold(op(login), Box::new(held)));
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("config.toml")).unwrap()
    }

    fn revision(&self) -> SettingsRevision {
        match self
            .host
            .handle_query(
                &SessionId::new("session").unwrap(),
                &Query::Settings(SettingsQuery::GetSettingsSnapshot {}),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Settings(SettingsReply::Settings(snapshot)) => snapshot.revision,
            other => panic!("{other:?}"),
        }
    }

    async fn run(
        &mut self,
        id: &str,
        command: SettingsCommand,
    ) -> (OperationState, Option<String>) {
        self.host
            .handle_command(Command::Settings(command), common::web())
            .unwrap();
        let view = self.settings.wait_operation(&op(id)).await.unwrap();
        (view.operation.state, view.message)
    }

    async fn save(
        &mut self,
        id: &str,
        name: &str,
        sign_in: Option<&str>,
    ) -> (OperationState, Option<String>) {
        let revision = self.revision();
        let command = save_command(id, revision, name, sign_in);
        self.run(id, command).await
    }

    async fn fetch(&mut self, id: &str, name: &str, sign_in: &str) -> OperationState {
        let command = SettingsCommand::FetchProviderModels(FetchProviderModels {
            operation_id: op(id),
            expected_revision: self.revision(),
            provider: name.into(),
            draft: None,
            sign_in: Some(op(sign_in)),
        });
        self.run(id, command).await.0
    }

    fn candidates(&self, id: &str) -> ProviderModelCandidates {
        match self
            .host
            .handle_query(
                &SessionId::new("session").unwrap(),
                &Query::Settings(SettingsQuery::GetProviderModels {
                    operation_id: op(id),
                }),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Settings(SettingsReply::ProviderModels(found)) => found,
            other => panic!("{other:?}"),
        }
    }
}

fn subscription(name: &str) -> ProviderInput {
    ProviderInput::Subscription {
        name: name.into(),
        kind: SubscriptionKind::AnthropicSubscription,
        account: String::new(),
        base_url: "https://api.anthropic.com".into(),
        models: vec![ModelInput {
            id: "claude-sonnet-4-6".into(),
            enabled: true,
            kind: None,
            context_override: None,
        }],
        excluded_models: vec![],
        default_model: "claude-sonnet-4-6".into(),
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
    }
}

fn save_command(
    id: &str,
    expected: SettingsRevision,
    name: &str,
    sign_in: Option<&str>,
) -> SettingsCommand {
    let mut provider = subscription(name);
    if sign_in.is_none()
        && let ProviderInput::Subscription { account, .. } = &mut provider
    {
        *account = format!("{name}-acct");
    }
    SettingsCommand::SaveProvider(Box::new(SaveProvider {
        sign_in: sign_in.map(op),
        api_key: None,
        operation_id: op(id),
        expected_revision: expected,
        original_name: None,
        provider,
        management_key: None,
    }))
}

fn failed(code: ErrorCode) -> OperationState {
    OperationState::Failed { code }
}

// Given: a sign-in kept for an Add form that reported models
// When: the form asks for the models and then saves the provider with the sign-in
// Then: the models come back clean and without a request to anyone, the provider is saved with
//       the name as its account, the sign-in became that name's, and nothing is kept any more
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_sign_in_lists_its_models_and_is_saved_with_the_provider() {
    let mut f = Fixture::new();
    f.keep(
        "login-1",
        "acct-a",
        &["claude-b", "claude-a", "claude-b", ""],
    );
    assert_eq!(
        f.fetch("fetch-1", "claude-personal", "login-1").await,
        OperationState::Ready
    );
    let found = f.candidates("fetch-1");
    assert_eq!(found.provider, "claude-personal");
    assert_eq!(found.models, ["claude-a", "claude-b"]);
    assert!(
        f.drafts.models(&op("login-1")).is_some(),
        "a fetch keeps it"
    );

    let (state, message) = f.save("save-1", "claude-personal", Some("login-1")).await;
    assert_eq!(state, OperationState::Ready);
    assert_eq!(message, None);
    assert!(
        f.file().contains("[providers.claude-personal]"),
        "{}",
        f.file()
    );
    assert!(
        f.file().contains("account = \"claude-personal\""),
        "the empty account is the name: {}",
        f.file()
    );
    assert_eq!(*f.disk.committed.lock().unwrap(), ["claude-personal"]);
    assert!(f.drafts.models(&op("login-1")).is_none());
    assert_eq!(f.disk.dropped.load(Ordering::SeqCst), 1);
}

// Given: a sign-in that reported no models
// When: the form asks for them
// Then: that is an answer, not a failure
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_that_reported_no_models_lists_none() {
    let mut f = Fixture::new();
    f.keep("login-1", "acct-a", &[]);
    assert_eq!(
        f.fetch("fetch-1", "claude-personal", "login-1").await,
        OperationState::Ready
    );
    assert!(f.candidates("fetch-1").models.is_empty());
}

// Given: a name that is already a provider
// When: a kept sign-in is saved under it, and then under another name
// Then: the first save is refused as any duplicate is, nothing is written and the sign-in is kept;
//       the second goes through
#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_is_taken_refuses_the_save_and_keeps_the_sign_in() {
    let mut f = Fixture::new();
    assert_eq!(
        f.save("plain-1", "taken", None).await.0,
        OperationState::Ready
    );
    let before = f.file();
    f.keep("login-1", "acct-a", &["claude-a"]);
    let (state, _) = f.save("save-1", "taken", Some("login-1")).await;
    assert_ne!(state, OperationState::Ready);
    assert_eq!(f.file(), before);
    assert!(f.disk.committed.lock().unwrap().is_empty());
    assert!(f.drafts.models(&op("login-1")).is_some(), "still kept");
    assert_eq!(
        f.save("save-2", "other", Some("login-1")).await.0,
        OperationState::Ready
    );
    assert_eq!(*f.disk.committed.lock().unwrap(), ["other"]);
}

// Given: a name whose directory is bound to another account, and one whose record is lost
// When: a kept sign-in is saved under each
// Then: both are refused with the one sentence, nothing is written, and the sign-in stays kept so
//       that another name can take it
#[tokio::test(flavor = "multi_thread")]
async fn a_name_of_another_account_or_a_lost_record_is_refused_before_anything_is_written() {
    let mut f = Fixture::new();
    f.disk.bound.lock().unwrap().insert("mine".into(), "acct-b");
    f.disk.unusable.lock().unwrap().push("lost".into());
    f.keep("login-1", "acct-a", &["claude-a"]);
    let before = f.file();
    for (id, name) in [("save-1", "mine"), ("save-2", "lost")] {
        let (state, message) = f.save(id, name, Some("login-1")).await;
        assert_eq!(state, failed(ErrorCode::Conflict), "{name}");
        assert_eq!(message.as_deref(), Some(OTHER_ACCOUNT), "{name}");
        assert_eq!(f.file(), before, "{name}");
    }
    assert!(f.disk.committed.lock().unwrap().is_empty());
    assert!(f.drafts.models(&op("login-1")).is_some());
    // The same account may take the name of a directory it is bound to already.
    f.disk.bound.lock().unwrap().insert("same".into(), "acct-a");
    assert_eq!(
        f.save("save-3", "same", Some("login-1")).await.0,
        OperationState::Ready
    );
}

// Given: a sign-in that cannot be made permanent after the provider is written
// When: the provider is saved with it
// Then: the provider is saved, the answer says the sign-in was not kept, and the sign-in is gone
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_that_cannot_be_kept_leaves_the_provider_saved_and_says_so() {
    let mut f = Fixture::new();
    f.keep("login-1", "acct-a", &["claude-a"]);
    *f.disk.fail_commit.lock().unwrap() = true;
    let (state, message) = f.save("save-1", "claude-personal", Some("login-1")).await;
    assert_eq!(state, OperationState::Ready);
    assert_eq!(message.as_deref(), Some(NOT_SAVED));
    assert!(f.file().contains("[providers.claude-personal]"));
    assert!(f.disk.committed.lock().unwrap().is_empty());
    assert!(f.drafts.models(&op("login-1")).is_none());
    assert_eq!(f.disk.dropped.load(Ordering::SeqCst), 1);
}

// Given: a sign-in id that was never kept, one that was replaced and one that was dropped
// When: the form asks for its models and saves with it
// Then: each is refused as no longer kept, and nothing is written
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_that_is_not_kept_any_more_is_refused() {
    let mut f = Fixture::new();
    let before = f.file();
    assert_eq!(
        f.fetch("fetch-0", "p", "never").await,
        failed(ErrorCode::NotFound)
    );
    f.keep("login-1", "acct-a", &["claude-a"]);
    f.keep("login-2", "acct-a", &["claude-a"]);
    assert_eq!(
        f.fetch("fetch-1", "p", "login-1").await,
        failed(ErrorCode::NotFound),
        "replaced by the next sign-in"
    );
    f.drafts.discard(&op("login-2"));
    let (state, message) = f.save("save-1", "p", Some("login-2")).await;
    assert_eq!(state, failed(ErrorCode::NotFound));
    assert_eq!(message.as_deref(), Some(NOT_KEPT));
    assert_eq!(f.file(), before);
}

// Given: a sign-in kept for an Add form
// When: a save names an edited provider, or carries a key, together with the sign-in
// Then: the command is refused as malformed before it runs
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_is_only_for_a_new_provider_without_a_key() {
    let mut f = Fixture::new();
    f.keep("login-1", "acct-a", &["claude-a"]);
    for (original, key) in [(Some("claude-personal"), None), (None, Some("a-key"))] {
        let command = SettingsCommand::SaveProvider(Box::new(SaveProvider {
            sign_in: Some(op("login-1")),
            api_key: key.map(workbench_protocol::namespaces::auth::SecretValue::new),
            operation_id: op("bad"),
            expected_revision: f.revision(),
            original_name: original.map(str::to_owned),
            provider: subscription("claude-personal"),
            management_key: None,
        }));
        let refused = f
            .host
            .handle_command(Command::Settings(command), common::web())
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::InvalidRequest, "{original:?}");
    }
    assert!(f.drafts.models(&op("login-1")).is_some());
}

// Given: a kept sign-in and an Add form with no model enabled
// When: the provider is saved with the sign-in
// Then: the core refuses it with a reason about the models, writes nothing, commits no sign-in and
//       keeps the sign-in for another try
#[tokio::test(flavor = "multi_thread")]
async fn a_save_with_no_model_is_refused_with_a_reason_and_keeps_the_sign_in() {
    let mut f = Fixture::new();
    f.keep("login-1", "acct-a", &["claude-a"]);
    let before = f.file();
    let mut provider = subscription("claude-personal");
    if let ProviderInput::Subscription { models, .. } = &mut provider {
        models.clear();
    }
    let command = SettingsCommand::SaveProvider(Box::new(SaveProvider {
        sign_in: Some(op("login-1")),
        api_key: None,
        operation_id: op("save-0"),
        expected_revision: f.revision(),
        original_name: None,
        provider,
        management_key: None,
    }));
    let refused = f
        .host
        .handle_command(Command::Settings(command), common::web());
    let reason = match refused {
        Err(error) => format!("{error:?}"),
        Ok(_) => {
            let view = f.settings.wait_operation(&op("save-0")).await.unwrap();
            assert!(
                matches!(view.operation.state, OperationState::Failed { .. }),
                "{view:?}"
            );
            format!("{:?}", view.message)
        }
    };
    println!("reason: {reason}");
    assert!(reason.to_lowercase().contains("model"), "{reason}");
    assert_eq!(f.file(), before);
    assert!(f.disk.committed.lock().unwrap().is_empty());
    assert!(f.drafts.models(&op("login-1")).is_some());
}
