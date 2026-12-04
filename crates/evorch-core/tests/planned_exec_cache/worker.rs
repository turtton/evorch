use super::*;
use crate::{signal_entry, without_artifact_tool::WithoutArtifactTool};
use core_instance::{ConfigIdentity, Instance, LaunchGuard};
use evorch_core::{
    backend::HostBackend,
    lifecycle::{LifecycleDriver, OperatorSignals},
    restart::{FinalizationEnvironment, FinalizationTarget},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, atomic::AtomicBool},
};
use storage::recovery::restart::{RestartMetadata, RestartMutation};
use workbench_host::bootstrap::{
    BootstrapOptions, BootstrappedHost, TestSeams,
    models::{ProductionModel, compose_production_model},
};
struct Direct;
impl runtime::SandboxFactory for Direct {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

struct RestoreArchivedFixture;
#[allow(dead_code)] // The raw-exec-only harness does not publish management.
pub struct PublicRestartFixture {
    pub host: BootstrappedHost,
    pub backend: Arc<HostBackend>,
    pub instance: Arc<Instance>,
    pub driver: LifecycleDriver,
    pub listener: tokio::net::UnixListener,
    pub signals: OperatorSignals,
    pub config_dir: PathBuf,
}

impl workbench_host::bootstrap::core_startup::CoreStartupHook for RestoreArchivedFixture {
    fn start<'a>(
        &'a self,
        mut inputs: workbench_host::bootstrap::core_startup::CoreStartupInputs,
        services: &'a mut workbench_host::bootstrap::services::BackgroundServices,
    ) -> workbench_host::bootstrap::core_startup::CoreStartupFuture<'a> {
        inputs.runtime.install_planned_recovery_fixture().unwrap();
        inputs.mode = workbench_host::bootstrap::core_startup::CoreBootMode::PlannedHandoff;
        workbench_host::bootstrap::core_startup::CoreStartupHook::start(
            &evorch_core::recovery_service::CoreGraphRecovery,
            inputs,
            services,
        )
    }
}
async fn wait(events: &mut event_bus::EventReceiver, run: runtime::RunId) {
    loop {
        if let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            reason,
            ..
        }) = events.recv().await.unwrap().kind
            && run_id == run.to_string()
        {
            eprintln!("cache predecessor phase: {to:?} ({reason:?})");
            if to == event_bus::AgentRunPhase::Waiting {
                return;
            }
            assert_ne!(to, event_bus::AgentRunPhase::Error, "{reason:?}");
        }
    }
}
pub(crate) fn run() {
    let root = PathBuf::from(std::env::var_os("EVORCH_EXEC_CACHE_ROOT").unwrap());
    super::natural_graph::predecessor_runtime()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run_async(root));
}
async fn run_async(root: PathBuf) {
    let config_dir = root.join("config");
    let options = config::LoadOptions {
        user_config_dir: Some(config_dir.clone()),
        project_dir: Some(root.clone()),
        read_env: false,
        ..Default::default()
    };
    let current = config::Config::load_strict(&options).unwrap();
    let bus = Arc::new(event_bus::EventBus::new(1024));
    let mut provider_events = bus.subscribe();
    let model = compose_production_model(
        &current,
        &ProductionModel {
            load_options: options,
            credential_store: Arc::new(
                sandbox::credential::FileCredentialStore::open(root.join("credentials")).unwrap(),
            ),
            bus,
            env: Arc::new(routing::MapEnv::from_iter([(
                "EVORCH_EXEC_CACHE_KEY",
                "offline-exec-cache-key",
            )])),
            model_catalog_dir: Some(root.join("cache/evorch")),
        },
    )
    .unwrap();
    let predecessor_catalog = std::env::var("EVORCH_EXEC_CACHE_OLD_CATALOG").unwrap();
    let reminder_tools = predecessor_catalog == "reminder-tools";
    let reminder_recurrence = predecessor_catalog == "reminder-recurrence";
    let old_catalog = predecessor_catalog == "1" || reminder_tools || reminder_recurrence;
    let before_setup_catalog = predecessor_catalog == "before-setup";
    // The three tools as the single-time build offered them, recorded from origin/main 29e8ef9f.
    let recorded: Vec<providers::ToolSpec> = if reminder_recurrence {
        serde_json::from_str(include_str!(
            "../../../runtime/tests/recovery_activation_cache/predecessor-reminder-tools.json"
        ))
        .unwrap()
    } else {
        Vec::new()
    };
    let hidden: &'static [&'static str] = if reminder_tools {
        &["schedule_reminder", "list_reminders", "cancel_reminder"]
    } else if reminder_recurrence {
        &[]
    } else {
        &[runtime::artifacts::INSPECT_ARTIFACT]
    };
    let model = Arc::new(WithoutArtifactTool(
        model,
        Arc::new(AtomicBool::new(old_catalog)),
        hidden,
        recorded.clone(),
    ));
    let bootstrap = BootstrapOptions {
        config_dir: config_dir.clone(),
        project_root: root.clone(),
        ownership_root: PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap())
            .join("evorch/threads"),
    };
    let seams = TestSeams {
        model,
        sandbox: Arc::new(Direct),
    };
    let disconnected_mcp = std::env::var("EVORCH_EXEC_CACHE_MCP").unwrap() == "1";
    let restore_archived =
        std::env::var("EVORCH_EXEC_CACHE_ARCHIVED_CHILD_RESTORE").as_deref() == Ok("1");
    let (mut host, mcp_prepared) = if restore_archived {
        (
            BootstrappedHost::open_for_core_with_test_seams(
                bootstrap,
                seams,
                &RestoreArchivedFixture,
            )
            .await
            .unwrap(),
            None,
        )
    } else if disconnected_mcp {
        let (mcp, prepared) = super::mcp::services(&config_dir);
        // Only this cold, empty predecessor uses embedded bootstrap to inject
        // MCP. It has no graph to recover, so omitting its Core startup scan
        // proves nothing about cold-core recovery. LifecycleDriver below still
        // executes the production M2 ToolSnapshot hook before Commit, raw exec,
        // and the real successor's CoreGraphRecovery/Ready activation.
        (
            BootstrappedHost::open_with_mcp_test_seams(bootstrap, seams, mcp)
                .await
                .unwrap(),
            Some(prepared),
        )
    } else {
        (
            BootstrappedHost::open_for_core_with_test_seams(
                bootstrap,
                seams,
                &evorch_core::recovery_service::CoreGraphRecovery,
            )
            .await
            .unwrap(),
            None,
        )
    };
    if old_catalog || before_setup_catalog {
        // The fixture ELF represents a different compiled builtin catalog. Both
        // the live model and the M2 factory must agree on the missing tool.
        let mut catalog = host.runtime.restart_builtin_tool_catalog(&[]);
        let omitted: &[&str] = if before_setup_catalog {
            &["setup_propose_routing"]
        } else {
            hidden
        };
        catalog.retain(|tool| !omitted.contains(&tool.name.as_str()));
        for tool in &mut catalog {
            if let Some(old) = recorded.iter().find(|old| old.name == tool.name) {
                *tool = old.clone();
            }
        }
        host.runtime
            .set_restart_builtin_catalog_for_fixture(catalog)
            .unwrap();
    }
    let identity = ConfigIdentity::new(&config_dir).unwrap();
    let launch = LaunchGuard::acquire(&identity).unwrap();
    let instance = Arc::new(Instance::acquire_default(&launch).unwrap());
    drop(launch);
    let mut driver = LifecycleDriver::new(&host);
    let core = driver.restart.clone();
    let backend = Arc::new(HostBackend::new(
        host.host.clone(),
        instance.identity.clone(),
    ));
    let listener = instance.bind().unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    let signals = OperatorSignals::new(signal_entry::mask()).unwrap();
    if restore_archived {
        if std::env::var("EVORCH_EXEC_CACHE_RETAINED_COMPETITION").as_deref() == Ok("1") {
            super::retained::prepare_competition(&root, &host);
        }
        let attachments = host.runtime.attachment_root().unwrap();
        if std::env::var("EVORCH_EXEC_CACHE_PUBLIC_SUCCESSOR").as_deref() == Ok("1") {
            crate::serve_public_restart_fixture(PublicRestartFixture {
                host,
                backend,
                instance,
                driver,
                listener,
                signals,
                config_dir,
            })
            .await;
            return;
        }
        let mut lifecycle = host.runtime.event_bus().subscribe();
        let diagnostic = tokio::spawn(async move {
            while let Ok(event) = lifecycle.recv().await {
                if let event_bus::EventKind::Lifecycle(
                    event_bus::LifecycleEvent::AgentRunStateChanged {
                        run_id,
                        to: event_bus::AgentRunPhase::Error,
                        reason,
                        ..
                    },
                ) = event.kind
                {
                    eprintln!("restored fixture run {run_id} failed: {reason:?}");
                }
            }
        });
        println!(
            "{}",
            json!({"status":"ready", "socket": listener.local_addr()
            .unwrap().as_pathname().unwrap(), "attachments": attachments.path()})
        );
        std::io::stdout().flush().unwrap();
        driver
            .run(&host, backend, listener, false, signals)
            .await
            .unwrap();
        diagnostic.abort();
        let run = std::env::var("EVORCH_EXEC_CACHE_RESTORED_RUN").unwrap();
        let usage = cache_usage(&mut provider_events, &run).await;
        println!("CACHE-AFTER {}", json!(usage));
        std::io::stdout().flush().unwrap();
        host.shutdown().await.unwrap();
        return;
    }
    let frozen_clock = super::skipped_handoff::selected().then(super::force::pause_for_predecessor);
    let (run, usage, id) = if frozen_clock.is_some() {
        super::skipped_handoff::prepare(&root, &host, &core, provider_events).await
    } else if super::natural_graph::selected() {
        super::natural_graph::prepare(&root, &host, &core, provider_events).await
    } else {
        prepare_standard(&root, &host, &core, &mut provider_events).await
    };
    exec(
        ExecSetup {
            host,
            driver,
            core,
            backend,
            listener,
            signals,
            instance,
            config_dir,
            mcp_prepared,
        },
        run,
        usage,
        id,
    )
    .await;
    drop(frozen_clock);
}

