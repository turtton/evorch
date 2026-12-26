//! The Evaluator's `eval_report` (`run`, `report_offset`, `shell_offset`) and `eval_save_sample`
//! (`successful_shell_commands`) definitions change in one build, on the resident Claude Agent
//! SDK backend: a planned handoff of an Evaluator chat onto that build is a tools-only boundary
//! on the SDK path as on the others. The pinned bundle runs in the product sandbox against the
//! input-derived loopback mock; the Evaluator's tools are the real ones (the stopped build's
//! words written out in `evaluator_report_fixture`, the successor's the code under test) and read
//! a real evaluation directory.
//!
//! Held independently of each other: the host's input and tools at each step, the catalog the MCP
//! server lists to the CLI and the one the model sees on the wire, each page's call/result
//! pair under its own ID with the page the tool really returned, and the prefix reuse of every
//! request after the boundary, the page reads included.
use super::*;
use crate::evaluator_report_fixture::{
    EVALUATION, REPORT, SAVE, evaluation, evaluator_tools, predecessor_tools, report_text,
};
use tools::Tool;

/// A page of the evaluation's report as a model asks for it.
fn page_prompt(offset: usize) -> String {
    let input = json!({"dir": EVALUATION, "run": "candidate-1", "report_offset": offset});
    format!("go [call-tool:{REPORT}:{input}]")
}

/// The Evaluator's route is the worker's.
fn evaluator_route(config: &mut config::Config) {
    let route = config.routing.routes["worker"].clone();
    config.routing.routes.insert("evaluator".into(), route);
}

/// The host's own part of a result: what the CLI appends is the SDK's.
fn host_part(text: &str) -> &str {
    text.split("\n\n<").next().unwrap_or(text)
}

/// What both restarts of the Evaluator chat share: the evaluation on disk, the Evaluator's own
/// storage, and the tools of the build under test.
struct Setup {
    _scratch: tempfile::TempDir,
    user: std::path::PathBuf,
    config: storage::StorageConfig,
    storage: storage::Storage,
    bus: Arc<event_bus::EventBus>,
}

impl Setup {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let user = scratch.path().join("user");
        std::fs::create_dir_all(&user).unwrap();
        evaluation(&user);
        let config = storage::StorageConfig {
            db_path: scratch.path().join("evaluator.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        Self {
            _scratch: scratch,
            user,
            config,
            storage,
            bus: Arc::new(event_bus::EventBus::new(16)),
        }
    }

    /// The Evaluator's tools of the build under test.
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        evaluator_tools(
            self.config.db_path.clone(),
            &self.storage,
            &self.user,
            &self.bus,
        )
    }

    /// A rig whose runtime is the stopped build: the Evaluator's tools with the old words of
    /// `eval_report` and `eval_save_sample`.
    async fn stopped_build(&self) -> Rig {
        Rig::start_observing_mcp_custom(
            |executor, bus| {
                let tools =
                    evaluator_tools(self.config.db_path.clone(), &self.storage, &self.user, bus);
                for tool in predecessor_tools(tools) {
                    executor.register(tool).unwrap();
                }
            },
            evaluator_route,
        )
        .await
        .with_storage()
    }

    /// The process that takes over: the Evaluator's tools of the build under test.
    fn successor(&self, rig: &Rig) -> Process {
        rig.next_process_custom(self.tools(), evaluator_route)
    }

    /// Turns the stopped build's catalog into the successor's: what the successor ships of the
    /// two tools is read off its own tools.
    fn change(&self) -> impl Fn(&mut Vec<providers::ToolSpec>) + use<> {
        let successor = self.tools();
        move |tools| {
            for tool in tools.iter_mut() {
                if let Some(now) = successor.iter().find(|now| now.name() == tool.name)
                    && [REPORT, SAVE].contains(&tool.name.as_str())
                {
                    tool.description = now.description().to_owned();
                    tool.input_schema = now.schema();
                }
            }
        }
    }
}

/// The chat's first turn: `eval_report` as the stopped build's definition takes it.
fn first_prompt() -> String {
    format!("go [call-tool:{REPORT}:{}]", json!({"dir": EVALUATION}))
}

