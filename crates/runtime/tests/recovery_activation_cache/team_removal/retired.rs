//! Old Team snapshots and actual Team wire catalogs.
use super::*;

const REMOVED: [&str; 3] = ["task_claim", "task_complete", "finding_append"];

#[tokio::test]
async fn previous_team_runs_are_refused_and_old_tools_are_not_offered_or_executable() {
    let wire = Wire::ChatCompletions;
    let retired = recorded(wire, "team");
    let [coordinator, worker] = retired.as_slice() else {
        panic!("both old Team roles")
    };
    let mut coordinator = coordinator.clone();
    let old_delegate = delegate_wire(wire, &mut coordinator);
    let (normal_description, _) = old_delegate["description"]
        .as_str()
        .unwrap()
        .split_once(" In team mode ")
        .expect("old coordinator guidance");
    old_delegate["description"] = json!(normal_description);
    old_delegate["parameters"] = without_retired_task(&old_delegate["parameters"]);
    let old_worker = worker["tools"].as_array().unwrap();
    for name in REMOVED {
        assert!(
            old_worker
                .iter()
                .any(|tool| tool["function"]["name"] == name)
        );
    }
    let expected_worker = old_worker
        .iter()
        .filter(|t| !REMOVED.contains(&t["function"]["name"].as_str().unwrap()))
        .cloned()
        .collect::<Vec<_>>();
    let h = harness_for(wire, [
        call("retired-null", "delegate", json!({"target":{"role":"worker"},"prompt":"no spawn","task":null})),
        call("retired-object", "delegate", json!({"target":{"role":"worker"},"prompt":"no spawn","task":{"id":"old", "paths":[]}})),
        text_response("coordinator done"),
    ].into_iter().chain(REMOVED.into_iter().map(|name| call(name, name, json!({"task_id":"old","generation":1,"content":"old","evidence":"test"})))).chain([text_response("worker done")]).collect());
    let config = copy_db(&h, "team");
    let storage = storage::Storage::open(config.clone()).unwrap();
    let (runtime, _, _) =
        process_with_read(&h, &settings(&h), &storage, &config, Arc::new(BulkRead));
    for (role, expected) in [
        ("Orchestrator", "Team runs cannot be restored"),
        ("Worker", "team_task"),
    ] {
        let id: RunId = sql_value(
            &config.db_path,
            &format!("SELECT run_id FROM run_contexts WHERE role='{role}'"),
        )
        .parse()
        .unwrap();
        let error = runtime
            .resume_chat(id, resume_config())
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{role}: {error}");
    }
    assert!(runtime.list_agents().is_empty());
    assert!(bodies(&h).is_empty());
    let root = runtime.delegate_background(
        Role::Orchestrator,
        "check catalog".into(),
        RunConfig::default(),
    );
    assert_eq!(runtime.wait(root).await.unwrap(), AgentRunPhase::Done);
    let child = runtime
        .delegate_background_as_child(root, Role::Worker, "check catalog", RunConfig::default())
        .unwrap();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    assert_eq!(
        runtime.list_agents().len(),
        2,
        "new delegate calls with task must not spawn"
    );
    let new = bodies(&h);
    super::reminder_tools_schema::add_to_recorded(
        wire,
        &mut coordinator["tools"],
        &new[0]["tools"],
    );
    super::super::ask_user_schema::take_rewritten_wire(wire, &mut coordinator["tools"]);
    super::super::planner_delegate_description::take_rewritten_wire(&mut coordinator["tools"]);
    super::super::lane_brief_description::take_rewritten_wire(&mut coordinator["tools"]);
    super::super::lane_close_archive_description::take_rewritten_wire(&mut coordinator["tools"]);
    super::super::lane_detach_description::take_rewritten_wire(&mut coordinator["tools"]);
    super::super::candidate_send_description::take_rewritten_wire(&mut coordinator["tools"]);
    crate::module_fix_delegate_fixture::take_rewritten_wire(&mut coordinator["tools"]);
    super::super::wait_schema::strip_chat_combinators(wire, &mut coordinator["tools"]);
    assert_eq!(coordinator["tools"], new[0]["tools"]);
    let mut expected_worker = Value::Array(expected_worker);
    super::super::ask_user_schema::take_rewritten_wire(wire, &mut expected_worker);
    super::super::planner_delegate_description::take_rewritten_wire(&mut expected_worker);
    super::super::lane_brief_description::take_rewritten_wire(&mut expected_worker);
    super::super::lane_close_archive_description::take_rewritten_wire(&mut expected_worker);
    super::super::lane_detach_description::take_rewritten_wire(&mut expected_worker);
    super::super::wait_schema::strip_chat_combinators(wire, &mut expected_worker);
    assert_eq!(new[3]["tools"], expected_worker);
    let tool_result = |body: &Value, id: &str| {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == id)
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    for id in ["retired-null", "retired-object"] {
        let failure = tool_result(&new[2], id);
        assert!(failure.contains("unknown field `task`"), "{failure}");
    }
    for name in REMOVED {
        let failure = tool_result(new.last().unwrap(), name);
        let expected = runtime::ExecutionPolicy::for_role(Role::Worker)
            .authorize(name)
            .unwrap_err()
            .to_string();
        assert_eq!(failure, expected, "no Team-specific dispatch for {name}");
    }
}
