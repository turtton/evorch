//! What a lead's transcript shows of its child's messages, read through the production core: one
//! a `wait` returned is only the tool card, one injected into the running conversation is a row of
//! its own, and both read the same after a restart.
use super::*;
use event_bus::AgentMessageKind;
use workbench_protocol::views::{AgentInputKind, CommittedMessage, MessageContent, MessageRole};

fn text(row: &CommittedMessage) -> &str {
    match &row.content {
        MessageContent::Inline { text } => text,
        MessageContent::Body { .. } => "",
    }
}

impl Core {
    /// Makes `lead` call `tool`, and hands it `reply` from `child` while the model still answers.
    async fn reply_during_request(&mut self, lead: RunId, child: RunId, tool: &str, reply: &str) {
        let question = format!("question before {reply}");
        let asked = self
            .boot
            .runtime
            .send_agent_message(lead, child, AgentMessageKind::Send, question.clone(), None)
            .unwrap();
        self.turn_with(child, &question).await;
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        self.model.blocked.lock().unwrap().insert(
            lead.to_string(),
            BlockedTurn {
                entered,
                release: released,
            },
        );
        self.script(
            lead,
            call(tool, serde_json::json!({})),
            &format!("call {tool}"),
        );
        started.await.unwrap();
        self.boot
            .runtime
            .send_agent_message(child, lead, AgentMessageKind::Reply, reply, Some(asked))
            .unwrap();
        release.send(()).unwrap();
        self.turn_with(lead, reply).await;
    }
}

fn call(name: &str, input: serde_json::Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: format!("{name}-call"),
        name: name.into(),
        input,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waited_reply_is_a_tool_card_and_an_injected_one_a_row_that_survives_a_restart() {
    const WAITED: &str = "WAITED-REPLY";
    const INJECTED: &str = "INJECTED-REPLY";
    let mut core = Core::open().await;
    let lead = core.send("lead", LEAD, ComposerRole::Orchestrator, "coordinate");
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    core.script(
        lead,
        call(
            "delegate",
            serde_json::json!({"target":{"role":"worker"},"prompt":"Inspect the parser","background":true,"interactive":true}),
        ),
        "delegate the inspection",
    );
    let child = core.idle_child_of(lead).await;
    core.reply_during_request(lead, child, "wait", WAITED).await;
    core.reply_during_request(lead, child, "list_agents", INJECTED)
        .await;
    let before = core.history(LEAD, None);
    // Stopping the core stores everything it published.
    let dir = core.stop().await;

    let core = Core::boot_in(dir, 0, None).await;
    let rows = core.history(LEAD, None);
    assert_eq!(&rows[..before.len()], &before[..]);
    // The thread's page holds the child's rows too.
    let of_lead: Vec<_> = rows
        .iter()
        .filter(|row| row.run.as_str() == lead.to_string())
        .collect();
    // Besides the replies the lead is shown the child's completion notices.
    let replies: Vec<_> = of_lead
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            row.agent_input
                .as_deref()
                .is_some_and(|input| input.kind == AgentInputKind::Reply)
        })
        .collect();
    let [(at, injected)] = replies[..] else {
        panic!("only the injected reply is a row: {of_lead:#?}");
    };
    assert_eq!(injected.role, MessageRole::AgentInput);
    let source = injected.agent_input.as_deref().unwrap();
    assert_eq!(
        source
            .sender_run
            .as_ref()
            .map(|run| run.as_str().to_owned()),
        Some(child.to_string())
    );
    assert_eq!(source.summary.as_deref(), Some(INJECTED));
    assert!(
        text(injected).starts_with("[agent-message id="),
        "{}",
        text(injected)
    );
    assert!(
        of_lead
            .iter()
            .all(|row| row.role != MessageRole::AgentInput || !text(row).contains(WAITED)),
        "{of_lead:#?}"
    );
    let tool = |name: &str| {
        of_lead
            .iter()
            .position(|row| {
                row.tool
                    .as_ref()
                    .is_some_and(|tool| tool.call_id == format!("{name}-call"))
            })
            .unwrap_or_else(|| panic!("no {name} card: {of_lead:#?}"))
    };
    assert!(tool("wait") < tool("list_agents") && tool("list_agents") < at);
    assert_eq!(
        of_lead
            .iter()
            .map(|row| row.index.get())
            .collect::<Vec<_>>(),
        (0..of_lead.len() as u64).collect::<Vec<_>>()
    );
    // And the index and the rows stay the same on one more restart.
    let dir = core.stop().await;
    let core = Core::boot_in(dir, 0, None).await;
    assert_eq!(core.history(LEAD, None), rows);
    assert_eq!(
        core.boot.host.lock().unwrap().projection().history_route(),
        Some(workbench_host::queries::HistoryRoute::Indexed)
    );
    core.stop().await;
}
