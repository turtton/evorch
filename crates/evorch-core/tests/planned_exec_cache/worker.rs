use super::*;
use crate::signal_entry;
use core_instance::{ConfigIdentity, Instance, LaunchGuard};
use evorch_core::{
    backend::HostBackend,
    lifecycle::{LifecycleDriver, OperatorSignals},
};
use std::{collections::BTreeMap, sync::Arc};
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
    tokio::runtime::Builder::new_multi_thread()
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
    let restore_archived =
        std::env::var("EVORCH_EXEC_CACHE_ARCHIVED_CHILD_RESTORE").as_deref() == Ok("1");
    let mut host = if restore_archived {
        BootstrappedHost::open_for_core_with_test_seams(bootstrap, seams, &RestoreArchivedFixture)
            .await
    } else {
        BootstrappedHost::open_for_core_with_test_seams(
            bootstrap,
            seams,
            &evorch_core::recovery_service::CoreGraphRecovery,
        )
        .await
    }
    .unwrap();
    let identity = ConfigIdentity::new(&config_dir).unwrap();
    let launch = LaunchGuard::acquire(&identity).unwrap();
    let instance = Arc::new(Instance::acquire_default(&launch).unwrap());
    drop(launch);
    let mut driver = LifecycleDriver::new(&host);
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
    prepare_standard(&root, &host, &mut provider_events).await;
}

/// The predecessor: a Worker chat that waits on its child, archived, with the durable
/// wait saved as a recovery graph. Exits the process.
async fn prepare_standard(
    root: &Path,
    host: &workbench_host::bootstrap::BootstrappedHost,
    provider_events: &mut event_bus::EventReceiver,
) {
    let mut events = host.runtime.event_bus().subscribe();
    let role = runtime::Role::Worker;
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
                category: Some("conversation".into()),
                ..Default::default()
            },
        )
        .unwrap();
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
    wait(&mut events, run).await;
    {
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
    // Give the successor both sources of archive authority: the workspace
    // family and its writer-ACKed current root projection.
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
    let policy = runtime::quiesce::ResumePolicy::CoreOwnedArchivedWaiting { thread };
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
            wait.tool_call_id == "original-wait" && wait.targets.as_slice() == [child]
        }),
        "{captured:?}"
    );
    host.runtime
        .save_recovery_graph("exec-cache-worker", &records)
        .unwrap();
    emit_before(host, run, usage);
    std::process::exit(0);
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
    println!(
        "CACHE-BEFORE {}",
        json!({"pid":std::process::id(), "run":run, "usage":usage})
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
