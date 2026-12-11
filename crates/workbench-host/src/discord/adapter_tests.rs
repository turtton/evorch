//! Contract tests of the adapter against a mock Discord on the loopback interface.
//! Nothing here reaches a real host, a real token or a real keyring.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use config::{
    ConfirmedReply, DiscordBinding, DiscordConfig, DiscordCredentialKind, DiscordCredentialRef,
    DiscordEpochLedger, DiscordEpochs, DiscordId, RefKind, ScopedRef,
};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::adapter::*;
use super::credential::BotToken;
use super::rest::RestError;

pub(super) const TOKEN: &str = "MTIzNDU2Nzg5MDEy.Gabcde.zyxwvutsrqponmlkjihgfedcba012345";
pub(super) const BODY_MARKER: &str = "BODY-MARKER-do-not-leak";
const API: &str = "/api/v10";

pub(super) fn id(text: &str) -> DiscordId {
    DiscordId::try_from(text).expect("snowflake")
}

pub(super) fn binding() -> DiscordBinding {
    DiscordBinding {
        enabled: true,
        project_root: "/work/project".into(),
        guild_id: id("100"),
        channel_id: id("200"),
        bot_user_id: id("300"),
        intake_thread: "thread-1".into(),
        credential: DiscordCredentialRef {
            kind: DiscordCredentialKind::Keyring,
            service: "evorch".into(),
            account: "discord".into(),
        },
        content_disclosure_confirmed: true,
        auto_reply: true,
        discover_public_threads: false,
        thread_auto_reply: false,
        lead_thread: None,
        quarantine_role_id: None,
        users: BTreeMap::new(),
        roles: BTreeMap::new(),
    }
}

pub(super) fn epochs_in(
    ledger: &mut DiscordEpochLedger,
    binding: &DiscordBinding,
) -> DiscordEpochs {
    let mut config = DiscordConfig::default();
    config.bindings.insert("main".into(), binding.clone());
    ledger.observe(&config);
    ledger.epochs(binding).expect("observed")
}

pub(super) fn adapter_at(origin: &str, timeout: Duration) -> DiscordAdapter {
    DiscordAdapter::connect_to_loopback_mock(&binding(), BotToken::for_test(TOKEN), origin, timeout)
        .expect("a loopback origin")
}

pub(super) async fn started() -> (MockServer, DiscordAdapter) {
    let server = MockServer::start().await;
    let adapter = adapter_at(&server.uri(), Duration::from_secs(30));
    (server, adapter)
}

pub(super) fn message(id: u64, author: &str) -> Value {
    json!({
        "id": id.to_string(),
        "channel_id": "200",
        "author": { "id": author },
        "type": 0,
        "content": format!("{BODY_MARKER} #{id}"),
        "timestamp": "2026-01-02T03:04:05.000000+00:00",
        "mentions": [],
        "mention_roles": [],
        "mention_everyone": false,
    })
}

/// Discord's history endpoint over a shared list of message IDs: newest first, `before`
/// and `after` exclusive, `limit` honoured. Every query it received is recorded.
#[derive(Clone)]
pub(super) struct History {
    pub ids: Arc<Mutex<Vec<u64>>>,
}

