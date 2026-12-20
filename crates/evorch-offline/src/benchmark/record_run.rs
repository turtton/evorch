use super::engine::{Lease, compose, local_metrics, millis, terminal_outcome, wait_bounded};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use event_bus::AgentRunPhase;
use routing::EnvLookup;
use runtime::budget_tracker::ResourceLimit;
use runtime::snapshot::{SnapshotId, SnapshotStore};
use runtime::{Role, RunConfig};

use super::storage::{
    Baseline, Metrics, Publication, Recorder, Trial, copy_fixture, file_inventory, protected_files,
    reject_git_metadata, skipped_evaluation, write_json,
};
use super::verifier::{VerificationContext, evaluate};
use super::{BenchmarkResult, TaskSpec, invalid};
use crate::headless::SandboxChoice;

pub async fn record(
    spec_path: &Path,
    output: &Path,
    user_config_dir: Option<PathBuf>,
    env: Arc<dyn EnvLookup>,
    sandbox: SandboxChoice,
    model_catalog_dir: Option<PathBuf>,
) -> BenchmarkResult<Baseline> {
    #[cfg(windows)]
    let (spec, pins) = {
        let spec_path = spec_path.to_owned();
        let output = output.to_owned();
        tokio::task::spawn_blocking(move || {
            super::windows::RecordPaths::prepare(
                &spec_path,
                &output,
                user_config_dir.as_deref(),
                model_catalog_dir.as_deref(),
            )
        })
        .await??
    };
    #[cfg(windows)]
    let (absolute_output, user_config_dir, model_catalog_dir) = (
        pins.output.clone(),
        Some(pins.host.user()),
        Some(pins.host.cache()),
    );
    #[cfg(not(windows))]
    let (spec, absolute_output, user_config_dir) = {
        refuse_settings_database_output(output, user_config_dir.as_deref())?;
        let spec = TaskSpec::load(spec_path)?;
        let user_config_dir = user_config_dir
            .map(|dir| {
                if dir.is_absolute() {
                    Ok(dir)
                } else {
                    std::env::current_dir().map(|cwd| cwd.join(dir))
                }
            })
            .transpose()?;
        // Refuse reuse and nesting: a run never edits the supplied fixture.
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        let absolute_output = parent.canonicalize()?.join(
            output
                .file_name()
                .ok_or_else(|| invalid("output needs a directory name"))?,
        );
        if absolute_output.starts_with(&spec.fixture_dir)
            || spec.fixture_dir.starts_with(&absolute_output)
        {
            return Err(invalid("benchmark output must be outside the fixture"));
        }
        std::fs::create_dir(&absolute_output)?;
        (spec, Publication::new(absolute_output), user_config_dir)
    };
    // Publish failure evidence only after this call has created the
    // output exclusively. Hold its lease through the final publication.
    let lease = Lease::acquire(absolute_output.path())?;
    let output = absolute_output.clone();
    // An interrupted future cannot drop the NTFS pins or remove the
    // marker while the blocking copy still has work to do.
    #[cfg(not(windows))]
    let pins = ();
    let (_pins, mut lease, prepared) =
        tokio::task::spawn_blocking(move || (pins, lease, prepare_fixture(spec, output.path())))
            .await?;
    let result = match prepared {
        Ok(inputs) => {
            record_inner(
                &mut lease,
                inputs,
                absolute_output.clone(),
                user_config_dir,
                env,
                sandbox,
                model_catalog_dir,
            )
            .await
        }
        Err(error) => Err(error),
    };
    if let Err(error) = &result {
        write_json(
            &absolute_output.path().join("failure.json"),
            &serde_json::json!({"status":"error", "error":error.to_string()}),
        )?;
    } else {
        lease.published();
    }
    result
}

/// The user configuration directory's settings database and everything SQLite or the
/// lease protocol puts beside it (`-wal`, `-shm`, `.maintenance-lock`, ...) all start
/// with this name.
#[cfg(not(windows))]
const SETTINGS_DATABASE: &str = "evorch-events.db";

/// `path` made absolute with every symlink and `..` resolved as far as it exists; the rest
/// is normalised lexically, so a path that does not exist yet still compares equal to its
/// aliases.
#[cfg(not(windows))]
fn resolve(path: &Path) -> std::io::Result<PathBuf> {
    use std::path::Component;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => resolved.push(component),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                if resolved.symlink_metadata().is_ok() {
                    resolved = resolved.canonicalize()?;
                }
            }
        }
    }
    Ok(resolved)
}

