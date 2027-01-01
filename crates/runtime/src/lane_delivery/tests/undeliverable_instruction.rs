//! An instruction a claim cannot deliver neither holds back the instructions behind it nor
//! wakes the finished lane root it was for.
use super::finished_wake::{ask, change_policy, decide, lead_origin};
use super::setup_required::{LaneHost, authority, queue_delivery};
use super::*;
use integration::MANUAL_SOURCES;
use storage::lane_delivery::LaneGroupAction;
use storage::lane_instructions::LaneInstructionDelivery;

/// Installs a host for the lanes' threads.
fn lane_host(f: &Fixture, lanes: &[&crate::lanes::LaneOpened]) -> Arc<LaneHost> {
    let host = Arc::new(LaneHost {
        targets: Mutex::new(
            lanes
                .iter()
                .map(|lane| {
                    (
                        lane.thread_id.clone(),
                        LaneDeliveryTarget {
                            root_run_id: lane.root_run_id,
                            generation: 1,
                            authority: authority(),
                        },
                    )
                })
                .collect(),
        ),
        restores: Mutex::default(),
    });
    *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
    host
}

fn read<T: rusqlite::types::FromSql>(f: &Fixture, sql: &str) -> T {
    rusqlite::Connection::open(&f.config.db_path)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

/// The notice ID of the lane's instruction `seq`.
fn instruction_id(f: &Fixture, lane: &crate::lanes::LaneOpened, seq: u64) -> String {
    read(
        f,
        &format!(
            "SELECT notification_id FROM lane_instructions WHERE lane_id='{}' AND instruction_seq={seq}",
            lane.lane_id
        ),
    )
}

/// Every column of one notice, as SQLite holds it.
fn row(f: &Fixture, id: &str) -> String {
    read(
        f,
        &format!(
            "SELECT json_array(quote(notification_id),quote(lane_id),quote(management_revision),quote(event_kind),quote(source_thread_id),quote(destination_thread_id),quote(payload),quote(state),quote(claim_epoch),quote(receipt_prompt_id)) FROM lane_notifications WHERE notification_id='{id}'"
        ),
    )
}

fn damage(f: &Fixture, id: &str, assignment: &str) {
    f.sql(&format!(
        "UPDATE lane_notifications SET {assignment} WHERE notification_id='{id}'"
    ));
}

fn receipts_of(f: &Fixture, id: &str) -> i64 {
    read(
        f,
        &format!(
            "SELECT count(*) FROM host_input_receipts WHERE prompt_id='lane-notification:{id}'"
        ),
    )
}

fn lease(f: &Fixture, lane: &crate::lanes::LaneOpened) -> Option<String> {
    read(
        f,
        &format!(
            "SELECT lease_token FROM lane_delivery_destinations WHERE thread_id='{}'",
            lane.thread_id
        ),
    )
}

fn delivery(f: &Fixture, lane: &crate::lanes::LaneOpened, seq: u64) -> LaneInstructionDelivery {
    f.storage
        .handle()
        .lane_instruction_delivery(&lane.lane_id, seq)
        .unwrap()
        .unwrap()
}

/// The texts of the user messages of the latest model request.
fn user_texts(f: &Fixture) -> Vec<String> {
    f.model
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .iter()
        .filter(|message| message.role == providers::Role::User)
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

async fn drive(f: &Fixture, lane: &crate::lanes::LaneOpened) -> LaneDeliveryOutcome {
    f.runtime
        .drive_lane_deliveries(&lane.thread_id)
        .await
        .unwrap()
}

// Given: five finished lane roots, each with an oldest instruction that cannot be delivered for
//        another reason and a readable one behind it
// When: each lane's delivery is driven once
// Then: each root is woken once with the later instruction only, and the oldest is withdrawn
#[tokio::test]
async fn a_finished_lane_root_is_woken_once_by_the_instruction_behind_an_unreadable_one() {
    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, _) = f.lead().await;
            let names = ["blob", "unknown", "column", "stale", "held"];
            let mut lanes = Vec::new();
            for name in names {
                lanes.push(f.lane(lead, name).await);
            }
            // Only once every lane is open: a model told to finish keeps finishing.
            for lane in &lanes {
                f.finish(lane.root_run_id).await;
            }
            let mut holder = None;
            for (name, lane) in names.into_iter().zip(&lanes) {
                queue_delivery(&f, lead, lane, &format!("{name}-first"));
                let first = instruction_id(&f, lane, 1);
                match name {
                    "blob" => damage(&f, &first, "destination_thread_id=X'00'"),
                    "unknown" => damage(&f, &first, "event_kind='future_kind'"),
                    "column" => damage(&f, &first, "management_revision=7"),
                    "stale" => {
                        change_policy(&f, lane);
                        damage(
                            &f,
                            &first,
                            "management_revision=1,payload=json_set(payload,'$.management_revision',1)",
                        );
                    }
                    _ => {
                        f.report(lane, Some(1), LaneStatus::Ready);
                        let id: String = read(
                            &f,
                            &format!(
                                "SELECT notification_id FROM lane_notifications WHERE lane_id='{}' AND event_kind='ready'",
                                lane.lane_id
                            ),
                        );
                        damage(
                            &f,
                            &id,
                            &format!("receipt_prompt_id='lane-notification:{first}'"),
                        );
                        holder = Some((row(&f, &id), id));
                    }
                }
                queue_delivery(&f, lead, lane, &format!("{name}-second"));
            }
            let host = lane_host(&f, &lanes.iter().collect::<Vec<_>>());

            for (name, lane) in names.into_iter().zip(&lanes) {
                assert_eq!(
                    drive(&f, lane).await,
                    LaneDeliveryOutcome::Delivered { notifications: 1 },
                    "{name}"
                );
                f.runtime.wait(lane.root_run_id).await.unwrap();
                assert_eq!(host.wakes(lane), 1, "{name}");
                let texts = user_texts(&f);
                assert!(
                    texts.last().unwrap().contains(&format!("continue {name}-second")),
                    "{name}: {texts:?}"
                );
                assert!(
                    !texts.iter().any(|text| text.contains(&format!("{name}-first"))),
                    "{name}: {texts:?}"
                );
                assert_eq!(receipts_of(&f, &instruction_id(&f, lane, 2)), 1, "{name}");
                assert_eq!(delivery(&f, lane, 1), LaneInstructionDelivery::Withdrawn);
            }
            let (before, id) = holder.unwrap();
            assert_eq!(row(&f, &id), before);
        })
        .await;
}