impl History {
    pub(super) fn empty() -> Self {
        Self {
            ids: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub(super) fn of(range: std::ops::RangeInclusive<u64>) -> Self {
        Self {
            ids: Arc::new(Mutex::new(range.collect())),
        }
    }
}

impl Respond for History {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
        let number = |key: &str| query.get(key).and_then(|v| v.parse::<u64>().ok());
        let limit = number("limit").unwrap_or(50) as usize;
        let mut ids: Vec<u64> = self.ids.lock().unwrap().clone();
        ids.sort_unstable_by(|a, b| b.cmp(a));
        let page: Vec<Value> = ids
            .into_iter()
            .filter(|candidate| number("before").is_none_or(|before| *candidate < before))
            .filter(|candidate| number("after").is_none_or(|after| *candidate > after))
            .take(limit)
            .map(|candidate| message(candidate, "5"))
            .collect();
        ResponseTemplate::new(200).set_body_json(page)
    }
}

pub(super) async fn mount_history(server: &MockServer, history: History) {
    Mock::given(method("GET"))
        .and(path(format!("{API}/channels/200/messages")))
        .respond_with(history)
        .mount(server)
        .await;
}

pub(super) async fn mount_json(server: &MockServer, route: &str, body: Value) {
    Mock::given(method("GET"))
        .and(path(format!("{API}{route}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

pub(super) const VIEW: u64 = 1 << 10;
pub(super) const HISTORY: u64 = 1 << 16;
const ADMINISTRATOR: u64 = 1 << 3;

async fn mount_status(server: &MockServer, route: &str, status: u16, body: Value) {
    Mock::given(method("GET"))
        .and(path(format!("{API}{route}")))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

fn channel_with(overwrites: Value) -> Value {
    json!({"id": "200", "type": 0, "guild_id": "100", "permission_overwrites": overwrites})
}

fn guild_with(owner: &str, roles: Value) -> Value {
    json!({"owner_id": owner, "name": "Sentinel Guild", "roles": roles})
}

fn everyone(permissions: u64) -> Value {
    json!({"id": "100", "permissions": permissions.to_string()})
}

fn bot_member(roles: Value) -> Value {
    json!({"user": {"id": "300"}, "roles": roles})
}

pub(super) fn overwrite(target: &str, kind: u8, allow: u64, deny: u64) -> Value {
    json!({"id": target, "type": kind, "allow": allow.to_string(), "deny": deny.to_string()})
}

/// The three answers the permission derivation reads: the channel's overwrites, the guild's
/// roles and the bot's own member (ID 300).
pub(super) async fn mount_access(server: &MockServer, everyone_bits: u64, overwrites: Value) {
    mount_status(server, "/channels/200", 200, channel_with(overwrites)).await;
    mount_guild_access(server, everyone_bits).await;
}

pub(super) async fn mount_guild_access(server: &MockServer, everyone_bits: u64) {
    mount_guild_access_over(server, everyone_bits, 5).await;
}

/// [`mount_guild_access`] that answers before the mounts made earlier (a smaller number wins),
/// so a test can take a permission away and give it back.
pub(super) async fn mount_guild_access_over(server: &MockServer, everyone_bits: u64, priority: u8) {
    mount_guild_access_in(server, "100", everyone_bits, priority).await;
}

/// The guild access of any guild (its `@everyone` role has the guild's own ID).
pub(super) async fn mount_guild_access_in(
    server: &MockServer,
    guild: &str,
    everyone_bits: u64,
    priority: u8,
) {
    Mock::given(method("GET"))
        .and(path(format!("{API}/guilds/{guild}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(guild_with(
            "1",
            json!([{"id": guild, "permissions": everyone_bits.to_string()}]),
        )))
        .with_priority(priority)
        .mount(server)
        .await;
    mount_status(
        server,
        &format!("/guilds/{guild}/members/300"),
        200,
        bot_member(json!([])),
    )
    .await;
}

fn reply_for(binding: &DiscordBinding, epochs: &DiscordEpochs, text: &str) -> ConfirmedReply {
    let target = ScopedRef::issue(RefKind::Message, binding, epochs, id("900"));
    ConfirmedReply::new(binding, epochs, &target, text.into()).expect("a sendable reply")
}

#[tokio::test]
async fn verify_accepts_only_the_bots_text_channel_with_the_content_intent() {
    for flags in [1u64 << 18, 1u64 << 19] {
        let (server, adapter) = started().await;
        mount_json(&server, "/users/@me", json!({"id": "300", "bot": true})).await;
        mount_json(
            &server,
            "/channels/200",
            json!({"id": "200", "type": 0, "guild_id": "100", "permission_overwrites": []}),
        )
        .await;
        mount_json(&server, "/applications/@me", json!({"flags": flags})).await;
        mount_guild_access(&server, VIEW | HISTORY).await;
        adapter.verify().await.expect("verified");

        for request in server.received_requests().await.unwrap() {
            assert_eq!(
                request
                    .headers
                    .get("authorization")
                    .unwrap()
                    .to_str()
                    .unwrap(),
                format!("Bot {TOKEN}")
            );
            assert!(request.url.path().starts_with(API));
        }
    }
}

#[tokio::test]
async fn verify_names_the_first_fact_that_does_not_hold() {
    let cases: [(Value, Value, Value, VerifyError); 8] = [
        (
            json!({"id": "301", "bot": true}),
            json!({"id": "200", "type": 0, "guild_id": "100", "permission_overwrites": []}),
            json!({"flags": 1 << 18}),
            VerifyError::BotMismatch,
        ),
        (
            json!({"id": "300"}),
            json!({"id": "200", "type": 0, "guild_id": "100", "permission_overwrites": []}),
            json!({"flags": 1 << 18}),
            VerifyError::BotMismatch,
        ),
        (
            json!({"id": "300", "bot": true}),
            json!({"id": "200", "type": 11, "guild_id": "100", "permission_overwrites": []}),
            json!({"flags": 1 << 18}),
            VerifyError::ChannelMismatch,
        ),
        (
            json!({"id": "300", "bot": true}),
            json!({"id": "200", "type": 1, "permission_overwrites": []}),
            json!({"flags": 1 << 18}),
            VerifyError::ChannelMismatch,
        ),
        (
            json!({"id": "300", "bot": true}),
            json!({"id": "200", "type": 5, "guild_id": "100", "permission_overwrites": []}),
            json!({"flags": 1 << 18}),
            VerifyError::ChannelMismatch,
        ),
        (
            json!({"id": "300", "bot": true}),
            json!({"id": "200", "type": 0, "guild_id": "101", "permission_overwrites": []}),
            json!({"flags": 1 << 18}),
            VerifyError::ChannelMismatch,
        ),
        (
            json!({"id": "300", "bot": true}),
            json!({"id": "201", "type": 0, "guild_id": "100", "permission_overwrites": []}),
            json!({"flags": 1 << 18}),
            VerifyError::ChannelMismatch,
        ),
        (
            json!({"id": "300", "bot": true}),
            json!({"id": "200", "type": 0, "guild_id": "100", "permission_overwrites": []}),
            json!({"flags": 1 << 17}),
            VerifyError::MessageContentIntentMissing,
        ),
    ];
    for (me, channel, application, expected) in cases {
        let (server, adapter) = started().await;
        mount_json(&server, "/users/@me", me).await;
        mount_json(&server, "/channels/200", channel).await;
        mount_json(&server, "/applications/@me", application).await;
        assert_eq!(adapter.verify().await.unwrap_err(), expected);
    }
}

#[tokio::test]
async fn detection_keeps_structure_only_and_sorts_authors_into_kinds() {
    let (server, adapter) = started().await;
    let mut human = message(905, "5");
    human["mentions"] = json!([{ "id": "300", "username": "evorch-bot" }]);
    human["mention_roles"] = json!(["77"]);
    human["mention_everyone"] = json!(true);
    human["attachments"] = json!([{ "id": "1", "url": "https://cdn.example/secret.png" }]);
    let mut reply = message(904, "6");
    reply["type"] = json!(19);
    let mut bot = message(903, "7");
    bot["author"]["bot"] = json!(true);
    let mut webhook = message(902, "8");
    webhook["webhook_id"] = json!("55");
    webhook["author"]["bot"] = json!(true);
    let mut join = message(901, "9");
    join["type"] = json!(7);
    let mut flagged = message(900, "10");
    flagged["author"]["system"] = json!(true);
    Mock::given(method("GET"))
        .and(path(format!("{API}/channels/200/messages")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([human, bot, reply, flagged, webhook, join])),
        )
        .mount(&server)
        .await;

    let page = adapter
        .detection_page(&PageAnchor::Latest, 100)
        .await
        .expect("page");
    let kinds: Vec<_> = page
        .messages
        .iter()
        .map(|m| (m.id.to_string(), m.kind))
        .collect();
    use config::AuthorKind::{Bot, Human, System, Webhook};
    assert_eq!(
        kinds,
        [
            ("905".into(), Human),
            ("904".into(), Human),
            ("903".into(), Bot),
            ("902".into(), Webhook),
            ("901".into(), System),
            ("900".into(), System),
        ]
    );
    let first = &page.messages[0];
    assert!(first.mentions.directly_mentions(&id("300")));
    assert_eq!(first.mentions.roles, vec![id("77")]);
    assert!(first.mentions.everyone);
    // No text, URL or attachment reaches the result, not even through Debug.
    let shown = format!("{page:?}");
    assert!(!shown.contains(BODY_MARKER) && !shown.contains("cdn.example"));
    assert_eq!(page.newest(), Some(&id("905")));
    assert_eq!(page.oldest(), Some(&id("900")));
}

#[tokio::test]
async fn paging_sends_only_the_documented_query_and_clamps_the_limit() {
    let (server, adapter) = started().await;
    mount_history(&server, History::of(1..=5)).await;
    adapter
        .detection_page(&PageAnchor::Before(id("4")), 250)
        .await
        .unwrap();
    adapter
        .detection_page(&PageAnchor::After(id("2")), 0)
        .await
        .unwrap();
    adapter
        .detection_page(&PageAnchor::Latest, 7)
        .await
        .unwrap();
    let queries: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.url.query().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        queries,
        ["limit=100&before=4", "limit=1&after=2", "limit=7"]
    );
}

#[tokio::test]
async fn a_baseline_tells_an_empty_channel_from_a_missing_one() {
    let (server, adapter) = started().await;
    let history = History::empty();
    mount_history(&server, history.clone()).await;
    mount_access(&server, VIEW | HISTORY, json!([])).await;
    assert_eq!(adapter.baseline().await.unwrap(), Baseline::EmptyChannel);
    assert!(adapter.begin_scan(None).await.unwrap().is_none());
    history.ids.lock().unwrap().extend([40, 41]);
    assert_eq!(adapter.baseline().await.unwrap(), Baseline::At(id("41")));
    // Nothing is above a floor that is at the top, or above it.
    assert!(adapter.begin_scan(Some(id("41"))).await.unwrap().is_none());
    assert!(adapter.begin_scan(Some(id("90"))).await.unwrap().is_none());
}

async fn walk(adapter: &DiscordAdapter, scan: &mut HistoryScan) -> Vec<u64> {
    let mut seen = Vec::new();
    loop {
        let step = adapter.scan_page(scan).await.expect("page");
        seen.extend(
            step.page
                .messages
                .iter()
                .map(|m| m.id.to_string().parse::<u64>().unwrap()),
        );
        if step.complete {
            return seen;
        }
    }
}

#[tokio::test]
async fn a_walk_over_more_than_a_page_fixes_its_top_and_loses_nothing() {
    let (server, adapter) = started().await;
    let history = History::of(1000..=1249);
    mount_history(&server, history.clone()).await;

    let mut scan = adapter
        .begin_scan(Some(id("1049")))
        .await
        .unwrap()
        .expect("new messages");
    assert_eq!(scan.upper(), &id("1249"));
    let first = adapter.scan_page(&mut scan).await.unwrap();
    assert_eq!(first.page.messages.len(), 100);
    assert!(!first.complete);
    assert_eq!(scan.next_before(), &id("1150"));
    // Messages that arrive during the walk belong to the next walk.
    history.ids.lock().unwrap().extend([1250, 1251]);
    let mut seen: Vec<u64> = first
        .page
        .messages
        .iter()
        .map(|m| m.id.to_string().parse().unwrap())
        .collect();
    seen.extend(walk(&adapter, &mut scan).await);
    assert_eq!(seen, (1050..=1249).rev().collect::<Vec<_>>());
    assert!(scan.is_complete());

    // The next walk starts where the finished one ended and sees exactly the late ones.
    let mut next = adapter
        .begin_scan(Some(id("1249")))
        .await
        .unwrap()
        .expect("late messages");
    assert_eq!(walk(&adapter, &mut next).await, [1251, 1250]);

    // A walk without a floor reads everything, in three pages, and the first request
    // asks for the page just below the top.
    let before = server.received_requests().await.unwrap().len();
    let mut all = adapter.begin_scan(None).await.unwrap().unwrap();
    assert_eq!(walk(&adapter, &mut all).await.len(), 252);
    let queries: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .skip(before + 1)
        .map(|request| request.url.query().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(queries[0], "limit=100&before=1252");
}

#[tokio::test]
async fn a_failed_page_leaves_the_walk_where_it_was_and_a_stored_walk_resumes() {
    let (server, adapter) = started().await;
    let history = History::of(1..=250);
    mount_history(&server, history.clone()).await;
    let mut scan = adapter.begin_scan(None).await.unwrap().unwrap();
    adapter.scan_page(&mut scan).await.unwrap();
    let stored = (
        scan.upper().clone(),
        scan.floor().cloned(),
        scan.next_before().clone(),
    );

    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500).set_body_string(BODY_MARKER))
        .mount(&server)
        .await;
    let before = scan.clone();
    assert_eq!(
        adapter.scan_page(&mut scan).await.unwrap_err(),
        RestError::Server(500)
    );
    assert_eq!(scan, before);

    server.reset().await;
    mount_history(&server, history).await;
    // After a restart the walk is rebuilt from the stored positions.
    let mut resumed = HistoryScan::resume(stored.0, stored.1, stored.2);
    assert_eq!(
        walk(&adapter, &mut resumed).await,
        (1..=150).rev().collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn read_keeps_bounded_masked_text_and_marks_what_it_did_not_fetch() {
    let (server, adapter) = started().await;
    let mut plain = message(12, "5");
    plain["content"] = json!(format!("see {TOKEN} and more"));
    let mut long = message(11, "5");
    long["content"] = json!("あ".repeat(4_500));
    let mut attached = message(10, "5");
    attached["content"] = json!("");
    attached["attachments"] = json!([{ "id": "1" }]);
    Mock::given(method("GET"))
        .and(path(format!("{API}/channels/200/messages")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([attached, plain, long])))
        .mount(&server)
        .await;
    let page = adapter.read_page(&PageAnchor::Latest, 100).await.unwrap();
    let ids: Vec<_> = page
        .messages
        .iter()
        .map(|m| m.detected.id.to_string())
        .collect();
    assert_eq!(ids, ["12", "11", "10"]);
    assert!(!page.messages[0].content.contains(TOKEN));
    assert!(page.messages[0].content.starts_with("see "));
    assert_eq!(page.messages[1].content.chars().count(), 4_000);
    assert!(page.messages[1].content_truncated && !page.messages[0].content_truncated);
    assert!(page.messages[2].has_non_text && page.messages[2].content.is_empty());
    assert_eq!(
        page.messages[0].timestamp.as_deref(),
        Some("2026-01-02T03:04:05.000000+00:00")
    );
    assert!(!format!("{page:?}").contains(TOKEN));
}

#[tokio::test]
async fn an_answer_about_another_channel_or_with_a_bad_id_is_malformed() {
    let (server, adapter) = started().await;
    let mut elsewhere = message(5, "5");
    elsewhere["channel_id"] = json!("201");
    let mut bad_author = message(4, "5");
    bad_author["author"]["id"] = json!("not-a-snowflake");
    for page in [
        json!([elsewhere]),
        json!([bad_author]),
        json!({"not": "a list"}),
    ] {
        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page))
            .mount(&server)
            .await;
        assert_eq!(
            adapter
                .detection_page(&PageAnchor::Latest, 10)
                .await
                .unwrap_err(),
            RestError::Malformed
        );
        assert_eq!(
            adapter
                .read_page(&PageAnchor::Latest, 10)
                .await
                .unwrap_err(),
            RestError::Malformed
        );
    }
}

#[tokio::test]
async fn a_target_is_fetched_again_by_id_and_a_deleted_one_is_none() {
    let (server, adapter) = started().await;
    Mock::given(method("GET"))
        .and(path(format!("{API}/channels/200/messages/900")))
        .respond_with(ResponseTemplate::new(200).set_body_json(message(900, "5")))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{API}/channels/200/messages/901")))
        .respond_with(
            ResponseTemplate::new(404)
                .set_body_json(json!({"code": 10008, "message": BODY_MARKER})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{API}/channels/200/messages/902")))
        .respond_with(ResponseTemplate::new(200).set_body_json(message(903, "5")))
        .mount(&server)
        .await;
    let found = adapter
        .fetch_message(&id("900"))
        .await
        .unwrap()
        .expect("exists");
    assert_eq!(found.detected.author, id("5"));
    assert!(found.content.contains(BODY_MARKER));
    assert!(adapter.fetch_message(&id("901")).await.unwrap().is_none());
    assert_eq!(
        adapter.fetch_message(&id("902")).await.unwrap_err(),
        RestError::Malformed
    );
}

#[tokio::test]
async fn member_roles_resolve_or_stay_unresolved_never_guessed() {
    let (server, adapter) = started().await;
    mount_json(
        &server,
        "/guilds/100/members/5",
        json!({"user": {"id": "5"}, "roles": ["77", "78"]}),
    )
    .await;
    mount_json(
        &server,
        "/guilds/100/members/6",
        json!({"user": {"id": "99"}, "roles": []}),
    )
    .await;
    Mock::given(method("GET"))
        .and(path(format!("{API}/guilds/100/members/7")))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"code": 10007})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{API}/guilds/100/members/8")))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({"message": BODY_MARKER})))
        .mount(&server)
        .await;
    mount_json(
        &server,
        "/guilds/100/members/10",
        json!({"user": {"id": "10"}}),
    )
    .await;
    mount_json(
        &server,
        "/guilds/100/members/11",
        json!({"user": {"id": "11"}, "roles": null}),
    )
    .await;
    mount_json(
        &server,
        "/guilds/100/members/12",
        json!({"user": {"id": "12"}, "roles": []}),
    )
    .await;
    mount_json(
        &server,
        "/guilds/100/members/9",
        json!({"roles": (1..=251).map(|n| n.to_string()).collect::<Vec<_>>()}),
    )
    .await;

    let roles = adapter.member_roles(&id("5")).await.unwrap();
    assert_eq!(roles, MemberRoles::Resolved(vec![id("77"), id("78")]));
    assert!(
        matches!(roles.resolution(), config::RoleResolution::Resolved(list) if list.len() == 2)
    );
    let gone = adapter.member_roles(&id("7")).await.unwrap();
    assert_eq!(gone, MemberRoles::NotAMember);
    assert!(matches!(
        gone.resolution(),
        config::RoleResolution::Unresolved
    ));
    assert_eq!(
        adapter.member_roles(&id("6")).await.unwrap_err(),
        RestError::Malformed
    );
    assert_eq!(
        adapter.member_roles(&id("8")).await.unwrap_err(),
        RestError::Forbidden
    );
    assert_eq!(
        adapter.member_roles(&id("9")).await.unwrap_err(),
        RestError::Malformed
    );
    // An answer without `roles` (or with `null`) says nothing about roles: it must not
    // read as "no role", which would hide a role block. Only an explicit `[]` resolves.
    for absent in ["10", "11"] {
        assert_eq!(
            adapter.member_roles(&id(absent)).await.unwrap_err(),
            RestError::Malformed
        );
    }
    let none = adapter.member_roles(&id("12")).await.unwrap();
    assert_eq!(none, MemberRoles::Resolved(Vec::new()));
    assert!(matches!(
        none.resolution(),
        config::RoleResolution::Resolved(list) if list.is_empty()
    ));
}

#[tokio::test]
async fn a_reply_is_one_fixed_post_to_the_bindings_channel() {
    let (server, adapter) = started().await;
    let binding = binding();
    let epochs = epochs_in(&mut DiscordEpochLedger::default(), &binding);
    let reply = reply_for(
        &binding,
        &epochs,
        "Thanks, @everyone <@5> https://example.com",
    );
    Mock::given(method("POST"))
        .and(path(format!("{API}/channels/200/messages")))
        .and(header("content-type", "application/json"))
        .and(wiremock::matchers::body_json(reply.payload()))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"id": "901", "channel_id": "200"})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let outcome = adapter.post_reply(&binding, &epochs, &reply).await.unwrap();
    assert_eq!(
        outcome,
        PostOutcome::Sent {
            message: Some(id("901"))
        }
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let keys: Vec<_> = body.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        ["allowed_mentions", "content", "flags", "message_reference"]
    );
    assert_eq!(
        body["allowed_mentions"],
        json!({"parse": [], "replied_user": false})
    );
    assert_eq!(body["message_reference"]["fail_if_not_exists"], true);
    assert_eq!(body["message_reference"]["channel_id"], "200");
    assert_eq!(body["flags"], 4);
    assert!(!String::from_utf8_lossy(&requests[0].body).contains(TOKEN));
    server.verify().await;
}

#[tokio::test]
async fn every_status_of_a_post_is_sorted_into_sent_refused_or_unknown_without_a_second_try() {
    let binding = binding();
    let epochs = epochs_in(&mut DiscordEpochLedger::default(), &binding);
    let reply = reply_for(&binding, &epochs, "Thanks.");
    let cases: [(ResponseTemplate, PostOutcome); 7] = [
        (
            ResponseTemplate::new(400)
                .set_body_json(json!({"code": 10008, "message": BODY_MARKER})),
            PostOutcome::NotDelivered(RestError::Rejected(400)),
        ),
        (
            ResponseTemplate::new(403).set_body_string(BODY_MARKER),
            PostOutcome::NotDelivered(RestError::Forbidden),
        ),
        (
            ResponseTemplate::new(401).set_body_string(BODY_MARKER),
            PostOutcome::NotDelivered(RestError::Unauthorized),
        ),
        (
            ResponseTemplate::new(429).set_body_json(
                json!({"retry_after": 2.5, "global": false, "message": BODY_MARKER}),
            ),
            PostOutcome::NotDelivered(RestError::RateLimited {
                retry_after: Duration::from_millis(2_500),
                global: false,
            }),
        ),
        (
            ResponseTemplate::new(500).set_body_string(BODY_MARKER),
            PostOutcome::OutcomeUnknown(RestError::Server(500)),
        ),
        (
            ResponseTemplate::new(200).set_body_string("not json"),
            PostOutcome::Sent { message: None },
        ),
        (
            ResponseTemplate::new(200).set_body_string("x".repeat(100 * 1024)),
            PostOutcome::Sent { message: None },
        ),
    ];
    for (response, expected) in cases {
        let (server, adapter) = started().await;
        Mock::given(method("POST"))
            .respond_with(response)
            .mount(&server)
            .await;
        let outcome = adapter.post_reply(&binding, &epochs, &reply).await.unwrap();
        assert_eq!(outcome, expected);
        // The one request is the only one: a failure is never turned into another post,
        // and a message that is gone is never answered as a plain message.
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "{expected:?}");
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["message_reference"]["fail_if_not_exists"], true);
        let shown = format!("{outcome:?} {outcome:#?}");
        assert!(
            !shown.contains(BODY_MARKER) && !shown.contains(TOKEN),
            "{shown}"
        );
    }
}

