#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(windows)]
#[path = "shell_escalation_windows.rs"]
mod windows;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use event_bus::EventBus;
#[cfg(unix)]
use sandbox::DirectSandbox;
use sandbox::{CommandSpec, Sandbox, SandboxError, WrappedCommand};
use serde_json::{Value, json};
use tools::tools::shell_escalation::{
    DENIAL_GUIDANCE, EscalationDecision, PinHost, PinnedDecision, PinnedEnv, PinnedLaunch,
    ShellAccess, ShellEscalationGate, ShellExecutionContext,
};
use tools::{ToolExecutionContext, ToolExecutor, ToolResult};

#[derive(Default)]
struct ProbeSandbox(Mutex<Vec<CommandSpec>>, Option<PathBuf>);

impl Sandbox for ProbeSandbox {
    #[cfg(windows)]
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        self.0.lock().unwrap().push(spec.clone());
        windows::wrap(spec, self.1.as_deref())
    }

    #[cfg(unix)]
    fn wrap(&self, mut spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        if let Some(bin) = &self.1 {
            // Only the fixture directory is searched, so these tests can never
            // fall back to an installed gh or its authentication/network access.
            spec.program = bin.join("sh").to_string_lossy().into_owned();
            spec.extra_env
                .push(("PATH".into(), bin.to_string_lossy().into_owned()));
        }
        self.0.lock().expect("probe lock").push(spec.clone());
        DirectSandbox::new_unchecked().wrap(spec)
    }
}

struct FakeGh(tempfile::TempDir);

impl FakeGh {
    #[cfg(windows)]
    fn new() -> Self {
        let temp = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
        let fake = Self(temp);
        windows_security::create_private(&fake.bin()).unwrap();
        fake
    }

    fn bin(&self) -> PathBuf {
        #[cfg(unix)]
        return self.0.path().to_owned();
        #[cfg(windows)]
        self.0.path().join("private")
    }

    #[cfg(unix)]
    fn new() -> Self {
        // Nix sandboxes do not provide /bin/sh; resolve the actual executable
        // before restricting PATH to this fixture's gh and sh.
        let search_path = std::env::var_os("PATH").expect("shell search path");
        let shell = std::env::split_paths(&search_path)
            .filter_map(|dir| std::fs::canonicalize(dir.join("sh")).ok())
            .find(|path| {
                path.metadata().is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                })
            })
            .expect("executable sh in PATH");
        let dir = tempfile::tempdir().expect("fake gh directory");
        let gh = dir.path().join("gh");
        std::fs::write(
            &gh,
            format!(
                "#!{}\nprintf '%s\\n' \"$@\" > \"$0.called\"\nprintf 'merge executed\\n'\n",
                shell.display()
            ),
        )
        .expect("fake gh script");
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700))
            .expect("executable fake gh");
        std::os::unix::fs::symlink(shell, dir.path().join("sh"))
            .expect("fixture shell interpreter");
        Self(dir)
    }

    fn fixture(&self, reason: Option<&str>) -> Fixture {
        Fixture::with_bin(reason, Some(&self.bin()))
    }

    fn invocation(&self) -> PathBuf {
        self.bin().join("gh.called")
    }
}

#[derive(Default)]
struct Gate {
    reason: Option<String>,
    calls: Mutex<Vec<(ToolExecutionContext, String, String)>>,
    cwd_calls: Mutex<Vec<Option<std::path::PathBuf>>>,
    scopes: Mutex<Vec<ShellAccess>>,
}

#[async_trait]
impl ShellEscalationGate for Gate {
    async fn decide(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
    ) -> EscalationDecision {
        self.calls.lock().expect("gate lock").push((
            ctx.clone(),
            command.to_owned(),
            justification.to_owned(),
        ));
        match &self.reason {
            Some(reason) => EscalationDecision::Deny {
                reason: reason.clone(),
            },
            None => EscalationDecision::Approve,
        }
    }

    async fn decide_with_cwd(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
        cwd: Option<&std::path::Path>,
    ) -> EscalationDecision {
        self.cwd_calls
            .lock()
            .expect("gate lock")
            .push(cwd.map(std::path::Path::to_path_buf));
        self.decide(ctx, command, justification).await
    }

    async fn decide_scoped_with_cwd(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
        cwd: Option<&std::path::Path>,
        access: ShellAccess,
    ) -> EscalationDecision {
        self.scopes.lock().expect("gate lock").push(access);
        self.decide_with_cwd(ctx, command, justification, cwd).await
    }
}

