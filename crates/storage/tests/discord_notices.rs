use storage::discord_notice::*;
use storage::thread_index::*;
use storage::{Storage, StorageConfig, StorageError, StorageHandle};

const CHANNEL: &str = "200";
const THREAD: &str = "thread-intake";
/// A ledger that has issued every generation the tests use.
const TOP: u64 = 100;

struct Db {
    _dir: tempfile::TempDir,
    config: StorageConfig,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("discord.db"),
            ..Default::default()
        };
        Self { _dir: dir, config }
    }
    fn open(&self) -> Storage {
        Storage::open(self.config.clone()).unwrap()
    }
    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.config.db_path).unwrap()
    }
    fn count(&self, sql: &str) -> i64 {
        self.sql().query_row(sql, [], |r| r.get(0)).unwrap()
    }
}

fn input(id: &str) -> DiscordNoticeInput {
    DiscordNoticeInput {
        message_id: id.into(),
        author: Some("5".into()),
        standing: DiscordNoticeStanding::General,
        direct_mention: false,
    }
}

fn commit(
    generation: u64,
    policy: u64,
    ids: &[&str],
    progress: DiscordPageProgress,
) -> DiscordPageCommit {
    DiscordPageCommit {
        channel_id: CHANNEL.into(),
        destination_thread_id: THREAD.into(),
        generation,
        policy,
        notices: ids.iter().map(|id| input(id)).collect(),
        progress,
        undecided: false,
    }
}

fn baseline(h: &StorageHandle, generation: u64, latest: Option<&str>) {
    h.commit_discord_page(commit(
        generation,
        1,
        &[],
        DiscordPageProgress::Baseline {
            latest: latest.map(String::from),
            recovered_floor: 0,
        },
    ))
    .unwrap();
}

fn complete(upper: &str) -> DiscordPageProgress {
    DiscordPageProgress::Complete {
        upper: upper.into(),
    }
}

fn current(generation: u64, policy: u64) -> Vec<DiscordSourceEpoch> {
    vec![DiscordSourceEpoch {
        channel_id: CHANNEL.into(),
        generation,
        policy,
    }]
}

fn pending(h: &StorageHandle, generation: u64, policy: u64) -> Vec<DiscordNotice> {
    h.pending_discord_notices(THREAD.into(), current(generation, policy), 100)
        .unwrap()
        .notices
}

fn claim(notices: Vec<DiscordNotice>) -> DiscordNoticeClaim {
    DiscordNoticeClaim {
        run_id: "run-1".into(),
        destination_thread_id: THREAD.into(),
        notices,
    }
}

fn write(expected: Option<u64>, claim: &DiscordNoticeClaim) -> SnapshotWrite {
    SnapshotWrite {
        record: storage::RunContextRecord {
            run_id: claim.run_id.clone(),
            role: "Orchestrator".into(),
            name: "intake".into(),
            parent_run_id: None,
            config_json: serde_json::json!({"thread_id":THREAD}).to_string(),
            messages_json: r#"[{"role":"user","content":[{"type":"text","text":"notice"}]}]"#
                .into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Checkpoint".into(),
            restorable: false,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        },
        expected_snapshot_revision: expected,
        binding: None,
        status: ProvenanceStatus::Verified {
            evidence: ProvenanceEvidence::CompletePositionMap,
        },
        map: ProvenanceMap {
            version: PROVENANCE_FORMAT_VERSION,
            raw_message_count: 1,
            checkpoint_count: 0,
            messages: vec![MessageProvenance {
                raw_index: 0,
                ordinal: 0,
                blocks: vec![BlockProvenance {
                    block_index: 0,
                    origin: BlockOrigin::DiscordNotice {
                        notification_ids: claim
                            .notices
                            .iter()
                            .map(|n| n.notification_id.clone())
                            .collect(),
                    },
                    excluded_reason: Some(ExcludedReason::GeneratedBoundary),
                }],
            }],
        },
    }
}

#[test]
fn the_tables_have_no_column_that_could_hold_message_content() {
    let db = Db::new();
    let _storage = db.open();
    let columns = |table: &str| -> Vec<String> {
        let sql = db.sql();
        let mut statement = sql
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap();
        statement
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(
        columns("discord_notices"),
        [
            "notification_id",
            "channel_id",
            "generation",
            "policy",
            "message_id",
            "standing",
            "direct_mention",
            "destination_thread_id",
            "state",
            "receipt_prompt_id",
            // The only free texts of a notice are the title of a discovered thread and the one
            // role name of its creator (ADR 0049 §3); the rest are opaque IDs and references.
            "kind",
            "thread_id",
            "thread_title",
            "creator_role",
            "source_ref",
            "thread_ref",
            // The author's opaque user ID, so that a role change for that person can hold back what
            // they wrote (ADR 0049 §4). It is never delivered.
            "author_id"
        ]
    );
    assert_eq!(
        columns("discord_scan_state"),
        [
            "channel_id",
            "destination_thread_id",
            "generation",
            "policy",
            "initialized",
            "cursor_message_id",
            "scan_upper_message_id",
            "scan_before_message_id",
            "sync_incomplete",
            "floor_message_id",
            "retired_through",
            "thread_floor_ms"
        ]
    );
    assert_eq!(
        columns("discord_threads"),
        [
            "channel_id",
            "thread_id",
            "generation",
            "policy",
            "destination_thread_id",
            "state",
            "subscribed",
            "subscription",
            "cursor_message_id",
            // Who a thread comes from, as opaque user IDs (ADR 0049 §4).
            "creator_id",
            "starter_id"
        ]
    );
    assert_eq!(
        columns("discord_intake_attention"),
        ["destination_thread_id", "unattended_batches"]
    );
}

#[test]
fn a_baseline_on_an_empty_channel_is_told_apart_from_no_scan_and_nothing_before_it_notifies() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    assert_eq!(h.discord_scan_state(CHANNEL.into()).unwrap(), None);
    baseline(&h, 1, None);
    let state = h.discord_scan_state(CHANNEL.into()).unwrap().unwrap();
    assert!(state.initialized);
    assert_eq!(state.cursor, None);
    // A page before the baseline cannot exist: a sweep needs the baseline first, and a
    // second baseline does not move it.
    baseline(&h, 1, Some("500"));
    assert_eq!(
        h.discord_scan_state(CHANNEL.into())
            .unwrap()
            .unwrap()
            .cursor,
        None
    );
    assert!(pending(&h, 1, 1).is_empty());
    let uninitialized = DiscordPageCommit {
        channel_id: "201".into(),
        ..commit(1, 1, &["600"], complete("600"))
    };
    assert_eq!(
        h.commit_discord_page(uninitialized),
        Err(StorageError::LaneDeliveryConflict("not_initialized"))
    );
}

