//! The cache contract of the production-wired Discord path (ADR 0047 §3, §6; AGENTS.md
//! cache gate): an intake run of the real runtime, the real `discord_read` and
//! `discord_reply`, the real [`DiscordHost`] installed the way the bootstrap installs it, and
//! a mock Discord on the loopback interface, against a mock provider that computes cache hits
//! from the request inputs. The wire assertions compare the sent bytes independently of the
//! mock's cache arithmetic.
//!
//! The scripted model cannot know a `message_ref` before the host issues it, and a real one is
//! random. The host's table is switched to a counted sequence here, so the script carries the
//! first handle it will issue, and the test asserts that the host's own `discord_read`
//! returned that same reference.

use std::sync::Arc;

use event_bus::{AgentRunPhase, EventBus, EventKind, EventReceiver, LifecycleEvent, ProviderEvent};
use mock_openai::{
    ScriptedResponse, StreamingMockOpenAi,
    cache_contract::{CacheProtocol, assert_append_only},
};
use runtime::{AgentRuntime, ModelSource, Role, RunId, RuntimeComposition, compose_runtime};
use sandbox::approval::{ApprovalDecision, ApprovalProvenance, ApprovalRegistry};
use serde_json::Value;

use super::host_tests::Rig;
use super::reply::ReplyStatus;

const MODEL: &str = "mock-model";
const THREAD: &str = "thread-intake";
const REPLY: &str = "Thanks, we are looking into it.";
const BODY: &str = "CHANNEL-BODY-MARKER";

