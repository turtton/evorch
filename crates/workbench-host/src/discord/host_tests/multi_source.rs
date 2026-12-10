//! Several sources (parent channels, in more than one guild) of one intake, against a mock
//! Discord on the loopback interface (ADR 0049 §1, §6; DC-4(b), DC-7). The configuration format
//! of this build holds one binding per project, so the sources are given to the host through
//! its test-only configuration seam; everything after that is the production path, which a
//! single source takes too.
//!
//! Time is the rig's fake clock and every step is an explicit tick: nothing here sleeps.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use config::{
    DiscordBinding, DiscordConfig, DiscordCredentialKind, DiscordCredentialRef, DiscordId,
};
use runtime::discord_delivery::{DiscordDeliveryOutcome, DiscordHold};
use runtime::discord_tools::DiscordToolSink;
use serde_json::{Value, json};
use storage::discord_notice::DISCORD_MAX_PENDING;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, Request, Respond, ResponseTemplate};

use super::{HISTORY, Rig, THREAD, VIEW};
use crate::discord::adapter_tests::mount_guild_access_in;

/// What a channel of the mock answers to a history request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Messages,
    /// `429`, the bot's global limit or only the route's.
    Limited {
        global: bool,
    },
    /// `403`.
    Denied,
}

#[derive(Clone)]
struct Feed {
    channel: &'static str,
    messages: Arc<Mutex<Vec<u64>>>,
    answer: Arc<Mutex<Answer>>,
    /// Whether each message is written by an author of its own (the author is its ID) instead
    /// of the one author "5".
    authors: Arc<std::sync::atomic::AtomicBool>,
}

impl Respond for Feed {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        match *self.answer.lock().unwrap() {
            Answer::Limited { global } => {
                let mut response = ResponseTemplate::new(429)
                    .insert_header("retry-after", "30")
                    .set_body_json(
                        json!({"message": "slow down", "retry_after": 30.0, "global": global}),
                    );
                if global {
                    response = response.insert_header("x-ratelimit-global", "true");
                }
                return response;
            }
            Answer::Denied => {
                return ResponseTemplate::new(403)
                    .set_body_json(json!({"code": 50013, "message": "Missing Permissions"}));
            }
            Answer::Messages => {}
        }
        let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
        let number = |key: &str| query.get(key).and_then(|v| v.parse::<u64>().ok());
        let limit = number("limit").unwrap_or(50) as usize;
        let mut all = self.messages.lock().unwrap().clone();
        all.sort_unstable_by_key(|id| std::cmp::Reverse(*id));
        let distinct = self.authors.load(Ordering::SeqCst);
        let author = |id: u64| {
            if distinct {
                id.to_string()
            } else {
                "5".to_owned()
            }
        };
        let page: Vec<Value> = all
            .into_iter()
            .filter(|id| number("before").is_none_or(|before| *id < before))
            .filter(|id| number("after").is_none_or(|after| *id > after))
            .take(limit)
            .map(|id| {
                json!({
                    "id": id.to_string(),
                    "channel_id": self.channel,
                    "author": {"id": author(id)},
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

impl Feed {
    fn push(&self, ids: impl IntoIterator<Item = u64>) {
        self.messages.lock().unwrap().extend(ids);
    }

    fn answer(&self, answer: Answer) {
        *self.answer.lock().unwrap() = answer;
    }
}

/// One intake with three sources: channels 200 and 201 of guild 100, and 210 of guild 101.
struct Sources {
    rig: Rig,
    a: Feed,
    b: Feed,
    c: Feed,
    /// Whether the bindings hold a role rule, so that an author's roles are looked up.
    roles: std::sync::atomic::AtomicBool,
}

fn id(text: &str) -> DiscordId {
    DiscordId::try_from(text).unwrap()
}

impl Sources {
    async fn new() -> Self {
        let rig = Rig::new(false, true).await;
        mount_guild_access_in(&rig.server, "101", VIEW | HISTORY | (1 << 11), 5).await;
        let mut feeds = Vec::new();
        for (channel, guild) in [("200", "100"), ("201", "100"), ("210", "101")] {
            let feed = Feed {
                channel: match channel {
                    "200" => "200",
                    "201" => "201",
                    _ => "210",
                },
                messages: Arc::default(),
                answer: Arc::new(Mutex::new(Answer::Messages)),
                authors: Arc::default(),
            };
            Mock::given(method("GET"))
                .and(path(format!("/api/v10/channels/{channel}/messages")))
                .respond_with(feed.clone())
                .with_priority(1)
                .mount(&rig.server)
                .await;
            if channel != "200" {
                Mock::given(method("GET"))
                    .and(path(format!("/api/v10/channels/{channel}")))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                        "id": channel,
                        "type": 0,
                        "guild_id": guild,
                        "permission_overwrites": [],
                    })))
                    .mount(&rig.server)
                    .await;
            }
            feeds.push(feed);
        }
        let c = feeds.pop().unwrap();
        let b = feeds.pop().unwrap();
        let a = feeds.pop().unwrap();
        let sources = Self {
            rig,
            a,
            b,
            c,
            roles: std::sync::atomic::AtomicBool::new(false),
        };
        sources.configure(&["a", "b", "c"]);
        sources
    }

    fn binding(&self, channel: &str, guild: &str) -> DiscordBinding {
        DiscordBinding {
            enabled: true,
            project_root: self.rig.root(),
            guild_id: id(guild),
            channel_id: id(channel),
            bot_user_id: id("300"),
            intake_thread: THREAD.into(),
            credential: DiscordCredentialRef {
                kind: DiscordCredentialKind::Keyring,
                service: "evorch".into(),
                account: "discord".into(),
            },
            content_disclosure_confirmed: true,
            auto_reply: false,
            discover_public_threads: false,
            thread_auto_reply: false,
            lead_thread: None,
            quarantine_role_id: None,
            users: BTreeMap::new(),
            roles: if self.roles.load(Ordering::SeqCst) {
                BTreeMap::from([(
                    id("500"),
                    config::DiscordRule {
                        visibility: config::DiscordVisibility::Blocked,
                        ..Default::default()
                    },
                )])
            } else {
                BTreeMap::new()
            },
        }
    }

    /// The configuration holds exactly the named sources of the one intake.
    fn configure(&self, names: &[&str]) {
        self.rig
            .host
            .override_config(Some(self.config_of(names, &[])));
    }

    /// The configuration the named sources make, the ones in `off` switched off.
    fn config_of(&self, names: &[&str], off: &[&str]) -> DiscordConfig {
        let mut discord = DiscordConfig::default();
        for name in names {
            let (channel, guild) = match *name {
                "a" => ("200", "100"),
                "b" => ("201", "100"),
                _ => ("210", "101"),
            };
            let mut binding = self.binding(channel, guild);
            binding.enabled = !off.contains(name);
            discord.bindings.insert((*name).into(), binding);
        }
        discord
    }

    /// What the host names as sources right now, as storage takes them.
    fn named(&self) -> Vec<storage::discord_notice::DiscordSourceEpoch> {
        self.rig
            .host
            .resolved()
            .iter()
            .map(|b| storage::discord_notice::DiscordSourceEpoch {
                channel_id: b.channel.to_string(),
                generation: b.generation.get(),
                policy: b.policy.get(),
            })
            .collect()
    }

    /// How many times the bot's identity was asked for, which is what a verification does.
    async fn verifications(&self) -> usize {
        self.rig
            .server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/api/v10/users/@me")
            .count()
    }

    fn pending_rows(&self, channel: &str) -> i64 {
        self.rig.count(&format!(
            "SELECT COUNT(*) FROM discord_notices WHERE channel_id='{channel}' AND state='pending'"
        ))
    }

    fn feed(&self, name: &str) -> &Feed {
        match name {
            "a" => &self.a,
            "b" => &self.b,
            _ => &self.c,
        }
    }

    fn scan(&self, channel: &str) -> Option<storage::discord_notice::DiscordScanState> {
        self.rig
            .storage
            .handle()
            .discord_scan_state(channel.into())
            .unwrap()
    }

    fn state(&self) -> storage::discord_notice::DiscordDeliveryState {
        self.rig
            .storage
            .handle()
            .discord_delivery_state(THREAD.into())
            .unwrap()
            .expect("the intake has a row")
    }

    async fn history_requests(&self, channel: &str) -> usize {
        self.rig
            .server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| {
                r.method.as_str() == "GET"
                    && r.url.path() == format!("/api/v10/channels/{channel}/messages")
            })
            .count()
    }

