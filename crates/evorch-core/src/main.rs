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
#[cfg(target_os = "linux")]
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
    #[cfg(any(target_os = "linux", windows))]
    let mask = Arc::new(core_instance::handoff::BlockedShutdownSignals::at_entry()?);
    // Before the planned/cold split and before any thread exists; the exec'd image re-enters here.
    evorch_core::allocator::configure_at_entry();
    #[cfg(any(target_os = "linux", windows))]
    let entry = core_instance::handoff::entry::EntryOptions::parse(std::env::args_os().skip(1))?;
    // Inspect before config/DB/runtime/any new ShutdownInbox. Never fall back to Cold.
    #[cfg(any(target_os = "linux", windows))]
    let inherited = match entry.mode {
        core_instance::handoff::entry::BootMode::Cold => None,
        core_instance::handoff::entry::BootMode::PlannedHandoff(handoff) => {
            // SAFETY: exclusive OS FDs at single-threaded process entry.
            Some(unsafe { handoff.inspect()? })
        }
    };
    #[cfg(any(target_os = "linux", windows))]
    let args = args::parse(
        entry
            .args
            .into_iter()
            .map(|arg| arg.into_string().map_err(|_| "invalid UTF-8 option"))
            .collect::<Result<Vec<_>, _>>()?,
    )?;
    #[cfg(not(any(target_os = "linux", windows)))]
    let args = args::parse(std::env::args().skip(1))?;
    #[cfg(any(target_os = "linux", windows))]
    if let Some(inherited) = inherited {
        if args.mode != args::Mode::Serve || args.launch_fd.is_some() {
            return Err("invalid planned handoff mode".into());
        }
        #[cfg(windows)]
        {
            drop(inherited);
            return Err("planned successor activation is unavailable".into());
        }
        #[cfg(target_os = "linux")]
        {
            evorch_core::logging::init();
            return planned_entry::run(args, mask, inherited);
        }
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
    #[cfg(any(target_os = "linux", windows))]
    if entry.describe {
        // The Linux guard already hashed the running ELF. On Windows the
        // mapped PE is verified before publishing the build identity.
        #[cfg(target_os = "linux")]
        let build = format!(
            "sha256:{}",
            _caller_sha256.ok_or("missing verified caller digest")?
        );
        #[cfg(windows)]
        let build = core_instance::running_build_identity()?;
        serde_json::to_writer(
            std::io::stdout(),
            &evorch_core::handoff_description::describe_with_verified_identity(build)?,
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
    #[cfg(any(target_os = "linux", windows))]
    {
        #[cfg(windows)]
        core_instance::running_build_identity()?;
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
    #[cfg(not(any(target_os = "linux", windows)))]
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(identity.config_dir().to_path_buf(), args.web, launch))
}
async fn serve(
    config_dir: PathBuf,
    web: bool,
    launch: LaunchGuard,
    #[cfg(any(target_os = "linux", windows))] inbox: core_instance::handoff::ShutdownInbox,
    #[cfg(any(target_os = "linux", windows))]
    observer: evorch_core::lifecycle::shutdown_watchdog::Observer,
    #[cfg(any(target_os = "linux", windows))] mask: Arc<
        core_instance::handoff::BlockedShutdownSignals,
    >,
) -> Result<(), BootstrapError> {
    // The runtime exists and the entry work that needs one thread is done.
    // From here the watchdog itself observes a pending signal. A signal during
    // a long boot therefore starts the 85 s shutdown budget before the stop is
    // accepted, which only shortens what is left after acceptance.
    #[cfg(any(target_os = "linux", windows))]
    observer.watch_signals();
    #[cfg(any(target_os = "linux", windows))]
    let teardown = observer.clone();
    evorch_core::logging::start();
    evorch_core::malloc_trim::spawn_periodic();
    let instance = Arc::new(Instance::acquire_default(&launch)?);
    #[cfg(target_os = "linux")]
    let options =
        evorch_core::lifecycle::product_exit::ProductOptions::new(config_dir.clone(), web);
    // Same owner registry as the unchanged GUI (ADR 0045).
    let bootstrap = BootstrapOptions {
        config_dir,
        ownership_root: core_instance::ownership_root()?,
        project_root: std::env::current_dir()?,
    };
    #[cfg(any(target_os = "linux", windows))]
    let mut host = BootstrappedHost::open_cold_product(bootstrap, &instance.identity).await?;
    #[cfg(not(any(target_os = "linux", windows)))]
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
    #[cfg(any(target_os = "linux", windows))]
    let backend = backend.with_cold_startup_fence();
    let backend = Arc::new(backend);
    #[cfg(any(target_os = "linux", windows))]
    let signals = OperatorSignals::from_inbox(inbox)?;
    #[cfg(not(any(target_os = "linux", windows)))]
    let signals = OperatorSignals::new()?;
    let mut lifecycle = LifecycleDriver::new(&host);
    #[cfg(any(target_os = "linux", windows))]
    lifecycle.set_shutdown_watchdog(observer)?;
    #[cfg(target_os = "linux")]
    let exit = evorch_core::lifecycle::product_exit::ProductExitContext::new(
        instance.clone(),
        mask,
        signals.clone(),
        lifecycle.control_drain(),
        options,
    );
    #[cfg(windows)]
    let exit = {
        let _mask = mask;
        evorch_core::lifecycle::product_exit::ProductExitContext::new(instance.clone())
    };
    // The lifecycle loop owns the server from here on and follows a changed [web]. `--web` stays on
    // whatever the settings say; a listener that cannot start only stops a core started with it.
    let (web_access, web_inbox) = WebAccess::new(web);
    host.host.lock().unwrap().set_web_access(web_access.clone());
    let server = match web_access.start_at_boot(&host.config.web, &backend).await {
        Ok(s) => s,
        Err(e) => {
            #[cfg(any(target_os = "linux", windows))]
            teardown.teardown_started();
            host.shutdown().await?;
            return Err(e.into());
        }
    };
    let bound = instance.bind();
    #[cfg(windows)]
    let bound = bound.map(tokio::sync::Mutex::new);
    #[cfg(unix)]
    let bound = bound.and_then(|l| {
        l.set_nonblocking(true)?;
        tokio::net::UnixListener::from_std(l)
    });
    let listener = match bound {
        Ok(l) => l,
        Err(e) => {
            #[cfg(any(target_os = "linux", windows))]
            teardown.teardown_started();
            if let Some(s) = server {
                s.shutdown().await?;
            }
            host.shutdown().await?;
            return Err(e.into());
        }
    };
    if let Err(e) = backend.publish_endpoint(instance.clone()) {
        #[cfg(any(target_os = "linux", windows))]
        teardown.teardown_started();
        if let Some(s) = server {
            s.shutdown().await?;
        }
        host.shutdown().await?;
        return Err(e.into());
    }
    #[cfg(any(target_os = "linux", windows))]
    if let Err(error) = host
        .activate_cold_product(&CoreGraphRecovery::for_cold_product(
            instance.clone(),
            teardown.clone(),
        ))
        .await
    {
        #[cfg(any(target_os = "linux", windows))]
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
    #[cfg(target_os = "linux")]
    let inputs = inputs
        .with_finalization(lifecycle.finalization(), &exit)
        .with_stop(lifecycle.stop_handle());
    #[cfg(windows)]
    let inputs = inputs.with_stop(lifecycle.stop_handle());
    evorch_core::admin_composition::install(&inputs);
    #[cfg(any(target_os = "linux", windows))]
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
            #[cfg(any(target_os = "linux", windows))]
            &exit,
        )
        .await;
    host.shutdown().await?;
    drop(backend);
    drop(host); // storage leases before the lifetime lock
    #[cfg(any(target_os = "linux", windows))]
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
        assert!(position(call) < position("EntryOptions::parse("));
        assert!(position(call) < position("planned_entry::run("));
    }
}
