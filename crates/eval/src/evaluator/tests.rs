use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use config::{EvalBudgetConfig, RoleBindingConfig};
use event_bus::{Event, EventKind, LifecycleEvent, MessageEvent, ToolEvent};

use super::*;
use crate::cost::Cost;
use crate::judge::{AspectResult, AspectVerdict, Preferred, ProcessAnalysis, Winner};
use crate::output::{BindingSummary, RunEntry, StartSummary};
use crate::report::{Overhead, PairReport, PriceSource};
use crate::source::tests::Recorded;
use crate::test_support::usage;

mod apply;
mod checks;
mod prompts;
mod replay;
mod source;
mod start;

const CONFIG: &str = r#"version = 3

[providers.main]
provider_type = "openai"
default_model = "gpt-test"
models = [{ id = "gpt-test", enabled = true, input_price = 2.0, output_price = 10.0, cache_read_price = 0.2, cache_write_price = 2.5 }]
"#;

/// Records notices and reloads, and answers every notice as the run's root.
struct RecordingHost {
    notices: tokio::sync::mpsc::UnboundedSender<(String, String)>,
    /// Registrations and group notices, in the order the host saw them.
    log: Mutex<Vec<String>>,
    /// Where evaluations are written: it exists only once a launch has begun creating them.
    eval_dir: PathBuf,
    watch_refusal: Mutex<Option<String>>,
    reloads: AtomicUsize,
    reload_failure: Mutex<Option<String>>,
    /// The lock a host's settings saves are made under, as the production host shares it.
    writer: Arc<tokio::sync::Mutex<()>>,
    /// Whether `writer` was held while the models were reloaded.
    held_in_reload: std::sync::atomic::AtomicBool,
    /// Why a run is not one this host owns.
    run_refusal: Mutex<Option<String>>,
    /// How often the start check asked for credentials.
    model_accesses: AtomicUsize,
    /// Runs in the next start check, between the comparison and the pin.
    on_model_access: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The environment holds no API key.
    keyless: AtomicBool,
}

impl EvaluatorHost for RecordingHost {
    fn authorize_run(&self, _run_id: &str) -> Result<(), String> {
        self.run_refusal.lock().unwrap().clone().map_or(Ok(()), Err)
    }

    fn model_access(&self) -> Option<ModelAccess> {
        self.model_accesses.fetch_add(1, Ordering::SeqCst);
        if let Some(hook) = self.on_model_access.lock().unwrap().take() {
            hook();
        }
        let keys = ["ANTHROPIC_API_KEY", "OPENAI_API_KEY"];
        let keys = keys
            .into_iter()
            .filter(|_| !self.keyless.load(Ordering::SeqCst))
            .map(|key| (key, "fixture-secret"));
        Some(ModelAccess {
            credentials: Arc::new(
                sandbox::credential::FileCredentialStore::open(
                    self.eval_dir.with_file_name("credentials"),
                )
                .unwrap(),
            ),
            env: Arc::new(routing::MapEnv::from_iter(keys)),
        })
    }

    fn deliver_notice(&self, run_id: &str, notice: &str) -> Result<String, String> {
        let _ = self.notices.send((run_id.to_owned(), notice.to_owned()));
        Ok(format!("{run_id}-root"))
    }

    fn watch_group(
        &self,
        run_id: &str,
        group: &str,
    ) -> Result<Option<runtime::EvaluationGroupWatch>, String> {
        if let Some(reason) = self.watch_refusal.lock().unwrap().clone() {
            return Err(reason);
        }
        self.log.lock().unwrap().push(format!(
            "watch {run_id} {group} started={}",
            self.eval_dir.exists()
        ));
        Ok(None)
    }

    fn deliver_group_notice(
        &self,
        watch: Option<runtime::EvaluationGroupWatch>,
        run_id: &str,
        notice: &str,
    ) -> Result<String, String> {
        assert!(watch.is_none());
        self.log.lock().unwrap().push(format!("notice {run_id}"));
        self.deliver_notice(run_id, notice)
    }

    fn reload_config(&self) -> Result<(), String> {
        self.reloads.fetch_add(1, Ordering::SeqCst);
        self.held_in_reload
            .store(self.writer.try_lock().is_err(), Ordering::SeqCst);
        self.reload_failure
            .lock()
            .unwrap()
            .clone()
            .map_or(Ok(()), Err)
    }

