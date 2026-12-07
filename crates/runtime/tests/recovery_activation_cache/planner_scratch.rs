//! A Planner with a dedicated scratch (#1550) keeps its tool catalog, instructions and cache
//! prefix: across ordinary turns after a prototype, across a normal restore, and across
//! verified planned handoffs from a build before the mark and from the same build.
use super::*;

/// The Planner's own file tools and shell, as the standard set registers them; the run's
/// policy decides which of them its catalog shows.
pub(super) fn extra_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(tools::Shell::new(Arc::new(
            sandbox::DirectSandbox::new_unchecked(),
        ))),
        Arc::new(tools::Edit),
        Arc::new(tools::Write),
    ]
}

struct DirectFactory;

impl runtime::SandboxFactory for DirectFactory {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

pub(super) fn sandboxed(h: &Harness) -> Sandboxed {
    let root = h._directory.path().join("planner-project");
    std::fs::create_dir_all(&root).unwrap();
    Sandboxed {
        root,
        factory: Arc::new(DirectFactory),
    }
}

fn tool_names(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            tool["name"]
                .as_str()
                .or_else(|| tool["function"]["name"].as_str())
                .unwrap()
                .to_owned()
        })
        .collect()
}

fn assert_catalog(request: &Value, scratch: bool) {
    let names = tool_names(request);
    for tool in ["shell", "write", "edit"] {
        assert_eq!(names.iter().any(|name| name == tool), scratch, "{tool}");
    }
    for tool in ["apply_patch", "submit_plan", "delegate"] {
        assert!(!names.iter().any(|name| name == tool), "{tool}");
    }
}

// Given: a delegated Planner with a dedicated scratch that prototyped with its shell and
//        finished
// When: the core restarts onto a build with other instructions and the parent's later inputs
//       restore the Planner by a normal restore, twice
// Then: every Planner request carries the same catalog, System, settings and affinity, history
//       only grows, the dedicated note is sent once, the restore is not refused and is no
//       cache boundary, and each request reads the whole previous one
#[tokio::test]
async fn planner_scratch_turns_and_a_normal_restore_reuse_one_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        let label = wire.path();
        let h = harness_with_wire(
            wire,
            vec![
                text_response("parent ready"),
                call("prototype", "shell", json!({"command": "echo measured"})),
                text_response("plan v1"),
                text_response("parent notes the plan"),
                text_response("restored"),
                text_response("parent notes the restore"),
                text_response("after restore"),
                text_response("parent notes it again"),
            ],
            1_000_000,
            Arc::new(BulkRead),
            Vec::new(),
            None,
            0.9,
            |_| {},
        );
        let current = settings(&h);
        let config = storage::StorageConfig {
            db_path: h._directory.path().join("planner-scratch.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let (old, _, mut receiver) = build_process(
            &h,
            &current,
            &storage,
            &config,
            Arc::new(BulkRead),
            extra_tools(),
            None,
            contract_prompts(),
            Some(sandboxed(&h)),
        );
        let parent = old
            .delegate_chat(
                "planner-thread",
                Role::Orchestrator,
                "Coordinate".into(),
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        through_phase(&mut receiver, parent, AgentRunPhase::Waiting).await;
        let planner = old
            .delegate_background_as_child(
                parent,
                Role::Planner,
                "Plan it",
                RunConfig {
                    planner_scratch: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let mut events = through_phase(&mut receiver, planner, AgentRunPhase::Done).await;
        old.wait(planner).await.unwrap();
        // The finished Planner reports to its parent, which takes one turn for the notice.
        through_phase(&mut receiver, parent, AgentRunPhase::Waiting).await;
        old.stop(parent, runtime::StopScope::SelfOnly).unwrap();
        through_phase(&mut receiver, parent, AgentRunPhase::Stopped).await;
        old.wait(parent).await.unwrap();
        super::super::plan_cache::age_record(&config, parent);

        // The successor process knows nothing of the first run's memory.
        let (new, _, mut receiver) = build_process(
            &h,
            &current,
            &storage,
            &config,
            Arc::new(BulkRead),
            extra_tools(),
            None,
            successor_prompts(),
            Some(sandboxed(&h)),
        );
        new.resume_chat(
            parent,
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
        through_phase(&mut receiver, parent, AgentRunPhase::Waiting).await;
        for text in ["After the restart", "Once more"] {
            new.send_agent_message(
                parent,
                planner,
                event_bus::AgentMessageKind::Send,
                text,
                None,
            )
            .unwrap();
            events.extend(through_phase(&mut receiver, planner, AgentRunPhase::Done).await);
            new.wait(planner).await.unwrap();
            through_phase(&mut receiver, parent, AgentRunPhase::Waiting).await;
        }

        let mut requests = h
            .mock
            .recorded_requests()
            .into_iter()
            .filter(|request| request.path == wire.path())
            .map(|request| request.body)
            .collect::<Vec<_>>();
        assert_eq!(requests.len(), 8, "{label}");
        for parent_turn in [7, 5, 3, 0] {
            requests.remove(parent_turn);
        }
        assert_catalog(&requests[0], true);
        assert!(requests[1].to_string().contains("measured"));
        let history = if matches!(wire, Wire::ChatCompletions) {
            "messages"
        } else {
            "input"
        };
        let stable = |request: &Value| {
            let mut object = request.as_object().unwrap().clone();
            object.remove(history);
            object
        };
        for request in &requests {
            assert_eq!(request["tools"], requests[0]["tools"], "{label}: catalog");
            assert_eq!(stable(request), stable(&requests[0]), "{label}: stable");
            let text = request.to_string();
            assert!(text.contains(CONTRACT_BASELINE), "{label}");
            assert!(
                !text.contains(SUCCESSOR_BASELINE),
                "{label}: the restored run regenerated its instructions"
            );
            assert_eq!(
                text.matches("this run's own scratch").count(),
                1,
                "{label}: the dedicated scratch note is sent once"
            );
        }
        for pair in requests.windows(2) {
            assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
        }
        assert!(
            matches!(wire, Wire::ChatCompletions) || !requests[0]["prompt_cache_key"].is_null(),
            "{label}: the request carries an affinity key"
        );

        let usage = completed_requests(&events, planner);
        assert_eq!(usage.len(), requests.len(), "{label}");
        for index in 1..usage.len() {
            assert!(
                usage[index].1 >= usage[index - 1].0,
                "{label}: request {index} must read the whole previous request: {usage:?}"
            );
        }
        assert_eq!(h.mock.remaining_scripts(), 0);
    }
}

// Given: a Planner of a build before the mark (the old catalog), and one holding a dedicated
//        scratch
// When: the core restarts by a verified planned handoff, from a build before the mark and
//       from the same build
// Then: the run is not refused, its catalog is the saved one with no tools-only boundary, and
//       the next turn reuses the prefix (the shared handoff scenario asserts these)
#[tokio::test]
async fn planned_handoff_keeps_a_planner_catalog_from_before_the_mark_and_with_it() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::PlannerLegacy).await;
        recover_case(false, true, false, false, wire, SchemaCase::PlannerScratch).await;
    }
}