#[test]
fn a_sweep_keeps_its_position_per_page_and_the_cursor_moves_only_when_it_completes() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    baseline(&h, 1, Some("100"));
    // Newest page first. A crash after it leaves the notices and the position together.
    let first = h
        .commit_discord_page(commit(
            1,
            1,
            &["900", "800"],
            DiscordPageProgress::Continue {
                upper: "900".into(),
                before: "800".into(),
            },
        ))
        .unwrap();
    assert_eq!((first.inserted, first.duplicates), (2, 0));
    let state = h.discord_scan_state(CHANNEL.into()).unwrap().unwrap();
    assert_eq!(state.cursor.as_deref(), Some("100"));
    assert_eq!(state.scan_upper.as_deref(), Some("900"));
    assert_eq!(state.scan_before.as_deref(), Some("800"));
    // After a restart the same page can be committed again: nothing is doubled and
    // the sweep may not move backwards or change its upper bound.
    let replay = h
        .commit_discord_page(commit(
            1,
            1,
            &["900", "800"],
            DiscordPageProgress::Continue {
                upper: "900".into(),
                before: "800".into(),
            },
        ))
        .unwrap();
    assert_eq!((replay.inserted, replay.duplicates), (0, 2));
    assert_eq!(
        h.commit_discord_page(commit(
            1,
            1,
            &["950"],
            DiscordPageProgress::Continue {
                upper: "950".into(),
                before: "900".into()
            }
        )),
        Err(StorageError::LaneDeliveryConflict("sweep_mismatch"))
    );
    assert_eq!(
        h.commit_discord_page(commit(
            1,
            1,
            &[],
            DiscordPageProgress::Continue {
                upper: "900".into(),
                before: "850".into()
            }
        )),
        Err(StorageError::LaneDeliveryConflict("sweep_regressed"))
    );
    assert_eq!(
        h.commit_discord_page(commit(1, 1, &["901"], complete("900"))),
        Err(StorageError::LaneDeliveryConflict("message_above_sweep"))
    );
    h.commit_discord_page(commit(1, 1, &["700", "100"], complete("900")))
        .unwrap();
    let state = h.discord_scan_state(CHANNEL.into()).unwrap().unwrap();
    assert_eq!(state.cursor.as_deref(), Some("900"));
    assert_eq!((state.scan_upper, state.scan_before), (None, None));
    // The notice at the old cursor was not new, and the rest are ordered oldest first.
    let ids: Vec<_> = pending(&h, 1, 1)
        .into_iter()
        .map(|n| n.message_id)
        .collect();
    assert_eq!(ids, ["700", "800", "900"]);
    // A message at or below the cursor is never notified again, however it is offered.
    let late = h
        .commit_discord_page(commit(1, 1, &["850"], complete("900")))
        .unwrap();
    assert_eq!((late.inserted, late.duplicates), (0, 1));
}

#[test]
fn ids_compare_as_numbers_not_as_text() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    baseline(&h, 1, Some("99"));
    h.commit_discord_page(commit(1, 1, &["1000", "100"], complete("1000")))
        .unwrap();
    let ids: Vec<_> = pending(&h, 1, 1)
        .into_iter()
        .map(|n| n.message_id)
        .collect();
    assert_eq!(ids, ["100", "1000"]);
}

#[test]
fn a_new_connection_retires_what_was_pending_and_the_old_one_can_never_come_back() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    baseline(&h, 1, Some("100"));
    h.commit_discord_page(commit(1, 1, &["200"], complete("200")))
        .unwrap();
    assert_eq!(pending(&h, 1, 1).len(), 1);
    // Generation 2 (the destination changed): the pending notice is not carried over.
    let moved = DiscordPageCommit {
        destination_thread_id: "thread-other".into(),
        ..commit(
            2,
            2,
            &[],
            DiscordPageProgress::Baseline {
                latest: Some("300".into()),
                recovered_floor: 0,
            },
        )
    };
    let outcome = h.commit_discord_page(moved).unwrap();
    assert!(outcome.restarted);
    assert!(pending(&h, 1, 1).is_empty());
    assert_eq!(
        h.pending_discord_notices(
            "thread-other".into(),
            vec![DiscordSourceEpoch {
                channel_id: CHANNEL.into(),
                generation: 2,
                policy: 2,
            }],
            10
        )
        .unwrap()
        .notices,
        []
    );
    let state = h.discord_scan_state(CHANNEL.into()).unwrap().unwrap();
    assert_eq!(state.generation, 2);
    assert_eq!(state.cursor.as_deref(), Some("300"));
    // A scanner that still holds generation 1 (A -> B -> A: the ledger issues 3 for the
    // second A, never 1 again) is refused and writes nothing.
    assert_eq!(
        h.commit_discord_page(commit(1, 1, &["400"], complete("400"))),
        Err(StorageError::LaneDeliveryConflict("stale_generation"))
    );
    // Same generation, another destination is also refused.
    assert_eq!(
        h.commit_discord_page(commit(2, 2, &[], complete("300"))),
        Err(StorageError::LaneDeliveryConflict("destination_mismatch"))
    );
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_notices WHERE state='pending'"),
        0
    );
}

#[test]
fn the_pending_cap_drops_the_rest_and_records_an_incomplete_sync_until_the_owner_acts() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    baseline(&h, 1, Some("1"));
    let ids: Vec<String> = (2..=(DISCORD_MAX_PENDING as u64 + 6))
        .map(|n| n.to_string())
        .collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let upper = ids.last().unwrap().clone();
    let outcome = h
        .commit_discord_page(commit(1, 1, &refs, complete(&upper)))
        .unwrap();
    assert_eq!(outcome.inserted, DISCORD_MAX_PENDING);
    assert_eq!(outcome.dropped, 5);
    let state = h.discord_delivery_state(THREAD.into()).unwrap().unwrap();
    assert!(state.sync_incomplete);
    assert_eq!(state.pending, DISCORD_MAX_PENDING as u64);
    // Another notice does not clear the flag; only the owner's action does.
    assert!(h.reset_discord_attention(THREAD.into()).unwrap());
    assert!(
        !h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .sync_incomplete
    );
    assert!(!h.reset_discord_attention(THREAD.into()).unwrap());
    h.mark_discord_sync_incomplete(CHANNEL.into(), 1).unwrap();
    assert!(
        h.mark_discord_sync_incomplete(CHANNEL.into(), 9).is_err(),
        "a stale generation cannot mark another connection"
    );
}

#[test]
fn stale_notices_are_retired_by_connection_and_policy_and_never_claimed() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    baseline(&h, 3, Some("1"));
    h.commit_discord_page(commit(3, 5, &["10"], complete("10")))
        .unwrap();
    // Another policy version (a block rule may have hidden the author since).
    assert!(pending(&h, 3, 6).is_empty());
    assert_eq!(h.retire_discord_sources(current(3, 6), TOP).unwrap(), 1);
    assert!(pending(&h, 3, 5).is_empty());
    h.commit_discord_page(commit(3, 6, &["11"], complete("11")))
        .unwrap();
    assert_eq!(h.retire_discord_sources(current(3, 6), TOP).unwrap(), 0);
    // An older connection is retired for a newer current one.
    assert_eq!(h.retire_discord_sources(current(4, 9), TOP).unwrap(), 1);
}

