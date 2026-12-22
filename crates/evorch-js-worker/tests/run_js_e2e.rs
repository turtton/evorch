//! `run_js` against the real `evorch-js-worker` process (ADR 0039).
//!
//! The worker runs through `DirectSandbox` here so the tests do not depend on
//! the platform sandbox; `production_*` runs it in the production sandbox
//! (bubblewrap, or Seatbelt on macOS) and is ignored by default.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use event_bus::EventBus;
use sandbox::DirectSandbox;
use serde_json::{Value, json};
use tools::tools::run_js::{
    ChildCall, ChildOutcome, RunJs, RunJsHost, WorkerLauncher, description, normalize,
};
use tools::{ToolExecutionContext, ToolExecutor};

struct TestHost {
    executor: Arc<ToolExecutor>,
    names: Vec<String>,
    seen: Mutex<Vec<String>>,
    settings: config::RunJsConfig,
}

impl std::fmt::Debug for TestHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TestHost")
    }
}

#[async_trait::async_trait]
impl RunJsHost for TestHost {
    fn tool_names(&self) -> Vec<String> {
        self.names.clone()
    }

    fn settings(&self) -> config::RunJsConfig {
        self.settings.clone()
    }

    fn shares_wave(&self, name: &str) -> bool {
        matches!(name, "read" | "grep")
    }

    async fn call(&self, call: ChildCall) -> ChildOutcome {
        let child_id = format!("{}/{}", call.parent_call_id, call.seq);
        self.seen.lock().unwrap().push(child_id.clone());
        let ctx = ToolExecutionContext {
            run_id: "run-e2e".into(),
            parent_call_id: Some(call.parent_call_id.clone()),
            ..Default::default()
        };
        match self
            .executor
            .execute(&ctx, &call.name, &child_id, call.args.clone())
            .await
        {
            Ok(result) => ChildOutcome {
                is_error: result.is_error,
                result: Ok(normalize::normalize(&call.name, &call.args, &result).into_value()),
                paths: Vec::new(),
                written: Vec::new(),
                failure: None,
                warning: None,
            },
            Err(error) => ChildOutcome {
                result: Err(error.agent_message()),
                is_error: true,
                paths: Vec::new(),
                written: Vec::new(),
                failure: Some(error.agent_message()),
                warning: None,
            },
        }
    }
}

fn worker_binary() -> PathBuf {
    PathBuf::from(
        std::env::var("CARGO_BIN_EXE_evorch-js-worker").expect("CARGO_BIN_EXE_evorch-js-worker"),
    )
}

struct Fixture {
    executor: Arc<ToolExecutor>,
    host: Arc<TestHost>,
}

fn fixture(launcher: WorkerLauncher) -> Fixture {
    fixture_with_tools(launcher, &["read", "grep"])
}

fn fixture_with_tools(launcher: WorkerLauncher, names: &[&str]) -> Fixture {
    fixture_limited(
        launcher,
        names,
        config::RunJsConfig::default().max_tool_calls,
    )
}

fn fixture_limited(launcher: WorkerLauncher, names: &[&str], max_tool_calls: u32) -> Fixture {
    let mut executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(256)),
        Arc::new(DirectSandbox::new_unchecked()),
        None,
    );
    executor
        .register(Arc::new(RunJs::with_launcher(launcher)))
        .unwrap();
    let executor = Arc::new(executor);
    let host = Arc::new(TestHost {
        executor: Arc::clone(&executor),
        names: names.iter().map(|name| (*name).to_owned()).collect(),
        seen: Mutex::new(Vec::new()),
        settings: config::RunJsConfig {
            max_tool_calls,
            ..config::RunJsConfig::default()
        },
    });
    Fixture { executor, host }
}

fn direct_launcher() -> WorkerLauncher {
    WorkerLauncher::injected(
        Arc::new(DirectSandbox::new_unchecked()),
        worker_binary(),
        Vec::new(),
    )
}

async fn run_code(fixture: &Fixture, code: &str, timeout_ms: Option<u64>) -> tools::ToolResult {
    let ctx = ToolExecutionContext {
        run_id: "run-e2e".into(),
        run_js_host: Some(fixture.host.clone()),
        ..Default::default()
    };
    let mut args = json!({"code": code});
    if let Some(timeout_ms) = timeout_ms {
        args["timeout_ms"] = timeout_ms.into();
    }
    fixture
        .executor
        .execute(&ctx, "run_js", "call-1", args)
        .await
        .unwrap()
}

fn run_detail(result: &tools::ToolResult) -> Value {
    result.detail.as_ref().unwrap()["run_js"].clone()
}

