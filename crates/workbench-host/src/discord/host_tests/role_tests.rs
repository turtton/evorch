//! The one role the owner chose for a guild, given to and taken away from the author of a message
//! the agent holds a reference of (ADR 0049 §4; DC-2, DC-9, DC-10), against a mock Discord on the
//! loopback interface. The settings format of this build has no field for the role (DC-13), so it
//! is given to the host through its test-only configuration seam, the way `writes` gives the
//! automatic replies. Nothing here sleeps: every step is an explicit tick and the fake clock.
//!
//! The guild `100` of the mock has the owner `1`, the chosen role `20`, a plain role `30`, an
//! administrator role `40`, the bot's role `50` (with `MANAGE_ROLES`, at the top but one) and a role
//! `60` above the bot. Members: `5` nobody, `6` holds the chosen role, `7` an administrator through
//! `40`, `8` as high as the bot, `9` another bot, `10` above the bot, `11` holds `30`, `12` unknown
//! to Discord.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use config::{DiscordConfig, DiscordVisibility};
use runtime::discord_tools::{DiscordToolAnswer, DiscordToolSink};
use sandbox::approval::ApprovalRegistry;
use serde_json::{Value, json};
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, Request, Respond, ResponseTemplate};
use workbench_protocol::envelope::{Provenance, Surface};
use workbench_protocol::ids::ClientId;

use super::ref_of;
use super::threads::{NEW, Rules, Shared, World, json_of, thread_object};
use crate::discord::adapter_tests::overwrite;

const SEND: u64 = 1 << 11;
const ADMINISTRATOR: u64 = 1 << 3;
const MANAGE_ROLES: u64 = 1 << 28;
const MINUTE: i64 = 60_000;
const THREAD_ID: &str = "700901";
const REAL: i64 = 1_800_000_000_000;

/// The ID Discord gives a message written at `ms` (milliseconds since the Unix epoch).
fn id_at(ms: i64) -> u64 {
    ((ms - 1_420_070_400_000) as u64) << 22
}

fn id(text: &str) -> config::DiscordId {
    config::DiscordId::try_from(text).unwrap()
}

fn status(answer: DiscordToolAnswer) -> String {
    match answer {
        DiscordToolAnswer::Json(line) => serde_json::from_str::<Value>(&line).unwrap()["status"]
            .as_str()
            .unwrap()
            .to_owned(),
        DiscordToolAnswer::Unavailable => "unavailable".into(),
    }
}

/// Something to run once, right before the guild answers for the `n`-th time.
type GuildHook = Arc<Mutex<Option<(usize, Box<dyn FnOnce() + Send>)>>>;

/// Something to run once, while the next role write is in flight.
type WriteHook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// The guild as `GET /guilds/100` gives it: its owner and the permissions of its roles.
struct GuildObject {
    state: Shared,
    owner: &'static str,
    /// How many times the guild was asked for, and something to run once, right before it answers
    /// the `n`-th time.
    asked: Arc<AtomicUsize>,
    hook: GuildHook,
}

impl Respond for GuildObject {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let nth = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        let due = {
            let mut hook = self.hook.lock().unwrap();
            if hook.as_ref().is_some_and(|(at, _)| *at == nth) {
                hook.take()
            } else {
                None
            }
        };
        if let Some((_, run)) = due {
            run();
        }
        let state = self.state.lock().unwrap();
        let mut roles = vec![json!({
            "id": "100",
            "permissions": (super::VIEW | super::HISTORY | SEND).to_string(),
        })];
        for (role, _, _) in state.roles.get("100").into_iter().flatten() {
            let (bits, _) = state
                .role_flags
                .get(&("100".to_owned(), role.clone()))
                .copied()
                .unwrap_or_default();
            roles.push(json!({"id": role, "permissions": bits.to_string()}));
        }
        ResponseTemplate::new(200).set_body_json(json!({"owner_id": self.owner, "roles": roles}))
    }
}

/// `PUT` and `DELETE /guilds/{guild}/members/{member}/roles/{role}`: Discord's `204`, and, unless
/// the test says the write is lost, the member's roles change by that one role.
struct RoleWrite {
    state: Shared,
    applies: Arc<AtomicBool>,
    /// Something to run once, while the next write is in flight.
    hook: WriteHook,
}

impl Respond for RoleWrite {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        if let Some(run) = self.hook.lock().unwrap().take() {
            run();
        }
        let path = request.url.path().to_owned();
        let parts: Vec<&str> = path.split('/').collect();
        let (guild, member, role) = (parts[4], parts[6], parts[8]);
        if self.applies.load(Ordering::SeqCst) {
            let mut state = self.state.lock().unwrap();
            let held = state
                .members
                .entry((guild.to_owned(), member.to_owned()))
                .or_default();
            if request.method.as_str() == "PUT" {
                if !held.0.iter().any(|have| have == role) {
                    held.0.push(role.to_owned());
                }
            } else {
                held.0.retain(|have| have != role);
            }
        }
        ResponseTemplate::new(204)
    }
}

/// A second parent channel of the same guild: `(id, author)` newest first on read.
struct Feed(Arc<Mutex<Vec<(u64, String)>>>);

impl Respond for Feed {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
        let number = |key: &str| query.get(key).and_then(|v| v.parse::<u64>().ok());
        let mut all = self.0.lock().unwrap().clone();
        all.sort_unstable_by_key(|m| std::cmp::Reverse(m.0));
        let page: Vec<Value> = all
            .into_iter()
            .filter(|(id, _)| number("before").is_none_or(|before| *id < before))
            .filter(|(id, _)| number("after").is_none_or(|after| *id > after))
            .take(number("limit").unwrap_or(50) as usize)
            .map(|(id, author)| {
                json!({
                    "id": id.to_string(),
                    "channel_id": "201",
                    "author": {"id": author},
                    "type": 0,
                    "content": format!("{} #{id}", super::BODY),
                    "timestamp": "2026-01-02T03:04:05.000000+00:00",
                    "mentions": [],
                    "mention_roles": [],
                    "mention_everyone": false,
                })
            })
            .collect();
        ResponseTemplate::new(200).set_body_json(page)
    }
}

/// What differs from case to case: the role the owner chose and how it and the bot stand.
#[derive(Clone)]
struct Setup {
    chosen: Option<&'static str>,
    chosen_position: u64,
    chosen_bits: u64,
    chosen_managed: bool,
    bot_bits: u64,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            chosen: Some("20"),
            chosen_position: 2,
            chosen_bits: 0,
            chosen_managed: false,
            bot_bits: MANAGE_ROLES,
        }
    }
}

/// The guild `100` as this module describes it: its roles with their permissions and its members.
fn seed_guild(state: &Shared, setup: &Setup) {
    let mut state = state.lock().unwrap();
    for (role, position, bits, managed) in [
        (
            "20",
            setup.chosen_position,
            setup.chosen_bits,
            setup.chosen_managed,
        ),
        ("30", 5, 0, false),
        ("40", 3, ADMINISTRATOR, false),
        ("50", 9, setup.bot_bits, false),
        ("60", 10, 0, false),
    ] {
        state
            .roles
            .entry("100".into())
            .or_default()
            .push((role.into(), position, role.into()));
        state
            .role_flags
            .insert(("100".into(), role.into()), (bits, managed));
    }
    for (member, roles, bot) in [
        ("300", vec!["50"], true),
        ("1", vec![], false),
        ("5", vec![], false),
        ("6", vec!["20"], false),
        ("7", vec!["40"], false),
        ("8", vec!["50"], false),
        ("9", vec![], true),
        ("10", vec!["60"], false),
        ("11", vec!["30"], false),
    ] {
        state.members.insert(
            ("100".into(), member.into()),
            (roles.iter().map(|r| (*r).to_owned()).collect(), bot),
        );
    }
}

