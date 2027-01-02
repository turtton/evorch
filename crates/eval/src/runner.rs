//! Run an evaluation: every baseline replay, then every candidate replay, each
//! in its own clone with its own runtime and database (ADR 0036 §4, §6).

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use config::Config;
use config::agent_categories::CategoryId;
use event_bus::EventBus;
use recorder::pricing::UsagePricing;
use recorder::storage_bridge::{OwnedStorageBridge, StorageBridge};
use routing::EnvLookup;
use runtime::tool_descriptions::BuiltinCatalog;
use runtime::{
    AgentModel, ExecutionPolicy, ModelSource, ProjectTrust, Role, RunConfig, RunStore,
    RuntimeComposition, compose_runtime, production_executor_with_config,
};
use sandbox::credential::CredentialStore;
use sandbox::{BwrapSandbox, DirectSandbox, Sandbox, SandboxConfig};
use storage::eval_sample::sha256_hex;
use tools::ToolExecutor;

use crate::changes::{self, Changes};
use crate::cost::PriceTable;
use crate::driver::{self, Replay, ReplayOutcome, Status};
use crate::output::{self, BindingSummary, Manifest, Outcome, RunEntry, StartSummary};
use crate::pins::{self, Overlay};
use crate::roles;
use crate::simulator::UserSimulator;
use crate::source::{OriginalThread, SourceError};
use crate::verify::{self, Verification};
use crate::workspace::{self, CommitIdentity, Workspace, WorkspaceResult};

const BUS_CAPACITY: usize = 65_536;
const BRIDGE_FLUSH_INTERVAL: Duration = Duration::from_secs(60);
const OVERLAY_FORBIDDEN_KEYS: [&str; 3] = ["eval", "tools", "comment_checker"];
/// What the common overlay may set: the models and role setup both sides run on.
const COMMON_ALLOWED_KEYS: [&str; 4] = ["agents", "routing", "role_profile", "role_profiles"];
pub const BASELINE: &str = "baseline";
pub const CANDIDATE: &str = "candidate";
const CHANGED_AFTER_START: &str = "the sample, overlays, configuration or prompt presets changed \
     after eval_start pinned them, or this core no longer holds that start's approval; nothing \
     was run. Run eval_start again to pin the current ones";

pub(crate) mod preflight;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EvalArgs {
    pub thread_id: String,
    pub candidate: Option<PathBuf>,
    /// An overlay both the baseline and the candidate run under, such as the
    /// models under evaluation. See [`COMMON_ALLOWED_KEYS`].
    pub common: Option<PathBuf>,
    /// The [`pins::Inputs::digest`] the evaluation was pinned to at its start. When set,
    /// the evaluation runs only while the inputs still hash to it.
    pub approved_digest: Option<String>,
    pub repeat: Option<u32>,
    pub output: Option<PathBuf>,
    pub db: Option<PathBuf>,
    pub user_config_dir: Option<PathBuf>,
    /// The problem the evaluation is about, judged as its own aspect.
    pub problem: Option<String>,
    /// A command run in each replay's final workspace, such as `cargo test --offline`.
    pub verify: Option<String>,
    /// `None` uses [`verify::DEFAULT_TIMEOUT`].
    pub verify_timeout: Option<Duration>,
    /// Preserve clones on both success and failure for manual inspection.
    pub keep_workspace: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    Production,
    /// No sandbox around tools; only for tests.
    DirectUnchecked,
}

/// Builds a model for one replay, given that replay's event bus.
pub type ModelFactory = Arc<dyn Fn(&Arc<EventBus>) -> Arc<dyn AgentModel> + Send + Sync>;

/// Models that replace the configured providers, for tests.
#[derive(Clone)]
pub struct FixedModels {
    pub agent: ModelFactory,
    pub simulator: ModelFactory,
}

pub struct RunnerDeps {
    pub env: Arc<dyn EnvLookup>,
    pub isolation: Isolation,
    pub models: Option<FixedModels>,
    /// `None` opens `<user config dir>/credentials`.
    pub credentials: Option<Arc<dyn CredentialStore>>,
    /// The configurations `eval_start` checked and pinned: the run then loads
    /// none. `None` loads them, and `--approved-digest` must hash what is loaded.
    pub pinned: Option<Box<pins::PinnedRun>>,
    pub catalog: Option<Arc<catalog::ModelCatalog>>,
    /// The product host's shared budget; standalone or direct test replays
    /// do not create a budget or discover a user manager.
    pub shell_cpu_budget: Option<Arc<sandbox::ShellCpuBudget>>,
    /// A stop request: the run in progress ends as `incomplete` with its
    /// processes stopped, and no further run starts.
    pub cancel: Option<driver::CancelSignal>,
}

