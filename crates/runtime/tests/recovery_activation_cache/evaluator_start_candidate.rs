//! `eval_start`'s `candidate` input now tells that an `[eval_candidate]` table can replace prompt
//! bodies. A conversation that already ran a read-only tool under the previous definition resumes
//! on a build whose catalog differs only in that text, and whose instruction catalog differs too:
//! one tools-only, one-request cache boundary on the Evaluator path. The real Evaluator tools
//! supply the new definition; only catalog selection of the predecessor is emulated, as for the
//! other catalog changes in this suite.
use super::*;
use crate::evaluator_start_candidate_fixture::{
    PREDECESSOR_CANDIDATE, PREDECESSOR_DESCRIPTION, START, predecessor_schema,
};
use eval::evaluator::{EvaluatorContext, EvaluatorHost};

struct NoHost;
impl EvaluatorHost for NoHost {
    fn deliver_notice(&self, _: &str, _: &str) -> Result<String, String> {
        Err("no run receives notices in this test".into())
    }
    fn reload_config(&self) -> Result<(), String> {
        Ok(())
    }
}

/// The definition of `eval_start` among the request's tools, on any wire.
fn definition(request: &Value) -> &Value {
    let tool = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == START || tool["function"]["name"] == START)
        .expect("eval_start is in the request's tools");
    if tool["function"].is_object() {
        &tool["function"]
    } else {
        tool
    }
}

#[tokio::test]
async fn evaluator_start_candidate_change_is_one_tools_only_boundary_and_reuses_the_new_prefix() {
    for wire in [Wire::Responses, Wire::Codex] {
        non_handoff(wire).await;
    }
}

async fn non_handoff(wire: Wire) {
    let h = harness_with_wire(
        wire,
        vec![
            read_response(0),
            text_response("saved"),
            text_response("resumed"),
            text_response("reuse"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let mut current = settings(&h);
    let route = current.routing.routes["orchestrator"].clone();
    current.routing.routes.insert("evaluator".into(), route);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("evaluator-candidate.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let user = h._directory.path().join("evaluator-user");
    std::fs::create_dir_all(&user).unwrap();
    let tools = eval::evaluator::tools(EvaluatorContext {
        database: config.db_path.clone(),
        storage: storage.handle(),
        user_config_dir: user,
        catalog_dir: None,
        bus: Arc::new(EventBus::new(16)),
        host: Arc::new(NoHost),
        cli: None,
    });
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        evaluator_start_candidate: true,
        ..Default::default()
    });
    let (old, _, mut old_receiver) = process_with_tools_and_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        tools.clone(),
        Some(predecessor),
    );
    let run = old
        .delegate_chat(
            "evaluator-candidate",
            Role::Evaluator,
            "Would another worker prompt have found it?".into(),
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut events = through_phase(&mut old_receiver, run, AgentRunPhase::Waiting).await;
    old.stop(run, runtime::StopScope::SelfOnly).unwrap();
    events.extend(through_phase(&mut old_receiver, run, AgentRunPhase::Stopped).await);
    old.wait(run).await.unwrap();
    super::super::plan_cache::age_record(&config, run);

    let (new, _, mut receiver) = process_with_prompts(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        tools.clone(),
        None,
        successor_prompts(),
    );
    new.resume_chat(
        run,
        RunConfig {
            conversation: true,
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
    )
    .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Continue after the catalog update".into())
        .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Continue to verify prefix reuse".into())
        .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();

    let requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == wire.path())
        .map(|request| super::flat_tools_body(request.body))
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 4);
    let (sent, before, after, reuse) = (&requests[0], &requests[1], &requests[2], &requests[3]);

    // The previous build's request carried the read-only result; it is in the sent prefix.
    assert!(
        before.to_string().contains("result-0: 日本語とASCII"),
        "the first request after the tool call carries its result"
    );
    assert_ne!(sent["input"], before["input"]);

    // Only the candidate input of eval_start differs, and each side carries its build's text:
    // the previous one written out in the fixture, the new one the production tool declares.
    let production = tools.iter().find(|tool| tool.name() == START).unwrap();
    let successor = production.schema()["properties"]["candidate"]["description"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(production.description(), PREDECESSOR_DESCRIPTION);
    assert_ne!(successor, PREDECESSOR_CANDIDATE);
    let mut unchanged = production.schema();
    unchanged["properties"]["candidate"]["description"] = PREDECESSOR_CANDIDATE.into();
    assert_eq!(unchanged, predecessor_schema(), "only that text changed");
    let candidate = |request: &Value| {
        definition(request)["parameters"]["properties"]["candidate"]["description"].clone()
    };
    assert_eq!(candidate(before), PREDECESSOR_CANDIDATE);
    assert_eq!(candidate(after), successor.as_str());
    let (old_text, new_text) = (
        Value::from(PREDECESSOR_CANDIDATE).to_string(),
        Value::from(successor).to_string(),
    );
    let old_tools = before["tools"].to_string();
    assert_eq!(old_tools.matches(&old_text).count(), 1);
    assert_eq!(
        after["tools"].to_string(),
        old_tools.replace(&old_text, &new_text),
        "only the candidate description changes"
    );

    // Sent history (with its ToolResult) is an unchanged prefix, and the instructions of the
    // build that sent it stay although the successor's catalog says otherwise.
    let (old_input, new_input) = (
        before["input"].as_array().unwrap(),
        after["input"].as_array().unwrap(),
    );
    assert!(
        old_input.len() < new_input.len() && &new_input[..old_input.len()] == old_input.as_slice(),
        "the catalog change must not rewrite sent history"
    );
    for request in &requests {
        let wire_text = request.to_string();
        assert!(wire_text.contains(CONTRACT_BASELINE), "{wire_text}");
        assert!(
            !wire_text.contains(SUCCESSOR_BASELINE),
            "a resumed run regenerated its instructions"
        );
    }

    // Affinity is a real key and the same one before and after the boundary.
    let key = after["prompt_cache_key"].as_str().unwrap_or_default();
    assert!(!key.is_empty(), "the request carries no prompt_cache_key");
    for request in &requests {
        assert_eq!(request["prompt_cache_key"], after["prompt_cache_key"]);
    }
    let stable = |request: &Value| {
        let mut object = request.as_object().unwrap().clone();
        object.remove("tools");
        object.remove("input");
        object
    };
    assert_eq!(stable(before), stable(after));

    // The next turn reuses the new prefix.
    assert_eq!(reuse["tools"], after["tools"]);
    assert_append_only(wire.protocol(), after, reuse).unwrap();
    assert_append_only(wire.protocol(), sent, before).unwrap();

    // The input-derived cache agrees: only the boundary request is cold, and the next one
    // reads the whole previous request.
    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), requests.len());
    assert_eq!(usage[1].1, usage[0].0, "the old build reuses its prefix");
    assert!(
        usage[2].1 < usage[1].0,
        "the changed catalog is a one-request cold boundary"
    );
    assert_eq!(usage[3].1, usage[2].0);
    assert_eq!(h.mock.remaining_scripts(), 0);
}
