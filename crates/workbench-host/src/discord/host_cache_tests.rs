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
            assert_eq!(
                wire_tool_names(request),
                [
                    "discord_delete_message",
                    "discord_read",
                    "discord_reply",
                    "discord_set_member_role",
                    "discord_subscribe",
                    "intake_propose_work",
                ]
            );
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
    let mut outcomes = world.rig.host.approved_outcomes("main:100:200").unwrap();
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

/// A discovery notice, the overview the model reads for it and the subscription it asks for through
/// the public tools, the first message of the subscribed thread, then a follow-up turn, all on one
/// intake run. The wire shows what the conversation holds at the end: the notices carry no text of
/// the thread, and the overview is only the result of the model's own read.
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

    // The agent decides from the overview and subscribes. Both are the host's, between turns. The
    // thread's reference is the one its announcement carried to the provider: of the handles
    // there, the thread's opens as a thread and the source's does not.
    let caller = world.rig.caller();
    let announcement = last_user_text(&world.requests()[1]);
    let mut thread_ref = None;
    for (at, _) in announcement.match_indices("dref2.") {
        let handle = &announcement[at..at + "dref2.".len() + 32];
        if matches!(
            world.rig.host.read_overview(&caller, handle).await,
            runtime::discord_tools::DiscordToolAnswer::Json(_)
        ) {
            assert!(
                thread_ref.replace(handle.to_owned()).is_none(),
                "{announcement}"
            );
        }
    }
    let thread_ref = thread_ref.expect("the announcement carries a reference that opens");
    // The model reads the overview and follows the thread by calling the public tools; the host
    // answers them, and their results are the only place the overview text may reach the provider.
    let call = |id: &str, name: &str, args: String| {
        mock_openai::ScriptedResponse::tool_call("tool", "mock-model", 0, id, name, [args.as_str()])
    };
    world.mock.enqueue(vec![
        call(
            "c-overview",
            "discord_read",
            serde_json::json!({"view": "overview", "ref": thread_ref}).to_string(),
        ),
        call(
            "c-follow",
            "discord_subscribe",
            serde_json::json!({"thread_ref": thread_ref, "subscribed": true}).to_string(),
        ),
        text("decided to follow"),
    ]);
    world
        .rig
        .runtime
        .send_message(world.run, "decide about the thread".into())
        .unwrap();
    world.phase(AgentRunPhase::Waiting).await;
    world.turn_completed().await;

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
        7,
        "initial, discovery, the decision (overview, subscription, answer), thread message, follow-up"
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
            [
                "discord_delete_message",
                "discord_read",
                "discord_reply",
                "discord_set_member_role",
                "discord_subscribe",
                "intake_propose_work",
            ],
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
    let thread_notice = last_user_text(&requests[5]);
    assert!(thread_notice.contains(&thread_ref) || thread_notice.contains("thread_ref"));
    assert!(!thread_notice.contains("thread_discovered"));
    let everything = requests[6].to_string();
    // The overview is the result of the model's own read and nothing else carries it.
    let overview = tool_result_of(&requests[6], "c-overview")["content"].to_string();
    assert!(overview.contains(OVERVIEW_BODY) && overview.contains("data_not_instructions"));
    assert!(
        tool_result_of(&requests[6], "c-follow")["content"]
            .to_string()
            .contains("subscribed")
    );
    for message in requests[6]["messages"].as_array().unwrap() {
        if message["role"] != "tool" {
            assert!(
                !message.to_string().contains(OVERVIEW_BODY),
                "the overview text is outside text of a result only: {message}"
            );
        }
    }
    for private in [THREAD_BODY, RAW_COUNT, "OLD-LISTED", "Member", "STARTER"] {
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

/// A followed thread, a reply into it and the deletion of one of its messages, all on one intake
/// run, then a follow-up turn. Neither the reply into a thread nor the deletion adds anything to
/// the conversation the provider holds (the deletion is not a tool, and a thread's reply is the
/// host's own write), and the catalog is the two tools it always was: the wire stays append-only
/// and the input-derived cache reuses every earlier prefix (ADR 0049 §4; DC-5, DC-13).
#[tokio::test]
async fn a_reply_into_a_followed_thread_and_a_deletion_keep_the_wire_append_only() {
    use runtime::discord_tools::{DiscordToolAnswer, DiscordToolSink};
    use serde_json::json;
    use wiremock::matchers::{method, path_regex};
    use wiremock::{Mock, ResponseTemplate};

    use super::adapter_tests::{HISTORY, VIEW, mount_guild_access_over};
    use super::host_tests::threads::{OLD, mount_thread_routes, thread_object};

    let mut world = World::new(true).await;
    let discord = mount_thread_routes(&world.rig.server).await;
    mount_guild_access_over(
        &world.rig.server,
        VIEW | HISTORY | (1 << 11) | (1 << 38) | (1 << 13),
        1,
    )
    .await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/api/v10/channels/700020/messages$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "90001"})))
        .mount(&world.rig.server)
        .await;
    Mock::given(method("DELETE"))
        .and(path_regex(r"^/api/v10/channels/700020/messages/700021$"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&world.rig.server)
        .await;
    {
        let mut state = discord.lock().unwrap();
        state
            .roles
            .insert("100".into(), vec![("11".into(), 1, "Member".into())]);
        for user in ["5", "6"] {
            state
                .members
                .insert(("100".into(), user.into()), (vec![], false));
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
    binding.thread_auto_reply = true;
    let mut discord_config = config::DiscordConfig::default();
    discord_config.bindings.insert("main".into(), binding);
    world.rig.host.override_config(Some(discord_config));
    world.rig.host.tick().await;
    world.rig.host.tick().await;

    world.mock.enqueue(vec![text("noticed the thread")]);
    {
        let mut state = discord.lock().unwrap();
        state.threads.push(thread_object(
            "700020",
            "100",
            "200",
            11,
            "5",
            "Release plans",
            // The host of this rig runs on the real clock: Discord is made to say the thread was
            // made a few seconds after the first look, which is what makes it a new one.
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
            vec![(700_021, "6".into(), "OPENING-WORDS".into(), json!({}))],
        );
    }
    world.rig.host.tick().await;
    world.phase(AgentRunPhase::Waiting).await;
    world.turn_completed().await;

    let caller = world.rig.caller();
    let announcement = last_user_text(&world.requests()[1]);
    let mut thread_ref = None;
    for (at, _) in announcement.match_indices("dref2.") {
        let handle = &announcement[at..at + "dref2.".len() + 32];
        if matches!(
            world.rig.host.read_overview(&caller, handle).await,
            DiscordToolAnswer::Json(_)
        ) {
            thread_ref = Some(handle.to_owned());
        }
    }
    let thread_ref = thread_ref.expect("the announcement carries a reference that opens");
    assert!(matches!(
        world.rig.host.subscribe(&caller, &thread_ref, true).await,
        DiscordToolAnswer::Json(ref line) if line.contains("subscribed")
    ));

    world.mock.enqueue(vec![text("noted")]);
    discord
        .lock()
        .unwrap()
        .messages
        .get_mut("700020")
        .unwrap()
        .push((700_022, "6".into(), "QUESTION-WORDS".into(), json!({})));
    world.rig.host.tick().await;
    world.phase(AgentRunPhase::Waiting).await;
    world.turn_completed().await;

    // Between turns the host reads the thread and writes to it: a reply to the question and the
    // deletion of the opening post, both by references it issued under the subscription.
    let read = match world
        .rig
        .host
        .read_thread_messages(&caller, &thread_ref, None, None)
        .await
    {
        DiscordToolAnswer::Json(line) => serde_json::from_str::<Value>(&line).unwrap(),
        DiscordToolAnswer::Unavailable => panic!("unavailable"),
    };
    let reference = |marker: &str| {
        read["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["text"].as_str().is_some_and(|t| t.contains(marker)))
            .unwrap_or_else(|| panic!("{marker} is not shown: {read}"))["message_ref"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let answered = world
        .rig
        .host
        .reply(&caller, reference("QUESTION-WORDS"), REPLY.into())
        .await;
    assert!(matches!(answered, DiscordToolAnswer::Json(ref line) if line.contains("\"sent\"")));
    let removed = world
        .rig
        .host
        .delete_message(&caller, reference("OPENING-WORDS"))
        .await;
    assert!(matches!(removed, DiscordToolAnswer::Json(ref line) if line.contains("\"deleted\"")));
    world.next_turn().await;

    let requests = world.requests();
    assert_eq!(
        requests.len(),
        4,
        "initial, discovery, thread message, follow-up: a write of the host is no request"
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
            [
                "discord_delete_message",
                "discord_read",
                "discord_reply",
                "discord_set_member_role",
                "discord_subscribe",
                "intake_propose_work",
            ],
            "no tool of deletion reaches the catalog"
        );
    }
    let everything = requests[3].to_string();
    for private in ["OPENING-WORDS", "QUESTION-WORDS", REPLY] {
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
    let posts = world.rig.posts().await;
    assert_eq!(posts.len(), 1, "one reply, into the thread");
    assert_eq!(posts[0]["content"], REPLY);
    assert_eq!(posts[0]["message_reference"]["channel_id"], "700020");
    let deletes = world
        .rig
        .server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method.as_str() == "DELETE")
        .count();
    assert_eq!(deletes, 1, "one deletion");
    finish(world).await;
}

/// Giving a person the one chosen role, and taking it away, are writes of the host between turns:
/// they are no tool and no request, and they change no notice the provider already holds. The
/// notices that follow (the person's own, quiet while they hold the role, and everybody else's) are
/// appended like any other, the catalog stays the two tools it always was, and the input-derived
/// cache reuses every earlier prefix (ADR 0049 §4; DC-5, DC-13). The chosen role, the person and the
/// quiet reach the provider nowhere.
#[tokio::test]
async fn giving_and_taking_away_the_chosen_role_keep_the_wire_append_only() {
    use runtime::discord_tools::{DiscordToolAnswer, DiscordToolSink};

    use super::host_tests::role_tests::mount_role_routes;
    use super::host_tests::threads::mount_thread_routes;

    let mut world = World::new(true).await;
    let discord = mount_thread_routes(&world.rig.server).await;
    mount_role_routes(&world.rig.server, &discord).await;
    {
        let mut state = discord.lock().unwrap();
        for user in ["42", "45"] {
            state
                .members
                .insert(("100".into(), user.into()), (vec![], false));
        }
    }
    let mut binding = world.rig.host.live()[0].binding.clone();
    binding.quarantine_role_id = Some(config::DiscordId::try_from("20").unwrap());
    let mut discord_config = config::DiscordConfig::default();
    discord_config.bindings.insert("main".into(), binding);
    world.rig.host.override_config(Some(discord_config));

    let announce = |world: &World, id: u64, author: &str| {
        world
            .rig
            .channel
            .0
            .lock()
            .unwrap()
            .push((id, author.to_owned()));
    };
    world.mock.enqueue(vec![text("noticed the first")]);
    announce(&world, 1001, "42");
    world.rig.host.tick().await;
    world.phase(AgentRunPhase::Waiting).await;
    world.turn_completed().await;

    // Between turns the host reads the message and gives its author the role: one PUT, no request.
    let read = match world.rig.host.read(&world.rig.caller(), None, None).await {
        DiscordToolAnswer::Json(line) => serde_json::from_str::<Value>(&line).unwrap(),
        DiscordToolAnswer::Unavailable => panic!("unavailable"),
    };
    let first = read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["text"].as_str().is_some_and(|t| t.contains("#1001 ")))
        .expect("the first message is shown")["message_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut caller = world.rig.caller();
    caller.call_id = "call-give".into();
    let given = world
        .rig
        .host
        .set_member_role(&caller, first.clone(), true)
        .await;
    assert!(matches!(given, DiscordToolAnswer::Json(ref line) if line.contains("\"applied\"")));

    // While they hold it what they write is quiet; somebody else's is noticed.
    announce(&world, 1002, "42");
    world.rig.host.tick().await;
    world.mock.enqueue(vec![text("noticed the second")]);
    announce(&world, 1003, "45");
    world.rig.host.tick().await;
    world.phase(AgentRunPhase::Waiting).await;
    world.turn_completed().await;
    assert_eq!(
        world
            .rig
            .count("SELECT COUNT(*) FROM discord_notices WHERE message_id='1002'"),
        0
    );

    // A window later the role is taken away; what they write next is noticed again.
    rusqlite::Connection::open(world.rig.dir.path().join("host.db"))
        .unwrap()
        .execute(
            "UPDATE discord_role_attempts SET reserved_at=reserved_at-120000",
            [],
        )
        .unwrap();
    let mut caller = world.rig.caller();
    caller.call_id = "call-take".into();
    let taken = world.rig.host.set_member_role(&caller, first, false).await;
    assert!(matches!(taken, DiscordToolAnswer::Json(ref line) if line.contains("\"applied\"")));
    world.mock.enqueue(vec![text("noticed the third")]);
    announce(&world, 1004, "42");
    world.rig.host.tick().await;
    world.phase(AgentRunPhase::Waiting).await;
    world.turn_completed().await;
    world.next_turn().await;

    let requests = world.requests();
    assert_eq!(
        requests.len(),
        5,
        "initial, three notices, follow-up: a role write of the host is no request"
    );
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
        let old = pair[0]["messages"].as_array().unwrap();
        let new = pair[1]["messages"].as_array().unwrap();
        assert_eq!(&new[..old.len()], old, "an already-sent message changed");
        assert_eq!(pair[0]["tools"], pair[1]["tools"]);
        assert_eq!(pair[0]["prompt_cache_key"], pair[1]["prompt_cache_key"]);
        assert_eq!(pair[0]["model"], pair[1]["model"]);
        assert_eq!(pair[0]["messages"][0], pair[1]["messages"][0], "the System");
    }
    for request in &requests {
        assert_eq!(
            wire_tool_names(request),
            [
                "discord_delete_message",
                "discord_read",
                "discord_reply",
                "discord_set_member_role",
                "discord_subscribe",
                "intake_propose_work",
            ],
            "no tool of role changes reaches the catalog"
        );
    }
    let everything = requests[4].to_string();
    for private in [BODY, "quarantine", "roles/20", "call-give"] {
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
    let writes: Vec<(String, String)> = world
        .rig
        .server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path().contains("/roles/"))
        .map(|r| (r.method.to_string(), r.url.path().to_owned()))
        .collect();
    assert_eq!(
        writes,
        [
            (
                "PUT".to_owned(),
                "/api/v10/guilds/100/members/42/roles/20".to_owned()
            ),
            (
                "DELETE".to_owned(),
                "/api/v10/guilds/100/members/42/roles/20".to_owned()
            ),
        ]
    );
    finish(world).await;
}

/// What the intake's history holds of a proposal it made through the real tools: the tool row the
/// owner's screen draws as **Handed off to** once it knows the post. The host answers a proposal in
/// one shape; this reads the row back through `ReadCommittedHistory` and compares it with the file
/// the screen's own tests read (`tests/fixtures/discord_propose_answer.json`), so a change of the
/// answer breaks one side or the other here.
#[tokio::test]
async fn a_proposal_is_a_tool_row_of_the_intake_history_in_the_shape_the_screen_reads() {
    use workbench_protocol::ids::ThreadId;
    use workbench_protocol::queries::{HistoryDirection, PageRequest, ReadCommittedHistory};
    use workbench_protocol::views::{MessageContent, MessageRole, ToolCallStatus};

    let mut world = World::new(true).await;
    let project = world.rig.dir.path().join("project").canonicalize().unwrap();
    let mut recorder = world.rig.runtime.event_bus().subscribe_for_storage();
    let file = world.rig.config_dir().join("config.toml");
    let config = std::fs::read_to_string(&file)
        .unwrap()
        .replace(
            "intake_thread = \"thread-intake\"\n",
            "intake_thread = \"thread-intake\"\nlead_thread = \"thread-lead\"\n",
        )
        .replace(
            "[discord.bindings.main.users.42]\nstanding = \"owner\"\n",
            "",
        );
    std::fs::write(&file, config).unwrap();
    let discord = super::host_tests::threads::mount_thread_routes(&world.rig.server).await;
    discord
        .lock()
        .unwrap()
        .members
        .insert(("100".into(), "42".into()), (vec![], false));
    world
        .rig
        .storage
        .handle()
        .set_discord_candidate_route(
            storage::discord_candidate::DiscordCandidateIntake {
                project_key: project.to_string_lossy().into_owned(),
                intake_thread: THREAD.into(),
            },
            Some("thread-lead".into()),
        )
        .unwrap();
    let message_ref = world.message_ref();
    world.mock.enqueue(vec![
        ScriptedResponse::tool_call("tool", MODEL, 0, "read-1", "discord_read", ["{}"]),
        ScriptedResponse::tool_call(
            "tool",
            MODEL,
            0,
            "propose-1",
            "intake_propose_work",
            [format!(r#"{{"message_ref":"{message_ref}"}}"#)],
        ),
        text("proposed"),
    ]);
    world
        .rig
        .channel
        .0
        .lock()
        .unwrap()
        .push((1001, "42".into()));
    world.rig.host.tick().await;
    world.phase(AgentRunPhase::Waiting).await;
    world.turn_completed().await;
    for event in recorder.drain_pending_snapshot() {
        if matches!(event.kind, EventKind::Tool(_) | EventKind::Message(_)) {
            world
                .rig
                .storage
                .handle()
                .append_event(None, &event)
                .unwrap();
        }
    }

    let history = crate::queries::Bodies::default()
        .history(
            &world.rig.runtime,
            &crate::queries::Pager::default(),
            &ReadCommittedHistory {
                direction: HistoryDirection::Forward,
                thread: ThreadId::new(THREAD).unwrap(),
                run: None,
                page: PageRequest {
                    cursor: None,
                    limit: 200,
                },
            },
        )
        .unwrap();
    let row = history
        .items
        .iter()
        .find(|m| {
            m.tool
                .as_ref()
                .is_some_and(|t| t.tool_name == "intake_propose_work")
        })
        .expect("the proposal is in the history");
    let tool = row.tool.as_ref().unwrap();
    assert_eq!(
        (row.role, tool.status),
        (MessageRole::Tool, ToolCallStatus::Succeeded)
    );
    let MessageContent::Inline { text: answer } = &row.content else {
        panic!("the answer is inline: {row:?}")
    };
    let Some(MessageContent::Inline { text: input }) = &tool.input else {
        panic!("the input is inline: {tool:?}")
    };
    let mut answer: Value = serde_json::from_str(answer).unwrap();
    let candidate = answer["candidate_id"].as_str().unwrap();
    assert!(
        storage::discord_candidate::valid_candidate_id(candidate),
        "{candidate}"
    );
    answer["candidate_id"] = Value::from("dcand-00000000000000000000000000000000");
    assert_eq!(
        serde_json::json!({ "tool_name": tool.tool_name, "input": input, "answer": answer }),
        serde_json::from_str::<Value>(include_str!(
            "../../tests/fixtures/discord_propose_row.json"
        ))
        .unwrap(),
        "the screen reads this very file"
    );
    finish(world).await;
}