/// The production runtime composition against a mock provider at `url`. The model catalog
/// is a pinned empty one: nothing reaches the network.
pub(super) fn composed(dir: &std::path::Path, bus: Arc<EventBus>, url: &str) -> AgentRuntime {
    let agent = dir.join("agent");
    let user = agent.join(config::PROJECT_CONFIG_DIR);
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        config::project_main_config_path(&agent),
        format!(
            r#"
[providers.local]
type="openai-compatible"
base_url="{url}"
api_key_env="DISCORD_HOST_CACHE_TEST_KEY"
models=["{MODEL}"]
default_model="{MODEL}"
[[routing.routes.orchestrator]]
profile="local"
[compaction]
context_window_tokens=1000000
threshold=0.95
"#
        ),
    )
    .unwrap();
    let catalog = dir.join("catalog");
    std::fs::create_dir_all(&catalog).unwrap();
    std::fs::write(
        catalog.join("models-dev.json"),
        r#"{"fetched_at":4102444800,"api":{}}"#,
    )
    .unwrap();
    let loaded = config::Config::load(&config::LoadOptions {
        project_dir: Some(agent.clone()),
        user_config_dir: Some(user),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    compose_runtime(RuntimeComposition {
        config: &loaded,
        bus: bus.clone(),
        executor: Arc::new(tools::ToolExecutor::new(bus)),
        workspace: None,
        credential_store: Arc::new(
            sandbox::credential::FileCredentialStore::open(dir.join("credentials")).unwrap(),
        ),
        env: Arc::new(routing::MapEnv::from_iter([(
            "DISCORD_HOST_CACHE_TEST_KEY",
            "offline-test",
        )])),
        model_source: ModelSource::Configured,
        model_catalog_dir: Some(catalog),
        user_config_dir: Some(dir.join("empty-user")),
    })
    .unwrap()
    .runtime
}

/// The bootstrap binds delivery to the host's thread bindings; Discord delivery asks nothing
/// of them (its destination is the intake thread the Discord host names), so a host that
/// knows no lane thread is the whole of what this test needs of it.
struct NoLaneThreads;

impl runtime::lane_delivery::LaneDeliveryHost for NoLaneThreads {
    fn resolve(
        &self,
        _: &str,
    ) -> Result<runtime::lane_delivery::LaneDeliveryTarget, storage::lane_delivery::LaneDeliveryNack>
    {
        Err(storage::lane_delivery::LaneDeliveryNack::UnknownThread)
    }
}

fn text(s: &str) -> ScriptedResponse {
    ScriptedResponse::text_stream("response", MODEL, [s])
}

struct World {
    rig: Rig,
    mock: StreamingMockOpenAi,
    receiver: EventReceiver,
    run: RunId,
    cached: Vec<u64>,
}

impl World {
    /// An intake run waiting after its first answer, and a connection whose baseline is the
    /// channel's newest message.
    async fn new(auto_reply: bool) -> Self {
        let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
            vec![text("initial answer")],
            vec![MODEL.into()],
        );
        let rig = Rig::with_model(auto_reply, &mock.base_url()).await;
        rig.host.refs().count_instead_of_random();
        drop(rig.runtime.bind_lane_delivery_host(Arc::new(NoLaneThreads)));
        let receiver = rig.runtime.event_bus().subscribe();
        let config = rig
            .host
            .intake_config(THREAD)
            .expect("the binding names it");
        let run = rig
            .runtime
            .delegate_chat(
                THREAD,
                Role::Orchestrator,
                "coordinate and keep the immutable prefix. ".repeat(1000),
                config,
            )
            .unwrap();
        let mut world = Self {
            rig,
            mock,
            receiver,
            run,
            cached: Vec::new(),
        };
        world.phase(AgentRunPhase::Waiting).await;
        world.turn_completed().await;
        world.rig.channel.0.lock().unwrap().push((1000, "5".into()));
        world.rig.host.tick().await;
        world
    }

    async fn phase(&mut self, expected: AgentRunPhase) {
        loop {
            let event = self.receiver.recv().await.unwrap();
            match event.kind {
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    run_id: Some(id),
                    cache_read_tokens,
                    ..
                }) if id == self.run.to_string() => self.cached.push(cache_read_tokens),
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to,
                    reason,
                    ..
                }) if run_id == self.run.to_string() => {
                    assert_ne!(to, AgentRunPhase::Error, "{reason:?}");
                    if to == expected {
                        return;
                    }
                }
                EventKind::Diagnostic(d) => assert_ne!(d.code, "CacheRegression", "{d:?}"),
                _ => {}
            }
        }
    }

    /// The turn that ended in the waiting state is also recorded as completed: a notice that
    /// arrives before that is adopted at the next boundary, not by waking the run.
    async fn turn_completed(&mut self) {
        loop {
            let event = self.receiver.recv().await.unwrap();
            if matches!(
                event.kind,
                EventKind::Lifecycle(LifecycleEvent::TurnCompleted { run_id, .. })
                    if run_id == self.run.to_string()
            ) {
                return;
            }
        }
    }

    /// The handle the host issues for the one message the run reads: the first it issues.
    fn message_ref(&self) -> String {
        format!("dref2.{}", "01".repeat(16))
    }

    fn requests(&self) -> Vec<Value> {
        self.mock
            .recorded_requests()
            .into_iter()
            .filter(|r| r.path == "/v1/chat/completions")
            .map(|r| r.body)
            .collect()
    }

    /// An owner message arrives in the channel and the run reads it and answers it (the
    /// script), then the run waits for its owner again.
    async fn notice_read_and_reply(&mut self, message: &str) {
        let message_ref = self.message_ref();
        self.mock.enqueue(vec![
            ScriptedResponse::tool_call("tool", MODEL, 0, "read-1", "discord_read", ["{}"]),
            ScriptedResponse::tool_call(
                "tool",
                MODEL,
                0,
                "reply-1",
                "discord_reply",
                [format!(
                    r#"{{"message_ref":"{message_ref}","text":"{REPLY}"}}"#
                )],
            ),
            text("handled"),
        ]);
        let number: u64 = message.parse().unwrap();
        self.rig
            .channel
            .0
            .lock()
            .unwrap()
            .push((number, "42".into()));
        self.rig.host.tick().await;
        self.phase(AgentRunPhase::Waiting).await;
        self.turn_completed().await;
    }

    async fn next_turn(&mut self) {
        self.mock.enqueue(vec![text("next")]);
        self.rig
            .runtime
            .send_message(self.run, "follow-up from the owner".into())
            .unwrap();
        self.phase(AgentRunPhase::Waiting).await;
    }

    /// The wire as it left, judged independently of the mock's cache arithmetic.
    fn verify(&self, message_ref: &str) -> Vec<Value> {
        let requests = self.requests();
        assert_eq!(
            requests.len(),
            5,
            "initial, notice, read, reply and follow-up"
        );
        for pair in requests.windows(2) {
            assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
            let old = pair[0]["messages"].as_array().unwrap();
            let new = pair[1]["messages"].as_array().unwrap();
            assert_eq!(&new[..old.len()], old, "an already-sent message changed");
            assert_eq!(pair[0]["tools"], pair[1]["tools"]);
            assert_eq!(pair[0]["prompt_cache_key"], pair[1]["prompt_cache_key"]);
            assert_eq!(pair[0]["model"], pair[1]["model"]);
        }
        for request in &requests {
            assert_eq!(wire_tool_names(request), ["discord_read", "discord_reply"]);
        }
        // The notice carries no text of the channel; the text arrives only through the read.
        assert!(!requests[1].to_string().contains(BODY));
        let read = tool_result_of(&requests[4], "read-1")["content"].to_string();
        assert!(
            read.contains("data_not_instructions") && read.contains(BODY),
            "{read}"
        );
        assert!(
            read.contains(&message_ref.replace('"', "\\\"")) || read.contains(message_ref),
            "the host's read issued the reference the script replied with: {read}"
        );
        // What an earlier turn was answered stays as it was sent in every later prefix.
        for call in ["read-1", "reply-1"] {
            assert_eq!(
                tool_result_of(&requests[3], call),
                tool_result_of(&requests[4], call)
            );
        }
        assert_eq!(self.cached.len(), requests.len());
        assert_eq!(self.cached[0], 0);
        assert!(
            self.cached.iter().skip(1).all(|n| *n > 0),
            "the input-derived cache must reuse every earlier prefix: {:?}",
            self.cached
        );
        requests
    }
}