/// The guild and its role writes on any server whose thread routes answer from `state`: what the
/// cache scenario needs to give and take away the role through the host's own entry.
pub(in crate::discord) async fn mount_role_routes(server: &wiremock::MockServer, state: &Shared) {
    seed_guild(state, &Setup::default());
    Mock::given(method("GET"))
        .and(path("/api/v10/guilds/100"))
        .respond_with(GuildObject {
            state: state.clone(),
            owner: "1",
            asked: Arc::default(),
            hook: Arc::default(),
        })
        .with_priority(1)
        .mount(server)
        .await;
    for verb in ["PUT", "DELETE"] {
        Mock::given(method(verb))
            .and(path_regex(
                r"^/api/v10/guilds/100/members/[0-9]+/roles/[0-9]+$",
            ))
            .respond_with(RoleWrite {
                state: state.clone(),
                applies: Arc::new(AtomicBool::new(true)),
                hook: Arc::default(),
            })
            .with_priority(4)
            .mount(server)
            .await;
    }
}

struct Lab {
    w: World,
    applies: Arc<AtomicBool>,
    guild_asked: Arc<AtomicUsize>,
    guild_hook: GuildHook,
    write_hook: WriteHook,
    calls: AtomicUsize,
    feed_b: Arc<Mutex<Vec<(u64, String)>>>,
    setup: Setup,
    has_second: bool,
}

/// The sources the lab holds: the parent `200` (which chose the role) and, if asked, a second
/// parent `201` of the same guild with its own rules.
fn configure(w: &World, chosen: Option<&str>, rules: Rules, second: Option<Rules>) {
    let mut sources = vec![("200", "100", rules)];
    if let Some(rules) = second {
        sources.push(("201", "100", rules));
    }
    w.configure(&sources);
    let mut discord = DiscordConfig::default();
    for live in w.rig.host.live() {
        let mut binding = live.binding.clone();
        if binding.channel_id.as_str() == "200" {
            binding.quarantine_role_id = chosen.map(id);
        }
        discord.bindings.insert(live.resolved.name.clone(), binding);
    }
    w.rig.host.override_config(Some(discord));
}

