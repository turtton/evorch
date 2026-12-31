//! What a save with a Codex sign-in writes when the sign-in changes between its judgement and
//! its take. The real sign-in is `commands_suite/codex_draft_sign_in.rs`.
use super::tests::NoModel;
use super::*;
use crate::areas::AreaTasks;
use crate::areas::auth::{DRAFT_LIFETIME, DraftSignIns, HeldSignIn, KeepRefusal};
use crate::projection::Projection;
use event_bus::EventBus;
use runtime::AgentRuntime;
use workbench_protocol::namespaces::settings::{ProviderInput, SaveProvider, SettingsCommand};

const A: &str = "evorch-codex-0123456789abcdef0123456789abcdef";

struct Held {
    account: Option<&'static str>,
}

impl HeldSignIn for Held {
    fn method(&self) -> LoginMethod {
        LoginMethod::Codex
    }

    fn models(&self) -> &[String] {
        &[]
    }

    fn precheck(&self, _: &str) -> Result<(), KeepRefusal> {
        Ok(())
    }

    fn target_account(&self) -> Option<&str> {
        self.account
    }

    fn commit(self: Box<Self>, _: &str) -> Result<(), KeepRefusal> {
        panic!("a sign-in that was taken away is not committed")
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    _projection: Arc<Projection>,
    settings: SettingsArea,
    drafts: Arc<DraftSignIns>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "version = 3\n").unwrap();
        let bus = Arc::new(EventBus::new(64));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(NoModel),
        );
        let handle = tokio::runtime::Handle::current();
        let projection = Projection::new(runtime, &handle, Default::default());
        let tasks = AreaTasks::new(handle);
        let settings = SettingsArea::with_parts(SettingsParts {
            config_dir: dir.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            reload_models: Arc::new(|| Ok(())),
            tasks: tasks.clone(),
            source: projection.source("settings").unwrap(),
            features: Arc::new(feature_options::Unwired),
            model_fetch: provider_models::ModelFetch::unsupported(),
        });
        let drafts = DraftSignIns::new(tasks, DRAFT_LIFETIME);
        settings.bind_drafts(drafts.clone());
        Self {
            dir,
            _projection: projection,
            settings,
            drafts,
        }
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("config.toml")).unwrap()
    }

    async fn save(&self, login: &OperationId) -> SettingsOperationView {
        let id = OperationId::new("save").unwrap();
        self.settings
            .submit(
                SettingsCommand::SaveProvider(Box::new(SaveProvider {
                    operation_id: id.clone(),
                    expected_revision: self.settings.snapshot().unwrap().revision,
                    original_name: None,
                    provider: ProviderInput::Codex {
                        name: "codex".into(),
                        account: "typed-account".into(),
                        base_url: String::new(),
                        models: vec![],
                        default_model: String::new(),
                        show_quota: None,
                        max_concurrent_requests: None,
                        stop_at_quota_used_percent: None,
                        stop_below_balance_usd: None,
                    },
                    api_key: None,
                    management_key: None,
                    sign_in: Some(login.clone()),
                })),
                None,
                None,
            )
            .unwrap();
        self.settings.wait_operation(&id).await.unwrap()
    }
}

// Given: a save that judged a Codex sign-in / When: it is gone before the save takes it / Then:
// the file names the account that was judged, never the typed one, and the save says the
// sign-in was not kept
#[tokio::test]
async fn a_sign_in_lost_after_its_judgement_leaves_the_judged_account_signed_out() {
    let f = Fixture::new();
    let login = OperationId::new("login").unwrap();
    assert!(
        f.drafts
            .hold(login.clone(), Box::new(Held { account: Some(A) }))
    );
    let (drafts, id) = (f.drafts.clone(), login.clone());
    let inner = f.settings.inner.as_ref().unwrap();
    *inner.after_check_sign_in.lock().unwrap() = Some(Box::new(move || {
        assert!(drafts.take(&id).is_some());
    }));

    let view = f.save(&login).await;

    assert_eq!(view.operation.state, OperationState::Ready);
    assert_eq!(
        view.message.as_deref(),
        Some("Saved. The sign-in could not be kept; sign in again.")
    );
    let file = f.file();
    assert!(
        file.contains(A) && !file.contains("typed-account"),
        "{file}"
    );
}

// Given: a Codex sign-in with no account to save under / When: saved with it / Then: it is
// refused before anything is written
#[tokio::test]
async fn a_codex_sign_in_without_an_account_writes_nothing() {
    let f = Fixture::new();
    let login = OperationId::new("login").unwrap();
    assert!(
        f.drafts
            .hold(login.clone(), Box::new(Held { account: None }))
    );

    let view = f.save(&login).await;

    assert_eq!(
        view.operation.state,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        }
    );
    assert_eq!(f.file(), "version = 3\n");
    assert!(f.drafts.models(&login).is_some());
}
