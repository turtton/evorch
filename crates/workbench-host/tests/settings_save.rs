//! The `settings` area through the production command path: no lost update,
//! the protected restart targets, and a stalled reload that stops nobody.
mod common;

use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use workbench_host::{
    CommandHost,
    areas::{
        AreaTasks, Areas,
        settings::{SettingsArea, SettingsParts},
    },
    commands::CommandService,
};
use workbench_protocol::{
    WorkbenchError,
    commands::{Command, CommandDisposition},
    errors::ErrorCode,
    events::{Subscribe, SubscriptionScope, UiEvent},
    ids::{OperationId, SessionId},
    namespaces::settings::*,
    operation::OperationState,
    queries::{Query, QueryReply},
};

const TARGET: &str = "[core.restart.targets.web]\npath = '/usr/bin/true'\n";
const PROVIDER: &str = "[providers.local]\n\
type = 'openai-compatible'\n\
base_url = 'https://llm.example.invalid/v1'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
models = ['m']\n\
default_model = 'm'\n";

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

/// A reload that can be held, as a model composition waiting on the network.
#[derive(Default)]
struct Reload {
    held: Mutex<bool>,
    released: Condvar,
    calls: AtomicUsize,
    /// The next hooks fail, after composing part of the models.
    fail: std::sync::atomic::AtomicBool,
    /// What the failing hook says; a default sentence when empty.
    reason: Mutex<String>,
    entered: tokio::sync::Notify,
    /// The configuration the hook composed from: the file as the hook reads it
    /// when it gets going again after being held.
    composed: Mutex<Vec<String>>,
    /// The limit on resident SDK sessions the running core uses: set from the configuration a
    /// hook that succeeded composed (the real hook applies it only then), or by a test directly.
    running: std::sync::atomic::AtomicU32,
}

/// The running core as far as the settings area asks it: only the resident session limit.
struct ResidentRuntime(Arc<Reload>);

impl workbench_host::areas::settings::feature_options::FeatureRuntime for ResidentRuntime {
    fn pull_requests(&self) -> Option<config::PullRequestsConfig> {
        None
    }

    fn apply_pull_requests(&self, _: config::PullRequestsConfig) -> Result<(), String> {
        Err("pull request tracking has not started in this core".into())
    }

    fn web_tools_enabled(&self) -> Option<bool> {
        None
    }

    fn set_web_tools_enabled(&self, _: bool) {}

    fn sandbox_escalation(&self) -> Option<(config::EscalationApproval, bool)> {
        None
    }

    fn apply_sandbox_escalation(
        &self,
        _: config::EscalationApproval,
        _: bool,
    ) -> Result<(), String> {
        Err("no running escalation policy".into())
    }

    fn resident_session_limit(&self) -> Option<u32> {
        Some(self.0.running.load(Ordering::SeqCst))
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    host: CommandHost,
    settings: SettingsArea,
    reload: Arc<Reload>,
    /// Who the commands are made as: a human on the web unless a test says otherwise.
    provenance: workbench_protocol::envelope::Provenance,
    /// The message the last finished operation ended with.
    message: Option<String>,
}

impl Fixture {
    fn new(initial: &str) -> Self {
        Self::with_fetch(
            initial,
            workbench_host::areas::settings::provider_models::ModelFetch::unsupported(),
        )
    }

    fn with_fetch(
        initial: &str,
        model_fetch: workbench_host::areas::settings::provider_models::ModelFetch,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), initial).unwrap();
        let reload = Arc::new(Reload::default());
        reload
            .running
            .store(config::DEFAULT_MAX_RESIDENT_SESSIONS, Ordering::SeqCst);
        let hook = reload.clone();
        let config_path = dir.path().join("config.toml");
        let reload_models: workbench_host::areas::ReloadModels = Arc::new(move || {
            hook.calls.fetch_add(1, Ordering::SeqCst);
            hook.entered.notify_one();
            let mut held = hook.held.lock().unwrap();
            while *held {
                held = hook.released.wait(held).unwrap();
            }
            hook.composed
                .lock()
                .unwrap()
                .push(std::fs::read_to_string(&config_path).unwrap());
            if hook.fail.load(Ordering::SeqCst) {
                let reason = hook.reason.lock().unwrap().clone();
                return Err(if reason.is_empty() {
                    "a project did not load".into()
                } else {
                    reason
                });
            }
            let text = hook
                .composed
                .lock()
                .unwrap()
                .last()
                .cloned()
                .unwrap_or_default();
            if let Ok(limit) = config::Config::load_standalone_text(&text)
                .and_then(|config| config.resident_session_limit())
            {
                hook.running.store(limit, Ordering::SeqCst);
            }
            Ok(())
        });
        let service = CommandService::new(common::runtime(), tokio::runtime::Handle::current());
        let host = CommandHost::new(service);
        let source = host.projection().source("settings").unwrap();
        let settings = SettingsArea::with_parts(SettingsParts {
            config_dir: dir.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            reload_models,
            tasks: AreaTasks::new(tokio::runtime::Handle::current()),
            source,
            features: Arc::new(ResidentRuntime(reload.clone())),
            model_fetch,
        });
        let host = host.with_areas(Areas {
            settings: settings.clone(),
            ..Default::default()
        });
        Self {
            dir,
            host,
            settings,
            reload,
            provenance: common::web(),
            message: None,
        }
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("config.toml")).unwrap()
    }

    fn snapshot(&self) -> SettingsSnapshot {
        match self
            .host
            .handle_query(
                &SessionId::new("session").unwrap(),
                &Query::Settings(SettingsQuery::GetSettingsSnapshot {}),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Settings(SettingsReply::Settings(snapshot)) => *snapshot,
            other => panic!("{other:?}"),
        }
    }

    fn run(&mut self, command: SettingsCommand) -> Result<CommandDisposition, WorkbenchError> {
        let reply = self
            .host
            .handle_command(Command::Settings(command), self.provenance.clone())?;
        Ok(reply.disposition)
    }

    async fn finish(&mut self, id: &str, command: SettingsCommand) -> OperationState {
        self.run(command).unwrap();
        let view = self.settings.wait_operation(&op(id)).await.unwrap();
        self.message = view.message;
        view.operation.state
    }

    async fn save_document(&mut self, id: &str, text: &str) -> OperationState {
        let expected = self.snapshot().revision;
        self.finish(
            id,
            SettingsCommand::SaveDocument(SaveDocument {
                operation_id: op(id),
                expected_revision: expected,
                text: text.to_owned(),
            }),
        )
        .await
    }
}

