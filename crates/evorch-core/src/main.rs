use evorch_core::web_access::WebAccess;
use evorch_core::{
    backend::HostBackend,
    instance::{ConfigIdentity, Instance, InstanceError, LaunchGuard},
    lifecycle::{LifecycleDriver, OperatorSignals},
    recovery_service::CoreGraphRecovery,
};
use std::{path::PathBuf, sync::Arc};
use workbench_host::bootstrap::{BootstrapError, BootstrapOptions, BootstrappedHost};

mod args;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod planned_entry;
fn main() -> std::process::ExitCode {
    let result = run();
    evorch_core::logging::flush();
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            if e.downcast_ref::<evorch_core::connect_stdio::ConnectError>()
                .is_some_and(|e| matches!(e, evorch_core::connect_stdio::ConnectError::NoCore))
            {
                eprintln!("evorch-core: {e}");
                return std::process::ExitCode::from(evorch_core::connect_stdio::EXIT_NO_CORE);
            }
            let code = if e
                .downcast_ref::<InstanceError>()
                .is_some_and(|e| matches!(e, InstanceError::AlreadyRunning))
            {
                2
            } else {
                1
            };
            eprintln!(
                "evorch-core: {}",
                secret_guard::SecretRedactor::from_env()
                    .redact(&e.to_string())
                    .text
            );
            std::process::ExitCode::from(code)
        }
    }
}
fn run() -> Result<(), BootstrapError> {
    #[cfg(target_os = "linux")]
    let mask = Arc::new(core_instance::handoff::BlockedShutdownSignals::at_entry()?);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let entry = core_instance::handoff::entry::EntryOptions::parse(std::env::args_os().skip(1))?;
    // The predecessor's exec already blocked the shutdown signals; the inherited descriptors
    // are inspected before this process opens one of its own (the kqueues, the pinned image).
    // Never fall back to Cold.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let inherited = match entry.mode {
        core_instance::handoff::entry::BootMode::Cold => None,
        core_instance::handoff::entry::BootMode::PlannedHandoff(handoff) => {
            // SAFETY: exclusive OS FDs at single-threaded process entry.
            Some(unsafe { handoff.inspect()? })
        }
    };
    // The inherited lifetime lock is held from here on: the ticket's own physical deadline is
    // armed at once, before the image is hashed or any configuration is read, and the same
    // guard goes into adoption.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let inherited = inherited
        .map(|inherited| {
            core_instance::handoff::boot::PhysicalAdoptDeadline::start(
                inherited.record().boot_deadline,
            )
            .map(|deadline| (inherited, deadline))
        })
        .transpose()?;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let args = args::parse(
        entry
            .args
            .into_iter()
            .map(|arg| arg.into_string().map_err(|_| "invalid UTF-8 option"))
            .collect::<Result<Vec<_>, _>>()?,
    )?;
    // Only a cold serve adopts the descriptor; the one-shot diagnostics and the
    // self-description ignore it.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let serves = cold_serve(inherited.is_some(), entry.describe, &args.mode);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if let (true, Some(fd)) = (serves, args.launch_fd) {
        LaunchGuard::inherited_at_entry(fd)?;
    }
    // The shutdown signals blocked and the watchdog's kqueue registered while single-threaded,
    // only when serving: the stdio relay, the self-description and the one-shot modes keep the
    // default termination.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let mask = (inherited.is_some() || serves)
        .then(evorch_core::lifecycle::signals::BlockedShutdownSignals::at_entry)
        .transpose()?
        .map(Arc::new);
    // Before the planned/cold split and before any thread exists; the exec'd image re-enters here.
    evorch_core::allocator::configure_at_entry();
    // The running image is pinned before anything could replace its path (ADR 0054 D1).
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    core_instance::platform::darwin::image::running()?;
    #[cfg(target_os = "linux")]
    let entry = core_instance::handoff::entry::EntryOptions::parse(std::env::args_os().skip(1))?;
    // Inspect before config/DB/runtime/any new ShutdownInbox. Never fall back to Cold.
    #[cfg(target_os = "linux")]
    let inherited = match entry.mode {
        core_instance::handoff::entry::BootMode::Cold => None,
        core_instance::handoff::entry::BootMode::PlannedHandoff(handoff) => {
            // SAFETY: exclusive OS FDs at single-threaded process entry.
            Some(unsafe { handoff.inspect()? })
        }
    };
    #[cfg(target_os = "linux")]
    let args = args::parse(
        entry
            .args
            .into_iter()
            .map(|arg| arg.into_string().map_err(|_| "invalid UTF-8 option"))
            .collect::<Result<Vec<_>, _>>()?,
    )?;
    #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
    let args = args::parse(std::env::args().skip(1))?;
    #[cfg(target_os = "linux")]
    if let Some(inherited) = inherited {
        if args.mode != args::Mode::Serve || args.launch_fd.is_some() {
            return Err("invalid planned handoff mode".into());
        }
        evorch_core::logging::init();
        return planned_entry::run(args, mask, inherited);
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if let Some((inherited, deadline)) = inherited {
        if args.mode != args::Mode::Serve || args.launch_fd.is_some() {
            return Err("invalid planned handoff mode".into());
        }
        let mask = mask.ok_or("the shutdown signals were not blocked at entry")?;
        evorch_core::logging::init();
        return planned_entry::run(args, mask, inherited, deadline);
    }
    if args.mode == args::Mode::Help {
        args::write_read_only(
            &args.mode,
            &mut std::io::stdout(),
            || unreachable!(),
            || unreachable!(),
            || unreachable!(),
        )?;
        return Ok(());
    }
    let _caller_sha256 = sandbox::owned::bind_installed("core")
        .map_err(|_| "process guard bundle validation failed")?;
    if args.mode == args::Mode::ConnectStdio {
        let config_dir = args
            .config_dir
            .or_else(config::user_config_dir)
            .ok_or("cannot resolve config directory; pass --config-dir")?;
        return Ok(evorch_core::connect_stdio::run(&config_dir)?);
    }
    #[cfg(target_os = "linux")]
    if entry.describe {
        // The installed guard has already hashed /proc/self/exe to bind this
        // caller. Do not scan the same ELF again inside the bounded probe.
        let sha256 = _caller_sha256.ok_or("missing verified caller digest")?;
        serde_json::to_writer(
            std::io::stdout(),
            &evorch_core::handoff_description::describe_with_verified_identity(format!(
                "sha256:{sha256}"
            ))?,
        )?;
        println!();
        return Ok(());
    }
    // The identity is the Mach-O pinned at entry; no guard hashes the image on aarch64-darwin.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if entry.describe {
        serde_json::to_writer(
            std::io::stdout(),
            &evorch_core::handoff_description::describe()?,
        )?;
        println!();
        return Ok(());
    }
    if args::write_read_only(
        &args.mode,
        &mut std::io::stdout(),
        workbench_host::areas::browser::renderer::OwnerConfig::installed_executable,
        evorch_core::web_ui_digest::embedded_line,
        providers::provider::claude_agent_sdk::bundled_bundle_line,
    )? {
        return Ok(());
    }
    evorch_core::logging::init();
    let config_dir = args
        .config_dir
        .or_else(config::user_config_dir)
        .ok_or("cannot resolve config directory; pass --config-dir")?;
    let identity = ConfigIdentity::new(&config_dir)?;
    if args.mode == args::Mode::RotateInstance {
        let instance = evorch_core::federation_admin::rotate_instance(identity.config_dir())?;
        println!("federation instance rotated: {instance}");
        return Ok(());
    }
    let launch = match args.launch_fd {
        // SAFETY: parsed once at entry, before the Tokio runtime/other threads;
        // inherited descriptor ownership is transferred and validated by adopt.
        Some(fd) => unsafe { LaunchGuard::adopt(&identity, fd)? },
        None => LaunchGuard::acquire(&identity)?,
    };
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let mask = mask.ok_or("the shutdown signals were not blocked at entry")?;
        let inbox = mask.inbox()?;
        evorch_core::lifecycle::shutdown_watchdog::run_with_runtime(
            (identity.config_dir().to_path_buf(), args.web, launch, mask),
            inbox,
            |(config_dir, web, launch, mask), runtime, inbox, observer| {
                runtime.block_on(serve(config_dir, web, launch, inbox, observer, mask))
            },
        )
        .map_err(|failure| -> BootstrapError { failure.error.into() })?
    }
    #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(identity.config_dir().to_path_buf(), args.web, launch))
}
/// Whether this entry is a cold serve: it blocks SIGINT and SIGTERM for the clean stop and checks
/// a `--launch-fd`. On darwin only the serving core does; on Linux every mode blocks them,
/// because the planned handoff entry needs the mask first. `--describe-handoff` leaves the
/// ordinary mode at its default (Serve) but never serves.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn cold_serve(planned: bool, describe: bool, mode: &args::Mode) -> bool {
    !planned && !describe && *mode == args::Mode::Serve
}
async fn serve(
    config_dir: PathBuf,
    web: bool,
    launch: LaunchGuard,
    #[cfg(target_os = "linux")] inbox: core_instance::handoff::ShutdownInbox,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    inbox: evorch_core::lifecycle::signals::ShutdownInbox,
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    observer: evorch_core::lifecycle::shutdown_watchdog::Observer,
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))] mask: Arc<
        evorch_core::lifecycle::product_exit::EntryMask,
    >,
) -> Result<(), BootstrapError> {
    // The runtime exists and the entry work that needs one thread is done.
    // From here the watchdog itself observes a pending signal. A signal during
    // a long boot therefore starts the 85 s shutdown budget before the stop is
    // accepted, which only shortens what is left after acceptance.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    observer.watch_signals();
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    let teardown = observer.clone();
    evorch_core::logging::start();
    evorch_core::malloc_trim::spawn_periodic();
    let instance = Arc::new(Instance::acquire_default(&launch)?);
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    let options =
        evorch_core::lifecycle::product_exit::ProductOptions::new(config_dir.clone(), web);
    let state_dir = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|p| p.join(".local/state")))
        .ok_or("cannot resolve ownership state directory")?
        .join("evorch");
    // Same owner registry as the unchanged GUI (ADR 0045).
    let bootstrap = BootstrapOptions {
        config_dir,
        ownership_root: state_dir.join("threads"),
        project_root: std::env::current_dir()?,
    };
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    let mut host = BootstrappedHost::open_cold_product(bootstrap, &instance.identity).await?;
    #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
    let mut host = BootstrappedHost::open_for_core_with_identity(
        bootstrap,
        &CoreGraphRecovery,
        &instance.identity,
    )
    .await?;
    // This serve path is cold-only; planned entry must not start collection before Ready.
    if let Err(error) = sandbox::scratch::request_orphan_scratch_cleanup() {
        tracing::warn!(%error, "orphan scratch collection request failed");
    }
    let backend = HostBackend::new(host.host.clone(), instance.identity.clone());
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    let backend = backend.with_cold_startup_fence();
    let backend = Arc::new(backend);
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    let signals = OperatorSignals::from_inbox(inbox)?;
    #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
    let signals = OperatorSignals::new()?;
    let mut lifecycle = LifecycleDriver::new(&host);
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    lifecycle.set_shutdown_watchdog(observer)?;
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    let exit = evorch_core::lifecycle::product_exit::ProductExitContext::new(
        instance.clone(),
        mask,
        signals.clone(),
        lifecycle.control_drain(),
        options,
    );
    // The lifecycle loop owns the server from here on and follows a changed [web]. `--web` stays on
    // whatever the settings say; a listener that cannot start only stops a core started with it.
    let (web_access, web_inbox) = WebAccess::new(web);
    host.host.lock().unwrap().set_web_access(web_access.clone());
    let server = match web_access.start_at_boot(&host.config.web, &backend).await {
        Ok(s) => s,
        Err(e) => {
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            teardown.teardown_started();
            host.shutdown().await?;
            return Err(e.into());
        }
    };
    let listener = match instance.bind().and_then(|l| {
        l.set_nonblocking(true)?;
        tokio::net::UnixListener::from_std(l)
    }) {
        Ok(l) => l,
        Err(e) => {
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            teardown.teardown_started();
            if let Some(s) = server {
                s.shutdown().await?;
            }
            host.shutdown().await?;
            return Err(e.into());
        }
    };
    if let Err(e) = backend.publish_endpoint(instance.clone()) {
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        teardown.teardown_started();
        if let Some(s) = server {
            s.shutdown().await?;
        }
        host.shutdown().await?;
        return Err(e.into());
    }
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    if let Err(error) = host
        .activate_cold_product(&CoreGraphRecovery::for_cold_product(
            instance.clone(),
            teardown.clone(),
        ))
        .await
    {
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        teardown.teardown_started();
        backend.close();
        if let Some(s) = server {
            s.shutdown().await?;
        }
        host.shutdown().await?;
        return Err(error);
    }
    lifecycle.attach_web(web_inbox, web_access);
    let inputs = evorch_core::admin_composition::Inputs::new(&host, &backend);
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    let inputs = inputs.with_finalization(lifecycle.finalization(), &exit);
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    let inputs = inputs.with_stop(lifecycle.stop_handle());
    evorch_core::admin_composition::install(&inputs);
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    backend.finish_cold_startup();
    drop(launch); // close only; never unlock the parent/child shared OFD
    // Explicit readiness AFTER both listeners bind. stdout is machine-readable.
    println!(
        "{}",
        serde_json::json!({"status":"ready", "socket":instance.socket, "core":instance.identity, "web":server.as_ref().map(|s| s.local_addr().to_string())})
    );
    let outcome = lifecycle
        .run_owned_with_web(
            &mut host,
            backend.clone(),
            listener,
            server,
            signals,
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            &exit,
        )
        .await;
    host.shutdown().await?;
    drop(backend);
    drop(host); // storage leases before the lifetime lock
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    drop(exit);
    drop(instance);
    outcome?;
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn orphan_scratch_collection_is_requested_only_after_cold_host_initialization() {
        let source = include_str!("main.rs");
        let (production, _) = source.split_once("#[cfg(all(test").unwrap();
        let request = "sandbox::scratch::request_orphan_scratch_cleanup()";
        assert_eq!(production.matches(request).count(), 1);
        let (entry, cold) = production.split_once("async fn serve(").unwrap();
        assert!(!entry.contains(request));
        assert!(entry.contains("return planned_entry::run("));
        assert!(
            cold.find("BootstrappedHost::open_for_core_with_identity(")
                .unwrap()
                < cold.find(request).unwrap()
        );
        assert!(cold.find(".await?;").unwrap() < cold.find(request).unwrap());
        assert!(!include_str!("planned_entry.rs").contains(request));
    }

    #[test]
    fn the_arena_cap_is_set_once_right_after_the_signal_mask_and_before_any_entry_branch() {
        let source = include_str!("main.rs");
        let (production, _) = source.split_once("#[cfg(all(test").unwrap();
        let call = "evorch_core::allocator::configure_at_entry()";
        assert_eq!(production.matches(call).count(), 1);
        let position = |needle: &str| production.find(needle).unwrap();
        assert!(position("BlockedShutdownSignals::at_entry()") < position(call));
        // The Linux parse: on aarch64-darwin the arena cap is not supported and the planned
        // entry is inspected before the mask.
        assert!(
            position(call)
                < position(
                    "#[cfg(target_os = \"linux\")]\n    let entry = core_instance::handoff::entry::EntryOptions::parse("
                )
        );
        assert!(position(call) < position("planned_entry::run("));
    }
}

