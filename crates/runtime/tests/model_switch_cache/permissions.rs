//! A role-chain switch to another model may rebuild the new member's request, but the run keeps
//! its permissions (AGENTS.md "Role-chain model switch"): the new member's calls are judged by
//! the same boundary as the old member's, which this test reads from execution results.

use std::path::Path;

use super::*;

const FIRST: &str = "first-model";
const SECOND: &str = "second-model";

fn read_file(model: &str, call: &str, path: &Path) -> ScriptedResponse {
    ScriptedResponse::tool_call(
        &format!("response-{call}"),
        model,
        0,
        call,
        "read",
        [json!({ "path": path }).to_string()],
    )
}

/// The result of `call` as the member that made it was sent it.
fn tool_result(requests: &[Value], call: &str) -> Value {
    requests
        .iter()
        .flat_map(|request| request["messages"].as_array().unwrap())
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == call)
        .unwrap_or_else(|| panic!("no result for {call}"))["content"]
        .clone()
}

// Given: a worker chain of two members that serve different models, in a project with one
//        read-write allowed directory and no escalation
// When: the first member reads a file in the allowed directory and one outside every region,
//       then fails, and the second member reads the same two files
// Then: each read of the second member has the outcome the same read of the first had: the
//       allowed file is read and the other one is refused as outside the sandbox boundary
#[tokio::test]
async fn a_switch_to_another_model_keeps_what_the_run_may_open() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let allowed = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let project_root = project.path().canonicalize().unwrap();
    let allowed_dir = allowed.path().canonicalize().unwrap();
    let allowed_file = allowed_dir.join("allowed.txt");
    let outside_file = outside.path().canonicalize().unwrap().join("outside.txt");
    std::fs::write(&allowed_file, "allowed-content").unwrap();
    std::fs::write(&outside_file, "outside-content").unwrap();
    let first = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            read_file(FIRST, "first-allowed", &allowed_file),
            read_file(FIRST, "first-outside", &outside_file),
            ScriptedResponse::text_stream("first-reply", FIRST, ["read"]),
        ],
        vec![FIRST.into()],
    );
    let second = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            read_file(SECOND, "second-allowed", &allowed_file),
            read_file(SECOND, "second-outside", &outside_file),
            ScriptedResponse::text_stream("second-reply", SECOND, ["read again"]),
        ],
        vec![SECOND.into()],
    );
    let config = Config::load_standalone_text(&format!(
        r#"
        [providers.first]
        type = "openai-compatible"
        base_url = "{}"
        api_key_env = "{KEY_ENV}"
        models = [{{ id = "{FIRST}", enabled = true }}]
        default_model = "{FIRST}"
        [providers.second]
        type = "openai-compatible"
        base_url = "{}"
        api_key_env = "{KEY_ENV}"
        models = [{{ id = "{SECOND}", enabled = true }}]
        default_model = "{SECOND}"
        [routing.routes]
        first = [{{ profile = "first" }}]
        second = [{{ profile = "second" }}]
        [agents.worker]
        models = [{{ route = "first" }}, {{ route = "second" }}]
    "#,
        first.base_url(),
        second.base_url()
    ))
    .unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let mut receiver = bus.subscribe();
    let (factory, _mounts) = support::recording_factory();
    let runtime = compose_runtime(RuntimeComposition {
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(home.path().join("config")),
        config: &config,
        bus: bus.clone(),
        executor: Arc::new(ToolExecutor::with_standard_tools(
            bus.clone(),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        )),
        credential_store: Arc::new(
            FileCredentialStore::open(home.path().join("credentials")).unwrap(),
        ),
        env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
        model_source: ModelSource::Configured,
        workspace: Some(
            runtime::WorkspaceSeam::with_factory(project_root.clone(), factory).unwrap(),
        ),
    })
    .unwrap()
    .runtime
    .with_sandbox_root(project_root.clone());
    runtime.set_sandbox_escalation(config::EscalationApproval::Off, false);
    runtime.set_project_allowed_directories(project_root.clone(), vec![allowed_dir]);
    let review = support::ReviewStorage::new();
    review.attach(&runtime);
    let run = runtime.delegate_background(
        Role::Worker,
        "Read the two files".into(),
        RunConfig {
            interactive: true,
            project_root: Some(project_root),
            ..Default::default()
        },
    );
    let mut through = async |phase: AgentRunPhase| loop {
        let event = receiver.recv().await.unwrap();
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = &event.kind
            && run_id == &run.to_string()
        {
            if matches!(
                to,
                AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
            ) {
                assert_eq!(*to, phase, "unexpected terminal phase: {reason:?}");
            }
            if *to == phase {
                break;
            }
        }
    };
    through(AgentRunPhase::Waiting).await;
    // The first member has no script left, so the next turn fails over to the second one.
    runtime.send_message(run, "Read them again".into()).unwrap();
    through(AgentRunPhase::Done).await;

    let on_first = chat_requests(&first);
    let on_second = chat_requests(&second);
    assert!(on_first.iter().all(|request| request["model"] == FIRST));
    assert!(on_second.iter().all(|request| request["model"] == SECOND));
    assert_eq!(first.remaining_scripts() + second.remaining_scripts(), 0);
    for (before, after) in [
        ("first-allowed", "second-allowed"),
        ("first-outside", "second-outside"),
    ] {
        assert_eq!(
            tool_result(&on_second, after),
            tool_result(&on_first, before),
            "{after} has the outcome {before} had"
        );
    }
    let allowed = tool_result(&on_second, "second-allowed").to_string();
    assert!(allowed.contains("allowed-content"), "{allowed}");
    let refused = tool_result(&on_second, "second-outside").to_string();
    assert!(
        refused.contains("outside the sandbox boundary") && !refused.contains("outside-content"),
        "{refused}"
    );
}