fn provider(name: &str, default_model: &str) -> ProviderInput {
    ProviderInput::OpenaiCompatible {
        name: name.into(),
        kind: OpenaiCompatibleKind::OpenaiCompatible,
        base_url: "https://llm.example.invalid/v1".into(),
        credential: CredentialRef::Env {
            var: "EVORCH_TEST_ABSENT_KEY".into(),
        },
        models: vec![model(default_model, true)],
        excluded_models: vec![],
        default_model: default_model.into(),
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
        supports_fast: false,
    }
}

fn model(id: &str, enabled: bool) -> ModelInput {
    ModelInput {
        id: id.into(),
        enabled,
        kind: None,
        context_override: None,
    }
}

fn save_provider(id: &str, expected: SettingsRevision, input: ProviderInput) -> SettingsCommand {
    SettingsCommand::SaveProvider(Box::new(SaveProvider {
        sign_in: None,
        api_key: None,
        operation_id: op(id),
        expected_revision: expected,
        original_name: None,
        provider: input,
        management_key: None,
    }))
}

fn edit_provider(id: &str, expected: SettingsRevision, input: ProviderInput) -> SettingsCommand {
    let original_name = input.name().to_owned();
    SettingsCommand::SaveProvider(Box::new(SaveProvider {
        sign_in: None,
        api_key: None,
        operation_id: op(id),
        expected_revision: expected,
        original_name: Some(original_name),
        provider: input,
        management_key: None,
    }))
}

