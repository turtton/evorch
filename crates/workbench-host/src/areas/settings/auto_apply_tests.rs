//! Saves that apply themselves (#1750): the writer is held from before the write to the end of the
//! reload, a failure carries the sign-in note without losing it to the bound, and the Evaluator's
//! apply is ordered with the settings saves. Every wait is an event the test or the hook sends;
//! a hook that is held releases when the test body ends, so a failed assertion unwinds.
use super::tests::NoModel;
use super::*;
use crate::projection::Projection;
use event_bus::EventBus;
use runtime::AgentRuntime;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use workbench_protocol::namespaces::settings::{
    AddGeneratedRoutes, CredentialRef, DeleteProvider, ModelInput, OpenaiCompatibleKind,
    PrepareGeneratedRoutes, ProviderInput, RouteAppendSummary, RouteCandidate, RouteEdit,
    SaveDocument, SaveProvider, SaveRouting, SettingsOperationKind,
};

const BASE: &str = "version = 3\n\
[providers.local]\n\
type = 'openai-compatible'\n\
base_url = 'https://llm.example.invalid/v1'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
models = ['m']\n\
default_model = 'm'\n\
\n\
[routing.routes]\n\
fast = [{ profile = 'local' }]\n";

/// The reload hook: counts, records what it read, and holds while `hold` is set until the test
/// releases it (or drops the sender).
struct Gate {
    file: std::path::PathBuf,
    calls: AtomicUsize,
    hold: AtomicBool,
    entered: tokio::sync::Notify,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
    composed: Mutex<Vec<String>>,
    fail: Mutex<Option<String>>,
}

impl Gate {
    fn new(file: std::path::PathBuf) -> (Arc<Self>, std::sync::mpsc::Sender<()>) {
        let (release, receiver) = std::sync::mpsc::channel();
        let gate = Arc::new(Self {
            file,
            calls: AtomicUsize::new(0),
            hold: AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            release: Mutex::new(receiver),
            composed: Mutex::default(),
            fail: Mutex::default(),
        });
        (gate, release)
    }

    fn hook(self: &Arc<Self>) -> crate::areas::ReloadModels {
        let gate = self.clone();
        Arc::new(move || {
            gate.calls.fetch_add(1, Ordering::SeqCst);
            if gate.hold.load(Ordering::SeqCst) {
                gate.entered.notify_one();
                // An error is the sender dropped by a test body that panicked: release.
                let _ = gate.release.lock().unwrap().recv();
            }
            gate.composed
                .lock()
                .unwrap()
                .push(std::fs::read_to_string(&gate.file).unwrap());
            match gate.fail.lock().unwrap().clone() {
                Some(reason) => Err(reason),
                None => Ok(()),
            }
        })
    }

    fn last(&self) -> String {
        self.composed.lock().unwrap().last().cloned().unwrap()
    }
}

struct World {
    dir: tempfile::TempDir,
    area: SettingsArea,
    gate: Arc<Gate>,
    /// Dropping it releases a held hook.
    release: std::sync::mpsc::Sender<()>,
    _projection: Arc<Projection>,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(&file, BASE).unwrap();
        let (gate, release) = Gate::new(file);
        let bus = Arc::new(EventBus::new(64));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(NoModel),
        );
        let handle = tokio::runtime::Handle::current();
        let projection = Projection::new(runtime, &handle, Default::default());
        let area = SettingsArea::with_parts(SettingsParts {
            config_dir: dir.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            reload_models: gate.hook(),
            tasks: super::super::AreaTasks::new(handle),
            source: projection.source("settings").unwrap(),
            features: Arc::new(feature_options::Unwired),
            model_fetch: provider_models::ModelFetch::unsupported(),
        });
        Self {
            dir,
            area,
            gate,
            release,
            _projection: projection,
        }
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("config.toml")).unwrap()
    }

    fn snapshot(&self) -> SettingsSnapshot {
        self.area.snapshot().unwrap()
    }

    fn submit(&self, command: SettingsCommand) {
        self.area.submit(command, None, None).unwrap();
    }

    async fn finish(&self, command: SettingsCommand) -> SettingsOperationView {
        let id = command.operation_id().clone();
        self.submit(command);
        self.area.wait_operation(&id).await.unwrap()
    }

    fn writer(&self) -> Arc<tokio::sync::Mutex<()>> {
        self.area.writer().unwrap()
    }
}

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