#[tokio::test]
async fn console_object_after_an_escaped_newline_is_protected_in_delivery() {
    let result = run_code(
        &fixture(direct_launcher()),
        r#"
        const sample = ["gh", "p_", "Q".repeat(36)].join("");
        const object = { nested: ["\n" + sample] };
        console.log("before", object, "after");
        console.log("stringified", JSON.stringify(object));
        console.log("pretty", JSON.stringify(object, null, 2));
        "#,
        None,
    )
    .await;

    assert!(!result.is_error, "the worker must succeed");
    assert!(
        !result.content.contains(&"Q".repeat(36)),
        "the shape after a JSON newline escape survived in the delivered console"
    );
    let marker = "[REDACTED:github-token]";
    let line = format!(r#"{{"nested":["\n{marker}"]}}"#);
    assert!(
        result.content.starts_with(&format!(
            "before {line} after\nstringified {line}\npretty {{\n  \"nested\": [\n    \"\\n{marker}\"\n  ]\n}}\n"
        )),
        "console text outside the matched spans must keep its original formatting"
    );
    assert!(result.has_agent_redactions() && !result.agent_body_omitted());
}

#[tokio::test]
async fn ordinary_console_display_is_preserved_without_parsing_it_as_json() {
    let result = run_code(
        &fixture(direct_launcher()),
        r#"
        const cycle = {};
        cycle.self = cycle;
        const error = new Error("ordinary error");
        error.stack = "Error: ordinary error\n    at sample";
        let serializations = 0;
        let deep = 0;
        for (let i = 0; i < 200; i++) deep = [deep];
        print("before", { value: "\ud800" }, deep, cycle, error, "after");
        print();
        console.log({ toJSON() { serializations++; return "ordinary"; } });
        return serializations;
        "#,
        None,
    )
    .await;

    let deep = format!("{}0{}", "[".repeat(200), "]".repeat(200));
    let expected = format!(
        "before {{\"value\":\"\\ud800\"}} {deep} [object Object] Error: ordinary error\n    at sample after\n\n\"ordinary\"\n=> 1\n"
    );
    assert!(!result.is_error);
    assert!(
        result.content.starts_with(&expected),
        "the ordinary display bytes changed"
    );
    assert!(!result.has_agent_redactions() && !result.agent_body_omitted());
    assert!(run_detail(&result)["limit_hit"].is_null());
}

#[tokio::test]
async fn tools_read_returns_the_normalised_first_page_and_a_continuation() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("long.txt");
    let text: String = (1..=700).map(|line| format!("line {line}\n")).collect();
    std::fs::write(&path, &text).unwrap();
    let fixture = fixture(direct_launcher());

    let result = run_code(
        &fixture,
        &format!(
            "const r = await tools.read({{path: {path:?}}}); return [r.ok, r.truncated, r.next.offset, r.text.split('\\n').length];",
            path = path.to_string_lossy()
        ),
        None,
    )
    .await;

    assert!(!result.is_error, "{}", result.content);
    assert!(
        result.content.starts_with("=> [true,true,301,301]"),
        "{}",
        result.content
    );
    assert!(result.content.ends_with("[run_js: 1 calls, 0 failed]"));
    // The child's text never reaches the model.
    assert!(!result.content.contains("line 2\n"));
    assert_eq!(run_detail(&result)["calls"][0]["name"], "read");
}

#[tokio::test]
async fn the_pages_readtext_follows_do_not_count_toward_the_call_limit() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("long.txt");
    let text: String = (1..=700).map(|line| format!("line {line}\n")).collect();
    std::fs::write(&path, &text).unwrap();
    // One call is allowed; the file takes three pages.
    let fixture = fixture_limited(direct_launcher(), &["read"], 1);

    let result = run_code(
        &fixture,
        &format!(
            "const text = await readText({:?}); return text.split('\\n').length;",
            path.display().to_string()
        ),
        None,
    )
    .await;

    assert!(!result.is_error, "{}", result.content);
    assert!(result.content.contains("=> 701\n"), "{}", result.content);
    let calls = run_detail(&result)["calls"].as_array().unwrap().len();
    assert!(calls >= 3, "every page was a call: {calls}");
    assert_eq!(run_detail(&result)["calls_failed"], 0);

    // A program that names a page the host never offered (it offered 301) is not given that.
    let invented = run_code(
        &fixture,
        &format!(
            "const a = await tools.read({{path: {0:?}}}); const b = await tools.read({{path: {0:?}, offset: 601}}); return [a.ok, b.ok];",
            path.display().to_string()
        ),
        None,
    )
    .await;
    assert!(
        invented.content.contains("tool call limit of 1"),
        "{}",
        invented.content
    );
}