    /// Both clocks move: the host's fake one and the transport's (paused) rate-limit one.
    async fn advance(&self, ms: u64) {
        self.rig.time.0.fetch_add(ms as i64, Ordering::SeqCst);
        // Paused only while no request is in flight: a paused clock would fire the timeouts
        // of requests that are merely waiting for the loopback.
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_millis(ms)).await;
        tokio::time::resume();
    }

    /// Every named source has its baseline.
    async fn baselines(&self, names: &[&str]) {
        for name in names {
            self.feed(name).push([1000]);
        }
        self.rig.host.rotate_to(0);
        self.rig.host.tick().await;
        for channel in names.iter().map(|name| match *name {
            "a" => "200",
            "b" => "201",
            _ => "210",
        }) {
            assert!(
                self.scan(channel).is_some_and(|s| s.initialized),
                "{channel}"
            );
        }
    }
}

#[tokio::test]
async fn sources_of_one_intake_have_their_own_baselines_floors_and_generations() {
    let s = Sources::new().await;
    // The channels differ in age: only the newest message of each is its baseline.
    s.a.push([10, 20, 30]);
    s.b.push([40]);
    s.rig.host.tick().await;
    let rows: Vec<_> = ["200", "201", "210"]
        .iter()
        .map(|channel| s.scan(channel).expect("a row for each source"))
        .collect();
    let generations: std::collections::BTreeSet<u64> = rows.iter().map(|r| r.generation).collect();
    assert_eq!(generations.len(), 3, "a generation for each source");
    assert_eq!(
        rows[0].floor,
        Some(storage::discord_notice::DiscordFloor::At("30".into()))
    );
    assert_eq!(
        rows[1].floor,
        Some(storage::discord_notice::DiscordFloor::At("40".into()))
    );
    assert_eq!(
        rows[2].floor,
        Some(storage::discord_notice::DiscordFloor::Empty),
        "an empty channel's floor is the empty one"
    );
    assert!(rows.iter().all(|r| !r.sync_incomplete));
    // A message that was there before the connection is not news, in any of them.
    assert_eq!(s.state().pending, 0);

    // One intake: every source answers to the same intake generation.
    let live = s.rig.host.live();
    assert_eq!(live.len(), 3);
    assert!(
        live.iter()
            .all(|l| l.resolved.intake == live[0].resolved.intake)
    );
    assert_eq!(
        live.iter()
            .map(|l| l.resolved.channel.to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3
    );

    // New messages arrive in two guilds, and each source's own cursor takes only its own.
    s.a.push([50, 51]);
    s.c.push([60]);
    s.rig.host.tick().await;
    assert_eq!(s.state().pending, 3);
    assert_eq!(s.scan("200").unwrap().cursor.as_deref(), Some("51"));
    assert_eq!(s.scan("201").unwrap().cursor.as_deref(), Some("40"));
    assert_eq!(s.scan("210").unwrap().cursor.as_deref(), Some("60"));
}

#[tokio::test]
async fn a_source_that_comes_and_goes_leaves_the_others_position_notices_and_generation() {
    let s = Sources::new().await;
    s.configure(&["a", "c"]);
    s.baselines(&["a", "c"]).await;
    s.a.push([1100, 1101]);
    s.c.push([1200]);
    s.rig.host.tick().await;
    assert_eq!(s.state().pending, 3);
    let (a_before, c_before) = (s.scan("200").unwrap(), s.scan("210").unwrap());
    let intake = s.rig.host.live()[0].resolved.intake;

    // B joins: it is its own new connection, and A and C are exactly as they were.
    s.configure(&["a", "b", "c"]);
    s.b.push([2000]);
    s.rig.host.tick().await;
    let b_first = s.scan("201").expect("B has a row of its own");
    assert!(b_first.initialized);
    assert_eq!(s.scan("200").unwrap(), a_before);
    assert_eq!(s.scan("210").unwrap(), c_before);
    assert_eq!(s.state().pending, 3, "nothing of A or C was retired by B");
    assert!(
        s.rig
            .host
            .live()
            .iter()
            .all(|l| l.resolved.intake == intake),
        "the intake is the same one while its sources change"
    );

    // B has a notice of its own, then leaves: only B's notice goes.
    s.b.push([2100]);
    s.rig.host.tick().await;
    assert_eq!(s.state().pending, 4);
    s.configure(&["a", "c"]);
    s.rig.host.tick().await;
    let outcome = s.rig.runtime.drive_discord_delivery(THREAD).await.unwrap();
    assert_eq!(
        outcome,
        DiscordDeliveryOutcome::Held(DiscordHold::NoLiveIntake)
    );
    // The host's own handling of the change retired it: a scanner of the old connection that is
    // still running is refused and writes nothing.
    let late = storage::discord_notice::DiscordPageCommit {
        channel_id: "201".into(),
        destination_thread_id: THREAD.into(),
        generation: b_first.generation,
        policy: b_first.policy,
        notices: vec![storage::discord_notice::DiscordNoticeInput {
            message_id: "2200".into(),
            author: None,
            standing: storage::discord_notice::DiscordNoticeStanding::General,
            direct_mention: false,
        }],
        progress: storage::discord_notice::DiscordPageProgress::Complete {
            upper: "2200".into(),
        },
        undecided: false,
    };
    assert!(s.rig.storage.handle().commit_discord_page(late).is_err());
    assert_eq!(s.pending_rows("201"), 0);
    assert_eq!(
        s.state().pending,
        3,
        "the departed source's notice is not delivered"
    );
    assert_eq!(s.scan("200").unwrap(), a_before);
    assert_eq!(s.scan("210").unwrap(), c_before);

    // B comes back: a new connection, never the old one's generation or position.
    s.configure(&["a", "b", "c"]);
    s.rig.host.tick().await;
    let b_again = s.scan("201").unwrap();
    assert!(b_again.generation > b_first.generation);
    assert_eq!(s.scan("200").unwrap(), a_before);
}

#[tokio::test]
async fn the_pending_room_is_each_sources_and_a_sources_overflow_is_shown_as_incomplete() {
    let s = Sources::new().await;
    s.baselines(&["a", "b", "c"]).await;
    // A's channel has more news than a parent may hold; B's has a little.
    s.a.push(2000..2000 + DISCORD_MAX_PENDING as u64 + 30);
    s.b.push([3000, 3001]);
    s.rig.host.tick().await;
    s.rig.host.tick().await;
    let state = s.state();
    assert_eq!(state.pending, DISCORD_MAX_PENDING as u64 + 2);
    assert!(state.sync_incomplete);
    assert!(s.scan("200").unwrap().sync_incomplete);
    assert!(
        !s.scan("201").unwrap().sync_incomplete,
        "B lost nothing and is not said to have"
    );
    assert!(!s.scan("210").unwrap().sync_incomplete);
}

#[tokio::test]
async fn sources_share_the_pages_of_a_tick_and_none_is_left_unread() {
    let s = Sources::new().await;
    s.baselines(&["a", "b", "c"]).await;
    // 450 messages is five pages of each channel: fifteen pages for a tick that has twelve.
    for name in ["a", "b", "c"] {
        s.feed(name).push(2000..2450);
    }
    s.rig.host.rotate_to(0);
    s.rig.host.tick().await;
    let reads = [
        s.history_requests("200").await,
        s.history_requests("201").await,
        s.history_requests("210").await,
    ];
    let total_after_baseline = reads.iter().sum::<usize>();
    assert!(
        reads.iter().all(|n| *n > 1),
        "every source was read in the one tick: {reads:?}"
    );
    // The source that did not finish keeps its place and finishes on the next tick.
    let unfinished: Vec<_> = ["200", "201", "210"]
        .into_iter()
        .filter(|channel| s.scan(channel).unwrap().scan_upper.is_some())
        .collect();
    assert_eq!(unfinished.len(), 1, "{unfinished:?}");
    s.rig.host.tick().await;
    assert!(
        ["200", "201", "210"].into_iter().all(|channel| s
            .scan(channel)
            .unwrap()
            .scan_upper
            .is_none()),
        "every source finished"
    );
    assert!(
        s.history_requests("200").await
            + s.history_requests("201").await
            + s.history_requests("210").await
            > total_after_baseline
    );
}

#[tokio::test]
async fn a_global_limit_holds_every_source_of_the_bot_and_a_route_limit_only_its_own() {
    let s = Sources::new().await;
    s.baselines(&["a", "b", "c"]).await;
    s.a.push([1100]);
    s.b.push([1200]);
    s.c.push([1300]);

    // The bot's global limit, met on A: B and C are not asked until it is over.
    s.a.answer(Answer::Limited { global: true });
    s.rig.host.rotate_to(0);
    let (b_before, c_before) = (
        s.history_requests("201").await,
        s.history_requests("210").await,
    );
    s.rig.host.tick().await;
    assert_eq!(s.history_requests("201").await, b_before);
    assert_eq!(s.history_requests("210").await, c_before);
    assert_eq!(s.state().pending, 0);
    s.a.answer(Answer::Messages);
    s.advance(31_000).await;
    s.rig.host.tick().await;
    assert_eq!(
        s.state().pending,
        3,
        "all three were read once the limit was over"
    );

    // A route limit on B holds B alone.
    s.a.push([1400]);
    s.b.push([1500]);
    s.c.push([1600]);
    s.b.answer(Answer::Limited { global: false });
    s.rig.host.rotate_to(0);
    s.rig.host.tick().await;
    assert_eq!(s.state().pending, 5, "A and C went on");
    assert_eq!(s.scan("201").unwrap().cursor.as_deref(), Some("1200"));
    s.b.answer(Answer::Messages);
    s.advance(31_000).await;
    s.rig.host.tick().await;
    assert_eq!(s.state().pending, 6);
}

#[tokio::test]
async fn a_403_stops_its_source_and_marks_only_that_source_incomplete() {
    let s = Sources::new().await;
    s.baselines(&["a", "b", "c"]).await;
    s.a.push([1100]);
    s.b.push([1200]);
    s.c.push([1300]);
    s.b.answer(Answer::Denied);
    s.rig.host.tick().await;
    assert_eq!(s.state().pending, 2, "A and C were read");
    assert!(s.scan("201").unwrap().sync_incomplete);
    assert!(!s.scan("200").unwrap().sync_incomplete);
    assert!(!s.scan("210").unwrap().sync_incomplete);
    assert_eq!(s.scan("201").unwrap().cursor.as_deref(), Some("1000"));

    // Once its permission is back and the retry time has come, B's gap is read.
    s.b.answer(Answer::Messages);
    s.advance(61_000).await;
    s.rig.host.tick().await;
    s.rig.host.tick().await;
    assert_eq!(s.scan("201").unwrap().cursor.as_deref(), Some("1200"));
    assert_eq!(s.state().pending, 3);
}

#[tokio::test]
async fn notices_of_many_sources_never_wake_an_intake_that_is_not_live() {
    let s = Sources::new().await;
    s.baselines(&["a", "b", "c"]).await;
    s.a.push([1100]);
    s.b.push([1200]);
    s.c.push([1300]);
    s.rig.host.tick().await;
    assert_eq!(s.state().pending, 3);
    assert_eq!(
        s.rig.runtime.drive_discord_delivery(THREAD).await.unwrap(),
        DiscordDeliveryOutcome::Held(DiscordHold::NoLiveIntake)
    );
    assert_eq!(
        s.rig.count("SELECT COUNT(*) FROM host_input_receipts"),
        0,
        "nothing was delivered to a conversation that is not running"
    );
    assert_eq!(s.state().pending, 3, "and nothing was lost by waiting");
}

#[tokio::test]
async fn an_intake_of_several_sources_answers_no_tool_call_that_names_none() {
    let s = Sources::new().await;
    s.baselines(&["a", "b", "c"]).await;
    s.a.push([1100]);
    s.rig.host.tick().await;
    let caller = s.rig.caller();
    // The tools take no destination and a handle names one source; with three sources and no
    // handle there is no source to read, and a made-up handle names none.
    assert_eq!(
        s.rig.host.read(&caller, None, None).await,
        runtime::discord_tools::DiscordToolAnswer::Unavailable
    );
    assert_eq!(
        s.rig
            .host
            .read(
                &caller,
                Some("dref2.00000000000000000000000000000000".into()),
                None
            )
            .await,
        runtime::discord_tools::DiscordToolAnswer::Unavailable
    );
    assert_eq!(
        s.rig
            .host
            .reply(
                &caller,
                "dref2.00000000000000000000000000000000".into(),
                "x".into()
            )
            .await,
        runtime::discord_tools::DiscordToolAnswer::Unavailable
    );
    assert!(s.rig.posts().await.is_empty());
}

fn reopen(
    rig: &Rig,
) -> Result<Arc<crate::discord::host::DiscordHost>, crate::discord_epoch_store::EpochStoreError> {
    crate::discord::host::DiscordHost::open(crate::discord::host::DiscordHostParts {
        config_dir: rig.config_dir(),
        sidebar: rig.config_dir().join("sidebar.json"),
        runtime: rig.runtime.downgrade(),
        storage: rig.storage.handle(),
        registry: sandbox::approval::ApprovalRegistry::for_bus(&rig.runtime.event_bus()),
        clock: rig.time.clone(),
        connector: Arc::new(super::Loopback {
            origin: rig.server.uri(),
            refuse: Arc::new(Mutex::new(false)),
            guard: rig.guard.clone(),
            gone: rig.gone.clone(),
            connects: Arc::default(),
        }),
    })
}

const OLD_LEDGER: &str = r#"{"entries":{"main":{"generation":3,"policy":3}},"last_generation":3,"last_policy_version":3}"#;
const OLD_FLOORS: &str = r#"{"200:1":"1000"}"#;

#[tokio::test]
async fn files_of_the_earlier_layout_close_discord_with_a_way_out_and_recovery_never_reuses_a_value()
 {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    rig.channel.0.lock().unwrap().push((1100, "5".into()));
    rig.host.tick().await;
    let before = rig
        .storage
        .handle()
        .discord_scan_state("200".into())
        .unwrap()
        .unwrap();
    assert_eq!(
        rig.storage
            .handle()
            .discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .pending,
        1
    );

    // The files an earlier build left: nothing of them is read as a ledger or as a floor.
    let ledger = rig.config_dir().join("discord-epochs.json");
    let floors = rig.config_dir().join("discord-floors.json");
    std::fs::write(&ledger, OLD_LEDGER).unwrap();
    std::fs::write(&floors, OLD_FLOORS).unwrap();
    let error = reopen(&rig).err().expect("an old ledger does not open");
    assert!(matches!(
        error,
        crate::discord_epoch_store::EpochStoreError::OtherLayout
    ));
    assert!(error.recovery().contains("discord-epochs.json"));
    assert_eq!(std::fs::read_to_string(&ledger).unwrap(), OLD_LEDGER);
    assert_eq!(std::fs::read_to_string(&floors).unwrap(), OLD_FLOORS);
    // The core goes on without Discord: the closed host declares nothing, and the stored
    // threads and Discord rows are as they were.
    assert!(
        crate::discord::host::install(
            &rig.runtime,
            &rig.config_dir(),
            rig.storage.handle(),
            Arc::new(super::Loopback {
                origin: rig.server.uri(),
                refuse: Arc::new(Mutex::new(false)),
                guard: rig.guard.clone(),
                gone: rig.gone.clone(),
                connects: Arc::default(),
            }),
        )
        .is_none()
    );
    assert!(
        rig.runtime
            .with_storage_reader(|db| db.thread(THREAD))
            .unwrap()
            .is_some()
    );
    assert_eq!(
        rig.storage
            .handle()
            .discord_scan_state("200".into())
            .unwrap()
            .unwrap(),
        before
    );

    // The way out the error names: the ledger is removed and Discord starts again. What it
    // issues is above everything storage holds a trace of, and the position that was held under
    // the lost record is not taken for delivered.
    std::fs::remove_file(&ledger).unwrap();
    let recovered = reopen(&rig).expect("a ledger that is gone is made again");
    recovered.tick().await;
    let after = rig
        .storage
        .handle()
        .discord_scan_state("200".into())
        .unwrap()
        .unwrap();
    assert!(after.generation > before.generation);
    assert!(after.policy > before.policy);
    assert!(
        after.sync_incomplete,
        "the lost position is shown as an incomplete sync"
    );
    assert!(after.initialized);
    assert_eq!(
        rig.storage
            .handle()
            .discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .pending,
        0,
        "what was pending under the lost record is not delivered under a new one"
    );
    assert_eq!(
        std::fs::read_to_string(&floors).unwrap(),
        OLD_FLOORS,
        "the old floors file is not read and not rewritten"
    );
}

impl Sources {
    /// Every member of the two guilds is found, holding no role, except those named in
    /// `denied`, which the mock answers `403`.
    async fn members(&self, denied: &[&str]) {
        for author in denied {
            Mock::given(method("GET"))
                .and(path_regex(format!(
                    "^/api/v10/guilds/10[01]/members/{author}$"
                )))
                .respond_with(
                    ResponseTemplate::new(403)
                        .set_body_json(json!({"code": 50013, "message": "Missing Permissions"})),
                )
                .with_priority(1)
                .mount(&self.rig.server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/v10/guilds/10[01]/members/[0-9]+$"))
            .respond_with(|request: &Request| {
                let user = request.url.path().rsplit('/').next().unwrap().to_owned();
                ResponseTemplate::new(200).set_body_json(json!({"roles": [], "user": {"id": user}}))
            })
            .with_priority(5)
            .mount(&self.rig.server)
            .await;
    }

    async fn member_requests(&self) -> usize {
        self.rig
            .server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| {
                r.method.as_str() == "GET"
                    && r.url.path().contains("/members/")
                    && !r.url.path().ends_with("/members/300")
            })
            .count()
    }
}

// Given: two sources whose authors all need a role check, the first with a page of 80 authors
//        and the second with 60: the tick's lookups cover the first and not the second
// When: the tick runs with the first source first, and then with the second one first
// Then: the second source's page is not committed and judged as unresolved: no notice is lost
//       and nothing is said to be incomplete, its position is where it was, and the next tick
//       reads the same page again and delivers every notice
#[tokio::test]
async fn a_page_the_ticks_member_lookups_cannot_cover_waits_for_the_next_tick_and_loses_nothing() {
    let s = Sources::new().await;
    s.roles.store(true, Ordering::SeqCst);
    s.members(&[]).await;
    s.configure(&["a", "c"]);
    s.a.authors.store(true, Ordering::SeqCst);
    s.c.authors.store(true, Ordering::SeqCst);
    s.baselines(&["a", "c"]).await;
    s.a.push(2000..2080);
    s.c.push(3000..3060);
    let c_before = s.scan("210").unwrap();

    s.rig.host.rotate_to(0);
    s.rig.host.tick().await;
    assert_eq!(
        s.member_requests().await,
        100,
        "the first source took 80 of the 100 and the second found its page did not fit"
    );
    assert_eq!(s.state().pending, 80);
    assert_eq!(
        s.scan("210").unwrap(),
        c_before,
        "the second source's position did not move past a page nobody judged"
    );
    assert!(!s.scan("210").unwrap().sync_incomplete);

    // The sources swap places: now the second one has the whole tick's lookups.
    s.rig.host.rotate_to(1);
    s.rig.host.tick().await;
    assert_eq!(
        s.state().pending,
        140,
        "every author of both pages was judged"
    );
    assert!(!s.state().sync_incomplete, "nothing was left out");
}

// Given: a source whose author the mock refuses to look up (403) and one that is rate limited
// When: the pages are scanned
// Then: the refused author's message is left out and the source says its sync is incomplete in
//       the same commit that moves the position, while a limit leaves the position and notices
//       alone for the next tick and holds the route
#[tokio::test]
async fn an_author_who_cannot_be_checked_marks_the_sync_incomplete_and_a_limit_waits() {
    let s = Sources::new().await;
    s.roles.store(true, Ordering::SeqCst);
    s.members(&["2001"]).await;
    s.configure(&["a"]);
    s.a.authors.store(true, Ordering::SeqCst);
    s.baselines(&["a"]).await;
    s.a.push([2000, 2001, 2002]);
    s.rig.host.tick().await;
    assert_eq!(
        s.state().pending,
        2,
        "the refused author's message is not delivered"
    );
    assert!(s.scan("200").unwrap().sync_incomplete);

    // A route limit on the member lookup keeps the page, not the notices of earlier ones.
    Mock::given(method("GET"))
        .and(path_regex(r"^/api/v10/guilds/100/members/2013$"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "30")
                .set_body_json(
                    json!({"message": "slow down", "retry_after": 30.0, "global": false}),
                ),
        )
        .with_priority(1)
        .mount(&s.rig.server)
        .await;
    let cursor = s.scan("200").unwrap().cursor;
    s.a.push([2010, 2013]);
    s.rig.host.tick().await;
    assert_eq!(s.scan("200").unwrap().cursor, cursor, "the page waits");
    assert_eq!(s.state().pending, 2);
}

// Given: two connected sources of a bot and a third source that is brought up while Discord
//        answers the bot's global limit to the verification
// When: the new source is verified first in the tick, and then the limit is over
// Then: the sources already connected are not asked until the limit is over, though the request
//       that met it was not theirs, and they are read again afterwards
#[tokio::test]
async fn a_global_limit_met_while_a_connection_is_verified_holds_every_source_of_the_bot() {
    let s = Sources::new().await;
    s.configure(&["a", "c"]);
    s.baselines(&["a", "c"]).await;
    s.a.push([1100]);
    s.c.push([1300]);
    Mock::given(method("GET"))
        .and(path("/api/v10/users/@me"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "30")
                .insert_header("x-ratelimit-global", "true")
                .set_body_json(
                    json!({"message": "slow down", "retry_after": 30.0, "global": true}),
                ),
        )
        .with_priority(1)
        .mount(&s.rig.server)
        .await;
    s.configure(&["a", "b", "c"]);
    let (a_before, c_before) = (
        s.history_requests("200").await,
        s.history_requests("210").await,
    );
    // The sources are a, b, c: B is first and is brought up.
    s.rig.host.rotate_to(1);
    s.rig.host.tick().await;
    assert_eq!(s.history_requests("200").await, a_before);
    assert_eq!(s.history_requests("210").await, c_before);
    assert!(s.scan("201").is_none(), "B was not verified");

    s.advance(31_000).await;
    s.rig.host.rotate_to(0);
    s.rig.host.tick().await;
    assert!(s.history_requests("200").await > a_before);
    assert!(s.history_requests("210").await > c_before);
    assert_eq!(s.state().pending, 2);
}

/// A second plain thread of the project, as the owner creates one for a new intake.
fn add_thread(rig: &Rig, thread: &str) {
    let store = workspace_state::SidebarStore::new(rig.config_dir().join("sidebar.json"));
    let mut document = store.read_unlocked().unwrap();
    document
        .sidebar
        .threads
        .push(workspace_state::ThreadRecord::new(
            workspace_state::ThreadId::new(thread),
            workspace_state::ProjectId::new("p1"),
            "Discord 2",
        ));
    let lock = store.lock().unwrap();
    store.write(&lock, &document).unwrap();
    drop(lock);
    rig.storage
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: thread.into(),
            project_id: Some("p1".into()),
            project_root: Some(rig.root().to_string_lossy().into_owned()),
            chat_role: Some("Orchestrator".into()),
            created_at_ns: 2,
            updated_at_ns: 2,
            ..Default::default()
        }])
        .unwrap();
}