fn provider(name: &str) -> ProviderInput {
    ProviderInput::OpenaiCompatible {
        name: name.into(),
        kind: OpenaiCompatibleKind::OpenaiCompatible,
        base_url: "https://llm.example.invalid/v1".into(),
        credential: CredentialRef::Env {
            var: "EVORCH_TEST_ABSENT_KEY".into(),
        },
        models: vec![ModelInput {
            id: "m".into(),
            enabled: true,
            kind: None,
            context_override: None,
        }],
        excluded_models: vec![],
        default_model: "m".into(),
        supports_fast: false,
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
    }
}

fn save_provider(id: &str, expected: SettingsRevision, name: &str) -> SettingsCommand {
    SettingsCommand::SaveProvider(Box::new(SaveProvider {
        sign_in: None,
        api_key: None,
        operation_id: op(id),
        expected_revision: expected,
        original_name: None,
        provider: provider(name),
        management_key: None,
    }))
}

fn rev(text: &str) -> SettingsRevision {
    revision_of(text.as_bytes())
}

/// A reason of exactly `MAX_MESSAGE_BYTES` bytes that no redaction rewrites.
fn long_reason() -> String {
    "no ".repeat(MAX_MESSAGE_BYTES)[..MAX_MESSAGE_BYTES].to_owned()
}

// Given: a file that holds a different revision than the one the operation says it wrote
// When: the written file is judged, with and without the note of a sign-in that was not kept
// Then: the read-back says stale and names the revision it meant to write; the note comes first
//       and the hook is not asked
#[tokio::test]
async fn a_read_back_that_does_not_show_the_written_revision_is_a_stale_failure_with_it() {
    let world = World::new();
    let inner = world.area.inner.as_ref().unwrap().clone();
    let written = rev("version = 3\n# X\n");
    for note in [None, Some(SIGN_IN_NOT_SAVED.to_owned())] {
        let saved = store::Saved {
            revision: written.clone(),
            models_unchanged: false,
            route_append: None,
        };
        let Err((failure, revision)) = inner.apply_written(&rev(BASE), saved, note.clone()).await
        else {
            panic!("the file is not the written one");
        };
        assert_eq!(failure.code, ErrorCode::StaleRevision);
        assert_eq!(revision, Some(written.clone()));
        if let Some(note) = &note {
            assert!(
                failure.message.starts_with(note.as_str()),
                "{}",
                failure.message
            );
        }
        let snapshot = world.snapshot();
        assert_eq!(snapshot.applied_revision, None);
        assert!(snapshot.apply_failure.is_some());
    }
    assert_eq!(world.gate.calls.load(Ordering::SeqCst), 0);
}

// Given: a hook that fails with a reason of the longest length the core keeps
// When: a save that came with the note of a sign-in that was not kept is applied
// Then: the message starts with the note and stays within the bound, while the reason the
//       snapshot keeps is the hook's alone
#[tokio::test]
async fn the_sign_in_note_survives_a_failure_reason_of_the_longest_length() {
    let world = World::new();
    let inner = world.area.inner.as_ref().unwrap().clone();
    let written = format!("{BASE}# X\n");
    std::fs::write(world.dir.path().join("config.toml"), &written).unwrap();
    let reason = long_reason();
    *world.gate.fail.lock().unwrap() = Some(reason.clone());
    let saved = store::Saved {
        revision: rev(&written),
        models_unchanged: false,
        route_append: None,
    };

    let Err((failure, revision)) = inner
        .apply_written(&rev(BASE), saved, Some(SIGN_IN_NOT_SAVED.into()))
        .await
    else {
        panic!("the hook fails");
    };

    assert_eq!(failure.code, ErrorCode::Internal);
    assert_eq!(revision, Some(rev(&written)));
    assert!(
        failure.message.starts_with(SIGN_IN_NOT_SAVED),
        "{}",
        failure.message
    );
    assert!(failure.message.len() <= MAX_MESSAGE_BYTES);
    let snapshot = world.snapshot();
    assert_eq!(snapshot.apply_failure.as_deref(), Some(reason.as_str()));
    assert_eq!(snapshot.applied_revision, None);
}

