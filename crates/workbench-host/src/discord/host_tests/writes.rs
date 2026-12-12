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
const SEND_THREADS: u64 = 1 << 38;
const MANAGE: u64 = 1 << 13;
const SEC: i64 = 1_000;
const MINUTE: i64 = 60 * SEC;

fn id(text: &str) -> config::DiscordId {
    config::DiscordId::try_from(text).unwrap()
}

/// The owner decides the two places' automatic replies, each on its own.
pub(super) fn set_flags(w: &World, parent_auto: bool, thread_auto: bool) {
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
            "id": "200", "type": 0, "guild_id": "100", "name": "sentinel-channel",
            "permission_overwrites": overwrites,
        })))
        .with_priority(priority)
        .mount(&w.rig.server)
        .await;
}

pub(super) async fn mount_writes(w: &World) {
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
    access(
        w,
        VIEW | HISTORY | SEND | SEND_THREADS | MANAGE,
        json!([]),
        4,
    )
    .await;
}

/// The requests of one method that reached the mock, with their path and JSON body.
pub(super) async fn calls(w: &World, verb: &str) -> Vec<(String, Value)> {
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

pub(super) fn pending(w: &World) -> Vec<ApprovalSnapshot> {
    ApprovalRegistry::for_bus(&w.rig.runtime.event_bus()).list_pending(None, 100)
}

/// The whole input of the one confirmation that waits, as the owner's ingress reads it.
pub(super) fn card_input(w: &World) -> Value {
    let registry = ApprovalRegistry::for_bus(&w.rig.runtime.event_bus());
    let snapshot = registry.list_pending(None, 100).pop().expect("one waits");
    registry
        .full_input_verified(&snapshot.id, snapshot.revision, ApprovalProvenance::DESKTOP)
        .unwrap()
        .unwrap()
        .as_ref()
        .clone()
}

/// The owner decides the one confirmation that waits, and the outcome of the reply it was for.
pub(super) async fn decide(w: &World, decision: ApprovalDecision) -> Option<ReplyStatus> {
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
    /// A message of the parent that does not mention the bot.
    parent_plain: String,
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
    w.say(
        THREAD_ID,
        700_902,
        "6",
        "THREAD-PLAIN",
        json!({"author": {"id": "6", "global_name": "Sentinel Alice"}}),
    );
    w.say(
        THREAD_ID,
        700_903,
        "6",
        "THREAD-MENTION",
        json!({"mentions": [{"id": "300"}]}),
    );
    {
        let mut channel = w.rig.channel.0.lock().unwrap();
        channel.push((1001, "6".into()));
        channel.push((1002, "6!".into()));
    }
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
    let parent_plain = ref_of(&parent_read, "1002");
    Ready {
        w,
        thread_ref,
        plain,
        mention,
        parent,
        parent_plain,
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
            (
                "thread, plain",
                &ready.plain,
                THREAD_ID,
                "700902",
                thread_auto,
            ),
            (
                "thread, mention",
                &ready.mention,
                THREAD_ID,
                "700903",
                thread_auto,
            ),
            ("parent, mention", &ready.parent, "200", "1001", parent_auto),
            (
                "parent, plain",
                &ready.parent_plain,
                "200",
                "1002",
                parent_auto,
            ),
        ];
        let mut expected_posts = 0;
        for (name, message_ref, channel, message_id, automatic) in cases {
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
                let destination = card_input(w)["destination"].as_str().unwrap().to_owned();
                assert_eq!(card.summary, "Discord reply");
                assert!(
                    !destination.contains(message_id)
                        && !destination.contains(channel)
                        && !destination.contains("100"),
                    "the card names no ID: {destination}"
                );
                if channel == THREAD_ID {
                    assert_eq!(
                        destination.matches('›').count(),
                        2,
                        "the card names the thread after the channel: {destination}"
                    );
                    assert!(destination.contains("Open talk"), "{destination}");
                } else {
                    assert_eq!(destination.matches('›').count(), 1, "{destination}");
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
            assert_eq!(reference["message_id"], message_id, "{name}");
            assert_eq!(reference["guild_id"], "100", "{name}");
            assert_eq!(reference["fail_if_not_exists"], true, "{name}");
            assert_eq!(
                body["allowed_mentions"],
                json!({"parse": [], "replied_user": false}),
                "{name}"
            );
            // The window of the automatic budget is not what this case is about.
            w.rig.time.0.fetch_add(10 * MINUTE, Ordering::SeqCst);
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
        VIEW | HISTORY | SEND | SEND_THREADS | MANAGE,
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
    access(w, VIEW | HISTORY | SEND | SEND_THREADS, json!([granted]), 1).await;
    assert_eq!(delete(w, &thread).await, "deleted");

    // Neither the role nor the channel gives it.
    let w = ready(false, false, Rules::default()).await;
    let (w, thread) = (&w.w, w.plain.clone());
    access(w, VIEW | HISTORY | SEND | SEND_THREADS, json!([]), 2).await;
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

/// A second followed thread of the parent, with one message of an ordinary member in it.
async fn second_thread(w: &World) -> String {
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
    thread_message_ref(&read, "SECOND-THREAD")
}

// Given: a followed thread where the bot may post in the parent (`SEND_MESSAGES`) but not in
//        threads (`SEND_MESSAGES_IN_THREADS`), then where an overwrite of the parent takes the
//        latter away, and where an overwrite of the parent gives it
// When: the agent replies into the thread and into the parent, automatic or by an approval
// Then: without the permission nothing is asked of the owner, reserved or sent for the thread
//       (and a confirmation that waited is not sent once the permission is gone), the parent is
//       not stopped by it and no stop of the replies is written; with it granted by the overwrite,
//       the reply goes out once
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_into_a_thread_needs_the_permission_to_post_in_threads_and_stops_nothing_else() {
    let ready = ready(true, true, Rules::default()).await;
    let w = &ready.w;
    let nothing_recorded = |w: &World| {
        assert_eq!(
            w.rig.count("SELECT COUNT(*) FROM discord_reply_attempts"),
            0
        );
        assert_eq!(w.rig.count("SELECT COUNT(*) FROM discord_reply_pause"), 0);
    };

    access(w, VIEW | HISTORY | SEND | MANAGE, json!([]), 3).await;
    assert_eq!(status_of(reply(w, &ready.plain).await), "unavailable");
    assert_eq!(status_of(reply(w, &ready.mention).await), "unavailable");
    assert!(pending(w).is_empty());
    assert!(calls(w, "POST").await.is_empty());
    nothing_recorded(w);

    let deny = overwrite("100", 0, 0, SEND_THREADS);
    access(
        w,
        VIEW | HISTORY | SEND | SEND_THREADS | MANAGE,
        json!([deny]),
        2,
    )
    .await;
    assert_eq!(status_of(reply(w, &ready.plain).await), "unavailable");
    assert!(calls(w, "POST").await.is_empty());
    nothing_recorded(w);

    let grant = overwrite("100", 0, SEND_THREADS, 0);
    access(w, VIEW | HISTORY | SEND | MANAGE, json!([grant]), 1).await;
    assert_eq!(status_of(reply(w, &ready.plain).await), "sent");
    let posts = calls(w, "POST").await;
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].0, "/api/v10/channels/700901/messages");
    assert_eq!(reference_of(&posts[0].1)["message_id"], "700902");

    // The parent is judged by its own permission and is not stopped by a thread's.
    let parent_only = ready_parent_only(false).await;
    let w = &parent_only.w;
    access(w, VIEW | HISTORY | SEND | MANAGE, json!([]), 3).await;
    assert_eq!(status_of(reply(w, &parent_only.parent).await), "sent");
    assert_eq!(status_of(reply(w, &parent_only.plain).await), "unavailable");
    assert_eq!(calls(w, "POST").await.len(), 1);

    // A confirmation that waited is looked at again once the owner approves it.
    let waiting = ready_parent_only(true).await;
    let w = &waiting.w;
    assert_eq!(
        status_of(reply(w, &waiting.plain).await),
        "awaiting_confirmation"
    );
    assert_eq!(pending(w).len(), 1);
    access(w, VIEW | HISTORY | SEND | MANAGE, json!([]), 3).await;
    assert_eq!(
        decide(w, ApprovalDecision::Approve).await,
        Some(ReplyStatus::Unavailable)
    );
    assert!(calls(w, "POST").await.is_empty());
    nothing_recorded(w);
    // Nothing was stopped: with the permission back, the same message is asked about again.
    access(
        w,
        VIEW | HISTORY | SEND | SEND_THREADS | MANAGE,
        json!([]),
        2,
    )
    .await;
    assert_eq!(
        status_of(reply(w, &waiting.plain).await),
        "awaiting_confirmation"
    );
    assert_eq!(
        decide(w, ApprovalDecision::Approve).await,
        Some(ReplyStatus::Sent)
    );
    assert_eq!(calls(w, "POST").await.len(), 1);
}

/// The same world with the thread's own automatic replies off when `ask` is true.
async fn ready_parent_only(ask: bool) -> Ready {
    ready(true, !ask, Rules::default()).await
}

// Given: a followed thread that Discord has archived (the next post would unarchive it), and a
//        sibling thread that is not archived
// When: the agent replies by an existing reference, automatically or after the owner approved a
//       confirmation that was shown before the archiving, reads the thread, and deletes in it
// Then: no reply is shown to the owner, reserved or sent for the archived thread (POST zero, also
//       for the approval), the sibling and the parent go on, the archived thread can still be read
//       and its message deleted (a deletion does not unarchive), and once it is open again the
//       same reply is sent
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_never_unarchives_a_thread_while_reading_and_deleting_are_judged_apart() {
    let ready = ready(true, true, Rules::default()).await;
    let w = &ready.w;
    let caller = w.rig.caller();
    let sibling = second_thread(w).await;

    w.archive(THREAD_ID, true);
    assert_eq!(status_of(reply(w, &ready.plain).await), "unavailable");
    assert!(pending(w).is_empty());
    assert!(calls(w, "POST").await.is_empty());
    assert_eq!(
        w.rig.count("SELECT COUNT(*) FROM discord_reply_attempts"),
        0
    );
    assert_eq!(w.rig.count("SELECT COUNT(*) FROM discord_reply_pause"), 0);
    assert_eq!(status_of(reply(w, &sibling).await), "sent");
    assert_eq!(status_of(reply(w, &ready.parent).await), "sent");
    let posts = calls(w, "POST").await;
    assert_eq!(
        posts.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(),
        [
            "/api/v10/channels/700950/messages",
            "/api/v10/channels/200/messages"
        ]
    );
    let read = json_of(
        w.rig
            .host
            .read_thread_messages(&caller, &ready.thread_ref, None, None)
            .await,
    );
    assert!(read.to_string().contains("THREAD-PLAIN"));
    assert_eq!(delete(w, &ready.mention).await, "deleted");
    assert_eq!(
        calls(w, "DELETE").await[0].0,
        "/api/v10/channels/700901/messages/700903"
    );

    w.rig.time.0.fetch_add(10 * MINUTE, Ordering::SeqCst);
    w.archive(THREAD_ID, false);
    assert_eq!(status_of(reply(w, &ready.plain).await), "sent");
    assert_eq!(calls(w, "POST").await.len(), 3);

    // A confirmation shown while the thread was open is not sent once it is archived.
    let waiting = super::writes::ready(true, false, Rules::default()).await;
    let w = &waiting.w;
    assert_eq!(
        status_of(reply(w, &waiting.plain).await),
        "awaiting_confirmation"
    );
    w.archive(THREAD_ID, true);
    assert_eq!(
        decide(w, ApprovalDecision::Approve).await,
        Some(ReplyStatus::Unavailable)
    );
    assert!(calls(w, "POST").await.is_empty());
    assert_eq!(
        w.rig.count("SELECT COUNT(*) FROM discord_reply_attempts"),
        0
    );
    assert!(pending(w).is_empty());
}

// Given: a deletion of a parent's message whose look at the message is held in flight by Discord
// When: the owner saves a policy that blocks the author while it is held, and then Discord answers
// Then: the deletion rested on a policy that is gone: nothing is reserved and no DELETE leaves
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_policy_saved_while_the_permission_is_looked_up_deletes_nothing() {
    let ready = ready(true, true, Rules::default()).await;
    let w = &ready.w;
    let (host, caller, target) = (w.rig.host.clone(), w.rig.caller(), ready.parent.clone());
    w.rig.hold.armed.store(true, Ordering::SeqCst);
    let task = tokio::spawn(async move { status_of(host.delete_message(&caller, target).await) });
    w.rig.entered.lock().await.recv().await.unwrap();
    w.configure(&[(
        "200",
        "100",
        Rules {
            users: vec![("6", DiscordVisibility::Blocked, None)],
            roles: vec![],
        },
    )]);
    w.rig.release.send(()).unwrap();
    assert_eq!(task.await.unwrap(), "unavailable");
    assert!(calls(w, "DELETE").await.is_empty());
    assert_eq!(
        w.rig.count("SELECT COUNT(*) FROM discord_delete_attempts"),
        0
    );
}

// Given: a DELETE that went out while the ledger could write neither its result nor the stop
// When: the core's connection is made again (a new host over the same ledger, the same core), the
//       clock has gone past the window, the ledger is writable again, and then the owner lifts the
//       stop
// Then: before the lifting no DELETE leaves, whatever the message and the time (the open
//       reservation is of unknown outcome and stops the bot in its parent); after it the message
//       that may have been deleted is not deleted again, and another one is
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_the_ledger_could_not_record_stops_deletions_after_a_reconnection_too() {
    let ready = ready(true, true, Rules::default()).await;
    let w = &ready.w;
    w.rig.channel.0.lock().unwrap().push((1003, "6".into()));
    w.tick().await;
    let discord_config = {
        let mut discord = DiscordConfig::default();
        for live in w.rig.host.live() {
            discord
                .bindings
                .insert(live.resolved.name.clone(), live.binding.clone());
        }
        discord
    };
    let ledger = rusqlite::Connection::open(w.rig.dir.path().join("host.db")).unwrap();
    ledger
        .execute_batch(
            "CREATE TRIGGER no_result BEFORE UPDATE ON discord_delete_attempts
               BEGIN SELECT RAISE(ABORT, 'unwritable'); END;
             CREATE TRIGGER no_stop BEFORE INSERT ON discord_delete_pause
               BEGIN SELECT RAISE(ABORT, 'unwritable'); END;",
        )
        .unwrap();

    assert_eq!(delete(w, &ready.parent).await, "deleted");
    assert_eq!(calls(w, "DELETE").await.len(), 1);
    assert_eq!(
        w.rig
            .count("SELECT COUNT(*) FROM discord_delete_attempts WHERE state='reserved'"),
        1
    );
    assert_eq!(
        w.rig.count("SELECT COUNT(*) FROM discord_delete_pause"),
        0,
        "neither the result nor the stop could be written"
    );
    assert_eq!(
        delete(w, &ready.plain).await,
        "paused",
        "this connection stops"
    );

    w.rig.host.shutdown().await;
    let host = super::status_cases::restarted_host(&w.rig);
    host.override_config(Some(discord_config));
    host.tick().await;
    let caller = w.rig.caller();
    let read = json_of(host.read(&caller, None, None).await);
    let (taken, other) = (ref_of(&read, "1001"), ref_of(&read, "1003"));
    let delete_again = |message: String| {
        let (host, caller) = (host.clone(), caller.clone());
        async move { status_of(host.delete_message(&caller, message).await) }
    };
    for (message, at) in [(&other, 0), (&other, 10 * MINUTE), (&taken, 20 * MINUTE)] {
        w.rig.time.0.fetch_add(at, Ordering::SeqCst);
        assert_ne!(
            delete_again(message.clone()).await,
            "deleted",
            "the connection that did not make the reservation does not know it failed"
        );
    }
    assert_eq!(calls(w, "DELETE").await.len(), 1, "no further DELETE");

    ledger
        .execute_batch("DROP TRIGGER no_result; DROP TRIGGER no_stop;")
        .unwrap();
    w.rig.time.0.fetch_add(MINUTE, Ordering::SeqCst);
    assert_eq!(delete_again(other.clone()).await, "paused");
    assert_eq!(
        w.rig.count("SELECT COUNT(*) FROM discord_delete_pause"),
        1,
        "the ledger, writable again, keeps the stop"
    );
    assert_eq!(calls(w, "DELETE").await.len(), 1);

    let owner = Provenance::human(Surface::Desktop, ClientId::new("owner-client").unwrap());
    assert!(host.reenable_deletes(&id("200"), &owner).unwrap());
    assert_eq!(
        delete_again(taken).await,
        "unavailable",
        "what may have been deleted stays taken"
    );
    assert_eq!(delete_again(other).await, "deleted");
    assert_eq!(calls(w, "DELETE").await.len(), 2);
    host.shutdown().await;
}

// Given: a followed thread whose POST Discord refuses with 403 (locked, or permissions that differ
//        from what the parent's overwrites say), and a parent and a sibling thread
// When: the agent replies into the thread, then into the parent and the sibling
// Then: the thread's reply is not delivered and not sent again, and nothing else is stopped: no
//       stop of replies is written and the others go out; a 403 for the parent still stops it
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_for_one_thread_stops_neither_the_parent_nor_another_thread() {
    let ready = ready(true, true, Rules::default()).await;
    let w = &ready.w;
    let sibling = second_thread(w).await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/api/v10/channels/700901/messages$"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({"code": 50013})))
        .with_priority(1)
        .mount(&w.rig.server)
        .await;
    assert_eq!(status_of(reply(w, &ready.plain).await), "unavailable");
    assert_eq!(w.rig.count("SELECT COUNT(*) FROM discord_reply_pause"), 0);
    assert_eq!(status_of(reply(w, &sibling).await), "sent");
    assert_eq!(status_of(reply(w, &ready.parent).await), "sent");
    let posts = calls(w, "POST").await;
    assert_eq!(
        posts.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(),
        [
            "/api/v10/channels/700901/messages",
            "/api/v10/channels/700950/messages",
            "/api/v10/channels/200/messages",
        ]
    );

    Mock::given(method("POST"))
        .and(path_regex(r"^/api/v10/channels/200/messages$"))
        .respond_with(ResponseTemplate::new(403))
        .with_priority(1)
        .mount(&w.rig.server)
        .await;
    w.rig.time.0.fetch_add(10 * MINUTE, Ordering::SeqCst);
    assert_eq!(status_of(reply(w, &ready.parent_plain).await), "paused");
    assert_eq!(w.rig.count("SELECT COUNT(*) FROM discord_reply_pause"), 1);
}

// Given: deletions stopped after an unknown outcome in the parent channel of the project's binding
// When: the settings area's owner path (`StatusSource::resume_writes`) names another project, a
//       channel the binding does not hold, a scope with nothing stopped, and then the stopped scope
// Then: the first two are refused and lift nothing, the third says nothing was stopped, and the
//       stopped one is lifted (deletions go on, the message of unknown outcome stays taken)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_lifts_a_stop_of_the_projects_own_channel_through_the_status_source() {
    use crate::discord::StatusSource;
    use workbench_protocol::namespaces::settings::DiscordWriteScope;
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
    w.rig.time.0.fetch_add(10 * MINUTE, Ordering::SeqCst);
    assert_eq!(delete(w, &ready.mention).await, "paused");
    let host = &w.rig.host;
    let project = workbench_protocol::ids::ProjectId::new("p1").unwrap();
    let other = workbench_protocol::ids::ProjectId::new("p2").unwrap();
    assert!(
        host.resume_writes(&other, "200", DiscordWriteScope::Deletes)
            .is_err()
    );
    assert!(
        host.resume_writes(&project, "999", DiscordWriteScope::Deletes)
            .is_err()
    );
    assert_eq!(
        delete(w, &ready.mention).await,
        "paused",
        "nothing was lifted"
    );
    assert_eq!(
        host.resume_writes(&project, "200", DiscordWriteScope::Roles),
        Ok(false),
        "no role is chosen for the guild, so no role stop is held"
    );
    assert_eq!(delete(w, &ready.mention).await, "paused");
    assert_eq!(
        host.resume_writes(&project, "200", DiscordWriteScope::Deletes),
        Ok(true)
    );
    assert_eq!(delete(w, &ready.plain).await, "unavailable");
    assert_eq!(delete(w, &ready.mention).await, "deleted");
}

// Given: a followed thread whose guild and parent channel have names, and a place without
//        automatic replies
// When: the agent reads, subscribes and asks to reply, and the owner's screen asks for the hints
//       and reads the confirmation
// Then: the names are on the owner's screen only: the card says the guild, the channel and the
//       thread by name and no ID, the hints name the guild and the channel, and neither a notice
//       nor an answer to the agent contains either name
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_names_of_the_places_reach_the_owners_screen_and_never_the_agent() {
    use crate::discord::status::StatusSource;
    let ready = ready(false, false, Rules::default()).await;
    let w = &ready.w;
    let mut seen = vec![format!("{:?}", w.notices())];
    let caller = w.rig.caller();
    seen.push(json_of(w.rig.host.read_sources(&caller).await).to_string());
    seen.push(json_of(w.rig.host.read(&caller, None, None).await).to_string());
    seen.push(json_of(w.rig.host.read_overview(&caller, &ready.thread_ref).await).to_string());
    assert_eq!(
        status_of(reply(w, &ready.plain).await),
        "awaiting_confirmation"
    );
    let card = pending(w).remove(0);
    assert_eq!(card.summary, "Discord reply");
    assert_eq!(
        card_input(w)["destination"],
        "Sentinel Guild › sentinel-channel › Open talk"
    );
    // What the list of approvals shows to whoever asks (it is not read with the owner's
    // provenance) holds none of the names.
    seen.push(format!("{:?}", pending(w)));
    seen.push(format!("{:?}", w.notices()));
    for text in &seen {
        let lower = text.to_lowercase();
        assert!(
            !lower.contains("sentinel guild")
                && !lower.contains("sentinel-channel")
                && !lower.contains("sentinel alice"),
            "a name reached the agent: {text}"
        );
    }
    let root = w.rig.host.live()[0].binding.project_root.clone();
    let hints = w.rig.host.guild_hints(&root);
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].guild_id, "100");
    assert_eq!(hints[0].guild_name.as_deref(), Some("Sentinel Guild"));
    assert_eq!(
        hints[0].channels[0].name.as_deref(),
        Some("sentinel-channel")
    );
    assert!(!hints[0].shared);
    assert_eq!(
        decide(w, ApprovalDecision::Deny).await,
        None,
        "denied: nothing is sent"
    );
}

