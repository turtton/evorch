//! Separate-process internal-stop ingress; the shipped core has no test argv.
use core_instance::{ConfigIdentity, Instance, LaunchGuard};
use evorch_core::{
    backend::HostBackend,
    lifecycle::{
        LifecycleDriver, OperatorSignals,
        product_exit::{EntryMask, ProductExitContext, ProductOptions},
    },
    restart::clean_stop::CleanStopProgress,
};
use std::{io::Write, sync::Arc, time::Duration};
use workbench_host::bootstrap::{BootstrapError, BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::{
    commands::{Command, ComposerRole, SendChat},
    ids::{ProjectId, SubmissionId, ThreadId},
    namespaces::ConversationCommand,
};

pub(crate) const SIGNAL: &str = "internal_stop_then_first_real_signal";
pub(crate) const EXPIRE: &str = "internal_stop_75_second_seal_budget_expires_without_a_seal";

#[derive(Default)]
struct Model(tokio::sync::Notify);

#[async_trait::async_trait]
impl runtime::AgentModel for Model {
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "held-model".into()
    }

    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        self.0.notify_one();
        std::future::pending().await
    }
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

pub(super) fn child(case: &str) -> Result<(), BootstrapError> {
    let mask = Arc::new(EntryMask::at_entry()?);
    // As the product's entry does, while this process is still single-threaded.
    #[cfg(target_os = "macos")]
    core_instance::platform::darwin::image::running()?;
    evorch_core::logging::init();
    evorch_core::logging::start();
    // Canonical, so that the run's project is the startup project with the test model: on macOS
    // the temporary directory is below a symbolic link (`/var` to `/private/var`).
    let root = std::path::PathBuf::from(std::env::var_os("EVORCH_WATCHDOG_ROOT").unwrap())
        .canonicalize()?;
    let sockets = std::path::PathBuf::from(std::env::var_os("EVORCH_WATCHDOG_SOCKETS").unwrap());
    let config = root.join("config");
    let project = root.join("project");
    std::fs::create_dir(&config)?;
    std::fs::create_dir(&project)?;
    let mut sidebar = workspace_state::SidebarState::default();
    sidebar.add_project(workspace_state::ProjectId::new("p"), "fixture", &project)?;
    sidebar.projects[0].trust = workspace_state::TrustState::Approved;
    std::fs::write(config.join("sidebar.json"), serde_json::to_vec(&sidebar)?)?;
    let launch = LaunchGuard::acquire(&ConfigIdentity::new(&config)?)?;
    let instance = Arc::new(Instance::acquire(&launch, &sockets.join("ipc"))?);
    let listener = instance.bind()?;
    listener.set_nonblocking(true)?;
    drop(launch);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let signals = OperatorSignals::from_inbox(mask.inbox()?)?;
            let model = Arc::new(Model::default());
            let mut host = BootstrappedHost::open_for_core_with_test_seams(
                BootstrapOptions {
                    config_dir: config.clone(),
                    project_root: project,
                    ownership_root: sockets.join("owners"),
                },
                TestSeams {
                    model: model.clone(),
                    sandbox: Arc::new(Direct),
                },
                &evorch_core::recovery_service::CoreGraphRecovery,
            )
            .await?;
            let input = SendChat {
                project: ProjectId::new("p")?,
                thread: ThreadId::new("held")?,
                submission_id: SubmissionId::new("before-stop")?,
                composer_role: ComposerRole::Worker,
                text: "An in-flight model turn".into(),
                skills: vec![],
                attachments: vec![],
                model_preference: None,
                fork_seed: None,
                thread_review: None,
            };
            let (run, gate) = {
                let mut commands = host.host.lock().unwrap();
                commands.reserve_new_chat_thread(&input)?;
                let run = commands
                    .handle_command(
                        Command::Conversation(ConversationCommand::SendChat(input)),
                        workbench_host::provenance::local_desktop(),
                    )?
                    .run_id
                    .unwrap();
                (run, commands.service().restart_gate())
            };
            model.0.notified().await;
            let backend = Arc::new(HostBackend::new(
                host.host.clone(),
                instance.identity.clone(),
            ));
            let mut driver = LifecycleDriver::new(&host);
            let stop = driver.stop_handle();
            let exit = ProductExitContext::new(
                instance,
                mask,
                signals.clone(),
                driver.control_drain(),
                ProductOptions::new(config.clone(), false),
            );
            if case == EXPIRE {
                tokio::time::pause();
            }
            let controller = async {
                let permit = (case == EXPIRE).then(|| {
                    gate.enter(runtime::quiesce::CommandAccess::ExistingInput)
                        .unwrap()
                });
                let op = stop.request().await.unwrap();
                assert_eq!(*op.subscribe().borrow(), CleanStopProgress::NaturalWait);
                if case == SIGNAL {
                    println!("INTERNAL_STOP_ACCEPTED");
                    std::io::stdout().flush().unwrap();
                } else {
                    tokio::time::advance(Duration::from_secs(76)).await;
                    let mut phase = op.subscribe();
                    drop(
                        phase
                            .wait_for(|p| *p == CleanStopProgress::Reaping)
                            .await
                            .unwrap(),
                    );
                    drop(permit);
                }
                let progress = op.finished().await;
                if case == EXPIRE {
                    assert!(
                        matches!(progress, CleanStopProgress::Unsealed { id: None, .. }),
                        "{progress:?}"
                    );
                }
            };
            let listener = tokio::net::UnixListener::from_std(listener)?;
            let (outcome, ()) = tokio::join!(
                driver.run_owned_with_web(&mut host, backend, listener, None, signals, &exit),
                controller,
            );
            outcome?;
            host.shutdown().await?;
            let db = storage::Database::open_read_only(&config.join("evorch-events.db"))?;
            let row = db.resume_intent(run.as_str())?.unwrap();
            let intent: runtime::quiesce::ResumeIntent = serde_json::from_str(&row.payload)?;
            assert!(intent.active && intent.stop_reason.is_none());
            if case == EXPIRE {
                assert!(db.restart_transactions()?.is_empty());
            }
            Ok::<_, BootstrapError>(())
        })?;
    evorch_core::logging::flush_unbounded();
    if case == SIGNAL {
        let log = std::fs::read_to_string(
            root.join("state/evorch/logs")
                .join(format!("core-{}.log", std::process::id())),
        )?;
        assert!(log.contains("trigger=\"signal\""), "{log}");
    }
    println!("CLEAN_STOP_FINISHED");
    Ok(())
}
