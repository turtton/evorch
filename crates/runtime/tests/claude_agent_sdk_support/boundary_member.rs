//! ADR 0048 1B-b2 7a (P1): the product moves a run to the next role-chain member of the same SDK
//! profile between two completed turns, through the real routing factory, runtime and agent
//! loop, the pinned bundle and the offline mock.
//!
//! The transition is a real one, not a failed request: the worker chain the run started with
//! (`sonnet` then `opus`, each with its own frozen instruction preset) is reconfigured live so
//! that the member the run is pinned to is no longer in it. The router moves the pin, the agent
//! loop prepares the switch and declares the member boundary, and the SDK client resumes the
//! run's own confirmed copy under the new member's model and frozen instructions, on the same
//! SDK session ID and without a `/model` command. A mid-turn fallback does not stand in for it.
//!
//! The same boundary is also reached from the send path (#1947): the member the run is pinned to
//! stays in the chain but its configured effort is one the SDK cannot carry, so it is skipped
//! before anything is sent and the run moves to the next member through the same switch.
use super::{
    Executed, HOST_TOOL_DESCRIPTION, MODEL, PROFILE, READ, Rig, compose_model, config_with,
    host_tool_schema, host_tools, mock, observed_bundle_dir, sdk_profile_on, until_phase,
};
use event_bus::{AgentRunPhase, EventBus, EventKind, ProviderEvent, ToolEvent};
use providers::provider::claude_agent_sdk::install_host_services;
use runtime::{AgentRuntime, Role, RunConfig, compose::SwitchableModel};
use sandbox::SpawnLedger;
use serde_json::{Value, json};
use std::sync::Arc;
use tools::ToolExecutor;

use super::boundary::OPUS;
use super::continuity;

pub const SONNET_PRESET: &str = "MEMBER-SONNET-INSTRUCTIONS: the first member answers tersely.";
pub const OPUS_PRESET: &str = "MEMBER-OPUS-INSTRUCTIONS: the second member answers in full.";
pub const SONNET_ENTRY: &str = "member-sonnet";
pub const OPUS_ENTRY: &str = "member-opus";

pub fn configure(config: &mut config::Config, chain: &[(&str, &str)]) {
    config
        .providers
        .get_mut(PROFILE)
        .unwrap()
        .models
        .push(config::ModelEntryConfig::enabled(OPUS));
    let mut second = config.routing.routes["worker"][0].clone();
    second.model = Some(OPUS.into());
    config.routing.routes.insert("opus".into(), vec![second]);
    config.agents.worker.base.models = chain
        .iter()
        .map(|(route, preset)| {
            let mut entry = config::ChainEntryConfig::route(*route);
            entry.preset = Some((*preset).into());
            entry
        })
        .collect();
}