type Row = (
    &'static str,
    fn(&SettingsRevision) -> SettingsCommand,
    fn(&str) -> bool,
);

// Given: a hook that is held while it composes
// When: each applying save is submitted
// Then: while the hook is held the writer is locked and the file already holds the change; when it
//       is released the save is Ready, the file is applied, and the hook read the change
#[tokio::test]
async fn the_writer_is_held_from_before_the_write_to_the_end_of_the_reload() {
    let world = World::new();
    let rows: [Row; 4] = [
        (
            "document",
            |revision| {
                SettingsCommand::SaveDocument(SaveDocument {
                    operation_id: op("l1-document"),
                    expected_revision: revision.clone(),
                    text: format!("{BASE}# one\n"),
                })
            },
            |text| text.contains("# one"),
        ),
        (
            "provider",
            |revision| save_provider("l1-provider", revision.clone(), "added"),
            |text| text.contains("[providers.added]"),
        ),
        (
            "delete",
            |revision| {
                SettingsCommand::DeleteProvider(DeleteProvider {
                    operation_id: op("l1-delete"),
                    expected_revision: revision.clone(),
                    name: "added".into(),
                })
            },
            |text| !text.contains("[providers.added]"),
        ),
        (
            "routing",
            |revision| {
                SettingsCommand::SaveRouting(SaveRouting {
                    operation_id: op("l1-routing"),
                    expected_revision: revision.clone(),
                    profile: "default".into(),
                    edits: vec![RouteEdit {
                        original_name: None,
                        name: "extra".into(),
                        candidates: vec![RouteCandidate {
                            provider_profile: "local".into(),
                            model: None,
                            auto: false,
                            daybreak: Default::default(),
                            speed: Default::default(),
                        }],
                    }],
                })
            },
            |text| text.contains("extra"),
        ),
    ];
    for (name, command, changed) in rows {
        let command = command(&world.snapshot().revision);
        let id = command.operation_id().clone();
        world.gate.hold.store(true, Ordering::SeqCst);
        world.submit(command);
        world.gate.entered.notified().await;

        assert!(
            world.writer().try_lock().is_err(),
            "{name}: the writer is free mid-reload"
        );
        assert!(
            changed(&world.file()),
            "{name}: the file was not written yet"
        );

        world.gate.hold.store(false, Ordering::SeqCst);
        world.release.send(()).unwrap();
        let view = world.area.wait_operation(&id).await.unwrap();

        assert_eq!(view.operation.state, OperationState::Ready, "{name}");
        assert!(
            world.writer().try_lock().is_ok(),
            "{name}: the writer was kept"
        );
        let snapshot = world.snapshot();
        assert_eq!(
            snapshot.applied_revision.as_ref(),
            Some(&snapshot.revision),
            "{name}"
        );
        assert!(
            changed(&world.gate.last()),
            "{name}: the hook read another file"
        );
    }
}