fn denied() -> OperationState {
    OperationState::Failed {
        code: ErrorCode::PermissionDenied,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_saves_of_one_revision_end_as_one_success_and_one_stale() {
    let mut f = Fixture::new("version = 3\n");
    let revision = f.snapshot().revision;
    f.run(save_provider(
        "first",
        revision.clone(),
        provider("one", "a"),
    ))
    .unwrap();
    f.run(save_provider("second", revision, provider("two", "b")))
        .unwrap();
    let first = f.settings.wait_operation(&op("first")).await.unwrap();
    let second = f.settings.wait_operation(&op("second")).await.unwrap();
    // The one that lost wrote nothing, so it names no revision.
    for view in [&first, &second] {
        if view.operation.state != OperationState::Ready {
            assert_eq!(view.revision, None);
        }
    }
    let mut states = [first.operation.state, second.operation.state];
    states.sort_by_key(|state| format!("{state:?}"));
    assert_eq!(
        states,
        [
            OperationState::Failed {
                code: ErrorCode::StaleRevision
            },
            OperationState::Ready
        ]
    );
    // Exactly one of the two providers is in the file: no update was lost
    // silently.
    let file = f.file();
    assert_eq!(
        file.contains("[providers.one]") as u8 + file.contains("[providers.two]") as u8,
        1,
        "{file}"
    );
    let snapshot = f.snapshot();
    assert_eq!(snapshot.providers.len(), 1);
    // The one that won applied itself; the stale one reloaded nothing.
    assert!(!snapshot.pending_apply());
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_operation_id_is_answered_once() {
    let mut f = Fixture::new("version = 3\n");
    let revision = f.snapshot().revision;
    let command = save_provider("save-1", revision.clone(), provider("one", "a"));
    assert_eq!(
        f.run(command.clone()).unwrap(),
        CommandDisposition::Accepted
    );
    f.settings.wait_operation(&op("save-1")).await.unwrap();
    assert_eq!(f.run(command).unwrap(), CommandDisposition::AlreadyApplied);
    // The same id for another request is refused, not re-run.
    let other = save_provider("save-1", revision, provider("two", "b"));
    assert_eq!(f.run(other).unwrap_err().code, ErrorCode::Conflict);
    assert!(!f.file().contains("[providers.two]"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_save_is_applied_by_the_save_itself() {
    let mut f = Fixture::new("version = 3\n");
    let revision = f.snapshot().revision;
    let saved = f
        .finish(
            "save-1",
            save_provider("save-1", revision, provider("one", "a")),
        )
        .await;
    assert_eq!(saved, OperationState::Ready);
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 1);
    let snapshot = f.snapshot();
    assert!(!snapshot.pending_apply());
    assert_eq!(snapshot.applied_revision, Some(snapshot.revision));

    // An explicit reload (a "Try again") of an applied file still recomposes it.
    let reloaded = f
        .finish(
            "reload-1",
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: op("reload-1"),
            }),
        )
        .await;
    assert_eq!(reloaded, OperationState::Ready);
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 2);
    let snapshot = f.snapshot();
    assert!(!snapshot.pending_apply());
    assert_eq!(snapshot.applied_revision, Some(snapshot.revision));
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_targets_cannot_be_changed_by_a_whole_document_save_without_a_local_proof() {
    let base = format!("version = 3\n{TARGET}{PROVIDER}");
    let mut f = Fixture::new(&base);
    let cases = [
        // removed: the section is gone
        ("omitted", format!("version = 3\n{PROVIDER}")),
        (
            "removed",
            format!("version = 3\n[core]\nidle_grace_secs = 9\n{PROVIDER}"),
        ),
        (
            "path-changed",
            format!("version = 3\n[core.restart.targets.web]\npath = '/bin/sh'\n{PROVIDER}"),
        ),
        (
            "renamed",
            format!(
                "version = 3\n[core.restart.targets.other]\npath = '/usr/bin/true'\n{PROVIDER}"
            ),
        ),
        (
            "added",
            format!(
                "version = 3\n{TARGET}[core.restart.targets.extra]\npath = '/bin/ls'\n{PROVIDER}"
            ),
        ),
    ];
    // A client that only says it is the desktop has no proof either.
    let claimed = workbench_protocol::envelope::Provenance::human(
        workbench_protocol::envelope::Surface::Desktop,
        workbench_protocol::ids::ClientId::new("claims-desktop").unwrap(),
    );
    for (who, provenance) in [("web", common::web()), ("desktop", claimed)] {
        f.provenance = provenance;
        for (name, text) in &cases {
            let id = format!("{who}-{name}");
            assert_eq!(f.save_document(&id, text).await, denied(), "{id}");
            assert_eq!(f.file(), base, "{id} reached the file");
            let message = f.message.take().unwrap_or_default();
            assert!(
                message.contains(
                    "Remote or unverified connections cannot change core.restart.targets"
                ),
                "{id}: {message}"
            );
        }
    }

    // A save that leaves them alone goes through, and keeps them.
    let kept = format!("version = 3\n[core]\nidle_grace_secs = 9\n{TARGET}{PROVIDER}");
    assert_eq!(f.save_document("kept", &kept).await, OperationState::Ready);
    assert!(f.file().contains("path = '/usr/bin/true'"), "{}", f.file());
    assert!(f.file().contains("idle_grace_secs = 9"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_partial_save_leaves_the_restart_targets_as_they_are() {
    let base = format!("version = 3\n{TARGET}{PROVIDER}");
    let mut f = Fixture::new(&base);
    let revision = f.snapshot().revision;
    let state = f
        .finish(
            "provider-1",
            save_provider("provider-1", revision, provider("added", "x")),
        )
        .await;
    assert_eq!(state, OperationState::Ready);
    let file = f.file();
    assert!(file.contains("[providers.added]"), "{file}");
    assert!(file.contains("[core.restart.targets.web]"), "{file}");
    assert!(file.contains("path = '/usr/bin/true'"), "{file}");

    let revision = f.snapshot().revision;
    let state = f
        .finish(
            "delete-1",
            SettingsCommand::DeleteProvider(DeleteProvider {
                operation_id: op("delete-1"),
                expected_revision: revision,
                name: "added".into(),
            }),
        )
        .await;
    assert_eq!(state, OperationState::Ready);
    assert!(f.file().contains("path = '/usr/bin/true'"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_document_is_refused_without_echoing_its_secrets() {
    let mut f = Fixture::new("version = 3\n");
    let state = f
        .save_document(
            "bad-1",
            "version = 3\n[providers.x]\napi_key = 'SENTINEL-d41d8cd98f00b204'\n",
        )
        .await;
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    let view = f.settings.operation(&op("bad-1")).unwrap();
    let wire = serde_json::to_string(&view).unwrap();
    assert!(!wire.contains("SENTINEL"), "{wire}");
    assert_eq!(f.file(), "version = 3\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_reload_stops_no_client_but_the_saves_wait_for_it() {
    let mut f = Fixture::new("version = 3\n");
    *f.reload.held.lock().unwrap() = true;
    f.run(SettingsCommand::ReloadModels(ReloadModels {
        operation_id: op("reload-1"),
    }))
    .unwrap();
    f.reload.entered.notified().await;

    // The reload is stuck: reads answer, and a save is accepted at once (the
    // handler does not wait) but does not run before the reload ends.
    assert_eq!(
        f.settings
            .operation(&op("reload-1"))
            .unwrap()
            .operation
            .state,
        OperationState::Pending
    );
    let revision = f.snapshot().revision;
    f.run(save_provider("save-1", revision, provider("one", "a")))
        .unwrap();
    assert_eq!(
        f.settings.operation(&op("save-1")).unwrap().operation.state,
        OperationState::Pending
    );
    assert_eq!(f.settings.operations().unwrap().len(), 2);
    assert_eq!(f.file(), "version = 3\n", "the save waits for the reload");

    *f.reload.held.lock().unwrap() = false;
    f.reload.released.notify_all();
    for id in ["reload-1", "save-1"] {
        assert_eq!(
            f.settings
                .wait_operation(&op(id))
                .await
                .unwrap()
                .operation
                .state,
            OperationState::Ready
        );
    }
    assert!(f.file().contains("[providers.one]"));
    // The reload ran, then the save applied itself.
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 2);
}

/// A hook that fails may already have replaced some of the models (the startup
/// one, then a project that did not load): no file is known to be what the runs
/// use. Putting the old file back gives the old hash, which must not be shown as
/// applied; only a reload that succeeds is.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_reload_leaves_the_applied_state_unknown_until_one_succeeds() {
    let base = format!("version = 3\n{PROVIDER}");
    let mut f = Fixture::new(&base);
    let mut events = subscribe(&f);
    let first = f.snapshot().revision;
    assert_eq!(f.snapshot().applied_revision.as_ref(), Some(&first));

    // B is saved and the reload it starts fails part-way: the file is kept, and the save says
    // which revision it wrote.
    let changed = format!("{base}# B\n");
    f.reload.fail.store(true, Ordering::SeqCst);
    assert_eq!(
        f.save_document("save-b", &changed).await,
        OperationState::Failed {
            code: ErrorCode::Internal
        }
    );
    assert_eq!(f.file(), changed);
    let snapshot = f.snapshot();
    assert_eq!(
        f.settings.operation(&op("save-b")).unwrap().revision,
        Some(snapshot.revision.clone())
    );
    assert_eq!(snapshot.applied_revision, None);
    assert_eq!(
        snapshot.apply_failure.as_deref(),
        Some("a project did not load")
    );
    assert!(snapshot.pending_apply());

    // A is put back: its hash is the one that was applied before, and is still
    // not shown as applied, because the models are a mixture (its own reload fails too).
    assert_eq!(
        f.save_document("save-a", &base).await,
        OperationState::Failed {
            code: ErrorCode::Internal
        }
    );
    let snapshot = f.snapshot();
    assert_eq!(snapshot.revision, first);
    assert_eq!(snapshot.applied_revision, None);
    assert!(snapshot.pending_apply());
    assert!(snapshot.apply_failure.is_some());
    assert_eq!(
        last_announced(&mut events, 2).await,
        Some((first.clone(), None))
    );

    // The next reload that succeeds makes it applied again, and the reason goes.
    f.reload.fail.store(false, Ordering::SeqCst);
    assert_eq!(
        f.finish(
            "reload-2",
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: op("reload-2")
            }),
        )
        .await,
        OperationState::Ready
    );
    let snapshot = f.snapshot();
    assert_eq!(snapshot.applied_revision.as_ref(), Some(&first));
    assert_eq!(snapshot.apply_failure, None);
    assert!(!snapshot.pending_apply());
}

/// What a failed hook says is bounded and secret-free before any client reads
/// it: a key-looking token is redacted, control characters become spaces and the
/// text is cut at the limit.
#[tokio::test(flavor = "multi_thread")]
async fn the_reason_a_reload_failed_is_redacted_and_bounded() {
    let mut f = Fixture::new("version = 3\n");
    let leaked = format!("sk-{}", "a".repeat(30));
    *f.reload.reason.lock().unwrap() = format!(
        "rejected {leaked}\nnext\tline {}",
        "x".repeat(MAX_MESSAGE_BYTES * 2)
    );
    f.reload.fail.store(true, Ordering::SeqCst);
    f.finish(
        "reload-1",
        SettingsCommand::ReloadModels(ReloadModels {
            operation_id: op("reload-1"),
        }),
    )
    .await;
    let reason = f.snapshot().apply_failure.expect("a reason is kept");
    assert!(!reason.contains(&leaked), "{reason}");
    assert!(reason.contains("rejected "), "{reason}");
    assert!(reason.len() <= MAX_MESSAGE_BYTES, "{}", reason.len());
    assert!(!reason.contains(['\n', '\t']), "{reason:?}");
}

/// The newest snapshot announcement once `completed` operations have ended.
/// A snapshot is announced before the operation that caused it completes, so
/// nothing later can follow the last completion.
async fn last_announced(
    events: &mut workbench_host::subscriptions::Subscription,
    completed: usize,
) -> Option<(SettingsRevision, Option<SettingsRevision>)> {
    let (mut last, mut done) = (None, 0);
    while done < completed {
        match events.recv().await.expect("the subscription is open").event {
            UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged {
                revision,
                applied_revision,
            }) => last = Some((revision, applied_revision)),
            UiEvent::Settings(SettingsEvent::SettingsOperationCompleted { .. }) => done += 1,
            _ => {}
        }
    }
    last
}

fn subscribe(f: &Fixture) -> workbench_host::subscriptions::Subscription {
    f.host
        .projection()
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .unwrap()
}

/// A save cannot land while the hook composes: what the hook composed from is
/// the file whose revision is marked applied, the hook runs once, and the saves
/// that waited then run on top and apply themselves (A, then B written during the reload, then A
/// again: the revision alone could not tell the first A from the last).
#[tokio::test(flavor = "multi_thread")]
async fn what_the_hook_composed_is_what_is_marked_applied_whatever_is_saved_meanwhile() {
    let base = format!("version = 3\n{PROVIDER}");
    let mut f = Fixture::new(&base);
    let mut events = subscribe(&f);
    let first = f.snapshot().revision;

    *f.reload.held.lock().unwrap() = true;
    f.run(SettingsCommand::ReloadModels(ReloadModels {
        operation_id: op("reload-1"),
    }))
    .unwrap();
    f.reload.entered.notified().await;
    let changed = format!("{base}# changed meanwhile\n");
    f.run(SettingsCommand::SaveDocument(SaveDocument {
        operation_id: op("save-b"),
        expected_revision: first.clone(),
        text: changed.clone(),
    }))
    .unwrap();
    *f.reload.held.lock().unwrap() = false;
    f.reload.released.notify_all();
    f.settings.wait_operation(&op("reload-1")).await.unwrap();
    f.settings.wait_operation(&op("save-b")).await.unwrap();

    // The first reload composed the file as it was when it began, and the save that waited
    // for it was composed after it, by its own apply: the hook never saw B mid-reload.
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *f.reload.composed.lock().unwrap(),
        vec![base.clone(), changed.clone()]
    );
    let snapshot = f.snapshot();
    assert_eq!(f.file(), changed);
    assert_ne!(snapshot.revision, first);
    assert_eq!(snapshot.applied_revision.as_ref(), Some(&snapshot.revision));

    // Back to A: the saved file is what was composed, and is shown applied.
    assert_eq!(
        f.save_document("save-a", &base).await,
        OperationState::Ready
    );
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        *f.reload.composed.lock().unwrap(),
        vec![base.clone(), changed.clone(), base.clone()]
    );
    let snapshot = f.snapshot();
    assert_eq!(snapshot.revision, first);
    assert_eq!(snapshot.applied_revision.as_ref(), Some(&first));
    assert_eq!(
        last_announced(&mut events, 3).await,
        Some((snapshot.revision, snapshot.applied_revision))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_saves_and_reloads_end_with_one_consistent_snapshot() {
    let mut f = Fixture::new("version = 3\n");
    let mut events = subscribe(&f);
    for round in 0..16 {
        let (save, reload) = (format!("save-{round}"), format!("reload-{round}"));
        let revision = f.snapshot().revision;
        f.run(save_provider(
            &save,
            revision,
            provider(&format!("p{round}"), "a"),
        ))
        .unwrap();
        f.run(SettingsCommand::ReloadModels(ReloadModels {
            operation_id: op(&reload),
        }))
        .unwrap();
        for id in [&save, &reload] {
            assert_eq!(
                f.settings
                    .wait_operation(&op(id))
                    .await
                    .unwrap()
                    .operation
                    .state,
                OperationState::Ready
            );
        }

        let snapshot = f.snapshot();
        assert_eq!(
            last_announced(&mut events, 2).await,
            Some((snapshot.revision, snapshot.applied_revision)),
            "round {round}"
        );
    }
}

/// The core starts with the strict load. A document the lenient load accepts by
/// dropping what it does not know is not saved: it would be written and then
/// refuse to start.
#[tokio::test(flavor = "multi_thread")]
async fn a_document_the_core_would_not_start_with_is_refused_on_a_whole_save() {
    let base = format!("version = 3\n{PROVIDER}");
    let mut f = Fixture::new(&base);
    let unknown = format!("{base}[providers.local.not_a_setting]\nvalue = 'SENTINEL-UNKNOWN'\n");
    let misspelt = base.replace("default_model", "defualt_model");
    for (id, text) in [("save-1", unknown), ("save-2", misspelt)] {
        let state = f.save_document(id, &text).await;
        assert!(
            matches!(
                state,
                OperationState::Failed {
                    code: ErrorCode::InvalidRequest
                }
            ),
            "{id}: {state:?}"
        );
        let view = f.settings.operation(&op(id)).unwrap();
        let wire = serde_json::to_string(&view).unwrap();
        assert!(!wire.contains("SENTINEL"), "{wire}");
        assert_eq!(f.file(), base, "{id}");
    }
    // The same document without the stray field is saved.
    let fixed = format!("{base}# a comment\n");
    assert_eq!(
        f.save_document("save-3", &fixed).await,
        OperationState::Ready
    );
    assert_eq!(f.file(), fixed);
}

/// A typed (partial) save does not repair or extend a file the core would
/// refuse: the file is left as it is, and the whole-document save is the way
/// to fix it.
#[tokio::test(flavor = "multi_thread")]
async fn a_partial_save_does_not_build_on_a_file_the_core_would_not_start_with() {
    let broken = format!("version = 3\n{PROVIDER}[providers.local.not_a_setting]\nvalue = 1\n");
    let mut f = Fixture::new(&broken);
    let revision = f.snapshot().revision;
    let state = f
        .finish(
            "save-1",
            save_provider("save-1", revision, provider("two", "b")),
        )
        .await;
    assert!(
        matches!(
            state,
            OperationState::Failed {
                code: ErrorCode::InvalidRequest
            }
        ),
        "{state:?}"
    );
    assert_eq!(f.file(), broken);
    // Fixed by a whole save, the typed saves work again.
    let fixed = format!("version = 3\n{PROVIDER}");
    assert_eq!(
        f.save_document("save-2", &fixed).await,
        OperationState::Ready
    );
    let revision = f.snapshot().revision;
    assert_eq!(
        f.finish(
            "save-3",
            save_provider("save-3", revision, provider("two", "b"))
        )
        .await,
        OperationState::Ready
    );
    assert!(f.file().contains("[providers.two]"));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_whole_save_keeps_the_mode_of_the_file_it_replaces() {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new("version = 3\n");
    let path = f.dir.path().join("config.toml");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        f.save_document("save-1", "version = 3\n# saved\n").await,
        OperationState::Ready
    );
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

/// A client names a model by its id and `enabled` only. Saving the provider must keep
/// what the file already says about that model, and change only what was sent.
#[tokio::test(flavor = "multi_thread")]
async fn saving_a_provider_keeps_the_detail_of_a_model_the_file_already_has() {
    let mut f = Fixture::new(
        "version = 3\n\
[providers.local]\n\
type = 'openai-compatible'\n\
base_url = 'https://llm.example.invalid/v1'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
models = [{ id = 'm', enabled = true, context_window = 123456, input_price = 1.5, effort_levels = ['low', 'high'], image_input = false }, 'other']\n\
default_model = 'm'\n",
    );
    let revision = f.snapshot().revision;
    let mut input = provider("local", "m");
    if let ProviderInput::OpenaiCompatible { models, .. } = &mut input {
        models[0].context_override = Some(123_456);
        models.push(model("other", false));
        models.push(model("fresh", true));
    }
    f.run(SettingsCommand::SaveProvider(Box::new(SaveProvider {
        sign_in: None,
        api_key: None,
        operation_id: op("keep"),
        expected_revision: revision,
        original_name: Some("local".into()),
        provider: input,
        management_key: None,
    })))
    .unwrap();
    let state = f.settings.wait_operation(&op("keep")).await.unwrap();
    assert_eq!(state.operation.state, OperationState::Ready);
    let config = config::Config::load_unresolved_with_file_text(
        &config::LoadOptions {
            user_config_dir: Some("/nonexistent/evorch-settings-test".into()),
            read_env: false,
            ..Default::default()
        },
        std::path::Path::new("/nonexistent/evorch-settings-test/config.toml"),
        &f.file(),
    )
    .unwrap();
    let models = &config.providers["local"].models;
    let by_id = |id: &str| models.iter().find(|model| model.id == id).unwrap();
    assert_eq!(by_id("m").context_window, Some(123_456), "{models:?}");
    assert_eq!(by_id("m").input_price, Some(1.5));
    assert_eq!(
        by_id("m").effort_levels.as_deref(),
        Some(&["low".to_owned(), "high".to_owned()][..])
    );
    assert_eq!(by_id("m").image_input, Some(false));
    assert!(by_id("m").enabled);
    assert!(!by_id("other").enabled, "the sent flag is applied");
    assert!(by_id("fresh").enabled);
}

const DETAILED_PROVIDER: &str = "[providers.local]\n\
type = 'openai-compatible'\n\
base_url = 'https://llm.example.invalid/v1'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
models = [{ id = 'm', enabled = true, context_window = 123456, input_price = 1.5 }]\n\
default_model = 'm'\n";

/// The file is valid only together with its drop-in (`stable_poll_seconds` must not be
/// below `pending_poll_seconds`): reading the models must not depend on that.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_save_keeps_model_detail_when_the_file_is_valid_only_with_its_drop_ins() {
    let mut f = Fixture::new(&format!(
        "version = 3\ninclude = [\"config.d/*.toml\"]\n[pull_requests]\npending_poll_seconds = 600\n{DETAILED_PROVIDER}"
    ));
    let drop_ins = f.dir.path().join("config.d");
    std::fs::create_dir(&drop_ins).unwrap();
    std::fs::write(
        drop_ins.join("pr.toml"),
        "[pull_requests]\nstable_poll_seconds = 900\n",
    )
    .unwrap();
    let revision = f.snapshot().revision;
    f.run(SettingsCommand::SaveProvider(Box::new(SaveProvider {
        sign_in: None,
        api_key: None,
        operation_id: op("layered"),
        expected_revision: revision,
        original_name: Some("local".into()),
        provider: {
            let mut input = provider("local", "m");
            if let ProviderInput::OpenaiCompatible { models, .. } = &mut input {
                models[0].context_override = Some(123_456);
            }
            input
        },
        management_key: None,
    })))
    .unwrap();
    let state = f.settings.wait_operation(&op("layered")).await.unwrap();
    assert_eq!(state.operation.state, OperationState::Ready, "{state:?}");
    let file = f.file();
    assert!(file.contains("context_window = 123456"), "{file}");
    assert!(file.contains("input_price = 1.5"), "{file}");
}

/// Models that cannot be read are not replaced by a save that cannot see their detail.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_save_is_refused_when_the_existing_models_cannot_be_read() {
    let broken = DETAILED_PROVIDER.replace(
        "models = [{ id = 'm', enabled = true, context_window = 123456, input_price = 1.5 }]",
        "models = 'not a list'",
    );
    let initial = format!("version = 3\n{broken}");
    let mut f = Fixture::new(&initial);
    let revision = f.snapshot().revision;
    f.run(SettingsCommand::SaveProvider(Box::new(SaveProvider {
        sign_in: None,
        api_key: None,
        operation_id: op("unreadable"),
        expected_revision: revision,
        original_name: Some("local".into()),
        provider: provider("local", "m"),
        management_key: None,
    })))
    .unwrap();
    let state = f.settings.wait_operation(&op("unreadable")).await.unwrap();
    assert_eq!(
        state.operation.state,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        },
        "{state:?}"
    );
    assert!(
        state
            .message
            .as_deref()
            .is_some_and(|m| m.contains("could not be read")),
        "the reason is shown: {state:?}"
    );
    assert_eq!(f.file(), initial, "nothing was written");
}

const QUOTA_FILE: &str = "version = 3\n\
[providers.codex]\n\
type = 'openai-codex'\n\
api_protocol = 'openai-codex-responses'\n\
base_url = 'https://chatgpt.example.invalid/backend-api'\n\
credential = { type = 'keyring', service = 'evorch', account = 'codex' }\n\
models = ['gpt-6-astra']\n\
default_model = 'gpt-6-astra'\n";

fn codex(show_quota: Option<bool>) -> ProviderInput {
    ProviderInput::Codex {
        name: "codex".into(),
        account: "codex".into(),
        base_url: "https://chatgpt.example.invalid/backend-api".into(),
        models: vec![model("gpt-6-astra", true)],
        default_model: "gpt-6-astra".into(),
        show_quota,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
    }
}

fn applied(f: &Fixture) -> bool {
    !f.snapshot().pending_apply()
}

/// The footer switch is saved with the provider in one write, defaults to on for a
/// subscription kind, and is not a model change: it must not leave a reload waiting.
#[tokio::test(flavor = "multi_thread")]
async fn a_quota_only_save_needs_no_reload_but_a_model_change_reloads() {
    let mut f = Fixture::new(QUOTA_FILE);
    let view = |f: &Fixture| {
        f.snapshot()
            .providers
            .into_iter()
            .find(|p| p.name == "codex")
            .unwrap()
    };
    assert!(
        view(&f).quota_supported && view(&f).show_quota,
        "on by default"
    );
    // Everything starts applied: the first reload makes the file the applied one.
    let reload = f
        .finish(
            "reload-0",
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: op("reload-0"),
            }),
        )
        .await;
    assert_eq!(reload, OperationState::Ready);
    assert!(applied(&f));

    // Given the models of the provider as the file has them, a save that only
    // turns the quota off ends applied, and writes the key.
    let revision = f.snapshot().revision;
    let same = codex(Some(false));
    let state = f
        .finish("quota-1", edit_provider("quota-1", revision, same))
        .await;
    assert_eq!(state, OperationState::Ready);
    assert!(f.file().contains("show_quota = false"), "{}", f.file());
    assert!(!view(&f).show_quota);
    assert!(applied(&f), "a quota-only save leaves nothing to reload");
    let snapshot = f.snapshot();
    assert_eq!(snapshot.applied_revision, Some(snapshot.revision.clone()));

    // A save that also changes the models applies itself with a reload.
    let calls = f.reload.calls.load(Ordering::SeqCst);
    let revision = f.snapshot().revision;
    let mut changed = codex(Some(false));
    if let ProviderInput::Codex { models, .. } = &mut changed {
        models.push(model("gpt-5.5", true));
    }
    let state = f
        .finish("quota-2", edit_provider("quota-2", revision, changed))
        .await;
    assert_eq!(state, OperationState::Ready);
    assert!(applied(&f));
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), calls + 1);

    // A state that is not applied, because a save's reload failed: a quota-only save on top of
    // it does not make it applied by itself, it reloads (and fails here too).
    f.reload.fail.store(true, Ordering::SeqCst);
    let revision = f.snapshot().revision;
    let grown = |show_quota| {
        let mut grown = codex(show_quota);
        if let ProviderInput::Codex { models, .. } = &mut grown {
            models.push(model("gpt-5.5", true));
            models.push(model("gpt-5.6", true));
        }
        grown
    };
    let unapplied = grown(Some(false));
    let state = f
        .finish("quota-3", edit_provider("quota-3", revision, unapplied))
        .await;
    assert_eq!(
        state,
        OperationState::Failed {
            code: ErrorCode::Internal
        }
    );
    assert!(f.snapshot().pending_apply());
    let calls = f.reload.calls.load(Ordering::SeqCst);
    let revision = f.snapshot().revision;
    let state = f
        .finish("quota-4", edit_provider("quota-4", revision, grown(None)))
        .await;
    assert_eq!(
        state,
        OperationState::Failed {
            code: ErrorCode::Internal
        }
    );
    assert_eq!(f.reload.calls.load(Ordering::SeqCst), calls + 1);
    assert!(
        f.snapshot().pending_apply(),
        "an unapplied model change stays pending"
    );
    assert!(
        !f.file().contains("show_quota"),
        "None writes the default, no key"
    );

    // Once the reload works, the same kind of save applies the whole file.
    f.reload.fail.store(false, Ordering::SeqCst);
    let revision = f.snapshot().revision;
    let state = f
        .finish(
            "quota-5",
            edit_provider("quota-5", revision, grown(Some(true))),
        )
        .await;
    assert_eq!(state, OperationState::Ready);
    assert!(applied(&f));
}