async fn prepare_standard(
    root: &Path,
    host: &workbench_host::bootstrap::BootstrappedHost,
    core: &evorch_core::restart::RestartCoordinator,
    provider_events: &mut event_bus::EventReceiver,
) -> (
    runtime::RunId,
    Vec<(u64, u64)>,
    evorch_core::restart::RestartId,
) {
    let mut events = host.runtime.event_bus().subscribe();
    let archived_child = std::env::var("EVORCH_EXEC_CACHE_ARCHIVED_CHILD").unwrap() == "1";
    let role = if archived_child {
        runtime::Role::Worker
    } else {
        runtime::Role::Orchestrator
    };
    let run = host
        .runtime
        .delegate_chat(
            "cache-thread",
            role,
            "Preserve this exact prefix and the tool result".into(),
            runtime::RunConfig {
                project_root: Some(root.to_path_buf()),
                memory: workbench_host::lane::memory_boundary(
                    &host.runtime,
                    Some(&host.composition.storage),
                    Some(root),
                ),
                interactive: true,
                conversation: true,
                keep_alive: true,
                category: archived_child.then(|| "conversation".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let child = if archived_child {
        read_command("child\n").await;
        let child = host
            .runtime
            .delegate_background_as_child(
                run,
                runtime::Role::Worker,
                "pending child before archive",
                runtime::RunConfig::default(),
            )
            .unwrap();
        println!("CACHE-CHILD {}", json!({"run": child}));
        std::io::stdout().flush().unwrap();
        Some(child)
    } else {
        None
    };
    wait(&mut events, run).await;
    if let Some(child) = child {
        let mut changed = host.runtime.subscribe_restart_state();
        host.runtime.request_quiesce();
        loop {
            if host.runtime.resume_intents().unwrap().iter().any(|intent| {
                intent.run_id == run
                    && intent.checkpoint.as_ref().is_some_and(|checkpoint| {
                        checkpoint.boundary == runtime::checkpoint::CheckpointBoundary::ToolsWaiting
                    })
            }) {
                break;
            }
            changed.changed().await.unwrap();
        }
        host.runtime.cancel(child).unwrap();
        assert_eq!(
            host.runtime.wait(child).await.unwrap(),
            event_bus::AgentRunPhase::Error
        );
    }
    let usage = cache_usage(provider_events, &run.to_string()).await;
    host.composition
        .storage_writer
        .upsert_thread_runtime(&storage::threads::ThreadUpsert {
            thread_id: "cache-thread".into(),
            project_root: Some(root.to_string_lossy().into_owned()),
            root_run_id: Some(run.to_string()),
            chat_role: Some(role.name().into()),
            ..Default::default()
        })
        .unwrap();
    let archived = std::env::var("EVORCH_EXEC_CACHE_ARCHIVED").unwrap() == "1";
    let policy = if archived {
        // Give the real successor both sources of archive authority: the
        // workspace family and its writer-ACKed current root projection.
        let thread = workspace_state::ThreadId::new("cache-thread");
        let sidebar = workspace_state::SidebarStore::new(root.join("config/sidebar.json"));
        let lock = sidebar.lock().unwrap();
        let mut document = sidebar.read_unlocked().unwrap();
        document
            .sidebar
            .threads
            .push(workspace_state::ThreadRecord::new(
                thread.clone(),
                workspace_state::ProjectId::new("p"),
                "cache test",
            ));
        document
            .sidebar
            .set_family_archived(&thread, true, 1)
            .unwrap();
        let revision = document.sidebar.resolve_states()[&thread].archive_revision;
        sidebar.write(&lock, &document).unwrap();
        drop(lock);
        host.composition
            .storage_writer
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: "cache-thread".into(),
                project_id: Some("p".into()),
                project_root: Some(root.to_string_lossy().into_owned()),
                root_run_id: Some(run.to_string()),
                archived: Some(true),
                archive_revision: revision,
                ..Default::default()
            }])
            .unwrap();
        let thread = storage::Database::open(&host.composition.storage)
            .unwrap()
            .archived_waiting_thread("cache-thread", &run.to_string())
            .unwrap()
            .unwrap();
        runtime::quiesce::ResumePolicy::CoreOwnedArchivedWaiting { thread }
    } else {
        runtime::quiesce::ResumePolicy::CoreOwned
    };
    let recipes = BTreeMap::from([(
        run,
        runtime::quiesce::RecoveryRecipe {
            settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy,
            goal_id: None,
            lane: None,
            descriptor: None,
        },
    )]);
    if archived_child {
        // The fixture pins the parent's durable wait before making the child
        // terminal, rather than racing a natural wake against capture.
        host.runtime.wait_quiesced().await.unwrap();
        let fence = host.runtime.fence_dispatch_restart().await.unwrap();
        host.runtime.drain_dispatch_tails(&fence).await.unwrap();
        let records = host
            .runtime
            .capture_recovery_records(&fence, &recipes)
            .unwrap();
        let captured = records.iter().find(|record| record.run_id == run).unwrap();
        assert!(
            captured.waits.iter().any(|wait| {
                wait.tool_call_id == "original-wait" && wait.targets.as_slice() == [child.unwrap()]
            }),
            "{captured:?}"
        );
        host.runtime
            .save_recovery_graph("exec-cache-worker", &records)
            .unwrap();
        emit_before(host, run, usage);
        std::process::exit(0);
    }
    let id = core.request_planned(recipes).unwrap();
    core.wait_sealed(id).await.unwrap();
    (run, usage, id)
}