// Given: a core whose ledger is of the earlier layout, a pending notice of the old intake thread,
//        and a new thread that the owner saved as the binding's intake before moving the ledger
//        aside (the order the recovery text gives)
// When: the ledger is moved aside, the core starts again and the first tick runs
// Then: the status of the new thread, read the way the GUI reads it, says the sync is incomplete;
//       the old thread's notice is not adopted by anything and the new intake starts empty
#[tokio::test]
async fn a_new_intake_saved_before_the_ledger_is_moved_aside_shows_the_lost_position() {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    rig.channel.0.lock().unwrap().push((1100, "5".into()));
    rig.host.tick().await;
    let delivery = |thread: &str| {
        rig.storage
            .handle()
            .discord_delivery_state(thread.into())
            .unwrap()
    };
    assert_eq!(delivery(THREAD).unwrap().pending, 1);

    let ledger = rig.config_dir().join("discord-epochs.json");
    std::fs::write(&ledger, OLD_LEDGER).unwrap();
    assert!(reopen(&rig).is_err());

    // First: a new thread, saved as the intake of the binding.
    add_thread(&rig, "thread-new");
    let config = rig.config_dir().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains(&format!("intake_thread = \"{THREAD}\"")));
    std::fs::write(
        &config,
        text.replace(
            &format!("intake_thread = \"{THREAD}\""),
            "intake_thread = \"thread-new\"",
        ),
    )
    .unwrap();
    // Then: the ledger is moved aside and the core starts again.
    std::fs::remove_file(&ledger).unwrap();
    let restarted = reopen(&rig).expect("a ledger that is gone is made again");
    restarted.tick().await;

    restarted.refresh_status();
    let project = workbench_protocol::ids::ProjectId::new("p1").unwrap();
    let workbench_protocol::namespaces::settings::DiscordBindingStatus::Binding(view) =
        restarted.project_status(&project).binding_status
    else {
        panic!("the binding resolves against the new thread")
    };
    assert_eq!(view.intake_thread, "thread-new");
    assert!(
        view.sources.iter().any(|source| source.sync_incomplete),
        "the position the old ledger held is shown as lost on the new intake"
    );
    let row = rig
        .storage
        .handle()
        .discord_scan_state("200".into())
        .unwrap()
        .unwrap();
    assert_eq!(row.destination_thread_id, "thread-new");
    assert!(row.initialized && row.sync_incomplete);
    assert_eq!(
        delivery("thread-new").unwrap().pending,
        0,
        "nothing of the old intake is carried into the new one"
    );
    assert_eq!(delivery(THREAD).map_or(0, |state| state.pending), 0);
    assert_eq!(rig.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
}