    fn config_writer(&self) -> Option<Arc<tokio::sync::Mutex<()>>> {
        Some(self.writer.clone())
    }
}

struct Fixture {
    recorded: Recorded,
    user: tempfile::TempDir,
    _bin: tempfile::TempDir,
    bus: Arc<EventBus>,
    host: Arc<RecordingHost>,
    notices: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<(String, String)>>>,
    tools: Vec<Arc<dyn Tool>>,
    service: EvaluationService,
    monitor: crate::inspection::LaunchMonitor,
}

impl Fixture {
    fn new() -> Self {
        let recorded = Recorded::new();
        let user = tempfile::tempdir().unwrap();
        std::fs::write(user.path().join("config.toml"), CONFIG).unwrap();
        let bin = tempfile::tempdir().unwrap();
        let bus = Arc::new(EventBus::new(1024));
        let (sender, notices) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(RecordingHost {
            notices: sender,
            log: Mutex::default(),
            eval_dir: user.path().join("eval"),
            watch_refusal: Mutex::new(None),
            reloads: AtomicUsize::new(0),
            reload_failure: Mutex::new(None),
            writer: Arc::default(),
            held_in_reload: std::sync::atomic::AtomicBool::new(false),
            run_refusal: Mutex::new(None),
            model_accesses: AtomicUsize::new(0),
            on_model_access: Mutex::new(None),
            keyless: AtomicBool::new(false),
        });
        let (tools, monitor, service) = tools_with_service(EvaluatorContext {
            database: recorded.config.db_path.clone(),
            storage: recorded.storage.handle(),
            user_config_dir: user.path().to_path_buf(),
            catalog_dir: None,
            bus: Arc::clone(&bus),
            host: Arc::clone(&host) as Arc<dyn EvaluatorHost>,
            cli: Some(start::fake_cli(bin.path())),
        });
        Self {
            recorded,
            user,
            _bin: bin,
            bus,
            host,
            notices: Mutex::new(Some(notices)),
            tools,
            service,
            monitor,
        }
    }

    /// Route the worker and the judge to the configured model, as a real configuration does.
    fn with_routes(&self) {
        let path = self.user.path().join("config.toml");
        let routes = "\n[routing.routes]\nworker = [{ profile = \"main\", model = \"gpt-test\" }]\norchestrator = [{ profile = \"main\", model = \"gpt-test\" }]\n";
        std::fs::write(&path, format!("{CONFIG}{routes}")).unwrap();
    }

    async fn call_in_run(&self, name: &str, args: Value) -> ToolResult {
        let ctx = ToolExecutionContext {
            run_id: "run-7".into(),
            thread_id: None,
            call_id: Some(format!("call-{name}")),
            ..Default::default()
        };
        self.tool(name)
            .execute_with_context(&ctx, args)
            .await
            .unwrap()
    }

    async fn shutdown_during_approval(
        &self,
        name: &str,
        args: Value,
        kind: ApprovalWaitKind,
        early: bool,
    ) {
        use sandbox::approval::{
            ApprovalError, ApprovalOwner, ApprovalProvenance, ApprovalRegistry, ApprovalState,
        };

        let approval = ApprovalRegistry::for_bus(&self.bus);
        let owner = Arc::new(ApprovalOwner::default());
        let mut changes = approval.subscribe();
        let ctx = ToolExecutionContext {
            run_id: "run-7".into(),
            call_id: Some("call-1".into()),
            ..Default::default()
        };
        approval.bind_run(&ctx.run_id, None, &owner);
        let work = self.tool(name).execute_with_context(&ctx, args);
        let error = if early {
            let _ = approval.fence_for_shutdown();
            work.await.unwrap_err()
        } else {
            tokio::pin!(work);
            let pending = tokio::select! {
                result = &mut work => panic!("evaluation tool completed before approval: {result:?}"),
                pending = changes.recv() => pending.unwrap(),
            };
            assert_eq!(pending.state, ApprovalState::Pending);
            assert_eq!(pending.call_id, "call-1");
            let _ = approval.fence_for_shutdown();
            assert_eq!(
                approval
                    .resolve_presented(&pending.id.value, true, ApprovalProvenance::CLI)
                    .unwrap_err(),
                ApprovalError::Shutdown,
            );
            let terminal = changes.recv().await.unwrap();
            assert_eq!(terminal.state, ApprovalState::Shutdown);
            assert_eq!(terminal.decided_by, None);
            work.await.unwrap_err()
        };
        let ToolError::ApprovalShutdown(proof) = error else {
            panic!("expected typed shutdown, got {error:?}");
        };
        assert_eq!(proof.kind(), kind);
        assert!(proof.belongs_to(&approval, &owner, &ctx.run_id, "call-1"));
        assert!(changes.try_recv().is_err());
    }

