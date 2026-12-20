use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use event_bus::EventBus;
use sandbox::SpawnLedger;
use tools::{ToolExecutionContext, ToolExecutor, ToolResult};

use super::storage::{Evaluation, file_inventory, tampered_files};
use super::{BenchmarkResult, TaskSpec, invalid};
#[cfg(not(windows))]
use crate::headless::SandboxChoice;

pub(super) struct VerificationContext {
    pub spec: TaskSpec,
    pub protected: BTreeMap<PathBuf, Vec<u8>>,
    pub original_files: BTreeMap<PathBuf, Vec<u8>>,
    pub fixture: PathBuf,
    #[cfg(windows)]
    pub directories: BTreeSet<PathBuf>,
    #[cfg(not(windows))]
    pub sandbox: SandboxChoice,
}

struct Job {
    directory: tempfile::TempDir,
    workspace: PathBuf,
    parent: PathBuf,
    executor: ToolExecutor,
    ledger: SpawnLedger,
    args: serde_json::Value,
}

enum Prepared {
    Rejected(Evaluation),
    Ready(Box<Job>),
}

fn failure(error: impl std::fmt::Display) -> Evaluation {
    Evaluation {
        passed: false,
        output: error.to_string(),
        verifier_tampered: vec![],
        unexpected_changes: vec![],
    }
}

/// Ordinary verification errors belong in the trial. Unconfirmed teardown
/// must instead leave the record interrupted, with its lease and cwd intact.
pub(super) async fn evaluate(
    workspace: &Path,
    context: &Arc<VerificationContext>,
) -> BenchmarkResult<Evaluation> {
    let workspace = workspace.to_owned();
    let context = context.clone();
    let prepared = tokio::task::spawn_blocking(move || prepare(&workspace, &context)).await?;
    let mut job = match prepared {
        Ok(Prepared::Ready(job)) => job,
        Ok(Prepared::Rejected(rejection)) => return Ok(rejection),
        Err(error) => return Ok(failure(error)),
    };
    let ctx = ToolExecutionContext {
        run_id: "benchmark-verifier".into(),
        shell_wait_policy: tools::executor::ShellWaitPolicy::UntilTerminal,
        ..Default::default()
    };
    // From the first possible dispatch to the last reaped process, even
    // cancellation of this future must not remove the workspace.
    job.directory.disable_cleanup(true);
    let result = job
        .executor
        .execute(&ctx, "shell", "benchmark-verifier", job.args.take())
        .await;
    let drained = job.executor.drain_shell_jobs(&ctx.run_id).await;
    super::engine::finish_children(job.ledger.clone()).await?;
    drained?;
    tokio::task::spawn_blocking(move || {
        let Job {
            directory,
            workspace,
            parent,
            executor,
            ..
        } = *job;
        drop(executor);
        let evaluation = match result {
            Ok(result) => report(&workspace, &parent, result).unwrap_or_else(failure),
            Err(error) => failure(error),
        };
        directory.close()?;
        Ok(evaluation)
    })
    .await?
}