// Given: the owner's guild is also the guild of another project's binding
// When: the owner's screen asks for the hints
// Then: the guild is marked shared, and the other project's channel is not listed under it
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guild_another_project_uses_is_marked_shared_without_naming_its_channels() {
    use crate::discord::status::StatusSource;
    let ready = ready(true, true, Rules::default()).await;
    let w = &ready.w;
    let mut discord = DiscordConfig::default();
    let live = w.rig.host.live().remove(0);
    let own = live.binding.clone();
    discord.bindings.insert("main:100:200".into(), own.clone());
    let mut other = own.clone();
    other.project_root = std::path::PathBuf::from("/somewhere/else");
    other.channel_id = id("201");
    discord.bindings.insert("other:100:201".into(), other);
    w.rig.host.override_config(Some(discord));
    let hints = w.rig.host.guild_hints(&own.project_root);
    assert_eq!(hints.len(), 1);
    assert!(hints[0].shared);
    assert_eq!(hints[0].channels.len(), 1);
    assert_eq!(hints[0].channels[0].channel_id, "200");
}

// Given: a followed thread that was renamed on Discord after it was read, and a place without
//        automatic replies
// When: the agent asks to reply to one message of it
// Then: the owner's card says the present title, whom the reply answers by name, and the whole
//       text to be sent, and nothing the answered message says; none of the names is in the list of
//       approvals, and the reply goes to the same thread and message as before the rename
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_card_names_the_message_and_the_present_title_of_the_thread() {
    let ready = ready(false, false, Rules::default()).await;
    let w = &ready.w;
    w.rename(THREAD_ID, "Renamed talk");
    assert_eq!(
        status_of(reply(w, &ready.plain).await),
        "awaiting_confirmation"
    );
    let input = card_input(w);
    assert_eq!(
        input["destination"],
        "Sentinel Guild › sentinel-channel › Renamed talk"
    );
    assert_eq!(input["replying_to"], "to Sentinel Alice");
    assert_eq!(input["text"], REPLY, "the whole text to be sent");
    let shown = input.to_string();
    assert!(
        !shown.contains("THREAD-PLAIN"),
        "the text of the message answered is not in the input: {shown}"
    );
    let listed = format!("{:?}", pending(w)).to_lowercase();
    assert!(
        !listed.contains("renamed talk")
            && !listed.contains("sentinel alice")
            && !listed.contains("thread-plain"),
        "the list of approvals names nothing: {listed}"
    );
    assert_eq!(
        decide(w, ApprovalDecision::Approve).await,
        Some(ReplyStatus::Sent)
    );
    let posts = calls(w, "POST").await;
    let (url, body) = posts.last().unwrap();
    assert_eq!(url, &format!("/api/v10/channels/{THREAD_ID}/messages"));
    let reference = reference_of(body);
    assert_eq!(reference["channel_id"], THREAD_ID);
    assert_eq!(reference["message_id"], "700902");
}