// Given: the Evaluator applying an approved change, its reload held
// When: the person reads the file and another save is submitted meanwhile
// Then: the save waits for the Evaluator's reload; the hook composed the Evaluator's file, then the
//       save's; the Evaluator's write and reload ran under the settings writer
#[tokio::test]
async fn an_evaluator_apply_and_a_settings_save_are_ordered_under_one_writer() {
    let world = World::new();
    let hook = world.gate.hook();
    let evaluator = Arc::new(crate::bootstrap::evaluation::EvaluatorHost::default());
    assert!(evaluator.reload.set(Box::new(move || hook())).is_ok());
    let areas = crate::areas::Areas {
        settings: world.area.clone(),
        ..Default::default()
    };
    assert!(areas.bind_config_writer(&evaluator));
    let first = world.snapshot().revision;
    let file = world.dir.path().join("config.toml");
    let evaluated = format!("{BASE}# evaluator\n");

    // The Evaluator writes, then its reload is held.
    let held_in_commit = Arc::new(AtomicBool::new(false));
    world.gate.hold.store(true, Ordering::SeqCst);
    let apply = {
        let (writer, seen, file, text) = (
            world.writer(),
            held_in_commit.clone(),
            file.clone(),
            evaluated.clone(),
        );
        tokio::spawn(eval::evaluator::commit_and_reload(
            evaluator.clone(),
            move || {
                seen.store(writer.try_lock().is_err(), Ordering::SeqCst);
                std::fs::write(file, text).map_err(|e| e.to_string())
            },
        ))
    };
    world.gate.entered.notified().await;
    assert!(world.writer().try_lock().is_err());

    // A read of the file does not wait; a save quoting what it read does, and ends on top.
    let read = world
        .finish(SettingsCommand::RefreshSettings(
            workbench_protocol::namespaces::settings::RefreshSettings {
                operation_id: op("h1-refresh"),
            },
        ))
        .await;
    assert_eq!(read.operation.state, OperationState::Ready);
    let seen = world.snapshot();
    assert_eq!(seen.revision, rev(&evaluated));
    assert_ne!(seen.revision, first);
    world.gate.hold.store(false, Ordering::SeqCst);
    world.submit(save_provider("h1-save", seen.revision.clone(), "added"));
    world.release.send(()).unwrap();
    let saved = world.area.wait_operation(&op("h1-save")).await.unwrap();
    let applied = apply.await.unwrap();

    assert_eq!(saved.operation.state, OperationState::Ready);
    assert!(
        held_in_commit.load(Ordering::SeqCst),
        "the commit ran without the writer"
    );
    assert_eq!(applied, Ok(((), Ok(()))));
    let composed = world.gate.composed.lock().unwrap().clone();
    assert_eq!(composed, [evaluated, world.file()]);
    let snapshot = world.snapshot();
    assert_eq!(snapshot.revision, rev(&world.file()));
    assert_eq!(snapshot.applied_revision.as_ref(), Some(&snapshot.revision));
    assert_eq!(snapshot.apply_failure, None);
}

/// `BASE` with a role that uses `fast`, and a catalog that knows its model.
fn routed(world: &World) -> String {
    let text = format!("{BASE}\n[agents.roles.planner]\nmodels = [{{ route = 'fast' }}]\n");
    std::fs::write(world.dir.path().join("config.toml"), &text).unwrap();
    let catalog = world.dir.path().join("catalog");
    std::fs::create_dir(&catalog).unwrap();
    std::fs::write(
        catalog.join("models-dev.json"),
        r#"{"fetched_at":1800000000,"api":{"vendor":{"models":{"m":{"id":"m","canonical_model_id":"maker/m"}}}}}"#,
    )
    .unwrap();
    text
}