impl RunnerDeps {
    fn replay_cpu_placement(&self, source_root: &Path) -> Option<sandbox::ShellCpuPlacement> {
        if !matches!(self.isolation, Isolation::Production) {
            return None;
        }
        let budget = self.shell_cpu_budget.as_ref()?;
        let source = source_root.canonicalize().ok();
        Some(budget.for_project(source.as_deref()))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    #[error("{0}")]
    Usage(String),
    #[error(transparent)]
    Config(#[from] config::ConfigError),
    #[error("cannot open the source database {}: {source}", path.display())]
    Database {
        path: PathBuf,
        source: storage::StorageError,
    },
    #[error(transparent)]
    Source(#[from] SourceError),
    #[error("the candidate overlay is unusable: {0}")]
    Overlay(String),
    #[error("the common overlay is unusable: {0}")]
    Common(String),
    #[error("the comparison is not valid: {0}")]
    Comparison(String),
    #[error("the judge settings could not be kept for the reports: {0}; nothing was run")]
    JudgeSnapshot(#[source] std::io::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Credential(#[from] sandbox::CredentialError),
    #[error("credential initialization task failed: {0}")]
    CredentialTask(#[from] tokio::task::JoinError),
    #[error("evaluation preflight failed: {reason}; report: {}", report.display())]
    Preflight { reason: String, report: PathBuf },
}

#[derive(Debug, Clone)]
pub struct RunReport {
    pub label: String,
    pub index: u32,
    pub dir: PathBuf,
    pub outcome: Outcome,
}

#[derive(Debug, Clone)]
pub struct Evaluation {
    pub dir: PathBuf,
    pub runs: Vec<RunReport>,
}

struct Context {
    thread: OriginalThread,
    user_config_dir: Option<PathBuf>,
    budget: config::EvalBudgetConfig,
    verify: Option<String>,
    verify_timeout: Duration,
    simulator: Config,
    inputs_guard: pins::Guard,
    identity: CommitIdentity,
    trust: ProjectTrust,
    credentials: Arc<dyn CredentialStore>,
    deps: RunnerDeps,
}

/// Replay the thread `repeat` times under the user's configuration and then,
/// with a candidate overlay, `repeat` times under the candidate, writing every
/// result below the output directory. `on_run` sees each replay as it ends.
///
/// # Errors
/// Fails before any replay when the thread, configuration, overlay or output
/// directory is unusable, and when a result cannot be written. A replay that
/// fails is reported in its outcome instead.
pub async fn run(
    args: EvalArgs,
    deps: RunnerDeps,
    on_run: impl FnMut(&RunReport),
) -> Result<Evaluation, EvalError> {
    run_with_cleanup(args, deps, on_run, |_, _| {}).await
}

/// Like [run], with a typed cleanup report delivered while the runner lock is
/// still held. Callers choose how to display failures without changing the
/// evaluation's original result. No report is delivered with --keep-workspace.
pub async fn run_with_cleanup(
    args: EvalArgs,
    mut deps: RunnerDeps,
    mut on_run: impl FnMut(&RunReport),
    mut on_cleanup: impl FnMut(&Path, &crate::cleanup::Report),
) -> Result<Evaluation, EvalError> {
    let user_config_dir = args
        .user_config_dir
        .clone()
        .or_else(config::user_config_dir);
    let needs_user_dir = |what: &str| {
        EvalError::Usage(format!(
            "cannot resolve a user config directory for {what}; pass --user-config <dir>"
        ))
    };
    let source_db = match (&args.db, &user_config_dir) {
        (Some(db), _) => db.clone(),
        (None, Some(dir)) => dir.join("evorch-events.db"),
        (None, None) => return Err(needs_user_dir("the event database")),
    };
    let (thread, sample) = {
        let database = storage::Database::open_read_only(&source_db).map_err(|source| {
            EvalError::Database {
                path: source_db.clone(),
                source,
            }
        })?;
        let thread = OriginalThread::load(&database, &args.thread_id)?;
        let sample =
            database
                .eval_sample(&args.thread_id)
                .map_err(|source| EvalError::Database {
                    path: source_db.clone(),
                    source,
                })?;
        (thread, sample.map(output::PinnedSample::of))
    };
    let pinned = deps.pinned.take();
    if let Some(pinned) = &pinned
        && args.approved_digest.as_ref() != Some(&pinned.digest)
    {
        return Err(EvalError::Usage(
            "the pinned configuration is not the one this run was approved for; nothing was run"
                .into(),
        ));
    }
    // A pinned run takes its configurations from memory and never loads them again.
    let held = pinned.is_some();
    let base = match &pinned {
        Some(pinned) => pinned.user.clone(),
        None => load_config(user_config_dir.as_deref(), None, None)?,
    };
    let common = args
        .common
        .as_deref()
        .map(|path| read_common(path, user_config_dir.as_deref(), held))
        .transpose()?;
    let candidate = match args.candidate.as_deref() {
        Some(path) => {
            let (mut overlay, section) = read_overlay(path, user_config_dir.as_deref(), held)?;
            // A held run takes what the start resolved, from its pinned configuration.
            if let Some(section) = section.filter(|_| !held) {
                let resolved = crate::candidate::resolve_blocking(section)
                    .await
                    .map_err(|error| EvalError::Overlay(format!("{}: {error}", path.display())))?;
                overlay.eval_candidate = Some(resolved);
            }
            Some(overlay)
        }
        None => None,
    };
    let (baseline_overlay, candidate_overlay) = pins::compose(common.as_ref(), candidate.as_ref());
    // Everything below that can refuse the comparison runs before any
    // preflight or replay, so a refused evaluation makes no provider request.
    let probe = pins::Probe::prepare(&thread).map_err(EvalError::Usage)?;
    let project = Some(probe.project_dir.as_path());
    let (baseline_config, candidate_config) = match &pinned {
        Some(pinned) => (pinned.baseline.clone(), pinned.candidate.clone()),
        None => {
            let baseline = load_config(
                user_config_dir.as_deref(),
                project,
                baseline_overlay.as_ref(),
            )
            .map_err(|error| match common {
                Some(_) => EvalError::Common(error.to_string()),
                None => EvalError::Config(error),
            })?;
            let eval_candidate = candidate
                .as_ref()
                .and_then(|overlay| overlay.eval_candidate.as_ref());
            let candidate = candidate_overlay
                .as_ref()
                .map(|value| {
                    load_candidate_config(
                        user_config_dir.as_deref(),
                        project,
                        Some(value),
                        eval_candidate,
                    )
                    .map_err(|error| EvalError::Overlay(error.to_string()))
                })
                .transpose()?;
            (baseline, candidate)
        }
    };
    let builtin = BuiltinCatalog::for_evaluation()
        .map_err(|error| EvalError::Comparison(error.to_string()))?;
    let prompt_diff = match &candidate_config {
        Some(candidate_config) => {
            let (baseline, candidate, user) = (
                baseline_config.clone(),
                candidate_config.clone(),
                user_config_dir.clone(),
            );
            tokio::task::spawn_blocking(move || {
                changes::prompt_changes(&baseline, &candidate, user.as_deref())
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()))
            .map_err(EvalError::Usage)?
        }
        None => None,
    };
    let (swapped_roles, changes) = match &candidate_config {
        Some(candidate_config) => {
            let changes = changes::derive(
                &baseline_config,
                candidate_config,
                &builtin,
                prompt_diff.as_ref(),
            )
            .map_err(EvalError::Comparison)?;
            let swapped = roles::swapped_roles(&baseline_config, candidate_config);
            (swapped, changes)
        }
        None => (Vec::new(), Changes::default()),
    };
    let sample_hash = sample.as_ref().map(|sample| sample.hash.clone());
    let inputs = match &pinned {
        Some(pinned) => {
            let text_hash = |overlay: &Option<Overlay>| {
                overlay
                    .as_ref()
                    .map(|overlay| sha256_hex(overlay.text.as_bytes()))
            };
            if sample_hash != pinned.inputs.sample_hash
                || text_hash(&common) != pinned.inputs.common_hash
                || text_hash(&candidate) != pinned.inputs.candidate_hash
            {
                return Err(EvalError::Usage(CHANGED_AFTER_START.into()));
            }
            pinned.inputs.clone()
        }
        None => {
            let inputs = pins::collect_from(
                user_config_dir.as_deref(),
                sample_hash,
                common.as_ref(),
                candidate.as_ref(),
                &baseline_config,
                candidate_config.as_ref(),
            )
            .map_err(EvalError::Usage)?;
            if let Some(approved) = &args.approved_digest
                && *approved != inputs.digest()
            {
                return Err(EvalError::Usage(CHANGED_AFTER_START.into()));
            }
            inputs
        }
    };
    // The recorded change must describe the prompt texts the replays are held to.
    if prompt_diff
        .as_ref()
        .is_some_and(|diff| diff.stale_side(&inputs).is_some())
    {
        return Err(EvalError::Usage(CHANGED_AFTER_START.into()));
    }
    let manifest_pins = pins::Pins::new(
        inputs.clone(),
        pins::Build::current(&builtin),
        thread.role.name(),
        &baseline_config,
        candidate_config.as_ref(),
    );
    let inputs_guard = pins::Guard {
        user_config_dir: user_config_dir.clone(),
        pinned: inputs,
        check: match &pinned {
            Some(_) => pins::Check::Presets {
                baseline: Box::new(baseline_config.clone()),
                candidate: candidate_config.clone().map(Box::new),
            },
            None => pins::Check::Reload {
                project_root: probe.project_dir.clone(),
                common: common.clone(),
                candidate: candidate.clone(),
            },
        },
        probe: Some(std::sync::Arc::new(probe)),
    };
    if held {
        inputs_guard.verify().map_err(EvalError::Usage)?;
    }
    let judge_bytes = pinned.map(|pinned| pinned.judge_bytes);
    let repeat = args.repeat.unwrap_or(base.eval.repeat_target);
    if repeat == 0 {
        return Err(EvalError::Usage("--repeat must be at least 1".into()));
    }
    let dir = match (&args.output, &user_config_dir) {
        (Some(dir), _) => dir.clone(),
        (None, Some(user)) => output::default_dir(user, &thread.thread_id, SystemTime::now()),
        (None, None) => return Err(needs_user_dir("the output directory")),
    };
    let credentials = match &deps.credentials {
        Some(store) => Arc::clone(store),
        None => {
            let store = user_config_dir
                .as_ref()
                .ok_or_else(|| needs_user_dir("the credential store"))?
                .join("credentials");
            tokio::task::spawn_blocking(move || sandbox::credential::open_default(store)).await??
        }
    };
    let (simulator, simulator_summary) = simulator_config(&base);
    let configurations: Vec<(&str, &Config)> = std::iter::once((BASELINE, &baseline_config))
        .chain(candidate_config.as_ref().map(|config| (CANDIDATE, config)))
        .collect();
    let mut manifest = Manifest {
        thread_id: thread.thread_id.clone(),
        source_db,
        start: StartSummary::of(&thread),
        original_turns: thread.turns.clone(),
        problem: args.problem.clone(),
        sample,
        verify: args.verify.clone(),
        candidate_overlay: candidate.as_ref().map(|overlay| overlay.text.clone()),
        common_overlay: common.as_ref().map(|overlay| overlay.text.clone()),
        swapped_roles,
        changes,
        pins: Some(manifest_pins),
        configurations: configurations
            .iter()
            .map(|(label, _)| (*label).to_owned())
            .collect(),
        repeat,
        simulator: simulator_summary,
        budget: base.eval.budget.clone(),
        started_at: output::timestamp(SystemTime::now()),
        finished_at: None,
        runs: Vec::new(),
    };
    // Do all fallible setup that does not use workspaces before creating the lock.
    output::create_dir(&dir)?;
    let guard = crate::cleanup::RunnerGuard::acquire(&dir)?;
    let keep_workspace = args.keep_workspace;
    let result = async {
        let manifest_path = dir.join(output::MANIFEST_FILE);
        if let Some(judge) = &judge_bytes {
            if let Err(error) = guard.write_private_new(pins::judge::FILE, judge) {
                manifest.finished_at = Some(output::timestamp(SystemTime::now()));
                output::write_json(&manifest_path, &manifest)?;
                return Err(EvalError::JudgeSnapshot(error));
            }
            if let Some(pins) = manifest.pins.as_mut() {
                pins.judge_snapshot = Some(sha256_hex(judge));
            }
        }
        output::write_json(&manifest_path, &manifest)?;
        let context = Context {
            trust: mirrored_trust(user_config_dir.as_deref(), &thread.project_root),
            identity: CommitIdentity::from_host(&thread.source_toplevel),
            thread,
            user_config_dir,
            budget: base.eval.budget.clone(),
            verify: args.verify,
            verify_timeout: args.verify_timeout.unwrap_or(verify::DEFAULT_TIMEOUT),
            simulator,
            inputs_guard,
            credentials,
            deps,
        };
        let mut runs = Vec::new();
        let preflight = preflight::check(&context, &configurations, &dir).await;
        let preflight_path = dir.join(preflight::REPORT_FILE);
        output::write_json(&preflight_path, &preflight)?;
        if let Some(reason) = preflight.failure() {
            manifest.finished_at = Some(output::timestamp(SystemTime::now()));
            output::write_json(&manifest_path, &manifest)?;
            return Err(EvalError::Preflight {
                reason,
                report: preflight_path,
            });
        }
        let delivery_catalog = BuiltinCatalog::for_evaluation().ok();
        'runs: for &(label, config) in &configurations {
            for index in 1..=repeat {
                if driver::is_cancelled(context.deps.cancel.as_ref()) {
                    break 'runs;
                }
                if let Err(reason) = context.inputs_guard.verify() {
                    manifest.finished_at = Some(output::timestamp(SystemTime::now()));
                    output::write_json(&manifest_path, &manifest)?;
                    return Err(EvalError::Usage(reason));
                }
                let run_dir = dir.join("runs").join(format!("{label}-{index}"));
                let nonce = nonce()?;
                manifest.runs.push(RunEntry {
                    label: label.to_owned(),
                    index,
                    dir: format!("runs/{label}-{index}"),
                    nonce: nonce.clone(),
                    started_at: output::timestamp(SystemTime::now()),
                    finished_at: None,
                    status: None,
                    observed: None,
                });
                output::write_json(&manifest_path, &manifest)?;
                let outcome = replay_once(&context, config, &run_dir, &nonce, label, index).await?;
                if let Some(entry) = manifest.runs.last_mut() {
                    entry.finished_at = Some(output::timestamp(SystemTime::now()));
                    entry.status = Some(outcome.status);
                    // Which tools' descriptions reach the wire is decided by the
                    // arm's own providers.
                    entry.observed = observe(
                        &run_dir,
                        delivery_catalog.as_ref().map(|catalog| (config, catalog)),
                    );
                }
                output::write_json(&manifest_path, &manifest)?;
                let report = RunReport {
                    label: label.to_owned(),
                    index,
                    dir: run_dir,
                    outcome,
                };
                on_run(&report);
                runs.push(report);
            }
        }
        manifest.finished_at = Some(output::timestamp(SystemTime::now()));
        output::write_json(&manifest_path, &manifest)?;
        Ok(Evaluation {
            dir: dir.clone(),
            runs,
        })
    }
    .await;
    if !keep_workspace {
        on_cleanup(&dir, &guard.cleanup());
    }
    // Cleanup warnings must not hide the original evaluation result/error.
    result
}

pub(crate) fn load_config(
    user_config_dir: Option<&Path>,
    project_dir: Option<&Path>,
    overlay: Option<&toml::Value>,
) -> Result<Config, config::ConfigError> {
    Config::load(&config::LoadOptions {
        project_dir: project_dir.map(Path::to_path_buf),
        user_config_dir: user_config_dir.map(Path::to_path_buf),
        cli_overrides: overlay.cloned(),
        read_env: false,
        ..config::LoadOptions::default()
    })
}

/// The candidate side's configuration: [`load_config`] with what the overlay's
/// `[eval_candidate]` table resolved to. This is the only place that sets it.
pub(crate) fn load_candidate_config(
    user_config_dir: Option<&Path>,
    project_dir: Option<&Path>,
    overlay: Option<&toml::Value>,
    eval_candidate: Option<&Arc<config::EvalCandidate>>,
) -> Result<Config, config::ConfigError> {
    let mut config = load_config(user_config_dir, project_dir, overlay)?;
    config.eval_candidate = eval_candidate.cloned();
    Ok(config)
}

/// The candidate overlay and its unresolved `[eval_candidate]` table. `held`
/// reads only the overlay's table: the configuration it was checked in is
/// pinned already, and none is loaded again.
fn read_overlay(
    path: &Path,
    user_config_dir: Option<&Path>,
    held: bool,
) -> Result<(Overlay, Option<toml::Value>), EvalError> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| EvalError::Overlay(format!("{}: {error}", path.display())))?;
    let (value, section) = if held {
        overlay_table(&text)
    } else {
        parse_overlay(&text, user_config_dir)
    }
    .map_err(|error| EvalError::Overlay(format!("{}: {error}", path.display())))?;
    let overlay = Overlay {
        text,
        value,
        eval_candidate: None,
    };
    Ok((overlay, section))
}

/// [`read_overlay`] for the common overlay.
fn read_common(
    path: &Path,
    user_config_dir: Option<&Path>,
    held: bool,
) -> Result<Overlay, EvalError> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| EvalError::Common(format!("{}: {error}", path.display())))?;
    let value = if held {
        common_table(&text)
    } else {
        parse_common(&text, user_config_dir)
    }
    .map_err(|error| EvalError::Common(format!("{}: {error}", path.display())))?;
    Ok(Overlay {
        text,
        value,
        eval_candidate: None,
    })
}

