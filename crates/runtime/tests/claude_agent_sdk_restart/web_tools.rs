//! Restarts of an SDK run after the Agent web tools switch changed (#2021): the run keeps the
//! tool list it sent, in both directions, on the same SDK session.

use super::*;
use tools::{SearchError, SearchOptions, SearchProvider, SearchResults, Tool, WebSearch};

struct NoSearch;

#[async_trait::async_trait]
impl SearchProvider for NoSearch {
    fn name(&self) -> &str {
        "none"
    }

    async fn search(&self, _: &str, _: &SearchOptions) -> Result<SearchResults, SearchError> {
        panic!("the script never calls web_search")
    }
}

fn web_search() -> Arc<dyn Tool> {
    Arc::new(WebSearch::for_providers(
        Arc::new(NoSearch),
        Arc::new(NoSearch),
    ))
}

/// A Worker is allowed the web tools only as the thread's `Conversation` run.
fn conversation() -> RunConfig {
    RunConfig {
        category: Some(config::agent_categories::CategoryId::Conversation.to_string()),
        ..run_config()
    }
}

/// The old process, with the switch at `enabled`; its MCP server records what it lists.
async fn rig_with_web_tools(enabled: bool) -> Rig {
    let rig = Rig::start_observing_mcp_custom(
        |executor, _| executor.register(web_search()).unwrap(),
        |_| {},
    )
    .await
    .with_storage();
    rig.runtime.set_web_tools_enabled(enabled);
    rig
}

fn successor(rig: &Rig, enabled: bool) -> Process {
    let process = rig.next_process_custom(vec![web_search()], |_| {});
    process.runtime.set_web_tools_enabled(enabled);
    process
}

async fn planned(before: bool) {
    let restarted = planned_handoff_of(
        rig_with_web_tools(before).await,
        Handoff {
            role: Role::Worker,
            run_config: conversation(),
            prompt: format!(r#"go [call-tool:{READ}:{{"path":"a.txt"}}]"#),
            changed: false,
            executed: 1,
            next_process: &|rig| successor(rig, !before),
            change: &|_| {},
            lane: None,
        },
        Ack::CoreStartup,
    )
    .await;
    keeps_the_sent_tools(restarted, before).await;
}

async fn cold(before: bool) {
    let rig = rig_with_web_tools(before).await;
    let mut events = rig.bus.subscribe();
    let (run, original, session) =
        chat_with_history_as(&rig, &mut events, Role::Worker, conversation()).await;
    // The stopped core was this build: only the switch differs.
    let build = core_instance::handoff::running_elf_identity().unwrap();
    let next = move |rig: &Rig| successor(rig, !before);
    let cold = Cold {
        run_config: Some(conversation()),
        next_process: Some(&next),
        consume_evidence: true,
        record: Some(StopRecord {
            old_build: &build,
            ..PREDECESSOR
        }),
        ..Cold::default()
    };
    let mut restarted = cold_boot_of(rig, run, original, session, cold, || {}).await;
    until_phase(&mut restarted.events, run, AgentRunPhase::Waiting).await;
    keeps_the_sent_tools(restarted, before).await;
}

/// The successor's next two turns, with `offered` the switch of the process that sent first.
async fn keeps_the_sent_tools(mut restarted: Restarted, offered: bool) {
    let (run, process) = (restarted.run, &restarted.process);
    assert_eq!(process.runtime.web_tools_enabled(), !offered);
    assert!(
        process
            .runtime
            .restart_builtin_tool_names()
            .iter()
            .any(|name| name == "web_search"),
        "the successor registers web_search"
    );
    let evidence = restarted.catalog_evidence.as_ref().unwrap();
    assert_eq!(evidence.old_build, evidence.new_build);
    assert!(!evidence.boundary && !restarted.boundary_applied);

    turn(process, &mut restarted.events, run, "after the restart").await;
    let host_after = host_input(process, run);
    turn(process, &mut restarted.events, run, "the next normal turn").await;
    let host_next = host_input(process, run);
    let all = restarted.rig.mock.requests();
    assert_eq!(all.len(), 5);
    let (original, after, next) = (&restarted.original, &all[3], &all[4]);

    // The host's input: the same tools, settings and affinity, and an append-only history.
    let host_before = restarted.old_input.as_ref().unwrap();
    let replies =
        [original, after].map(|request| format!("Mock reply to message {}", request.message_count));
    assert_host_history_and_settings(
        run,
        [host_before, &host_after, &host_next],
        [&replies[0], &replies[1]],
    );
    assert_eq!(
        host_before
            .request
            .tools
            .iter()
            .any(|tool| tool.name == "web_search"),
        offered
    );
    assert_eq!(host_after.request.tools, host_before.request.tools);
    assert_eq!(host_next.request.tools, host_before.request.tools);

    // The MCP server lists the same catalog to the old session and the resumed one.
    let listed = mcp_lists(&restarted.rig.copy_of(run).unwrap());
    assert!(listed.len() >= 2, "both sessions listed: {listed:#?}");
    assert!(listed.iter().all(|list| *list == listed[0]), "{listed:#?}");
    assert_eq!(
        listed[0].to_string().contains("web_search"),
        offered,
        "{listed:#?}"
    );

    // The wire: the same instructions, ordered catalog, pairing and prefix, reused after the
    // restart.
    let instructions = instruction_blocks(original);
    assert_eq!(instructions.len(), 1);
    assert_eq!(
        catalog(original)
            .iter()
            .any(|tool| tool["name"] == "mcp__evorch__web_search"),
        offered
    );
    assert_eq!(catalog(after), catalog(original));
    assert_eq!(catalog(next), catalog(original));
    for (previous, following) in [(original, after), (after, next)] {
        assert_eq!(
            host_continuity_broken_with(previous, following, &instructions),
            None
        );
        assert!(
            reuses_previous_input(previous, following),
            "reused {} of {} input bytes",
            following.cached_bytes,
            previous.prompt_bytes
        );
    }
    assert_eq!(pairing(after), pairing(original));
    assert_eq!(pairing(next), pairing(original));
    assert_eq!(restarted.rig.executed.count(), 1);
    let binding = binding_of(&restarted.rig.copy_of(run).unwrap());
    assert_eq!(binding["session_id"], restarted.session_before);
    assert_eq!(
        binding["catalog_digest"],
        restarted.binding_before["catalog_digest"]
    );
    finish(restarted).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_planned_restart_after_web_tools_are_switched_off_keeps_the_tools_the_run_sent() {
    planned(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_planned_restart_after_web_tools_are_switched_on_keeps_the_tools_the_run_sent() {
    planned(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cold_boot_after_web_tools_are_switched_off_keeps_the_tools_the_run_sent() {
    cold(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cold_boot_after_web_tools_are_switched_on_keeps_the_tools_the_run_sent() {
    cold(false).await;
}