struct NetworkSandbox {
    isolated: Arc<ProbeSandbox>,
    network: Arc<ProbeSandbox>,
}

impl Sandbox for NetworkSandbox {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        self.isolated.wrap(spec)
    }

    fn with_network_access(&self) -> Result<Arc<dyn Sandbox>, SandboxError> {
        Ok(self.network.clone())
    }
}

struct Fixture {
    executor: ToolExecutor,
    default: Arc<ProbeSandbox>,
    unsandboxed: Arc<ProbeSandbox>,
    gate: Arc<Gate>,
}

impl Fixture {
    fn new(reason: Option<&str>) -> Self {
        Self::with_bin(reason, None)
    }

    fn with_bin(reason: Option<&str>, bin: Option<&Path>) -> Self {
        super::isolate_shell_state();
        let default = Arc::new(ProbeSandbox(Mutex::default(), bin.map(Path::to_path_buf)));
        let unsandboxed = Arc::new(ProbeSandbox(Mutex::default(), bin.map(Path::to_path_buf)));
        let gate = Arc::new(Gate {
            reason: reason.map(str::to_owned),
            ..Gate::default()
        });
        let executor =
            ToolExecutor::with_standard_tools(Arc::new(EventBus::new(16)), default.clone());
        executor.set_shell_escalation(gate.clone(), unsandboxed.clone());
        Self {
            executor,
            default,
            unsandboxed,
            gate,
        }
    }

    async fn execute(&self, args: Value) -> ToolResult {
        self.executor
            .execute(
                &ToolExecutionContext {
                    run_id: "run-escalation".into(),
                    thread_id: Some("thread-escalation".into()),
                    call_id: None,
                    ..Default::default()
                },
                "shell",
                "call-escalation",
                args,
            )
            .await
            .expect("tool result")
    }

    fn assert_wraps(&self, default: usize, unsandboxed: usize) {
        assert_eq!(self.default.0.lock().expect("probe lock").len(), default);
        assert_eq!(
            self.unsandboxed.0.lock().expect("probe lock").len(),
            unsandboxed
        );
    }
}

// Given: an approving gate / When: justification is absent or blank / Then: no review or wrap occurs.
#[tokio::test]
async fn reviewed_call_errors_before_any_review_when_justification_is_absent_or_blank() {
    for access in ["network", "unsandboxed"] {
        for justification in [None, Some(""), Some(" \t\n")] {
            let fake = FakeGh::new();
            let fixture = fake.fixture(None);
            let mut args = json!({"command": "gh pr merge 123", "sandbox_access": access});
            if let Some(justification) = justification {
                args["justification"] = json!(justification);
            }
            let result = fixture.execute(args).await;
            assert!(result.is_error);
            assert_eq!(
                result.content,
                "shell escalation denied: justification is required"
            );
            assert!(fixture.gate.calls.lock().expect("gate lock").is_empty());
            fixture.assert_wraps(0, 0);
            assert!(!fake.invocation().exists());
        }
    }
}

// Given: a merge request / When: review approves / Then: fake gh runs with the reviewed arguments.
#[tokio::test]
async fn approved_merge_reaches_review_and_runs_only_in_the_selected_sandbox() {
    let sha = "a".repeat(40);
    let command = format!("gh pr merge 123 --repo owner/repo --squash --match-head-commit {sha}");
    for interactive in [false, true] {
        // Only the Unix fixture also supplies a second shell interpreter.
        for &wrapped in if cfg!(unix) {
            &[false, true][..]
        } else {
            &[false][..]
        } {
            let fake = FakeGh::new();
            let fixture = fake.fixture(None);
            let mut args = json!({
                "command": command,
                "sandbox_access": "unsandboxed",
                "justification": "User requested merging this PR after CI passed",
                "interactive": interactive
            });
            if wrapped {
                args["command"] = json!("sh");
                args["args"] = json!(["-c", format!("'{command}'")]);
            }
            let result = fixture.execute(args).await;
            assert!(!result.is_error, "{}", result.content);
            assert_eq!(
                std::fs::read_to_string(fake.invocation()).expect("fake gh executed"),
                format!(
                    "pr\nmerge\n123\n--repo\nowner/repo\n--squash\n--match-head-commit\n{sha}\n"
                )
            );
            fixture.assert_wraps(0, 1);
            let calls = fixture.gate.calls.lock().expect("gate lock");
            assert_eq!(calls.len(), 1);
            assert_eq!(
                calls[0].0,
                ToolExecutionContext {
                    run_id: "run-escalation".into(),
                    thread_id: Some("thread-escalation".into()),
                    call_id: Some("call-escalation".into()),
                    ..Default::default()
                }
            );
            let reviewed_command = if wrapped {
                format!("sh -c '{}'", command)
            } else {
                command.clone()
            };
            #[cfg(windows)]
            let reviewed_command = windows::reviewed(&reviewed_command, interactive);
            assert_eq!(calls[0].1, reviewed_command);
            #[cfg(windows)]
            assert_eq!(
                fixture.unsandboxed.0.lock().unwrap()[0].args.last(),
                Some(&reviewed_command)
            );
            assert_eq!(calls[0].2, "User requested merging this PR after CI passed");
            assert_eq!(
                *fixture.gate.scopes.lock().expect("gate lock"),
                vec![ShellAccess::Host]
            );
        }
    }
}