impl Lab {
    async fn new(setup: Setup, rules: Rules, second: Option<Rules>) -> Self {
        let w = World::new().await;
        seed_guild(&w.state, &setup);
        let applies = Arc::new(AtomicBool::new(true));
        let guild_asked = Arc::new(AtomicUsize::new(0));
        let guild_hook = Arc::new(Mutex::new(None));
        let write_hook = Arc::new(Mutex::new(None));
        Mock::given(method("GET"))
            .and(path("/api/v10/guilds/100"))
            .respond_with(GuildObject {
                state: w.state.clone(),
                owner: "1",
                asked: guild_asked.clone(),
                hook: guild_hook.clone(),
            })
            .with_priority(1)
            .mount(&w.rig.server)
            .await;
        for verb in ["PUT", "DELETE"] {
            Mock::given(method(verb))
                .and(path_regex(
                    r"^/api/v10/guilds/100/members/[0-9]+/roles/[0-9]+$",
                ))
                .respond_with(RoleWrite {
                    state: w.state.clone(),
                    applies: applies.clone(),
                    hook: write_hook.clone(),
                })
                .with_priority(4)
                .mount(&w.rig.server)
                .await;
        }
        let feed_b = Arc::new(Mutex::new(vec![(1000, "5".to_owned())]));
        if second.is_some() {
            Mock::given(method("GET"))
                .and(path("/api/v10/channels/201/messages"))
                .respond_with(Feed(feed_b.clone()))
                .with_priority(1)
                .mount(&w.rig.server)
                .await;
            Mock::given(method("GET"))
                .and(path("/api/v10/channels/201"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "201", "type": 0, "guild_id": "100", "permission_overwrites": [],
                })))
                .mount(&w.rig.server)
                .await;
        }
        let has_second = second.is_some();
        configure(&w, setup.chosen, rules, second);
        w.baseline().await;
        Self {
            w,
            applies,
            guild_asked,
            guild_hook,
            write_hook,
            calls: AtomicUsize::new(0),
            feed_b,
            setup,
            has_second,
        }
    }

    /// Messages of the parent `200`, then a tick that notices them.
    async fn say(&self, authors: &[(u64, &str)]) {
        {
            let mut channel = self.w.rig.channel.0.lock().unwrap();
            for (id, author) in authors {
                channel.push((*id, (*author).to_owned()));
            }
        }
        self.w.tick().await;
    }

    /// Messages of the parent `200` that nothing scans yet.
    fn push(&self, authors: &[(u64, &str)]) {
        let mut channel = self.w.rig.channel.0.lock().unwrap();
        for (id, author) in authors {
            channel.push((*id, (*author).to_owned()));
        }
    }

    /// The clock of the host is `ms` (milliseconds since the Unix epoch).
    fn jump_to(&self, ms: i64) {
        self.w.rig.time.0.store(ms, Ordering::SeqCst);
    }

    async fn say_b(&self, authors: &[(u64, &str)]) {
        {
            let mut feed = self.feed_b.lock().unwrap();
            for (id, author) in authors {
                feed.push((*id, (*author).to_owned()));
            }
        }
        self.w.tick().await;
    }

    /// What the agent reads of the parent `200` (a lab of one source).
    async fn read(&self) -> Value {
        json_of(self.w.rig.host.read(&self.w.rig.caller(), None, None).await)
    }

    /// The reference the agent holds of a message of the parent. With two parents the history of a
    /// source cannot be read by a handle in this build, so the host issues the reference the same
    /// way its read does.
    async fn reference(&self, message: u64) -> String {
        if !self.has_second {
            return ref_of(&self.read().await, &message.to_string());
        }
        let live = self
            .w
            .rig
            .host
            .live()
            .into_iter()
            .find(|live| live.binding.channel_id.as_str() == "200")
            .expect("the parent 200 is live");
        self.w
            .rig
            .host
            .refs()
            .issue(
                config::RefKind::Message,
                &live.binding,
                &live.epochs(),
                id(&message.to_string()),
            )
            .expect("a reference")
    }

    /// A call of its own: every one the runtime stamps has an ID nobody else has.
    async fn set(&self, message_ref: &str, assigned: bool) -> String {
        let call = format!("call-{}", self.calls.fetch_add(1, Ordering::SeqCst) + 1);
        self.set_as(&call, message_ref, assigned).await
    }

    /// The call `call_id`, which the runtime may deliver more than once.
    async fn set_as(&self, call_id: &str, message_ref: &str, assigned: bool) -> String {
        let mut caller = self.w.rig.caller();
        caller.call_id = call_id.to_owned();
        status(
            self.w
                .rig
                .host
                .set_member_role(&caller, message_ref.to_owned(), assigned)
                .await,
        )
    }

    fn later(&self, ms: i64) {
        self.w.rig.time.0.fetch_add(ms, Ordering::SeqCst);
    }

    fn roles_of(&self, member: &str) -> Vec<String> {
        self.w
            .state
            .lock()
            .unwrap()
            .members
            .get(&("100".to_owned(), member.to_owned()))
            .map(|(roles, _)| roles.clone())
            .unwrap_or_default()
    }

    /// The writes that changed a member's roles: method and path, in order.
    async fn writes(&self) -> Vec<(String, String)> {
        self.w
            .rig
            .server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.url.path().contains("/roles/") && r.method.as_str() != "GET")
            .map(|r| (r.method.to_string(), r.url.path().to_owned()))
            .collect()
    }

    fn attempts(&self) -> i64 {
        self.w
            .rig
            .count("SELECT COUNT(*) FROM discord_role_attempts")
    }

    fn pause(&self) -> Option<storage::discord_role::DiscordRolePause> {
        self.w
            .rig
            .storage
            .handle()
            .discord_role_pause("300".into(), "100".into())
            .unwrap()
    }

    fn pending(&self) -> Vec<(String, String)> {
        let mut found: Vec<_> = self
            .w
            .notices()
            .into_iter()
            .filter(|n| n.kind == storage::discord_notice::DiscordNoticeKind::Message)
            .map(|n| (n.channel_id, n.message_id))
            .collect();
        found.sort();
        found
    }

    /// A followed thread of the parent, made by an ordinary member, with one message in it.
    async fn followed_thread(&self) -> (String, String) {
        self.w.add_thread(thread_object(
            THREAD_ID,
            "100",
            "200",
            11,
            "11",
            "Open talk",
            NEW,
            false,
        ));
        self.w.tick().await;
        let caller = self.w.rig.caller();
        let thread_ref = self.w.discoveries()[0].thread_ref.clone().unwrap();
        json_of(self.w.rig.host.subscribe(&caller, &thread_ref, true).await);
        self.w
            .say(THREAD_ID, 700_902, "11", "THREAD-MSG", json!({}));
        self.w.tick().await;
        let read = json_of(
            self.w
                .rig
                .host
                .read_thread_messages(&caller, &thread_ref, None, None)
                .await,
        );
        let message = read["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["text"].as_str().is_some_and(|t| t.contains("THREAD-MSG")))
            .expect("the thread message is shown")["message_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        (thread_ref, message)
    }
}

fn no_approval_waits(lab: &Lab) -> bool {
    ApprovalRegistry::for_bus(&lab.w.rig.runtime.event_bus())
        .list_pending(None, 100)
        .is_empty()
}

fn owner_provenance() -> Provenance {
    Provenance::human(Surface::Desktop, ClientId::new("owner-client").unwrap())
}

// Given: a guild with the chosen role, a member who holds nothing, one who holds only that role
//        because somebody gave it by hand, and one who holds another role
// When: the agent gives the role to the first, takes it from the second and from the first again,
//       and gives and takes it for the third
// Then: each is one PUT or DELETE of that one role of that one member and nothing else, with no
//       approval; the other roles of the member stay as they were; a person who already is as asked
//       costs no request and no attempt; the role of someone nobody in this ledger gave it to can
//       be taken away
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_chosen_role_is_given_and_taken_away_whoever_gave_it() {
    let lab = Lab::new(Setup::default(), Rules::default(), None).await;
    lab.say(&[(1001, "5"), (1002, "6"), (1003, "11")]).await;
    let (five, six, eleven) = (
        lab.reference(1001).await,
        lab.reference(1002).await,
        lab.reference(1003).await,
    );

    assert_eq!(lab.set(&five, true).await, "applied");
    assert_eq!(lab.roles_of("5"), ["20"]);
    lab.later(MINUTE);
    assert_eq!(lab.set(&eleven, true).await, "applied");
    assert_eq!(lab.roles_of("11"), ["30", "20"]);
    lab.later(MINUTE);
    assert_eq!(
        lab.set(&six, false).await,
        "applied",
        "a role nobody here gave can be taken away"
    );
    assert!(lab.roles_of("6").is_empty());
    lab.later(MINUTE);
    assert_eq!(lab.set(&five, false).await, "applied");
    assert!(lab.roles_of("5").is_empty());
    lab.later(MINUTE);
    assert_eq!(lab.set(&five, false).await, "unchanged");
    lab.later(MINUTE);
    assert_eq!(lab.set(&eleven, false).await, "applied");
    assert_eq!(lab.roles_of("11"), ["30"]);

    let put = |member: &str| {
        (
            "PUT".to_owned(),
            format!("/api/v10/guilds/100/members/{member}/roles/20"),
        )
    };
    let delete = |member: &str| {
        (
            "DELETE".to_owned(),
            format!("/api/v10/guilds/100/members/{member}/roles/20"),
        )
    };
    assert_eq!(
        lab.writes().await,
        [put("5"), put("11"), delete("6"), delete("5"), delete("11")]
    );
    assert_eq!(lab.attempts(), 5, "'unchanged' reserved nothing");
    assert!(no_approval_waits(&lab));
    assert_eq!(lab.pause(), None);
}

// Given: a chosen role that carries `Administrator`, that the owner has also written a rule for,
//        a channel overwrite for it, and a second parent of the same guild that has its own rule
//        for the same role
// When: the agent gives it to an ordinary member and takes it from the one who is an administrator
//       through it alone
// Then: both go out: the permissions of the role, the owner's other rules, an overwrite and a shared
//       guild are no reason to refuse; the chosen role is not counted against the person
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_about_the_role_or_the_guild_stands_in_the_way() {
    let rules = Rules {
        users: vec![],
        roles: vec![("20", DiscordVisibility::Ignore, None)],
    };
    let lab = Lab::new(
        Setup {
            chosen_bits: ADMINISTRATOR,
            ..Setup::default()
        },
        rules.clone(),
        Some(rules),
    )
    .await;
    lab.w
        .rig
        .server
        .register(
            Mock::given(method("GET"))
                .and(path("/api/v10/channels/200"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "200", "type": 0, "guild_id": "100",
                    "permission_overwrites": [overwrite("20", 0, 0, SEND)],
                })))
                .with_priority(1),
        )
        .await;
    lab.say(&[(1001, "5"), (1002, "6")]).await;
    let (five, six) = (lab.reference(1001).await, lab.reference(1002).await);
    assert_eq!(lab.set(&five, true).await, "applied");
    lab.later(MINUTE);
    assert_eq!(
        lab.set(&six, false).await,
        "applied",
        "an administrator only through the chosen role can lose it"
    );
    assert_eq!(lab.roles_of("5"), ["20"]);
    assert!(lab.roles_of("6").is_empty());
    assert_eq!(lab.writes().await.len(), 2);
}