/// A common overlay: a TOML table of only [`COMMON_ALLOWED_KEYS`], which loads
/// over the user's configuration. It is applied to both sides, so it can fix
/// the models under evaluation but cannot be what is compared.
pub(crate) fn parse_common(
    text: &str,
    user_config_dir: Option<&Path>,
) -> Result<toml::Value, String> {
    let value = common_table(text)?;
    load_config(user_config_dir, None, Some(&value)).map_err(|error| error.to_string())?;
    Ok(value)
}

fn common_table(text: &str) -> Result<toml::Value, String> {
    let value: toml::Value = toml::from_str(text).map_err(|error| error.to_string())?;
    let table = value
        .as_table()
        .ok_or_else(|| "the overlay must be a TOML table".to_owned())?;
    if let Some(key) = table
        .keys()
        .find(|key| !COMMON_ALLOWED_KEYS.contains(&key.as_str()))
    {
        return Err(format!(
            "`{key}` cannot be set by a common overlay; it may set only {}",
            COMMON_ALLOWED_KEYS.join(", ")
        ));
    }
    Ok(value)
}

/// What a finished replay actually used: the models its requests went to and
/// the tool description snapshot each of its runs froze. `None` when the
/// replay left no readable database.
///
/// `arm` is the arm's configuration and the builtin catalog: a run's `offered`
/// tools are those its own record lists that also survive the send-time
/// narrowing of its model's edit interface; without them, or when the run's
/// profile is not among the arm's, it is `None`.
fn observe(run_dir: &Path, arm: Option<(&Config, &BuiltinCatalog)>) -> Option<output::Observed> {
    let db = run_dir.join(output::DATABASE_FILE);
    let record = crate::metrics::RunRecord::load(&db).ok()?;
    let metrics = crate::metrics::RunMetrics::from_record(&record, 0, 0, 0);
    let run_ids: Vec<String> = metrics
        .delegations
        .iter()
        .map(|delegation| delegation.run_id.clone())
        .collect();
    let contexts = storage::Database::open_read_only(&db)
        .ok()?
        .run_contexts_for(&run_ids)
        .ok()?;
    let tool_descriptions = contexts
        .iter()
        .filter_map(|context| {
            let config: serde_json::Value = serde_json::from_str(&context.config_json).ok()?;
            let frozen = config.get("tool_descriptions")?;
            let text = |key: &str| frozen.get(key)?.as_str().map(str::to_owned);
            Some(output::AppliedDescriptions {
                run_id: context.run_id.clone(),
                role: context.role.clone(),
                profile: text("profile"),
                route_model_id: text("route_model_id"),
                hash: text("hash")?,
                tools: frozen
                    .get("descriptions")
                    .and_then(serde_json::Value::as_object)
                    .map(|tools| tools.keys().cloned().collect())
                    .unwrap_or_default(),
                offered: offered_tools(
                    config.get("tool_names"),
                    arm,
                    text("profile").as_deref(),
                    text("route_model_id").as_deref(),
                ),
            })
        })
        .collect();
    Some(output::Observed {
        models: metrics.models,
        tool_descriptions,
    })
}