// Given: a route a role uses and a provider save that newly enables a model of its pool
// When: the save writes the file, and the reload succeeds or fails
// Then: the operation counts the addition and the rows stay readable either way; a save that
//       enables nothing new says nothing about routes
#[tokio::test]
async fn a_provider_save_reports_its_route_additions_whether_or_not_it_applies() {
    for fail in [None, Some("a project did not load".to_owned())] {
        let world = World::new();
        let text = routed(&world);
        *world.gate.fail.lock().unwrap() = fail.clone();

        let done = world
            .finish(save_provider("add", rev(&text), "added"))
            .await;

        assert_eq!(
            done.operation.state == OperationState::Ready,
            fail.is_none()
        );
        assert_eq!(
            done.route_append,
            Some(RouteAppendSummary {
                added: 1,
                skipped: 0,
                catalog_unavailable: false,
            })
        );
        assert_eq!(
            world.area.operations().unwrap(),
            std::slice::from_ref(&done)
        );
        let report = world.area.route_append_report(&op("add")).unwrap();
        assert_eq!(report.operation_id, op("add"));
        assert_eq!(report.added.len(), 1);
        assert_eq!(report.added[0].route.as_deref(), Some("fast"));
        assert_eq!(report.added[0].provider.as_deref(), Some("added"));
        assert!(
            world
                .file()
                .contains(r#"{ profile = "added", model = "m", auto = true }"#)
        );

        let again = SettingsCommand::SaveProvider(Box::new(SaveProvider {
            sign_in: None,
            api_key: None,
            operation_id: op("again"),
            expected_revision: rev(&world.file()),
            original_name: Some("added".into()),
            provider: provider("added"),
            management_key: None,
        }));
        let again = world.finish(again).await;
        assert_eq!(again.route_append, None, "{again:?}");
        for unknown in ["again", "never"] {
            assert_eq!(
                world
                    .area
                    .route_append_report(&op(unknown))
                    .unwrap_err()
                    .code,
                ErrorCode::NotFound
            );
        }
    }
}

fn prepare_routes(id: &str, expected: SettingsRevision) -> SettingsCommand {
    SettingsCommand::PrepareGeneratedRoutes(PrepareGeneratedRoutes {
        operation_id: op(id),
        expected_revision: expected,
        profile: None,
    })
}

fn add_routes(id: &str, prepare: &str, expected: SettingsRevision) -> SettingsCommand {
    SettingsCommand::AddGeneratedRoutes(AddGeneratedRoutes {
        operation_id: op(id),
        prepare_id: op(prepare),
        expected_revision: expected,
        names: vec!["maker/m:standard".into()],
    })
}

// Given: two providers that serve one model of the catalog
// When: the routes are prepared, the file is taken away for the read, and one route is added
// Then: preparing writes and reloads nothing, the preview is answered from what was held, and
//       the add is written and applied like any settings save
#[tokio::test]
async fn generated_routes_are_previewed_without_a_write_and_added_like_a_save() {
    let world = World::new();
    let file = world.dir.path().join("config.toml");
    routed(&world);
    let text = format!(
        "{BASE}\n[providers.other]\ntype = 'openai-compatible'\n\
         base_url = 'https://llm.example.invalid/v1'\n\
         api_key_env = 'EVORCH_TEST_ABSENT_KEY'\nmodels = ['m']\ndefault_model = 'm'\n"
    )
    .replace("fast = [{ profile = 'local' }]\n", "");
    std::fs::write(&file, &text).unwrap();

    let missing = world
        .finish(add_routes("early", "prepare", rev(&text)))
        .await;
    assert!(matches!(
        missing.operation.state,
        OperationState::Failed {
            code: ErrorCode::NotFound
        }
    ));
    let prepared = world.finish(prepare_routes("prepare", rev(&text))).await;
    assert_eq!(prepared.operation.state, OperationState::Ready);
    assert_eq!(world.file(), text);
    assert_eq!(world.gate.calls.load(Ordering::SeqCst), 0);

    std::fs::remove_file(&file).unwrap();
    let preview = world.area.generated_route_preview(&op("prepare")).unwrap();
    std::fs::write(&file, &text).unwrap();
    assert_eq!(preview.proposals.len(), 1);
    assert_eq!(preview.proposals[0].name, "maker/m:standard");

    let added = world
        .finish(add_routes("add", "prepare", preview.revision))
        .await;
    assert_eq!(added.operation.state, OperationState::Ready, "{added:?}");
    assert_eq!(added.kind, SettingsOperationKind::AddGeneratedRoutes);
    assert!(world.file().starts_with(&text));
    assert_eq!(added.revision, Some(rev(&world.file())));
    assert_eq!(world.gate.last(), world.file());
    let snapshot = world.snapshot();
    assert_eq!(snapshot.applied_revision.as_ref(), Some(&snapshot.revision));
}