// Given: a source with a pending notice that the owner switches off, a list of what the host named
//        while it was off, and the source switched on again with a notice of the newest policy
// When: a claim is made with that older list, and then with the fresh one
// Then: the older list claims nothing of it and retires nothing: the notice stays pending, its
//       position is where it was and nothing is called incomplete; the fresh list claims that
//       notice, once. What was judged while it was on was retired when it went off.
#[tokio::test]
async fn a_source_switched_off_and_on_again_keeps_its_new_notice_against_an_older_list() {
    let s = Sources::new().await;
    s.configure(&["a", "b"]);
    s.baselines(&["a", "b"]).await;
    s.b.push([2000]);
    s.rig.host.tick().await;
    assert_eq!(s.pending_rows("201"), 1);

    s.rig
        .host
        .override_config(Some(s.config_of(&["a", "b"], &["b"])));
    s.rig.host.tick().await;
    assert_eq!(
        s.pending_rows("201"),
        0,
        "what was judged while it was on is not deliverable once it is off"
    );
    let held = s.named();
    assert_eq!(held.len(), 1, "only the source that is on is named");

    s.configure(&["a", "b"]);
    s.b.push([2100]);
    s.rig.host.tick().await;
    s.rig.host.tick().await;
    assert_eq!(s.pending_rows("201"), 1);
    let b = s.scan("201").unwrap();
    assert_eq!(b.cursor.as_deref(), Some("2100"));
    assert!(!b.sync_incomplete);

    let handle = s.rig.storage.handle();
    let older = handle
        .pending_discord_notices(THREAD.into(), held, 20)
        .unwrap();
    assert!(older.notices.iter().all(|n| n.channel_id != "201"));
    assert_eq!(s.pending_rows("201"), 1, "the older list retired nothing");
    assert_eq!(s.scan("201").unwrap(), b);

    let fresh = handle
        .pending_discord_notices(THREAD.into(), s.named(), 20)
        .unwrap();
    let ids: Vec<_> = fresh
        .notices
        .iter()
        .filter(|n| n.channel_id == "201")
        .map(|n| n.message_id.as_str())
        .collect();
    assert_eq!(ids, ["2100"]);
}

