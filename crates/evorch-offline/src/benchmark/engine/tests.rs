use super::*;
use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
use runtime::benchmark::{BenchmarkCheckpoint, BenchmarkRecorder, BenchmarkSelector};
use runtime::{Role, RunConfig};
use sandbox::ledger::FenceState;

struct NoDelegate;

#[async_trait::async_trait]
impl BenchmarkRecorder for NoDelegate {
    async fn capture(&self, _: &BenchmarkCheckpoint) -> Result<(), String> {
        Err("the test root must run its own shell".into())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(windows, ignore = "requires EVORCH_TEST_CHECKER")]
async fn cancelled_benchmark_stops_the_active_shell_and_fences_its_session() {
    let temp = test_support::files::long_tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let user = temp.path().join("user");
    #[cfg(windows)]
    let (sandbox, command) = {
        windows_security::create_private(&workspace).unwrap();
        let image = std::env::var_os("EVORCH_TEST_CHECKER").expect("native shell fixture");
        std::fs::copy(image, workspace.join("slow.exe")).unwrap();
        (SandboxChoice::Production, r".\slow.exe --hold-shell")
    };
    #[cfg(not(windows))]
    let (sandbox, command) = {
        std::fs::create_dir(&workspace).unwrap();
        (SandboxChoice::DirectUnchecked, "sleep 90")
    };
    let shell = serde_json::json!({"command":command, "timeout_ms":120000});
    let mock = StreamingMockOpenAi::spawn_with_models(
        vec![ScriptedResponse::tool_call(
            "shell",
            "gpt-4o",
            0,
            "call-1",
            "shell",
            [shell.to_string()],
        )],
        mock_openai::WriteMode::default(),
        vec!["gpt-4o".into()],
    );
    std::fs::create_dir(&user).unwrap();
    std::fs::write(
        user.join("config.toml"),
        format!(
            r#"
[providers.local]
type = "openai-compatible"
base_url = "{}"
api_key_env = "LOCAL_MOCK_KEY"
models = ["gpt-4o"]
default_model = "gpt-4o"
[[routing.routes.worker]]
profile = "local"
"#,
            mock.base_url()
        ),
    )
    .unwrap();
    let session = compose(
        &workspace,
        Some(user),
        Some(test_support::model_catalog_dir().canonicalize().unwrap()),
        Arc::new(routing::MapEnv::from_iter([("LOCAL_MOCK_KEY", "local")])),
        sandbox,
    )
    .await
    .unwrap();
    let runtime = session
        .runtime
        .clone()
        .with_benchmark_recorder(
            BenchmarkSelector {
                role: Role::Worker,
                category: None,
                occurrence: 1,
            },
            Arc::new(NoDelegate),
        )
        .unwrap();
    let ledger = runtime.spawn_ledger().unwrap();
    let mut children = ledger.watch_children();
    let mut fence = ledger.watch_fence();
    let run = runtime.delegate_background(Role::Worker, "Wait".into(), RunConfig::default());
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            children.borrow_and_update();
            if ledger
                .children()
                .iter()
                .any(|child| child.kind == sandbox::ChildKind::ShellJob)
            {
                break;
            }
            tokio::select! {
                changed = children.changed() => changed.unwrap(),
                phase = runtime.wait(run) => panic!("the shell did not block: {phase:?}"),
            }
        }
        drop(session);
        fence
            .wait_for(|state| *state == FenceState::Closed)
            .await
            .unwrap();
        assert_ne!(runtime.wait(run).await.unwrap(), AgentRunPhase::Done);
        children.wait_for(|state| state.live == 0).await.unwrap();
        ledger
            .watch_workers()
            .wait_for(|state| state.live == 0)
            .await
            .unwrap();
    })
    .await
    .expect("the cancelled session must retire before the slow command exits");
    assert!(ledger.admit().is_err());
    let stats = ledger.child_stats();
    assert!(stats.registered > 0);
    assert_eq!(stats.registered, stats.reaped);
    assert_eq!(stats.unconfirmed, 0);
    assert_eq!(ledger.worker_stats().panicked, 0);
}
