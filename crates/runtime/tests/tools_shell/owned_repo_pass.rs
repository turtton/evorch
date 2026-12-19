//! The owned-repository pass of the `auto` gate, end to end: a real runtime, gate, shell
//! tool, spawn ledger and a fake `gh`.

use std::sync::Arc;

use config::EscalationApproval;
use event_bus::{EventBus, EventKind, event::ESCALATION_VERDICT_OWNED_REPO};
use providers::{ChatResponse, ContentBlock, FinishReason};
use runtime::{AgentRuntime, RuntimeError};
use sandbox::{CommandSpec, DirectSandbox, Sandbox, SandboxError, SpawnLedger, WrappedCommand};
use serde_json::{Value, json};
use tools::{ToolExecutionContext, ToolExecutor, ToolResult};

use crate::support::{self, ScriptedModel};

#[path = "../support/fake_gh.rs"]
mod fake_gh;

use fake_gh::{FakeGh, USER_JSON};

const CREATE: &str = "gh issue create --repo owner/repo --title t --body b";
const ISSUE_URL: &str = "https://github.com/owner/repo/issues/1";

fn approve() -> Result<ChatResponse, RuntimeError> {
    Ok(support::text_response(
        r#"{"approve":true,"reason":"requested","risk_level":"low","scope_match":"full"}"#,
        FinishReason::Stop,
    ))
}

fn deny() -> Result<ChatResponse, RuntimeError> {
    Ok(support::text_response(
        r#"{"approve":false,"reason":"not requested","risk_level":"high","scope_match":"partial"}"#,
        FinishReason::Stop,
    ))
}

/// A direct sandbox that also offers network-only access.
struct NetworkCapable;

impl Sandbox for NetworkCapable {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        DirectSandbox::new_unchecked().wrap(spec)
    }

    fn with_network_access(&self) -> Result<Arc<dyn Sandbox>, SandboxError> {
        Ok(Arc::new(Self))
    }
}

struct World {
    bus: Arc<EventBus>,
    executor: Arc<ToolExecutor>,
    runtime: AgentRuntime,
    model: Arc<ScriptedModel>,
    ctx: ToolExecutionContext,
    fake: FakeGh,
    ledger: SpawnLedger,
    project: tempfile::TempDir,
}

impl World {
    async fn new(script: Vec<Result<ChatResponse, RuntimeError>>) -> Self {
        Self::with(FakeGh::owned(), script).await
    }

    async fn with(fake: FakeGh, script: Vec<Result<ChatResponse, RuntimeError>>) -> Self {
        let bus = Arc::new(EventBus::new(256));
        let project = tempfile::tempdir().expect("project");
        let ledger = SpawnLedger::default();
        let executor = Arc::new(
            ToolExecutor::with_standard_tools_in(
                bus.clone(),
                Arc::new(NetworkCapable),
                Some(project.path().into()),
            )
            .with_spawn_ledger(ledger.clone()),
        );
        let model = Arc::new(ScriptedModel::new(script));
        let runtime = AgentRuntime::new(bus.clone(), executor.clone(), model.clone())
            .with_spawn_ledger(ledger.clone());
        runtime.set_sandbox_escalation(EscalationApproval::Auto, false);
        executor.set_shell_escalation(
            runtime.shell_escalation_gate(),
            sandbox::composition::unsandboxed(),
        );
        // The host's own `GH_HOST` (a GitHub Enterprise host, say) must not decide the outcome.
        executor.set_shell_environment(vec![
            ("PATH".into(), fake.path()),
            ("GH_HOST".into(), "github.com".into()),
        ]);
        let run = support::review_host_run(&runtime);
        runtime.wait(run).await.expect("host run");
        Self {
            bus,
            executor,
            runtime,
            model,
            ctx: ToolExecutionContext {
                run_id: run.to_string(),
                call_id: Some("call".into()),
                ..Default::default()
            },
            fake,
            ledger,
            project,
        }
    }