// Given: a source with a pending notice
// When: only its policy changes, and then the configuration cannot be read at all
// Then: the policy change retires what was judged under the old one and moves nothing else; an
//       unreadable configuration retires nothing and closes no source: the other sources keep
//       their rows, and the owner's next readable configuration carries on
#[tokio::test]
async fn a_policy_change_retires_its_own_rows_and_an_unreadable_configuration_retires_nothing() {
    let s = Sources::new().await;
    s.configure(&["a", "b"]);
    s.baselines(&["a", "b"]).await;
    s.a.push([1100]);
    s.b.push([2000]);
    s.rig.host.tick().await;
    assert_eq!((s.pending_rows("200"), s.pending_rows("201")), (1, 1));
    let (a_before, b_before) = (s.scan("200").unwrap(), s.scan("201").unwrap());

    let mut config = s.config_of(&["a", "b"], &[]);
    config.bindings.get_mut("b").unwrap().auto_reply = true;
    s.rig.host.override_config(Some(config));
    s.rig.host.tick().await;
    assert_eq!(s.pending_rows("201"), 0);
    assert_eq!(s.pending_rows("200"), 1);
    assert_eq!(s.scan("200").unwrap(), a_before);
    let b_after = s.scan("201").unwrap();
    assert_eq!(b_after.generation, b_before.generation);
    assert!(b_after.policy > b_before.policy);
    assert_eq!(b_after.cursor, b_before.cursor);
    assert_eq!(b_after.floor, b_before.floor);

    // The configuration cannot be read: nothing is confirmed, so nothing is retired.
    s.rig.host.override_config(None);
    std::fs::write(
        s.rig.config_dir().join("config.toml"),
        "discord = [not toml",
    )
    .unwrap();
    s.rig.host.tick().await;
    assert_eq!(s.pending_rows("200"), 1);
    assert_eq!(
        s.rig
            .count("SELECT COUNT(*) FROM discord_scan_state WHERE retired_through>0"),
        0
    );
    assert_eq!(s.scan("200").unwrap(), a_before);
    assert_eq!(s.scan("201").unwrap(), b_after);
}