#[test]
fn adoption_commits_snapshot_receipts_and_state_together_and_a_replay_adopts_nothing() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    baseline(&h, 1, Some("1"));
    h.commit_discord_page(commit(1, 1, &["10", "11"], complete("11")))
        .unwrap();
    let notices = pending(&h, 1, 1);
    let batch = claim(notices.clone());
    // A snapshot that cannot commit (wrong revision) adopts nothing at all.
    assert!(
        h.adopt_discord_notices(batch.clone(), write(Some(99), &batch), 5)
            .is_err()
    );
    assert_eq!(pending(&h, 1, 1).len(), 2);
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
    assert_eq!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .unattended_batches,
        0
    );
    let saved = h
        .adopt_discord_notices(batch.clone(), write(None, &batch), 6)
        .unwrap();
    assert!(saved.is_some());
    assert!(pending(&h, 1, 1).is_empty());
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_notices WHERE state='adopted' AND receipt_prompt_id IS NOT NULL"),
        2
    );
    // The receipts are Discord notices: not the owner's input, no text, no evidence.
    assert_eq!(
        db.count("SELECT COUNT(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')='discord_notice' AND text='' AND evidence_id IS NULL AND status='delivered'"),
        2
    );
    assert_eq!(
        db.count("SELECT COUNT(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')='user'"),
        0
    );
    assert!(h.host_input_receipts_for_run("run-1").unwrap().is_empty());
    assert_eq!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .unattended_batches,
        1
    );
    // A replay (the ack was lost, the claim was queued twice) adopts nothing again and
    // does not overwrite the snapshot.
    assert_eq!(
        h.adopt_discord_notices(batch.clone(), write(None, &batch), 7)
            .unwrap(),
        None
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 2);
    assert_eq!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .unattended_batches,
        1
    );
}

#[test]
fn adoption_refuses_another_connection_policy_destination_or_obsolete_notice() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    baseline(&h, 2, Some("1"));
    h.commit_discord_page(commit(2, 4, &["10"], complete("10")))
        .unwrap();
    let notices = pending(&h, 2, 4);
    let refused = |batch: DiscordNoticeClaim| {
        let result = h.adopt_discord_notices(batch.clone(), write(None, &batch), 5);
        assert!(
            matches!(result, Err(StorageError::LaneDeliveryConflict(_))),
            "{result:?}"
        );
    };
    // Each notice stands under the connection and policy its own source is at.
    let under = |generation: u64, policy: u64| -> Vec<DiscordNotice> {
        notices
            .iter()
            .cloned()
            .map(|mut notice| {
                notice.generation = generation;
                notice.policy = policy;
                notice
            })
            .collect()
    };
    refused(claim(under(1, 4)));
    refused(claim(under(2, 5)));
    refused(DiscordNoticeClaim {
        destination_thread_id: "thread-other".into(),
        ..claim(notices.clone())
    });
    refused(DiscordNoticeClaim {
        notices: vec![],
        ..claim(notices.clone())
    });
    let mut forged = notices.clone();
    forged[0].notification_id = "discord:forged".into();
    refused(claim(forged));
    let mut elsewhere = notices.clone();
    elsewhere[0].channel_id = "999".into();
    refused(claim(elsewhere));
    h.retire_discord_sources(current(2, 5), TOP).unwrap();
    refused(claim(notices));
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
}

// Given: a notice claimed for adoption
// When: a role change for its author is reserved before the adoption commits
// Then: the adoption is refused whole and adopts nothing, and nothing is adopted while it is under way
#[test]
fn adoption_refuses_a_notice_whose_author_has_a_role_change_under_way() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    baseline(&h, 2, Some("1"));
    h.commit_discord_page(commit(2, 4, &["10"], complete("10")))
        .unwrap();
    let batch = claim(pending(&h, 2, 4));
    assert_eq!(batch.notices.len(), 1);
    {
        let conn = db.sql();
        conn.execute_batch(&format!(
            "INSERT INTO discord_role_attempts(attempt_id,bot_user_id,guild_id,member_id,role_id,assigned,channel_id,generation,policy,call_id,core_epoch,reserved_at)
               VALUES (1,'300','100','5','20',1,'{CHANNEL}',2,4,'c','core',1);
             INSERT INTO discord_role_attempt_channels(attempt_id,channel_id) VALUES (1,'{CHANNEL}');"
        ))
        .unwrap();
    }
    let result = h.adopt_discord_notices(batch.clone(), write(None, &batch), 5);
    assert!(
        matches!(result, Err(StorageError::LaneDeliveryConflict("held_back"))),
        "{result:?}"
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
    db.sql()
        .execute_batch("UPDATE discord_role_attempts SET state='applied',settled_at=2")
        .unwrap();
    assert!(
        h.adopt_discord_notices(batch.clone(), write(None, &batch), 6)
            .unwrap()
            .is_some()
    );
}

#[test]
fn only_the_owner_lifts_the_unattended_limit_and_new_messages_never_do() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    baseline(&h, 1, Some("1"));
    let mut next = 10_u64;
    for round in 0..DISCORD_MAX_UNATTENDED_BATCHES {
        let id = next.to_string();
        h.commit_discord_page(commit(1, 1, &[&id], complete(&id)))
            .unwrap();
        next += 1;
        let batch = claim(pending(&h, 1, 1));
        assert!(
            h.adopt_discord_notices(batch.clone(), write(None, &batch), 5)
                .unwrap()
                .is_some(),
            "round {round}"
        );
    }
    let state = h.discord_delivery_state(THREAD.into()).unwrap().unwrap();
    assert!(state.paused());
    let id = next.to_string();
    h.commit_discord_page(commit(1, 1, &[&id], complete(&id)))
        .unwrap();
    let batch = claim(pending(&h, 1, 1));
    assert_eq!(
        h.adopt_discord_notices(batch.clone(), write(None, &batch), 5),
        Err(StorageError::LaneDeliveryConflict("unattended_limit"))
    );
    assert!(h.reset_discord_attention(THREAD.into()).unwrap());
    assert!(
        h.adopt_discord_notices(batch.clone(), write(None, &batch), 6)
            .unwrap()
            .is_some()
    );
}