    /// Answer the next approval request and return what it showed.
    fn answer_approval(&self, approved: bool) -> tokio::task::JoinHandle<Value> {
        let mut events = self.bus.subscribe();
        let bus = Arc::clone(&self.bus);
        tokio::spawn(async move {
            loop {
                let event = events.recv().await.unwrap();
                if let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, input, .. }) =
                    event.kind
                {
                    sandbox::approval::ApprovalRegistry::for_bus(&bus)
                        .resolve_presented(
                            &(call_id),
                            approved,
                            sandbox::approval::ApprovalProvenance::CLI,
                        )
                        .expect("resolve live approval");
                    return input.unwrap();
                }
            }
        })
    }

    async fn notice(&self) -> (String, String) {
        let mut notices = self.notices.lock().unwrap().take().unwrap();
        let notice = notices.recv().await.unwrap();
        *self.notices.lock().unwrap() = Some(notices);
        notice
    }

    fn pending_notices(&self) -> usize {
        let mut notices = self.notices.lock().unwrap();
        let notices = notices.as_mut().unwrap();
        let mut pending = 0;
        while notices.try_recv().is_ok() {
            pending += 1;
        }
        pending
    }

    async fn pin(&self, thread_id: &str, problem: &str) {
        let saved = self
            .call(
                "eval_save_sample",
                json!({"thread_id": thread_id, "problem": problem, "focus_roles": ["worker"]}),
            )
            .await;
        assert!(!saved.is_error, "{}", saved.content);
    }

    fn project(&self) -> PathBuf {
        self.recorded.source.root().canonicalize().unwrap()
    }

    /// A recorded thread whose root delegated to an explorer, which read a file,
    /// was denied a shell command and made one priced request.
    async fn thread(&self, thread_id: &str) -> String {
        let root = self
            .recorded
            .conversation(thread_id, &self.project())
            .await
            .to_string();
        let child = format!("{root}-explorer");
        let handle = self.recorded.storage.handle();
        let events = [
            Event::new(LifecycleEvent::AgentRunStarted {
                run_id: child.clone(),
                parent_run_id: Some(root.clone()),
                agent_name: "explorer".into(),
                role: "explorer".into(),
            }),
            Event::new(ToolEvent::ToolStarted {
                tool_name: "read".into(),
                call_id: "call-1".into(),
                input: Some(json!({"path": "lib.rs"})),
                run_id: Some(child.clone()),
                parent_call_id: None,
            }),
            Event::new(ToolEvent::ApprovalRequested {
                correlation: None,
                tool_name: "shell".into(),
                call_id: format!("{child}:call-2"),
                input: Some(json!({"command": "curl example.com"})),
            }),
            Event::new(ToolEvent::ExecutionDenied {
                tool_name: "shell".into(),
                call_id: format!("{child}:call-2"),
                reason: "the user declined".into(),
            }),
            Event::new(MessageEvent::MessageCompleted {
                run_id: root.clone(),
                text: "patched lib.rs".into(),
            }),
        ];
        for event in &events {
            handle.append_event(Some("gui"), event).unwrap();
        }
        let mut request = usage(
            &format!("{thread_id}-r1"),
            "main",
            "gpt-test",
            "agent",
            1_000_000,
        );
        request.run_id = Some(child);
        request.parent_run_id = Some(root.clone());
        handle.record_usage_requests(vec![request]).unwrap();
        root
    }

    fn tool(&self, name: &str) -> &Arc<dyn Tool> {
        self.tools.iter().find(|tool| tool.name() == name).unwrap()
    }

    async fn call(&self, name: &str, args: Value) -> ToolResult {
        self.tool(name).execute(args).await.unwrap()
    }

    async fn json(&self, name: &str, args: Value) -> Value {
        let result = self.call(name, args).await;
        assert!(!result.is_error, "{name} failed: {}", result.content);
        serde_json::from_str(&result.content).unwrap()
    }
}