/// The system blocks of a request that carry a member's instruction preset.
pub fn preset_blocks(request: &mock::Recorded, marker: &str) -> Vec<String> {
    request.body["system"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .filter(|text| text.contains(marker))
        .map(str::to_owned)
        .collect()
}

/// What the bridge's MCP server recorded in the run's copy (observing bundle): every
/// `tools/list` reply, every `tools/call` received and every response sent, oldest first.
pub struct McpSeen {
    pub lists: Vec<Value>,
    pub calls: Vec<Value>,
    pub responses: Vec<Value>,
}

impl McpSeen {
    fn read(rig: &Rig, run: runtime::RunId) -> Self {
        Self::read_config(
            &rig.copy_of(run)
                .expect("the run's copy exists")
                .join("config"),
        )
    }

    /// What the session whose config directory this is recorded.
    pub fn read_config(config: &std::path::Path) -> Self {
        let dir = config.join("evorch-observer");
        let lines = |file: &str| -> Vec<Value> {
            std::fs::read_to_string(dir.join(file))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        Self {
            lists: lines("tools-list.jsonl")
                .into_iter()
                .map(|list| list["tools"].clone())
                .collect(),
            calls: lines("mcp-calls.jsonl"),
            responses: lines("mcp-responses.jsonl"),
        }
    }
}

/// Why a request does not keep what the host owns of the one before it (or of the fixture).
/// The comparison is the raw structure of the host's messages, `==`, with three things left
/// out and nothing else: the SDK's own reminders, `cache_control`, and whether a message's
/// content is one string or an array (all in `continuity::host_blocks`); the instructions and
/// the catalog leave out `cache_control`, and the instructions the billing header besides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Broken {
    NoInstructions,
    NoTools,
    Instructions,
    Catalog,
    HiddenHost,
    Message(usize),
    NotLonger,
    Length,
}

/// Strings only the host or the mock can have written into this conversation: none of them may
/// sit in a reminder that the comparison drops.
const HOST_STRINGS: [&str; 7] = [
    "P1-",
    "call-tool",
    "contents of fixture",
    "Mock reply",
    "Mock done",
    "old member session content",
    "new member session content",
];

const BILLING: &str = "x-anthropic-billing-header";

fn instructions(request: &mock::Recorded) -> Vec<Value> {
    let mut blocks: Vec<Value> = request.body["system"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|block| {
            !block["text"]
                .as_str()
                .is_some_and(|text| text.starts_with(BILLING))
        })
        .collect();
    blocks.iter_mut().for_each(continuity::strip_cache_control);
    blocks
}

fn catalog(request: &mock::Recorded) -> Vec<Value> {
    let mut tools = continuity::catalog(request);
    tools.iter_mut().for_each(continuity::strip_cache_control);
    tools
}

/// `after` has every one of `before` as its first messages, as structure. With `exact` it has
/// nothing more either.
pub fn history_broken(before: &[Value], after: &[Value], exact: bool) -> Option<Broken> {
    for (index, message) in before.iter().enumerate() {
        if after.get(index) != Some(message) {
            return Some(Broken::Message(index));
        }
    }
    if exact {
        (after.len() != before.len()).then_some(Broken::Length)
    } else {
        (after.len() <= before.len()).then_some(Broken::NotLonger)
    }
}

pub fn prefix_broken(previous: &mock::Recorded, next: &mock::Recorded) -> Option<Broken> {
    for request in [previous, next] {
        let dropped = continuity::dropped_texts(request);
        if dropped
            .iter()
            .any(|text| HOST_STRINGS.iter().any(|host| text.contains(host)))
        {
            return Some(Broken::HiddenHost);
        }
    }
    let (before, after) = (instructions(previous), instructions(next));
    if before.is_empty() || after.is_empty() {
        return Some(Broken::NoInstructions);
    }
    if catalog(previous).is_empty() || catalog(next).is_empty() {
        return Some(Broken::NoTools);
    }
    if before != after {
        return Some(Broken::Instructions);
    }
    if catalog(previous) != catalog(next) {
        return Some(Broken::Catalog);
    }
    history_broken(&owned_messages(previous), &owned_messages(next), false)
}

/// One change to a copy of a request's body, and what the comparison must say of it: the
/// reason it is caught, or `None` when it is one of the three things left out.
pub struct Mutation {
    pub label: String,
    pub body: Value,
    pub want: Option<Broken>,
}

#[derive(Clone, Debug)]
enum Step {
    Key(String),
    Index(usize),
}

fn leaves(value: &Value, path: &mut Vec<Step>, out: &mut Vec<Vec<Step>>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                path.push(Step::Key(key.clone()));
                leaves(inner, path, out);
                path.pop();
            }
        }
        Value::Array(items) => {
            for (index, inner) in items.iter().enumerate() {
                path.push(Step::Index(index));
                leaves(inner, path, out);
                path.pop();
            }
        }
        _ => out.push(path.clone()),
    }
}

fn at<'a>(root: &'a mut Value, path: &[Step]) -> &'a mut Value {
    path.iter().fold(root, |value, step| match step {
        Step::Key(key) => &mut value[key.as_str()],
        Step::Index(index) => &mut value[*index],
    })
}

/// Where a leaf is one of the things the comparison leaves out: under `cache_control`, or the
/// text of an SDK reminder (`Some(false)` for the other leaves of a reminder, which are not
/// the host's either way, and whose change can make it something else: they are not tried).
fn left_out(root: &Value, path: &[Step]) -> Option<bool> {
    let mut value = root;
    for (depth, step) in path.iter().enumerate() {
        value = match step {
            Step::Key(key) if key == "cache_control" => return Some(true),
            Step::Key(key) => &value[key.as_str()],
            Step::Index(index) => &value[*index],
        };
        if continuity::sdk_owned(value) && continuity::framed_user_input(value).is_none() {
            let text_leaf = matches!(path.get(depth + 1), Some(Step::Key(key)) if key == "text")
                && depth + 2 == path.len();
            return Some(text_leaf);
        }
    }
    None
}

fn changed(leaf: &Value) -> Value {
    match leaf {
        Value::String(text) => Value::String(format!("{text} ")),
        Value::Bool(flag) => Value::Bool(!flag),
        Value::Number(number) => json!(number.as_i64().map_or(1, |n| n + 1)),
        _ => json!("changed"),
    }
}

