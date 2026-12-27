use super::Role;
use super::read::{Availability, Descriptor, Direction};
use crate::repo::event::{EventAccounting, append_event};
use crate::{Database, HardLimits};
use event_bus::{Event, EventKind, LifecycleEvent, PresentedInput, PresentedInputKind};
use rusqlite::params;

struct FixedClock;
impl super::build::Clock for FixedClock {
    fn now_ns(&self) -> i64 {
        0
    }
}

fn thread(db: &Database, thread: &str, run: &str, escalated_from: Option<&str>) {
    db.conn
        .execute(
            "INSERT INTO threads(thread_id,root_run_id,escalation_source_run_id,created_at_ns,updated_at_ns,source)
             VALUES (?1,?2,?3,0,0,'runtime')",
            params![thread, run, escalated_from],
        )
        .unwrap();
    db.conn
        .execute(
            "INSERT INTO thread_runs VALUES (?1,?2,?1,0)",
            params![run, thread],
        )
        .unwrap();
}

/// The lane `lane-{run}` as opened by `run-lead` in `lead-thread`.
fn lane(db: &Database, run: &str, thread: &str, seed: &str) {
    db.conn
        .execute(
            "INSERT INTO lanes(lane_id,thread_id,origin_thread_id,origin_run_id,creation_key,
                 request_hash,scope,policy,management_revision,brief_json,brief_revision,
                 start_seed,created_at_ns,updated_at_ns,last_activity_at_ns)
             VALUES (?1,?2,'lead-thread','run-lead',?1,'hash','lane','detached',1,'{}',1,?3,0,0,0)",
            params![format!("lane-{run}"), thread, seed],
        )
        .unwrap();
}

