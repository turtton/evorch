//! An offline arm has three distinct lifetimes. Tools, measurement and
//! verification each get a fresh ledger and must retire before the next one.
use super::*;
use runtime::{AgentRuntime, ProcessOwner, WorkspaceSeam};
use sandbox::{SandboxConfig, SpawnLedger};
use std::io;

/// A normal failure is evidence about one replay. A missing retirement
/// receipt stops the evaluation with an unfinished manifest and no cleanup.
pub(super) enum PhaseError {
    Failed(String),
    Retirement(io::Error),
}

impl From<String> for PhaseError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl PhaseError {
    pub(super) fn evidence(self) -> Result<String, EvalError> {
        match self {
            Self::Failed(reason) => Ok(reason),
            Self::Retirement(error) => Err(EvalError::Retirement(error)),
        }
    }
}

// The recorder holds a weak reference and can finish autonomously when the
// last producer disappears. Retain the bus until the final barrier, even if
// setup failed before there was a runtime to own it.
pub(super) struct Recording {
    bridge: OwnedStorageBridge,
    _bus: Arc<EventBus>,
}

impl Recording {
    fn finish(mut self) -> io::Result<()> {
        let flushed = self.bridge.flush();
        let stopped = self.bridge.try_shutdown();
        flushed.and(stopped)
    }
}

impl Context {
    pub(super) fn own_phase(
        &self,
        ledger: SpawnLedger,
        runtime: Option<AgentRuntime>,
        recording: Option<Recording>,
    ) -> ProcessOwner {
        // If a supervisor loses a child or the owner task is torn down,
        // unlocking would let a second process delete a live workspace.
        // Release the extra reference only after a positive receipt.
        let guard = std::mem::ManuallyDrop::new(self.guard.clone());
        ProcessOwner::with_cleanup(ledger, runtime, move |confirmed| {
            if let Some(recording) = recording {
                recording.finish()?;
            }
            if confirmed {
                drop(std::mem::ManuallyDrop::into_inner(guard));
            }
            Ok(())
        })
    }

    pub(super) fn isolated_tools(
        project: &Path,
        ledger: &SpawnLedger,
    ) -> Result<Arc<dyn Sandbox>, String> {
        let boundary = runtime::network::sandbox_boundary_for_startup(project.to_owned())
            .map_err(because("tool boundary"))?;
        sandbox::platform::detect_owned(SandboxConfig::from_boundary(boundary), ledger)
            .map_err(because("tool sandbox"))
    }

    fn executor(
        &self,
        bus: Arc<EventBus>,
        project: &Path,
        config: &Config,
        ledger: &SpawnLedger,
    ) -> Result<(Arc<ToolExecutor>, Option<WorkspaceSeam>), String> {
        match self.deps.isolation {
            Isolation::Production => {
                let sandbox = Self::isolated_tools(project, ledger)?;
                let executor = runtime::production_executor_with_prepared_sandbox_and_ledger(
                    bus,
                    project.to_owned(),
                    config,
                    Vec::new(),
                    sandbox,
                    Some(ledger.clone()),
                )
                .map_err(because("tool sandbox"))?;
                let workspace = WorkspaceSeam::production_owned(project.to_owned(), ledger.clone())
                    .map_err(because("tool workspace"))?;
                Ok((executor, Some(workspace)))
            }
            Isolation::DirectUnchecked => {
                let executor = ToolExecutor::with_standard_tools_in(
                    bus,
                    Arc::new(DirectSandbox::new_unchecked()),
                    Some(project.to_owned()),
                )
                .with_web_tools()
                .map_err(because("web tools"))?
                .with_spawn_ledger(ledger.clone());
                executor.set_file_boundary(&sandbox::SandboxBoundary::new(project.to_owned()));
                Ok((Arc::new(executor), None))
            }
        }
    }
}

struct Agent {
    runtime: AgentRuntime,
    simulator: UserSimulator,
    bus: Arc<EventBus>,
    prices: Arc<PriceTable>,
}

struct ReplaySession {
    agent: Result<Agent, String>,
    owner: ProcessOwner,
}