// Given: people and roles the bot may not touch, one case at a time: the guild owner, an
//        administrator through another role, a person as high as and one higher than the bot,
//        another bot, the bot itself, a person Discord does not know; and a bot without
//        `MANAGE_ROLES`, a chosen role that is not below the bot's highest, one above it, a managed
//        one, `@everyone`, one the guild does not have, and no role chosen
// When: the agent asks to give the role to the author of a message
// Then: nothing is written and nothing is recorded: no request to change a role, no attempt, no
//       budget spent, no approval
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_bot_may_not_do_writes_nothing_and_costs_nothing() {
    let by = |setup: Setup, author: u64| (setup, author);
    let cases: Vec<(&str, (Setup, u64))> = vec![
        ("owner", by(Setup::default(), 1004)),
        (
            "administrator through another role",
            by(Setup::default(), 1003),
        ),
        ("as high as the bot", by(Setup::default(), 1005)),
        ("higher than the bot", by(Setup::default(), 1007)),
        ("another bot", by(Setup::default(), 1006)),
        ("the bot itself", by(Setup::default(), 1010)),
        ("unknown hierarchy", by(Setup::default(), 1009)),
        (
            "no MANAGE_ROLES",
            by(
                Setup {
                    bot_bits: 0,
                    ..Setup::default()
                },
                1001,
            ),
        ),
        (
            "the role is as high as the bot's highest",
            by(
                Setup {
                    chosen_position: 9,
                    ..Setup::default()
                },
                1001,
            ),
        ),
        (
            "the role is above the bot's highest",
            by(
                Setup {
                    chosen_position: 12,
                    ..Setup::default()
                },
                1001,
            ),
        ),
        (
            "managed role",
            by(
                Setup {
                    chosen_managed: true,
                    ..Setup::default()
                },
                1001,
            ),
        ),
        (
            "@everyone",
            by(
                Setup {
                    chosen: Some("100"),
                    ..Setup::default()
                },
                1001,
            ),
        ),
        (
            "a role the guild does not have",
            by(
                Setup {
                    chosen: Some("99"),
                    ..Setup::default()
                },
                1001,
            ),
        ),
        (
            "no role chosen",
            by(
                Setup {
                    chosen: None,
                    ..Setup::default()
                },
                1001,
            ),
        ),
    ];
    for (name, (setup, message)) in cases {
        let lab = Lab::new(setup, Rules::default(), None).await;
        lab.say(&[
            (1001, "5"),
            (1003, "7"),
            (1004, "1"),
            (1005, "8"),
            (1006, "9"),
            (1007, "10"),
            (1009, "12"),
            (1010, "300"),
        ])
        .await;
        let read = lab.read().await;
        let shown = read["messages"].to_string();
        if !shown.contains(&format!("#{message} ")) {
            // The bot's own messages are never shown, so the agent has no reference to refuse; every
            // other case must reach the call.
            assert_eq!(name, "the bot itself");
            assert!(lab.writes().await.is_empty(), "{name}");
            continue;
        }
        let target = ref_of(&read, &message.to_string());
        assert_eq!(lab.set(&target, true).await, "unavailable", "{name}");
        assert!(lab.writes().await.is_empty(), "{name}");
        assert_eq!(lab.attempts(), 0, "{name}");
        assert!(no_approval_waits(&lab), "{name}");
        assert_eq!(lab.pause(), None, "{name}");
    }
}

// Given: a message of a thread the agent has since left, a run the owner has stopped, a message
//        whose author the owner blocked after the reference was issued, and references that were
//        never issued for a message
// When: the agent asks to give the role
// Then: nothing is written and nothing is recorded
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reference_that_is_not_a_visible_followed_message_writes_nothing() {
    let lab = Lab::new(Setup::default(), Rules::default(), None).await;
    lab.say(&[(1001, "5"), (1002, "11")]).await;
    let (thread_ref, thread_message) = lab.followed_thread().await;
    let parent = lab.reference(1001).await;
    let blocked = lab.reference(1002).await;

    // Never issued: forged, empty, and the reference of a thread where a message's goes.
    for forged in ["", "forged", "discord:message:1001", &thread_ref] {
        assert_eq!(lab.set(forged, true).await, "unavailable", "{forged:?}");
    }
    // The subscription ended.
    let caller = lab.w.rig.caller();
    json_of(lab.w.rig.host.subscribe(&caller, &thread_ref, false).await);
    assert_eq!(lab.set(&thread_message, true).await, "unavailable");
    // The owner blocks the author.
    configure(
        &lab.w,
        lab.setup.chosen,
        Rules {
            users: vec![("11", DiscordVisibility::Blocked, None)],
            roles: vec![],
        },
        None,
    );
    assert_eq!(lab.set(&blocked, true).await, "unavailable");
    // The owner stops the run.
    configure(&lab.w, lab.setup.chosen, Rules::default(), None);
    lab.w.rig.alive.store(false, Ordering::SeqCst);
    assert_eq!(lab.set(&parent, true).await, "unavailable");

    assert!(lab.writes().await.is_empty());
    assert_eq!(lab.attempts(), 0);
    assert!(no_approval_waits(&lab));
}

// Given: a bot that has changed one role
// When: the next change is asked for 59.999 s later, exactly 60 s later, and by two calls at once,
//       in the parent and in a followed thread, giving and taking away
// Then: within the window nothing goes out, whichever place, member or direction; at 60 s a fresh
//       call goes out; two calls at once make one request; a refusal costs nothing
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_role_change_per_minute_for_the_bot_in_the_guild() {
    let lab = Lab::new(Setup::default(), Rules::default(), None).await;
    lab.say(&[(1001, "5"), (1002, "11"), (1003, "6")]).await;
    let (_, thread_message) = lab.followed_thread().await;
    let (five, six) = (lab.reference(1001).await, lab.reference(1003).await);

    assert_eq!(lab.set(&five, true).await, "applied");
    lab.later(59_999);
    assert_eq!(lab.set(&thread_message, true).await, "paused");
    assert_eq!(
        lab.set(&five, false).await,
        "paused",
        "taking away counts too"
    );
    assert_eq!(lab.writes().await.len(), 1);
    assert_eq!(lab.attempts(), 1, "a refusal is not an attempt");
    lab.later(1);
    assert_eq!(lab.set(&thread_message, true).await, "applied");
    assert_eq!(lab.writes().await.len(), 2);

    lab.later(MINUTE);
    let (a, b) = tokio::join!(lab.set(&five, false), lab.set(&six, false));
    let mut states = [a, b];
    states.sort();
    assert_eq!(states, ["applied", "paused"]);
    assert_eq!(lab.writes().await.len(), 3);
}

