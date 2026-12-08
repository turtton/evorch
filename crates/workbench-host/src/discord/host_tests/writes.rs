//! What a followed thread adds to the writes of the intake, and the deletion of one message
//! (ADR 0049 §3, §4; DC-3, DC-9, DC-10), against a mock Discord on the loopback interface.
//!
//! The settings format of this build has neither a switch for discovery nor one for replying in
//! threads (DC-13), so the sources are given to the host through its test-only configuration seam
//! with `thread_auto_reply` on, the way a new Phase 2 binding will have it, and `auto_reply` on or
//! off place by place. The reply entry is the intake's own `discord_reply`; the deletion has no
//! tool, so the host's own entry is called. Every step is an explicit call or tick with the fake
//! clock the test moves: nothing here sleeps, and an approval is decided by the verified ingress a
//! human would use, whose outcome is awaited as an event.

use std::sync::atomic::Ordering;

use config::{DiscordConfig, DiscordVisibility};
use runtime::discord_tools::{DiscordToolAnswer, DiscordToolSink};
use sandbox::approval::{ApprovalDecision, ApprovalProvenance, ApprovalRegistry, ApprovalSnapshot};
use serde_json::{Value, json};
use storage::discord_delete::{DiscordDeleteReservation, DiscordDeleteReserve};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, ResponseTemplate};
use workbench_protocol::envelope::{Provenance, Surface};
use workbench_protocol::ids::ClientId;

use super::threads::{NEW, Rules, World, json_of, thread_object};
use super::{HISTORY, REPLY, VIEW, ref_of, status_of};
use crate::discord::adapter_tests::{mount_guild_access_over, overwrite};
use crate::discord::reply::ReplyStatus;

const THREAD_ID: &str = "700901";
const OTHER_THREAD: &str = "700950";
const SEND: u64 = 1 << 11;
const MANAGE: u64 = 1 << 13;
const SEC: i64 = 1_000;
const MINUTE: i64 = 60 * SEC;

fn id(text: &str) -> config::DiscordId {
    config::DiscordId::try_from(text).unwrap()
}

/// The owner decides the two places' automatic replies, each on its own.
fn set_flags(w: &World, parent_auto: bool, thread_auto: bool) {
    let mut discord = DiscordConfig::default();
    for live in w.rig.host.live() {
        let mut binding = live.binding.clone();
        binding.auto_reply = parent_auto;
        binding.thread_auto_reply = thread_auto;
        discord.bindings.insert(live.resolved.name.clone(), binding);
    }
    w.rig.host.override_config(Some(discord));
}

/// Discord's answers to the writes of a thread, and the permissions the bot has in the parent:
/// `priority` decides which mount wins (a smaller number answers first), so that a test can take
/// a permission away and give it back.
async fn access(w: &World, bits: u64, overwrites: Value, priority: u8) {
    mount_guild_access_over(&w.rig.server, bits, priority).await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/api/v10/channels/200$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "200", "type": 0, "guild_id": "100", "permission_overwrites": overwrites,
        })))
        .with_priority(priority)
        .mount(&w.rig.server)
        .await;
}