    async fn shell(&self, args: Value) -> ToolResult {
        self.executor
            .execute(&self.ctx, "shell", "call", args)
            .await
            .expect("tool result")
    }

    async fn host(&self, command: &str) -> ToolResult {
        self.shell(json!({
            "command": command, "sandbox_access": "unsandboxed", "justification": "file it",
            "cwd": self.project.path(),
        }))
        .await
    }

    async fn reviews(&self) -> usize {
        self.model.observed().await.len()
    }

    fn probes(&self) -> usize {
        self.fake
            .calls()
            .iter()
            .filter(|call| call.argv.first().is_some_and(|first| first == "api"))
            .count()
    }
}

fn diagnostics(events: &mut event_bus::EventReceiver) -> Vec<String> {
    events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Diagnostic(diagnostic) if diagnostic.code == "escalation_review" => {
                Some(diagnostic.detail)
            }
            _ => None,
        })
        .collect()
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn an_owned_repository_runs_the_fixed_argv_without_a_model_review() {
    let w = World::new(vec![]).await;
    let mut events = w.bus.subscribe();
    let result = w.host(CREATE).await;
    assert_eq!(result.content, format!("exit_code: 0\n{ISSUE_URL}\n"));
    assert_eq!(w.reviews().await, 0);
    let calls = w.fake.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls[0].argv,
        argv(&["api", "--hostname", "github.com", "user"])
    );
    assert_eq!(
        calls[1].argv,
        argv(&["api", "--hostname", "github.com", "repos/owner/repo"])
    );
    assert_eq!(
        calls[2].argv,
        argv(&[
            "issue",
            "create",
            "--repo=github.com/owner/repo",
            "--title=t",
            "--body=b"
        ])
    );
    // The inherited environment is real and may hold credentials: it is compared by digest
    // and only the variables that matter here are read in clear.
    for call in &calls {
        assert_eq!(call.pwd, "/");
        assert_eq!(
            call.env_digest, calls[0].env_digest,
            "one environment for every start"
        );
        assert_eq!(call.var("PATH"), Some(w.fake.path().as_str()));
        assert_eq!(call.var("GH_HOST"), Some("github.com"));
        assert_eq!(call.var("GH_TELEMETRY"), Some("0"));
    }
    assert_eq!(
        diagnostics(&mut events),
        vec![format!(
            "{ESCALATION_VERDICT_OWNED_REPO}: issue create github.com/owner/repo"
        )]
    );
    assert_eq!(w.ledger.child_stats().registered, 3);
}

#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn comments_are_run_by_number_with_the_repository_named() {
    let w = World::new(vec![]).await;
    let result = w
        .host("gh pr comment https://github.com/owner/repo/pull/7 --body 'looks good'")
        .await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(
        w.fake.calls()[2].argv,
        argv(&[
            "pr",
            "comment",
            "7",
            "--repo=github.com/owner/repo",
            "--body=looks good"
        ])
    );
    assert_eq!(w.reviews().await, 0);
}

#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn an_organization_administrator_owns_the_repository() {
    let fake = FakeGh::new(
        USER_JSON,
        r#"{"full_name":"acme/tool","owner":{"login":"acme","type":"Organization"},"permissions":{"admin":true}}"#,
    );
    let w = World::with(fake, vec![]).await;
    let result = w
        .host("gh issue create --repo acme/tool --title t --body b")
        .await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(w.reviews().await, 0);
    assert_eq!(w.fake.calls().len(), 3);
}