/// An Evaluator chat that called `eval_report` under the stopped build's words, planned-restarted
/// onto the build under test. Returns once the run is active again in the new process.
async fn planned_evaluator_handoff(setup: Setup) -> Restarted {
    let rig = setup.stopped_build().await;
    let change = setup.change();
    let mut restarted = planned_handoff_of(
        rig,
        Handoff {
            role: runtime::Role::Evaluator,
            run_config: run_config(),
            prompt: first_prompt(),
            changed: true,
            executed: 0,
            next_process: &|rig| setup.successor(rig),
            change: &change,
            lane: None,
        },
        Ack::Seen,
    )
    .await;
    restarted._keep.push(Box::new(setup));
    restarted
}

/// The same chat, its core stopped cleanly and a new one cold-booted onto the build under test,
/// with the tools-only evidence of the catalog change consumed before the run is activated.
async fn cold_evaluator_boot(setup: Setup) -> Restarted {
    let rig = setup.stopped_build().await;
    let mut events = rig.bus.subscribe();
    let run = rig
        .runtime
        .delegate_chat(
            THREAD,
            runtime::Role::Evaluator,
            first_prompt(),
            run_config(),
        )
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    turn_of(&rig, &mut events, run, "second question").await;
    let original = rig.mock.requests().last().unwrap().clone();
    assert_eq!(rig.mock.requests().len(), 3);
    assert_eq!(rig.executed.count(), 0);
    let session = binding_of(&rig.copy_of(run).expect("the run has a copy"))["session_id"].clone();
    let change = setup.change();
    let next_process = |rig: &Rig| setup.successor(rig);
    let mut restarted = cold_boot_of(
        rig,
        run,
        original,
        session,
        Cold {
            consume_evidence: true,
            next_process: Some(&next_process),
            change: Some(&change),
            ..Cold::default()
        },
        || {},
    )
    .await;
    until_phase(&mut restarted.events, run, AgentRunPhase::Waiting).await;
    restarted._keep.push(Box::new(setup));
    restarted
}

/// The definition `name` has in `catalog` as the CLI hands it to the model.
fn wire_entry<'a>(catalog: &'a [Value], name: &str) -> &'a Value {
    let wire = format!("mcp__evorch__{name}");
    catalog
        .iter()
        .find(|tool| tool["name"] == wire.as_str())
        .unwrap_or_else(|| panic!("{wire} is not in the catalog"))
}

// Given: an Evaluator chat that read an evaluation with the stopped build's `eval_report`, and a
// restart onto the build whose `eval_report` takes `run`, `report_offset` and `shell_offset` and
// whose `eval_save_sample` offers `successful_shell_commands`, planned or cold
// When: the run reads the stored final report page by page and takes one more normal turn
// Then: the same SDK session resumes with the new catalog, which differs from the old one in
// those two definitions only (host input, MCP list and wire each say so); each page's call and
// result are paired under their own ID and are the pages the tool returned; the earlier history
// stays a prefix from the first request after the boundary on; and every request after the
// boundary, the page reads included, reuses the whole input of the one before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_planned_handoff_onto_the_new_eval_report_definitions_pages_a_report_on_the_sdk() {
    assert_resumed(planned_evaluator_handoff(Setup::new()).await, "planned").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cold_boot_onto_the_new_eval_report_definitions_pages_a_report_on_the_sdk() {
    assert_resumed(cold_evaluator_boot(Setup::new()).await, "cold").await;
}