#[test]
fn pending_destinations_list_only_threads_with_pending_notices() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    assert!(
        h.pending_discord_destinations(String::new())
            .unwrap()
            .is_empty()
    );
    baseline(&h, 1, Some("1"));
    assert!(
        h.pending_discord_destinations(String::new())
            .unwrap()
            .is_empty()
    );
    h.commit_discord_page(commit(1, 1, &["10"], complete("10")))
        .unwrap();
    assert_eq!(
        h.pending_discord_destinations(String::new()).unwrap(),
        [THREAD]
    );
    assert!(
        h.pending_discord_destinations(THREAD.into())
            .unwrap()
            .is_empty()
    );
    h.retire_discord_sources(current(2, 1), TOP).unwrap();
    assert!(
        h.pending_discord_destinations(String::new())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn notice_ids_are_opaque_and_scoped_to_the_connection() {
    let a = discord_notification_id("200", 1, "10");
    assert_eq!(a, discord_notification_id("200", 1, "10"));
    for other in [
        discord_notification_id("200", 2, "10"),
        discord_notification_id("201", 1, "10"),
        discord_notification_id("200", 1, "11"),
    ] {
        assert_ne!(a, other);
    }
    assert_eq!(a.len(), "discord:".len() + 32);
}

fn commit_to(
    channel: &str,
    generation: u64,
    policy: u64,
    ids: &[&str],
    progress: DiscordPageProgress,
) -> DiscordPageCommit {
    DiscordPageCommit {
        channel_id: channel.into(),
        ..commit(generation, policy, ids, progress)
    }
}

const OTHER: &str = "201";

fn epoch(channel: &str, generation: u64, policy: u64) -> DiscordSourceEpoch {
    DiscordSourceEpoch {
        channel_id: channel.into(),
        generation,
        policy,
    }
}

fn source_baseline(h: &StorageHandle, channel: &str, generation: u64, latest: &str) {
    h.commit_discord_page(commit_to(
        channel,
        generation,
        generation,
        &[],
        DiscordPageProgress::Baseline {
            latest: Some(latest.into()),
            recovered_floor: 0,
        },
    ))
    .unwrap();
}

fn notices_of(
    h: &StorageHandle,
    sources: Vec<DiscordSourceEpoch>,
    limit: usize,
) -> Vec<DiscordNotice> {
    h.pending_discord_notices(THREAD.into(), sources, limit)
        .unwrap()
        .notices
}

#[test]
fn two_sources_of_one_intake_keep_their_own_rows_positions_and_generations() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source_baseline(&h, CHANNEL, 1, "100");
    h.commit_discord_page(commit(1, 1, &["200"], complete("200")))
        .unwrap();
    // The second source joins the same intake: no row, position or generation of the first moves,
    // and the first is not refused for a newer generation elsewhere in its intake.
    source_baseline(&h, OTHER, 2, "10");
    h.commit_discord_page(commit_to(OTHER, 2, 2, &["20"], complete("20")))
        .unwrap();
    h.commit_discord_page(commit(1, 1, &["300"], complete("300")))
        .unwrap();
    let a = h.discord_scan_state(CHANNEL.into()).unwrap().unwrap();
    assert_eq!((a.generation, a.cursor.as_deref()), (1, Some("300")));
    let b = h.discord_scan_state(OTHER.into()).unwrap().unwrap();
    assert_eq!((b.generation, b.cursor.as_deref()), (2, Some("20")));
    let state = h.discord_delivery_state(THREAD.into()).unwrap().unwrap();
    assert_eq!((state.pending, state.sources), (3, 2));
    assert_eq!(
        h.pending_discord_destinations(String::new()).unwrap(),
        [THREAD]
    );

    // The second source is registered again as a new connection: only its own pending
    // notices are retired, and the stale scanner of its old connection is refused. The first
    // source is untouched.
    let outcome = h
        .commit_discord_page(commit_to(
            OTHER,
            3,
            3,
            &[],
            DiscordPageProgress::Baseline {
                latest: Some("50".into()),
                recovered_floor: 0,
            },
        ))
        .unwrap();
    assert!(outcome.restarted);
    assert_eq!(
        h.commit_discord_page(commit_to(OTHER, 2, 2, &["60"], complete("60"))),
        Err(StorageError::LaneDeliveryConflict("stale_generation"))
    );
    assert_eq!(
        notices_of(&h, vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 3, 3)], 100).len(),
        2
    );
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_notices WHERE channel_id='201' AND state='pending'"),
        0
    );
    h.commit_discord_page(commit(1, 1, &["400"], complete("400")))
        .unwrap();
}

// Given: two sources of one intake, each with a pending notice
// When: the ledger the host saved no longer names the second, then names its policy as moved,
//       then names nothing
// Then: only what the change confirmed is retired, for that source alone; a late page of a
//       retired connection is refused, a new connection of it starts again, and applying the
//       same ledger twice changes nothing
#[test]
fn a_confirmed_change_retires_only_its_own_source_and_a_late_page_cannot_bring_it_back() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source_baseline(&h, CHANNEL, 1, "100");
    source_baseline(&h, OTHER, 2, "10");
    h.commit_discord_page(commit(1, 1, &["200"], complete("200")))
        .unwrap();
    h.commit_discord_page(commit_to(OTHER, 2, 2, &["20"], complete("20")))
        .unwrap();

    // The ledger no longer holds the second source: it was removed from the configuration.
    assert_eq!(
        h.retire_discord_sources(vec![epoch(CHANNEL, 1, 1)], TOP)
            .unwrap(),
        1
    );
    assert_eq!(
        h.retire_discord_sources(vec![epoch(CHANNEL, 1, 1)], TOP)
            .unwrap(),
        0,
        "applying it again changes nothing"
    );
    assert_eq!(notices_of(&h, vec![epoch(CHANNEL, 1, 1)], 10).len(), 1);
    assert_eq!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .pending,
        1,
        "what the removed source held no longer counts as pending"
    );
    // A scanner that was still running for it is refused and writes nothing.
    assert_eq!(
        h.commit_discord_page(commit_to(OTHER, 2, 2, &["21"], complete("21"))),
        Err(StorageError::LaneDeliveryConflict("retired_source"))
    );
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_notices WHERE channel_id='201' AND state='pending'"),
        0
    );
    // The position and the floor it had stay as they were.
    let kept = h.discord_scan_state(OTHER.into()).unwrap().unwrap();
    assert_eq!(kept.cursor.as_deref(), Some("20"));
    assert_eq!(kept.floor, Some(DiscordFloor::At("10".into())));
    // Registered again, it is a new connection: it starts over and the old retirement does not
    // reach it. A late retire from a ledger that predates it is ignored.
    let outcome = h
        .commit_discord_page(commit_to(
            OTHER,
            5,
            5,
            &[],
            DiscordPageProgress::Baseline {
                latest: Some("50".into()),
                recovered_floor: 0,
            },
        ))
        .unwrap();
    assert!(outcome.restarted);
    h.commit_discord_page(commit_to(OTHER, 5, 5, &["60"], complete("60")))
        .unwrap();
    assert_eq!(
        h.retire_discord_sources(vec![epoch(CHANNEL, 1, 1)], 3)
            .unwrap(),
        0,
        "a ledger read before the source was registered again does not retire it"
    );
    assert_eq!(
        notices_of(&h, vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 5, 5)], 10).len(),
        2
    );

    // A policy that moved retires what the source judged under the older one, and only that.
    h.commit_discord_page(commit_to(OTHER, 5, 5, &["61"], complete("61")))
        .unwrap();
    assert_eq!(
        h.retire_discord_sources(vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 5, 6)], TOP)
            .unwrap(),
        2
    );
    assert_eq!(
        h.commit_discord_page(commit_to(OTHER, 5, 5, &["62"], complete("62"))),
        Err(StorageError::LaneDeliveryConflict("stale_policy"))
    );
    assert_eq!(notices_of(&h, vec![epoch(CHANNEL, 1, 1)], 10).len(), 1);

    // The owner removed everything: nothing stays pending.
    assert_eq!(h.retire_discord_sources(vec![], TOP).unwrap(), 1);
    assert_eq!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .pending,
        0
    );
}

#[test]
fn retiring_sources_skips_tombstoned_threads_and_still_retires_other_sources() {
    const ACTIVE_THREAD: &str = "thread-active";
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();

    source_baseline(&h, CHANNEL, 1, "100");
    h.commit_discord_page(commit(1, 1, &["200"], complete("200")))
        .unwrap();
    h.commit_discord_page(DiscordPageCommit {
        channel_id: OTHER.into(),
        destination_thread_id: ACTIVE_THREAD.into(),
        generation: 2,
        policy: 2,
        notices: vec![],
        progress: DiscordPageProgress::Baseline {
            latest: Some("10".into()),
            recovered_floor: 0,
        },
        undecided: false,
    })
    .unwrap();
    h.commit_discord_page(DiscordPageCommit {
        channel_id: OTHER.into(),
        destination_thread_id: ACTIVE_THREAD.into(),
        generation: 2,
        policy: 2,
        notices: vec![input("20")],
        progress: complete("20"),
        undecided: false,
    })
    .unwrap();
    db.sql()
        .execute(
            "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES (?1,'family',1)",
            [THREAD],
        )
        .unwrap();

    assert_eq!(h.retire_discord_sources(vec![], TOP).unwrap(), 1);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_notices WHERE channel_id='200' AND state='pending'"),
        1,
        "the tombstoned source remains untouched"
    );
    assert_eq!(
        db.count(
            "SELECT COUNT(*) FROM discord_notices WHERE channel_id='201' AND state='obsolete'"
        ),
        1,
        "another source in the same transaction is retired"
    );
    assert_eq!(
        db.count("SELECT retired_through FROM discord_scan_state WHERE channel_id='201'"),
        2
    );
}