#[tokio::test]
async fn after_a_rate_limit_nothing_is_sent_to_that_route_again_and_a_401_stops_everything() {
    let binding = binding();
    let epochs = epochs_in(&mut DiscordEpochLedger::default(), &binding);
    let reply = reply_for(&binding, &epochs, "Thanks.");

    let (server, adapter) = started().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .set_body_json(json!({"retry_after": 3000.0, "global": false})),
        )
        .mount(&server)
        .await;
    mount_json(&server, "/users/@me", json!({"id": "300", "bot": true})).await;
    mount_json(
        &server,
        "/channels/200",
        json!({"id": "200", "type": 0, "guild_id": "100", "permission_overwrites": []}),
    )
    .await;
    mount_json(&server, "/applications/@me", json!({"flags": 1 << 18})).await;
    mount_guild_access(&server, VIEW | HISTORY).await;
    let limited = PostOutcome::NotDelivered(RestError::RateLimited {
        retry_after: Duration::from_secs(3000),
        global: false,
    });
    assert_eq!(
        adapter.post_reply(&binding, &epochs, &reply).await.unwrap(),
        limited
    );
    // The second call is refused locally with the remaining wait, and the server hears nothing.
    let PostOutcome::NotDelivered(RestError::RateLimited {
        retry_after,
        global: false,
    }) = adapter.post_reply(&binding, &epochs, &reply).await.unwrap()
    else {
        panic!("the limit holds");
    };
    assert!(retry_after > Duration::from_secs(2_000) && retry_after <= Duration::from_secs(3000));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    // Another route is not held back by it.
    adapter.verify().await.expect("another route is open");

    let (server, adapter) = started().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    mount_json(&server, "/users/@me", json!({"id": "300", "bot": true})).await;
    assert_eq!(
        adapter.post_reply(&binding, &epochs, &reply).await.unwrap(),
        PostOutcome::NotDelivered(RestError::Unauthorized)
    );
    assert_eq!(
        adapter.verify().await.unwrap_err(),
        VerifyError::Rest(RestError::Unauthorized)
    );
    assert_eq!(
        adapter.baseline().await.unwrap_err(),
        RestError::Unauthorized
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn an_answer_that_ignores_the_requested_position_ends_the_walk_with_an_error() {
    let (server, adapter) = started().await;
    // The same newest page every time, whatever `before` says.
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([message(50, "5"), message(49, "5")])),
        )
        .mount(&server)
        .await;
    let mut scan = HistoryScan::resume(id("50"), None, id("50"));
    assert_eq!(
        adapter.scan_page(&mut scan).await.unwrap_err(),
        RestError::Malformed
    );
    assert_eq!(scan.next_before(), &id("50"));
}

