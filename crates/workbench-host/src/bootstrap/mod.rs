//! GUI-free runtime composition and reusable construction parts (ADR 0045).
//! Learning, evaluation supervision and passive improvement/crash intake use
//! the core's factories. Every background task has a stop/drain lifetime.
//!
//! - Core loads strict explicit configuration, without environment overrides.
//! - Unconfigured core exposes no tools.
//! - Core confirms retention deletions only with the existing exclusive leases.
//! - Project declarations are read-only: saved state cannot manufacture trust.
#[cfg(any(test, feature = "test-support"))]
mod agent_observation_seam;
#[cfg(any(test, feature = "test-support"))]
mod archive_clock_seam;
#[cfg(test)]
mod auto_review_prompt_tests;
pub mod components;
pub mod core_startup;
#[cfg(any(test, feature = "test-support"))]
mod discord_editor_seam;
pub mod evaluation;
mod host_services;
mod idle;
#[cfg(test)]
mod initial_routing_tests;
pub mod lane_pr;
pub mod learning;
#[cfg(test)]
mod learning_tests;
pub mod models;
#[cfg(test)]
mod online_retention_tests;
#[cfg(any(test, feature = "test-support"))]
pub mod planned;
pub mod planned_exit;
mod project_models;
pub mod recovery;
#[cfg(test)]
mod recovery_06a_tests;
pub mod recovery_disposal;
pub mod restart;
pub mod retention;
mod retention_workers;
#[cfg(test)]
mod scratch_archive_tests;
pub mod services;
#[cfg(test)]
mod setup_diagnostics_tests;
#[cfg(any(test, feature = "test-support"))]
mod setup_guide_seam;
#[cfg(test)]
mod setup_issue_tests;
#[cfg(test)]
mod setup_sdk_refusal_tests;
#[cfg(test)]
mod tests;
mod thread_index;
use crate::areas::{AreaHandles, AreaTasks, Areas};
use crate::projects::ProjectDirectory;
use crate::{CommandHost, commands::CommandService, projects::StaticProjects};
#[cfg(test)]
use event_bus::AgentRunPhase;
use event_bus::EventBus;
use recorder::{pricing::UsagePricing, storage_bridge::OwnedStorageBridge};
use runtime::{AgentRuntime, ModelSource, RunStore, RuntimeComposition};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

pub type BootstrapError = Box<dyn std::error::Error + Send + Sync>;

/// The shared state root is not an owner registry. Its existing private layout
/// must exist before deriving scratch/attachment identity or acquiring leases.
fn prepare_state_root(root: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(root)?;
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))
}

#[derive(Clone, Debug)]
pub struct BootstrapOptions {
    pub config_dir: PathBuf,
    pub ownership_root: PathBuf,
    pub project_root: PathBuf,
}

struct KnownProjects {
    directory: StaticProjects,
    access: Vec<(PathBuf, components::ProjectAccess)>,
}

