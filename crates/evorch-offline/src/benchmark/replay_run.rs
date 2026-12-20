use super::engine::{Lease, compose, local_metrics, terminal_outcome, wait_bounded};
use super::storage::{
    Baseline, Evaluation, MetadataReader, Metrics, Publication, Trial, present,
    reject_git_metadata, skipped_evaluation, write_json,
};
use super::verifier::{VerificationContext, evaluate};
use super::{BenchmarkResult, invalid};
use crate::headless::SandboxChoice;
use event_bus::AgentRunPhase;
use routing::EnvLookup;
use runtime::ModelPreference;
use runtime::snapshot::{SnapshotId, SnapshotStore};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub async fn replay(
    directory: &Path,
    trial_name: &str,
    candidate: ModelPreference,
    user_config_dir: Option<PathBuf>,
    env: Arc<dyn EnvLookup>,
    sandbox: SandboxChoice,
    model_catalog_dir: Option<PathBuf>,
) -> BenchmarkResult<Trial> {
    if !super::spec::valid_trial(trial_name) {
        return Err(invalid("invalid trial name"));
    }
    let directory = directory.to_owned();
    let (output, lease, mut baseline) =
        tokio::task::spawn_blocking(move || -> BenchmarkResult<_> {
            #[cfg(windows)]
            let output = Publication::new(super::windows::private::directory(&directory)?);
            #[cfg(not(windows))]
            let output = Publication::new(directory.canonicalize()?);
            let directory = output.path();
            let lease = Lease::acquire(directory)?;
            let baseline: Baseline =
                MetadataReader::new().json(&directory.join("baseline.json"))?;
            Ok((output, lease, baseline))
        })
        .await??;
    let directory = output.path();
    if baseline.poisoned.is_some() || present(&directory.join("poisoned.json"))? {
        return Err(invalid(
            "benchmark record is poisoned; create a new record instead of reusing the workspace",
        ));
    }
    baseline.spec.validate()?;
    if baseline.version != 1
        || baseline.workspace.as_os_str() != directory.join("workspace").as_os_str()
    {
        return Err(invalid(
            "record moved or workspace replaced; absolute checkpoint paths must stay fixed",
        ));
    }
    let checkpoint = baseline
        .checkpoint
        .clone()
        .ok_or_else(|| invalid("baseline did not capture the selected delegation"))?;
    if checkpoint.version != 1
        || checkpoint.workspace_root.as_os_str() != baseline.workspace.as_os_str()
        || checkpoint.role != baseline.spec.target.role
        || checkpoint.category != baseline.spec.target.category
        || checkpoint.messages.is_empty()
    {
        return Err(invalid("record and checkpoint do not match"));
    }
    #[cfg(not(windows))]
    if baseline.workspace.canonicalize()? != baseline.workspace {
        return Err(invalid("benchmark workspace replaced"));
    }
    let before = SnapshotId::from_hex(
        baseline
            .checkpoint_snapshot
            .clone()
            .ok_or_else(|| invalid("missing checkpoint snapshot"))?,
    )?;
    #[cfg(windows)]
    let (pins, lease) = {
        let (bound, verified, held) = output
            .blocking(move |root| {
                let pins = super::windows::private::Replay::prepare(
                    root,
                    &baseline,
                    user_config_dir.as_deref(),
                    model_catalog_dir.as_deref(),
                )?;
                Ok((pins, baseline, lease))
            })
            .await?;
        baseline = verified;
        (bound, held)
    };
    #[cfg(windows)]
    let (user_config_dir, model_catalog_dir) = (Some(pins.host.user()), Some(pins.host.cache()));
    #[cfg(not(windows))]
    let pins = ();
    let target = baseline.workspace.clone();
    let name = trial_name.to_owned();
    // Keep the lease and store owned by the worker through the restore,
    // even when the caller drops this future before the first agent.
    let (_pins, mut lease, mut store, before, trial_dir, candidate) = output
        .blocking(move |root| {
            reject_git_metadata(&target)?;
            let mut store = SnapshotStore::open(&target, &root.join("snapshots"))?;
            #[cfg(windows)]
            let trial = Publication::new(super::windows::private::trial(root, &name)?);
            #[cfg(not(windows))]
            let trial = {
                let trials = root.join("trials");
                std::fs::create_dir_all(&trials)?;
                let trial_dir = trials.join(&name);
                std::fs::create_dir(&trial_dir)?;
                Publication::new(trial_dir)
            };
            write_json(&trial.path().join("candidate.json"), &candidate)?;
            store.restore_all(&before)?;
            Ok((pins, lease, store, before, trial, candidate))
        })
        .await?;
    let mut runtime_started = false;
    let mut retired = false;
    let mut candidate_metrics = Metrics::default();
    let attempt = async {
        let session = compose(
            &baseline.workspace,
            user_config_dir.or(baseline.user_config_dir.clone()),
            model_catalog_dir,
            env,
            sandbox,
        )
        .await?;
        lease.executing();
        let run = session.runtime.replay_benchmark(
            checkpoint,
            baseline.workspace.clone(),
            candidate.clone(),
        )?;
        runtime_started = true;
        let (phase, error) =
            wait_bounded(&session.runtime, run, &baseline.spec, &session.token_usage).await;
        let final_text = session.runtime.run_result(run).ok().flatten();
        let events = session.finish_events().await?;
        retired = true;
        let (phase, error) = terminal_outcome(phase, error, &events, &baseline.spec, run);
        candidate_metrics = local_metrics(&events, Some(run));
        let workspace = baseline.workspace.clone();
        let diff = trial_dir
            .blocking(move |dir| {
                write_json(&dir.join("events.json"), &events)?;
                if phase != AgentRunPhase::Done {
                    return Ok(String::new());
                }
                reject_git_metadata(&workspace)?;
                let after = store.capture_all()?;
                Ok(store.diff(&before, &after)?)
            })
            .await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(Trial {
            name: trial_name.into(),
            candidate: Some(candidate.clone()),
            phase,
            final_text,
            error,
            diff,
            metrics: candidate_metrics.clone(),
            evaluation: skipped_evaluation(),
        })
    }
    .await;
    // An unconfirmed teardown cannot turn into a published trial.
    // Keep active.lock even if the caller loses the error report.
    if runtime_started && !retired {
        return Err(attempt
            .err()
            .unwrap_or_else(|| invalid("candidate process teardown not proven")));
    }
    let mut trial = attempt.unwrap_or_else(|error| Trial {
        name: trial_name.into(),
        candidate: Some(candidate),
        phase: AgentRunPhase::Error,
        final_text: None,
        error: Some(error.to_string()),
        diff: String::new(),
        metrics: candidate_metrics,
        evaluation: Evaluation {
            passed: false,
            output: "execution failed before verification".into(),
            verifier_tampered: vec![],
            unexpected_changes: vec![],
        },
    });
    if trial.phase == AgentRunPhase::Done {
        let verification = Arc::new(VerificationContext {
            spec: baseline.spec,
            protected: baseline.protected,
            original_files: baseline.original_files,
            fixture: directory.join("verifier-fixture"),
            #[cfg(windows)]
            directories: _pins.bound.directories.clone(),
            #[cfg(not(windows))]
            sandbox,
        });
        trial.evaluation = evaluate(&baseline.workspace, &verification).await?;
    } else if runtime_started {
        let reason = trial
            .error
            .clone()
            .unwrap_or_else(|| "candidate did not complete; process teardown is not proven".into());
        output
            .blocking(move |root| {
                write_json(
                    &root.join("poisoned.json"),
                    &serde_json::json!({"reason":reason}),
                )?;
                baseline.poisoned = Some(reason);
                write_json(&root.join("baseline.json"), &baseline)
            })
            .await?;
    }
    output
        .blocking(move |root| {
            write_json(&trial_dir.path().join("trial.json"), &trial)?;
            super::report::save_report(root)?;
            lease.published();
            Ok(trial)
        })
        .await
}