async fn mount_writes(w: &World) {
    Mock::given(method("POST"))
        .and(path_regex(r"^/api/v10/channels/[0-9]{6,}/messages$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "90001"})))
        .mount(&w.rig.server)
        .await;
    Mock::given(method("DELETE"))
        .and(path_regex(r"^/api/v10/channels/[0-9]+/messages/[0-9]+$"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&w.rig.server)
        .await;
    access(w, VIEW | HISTORY | SEND | MANAGE, json!([]), 4).await;
}

/// The requests of one method that reached the mock, with their path and JSON body.
async fn calls(w: &World, verb: &str) -> Vec<(String, Value)> {
    w.rig
        .server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method.as_str() == verb)
        .map(|r| {
            (
                r.url.path().to_owned(),
                serde_json::from_slice(&r.body).unwrap_or(Value::Null),
            )
        })
        .collect()
}

fn pending(w: &World) -> Vec<ApprovalSnapshot> {
    ApprovalRegistry::for_bus(&w.rig.runtime.event_bus()).list_pending(None, 100)
}

/// The owner decides the one confirmation that waits, and the outcome of the reply it was for.
async fn decide(w: &World, decision: ApprovalDecision) -> Option<ReplyStatus> {
    let registry = ApprovalRegistry::for_bus(&w.rig.runtime.event_bus());
    let snapshot = registry.list_pending(None, 100).pop().expect("one waits");
    let mut outcomes = w.rig.host.approved_outcomes("s200").unwrap();
    registry
        .resolve_verified(
            &snapshot.id,
            snapshot.revision,
            decision,
            ApprovalProvenance::DESKTOP,
        )
        .unwrap();
    if decision == ApprovalDecision::Approve {
        Some(
            outcomes
                .recv()
                .await
                .expect("the outcome of the approved reply")
                .status,
        )
    } else {
        None
    }
}

struct Ready {
    w: World,
    thread_ref: String,
    plain: String,
    mention: String,
    parent: String,
}

fn thread_message_ref(read: &Value, marker: &str) -> String {
    read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["text"].as_str().is_some_and(|t| t.contains(marker)))
        .unwrap_or_else(|| panic!("{marker} is not shown: {read}"))["message_ref"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// A source with a followed thread: two messages of an ordinary member in the thread, one that
/// mentions the bot and one that does not, and one message in the parent.
async fn ready(parent_auto: bool, thread_auto: bool, rules: Rules) -> Ready {
    let w = World::new().await;
    w.configure(&[("200", "100", rules)]);
    set_flags(&w, parent_auto, thread_auto);
    for user in ["5", "6", "8", "9"] {
        w.member("100", user, &[], false);
    }
    w.role("100", "13", 3, "Banned");
    mount_writes(&w).await;
    w.baseline().await;
    w.add_thread(thread_object(
        THREAD_ID,
        "100",
        "200",
        11,
        "5",
        "Open talk",
        NEW,
        false,
    ));
    w.tick().await;
    let caller = w.rig.caller();
    let thread_ref = w.discoveries()[0].thread_ref.clone().unwrap();
    json_of(w.rig.host.subscribe(&caller, &thread_ref, true).await);
    w.say(THREAD_ID, 700_902, "6", "THREAD-PLAIN", json!({}));
    w.say(
        THREAD_ID,
        700_903,
        "6",
        "THREAD-MENTION",
        json!({"mentions": [{"id": "300"}]}),
    );
    w.rig.channel.0.lock().unwrap().push((1001, "6".into()));
    w.tick().await;
    let read = json_of(
        w.rig
            .host
            .read_thread_messages(&caller, &thread_ref, None, None)
            .await,
    );
    let plain = thread_message_ref(&read, "THREAD-PLAIN");
    let mention = thread_message_ref(&read, "THREAD-MENTION");
    let parent_read = json_of(w.rig.host.read(&caller, None, None).await);
    let parent = ref_of(&parent_read, "1001");
    Ready {
        w,
        thread_ref,
        plain,
        mention,
        parent,
    }
}

async fn reply(w: &World, message_ref: &str) -> DiscordToolAnswer {
    let caller = w.rig.caller();
    w.rig
        .host
        .reply(&caller, message_ref.to_owned(), REPLY.into())
        .await
}

async fn delete(w: &World, message_ref: &str) -> String {
    let caller = w.rig.caller();
    status_of(
        w.rig
            .host
            .delete_message(&caller, message_ref.to_owned())
            .await,
    )
}

fn reference_of(post: &Value) -> &Value {
    &post["message_reference"]
}

// Given: a followed thread and its parent, each with the owner's automatic replies on or off, and
//        in the thread a message that mentions the bot and one that does not
// When: the agent replies to each of them
// Then: the place decides and nothing else does: a place with automatic replies sends at once and
//       shows the owner nothing; a place without them shows the owner one confirmation and sends
//       nothing until the owner approves it, then exactly the text that was shown; every reply is
//       one POST into the channel of the message it answers, a reply to that very message that
//       fails if it is gone, and pings nobody; a mention changes nothing
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_goes_into_the_channel_of_its_message_and_only_a_place_without_automatic_replies_asks()
 {
    for (parent_auto, thread_auto) in [(true, true), (true, false), (false, true), (false, false)] {
        let ready = ready(parent_auto, thread_auto, Rules::default()).await;
        let w = &ready.w;
        let cases = [
            ("thread, plain", &ready.plain, THREAD_ID, thread_auto),
            ("thread, mention", &ready.mention, THREAD_ID, thread_auto),
            ("parent", &ready.parent, "200", parent_auto),
        ];
        let mut expected_posts = 0;
        for (name, message_ref, channel, automatic) in cases {
            let status = status_of(reply(w, message_ref).await);
            if automatic {
                assert_eq!(status, "sent", "{name} ({parent_auto}, {thread_auto})");
                assert!(pending(w).is_empty(), "{name}: no card where it is on");
                expected_posts += 1;
            } else {
                assert_eq!(
                    status, "awaiting_confirmation",
                    "{name} ({parent_auto}, {thread_auto})"
                );
                assert_eq!(pending(w).len(), 1, "{name}: one card where it is off");
                assert_eq!(
                    calls(w, "POST").await.len(),
                    expected_posts,
                    "{name}: nothing is sent before the owner decides"
                );
                let card = pending(w).remove(0);
                if channel == THREAD_ID {
                    assert!(
                        card.summary.contains(THREAD_ID) && card.summary.contains("thread"),
                        "the card names the thread: {}",
                        card.summary
                    );
                } else {
                    assert!(!card.summary.contains("thread"), "{}", card.summary);
                }
                assert_eq!(
                    decide(w, ApprovalDecision::Approve).await,
                    Some(ReplyStatus::Sent)
                );
                expected_posts += 1;
            }
            let posts = calls(w, "POST").await;
            assert_eq!(posts.len(), expected_posts, "{name}");
            let (url, body) = posts.last().unwrap();
            assert_eq!(
                url,
                &format!("/api/v10/channels/{channel}/messages"),
                "{name}"
            );
            assert_eq!(body["content"], REPLY, "{name}: what the owner was shown");
            let reference = reference_of(body);
            assert_eq!(reference["channel_id"], channel, "{name}");
            assert_eq!(reference["guild_id"], "100", "{name}");
            assert_eq!(reference["fail_if_not_exists"], true, "{name}");
            assert_eq!(
                body["allowed_mentions"],
                json!({"parse": [], "replied_user": false}),
                "{name}"
            );
        }
        assert!(pending(w).is_empty());
    }
}

// Given: three automatic replies of the window, one in the parent and two in a thread, and a
//        second followed thread of the same parent
// When: a fourth is asked for in the other thread, and then the window has passed
// Then: it is paused with no POST (the budget is of the bot and the parent, the threads together,
//       however many there are), and it goes out once the first attempt is older than ten minutes
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_automatic_budget_belongs_to_the_parent_and_its_threads_together() {
    let ready = ready(true, true, Rules::default()).await;
    let w = &ready.w;
    let caller = w.rig.caller();
    w.add_thread(thread_object(
        OTHER_THREAD,
        "100",
        "200",
        11,
        "5",
        "Second talk",
        NEW,
        false,
    ));
    w.tick().await;
    let second = w
        .discoveries()
        .into_iter()
        .find(|n| n.title.as_deref() == Some("Second talk"))
        .and_then(|n| n.thread_ref)
        .expect("the second thread is announced");
    json_of(w.rig.host.subscribe(&caller, &second, true).await);
    w.say(OTHER_THREAD, 700_951, "6", "SECOND-THREAD", json!({}));
    let read = json_of(
        w.rig
            .host
            .read_thread_messages(&caller, &second, None, None)
            .await,
    );
    let other = thread_message_ref(&read, "SECOND-THREAD");

    for message in [&ready.parent, &ready.plain, &ready.mention] {
        assert_eq!(status_of(reply(w, message).await), "sent");
    }
    assert_eq!(calls(w, "POST").await.len(), 3);
    assert_eq!(status_of(reply(w, &other).await), "paused");
    assert_eq!(calls(w, "POST").await.len(), 3, "no fourth POST");
    assert!(pending(w).is_empty());

    w.rig.time.0.fetch_add(10 * MINUTE, Ordering::SeqCst);
    assert_eq!(status_of(reply(w, &other).await), "sent");
    assert_eq!(calls(w, "POST").await.len(), 4);
}

// Given: a message reference of a followed thread, issued under its subscription
// When: the thread is unsubscribed, and then subscribed again, and the agent replies or deletes
//       with the old reference each time
// Then: the old reference is dead in both states, for a reply and for a deletion alike: nothing is
//       sent or deleted, the owner is shown no card, and the ledgers record nothing; a reference
//       issued after the new subscription works, and a confirmation shown before an unsubscription
//       sends nothing when it is approved after it
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reference_dies_with_the_subscription_it_was_issued_under_for_reply_and_deletion() {
    let ready = ready(true, false, Rules::default()).await;
    let w = &ready.w;
    let caller = w.rig.caller();
    let old = ready.plain.clone();

    json_of(
        w.rig
            .host
            .subscribe(&caller, &ready.thread_ref, false)
            .await,
    );
    assert_eq!(status_of(reply(w, &old).await), "unavailable");
    assert_eq!(delete(w, &old).await, "unavailable");

    json_of(w.rig.host.subscribe(&caller, &ready.thread_ref, true).await);
    assert_eq!(
        status_of(reply(w, &old).await),
        "unavailable",
        "resubscribed"
    );
    assert_eq!(delete(w, &old).await, "unavailable", "resubscribed");
    assert!(pending(w).is_empty());
    assert!(calls(w, "POST").await.is_empty());
    assert!(calls(w, "DELETE").await.is_empty());
    assert_eq!(
        w.rig.count("SELECT COUNT(*) FROM discord_reply_attempts"),
        0
    );
    assert_eq!(
        w.rig.count("SELECT COUNT(*) FROM discord_delete_attempts"),
        0
    );

    let read = json_of(
        w.rig
            .host
            .read_thread_messages(&caller, &ready.thread_ref, None, None)
            .await,
    );
    let fresh = thread_message_ref(&read, "THREAD-PLAIN");
    assert_ne!(fresh, old);
    // The thread is off the owner's automatic replies: a confirmation waits for the owner, then the
    // thread is unsubscribed before the owner decides.
    assert_eq!(status_of(reply(w, &fresh).await), "awaiting_confirmation");
    json_of(
        w.rig
            .host
            .subscribe(&caller, &ready.thread_ref, false)
            .await,
    );
    assert_eq!(
        decide(w, ApprovalDecision::Approve).await,
        Some(ReplyStatus::Unavailable)
    );
    assert!(calls(w, "POST").await.is_empty());
    assert_eq!(
        w.rig.count("SELECT COUNT(*) FROM discord_reply_attempts"),
        0
    );

    json_of(w.rig.host.subscribe(&caller, &ready.thread_ref, true).await);
    let read = json_of(
        w.rig
            .host
            .read_thread_messages(&caller, &ready.thread_ref, None, None)
            .await,
    );
    assert_eq!(
        delete(w, &thread_message_ref(&read, "THREAD-MENTION")).await,
        "deleted"
    );
    assert_eq!(calls(w, "DELETE").await.len(), 1);
}

// Given: a message whose author, thread or place can no longer be shown, each in its own world
// When: the agent replies or deletes
// Then: nothing is sent or deleted and no card is shown: an author who holds a blocked role since
//       the reference was issued, a thread whose creator is blocked since, and a stop of the replies
//       of the bot in the parent (which stops no deletion); the bot's own words have no reference
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_cannot_be_shown_is_neither_sent_nor_asked_nor_deleted() {
    let rules = || Rules {
        roles: vec![("13", DiscordVisibility::Blocked, None)],
        users: vec![],
    };

    // The author is blocked through a role that Discord gives them after the reference was issued.
    let ready_blocked = ready(false, false, rules()).await;
    let w = &ready_blocked.w;
    w.set_member_roles("100", "6", &["13"]);
    for message in [&ready_blocked.plain, &ready_blocked.parent] {
        assert_eq!(status_of(reply(w, message).await), "unavailable");
        assert_eq!(delete(w, message).await, "unavailable");
    }
    assert!(pending(w).is_empty());
    assert!(calls(w, "POST").await.is_empty() && calls(w, "DELETE").await.is_empty());

    // The creator of the thread is blocked after the reference was issued: the thread is hidden.
    let ready_hidden = ready(false, true, rules()).await;
    let w = &ready_hidden.w;
    w.set_member_roles("100", "5", &["13"]);
    assert_eq!(
        status_of(reply(w, &ready_hidden.plain).await),
        "unavailable"
    );
    assert_eq!(delete(w, &ready_hidden.plain).await, "unavailable");
    assert!(calls(w, "POST").await.is_empty() && calls(w, "DELETE").await.is_empty());

    // Replies of the bot in the parent are stopped: neither a card nor a send, for either place.
    let ready_stopped = ready(false, false, Rules::default()).await;
    let w = &ready_stopped.w;
    w.rig
        .storage
        .handle()
        .pause_discord_replies(
            "300".into(),
            "200".into(),
            storage::discord_reply::DiscordReplyPause::Forbidden,
            1,
        )
        .unwrap();
    for message in [&ready_stopped.plain, &ready_stopped.parent] {
        assert_eq!(status_of(reply(w, message).await), "paused");
    }
    assert!(pending(w).is_empty());
    assert!(calls(w, "POST").await.is_empty());
    assert_eq!(
        delete(w, &ready_stopped.plain).await,
        "deleted",
        "a stop of the replies is not a stop of the deletions"
    );

    // A message of the bot itself is nobody's to answer or to delete.
    let ready_own = ready(true, true, Rules::default()).await;
    let w = &ready_own.w;
    let caller = w.rig.caller();
    w.say(THREAD_ID, 700_960, "300", "BOT-OWN-WORDS", json!({}));
    let read = json_of(
        w.rig
            .host
            .read_thread_messages(&caller, &ready_own.thread_ref, None, None)
            .await,
    );
    assert!(
        !read.to_string().contains("BOT-OWN-WORDS"),
        "the bot's own words are not shown, so no reference exists"
    );
}

// Given: a reply whose target Discord no longer has, and one whose POST Discord answers with a
//        failure that leaves the outcome unknown
// When: the agent replies in a thread
// Then: the first is one POST that fails (a reply that fails if its target is gone) and is not
//       sent again as an ordinary message in the thread or in the parent; the second stops the
//       replies of the bot in the parent, sends nothing more and is never sent again
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_target_is_never_replaced_by_a_plain_post_and_an_unknown_outcome_stops_replies() {
    let ready = ready(true, true, Rules::default()).await;
    let w = &ready.w;
    Mock::given(method("POST"))
        .and(path_regex(r"^/api/v10/channels/700901/messages$"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"code": 10008})))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&w.rig.server)
        .await;
    assert_eq!(status_of(reply(w, &ready.plain).await), "unavailable");
    let posts = calls(w, "POST").await;
    assert_eq!(posts.len(), 1, "one POST and no plain one after it");
    assert_eq!(reference_of(&posts[0].1)["fail_if_not_exists"], true);
    assert_eq!(posts[0].0, "/api/v10/channels/700901/messages");

    Mock::given(method("POST"))
        .and(path_regex(r"^/api/v10/channels/700901/messages$"))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&w.rig.server)
        .await;
    assert_eq!(status_of(reply(w, &ready.mention).await), "outcome_unknown");
    assert_eq!(calls(w, "POST").await.len(), 2);
    for message in [&ready.mention, &ready.plain, &ready.parent] {
        assert_eq!(status_of(reply(w, message).await), "paused");
    }
    assert_eq!(calls(w, "POST").await.len(), 2, "nothing is sent again");
}