fn known_projects(options: &BootstrapOptions) -> Result<KnownProjects, BootstrapError> {
    #[derive(serde::Deserialize)]
    struct Sidebar {
        projects: Vec<Project>,
    }
    #[derive(serde::Deserialize)]
    struct Project {
        id: workbench_protocol::ids::ProjectId,
        repo_root: PathBuf,
        #[serde(flatten)]
        access: components::ProjectAccess,
    }
    let mut projects = StaticProjects::default();
    let mut access = Vec::new();
    let path = options.config_dir.join("sidebar.json");
    match std::fs::read(&path) {
        Ok(bytes) => {
            // Read only project declarations, not GUI drafts/family state. Never write
            // sidebar.json or infer permission to claim a thread from its presence.
            for project in serde_json::from_slice::<Sidebar>(&bytes)?.projects {
                if project.repo_root.is_absolute() {
                    if project.id.as_str() == crate::setup::PROJECT {
                        // Recovery needs the directory entry, but a saved project
                        // cannot grant ordinary workspace access to this root.
                        let verified = core_instance::ConfigIdentity::new(&options.config_dir)
                            .and_then(|identity| identity.support_workspace_path())
                            .is_ok_and(|root| {
                                root == project.repo_root
                                    && crate::setup::check_project(&path, &root).is_ok()
                                    && core_instance::prepare_support_workspace(&root).is_ok()
                            });
                        if verified {
                            projects.insert(&project.id, project.repo_root);
                        }
                        continue;
                    }
                    access.push((project.repo_root.clone(), project.access));
                    projects.insert(&project.id, project.repo_root);
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let root = std::fs::canonicalize(&options.project_root)?;
    if !projects.entries().iter().any(|(_, p)| p == &root) {
        use std::os::unix::ffi::OsStrExt;
        let hash = format!("{:x}", Sha256::digest(root.as_os_str().as_bytes()));
        access.push((root.clone(), components::ProjectAccess::default()));
        projects.insert(
            &workbench_protocol::ids::ProjectId::new(format!("core-{}", &hash[..32]))?,
            root,
        );
    }
    Ok(KnownProjects {
        directory: projects,
        access,
    })
}

/// What a test replaces in the production composition; production passes none of it.
pub struct TestSeams {
    pub model: Arc<dyn runtime::AgentModel>,
    pub sandbox: Arc<dyn runtime::SandboxFactory>,
}

type RuntimeObserver = Box<dyn FnOnce(&AgentRuntime) + Send>;

/// Where a new setup conversation gets its model-routing reference: the fetch
/// in production, the bundled guide (or a test's own source) in test builds.
fn setup_guide() -> Arc<dyn runtime::setup::SetupGuideSource> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(source) = setup_guide_seam::injected() {
        return source;
    }
    crate::setup::guide::default_source()
}

/// The temporary file grace configured for this core start. Every archive
/// cleanup path of the start gets this grace, so they all read one clock.
fn archive_grace_of(config: &config::Config) -> crate::archive_grace::ArchiveGrace {
    let grace = crate::archive_grace::ArchiveGrace::from_config(config);
    #[cfg(any(test, feature = "test-support"))]
    if let Some(clock) = archive_clock_seam::injected() {
        return grace.with_clock(move || clock());
    }
    grace
}

/// Keep the bridge, owner and shared maintenance leases alive until the runtime
/// has checkpointed. Transports must stop accepting requests before shutdown.
pub struct BootstrappedHost {
    pub host: Arc<Mutex<CommandHost>>,
    pub runtime: AgentRuntime,
    /// Central owner of core children and auxiliary workers (not GUI-owned children).
    pub spawn_ledger: sandbox::SpawnLedger,
    /// Shared by runtime, ownership cleanup and archive; scratch identity is unchanged.
    pub scratch: Arc<runtime::scratch::ThreadScratch>,
    /// Stop/join after producer/runtime drain and before bridge/writer/lease teardown.
    pub scratch_archive: Arc<runtime::scratch::archive::ArchiveService>,
    pub config: config::Config,
    // The exact production DB configuration; composition inventory is test-only.
    restart_storage: storage::StorageConfig,
    // The handle every other owner of the writer was given; never a new writer.
    storage_writer: storage::StorageHandle,
    graph_collector: Arc<recovery_disposal::LiveGraphCollector>,
    pub services: services::BackgroundServices,
    pub mcp: runtime::mcp::McpHostServices,
    pub recovery_diagnostics: Option<Arc<dyn core_startup::CoreStartupDiagnostics>>,
    clean_exit_owned: bool,
    deferred: Option<DeferredStartup>,
    #[cfg(any(test, feature = "test-support"))]
    planned_sandbox: Option<Arc<sandbox::PlannedSandbox>>,
    area_tasks: AreaTasks,
    discord: Option<Arc<crate::discord::DiscordHost>>,
    /// The one temporary file grace this core start built from its config.
    archive_grace: crate::archive_grace::ArchiveGrace,
    pub admin: Arc<crate::admin::AdminService>,
    pub usage_pricing: recorder::pricing::SharedUsagePricing,
    pub evaluator: Arc<evaluation::EvaluatorHost>,
    evaluations: eval::evaluator::EvaluationService,
    #[cfg(any(test, feature = "test-support"))]
    pub composition: CompositionInventory,
    history_owner: Option<storage::history::background::Owner>,
    bridge: Option<OwnedStorageBridge>,
    reclaim: Option<runtime::thread_retention::ReclaimExecutor>,
    auto_archive: Option<crate::thread_retention::AutoArchiveOwner>,
    // The lifecycle snapshots this gate even when worker startup is deferred.
    retention_producer: runtime::producer::ProducerGate,
    #[cfg(any(test, feature = "test-support"))]
    manual_retention_fixture: bool,
    #[cfg(any(test, feature = "test-support"))]
    fixture_retention: Option<retention_workers::RetentionStartup>,
    thread_index_owner: Option<thread_index::ThreadIndexOwner>,
    lane_delivery: Option<tokio::task::JoinHandle<()>>,
    executor: Arc<tools::ToolExecutor>,
    _leases: storage::SharedLeases,
    writer_leases: Arc<storage::WriterLeases>,
}

/// Actual construction output, exposed only to composition contract tests.
#[cfg(any(test, feature = "test-support"))]
pub struct CompositionInventory {
    pub tools: Vec<tools::executor::ToolSpec>,
    pub storage: storage::StorageConfig,
    pub storage_writer: storage::StorageHandle,
    pub model: runtime::compose::ModelIdentity,
}

struct DeferredStartup {
    mode: core_startup::CoreBootMode,
    options: BootstrapOptions,
    storage: storage::StorageConfig,
    writer: storage::StorageHandle,
    projects: StaticProjects,
    startup: Option<storage::RecoveryStartupComplete>,
    bus: Arc<EventBus>,
    adapters: lane_pr::PullRequestAdapters,
    observe: Option<RuntimeObserver>,
    artifacts: Arc<runtime::artifacts::ArtifactStore>,
}

impl BootstrappedHost {
    /// The production database configuration, read-only. Leaves that read or
    /// write storage are built from this and `storage_writer`, nothing else.
    pub fn storage_config(&self) -> &storage::StorageConfig {
        &self.restart_storage
    }
    /// The single live collector installed before automatic recovery.
    pub fn graph_collector(&self) -> &Arc<recovery_disposal::LiveGraphCollector> {
        &self.graph_collector
    }
    /// The storage writer handle the host was composed with, read-only. Callers
    /// clone it to share the one writer; nothing here opens or replaces a writer.
    pub fn storage_writer(&self) -> &storage::StorageHandle {
        &self.storage_writer
    }
    pub async fn open(options: BootstrapOptions) -> Result<Self, BootstrapError> {
        Self::open_composed(options, None, None, None, None, None).await
    }

    /// The production composition with the model and the per-run sandbox replaced, so a test
    /// can drive the real owner, storage, command service and lane delivery wiring on a
    /// machine with neither a provider nor bwrap.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn open_with_test_seams(
        options: BootstrapOptions,
        seams: TestSeams,
    ) -> Result<Self, BootstrapError> {
        Self::open_composed(options, Some(seams), None, None, None, None).await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn open_with_mcp_test_seams(
        options: BootstrapOptions,
        seams: TestSeams,
        mcp: runtime::mcp::McpHostServices,
    ) -> Result<Self, BootstrapError> {
        Self::open_composed(options, Some(seams), Some(mcp), None, None, None).await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn open_with_service_seams(
        options: BootstrapOptions,
        seams: TestSeams,
        adapters: lane_pr::PullRequestAdapters,
    ) -> Result<Self, BootstrapError> {
        Self::open_composed(options, Some(seams), None, Some(adapters), None, None).await
    }

    /// Observe resources before recovery so failed-startup tests can audit cleanup.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn open_with_service_observer(
        options: BootstrapOptions,
        seams: TestSeams,
        adapters: lane_pr::PullRequestAdapters,
        observe: impl FnOnce(&AgentRuntime) + Send + 'static,
    ) -> Result<Self, BootstrapError> {
        Self::open_composed(
            options,
            Some(seams),
            None,
            Some(adapters),
            Some(Box::new(observe)),
            None,
        )
        .await
    }

    /// Core-only recovery runs after shared lease acquisition/reload and RunStore
    /// high-watermarks, but before learning or lane recovery can admit work.
    pub async fn open_for_core(
        options: BootstrapOptions,
        recovery: &dyn core_startup::CoreStartupHook,
    ) -> Result<Self, BootstrapError> {
        Self::open_composed(options, None, None, None, None, Some(recovery)).await
    }

    pub async fn open_for_core_with_identity(
        options: BootstrapOptions,
        recovery: &dyn core_startup::CoreStartupHook,
        identity: &str,
    ) -> Result<Self, BootstrapError> {
        Self::open_staged(
            options,
            None,
            None,
            None,
            None,
            Some(recovery),
            #[cfg(any(test, feature = "test-support"))]
            None,
            Some(identity),
            false,
            #[cfg(any(test, feature = "test-support"))]
            None,
        )
        .await
    }

    /// Product cold entry builds the host first, but starts recovery and
    /// producers only after it has obtained the listeners and instance lock.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub async fn open_cold_product(
        options: BootstrapOptions,
        identity: &str,
    ) -> Result<Self, BootstrapError> {
        Self::open_staged(
            options,
            None,
            None,
            None,
            None,
            None,
            #[cfg(any(test, feature = "test-support"))]
            None,
            Some(identity),
            true,
            #[cfg(any(test, feature = "test-support"))]
            None,
        )
        .await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn open_for_core_with_test_seams(
        options: BootstrapOptions,
        seams: TestSeams,
        recovery: &dyn core_startup::CoreStartupHook,
    ) -> Result<Self, BootstrapError> {
        Self::open_composed(options, Some(seams), None, None, None, Some(recovery)).await
    }

    async fn open_composed(
        options: BootstrapOptions,
        seams: Option<TestSeams>,
        mcp: Option<runtime::mcp::McpHostServices>,
        adapters: Option<lane_pr::PullRequestAdapters>,
        observe: Option<RuntimeObserver>,
        recovery: Option<&dyn core_startup::CoreStartupHook>,
    ) -> Result<Self, BootstrapError> {
        Self::open_staged(
            options,
            seams,
            mcp,
            adapters,
            observe,
            recovery,
            #[cfg(any(test, feature = "test-support"))]
            None,
            None,
            false,
            #[cfg(any(test, feature = "test-support"))]
            None,
        )
        .await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn open_adopted_for_core(
        claimed: planned::AdoptedBootstrap,
    ) -> Result<Self, BootstrapError> {
        let options = claimed.storage.options.clone();
        Self::open_staged(
            options,
            None,
            None,
            None,
            None,
            None,
            Some(claimed),
            None,
            false,
            None,
        )
        .await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn open_adopted_for_core_with_test_seams(
        claimed: planned::AdoptedBootstrap,
        seams: TestSeams,
    ) -> Result<Self, BootstrapError> {
        let options = claimed.storage.options.clone();
        Self::open_staged(
            options,
            Some(seams),
            None,
            None,
            None,
            None,
            Some(claimed),
            None,
            false,
            None,
        )
        .await
    }

    /// Boot the real model and executor, without requiring a production sandbox in the fixture.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn open_with_test_sandbox(
        options: BootstrapOptions,
        sandbox: Arc<dyn sandbox::Sandbox>,
    ) -> Result<Self, BootstrapError> {
        Self::open_staged(
            options,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            Some(sandbox),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_staged(
        options: BootstrapOptions,
        seams: Option<TestSeams>,
        mcp: Option<runtime::mcp::McpHostServices>,
        adapters: Option<lane_pr::PullRequestAdapters>,
        observe: Option<RuntimeObserver>,
        recovery: Option<&dyn core_startup::CoreStartupHook>,
        #[cfg(any(test, feature = "test-support"))] claimed: Option<planned::AdoptedBootstrap>,
        cpu_identity: Option<&str>,
        defer_cold: bool,
        #[cfg(any(test, feature = "test-support"))] test_sandbox: Option<Arc<dyn sandbox::Sandbox>>,
    ) -> Result<Self, BootstrapError> {
        #[cfg(any(test, feature = "test-support"))]
        let manual_retention_fixture = seams.is_some();
        #[cfg(any(test, feature = "test-support"))]
        let planned = claimed.is_some();
        #[cfg(any(test, feature = "test-support"))]
        let successor_epoch = claimed.as_ref().map(|c| c.successor_epoch());
        #[cfg(not(any(test, feature = "test-support")))]
        let planned = false;
        #[cfg(not(any(test, feature = "test-support")))]
        let successor_epoch: Option<u64> = None;
        let spawn_ledger = sandbox::SpawnLedger::new();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if providers::provider::claude_agent_sdk::PLATFORM_ENABLED {
            // Every session the SDK backend starts is accounted for in this ledger and
            // keeps its transcript copy under this process's own directory.
            let base = options.ownership_root.join("claude-agent-sdk");
            match providers::provider::claude_agent_sdk::install_host_services(
                spawn_ledger.clone(),
                &base,
            ) {
                Ok(0) => {}
                Ok(swept) => tracing::info!(swept, "removed stale Claude Agent SDK session copies"),
                Err(error) => tracing::warn!(
                    %error,
                    base = %base.display(),
                    "stale Claude Agent SDK session copies could not be fully removed"
                ),
            }
        }
        // What a sign-in or a record write that a crash cut off left in the managed root is removed
        // before anything runs that could own it. A successor core that is taking over from a
        // running one leaves it alone: that one may be signing in.
        if !planned {
            providers::provider::claude_agent_sdk::clean_leftovers(
                &providers::provider::claude_agent_sdk::managed_root(&options.config_dir),
            );
        }
        let adapters =
            adapters.unwrap_or_else(|| lane_pr::PullRequestAdapters::owned(spawn_ledger.clone()));
        #[cfg(any(test, feature = "test-support"))]
        let adopted = claimed.map(|claimed| {
            let planned::PlannedStorage {
                config,
                bus,
                storage_config,
                storage,
                leases,
                writer_leases,
                seed,
                collector,
                ..
            } = claimed.storage;
            (
                config,
                bus,
                storage_config,
                storage,
                leases,
                writer_leases,
                Some(seed),
                claimed.scratch,
                Some(claimed.scratch_archive),
                Some(collector),
            )
        });
        // Only test builds can adopt a planned bootstrap; the type names what `seed` composes.
        #[cfg(not(any(test, feature = "test-support")))]
        let adopted: Option<(
            _,
            _,
            _,
            _,
            _,
            _,
            Option<runtime::compose::StartupRuntime>,
            _,
            _,
            _,
        )> = None;
        let (
            config,
            bus,
            storage_config,
            storage,
            leases,
            writer_leases,
            seed,
            scratch,
            claimed_archive,
            planned_collector,
        ) = if let Some(parts) = adopted {
            parts
        } else {
            let config = config::Config::load_strict(&config::LoadOptions {
                user_config_dir: Some(options.config_dir.clone()),
                project_dir: Some(options.project_root.clone()),
                read_env: false,
                ..Default::default()
            })?;
            prepare_state_root(&options.ownership_root)?;
            let bus = Arc::new(EventBus::new(4096));
            let db_path = options.config_dir.join("evorch-events.db");
            // The core confirms the deletion of expired archived threads (see
            // `retention`): exclusive leases for the phase, then shared for its life.
            let plan = retention::RetentionPlan {
                db_path: db_path.clone(),
                ownership_root: options.ownership_root.clone(),
                sidebar_path: options.config_dir.join("sidebar.json"),
                artifacts_dir: Some(options.config_dir.join("artifacts")),
                policy: runtime::thread_retention::policy_from_config(&config.storage),
                archive_grace: archive_grace_of(&config),
            };
            let scratch = Arc::new(runtime::scratch::ThreadScratch::for_ownership_root(
                &options.ownership_root,
            )?);
            let sweep_scratch = scratch.clone();
            let (writer_leases, leases) = tokio::task::spawn_blocking(move || {
                let started = std::time::Instant::now();
                let writer = Arc::new(storage::WriterLeases::acquire(
                    &plan.db_path,
                    &plan.ownership_root,
                    storage::WRITER_LEASE_WAIT,
                )?);
                let remaining = storage::WRITER_LEASE_WAIT.saturating_sub(started.elapsed());
                let maintenance = if writer.has_root_writer() {
                    retention::acquire_leases(&plan, remaining, &sweep_scratch)?
                } else {
                    storage::shared_with_wait(&plan.db_path, &plan.ownership_root, remaining)?
                };
                Ok::<_, BootstrapError>((writer, maintenance))
            })
            .await??;
            let storage_config = components::storage_config(&config, db_path);
            let storage = storage::Storage::open_with_writer_lease(
                storage_config.clone(),
                leases.db_lease()?,
                writer_leases.db_lease(),
            )?;
            (
                config,
                bus,
                storage_config,
                storage,
                leases,
                writer_leases,
                None,
                scratch,
                None,
                None,
            )
        };
        let handle = storage.handle();
        // This reload must stay AFTER acquire_leases (including any exclusive
        // maintenance/downgrade), regardless of which PR adds that phase first.
        let tombstones = storage::Database::open(&storage_config)?.tombstones()?;
        let startup = (recovery.is_some() || planned || defer_cold)
            .then_some(())
            .map(|_| {
                leases.recovery_startup_complete(&storage_config.db_path, &options.ownership_root)
            })
            .transpose()?;
        let pricing = Arc::new(RwLock::new(UsagePricing::new(
            config.providers.clone(),
            None,
        )));
        let bridge = components::spawn_storage_bridge(
            bus.clone(),
            storage,
            config.diagnostics.persistence,
            config.metrics.enabled,
            pricing.clone(),
            components::BridgeOptions {
                session_id: "evorch-core".into(),
                flush_every: Duration::from_secs(5),
                fault_spool: learning::draft_dir(&config, &storage_config.db_path)
                    .map(|d| d.join("crash-spool")),
            },
        )?;
        let credential_dir = options.config_dir.join("credentials");
        let credentials =
            tokio::task::spawn_blocking(move || sandbox::credential::open_default(credential_dir))
                .await??;
        tracing::info!(
            sandbox = %sandbox::platform::description(),
            "tool sandbox backend"
        );
        // The Homebrew opt-out narrows the system regions of every boundary this process builds,
        // so it is applied before the first one is built (ADR 0052, owner decision 3).
        if !sandbox::set_homebrew_regions(config.sandbox.macos.homebrew) {
            tracing::warn!(
                "sandbox.macos.homebrew differs from the system regions this process already \
                 chose; the change applies after the core restarts"
            );
        }
        let mcp = match mcp {
            Some(mcp) => mcp,
            None => host_services::mcp(&options.config_dir, spawn_ledger.clone()).await?,
        };
        let evaluator = Arc::new(evaluation::EvaluatorHost {
            credentials: credentials.clone().into(),
            ..Default::default()
        });
        let (evaluation_tools, evaluation_monitor, evaluations) =
            eval::evaluator::tools_with_service(eval::evaluator::EvaluatorContext {
                database: storage_config.db_path.clone(),
                storage: handle.clone(),
                user_config_dir: options.config_dir.clone(),
                catalog_dir: None,
                bus: bus.clone(),
                host: evaluator.clone(),
                cli: None,
            });
        let evaluations = evaluations.with_spawn_ledger(spawn_ledger.clone());
        let planned_sandbox_for = || -> Result<Arc<sandbox::PlannedSandbox>, BootstrapError> {
            let boundary =
                runtime::network::sandbox_boundary_for_startup(options.project_root.clone())?;
            Ok(Arc::new(sandbox::PlannedSandbox::new(
                sandbox::SandboxConfig::from_boundary(boundary),
                spawn_ledger.clone(),
            )))
        };
        let planned_sandbox = if planned && !config.providers.is_empty() {
            Some(planned_sandbox_for()?)
        } else {
            None
        };
        // A core whose model a reload can set builds the executor of a core started with
        // providers, so a provider applied later runs and is recovered with the same tools
        // (#1750). Its own sandbox is never probed: health needs no bwrap, and every run builds
        // its own sandbox and executor (`with_sandbox_root`) before its first request.
        // Where that boundary cannot be assembled (no writable tool output directory, as in a
        // build sandbox), no run could build one either, so the core starts without tools as it
        // did before #1750 instead of refusing to start.
        let unprobed_sandbox = if config.providers.is_empty() && seams.is_none() {
            match planned_sandbox_for() {
                Ok(sandbox) => Some(sandbox),
                Err(error) => {
                    tracing::warn!(%error, "a core without providers starts without tools");
                    None
                }
            }
        } else {
            None
        };
        let components::ExecutionComponents {
            executor,
            workspace,
        } = if let Some(sandbox) = planned_sandbox.as_ref().or(unprobed_sandbox.as_ref()) {
            components::ExecutionComponents::planned(
                bus.clone(),
                options.project_root.clone(),
                &config,
                evaluation_tools,
                sandbox.clone(),
            )?
        } else if config.providers.is_empty() {
            // A test seam's fixed model is never replaced, or the unprobed sandbox above could
            // not be assembled: no tools, no production sandbox.
            components::ExecutionComponents::unconfigured(
                bus.clone(),
                options.project_root.clone(),
            )?
        } else {
            components::ExecutionComponents::production_owned(
                bus.clone(),
                options.project_root.clone(),
                &config,
                evaluation_tools,
                spawn_ledger.clone(),
                #[cfg(any(test, feature = "test-support"))]
                test_sandbox,
            )?
        };
        let workspace = if config.providers.is_empty() {
            runtime::WorkspaceSeam::production_owned(
                options.project_root.clone(),
                spawn_ledger.clone(),
            )?
        } else {
            workspace
        };
        let (fixed_model, workspace) = match seams {
            Some(seams) => (
                Some(seams.model),
                runtime::WorkspaceSeam::with_factory(
                    workspace.project_root().to_path_buf(),
                    seams.sandbox,
                )?,
            ),
            None => (None, workspace),
        };
        let production = models::ProductionModel {
            load_options: config::LoadOptions {
                user_config_dir: Some(options.config_dir.clone()),
                project_dir: Some(options.project_root.clone()),
                read_env: false,
                ..Default::default()
            },
            credential_store: credentials.clone(),
            bus: bus.clone(),
            env: Arc::new(routing::ProcessEnv),
            model_catalog_dir: Some(
                project_models::ModelCatalogResolver::new(&options)
                    .for_project(Some(&options.project_root)),
            ),
        };
        // One registry of in-flight requests per profile for every model of this core: the
        // startup model, other projects' models and every reload count in it.
        let provider_capacity = runtime::ProviderCapacity::from_config(&config);
        // Before any run is restored: a run that asks for a session from here on is held to the
        // configured limit on resident SDK sessions.
        runtime::apply_resident_session_limit(&config);
        // Without providers the switchable model starts out unconfigured and the first
        // reload that finds providers replaces it (#1750).
        let live = if fixed_model.is_none() {
            let initial: Arc<dyn runtime::AgentModel> = if config.providers.is_empty() {
                Arc::new(runtime::compose::UnconfiguredModel)
            } else {
                models::compose_production_model_shared(
                    &config,
                    &production,
                    provider_capacity.clone(),
                )?
            };
            Some(Arc::new(runtime::compose::SwitchableModel::new(initial)))
        } else {
            None
        };
        #[cfg(any(test, feature = "test-support"))]
        let routed_identity = live
            .as_ref()
            .filter(|_| !config.providers.is_empty())
            .map(|model| runtime::compose::ModelIdentity::Routed {
                profiles: model
                    .available_profiles()
                    .into_iter()
                    .map(|p| p.name)
                    .collect(),
                selected: [
                    ("orchestrator", runtime::Role::Orchestrator),
                    ("explorer", runtime::Role::Explorer),
                    ("worker", runtime::Role::Worker),
                    ("reviewer", runtime::Role::Reviewer),
                ]
                .into_iter()
                .map(|(name, role)| {
                    (
                        name.to_owned(),
                        runtime::AgentModel::selected_model(model.as_ref(), role, None),
                    )
                })
                .collect(),
            });
        let seeded = seed.is_some();
        let composition_input = RuntimeComposition {
            config: &config,
            user_config_dir: Some(options.config_dir.clone()),
            model_catalog_dir: Some(
                project_models::ModelCatalogResolver::new(&options)
                    .for_project(Some(&options.project_root)),
            ),
            bus: bus.clone(),
            executor: executor.clone(),
            credential_store: credentials.clone(),
            env: Arc::new(routing::ProcessEnv),
            model_source: match fixed_model {
                Some(model) => ModelSource::Fixed(model),
                None => ModelSource::Fixed(live.as_ref().unwrap().clone()),
            },
            workspace: if seeded { None } else { Some(workspace) },
        };
        let composed = match seed {
            Some(seed) => seed.compose(composition_input)?,
            None => runtime::compose_runtime(composition_input)?,
        };
        let artifacts = Arc::new(runtime::artifacts::store_with_refs(
            options.config_dir.join("artifacts"),
            handle.clone(),
        )?);
        let project_registry = project_models::ProjectModelRegistry::new(
            &options,
            credentials.clone(),
            bus.clone(),
            provider_capacity.clone(),
        );
        let project_models = project_registry.resolver();
        let project_model_peek = project_registry.peek();
        let initial_runtime = if planned || recovery.is_some() || defer_cold {
            use std::os::unix::ffi::OsStrExt;
            let canonical = std::fs::canonicalize(&options.config_dir)?;
            let identity = format!("{:x}", Sha256::digest(canonical.as_os_str().as_bytes()));
            composed
                .runtime
                .with_learning_origin(runtime::learning_jobs::current_origin(
                    storage::learning_jobs::LearningOriginKind::Core,
                    Some(identity),
                ))
        } else {
            composed.runtime
        };
        let initial_runtime = initial_runtime.with_spawn_ledger(spawn_ledger.clone());
        let shell_cpu_budget = cpu_identity.map(|identity| {
            Arc::new(sandbox::ShellCpuBudget::new(
                identity,
                config.sandbox.cpu_limit,
                Arc::new(|root| match config::project_cpu_limit(root) {
                    Ok(limit) => limit,
                    Err(_) => {
                        tracing::warn!(target: "sandbox::cpu_budget::config", project = %root.display(),
                            "cannot read or parse project CPU settings; using global limit");
                        None
                    }
                }),
                spawn_ledger.clone(),
            ))
        });
        let initial_runtime = if let Some(budget) = &shell_cpu_budget {
            initial_runtime.with_shell_cpu_budget(budget.clone())
        } else {
            initial_runtime
        };
        // Learning configuration resolves a slug with git. Planned constructors
        // must not start even that child before Ready.
        let runtime = initial_runtime
            .with_mcp_service(mcp.runs.clone())
            .with_provider_capacity(provider_capacity.clone());
        let runtime = if planned {
            runtime
        } else {
            learning::configure(
                runtime,
                &config,
                storage_config.clone(),
                handle.clone(),
                &options.project_root,
            )
        }
        .with_project_models(project_models)
        .with_project_model_peek(project_model_peek)
        .with_sandbox_root(options.project_root.clone())
        .with_artifact_store(artifacts.clone());
        let runtime = if seeded {
            runtime
        } else {
            runtime.with_run_store(RunStore::open(&storage_config, handle.clone())?)
        };
        let guard = runtime::thread_retention::TombstoneGuard::new(tombstones);
        if !seeded {
            runtime
                .set_tombstone_guard(guard.clone())
                .map_err(|_| "runtime tombstone guard already set")?;
        }
        let scratch_archive = if let Some(archive) = claimed_archive {
            archive
        } else {
            let archive = Arc::new(runtime::scratch::archive::ArchiveService::new(
                &scratch,
                runtime::scratch::archive::authority(
                    storage_config.clone(),
                    options.ownership_root.clone(),
                    options.config_dir.join("sidebar.json"),
                    writer_leases.clone(),
                    scratch.clone(),
                ),
            )?);
            archive.set_guard(guard);
            archive
        };
        runtime.set_thread_scratch(scratch.clone());
        runtime.set_disposal_context(
            writer_leases.clone(),
            options.ownership_root.clone(),
            options.config_dir.join("sidebar.json"),
        );
        // Sidebar reads and fenced archive I/O stay on the dedicated worker.
        let archive_grace = archive_grace_of(&config);
        crate::scratch_archive::install(
            &scratch_archive,
            Some(options.config_dir.join("sidebar.json")),
            archive_grace.clone(),
        );
        let _ = evaluator.runtime.set(runtime.downgrade());
        let settings_runtime = runtime.downgrade();
        let reload_registry = project_registry.clone();
        let select_runtime = runtime.downgrade();
        let project_models_hook: crate::areas::ProjectModelsHook =
            Arc::new(move |root, candidate| {
                let runtime = select_runtime
                    .upgrade()
                    .ok_or_else(|| "the core is stopping".to_owned())?;
                project_registry.prepare(root, candidate, runtime)
            });
        // Whether `live` holds a composed model. Until it does, a file without providers is
        // applied as it is (#1750); afterwards the core reloads like one started with providers.
        let live_composed = Arc::new(std::sync::atomic::AtomicBool::new(
            !config.providers.is_empty(),
        ));
        let reload_models: crate::areas::ReloadModels = Arc::new(move || {
            use std::sync::atomic::Ordering;
            let config =
                config::Config::load_strict(&production.load_options).map_err(|e| e.to_string())?;
            let replacement = live
                .as_ref()
                .filter(|_| live_composed.load(Ordering::Acquire) || !config.providers.is_empty())
                .map(|_| {
                    models::compose_production_model_shared(
                        &config,
                        &production,
                        provider_capacity.clone(),
                    )
                    .map_err(|e| e.to_string())
                })
                .transpose()?;
            reload_registry.reload()?;
            if let Some((live, model)) = live.as_ref().zip(replacement) {
                live.replace(model);
                live_composed.store(true, Ordering::Release);
            }
            // Every replacement is built and in place: only now do the limits change.
            provider_capacity.apply_config(&config);
            runtime::apply_resident_session_limit(&config);

            if let Some(runtime) = settings_runtime.upgrade() {
                runtime.reload_model_settings(&config);
                runtime.apply_auto_review_prompt(&config);
                runtime.apply_merge_required_checks(&config);
            }
            Ok(())
        });
        let _ = evaluator.reload.set({
            let reload = reload_models.clone();
            Box::new(move || reload())
        });
        let service = CommandService::new(runtime.clone(), tokio::runtime::Handle::current())
            .with_event_bus(bus.clone())
            .with_memory_storage(storage_config.clone())
            .with_reminder_writer(handle.clone())
            .with_sidebar_path(options.config_dir.join("sidebar.json"));
        let restart_gate = service.restart_gate();
        let projects = known_projects(&options)?;
        for (root, access) in projects.access {
            access.apply(&runtime, root);
        }
        let recovery_projects = projects.directory.clone();
        runtime.set_federation_clusters(config.federation.clusters.clone());
        let command_host = CommandHost::new_staged(service, successor_epoch)
            .with_projects(projects.directory)
            .with_federation(config.federation.accept_peers)
            .with_lane_sidebar_path(
                options.config_dir.join("sidebar.json"),
                archive_grace.clone(),
            );
        // The area services get the handles built above, never new ones, and
        // start their background work only through `area_tasks`, which the
        // shutdown below stops and drains.
        let area_tasks = AreaTasks::new(tokio::runtime::Handle::current());
        let agent_observation = executor.agent_browser().map(|browser| {
            Arc::new(
                crate::areas::browser::observation::source::AgentObservationSource::new(
                    browser,
                    runtime.browser_execution_reader(),
                    command_host.projection().instance_epoch().get(),
                    area_tasks.clone(),
                ),
            ) as Arc<dyn crate::areas::browser::observation::AgentObservationPort>
        });
        #[cfg(any(test, feature = "test-support"))]
        let agent_observation = agent_observation_seam::injected().or(agent_observation);
        let areas = Areas::new(&AreaHandles {
            shell_cpu_budget,
            agent_observation,
            runtime: runtime.clone(),
            config: Arc::new(config.clone()),
            config_dir: options.config_dir.clone(),
            project_root: options.project_root.clone(),
            ownership_root: options.ownership_root.clone(),
            bus: bus.clone(),
            storage: handle.clone(),
            mcp: mcp.clone(),
            tasks: area_tasks.clone(),
            projection: command_host.projection().clone(),
            credentials,
            reload_models,
            project_models: project_models_hook,
            evaluations: evaluations.clone(),
            evaluator: evaluator.clone(),
            evaluation_monitor,
            database: storage_config.db_path.clone(),
            scratch_archive: scratch_archive.clone(),
            archive_grace: archive_grace.clone(),
            connections: Arc::default(),
            artifacts: artifacts.clone(),
            spawn_ledger: spawn_ledger.clone(),
            restart_gate,
            usage_pricing: pricing.clone(),
        })?;
        let discord = crate::discord::install(
            &runtime,
            &options.config_dir,
            handle.clone(),
            Arc::new(crate::discord::KeyringConnector),
        );
        crate::github::designation::seed(&options.config_dir);
        {
            let (identity, keyring): (
                Arc<dyn crate::discord::identity::BotIdentity>,
                crate::discord::editor::KeyringOpener,
            ) = {
                #[cfg(any(test, feature = "test-support"))]
                {
                    discord_editor_seam::injected().unwrap_or_else(|| {
                        let identity: Arc<dyn crate::discord::identity::BotIdentity> =
                            Arc::new(crate::discord::identity::DiscordIdentity::default());
                        (identity, crate::discord::editor::system_keyring())
                    })
                }
                #[cfg(not(any(test, feature = "test-support")))]
                {
                    let identity: Arc<dyn crate::discord::identity::BotIdentity> =
                        Arc::new(crate::discord::identity::DiscordIdentity::default());
                    (identity, crate::discord::editor::system_keyring())
                }
            };
            let editor = crate::discord::editor::DiscordEditor::new(
                options.config_dir.clone(),
                identity,
                keyring,
            );
            areas.settings.set_discord_editor(editor.clone());
            areas.auth.set_discord_editor(editor);
        }
        if let Some(discord) = &discord {
            areas.settings.set_discord_status(discord.clone());
            if let Some(publisher) = areas.settings.discord_status_publisher() {
                discord.status_hub().set_publisher(publisher);
            }
        }
        crate::setup::install(
            &runtime,
            &options.config_dir,
            areas.settings.clone(),
            command_host.projection(),
            setup_guide(),
        );
        // Before any run is restored: a restored run builds its first tool
        // catalog from the runtime as it is now. `None` offers nothing.
        if let Some(pages) = areas.artifact_pages() {
            runtime.set_artifact_pages(pages);
        }
        // What the saved sidebar grants (trust, allowed directories, the
        // read-only directories of threads) is declared before any run starts
        // or recovers, so a restart does not lose a permission the user gave.
        areas.workspace.declare_saved().map_err(|error| {
            format!("the saved workspace access could not be declared: {error:?}")
        })?;
        // The saved workspace access is declared, so the regions an agent can write are known:
        // judge the user's review guidance now, before any run starts or is restored.
        runtime.apply_auto_review_prompt(&config);
        runtime.apply_merge_required_checks(&config);
        // Install the same live collector before any deferred automatic recovery.
        let graph_collector = if let Some(collector) = planned_collector {
            collector
        } else {
            let collector = recovery_disposal::LiveGraphCollector::new(storage_config.clone());
            runtime.install_graph_observer(collector.clone())?;
            // A product cold start rebuilds once, after the clean-stop seal is
            // adopted (`recovery_service`); reading now would miss those graphs.
            if !defer_cold {
                runtime.rebuild_graph_observation()?;
            }
            collector
        };
        graph_collector
            .bind_epoch(command_host.projection().instance_epoch())
            .map_err(|_| "live graph collector epoch unavailable")?;
        if planned {
            // Adopted component membership must be observed under the successor's
            // live epoch, not while the restricted storage seed is still unbound.
            runtime.rebuild_graph_observation()?;
        }
        let admin = crate::admin::AdminService::new(
            crate::admin::AdminAudit::new(
                Arc::new(handle.clone()),
                command_host.service().restart_gate(),
            ),
            area_tasks.clone(),
            command_host.projection().instance_epoch(),
        );
        admin.install_operation_reader(Arc::new(storage_config.clone()));
        let host = Arc::new(Mutex::new(
            command_host.with_areas(areas).with_admin(admin.clone()),
        ));
        #[cfg(any(test, feature = "test-support"))]
        let composition = CompositionInventory {
            tools: executor.tool_specs(),
            storage: storage_config.clone(),
            storage_writer: handle.clone(),
            model: routed_identity.unwrap_or(composed.model_identity),
        };
        let mut bootstrap = Self {
            host,
            runtime,
            scratch,
            scratch_archive,
            restart_storage: storage_config.clone(),
            storage_writer: handle.clone(),
            graph_collector,
            evaluator,
            evaluations: evaluations.clone(),
            config,
            services: services::BackgroundServices::default(),
            admin,
            area_tasks,
            discord,
            archive_grace,
            deferred: None,
            #[cfg(any(test, feature = "test-support"))]
            planned_sandbox,
            spawn_ledger,
            mcp,
            recovery_diagnostics: None,
            clean_exit_owned: false,
            usage_pricing: pricing,
            #[cfg(any(test, feature = "test-support"))]
            composition,
            bridge: Some(bridge),
            reclaim: None,
            auto_archive: None,
            retention_producer: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            manual_retention_fixture,
            #[cfg(any(test, feature = "test-support"))]
            fixture_retention: None,
            thread_index_owner: None,
            lane_delivery: None,
            history_owner: None,
            executor,
            _leases: leases,
            writer_leases,
        };
        bootstrap
            .host
            .lock()
            .unwrap()
            .projection()
            .start_background();
        if !planned {
            let live_core_epoch = bootstrap
                .host
                .lock()
                .unwrap()
                .projection()
                .instance_epoch()
                .get();
            if let Err(error) = bootstrap
                .admin
                .audit()
                .reconcile(storage::admin_audit::AuditReconcile::Cold { live_core_epoch })
                .await
            {
                tracing::warn!(?error, "management audit cold reconciliation deferred");
            }
        }
        bootstrap.deferred = Some(DeferredStartup {
            mode: if planned {
                core_startup::CoreBootMode::PlannedHandoff
            } else {
                core_startup::CoreBootMode::Cold
            },
            options,
            storage: storage_config,
            writer: handle,
            projects: recovery_projects,
            startup,
            bus,
            adapters,
            observe,
            artifacts,
        });
        if planned || defer_cold {
            bootstrap
                .host
                .lock()
                .unwrap()
                .service()
                .restart_gate()
                .transition(0, restart::HostRestartPhase::Preparing);
        } else {
            bootstrap.start_deferred(recovery).await?;
        }

        Ok(bootstrap)
    }

    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub async fn activate_cold_product(
        &mut self,
        recovery: &dyn core_startup::CoreStartupHook,
    ) -> Result<(), BootstrapError> {
        if !self.deferred.as_ref().is_some_and(|deferred| {
            deferred.mode == core_startup::CoreBootMode::Cold && deferred.startup.is_some()
        }) {
            return Err("cold recovery requires a pending product bootstrap".into());
        }
        self.start_deferred(Some(recovery)).await?;
        self.host
            .lock()
            .unwrap()
            .service()
            .restart_gate()
            .transition(0, restart::HostRestartPhase::Open);
        Ok(())
    }

    /// Probe is owned by the same ledger as the successor runtime. No producers
    /// or graph activation may start until this explicit Ready-stage check passes.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn probe_after_ready(&self) -> Result<(), BootstrapError> {
        if self
            .runtime
            .adopted_restart_transaction()?
            .ready_at_ms
            .is_none()
        {
            return Err("sandbox probe requires durable Ready".into());
        }
        if let Some(sandbox) = &self.planned_sandbox {
            let sandbox = sandbox.clone();
            tokio::task::spawn_blocking(move || sandbox.initialize()).await??;
        }
        Ok(())
    }

    /// The core calls this only after its durable Ready readback and boot guard.
    /// A pending host never scans or activates a graph, or starts a producer.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn activate_after_ready(
        &mut self,
        recovery: &dyn core_startup::CoreStartupHook,
    ) -> Result<(), BootstrapError> {
        if self
            .runtime
            .adopted_restart_transaction()?
            .ready_at_ms
            .is_none()
        {
            return Err("planned activation requires durable Ready".into());
        }
        self.probe_after_ready().await?;
        self.start_deferred(Some(recovery)).await?;
        self.host
            .lock()
            .unwrap()
            .service()
            .restart_gate()
            .transition(0, restart::HostRestartPhase::Open);
        Ok(())
    }
    async fn start_deferred(
        &mut self,
        recovery: Option<&dyn core_startup::CoreStartupHook>,
    ) -> Result<(), BootstrapError> {
        let deferred = self.deferred.take().ok_or("startup already activated")?;
        if let Err(error) = self.start_deferred_services(deferred, recovery).await {
            if let Some(recovery) = recovery {
                recovery.teardown_started();
            }
            if let Err(drain) = self.shutdown().await {
                tracing::warn!(%drain, "startup cleanup failed");
            }
            return Err(error);
        }
        Ok(())
    }

    async fn start_deferred_services(
        &mut self,
        deferred: DeferredStartup,
        recovery: Option<&dyn core_startup::CoreStartupHook>,
    ) -> Result<(), BootstrapError> {
        // Composition only wires management capabilities. Their workers obey the
        // same activation boundary as every other producer, including after
        // durable Ready during a planned handoff. Taking deferred starts them once.
        self.admin.register_worker(&mut self.services);
        if matches!(deferred.mode, core_startup::CoreBootMode::PlannedHandoff) {
            self.runtime = learning::configure(
                self.runtime.clone(),
                &self.config,
                deferred.storage.clone(),
                deferred.writer.clone(),
                &deferred.options.project_root,
            );
        }
        if let (Some(recovery), Some(startup)) = (recovery, deferred.startup) {
            let work_changed = self.host.lock().unwrap().service().background_work_notify();
            let diagnostics = recovery
                .start(
                    core_startup::CoreStartupInputs {
                        mode: deferred.mode,
                        host: self.host.clone(),
                        options: deferred.options.clone(),
                        runtime: self.runtime.clone(),
                        storage: deferred.storage.clone(),
                        writer: deferred.writer.clone(),
                        projects: deferred.projects,
                        startup,
                        work_changed,
                    },
                    &mut self.services,
                )
                .await?;
            self.recovery_diagnostics = Some(diagnostics);
        }

        crate::scratch_archive::install_close_checker(
            &self.scratch_archive,
            deferred.options.config_dir.join("sidebar.json"),
            deferred.storage.db_path.clone(),
            deferred.options.ownership_root.clone(),
            deferred.writer.clone(),
            self.recovery_diagnostics.clone(),
            self.archive_grace.clone(),
        );
        self.history_owner = Some(storage::history::background::Owner::start(
            deferred.storage.clone(),
            deferred.writer.clone(),
        )?);
        self.thread_index_owner = Some(thread_index::ThreadIndexOwner::start(
            deferred.writer.clone(),
        )?);
        self.start_retention_workers(retention_workers::RetentionStartup {
            writer: deferred.writer.clone(),
            storage: deferred.storage.clone(),
            artifacts: deferred.artifacts,
            ownership_root: deferred.options.ownership_root.clone(),
        })?;
        host_services::start(
            &mut self.services,
            &deferred.options,
            &self.config,
            deferred.bus,
            self.usage_pricing.clone(),
            self.mcp.clone(),
        );
        self.services.start("evaluation", {
            let evaluations = self.evaluations.clone();
            |stop| async move {
                let _ = stop.await;
                evaluations.shutdown().await?;
                Ok(())
            }
        });
        learning::start(
            &mut self.services,
            &self.runtime,
            &self.config,
            &deferred.storage,
            self.evaluations.clone(),
        )?;
        if let Some(observe) = deferred.observe {
            observe(&self.runtime);
        }
        self.lane_delivery = self.host.lock().unwrap().service().bind_lane_delivery();
        lane_pr::start(
            &mut self.services,
            &self.runtime,
            &self.scratch,
            self.config.pull_requests,
            deferred.adapters,
        )?;
        if let Some(discord) = self.discord.clone() {
            // Last: a notice is adopted only through the lane delivery bound above, and a
            // connection is made only after recovery, so a stopped or restarted intake is
            // never woken by what this loop finds.
            self.services.start("discord", |stop| async move {
                discord.run(stop).await;
                Ok(())
            });
        }
        if let Some(discord) = self.discord.clone() {
            // Read-only: it composes the status views and publishes their changes. It has its
            // own wake, so it neither starts a poll nor waits for one.
            self.services.start("discord-status", |stop| async move {
                discord.run_status(stop).await;
                Ok(())
            });
        }
        Ok(())
    }

    pub fn restart_producers(&self) -> Vec<runtime::producer::ProducerGate> {
        let mut gates = vec![
            self.runtime.producer_gate(),
            self.evaluations.producers.clone(),
            self.area_tasks.producer_gate(),
            self.admin.producer_gate(),
        ];
        if let Some(pr) = self.runtime.pull_requests() {
            gates.push(pr.producer_gate());
        }
        gates.push(self.retention_producer.clone());
        gates
    }

    pub fn restart_preparing_services(&self) -> restart::PreparingServices {
        restart::PreparingServices {
            evaluations: self.evaluations.clone(),
        }
    }

    /// Woken when an area operation that counts as work ends, so the idle
    /// decision is taken again (ADR 0045 §2, §3).
    pub fn area_work_notify(&self) -> Arc<tokio::sync::Notify> {
        self.area_tasks.counted_ended_notify()
    }

    /// Runtime-only safe-point observation, separate from operator stop.
    /// This legacy observer does not close host ingress/producers and cannot
    /// issue a SealedRestart. Core callers must use RestartCoordinator for the
    /// authoritative host-level fence. Never use shutdown as a fallback.
    pub async fn quiesce_for_restart(&self) -> Result<(), BootstrapError> {
        self.runtime.quiesce().await.map_err(Into::into)
    }

    /// Operator-stop drain; not a planned safe-point restart.
    pub async fn shutdown(&mut self) -> Result<(), BootstrapError> {
        if self.clean_exit_owned {
            // The clean finalizer owns even the unsealed exit. The legacy
            // blanket Stop would overwrite the captured intent.
            return Ok(());
        }
        // Publish unavailability before stopping successor/owner validity.
        self.graph_collector.invalidate();
        if let Some(mut history) = self.history_owner.take() {
            history.stop();
        }
        let mut failure = None;
        if let Some(owner) = &self.auto_archive {
            owner.request_stop();
        }
        // Area tasks stop producing before the runtime drains; they are joined
        // below, with the other host-owned tasks.
        for producer in self.restart_producers() {
            producer.close();
        }
        self.host
            .lock()
            .unwrap()
            .service()
            .restart_gate()
            .transition(u64::MAX, restart::HostRestartPhase::ShuttingDown);
        if let Some(owner) = &mut self.thread_index_owner {
            lane_pr::remember(&mut failure, owner.stop());
        }
        self.area_tasks.request_stop();
        let tasks = self
            .host
            .lock()
            .unwrap()
            .service_mut()
            .take_background_tasks();
        lane_pr::remember(
            &mut failure,
            lane_pr::stop_and_drain(&mut self.services, &self.runtime, &self.executor).await,
        );
        for task in tasks {
            lane_pr::remember(&mut failure, task.await.map(|_| ()));
        }
        if let Some(delivery) = &mut self.lane_delivery {
            lane_pr::remember(&mut failure, delivery.await);
            self.lane_delivery = None;
        }
        lane_pr::remember(&mut failure, self.area_tasks.shutdown().await);
        if let Some(mut owner) = self.auto_archive.take() {
            lane_pr::remember(
                &mut failure,
                tokio::task::spawn_blocking(move || owner.shutdown())
                    .await
                    .map_err(|_| "auto archive join panicked".to_owned())
                    .and_then(|r| r),
            );
        }
        if let Some(reclaim) = self.reclaim.take() {
            lane_pr::remember(&mut failure, reclaim.try_shutdown());
        }
        // Events published before a drain failure still need their bridge ack.
        if let Some(bridge) = &mut self.bridge {
            lane_pr::remember(&mut failure, bridge.flush());
        }
        // Stop the archive worker and collector after producer/drain/release handling.
        lane_pr::remember(&mut failure, self.scratch_archive.stop_cleanup());
        let projection = self.host.lock().unwrap().projection().clone();
        lane_pr::remember(&mut failure, projection.shutdown_background().await);
        if let Some(mut bridge) = self.bridge.take() {
            lane_pr::remember(&mut failure, bridge.try_shutdown());
        }
        failure.map_or(Ok(()), Err)
    }
}
