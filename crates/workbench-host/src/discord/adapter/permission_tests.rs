//! Discord's permission algorithm for the bits a write needs: several roles with deny and allow,
//! the `@everyone` overwrite, a member overwrite and an overwrite of a role the bot does not have.

use serde_json::json;

use super::{
    DiscordId, PERMISSION_MANAGE_MESSAGES, PERMISSION_READ_MESSAGE_HISTORY,
    PERMISSION_SEND_MESSAGES_IN_THREADS, PERMISSION_VIEW_CHANNEL, RawGuild, RawOverwrite,
    effective_permissions,
};

const SEND_THREADS: u64 = PERMISSION_SEND_MESSAGES_IN_THREADS;
const BASE: u64 = PERMISSION_VIEW_CHANNEL | PERMISSION_READ_MESSAGE_HISTORY;

fn id(text: &str) -> DiscordId {
    DiscordId::try_from(text).unwrap()
}

fn guild(role_a: u64, role_b: u64) -> RawGuild {
    serde_json::from_value(json!({
        "owner_id": "1",
        "roles": [
            {"id": "100", "permissions": BASE.to_string()},
            {"id": "11", "permissions": role_a.to_string()},
            {"id": "12", "permissions": role_b.to_string()},
        ],
    }))
    .unwrap()
}

fn overwrites(list: &[(&str, u64, u64, u64)]) -> Vec<RawOverwrite> {
    list.iter()
        .map(|(target, kind, allow, deny)| {
            serde_json::from_value(json!({
                "id": target, "type": kind,
                "allow": allow.to_string(), "deny": deny.to_string(),
            }))
            .unwrap()
        })
        .collect()
}

fn bits(guild: &RawGuild, list: &[(&str, u64, u64, u64)]) -> u64 {
    effective_permissions(
        &id("100"),
        &id("300"),
        guild,
        &[id("11"), id("12")],
        &overwrites(list),
    )
    .unwrap()
}

fn has(bits: u64, wanted: u64) -> bool {
    bits & wanted == wanted
}

// Given: a bot with two roles, one of which gives the permission to post in threads
// When: the parent's overwrites deny it to one role, allow it to the other, deny it to @everyone
//       and give or take it by a member overwrite
// Then: the permission follows Discord's order: @everyone's overwrite, then the roles' denies and
//       allows together (an allow wins), then the member's; an overwrite of a role the bot lacks
//       changes nothing, and `MANAGE_MESSAGES` is not implied by it
#[test]
fn roles_and_member_overwrites_decide_the_permission_to_post_in_threads_in_discords_order() {
    let g = guild(SEND_THREADS, 0);
    assert!(has(bits(&g, &[]), SEND_THREADS));
    assert!(!has(bits(&g, &[]), PERMISSION_MANAGE_MESSAGES));
    assert!(!has(bits(&g, &[("11", 0, 0, SEND_THREADS)]), SEND_THREADS));
    assert!(has(
        bits(
            &g,
            &[("11", 0, 0, SEND_THREADS), ("12", 0, SEND_THREADS, 0)]
        ),
        SEND_THREADS
    ));
    assert!(has(
        bits(
            &g,
            &[("100", 0, 0, SEND_THREADS), ("12", 0, SEND_THREADS, 0)]
        ),
        SEND_THREADS
    ));
    assert!(!has(bits(&g, &[("100", 0, 0, SEND_THREADS)]), SEND_THREADS));
    assert!(has(
        bits(
            &g,
            &[("11", 0, 0, SEND_THREADS), ("300", 1, SEND_THREADS, 0)]
        ),
        SEND_THREADS
    ));
    assert!(!has(
        bits(
            &g,
            &[("12", 0, SEND_THREADS, 0), ("300", 1, 0, SEND_THREADS)]
        ),
        SEND_THREADS
    ));
    assert!(has(bits(&g, &[("13", 0, 0, SEND_THREADS)]), SEND_THREADS));
    assert!(has(bits(&g, &[("301", 1, 0, SEND_THREADS)]), SEND_THREADS));

    let without = guild(0, 0);
    assert!(!has(bits(&without, &[]), SEND_THREADS));
    assert!(has(
        bits(&without, &[("12", 0, SEND_THREADS, 0)]),
        SEND_THREADS
    ));
    assert!(has(
        bits(&without, &[("100", 0, SEND_THREADS, 0)]),
        SEND_THREADS
    ));
    assert!(!has(
        bits(
            &without,
            &[("12", 0, SEND_THREADS, 0), ("300", 1, 0, SEND_THREADS)]
        ),
        SEND_THREADS
    ));
    // The overwrite of another member is not the bot's.
    assert!(!has(
        bits(&without, &[("301", 1, SEND_THREADS, 0)]),
        SEND_THREADS
    ));
}