#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn a_review_prompt_in_effect_neither_widens_nor_narrows_the_pass() {
    let w = World::new(vec![deny()]).await;
    let dir = tempfile::tempdir().expect("config dir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[sandbox]\nauto_review_prompt = '''Refuse every `gh issue create` call.'''\n",
    )
    .expect("config");
    let config = config::Config::load_strict(&config::LoadOptions {
        user_config_dir: Some(dir.path().to_path_buf()),
        read_env: false,
        ..Default::default()
    })
    .expect("config loads");
    w.runtime.apply_auto_review_prompt(&config);
    assert!(w.runtime.auto_review_prompt().is_some());
    let result = w.host(CREATE).await;
    assert_eq!(result.content, format!("exit_code: 0\n{ISSUE_URL}\n"));
    assert_eq!(w.reviews().await, 0);
}

#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn a_stdin_continuation_is_reviewed_with_the_directory_the_job_runs_in() {
    let w = World::new(vec![approve()]).await;
    let held = w.fake.hold(3);
    let started = w
        .shell(json!({
            "command": CREATE, "sandbox_access": "unsandboxed", "justification": "file it",
            "cwd": w.project.path(), "yield_ms": 0,
        }))
        .await;
    let job = started.detail.as_ref().expect("detail")["shell_job"]["job_id"]
        .as_str()
        .expect("job id")
        .to_owned();
    // Had the start fallen back to the ordinary review, the fake's third start would never
    // come and the wait below would not end: check that first.
    assert!(!started.is_error, "{}", started.content);
    assert_eq!(
        (w.probes(), w.reviews().await),
        (2, 0),
        "the start needed no review"
    );
    held.entered().await;
    let sent = w
        .shell(json!({"action": "stdin", "job_id": job, "input": "x\n", "yield_ms": 0}))
        .await;
    assert!(!sent.is_error, "{}", sent.content);
    held.release().await;
    let done = w
        .shell(json!({"action": "poll", "job_id": job, "yield_ms": 1000}))
        .await;
    assert!(!done.is_error, "{}", done.content);
    let requests = w.model.observed().await;
    assert_eq!(requests.len(), 1);
    let payload: Value = serde_json::from_str(
        requests[0]
            .last()
            .and_then(|message| message.content.first())
            .and_then(ContentBlock::text)
            .expect("review payload"),
    )
    .expect("json payload");
    assert_eq!(payload["cwd"], "/");
    assert_eq!(
        payload["workspace_root"],
        w.project.path().to_str().expect("utf-8")
    );
}

#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn what_is_not_owned_is_reviewed_and_runs_as_typed_once_approved() {
    let cases = [
        (
            "collaborator without admin",
            r#"{"full_name":"owner/repo","owner":{"login":"someone","type":"User"},"permissions":{"admin":true}}"#,
        ),
        (
            "organization without admin",
            r#"{"full_name":"owner/repo","owner":{"login":"owner","type":"Organization"},"permissions":{"admin":false}}"#,
        ),
        (
            "moved elsewhere",
            r#"{"full_name":"other/repo","owner":{"login":"other","type":"User"}}"#,
        ),
    ];
    for (name, repo) in cases {
        let w = World::with(FakeGh::new(USER_JSON, repo), vec![approve()]).await;
        let result = w.host(CREATE).await;
        assert!(!result.is_error, "{name}: {}", result.content);
        assert_eq!(w.reviews().await, 1, "{name}");
        let calls = w.fake.calls();
        assert_eq!(calls.len(), 3, "{name}");
        assert_eq!(
            calls[2].argv,
            argv(&[
                "issue",
                "create",
                "--repo",
                "owner/repo",
                "--title",
                "t",
                "--body",
                "b"
            ]),
            "{name}"
        );
        assert_eq!(
            std::fs::canonicalize(&calls[2].pwd).expect("pwd"),
            std::fs::canonicalize(w.project.path()).expect("project"),
            "{name}"
        );
    }
}

#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn a_probe_that_fails_never_refuses_the_call_itself() {
    for (name, setup) in [("gh fails", 1), ("second call fails", 2)] {
        let w = World::new(vec![approve()]).await;
        w.fake.set_mode(setup, "exit 1");
        let result = w.host(CREATE).await;
        assert!(!result.is_error, "{name}: {}", result.content);
        assert_eq!(w.reviews().await, 1, "{name}");
        assert_eq!(w.ledger.child_stats().unconfirmed, 0);
    }
}