// Given: a source with a pending notice that the owner removed, the ledger saved, and the core
//        stopped before storage was told
// When: a new core starts over the same files
// Then: it applies the saved ledger itself: the removed source's notice is retired, a scanner of
//       the old connection is refused, the other source is untouched, and applying it again
//       (another start) changes nothing
#[tokio::test]
async fn a_stop_between_saving_the_ledger_and_retiring_is_made_good_by_the_next_start() {
    let s = Sources::new().await;
    s.configure(&["a", "b"]);
    s.baselines(&["a", "b"]).await;
    s.a.push([1100]);
    s.b.push([2000]);
    s.rig.host.tick().await;
    assert_eq!((s.pending_rows("200"), s.pending_rows("201")), (1, 1));
    let (a_before, b_before) = (s.scan("200").unwrap(), s.scan("201").unwrap());

    let removed = s.config_of(&["a"], &[]);
    s.rig.host.save_ledger_only(&removed);
    assert_eq!(s.pending_rows("201"), 1, "storage was not told");

    for _ in 0..2 {
        let restarted = reopen(&s.rig).expect("the saved ledger opens");
        restarted.override_config(Some(removed.clone()));
        restarted.tick().await;
        assert_eq!(s.pending_rows("201"), 0);
        assert_eq!(s.pending_rows("200"), 1);
        assert_eq!(s.scan("200").unwrap().cursor, a_before.cursor);
        let b = s.scan("201").unwrap();
        assert_eq!(
            (b.generation, b.cursor.clone()),
            (b_before.generation, b_before.cursor.clone())
        );
        assert_eq!(b.floor, b_before.floor);
    }
    assert_eq!(
        s.rig
            .count("SELECT retired_through FROM discord_scan_state WHERE channel_id='201'")
            as u64,
        b_before.generation
    );
}