/// A benchmark never touches the settings database, so its output directory must not be
/// that database, a file beside it, or a place that contains it: a directory created there
/// would keep the next core from creating its database. The check runs before anything is
/// created.
#[cfg(not(windows))]
fn refuse_settings_database_output(
    output: &Path,
    user_config_dir: Option<&Path>,
) -> BenchmarkResult<()> {
    let Some(user_dir) = user_config_dir
        .map(Path::to_path_buf)
        .or_else(config::user_config_dir)
    else {
        return Ok(());
    };
    let user_dir = resolve(&user_dir)?;
    let output_resolved = resolve(output)?;
    let database = user_dir.join(SETTINGS_DATABASE);
    // The first name below the configuration directory decides: `evorch-events.db`,
    // `evorch-events.db-wal`, `evorch-events.db.maintenance-lock`, ... and everything under any of them.
    let in_settings_names = output_resolved
        .strip_prefix(&user_dir)
        .ok()
        .and_then(|below| below.components().next())
        .is_some_and(|first| {
            first
                .as_os_str()
                .to_string_lossy()
                .starts_with(SETTINGS_DATABASE)
        });
    if in_settings_names
        || output_resolved.starts_with(&database)
        || database.starts_with(&output_resolved)
    {
        return Err(invalid(format!(
            "benchmark output {} collides with the settings database {}; choose another directory",
            output.display(),
            database.display()
        )));
    }
    Ok(())
}

struct Inputs {
    spec: TaskSpec,
    workspace: PathBuf,
    original_files: std::collections::BTreeMap<PathBuf, Vec<u8>>,
    protected: std::collections::BTreeMap<PathBuf, Vec<u8>>,
    verifier_fixture: PathBuf,
    store: SnapshotStore,
    initial: SnapshotId,
    #[cfg(windows)]
    directories: super::windows::private::BoundDirectories,
}

fn prepare_fixture(spec: TaskSpec, output: &Path) -> BenchmarkResult<Inputs> {
    let workspace = output.join("workspace");
    copy_fixture(&spec.fixture_dir, &workspace)?;
    let original_files = file_inventory(&workspace)?;
    let protected = protected_files(&spec, &original_files)?;
    let verifier_fixture = output.join("verifier-fixture");
    copy_fixture(&workspace, &verifier_fixture)?;
    let mut store = SnapshotStore::open(&workspace, &output.join("snapshots"))?;
    #[cfg(windows)]
    let directories = super::windows::private::BoundDirectories::record(
        output,
        &spec,
        &original_files,
        &protected,
    )?;
    let initial = store.capture_all()?;
    write_json(&output.join("spec.json"), &spec)?;
    Ok(Inputs {
        spec,
        workspace,
        original_files,
        protected,
        verifier_fixture,
        store,
        initial,
        #[cfg(windows)]
        directories,
    })
}

