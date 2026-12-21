//! Test the packaged tools with their production launchers and job ledger.
#![cfg(windows)]
#[path = "windows_js/coreutils.rs"]
mod coreutils;
#[path = "windows_js/git.rs"]
mod git;
#[path = "windows_js/lua.rs"]
mod lua;
#[path = "windows_js/search.rs"]
mod search;
use sandbox::SpawnLedger;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, timeout};
use tools::tools::run_js::{
    WorkerLauncher,
    protocol::{read_message, write_message},
    worker::{LaunchError, WorkerConnection},
};

// Lua's cancellation test needs an exclusive window to verify that both
// installation pins are released. Other worker tests still run in parallel.
static LUA_INSTALLATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// The shell handle allocator belongs to the process. build.ps1 owns and
// removes this private installation after every test in the harness exits.
fn configure_shell_handles() {
    let handles = std::env::current_exe().unwrap().with_file_name("handles");
    tools::set_shell_job_handle_dir(handles).unwrap();
}

async fn launch(ledger: &SpawnLedger) -> Result<WorkerConnection, LaunchError> {
    WorkerLauncher::production()
        .with_ledger(ledger.clone())
        .launch(
            Instant::now() + Duration::from_secs(20),
            Arc::new(|error| panic!("{error}")),
        )
        .await
}

async fn exercise(ledger: &SpawnLedger, code: &str, wait_for_tool: bool) -> Value {
    let mut worker = launch(ledger).await.unwrap();
    let mut writer = worker.take_writer().unwrap();
    let mut reader = worker.take_reader().unwrap();
    let frame = json!({"type":"run","code":code,"timeout_ms":5000,"memory_limit_bytes":67108864,"tools":["read"]});
    write_message(&mut writer, &frame).await.unwrap();
    let mut pending = Vec::<Value>::new();
    loop {
        let Some(msg) = read_message::<Value, _>(&mut reader).await.unwrap() else {
            worker.settle_stderr().await;
            panic!("worker died: {}", worker.stderr_tail());
        };
        match msg["type"].as_str().unwrap() {
            "tool_call" => {
                assert_eq!(msg["name"], "read");
                if wait_for_tool {
                    assert!(
                        timeout(
                            Duration::from_millis(200),
                            read_message::<Value, _>(&mut reader)
                        )
                        .await
                        .is_err()
                    );
                    return Value::Null;
                }
                pending.push(msg);
                if pending.len() == 2 {
                    for call in pending.drain(..).rev() {
                        write_message(&mut writer,&json!({"type":"tool_result","id":call["id"],"result":call["args"]["path"]})).await.unwrap();
                    }
                }
            }
            "done" => {
                assert!(!wait_for_tool, "expected a pending tool call, got {msg}");
                return msg;
            }
            _ => panic!("unexpected message {msg}"),
        }
    }
}

#[tokio::test]
async fn verified_worker_runs_without_host_capabilities_and_reaps_on_drop() {
    let ledger = SpawnLedger::new();
    if std::env::var_os("EVORCH_TEST_JS_REFUSAL").is_some()
        || option_env!("EVORCH_WINDOWS_JS_SHA256").is_none()
    {
        assert!(std::env::var_os("EVORCH_TEST_JS_REQUIRED").is_none());
        let Err(LaunchError::Failed(reason)) = launch(&ledger).await else {
            panic!("expected an interpreter authentication failure");
        };
        let expected =
            std::env::var("EVORCH_TEST_JS_REFUSAL").unwrap_or_else(|_| "no packaged".into());
        assert!(reason.contains(&expected), "{reason}");
        assert_eq!(ledger.child_stats().registered, 0);
        return;
    }
    let harness = std::env::current_exe().unwrap();
    let temp = tempfile::tempdir_in(harness.parent().unwrap()).unwrap();
    let copy = temp.path().join("test.exe");
    std::fs::copy(&harness, &copy).unwrap();
    let check = |program: &std::path::Path, expected: &str| {
        let mut command = std::process::Command::new(program);
        command
            .args([
                "--exact",
                "verified_worker_runs_without_host_capabilities_and_reaps_on_drop",
            ])
            .env_remove("EVORCH_TEST_JS_REQUIRED")
            .env("EVORCH_TEST_JS_REFUSAL", expected);
        if expected == "cannot override" {
            command.env("EVORCH_JS_WORKER", "untrusted.exe");
        }
        assert!(command.status().unwrap().success());
    };
    check(&copy, "cannot authenticate");
    std::fs::write(
        temp.path().join("evorch-js-worker.exe"),
        b"incompatible worker",
    )
    .unwrap();
    check(&copy, "does not match");
    check(&harness, "cannot override");

    timeout(Duration::from_secs(75), async {
        let done = exercise(
            &ledger,
            "return await Promise.all([tools.read({path:'一'}), tools.read({path:'二'})])",
            false,
        )
        .await;
        assert_eq!(done["value"], json!(["一", "二"]), "{done}");
        let denied = exercise(
            &ledger,
            "return [typeof process,typeof require,typeof fetch,typeof tools.shell]",
            false,
        )
        .await;
        assert_eq!(
            denied["value"],
            json!(["undefined", "undefined", "undefined", "undefined"]),
            "{denied}"
        );
        let oom = exercise(
            &ledger,
            "return new ArrayBuffer(128*1024*1024).byteLength",
            false,
        )
        .await;
        assert!(oom["error"].is_object(), "{oom}");
        let timed = exercise(&ledger, "while(true){}", false).await;
        assert_eq!(timed["timed_out"], true, "{timed}");
        // End the host wait while WASI stdin is blocked on an unanswered tool.
        exercise(&ledger, "return await tools.read({path:'blocked'})", true).await;
    })
    .await
    .unwrap();
    let stats = ledger.child_stats();
    assert_eq!(stats.registered, 5);
    assert_eq!(stats.reaped, 5);
    assert_eq!(stats.unconfirmed, 0);
}