fn prepare(workspace: &Path, context: &VerificationContext) -> BenchmarkResult<Prepared> {
    let inventory = file_inventory(workspace);
    let tampered = match &inventory {
        Ok(current) => tampered_files(&context.protected, current),
        // Preserve the evidence when an escaping symlink or other
        // unsupported object prevents a complete inventory.
        #[cfg(unix)]
        Err(_) => context
            .protected
            .iter()
            .filter_map(|(path, bytes)| {
                let full = workspace.join(path);
                let safe = full.canonicalize().is_ok_and(|p| p.starts_with(workspace));
                (!safe || std::fs::read(full).ok().as_ref() != Some(bytes)).then(|| path.clone())
            })
            .collect(),
        #[cfg(not(unix))]
        Err(_) => vec![],
    };
    if !tampered.is_empty() {
        return Ok(Prepared::Rejected(Evaluation {
            verifier_tampered: tampered,
            ..failure("trusted verifier files changed; verification rejected")
        }));
    }
    let current = inventory?;
    let paths: BTreeSet<_> = current
        .keys()
        .chain(context.original_files.keys())
        .collect();
    let unexpected: Vec<_> = paths
        .into_iter()
        .filter(|path| {
            current.get(*path) != context.original_files.get(*path)
                && !context.spec.verifier.allowed_changed_paths.contains(path)
        })
        .cloned()
        .collect();
    if !unexpected.is_empty() {
        return Ok(Prepared::Rejected(Evaluation {
            unexpected_changes: unexpected,
            ..failure("changes outside allowed implementation artifacts; verification rejected")
        }));
    }
    // Candidate build caches and artifacts never enter verification. Import only
    // explicit output files into an untouched copy of the original harness.
    let parent = context
        .fixture
        .parent()
        .ok_or_else(|| invalid("verifier fixture has no parent"))?;
    #[cfg(windows)]
    let _pin = super::windows::private::directory(parent)?;
    let directory = tempfile::tempdir_in(parent)?;
    let workspace = directory.path().join("workspace");
    let ledger = SpawnLedger::new();
    #[cfg(windows)]
    let (sandbox, command) = {
        let plan = super::windows::projection::materialize(
            &workspace,
            &context.spec,
            &context.original_files,
            &context.directories,
            &context.protected,
            &current,
        )?;
        let command = plan.command().to_owned();
        let sandbox =
            sandbox::platform::detect_benchmark_verifier(workspace.clone(), &ledger, plan)?;
        (sandbox, command)
    };
    #[cfg(not(windows))]
    let (sandbox, command) = prepare_script(&workspace, context, &current)?;
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(32)),
        sandbox,
        Some(workspace.clone()),
    )
    .with_spawn_ledger(ledger.clone());
    executor.deny_host_access();
    executor.set_workspace_boundary(workspace.clone())?;
    let args = serde_json::json!({
        "command": command,
        "cwd": workspace,
        "timeout_ms": context.spec.budget.timeout_seconds.saturating_mul(1000),
    });
    Ok(Prepared::Ready(Box::new(Job {
        directory,
        workspace,
        parent: parent.to_owned(),
        executor,
        ledger,
        args,
    })))
}

#[cfg(not(windows))]
fn prepare_script(
    workspace: &Path,
    context: &VerificationContext,
    current: &BTreeMap<PathBuf, Vec<u8>>,
) -> BenchmarkResult<(Arc<dyn sandbox::Sandbox>, String)> {
    use sandbox::{BwrapSandbox, DirectSandbox, SandboxConfig};
    super::storage::copy_fixture(&context.fixture, workspace)?;
    for path in &context.spec.verifier.allowed_changed_paths {
        let target = workspace.join(path);
        if let Some(bytes) = current.get(path) {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(target, bytes)?;
        } else if target.is_file() {
            std::fs::remove_file(target)?;
        }
    }
    let sandbox: Arc<dyn sandbox::Sandbox> = match context.sandbox {
        SandboxChoice::Production => Arc::new(BwrapSandbox::detect(
            SandboxConfig::new(workspace.to_owned())
                .isolate_processes()
                .allow_network(false),
        )?),
        SandboxChoice::DirectUnchecked => Arc::new(DirectSandbox::new_unchecked()),
    };
    let command = std::iter::once(&context.spec.verifier.program)
        .chain(context.spec.verifier.args.iter())
        .map(|arg| format!("'{}'", arg.replace('\'', "'\\''")))
        .collect::<Vec<_>>()
        .join(" ");
    Ok((sandbox, command))
}

fn report(workspace: &Path, parent: &Path, mut result: ToolResult) -> BenchmarkResult<Evaluation> {
    if result
        .detail
        .as_ref()
        .and_then(|d| d["shell_job"]["status"].as_str())
        == Some("running")
    {
        return Err(invalid("verifier shell violated UntilTerminal contract"));
    }
    if let Some(path) = result
        .detail
        .as_ref()
        .and_then(|detail| detail["output_artifact"]["path"].as_str())
    {
        #[cfg(windows)]
        let saved_path =
            super::windows::private::save_artifact(parent, workspace, Path::new(path))?;
        #[cfg(not(windows))]
        let saved_path = save_artifact(parent, workspace, Path::new(path))?;
        // No model has received this independent verifier result. Publish its
        // durable reference once; later reports keep that reference unchanged.
        result.content = result.content.replace(path, &saved_path.to_string_lossy());
    }
    Ok(Evaluation {
        passed: !result.is_error,
        output: result.content,
        verifier_tampered: vec![],
        unexpected_changes: vec![],
    })
}