// Given: a write that Discord accepts but that leaves the member as they were, and members who
//        wrote before and after it, in the parent and as the maker of a thread
// When: the agent asks again, the owner lifts the stop, and a refusal (403) follows
// Then: the outcome is unknown: the bot's role changes in the guild stop with no further request
//       and nothing is reversed or repeated by itself; the member stays held, so nothing they
//       write and no thread they open is noticed, while others are; an agent cannot lift the stop,
//       the owner can, and then the member is noticed again, though nothing held back is replayed;
//       a refusal stops the bot in the guild until the owner lifts that too
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_outcome_stops_the_guild_and_holds_the_member_until_the_owner_lifts_it() {
    let lab = Lab::new(Setup::default(), Rules::default(), None).await;
    lab.say(&[(1001, "5"), (1002, "11")]).await;
    let (five, eleven) = (lab.reference(1001).await, lab.reference(1002).await);
    lab.applies.store(false, Ordering::SeqCst);

    assert_eq!(lab.set(&five, true).await, "outcome_unknown");
    assert_eq!(lab.writes().await.len(), 1);
    assert_eq!(
        lab.pause(),
        Some(storage::discord_role::DiscordRolePause::OutcomeUnknown)
    );
    lab.later(10 * MINUTE);
    for target in [&five, &eleven] {
        assert_eq!(lab.set(target, true).await, "paused");
        assert_eq!(lab.set(target, false).await, "paused");
    }
    assert_eq!(
        lab.writes().await.len(),
        1,
        "no further request, no reversal"
    );
    assert!(lab.roles_of("5").is_empty());

    // The member is held: what they write, and the thread they open, is not noticed.
    lab.say(&[(2001, "5"), (2002, "11")]).await;
    lab.w.add_thread(thread_object(
        THREAD_ID,
        "100",
        "200",
        11,
        "5",
        "Five's talk",
        NEW,
        false,
    ));
    lab.w.add_thread(thread_object(
        "700950",
        "100",
        "200",
        11,
        "11",
        "Eleven's talk",
        NEW,
        false,
    ));
    lab.w.tick().await;
    let titles: Vec<_> = lab
        .w
        .discoveries()
        .into_iter()
        .filter_map(|n| n.title)
        .collect();
    assert_eq!(titles, ["Eleven's talk"]);
    let held: Vec<_> = lab.pending().into_iter().map(|(_, id)| id).collect();
    assert!(held.contains(&"2002".to_owned()), "{held:?}");
    assert!(!held.contains(&"2001".to_owned()), "{held:?}");
    assert!(!held.contains(&"1001".to_owned()), "{held:?}");

    let agent = Provenance::agent(workbench_protocol::ids::RunId::new("agent").unwrap());
    assert!(lab.w.rig.host.reenable_roles(&id("200"), &agent).is_err());
    assert_eq!(lab.set(&eleven, true).await, "paused");
    assert!(
        lab.w
            .rig
            .host
            .reenable_roles(&id("200"), &owner_provenance())
            .unwrap()
    );
    assert_eq!(lab.pause(), None);
    lab.say(&[(2003, "5")]).await;
    let after: Vec<_> = lab.pending().into_iter().map(|(_, id)| id).collect();
    assert!(after.contains(&"2003".to_owned()), "{after:?}");
    assert!(
        !after.contains(&"2001".to_owned()),
        "what was held back is not replayed as new: {after:?}"
    );

    // Discord refuses a change: the stop is the refusal's, and the owner's to lift.
    lab.applies.store(true, Ordering::SeqCst);
    lab.later(MINUTE);
    lab.w
        .rig
        .server
        .register(
            Mock::given(method("PUT"))
                .and(path_regex(r"^/api/v10/guilds/100/members/11/roles/20$"))
                .respond_with(ResponseTemplate::new(403))
                .with_priority(1)
                .up_to_n_times(1),
        )
        .await;
    assert_eq!(lab.set(&eleven, true).await, "paused");
    assert_eq!(
        lab.pause(),
        Some(storage::discord_role::DiscordRolePause::Forbidden)
    );
    let writes = lab.writes().await.len();
    lab.later(MINUTE);
    assert_eq!(lab.set(&eleven, true).await, "paused");
    assert_eq!(lab.writes().await.len(), writes);
    assert!(
        lab.w
            .rig
            .host
            .reenable_roles(&id("200"), &owner_provenance())
            .unwrap()
    );
    assert_eq!(lab.set(&eleven, true).await, "applied");
}

// Given: two parents of one guild, the first with the chosen role and the second with a block
//        for the same role, each with pending notices of the same two members
// When: the role is given to one of them, more is written, and the role is taken away again
// Then: from the reservation the member's pending notices of both parents are gone, the other
//       member's stay, and what the member writes meanwhile is not noticed in either parent (the
//       second judges by its own rule: the role is a block there); after the release their new
//       messages are noticed again and none of what was held back ever is
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn giving_the_role_holds_the_members_notices_in_every_parent_with_a_rule_for_it() {
    let blocked_here = Rules {
        users: vec![],
        roles: vec![("20", DiscordVisibility::Blocked, None)],
    };
    let lab = Lab::new(Setup::default(), Rules::default(), Some(blocked_here)).await;
    lab.say(&[(1001, "5"), (1002, "11")]).await;
    lab.say_b(&[(1101, "5"), (1102, "11")]).await;
    let ids = |lab: &Lab| -> Vec<String> { lab.pending().into_iter().map(|(_, id)| id).collect() };
    assert_eq!(ids(&lab), ["1001", "1002", "1101", "1102"]);
    let five = lab.reference(1001).await;

    assert_eq!(lab.set(&five, true).await, "applied");
    assert_eq!(ids(&lab), ["1002", "1102"]);
    lab.say(&[(1003, "5")]).await;
    lab.say_b(&[(1103, "5"), (1104, "11")]).await;
    assert_eq!(ids(&lab), ["1002", "1102", "1104"]);
    let state = lab
        .w
        .rig
        .storage
        .handle()
        .discord_delivery_state("thread-intake".into())
        .unwrap()
        .unwrap();
    assert_eq!(state.pending, 3, "the held member is not counted");

    lab.later(MINUTE);
    assert_eq!(lab.set(&five, false).await, "applied");
    lab.say(&[(1004, "5")]).await;
    lab.say_b(&[(1105, "5")]).await;
    let after = ids(&lab);
    assert!(after.contains(&"1004".to_owned()) && after.contains(&"1105".to_owned()));
    for gone in ["1001", "1003", "1101", "1103"] {
        assert!(
            !after.contains(&gone.to_owned()),
            "{gone} was held back and does not come back: {after:?}"
        );
    }
}

// Given: a person given the role, who writes in the parent and in a followed thread while they hold
//        it, and a release that comes before anything scans those posts
// When: the next tick reads the posts from before and after the release together
// Then: what they wrote while they held the role is never noticed (no row, no count, no wake), in the
//       parent or the thread, though they hold nothing when it is scanned; what they write after the
//       release is noticed as usual
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_written_while_the_role_was_held_is_not_noticed_when_the_release_comes_first() {
    let lab = Lab::new(Setup::default(), Rules::default(), None).await;
    lab.jump_to(REAL);
    lab.followed_thread().await;
    lab.say(&[(1001, "5")]).await;
    let five = lab.reference(1001).await;
    assert_eq!(lab.set(&five, true).await, "applied");

    lab.later(30_000);
    let (during, during_thread) = (id_at(REAL + 30_000), id_at(REAL + 30_001));
    lab.push(&[(during, "5")]);
    lab.w
        .say(THREAD_ID, during_thread, "5", "THREAD-DURING", json!({}));
    lab.later(30_000);
    assert_eq!(lab.set(&five, false).await, "applied");
    assert!(lab.roles_of("5").is_empty());
    let (after, after_thread) = (id_at(REAL + 90_000), id_at(REAL + 90_001));
    lab.push(&[(after, "5")]);
    lab.w
        .say(THREAD_ID, after_thread, "5", "THREAD-AFTER", json!({}));

    lab.w.tick().await;
    lab.w.tick().await;
    let found: Vec<String> = lab.pending().into_iter().map(|(_, id)| id).collect();
    for (written, noticed) in [
        (during, false),
        (during_thread, false),
        (after, true),
        (after_thread, true),
    ] {
        assert_eq!(found.contains(&written.to_string()), noticed, "{written}");
    }
    // The thread message from before the role was given, and the two from after the release.
    assert_eq!(found.len(), 3, "{found:?}");
}

// Given: announcements pending for a thread the person made, one started from their message by
//        somebody else, and an unrelated one
// When: a role is given to the person, and later taken away
// Then: at the reservation the two the person is behind are gone and the unrelated one stays; the
//       release announces nothing that was retired
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_announcement_of_a_thread_the_person_made_or_started_goes_with_them() {
    let lab = Lab::new(Setup::default(), Rules::default(), None).await;
    for (id, creator, title) in [
        ("700910", "5", "Five made it"),
        ("700911", "11", "Started from five"),
        ("700912", "11", "Eleven's own"),
    ] {
        lab.w.add_thread(thread_object(
            id, "100", "200", 11, creator, title, NEW, false,
        ));
    }
    lab.w.start_from("700911", "5");
    lab.w.tick().await;
    lab.w.tick().await;
    let titles = |lab: &Lab| -> Vec<String> {
        let mut titles: Vec<String> = lab
            .w
            .discoveries()
            .into_iter()
            .filter_map(|n| n.title)
            .collect();
        titles.sort();
        titles
    };
    assert_eq!(
        titles(&lab),
        ["Eleven's own", "Five made it", "Started from five"]
    );
    lab.say(&[(1001, "5")]).await;
    let five = lab.reference(1001).await;

    assert_eq!(lab.set(&five, true).await, "applied");
    assert_eq!(titles(&lab), ["Eleven's own"]);
    assert_eq!(lab.w.pending(), 1);
    lab.later(MINUTE);
    assert_eq!(lab.set(&five, false).await, "applied");
    lab.w.tick().await;
    assert_eq!(
        titles(&lab),
        ["Eleven's own"],
        "a release brings nothing back"
    );
}