// Given: one connected source and two that are not yet, while Discord answers the bot's global
//        limit to every verification
// When: a tick brings the first unconnected source up and meets the limit, then the limit is over
// Then: no verification of the other unconnected source is sent inside the limit, and it is
//       tried again after it
#[tokio::test]
async fn a_source_not_yet_connected_waits_out_the_bots_global_limit_before_it_is_verified() {
    let s = Sources::new().await;
    s.configure(&["a"]);
    s.baselines(&["a"]).await;
    Mock::given(method("GET"))
        .and(path("/api/v10/users/@me"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "30")
                .insert_header("x-ratelimit-global", "true")
                .set_body_json(
                    json!({"message": "slow down", "retry_after": 30.0, "global": true}),
                ),
        )
        .with_priority(1)
        .mount(&s.rig.server)
        .await;
    let before = s.verifications().await;
    s.configure(&["a", "b", "c"]);
    s.rig.host.rotate_to(1);
    s.rig.host.tick().await;
    assert_eq!(
        s.verifications().await,
        before + 1,
        "the first source met the limit and the second was not asked"
    );
    assert!(s.scan("201").is_none() && s.scan("210").is_none());

    s.advance(31_000).await;
    s.rig.host.rotate_to(1);
    s.rig.host.tick().await;
    assert!(
        s.verifications().await > before + 1,
        "after the limit the sources are tried again"
    );
}
