//! A real installed CLI records one foreground chat. Two independent replays
//! must recover its original project even after the live file has changed.
use super::*;
use std::time::Instant;

const PROMPT: &str = "Read example.rs, set SIZE to 9 and check the result.";
const PATH: &str = "example.rs";

fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
        .unwrap()
}

fn captured_thread(config: &Path) -> String {
    let db = rusqlite::Connection::open_with_flags(
        config.join("evorch-events.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (thread, reason, prefix): (String, Option<String>, Option<String>) = db
        .query_row(
            "SELECT thread_id, reason, repo_prefix FROM thread_start_states",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("the installed Core did not record a thread");
    assert_eq!(reason, None);
    assert_eq!(prefix.as_deref(), Some("src/"));
    thread
}

async fn evaluate(
    desktop: &Desktop<'_>,
    thread: &str,
    name: &str,
    verify: &str,
) -> std::process::Output {
    let candidate = desktop.root.join("change.toml");
    fs::write(
        &candidate,
        "[agents.worker.generation]\ntemperature = 0.2\n",
    )
    .unwrap();
    let start = Instant::now();
    let output = timeout(
        Duration::from_secs(150),
        desktop
            .command("evorch")
            .args([
                "eval",
                "run",
                "--thread",
                thread,
                "--repeat",
                "1",
                "--output",
                name,
                "--no-report",
                "--verify",
                verify,
                "--verify-timeout",
                "30",
                "--candidate",
            ])
            .arg(candidate)
            .arg("--user-config")
            .arg(desktop.config)
            .output(),
    )
    .await
    .expect("packaged evaluation timed out")
    .unwrap();
    eprintln!(
        "Evaluation {name} finished in {:?}: {}",
        start.elapsed(),
        String::from_utf8_lossy(&output.stdout)
    );
    if !output.status.success() {
        eprintln!(
            "Evaluation {name} stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    output
}

fn verify_arm(
    dir: &Path,
    info: &Value,
    wire: &[mock_openai::RecordedRequest],
    calls: &[Call],
    marker: &str,
) {
    let arm = dir.join(info["dir"].as_str().unwrap());
    let result = read(&arm.join("outcome.json"));
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["verification"]["passed"], true, "{result}");
    assert!(
        result["verification"]["stdout_tail"]
            .as_str()
            .unwrap()
            .contains(NEW)
    );
    assert_eq!(result["tool_calls"], calls.len());
    assert!(arm.join("evorch.db.closed").is_file());
    assert!(!arm.join("workspace").exists());
    let patch = fs::read_to_string(arm.join("diff.patch")).unwrap();
    for expected in [format!("-{OLD}"), format!("+{NEW}"), FILE.to_owned()] {
        assert!(patch.contains(&expected), "{patch}");
    }
    let evidence = read(&arm.join("replay-evidence.json"));
    assert_eq!(evidence["shell"]["total_starts"], 1, "{evidence}");
    let (simulator, agent) = wire.split_last().unwrap();
    assert!(
        simulator.body["messages"]
            .to_string()
            .contains("You play the user")
    );
    assert!(simulator.body["messages"].to_string().contains(ANSWER));
    let nonce = info["nonce"].as_str().unwrap();
    assert!(!nonce.is_empty());
    for request in agent {
        assert!(
            request.body["messages"]
                .to_string()
                .contains(&format!("Run identifier: {nonce}"))
        );
    }
    let results = verify_loop(agent, marker, PROMPT, calls);
    assert!(
        results[0].contains(marker) && results[0].contains(OLD),
        "{results:?}"
    );
    assert!(
        results[2].contains("exit_code: 0")
            && results[2].contains("true")
            && results[2].contains(NEW),
        "{results:?}"
    );
    let db = rusqlite::Connection::open_with_flags(
        arm.join("evorch.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let rows: Vec<_> = usage(&db)
        .into_iter()
        .filter(|(run, _, _)| !run.starts_with("user-simulator:"))
        .collect();
    assert_reuse(&rows, agent.len());
}

#[tokio::test]
#[ignore = "requires the installed CLI, Core and Git worker in EVORCH_TEST_DESKTOP"]
async fn packaged_core_replays_a_captured_thread_and_verifies_both_arms() {
    let (bin, root, config) = install();
    let root = root.path().canonicalize().unwrap();
    let config = config.canonicalize().unwrap();
    // Start with the worker genuinely missing in a private installation.
    // Other packaged tests run concurrently and never see this directory.
    #[cfg(windows)]
    let isolated = tempfile::tempdir_in(&bin).unwrap();
    #[cfg(windows)]
    for name in ["evorch.exe", "evorch-core.exe"] {
        fs::copy(bin.join(name), isolated.path().join(name)).unwrap();
    }
    let desktop = Desktop {
        #[cfg(windows)]
        bin: isolated.path(),
        #[cfg(unix)]
        bin: &bin,
        root: &root,
        config: &config,
    };
    let repo = root.join("project");
    let project = repo.join("src");
    fs::create_dir(&project).unwrap();
    let marker = sentinel(&root);
    let source = repo.join(FILE);
    fs::write(&source, format!("// {marker}\n{OLD}\n")).unwrap();
    track_source(&repo, true).await;
    let (shell, verify) = if cfg!(windows) {
        (
            "echo %CARGO_NET_OFFLINE% && type example.rs",
            "type example.rs",
        )
    } else {
        (
            "echo \"$CARGO_NET_OFFLINE\" && cat example.rs",
            "cat example.rs",
        )
    };
    let calls = [
        Call {
            id: "read-original",
            name: "read",
            args: json!({"path":PATH}),
        },
        Call {
            id: "change-original",
            name: "edit",
            args: json!({"path":PATH,"old_string":OLD,"new_string":NEW}),
        },
        Call {
            id: "check-edit",
            name: "shell",
            args: json!({"command":shell}),
        },
    ];
    let mut replies = vec![ScriptedResponse::text_stream("captured", MODEL, [ANSWER])];
    for _ in 0..2 {
        replies.extend(agent_turn(&calls));
        replies.push(ScriptedResponse::text_stream(
            "simulator",
            MODEL,
            [r#"{"action":"finish","text":"","reason":"done"}"#],
        ));
    }
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(replies, vec![MODEL.to_owned()]);
    configure(&desktop, &project, &mock.base_url(), "worker");
    let mut server = desktop.command("evorch-core");
    server.env("EVORCH_TEST_KEY", "offline-test-key");
    let core = desktop.start(server).await;
    assert_eq!(record(&desktop, &project, "worker", PROMPT).await, ANSWER);
    let thread = captured_thread(&config);
    let live = "live checkout must stay unchanged\n";
    fs::write(&source, live).unwrap();
    #[cfg(windows)]
    {
        let count = mock.recorded_requests().len();
        // Release activation follows the installed debug qualification.
        if !cfg!(debug_assertions) {
            let blocked = evaluate(&desktop, &thread, "release", verify).await;
            desktop.stop(core).await;
            assert!(!blocked.status.success(), "{blocked:?}");
            let message = format!(
                "{} {}",
                String::from_utf8_lossy(&blocked.stdout),
                String::from_utf8_lossy(&blocked.stderr)
            );
            assert!(
                message.contains("the isolated Windows replay measurement worker is unavailable"),
                "{message}"
            );
            assert_eq!(mock.recorded_requests().len(), count);
            assert_eq!(fs::read_to_string(source).unwrap(), live);
            return;
        }
        for (name, check) in [
            ("missing-worker", verify),
            ("missing-verifier", r".\not-staged.exe"),
        ] {
            let failure = evaluate(&desktop, &thread, name, check).await;
            assert!(!failure.status.success(), "{failure:?}");
            let dir = config.join("eval").join(name);
            let preflight = read(&dir.join("preflight.json"));
            assert_eq!(
                preflight["checks"][0]["label"], "windows_replay",
                "{preflight}"
            );
            let reason = preflight["checks"][0]["error"].as_str().unwrap();
            assert!(
                reason.contains(if name == "missing-worker" {
                    "measurement"
                } else {
                    "verification"
                }),
                "{reason}"
            );
            assert_eq!(
                mock.recorded_requests().len(),
                count,
                "unexpected provider request"
            );
            assert!(!dir.join("preflight-workspace").exists());
            assert!(!dir.join("runs").exists());
            if name == "missing-worker" {
                fs::copy(
                    bin.join("evorch-git-worker.exe"),
                    desktop.bin.join("evorch-git-worker.exe"),
                )
                .unwrap();
            }
        }
    }
    let output = evaluate(&desktop, &thread, "comparison", verify).await;
    desktop.stop(core).await;
    assert!(output.status.success(), "{output:?}");
    let dir = config.join("eval/comparison");
    let manifest = read(&dir.join("manifest.json"));
    assert_eq!(manifest["thread_id"], thread);
    assert!(manifest["finished_at"].is_string());
    assert!(dir.join("preflight.json").is_file());
    assert!(!dir.join("preflight-workspace").exists());
    let runs = manifest["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2, "{manifest}");
    assert_eq!(runs[0]["label"], "baseline");
    assert_eq!(runs[1]["label"], "candidate");
    assert_ne!(runs[0]["nonce"], runs[1]["nonce"]);
    let posts: Vec<_> = mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .collect();
    let width = calls.len() + 2;
    for run in runs {
        let arm = dir.join(run["dir"].as_str().unwrap());
        let result = read(&arm.join("outcome.json"));
        assert_eq!(result["status"], "completed", "{result}");
    }
    assert_eq!(posts.len(), 1 + 2 * width);
    assert_eq!(mock.remaining_scripts(), 0);
    for (arm, wire) in runs.iter().zip(posts[1..].chunks_exact(width)) {
        verify_arm(&dir, arm, wire, &calls, &marker);
    }
    assert_eq!(fs::read_to_string(source).unwrap(), live);
}
