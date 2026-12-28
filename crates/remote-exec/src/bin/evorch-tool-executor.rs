//! The executor that runs inside a cloud lane environment (ADR 0056). The launcher script
//! of `remote_exec::connect` starts it; its stdin and stdout are the protocol.
//!
//! This binary is the only place that builds tools without an OS sandbox: the environment
//! is the isolation.

use std::process::ExitCode;

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    executor::main()
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
mod executor {
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::sync::Arc;

    use event_bus::EventBus;
    use remote_exec::protocol::{Activation, RejectReason};
    use remote_exec::server::{ServerArgs, ToolFactory};
    use sandbox::{DirectSandbox, SpawnLedger};
    use serde_json::Value;
    use tools::ToolExecutor;

    /// The tools offered in an environment. `run_js` runs in the core, and everything that
    /// outlives a call is not offered.
    const ALLOWED: [&str; 8] = [
        "read",
        "write",
        "edit",
        "apply_patch",
        "grep",
        "code_symbols",
        "git_diff",
        "shell",
    ];
    /// Not passed on to the commands the shell runs.
    const WITHHELD: [&str; 5] = ["_", "SHLVL", "PWD", "OLDPWD", "CDPATH"];

    struct Standard {
        /// The activated environment, for the shell.
        env: Vec<(String, String)>,
    }

    impl ToolFactory for Standard {
        fn prepare(&self, tool: &str, mut args: Value) -> Result<Value, RejectReason> {
            #[cfg(feature = "fault-injection")]
            if test_tools::NAMES.contains(&tool) {
                return Ok(args);
            }
            if !ALLOWED.contains(&tool) {
                return Err(RejectReason::Tool);
            }
            let Some(object) = args.as_object_mut() else {
                return Ok(args);
            };
            // The environment is the isolation: the access a call asks for changes nothing,
            // and no call reaches a review.
            object.remove("sandbox_access");
            object.remove("justification");
            if tool == "shell" {
                let background = object
                    .get("action")
                    .is_some_and(|action| !action.is_null() && action != "start")
                    || object.get("yield_ms").is_some_and(|ms| !ms.is_null());
                if background {
                    return Err(RejectReason::Operation);
                }
                object.insert("sandbox_access".to_owned(), "isolated".into());
            }
            Ok(args)
        }

        fn build(&self, ledger: SpawnLedger, checkout: &Path) -> ToolExecutor {
            let executor = ToolExecutor::with_standard_tools_in(
                Arc::new(EventBus::new(16)),
                Arc::new(DirectSandbox::new_unchecked()),
                Some(checkout.to_path_buf()),
            )
            .with_spawn_ledger(ledger);
            executor.set_shell_environment(self.env.clone());
            #[cfg(feature = "fault-injection")]
            let executor = test_tools::register(executor);
            executor
        }
    }

    fn shell_environment() -> Vec<(String, String)> {
        std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .filter(|(name, _)| !WITHHELD.contains(&name.as_str()) && !name.starts_with("EVORCH_"))
            .collect()
    }

    fn activation(value: &str) -> Option<Activation> {
        let (status, code) = value.split_once(':')?;
        match status {
            "ok" => Some(Activation::Ok),
            "absent" => Some(Activation::Absent),
            "nonzero" => Some(Activation::Nonzero {
                code: code.parse().ok()?,
            }),
            _ => None,
        }
    }

    fn arguments(mut args: impl Iterator<Item = String>) -> Option<ServerArgs> {
        let mut next = |flag: &str| (args.next()? == flag).then(|| args.next())?;
        let root = PathBuf::from(next("--root")?);
        let bid = next("--bid")?;
        let activation = activation(&next("--activation")?)?;
        root.is_absolute().then_some(ServerArgs {
            root,
            bid,
            activation,
        })
    }

