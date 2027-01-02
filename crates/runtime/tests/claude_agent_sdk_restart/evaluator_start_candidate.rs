//! `eval_start`'s `candidate` input now tells of `[eval_candidate]`, on the resident Claude Agent
//! SDK backend: a cold boot of an Evaluator chat onto that build is a tools-only boundary on the
//! SDK path as on the others. The pinned bundle runs in the product sandbox against the
//! input-derived loopback mock; the Evaluator's tools are the real ones (the stopped build's
//! words written out in `evaluator_start_candidate_fixture`, the successor's the code under
//! test).
//!
//! Held independently of each other: the host's input and tools at each step, the catalog the MCP
//! server lists to the CLI and the one the model sees on the wire, the read-only call/result
//! pair on each side of the boundary under its own ID, and the prefix reuse of every request
//! after the boundary.
use super::*;
use crate::evaluator_report_fixture::{REPORT, evaluation, evaluator_tools};
use crate::evaluator_start_candidate_fixture::{PREDECESSOR_CANDIDATE, START, predecessor_tools};
use tools::Tool;

/// A call of the read-only listing, as a model asks for it.
fn list_prompt() -> String {
    format!("go [call-tool:{REPORT}:{}]", json!({}))
}

/// The Evaluator's route is the worker's.
fn evaluator_route(config: &mut config::Config) {
    let route = config.routing.routes["worker"].clone();
    config.routing.routes.insert("evaluator".into(), route);
}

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

    /// A rig whose runtime is the stopped build: `eval_start` with its old definition.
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

    /// Turns the stopped build's catalog into the successor's: `eval_start` as its own tool
    /// declares it now.
    fn change(&self) -> impl Fn(&mut Vec<providers::ToolSpec>) + use<> {
        let successor = self.tools();
        move |tools| {
            for tool in tools.iter_mut() {
                if tool.name == START
                    && let Some(now) = successor.iter().find(|now| now.name() == START)
                {
                    tool.description = now.description().to_owned();
                    tool.input_schema = now.schema();
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cold_boot_onto_the_new_eval_start_definition_is_one_tools_only_boundary_on_the_sdk() {
    let setup = Setup::new();
    let rig = setup.stopped_build().await;
    let mut events = rig.bus.subscribe();
    let run = rig
        .runtime
        .delegate_chat(
            THREAD,
            runtime::Role::Evaluator,
            list_prompt(),
            run_config(),
        )
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    turn_of(&rig, &mut events, run, "second question").await;
    let original = rig.mock.requests().last().unwrap().clone();
    assert_eq!(rig.mock.requests().len(), 3);
    let session = binding_of(&rig.copy_of(run).expect("the run has a copy"))["session_id"].clone();
    let change = setup.change();
    let next_process = |rig: &Rig| rig.next_process_custom(setup.tools(), evaluator_route);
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
    assert!(restarted.boundary_applied);
    assert_eq!(restarted.reason, "cold");
    assert_eq!(restarted.rig.mock.requests().len(), 3);

    turn(
        &restarted.process,
        &mut restarted.events,
        run,
        &list_prompt(),
    )
    .await;
    let host_first = host_input(&restarted.process, run);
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
    // same tools in the same order, and only `eval_start` changed.
    let settings = |input: &runtime::quiesce::ProviderInput| {
        let mut kept = input.clone();
        kept.request.messages.clear();
        kept.request.tools.clear();
        kept
    };
    for input in [&host_first, &host_next] {
        assert_eq!(input.affinity_key, run.to_string());
        assert_eq!(settings(input), settings(&host_before));
        assert_eq!(input.request.tools, restarted.new_tools);
    }
    let names =
        |tools: &[providers::ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(
        names(&host_first.request.tools),
        names(&host_before.request.tools)
    );
    let differing: Vec<_> = host_before
        .request
        .tools
        .iter()
        .zip(&host_first.request.tools)
        .filter(|(was, now)| was != now)
        .map(|(was, _)| was.name.as_str())
        .collect();
    assert_eq!(differing, [START], "exactly that definition changes");
    let candidate = |tools: &[providers::ToolSpec]| {
        tools
            .iter()
            .find(|tool| tool.name == START)
            .unwrap()
            .input_schema["properties"]["candidate"]["description"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(candidate(&restarted.old_tools), PREDECESSOR_CANDIDATE);
    assert!(candidate(&restarted.new_tools).contains("[eval_candidate]"));

    // The wire the model saw: the stopped build's definition before the restart, the
    // successor's after it, every other tool and the instructions as they were.
    let all = restarted.rig.mock.requests();
    assert_eq!(all.len(), 6, "3 before, the call and its result, 1 turn");
    let (original, boundary, last) = (&restarted.original, &all[3], &all[5]);
    let (old_catalog, new_catalog) = (catalog(original), catalog(boundary));
    assert_eq!(old_catalog.len(), new_catalog.len());
    let wire_start = format!("mcp__evorch__{START}");
    for (was, now) in old_catalog.iter().zip(&new_catalog) {
        assert_eq!(was["name"], now["name"], "the same tools in the same order");
        assert_eq!(
            was != now,
            was["name"] == wire_start.as_str(),
            "{}",
            was["name"]
        );
    }
    for (listed, tools) in [
        (&old_catalog, &restarted.old_tools),
        (&new_catalog, &restarted.new_tools),
    ] {
        let spec = tools.iter().find(|tool| tool.name == START).unwrap();
        let entry = listed
            .iter()
            .find(|tool| tool["name"] == wire_start.as_str())
            .expect("eval_start is on the wire");
        assert_eq!(entry["description"], spec.description.as_str());
        assert_eq!(entry["input_schema"], spec.input_schema);
    }
    for request in &all[3..] {
        assert_eq!(
            catalog(request),
            new_catalog,
            "the new catalog on every later request"
        );
        assert_eq!(instruction_blocks(request), [HOST_INSTRUCTIONS]);
    }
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

    // Call/result pairs: the call before the boundary stays the first pair; the one after it
    // has its own ID and its own result.
    let pairs = pairing(last);
    assert_eq!(pairs.len(), 2, "{pairs:?}");
    assert_eq!(pairs[..1], pairing(original)[..]);
    assert_ne!(pairs[0].0, pairs[1].0, "each call has its own ID");
    for (_, result) in &pairs {
        assert!(result.contains("thread-1"), "{result}");
    }

    // Prefix: the first request after the boundary keeps the whole history sent before it, and
    // each later request reads the whole input of the one before it.
    let first_after = host_messages(boundary);
    assert!(host_messages(original).len() < first_after.len());
    assert_eq!(
        first_after[..host_messages(original).len()],
        host_messages(original)[..]
    );
    assert_eq!(
        message_ids(original),
        message_ids(last)[..message_ids(original).len()]
    );
    assert_eq!(pairing(boundary), pairing(original));
    assert_eq!(
        host_first.request.messages[..host_before.request.messages.len()],
        host_before.request.messages[..],
        "the host's first input after the boundary keeps the history it sent before"
    );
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

    // The host's record: the same session, the catalog digest of each build.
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
    assert_eq!(binding["transition"]["reasons"], json!(["cold"]));
    finish(restarted).await;
}