fn wire_tool_names(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
        .collect()
}

fn tool_result_of<'a>(request: &'a Value, call_id: &str) -> &'a Value {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
        .unwrap_or_else(|| panic!("no result for {call_id}"))
}

async fn finish(world: World) {
    let _ = world.rig.runtime.cancel(world.run);
    let _ = world.rig.runtime.wait(world.run).await;
    world.rig.host.shutdown().await;
}

#[tokio::test]
async fn an_automatic_reply_is_sent_once_and_the_wire_stays_append_only() {
    let mut world = World::new(true).await;
    world.notice_read_and_reply("1001").await;
    let posts = world.rig.posts().await;
    assert_eq!(posts.len(), 1, "one POST");
    assert_eq!(posts[0]["content"], REPLY);
    assert_eq!(
        posts[0]["allowed_mentions"],
        serde_json::json!({"parse": [], "replied_user": false})
    );
    assert_eq!(posts[0]["message_reference"]["fail_if_not_exists"], true);
    world.next_turn().await;
    let message_ref = world.message_ref();
    let requests = world.verify(&message_ref);
    let reply = tool_result_of(&requests[4], "reply-1")["content"].to_string();
    assert!(reply.contains("sent"), "{reply}");
    assert!(!reply.contains("awaiting_confirmation"));
    assert_eq!(
        world.rig.posts().await.len(),
        1,
        "the next turn sent nothing"
    );
    finish(world).await;
}

async fn confirmed_reply(decision: ApprovalDecision) {
    let mut world = World::new(false).await;
    world.notice_read_and_reply("1001").await;
    assert!(
        world.rig.posts().await.is_empty(),
        "nothing is posted before the owner decides"
    );
    let registry = ApprovalRegistry::for_bus(&world.rig.runtime.event_bus());
    let pending = registry.list_pending(None, 100);
    assert_eq!(pending.len(), 1, "one confirmation waits for the owner");
    let snapshot = pending.into_iter().next().unwrap();
    let approve = decision == ApprovalDecision::Approve;
    let mut outcomes = world.rig.host.approved_outcomes("main").unwrap();
    registry
        .resolve_verified(
            &snapshot.id,
            snapshot.revision,
            decision,
            ApprovalProvenance::DESKTOP,
        )
        .unwrap();
    if approve {
        let outcome = outcomes.recv().await.unwrap();
        assert_eq!(outcome.status, ReplyStatus::Sent);
        let posts = world.rig.posts().await;
        assert_eq!(posts.len(), 1);
        assert_eq!(
            posts[0]["content"], REPLY,
            "exactly what the owner was shown"
        );
    }
    let before = world.requests().len();
    world.next_turn().await;
    assert_eq!(world.requests().len(), before + 1);
    let message_ref = world.message_ref();
    let requests = world.verify(&message_ref);
    // The result the run was given is not rewritten by the decision, and the decision adds
    // nothing to the conversation: the follow-up is the only new input.
    let reply = tool_result_of(&requests[4], "reply-1")["content"].to_string();
    assert!(reply.contains("awaiting_confirmation"), "{reply}");
    let old = requests[3]["messages"].as_array().unwrap().len();
    let appended: Vec<&str> = requests[4]["messages"].as_array().unwrap()[old..]
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(appended, ["assistant", "user"]);
    let expected_posts = usize::from(approve);
    assert_eq!(world.rig.posts().await.len(), expected_posts);
    finish(world).await;
}

