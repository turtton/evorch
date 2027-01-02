//! A conversation in a project that is not approved (untrusted) restores in a new process as
//! before: its project is read-only, approval lifts that in the restored run, and the wire
//! prefix is reused.
use super::planner_scratch::{
    DirectFactory, assert_cache_chain, assert_one_prefix, bodies, request_trace, result_text,
};
use super::*;
use runtime::ProjectTrust;

const NOT_APPROVED: &str = "is not approved (untrusted)";

fn write(id: &str) -> ScriptedResponse {
    call(
        id,
        "write",
        json!({"path": format!("{id}.txt"), "content": "x"}),
    )
}

// Given: a Worker conversation in a project that is not approved, which was refused a write
// When: the core restarts with the project still unapproved, the conversation is restored and
//       writes again, and the project is then approved
// Then: the restored run does not fail, its write is refused, then succeeds after approval, and
//       every request keeps one catalog, System, settings and affinity, appends only, and reads
//       the whole input of the one before
#[tokio::test]
async fn a_restored_unapproved_conversation_stays_read_only_and_reuses_one_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses] {
        let label = wire.path();
        let h = harness_with_wire(
            wire,
            vec![
                write("before"),
                text_response("refused"),
                write("restored"),
                text_response("refused again"),
                write("approved"),
                text_response("written"),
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
            db_path: h._directory.path().join("untrusted-project.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let root = h._directory.path().join("untrusted-project");
        std::fs::create_dir_all(&root).unwrap();
        let process = || {
            let built = build_process(
                &h,
                &current,
                &storage,
                &config,
                Arc::new(tools::Read),
                Vec::new(),
                None,
                contract_prompts(),
                Some(Sandboxed {
                    root: root.clone(),
                    factory: Arc::new(DirectFactory),
                }),
                true,
            );
            // The host declares trust before any run starts or restores.
            built
                .0
                .set_project_trust(root.clone(), ProjectTrust::Unapproved);
            built
        };
        let chat = RunConfig {
            interactive: true,
            keep_alive: true,
            ..Default::default()
        };
        let (old, _, mut receiver) = process();
        let run = old
            .delegate_chat(
                "untrusted-thread",
                Role::Worker,
                "Write a file".into(),
                chat.clone(),
            )
            .unwrap();
        let mut events = through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;
        old.stop(run, runtime::StopScope::SelfOnly).unwrap();
        events.extend(through_phase(&mut receiver, run, AgentRunPhase::Stopped).await);
        old.wait(run).await.unwrap();
        drop(old);

        let (new, _, mut receiver) = process();
        new.resume_chat(run, chat).unwrap();
        events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
        new.send_message(run, "Write again".into()).unwrap();
        events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
        assert!(!root.join("restored.txt").exists(), "{label}");
        new.set_project_trust(root.clone(), ProjectTrust::Approved);
        new.send_message(run, "Once more".into()).unwrap();
        events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);

        assert!(!root.join("before.txt").exists(), "{label}");
        assert!(root.join("approved.txt").exists(), "{label}");
        let requests = bodies(&h);
        assert_eq!(requests.len(), 6, "{label}");
        let last = &requests[5];
        for (call, refused) in [("before", true), ("restored", true), ("approved", false)] {
            let result = result_text(last, call);
            assert_eq!(result.contains(NOT_APPROVED), refused, "{label}: {result}");
        }
        assert_one_prefix(wire, &requests, label);
        let trace = request_trace(&events, run);
        assert_eq!(trace.len(), requests.len(), "{label}: {trace:?}");
        assert_cache_chain(&trace, label);
        assert_eq!(h.mock.remaining_scripts(), 0, "{label}");
        new.cancel(run).unwrap();
        new.wait(run).await.unwrap();
    }
}
