//! git_diff ツールの実装。
//!
//! Both backends compare the index with the worktree in a registered
//! process. Windows can detect a missing repository before process creation.

use std::sync::{Arc, RwLock};

use sandbox::{Sandbox, SpawnLedger, exec::ProcessSpec, owned::PipeChild};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::error::ToolError;
use crate::result::ToolResult;
use crate::tool::{Permissions, Tool, ToolExecutionMode};

/// Git の差分を取得するツール。
#[derive(Clone)]
pub struct GitDiff {
    sandbox: Arc<dyn Sandbox>,
    ledger: Arc<RwLock<Option<SpawnLedger>>>,
}

impl GitDiff {
    /// 指定したサンドボックスで git を実行する差分ツールを生成する。
    pub fn new(sandbox: Arc<dyn Sandbox>) -> Self {
        Self {
            sandbox,
            ledger: Arc::default(),
        }
    }

    /// Registers every `git` this tool starts in the core's ledger.
    #[must_use]
    pub fn with_spawn_ledger(self, ledger: SpawnLedger) -> Self {
        self.set_ledger(ledger);
        self
    }

    fn set_ledger(&self, ledger: SpawnLedger) {
        *self
            .ledger
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ledger);
    }
}

#[async_trait::async_trait]
impl Tool for GitDiff {
    fn name(&self) -> &'static str {
        "git_diff"
    }

    fn description(&self) -> &str {
        "Show unstaged Git changes in a working directory, optionally limited to a path."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "cwd": { "type": "string", "default": "." },
                "path": { "type": "string" }
            },
            "required": [],
            "additionalProperties": false
        })
    }

    fn permissions(&self) -> Permissions {
        Permissions {
            fs_read: true,
            fs_write: false,
            process_spawn: true,
            network: false,
        }
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Shared
    }

    fn set_spawn_ledger(&self, ledger: SpawnLedger) {
        self.set_ledger(ledger);
    }

    async fn execute(&self, args: serde_json::Value) -> Result<ToolResult, ToolError> {
        // 引数の型検証は wave 3 の ToolExecutor が担うため、ここでは生の値から
        // 文字列のみを取り出す。欠落や非文字列は既定値 / 未指定として扱う。
        let cwd = args
            .get("cwd")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(".");
        // 空文字・空白のみの path は未指定として扱う。モデルは省略の代わりに
        // `path: ""` を送りがちで、`git diff -- ""` は失敗するため。
        let path = args
            .get("path")
            .and_then(serde_json::Value::as_str)
            .filter(|path| !path.trim().is_empty());

        let launch = self
            .sandbox
            .prepare_process(ProcessSpec::GitDiff {
                cwd: cwd.into(),
                path: path.map(str::to_owned),
            })
            .map_err(|error| ToolError::SandboxUnavailable {
                detail: error.to_string(),
            })?;

        let program = launch.program().to_owned();
        let spawn_failed = |error| ToolError::spawn_failed(&program, error);
        let ledger = self
            .ledger
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        #[cfg(windows)]
        let spawn_failed = |error: std::io::Error| {
            if error
                .get_ref()
                .is_some_and(|e| e.is::<windows_security::appcontainer::NotRepository>())
            {
                ToolError::NotAGitRepository {
                    path: cwd.to_owned(),
                }
            } else {
                spawn_failed(error)
            }
        };
        #[cfg(unix)]
        let mut child = launch.spawn(ledger).await.map_err(spawn_failed)?;
        #[cfg(unix)]
        let (status, stdout, stderr) = collect(&mut child).await.map_err(spawn_failed)?;

        #[cfg(windows)]
        let (status, stdout, stderr) = {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
            let (_keep, cancel) = tokio::sync::watch::channel(false);
            let mut child = launch
                .spawn_until(ledger, &cancel, deadline)
                .await
                .map_err(spawn_failed)?;
            collect_until(&mut child, deadline)
                .await
                .map_err(spawn_failed)?
        };

        let stdout = String::from_utf8_lossy(&stdout);
        let stderr = String::from_utf8_lossy(&stderr);

        // リポジトリ外での実行は git のバージョンでメッセージが異なる
        // （古: "fatal: not a git repository" / 新: "warning: Not a git repository.
        // Use --no-index ..."）。大文字小文字を無視して文言で判定する。
        if !status.success() && stderr.to_ascii_lowercase().contains("not a git repository") {
            return Err(ToolError::NotAGitRepository {
                path: cwd.to_string(),
            });
        }
        if !status.success() {
            return Err(ToolError::Io {
                detail: format!("git diff が {status} で失敗しました: {}", stderr.trim()),
            });
        }
        Ok(ToolResult::success(stdout))
    }
}

type Output = (std::process::ExitStatus, Vec<u8>, Vec<u8>);

async fn collect(child: &mut PipeChild) -> std::io::Result<Output> {
    let (stdout, stderr) = (child.take_stdout(), child.take_stderr());
    // Waiting kills helpers holding the output pipes before reporting exit.
    tokio::try_join!(child.wait(), read_all(stdout), read_all(stderr))
}

#[cfg(windows)]
async fn collect_until(
    child: &mut PipeChild,
    deadline: tokio::time::Instant,
) -> std::io::Result<Output> {
    let failure = match tokio::time::timeout_at(deadline, collect(child)).await {
        Ok(Ok(output)) => return Ok(output),
        Ok(Err(error)) => error,
        Err(_) => std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "Windows Git worker exceeded its deadline",
        ),
    };
    // Never expose a partial patch. A missing retirement proof takes
    // precedence over a timeout or a stream read error.
    child.kill_and_wait().await?;
    Err(failure)
}

async fn read_all(pipe: Option<impl AsyncRead + Unpin>) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut bytes).await?;
    }
    Ok(bytes)
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn an_expired_git_budget_never_publishes_partial_output_or_leaves_a_job() {
    use sandbox::{
        SandboxConfig,
        exec::{ShellLaunch, ShellSpec},
        platform,
    };
    use tokio::time::Instant;
    let root = tempfile::tempdir().unwrap();
    let ledger = SpawnLedger::new();
    let sandbox = platform::detect_owned(SandboxConfig::new(root.path().into()), &ledger).unwrap();
    let (_keep, cancel) = tokio::sync::watch::channel(false);
    let launch = sandbox
        .prepare_process(ProcessSpec::GitDiff {
            cwd: ".".into(),
            path: None,
        })
        .unwrap();
    let expired = launch
        .spawn_until(Some(ledger.clone()), &cancel, Instant::now())
        .await;
    assert!(matches!(expired,Err(error) if error.kind()==std::io::ErrorKind::TimedOut));
    assert_eq!(ledger.child_stats().registered, 0);

    // Deterministic blocked input uses the same pipe owner as the Git worker.
    let ShellLaunch::Isolated(script) = sandbox
        .prepare_shell(ShellSpec {
            script: "echo partial&&set /p wait=".into(),
            interactive: false,
            cwd: None,
            extra_env: vec![],
        })
        .unwrap()
    else {
        panic!("expected an isolated command")
    };
    let mut child = PipeChild::Isolated(
        script
            .spawn(Some(&ledger), cancel, None, false)
            .await
            .unwrap(),
    );
    let error = collect_until(&mut child, Instant::now()).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    ledger.close_fence();
    ledger.join_workers().await.unwrap();
    assert_eq!(child.group().id(), None);
    assert_eq!(ledger.child_stats().reaped, 1);
    assert_eq!(ledger.child_stats().unconfirmed, 0);
}
