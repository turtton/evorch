//! ADR 0046 PR4: the plan-review wording in the `delegate` schema changes (the three verdicts
//! replace "returns the agreed design constraints"), so a restart onto this build is a tools-only
//! boundary. `predecessor-plan-review-verdict-tool.json` is the actual predecessor spec.
//! The role presets also change; a restored run keeps the system text it was sent, and only a
//! run started by this build carries the new text.
use super::*;
use providers::ToolSpec;

const OLD_ORCHESTRATOR_TEXT: &str = "再審査は改訂版を添付した新しい Reviewer への delegate で行い";
const NEW_ORCHESTRATOR_TEXT: &str = "承認・条件付き承認・差し戻しの三値";
/// The GUI's conversation link scheme the presets of this build tell agents to write. The
/// predecessor fixture is not updated: it is the build that had no such sentence.
const LINK_SCHEME: &str = "evorch://";

pub(super) fn old_tools(current: &[ToolSpec]) -> Vec<ToolSpec> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-plan-review-verdict-tool.json");
    let predecessor: ToolSpec = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    current
        .iter()
        .map(|tool| {
            if tool.name == "delegate" {
                predecessor.clone()
            } else {
                tool.clone()
            }
        })
        .collect()
}

/// The schema with every `description` removed: what is left is the structure a model fills in.
pub(super) fn without_descriptions(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, value)| !(*key == "description" && value.is_string()))
                .map(|(key, value)| (key.clone(), without_descriptions(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(without_descriptions).collect()),
        other => other.clone(),
    }
}

fn reviewer_branch(tool: &ToolSpec) -> &Value {
    tool.input_schema["properties"]["target"]["anyOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|branch| branch["properties"]["role"]["const"] == "reviewer")
        .unwrap()
}

pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
) {
    assert_eq!(old, super::nullable_oracle::predecessor(old_tools(new)));
    let recorded = old;
    // Only the expectation carries the mark the current build gives these tools.
    let mut old = super::nullable_oracle::expected_all(old);
    // The Worker branch came later; `module_fix_category` proves it against its own predecessor.
    crate::module_fix_delegate_fixture::take_rewritten(&mut old);
    let old = &old;
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new));
    let before = old.iter().find(|tool| tool.name == "delegate").unwrap();
    let after = new.iter().find(|tool| tool.name == "delegate").unwrap();
    // Top-level text is unchanged. Compare the verdict wording apart from later removals.
    assert_eq!(
        before.description,
        after
            .description
            .strip_suffix(&format!(
                " {}",
                crate::module_fix_delegate_fixture::plan_omit::NEW_PLAN_SENTENCE
            ))
            .expect("the plan sentence is the last change")
    );
    let after_schema = plan_link_tools::without_plan_link(&after.input_schema);
    let old_without_task = team_removal::without_retired_task(&before.input_schema);
    assert_ne!(old_without_task, after_schema);
    assert_eq!(
        without_descriptions(&old_without_task),
        without_descriptions(&after_schema)
    );
    let old_branch = reviewer_branch(before);
    let new_branch = reviewer_branch(after);
    let old_criteria = old_branch["properties"]["category"]["description"]
        .as_str()
        .unwrap();
    let new_criteria = new_branch["properties"]["category"]["description"]
        .as_str()
        .unwrap();
    assert!(old_criteria.contains("for an approved plan returns the agreed design constraints"));
    assert!(new_criteria.contains("conditional approval"));
    assert!(!new_criteria.contains("agreed design constraints"));
    assert!(
        old_branch["description"]
            .as_str()
            .unwrap()
            .contains("also returns agreed design constraints")
    );
    assert!(
        !new_branch["description"]
            .as_str()
            .unwrap()
            .contains("design constraints;")
    );
    output_attachment_schema::assert_tools_only(wire, requests, boundary, recorded, new);
}