/// Discord answers the history of a channel the bot may not read with `[]`, the same bytes
/// as a channel without messages. Only the permission tells them apart, so every case
/// below serves the same empty history and differs in the permission alone.
#[tokio::test]
async fn an_empty_history_is_believed_only_with_the_permission_to_read_it() {
    struct Case {
        everyone_bits: u64,
        overwrites: Value,
        readable: bool,
    }
    let case = |everyone_bits, overwrites, readable| Case {
        everyone_bits,
        overwrites,
        readable,
    };
    let cases = [
        case(VIEW | HISTORY, json!([]), true),
        case(VIEW, json!([]), false),
        case(HISTORY, json!([]), false),
        case(0, json!([]), false),
        case(ADMINISTRATOR, json!([]), true),
        case(
            VIEW | HISTORY,
            json!([overwrite("100", 0, 0, HISTORY)]),
            false,
        ),
        case(VIEW | HISTORY, json!([overwrite("100", 0, 0, VIEW)]), false),
        case(VIEW, json!([overwrite("100", 0, HISTORY, 0)]), true),
        case(
            VIEW | HISTORY,
            json!([
                overwrite("100", 0, 0, HISTORY),
                overwrite("300", 1, HISTORY, 0)
            ]),
            true,
        ),
        case(
            VIEW | HISTORY,
            json!([
                overwrite("300", 1, 0, HISTORY),
                overwrite("777", 1, HISTORY, 0)
            ]),
            false,
        ),
    ];
    for Case {
        everyone_bits,
        overwrites,
        readable,
    } in cases
    {
        let (server, adapter) = started().await;
        mount_history(&server, History::empty()).await;
        mount_access(&server, everyone_bits, overwrites).await;
        let scan_floor = Some(id("5"));
        if readable {
            assert_eq!(adapter.baseline().await.unwrap(), Baseline::EmptyChannel);
            assert!(adapter.begin_scan(scan_floor).await.unwrap().is_none());
            assert!(
                adapter
                    .detection_page(&PageAnchor::Latest, 10)
                    .await
                    .unwrap()
                    .messages
                    .is_empty()
            );
            assert!(
                adapter
                    .read_page(&PageAnchor::Latest, 10)
                    .await
                    .unwrap()
                    .messages
                    .is_empty()
            );
        } else {
            assert_eq!(
                adapter.baseline().await.unwrap_err(),
                RestError::HistoryUnavailable
            );
            assert_eq!(
                adapter.begin_scan(scan_floor).await.unwrap_err(),
                RestError::HistoryUnavailable
            );
            assert_eq!(
                adapter
                    .detection_page(&PageAnchor::Latest, 10)
                    .await
                    .unwrap_err(),
                RestError::HistoryUnavailable
            );
            assert_eq!(
                adapter
                    .read_page(&PageAnchor::Latest, 10)
                    .await
                    .unwrap_err(),
                RestError::HistoryUnavailable
            );
        }
    }
}

