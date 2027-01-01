use core_instance::{
    ConfigIdentity, Instance, LaunchGuard,
    handoff::{
        BlockedShutdownSignals,
        entry::{BootMode, EntryOptions},
    },
};
use evorch_core::{
    backend::HostBackend,
    lifecycle::{LifecycleDriver, OperatorSignals, shutdown_watchdog::run_with_runtime},
};
use std::{io::Write, path::PathBuf, sync::Arc};
use storage::recovery::restart::*;
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost};

fn say(line: &str) {
    println!("{line}");
    std::io::stdout().flush().unwrap();
}
/// Extension point of tests/core_browser_expiry (B3-08b): a leaf that includes
/// this module registers a fixture before `run`. It starts after bootstrap and
/// before the stall is armed, owns real children through the worker, and is
/// forgotten by the worker. Unset in every other includer (no-op).
#[allow(dead_code)]
pub(super) type FixtureFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Box<dyn std::any::Any + Send>, String>> + Send>,
>;
#[allow(dead_code)]
pub(super) type FixtureStart = fn(fn(&str)) -> FixtureFuture;
#[allow(dead_code)]
pub(super) static OWNED_FIXTURE: std::sync::OnceLock<FixtureStart> = std::sync::OnceLock::new();
pub(super) fn run(
    args: Vec<std::ffi::OsString>,
) -> Result<(), workbench_host::bootstrap::BootstrapError> {
    let mask = Arc::new(BlockedShutdownSignals::at_entry()?);
    match EntryOptions::parse(args)?.mode {
        BootMode::Cold => (),
        BootMode::PlannedHandoff(_) => {
            return Err("the composition worker only boots cold".into());
        }
    }
    let root = PathBuf::from(std::env::var_os("EVORCH_WATCHDOG_ROOT").unwrap());
    let sockets = PathBuf::from(std::env::var_os("EVORCH_WATCHDOG_SOCKETS").unwrap());
    let config = root.join("config");
    let project = root.join("project");
    let product_case = std::env::var("EVORCH_WATCHDOG_CASE")?.starts_with("product_");
    let options = BootstrapOptions {
        config_dir: config.clone(),
        project_root: project.clone(),
        ownership_root: if product_case {
            sockets.join("evorch/threads")
        } else {
            sockets.join("owners")
        },
    };
    let identity = ConfigIdentity::new(&config)?;
    let ipc = if product_case {
        sockets.clone()
    } else {
        sockets.join("ipc")
    };
    std::fs::create_dir_all(&config)?;
    std::fs::create_dir_all(&project)?;
    let mut sidebar = workspace_state::SidebarState::default();
    sidebar.add_project(workspace_state::ProjectId::new("p"), "watchdog", &project)?;
    sidebar.projects[0].trust = workspace_state::TrustState::Approved;
    std::fs::write(config.join("sidebar.json"), serde_json::to_vec(&sidebar)?)?;
    let launch = LaunchGuard::acquire(&identity)?;
    let instance = Arc::new(Instance::acquire(&launch, &ipc)?);
    drop(launch);
    if product_case {
        std::fs::write(
            config.join("config.toml"),
            "[core]\nidle_grace_secs = 3600\n",
        )?;
    }
    let inbox = mask.inbox()?;
    run_with_runtime((), inbox, |(), runtime, inbox, observer| {
        runtime.block_on(async move {
            let host = BootstrappedHost::open_for_core(
                options,
                &evorch_core::recovery_service::CoreGraphRecovery,
            )
            .await?;
            let listener = instance.bind()?;
            operate(host, instance, listener, inbox, observer).await
        })
    })
    .map_err(|failure| failure.error)??;
    Err("composition returned instead of expiry".into())
}
async fn operate(
    mut host: BootstrappedHost,
    instance: Arc<Instance>,
    listener: std::os::unix::net::UnixListener,
    inbox: core_instance::handoff::ShutdownInbox,
    observer: evorch_core::lifecycle::shutdown_watchdog::Observer,
) -> Result<(), workbench_host::bootstrap::BootstrapError> {
    listener.set_nonblocking(true)?;
    let listener = tokio::net::UnixListener::from_std(listener)?;
    let signals = OperatorSignals::from_inbox(inbox)?;
    let mut driver = LifecycleDriver::new(&host);
    driver.set_shutdown_watchdog(observer)?;
    let backend = Arc::new(HostBackend::new(
        host.host.clone(),
        instance.identity.clone(),
    ));
    let scratch = host.scratch.clone();
    let scratch_path = scratch.thread_dir("idle");
    // Saved scratch is fixture data in the host's public thread-scratch path.
    // Shutdown must retain it until the pending cleanup is actually complete.
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&scratch_path)?;
    let marker = scratch_path.join("watchdog-retained");
    std::fs::write(&marker, b"watchdog-retained")?;
    say(&format!("SCRATCH {}", marker.display()));
    if let Some(socket) = std::env::var_os("EVORCH_EXPIRY_PEER_SOCKET") {
        // Spawned through the typed process-guard API (same PGID root +
        // grandchild) but in no ledger the host cleanup drains: they model owned
        // children that a stalled cleanup never reached. The session is
        // forgotten, never dropped: Drop would kill the group itself, while only
        // the guard may reap it after this process exits.
        let session = tokio::task::spawn_blocking(move || {
            let mut command = sandbox::owned::OwnedCommand::new(std::env::current_exe()?);
            command
                .args(["--peer".into(), "root".into(), socket])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            sandbox::owned::OwnedSession::spawn_owned(
                None,
                sandbox::ChildKind::Other,
                Some("expiry-fixture"),
                &mut command,
            )
        })
        .await??;
        std::mem::forget(session);
    }
    if let Some(start) = OWNED_FIXTURE.get() {
        // Never dropped: Drop would reap the children itself, while only the
        // guard may do that after this process exits.
        std::mem::forget(start(say).await?);
    }
    let epoch = backend.hello().instance_epoch.0;
    instance.publish(epoch)?;
    seed_old_planned_transaction(&mut host, &instance, epoch)?;
    hold_host_lock(driver, &host, backend, listener, signals).await
}