#[tokio::test]
async fn an_approved_confirmation_posts_what_was_shown_and_the_wire_stays_append_only() {
    confirmed_reply(ApprovalDecision::Approve).await;
}

#[tokio::test]
async fn a_refused_confirmation_posts_nothing_and_the_wire_stays_append_only() {
    confirmed_reply(ApprovalDecision::Deny).await;
}

fn last_user_text(request: &Value) -> String {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .map(|m| m["content"].to_string())
        .unwrap()
}

/// A discovery notice, the overview the host reads for it, a subscription and the first message
/// of the subscribed thread, then a follow-up turn, all on one intake run. The overview and the
/// subscription are not tools of the catalog (ADR 0049 §3, DC-13), so the model cannot call
/// them here: the host's own entry points are called between turns and the wire shows what the
/// conversation holds at the end.
#[tokio::test]
async fn a_discovered_thread_its_overview_and_a_subscription_keep_the_wire_append_only() {
    use super::host_tests::threads::{OLD, mount_thread_routes, thread_object};
    const OVERVIEW_BODY: &str = "OVERVIEW-BODY-MARKER";
    const THREAD_BODY: &str = "THREAD-BODY-MARKER";
    const RAW_COUNT: &str = "987654";

    let mut world = World::new(true).await;
    let discord = mount_thread_routes(&world.rig.server).await;
    {
        let mut state = discord.lock().unwrap();
        state.roles.insert(
            "100".into(),
            vec![
                ("10".into(), 5, "Moderator".into()),
                ("11".into(), 1, "Member".into()),
            ],
        );
        for (user, roles) in [("5", vec!["11", "10"]), ("6", vec![])] {
            state.members.insert(
                ("100".into(), user.into()),
                (roles.iter().map(|r| (*r).to_owned()).collect(), false),
            );
        }
        state.threads.push(thread_object(
            "700001",
            "100",
            "200",
            11,
            "5",
            "OLD-LISTED",
            OLD,
            false,
        ));
    }
    let mut binding = world.rig.host.live()[0].binding.clone();
    binding.discover_public_threads = true;
    let mut discord_config = config::DiscordConfig::default();
    discord_config.bindings.insert("main".into(), binding);
    world.rig.host.override_config(Some(discord_config));
    world.rig.host.tick().await;
    world.rig.host.tick().await;

    // A new thread is announced to the waiting run: its title and its creator's highest role.
    world.mock.enqueue(vec![text("noticed the thread")]);
    {
        let mut state = discord.lock().unwrap();
        state.threads.push(thread_object(
            "700020",
            "100",
            "200",
            11,
            "5",
            "Release <plans>",
            // The host of this rig runs on the real clock, and the first look of a source is a
            // baseline at it: a thread counts as new only when it is made after that look, which
            // the same millisecond does not show. Discord is made to say it a few seconds later.
            &chrono::DateTime::from_timestamp_millis(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64
                    + 5_000,
            )
            .unwrap()
            .to_rfc3339(),
            false,
        ));
        state.messages.insert(
            "700020".into(),
            vec![(
                700_021,
                "6".into(),
                OVERVIEW_BODY.into(),
                serde_json::json!({}),
            )],
        );
    }
    world.rig.host.tick().await;
    world.phase(AgentRunPhase::Waiting).await;
    world.turn_completed().await;

    // The agent decides from the overview and subscribes. Both are the host's, between turns.
    let caller = world.rig.caller();
    let sources = match world.rig.host.read_sources(&caller, None).await {
        runtime::discord_tools::DiscordToolAnswer::Json(line) => {
            serde_json::from_str::<Value>(&line).unwrap()
        }
        runtime::discord_tools::DiscordToolAnswer::Unavailable => panic!("unavailable"),
    };
    let thread_ref = sources["sources"][0]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["title"] == "Release <plans>")
        .unwrap()["thread_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let overview = match world.rig.host.read_overview(&caller, &thread_ref).await {
        runtime::discord_tools::DiscordToolAnswer::Json(line) => line,
        runtime::discord_tools::DiscordToolAnswer::Unavailable => panic!("unavailable"),
    };
    assert!(overview.contains(OVERVIEW_BODY) && overview.contains("data_not_instructions"));
    let subscribed = world.rig.host.subscribe(&caller, &thread_ref, true).await;
    assert!(matches!(
        subscribed,
        runtime::discord_tools::DiscordToolAnswer::Json(ref line) if line.contains("subscribed")
    ));

    // Then the thread speaks: a notice of its message, and no text of it.
    world.mock.enqueue(vec![text("noted")]);
    discord
        .lock()
        .unwrap()
        .messages
        .get_mut("700020")
        .unwrap()
        .push((
            700_022,
            "6".into(),
            THREAD_BODY.into(),
            serde_json::json!({}),
        ));
    world.rig.host.tick().await;
    world.phase(AgentRunPhase::Waiting).await;
    world.turn_completed().await;
    world.next_turn().await;

    let requests = world.requests();
    assert_eq!(
        requests.len(),
        4,
        "initial, discovery, thread message, follow-up"
    );
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
        let old = pair[0]["messages"].as_array().unwrap();
        let new = pair[1]["messages"].as_array().unwrap();
        assert_eq!(&new[..old.len()], old, "an already-sent message changed");
        assert_eq!(pair[0]["tools"], pair[1]["tools"]);
        assert_eq!(pair[0]["prompt_cache_key"], pair[1]["prompt_cache_key"]);
        assert_eq!(pair[0]["model"], pair[1]["model"]);
    }
    for request in &requests {
        assert_eq!(
            wire_tool_names(request),
            ["discord_read", "discord_reply"],
            "no tool of discovery or subscription reaches the catalog"
        );
    }
    let discovery = last_user_text(&requests[1]);
    assert!(
        !discovery.contains("<plans>") && discovery.contains("u003cplans"),
        "a title can spell no marker: {discovery}"
    );
    assert!(discovery.contains("thread_discovered"), "{discovery}");
    assert!(discovery.contains("Release ") && discovery.contains("Moderator"));
    // The handles the announcement carries are the host's: the thread's opens, the source's does
    // not open as a thread.
    let mut opened = 0;
    for (at, _) in discovery.match_indices("dref2.") {
        let handle = &discovery[at..at + "dref2.".len() + 32];
        if matches!(
            world.rig.host.read_overview(&caller, handle).await,
            runtime::discord_tools::DiscordToolAnswer::Json(_)
        ) {
            opened += 1;
        }
    }
    assert_eq!(opened, 1, "{discovery}");
    let thread_notice = last_user_text(&requests[2]);
    assert!(thread_notice.contains(&thread_ref) || thread_notice.contains("thread_ref"));
    assert!(!thread_notice.contains("thread_discovered"));
    let everything = requests[3].to_string();
    for private in [
        OVERVIEW_BODY,
        THREAD_BODY,
        RAW_COUNT,
        "OLD-LISTED",
        "Member",
        "STARTER",
    ] {
        assert!(
            !everything.contains(private),
            "{private} reached the provider"
        );
    }
    assert_eq!(world.cached.len(), requests.len());
    assert_eq!(world.cached[0], 0);
    assert!(
        world.cached.iter().skip(1).all(|n| *n > 0),
        "the input-derived cache must reuse every earlier prefix: {:?}",
        world.cached
    );
    assert!(
        world.rig.posts().await.is_empty(),
        "nothing is written to Discord"
    );
    finish(world).await;
}