// Given: a source that is not resolvable for the moment, one registered after the ledger was read,
//        and a source switched off and on again, each with a pending notice
// When: a list that does not name them, or names them at an older state, reaches storage
// Then: nothing is retired and nothing is claimed that the list does not name; a fresh list claims the
//       notice once, with no position moved back and no incompleteness used to hide a loss
#[test]
fn a_source_that_is_only_unavailable_or_newer_than_the_list_loses_nothing() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source_baseline(&h, CHANNEL, 1, "100");
    source_baseline(&h, OTHER, 2, "10");
    h.commit_discord_page(commit(1, 1, &["200"], complete("200")))
        .unwrap();
    h.commit_discord_page(commit_to(OTHER, 2, 2, &["20"], complete("20")))
        .unwrap();

    // The source cannot be resolved for a moment (the ledger still holds it): not retired. The
    // claim's list is what is served now, so it is not claimed either.
    assert_eq!(
        h.retire_discord_sources(vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 2, 2)], TOP)
            .unwrap(),
        0
    );
    assert_eq!(notices_of(&h, vec![epoch(CHANNEL, 1, 1)], 10).len(), 1);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_notices WHERE channel_id='201' AND state='pending'"),
        1
    );
    // A source registered after the ledger was read is above what it had issued.
    source_baseline(&h, "202", 7, "1");
    h.commit_discord_page(commit_to("202", 7, 7, &["5"], complete("5")))
        .unwrap();
    assert_eq!(
        h.retire_discord_sources(vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 2, 2)], 2)
            .unwrap(),
        0
    );

    // Switched off (the policy moves) while a list that names only the first is held, then on again
    // and a notice is committed under the newest policy.
    assert_eq!(
        h.retire_discord_sources(
            vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 2, 3), epoch("202", 7, 7)],
            TOP,
        )
        .unwrap(),
        1,
        "what was judged while it was on is retired when it goes off"
    );
    h.commit_discord_page(commit_to(OTHER, 2, 4, &["22"], complete("22")))
        .unwrap();
    // The ledger read while it was off reaches storage late.
    assert_eq!(
        h.retire_discord_sources(
            vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 2, 3), epoch("202", 7, 7)],
            TOP,
        )
        .unwrap(),
        0
    );
    let held = vec![epoch(CHANNEL, 1, 1)];
    assert!(
        notices_of(&h, held, 10)
            .iter()
            .all(|n| n.channel_id != OTHER),
        "a list that does not name it claims nothing of it"
    );
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_notices WHERE channel_id='201' AND state='pending'"),
        1
    );
    // A fresh list claims it, once.
    let fresh = vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 2, 4)];
    let batch = claim(notices_of(&h, fresh.clone(), 10));
    let ids: Vec<_> = batch
        .notices
        .iter()
        .filter(|n| n.channel_id == OTHER)
        .map(|n| n.message_id.clone())
        .collect();
    assert_eq!(ids, ["22"]);
    h.adopt_discord_notices(batch.clone(), write(None, &batch), 7)
        .unwrap();
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 2);
    let state = h.discord_scan_state(OTHER.into()).unwrap().unwrap();
    assert_eq!(state.cursor.as_deref(), Some("22"));
    assert!(!state.sync_incomplete);
    assert_eq!(state.policy, 4);
}

#[test]
fn a_batch_takes_turns_between_sources_and_one_sources_backlog_cannot_fill_it() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source_baseline(&h, CHANNEL, 1, "1");
    source_baseline(&h, OTHER, 2, "1");
    let busy: Vec<String> = (10..40).map(|n| n.to_string()).collect();
    let refs: Vec<&str> = busy.iter().map(String::as_str).collect();
    h.commit_discord_page(commit(1, 1, &refs, complete("39")))
        .unwrap();
    h.commit_discord_page(commit_to(OTHER, 2, 2, &["500", "501"], complete("501")))
        .unwrap();
    let sources = vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 2, 2)];
    let batch = notices_of(&h, sources.clone(), DISCORD_CLAIM_MAX);
    assert_eq!(batch.len(), DISCORD_CLAIM_MAX);
    let from_other: Vec<_> = batch
        .iter()
        .filter(|n| n.channel_id == OTHER)
        .map(|n| n.message_id.as_str())
        .collect();
    assert_eq!(from_other, ["500", "501"]);
    // Within a source the order is oldest first.
    let from_busy: Vec<_> = batch
        .iter()
        .filter(|n| n.channel_id == CHANNEL)
        .map(|n| n.message_id.clone())
        .collect();
    let mut sorted = from_busy.clone();
    sorted.sort_by_key(|id| id.parse::<u64>().unwrap());
    assert_eq!(from_busy, sorted);
    assert_eq!(from_busy.first().map(String::as_str), Some("10"));
}

#[test]
fn the_pending_room_and_the_incomplete_flag_belong_to_each_source() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source_baseline(&h, CHANNEL, 1, "1");
    source_baseline(&h, OTHER, 2, "1");
    let ids: Vec<String> = (2..(DISCORD_MAX_PENDING as u64 + 7))
        .map(|n| n.to_string())
        .collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let upper = ids.last().unwrap().clone();
    let full = h
        .commit_discord_page(commit(1, 1, &refs, complete(&upper)))
        .unwrap();
    assert_eq!((full.inserted, full.dropped), (DISCORD_MAX_PENDING, 5));
    // The other source still has its whole room, and its own flag stays down.
    let other = h
        .commit_discord_page(commit_to(OTHER, 2, 2, &["9000"], complete("9000")))
        .unwrap();
    assert_eq!((other.inserted, other.dropped), (1, 0));
    let flag = |channel: &str| {
        h.discord_scan_state(channel.into())
            .unwrap()
            .unwrap()
            .sync_incomplete
    };
    assert!(flag(CHANNEL));
    assert!(!flag(OTHER));
    // The intake reports it for any source, and the owner's action clears all of them.
    assert!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .sync_incomplete
    );
    assert!(h.reset_discord_attention(THREAD.into()).unwrap());
    assert!(!flag(CHANNEL));
}