/// A kind that has no quota to show never turns the switch on, whatever was written.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_without_a_quota_reports_it_off_and_unsupported() {
    let f = Fixture::new(&format!("version = 3\n{PROVIDER}show_quota = true\n"));
    let local = f
        .snapshot()
        .providers
        .into_iter()
        .find(|p| p.name == "local")
        .unwrap();
    assert!(!local.quota_supported);
    assert!(!local.show_quota);
}

/// A model's kind and context window are edited by the client; the rest of the model
/// is kept, and an image model cannot be the default chat model.
#[tokio::test(flavor = "multi_thread")]
async fn model_kind_and_context_are_saved_and_an_image_model_is_no_default() {
    let mut f = Fixture::new(&format!("version = 3\n{PROVIDER}"));
    let revision = f.snapshot().revision;
    let mut input = provider("local", "m");
    if let ProviderInput::OpenaiCompatible { models, .. } = &mut input {
        models[0].context_override = Some(64_000);
        models.push(ModelInput {
            id: "paint".into(),
            enabled: true,
            kind: Some(ModelKind::ImageGeneration),
            context_override: None,
        });
    }
    let state = f
        .finish("kinds", edit_provider("kinds", revision, input))
        .await;
    assert_eq!(state, OperationState::Ready);
    let local = f
        .snapshot()
        .providers
        .into_iter()
        .find(|p| p.name == "local")
        .unwrap();
    let paint = local.models.iter().find(|m| m.id == "paint").unwrap();
    assert_eq!(paint.kind, ModelKind::ImageGeneration);
    assert_eq!(local.models[0].context_override, Some(64_000));
    assert_eq!(local.models[0].kind, ModelKind::Chat);

    let before = f.file();
    let revision = f.snapshot().revision;
    let mut input = provider("local", "paint");
    if let ProviderInput::OpenaiCompatible { models, .. } = &mut input {
        models.push(ModelInput {
            id: "paint".into(),
            enabled: true,
            kind: Some(ModelKind::ImageGeneration),
            context_override: None,
        });
    }
    let state = f
        .finish("bad-default", edit_provider("bad-default", revision, input))
        .await;
    assert_eq!(
        state,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        }
    );
    assert_eq!(f.file(), before, "the refused save wrote nothing");
}