/// Every mechanical change to the first `limit` messages of `request` (each leaf, each key,
/// each block, each message), and to its instructions and catalog when `whole`. A change to a
/// message is caught as that message; `truncate_to`/`appended` give what cutting or extending
/// the list means to the comparison being tried.
pub fn mutations(
    request: &mock::Recorded,
    limit: usize,
    whole: bool,
    truncated: (usize, Broken),
    appended: Option<Broken>,
) -> Vec<Mutation> {
    let original = request.body.clone();
    let mut out = Vec::new();
    let mut push = |label: String, body: Value, want: Option<Broken>| {
        out.push(Mutation { label, body, want });
    };
    // Leaves of the messages, as paths from the body.
    let mut paths = Vec::new();
    for index in 0..limit {
        leaves(
            &original["messages"][index],
            &mut vec![Step::Key("messages".into()), Step::Index(index)],
            &mut paths,
        );
    }
    for path in paths {
        let Step::Index(index) = path[1] else {
            unreachable!()
        };
        let mut body = original.clone();
        let leaf = at(&mut body, &path);
        *leaf = changed(&leaf.clone());
        match left_out(&original, &path) {
            None => push(format!("leaf {path:?}"), body, Some(Broken::Message(index))),
            Some(true) => push(format!("left out {path:?}"), body, None),
            Some(false) => {}
        }
    }
    for index in 0..limit {
        // A key taken away from, and one added to, every object of the message; a block taken
        // away; the message taken away, swapped with the next one, and one put in before it.
        let mut objects = Vec::new();
        collect_objects(
            &original["messages"][index],
            &mut vec![Step::Key("messages".into()), Step::Index(index)],
            &mut objects,
        );
        for path in objects {
            if left_out(&original, &path).is_some() {
                continue;
            }
            let mut body = original.clone();
            let keys: Vec<String> = at(&mut body, &path)
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            for key in keys {
                let mut body = original.clone();
                at(&mut body, &path).as_object_mut().unwrap().remove(&key);
                push(
                    format!("key {key} removed at {path:?}"),
                    body,
                    (key != "cache_control").then_some(Broken::Message(index)),
                );
            }
            at(&mut body, &path)["extra"] = json!(1);
            push(
                format!("key added at {path:?}"),
                body,
                Some(Broken::Message(index)),
            );
        }
        if let Some(blocks) = original["messages"][index]["content"].as_array() {
            for (block, kept) in blocks.iter().enumerate() {
                let mut body = original.clone();
                body["messages"][index]["content"]
                    .as_array_mut()
                    .unwrap()
                    .remove(block);
                push(
                    format!("block {block} of message {index} removed"),
                    body,
                    (!left_out_block(kept)).then_some(Broken::Message(index)),
                );
            }
        }
        let mut body = original.clone();
        body["messages"].as_array_mut().unwrap().remove(index);
        push(
            format!("message {index} removed"),
            body,
            Some(Broken::Message(index)),
        );
        let mut body = original.clone();
        body["messages"].as_array_mut().unwrap().insert(
            index,
            json!({"role": "user", "content": [{"type": "text", "text": "inserted"}]}),
        );
        push(
            format!("a message inserted before {index}"),
            body,
            Some(Broken::Message(index)),
        );
        if index + 1 < limit {
            let mut body = original.clone();
            body["messages"]
                .as_array_mut()
                .unwrap()
                .swap(index, index + 1);
            push(
                format!("messages {index} and {} swapped", index + 1),
                body,
                Some(Broken::Message(index)),
            );
        }
    }
    let mut body = original.clone();
    body["messages"]
        .as_array_mut()
        .unwrap()
        .truncate(truncated.0);
    push(
        format!("cut to {} messages", truncated.0),
        body,
        Some(truncated.1),
    );
    let mut body = original.clone();
    body["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "user", "content": "one more"}));
    push("one message appended".into(), body, appended);
    if whole {
        for field in ["system", "tools"] {
            let mut found = Vec::new();
            leaves(
                &original[field],
                &mut vec![Step::Key(field.into())],
                &mut found,
            );
            let reason = if field == "system" {
                Broken::Instructions
            } else {
                Broken::Catalog
            };
            for path in found {
                let mut body = original.clone();
                let leaf = at(&mut body, &path);
                *leaf = changed(&leaf.clone());
                let billing = field == "system"
                    && original["system"][match path[1] {
                        Step::Index(index) => index,
                        Step::Key(_) => 0,
                    }]["text"]
                        .as_str()
                        .is_some_and(|text| text.starts_with(BILLING));
                let cache = path
                    .iter()
                    .any(|step| matches!(step, Step::Key(key) if key == "cache_control"));
                let want = (!(billing || cache)).then(|| reason.clone());
                push(format!("{field} leaf {path:?}"), body, want);
            }
            let mut body = original.clone();
            body.as_object_mut().unwrap().remove(field);
            push(
                format!("{field} missing"),
                body,
                Some(if field == "system" {
                    Broken::NoInstructions
                } else {
                    Broken::NoTools
                }),
            );
            let mut body = original.clone();
            body[field] = json!([]);
            push(
                format!("{field} empty"),
                body,
                Some(if field == "system" {
                    Broken::NoInstructions
                } else {
                    Broken::NoTools
                }),
            );
        }
    }
    out
}

fn collect_objects(value: &Value, path: &mut Vec<Step>, out: &mut Vec<Vec<Step>>) {
    match value {
        Value::Object(map) => {
            out.push(path.clone());
            for (key, inner) in map {
                path.push(Step::Key(key.clone()));
                collect_objects(inner, path, out);
                path.pop();
            }
        }
        Value::Array(items) => {
            for (index, inner) in items.iter().enumerate() {
                path.push(Step::Index(index));
                collect_objects(inner, path, out);
                path.pop();
            }
        }
        _ => {}
    }
}

/// Runs every mutation of `request` through `check` and returns how many were caught and how
/// many were let through as they must be.
pub fn all_mutations_judged(
    request: &mock::Recorded,
    mutations: &[Mutation],
    check: impl Fn(&mock::Recorded) -> Option<Broken>,
) -> (usize, usize) {
    let (mut caught, mut let_through) = (0, 0);
    for mutation in mutations {
        let mut mutated = request.clone();
        mutated.body = mutation.body.clone();
        let verdict = check(&mutated);
        assert_eq!(verdict, mutation.want, "{}", mutation.label);
        if verdict.is_some() {
            caught += 1;
        } else {
            let_through += 1;
        }
    }
    (caught, let_through)
}

/// What the bridge's MCP server saw, as the observing bundle recorded it.
#[derive(Debug, PartialEq, Eq)]
enum McpBroken {
    NoInitialize,
    NoList,
    Answered,
    Failed,
    NoEarlierList,
    EarlierListDiffers,
    NoLaterList,
    NotAppended,
    LaterListDiffers,
}

/// The responses after the switch are those of a session of their own: an `initialize`
/// response, a `tools/list` response after it, and neither a tool result nor an error.
fn after_switch_broken(delta: &[Value]) -> Option<McpBroken> {
    let Some(start) = delta
        .iter()
        .position(|response| response["result"]["serverInfo"].is_object())
    else {
        return Some(McpBroken::NoInitialize);
    };
    if !delta[start..]
        .iter()
        .any(|response| response["result"]["tools"].is_array())
    {
        return Some(McpBroken::NoList);
    }
    if delta
        .iter()
        .any(|response| response["result"].get("content").is_some())
    {
        return Some(McpBroken::Answered);
    }
    delta
        .iter()
        .any(|response| !response["error"].is_null())
        .then_some(McpBroken::Failed)
}

/// Every list the old session gave is the expected catalog, and the lists after the switch
/// are more of them, each the expected catalog too.
fn lists_broken(before: &[Value], all: &[Value], expected: &Value) -> Option<McpBroken> {
    if before.is_empty() {
        return Some(McpBroken::NoEarlierList);
    }
    if before.iter().any(|list| list != expected) {
        return Some(McpBroken::EarlierListDiffers);
    }
    if all.len() <= before.len() {
        return Some(McpBroken::NoLaterList);
    }
    if all[..before.len()] != *before {
        return Some(McpBroken::NotAppended);
    }
    all[before.len()..]
        .iter()
        .any(|list| list != expected)
        .then_some(McpBroken::LaterListDiffers)
}

fn session_binding(rig: &Rig, run: runtime::RunId) -> Value {
    let copy = rig.copy_of(run).expect("the run's copy exists");
    serde_json::from_slice(&std::fs::read(copy.join("binding.json")).unwrap()).unwrap()
}

/// How the member the run is pinned to stops being the member to send to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MemberMove {
    /// The reconfigured chain no longer has it.
    Removed,
    /// The chain keeps it, with an effort the SDK cannot carry for its model.
    EffortRefused,
}