#[test]
fn the_unattended_limit_is_the_intakes_and_no_source_that_joins_or_restarts_lifts_it() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source_baseline(&h, CHANNEL, 1, "1");
    source_baseline(&h, OTHER, 2, "1");
    for (next, round) in (10_u64..).zip(0..DISCORD_MAX_UNATTENDED_BATCHES) {
        // Batches are drawn alternately from the two sources.
        let (channel, generation) = if round % 2 == 0 {
            (CHANNEL, 1)
        } else {
            (OTHER, 2)
        };
        let id = next.to_string();
        h.commit_discord_page(commit_to(
            channel,
            generation,
            generation,
            &[&id],
            complete(&id),
        ))
        .unwrap();
        let batch = claim(notices_of(
            &h,
            vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 2, 2)],
            DISCORD_CLAIM_MAX,
        ));
        h.adopt_discord_notices(batch.clone(), write(None, &batch), 6)
            .unwrap();
    }
    let state = h.discord_delivery_state(THREAD.into()).unwrap().unwrap();
    assert!(state.paused());
    // A third source joining, or one of the two being registered again, does not reset it.
    source_baseline(&h, "202", 3, "1");
    h.commit_discord_page(commit_to(
        OTHER,
        4,
        4,
        &[],
        DiscordPageProgress::Baseline {
            latest: Some("77".into()),
            recovered_floor: 0,
        },
    ))
    .unwrap();
    assert!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .paused()
    );
    h.commit_discord_page(commit(1, 1, &["99"], complete("99")))
        .unwrap();
    let batch = claim(notices_of(
        &h,
        vec![epoch(CHANNEL, 1, 1)],
        DISCORD_CLAIM_MAX,
    ));
    assert_eq!(
        h.adopt_discord_notices(batch.clone(), write(None, &batch), 7),
        Err(StorageError::LaneDeliveryConflict("unattended_limit"))
    );
    assert!(h.reset_discord_attention(THREAD.into()).unwrap());
    assert!(
        h.adopt_discord_notices(batch.clone(), write(None, &batch), 8)
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_row_that_cannot_be_read_does_not_stop_the_others_and_is_not_taken_for_delivered() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source_baseline(&h, CHANNEL, 1, "1");
    source_baseline(&h, OTHER, 2, "1");
    h.commit_discord_page(commit(1, 1, &["10", "11"], complete("11")))
        .unwrap();
    h.commit_discord_page(commit_to(OTHER, 2, 2, &["20"], complete("20")))
        .unwrap();
    // A message ID stored as bytes: the row matches its source but cannot be read as text.
    db.sql()
        .execute(
            "UPDATE discord_notices SET message_id=x'ff00' WHERE message_id='10'",
            [],
        )
        .unwrap();
    let batch = h
        .pending_discord_notices(
            THREAD.into(),
            vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 2, 2)],
            DISCORD_CLAIM_MAX,
        )
        .unwrap();
    assert_eq!(batch.quarantined, 1);
    let ids: Vec<_> = batch
        .notices
        .iter()
        .map(|n| n.message_id.as_str())
        .collect();
    assert_eq!(ids, ["11", "20"]);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM discord_notices WHERE state='pending'"),
        2
    );
    // What it stood for is not forgotten: every source of the intake says it is incomplete, and
    // the valid claim goes through.
    assert!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .sync_incomplete
    );
    let claim = claim(batch.notices);
    assert!(
        h.adopt_discord_notices(claim.clone(), write(None, &claim), 5)
            .unwrap()
            .is_some()
    );
    // A second look finds nothing further to quarantine.
    assert_eq!(
        h.pending_discord_notices(
            THREAD.into(),
            vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 2, 2)],
            DISCORD_CLAIM_MAX
        )
        .unwrap(),
        DiscordPendingBatch::default()
    );
}

#[test]
fn the_floor_is_stored_with_the_baseline_and_a_position_without_one_is_never_served() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source_baseline(&h, CHANNEL, 1, "100");
    baseline_empty(&h, OTHER, 2);
    let floor = |channel: &str| h.discord_scan_state(channel.into()).unwrap().unwrap().floor;
    assert_eq!(floor(CHANNEL), Some(DiscordFloor::At("100".into())));
    assert_eq!(floor(OTHER), Some(DiscordFloor::Empty));
    // A later baseline does not move it, and the cursor moving does not either.
    source_baseline(&h, CHANNEL, 1, "500");
    h.commit_discord_page(commit(1, 1, &["200"], complete("200")))
        .unwrap();
    assert_eq!(floor(CHANNEL), Some(DiscordFloor::At("100".into())));

    // A row that says it was positioned but holds no floor is of an earlier layout: nothing
    // can be committed on it, a baseline replaces it, and the source says its sync is incomplete.
    db.sql()
        .execute(
            "UPDATE discord_scan_state SET floor_message_id=NULL WHERE channel_id='200'",
            [],
        )
        .unwrap();
    assert_eq!(floor(CHANNEL), None);
    assert_eq!(
        h.commit_discord_page(commit(1, 1, &["300"], complete("300"))),
        Err(StorageError::LaneDeliveryConflict("not_initialized"))
    );
    source_baseline(&h, CHANNEL, 1, "700");
    let state = h.discord_scan_state(CHANNEL.into()).unwrap().unwrap();
    assert_eq!(state.floor, Some(DiscordFloor::At("700".into())));
    assert_eq!(state.cursor.as_deref(), Some("700"));
    assert!(state.sync_incomplete);

    // A new connection starts without a floor and takes its own.
    h.commit_discord_page(commit(
        2,
        2,
        &[],
        DiscordPageProgress::Baseline {
            latest: None,
            recovered_floor: 0,
        },
    ))
    .unwrap();
    assert_eq!(floor(CHANNEL), Some(DiscordFloor::Empty));
}

fn baseline_empty(h: &StorageHandle, channel: &str, generation: u64) {
    h.commit_discord_page(commit_to(
        channel,
        generation,
        generation,
        &[],
        DiscordPageProgress::Baseline {
            latest: None,
            recovered_floor: 0,
        },
    ))
    .unwrap();
}

#[test]
fn a_position_whose_record_was_lost_is_not_forgiven_but_a_plain_new_connection_is() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source_baseline(&h, CHANNEL, 4, "100");
    source_baseline(&h, OTHER, 9, "100");
    // The host made its ledger again above everything storage holds (9): the first source's
    // position was held under a generation whose record is gone.
    let lost = |channel: &str, generation: u64, recovered_floor: u64| {
        h.commit_discord_page(commit_to(
            channel,
            generation,
            generation,
            &[],
            DiscordPageProgress::Baseline {
                latest: Some("800".into()),
                recovered_floor,
            },
        ))
        .unwrap()
    };
    assert!(lost(CHANNEL, 10, 9).restarted);
    let state = h.discord_scan_state(CHANNEL.into()).unwrap().unwrap();
    assert!(state.sync_incomplete);
    assert_eq!(state.cursor.as_deref(), Some("800"));
    // A source registered again in the ordinary way (the host lost nothing) starts clean.
    assert!(lost(OTHER, 11, 0).restarted);
    assert!(
        !h.discord_scan_state(OTHER.into())
            .unwrap()
            .unwrap()
            .sync_incomplete
    );
    // And a row above the recovered floor is not one of the lost.
    assert!(lost(OTHER, 12, 9).restarted);
    assert!(
        !h.discord_scan_state(OTHER.into())
            .unwrap()
            .unwrap()
            .sync_incomplete
    );
}