// Given: a bot with and without `MANAGE_MESSAGES`, with a channel overwrite that takes it away or
//        gives it, in the parent and in a followed thread (which has the parent's overwrites)
// When: the agent asks to delete a human's message
// Then: the permission the bot has in the channel decides, with no approval of the owner: with it,
//       one DELETE of that message into the channel it is in and nothing else; without it, no
//       DELETE, no attempt in the ledger (so no budget is spent) and no card
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_needs_the_effective_permission_and_never_the_owners_approval() {
    let everyone = overwrite("100", 0, 0, MANAGE);
    let granted = overwrite("100", 0, MANAGE, 0);

    let w = ready(false, false, Rules::default()).await;
    let (w, parent, thread) = (&w.w, w.parent.clone(), w.plain.clone());
    assert_eq!(delete(w, &thread).await, "deleted");
    let deletes = calls(w, "DELETE").await;
    assert_eq!(deletes.len(), 1);
    assert_eq!(deletes[0].0, "/api/v10/channels/700901/messages/700902");
    assert!(pending(w).is_empty(), "no approval is asked for");
    assert!(calls(w, "POST").await.is_empty());
    w.rig.time.0.fetch_add(MINUTE, Ordering::SeqCst);
    assert_eq!(delete(w, &parent).await, "deleted");
    assert_eq!(
        calls(w, "DELETE").await[1].0,
        "/api/v10/channels/200/messages/1001"
    );

    // The role has the permission, the channel takes it away: nothing is deleted.
    let w = ready(false, false, Rules::default()).await;
    let (w, parent, thread) = (&w.w, w.parent.clone(), w.plain.clone());
    access(
        w,
        VIEW | HISTORY | SEND | MANAGE,
        json!([everyone.clone()]),
        2,
    )
    .await;
    for message in [&parent, &thread] {
        assert_eq!(delete(w, message).await, "unavailable");
    }
    assert!(calls(w, "DELETE").await.is_empty());
    assert_eq!(
        w.rig.count("SELECT COUNT(*) FROM discord_delete_attempts"),
        0
    );

    // The role lacks it, the channel gives it: the effective permission is what counts.
    access(w, VIEW | HISTORY | SEND, json!([granted]), 1).await;
    assert_eq!(delete(w, &thread).await, "deleted");

    // Neither the role nor the channel gives it.
    let w = ready(false, false, Rules::default()).await;
    let (w, thread) = (&w.w, w.plain.clone());
    access(w, VIEW | HISTORY | SEND, json!([]), 2).await;
    assert_eq!(delete(w, &thread).await, "unavailable");
    assert!(calls(w, "DELETE").await.is_empty());
    assert!(pending(w).is_empty());
}