fn prepare(
    context: &Context,
    overlay: Option<&toml::Value>,
    project: PathBuf,
    run_dir: &Path,
    nonce: &str,
) -> Result<ReplaySession, String> {
    let mut config = load_config(context.user_config_dir.as_deref(), Some(&project), overlay)
        .map_err(because("configuration"))?;
    config.tools.browser.enabled = false;
    let bus = Arc::new(EventBus::new(BUS_CAPACITY));
    let storage_config = storage::StorageConfig {
        db_path: run_dir.join(output::DATABASE_FILE),
        ..storage::StorageConfig::default()
    };
    let storage =
        storage::Storage::open(storage_config.clone()).map_err(because("run database"))?;
    let pricing = Arc::new(RwLock::new(UsagePricing::new(
        config.providers.clone(),
        context.deps.catalog.clone(),
    )));
    let bridge = OwnedStorageBridge::spawn(
        Arc::clone(&bus),
        storage,
        |handle| StorageBridge::new(handle, "eval").with_usage_ledger(pricing),
        BRIDGE_FLUSH_INTERVAL,
    )
    .map_err(because("run database"))?;

    let ledger = SpawnLedger::new();
    let agent = (|| {
        let (executor, workspace) = context.executor(bus.clone(), &project, &config, &ledger)?;
        let model_source = match &context.deps.models {
            Some(models) => ModelSource::Fixed((models.agent)(&bus)),
            None => ModelSource::Configured,
        };
        let runtime = compose_runtime(RuntimeComposition {
            config: &config,
            user_config_dir: context.user_config_dir.clone(),
            model_catalog_dir: None,
            bus: Arc::clone(&bus),
            executor,
            credential_store: Arc::clone(&context.credentials),
            env: Arc::clone(&context.deps.env),
            model_source,
            workspace,
        })
        .map_err(because("model composition"))?
        .runtime
        .with_spawn_ledger(ledger.clone())
        .with_run_store(
            RunStore::open(&storage_config, bridge.handle()).map_err(because("run database"))?,
        );
        let runtime = match context.deps.isolation {
            Isolation::Production => runtime.with_sandbox_root(project.clone()),
            Isolation::DirectUnchecked => runtime,
        }
        .with_thread_replay_web_fetch_review()
        .with_shell_environment(shell_environment())
        .with_system_prompt_preamble(format!("Run identifier: {nonce}"));
        let runtime = if let Some(placement) = context
            .deps
            .replay_cpu_placement(&context.thread.project_root)
        {
            runtime.with_replay_shell_cpu(placement)
        } else {
            runtime
        };
        runtime
            .set_project_root(project.clone())
            .map_err(because("project root"))?;
        runtime.set_project_trust(project.clone(), context.trust);
        runtime.set_sandbox_escalation(config::EscalationApproval::Off, false);
        runtime.set_web_tools_enabled(true);
        let simulator =
            UserSimulator::new(simulator_model(context, &bus)?, &context.thread.thread_id);

        Ok(Agent {
            runtime,
            simulator,
            bus: bus.clone(),
            prices: Arc::new(PriceTable::new(
                config.providers.clone(),
                context.deps.catalog.clone(),
            )),
        })
    })();
    let owner = context.own_phase(
        ledger,
        agent.as_ref().ok().map(|a| a.runtime.clone()),
        Some(Recording { bridge, _bus: bus }),
    );
    Ok(ReplaySession { agent, owner })
}

#[cfg(test)]
#[tokio::test]
async fn a_failed_setup_can_flush_after_all_other_bus_owners_have_gone() {
    let root = tempfile::tempdir().unwrap();
    let storage = storage::Storage::open(storage::StorageConfig {
        db_path: root.path().join(output::DATABASE_FILE),
        ..Default::default()
    })
    .unwrap();
    let bus = Arc::new(EventBus::new(32));
    let weak = Arc::downgrade(&bus);
    let bridge = OwnedStorageBridge::spawn(
        bus.clone(),
        storage,
        |handle| StorageBridge::new(handle, "eval"),
        Duration::from_millis(1),
    )
    .unwrap();
    // Wait for the storage thread to finish startup, including its
    // temporary upgrade of the weak bus reference.
    let recording = tokio::task::spawn_blocking(move || {
        let mut recording = Recording { bridge, _bus: bus };
        recording.bridge.flush().unwrap();
        recording
    })
    .await
    .unwrap();
    // A failed setup hands the owner a recording but no running agent.
    let owner = ProcessOwner::with_cleanup(SpawnLedger::new(), None, move |confirmed| {
        assert!(confirmed);
        recording.finish()
    });
    assert_eq!(weak.strong_count(), 1);
    owner.finish().await.unwrap();
    assert!(weak.upgrade().is_none());
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static ON_AGENT: Box<dyn Fn(SpawnLedger) + Send + Sync>;
}

pub(super) async fn drive_in(
    context: &Arc<Context>,
    overlay: Option<&toml::Value>,
    workspace: &Workspace,
    run_dir: &Path,
    nonce: &str,
) -> Result<ReplayOutcome, PhaseError> {
    let role = context.thread.role;
    let project = workspace.project_dir.clone();
    let session = {
        let context = context.clone();
        let overlay = overlay.cloned();
        let project = project.clone();
        let run_dir = run_dir.to_owned();
        let nonce = nonce.to_owned();
        tokio::task::spawn_blocking(move || {
            prepare(&context, overlay.as_ref(), project, &run_dir, &nonce)
        })
        .await
        .map_err(|e| PhaseError::Retirement(io::Error::other(e)))??
    };
    let outcome = match session.agent {
        Ok(Agent {
            runtime,
            simulator,
            bus,
            prices,
        }) => {
            #[cfg(test)]
            let _ = ON_AGENT.try_with(|start| start(runtime.spawn_ledger().unwrap()));
            capture_base_context(&runtime, role, &project, run_dir).await;
            Ok(driver::drive(Replay {
                runtime: &runtime,
                bus: &bus,
                thread: &context.thread,
                simulator: &simulator,
                budget: &context.budget,
                prices,
                chat: RunConfig {
                    conversation: true,
                    interactive: true,
                    keep_alive: true,
                    category: replay_category(role),
                    project_root: Some(project),
                    ..RunConfig::default()
                },
                cancel: context.deps.cancel.clone(),
            })
            .await)
        }
        Err(error) => Err(PhaseError::Failed(error)),
    };
    session
        .owner
        .finish()
        .await
        .map_err(PhaseError::Retirement)?;
    outcome
}
