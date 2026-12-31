//! Old-catalog ELF fixture. Only the test binary can select the old catalog;
//! the production lifecycle loop owns signal receipt, retirement and sealing.
use crate::product_exec::{
    env::IsolatedEnv,
    launch::KEY_ENV,
    process::{LaunchSpec, ManagedProcess},
};
use core_instance::{ConfigIdentity, Instance, LaunchGuard};
use evorch_core::{
    backend::HostBackend,
    lifecycle::{
        LifecycleDriver, OperatorSignals,
        product_exit::{ProductExitContext, ProductOptions},
    },
    recovery_service::CoreGraphRecovery,
};
use std::{io::Write, path::PathBuf, sync::Arc};
use workbench_host::bootstrap::{
    BootstrapError, BootstrapOptions, BootstrappedHost, TestSeams,
    models::{ProductionModel, compose_production_model},
};

// The opt-in entry mask: on Linux `old_core` includes it; on macOS nothing else of that fixture
// builds there, so it is included here.
#[cfg(target_os = "macos")]
#[path = "../signal_entry.rs"]
mod signal_entry;

pub(super) const NEW_TOOL: &str = runtime::artifacts::INSPECT_ARTIFACT;
const USAGE: &str = "predecessor-cache-usage.json";
const ADMIN_ENV: &str = "EVORCH_COLD_CACHE_ADMIN";

pub(super) fn usage(env: &IsolatedEnv, run: &str) -> Vec<(u64, u64)> {
    let bytes = std::fs::read(env.config_dir().join(USAGE)).unwrap();
    let records: Vec<(String, u64, u64)> = serde_json::from_slice(&bytes).unwrap();
    records
        .into_iter()
        .map(|(id, input, cached)| {
            assert_eq!(id, run);
            (input, cached)
        })
        .collect()
}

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

/// `public_admin` wires the lifecycle the way the product's `main` does (the restart leaf and
/// the public clean stop), so the fixture answers a management client's Stop and Update
/// like the product; without it only the signal ends it.
pub(super) fn start(
    env: &IsolatedEnv,
    public_admin: bool,
    catalog: &str,
) -> (ManagedProcess, PathBuf) {
    let mut spec = LaunchSpec::new(std::env::current_exe().unwrap());
    spec.args([
        "--ignored",
        "--exact",
        "cold_catalog_predecessor",
        "--nocapture",
    ]);
    let mut extra = vec![
        ("EVORCH_COLD_CATALOG", catalog.into()),
        (KEY_ENV, "f4p-offline-key".into()),
        (
            "EVORCH_COLD_CACHE_CONFIG",
            env.config_dir().into_os_string(),
        ),
        ("EVORCH_MASKED_TEST_CHILD", "1".into()),
    ];
    if public_admin {
        extra.push((ADMIN_ENV, "1".into()));
    }
    if let Some(bundle) = std::env::var_os("EVORCH_PROCESS_GUARD_BUNDLE") {
        extra.push(("EVORCH_PROCESS_GUARD_BUNDLE", bundle));
    }
    env.apply(&mut spec, &extra);
    let mut child = ManagedProcess::spawn(spec).unwrap();
    let (socket, _) = child
        .wait_for_event(|line| {
            let value: serde_json::Value = serde_json::from_str(line).ok()?;
            value["ready_socket"].as_str().map(PathBuf::from)
        })
        .unwrap_or_else(|err| panic!("old-catalog fixture did not reach Ready: {err:?}"));
    (child, socket)
}