mod fetch {
    use super::*;
    use std::time::Duration;
    use workbench_host::areas::settings::provider_models::{FetchFailure, ModelFetch};

    fn fetching(
        timeout: Duration,
        fetcher: impl Fn(
            String,
            config::ProviderProfileConfig,
        ) -> workbench_host::areas::settings::provider_models::FetchFuture
        + Send
        + Sync
        + 'static,
    ) -> ModelFetch {
        ModelFetch {
            fetcher: Arc::new(move |name, profile, _| fetcher(name, profile)),
            timeout,
        }
    }

    fn fetch_command(id: &str, expected: SettingsRevision, provider: &str) -> SettingsCommand {
        SettingsCommand::FetchProviderModels(FetchProviderModels {
            sign_in: None,
            draft: None,
            operation_id: op(id),
            expected_revision: expected,
            provider: provider.into(),
        })
    }

    fn found(f: &Fixture, id: &str) -> Result<ProviderModelCandidates, WorkbenchError> {
        match f.host.handle_query(
            &SessionId::new("session").unwrap(),
            &Query::Settings(SettingsQuery::GetProviderModels {
                operation_id: op(id),
            }),
            &workbench_host::provenance::local_desktop(),
        )? {
            QueryReply::Settings(SettingsReply::ProviderModels(found)) => Ok(found),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fetch_reads_the_saved_provider_bounds_the_answer_and_changes_no_setting() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let mut f = Fixture::with_fetch(
            &format!("version = 3\n{PROVIDER}"),
            fetching(Duration::from_secs(30), move |name, profile| {
                record
                    .lock()
                    .unwrap()
                    .push((name, profile.base_url.clone()));
                Box::pin(async {
                    let mut models: Vec<String> =
                        (0..MAX_MODELS + 3).map(|i| format!("m{i:04}")).collect();
                    models.push("m0000".into());
                    Ok(models.into())
                })
            }),
        );
        let before = (f.file(), f.snapshot());
        let revision = f.snapshot().revision;
        let state = f
            .finish("fetch-1", fetch_command("fetch-1", revision, "local"))
            .await;
        assert_eq!(state, OperationState::Ready);
        let candidates = found(&f, "fetch-1").unwrap();
        assert_eq!(candidates.provider, "local");
        assert_eq!(candidates.models.len(), MAX_MODELS);
        assert!(candidates.truncated, "the cut is said");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [(
                "local".to_owned(),
                "https://llm.example.invalid/v1".to_owned()
            )],
            "the profile comes from the saved file, not from the client"
        );
        assert_eq!(
            (f.file(), f.snapshot()),
            before,
            "a fetch changes no setting"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unsupported_kind_a_stale_revision_and_an_unknown_provider_end_as_failures() {
        let mut f = Fixture::new(&format!("version = 3\n{PROVIDER}"));
        let revision = f.snapshot().revision;
        let state = f
            .finish("u", fetch_command("u", revision.clone(), "local"))
            .await;
        assert_eq!(
            state,
            OperationState::Failed {
                code: ErrorCode::UnsupportedCapability
            }
        );
        assert_eq!(found(&f, "u").unwrap_err().code, ErrorCode::NotFound);
        let state = f.finish("n", fetch_command("n", revision, "nobody")).await;
        assert_eq!(
            state,
            OperationState::Failed {
                code: ErrorCode::NotFound
            }
        );
        let state = f
            .finish(
                "s",
                fetch_command("s", SettingsRevision::from_bytes(&[9; 32]), "local"),
            )
            .await;
        assert_eq!(
            state,
            OperationState::Failed {
                code: ErrorCode::StaleRevision
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failure_message_carries_no_secret() {
        let mut f = Fixture::with_fetch(
            &format!("version = 3\n{PROVIDER}"),
            fetching(Duration::from_secs(30), |_, _| {
                Box::pin(async {
                    Err(FetchFailure::Failed(
                        "the provider answered HTTP 401".into(),
                    ))
                })
            }),
        );
        let revision = f.snapshot().revision;
        let state = f
            .finish("fail", fetch_command("fail", revision, "local"))
            .await;
        assert_eq!(
            state,
            OperationState::Failed {
                code: ErrorCode::Internal
            }
        );
        let view = f.settings.operation(&op("fail")).unwrap();
        assert_eq!(
            view.message.as_deref(),
            Some("the provider answered HTTP 401")
        );
    }

    /// A provider that never answers ends as a failure at the deadline, and nothing
    /// waits for it meanwhile: a save is accepted and finishes while the fetch pends.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_provider_that_never_answers_fails_at_the_deadline_and_blocks_no_save() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let signal = entered.clone();
        let mut f = Fixture::with_fetch(
            &format!("version = 3\n{PROVIDER}"),
            fetching(Duration::from_millis(1500), move |_, _| {
                signal.notify_one();
                Box::pin(std::future::pending())
            }),
        );
        let revision = f.snapshot().revision;
        f.run(fetch_command("hang", revision.clone(), "local"))
            .unwrap();
        entered.notified().await;
        let saved = f
            .finish(
                "save-meanwhile",
                save_provider("save-meanwhile", revision, provider("other", "x")),
            )
            .await;
        assert_eq!(
            saved,
            OperationState::Ready,
            "the save did not wait for the fetch"
        );
        assert_eq!(
            f.settings.operation(&op("hang")).unwrap().operation.state,
            OperationState::Pending,
            "the fetch is still waiting for the provider when the save is done"
        );
        let state = tokio::time::timeout(
            Duration::from_secs(20),
            f.settings.wait_operation(&op("hang")),
        )
        .await
        .expect("the fetch ended within its deadline")
        .unwrap()
        .operation
        .state;
        assert_eq!(
            state,
            OperationState::Failed {
                code: ErrorCode::Internal
            }
        );
        assert_eq!(
            f.settings
                .operation(&op("hang"))
                .unwrap()
                .message
                .as_deref(),
            Some("the provider did not answer in time")
        );
    }
}

/// What the client reads of a provider, sent back as it is: the models it shows, nothing edited.
fn unedited_codex(view: &ProviderView, show_quota: Option<bool>) -> ProviderInput {
    ProviderInput::Codex {
        name: view.name.clone(),
        account: "codex".into(),
        base_url: view.base_url.clone(),
        models: view
            .models
            .iter()
            .map(|m| ModelInput {
                id: m.id.clone(),
                enabled: m.enabled,
                kind: None,
                context_override: m.context_override,
            })
            .collect(),
        default_model: view.default_model.clone(),
        show_quota,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
    }
}

/// A provider that leaves its models to the defaults is not given explicit ones by a save of
/// the quota switch: the models stay what they were, so nothing waits for a reload.
#[tokio::test(flavor = "multi_thread")]
async fn a_quota_save_of_a_provider_with_default_models_writes_no_kind_and_waits_for_nothing() {
    let without_models = QUOTA_FILE.replace("models = ['gpt-6-astra']\n", "");
    let mut f = Fixture::new(&without_models);
    let view = f
        .snapshot()
        .providers
        .into_iter()
        .find(|p| p.name == "codex")
        .unwrap();
    assert!(!view.models.is_empty(), "the defaults are the models");
    let reload = f
        .finish(
            "reload-0",
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: op("reload-0"),
            }),
        )
        .await;
    assert_eq!(reload, OperationState::Ready);

    let revision = f.snapshot().revision;
    let state = f
        .finish(
            "quota-defaults",
            edit_provider(
                "quota-defaults",
                revision,
                unedited_codex(&view, Some(false)),
            ),
        )
        .await;
    assert_eq!(state, OperationState::Ready);
    assert!(f.file().contains("show_quota = false"), "{}", f.file());
    assert!(
        !f.file().contains("kind"),
        "no kind is written for a model nobody edited: {}",
        f.file()
    );
    assert!(applied(&f), "a quota-only save leaves nothing to reload");
}

/// A context window that a drop-in overrides is shown as the drop-in has it; saving something
/// else does not write that value over the one of the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_does_not_write_a_drop_in_context_window_into_the_file() {
    let initial = format!(
        "version = 3\ninclude = [\"config.d/*.toml\"]\n{}",
        QUOTA_FILE.trim_start_matches("version = 3\n").replace(
            "models = ['gpt-6-astra']",
            "models = [{ id = 'gpt-6-astra', enabled = true, context_window = 100000 }]"
        )
    );
    let mut f = Fixture::new(&initial);
    let drop_ins = f.dir.path().join("config.d");
    std::fs::create_dir(&drop_ins).unwrap();
    std::fs::write(
        drop_ins.join("ctx.toml"),
        "[providers.codex]\ntype = 'openai-codex'\napi_protocol = 'openai-codex-responses'\nbase_url = 'https://chatgpt.example.invalid/backend-api'\ncredential = { type = 'keyring', service = 'evorch', account = 'codex' }\nmodels = [{ id = 'gpt-6-astra', enabled = true, context_window = 200000 }]\ndefault_model = 'gpt-6-astra'\n",
    )
    .unwrap();
    let state = f
        .finish(
            "refresh-ctx",
            SettingsCommand::RefreshSettings(RefreshSettings {
                operation_id: op("refresh-ctx"),
            }),
        )
        .await;
    assert_eq!(state, OperationState::Ready);
    let view = f
        .snapshot()
        .providers
        .into_iter()
        .find(|p| p.name == "codex")
        .unwrap();
    assert_eq!(
        view.models[0].context_override,
        Some(200_000),
        "the drop-in wins"
    );

    let revision = f.snapshot().revision;
    let state = f
        .finish(
            "quota-ctx",
            edit_provider("quota-ctx", revision, unedited_codex(&view, Some(false))),
        )
        .await;
    assert_eq!(state, OperationState::Ready);
    let file = f.file();
    assert!(file.contains("context_window = 100000"), "{file}");
    assert!(!file.contains("200000"), "{file}");

    // An edit of it is written.
    let revision = f.snapshot().revision;
    let mut edited = unedited_codex(&view, Some(false));
    if let ProviderInput::Codex { models, .. } = &mut edited {
        models[0].context_override = Some(300_000);
    }
    let state = f
        .finish("edit-ctx", edit_provider("edit-ctx", revision, edited))
        .await;
    assert_eq!(state, OperationState::Ready);
    assert!(f.file().contains("context_window = 300000"), "{}", f.file());
}

#[path = "settings_save/initial_routing.rs"]
mod initial_routing;

#[path = "settings_save/claude_api.rs"]
mod claude_api;

#[path = "settings_save/provider_key.rs"]
mod provider_key;

#[path = "settings_save/openai_api.rs"]
mod openai_api;

fn local_view(f: &Fixture) -> ProviderView {
    f.snapshot()
        .providers
        .into_iter()
        .find(|p| p.name == "local")
        .unwrap()
}

fn with_limit(limit: Option<u32>) -> ProviderInput {
    let mut input = provider("local", "m");
    if let ProviderInput::OpenaiCompatible {
        max_concurrent_requests,
        ..
    } = &mut input
    {
        *max_concurrent_requests = limit;
    }
    input
}

/// The request cap is saved with the provider in one write, read back from the snapshot, removed
/// by saving none, and refused (writing nothing) when it is not positive. It changes what the
/// runs use, so a save of it applies itself with a reload.
#[tokio::test(flavor = "multi_thread")]
async fn the_request_cap_is_written_read_back_and_removed() {
    let mut f = Fixture::new(&format!("version = 3\n{PROVIDER}"));
    assert_eq!(local_view(&f).max_concurrent_requests, None);
    let reload = f
        .finish(
            "reload-0",
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: op("reload-0"),
            }),
        )
        .await;
    assert_eq!(reload, OperationState::Ready);
    assert!(applied(&f));

    // When: a cap is saved
    let revision = f.snapshot().revision;
    let state = f
        .finish(
            "cap-1",
            edit_provider("cap-1", revision, with_limit(Some(4))),
        )
        .await;
    // Then: the key is in the file, the snapshot reports it and the save applied it with a reload
    assert_eq!(state, OperationState::Ready);
    assert!(
        f.file().contains("max_concurrent_requests = 4"),
        "{}",
        f.file()
    );
    assert_eq!(local_view(&f).max_concurrent_requests, Some(4));
    assert!(!f.snapshot().pending_apply());

    // When: it is not positive
    let revision = f.snapshot().revision;
    let before = f.file();
    let refused = f
        .run(edit_provider(
            "cap-0",
            revision.clone(),
            with_limit(Some(0)),
        ))
        .unwrap_err();
    // Then: the command is refused as invalid and nothing is written
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert_eq!(f.file(), before);
    assert_eq!(local_view(&f).max_concurrent_requests, Some(4));

    // When: no cap is saved
    let state = f
        .finish("cap-2", edit_provider("cap-2", revision, with_limit(None)))
        .await;
    // Then: the key is removed (no limit)
    assert_eq!(state, OperationState::Ready);
    assert!(
        !f.file().contains("max_concurrent_requests"),
        "{}",
        f.file()
    );
    assert_eq!(local_view(&f).max_concurrent_requests, None);
}

#[path = "settings_save/request_limit.rs"]
mod request_limit;

#[path = "settings_save/resident_limit.rs"]
mod resident_limit;

#[path = "settings_save/stop_rule.rs"]
mod stop_rule;

#[path = "settings_save/auto_apply.rs"]
mod auto_apply;

#[path = "settings_save/openrouter.rs"]
mod openrouter;

#[path = "settings_save/supports_fast.rs"]
mod supports_fast;