// Given: a merge request / When: review denies / Then: neither sandbox nor fake gh executes.
#[tokio::test]
async fn denied_merge_is_reviewed_without_spawning_gh() {
    let fake = FakeGh::new();
    let fixture = fake.fixture(Some("merge refused by reviewer"));
    let result = fixture
        .execute(json!({
            "command": "gh pr", "args": ["merge", "123"],
            "sandbox_access": "unsandboxed", "justification": "merge requested PR"
        }))
        .await;
    assert!(result.is_error);
    assert_eq!(
        result.content,
        format!("merge refused by reviewer\n{DENIAL_GUIDANCE}")
    );
    assert_eq!(result.content.matches(DENIAL_GUIDANCE).count(), 1);
    fixture.assert_wraps(0, 0);
    assert_eq!(fixture.gate.calls.lock().expect("gate lock").len(), 1);
    assert!(!fake.invocation().exists());
}

// Given: no reviewer / When: a merge asks for host access / Then: escalation fails before spawn.
#[tokio::test]
async fn merge_escalation_without_a_reviewer_fails_closed() {
    let fake = FakeGh::new();
    let mut fixture = fake.fixture(None);
    fixture.executor =
        ToolExecutor::with_standard_tools(Arc::new(EventBus::new(16)), fixture.default.clone());
    let result = fixture
        .execute(json!({
            "command": "gh pr merge 123", "sandbox_access": "unsandboxed",
            "justification": "merge requested PR"
        }))
        .await;
    assert!(result.is_error);
    assert_eq!(
        result.content,
        "shell escalation denied: no escalation gate configured"
    );
    fixture.assert_wraps(0, 0);
    assert!(!fake.invocation().exists());
}

// Given: a merge request / When: access is isolated or omitted / Then: only the default sandbox wraps.
#[tokio::test]
async fn isolated_or_omitted_merge_access_uses_default_sandbox_without_review() {
    for access in [None, Some("isolated")] {
        let fake = FakeGh::new();
        let fixture = fake.fixture(Some("must not review"));
        let mut args = json!({"command": "gh pr merge 123"});
        if let Some(value) = access {
            args["sandbox_access"] = json!(value);
        }
        let result = fixture.execute(args).await;
        assert_eq!(result.content, "exit_code: 0\nmerge executed\n");
        assert_eq!(
            std::fs::read_to_string(fake.invocation()).expect("fake gh executed"),
            "pr\nmerge\n123\n"
        );
        fixture.assert_wraps(1, 0);
        assert!(fixture.gate.calls.lock().expect("gate lock").is_empty());
    }
}

// Given: a relative shell cwd / When: escalation is reviewed / Then: the gate sees the resolved path.
#[tokio::test]
async fn escalation_review_receives_resolved_working_directory() {
    let fixture = Fixture::new(None);
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(root.path().join("nested")).expect("nested");
    fixture.executor.set_default_cwd(root.path().to_path_buf());
    let result = fixture
        .execute(json!({
            "command": if cfg!(windows) { "[Console]::WriteLine($PWD.Path)" } else { "pwd" },
            "cwd": "nested", "sandbox_access": "unsandboxed",
            "justification": "inspect worktree"
        }))
        .await;
    assert!(!result.is_error);
    assert_eq!(
        *fixture.gate.cwd_calls.lock().expect("gate lock"),
        vec![Some(root.path().join("nested"))]
    );
}