pub(crate) fn run() -> Result<(), BootstrapError> {
    #[cfg(target_os = "linux")]
    let mask = crate::product_exec::old_core::signal_entry::mask().clone();
    #[cfg(target_os = "macos")]
    let mask = signal_entry::mask().clone();
    // As the product's entry does: the clean seal records the build identity of this pin.
    #[cfg(target_os = "macos")]
    core_instance::platform::darwin::image::running()?;
    let config = PathBuf::from(std::env::var_os("EVORCH_COLD_CACHE_CONFIG").unwrap());
    let identity = ConfigIdentity::new(&config)?;
    let launch = LaunchGuard::acquire(&identity)?;
    let instance = Arc::new(Instance::acquire_default(&launch)?);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let project = std::env::current_dir()?;
            let load_options = config::LoadOptions {
                user_config_dir: Some(config.clone()),
                project_dir: Some(project.clone()),
                read_env: false,
                ..Default::default()
            };
            let current = config::Config::load_strict(&load_options)?;
            let bus = Arc::new(event_bus::EventBus::new(1024));
            let mut provider_events = bus.subscribe();
            let model = compose_production_model(
                &current,
                &ProductionModel {
                    load_options,
                    credential_store: Arc::new(sandbox::credential::FileCredentialStore::open(
                        config.join("fixture-credentials"),
                    )?),
                    bus,
                    env: Arc::new(routing::ProcessEnv),
                    model_catalog_dir: Some(config.join("catalog")),
                },
            )?;
            let hidden: &'static [&str] =
                match std::env::var("EVORCH_COLD_CATALOG").unwrap().as_str() {
                    "same" => &[],
                    "before-setup" => &["setup_propose_routing"],
                    "old" => &[NEW_TOOL],
                    other => panic!("unknown catalog {other}"),
                };
            let model = crate::without_artifact_tool::WithoutArtifactTool(
                model,
                Arc::new(std::sync::atomic::AtomicBool::new(true)),
                hidden,
                Vec::new(),
            );
            let mut host = BootstrappedHost::open_for_core_with_test_seams(
                BootstrapOptions {
                    config_dir: config.clone(),
                    project_root: project,
                    ownership_root: PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap())
                        .join("evorch/threads"),
                },
                TestSeams {
                    model: Arc::new(model),
                    sandbox: Arc::new(Direct),
                },
                &CoreGraphRecovery,
            )
            .await?;
            let mut old = host.runtime.restart_builtin_tool_catalog(&[]);
            let count = old.len();
            old.retain(|tool| !hidden.contains(&tool.name.as_str()));
            assert_eq!(old.len() + hidden.len(), count);
            host.runtime.set_restart_builtin_catalog_for_fixture(old)?;

            let backend = Arc::new(HostBackend::new(
                host.host.clone(),
                instance.identity.clone(),
            ));
            let listener = instance.bind()?;
            listener.set_nonblocking(true)?;
            let listener = tokio::net::UnixListener::from_std(listener)?;
            backend.publish_endpoint(instance.clone())?;
            let signals = OperatorSignals::from_inbox(mask.inbox()?)?;
            let mut driver = LifecycleDriver::new(&host);
            let exit = ProductExitContext::new(
                instance.clone(),
                mask,
                signals.clone(),
                driver.control_drain(),
                ProductOptions::new(config.clone(), false),
            );
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            if std::env::var_os(ADMIN_ENV).is_some() {
                backend.install_management_for_fixture(&host, &driver, &exit);
            }
            drop(launch);

            println!("\n{}", serde_json::json!({"ready_socket": instance.socket}));
            std::io::stdout().flush()?;
            driver
                .run_owned_with_web(&mut host, backend, listener, None, signals, &exit)
                .await?;
            // TestSeams supplies an independently constructed routed model; its
            // provider usage events go to this bus, not the host's recorder.
            let mut usage = Vec::new();
            while usage.len() < 2 {
                if let event_bus::EventKind::Provider(
                    event_bus::ProviderEvent::RequestCompleted {
                        run_id: Some(run),
                        input_tokens,
                        cache_read_tokens,
                        ..
                    },
                ) = provider_events
                    .recv()
                    .await
                    .expect("fixture provider event")
                    .kind
                {
                    usage.push((run, input_tokens, cache_read_tokens));
                }
            }
            std::fs::write(config.join(USAGE), serde_json::to_vec(&usage)?)?;
            host.shutdown().await
        })
}