// Given: one deletion that went out in a parent, a second message in a followed thread of the same
//        parent, and a parent of another source of the same bot
// When: the second is asked for 59.999 seconds after the first, exactly 60 seconds after it, and by
//       two calls at once
// Then: inside the window the second is paused and no DELETE leaves, whichever thread it is in;
//       a fresh call at 60 seconds goes out; two calls at once make one DELETE; the window is the
//       attempts', so one that failed to delete counts too
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_deletion_per_minute_for_a_parent_and_its_threads_together() {
    let ready = ready(false, false, Rules::default()).await;
    let w = &ready.w;
    let caller = w.rig.caller();
    for (id, marker) in [
        (700_904, "THREAD-THIRD"),
        (700_905, "THREAD-FOURTH"),
        (700_908, "THREAD-FIFTH"),
        (700_909, "THREAD-SIXTH"),
    ] {
        w.say(THREAD_ID, id, "6", marker, json!({}));
    }
    let read = json_of(
        w.rig
            .host
            .read_thread_messages(&caller, &ready.thread_ref, None, None)
            .await,
    );
    let third = thread_message_ref(&read, "THREAD-THIRD");
    let fourth = thread_message_ref(&read, "THREAD-FOURTH");
    let fifth = thread_message_ref(&read, "THREAD-FIFTH");
    let sixth = thread_message_ref(&read, "THREAD-SIXTH");

    assert_eq!(delete(w, &ready.parent).await, "deleted");
    w.rig.time.0.fetch_add(59 * SEC + 999, Ordering::SeqCst);
    assert_eq!(delete(w, &ready.plain).await, "paused");
    assert_eq!(calls(w, "DELETE").await.len(), 1);
    assert_eq!(
        w.rig.count("SELECT COUNT(*) FROM discord_delete_attempts"),
        1,
        "a refusal is not an attempt"
    );
    w.rig.time.0.fetch_add(1, Ordering::SeqCst);
    assert_eq!(delete(w, &ready.plain).await, "deleted");
    assert_eq!(calls(w, "DELETE").await.len(), 2);

    // Two calls at once, a window later: exactly one goes out.
    w.rig.time.0.fetch_add(MINUTE, Ordering::SeqCst);
    let (a, b) = tokio::join!(delete(w, &third), delete(w, &fourth));
    let mut states = [a, b];
    states.sort();
    assert_eq!(states, ["deleted", "paused"]);
    assert_eq!(calls(w, "DELETE").await.len(), 3);

    // A message that Discord no longer has counts as an attempt all the same, and stays free.
    w.rig.time.0.fetch_add(MINUTE, Ordering::SeqCst);
    Mock::given(method("DELETE"))
        .and(path_regex(r"^/api/v10/channels/[0-9]+/messages/[0-9]+$"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"code": 10008})))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&w.rig.server)
        .await;
    assert_eq!(delete(w, &fifth).await, "unavailable");
    assert_eq!(
        w.rig
            .count("SELECT COUNT(*) FROM discord_delete_attempts WHERE state='not_deleted'"),
        1
    );
    assert_eq!(
        delete(w, &sixth).await,
        "paused",
        "an attempt that failed to delete still counts against the window"
    );
    assert_eq!(calls(w, "DELETE").await.len(), 4);
}