// Network requests use the separate reviewed sandbox and never enter the host path.
#[tokio::test]
async fn network_only_request_keeps_the_host_path_unused() {
    super::isolate_shell_state();
    let isolated = Arc::new(ProbeSandbox::default());
    let network = Arc::new(ProbeSandbox::default());
    let host = Arc::new(ProbeSandbox::default());
    let gate = Arc::new(Gate::default());
    let executor = ToolExecutor::with_standard_tools(
        Arc::new(EventBus::new(16)),
        Arc::new(NetworkSandbox {
            isolated: isolated.clone(),
            network: network.clone(),
        }),
    );
    executor.set_shell_escalation(gate.clone(), host.clone());
    let result = executor.execute(
        &ToolExecutionContext { run_id: "run-network".into(), thread_id: None, call_id: None,
            ..Default::default()
        },
        "shell", "call-network",
        json!({"command":"printf network", "sandbox_access":"network", "justification":"fetch dependencies"}),
    ).await.expect("tool result");
    #[cfg(unix)]
    assert_eq!(result.content, "exit_code: 0\nnetwork");
    // Windows accepts only a typed read. This test sandbox offers a process.
    #[cfg(windows)]
    {
        assert!(result.is_error);
        assert_eq!(
            result.content,
            "Network access cannot launch Windows processes"
        );
        assert!(gate.scopes.lock().unwrap().is_empty());
    }
    assert!(isolated.0.lock().expect("probe").is_empty());
    assert_eq!(network.0.lock().expect("probe").len(), 1);
    assert!(host.0.lock().expect("probe").is_empty());
    #[cfg(unix)]
    assert_eq!(
        *gate.scopes.lock().expect("gate"),
        vec![ShellAccess::Network]
    );
}

#[tokio::test]
async fn network_only_denial_and_invalid_scope_never_spawn() {
    super::isolate_shell_state();
    let isolated = Arc::new(ProbeSandbox::default());
    let network = Arc::new(ProbeSandbox::default());
    let host = Arc::new(ProbeSandbox::default());
    let gate = Arc::new(Gate {
        reason: Some("network refused".into()),
        ..Gate::default()
    });
    let executor = ToolExecutor::with_standard_tools(
        Arc::new(EventBus::new(16)),
        Arc::new(NetworkSandbox {
            isolated: isolated.clone(),
            network: network.clone(),
        }),
    );
    executor.set_shell_escalation(gate.clone(), host.clone());
    let ctx = ToolExecutionContext {
        run_id: "run-network".into(),
        thread_id: None,
        call_id: None,
        ..Default::default()
    };
    // Use the platform broker on Windows: only a typed operation reaches
    // review. Deny it and keep the fence closed even on a gate regression.
    #[cfg(windows)]
    let guarded = {
        let project = tempfile::tempdir().unwrap();
        let ledger = sandbox::SpawnLedger::new();
        let broker = sandbox::platform::detect_owned(
            sandbox::SandboxConfig::new(project.path().to_owned()),
            &ledger,
        )
        .unwrap();
        let executor = ToolExecutor::with_standard_tools_in(
            Arc::new(EventBus::new(16)),
            broker,
            Some(project.path().to_owned()),
        )
        .with_spawn_ledger(ledger.clone());
        executor.set_shell_escalation(gate.clone(), host.clone());
        ledger.close_fence();
        (project, executor)
    };
    #[cfg(windows)]
    let reviewed = (&guarded.1, "curl --head https://example.invalid/metadata");
    #[cfg(unix)]
    let reviewed = (&executor, "printf denied");
    let denied = reviewed.0.execute(&ctx, "shell", "call-denied", json!({
        "command":reviewed.1, "sandbox_access":"network", "justification":"fetch dependencies"
    })).await.expect("tool result");
    assert!(denied.is_error);
    assert_eq!(
        denied.content,
        format!("network refused\n{DENIAL_GUIDANCE}")
    );
    assert_eq!(denied.content.matches(DENIAL_GUIDANCE).count(), 1);
    let invalid = executor
        .execute(
            &ctx,
            "shell",
            "call-invalid",
            json!({
                "command":"printf denied", "sandbox_access":"network_and_unsandboxed",
                "justification":"fetch dependencies"
            }),
        )
        .await
        .expect_err("invalid access value");
    assert!(matches!(invalid, tools::ToolError::InvalidArgs { .. }));
    assert_eq!(gate.scopes.lock().expect("gate").len(), 1);
    assert!(isolated.0.lock().expect("probe").is_empty());
    assert!(network.0.lock().expect("probe").is_empty());
    assert!(host.0.lock().expect("probe").is_empty());
}