#[tokio::test]
async fn other_modes_and_access_never_start_a_probe() {
    // Network access and Yolo go to the ordinary decision; Off refuses without any review.
    let w = World::new(vec![approve()]).await;
    let result = w
        .shell(json!({
            "command": CREATE, "sandbox_access": "network", "justification": "file it",
            "cwd": w.project.path(),
        }))
        .await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!((w.probes(), w.reviews().await), (0, 1));

    let w = World::new(vec![]).await;
    w.runtime
        .set_sandbox_escalation(EscalationApproval::Yolo, false);
    assert!(!w.host(CREATE).await.is_error);
    assert_eq!((w.probes(), w.reviews().await), (0, 0));

    let w = World::new(vec![]).await;
    w.runtime
        .set_sandbox_escalation(EscalationApproval::Off, false);
    let result = w.host(CREATE).await;
    assert!(result.is_error);
    assert_eq!(
        (w.probes(), w.reviews().await, w.fake.call_count()),
        (0, 0, 0)
    );
}

#[tokio::test]
async fn calls_outside_the_three_commands_are_reviewed_without_a_probe() {
    let token = format!("'ghp_''{}'", "a".repeat(36));
    let commands = [
        format!("{CREATE} && true"),
        "gh pr merge 5 --repo owner/repo".to_owned(),
        format!("{CREATE} --body-file notes.md"),
        format!("gh issue create --repo owner/repo --title t --body {token}"),
    ];
    for command in commands {
        let w = World::new(vec![deny()]).await;
        let result = w.host(&command).await;
        assert!(result.is_error, "{command}");
        assert_eq!((w.probes(), w.reviews().await), (0, 1), "{command}");
        assert_eq!(w.fake.call_count(), 0, "{command}");
    }
}

#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn the_repository_hint_is_in_the_agent_result_once_and_never_in_the_record() {
    const UNNAMED: &str = "gh issue create --title t --body b";
    // A model refusal, then a review that cannot be made.
    for script in [vec![deny()], vec![]] {
        let w = World::new(script).await;
        let mut events = w.bus.subscribe();
        let result = w.host(UNNAMED).await;
        assert!(result.is_error);
        assert_eq!(
            result.content.matches("--repo OWNER/REPO").count(),
            1,
            "{}",
            result.content
        );
        assert!(result.content.contains("Respect the stated refusal"));
        for detail in diagnostics(&mut events) {
            assert!(!detail.contains("--repo OWNER/REPO"), "{detail}");
        }
    }
    // A named repository, an approval and a settings change carry no hint.
    let w = World::new(vec![approve()]).await;
    assert!(!w.host(UNNAMED).await.is_error);
    let w = World::new(vec![deny()]).await;
    let mut events = w.bus.subscribe();
    let result = w
        .host("gh issue create --repo gitlab.com/o/r --title t --body b")
        .await;
    assert!(result.is_error);
    assert!(!result.content.contains("--repo OWNER/REPO"));
    let _ = diagnostics(&mut events);
}

#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the owned repository probe runs on Linux only"
)]
async fn the_pass_does_not_move_the_denial_streak() {
    // Two refusals, a pass, then a third refusal: the streak is still counted across the pass.
    let w = World::new(vec![deny(), deny(), deny()]).await;
    for _ in 0..2 {
        assert!(w.host("printf x").await.is_error);
    }
    assert!(!w.host(CREATE).await.is_error);
    assert!(w.host("printf x").await.is_error);
    let suspended = w.host("printf x").await;
    assert!(suspended.is_error);
    assert!(
        suspended.content.contains("refused without review"),
        "{}",
        suspended.content
    );
    assert_eq!(w.reviews().await, 3);
}