async fn record_inner(
    lease: &mut Lease,
    inputs: Inputs,
    absolute_output: Publication,
    user_config_dir: Option<PathBuf>,
    env: Arc<dyn EnvLookup>,
    sandbox: SandboxChoice,
    model_catalog_dir: Option<PathBuf>,
) -> BenchmarkResult<Baseline> {
    let Inputs {
        spec,
        workspace,
        protected,
        original_files,
        verifier_fixture,
        store,
        initial,
        #[cfg(windows)]
            directories: _directories,
    } = inputs;
    let verification = Arc::new(VerificationContext {
        spec: spec.clone(),
        protected,
        original_files,
        fixture: verifier_fixture,
        #[cfg(windows)]
        directories: _directories.directories.clone(),
        #[cfg(not(windows))]
        sandbox,
    });
    let recorder = Arc::new(Recorder::new(absolute_output.clone(), store));
    let session = compose(
        &workspace,
        user_config_dir.clone(),
        model_catalog_dir,
        env,
        sandbox,
        Role::Orchestrator,
    )
    .await?;
    let runtime = session
        .runtime
        .clone()
        .with_benchmark_recorder(spec.target.clone(), recorder.clone())?;
    let budget = runtime::budget_tracker::BudgetSettings {
        max_tokens: ResourceLimit::Bounded(spec.budget.max_tokens),
        max_tool_calls: ResourceLimit::Bounded(spec.budget.max_tool_calls),
        max_elapsed: ResourceLimit::Bounded(Duration::from_secs(spec.budget.timeout_seconds)),
        ..Default::default()
    };
    lease.executing();
    let run = runtime.delegate_background(
        Role::Orchestrator,
        spec.root_prompt.clone(),
        RunConfig {
            budget,
            ..Default::default()
        },
    );
    let started = Instant::now();
    let (phase, error) = wait_bounded(&runtime, run, &spec, &session.token_usage).await;
    let incomplete: Vec<_> = runtime
        .list_agents()
        .into_iter()
        .filter(|agent| agent.phase != AgentRunPhase::Done)
        .collect();
    let incomplete_reason = (!incomplete.is_empty()).then(|| {
        format!(
            "baseline includes incomplete agents: {}",
            incomplete
                .iter()
                .map(|agent| format!("{} {:?}", agent.run_id, agent.phase))
                .collect::<Vec<_>>()
                .join(", ")
        )
    });
    if incomplete.iter().any(|agent| {
        matches!(
            agent.phase,
            AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting
        )
    }) {
        let _ = runtime.cancel_subtree(run);
        for agent in &incomplete {
            let _ = runtime.wait(agent.run_id).await;
        }
    }
    let events = session.finish_events().await?;
    let (phase, error) = terminal_outcome(phase, error, &events, &spec, run);
    let reason = if phase != AgentRunPhase::Done {
        Some(
            error
                .clone()
                .unwrap_or_else(|| "baseline execution did not complete".into()),
        )
    } else {
        incomplete_reason
    };
    let source = workspace.clone();
    let first = initial.clone();
    let (
        events,
        full_elapsed,
        checkpoint,
        checkpoint_snapshot,
        local,
        poisoned,
        final_snapshot,
        full_diff,
    ) = recorder
        .update(move |state, directory| {
            write_json(&directory.join("baseline-events.json"), &events)?;
            let full_elapsed = millis(started.elapsed());
            let reason = if reason.is_some() {
                reason
            } else if state
                .local
                .as_ref()
                .is_some_and(|(phase, _, _)| *phase != AgentRunPhase::Done)
                || (state.checkpoint.is_some() && state.local.is_none())
                || super::storage::present(&directory.join("poisoned.json"))?
            {
                Some("selected delegation did not complete; process teardown is not proven".into())
            } else {
                None
            };
            let (snapshot, diff) = if let Some(reason) = &reason {
                write_json(
                    &directory.join("poisoned.json"),
                    &serde_json::json!({"reason":reason}),
                )?;
                (None, String::new())
            } else {
                reject_git_metadata(&source)?;
                let final_snapshot = state.store.capture_all()?;
                let diff = state.store.diff(&first, &final_snapshot)?;
                (Some(final_snapshot), diff)
            };
            Ok((
                events,
                full_elapsed,
                state.checkpoint.take(),
                state.snapshot.take(),
                state.local.take(),
                reason,
                snapshot,
                diff,
            ))
        })
        .await?;
    let full_evaluation = if poisoned.is_none() {
        evaluate(&workspace, &verification).await?
    } else {
        skipped_evaluation()
    };
    let full = Trial {
        name: "baseline-full".into(),
        candidate: None,
        phase,
        final_text: runtime.run_result(run).ok().flatten(),
        error: error.or_else(|| {
            (checkpoint.is_none()).then(|| "selected delegation was not captured; inspect baseline-events.json for unsupported execution or missing target".into())
        }),
        diff: full_diff,
        metrics: Metrics::from_events(&events, full_elapsed),
        evaluation: full_evaluation,
    };
    let local = if let Some((local_phase, final_text, snapshot)) = local {
        let local_run = checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.origin_run_id);
        let local_error = if local_phase != AgentRunPhase::Done {
            local_run.and_then(|run| terminal_outcome(local_phase, None, &events, &spec, run).1)
        } else {
            None
        };
        let (diff, evaluation) = if poisoned.is_none() {
            if let (Some(snapshot), Some(before), Some(final_snapshot)) =
                (snapshot, checkpoint_snapshot.clone(), final_snapshot)
            {
                let diff = recorder
                    .update(move |state, _| {
                        let diff = state.store.diff(&before, &snapshot)?;
                        state.store.restore_all(&snapshot)?;
                        Ok(diff)
                    })
                    .await?;
                let evaluation = evaluate(&workspace, &verification).await?;
                recorder
                    .update(move |state, _| {
                        state.store.restore_all(&final_snapshot)?;
                        Ok(())
                    })
                    .await?;
                (diff, evaluation)
            } else {
                (String::new(), skipped_evaluation())
            }
        } else {
            (String::new(), skipped_evaluation())
        };
        Some(Trial {
            name: "baseline-local".into(),
            candidate: None,
            phase: local_phase,
            final_text,
            error: local_error,
            diff,
            metrics: local_metrics(&events, local_run),
            evaluation,
        })
    } else {
        None
    };
    let VerificationContext {
        protected,
        original_files,
        ..
    } = Arc::into_inner(verification).ok_or_else(|| invalid("verifier still active"))?;
    let baseline = Baseline {
        version: 1,
        spec,
        workspace,
        user_config_dir,
        initial_snapshot: initial.as_str().into(),
        checkpoint_snapshot: checkpoint_snapshot.map(|id| id.as_str().into()),
        checkpoint,
        local,
        full,
        protected,
        original_files,
        poisoned,
    };
    absolute_output
        .blocking(move |output| {
            write_json(&output.join("baseline.json"), &baseline)?;
            super::report::save_report(output)?;
            Ok(baseline)
        })
        .await
}