type Pinned = Box<dyn Fn() -> PinnedDecision + Send + Sync>;

/// A gate that answers `decide_pinned_execution` itself and records every route taken.
struct PinningGate {
    pinned: Pinned,
    pinned_calls: Mutex<usize>,
    ordinary_calls: Mutex<Vec<Option<PathBuf>>>,
}

impl PinningGate {
    fn new(pinned: impl Fn() -> PinnedDecision + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            pinned: Box::new(pinned),
            pinned_calls: Mutex::default(),
            ordinary_calls: Mutex::default(),
        })
    }
}

#[async_trait]
impl ShellEscalationGate for PinningGate {
    async fn decide(&self, _: &ToolExecutionContext, _: &str, _: &str) -> EscalationDecision {
        EscalationDecision::Approve
    }

    async fn decide_execution(
        &self,
        _: &ToolExecutionContext,
        _: &str,
        _: &str,
        execution: ShellExecutionContext<'_>,
    ) -> EscalationDecision {
        self.ordinary_calls
            .lock()
            .expect("gate lock")
            .push(execution.cwd.map(Path::to_path_buf));
        EscalationDecision::Approve
    }

    async fn decide_pinned_execution(
        &self,
        _: &ToolExecutionContext,
        _: &str,
        _: &str,
        _: ShellExecutionContext<'_>,
        _: PinHost<'_>,
    ) -> PinnedDecision {
        *self.pinned_calls.lock().expect("gate lock") += 1;
        (self.pinned)()
    }
}

fn pinned_executor(gate: Arc<PinningGate>) -> ToolExecutor {
    let sandbox = Arc::new(ProbeSandbox::default());
    let executor = ToolExecutor::with_standard_tools(Arc::new(EventBus::new(16)), sandbox.clone());
    executor.set_shell_escalation(gate, sandbox);
    executor
}

async fn run_shell(executor: &ToolExecutor, args: Value) -> ToolResult {
    super::isolate_shell_state();
    executor
        .execute(
            &ToolExecutionContext {
                run_id: "run-pinned".into(),
                thread_id: None,
                call_id: None,
                ..Default::default()
            },
            "shell",
            "call-pinned",
            args,
        )
        .await
        .expect("tool result")
}