#[tokio::test]
async fn permissions_come_from_the_owner_and_the_bots_roles_and_their_overwrites() {
    // (owner, guild roles, the bot's roles, overwrites, readable)
    let roles = json!([everyone(VIEW), {"id": "77", "permissions": HISTORY.to_string()}]);
    let cases = [
        ("300", json!([everyone(0)]), json!([]), json!([]), true),
        ("1", roles.clone(), json!(["77"]), json!([]), true),
        ("1", roles.clone(), json!([]), json!([]), false),
        (
            "1",
            roles.clone(),
            json!(["77"]),
            json!([overwrite("77", 0, 0, HISTORY)]),
            false,
        ),
        (
            "1",
            roles.clone(),
            json!([]),
            json!([overwrite("77", 0, HISTORY, 0)]),
            false,
        ),
        (
            "1",
            roles,
            json!([]),
            json!([overwrite("300", 1, HISTORY, 0)]),
            true,
        ),
    ];
    for (owner, guild_roles, bot_roles, overwrites, readable) in cases {
        let (server, adapter) = started().await;
        mount_history(&server, History::empty()).await;
        mount_status(&server, "/channels/200", 200, channel_with(overwrites)).await;
        mount_status(&server, "/guilds/100", 200, guild_with(owner, guild_roles)).await;
        mount_status(
            &server,
            "/guilds/100/members/300",
            200,
            bot_member(bot_roles),
        )
        .await;
        let outcome = adapter.baseline().await;
        if readable {
            assert_eq!(outcome.unwrap(), Baseline::EmptyChannel);
        } else {
            assert_eq!(outcome.unwrap_err(), RestError::HistoryUnavailable);
        }
    }
}