// Given: a second parent of the guild whose only rule for the chosen role is a standing and a note
//        (visibility stays normal), with pending notices of the person, and a first parent that
//        chose the role
// When: the role is given to the person
// Then: the first parent holds the person back; the second keeps what it has pending, notices what
//       the person writes next with its own rule, is never put under the attempt, and loses nothing
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parent_whose_rule_for_the_role_only_gives_a_standing_loses_nothing() {
    let standing = Rules {
        users: vec![],
        roles: vec![("20", DiscordVisibility::Normal, Some("a friend"))],
    };
    let lab = Lab::new(Setup::default(), Rules::default(), Some(standing)).await;
    lab.say(&[(1001, "5"), (1002, "11")]).await;
    lab.say_b(&[(1101, "5"), (1102, "11")]).await;
    let ids = |lab: &Lab| -> Vec<String> { lab.pending().into_iter().map(|(_, id)| id).collect() };
    assert_eq!(ids(&lab), ["1001", "1002", "1101", "1102"]);
    let five = lab.reference(1001).await;

    assert_eq!(lab.set(&five, true).await, "applied");
    assert_eq!(
        ids(&lab),
        ["1002", "1101", "1102"],
        "only the parent that quiets the role retired the person's notice"
    );
    assert_eq!(
        lab.w
            .rig
            .count("SELECT COUNT(*) FROM discord_role_attempt_channels WHERE channel_id='201'"),
        0
    );
    lab.say_b(&[(1103, "5")]).await;
    lab.say(&[(1003, "5")]).await;
    assert_eq!(
        ids(&lab),
        ["1002", "1101", "1102", "1103"],
        "the second parent judges the person by its own rule; the first stays quiet"
    );
    assert_eq!(lab.w.pending(), 4);
}

// Given: a call that gave the role, the role then taken away by somebody else, and the same call
//        delivered again
// When: the second delivery arrives a window later
// Then: it is not decided again: no request, no attempt (a redelivery cannot turn the state around);
//       a new call for the same thing is
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redelivered_call_is_never_reserved_again() {
    let lab = Lab::new(Setup::default(), Rules::default(), None).await;
    lab.say(&[(1001, "5")]).await;
    let five = lab.reference(1001).await;
    assert_eq!(lab.set_as("call-x", &five, true).await, "applied");
    lab.w
        .state
        .lock()
        .unwrap()
        .members
        .get_mut(&("100".to_owned(), "5".to_owned()))
        .unwrap()
        .0
        .clear();
    lab.later(MINUTE);
    assert_eq!(lab.set_as("call-x", &five, true).await, "unavailable");
    assert_eq!(lab.writes().await.len(), 1);
    assert_eq!(lab.attempts(), 1);
    assert_eq!(lab.set_as("call-y", &five, true).await, "applied");
    assert_eq!(lab.writes().await.len(), 2);
}

// Given: a call whose plan was made, and a bot that loses `MANAGE_ROLES` while the attempt is being
//        recorded
// When: the attempt is reserved
// Then: the look taken once more after the reservation stops it: no request leaves, the attempt is
//       closed as not applied (and still counts against the window), and the agent is told nothing
//       worked; a later call that sees the change stops before reserving anything
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_changed_while_the_attempt_was_recorded_sends_nothing() {
    let lab = Lab::new(Setup::default(), Rules::default(), None).await;
    lab.say(&[(1001, "5"), (1002, "11")]).await;
    let (five, eleven) = (lab.reference(1001).await, lab.reference(1002).await);
    let guild_gets = |lab: &Lab| lab.guild_asked.load(Ordering::SeqCst);
    let before = guild_gets(&lab);
    assert_eq!(lab.set(&five, true).await, "applied");
    let per_call = guild_gets(&lab) - before;
    assert!(
        per_call >= 2,
        "the plan and the look after the reservation each ask: {per_call}"
    );

    lab.later(MINUTE);
    let state = lab.w.state.clone();
    *lab.guild_hook.lock().unwrap() = Some((
        guild_gets(&lab) + per_call,
        Box::new(move || {
            state
                .lock()
                .unwrap()
                .role_flags
                .insert(("100".into(), "50".into()), (0, false));
        }),
    ));
    assert_eq!(lab.set(&eleven, true).await, "unavailable");
    assert_eq!(lab.writes().await.len(), 1, "nothing left for the second");
    assert_eq!(
        lab.w.rig.count(
            "SELECT COUNT(*) FROM discord_role_attempts WHERE state='not_applied' AND member_id='11'"
        ),
        1
    );
    // The bot no longer may, so the next plan stops before anything is reserved; the attempt that
    // was closed counts against the window all the same.
    assert_eq!(lab.set(&eleven, true).await, "unavailable");
    assert_eq!(lab.attempts(), 2);
    assert_eq!(lab.pause(), None);
}

// Given: a write Discord accepts and a ledger that cannot take its result (the attempt was closed
//        behind the call's back)
// When: the agent asks to give the role
// Then: it is told the outcome is unknown, not that it worked, and role changes stop
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_the_ledger_cannot_record_is_not_reported_as_done() {
    let lab = Lab::new(Setup::default(), Rules::default(), None).await;
    lab.say(&[(1001, "5"), (1002, "11")]).await;
    let (five, eleven) = (lab.reference(1001).await, lab.reference(1002).await);
    let db = lab.w.rig.dir.path().join("host.db");
    *lab.write_hook.lock().unwrap() = Some(Box::new(move || {
        rusqlite::Connection::open(db)
            .unwrap()
            .execute(
                "UPDATE discord_role_attempts SET state='unknown',settled_at=1 WHERE state='reserved'",
                [],
            )
            .unwrap();
    }));
    assert_eq!(lab.set(&five, true).await, "outcome_unknown");
    assert_eq!(lab.writes().await.len(), 1);
    lab.later(MINUTE);
    assert_eq!(lab.set(&eleven, true).await, "paused");
    assert_eq!(lab.writes().await.len(), 1);
}

// Given: a followed thread made by a person, and an owner who blocks another role (so that a person
//        whose roles cannot be read might be blocked)
// When: a role change for the person is of unknown outcome, so they are held and have no roles to read,
//       and the thread is followed on the next ticks
// Then: that is no verdict: the subscription stays, and the thread is looked at again once the owner
//       has looked; it is not hidden for good
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_creator_does_not_end_the_subscription_of_their_thread() {
    let rules = Rules {
        users: vec![],
        roles: vec![("60", DiscordVisibility::Blocked, None)],
    };
    let lab = Lab::new(Setup::default(), rules, None).await;
    lab.w.add_thread(thread_object(
        THREAD_ID,
        "100",
        "200",
        11,
        "5",
        "Five's talk",
        NEW,
        false,
    ));
    lab.w.tick().await;
    let caller = lab.w.rig.caller();
    let thread_ref = lab.w.discoveries()[0].thread_ref.clone().unwrap();
    json_of(lab.w.rig.host.subscribe(&caller, &thread_ref, true).await);
    lab.say(&[(1001, "5")]).await;
    let five = lab.reference(1001).await;
    lab.applies.store(false, Ordering::SeqCst);
    assert_eq!(lab.set(&five, true).await, "outcome_unknown");

    lab.w.tick().await;
    lab.w.tick().await;
    let rows = |sql: &str| lab.w.rig.count(sql);
    assert_eq!(
        rows("SELECT COUNT(*) FROM discord_threads WHERE thread_id='700901' AND subscribed=1"),
        1,
        "the subscription stays"
    );
    assert!(
        lab.w
            .rig
            .host
            .reenable_roles(&id("200"), &owner_provenance())
            .unwrap()
    );
    lab.applies.store(true, Ordering::SeqCst);
    lab.w.tick().await;
    assert_eq!(
        rows("SELECT COUNT(*) FROM discord_threads WHERE thread_id='700901' AND subscribed=1"),
        1
    );
}