// Given: a run that the owner has stopped, with automatic replies on and references to a message of the parent and one of a
//        followed thread
// When: the agent replies or deletes
// Then: nothing is sent or deleted, no card is shown and no attempt is recorded
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_run_sends_and_deletes_nothing() {
    let ready = ready(true, true, Rules::default()).await;
    let w = &ready.w;
    w.rig.alive.store(false, Ordering::SeqCst);
    for message in [&ready.parent, &ready.plain] {
        assert_eq!(delete(w, message).await, "unavailable");
        assert_eq!(status_of(reply(w, message).await), "unavailable");
    }
    assert!(calls(w, "DELETE").await.is_empty());
    assert!(calls(w, "POST").await.is_empty());
    assert_eq!(
        w.rig.count("SELECT COUNT(*) FROM discord_delete_attempts"),
        0
    );
    assert!(pending(w).is_empty());
}

// Given: a DELETE that Discord answers with a failure that leaves the outcome unknown, and one it
//        refuses (403)
// When: the agent asks again, an agent tries to lift the stop, and the owner does
// Then: after the unknown outcome the bot's deletions in the parent stop, whatever message and
//       thread, with no further DELETE; the stop survives until a human lifts it and does not stop
//       replies; the message whose outcome is unknown is never deleted again; a 403 stops the
//       deletions too
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_outcome_stops_deletions_until_a_human_lifts_it_and_never_repeats_the_message() {
    let ready = ready(true, true, Rules::default()).await;
    let w = &ready.w;
    Mock::given(method("DELETE"))
        .and(path_regex(r"^/api/v10/channels/700901/messages/700902$"))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&w.rig.server)
        .await;
    assert_eq!(delete(w, &ready.plain).await, "outcome_unknown");
    assert_eq!(calls(w, "DELETE").await.len(), 1);
    w.rig.time.0.fetch_add(10 * MINUTE, Ordering::SeqCst);
    for message in [&ready.plain, &ready.mention, &ready.parent] {
        assert_eq!(delete(w, message).await, "paused");
    }
    assert_eq!(calls(w, "DELETE").await.len(), 1, "no further DELETE");
    assert_eq!(
        status_of(reply(w, &ready.mention).await),
        "sent",
        "replies go on"
    );

    let channel = id("200");
    let agent = Provenance::agent(workbench_protocol::ids::RunId::new("agent").unwrap());
    assert!(w.rig.host.reenable_deletes(&channel, &agent).is_err());
    assert_eq!(delete(w, &ready.mention).await, "paused");
    let owner = Provenance::human(Surface::Desktop, ClientId::new("owner-client").unwrap());
    assert!(w.rig.host.reenable_deletes(&channel, &owner).unwrap());
    assert_eq!(
        delete(w, &ready.plain).await,
        "unavailable",
        "the message that may have been deleted stays taken"
    );
    assert_eq!(delete(w, &ready.mention).await, "deleted");

    // Discord refuses a deletion: the stop is the refusal's.
    w.rig.time.0.fetch_add(MINUTE, Ordering::SeqCst);
    Mock::given(method("DELETE"))
        .and(path_regex(r"^/api/v10/channels/200/messages/1001$"))
        .respond_with(ResponseTemplate::new(403))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&w.rig.server)
        .await;
    assert_eq!(delete(w, &ready.parent).await, "paused");
    assert_eq!(
        w.rig
            .storage
            .handle()
            .discord_delete_pause("300".into(), "200".into())
            .unwrap(),
        Some(storage::discord_delete::DiscordDeletePause::Forbidden)
    );
    let deletes = calls(w, "DELETE").await.len();
    w.rig.time.0.fetch_add(MINUTE, Ordering::SeqCst);
    assert_eq!(delete(w, &ready.parent).await, "paused");
    assert_eq!(calls(w, "DELETE").await.len(), deletes);
}