#[test]
fn the_high_water_covers_every_generation_and_policy_storage_holds_a_trace_of() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    assert_eq!(h.discord_high_water().unwrap(), DiscordHighWater::default());
    source_baseline(&h, CHANNEL, 4, "100");
    h.commit_discord_page(commit(4, 6, &["200"], complete("200")))
        .unwrap();
    assert_eq!(
        h.discord_high_water().unwrap(),
        DiscordHighWater {
            generation: 4,
            policy: 6
        }
    );
    // A reply attempt of a later generation counts too, and a value that is not a number does not,
    // while the other column of its row still does.
    db.sql()
        .execute_batch(
            "INSERT INTO discord_reply_attempts(bot_user_id,channel_id,generation,policy,target_message_id,digest,mode,state,core_epoch,reserved_at,settled_at)
               VALUES ('300','200',9,2,'1','d','auto','sent','e',1,2);
             INSERT INTO discord_notices(notification_id,channel_id,generation,policy,message_id,standing,direct_mention,destination_thread_id)
               VALUES ('discord:odd','200','nan',99,'5','general',0,'thread-intake');",
        )
        .unwrap();
    assert_eq!(
        h.discord_high_water().unwrap(),
        DiscordHighWater {
            generation: 9,
            policy: 99
        }
    );
}

#[test]
fn an_older_policys_pending_notices_take_no_room_and_an_older_scan_cannot_roll_back() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    baseline(&h, 1, Some("1"));
    let ids: Vec<String> = (2..2 + DISCORD_MAX_PENDING as u64)
        .map(|n| n.to_string())
        .collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let upper = ids.last().unwrap().clone();
    h.commit_discord_page(commit(1, 1, &refs, complete(&upper)))
        .unwrap();
    assert_eq!(pending(&h, 1, 1).len(), DISCORD_MAX_PENDING);
    // The owner changed the policy; the next page is judged under it and finds room.
    let next = (upper.parse::<u64>().unwrap() + 1).to_string();
    let outcome = h
        .commit_discord_page(commit(1, 2, &[&next], complete(&next)))
        .unwrap();
    assert_eq!((outcome.inserted, outcome.dropped), (1, 0));
    assert!(
        !h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .sync_incomplete
    );
    assert!(pending(&h, 1, 1).is_empty());
    assert_eq!(pending(&h, 1, 2).len(), 1);
    assert_eq!(db.count("SELECT COUNT(*) FROM discord_notices"), 1);
    // A scanner still holding the older policy neither inserts nor moves the policy back.
    let later = (upper.parse::<u64>().unwrap() + 2).to_string();
    assert_eq!(
        h.commit_discord_page(commit(1, 1, &[&later], complete(&later))),
        Err(StorageError::LaneDeliveryConflict("stale_policy"))
    );
    assert_eq!(
        h.discord_scan_state(CHANNEL.into())
            .unwrap()
            .unwrap()
            .policy,
        2
    );
}

#[test]
fn a_failure_before_or_after_either_commit_loses_and_doubles_nothing_across_a_reopen() {
    let db = Db::new();
    {
        let storage = db.open();
        let h = storage.handle();
        baseline(&h, 1, Some("1"));
        // The page commit fails after its notices were written: nothing stays.
        db.sql()
            .execute_batch(
                "CREATE TRIGGER fail_sweep BEFORE UPDATE OF cursor_message_id ON discord_scan_state
                 BEGIN SELECT RAISE(ABORT,'injected'); END;",
            )
            .unwrap();
        assert!(
            h.commit_discord_page(commit(1, 1, &["10", "11"], complete("11")))
                .is_err()
        );
        assert_eq!(db.count("SELECT COUNT(*) FROM discord_notices"), 0);
        assert_eq!(
            h.discord_scan_state(CHANNEL.into())
                .unwrap()
                .unwrap()
                .cursor
                .as_deref(),
            Some("1")
        );
        storage.close();
    }
    db.sql().execute_batch("DROP TRIGGER fail_sweep").unwrap();
    {
        // The restarted scanner sweeps the same range again and finds everything once.
        let storage = db.open();
        let h = storage.handle();
        let outcome = h
            .commit_discord_page(commit(1, 1, &["10", "11"], complete("11")))
            .unwrap();
        assert_eq!((outcome.inserted, outcome.duplicates), (2, 0));
        // The acknowledgement of that commit is lost and the scanner repeats it after another
        // restart: it adds nothing.
        storage.close();
    }
    {
        let storage = db.open();
        let h = storage.handle();
        let outcome = h
            .commit_discord_page(commit(1, 1, &["10", "11"], complete("11")))
            .unwrap();
        assert_eq!((outcome.inserted, outcome.duplicates), (0, 2));
        let batch = claim(pending(&h, 1, 1));
        // Adoption fails after the receipts were written: no notice, receipt, snapshot or
        // budget change stays.
        db.sql()
            .execute_batch(
                "CREATE TRIGGER fail_adopt BEFORE INSERT ON discord_intake_attention
                 BEGIN SELECT RAISE(ABORT,'injected'); END;",
            )
            .unwrap();
        assert!(
            h.adopt_discord_notices(batch.clone(), write(None, &batch), 5)
                .is_err()
        );
        assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
        assert_eq!(db.count("SELECT COUNT(*) FROM run_contexts"), 0);
        assert_eq!(pending(&h, 1, 1).len(), 2);
        storage.close();
    }
    db.sql().execute_batch("DROP TRIGGER fail_adopt").unwrap();
    let storage = db.open();
    let h = storage.handle();
    let batch = claim(pending(&h, 1, 1));
    assert!(
        h.adopt_discord_notices(batch.clone(), write(None, &batch), 6)
            .unwrap()
            .is_some()
    );
    storage.close();
    // The acknowledgement is lost: after a reopen storage still says both are adopted, and a
    // second delivery of the same batch adopts nothing.
    let storage = db.open();
    let h = storage.handle();
    let ids: Vec<String> = batch
        .notices
        .iter()
        .map(|notice| notice.notification_id.clone())
        .collect();
    assert_eq!(h.adopted_discord_notice_ids(ids).unwrap().len(), 2);
    assert_eq!(
        h.adopt_discord_notices(batch.clone(), write(None, &batch), 7)
            .unwrap(),
        None
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 2);
    assert_eq!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .unattended_batches,
        1
    );
}

// Given: a list of the host's sources drawn before a newer connection of a source, a source
//        registered since, and a notice of a source the host dropped all reached storage
// When: the stale list retires what it does not name
// Then: only the dropped source's notice and what is older than the list's own entry go; the
//       newer connection and the newcomer keep their pending notices
#[test]
fn a_list_drawn_before_a_newer_commit_never_retires_what_the_commit_wrote() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    // The list: CHANNEL at connection 1 and policy 1, and the host had issued up to 1.
    source_baseline(&h, CHANNEL, 1, "100");
    h.commit_discord_page(commit(1, 1, &["110"], complete("110")))
        .unwrap();
    let list = vec![epoch(CHANNEL, 1, 1)];
    // A source the host dropped before the list was drawn: below what it had issued.
    source_baseline(&h, "190", 1, "1");
    h.commit_discord_page(commit_to("190", 1, 1, &["12"], complete("12")))
        .unwrap();

    // After the list was drawn: CHANNEL is connected again (2) and then its policy moves, and a
    // new source is registered (2 is above what the list's host had issued).
    source_baseline(&h, CHANNEL, 2, "200");
    h.commit_discord_page(commit(2, 2, &["210"], complete("210")))
        .unwrap();
    h.commit_discord_page(commit(2, 3, &["211"], complete("211")))
        .unwrap();
    source_baseline(&h, OTHER, 3, "300");
    h.commit_discord_page(commit_to(OTHER, 3, 3, &["310"], complete("310")))
        .unwrap();

    // The stale list retires only the dropped source's notice (generation 1 of "190"): its
    // own entry for CHANNEL is older than what was committed, and 3 is above its horizon of 1.
    assert_eq!(h.retire_discord_sources(list.clone(), 1).unwrap(), 1);
    let fresh = vec![epoch(CHANNEL, 2, 3), epoch(OTHER, 3, 3)];
    let kept: Vec<_> = notices_of(&h, fresh, 10)
        .into_iter()
        .map(|n| (n.channel_id, n.message_id))
        .collect();
    assert_eq!(
        kept,
        [
            (CHANNEL.to_owned(), "211".to_owned()),
            (OTHER.to_owned(), "310".to_owned())
        ]
    );
    assert_eq!(
        h.retire_discord_sources(list, 1).unwrap(),
        0,
        "nothing the list names or that is newer than it is touched again"
    );
}