/// The fixed tools whose description reached a run's model: those the run's own
/// record lists among the tools it was offered, that also pass the one
/// predicate of what the model's edit interface and wire carry
/// ([`BuiltinCatalog::description_reaches_wire`]), judged by the edit interface
/// the arm's providers give the run's profile and model.
fn offered_tools(
    recorded: Option<&serde_json::Value>,
    arm: Option<(&Config, &BuiltinCatalog)>,
    profile: Option<&str>,
    model: Option<&str>,
) -> Option<Vec<String>> {
    let (config, catalog) = arm?;
    let edit_tool = config.providers.get(profile?)?.edit_tool_for(model?);
    Some(
        recorded?
            .as_array()?
            .iter()
            .filter_map(serde_json::Value::as_str)
            .filter(|name| catalog.description_reaches_wire(name, edit_tool))
            .map(str::to_owned)
            .collect(),
    )
}

/// A candidate overlay as `eval run` accepts it: a TOML table that leaves the
/// keys a candidate cannot change alone and loads over the user's configuration,
/// apart from its `[eval_candidate]` table, which is returned beside it.
pub(crate) fn parse_overlay(
    text: &str,
    user_config_dir: Option<&Path>,
) -> Result<(toml::Value, Option<toml::Value>), String> {
    let (value, section) = overlay_table(text)?;
    load_config(user_config_dir, None, Some(&value)).map_err(|error| error.to_string())?;
    Ok((value, section))
}