// Given: a guild the core has seen the roles of, a notice that is not adopted yet, and the owner's
//        rules edited in the configuration file before the next tick
// When: the owner's screen asks for the hints (opening the settings), and then the host ticks
// Then: the hints hold the roles last seen and the names, reading them changes neither the ledger of
//       generations and policies nor the notices, and the tick that follows is what records the
//       change
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_the_settings_reads_the_hints_and_records_nothing() {
    use crate::discord::status::StatusSource;
    let ready = ready(true, true, Rules::default()).await;
    let w = &ready.w;
    let own = w.rig.host.live().remove(0).binding;
    w.rig.host.name_book().record_connection(
        &own.guild_id,
        &own.channel_id,
        &crate::discord::adapter::Observed {
            guild_name: Some("Sentinel Guild".into()),
            channel_name: None,
            roles: vec![crate::discord::adapter::ObservedRole {
                id: id("901"),
                name: "Banned".into(),
                color: 0,
                powerful: false,
            }],
        },
    );
    w.say(THREAD_ID, 700_950, "6", "THREAD-LATER", json!({}));
    let ledger = w.rig.config_dir().join("discord-epochs.json");
    let recorded = std::fs::read(&ledger).unwrap();
    let pending = || {
        w.rig
            .count("SELECT COUNT(*) FROM discord_notices WHERE state='pending'")
    };
    let waiting = pending();
    assert!(waiting > 0, "a notice that is not adopted yet");

    let mut edited = own.clone();
    edited.users.insert(
        id("6"),
        config::DiscordRule {
            visibility: DiscordVisibility::Ignore,
            standing: None,
            note: None,
        },
    );
    let mut discord = DiscordConfig::default();
    discord.bindings.insert("main:100:200".into(), edited);
    w.rig.host.override_config(Some(discord));

    let hints = w.rig.host.guild_hints(&own.project_root);
    assert_eq!(hints[0].guild_name.as_deref(), Some("Sentinel Guild"));
    assert!(
        hints[0].roles.iter().any(|role| role.name == "Banned"),
        "{:?}",
        hints[0].roles
    );
    assert_eq!(
        std::fs::read(&ledger).unwrap(),
        recorded,
        "the settings were read; the ledger was not written"
    );
    assert_eq!(
        pending(),
        waiting,
        "no notice was made obsolete by reading the settings"
    );

    w.tick().await;
    assert_ne!(
        std::fs::read(&ledger).unwrap(),
        recorded,
        "the tick records the edit"
    );
    assert_eq!(
        pending(),
        0,
        "and it is the tick that retires what the edit changed"
    );
}