fn seed(run: &str) -> String {
    format!(r#"{{"run_id":"{run}","project_root":null}}"#)
}

fn publish(db: &Database, run: &str, parent: Option<&str>, prompt: &str) {
    let kind: EventKind = LifecycleEvent::TaskPromptPublished {
        run_id: run.into(),
        parent_run_id: parent.map(Into::into),
        agent_name: "worker".into(),
        role: "Worker".into(),
        prompt: prompt.into(),
        user_text: None,
        skills: vec![],
    }
    .into();
    append_event(
        &db.conn,
        None,
        &Event::new(kind),
        &HardLimits::default(),
        &mut EventAccounting::default(),
    )
    .unwrap();
}

fn indexed(db: &Database, run: &str) -> Vec<(String, usize)> {
    db.conn
        .prepare("SELECT role,encoded_len FROM history_messages WHERE run_id=?1 ORDER BY ordinal")
        .unwrap()
        .query_map([run], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn page(db: &Database, thread: &str) -> Vec<Descriptor> {
    let snapshot = db.history_snapshot(thread, None).unwrap().unwrap();
    let prepared = match snapshot
        .prepare(snapshot.latest, Direction::Forward)
        .unwrap()
    {
        Availability::Indexed(prepared) => prepared,
        Availability::Legacy(reason) => panic!("not indexed: {reason}"),
    };
    prepared
        .page(Direction::Forward, None, 50, 768 * 1024)
        .unwrap()
        .items
}

fn rebuild(db: &Database, run: &str) {
    db.conn
        .execute(
            "UPDATE history_run_state SET phase=0,generation=generation+1 WHERE run_id=?1",
            [run],
        )
        .unwrap();
    for _ in 0..32 {
        if db
            .history_build_step(run, Default::default(), &FixedClock)
            .unwrap()
            .ready
        {
            return;
        }
    }
    panic!("{run} does not finish its rebuild");
}

/// The one row of `run`, after checking that the index written at append time, a rebuild and
/// the rows re-derived from the events all agree on it.
fn shown(db: &Database, thread: &str, run: &str) -> (Role, Option<PresentedInput>) {
    let appended = indexed(db, run);
    let descriptors = page(db, thread);
    assert_eq!((appended.len(), descriptors.len()), (1, 1), "{run}");
    let row = &descriptors[0];
    assert_eq!(
        appended[0],
        (
            row.role.as_str().to_owned(),
            serde_json::to_vec(row).unwrap().len()
        ),
        "{run}"
    );
    rebuild(db, run);
    assert_eq!(indexed(db, run), appended, "{run} rebuilt");
    assert_eq!(
        serde_json::to_value(page(db, thread)).unwrap(),
        serde_json::to_value(&descriptors).unwrap(),
        "{run} rebuilt"
    );
    (row.role, row.agent_input.clone())
}

fn source(
    kind: PresentedInputKind,
    lane: Option<&str>,
    run: Option<&str>,
    thread: Option<&str>,
) -> PresentedInput {
    PresentedInput {
        kind,
        topic: None,
        summary: None,
        sender_run_id: run.map(Into::into),
        sender_thread_id: thread.map(Into::into),
        lane_id: lane.map(Into::into),
        item_id: None,
        truncated_from_bytes: None,
    }
}

fn long() -> String {
    "a long delegated task ".repeat(400)
}

// Given: a child's prompt, inline and long enough to be stored as a body
// Then: it is the parent's task, summarized only when the text is at hand and is no header
#[test]
fn a_prompt_with_a_parent_is_the_parents_task() {
    for (run, prompt, summary) in [
        (
            "run-1",
            "\nFix the parser\nDetails".to_owned(),
            Some("Fix the parser"),
        ),
        ("run-2", long(), None),
        ("run-3", "[lane brief]\n{}".to_owned(), None),
        ("run-4", "{\"lane_instruction\":{}}".to_owned(), None),
    ] {
        let db = Database::open_in_memory().unwrap();
        thread(&db, "thread", run, None);
        publish(&db, run, Some("run-0"), &prompt);
        let mut expected = source(PresentedInputKind::TaskPrompt, None, Some("run-0"), None);
        expected.summary = summary.map(Into::into);
        assert_eq!(
            shown(&db, "thread", run),
            (Role::AgentInput, Some(expected)),
            "{run}"
        );
    }
}

// Given: the lane of the run, seeded with it, and a prompt inline or stored as a body
// Then: the prompt is a lane brief from the lead, with no summary taken from its text
#[test]
fn the_prompt_of_a_lane_root_is_the_lane_brief() {
    for (run, prompt) in [
        ("run-1", "[lane]\n{\"objective\":\"x\"}".to_owned()),
        ("run-2", long()),
    ] {
        let db = Database::open_in_memory().unwrap();
        let thread_id = format!("lane-thread-{run}");
        thread(&db, &thread_id, run, None);
        lane(&db, run, &thread_id, &seed(run));
        publish(&db, run, None, &prompt);
        let expected = source(
            PresentedInputKind::LaneBrief,
            Some(&format!("lane-{run}")),
            Some("run-lead"),
            Some("lead-thread"),
        );
        assert_eq!(
            shown(&db, &thread_id, run),
            (Role::AgentInput, Some(expected)),
            "{run}"
        );
    }
}

// Given: a hand-off, which also has a lane seeded with the new run
// Then: it is shown as a hand-off, not as a lane brief
#[test]
fn a_hand_off_is_decided_before_its_lane_seed() {
    let db = Database::open_in_memory().unwrap();
    let escalation = event_bus::escalation_thread_id("run-1");
    thread(&db, &escalation, "run-1", Some("run-source"));
    lane(&db, "run-1", &escalation, &seed("run-1"));
    publish(&db, "run-1", None, "original request");
    let expected = source(
        PresentedInputKind::Handoff,
        Some("lane-run-1"),
        Some("run-lead"),
        Some("lead-thread"),
    );
    assert_eq!(
        shown(&db, &escalation, "run-1"),
        (Role::AgentInput, Some(expected))
    );
}

// Given: a hand-off recorded before hand-offs had lanes
// Then: its thread alone says where the prompt came from
#[test]
fn a_hand_off_without_a_lane_is_known_by_its_thread() {
    let db = Database::open_in_memory().unwrap();
    let escalation = event_bus::escalation_thread_id("run-1");
    thread(&db, &escalation, "run-1", Some("run-source"));
    publish(&db, "run-1", None, "original request");
    let expected = source(PresentedInputKind::Handoff, None, Some("run-source"), None);
    assert_eq!(
        shown(&db, &escalation, "run-1"),
        (Role::AgentInput, Some(expected))
    );
}

// Given: a root whose text imitates a lane brief, next to another run's unreadable lane, and a
//        root whose own lane was seeded with another run
// Then: both stay the user's words
#[test]
fn a_parent_less_prompt_with_no_record_of_its_own_stays_the_users() {
    let db = Database::open_in_memory().unwrap();
    thread(&db, "chat", "run-1", None);
    thread(&db, "other", "run-2", None);
    lane(&db, "run-9", "lane-thread-run-9", "not json");
    lane(&db, "run-2", "other", &seed("run-7"));
    publish(&db, "run-1", None, "[lane]\n{\"lane_id\":\"lane-run-1\"}");
    publish(&db, "run-2", None, "a new request");
    assert_eq!(shown(&db, "chat", "run-1"), (Role::User, None));
    assert_eq!(shown(&db, "other", "run-2"), (Role::User, None));
}

// Given: the run's own lane, whose seed cannot be read
// Then: the prompt is still not the user's, with the ids the lane row does give
#[test]
fn an_unreadable_seed_of_the_runs_own_lane_is_still_a_lane_brief() {
    let db = Database::open_in_memory().unwrap();
    thread(&db, "lane-thread-run-1", "run-1", None);
    lane(&db, "run-1", "lane-thread-run-1", "not json");
    publish(&db, "run-1", None, "do it");
    let expected = source(
        PresentedInputKind::LaneBrief,
        Some("lane-run-1"),
        Some("run-lead"),
        Some("lead-thread"),
    );
    assert_eq!(
        shown(&db, "lane-thread-run-1", "run-1"),
        (Role::AgentInput, Some(expected))
    );
}

#[test]
fn the_agent_input_role_round_trips_its_stored_name() {
    assert_eq!(
        Role::parse(Role::AgentInput.as_str()),
        Some(Role::AgentInput)
    );
    assert_eq!(
        serde_json::to_value(Role::AgentInput).unwrap(),
        Role::AgentInput.as_str()
    );
}

// Given: a kind written by a newer build
// Then: it decodes as `Other` instead of making its row unreadable
#[test]
fn an_unknown_presented_kind_decodes_as_other() {
    let decoded: PresentedInput = serde_json::from_str(r#"{"kind":"from_the_future"}"#).unwrap();
    assert_eq!(decoded.kind, PresentedInputKind::Other);
}