/// The overlay's configuration part and its `[eval_candidate]` table.
fn overlay_table(text: &str) -> Result<(toml::Value, Option<toml::Value>), String> {
    let mut value: toml::Value = toml::from_str(text).map_err(|error| error.to_string())?;
    let table = value
        .as_table_mut()
        .ok_or_else(|| "the overlay must be a TOML table".to_owned())?;
    if let Some(key) = OVERLAY_FORBIDDEN_KEYS
        .iter()
        .find(|key| table.contains_key(**key))
    {
        return Err(format!("`{key}` cannot be changed by a candidate"));
    }
    let section = table.remove(crate::candidate::SECTION);
    Ok((value, section))
}

/// The simulated user runs on the user's configuration, never the candidate's,
/// with its binding in the worker slot it is invoked through.
pub(crate) fn simulator_config(base: &Config) -> (Config, BindingSummary) {
    let mut config = base.clone();
    let summary = match &base.eval.user_simulator {
        Some(binding) => {
            config.agents.worker.base = binding.clone();
            BindingSummary {
                source: "eval.user_simulator".into(),
                binding: binding.clone(),
            }
        }
        None => BindingSummary {
            source: "agents.worker (eval.user_simulator is unset)".into(),
            binding: base.agents.worker.base.clone(),
        },
    };
    (config, summary)
}