#[cfg(all(test, all(target_os = "macos", target_arch = "aarch64")))]
mod darwin_entry_tests {
    use super::{args::Mode, cold_serve};

    #[test]
    fn only_the_serving_core_blocks_the_shutdown_signals_at_entry() {
        assert!(cold_serve(false, false, &Mode::Serve));
        // The self-description and the planned entry are not a cold serve.
        assert!(!cold_serve(false, true, &Mode::Serve));
        assert!(!cold_serve(true, false, &Mode::Serve));
        for mode in [
            Mode::ConnectStdio,
            Mode::Help,
            Mode::PrintRendererHelper,
            Mode::PrintWebUiDigest,
            Mode::PrintClaudeAgentSdkBundle,
            Mode::RotateInstance,
        ] {
            assert!(!cold_serve(false, false, &mode), "{mode:?}");
        }
    }
}

#[cfg(all(test, all(target_os = "macos", target_arch = "aarch64")))]
mod darwin_entry_order_tests {
    #[test]
    fn the_physical_deadline_is_armed_right_after_inspection_before_image_and_config_io() {
        let source = include_str!("main.rs");
        let (production, _) = source.split_once("#[cfg(all(test").unwrap();
        let (_, darwin) = production
            .split_once("let entry = core_instance::handoff::entry::EntryOptions::parse(")
            .unwrap();
        let position = |needle: &str| {
            darwin
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} is missing"))
        };
        let armed = position("PhysicalAdoptDeadline::start(");
        assert!(position("handoff.inspect()") < armed);
        assert!(armed < position("BlockedShutdownSignals::at_entry"));
        assert!(armed < position("image::running()"));
        assert!(armed < position("planned_entry::run(args, mask, inherited, deadline)"));
        let planned = include_str!("planned_entry.rs");
        let adopt = planned
            .find("PlannedBoot::adopt_default_entry_armed(")
            .unwrap();
        assert!(planned.find("ConfigIdentity::new(").unwrap() < adopt);
    }
}