#[tokio::test]
async fn a_permission_that_cannot_be_confirmed_is_not_a_readable_history() {
    let good_channel = || channel_with(json!([]));
    let good_guild = || guild_with("1", json!([everyone(VIEW | HISTORY)]));
    let good_member = || bot_member(json!([]));
    // Each case breaks exactly one of the three answers.
    let cases: Vec<(&str, [(u16, Value); 3])> = vec![
        (
            "channel without overwrites",
            [
                (200, json!({"id": "200", "type": 0, "guild_id": "100"})),
                (200, good_guild()),
                (200, good_member()),
            ],
        ),
        (
            "overwrite of an unknown kind",
            [
                (200, channel_with(json!([overwrite("100", 2, 0, 0)]))),
                (200, good_guild()),
                (200, good_member()),
            ],
        ),
        (
            "overwrite without a deny",
            [
                (
                    200,
                    channel_with(json!([{"id": "100", "type": 0, "allow": "0"}])),
                ),
                (200, good_guild()),
                (200, good_member()),
            ],
        ),
        (
            "channel forbidden",
            [(403, json!({})), (200, good_guild()), (200, good_member())],
        ),
        (
            "guild forbidden",
            [
                (200, good_channel()),
                (403, json!({})),
                (200, good_member()),
            ],
        ),
        (
            "guild without roles",
            [
                (200, good_channel()),
                (200, json!({"owner_id": "1"})),
                (200, good_member()),
            ],
        ),
        (
            "guild without an owner",
            [
                (200, good_channel()),
                (200, json!({"roles": [everyone(VIEW | HISTORY)]})),
                (200, good_member()),
            ],
        ),
        (
            "guild without the everyone role",
            [
                (200, good_channel()),
                (200, guild_with("1", json!([]))),
                (200, good_member()),
            ],
        ),
        (
            "permission bits that are not a number",
            [
                (200, good_channel()),
                (
                    200,
                    guild_with("1", json!([{"id": "100", "permissions": "many"}])),
                ),
                (200, good_member()),
            ],
        ),
        (
            "bot is not a member",
            [(200, good_channel()), (200, good_guild()), (404, json!({}))],
        ),
        (
            "member without roles",
            [
                (200, good_channel()),
                (200, good_guild()),
                (200, json!({"user": {"id": "300"}})),
            ],
        ),
        (
            "member role the guild does not list",
            [
                (200, good_channel()),
                (200, good_guild()),
                (200, bot_member(json!(["88"]))),
            ],
        ),
        (
            "member answer about another user",
            [
                (200, good_channel()),
                (200, good_guild()),
                (200, json!({"user": {"id": "301"}, "roles": []})),
            ],
        ),
    ];
    for (name, [channel, guild, member]) in cases {
        let (server, adapter) = started().await;
        mount_history(&server, History::empty()).await;
        mount_status(&server, "/channels/200", channel.0, channel.1).await;
        mount_status(&server, "/guilds/100", guild.0, guild.1).await;
        mount_status(&server, "/guilds/100/members/300", member.0, member.1).await;
        assert_eq!(
            adapter.baseline().await.unwrap_err(),
            RestError::HistoryUnavailable,
            "{name}"
        );
    }

    // What a retry can still change keeps its own name, so the caller retries instead of
    // reporting a lost permission.
    let (server, adapter) = started().await;
    mount_history(&server, History::empty()).await;
    mount_status(&server, "/channels/200", 200, good_channel()).await;
    mount_status(&server, "/guilds/100", 502, json!({})).await;
    assert_eq!(
        adapter.baseline().await.unwrap_err(),
        RestError::Server(502)
    );
    let (server, adapter) = started().await;
    mount_history(&server, History::empty()).await;
    mount_status(&server, "/channels/200", 401, json!({})).await;
    assert_eq!(
        adapter.baseline().await.unwrap_err(),
        RestError::Unauthorized
    );
}