#[tokio::test]
async fn read_text_assembles_every_page() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("long.txt");
    let text: String = (1..=700).map(|line| format!("line {line}\n")).collect();
    std::fs::write(&path, &text).unwrap();
    let fixture = fixture(direct_launcher());

    let result = run_code(
        &fixture,
        &format!(
            "const text = await readText({path:?}); print(text.length); return text.endsWith('line 700\\n');",
            path = path.to_string_lossy()
        ),
        None,
    )
    .await;

    assert!(!result.is_error, "{}", result.content);
    assert!(
        result
            .content
            .starts_with(&format!("{}\n=> true", text.len())),
        "{}",
        result.content
    );
    let calls = run_detail(&result)["calls"].as_array().unwrap().len();
    assert_eq!(calls, 3, "700 lines are read in pages of 300");
    assert_eq!(
        fixture.host.seen.lock().unwrap().as_slice(),
        ["call-1/1", "call-1/2", "call-1/3"]
    );
}

#[tokio::test]
async fn exceptions_report_user_code_line_numbers() {
    let fixture = fixture(direct_launcher());
    let result = run_code(
        &fixture,
        "const a = 1;\nconst b = 2;\nthrow new Error(\"boom\");",
        None,
    )
    .await;
    assert!(result.is_error);
    assert!(result.content.contains("Error: boom"), "{}", result.content);
    assert!(result.content.contains("run_js:3"), "{}", result.content);
}

#[tokio::test]
async fn an_infinite_loop_is_stopped_at_the_deadline() {
    let fixture = fixture(direct_launcher());
    let result = run_code(&fixture, "for (;;) {}", Some(300)).await;
    assert!(result.is_error);
    assert!(result.content.contains("timed out"), "{}", result.content);
    let detail = run_detail(&result);
    assert_eq!(detail["timed_out"], true);
    assert_eq!(detail["limit_hit"], "timeout");
}

#[tokio::test]
async fn a_worker_that_cannot_start_fails_the_call_instead_of_running_unsandboxed() {
    let fixture = fixture(WorkerLauncher::injected(
        Arc::new(DirectSandbox::new_unchecked()),
        PathBuf::from("/nonexistent/evorch-js-worker"),
        Vec::new(),
    ));
    let result = run_code(&fixture, "return 1;", None).await;
    assert!(result.is_error);
    assert!(
        result.content.starts_with("run_js is unavailable"),
        "{}",
        result.content
    );
}

/// Needs bubblewrap with user namespaces, or Seatbelt on macOS; `cargo test -- --ignored` to run.
#[tokio::test]
#[ignore = "requires the production sandbox"]
async fn production_worker_runs_without_workspace_or_environment() {
    // SAFETY: this test binary runs this test alone with --ignored and no other
    // thread reads the variable concurrently.
    unsafe { std::env::set_var("EVORCH_JS_WORKER", worker_binary()) };
    let fixture = fixture(WorkerLauncher::production());
    let result = run_code(
        &fixture,
        "return [typeof process, typeof require, typeof fetch];",
        None,
    )
    .await;
    assert!(!result.is_error, "{}", result.content);
    assert!(
        result
            .content
            .starts_with("=> [\"undefined\",\"undefined\",\"undefined\"]"),
        "{}",
        result.content
    );
}