pub async fn product_member_switch(case: MemberMove) {
    let mock = mock::Mock::start().await;
    let dir = test_socket_dir::SplitDir::new();
    let ca = dir.sockets().join("mock-ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let ledger = SpawnLedger::new();
    let work_base = dir.sockets().join("sdk");
    install_host_services(ledger.clone(), &work_base).unwrap();
    let bus = Arc::new(EventBus::new(2048));
    let presets = tempfile::tempdir().unwrap();
    std::fs::create_dir(presets.path().join("presets")).unwrap();
    for (name, body) in [(SONNET_ENTRY, SONNET_PRESET), (OPUS_ENTRY, OPUS_PRESET)] {
        std::fs::write(
            presets.path().join("presets").join(format!("{name}.md")),
            body,
        )
        .unwrap();
    }
    let mut started = config_with(sdk_profile_on(&mock, ca.clone(), observed_bundle_dir()));
    configure(
        &mut started,
        &[("worker", SONNET_ENTRY), ("opus", OPUS_ENTRY)],
    );
    // The same profile, account and models; the member the run is pinned to is gone.
    let mut reconfigured = config_with(sdk_profile_on(&mock, ca, observed_bundle_dir()));
    match case {
        MemberMove::Removed => configure(&mut reconfigured, &[("opus", OPUS_ENTRY)]),
        MemberMove::EffortRefused => {
            configure(
                &mut reconfigured,
                &[("worker", SONNET_ENTRY), ("opus", OPUS_ENTRY)],
            );
            // Sonnet 4.6 does not carry `xhigh`: the pinned member is refused before the send.
            reconfigured.agents.worker.base.models[0].reasoning_effort = Some("xhigh".into());
        }
    }

    let live = Arc::new(SwitchableModel::new(
        compose_model(&started, &bus).expect("the SDK profile composes"),
    ));
    let executed = Arc::new(Executed::default());
    let mut executor = ToolExecutor::new(bus.clone());
    for tool in host_tools(&executed) {
        executor.register(tool).unwrap();
    }
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(executor), live.clone())
        .with_config_prompts(&runtime::CatalogBuildInput {
            config: &started,
            user_presets_dir: Some(presets.path()),
            available_agents: &[],
            available_skills: &[],
        })
        .expect("the product prompt catalog builds");
    let rig = Rig {
        runtime,
        bus: bus.clone(),
        mock,
        ledger,
        executed,
        dir,
        work_base,
        db: None,
        bundle: observed_bundle_dir(),
    }
    .with_storage();
    let mut phases = rig.bus.subscribe();
    let mut evidence = rig.bus.subscribe();

    let old_text = format!(
        "P1-O-old {} [call-tool:{READ}:{{\"path\":\"fixture\"}}]",
        "old member session content. ".repeat(100)
    );
    let run = rig
        .runtime
        .delegate_chat(
            "p1-member",
            Role::Worker,
            old_text.clone(),
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
    let before = session_binding(&rig, run);
    assert_eq!(before["model"], MODEL);
    assert!(before["transition"].is_null());
    assert_eq!(rig.mock.requests().len(), 2, "O: the call and its result");
    // What the host itself says the run is given, before anything moves: the member's frozen
    // instructions and the tools it offers. The expectations below are built from this and from
    // the fixture, not from any request the SDK sent.
    let preview = rig
        .runtime
        .preview_base_context(runtime::base_context::BaseContextRequest {
            conversation: true,
            ..runtime::base_context::BaseContextRequest::new(Role::Worker)
        })
        .await
        .unwrap();
    let host_system = preview
        .sections
        .iter()
        .filter(|section| section.kind.in_system_message())
        .map(|section| section.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(host_system.contains(SONNET_PRESET) && !host_system.contains(OPUS_PRESET));
    let mcp_before = McpSeen::read(&rig, run);
    assert_eq!(
        mcp_before.calls.len(),
        1,
        "O's one call: {:#?}",
        mcp_before.calls
    );

    // The reconfiguration is not a request: nothing reaches the SDK or the model for it.
    live.replace(compose_model(&reconfigured, &rig.bus).expect("the SDK profile composes"));
    assert_eq!(rig.mock.requests().len(), 2);

    let turns = [
        (
            "B",
            format!(
                "P1-B-first on the next member. {}",
                "new member session content. ".repeat(100)
            ),
        ),
        ("F", "P1-F-follow-up on the next member".to_owned()),
        ("N", "P1-N-the next normal turn".to_owned()),
    ];
    for (_, text) in &turns {
        rig.runtime.send_message(run, text.clone()).unwrap();
        until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
    }
    let after = session_binding(&rig, run);

    let wire = rig.mock.requests();
    assert_eq!(wire.len(), 5, "O (two requests), B, F and N");
    let (o_call, o_result, b, f, n) = (&wire[0], &wire[1], &wire[2], &wire[3], &wire[4]);
    assert_eq!(
        wire.iter().map(|r| r.model.as_str()).collect::<Vec<_>>(),
        [MODEL, MODEL, OPUS, OPUS, OPUS],
        "the member's model is the SDK session's own, from its start"
    );

    // The frozen instructions: each request carries its member's preset once, and the member
    // moved only that part.
    for request in [o_call, o_result] {
        assert_eq!(preset_blocks(request, SONNET_PRESET).len(), 1);
        assert!(preset_blocks(request, OPUS_PRESET).is_empty());
    }
    let old_system = &preset_blocks(o_result, SONNET_PRESET)[0];
    for request in [b, f, n] {
        assert!(preset_blocks(request, SONNET_PRESET).is_empty());
        assert_eq!(
            preset_blocks(request, OPUS_PRESET),
            [old_system.replace(SONNET_PRESET, OPUS_PRESET)],
            "the frozen member preset changed, nothing else of the instructions"
        );
    }
    // The old history and its tool pair, in order, under the same call ID; the exact messages
    // are checked against the fixture below.
    let old_history = owned_messages(o_result);
    for request in [b, f, n] {
        assert_eq!(
            history_broken(&old_history, &owned_messages(request), false),
            None
        );
        assert_eq!(continuity::catalog(request), continuity::catalog(o_result));
        // No `/model` command: the member change is the session's start, not a command.
        let all = request.body["messages"].to_string();
        assert!(
            !all.contains("/model") && !all.contains("local-command"),
            "{all}"
        );
    }
    assert!(continuity::message_ids(b).starts_with(&continuity::message_ids(o_result)));

    // The same run, the same SDK session: resumed in place on its own copy.
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(after["model"], OPUS);
    assert_ne!(after["system_digest"], before["system_digest"]);
    assert_eq!(after["catalog_digest"], before["catalog_digest"]);
    assert_eq!(after["pending"], json!([]));
    let transition = &after["transition"];
    assert_eq!(transition["method"], "resume_new_member");
    assert_eq!(transition["reasons"], json!(["member"]));
    assert_eq!(transition["session_id"], before["session_id"]);
    assert_eq!(transition["old_model"], MODEL);
    assert_eq!(transition["new_model"], OPUS);
    assert_eq!(transition["old_system_digest"], before["system_digest"]);
    assert_eq!(transition["new_system_digest"], after["system_digest"]);
    assert_eq!(
        transition["old_catalog_digest"],
        transition["new_catalog_digest"]
    );

    // What the user is told, and what the model is not: one diagnostic, never in the input.
    let (events, lag) = evidence.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event was missed");
    let mut boundary_notes = Vec::new();
    let mut started_calls = 0;
    let mut fallbacks = Vec::new();
    let mut unavailable = Vec::new();
    for event in events {
        match event.kind {
            EventKind::Diagnostic(diagnostic)
                if diagnostic.code
                    == event_bus::event::diagnostic_codes::PROVIDER_SESSION_BOUNDARY =>
            {
                boundary_notes.push(diagnostic.detail);
            }
            EventKind::Diagnostic(diagnostic)
                if diagnostic.code == event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE =>
            {
                unavailable.push(diagnostic);
            }
            EventKind::Tool(ToolEvent::ToolStarted { .. }) => started_calls += 1,
            EventKind::Provider(ProviderEvent::FallbackTriggered {
                from_model,
                to_model,
                failure,
                ..
            }) => fallbacks.push((from_model, to_model, failure)),
            EventKind::Provider(ProviderEvent::RequestFailed { .. }) => {
                panic!("the switch is a route change between turns, not a failed request")
            }
            _ => {}
        }
    }
    match case {
        MemberMove::Removed => assert!(
            fallbacks.is_empty() && unavailable.is_empty(),
            "the switch is a route change between turns, not a failed request: {fallbacks:?}"
        ),
        // One move to the next member, announced once, with no failed request: the refused
        // member was skipped unsent (the wire holds no request for it past O).
        MemberMove::EffortRefused => {
            assert_eq!(
                fallbacks,
                [(
                    Some(MODEL.to_owned()),
                    OPUS.to_owned(),
                    event_bus::ProviderFailureKind::Other
                )]
            );
            let [warning] = unavailable.as_slice() else {
                panic!("expected one provider-unavailable diagnostic: {unavailable:?}");
            };
            assert_eq!(warning.severity, event_bus::DiagnosticSeverity::Warning);
            assert!(
                warning.detail.contains(MODEL) && warning.detail.contains("xhigh"),
                "{}",
                warning.detail
            );
        }
    }
    assert_eq!(boundary_notes.len(), 1, "{boundary_notes:?}");
    assert!(boundary_notes[0].contains("resumed in place for member"));
    assert!(boundary_notes[0].contains(&before["session_id"].as_str().unwrap().to_owned()));
    assert!(
        wire.iter()
            .all(|r| !r.body.to_string().contains("resumed in place"))
    );
    // Nothing ran again: the one call is O's, and no callback came after the switch.
    assert_eq!(started_calls, 1);
    assert_eq!(
        rig.executed.calls(),
        [(READ.to_owned(), json!({"path":"fixture"}))]
    );

    // F -> N reuses the whole previous input of the session; a hit on the shared preamble and
    // catalog alone does not pass.
    assert!(
        n.cached_bytes + 32 * mock::BYTES_PER_TOKEN >= f.prompt_bytes,
        "N reused {} of F's {} input bytes",
        n.cached_bytes,
        f.prompt_bytes
    );
    assert!(f.prompt_bytes > 3000 && n.cached_bytes > 3000);

    // The same continuation, compared on what the host owns instead of on counted bytes: all of
    // F is the prefix of N as structure, and the instructions and the tool catalog are the
    // same (and not empty). Only the SDK's reminders, `cache_control` and the string/array form
    // of a content are left out.
    assert_eq!(prefix_broken(f, n), None);
    assert_eq!(prefix_broken(b, f), None);
    for request in &wire {
        assert!(
            owned_messages(request)
                .iter()
                .all(|message| message["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|block| block.get("surfaced_as").is_none())),
            "no mid-turn user input in this scenario, so no frame is looked through"
        );
    }

    // What the host owns of every request, expected from the fixture's inputs and results (the
    // user texts, the tool's output, the mock's replies) and built as the structure the wire
    // carries. The wire of O is not the source of any of it. The tool result is the host's
    // output followed by the newline Claude Code adds, measured once and held exactly.
    let user = |text: &str| json!({"role": "user", "content": [{"type": "text", "text": text}]});
    let assistant =
        |text: &str| json!({"role": "assistant", "content": [{"type": "text", "text": text}]});
    let call = (
        "toolu_mock1a",
        format!("mcp__evorch__{READ}"),
        json!({"path": "fixture"}),
    );
    // A reply answers a request of as many messages as come before it.
    let expected = vec![
        user(&old_text),
        json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": call.0, "name": call.1, "input": call.2}]}),
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": call.0,
             "content": [{"type": "text", "text": "contents of fixture\n"}]}]}),
        assistant("Mock done after tool results"),
        user(&turns[0].1),
        assistant("Mock reply to message 5"),
        user(&turns[1].1),
        assistant("Mock reply to message 7"),
        user(&turns[2].1),
    ];
    for (request, upto) in [(o_call, 1), (o_result, 3), (b, 5), (f, 7), (n, 9)] {
        assert_eq!(owned_messages(request), expected[..upto]);
    }

    // The comparisons are not vacuous. Every leaf of what F put into N, every key and block of
    // it, each message (taken away, put in before, swapped) and the instructions and catalog
    // are changed one at a time, against the F -> N comparison and against the fixture; each
    // change is caught for its own reason, except the three things that are left out.
    let f_len = owned_messages(f).len();
    let against_f = mutations(n, f_len, true, (f_len, Broken::NotLonger), None);
    let (caught_f, through_f) =
        all_mutations_judged(n, &against_f, |request| prefix_broken(f, request));
    let against_fixture = mutations(n, 9, false, (8, Broken::Message(8)), Some(Broken::Length));
    let (caught_fixture, through_fixture) = all_mutations_judged(n, &against_fixture, |request| {
        history_broken(&expected, &owned_messages(request), true)
    });
    eprintln!(
        "mutations: F->N {caught_f} caught, {through_f} left out; fixture {caught_fixture} caught, {through_fixture} left out"
    );
    // F's own text (message 6) is among the leaves tried, and a trailing space on it is caught.
    let f_block = n.body["messages"][6]["content"]
        .as_array()
        .unwrap()
        .iter()
        .position(|block| block["text"] == turns[1].1)
        .expect("F's text is a block of its message in N");
    let f_text = format!(
        "leaf [Key(\"messages\"), Index(6), Key(\"content\"), Index({f_block}), Key(\"text\")]"
    );
    for mutations in [&against_f, &against_fixture] {
        assert!(mutations.iter().any(|mutation| {
            mutation.label == f_text && mutation.want == Some(Broken::Message(6))
        }));
    }
    assert!(
        against_f
            .iter()
            .any(|m| m.label.starts_with("system leaf") && m.want.is_none())
    );
    assert!(
        against_f
            .iter()
            .any(|m| m.label.starts_with("left out") && m.want.is_none())
    );
    assert!(
        against_f
            .iter()
            .any(|m| m.label.starts_with("system leaf") && m.want.is_some())
    );
    assert!(
        against_f
            .iter()
            .any(|m| m.label.starts_with("tools leaf") && m.want.is_some())
    );
    // F's text inside an SDK reminder is the host's content in a place the comparison drops.
    let mut hidden = n.clone();
    hidden.body["messages"][6]["content"] = json!([{
        "type": "text",
        "text": format!("{}{}</system-reminder>", continuity::REMINDER_OPEN, turns[1].1)
    }]);
    assert_eq!(prefix_broken(f, &hidden), Some(Broken::HiddenHost));
    // What is left out stays left out: one more reminder, a cache marker somewhere else, the
    // string form of a content.
    let mut more_reminders = n.clone();
    more_reminders.body["messages"][6]["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "text", "text": format!("{}x</system-reminder>", continuity::REMINDER_OPEN)}));
    let mut marker = n.clone();
    marker.body["messages"][0]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
    let mut as_string = n.clone();
    as_string.body["messages"][6]["content"] = json!(turns[1].1);
    for left_out in [&more_reminders, &marker, &as_string] {
        assert_eq!(prefix_broken(f, left_out), None);
        assert_eq!(
            history_broken(&expected, &owned_messages(left_out), true),
            None
        );
    }

    // The tools the run is offered, by the host's own account of them. The fixture's four host
    // tools are checked in full against the fixture's description and schema. The runtime's own
    // tools are normalised by the provider (their listed schema is not the host's byte for
    // byte), so for those the names are the host's and the definition must not move across turns.
    let host_names: Vec<String> = preview
        .tools
        .iter()
        .filter(|tool| tool.description == HOST_TOOL_DESCRIPTION)
        .map(|tool| tool.name.clone())
        .collect();
    assert_eq!(host_names.len(), 4, "{host_names:?}");
    assert!(host_names.iter().any(|name| name == READ));
    let mut expected_names: Vec<String> = preview
        .tools
        .iter()
        .map(|tool| format!("mcp__evorch__{}", tool.name))
        .collect();
    expected_names.sort();
    let system_of = |request: &mock::Recorded| {
        let blocks = preset_blocks(request, "MEMBER-");
        assert_eq!(blocks.len(), 1);
        blocks[0].clone()
    };
    for request in [o_call, o_result] {
        assert_eq!(system_of(request), host_system);
    }
    for request in [b, f, n] {
        assert_eq!(
            system_of(request),
            host_system.replace(SONNET_PRESET, OPUS_PRESET)
        );
    }
    for request in &wire {
        let sent = request.body["tools"].as_array().unwrap();
        assert_eq!(
            sent.iter()
                .map(|tool| tool["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>(),
            expected_names
        );
        for name in &host_names {
            let tool = sent
                .iter()
                .find(|tool| tool["name"] == format!("mcp__evorch__{name}"))
                .unwrap();
            assert_eq!(tool["description"], HOST_TOOL_DESCRIPTION);
            assert_eq!(tool["input_schema"], host_tool_schema());
        }
    }

    // The bridge's own MCP server, as the observing bundle recorded it. The old session listed
    // the host's catalog (every list of it, at least one); the lists after the switch are more
    // of them, each the same catalog; and the responses after the switch are those of a session
    // of its own (`initialize`, then `tools/list`), with no tool result and no error. The one
    // call is O's, answered once with the host's output; nothing was called after the switch.
    let expected_list = Value::Array(
        preview
            .tools
            .iter()
            .map(|tool| {
                json!({"name": tool.name, "description": tool.description,
                       "inputSchema": tool.input_schema})
            })
            .collect(),
    );
    let mcp = McpSeen::read(&rig, run);
    assert_eq!(
        lists_broken(&mcp_before.lists, &mcp.lists, &expected_list),
        None,
        "{:#?}",
        mcp.lists
    );
    assert_eq!(
        mcp.responses[..mcp_before.responses.len()],
        mcp_before.responses[..]
    );
    assert_eq!(
        after_switch_broken(&mcp.responses[mcp_before.responses.len()..]),
        None,
        "{:#?}",
        mcp.responses
    );
    assert_eq!(mcp.calls, mcp_before.calls, "no callback after the switch");
    assert_eq!(mcp.calls.len(), 1);
    assert_eq!(mcp.calls[0]["tool_use_id"], call.0);
    assert_eq!(mcp.calls[0]["name"], READ);
    assert_eq!(mcp.calls[0]["input"], call.2);
    let answers: Vec<_> = mcp
        .responses
        .iter()
        .filter(|response| response["id"] == mcp.calls[0]["id"])
        .collect();
    assert_eq!(answers.len(), 1, "{:#?}", mcp.responses);
    assert!(answers[0]["error"].is_null());
    assert_eq!(
        answers[0]["result"]["content"],
        json!([{"type": "text", "text": "contents of fixture"}])
    );
    assert!(!answers[0]["result"]["isError"].as_bool().unwrap_or(false));
    assert_eq!(
        mcp.responses
            .iter()
            .filter(|response| response["result"].get("content").is_some())
            .count(),
        1,
        "the one call's result is the only tool result there is"
    );

    // The MCP judgements are not vacuous either, on records made up for it.
    let init = json!({"id": "s:initialize", "result": {"serverInfo": {"name": "evorch"}}});
    let list = json!({"id": "s:tools-list", "result": {"tools": []}});
    let result = json!({"id": 2, "result": {"content": []}});
    let error = json!({"id": 3, "error": {"code": -1}});
    assert_eq!(after_switch_broken(&[init.clone(), list.clone()]), None);
    for (delta, want) in [
        (vec![], McpBroken::NoInitialize),
        (vec![list.clone()], McpBroken::NoInitialize),
        (vec![result.clone()], McpBroken::NoInitialize),
        (vec![list.clone(), init.clone()], McpBroken::NoList),
        (vec![init.clone()], McpBroken::NoList),
        (
            vec![init.clone(), list.clone(), result.clone()],
            McpBroken::Answered,
        ),
        (
            vec![init.clone(), list.clone(), error.clone()],
            McpBroken::Failed,
        ),
    ] {
        assert_eq!(after_switch_broken(&delta), Some(want));
    }
    let (one, other) = (json!([{"name": "a"}]), json!([{"name": "b"}]));
    assert_eq!(
        lists_broken(
            std::slice::from_ref(&one),
            &[one.clone(), one.clone()],
            &one
        ),
        None
    );
    for (before, all, want) in [
        (vec![], vec![one.clone()], McpBroken::NoEarlierList),
        (
            vec![other.clone()],
            vec![other.clone(), one.clone()],
            McpBroken::EarlierListDiffers,
        ),
        // The old session listed twice and the new one never: not a session of its own.
        (
            vec![one.clone(), one.clone()],
            vec![one.clone(), one.clone()],
            McpBroken::NoLaterList,
        ),
        (vec![one.clone()], vec![one.clone()], McpBroken::NoLaterList),
        (
            vec![one.clone(), one.clone()],
            vec![other.clone(), one.clone(), one.clone()],
            McpBroken::NotAppended,
        ),
        (
            vec![one.clone()],
            vec![one.clone(), other.clone()],
            McpBroken::LaterListDiffers,
        ),
    ] {
        assert_eq!(lists_broken(&before, &all, &one), Some(want));
    }

    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut phases, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

/// A block the comparison leaves out whole: an SDK reminder.
fn left_out_block(block: &Value) -> bool {
    continuity::sdk_owned(block) && continuity::framed_user_input(block).is_none()
}

/// The host's messages of a request: `continuity::host_messages`, and any key of a message
/// other than its role and content kept as it is (the helper builds a message from those two).
pub fn owned_messages(request: &mock::Recorded) -> Vec<Value> {
    let raw = request.body["messages"].as_array().unwrap();
    continuity::host_messages(request)
        .into_iter()
        .zip(raw)
        .map(|(mut owned, raw)| {
            for (key, value) in raw.as_object().unwrap() {
                if key != "role" && key != "content" {
                    owned[key.as_str()] = value.clone();
                }
            }
            owned
        })
        .collect()
}