/// An absolute path to `name` on the test's search path, as `execvp` would find it.
#[cfg(unix)]
fn which(name: &str) -> String {
    let search_path = std::env::var_os("PATH").expect("search path");
    std::env::split_paths(&search_path)
        .map(|dir| dir.join(name))
        .find(|path| {
            path.metadata().is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .unwrap_or_else(|| panic!("{name} in PATH"))
        .to_string_lossy()
        .into_owned()
}

// Given: a gate that pins the launch / When: a host start runs / Then: exactly that program,
// argv and environment run, with nothing inherited and no `sh -c` of the command text.
#[tokio::test]
async fn pinned_launch_runs_its_own_argv_and_environment_only() {
    let cwd = tempfile::tempdir().expect("cwd");
    let launch_cwd = cwd.path().to_path_buf();
    let gate = PinningGate::new(move || PinnedDecision::Run {
        launch: PinnedLaunch {
            #[cfg(unix)]
            program: which("env"),
            #[cfg(windows)]
            program: windows::PROGRAM.into(),
            cwd: launch_cwd.clone(),
            env: PinnedEnv::new([
                ("OR_ONE".into(), "1".into()),
                ("OR_TWO".into(), "two words".into()),
            ]),
        },
        #[cfg(unix)]
        args: Vec::new(),
        #[cfg(windows)]
        args: vec!["--pinned-fixture".into(), "two words".into()],
    });
    let executor = pinned_executor(gate.clone());
    let result = run_shell(
        &executor,
        json!({
            "command": "echo not-run; exit 7", "sandbox_access": "unsandboxed",
            "justification": "pinned"
        }),
    )
    .await;
    assert!(!result.is_error, "{}", result.content);
    let mut lines: Vec<&str> = result
        .content
        .strip_prefix("exit_code: 0\n")
        .expect("exit 0")
        .lines()
        .collect();
    lines.sort_unstable();
    assert_eq!(lines, ["OR_ONE=1", "OR_TWO=two words"]);
    assert_eq!(*gate.pinned_calls.lock().expect("gate lock"), 1);
    assert!(gate.ordinary_calls.lock().expect("gate lock").is_empty());
}

// Network and interactive starts never ask for a pinned launch.
#[tokio::test]
async fn network_and_interactive_starts_skip_the_pinned_route() {
    let gate = PinningGate::new(|| panic!("pinned route used"));
    let sandbox = Arc::new(ProbeSandbox::default());
    let executor = ToolExecutor::with_standard_tools(
        Arc::new(EventBus::new(16)),
        Arc::new(NetworkSandbox {
            isolated: sandbox.clone(),
            network: sandbox.clone(),
        }),
    );
    executor.set_shell_escalation(gate.clone(), sandbox);
    for (access, interactive) in [("network", false), ("unsandboxed", true)] {
        let result = run_shell(
            &executor,
            json!({
                "command": if cfg!(windows) { "echo ordinary" } else { "printf ordinary" },
                "sandbox_access": access,
                "interactive": interactive, "justification": "ordinary"
            }),
        )
        .await;
        if cfg!(windows) && access == "network" {
            assert!(result.is_error);
            assert_eq!(
                result.content,
                "Network access cannot launch Windows processes"
            );
        } else {
            assert!(!result.is_error, "{}", result.content);
        }
    }
    assert_eq!(*gate.pinned_calls.lock().expect("gate lock"), 0);
    assert_eq!(
        gate.ordinary_calls.lock().expect("gate lock").len(),
        if cfg!(windows) { 1 } else { 2 }
    );
}

// A stdin continuation is reviewed with the directory its job really runs in: the pinned one
// after a pinned start, the requested one otherwise.
#[tokio::test]
async fn stdin_review_sees_the_directory_the_start_really_used() {
    let requested = tempfile::tempdir().expect("requested");
    let pinned = tempfile::tempdir().expect("pinned");
    for use_pin in [true, false] {
        let launch_cwd = pinned.path().to_path_buf();
        let gate = PinningGate::new(move || {
            if use_pin {
                PinnedDecision::Run {
                    launch: PinnedLaunch {
                        #[cfg(unix)]
                        program: which("sh"),
                        #[cfg(windows)]
                        program: windows::PROGRAM.into(),
                        cwd: launch_cwd.clone(),
                        env: PinnedEnv::new([]),
                    },
                    #[cfg(unix)]
                    args: vec!["-c".into(), "IFS= read -r line".into()],
                    #[cfg(windows)]
                    args: vec!["--read-fixture".into()],
                }
            } else {
                PinnedDecision::Gate {
                    decision: EscalationDecision::Approve,
                    hint: None,
                }
            }
        });
        let executor = pinned_executor(gate.clone());
        let started = run_shell(
            &executor,
            json!({
                "command": if cfg!(windows) { "[Console]::ReadLine()" } else { "IFS= read -r line" },
                "cwd": requested.path(),
                "sandbox_access": "unsandboxed", "justification": "stdin", "yield_ms": 0
            }),
        )
        .await;
        let job = started.detail.as_ref().expect("job detail")["shell_job"]["job_id"]
            .as_str()
            .expect("job id")
            .to_owned();
        let finished = run_shell(
            &executor,
            json!({"action": "stdin", "job_id": job, "input": "x\n", "yield_ms": if cfg!(windows) { 20000 } else { 1000 }}),
        )
        .await;
        assert!(!finished.is_error, "{}", finished.content);
        let reviewed = gate.ordinary_calls.lock().expect("gate lock").clone();
        let expected = if use_pin {
            pinned.path()
        } else {
            requested.path()
        };
        assert_eq!(
            reviewed.last().expect("stdin was reviewed").as_deref(),
            Some(expected),
            "pinned={use_pin}"
        );
    }
}

// The hint is agent-facing text: it follows the reason once, before the guidance, and a
// refusal without a hint is unchanged.
#[tokio::test]
async fn refusal_hint_is_added_once_to_the_agent_result_only() {
    for hint in [None, Some("name the repository")] {
        let gate = PinningGate::new(move || PinnedDecision::Gate {
            decision: EscalationDecision::Deny {
                reason: "refused by reviewer".into(),
            },
            hint,
        });
        let executor = pinned_executor(gate);
        let result = run_shell(
            &executor,
            json!({
                "command": "gh issue create", "sandbox_access": "unsandboxed",
                "justification": "file an issue"
            }),
        )
        .await;
        assert!(result.is_error);
        let expected = match hint {
            Some(hint) => format!("refused by reviewer\n{hint}\n{DENIAL_GUIDANCE}"),
            None => format!("refused by reviewer\n{DENIAL_GUIDANCE}"),
        };
        assert_eq!(result.content, expected);
    }
}