// Given: two intakes, the first paused by the unattended limit, and a source of the first
//        given to the second (the row moves with its channel)
// When: the second adopts and the first's other sources come and go
// Then: the count stays with the intake that adopted: the second does not inherit the first's
//       pause, the first does not lose it, and only the owner's act resets either
#[test]
fn the_unattended_count_belongs_to_its_intake_and_no_reassigned_source_carries_it() {
    const SECOND_THREAD: &str = "thread-second";
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source_baseline(&h, CHANNEL, 1, "1");
    source_baseline(&h, OTHER, 2, "1");
    for (next, _) in (10_u64..).zip(0..DISCORD_MAX_UNATTENDED_BATCHES) {
        let id = next.to_string();
        h.commit_discord_page(commit(1, 1, &[&id], complete(&id)))
            .unwrap();
        let batch = claim(notices_of(
            &h,
            vec![epoch(CHANNEL, 1, 1)],
            DISCORD_CLAIM_MAX,
        ));
        h.adopt_discord_notices(batch.clone(), write(None, &batch), 6)
            .unwrap();
    }
    assert!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .paused()
    );

    // OTHER is given to another intake: a new connection of the same channel there.
    h.commit_discord_page(DiscordPageCommit {
        destination_thread_id: SECOND_THREAD.into(),
        ..commit_to(
            OTHER,
            5,
            5,
            &[],
            DiscordPageProgress::Baseline {
                latest: Some("50".into()),
                recovered_floor: 0,
            },
        )
    })
    .unwrap();
    let second = h
        .discord_delivery_state(SECOND_THREAD.into())
        .unwrap()
        .unwrap();
    assert_eq!(second.unattended_batches, 0, "the new intake starts clean");
    assert!(!second.paused());
    let first = h.discord_delivery_state(THREAD.into()).unwrap().unwrap();
    assert!(first.paused(), "the first keeps what it adopted");
    assert_eq!(first.unattended_batches, DISCORD_MAX_UNATTENDED_BATCHES);

    // The first loses its only remaining source and gets a new one: still paused, since the
    // count was never on a source.
    h.commit_discord_page(commit_to(
        "202",
        6,
        6,
        &[],
        DiscordPageProgress::Baseline {
            latest: Some("1".into()),
            recovered_floor: 0,
        },
    ))
    .unwrap();
    h.commit_discord_page(DiscordPageCommit {
        destination_thread_id: SECOND_THREAD.into(),
        ..commit_to(
            CHANNEL,
            7,
            7,
            &[],
            DiscordPageProgress::Baseline {
                latest: Some("1".into()),
                recovered_floor: 0,
            },
        )
    })
    .unwrap();
    assert!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .paused()
    );
    assert!(
        !h.discord_delivery_state(SECOND_THREAD.into())
            .unwrap()
            .unwrap()
            .paused()
    );

    // Only the owner's act on the intake lifts it, and only that intake's.
    assert!(h.reset_discord_attention(THREAD.into()).unwrap());
    assert_eq!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .unattended_batches,
        0
    );
    assert!(!h.reset_discord_attention(THREAD.into()).unwrap());
}

// Given: an intake whose unattended count was written as something that is not a number
// When: its state is read, adoption is tried and the owner then acts
// Then: the state is still read and the intake is at its limit, not at zero; adoption is
//       refused, and the owner's act replaces the count
#[test]
fn an_unattended_count_that_cannot_be_read_holds_the_intake_at_its_limit_until_the_owner_acts() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source_baseline(&h, CHANNEL, 1, "1");
    h.commit_discord_page(commit(1, 1, &["10"], complete("10")))
        .unwrap();
    db.sql()
        .execute(
            "INSERT INTO discord_intake_attention(destination_thread_id,unattended_batches) VALUES (?1,'many')",
            [THREAD],
        )
        .unwrap();
    let state = h.discord_delivery_state(THREAD.into()).unwrap().unwrap();
    assert!(state.paused());
    assert_eq!(state.pending, 1, "the rest of the state is read");
    let batch = claim(notices_of(
        &h,
        vec![epoch(CHANNEL, 1, 1)],
        DISCORD_CLAIM_MAX,
    ));
    assert_eq!(
        h.adopt_discord_notices(batch.clone(), write(None, &batch), 6),
        Err(StorageError::LaneDeliveryConflict("unattended_limit"))
    );
    assert!(h.reset_discord_attention(THREAD.into()).unwrap());
    assert!(
        !h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .paused()
    );
}

// Given: a source that was given to another destination (the ledger issues it a newer
//        connection), with a pending notice, beside an untouched source
// When: the ledger reaches storage before any page of the new connection
// Then: the old notice is retired and the old connection takes no more pages, the position it
//       held stays as evidence until the new connection starts, and the other source is unchanged
#[test]
fn a_connection_the_ledger_has_replaced_is_closed_to_its_scanners_before_the_new_one_starts() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    source_baseline(&h, CHANNEL, 1, "100");
    source_baseline(&h, OTHER, 2, "10");
    h.commit_discord_page(commit(1, 1, &["200"], complete("200")))
        .unwrap();
    h.commit_discord_page(commit_to(OTHER, 2, 2, &["20"], complete("20")))
        .unwrap();
    let a_before = h.discord_scan_state(CHANNEL.into()).unwrap().unwrap();

    assert_eq!(
        h.retire_discord_sources(vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 4, 4)], TOP)
            .unwrap(),
        1
    );
    assert_eq!(
        h.discord_delivery_state(THREAD.into())
            .unwrap()
            .unwrap()
            .pending,
        1
    );
    assert_eq!(
        h.commit_discord_page(commit_to(OTHER, 2, 2, &["21"], complete("21"))),
        Err(StorageError::LaneDeliveryConflict("retired_source"))
    );
    let kept = h.discord_scan_state(OTHER.into()).unwrap().unwrap();
    assert_eq!(
        (kept.generation, kept.cursor.as_deref(), kept.floor),
        (2, Some("20"), Some(DiscordFloor::At("10".into())))
    );
    assert_eq!(
        h.discord_scan_state(CHANNEL.into()).unwrap().unwrap(),
        a_before
    );
    // The new connection starts over from its own baseline.
    let outcome = h
        .commit_discord_page(commit_to(
            OTHER,
            4,
            4,
            &[],
            DiscordPageProgress::Baseline {
                latest: Some("90".into()),
                recovered_floor: 0,
            },
        ))
        .unwrap();
    assert!(outcome.restarted);
    assert_eq!(
        h.retire_discord_sources(vec![epoch(CHANNEL, 1, 1), epoch(OTHER, 4, 4)], TOP)
            .unwrap(),
        0
    );
}