/// The record an older build left behind after a finished planned capture:
/// committed, with a manifest, and never adopted.
fn seed_old_planned_transaction(
    host: &mut BootstrappedHost,
    instance: &Instance,
    epoch: u64,
) -> Result<(), workbench_host::bootstrap::BootstrapError> {
    let schema = *storage::supported_schema_versions()?.end();
    let metadata = RestartMetadata {
        restart_id: "expiry".into(),
        capture_id: "expiry-capture".into(),
        config_identity: instance.identity.clone(),
        old_epoch: epoch,
        old_build: core_instance::handoff::running_elf_identity()?,
        purpose: RestartPurpose::PlannedExec(PlannedTarget {
            successor_epoch: epoch.checked_add(1).unwrap(),
            successor_build: core_instance::handoff::elf_identity(&std::env::current_exe()?)?,
            target_identity: "watchdog".into(),
        }),
        handoff_version: core_instance::HANDOFF_FORMAT_VERSION,
        snapshot_version: evorch_core::restart::SNAPSHOT_FORMAT_VERSION,
        storage_version: schema,
        old_builtin_tool_names: host.runtime.restart_builtin_tool_names(),
        old_compiled_catalog_fingerprint: None,
        new_compiled_catalog_fingerprint: None,
        old_effective_tools_fingerprint: None,
        new_effective_tools_fingerprint: None,
    };
    let id = metadata.restart_id.clone();
    let writer = &host.composition.storage_writer;
    let tx = writer.mutate_restart(
        id.clone(),
        None,
        RestartMutation::Create(Box::new(metadata)),
    )?;
    let tx = writer.mutate_restart(
        id.clone(),
        Some(tx.revision),
        RestartMutation::BeginCapture(vec![]),
    )?;
    writer.mutate_restart(id, Some(tx.revision), RestartMutation::Commit)?;
    Ok(())
}

// Intentional composition fault: the stalled host mutex.
#[allow(
    clippy::await_holding_lock,
    reason = "prove the OS watchdog never needs the host mutex"
)]
async fn hold_host_lock(
    mut driver: LifecycleDriver,
    host: &BootstrappedHost,
    backend: Arc<HostBackend>,
    listener: tokio::net::UnixListener,
    signals: OperatorSignals,
) -> Result<(), workbench_host::bootstrap::BootstrapError> {
    let _held = host.host.lock().unwrap();
    say("BLOCKED host_lock");
    // The first host poll blocks before the signal future can consume TERM.
    driver.run(host, backend, listener, false, signals).await?;
    Ok(())
}
