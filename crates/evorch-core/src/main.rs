#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use evorch_core::startup_gate::{EarlyAccept, Progress};
use evorch_core::web_access::WebAccess;
use evorch_core::{
    backend::HostBackend,
    instance::{ConfigIdentity, Instance, InstanceError, LaunchGuard},
    lifecycle::{LifecycleDriver, OperatorSignals},
    recovery_service::CoreGraphRecovery,
    startup_timing::{ServeClock, Timeline},
};
use std::{path::PathBuf, sync::Arc};
use workbench_host::bootstrap::{BootstrapError, BootstrapOptions, BootstrappedHost};
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use workbench_protocol::handshake::StartupStep;

mod args;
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
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if !matches!(entry.mode, core_instance::handoff::entry::BootMode::Cold) {
        return Err("a planned handoff is not available on this platform".into());
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let describe = entry.describe;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let args = args::parse(
        entry
            .args
            .into_iter()
            .map(|arg| arg.into_string().map_err(|_| "invalid UTF-8 option"))
            .collect::<Result<Vec<_>, _>>()?,
    )?;
    // Only serving adopts the descriptor; the one-shot diagnostics and the self-description
    // ignore it.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if let (false, args::Mode::Serve, Some(fd)) = (describe, &args.mode, args.launch_fd) {
        LaunchGuard::inherited_at_entry(fd)?;
    }
    // The shutdown signals blocked and the watchdog's kqueue registered while single-threaded,
    // only when serving: the stdio relay, the self-description and the one-shot modes keep the
    // default termination.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let mask = (!describe && masks_shutdown_signals(&args.mode))
        .then(evorch_core::lifecycle::signals::BlockedShutdownSignals::at_entry)
        .transpose()?
        .map(Arc::new);
    // Before any thread exists.
    evorch_core::allocator::configure_at_entry();
    // The running image is pinned before anything could replace its path (ADR 0054 D1).
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    core_instance::platform::darwin::image::running()?;
    #[cfg(target_os = "linux")]
    let entry = core_instance::handoff::entry::EntryOptions::parse(std::env::args_os().skip(1))?;
    // Refused before any descriptor, guard, config, DB or runtime work. Never fall back to Cold.
    #[cfg(target_os = "linux")]
    if !matches!(entry.mode, core_instance::handoff::entry::BootMode::Cold) {
        return Err("a planned handoff is not available".into());
    }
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
            &evorch_core::handoff_description::describe_for_external_probe(format!(
                "sha256:{sha256}"
            ))?,
        )?;
        println!();
        return Ok(());
    }
    // The identity is the Mach-O pinned at entry; no guard hashes the image on aarch64-darwin.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if describe {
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
/// Whether entry blocks SIGINT and SIGTERM for the clean stop. On darwin only the serving core
/// does; on Linux every mode takes the mask at entry, before the options are parsed.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn masks_shutdown_signals(mode: &args::Mode) -> bool {
    *mode == args::Mode::Serve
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
    let clock = ServeClock::start();
    let mut timeline = Timeline::new(clock);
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
    timeline.mark("instance_lock");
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
    timeline.mark("open_cold_product");
    // Orphan collection starts only after the cold host is open.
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
    timeline.mark("backend_web");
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
    timeline.mark("bind_publish");
    // Clients are answered from here on; their handshakes are held until `ready`.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    let progress = Progress::new(clock, StartupStep::PreparingRecovery);
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    let (listener, adopted) = {
        let early = EarlyAccept::start(listener, backend.clone(), progress.subscribe());
        if let Err(error) = host
            .activate_cold_product(&CoreGraphRecovery::for_cold_product_with_progress(
                instance.clone(),
                teardown.clone(),
                progress.clone(),
            ))
            .await
        {
            teardown.teardown_started();
            progress.fail();
            backend.close();
            early.abort().await;
            if let Some(s) = server {
                s.shutdown().await?;
            }
            host.shutdown().await?;
            return Err(error);
        }
        match early.finish().await {
            Ok(finished) => finished,
            Err(error) => {
                teardown.teardown_started();
                progress.fail();
                backend.close();
                if let Some(s) = server {
                    s.shutdown().await?;
                }
                host.shutdown().await?;
                return Err(error.into());
            }
        }
    };
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    timeline.mark("activation");
    lifecycle.attach_web(web_inbox, web_access);
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    lifecycle.adopt_connections(adopted);
    let inputs = evorch_core::admin_composition::Inputs::new(&host, &backend);
    #[cfg(target_os = "linux")]
    let inputs = inputs.with_exit_context(&exit);
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    let inputs = inputs.with_stop(lifecycle.stop_handle());
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let inputs = inputs.with_config_dir(exit.options().config_dir());
    evorch_core::admin_composition::install(&inputs);
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    backend.finish_cold_startup();
    timeline.mark("admin_install");
    drop(launch); // close only; never unlock the parent/child shared OFD
    // Explicit readiness AFTER both listeners bind. stdout is machine-readable.
    println!(
        "{}",
        serde_json::json!({"status":"ready", "socket":instance.socket, "core":instance.identity, "web":server.as_ref().map(|s| s.local_addr().to_string())})
    );
    timeline.mark("ready");
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    progress.ready();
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
    lifecycle.reap_unstarted(&backend).await;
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
    // Held connections are answered only once the core serves, and every one of
    // them is gone before the lifetime lock is.
    #[test]
    fn the_startup_connections_are_handed_over_before_ready_and_reaped_before_the_lock() {
        let source = include_str!("main.rs");
        let (production, _) = source.split_once("#[cfg(all(test").unwrap();
        let (_, serve) = production.split_once("async fn serve(").unwrap();
        let mut rest = serve;
        for step in [
            "EarlyAccept::start(",
            ".activate_cold_product(",
            "early.finish()",
            "lifecycle.adopt_connections(",
            "::install(&inputs)",
            "backend.finish_cold_startup()",
            "drop(launch)",
            "println!(",
            "progress.ready()",
            ".run_owned_with_web(",
            "lifecycle.reap_unstarted(",
            "drop(instance)",
        ] {
            rest = rest
                .split_once(step)
                .unwrap_or_else(|| panic!("{step} is missing or out of order"))
                .1;
        }
        assert_eq!(serve.matches("backend.finish_cold_startup()").count(), 1);
        // Both failures after the accept started notify the held connections.
        let (_, held) = serve.split_once("EarlyAccept::start(").unwrap();
        let (held, _) = held.split_once("lifecycle.adopt_connections(").unwrap();
        let failures = held.split("progress.fail();").skip(1).collect::<Vec<_>>();
        assert_eq!(failures.len(), 2);
        assert!(failures.iter().all(|after| after.contains("return Err(")));
        assert_eq!(held.matches("return Err(").count(), 2);
    }

    #[test]
    fn orphan_scratch_collection_is_requested_only_after_cold_host_initialization() {
        let source = include_str!("main.rs");
        let (production, _) = source.split_once("#[cfg(all(test").unwrap();
        let request = "sandbox::scratch::request_orphan_scratch_cleanup()";
        assert_eq!(production.matches(request).count(), 1);
        let (entry, cold) = production.split_once("async fn serve(").unwrap();
        assert!(!entry.contains(request));
        assert!(
            cold.find("BootstrappedHost::open_for_core_with_identity(")
                .unwrap()
                < cold.find(request).unwrap()
        );
        assert!(cold.find(".await?;").unwrap() < cold.find(request).unwrap());
    }

    #[test]
    fn a_planned_handoff_is_refused_before_any_entry_effect() {
        let source = include_str!("main.rs");
        let (production, _) = source.split_once("#[cfg(all(test").unwrap();
        let position = |needle: &str| {
            production
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} is missing"))
        };
        let parse = position(
            "#[cfg(target_os = \"linux\")]\n    let entry = core_instance::handoff::entry::EntryOptions::parse(",
        );
        let refusal = position("return Err(\"a planned handoff is not available\".into());");
        assert!(parse < refusal);
        for effect in [
            "sandbox::owned::bind_installed(",
            "#[cfg(target_os = \"linux\")]\n    let args = args::parse(",
            "open_cold_product(",
        ] {
            assert!(refusal < position(effect), "{effect}");
        }
        assert!(!production.contains(".inspect()"));
    }

    #[test]
    fn the_arena_cap_is_set_once_right_after_the_signal_mask_and_before_any_entry_branch() {
        let source = include_str!("main.rs");
        let (production, _) = source.split_once("#[cfg(all(test").unwrap();
        let call = "evorch_core::allocator::configure_at_entry()";
        assert_eq!(production.matches(call).count(), 1);
        let position = |needle: &str| production.find(needle).unwrap();
        assert!(position("BlockedShutdownSignals::at_entry()") < position(call));
        // The Linux parse: on aarch64-darwin the entry options are read before the mask, which a
        // self-description does not take.
        assert!(
            position(call)
                < position(
                    "#[cfg(target_os = \"linux\")]\n    let entry = core_instance::handoff::entry::EntryOptions::parse("
                )
        );
        assert!(
            position(call) < position("return Err(\"a planned handoff is not available\".into());")
        );
    }
}

#[cfg(all(test, all(target_os = "macos", target_arch = "aarch64")))]
mod darwin_entry_tests {
    use super::{args::Mode, masks_shutdown_signals};

    #[test]
    fn only_the_serving_core_blocks_the_shutdown_signals_at_entry() {
        assert!(masks_shutdown_signals(&Mode::Serve));
        for mode in [
            Mode::ConnectStdio,
            Mode::Help,
            Mode::PrintRendererHelper,
            Mode::PrintWebUiDigest,
            Mode::PrintClaudeAgentSdkBundle,
            Mode::RotateInstance,
        ] {
            assert!(!masks_shutdown_signals(&mode), "{mode:?}");
        }
    }
}