    pub(super) fn main() -> ExitCode {
        let mut args = std::env::args().skip(1).peekable();
        if args.peek().is_some_and(|flag| flag == "--build-info") {
            println!("fault_injection={}", cfg!(feature = "fault-injection"));
            return ExitCode::SUCCESS;
        }
        // Nothing is written to stderr, which the provider discards.
        let Some(args) = arguments(args) else {
            return ExitCode::from(64);
        };
        let factory = Standard {
            env: shell_environment(),
        };
        ExitCode::from(remote_exec::server::run(args, Arc::new(factory)))
    }

    /// Tools that only exist with fault injection, to hold a call in a chosen state.
    #[cfg(feature = "fault-injection")]
    mod test_tools {
        use std::io::Write;
        use std::sync::Arc;
        use std::time::Duration;

        use serde_json::Value;
        use tools::{Permissions, Tool, ToolError, ToolExecutor, ToolResult};

        pub(super) const NAMES: [&str; 4] =
            ["test_wait", "test_block", "test_blocking", "test_panic"];
        /// A test reaches into the executor's process only through files, so these tools
        /// poll for their release. Nothing bounds the wait.
        const POLL: Duration = Duration::from_millis(5);

        pub(super) fn register(mut executor: ToolExecutor) -> ToolExecutor {
            for name in NAMES {
                executor
                    .register(Arc::new(TestTool { name }))
                    .expect("test tool schema compiles");
            }
            executor
        }

        fn text(args: &Value, key: &str) -> Option<String> {
            args.get(key)?.as_str().map(str::to_owned)
        }

        /// Writes `line` to a FIFO a test reads, or to a file.
        fn signal(path: Option<&str>, line: &str) {
            if let Some(path) = path {
                std::fs::write(path, line).expect("test signal");
            }
        }

        fn append(path: Option<&str>, line: &str) {
            if let Some(path) = path {
                let mut log = std::fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(path)
                    .expect("test log");
                writeln!(log, "{line}").expect("test log");
            }
        }

        /// Signals when the call's task is dropped.
        struct Dropped(Option<String>);

        impl Drop for Dropped {
            fn drop(&mut self) {
                signal(self.0.as_deref(), "dropped");
            }
        }

        struct TestTool {
            name: &'static str,
        }

        impl TestTool {
            async fn run(&self, args: &Value) {
                let started = text(args, "started");
                let release = text(args, "release");
                let label = text(args, "label").unwrap_or_default();
                match self.name {
                    "test_wait" => {
                        let _dropped = Dropped(text(args, "dropped"));
                        let log = text(args, "log");
                        append(log.as_deref(), &format!("start {label}"));
                        signal(started.as_deref(), "started");
                        let release = release.expect("release path");
                        while !std::path::Path::new(&release).exists() {
                            tokio::time::sleep(POLL).await;
                        }
                        signal(text(args, "then_write").as_deref(), "resumed");
                        append(log.as_deref(), &format!("end {label}"));
                    }
                    // Never yields, so the call can neither be cancelled nor decide before
                    // `release` exists.
                    "test_block" => {
                        signal(started.as_deref(), "started");
                        while release
                            .as_deref()
                            .is_none_or(|path| !std::path::Path::new(path).exists())
                        {
                            std::thread::sleep(POLL);
                        }
                    }
                    "test_blocking" => {
                        let _ = tokio::task::spawn_blocking(move || {
                            signal(started.as_deref(), "started");
                            while release
                                .as_deref()
                                .is_none_or(|path| !std::path::Path::new(path).exists())
                            {
                                std::thread::sleep(POLL);
                            }
                        })
                        .await;
                    }
                    _ => panic!("injected tool panic"),
                }
            }
        }

        #[async_trait::async_trait]
        impl Tool for TestTool {
            fn name(&self) -> &str {
                self.name
            }

            fn schema(&self) -> Value {
                serde_json::json!({ "type": "object" })
            }

            fn permissions(&self) -> Permissions {
                Permissions::process()
            }

            async fn execute(&self, args: Value) -> Result<ToolResult, ToolError> {
                self.run(&args).await;
                Ok(ToolResult::success("released"))
            }
        }
    }
}