struct ExecSetup {
    host: BootstrappedHost,
    driver: LifecycleDriver,
    core: evorch_core::restart::RestartCoordinator,
    backend: Arc<HostBackend>,
    listener: tokio::net::UnixListener,
    signals: OperatorSignals,
    instance: Arc<Instance>,
    config_dir: PathBuf,
    mcp_prepared: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

async fn exec(
    setup: ExecSetup,
    run: runtime::RunId,
    usage: Vec<(u64, u64)>,
    id: evorch_core::restart::RestartId,
) {
    let ExecSetup {
        mut host,
        mut driver,
        core,
        backend,
        listener,
        signals,
        instance,
        config_dir,
        mcp_prepared,
    } = setup;
    let old_input = host
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .unwrap()
        .provider_input
        .unwrap();
    assert_eq!(old_input.affinity_key, run.to_string());
    let stored_affinity: String = rusqlite::Connection::open(&host.composition.storage.db_path)
        .unwrap()
        .query_row(
            "SELECT json_extract(payload,'$.provider_input.affinity_key') FROM resume_intents WHERE run_id=?1",
            [run.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored_affinity, run.to_string());
    let product = PathBuf::from(std::env::var_os("EVORCH_EXEC_CACHE_PRODUCT").unwrap());
    // Probe the actual product, never a wrapper's fabricated description.
    let current = Arc::new(core_launcher::handoff::CurrentElf::record().unwrap());
    let storage_version = rusqlite::Connection::open(&host.composition.storage.db_path)
        .unwrap()
        .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
        .unwrap();
    let platform = format!("linux-{}", std::env::consts::ARCH);
    let checked = core_launcher::handoff::targets::RestartTarget::preflight(
        core_launcher::handoff::targets::TargetSelection {
            id: "cache-target",
            configured_path: Some(&product),
            timeout: std::time::Duration::from_secs(60),
        },
        &current,
        core_launcher::handoff::targets::TargetRequirements {
            handoff: core_instance::handoff::HANDOFF_FORMAT_VERSION,
            restart: storage::recovery::restart::RESTART_FORMAT_VERSION,
            snapshot: evorch_core::restart::SNAPSHOT_FORMAT_VERSION,
            storage_schema: storage_version,
            protocol: workbench_protocol::ProtocolVersion::CURRENT.0,
            platform: &platform,
        },
        core_launcher::handoff::ProbeLimits::default(),
        std::future::pending(),
    )
    .await
    .unwrap()
    .before_capture(
        &current,
        core_launcher::handoff::ProbeLimits::default(),
        std::future::pending(),
    )
    .await
    .unwrap();
    let target =
        FinalizationTarget::new(current, checked).with_environment(FinalizationEnvironment::new(
            instance.clone(),
            signal_entry::mask().clone(),
            signals.clone(),
            driver.control_drain(),
            vec!["--config-dir".into(), config_dir.into_os_string()],
        ));
    if let Some(prepared) = mcp_prepared {
        assert_eq!(prepared.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    let metadata = RestartMetadata {
        restart_id: "exec-cache".into(),
        capture_id: "exec-cache-capture".into(),
        config_identity: instance.identity.clone(),
        old_epoch: backend.hello().instance_epoch.0,
        old_build: core_instance::handoff::running_elf_identity().unwrap(),
        purpose: storage::recovery::restart::RestartPurpose::PlannedExec(
            storage::recovery::restart::PlannedTarget {
                successor_epoch: backend.hello().instance_epoch.0.checked_add(1).unwrap(),
                successor_build: core_instance::handoff::elf_identity(&product).unwrap(),
                target_identity: "cache-target".into(),
            },
        ),
        handoff_version: core_instance::handoff::HANDOFF_FORMAT_VERSION,
        snapshot_version: evorch_core::restart::SNAPSHOT_FORMAT_VERSION,
        storage_version,
        old_builtin_tool_names: host.runtime.restart_builtin_tool_names(),
        old_compiled_catalog_fingerprint: None,
        new_compiled_catalog_fingerprint: None,
        old_effective_tools_fingerprint: None,
        new_effective_tools_fingerprint: None,
    };
    let tx = host
        .composition
        .storage_writer
        .mutate_restart(
            "exec-cache".into(),
            None,
            RestartMutation::Create(Box::new(metadata)),
        )
        .unwrap();
    emit_before(&host, run, usage);
    read_command("exec\n").await;
    core.start_finalization(id, &mut host, tx, target).unwrap();
    tokio::select! {
        result=driver.run(&host, backend, listener, false, signals) => panic!("lifecycle returned before exec: {result:?}"),
        result=core.wait_finalization(id) => panic!("M2 returned before exec: {result:?}"),
    }
}

async fn cache_usage(events: &mut event_bus::EventReceiver, root_run: &str) -> Vec<(u64, u64)> {
    let mut usage = Vec::new();
    while usage.len() < 2 {
        if let event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
            input_tokens,
            cache_read_tokens,
            run_id: Some(run),
            ..
        }) = events.recv().await.unwrap().kind
            && run == root_run
        {
            usage.push((input_tokens, cache_read_tokens));
        }
    }
    usage
}

fn emit_before(host: &BootstrappedHost, run: runtime::RunId, usage: Vec<(u64, u64)>) {
    host.composition.storage_writer.flush_usage_now().unwrap();
    let affinity = host
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .unwrap()
        .provider_input
        .unwrap()
        .affinity_key;
    assert_eq!(affinity, run.to_string());
    let usage_watermark: i64 = rusqlite::Connection::open(&host.composition.storage.db_path)
        .unwrap()
        .query_row(
            "SELECT COALESCE(MAX(rowid), 0) FROM usage_requests",
            [],
            |r| r.get(0),
        )
        .unwrap();
    println!(
        "CACHE-BEFORE {}",
        json!({"pid":std::process::id(), "run":run, "usage":usage, "usage_watermark":usage_watermark})
    );
    std::io::stdout().flush().unwrap();
}

async fn read_command(expected: &'static str) {
    tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).unwrap();
        assert_eq!(line, expected);
    })
    .await
    .unwrap();
}