#[tokio::test]
async fn a_walk_whose_last_page_is_empty_only_completes_with_the_permission() {
    let stored = HistoryScan::resume(id("500"), None, id("400"));

    let (server, adapter) = started().await;
    mount_history(&server, History::empty()).await;
    mount_access(&server, VIEW, json!([])).await;
    let mut scan = stored.clone();
    assert_eq!(
        adapter.scan_page(&mut scan).await.unwrap_err(),
        RestError::HistoryUnavailable
    );
    // No position moved and the walk is not complete, so the stored position stays.
    assert_eq!(scan, stored);
    assert!(!scan.is_complete());

    let (server, adapter) = started().await;
    mount_history(&server, History::empty()).await;
    mount_access(&server, VIEW | HISTORY, json!([])).await;
    let mut scan = stored.clone();
    let step = adapter.scan_page(&mut scan).await.unwrap();
    assert!(step.complete && step.page.messages.is_empty());
    assert!(scan.is_complete());
}

#[tokio::test]
async fn verify_refuses_a_bot_that_cannot_read_the_history() {
    for (everyone_bits, overwrites) in [
        (VIEW, json!([])),
        (VIEW | HISTORY, json!([overwrite("100", 0, 0, HISTORY)])),
    ] {
        let (server, adapter) = started().await;
        mount_json(&server, "/users/@me", json!({"id": "300", "bot": true})).await;
        mount_access(&server, everyone_bits, overwrites).await;
        mount_json(&server, "/applications/@me", json!({"flags": 1 << 18})).await;
        assert_eq!(
            adapter.verify().await.unwrap_err(),
            VerifyError::HistoryPermissionMissing
        );
    }
}

