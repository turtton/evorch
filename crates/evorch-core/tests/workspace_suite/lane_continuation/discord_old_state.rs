//! A core that starts over what an earlier Discord build left behind (ADR 0049 §6; DC-4(b)):
//! the old ledger and floors files, rows of the earlier layout and a saved intake run of the
//! earlier layout, beside an ordinary thread with a lane. Discord stays closed with its way
//! out shown; the ordinary thread and the lane restore and take their next turn; the old
//! intake is not restored as an ordinary conversation.
use super::*;
use workbench_protocol::namespaces::settings::{SettingsQuery, SettingsReply};

const OLD_LEDGER: &str = r#"{"entries":{"main":{"generation":3,"policy":3}},"last_generation":3,"last_policy_version":3}"#;
const OLD_FLOORS: &str = r#"{"200:1":"1000"}"#;
const OLD_INTAKE: &str = "old-intake";

fn sql(root: &std::path::Path) -> rusqlite::Connection {
    rusqlite::Connection::open(root.join("evorch-events.db")).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_core_over_what_an_earlier_discord_build_left_restores_its_threads_and_lanes_and_not_the_old_intake()
 {
    // The earlier core: an ordinary thread with a lane, and a thread that is about to be made
    // to look like the intake the earlier build saved.
    let mut core = Core::open().await;
    let lead = core.send("lead", LEAD, ComposerRole::Orchestrator, "coordinate");
    let old = core.send("old", OLD_INTAKE, ComposerRole::Orchestrator, "hello");
    core.phase(&[lead, old], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "old-state-lane", brief())
        .unwrap();
    let root = lane.root_run_id;
    core.phase(&[root], AgentRunPhase::Waiting).await;
    let dir = core.stop().await;
    let config_dir = dir.path().canonicalize().unwrap();

    // What the earlier build left: its two files, an intake descriptor that names a generation of
    // the earlier layout, and a position and a pending notice that have no floor.
    std::fs::write(config_dir.join("discord-epochs.json"), OLD_LEDGER).unwrap();
    std::fs::write(config_dir.join("discord-floors.json"), OLD_FLOORS).unwrap();
    {
        let db = sql(&config_dir);
        let changed = db
            .execute(
                "UPDATE run_contexts SET restorable=0, config_json=json_set(config_json,
                   '$.discord_intake',5,'$.restorable',json('false'),
                   '$.non_restorable_reason','discord_intake_authority_renewal_required',
                   '$.tool_names',json('[\"discord_read\",\"discord_reply\"]'))
                 WHERE run_id=?1",
                [old.to_string()],
            )
            .unwrap();
        assert_eq!(changed, 1, "the old intake run is the one that was saved");
        // The header of the stored context is kept consistent, so that the refusal below is the
        // marker's and not a damaged record's.
        db.execute(
            "UPDATE run_contexts SET config_len=LENGTH(CAST(config_json AS BLOB)),
               non_restorable_reason='discord_intake_authority_renewal_required' WHERE run_id=?1",
            [old.to_string()],
        )
        .unwrap();
        // The database is made the one the earlier build left: this build's last migration is
        // undone (its undo script does not move user_version) and the rows are written in the
        // earlier layout. The new core then migrates it on its own start; the test calls no
        // migration.
        db.execute_batch(concat!(
            include_str!("../../../../storage/undo/undo_v138.sql"),
            include_str!("../../../../storage/undo/undo_v137.sql"),
            include_str!("../../../../storage/undo/undo_v135.sql"),
            include_str!("../../../../storage/undo/undo_v134.sql"),
            include_str!("../../../../storage/undo/undo_v133.sql"),
            include_str!("../../../../storage/undo/undo_v132.sql"),
            include_str!("../../../../storage/undo/undo_v131.sql"),
            include_str!("../../../../storage/undo/undo_v130.sql"),
            include_str!("../../../../storage/undo/undo_v129.sql"),
            include_str!("../../../../storage/undo/undo_v128.sql"),
            include_str!("../../../../storage/undo/undo_v127.sql"),
            include_str!("../../../../storage/undo/undo_v126.sql"),
            include_str!("../../../../storage/undo/undo_v125.sql"),
            include_str!("../../../../storage/undo/undo_v124.sql"),
            include_str!("../../../../storage/undo/undo_v123.sql"),
            include_str!("../../../../storage/undo/undo_v122.sql"),
            include_str!("../../../../storage/undo/undo_v121.sql"),
            include_str!("../../../../storage/undo/undo_v120.sql"),
            include_str!("../../../../storage/undo/undo_v119.sql"),
            include_str!("../../../../storage/undo/undo_v118.sql"),
            include_str!("../../../../storage/undo/undo_v117.sql"),
            include_str!("../../../../storage/undo/undo_v116.sql"),
            include_str!("../../../../storage/undo/undo_v115.sql"),
            include_str!("../../../../storage/undo/undo_v114.sql"),
            include_str!("../../../../storage/undo/undo_v113.sql"),
            include_str!("../../../../storage/undo/undo_v112.sql"),
            include_str!("../../../../storage/undo/undo_v111.sql"),
            include_str!("../../../../storage/undo/undo_v110.sql"),
            include_str!("../../../../storage/undo/undo_v109.sql"),
            include_str!("../../../../storage/undo/undo_v108.sql"),
            include_str!("../../../../storage/undo/undo_v107.sql")
        ))
        .unwrap();
        db.execute_batch("PRAGMA user_version=106").unwrap();
        db.execute_batch(&format!(
            "INSERT INTO discord_scan_state(channel_id,destination_thread_id,generation,policy,initialized,cursor_message_id,scan_upper_message_id,scan_before_message_id,unattended_batches)
               VALUES ('200','{OLD_INTAKE}',3,3,1,'1000','1005','1002',2);
             INSERT INTO discord_notices(notification_id,channel_id,generation,policy,message_id,standing,direct_mention,destination_thread_id)
               VALUES ('discord:old','200',3,3,'1001','general',0,'{OLD_INTAKE}');"
        ))
        .unwrap();
    }

    // The new core over them.
    let mut core = Core::boot_in(dir, 0, None).await;

    // Discord is closed, and the status card has the reason: it is never read as "not set up".
    let ReplyPayload::Query(QueryReply::Workspace(WorkspaceReply::Projects(projects))) = core
        .request(
            "projects",
            RequestBody::Query(Query::Workspace(WorkspaceQuery::ListProjects(
                Default::default(),
            ))),
        )
    else {
        panic!("expected the project list");
    };
    let ReplyPayload::Query(QueryReply::Settings(SettingsReply::ProjectDiscordStatus(status))) =
        core.request(
            "discord-status",
            RequestBody::Query(Query::Settings(SettingsQuery::GetProjectDiscordStatus {
                project: projects.items[0].id.clone(),
            })),
        )
    else {
        panic!("expected the Discord status");
    };
    assert_eq!(
        status.binding_status,
        workbench_protocol::namespaces::settings::DiscordBindingStatus::Unobserved {
            reason: workbench_protocol::namespaces::settings::DiscordObservationFailure::DiscordUnavailable
        }
    );

    // The ordinary thread and the lane take their next turn.
    let again = core.send("lead-again", LEAD, ComposerRole::Orchestrator, FOLLOW_UP);
    assert_eq!(again, lead, "the ordinary thread is restored, not replaced");
    let lane_again = core.send(
        "lane-again",
        &lane.thread_id,
        ComposerRole::Worker,
        FOLLOW_UP,
    );
    assert_eq!(lane_again, root, "the lane's own root is restored");
    core.phase(&[again, lane_again], AgentRunPhase::Waiting)
        .await;
    assert!(
        core.model
            .requests
            .lock()
            .unwrap()
            .get(&lead.to_string())
            .is_some_and(|sent| sent
                .iter()
                .any(|messages| messages.iter().any(|m| m.to_string().contains(FOLLOW_UP)))),
        "the restored thread's model saw the next message"
    );

    // The old intake is not restored as an ordinary conversation: no run of it becomes live.
    let refused = core.try_send(
        "old-again",
        OLD_INTAKE,
        ComposerRole::Orchestrator,
        FOLLOW_UP,
    );
    let refused = refused.expect_err("the old intake is refused, not restored");
    assert!(
        refused.contains(
            "A Discord intake conversation cannot be started, restored or derived this way"
        ),
        "{refused}"
    );

    // The new core migrated the database itself. The position of the earlier layout is not served
    // and not read as an empty channel: the source starts over and says its sync is incomplete,
    // and the notice nobody delivered is still pending, with no receipt.
    let db = sql(&core.config_dir);
    let count = |q: &str| db.query_row(q, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(
        count("PRAGMA user_version"),
        i64::from(*storage::supported_schema_versions().unwrap().end())
    );
    #[allow(clippy::type_complexity)]
    let (initialized, incomplete, cursor, upper, before, floor): (
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = db
        .query_row(
            "SELECT initialized,sync_incomplete,cursor_message_id,scan_upper_message_id,scan_before_message_id,floor_message_id
               FROM discord_scan_state WHERE channel_id='200' AND destination_thread_id=?1",
            [OLD_INTAKE],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .unwrap();
    assert_eq!((initialized, incomplete), (0, 1));
    assert_eq!((cursor, upper, before, floor), (None, None, None, None));
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM discord_notices WHERE notification_id='discord:old' AND state='pending' AND receipt_prompt_id IS NULL"
        ),
        1
    );
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')='discord_notice'"
        ),
        0
    );
    assert_eq!(
        count(
            "SELECT unattended_batches FROM discord_intake_attention WHERE destination_thread_id='old-intake'"
        ),
        2,
        "the count the earlier rows held is the intake's now"
    );
    assert_eq!(
        std::fs::read_to_string(core.config_dir.join("discord-epochs.json")).unwrap(),
        OLD_LEDGER
    );
    core.boot.shutdown().await.unwrap();
}