#[cfg(not(windows))]
fn save_artifact(parent: &Path, workspace: &Path, path: &Path) -> BenchmarkResult<PathBuf> {
    let source = path.canonicalize()?;
    if !source.starts_with(workspace) {
        return Err(invalid("verifier artifact escaped its private workspace"));
    }
    let artifacts = parent.join("verifier-artifacts");
    std::fs::create_dir_all(&artifacts)?;
    let saved = tempfile::Builder::new()
        .prefix("verifier-")
        .suffix(".log")
        .tempfile_in(artifacts)?;
    std::fs::copy(&source, saved.path())?;
    Ok(saved.keep()?.1)
}
#[cfg(all(test, unix))]
mod auto_yield_contract_tests {
    use super::*;
    use std::future::Future;
    use std::task::Poll;
    use std::time::Duration;

    #[tokio::test]
    async fn escaping_verifier_symlink_preserves_tamper_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path().join("workspace");
        std::fs::create_dir(&work).unwrap();
        let outside = temp.path().join("outside");
        std::fs::write(&outside, "trusted").unwrap();
        std::os::unix::fs::symlink(&outside, work.join("verify")).unwrap();
        let protected = BTreeMap::from([(PathBuf::from("verify"), b"trusted".to_vec())]);
        let spec: TaskSpec = serde_json::from_value(serde_json::json!({
            "fixture_dir": work, "root_prompt": "verify",
            "target": {"role": "worker", "category": null, "occurrence": 1},
            "verifier": {"program":"verify","protected_paths":["verify"]},
            "budget": {"max_tokens":1,"max_tool_calls":1,"timeout_seconds":1}
        }))
        .unwrap();
        let evaluation = evaluate(
            &work,
            &Arc::new(VerificationContext {
                spec,
                protected: protected.clone(),
                original_files: protected,
                fixture: work.clone(),
                sandbox: SandboxChoice::Production,
            }),
        )
        .await
        .unwrap();
        assert!(!evaluation.passed);
        assert_eq!(evaluation.verifier_tampered, [Path::new("verify")]);
    }

    #[tokio::test(start_paused = true)]
    async fn evaluator_waits_past_ten_seconds_then_rejects_exit_seven() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = directory.path().join("fixture");
        std::fs::create_dir(&fixture).unwrap();
        let started = directory.path().join("started");
        let release = directory.path().join("release");
        std::fs::write(
            fixture.join("verify.sh"),
            format!(
                "echo started > '{}'; while ! test -e '{}'; do sleep 0.01; done; exit 7",
                started.display(),
                release.display(),
            ),
        )
        .unwrap();
        let original = file_inventory(&fixture).unwrap();
        let spec: TaskSpec = serde_json::from_value(serde_json::json!({
            "fixture_dir":fixture, "root_prompt":"verify", "target":{"role":"worker","category":null,"occurrence":1},
            "verifier":{"program":"sh","args":["verify.sh"],"protected_paths":["verify.sh"],"allowed_changed_paths":[]},
            "budget":{"max_tokens":1000,"max_tool_calls":10,"timeout_seconds":60}
        })).unwrap();
        let context = Arc::new(VerificationContext {
            spec,
            protected: original.clone(),
            original_files: original,
            fixture: fixture.clone(),
            sandbox: SandboxChoice::DirectUnchecked,
        });
        let mut evaluating = std::pin::pin!(evaluate(&fixture, &context));
        for _ in 0..2000 {
            std::future::poll_fn(|cx| {
                assert!(evaluating.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            tokio::task::yield_now().await;
            if started.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(started.exists());
        tokio::time::advance(Duration::from_secs(20)).await;
        std::future::poll_fn(|cx| {
            assert!(evaluating.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        std::fs::write(release, "").unwrap();
        tokio::time::resume();
        let evaluation = evaluating.await.unwrap();
        assert!(!evaluation.passed);
        assert!(evaluation.output.starts_with("exit_code: 7\n"));
    }
}