// The real interpreter issues a tool call, the test host routes it to the
// production shell, and the ordinary result normalizer returns it to JS.
mod isolated {
    use super::*;
    use tools::{
        Tool, ToolExecutionContext,
        tools::{
            RunJs, Shell,
            run_js::{ChildCall, ChildOutcome, RunJsHost, normalize::normalize},
        },
    };

    use std::sync::atomic::{AtomicUsize, Ordering};

    const COMMANDS: [&str; 5] = [
        "type input.txt",
        "findstr isolated input.txt",
        "type input.txt | findstr isolated | sort | findstr /i ISOLATED",
        "fd -e txt | rg input -",
        "git ls-files | rg input - | sort",
    ];
    struct Host {
        shell: Shell,
        calls: AtomicUsize,
    }
    impl std::fmt::Debug for Host {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("isolated shell")
        }
    }

    #[async_trait::async_trait]
    impl RunJsHost for Host {
        fn settings(&self) -> config::RunJsConfig {
            config::RunJsConfig::default()
        }
        fn tool_names(&self) -> Vec<String> {
            vec!["shell".into()]
        }
        fn shares_wave(&self, _: &str) -> bool {
            false
        }
        async fn call(&self, call: ChildCall) -> ChildOutcome {
            assert_eq!(call.name, "shell");
            let index = self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(call.args, json!({"command": COMMANDS[index]}));
            let result = self.shell.execute(call.args.clone()).await.unwrap();
            ChildOutcome {
                result: Ok(normalize("shell", &call.args, &result).into_value()),
                is_error: result.is_error,
                paths: vec![],
                written: vec![],
                failure: None,
                warning: None,
            }
        }
        async fn drain_children(&self, _: &str) -> Result<(), String> {
            self.shell
                .drain_shell_jobs("")
                .await
                .map_err(|e| e.to_string())
        }
    }

    #[tokio::test]
    async fn packaged_worker_can_read_a_project_through_the_isolated_shell() {
        if std::env::var_os("EVORCH_TEST_JS_REQUIRED").is_none() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        super::configure_shell_handles();
        let project = root.path().join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("input.txt"), "isolated-result\r\n").unwrap();
        std::fs::write(project.join("other.txt"), "omitted\r\n").unwrap();
        super::git::track_input(&project);
        let ledger = SpawnLedger::new();
        let policy =
            sandbox::platform::detect_owned(sandbox::SandboxConfig::new(project.clone()), &ledger)
                .unwrap();
        let shell = Shell::new(policy)
            .with_spawn_ledger(ledger.clone())
            .with_default_cwd(project);
        let js = RunJs::new();
        js.set_spawn_ledger(ledger.clone());
        let host = Arc::new(Host {
            shell,
            calls: AtomicUsize::new(0),
        });
        let ctx = ToolExecutionContext {
            run_id: "test".into(),
            call_id: Some("parent".into()),
            run_js_host: Some(host.clone()),
            ..Default::default()
        };
        let result = js.execute_with_context(&ctx,json!({
            "code": r#"
                const v=await tools.shell({command:'type input.txt'});
                if (!v.ok) throw new Error(v.text);
                const line=await tools.shell({command:'findstr isolated input.txt'});
                if (!line.ok || v.text.trim()!==line.text.trim()) throw new Error(line.text);
                const pipe=await tools.shell({command:'type input.txt | findstr isolated | sort | findstr /i ISOLATED'});
                if (!pipe.ok || pipe.text.trim()!==line.text.trim()) throw new Error(pipe.text);
                const search=await tools.shell({command:'fd -e txt | rg input -'});
                if (!search.ok || !search.text.includes('input.txt')) throw new Error(search.text);
                const tracked=await tools.shell({command:'git ls-files | rg input - | sort'});
                if (!tracked.ok || !tracked.text.includes('input.txt') || tracked.text.includes('other.txt')) throw new Error(tracked.text);
                return pipe.text.trim().toUpperCase();
            "#,
            "timeout_ms":30000,
        })).await.unwrap();
        assert!(
            !result.is_error && result.content.contains("ISOLATED-RESULT"),
            "{}",
            result.content
        );
        let stats = ledger.child_stats();
        assert_eq!(host.calls.load(Ordering::SeqCst), COMMANDS.len());
        // The worker and one Job for each shell invocation, including pipelines.
        assert_eq!(stats.registered, COMMANDS.len() as u64 + 1);
        assert_eq!(stats.reaped, stats.registered);
        assert_eq!(stats.unconfirmed, 0);
    }
}