#[test]
fn every_role_tool_is_provided() {
    // Given / When: the tools are built.
    let fixture = Fixture::new();
    let names: Vec<&str> = fixture.tools.iter().map(|tool| tool.name()).collect();

    // Then: they are exactly the Evaluator's tools.
    assert_eq!(names, agents::EVALUATOR_TOOLS);
}

#[tokio::test]
async fn inspect_thread_reassembles_responses_written_under_a_small_event_limit() {
    let fixture = Fixture::new();
    let root = fixture.thread("split-thread").await;
    let config = storage::StorageConfig {
        hard_limits: storage::HardLimits {
            max_event_bytes: 512,
            ..Default::default()
        },
        ..fixture.recorded.config.clone()
    };
    let storage = storage::Storage::open(config).unwrap();
    let mut bridge = recorder::storage_bridge::StorageBridge::new(storage.handle(), "eval-parts");
    // Under the inspector's character bound, but well above the byte row limit.
    let text = "あ".repeat(300);
    bridge
        .handle_event(&Event::new(MessageEvent::MessageCompleted {
            run_id: root,
            text: text.clone(),
        }))
        .unwrap();
    let inspected = fixture
        .json("eval_inspect_thread", json!({"thread_id": "split-thread"}))
        .await;
    let assistant: Vec<_> = inspected["conversation"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["kind"] == "assistant")
        .collect();
    assert_eq!(assistant.len(), 2);
    assert_eq!(assistant.last().unwrap()["text"], text);
    assert!(inspected.get("events_note").is_none());
}