/// Discord's creation timestamp of a thread created at `ms`.
fn stamp(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .expect("a time")
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

impl Lab {
    /// The person `member` is given the role through the message the lab holds a reference of, at the
    /// clock `REAL`, and the period is open; then the clock is `ms` later.
    async fn isolate(&self, member: &str, message: u64) -> String {
        self.jump_to(REAL);
        self.say(&[(message, member)]).await;
        let reference = self.reference(message).await;
        assert_eq!(self.set(&reference, true).await, "applied");
        reference
    }

    fn open_periods(&self) -> i64 {
        self.w
            .rig
            .count("SELECT COUNT(*) FROM discord_role_quiet WHERE until_ms IS NULL")
    }

    fn closed_periods(&self) -> i64 {
        self.w
            .rig
            .count("SELECT COUNT(*) FROM discord_role_quiet WHERE until_ms IS NOT NULL")
    }

    fn titles(&self) -> Vec<String> {
        let mut titles: Vec<String> = self
            .w
            .discoveries()
            .into_iter()
            .filter_map(|n| n.title)
            .collect();
        titles.sort();
        titles
    }

    fn thread_at(&self, thread: &str, creator: &str, title: &str, created: &str) {
        self.w.add_thread(thread_object(
            thread, "100", "200", 11, creator, title, created, false,
        ));
    }
}

// Given: a person given the role whom somebody then took it from on Discord's side by hand (the
//        ledger took nothing away), who writes nothing in the parent, only creates threads: one while
//        the period was open, and one after
// When: the scans of threads see them (as the creator, or as the author of the message the thread was
//       started from), and again with an owner rule that ignores the person
// Then: the first scan shows the person without the role and ends the period there; the thread that
//       scan came with stays quiet, the one made after is announced once; with the owner's own
//       ignore rule the period still ends and the person stays quiet: nothing is restored
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_taken_by_hand_ends_the_period_when_a_scan_of_threads_sees_it() {
    for (creator, starter, ignored) in [
        ("5", None, false),
        ("11", Some("5"), false),
        ("5", None, true),
    ] {
        let rules = Rules {
            users: if ignored {
                vec![("5", DiscordVisibility::Ignore, None)]
            } else {
                vec![]
            },
            roles: vec![],
        };
        let lab = Lab::new(Setup::default(), rules, None).await;
        lab.isolate("5", 1001).await;
        assert_eq!(lab.open_periods(), 1);
        lab.w.set_member_roles("100", "5", &[]);
        lab.later(2 * MINUTE);
        let (first, second) = ("700921", "700922");
        // Thread IDs say 2015; the creation times are in the lab's own time.
        lab.thread_at(first, creator, "During", &stamp(REAL + 30_000));
        if let Some(starter) = starter {
            lab.w.start_from(first, starter);
            lab.w.start_from(second, starter);
        }
        lab.w.tick().await;
        assert_eq!(lab.titles(), Vec::<String>::new(), "{creator} {ignored}");
        assert_eq!(lab.open_periods(), 0, "the look ended it ({creator})");
        assert_eq!(lab.closed_periods(), 1);
        lab.later(MINUTE);
        lab.thread_at(second, creator, "After", &stamp(REAL + 3 * MINUTE + 10_000));
        lab.w.tick().await;
        lab.w.tick().await;
        let expected: Vec<String> = if ignored {
            Vec::new()
        } else {
            vec!["After".into()]
        };
        assert_eq!(lab.titles(), expected, "{creator} {ignored}");
        assert_eq!(lab.attempts(), 1, "nothing was written but the one give");
    }
}

// Given: a person given the role and released (confirmed) at T0+61 s, and threads whose IDs carry
//        another time than their creation: one started from a message of the person from before the
//        period, created during it; the same shape created after the release; one with no creation
//        time Discord gave (damaged), from a message; and a thread of their own with a damaged time,
//        whose ID is then the creation
// When: the scans of threads find them after the release
// Then: the one created during the period and the one whose creation cannot be told are not
//       announced; the one created after the release is; a thread of their own is judged by its ID
//       (inside the period it is quiet, after it announced)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thread_started_from_an_old_message_is_judged_by_its_creation_and_not_its_id() {
    let lab = Lab::new(Setup::default(), Rules::default(), None).await;
    let five = lab.isolate("5", 1001).await;
    lab.later(61_000);
    assert_eq!(lab.set(&five, false).await, "applied");
    lab.later(30_000);
    let from_before = id_at(REAL - 30_000).to_string();
    let from_before_too = id_at(REAL - 29_000).to_string();
    let from_before_third = id_at(REAL - 28_000).to_string();
    for (thread, title, created) in [
        (&from_before, "Created during", stamp(REAL + 20_000)),
        (&from_before_too, "Created after", stamp(REAL + 80_000)),
        (&from_before_third, "Damaged", "not a time".to_owned()),
    ] {
        lab.thread_at(thread, "11", title, &created);
        lab.w.start_from(thread, "5");
    }
    let own_during = id_at(REAL + 10_000).to_string();
    let own_after = id_at(REAL + 70_000).to_string();
    lab.thread_at(&own_during, "5", "Own during", "damaged");
    lab.thread_at(&own_after, "5", "Own after", "damaged");
    lab.w.tick().await;
    lab.w.tick().await;
    assert_eq!(lab.titles(), ["Created after", "Own after"]);
}

// Given: a person who owns a followed thread (or started it from their message), given the role, and a
//        third person who writes in it while they hold the role, with a release before any scan
// When: the thread is scanned after the release
// Then: what the third person wrote during the period is never noticed, what they write after is; a
//       thread of nobody quiet is as before
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_third_persons_post_in_a_followed_thread_of_a_quiet_person_is_not_noticed() {
    for (owner, starter) in [("5", None), ("11", Some("5"))] {
        let lab = Lab::new(Setup::default(), Rules::default(), None).await;
        lab.thread_at(THREAD_ID, owner, "Open talk", NEW);
        lab.thread_at("700902", "11", "Elsewhere", NEW);
        if let Some(starter) = starter {
            lab.w.start_from(THREAD_ID, starter);
        }
        lab.w.tick().await;
        let caller = lab.w.rig.caller();
        for notice in lab.w.discoveries() {
            let thread_ref = notice.thread_ref.clone().unwrap();
            json_of(lab.w.rig.host.subscribe(&caller, &thread_ref, true).await);
        }
        let five = lab.isolate("5", 1001).await;
        lab.later(30_000);
        let (during, elsewhere) = (id_at(REAL + 30_000), id_at(REAL + 30_001));
        lab.w.say(THREAD_ID, during, "11", "DURING", json!({}));
        lab.w.say("700902", elsewhere, "11", "ELSEWHERE", json!({}));
        lab.later(61_000);
        assert_eq!(lab.set(&five, false).await, "applied");
        let after = id_at(REAL + 100_000);
        lab.w.say(THREAD_ID, after, "11", "AFTER", json!({}));
        lab.w.tick().await;
        lab.w.tick().await;
        let found: Vec<String> = lab
            .w
            .notices()
            .into_iter()
            .filter(|n| n.kind == storage::discord_notice::DiscordNoticeKind::Message)
            .map(|n| n.message_id)
            .collect();
        assert_eq!(
            found,
            [after.to_string(), elsewhere.to_string()]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>(),
            "{owner}: only the third person's post after the release and the one elsewhere"
        );
    }
}