#[tokio::test]
async fn the_examples_in_the_description_run_as_written() {
    let directory = tempfile::tempdir().unwrap();
    let paths: Vec<String> = ["a.rs", "b.rs", "c.rs"]
        .iter()
        .map(|name| directory.path().join(name).to_string_lossy().into_owned())
        .collect();
    std::fs::write(&paths[0], "unsafe { OldName }\n").unwrap();
    std::fs::write(&paths[1], "fn safe() {}\n").unwrap();
    std::fs::write(&paths[2], "OldName again\n").unwrap();
    let with_paths = |example: &str| {
        ["a.rs", "b.rs", "c.rs"]
            .iter()
            .zip(&paths)
            .fold(example.to_owned(), |code, (name, path)| {
                code.replace(&format!("\"{name}\""), &format!("{path:?}"))
            })
    };
    let fixture = fixture_with_tools(direct_launcher(), &["read", "grep", "edit", "shell"]);

    let found = run_code(&fixture, &with_paths(description::EXAMPLES[0]), None).await;
    assert!(!found.is_error, "{}", found.content);
    // The matching lines only, with their file and line number.
    assert!(
        found
            .content
            .contains(&format!("=> {}:1: unsafe {{ OldName }}\n", paths[0])),
        "{}",
        found.content
    );
    assert!(!found.content.contains("fn safe"), "{}", found.content);

    let edited = run_code(&fixture, &with_paths(description::EXAMPLES[1]), None).await;
    assert!(!edited.is_error, "{}", edited.content);
    assert!(
        edited.content.contains(&format!("{}: true", paths[0])),
        "{}",
        edited.content
    );
    assert_eq!(
        std::fs::read_to_string(&paths[0]).unwrap(),
        "unsafe { NewName }\n"
    );
    assert_eq!(
        std::fs::read_to_string(&paths[1]).unwrap(),
        "fn safe() {}\n"
    );
    assert_eq!(
        std::fs::read_to_string(&paths[2]).unwrap(),
        "NewName again\n"
    );

    // Counting is the shell's job: the example runs in a repository of two crates, one
    // of whose directories has a space in its name (a split on whitespace gets that wrong).
    let repository = tempfile::tempdir().unwrap();
    for (name, lines) in [("alpha space", 3), ("beta", 5), ("beta/nested", 2)] {
        let directory = repository.path().join("crates").join(name);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("lib.rs"), "x\n".repeat(lines)).unwrap();
    }
    std::fs::write(
        repository.path().join("crates/alpha space/with space.rs"),
        "x\n".repeat(4),
    )
    .unwrap();
    for args in [["init", "-q"], ["add", "."]] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(repository.path())
            .status()
            .unwrap();
        assert!(status.success());
    }
    let counted = run_code(
        &fixture,
        &description::EXAMPLES[2].replace(
            "{ command: \"git ls-files",
            &format!(
                "{{ cwd: {:?}, command: \"git ls-files",
                repository.path().display().to_string()
            ),
        ),
        None,
    )
    .await;
    assert!(!counted.is_error, "{}", counted.content);
    assert!(
        counted
            .content
            .contains("=> {\"alpha space\":7,\"beta\":7}"),
        "{}",
        counted.content
    );
}

/// `git ls-files -z` style output: NUL bytes reach the program, in the whole text of
/// an output the model-facing result would have cut to a preview.
#[tokio::test]
async fn a_child_shell_keeps_nul_bytes_and_the_whole_text_for_the_program() {
    let fixture = fixture_with_tools(direct_launcher(), &["shell"]);

    let small = run_code(
        &fixture,
        "const r = await tools.shell({command: \"printf 'a\\\\0b\\\\0c'\"}); return JSON.stringify([r.text.length, r.text.split('\\0').length]);",
        None,
    )
    .await;
    assert!(small.content.contains("=> [5,3]"), "{}", small.content);

    let large = run_code(
        &fixture,
        "const r = await tools.shell({command: \"seq 1 20000 | tr '\\\\n' '\\\\0'\"}); const parts = r.text.split('\\0').filter(Boolean); return JSON.stringify([r.truncated, r.next, parts.length, parts[0], parts[parts.length - 1]]);",
        None,
    )
    .await;
    assert!(
        large
            .content
            .contains("=> [false,null,20000,\"1\",\"20000\"]"),
        "{}",
        large.content
    );
}

/// The worker is a target, never a caller of the process guard: it runs a program to its
/// `done` message with no bundle at all, and with an inherited variable naming a bundle that does
/// not exist (nothing in it reads that variable).
#[cfg(target_os = "linux")]
#[test]
fn the_worker_completes_without_a_guard_bundle() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("evorch-js-worker");
    std::fs::copy(worker_binary(), &exe).unwrap();
    // A real target entry, without a bundle beside it or inside the sandbox.
    for bundle in [Some("/missing"), None] {
        let mut command = Command::new(&exe);
        match bundle {
            Some(bundle) => command.env("EVORCH_PROCESS_GUARD_BUNDLE", bundle),
            None => command.env_remove("EVORCH_PROCESS_GUARD_BUNDLE"),
        };
        let mut worker = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        worker.stdin.take().unwrap().write_all(b"{\"type\":\"run\",\"code\":\"return 23\",\"timeout_ms\":30000,\"memory_limit_bytes\":67108864,\"tools\":[]}\n").unwrap();
        let output = worker.wait_with_output().unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        assert!(
            output.stderr.is_empty(),
            "the worker logs nothing: {:?}",
            output.stderr
        );
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.lines()
                .any(|line| serde_json::from_str::<Value>(line).is_ok_and(
                    |message| message["type"] == "done"
                        && message["value"] == 23
                        && message["error"].is_null()
                        && message["timed_out"] == false
                )),
            "{text}"
        );
    }
}