#[tokio::test]
async fn threads_are_listed_and_inspected_with_their_runs_cost_and_denials() {
    // Given: a recorded thread with a delegated run, a denied command and a priced request.
    let fixture = Fixture::new();
    let root = fixture.thread("thread-1").await;

    // When: threads are listed and the thread is inspected.
    let list = fixture.json("eval_list_threads", json!({})).await;
    let inspected = fixture
        .json("eval_inspect_thread", json!({"thread_id": "thread-1"}))
        .await;

    // Then: the listing shows the request, replayability and the cost of every run.
    let [thread] = list["threads"].as_array().unwrap().as_slice() else {
        panic!("one thread: {list}");
    };
    assert_eq!(thread["thread_id"], "thread-1");
    assert_eq!(thread["first_request"], "fix the bug");
    assert_eq!(thread["replayable"], true);
    assert_eq!(thread["sample"], Value::Null);
    assert_eq!(thread["cost"]["usd"], 2.0);
    assert_eq!(thread["cost"]["complete"], true);

    // Then: the inspection shows what the user saw, the delegation, the denial and the cost.
    assert_eq!(inspected["role"], "Worker");
    let conversation: Vec<(&str, &str)> = inspected["conversation"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["kind"].as_str().unwrap(),
                entry["text"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        conversation,
        [
            ("user", "fix the bug"),
            ("answer", "lib.rs"),
            ("user", "also add a test"),
            ("user", "thanks, ship it"),
            ("assistant", "patched lib.rs"),
        ]
    );
    assert_eq!(inspected["delegations"][0]["parent_run_id"], root);
    assert_eq!(inspected["delegations"][0]["role"], "explorer");
    assert_eq!(inspected["denied_executions"][0]["tool"], "shell");
    assert!(
        inspected["denied_executions"][0]["input"]
            .as_str()
            .unwrap()
            .contains("curl example.com")
    );
    assert_eq!(inspected["metrics"]["tool_calls"]["read"], 1);
    assert_eq!(inspected["metrics"]["denied_requests"], 1);
    assert_eq!(inspected["metrics"]["user_turns"], 4);
    assert_eq!(inspected["cost"]["usd"], 2.0);
    assert!(
        inspected["timeline"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap().contains("delegated to explorer"))
    );
}

#[tokio::test]
async fn projects_filter_the_listing() {
    // Given: a recorded thread in the source repository.
    let fixture = Fixture::new();
    fixture.thread("thread-1").await;

    // When: threads are listed for a sibling directory and for the repository.
    let elsewhere = format!("{}-other", fixture.project().display());
    let other = fixture
        .json("eval_list_threads", json!({"project": elsewhere}))
        .await;
    let same = fixture
        .json(
            "eval_list_threads",
            json!({"project": fixture.project(), "limit": 1}),
        )
        .await;

    // Then: only the repository's listing holds it.
    assert!(other["threads"].as_array().unwrap().is_empty());
    assert_eq!(same["threads"][0]["thread_id"], "thread-1");
}

#[tokio::test]
async fn samples_are_pinned_with_known_roles_and_only_for_replayable_threads() {
    // Given: a replayable thread and one started outside git.
    let fixture = Fixture::new();
    fixture.thread("thread-1").await;
    let outside = fixture.recorded.source.dir.path().join("plain");
    std::fs::create_dir(&outside).unwrap();
    fixture
        .recorded
        .conversation("plain", &outside.canonicalize().unwrap())
        .await;

    // When: samples are saved with an unknown role, for the unreplayable thread,
    // and for the replayable thread with roles named in several ways.
    let unknown = fixture
        .call(
            "eval_save_sample",
            json!({"thread_id": "thread-1", "problem": "slow", "focus_roles": ["Janitor"]}),
        )
        .await;
    let plain = fixture
        .call(
            "eval_save_sample",
            json!({"thread_id": "plain", "problem": "slow"}),
        )
        .await;
    let saved = fixture
        .json(
            "eval_save_sample",
            json!({
                "thread_id": "thread-1",
                "problem": " skipped the failing test ",
                "focus_roles": ["Worker", "roles.planner", "planner", "WebResearcher"],
            }),
        )
        .await;

    // Then: the first two are refused with their reasons and the last is pinned
    // under role addresses.
    assert!(unknown.is_error && unknown.content.contains("Janitor"));
    assert!(plain.is_error && plain.content.contains("not_git_repository"));
    assert_eq!(saved["pinned"], "thread-1");
    let listed = fixture.json("eval_list_threads", json!({})).await;
    let pinned = listed["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|thread| thread["thread_id"] == "thread-1")
        .unwrap();
    assert_eq!(pinned["sample"]["problem"], "skipped the failing test");
    assert_eq!(
        pinned["sample"]["focus_roles"],
        json!(["worker", "roles.planner", "roles.web_researcher"])
    );

    // When: the sample is removed twice.
    let removed = fixture
        .call("eval_remove_sample", json!({"thread_id": "thread-1"}))
        .await;
    let again = fixture
        .call("eval_remove_sample", json!({"thread_id": "thread-1"}))
        .await;

    // Then: the first removal unpins it and the second reports that nothing was pinned.
    assert!(!removed.is_error);
    assert!(again.is_error);
}

fn manifest(finished: bool) -> Manifest {
    Manifest {
        thread_id: "thread-1".into(),
        source_db: "/nowhere/evorch-events.db".into(),
        start: StartSummary {
            project_root: "/project".into(),
            repository: "/project".into(),
            repo_prefix: String::new(),
            head_commit: "abc".into(),
            head_ref: None,
            diff_bytes: 0,
            untracked_entries: 0,
            captured_at_ns: 1,
        },
        original_turns: Vec::new(),
        problem: Some("skipped the failing test".into()),
        sample: None,
        verify: None,
        candidate_overlay: None,
        swapped_roles: Vec::new(),
        common_overlay: None,
        changes: Default::default(),
        pins: None,
        configurations: vec!["baseline".into(), "candidate".into()],
        repeat: 1,
        simulator: BindingSummary {
            source: "agents.worker".into(),
            binding: RoleBindingConfig::default(),
        },
        budget: EvalBudgetConfig::default(),
        started_at: "2026-10-20T00:00:00.000Z".into(),
        finished_at: finished.then(|| "2026-10-20T00:20:00.000Z".into()),
        runs: vec![RunEntry {
            label: "baseline".into(),
            index: 1,
            dir: "runs/baseline-1".into(),
            nonce: "nonce".into(),
            observed: None,
            started_at: "2026-10-20T00:00:00.000Z".into(),
            finished_at: finished.then(|| "2026-10-20T00:10:00.000Z".into()),
            status: None,
        }],
    }
}

fn evaluation_report() -> Report {
    let verdict = |winner, reason: &str| AspectVerdict {
        winner,
        reason: reason.into(),
    };
    Report {
        thread_id: "thread-1".into(),
        problem: Some("skipped the failing test".into()),
        checks: None,
        verify: None,
        configurations: vec!["baseline".into(), "candidate".into()],
        candidate_overlay: None,
        swapped_roles: Vec::new(),
        repeat: 1,
        budget: EvalBudgetConfig::default(),
        simulator: BindingSummary {
            source: "agents.worker".into(),
            binding: RoleBindingConfig::default(),
        },
        judge: BindingSummary {
            source: "agents.orchestrator".into(),
            binding: RoleBindingConfig::default(),
        },
        prices: PriceSource {
            catalog_fetched_at: None,
            note: "configured prices".into(),
        },
        runs: Vec::new(),
        unfinished: Vec::new(),
        costs: vec![crate::report::ConfigurationCost {
            label: "candidate".into(),
            runs: 1,
            cost: Cost {
                unreported: Vec::new(),
                unrecorded: Vec::new(),
                unfinished: Vec::new(),
                usd: 1.5,
                api_equivalent_usd: 1.5,
                unpriced: Vec::new(),
            },
        }],
        overhead: Overhead::default(),
        pairs: vec![PairReport {
            index: 1,
            baseline: "baseline-1".into(),
            candidate: "candidate-1".into(),
            verdicts: vec![AspectResult {
                aspect: "problem".into(),
                winner: Preferred::Candidate,
                basis: crate::judge::Basis::Agreed,
                baseline_first: verdict(Winner::B, &"ran the test ".repeat(200)),
                candidate_first: verdict(Winner::A, "ran the test"),
            }],
            judging_error: None,
            process: Some(ProcessAnalysis {
                time_and_tokens: "faster".into(),
                detours: "none".into(),
                delegation: "same".into(),
                affected_roles: "worker".into(),
                difference: "ran the test first".into(),
            }),
            process_error: None,
        }],
        tally: Vec::new(),
        warnings: Vec::new(),
        changes: Default::default(),
        breakdown: Default::default(),
        generated_at: "2026-10-20T00:30:00.000Z".into(),
    }
}

// Use the production configuration route without changing the runner's environment.
pub(super) fn with_known_value(case: &str, value: &str, failure: &str) -> bool {
    let case = case.split_once("::").expect("test name includes crate").1;
    if std::env::var("EVORCH_WINDOW_TEST").as_deref() == Ok(case) {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", case, "--nocapture"])
        .env_clear()
        // The tool-level fixture needs git, including in a Nix dev shell.
        .env("PATH", std::env::var_os("PATH").expect("test tool path"))
        .env("EVORCH_WINDOW_TEST", case)
        .env("OPENAI_API_KEY", value)
        .output()
        .expect("start isolated evaluation test");
    assert!(output.status.success(), "{failure}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "isolated test did not run"
    );
    false
}

#[tokio::test]
async fn uncut_candidate_is_capped_after_redaction_and_keeps_its_notice() {
    use crate::inspection::{GROUP_SCHEMA, GROUPS_DIR, GroupRecord, OVERLAY_FILE};
    let value = ["cap", " test"].concat();
    let case = concat!(
        module_path!(),
        "::uncut_candidate_is_capped_after_redaction_and_keeps_its_notice"
    );
    if !with_known_value(
        case,
        &value,
        "uncut candidate exceeded the display cap after redaction or lost its notice",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let id = "candidate-cap";
    let dir = fixture.user.path().join("eval").join(GROUPS_DIR).join(id);
    std::fs::create_dir_all(&dir).expect("create evaluation group");
    let record = GroupRecord {
        schema: GROUP_SCHEMA,
        id: id.into(),
        run_id: "run-test".into(),
        started_at: "2026-10-20T00:00:00.000Z".into(),
        candidate: dir.join(OVERLAY_FILE),
        members: Vec::new(),
        finished_at: None,
        notice: None,
    };
    record.save();
    let pad = "界".repeat(ANALYSIS_CHARS - value.chars().count());
    let raw = format!("{value}{pad}");
    let expanded = secret_guard::SecretRedactor::with_known_values([value.clone()])
        .redact(&raw)
        .text;
    assert!(
        raw.chars().count() == ANALYSIS_CHARS && expanded.chars().count() > ANALYSIS_CHARS,
        "fixture must fit before but not after redaction"
    );
    std::fs::write(&record.candidate, raw).expect("write uncut overlay");
    let shown = fixture.call("eval_report", json!({"group": id})).await;
    assert!(!shown.is_error, "evaluation group result failed");
    assert!(
        shown.has_agent_redactions(),
        "uncut candidate lost its ToolResult redaction fact"
    );
    let body: Value =
        serde_json::from_str(&shown.content).expect("evaluation group result must be JSON");
    let candidate = body["candidate"].as_str().expect("displayed candidate");
    let expected: String = expanded.chars().take(ANALYSIS_CHARS).collect();
    assert!(
        candidate == expected,
        "uncut candidate exceeded the display cap after redaction or lost its head"
    );
}

#[tokio::test]
async fn reports_are_listed_summarized_and_read_only_under_the_evaluation_directory() {
    // Given: a reported evaluation, one still running, and a report outside eval/.
    let fixture = Fixture::new();
    let root = fixture.user.path().join("eval");
    let done = root.join("20261020-000000-thread-1");
    let running = root.join("20261021-000000-thread-1");
    let outside = fixture.user.path().join("elsewhere");
    for dir in [&done, &running, &outside] {
        std::fs::create_dir_all(dir).unwrap();
    }
    output::write_json(&done.join(output::MANIFEST_FILE), &manifest(true)).unwrap();
    output::write_json(&done.join(output::REPORT_JSON_FILE), &evaluation_report()).unwrap();
    output::write_json(&running.join(output::MANIFEST_FILE), &manifest(false)).unwrap();
    output::write_json(
        &outside.join(output::REPORT_JSON_FILE),
        &evaluation_report(),
    )
    .unwrap();

    // When: evaluations are listed, then each directory is read.
    let listed = fixture.json("eval_report", json!({})).await;
    let summary = fixture
        .json("eval_report", json!({"dir": "20261020-000000-thread-1"}))
        .await;
    let progress = fixture
        .json("eval_report", json!({"dir": running.display().to_string()}))
        .await;
    let escaped = fixture
        .call("eval_report", json!({"dir": "../elsewhere"}))
        .await;
    let absolute = fixture
        .call("eval_report", json!({"dir": outside.display().to_string()}))
        .await;

    // Then: the listing is newest first with progress.
    assert_eq!(listed["evaluations"][0]["dir"], "20261021-000000-thread-1");
    assert_eq!(listed["evaluations"][0]["report"], false);
    assert_eq!(listed["evaluations"][1]["report"], true);

    // Then: the report is summarized with bounded reasons and cost marks.
    let verdict = &summary["pairs"][0]["verdicts"][0];
    assert_eq!(verdict["winner"], "candidate");
    assert!(
        verdict["baseline_first_reason"]
            .as_str()
            .unwrap()
            .chars()
            .count()
            <= REASON_CHARS + 1
    );
    assert_eq!(summary["costs"]["candidate"]["api_equivalent"], true);
    assert_eq!(
        summary["pairs"][0]["process"]["difference"],
        "ran the test first"
    );

    // Then: an unfinished evaluation reports its progress and outside paths are refused.
    assert_eq!(progress["report"], Value::Null);
    assert_eq!(progress["progress"]["finished_runs"], 0);
    assert!(escaped.is_error);
    assert!(absolute.is_error);
}

#[test]
fn a_json_result_is_protected_by_its_decoded_values_and_reports_it() {
    let secret = ["AK", "IA", "ABCDEFGHIJKLMNOP"].concat();
    let result = respond(Ok(serde_json::json!({"diff": format!("+key\n{secret}")})));
    let safe = !result.content.contains(&secret);
    assert!(safe, "the escaped result kept the credential");
    assert!(
        result.has_agent_redactions(),
        "the redaction was not reported"
    );
}

#[test]
fn a_json_result_without_a_credential_is_unchanged() {
    let value = serde_json::json!({"b": ["x\ny"], "a": 1});
    let expected = value.to_string();
    let result = respond(Ok(value));
    assert!(result.content == expected, "the result changed");
    assert!(!result.has_agent_redactions());
}