#[tokio::test]
async fn planned_plan_review_verdict_schema_boundary_reuses_the_successor_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        // The same build cannot claim a schema change: refused before any HTTP request.
        recover_case(
            false,
            true,
            false,
            false,
            wire,
            SchemaCase::PlanReviewVerdict,
        )
        .await;
        recover_case(
            false,
            true,
            true,
            false,
            wire,
            SchemaCase::PlanReviewVerdict,
        )
        .await;
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::PlanReviewVerdictUnchanged,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn non_handoff_plan_review_verdict_schema_boundary_reuses_the_successor_prefix() {
    output_attachment_schema::non_handoff_schema_case_with(
        || wait_schema::PredecessorCatalog {
            plan_review_verdict: true,
            ..Default::default()
        },
        old_tools,
        assert_transition,
    )
    .await;
}

pub(super) fn production_prompts(user_dir: Option<&std::path::Path>) -> Arc<SystemPromptCatalog> {
    Arc::new(
        runtime::prompt::build_catalog(&runtime::prompt::CatalogBuildInput {
            config: &Config::default(),
            user_presets_dir: user_dir,
            available_agents: &[],
            available_skills: &[],
        })
        .unwrap(),
    )
}

/// The bundled presets of the build that sent the history are replaced by the pre-PR4
/// `role-orchestrator.md` (copied from origin/main a5710142). A restart onto the current
/// bundled presets keeps that text on every request of the restored run, and changes neither
/// tools nor prefix; a run the current build starts carries the new text.
#[tokio::test]
async fn restored_run_keeps_its_presets_and_only_a_new_run_gets_the_new_ones() {
    // The link guidance is in the system text of a run this build starts, once per preset.
    let new_prompts = production_prompts(None);
    for role in [Role::Orchestrator, Role::Worker] {
        let system = new_prompts.system_prompt_for(role, None, MODEL).unwrap();
        assert_eq!(system.matches(LINK_SCHEME).count(), 1);
    }
    preset_only_restart(
        "fixtures/adr0046-pr4/predecessor-presets",
        &[OLD_ORCHESTRATOR_TEXT],
        &[NEW_ORCHESTRATOR_TEXT, LINK_SCHEME],
    )
    .await;
}