// Given: a finished lane root woken past an instruction whose row was damaged
// When: the row is made readable again and the delivery is driven
// Then: the withdrawn instruction is not delivered and nothing wakes
#[tokio::test]
async fn an_instruction_made_readable_again_after_its_withdrawal_is_not_delivered() {
    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, _) = f.lead().await;
            let lane = f.lane(lead, "restored").await;
            f.finish(lane.root_run_id).await;
            queue_delivery(&f, lead, &lane, "first");
            let first = instruction_id(&f, &lane, 1);
            let saved: String = read(
                &f,
                &format!(
                    "SELECT 'destination_thread_id='||quote(destination_thread_id)||',event_kind='||quote(event_kind)||',management_revision='||management_revision FROM lane_notifications WHERE notification_id='{first}'"
                ),
            );
            damage(
                &f,
                &first,
                "destination_thread_id=X'00',event_kind='future_kind',management_revision=7",
            );
            queue_delivery(&f, lead, &lane, "second");
            let host = lane_host(&f, &[&lane]);
            assert_eq!(
                drive(&f, &lane).await,
                LaneDeliveryOutcome::Delivered { notifications: 1 }
            );
            f.runtime.wait(lane.root_run_id).await.unwrap();
            damage(&f, &first, &saved);
            let requests = f.model.requests.lock().unwrap().len();

            assert_eq!(drive(&f, &lane).await, LaneDeliveryOutcome::Empty);

            assert_eq!(receipts_of(&f, &first), 0);
            assert_eq!(f.model.requests.lock().unwrap().len(), requests);
            assert_eq!(host.wakes(&lane), 1);
            assert_eq!(delivery(&f, &lane, 1), LaneInstructionDelivery::Withdrawn);
        })
        .await;
}

// Given: a finished lane root with only an unreadable instruction, and another with only an
//        answer of an unknown kind
// When: their deliveries are driven
// Then: both notices are retired without a wake or a lease
#[tokio::test]
async fn withdrawing_alone_neither_wakes_nor_leases() {
    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, _) = f.lead().await;
            let instructed = f.lane(lead, "instructed").await;
            let answered = f.lane(lead, "answered").await;
            f.finish(instructed.root_run_id).await;
            f.finish(answered.root_run_id).await;
            queue_delivery(&f, lead, &instructed, "only");
            damage(&f, &instruction_id(&f, &instructed, 1), "payload='not json'");
            let owner = answered.root_run_id.to_string();
            let question = ask(&f, &answered, "only", &owner, LaneDeliveryBinding::Bound);
            decide(
                &f,
                &answered,
                "only",
                LaneGroupAction::Answer {
                    answers: vec![(question, "scope A".into())],
                    origin: lead_origin(lead),
                },
            );
            f.sql(&format!(
                "UPDATE lane_notifications SET event_kind='future_kind' WHERE lane_id='{}' AND event_kind='answer'",
                answered.lane_id
            ));
            let host = lane_host(&f, &[&instructed, &answered]);
            let requests = f.model.requests.lock().unwrap().len();

            for lane in [&instructed, &answered] {
                assert_eq!(drive(&f, lane).await, LaneDeliveryOutcome::Empty);
                assert_eq!(host.wakes(lane), 0);
                assert_eq!(lease(&f, lane), None);
            }

            assert_eq!(f.model.requests.lock().unwrap().len(), requests);
            assert_eq!(
                delivery(&f, &instructed, 1),
                LaneInstructionDelivery::Withdrawn
            );
            let state: String = read(
                &f,
                &format!(
                    "SELECT state FROM lane_notifications WHERE lane_id='{}' AND event_kind='future_kind'",
                    answered.lane_id
                ),
            );
            assert_eq!(state, "obsolete");
        })
        .await;
}
