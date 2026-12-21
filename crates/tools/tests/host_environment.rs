//! Reviewed host execution uses the evorch process environment in every shell path.
#[cfg(unix)]
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
use std::{process::Command, sync::Arc, time::Duration};

use async_trait::async_trait;
use event_bus::{EventBus, EventReceiver};
use sandbox::DirectSandbox;
use serde_json::{Value, json};
use tools::tools::shell_escalation::{EscalationDecision, ShellEscalationGate};
use tools::{ToolExecutionContext, ToolExecutor, ToolResult};

const SECRET: &str = "opaque-fixture-credential-94376821";

struct Approve;
#[async_trait]
impl ShellEscalationGate for Approve {
    async fn decide(&self, _: &ToolExecutionContext, _: &str, _: &str) -> EscalationDecision {
        EscalationDecision::Approve
    }
}

fn assert_redacted(result: &ToolResult) {
    assert!(
        !format!("{result:?}").contains(SECRET),
        "credential escaped output redaction"
    );
}

async fn invoke(
    executor: &ToolExecutor,
    context: &ToolExecutionContext,
    events: &mut EventReceiver,
    args: Value,
) -> ToolResult {
    let result = executor
        .execute(context, "shell", "environment", args)
        .await
        .unwrap();
    assert_redacted(&result);
    // Background output can arrive between the two events, even after
    // polling starts. Inspect those chunks too, including for the PTY.
    tokio::time::timeout(Duration::from_secs(5), async {
        for expected in ["ToolStarted", "ToolCompleted"] {
            loop {
                let event = events.recv().await.unwrap();
                assert!(!format!("{event:?}").contains(SECRET));
                if event.kind.subkind_name() == expected {
                    break;
                }
            }
        }
    })
    .await
    .expect("shell event deadline");
    result
}

#[test]
fn reviewed_shell_inherits_environment_and_redacts_pipe_pty_and_job_output() {
    if std::env::var_os("EVORCH_HOST_SHELL_FIXTURE").is_none() {
        #[cfg(unix)]
        let directory = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let directory = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "reviewed_shell_inherits_environment_and_redacts_pipe_pty_and_job_output",
                "--nocapture",
            ])
            .env_clear()
            .env("EVORCH_HOST_SHELL_FIXTURE", "1")
            .env("HOME", "/fixture/host-home")
            .env("GH_CONFIG_DIR", "/fixture/gh-config")
            .env("SSH_AUTH_SOCK", "/fixture/agent.sock")
            .env("HTTPS_PROXY", "http://fixture.invalid:8080")
            .env("EVORCH_CUSTOM_TOOL", "custom-tool-value")
            .env("GH_TOKEN", SECRET);
        #[cfg(unix)]
        {
            child
                .env("EVORCH_OUTPUT_DIR", directory.path())
                .env("XDG_CONFIG_HOME", directory.path().join("config"))
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("EVORCH_NON_UTF8", OsStr::from_bytes(b"native-\xff"));
            // Shell pipes are guard-owned, so the cleared child still needs the bundle.
            if let Some(bundle) = std::env::var_os("EVORCH_PROCESS_GUARD_BUNDLE") {
                child.env("EVORCH_PROCESS_GUARD_BUNDLE", bundle);
            }
        }
        #[cfg(windows)]
        {
            let root = directory.path().join("private");
            windows_security::create_private(&root).unwrap();
            let system = windows_security::system_directory().unwrap();
            let windows = system.parent().unwrap();
            child
                .current_dir(&root)
                .env("SystemRoot", windows)
                .env("WINDIR", windows)
                .env("PATH", &system)
                .env("EVORCH_UNICODE", "日本語の値");
            for key in [
                "LOCALAPPDATA",
                "APPDATA",
                "USERPROFILE",
                "TEMP",
                "TMP",
                "XDG_CONFIG_HOME",
                "EVORCH_OUTPUT_DIR",
            ] {
                child.env(key, &root);
            }
        }
        let result = child.output().unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run_shell_cases());
}