/// A restart onto other bundled Orchestrator presets with the same tools.
/// `predecessor_presets` (below the crate) plays the build that sent the history; `old_texts`
/// are only in its system text and `new_texts` only in the current build's.
pub(super) async fn preset_only_restart(
    predecessor_presets: &str,
    old_texts: &[&str],
    new_texts: &[&str],
) {
    let predecessor_presets =
        std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
            .join(predecessor_presets);
    let old_prompts = production_prompts(Some(&predecessor_presets));
    let new_prompts = production_prompts(None);
    let sample = |prompts: &SystemPromptCatalog| {
        prompts
            .system_prompt_for(Role::Orchestrator, None, MODEL)
            .unwrap()
    };
    for text in old_texts {
        assert!(sample(&old_prompts).contains(text), "{text}");
        assert!(!sample(&new_prompts).contains(text), "{text}");
    }
    for text in new_texts {
        assert!(sample(&new_prompts).contains(text), "{text}");
        assert!(!sample(&old_prompts).contains(text), "{text}");
    }

    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        let mut h = harness_with_wire(
            wire,
            vec![
                output_attachment_schema::legacy_call(),
                read_response(0),
                text_response("saved"),
                read_response(2),
                text_response("resumed"),
                text_response("control"),
                text_response("control follow-up"),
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
            db_path: h._directory.path().join("preset-restart.db"),
            ..Default::default()
        };
        let db = storage::Storage::open(config.clone()).unwrap();
        let (old, _model, mut receiver) = process_with_prompts(
            &h,
            &current,
            &db,
            &config,
            Arc::new(BulkRead),
            Vec::new(),
            None,
            old_prompts.clone(),
        );
        let run = old
            .delegate_chat(
                "wire-recovery-thread",
                Role::Orchestrator,
                "Original task".into(),
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let mut events = through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;
        old.stop(run, runtime::StopScope::SelfOnly).unwrap();
        events.extend(through_phase(&mut receiver, run, AgentRunPhase::Stopped).await);
        old.wait(run).await.unwrap();
        let (new, _model, mut receiver) = process_with_prompts(
            &h,
            &current,
            &db,
            &config,
            Arc::new(BulkRead),
            Vec::new(),
            None,
            new_prompts.clone(),
        );
        new.resume_chat(
            run,
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
        events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
        new.send_message(run, "Resume with current build".into())
            .unwrap();
        events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
        new.cancel(run).unwrap();
        new.wait(run).await.unwrap();
        let requests = h
            .mock
            .recorded_requests()
            .into_iter()
            .filter(|r| r.path == wire.path())
            .map(|r| super::flat_tools_body(r.body))
            .collect::<Vec<_>>();
        assert_eq!(requests.len(), 5);
        for request in &requests {
            let sent = request.to_string();
            for text in old_texts {
                assert!(sent.contains(text), "the sent presets are kept: {text}");
            }
            for text in new_texts {
                assert!(
                    !sent.contains(text),
                    "the current build's presets must not reach a restored run: {text}"
                );
            }
        }
        // No boundary at all: same tools, append-only history, the prefix is reused.
        for pair in requests.windows(2) {
            assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
            assert_eq!(pair[0]["tools"], pair[1]["tools"]);
        }
        let usage = completed_requests(&events, run);
        assert_eq!(usage.len(), requests.len());
        for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 4)] {
            assert!(usage[b].1 >= usage[a].0, "request {b} reuses the prefix");
        }
        // Control: a run this build starts carries the new presets, so the absence above is the
        // restored run keeping what was sent, not presets that never took effect.
        let control = new
            .delegate_chat(
                "control-thread",
                Role::Orchestrator,
                "Control task".into(),
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let mut control_events =
            through_phase(&mut receiver, control, AgentRunPhase::Waiting).await;
        let sent = h
            .mock
            .recorded_requests()
            .into_iter()
            .filter(|r| r.path == wire.path())
            .map(|r| r.body.to_string())
            .collect::<Vec<_>>();
        let control_request = sent.last().unwrap();
        for text in new_texts {
            assert!(control_request.contains(text), "{text}");
        }
        for text in old_texts {
            assert!(!control_request.contains(text), "{text}");
        }
        // The new run's next turn keeps the prefix it started with: append-only history, the
        // same tools and affinity key, and the provider reports the earlier input as cached.
        new.send_message(control, "Control follow-up".into())
            .unwrap();
        control_events.extend(through_phase(&mut receiver, control, AgentRunPhase::Waiting).await);
        let control_requests = h
            .mock
            .recorded_requests()
            .into_iter()
            .filter(|r| r.path == wire.path())
            .map(|r| super::flat_tools_body(r.body))
            .collect::<Vec<_>>();
        let [.., first, second] = &control_requests[..] else {
            panic!("the control run sent two requests");
        };
        for text in new_texts {
            assert!(first.to_string().contains(text), "{text}");
            assert!(second.to_string().contains(text), "{text}");
        }
        assert_append_only(wire.protocol(), first, second).unwrap();
        assert_eq!(first["tools"], second["tools"]);
        assert_eq!(first["prompt_cache_key"], second["prompt_cache_key"]);
        let control_usage = completed_requests(&control_events, control);
        assert_eq!(control_usage.len(), 2);
        assert!(
            control_usage[1].1 >= control_usage[0].0,
            "the follow-up reuses the new run's prefix"
        );
        new.cancel(control).unwrap();
        new.wait(control).await.unwrap();
        assert_eq!(h.mock.remaining_scripts(), 0);
        h.runtime = new;
    }
}