/// What a restart of the Evaluator chat onto the new definitions must show, whichever way the
/// core went down: `reason` is the one the boundary is recorded under.
async fn assert_resumed(mut restarted: Restarted, reason: &str) {
    assert!(restarted.boundary_applied);
    assert_eq!(restarted.reason, reason);
    let (run, expected_text) = (restarted.run, report_text());
    let called = restarted.rig.mock.requests().len();
    assert_eq!(called, 3, "the call, its result, the second question");

    turn(
        &restarted.process,
        &mut restarted.events,
        run,
        &page_prompt(0),
    )
    .await;
    let host_first = host_input(&restarted.process, run);
    turn(
        &restarted.process,
        &mut restarted.events,
        run,
        &page_prompt(4096),
    )
    .await;
    turn(
        &restarted.process,
        &mut restarted.events,
        run,
        "the next normal turn",
    )
    .await;
    let host_next = host_input(&restarted.process, run);
    let host_before = restarted
        .old_input
        .clone()
        .expect("the old input was captured");

    // The host's own input: the same identity and settings, the earlier history a prefix, the
    // same tools in the same order, and exactly the two definitions changed, to what the
    // successor's tools declare; the next normal turn keeps them.
    let settings = |input: &runtime::quiesce::ProviderInput| {
        let mut kept = input.clone();
        kept.request.messages.clear();
        kept.request.tools.clear();
        kept
    };
    for input in [&host_first, &host_next] {
        assert_eq!(input.affinity_key, run.to_string());
        assert_eq!(settings(input), settings(&host_before));
    }
    let names =
        |tools: &[providers::ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(
        names(&host_first.request.tools),
        names(&host_before.request.tools)
    );
    let mut differing: Vec<_> = host_before
        .request
        .tools
        .iter()
        .zip(&host_first.request.tools)
        .filter(|(was, now)| was != now)
        .map(|(was, _)| was.name.as_str())
        .collect();
    differing.sort_unstable();
    assert_eq!(
        differing,
        [REPORT, SAVE],
        "exactly the two definitions change"
    );
    assert_eq!(host_first.request.tools, restarted.new_tools);
    assert_eq!(host_next.request.tools, restarted.new_tools);
    let report = |tools: &[providers::ToolSpec]| {
        tools
            .iter()
            .find(|tool| tool.name == REPORT)
            .unwrap()
            .input_schema
            .clone()
    };
    assert!(report(&restarted.old_tools)["properties"]["report_offset"].is_null());
    assert_eq!(
        report(&restarted.new_tools)["properties"]["report_offset"]["minimum"],
        0
    );
    let save = |tools: &[providers::ToolSpec]| {
        tools
            .iter()
            .find(|tool| tool.name == SAVE)
            .unwrap()
            .input_schema
            .to_string()
    };
    assert!(!save(&restarted.old_tools).contains("successful_shell_commands"));
    assert!(save(&restarted.new_tools).contains("successful_shell_commands"));

    // The wire the model saw: before the restart the stopped build's two definitions, after it
    // the successor's, every other tool and the instructions as they were.
    let all = restarted.rig.mock.requests();
    assert_eq!(all.len(), 8, "3 before, 2 for each page, 1 normal turn");
    let (original, boundary, last) = (&restarted.original, &all[3], &all[7]);
    let (old_catalog, new_catalog) = (catalog(original), catalog(boundary));
    assert_eq!(old_catalog.len(), new_catalog.len());
    for (was, now) in old_catalog.iter().zip(&new_catalog) {
        assert_eq!(was["name"], now["name"], "the same tools in the same order");
        let changed = [REPORT, SAVE]
            .iter()
            .any(|name| was["name"] == format!("mcp__evorch__{name}").as_str());
        assert_eq!(was != now, changed, "{}", was["name"]);
    }
    for (request, tools) in [
        (original, &restarted.old_tools),
        (boundary, &restarted.new_tools),
    ] {
        let listed = catalog(request);
        for name in [REPORT, SAVE] {
            let spec = tools.iter().find(|tool| tool.name == name).unwrap();
            let entry = wire_entry(&listed, name);
            assert_eq!(entry["description"], spec.description.as_str());
            assert_eq!(entry["input_schema"], spec.input_schema);
        }
    }
    for request in &all[3..] {
        assert_eq!(
            catalog(request),
            new_catalog,
            "the new catalog on every later request"
        );
        assert_eq!(instruction_blocks(request), [HOST_INSTRUCTIONS]);
    }
    // The MCP server listed the stopped build's tools to the old session and the successor's
    // after the restart.
    let (old_list, new_list) = (
        mcp_tools(&restarted.old_tools),
        mcp_tools(&restarted.new_tools),
    );
    let listed = mcp_lists(&restarted.rig.copy_of(run).unwrap());
    let changed_at = listed.iter().position(|list| *list == new_list);
    assert!(
        listed.first() == Some(&old_list)
            && changed_at.is_some_and(|at| listed[..at].iter().all(|list| *list == old_list)
                && listed[at..].iter().all(|list| *list == new_list)),
        "the MCP server listed the old catalog, then the new one: {listed:#?}"
    );

    // Call/result pairs: the earlier call stays the first pair; each page's call has its own ID
    // and its result is the page the tool returned for that offset.
    let pairs = pairing(last);
    assert_eq!(pairs.len(), 3, "{pairs:?}");
    assert_eq!(pairs[..1], pairing(original)[..]);
    let ids: std::collections::BTreeSet<_> = pairs.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(ids.len(), 3, "each call has its own ID");
    for (index, (offset, next)) in [(0_usize, 4096_usize), (4096, 8192)]
        .into_iter()
        .enumerate()
    {
        let result: Value = serde_json::from_str(host_part(&pairs[index + 1].1)).unwrap();
        let report = &result["final_report"];
        assert_eq!(report["offset"], offset);
        assert_eq!(report["next_report_offset"], next);
        assert_eq!(report["text"], expected_text[offset..next]);
        assert_eq!(report["truncated"], false);
        assert_eq!(result["run"], "candidate-1");
    }
    // Each result sits in the history of the next request as it was sent.
    assert_eq!(pairing(&all[5])[..2], pairs[..2]);
    assert_eq!(pairing(&all[6])[..3], pairs[..3]);

    // The first request after the boundary already keeps the whole history sent before it, with
    // every call and result under the ID it was sent with, and the host's own input agrees.
    let first_after = host_messages(boundary);
    assert!(host_messages(original).len() < first_after.len());
    assert_eq!(
        first_after[..host_messages(original).len()],
        host_messages(original)[..]
    );
    assert_eq!(
        message_ids(original),
        message_ids(boundary)[..message_ids(original).len()]
    );
    assert_eq!(pairing(boundary), pairing(original));
    assert_eq!(
        host_first.request.messages[..host_before.request.messages.len()],
        host_before.request.messages[..],
        "the host's first input after the boundary keeps the history it sent before"
    );
    // The history the model saw: earlier messages a prefix; the user's turns appended.
    let (before, following) = (host_messages(original), host_messages(last));
    assert!(following.len() > before.len() && following[..before.len()] == before[..]);
    assert_eq!(
        message_ids(original),
        message_ids(last)[..message_ids(original).len()]
    );

    // Prefix reuse: only the boundary request is cold; each one after it reads the whole input of
    // the one before it, and keeps what the host owns of it.
    for pair in all[3..].windows(2) {
        assert!(
            reuses_previous_input(&pair[0], &pair[1]),
            "a request reused {} of the previous {} input bytes",
            pair[1].cached_bytes,
            pair[0].prompt_bytes
        );
        assert_eq!(host_continuity_broken(&pair[0], &pair[1]), None);
    }
    assert_eq!(
        host_next.request.messages[..host_first.request.messages.len()],
        host_first.request.messages[..],
        "the host's history only grows"
    );

    // The host's record: the same session, the catalog digest of each build, the transition.
    let binding = binding_of(&restarted.rig.copy_of(run).unwrap());
    assert_eq!(binding["session_id"], restarted.session_before);
    let digest = sdk::effective_catalog_digest;
    assert_eq!(
        restarted.binding_before["catalog_digest"],
        digest(&restarted.old_tools)
    );
    assert_eq!(binding["catalog_digest"], digest(&restarted.new_tools));
    assert_ne!(digest(&restarted.old_tools), digest(&restarted.new_tools));
    assert_eq!(binding["transition"]["method"], "resume_current_catalog");
    assert_eq!(binding["transition"]["reasons"], json!([reason]));
    assert_eq!(
        binding["transition"]["session_id"],
        restarted.session_before
    );
    assert_eq!(binding["transition"]["old_build"], restarted.old_build);
    assert_eq!(binding["transition"]["new_build"], restarted.new_build);
    assert_ne!(restarted.old_build, restarted.new_build);
    assert_eq!(
        restarted.rig.executed.count(),
        0,
        "the rig's own tools were never called"
    );
    finish(restarted).await;
}
