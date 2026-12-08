//! DC-4(c) through the host: the reply ledger of the build before the deletion ledger (schema 108)
//! keeps acting as a reservation, a single send and a stop when this build's host opens that
//! database and a reply is asked for through the real entry. What the ledger refuses reaches
//! Discord as zero POSTs; the controls that it allows reach it once.

use std::sync::atomic::Ordering;

use runtime::discord_tools::DiscordToolSink;
use serde_json::Value;

use super::{Rig, json_of, ref_of, status_of};

const REPLY: &str = "Thanks, we are looking into it.";
const SEC: i64 = 1_000;
const MINUTE: i64 = 60 * SEC;
/// The rig's fake clock starts here.
const NOW: i64 = 1_000_000;

fn row(target: u32, mode: &str, state: &str, at: i64) -> String {
    let settled = if state == "reserved" {
        String::new()
    } else {
        format!("{at}")
    };
    if state == "reserved" {
        format!(
            "INSERT INTO discord_reply_attempts(bot_user_id,channel_id,generation,policy,target_message_id,digest,mode,core_epoch,reserved_at)
               VALUES ('300','200',1,1,'{target}','old-digest','{mode}','core-that-died',{at});"
        )
    } else {
        format!(
            "INSERT INTO discord_reply_attempts(bot_user_id,channel_id,generation,policy,target_message_id,digest,mode,state,core_epoch,reserved_at,settled_at)
               VALUES ('300','200',1,1,'{target}','old-digest','{mode}','{state}','core-before',{at},{settled});"
        )
    }
}

/// The messages 1001 to 1004 of owners of the channel, read through the tool: the references.
async fn refs(rig: &Rig) -> Vec<String> {
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    for id in 1001..=1004 {
        rig.channel.0.lock().unwrap().push((id, "42".into()));
    }
    rig.host.tick().await;
    let caller = rig.caller();
    let read = json_of(rig.host.read(&caller, None, None).await);
    (1001..=1004)
        .map(|id| ref_of(&read, &id.to_string()))
        .collect()
}

async fn reply(rig: &Rig, message_ref: &str) -> String {
    status_of(
        rig.host
            .reply(&rig.caller(), message_ref.to_owned(), REPLY.into())
            .await,
    )
}

fn targets(posts: &[Value]) -> Vec<&str> {
    posts
        .iter()
        .map(|post| post["message_reference"]["message_id"].as_str().unwrap())
        .collect()
}

// Given: a database of the earlier build with a message answered once, one of unknown outcome, one
//        that was never delivered, and a stop of another channel of the same bot
// When: this build's host replies to each of the messages
// Then: the answered message and the unknown one are not answered again (no POST), the one that
//       was never delivered is answered once, and the stop of the other channel stops nothing here
#[tokio::test]
async fn a_message_answered_before_the_upgrade_is_not_answered_again_and_an_undelivered_one_is() {
    let rows = [
        row(1001, "auto", "sent", 1),
        row(1002, "confirmed", "unknown", 1),
        row(1003, "auto", "not_delivered", 1),
        "INSERT INTO discord_reply_pause(bot_user_id,channel_id,reason,paused_at) VALUES ('300','220','forbidden',1);"
            .to_owned(),
    ]
    .join("\n");
    let rig = Rig::with_earlier_ledger(true, &rows).await;
    let refs = refs(&rig).await;

    assert_eq!(reply(&rig, &refs[0]).await, "unavailable");
    assert_eq!(reply(&rig, &refs[1]).await, "unavailable");
    assert!(rig.posts().await.is_empty(), "nothing went out for the two");
    assert_eq!(reply(&rig, &refs[2]).await, "sent");
    let posts = rig.posts().await;
    assert_eq!(targets(&posts), ["1003"], "the control went out once");
    assert_eq!(reply(&rig, &refs[2]).await, "unavailable", "and once only");
    assert_eq!(rig.posts().await.len(), 1);
}

// Given: a database of the earlier build with a stop of this channel, or with a reservation that a
//        core left and never settled
// When: this build's host replies
// Then: both stop the replies (no POST) and stay stopped until the owner
//       lifts the stop; after that the reservation's own message stays answered and another one is
//       answered once
#[tokio::test]
async fn a_stop_and_a_reservation_of_the_earlier_build_stop_the_replies_until_the_owner_lifts_them()
{
    let stop = "INSERT INTO discord_reply_pause(bot_user_id,channel_id,reason,paused_at) VALUES ('300','200','forbidden',1);";
    for (rows, first_stays_answered) in [
        (stop.to_owned(), false),
        (row(1001, "auto", "reserved", 1), true),
    ] {
        let rig = Rig::with_earlier_ledger(true, &rows).await;
        let refs = refs(&rig).await;
        for message in &refs {
            assert_eq!(reply(&rig, message).await, "paused");
        }
        assert!(rig.posts().await.is_empty());
        assert_eq!(
            rig.count("SELECT COUNT(*) FROM discord_reply_attempts WHERE state='reserved'"),
            0,
            "nothing is left reserved by the refused ones"
        );

        rig.write_config(true, false);
        let off = super::super::host::effective_before(&rig.config_dir()).unwrap();
        rig.write_config(true, true);
        rig.host.owner_saved(&off);
        assert_eq!(reply(&rig, &refs[1]).await, "sent");
        assert_eq!(targets(&rig.posts().await), ["1002"]);
        if first_stays_answered {
            assert_eq!(
                reply(&rig, &refs[0]).await,
                "unavailable",
                "the reserved message may have been answered"
            );
            assert_eq!(rig.posts().await.len(), 1);
        }
    }
}

// Given: a database of the earlier build with three automatic attempts inside the window
// When: this build's host replies to a fourth message, and the window has passed
// Then: the budget counts the old attempts: the fourth is paused with no POST, and it goes out
//       once the first of them is older than ten minutes
#[tokio::test]
async fn the_automatic_attempts_of_the_earlier_build_count_against_the_window() {
    let rows = [
        row(2001, "auto", "sent", NOW - 5 * SEC),
        row(2002, "auto", "not_delivered", NOW - 4 * SEC),
        row(2003, "auto", "sent", NOW - 3 * SEC),
    ]
    .join("\n");
    let rig = Rig::with_earlier_ledger(true, &rows).await;
    let refs = refs(&rig).await;
    assert_eq!(reply(&rig, &refs[0]).await, "paused");
    assert!(rig.posts().await.is_empty());
    rig.time.0.fetch_add(10 * MINUTE, Ordering::SeqCst);
    assert_eq!(reply(&rig, &refs[0]).await, "sent");
    assert_eq!(targets(&rig.posts().await), ["1001"]);
}