#[cfg(unix)]
fn environment_script(large: bool) -> String {
    let padding = if large {
        "i=0; while [ $i -lt 400 ]; do printf 'padding line %s\\n' \"$i\"; i=$((i+1)); done; "
    } else {
        ""
    };
    format!(
        "{padding}[ \"$EVORCH_NON_UTF8\" = \"$(printf 'native-\\377')\" ] || exit 9; printf '%s\\n' \"$HOME\" \"$GH_CONFIG_DIR\" \"$SSH_AUTH_SOCK\" \"$HTTPS_PROXY\" \"$EVORCH_CUSTOM_TOOL\" \"$GH_TOKEN\""
    )
}

#[cfg(windows)]
fn environment_script(large: bool) -> String {
    let padding = if large {
        "for ($i = 0; $i -lt 400; ++$i) { [Console]::WriteLine((('padding ' * 8) + $i)) }; "
    } else {
        ""
    };
    format!(
        "{padding}foreach ($value in @($env:HOME, $env:GH_CONFIG_DIR, $env:SSH_AUTH_SOCK, $env:HTTPS_PROXY, $env:EVORCH_CUSTOM_TOOL, $env:EVORCH_UNICODE, $env:GH_TOKEN)) {{ [Console]::WriteLine($value) }}"
    )
}

async fn run_shell_cases() {
    #[cfg(windows)]
    tools::set_shell_job_handle_dir(std::env::current_dir().unwrap().join("handles")).unwrap();
    let timeout_ms = if cfg!(windows) { 30_000 } else { 5_000 };
    let deadline = Duration::from_secs(if cfg!(windows) { 40 } else { 10 });
    let bus = Arc::new(EventBus::new(2048));
    let mut events = bus.subscribe();
    let executor = ToolExecutor::with_standard_tools(bus, Arc::new(DirectSandbox::new_unchecked()));
    executor.set_shell_escalation(Arc::new(Approve), sandbox::composition::unsandboxed());
    let context = ToolExecutionContext {
        run_id: "host-environment".into(),
        thread_id: Some("host-environment".into()),
        call_id: None,
        ..Default::default()
    };
    for interactive in [false, true] {
        for job in [false, true] {
            for large in [false, true] {
                let script = environment_script(large);
                let mut args = json!({"command":script, "interactive":interactive, "timeout_ms":timeout_ms, "sandbox_access":"unsandboxed", "justification":"exercise the reviewed host environment fixture"});
                if job {
                    args["yield_ms"] = json!(0);
                }
                let mut result = invoke(&executor, &context, &mut events, args).await;
                assert_redacted(&result);
                if job {
                    let id = result.detail.as_ref().unwrap()["shell_job"]["job_id"].clone();
                    tokio::time::timeout(deadline, async {
                        while result.detail.as_ref().unwrap()["shell_job"]["status"] == "running" {
                            let cursor =
                                result.detail.as_ref().unwrap()["shell_job"]["cursor"].clone();
                            result = invoke(
                                &executor,
                                &context,
                                &mut events,
                                json!({"action":"poll", "job_id":id, "cursor":cursor, "yield_ms":1000}),
                            )
                            .await;
                            assert_redacted(&result);
                        }
                    })
                    .await
                    .expect("job completion deadline");
                    assert_ne!(
                        result.detail.as_ref().unwrap()["shell_job"]["status"],
                        "running"
                    );
                    result = invoke(
                        &executor,
                        &context,
                        &mut events,
                        json!({"action":"poll", "job_id":id, "cursor":0}),
                    )
                    .await;
                }
                assert!(!result.is_error, "{}", result.content);
                let output = if large {
                    let path = result.detail.as_ref().unwrap()["output_artifact"]["path"]
                        .as_str()
                        .unwrap();
                    #[cfg(windows)]
                    let _root = {
                        let root = tools::output::output_root_path().unwrap();
                        assert!(std::path::Path::new(path).starts_with(&root));
                        windows_security::open_private(&root).unwrap()
                    };
                    std::fs::read_to_string(path).unwrap()
                } else {
                    result.content.clone()
                };
                assert!(!output.contains(SECRET));
                #[cfg(windows)]
                assert!(output.contains("日本語の値"), "{output}");
                for expected in [
                    "/fixture/host-home",
                    "/fixture/gh-config",
                    "/fixture/agent.sock",
                    "http://fixture.invalid:8080",
                    "custom-tool-value",
                    "[REDACTED:known-credential-value]",
                ] {
                    assert!(
                        output.contains(expected),
                        "missing {expected}, interactive={interactive}, job={job}, large={large}: {output}"
                    );
                }
            }
        }
    }
}