#[tokio::test]
async fn verify_shows_the_names_and_the_choosable_roles_for_the_owners_screen_only() {
    let (server, adapter) = started().await;
    mount_json(&server, "/users/@me", json!({"id": "300", "bot": true})).await;
    mount_json(
        &server,
        "/channels/200",
        json!({
            "id": "200", "type": 0, "guild_id": "100", "name": "  sup\u{202e}port\n",
            "permission_overwrites": []
        }),
    )
    .await;
    mount_json(&server, "/applications/@me", json!({"flags": 1u64 << 18})).await;
    Mock::given(method("GET"))
        .and(path(format!("{API}/guilds/100")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "owner_id": "1",
            "name": "Acme Community",
            "roles": [
                {"id": "100", "name": "@everyone", "permissions": (VIEW | HISTORY).to_string(), "position": 0},
                {"id": "11", "name": "Helper", "color": 0x00ff00, "permissions": "0", "position": 2},
                {"id": "12", "name": "Moderator", "color": 0, "permissions": (1u64 << 1).to_string(), "position": 5},
                {"id": "13", "name": "Admin", "permissions": ADMINISTRATOR.to_string(), "position": 9},
                {"id": "14", "name": "Some Bot", "permissions": "0", "position": 8, "managed": true},
                {"id": "15", "name": "Same height", "permissions": "0", "position": 2}
            ]
        })))
        .mount(&server)
        .await;
    mount_status(
        &server,
        "/guilds/100/members/300",
        200,
        bot_member(json!([])),
    )
    .await;
    let seen = adapter.verify().await.expect("verified");
    assert_eq!(seen.guild_name.as_deref(), Some("Acme Community"));
    assert_eq!(seen.channel_name.as_deref(), Some("support"));
    let roles: Vec<_> = seen
        .roles
        .iter()
        .map(|role| {
            (
                role.id.as_str(),
                role.name.as_str(),
                role.color,
                role.powerful,
            )
        })
        .collect();
    assert_eq!(
        roles,
        [
            ("13", "Admin", 0, true),
            ("12", "Moderator", 0, true),
            ("11", "Helper", 0x00ff00, false),
            ("15", "Same height", 0, false),
        ],
        "highest first, the older of equal height first, no @everyone, no bot-managed role"
    );
}

#[tokio::test]
async fn a_credential_split_by_invisible_characters_is_masked_in_every_name() {
    let (server, adapter) = started().await;
    let split: String = TOKEN
        .chars()
        .flat_map(|scalar| [scalar, '\u{200b}'])
        .collect();
    for shown in [
        adapter.display_name(&format!("x {split} y")).unwrap(),
        adapter.safe_label(&format!("x {split} y")),
        adapter.excerpt(&format!("x {split} y")).unwrap(),
    ] {
        assert!(
            !shown.contains(TOKEN) && !shown.contains('\u{200b}'),
            "{shown}"
        );
        assert!(!shown.contains("MTIzNDU2Nzg5MDEy"), "{shown}");
    }
    let mut named = message(12, "5");
    named["author"] = json!({"id": "5", "username": "alice_1", "global_name": "Alice  A."});
    named["content"] = json!(format!("{}\n{}", "あ".repeat(70), "tail"));
    Mock::given(method("GET"))
        .and(path(format!("{API}/channels/200/messages")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([named])))
        .mount(&server)
        .await;
    let page = adapter.read_page(&PageAnchor::Latest, 100).await.unwrap();
    assert_eq!(page.messages[0].author_name.as_deref(), Some("Alice A."));
    let excerpt = adapter.excerpt(&page.messages[0].content).unwrap();
    assert_eq!(excerpt.chars().count(), 61);
    assert!(excerpt.ends_with('\u{2026}'));
}