// Given: a followed thread of a person given the role and then freed of it by hand, with nothing new
//        in the thread
// When: the thread is followed (an empty page) and the person's thread is looked at
// Then: the look at who the thread comes from ends the period though no page is committed, and what
//       the person's thread gets afterwards is noticed
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_look_at_a_followed_threads_origin_ends_the_period_with_an_empty_page() {
    let lab = Lab::new(Setup::default(), Rules::default(), None).await;
    lab.thread_at(THREAD_ID, "5", "Open talk", NEW);
    lab.w.tick().await;
    let caller = lab.w.rig.caller();
    let thread_ref = lab.w.discoveries()[0].thread_ref.clone().unwrap();
    json_of(lab.w.rig.host.subscribe(&caller, &thread_ref, true).await);
    lab.isolate("5", 1001).await;
    lab.w.set_member_roles("100", "5", &[]);
    lab.later(2 * MINUTE);
    assert_eq!(lab.open_periods(), 1);
    lab.w.tick().await;
    assert_eq!(lab.open_periods(), 0);
    lab.later(10_000);
    lab.w.say(
        THREAD_ID,
        id_at(REAL + 2 * MINUTE + 5_000),
        "11",
        "AFTER",
        json!({}),
    );
    lab.w.tick().await;
    lab.w.tick().await;
    let messages = lab
        .w
        .notices()
        .into_iter()
        .filter(|n| n.kind == storage::discord_notice::DiscordNoticeKind::Message)
        .count();
    assert_eq!(messages, 1);
}

// Given: a person given the role, taken from them by hand on Discord's side, who wrote while the role
//        was held, and the owner then choosing no role for the guild (no rule that quiets it is left)
// When: the owner's change is seen, and the person writes again, and the scans run
// Then: the period ends where the change is seen, without any look at the person: what they wrote
//       before it is never noticed, what they write after it is noticed, in the count and the wake
//       (the period of a rule that is gone holds nothing back for ever)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parent_that_no_longer_quiets_the_role_stops_holding_the_person_back() {
    let lab = Lab::new(Setup::default(), Rules::default(), None).await;
    lab.isolate("5", 1001).await;
    lab.w.set_member_roles("100", "5", &[]);
    lab.later(30_000);
    let during = id_at(REAL + 30_000);
    lab.push(&[(during, "5")]);
    lab.later(30_000);
    configure(&lab.w, None, Rules::default(), None);
    lab.w.rig.host.observe_saved();
    assert_eq!(lab.open_periods(), 0, "no rule is left for the role");
    assert_eq!(lab.closed_periods(), 1);
    lab.later(30_000);
    let after = id_at(REAL + 90_000);
    lab.push(&[(after, "5")]);
    lab.w.tick().await;
    lab.w.tick().await;
    let found: Vec<String> = lab.pending().into_iter().map(|(_, id)| id).collect();
    assert_eq!(found, [after.to_string()], "{found:?}");
    assert_eq!(lab.w.pending(), 1);
}

// Given: the same person and period, and the owner's change that keeps a rule that quiets the role
//        (an `ignore` rule of their own for it, or the role chosen again)
// When: the change is seen
// Then: the period stays: only the loss of every rule that quiets the role ends it; and a person the
//       owner blocks by name, whose roles no scan looks up, is not shown to have lost the role by that
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rule_that_still_quiets_the_role_keeps_the_period_and_no_lookup_ends_it() {
    let ignore = Rules {
        users: vec![],
        roles: vec![("20", DiscordVisibility::Ignore, None)],
    };
    let blocked_by_name = Rules {
        users: vec![("5", DiscordVisibility::Blocked, None)],
        roles: vec![("20", DiscordVisibility::Ignore, None)],
    };
    let lab = Lab::new(Setup::default(), ignore.clone(), None).await;
    lab.isolate("5", 1001).await;
    lab.w.set_member_roles("100", "5", &[]);
    configure(&lab.w, None, ignore, None);
    lab.w.rig.host.observe_saved();
    assert_eq!(
        lab.open_periods(),
        1,
        "the rule for the role is still there"
    );
    configure(&lab.w, None, blocked_by_name, None);
    lab.w.rig.host.observe_saved();
    assert_eq!(
        lab.open_periods(),
        1,
        "the rule for the role is still there"
    );
    lab.later(2 * MINUTE);
    lab.say(&[(1002, "5")]).await;
    lab.w.tick().await;
    assert_eq!(
        lab.open_periods(),
        1,
        "a judgement made without a lookup shows nothing of their roles"
    );
}

// Given: a person given the role who keeps it, a configuration that drops the chosen role for a
//        while and then chooses it again, a post of theirs written while there was no rule, and, after
//        the choice came back, a post and a public thread of theirs, all before any scan
// When: the agent takes the role away, and the scans run afterwards
// Then: neither the post nor the announcement of the thread made since the rule came back is noticed
//       (no row, no count, no wake, no title); what was written while there was no rule is noticed,
//       and so is what is written after the release
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_chosen_again_quiets_what_the_person_wrote_since_but_not_the_gap() {
    let lab = Lab::new(Setup::default(), Rules::default(), None).await;
    lab.isolate("5", 1001).await;
    lab.later(61_000);
    configure(&lab.w, None, Rules::default(), None);
    lab.w.rig.host.observe_saved();
    assert_eq!(lab.open_periods(), 0);
    lab.later(14_000);
    let gap = id_at(REAL + 75_000);
    lab.push(&[(gap, "5")]);
    lab.later(16_000);
    configure(&lab.w, Some("20"), Rules::default(), None);
    lab.w.rig.host.observe_saved();
    assert_eq!(lab.open_periods(), 1, "the period runs again from now");
    let five = lab.reference(1001).await;
    lab.later(9_000);
    let (during, thread) = (id_at(REAL + 100_000), id_at(REAL + 100_001).to_string());
    lab.push(&[(during, "5")]);
    lab.thread_at(&thread, "5", "A titled thread", &stamp(REAL + 100_000));
    lab.later(21_000);
    assert_eq!(lab.set(&five, false).await, "applied");
    assert!(lab.roles_of("5").is_empty());
    let after = id_at(REAL + 150_000);
    lab.later(30_000);
    lab.push(&[(after, "5")]);
    lab.w.tick().await;
    lab.w.tick().await;
    let found: Vec<String> = lab.pending().into_iter().map(|(_, id)| id).collect();
    assert_eq!(
        found.iter().collect::<std::collections::BTreeSet<_>>(),
        [gap.to_string(), after.to_string()]
            .iter()
            .collect::<std::collections::BTreeSet<_>>(),
        "{found:?}"
    );
    assert_eq!(lab.titles(), Vec::<String>::new(), "no title is adopted");
    assert_eq!(lab.w.pending(), 2);
}