/// The original project's trust in the GUI sidebar, or approved when the
/// sidebar does not know it: the replay runs in a clone the user asked for.
fn mirrored_trust(user_config_dir: Option<&Path>, project_root: &Path) -> ProjectTrust {
    // Read only the ownership-independent project declaration, not GUI state.
    #[derive(serde::Deserialize)]
    struct Sidebar {
        projects: Vec<Project>,
    }
    #[derive(serde::Deserialize)]
    struct Project {
        repo_root: PathBuf,
        #[serde(default)]
        trust: String,
    }
    let Some(sidebar) = user_config_dir
        .map(|dir| dir.join("sidebar.json"))
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Sidebar>(&bytes).ok())
    else {
        return ProjectTrust::Approved;
    };
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let root = canonical(project_root);
    match sidebar
        .projects
        .iter()
        .find(|project| canonical(&project.repo_root) == root)
        .map(|project| project.trust.as_str())
    {
        Some("approved") | None => ProjectTrust::Approved,
        Some(_) => ProjectTrust::Unapproved,
    }
}

fn nonce() -> std::io::Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| std::io::Error::other(error.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn because<E: std::fmt::Display>(what: &'static str) -> impl FnOnce(E) -> String {
    move |error| format!("{what}: {error}")
}

async fn replay_once(
    context: &Context,
    config: &Config,
    run_dir: &Path,
    nonce: &str,
    label: &str,
    index: u32,
) -> Result<Outcome, EvalError> {
    std::fs::create_dir_all(run_dir)?;
    let prepared = workspace::prepare(
        &context.thread.source_toplevel,
        &context.thread.snapshot,
        &run_dir.join("workspace"),
        &context.identity,
    );
    let workspace = match prepared {
        Ok(workspace) => workspace,
        Err(error) => {
            let mut outcome = Outcome {
                status: Status::PrepareFailed,
                reason: error.to_string(),
                user_turns: 0,
                tokens: 0,
                tool_calls: 0,
                elapsed_ms: 0,
                denied_requests: Vec::new(),
                pushed_refs: Vec::new(),
                verification: None,
            };
            save_replay_evidence(
                run_dir,
                label,
                index,
                &mut outcome,
                &driver::FinalOutput::NotStarted,
            );
            output::write_run(run_dir, &outcome, &[], None)?;
            return Ok(outcome);
        }
    };
    let replay = match drive_in(context, config, &workspace, run_dir, nonce).await {
        Ok(replay) => replay,
        Err(reason) => ReplayOutcome {
            status: Status::Failed,
            reason,
            user_turns: 0,
            tokens: 0,
            tool_calls: 0,
            elapsed_ms: 0,
            denied_requests: Vec::new(),
            conversation: Vec::new(),
            final_output: driver::FinalOutput::NotStarted,
        },
    };
    // `drive_in` has dropped its runtime, bridge and storage, so the database has no
    // writer from here on, whatever the workspace work below takes.
    output::mark_database_closed(run_dir);
    let finished = finish_in(context.deps.isolation, &workspace);
    let verification = match &context.verify {
        Some(command) if !driver::is_cancelled(context.deps.cancel.as_ref()) => {
            Some(verify_in(context, &workspace.project_dir, command).await)
        }
        _ => None,
    };
    let (status, reason, diff, pushed_refs) = match finished {
        Ok(result) => (
            replay.status,
            replay.reason,
            Some(result.diff),
            result.pushed_refs,
        ),
        Err(error) => (
            Status::Failed,
            format!(
                "{}; the final workspace could not be read: {error}",
                replay.reason
            ),
            None,
            Vec::new(),
        ),
    };
    let mut outcome = Outcome {
        status,
        reason,
        user_turns: replay.user_turns,
        tokens: replay.tokens,
        tool_calls: replay.tool_calls,
        elapsed_ms: replay.elapsed_ms,
        denied_requests: replay.denied_requests,
        pushed_refs,
        verification,
    };
    save_replay_evidence(run_dir, label, index, &mut outcome, &replay.final_output);
    output::write_run(run_dir, &outcome, &replay.conversation, diff.as_deref())?;
    Ok(outcome)
}

/// Write the run's final report and shell evidence for the Evaluator. A failure
/// does not stop the evaluation: it is named in the outcome's reason and the
/// missing file shows in `eval_report`.
fn save_replay_evidence(
    run_dir: &Path,
    label: &str,
    index: u32,
    outcome: &mut Outcome,
    final_output: &driver::FinalOutput,
) {
    // The record is read the way the report reads it: from descriptors of the
    // regular files found below the pinned run directory, never from a name
    // that could have been replaced. A missing database is not a run in which
    // nothing happened.
    let record = output::PinnedDir::open_path(run_dir)
        .map_err(|error| error.to_string())
        .and_then(|pinned| crate::report::load_record(&pinned).map_err(|error| error.to_string()))
        .map_err(
            |error| tracing::warn!(%error, run = %run_dir.display(), "replay record unreadable"),
        )
        .ok()
        .and_then(|(record, missing)| (!missing).then_some(record));
    let mut evidence = crate::replay_evidence::ReplayEvidence::build(
        label,
        index,
        outcome.status,
        final_output,
        record.as_ref().map(|record| record.events.as_slice()),
    );
    if let Err(error) = evidence.write(run_dir) {
        tracing::warn!(%error, "replay evidence could not be saved");
        outcome.reason = format!(
            "{}; the replay evidence could not be saved: {error}",
            outcome.reason
        );
    }
}

fn shell_environment() -> Vec<(String, String)> {
    vec![("CARGO_NET_OFFLINE".into(), "true".into())]
}

fn finish_in(isolation: Isolation, workspace: &Workspace) -> Result<WorkspaceResult, String> {
    match isolation {
        Isolation::Production => {
            // The replay's project_dir can be nested; only the measurement
            // sandbox needs the whole clone, including .git and its origin.
            // Linux-only (ADR 0052): it needs the PID namespace of `isolate_processes`, which only bwrap gives.
            let sandbox = BwrapSandbox::detect(
                SandboxConfig::new(workspace.toplevel.clone()).isolate_processes(),
            )
            .map_err(because("workspace measurement sandbox"))?;
            workspace.finish(&sandbox)
        }
        Isolation::DirectUnchecked => workspace.finish(&DirectSandbox::new_unchecked()),
    }
    .map_err(|error| error.to_string())
}

/// Run the verification command under the sandbox the replay's tools used.
async fn verify_in(context: &Context, project: &Path, command: &str) -> Verification {
    let sandbox: Arc<dyn Sandbox> = match context.deps.isolation {
        Isolation::Production => {
            match runtime::build_sandbox(
                &ExecutionPolicy::for_role(context.thread.role),
                project.to_path_buf(),
            ) {
                Ok(sandbox) => sandbox,
                Err(error) => {
                    return Verification::unstarted(
                        command,
                        format!("verification sandbox: {error}"),
                    );
                }
            }
        }
        Isolation::DirectUnchecked => Arc::new(DirectSandbox::new_unchecked()),
    };
    verify::run(
        sandbox.as_ref(),
        command,
        project,
        shell_environment(),
        context.verify_timeout,
        context.deps.cancel.as_ref(),
    )
    .await
}

/// Compose a fresh runtime for the prepared clone, drive the replay, and
/// close the runtime before the run's database is flushed and released.
async fn drive_in(
    context: &Context,
    config: &Config,
    workspace: &Workspace,
    run_dir: &Path,
    nonce: &str,
) -> Result<ReplayOutcome, String> {
    let project = workspace.project_dir.clone();
    let role = context.thread.role;
    // The configuration the evaluation started with: a project layer can only
    // select a role profile, so it is the same in every replay's clone.
    let mut config = config.clone();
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
    let mut bridge = OwnedStorageBridge::spawn(
        Arc::clone(&bus),
        storage,
        |handle| StorageBridge::new(handle, "eval").with_usage_ledger(pricing),
        BRIDGE_FLUSH_INTERVAL,
    )
    .map_err(because("run database"))?;
    let outcome = {
        let executor = match context.deps.isolation {
            Isolation::Production => production_executor_with_config(
                Arc::clone(&bus),
                &ExecutionPolicy::for_role(role),
                project.clone(),
                &config,
            )
            .map_err(because("tool sandbox"))?,
            Isolation::DirectUnchecked => {
                let executor = ToolExecutor::with_standard_tools_in(
                    Arc::clone(&bus),
                    Arc::new(DirectSandbox::new_unchecked()),
                    Some(project.clone()),
                )
                .with_web_tools()
                .map_err(because("web tools"))?;
                executor.set_file_boundary(&sandbox::SandboxBoundary::new(project.clone()));
                Arc::new(executor)
            }
        };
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
            workspace: None,
        })
        .map_err(because("model composition"))?
        .runtime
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
        capture_base_context(&runtime, role, &project, run_dir).await;
        driver::drive(Replay {
            runtime: &runtime,
            bus: &bus,
            thread: &context.thread,
            simulator: &simulator,
            budget: &context.budget,
            prices: Arc::new(PriceTable::new(
                config.providers.clone(),
                context.deps.catalog.clone(),
            )),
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
        .await
    };
    if let Err(error) = bridge.flush() {
        tracing::warn!(%error, "evaluation run database flush failed");
    }
    bridge.shutdown();
    Ok(outcome)
}

/// Record the initial system and tools size this replay's own runtime composes,
/// before the replay sends anything: the same composition the agent loop uses,
/// computed without a model call and without touching what is sent. A failure
/// only leaves the size unknown in the report; the replay goes on.
async fn capture_base_context(
    runtime: &runtime::AgentRuntime,
    role: Role,
    project: &Path,
    run_dir: &Path,
) {
    let mut request = runtime::base_context::BaseContextRequest::new(role);
    request.category = replay_category(role);
    request.conversation = true;
    request.project_root = Some(project.to_path_buf());
    match runtime.preview_base_context(request).await {
        Ok(report) => {
            let summary = output::BaseContextSummary::of(&report);
            if let Err(error) =
                output::write_json(&run_dir.join(output::BASE_CONTEXT_FILE), &summary)
            {
                tracing::warn!(%error, "the initial context size could not be recorded");
            }
        }
        Err(error) => {
            tracing::warn!(%error, "the initial context size could not be composed");
        }
    }
}

fn replay_category(role: Role) -> Option<String> {
    (role == Role::Worker).then(|| CategoryId::Conversation.to_string())
}

fn simulator_model(context: &Context, bus: &Arc<EventBus>) -> Result<Arc<dyn AgentModel>, String> {
    if let Some(models) = &context.deps.models {
        return Ok((models.simulator)(bus));
    }
    configured_model(
        &context.simulator,
        context.user_config_dir.as_deref(),
        &context.credentials,
        &context.deps.env,
        bus,
    )
    .map_err(|error| format!("user simulator: {error}"))
}

/// A routed model for an evaluation role bound into the user's configuration.
pub(crate) fn configured_model(
    config: &Config,
    user_config_dir: Option<&Path>,
    credentials: &Arc<dyn CredentialStore>,
    env: &Arc<dyn EnvLookup>,
    bus: &Arc<EventBus>,
) -> Result<Arc<dyn AgentModel>, String> {
    configured_routed_model(config, user_config_dir, credentials, env, bus)
        .map(|model| model as Arc<dyn AgentModel>)
}

pub(crate) fn configured_routed_model(
    config: &Config,
    user_config_dir: Option<&Path>,
    credentials: &Arc<dyn CredentialStore>,
    env: &Arc<dyn EnvLookup>,
    bus: &Arc<EventBus>,
) -> Result<Arc<runtime::compose::RoutedModel>, String> {
    let user_dir = user_config_dir
        .map(Path::to_path_buf)
        .or_else(config::user_config_dir);
    runtime::compose::compose_routed_model(
        config,
        routing::ComposeDeps {
            credential_store: Arc::clone(credentials),
            event_bus: Some(Arc::clone(bus)),
            env: Arc::clone(env),
            catalog: model::ModelCatalog::new(),
            factory: factory_options(user_dir.as_deref()),
        },
        None,
    )
    .map_err(|error| error.to_string())
}

/// The client-factory options of an evaluation model. The managed Claude Agent SDK profiles
/// live below the user configuration directory, so it is passed as the runtime composition
/// does; without it such a profile resolves to a client that refuses every request.
fn factory_options(user_dir: Option<&Path>) -> routing::factory::FactoryOptions {
    routing::factory::FactoryOptions {
        codex_lock_dir: user_dir.map(|dir| dir.join("locks")),
        claude_sdk_config_dir: user_dir.map(Path::to_path_buf),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod project_trust_boundary_tests {
    use super::*;
    #[test]
    fn replay_reads_only_project_trust_without_loading_gui_state() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        for (trust, expected) in [
            (Some("approved"), ProjectTrust::Approved),
            (Some("unapproved"), ProjectTrust::Unapproved),
            (None, ProjectTrust::Unapproved),
        ] {
            let mut project = serde_json::json!({"repo_root":root});
            if let Some(trust) = trust {
                project["trust"] = trust.into();
            }
            // Deliberately omit GUI ids/layout/thread state: none grants authority.
            std::fs::write(
                root.join("sidebar.json"),
                serde_json::json!({"projects":[project]}).to_string(),
            )
            .unwrap();
            assert_eq!(mirrored_trust(Some(root), root), expected);
        }
        assert_eq!(
            mirrored_trust(Some(root), &root.join("not-recorded")),
            ProjectTrust::Approved
        );
    }
}