// Given: a deletion that a core reserved and never settled (it died before the DELETE or before
//        the answer), and then a core that starts over the same ledger
// When: the new core is asked to delete the same message and another one
// Then: nothing is deleted: the reservation is an unknown outcome that stops the bot's deletions in
//       its parent, and the message is never deleted again by this core
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reservation_a_dead_core_left_is_not_deleted_again() {
    let ready = ready(true, true, Rules::default()).await;
    let w = &ready.w;
    let reserved = w
        .rig
        .storage
        .handle()
        .reserve_discord_delete(
            DiscordDeleteReservation {
                bot_user_id: "300".into(),
                channel_id: "200".into(),
                target_channel_id: THREAD_ID.into(),
                generation: 1,
                policy: 1,
                target_message_id: "700902".into(),
                call_id: "call-before-the-crash".into(),
                core_epoch: "core-that-died".into(),
            },
            1,
        )
        .unwrap();
    assert!(matches!(reserved, DiscordDeleteReserve::Reserved { .. }));
    for message in [&ready.plain, &ready.mention, &ready.parent] {
        assert_eq!(delete(w, message).await, "paused");
    }
    assert!(calls(w, "DELETE").await.is_empty());
}

// Given: an author the owner ignores and one the owner blocks, in a followed thread
// When: the agent holds a reference to the ignored author's message and asks to delete it
// Then: an ignored author's message is readable and so deletable (the owner's rule keeps it from
//       notices, not from the agent's hands); a blocked author's message has no reference at all
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ignored_authors_message_is_deletable_and_a_blocked_authors_is_not_there() {
    let rules = Rules {
        users: vec![
            ("8", DiscordVisibility::Ignore, None),
            ("9", DiscordVisibility::Blocked, None),
        ],
        roles: vec![],
    };
    let ready = ready(true, true, rules).await;
    let w = &ready.w;
    let caller = w.rig.caller();
    w.say(THREAD_ID, 700_906, "8", "IGNORED-AUTHOR", json!({}));
    w.say(THREAD_ID, 700_907, "9", "BLOCKED-AUTHOR", json!({}));
    let read = json_of(
        w.rig
            .host
            .read_thread_messages(&caller, &ready.thread_ref, None, None)
            .await,
    );
    assert!(!read.to_string().contains("BLOCKED-AUTHOR"));
    let ignored = thread_message_ref(&read, "IGNORED-AUTHOR");
    assert_eq!(delete(w, &ignored).await, "deleted");
    assert_eq!(
        calls(w, "DELETE").await[0].0,
        "/api/v10/channels/700901/messages/700906"
    );
}
