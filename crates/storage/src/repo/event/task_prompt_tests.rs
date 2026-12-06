//! `Lifecycle/TaskPromptPublished`: its long `prompt` / `user_text` strings are bodies in
//! `content_blobs` while the payload stays a TEXT JSON, and what every reader sees.

use event_bus::{EventKind, LifecycleEvent, MessageEvent};
use rusqlite::{Connection, params};

use super::body_tests::{
    append, assert_accounting, count, damage_blob, database, event_at, format_of, noise,
};
use super::deferred::{
    BodyFailureClass, BodyRef, DeferredRow, for_each_event_ordered_deferred, resolve_bodies,
};
use super::{
    EventAccounting, append_event, first_pass, list_after, list_all_ordered, list_by_session,
    row_to_plain_event,
};
use crate::body_ref::BodyToken;
use crate::body_store::PRODUCTION_OWNERS;
use crate::inspect::{EventScope, InspectEventsOptions};
use crate::repo::content_blobs::{BodyScope, check_bodies};
use crate::{HardLimits, LimitKind, StorageError};

fn prompt_event(run: &str, prompt: &str, user_text: Option<&str>, skills: &[&str]) -> EventKind {
    LifecycleEvent::TaskPromptPublished {
        run_id: run.into(),
        parent_run_id: Some("parent".into()),
        agent_name: "worker".into(),
        role: "Worker".into(),
        prompt: prompt.into(),
        user_text: user_text.map(Into::into),
        skills: skills.iter().map(|skill| (*skill).to_owned()).collect(),
    }
    .into()
}

fn text_of(conn: &Connection, id: i64, path: &str) -> Option<String> {
    conn.query_row(
        "SELECT json_extract(payload, ?2) FROM events WHERE id = ?1",
        params![id, path],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn long_prompts_are_bodies_while_the_payload_stays_a_text_json_that_sql_can_read() {
    // Given: prompts of every shape the runtime publishes.
    let database = database();
    let mut accounting = EventAccounting::default();
    let long_a = noise(1, 6_000);
    let long_b = noise(2, 3_000);
    let cases: Vec<(EventKind, i64)> = vec![
        (prompt_event("run-1", "short prompt", None, &[]), 0),
        (prompt_event("run-2", &long_a, None, &[]), 1),
        // `@skill` expansion: the prompt holds the skill body, the user typed a short text.
        (
            prompt_event(
                "run-3",
                &long_b,
                Some("fix the \"bug\"\n\t\\ now"),
                &["a", "b"],
            ),
            1,
        ),
        (prompt_event("run-4", &long_a, Some(&long_a), &[]), 1),
        (
            prompt_event("run-5", &noise(3, 2_400), Some(&noise(4, 2_100)), &["s"]),
            1,
        ),
        // A text that looks like a token is escaped and still round-trips.
        (prompt_event("run-6", "\u{e000}not a token", None, &[]), 1),
        (prompt_event("run-7", &"あ".repeat(682), None, &[]), 0),
    ];

    // When: they are appended.
    let ids: Vec<i64> = cases
        .iter()
        .enumerate()
        .map(|(n, (kind, _))| append(&database, &mut accounting, kind.clone(), n as u64 + 1))
        .collect();

    // Then: the payload is TEXT whatever its size, the columns and the plain fields stay.
    for ((kind, expected), id) in cases.iter().zip(&ids) {
        let EventKind::Lifecycle(LifecycleEvent::TaskPromptPublished {
            run_id,
            skills,
            prompt,
            ..
        }) = kind
        else {
            unreachable!();
        };
        assert_eq!(format_of(&database.conn, *id), *expected, "{run_id}");
        let storage_class: String = database
            .conn
            .query_row(
                "SELECT typeof(payload) FROM events WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(storage_class, "text", "{run_id}");
        let row_columns: (String, String, String) = database
            .conn
            .query_row(
                "SELECT kind, subkind, run_id FROM events WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            row_columns,
            (
                "Lifecycle".into(),
                "TaskPromptPublished".into(),
                run_id.clone()
            )
        );
        let base = "$.payload.payload";
        assert_eq!(
            text_of(&database.conn, *id, &format!("{base}.run_id")).as_deref(),
            Some(run_id.as_str())
        );
        assert_eq!(
            text_of(&database.conn, *id, &format!("{base}.parent_run_id")).as_deref(),
            Some("parent")
        );
        assert_eq!(
            text_of(&database.conn, *id, &format!("{base}.role")).as_deref(),
            Some("Worker")
        );
        assert_eq!(
            text_of(&database.conn, *id, &format!("{base}.agent_name")).as_deref(),
            Some("worker")
        );
        let stored_skills = text_of(&database.conn, *id, &format!("{base}.skills"));
        assert_eq!(
            stored_skills
                .as_deref()
                .map(|text| text.parse::<serde_json::Value>().unwrap()),
            (!skills.is_empty()).then(|| serde_json::json!(skills))
        );
        let stored_prompt = text_of(&database.conn, *id, &format!("{base}.prompt")).unwrap();
        assert_eq!(
            stored_prompt.starts_with('\u{e000}'),
            *expected == 1,
            "{run_id}: the prompt is a token exactly when it is a body"
        );
        if *expected == 1 {
            assert_ne!(&stored_prompt, prompt);
            assert!(
                count(
                    &database.conn,
                    &format!("SELECT OCTET_LENGTH(payload) FROM events WHERE id = {id}")
                ) < 700
            );
        }
    }

    // And: every reader returns the original events.
    let originals: Vec<EventKind> = cases.iter().map(|(kind, _)| kind.clone()).collect();
    let read = list_by_session(&database.conn, "s1").unwrap();
    assert_eq!(
        read.iter()
            .map(|stored| stored.event.kind.clone())
            .collect::<Vec<_>>(),
        originals
    );
    assert_eq!(list_all_ordered(&database.conn).unwrap(), read);
    let page = list_after(&database.conn, 0, 100, None).unwrap();
    assert_eq!(page.events, read);
    assert_eq!(page.last_id, *ids.last().unwrap());
    let mut isolated = Vec::new();
    let mut failures = Vec::new();
    first_pass::for_each_isolated(
        &database.conn,
        i64::MAX,
        |stored| isolated.push(stored),
        |id, _, reason| failures.push((id, reason.to_owned())),
    )
    .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(isolated, read);
    assert!(
        check_bodies(&database.conn, PRODUCTION_OWNERS, BodyScope::All, true)
            .unwrap()
            .is_ok()
    );
    assert_accounting(&database.conn);
}

#[test]
fn an_identical_body_is_stored_once_and_charged_once() {
    // Given: the same long text as two prompts' bodies and as a message.
    let database = database();
    let mut accounting = EventAccounting::default();
    let body = noise(7, 5_000);
    let first = append(
        &database,
        &mut accounting,
        prompt_event("run-1", &body, Some(&body), &[]),
        1,
    );
    let second = append(
        &database,
        &mut accounting,
        prompt_event("run-2", &body, None, &[]),
        2,
    );
    let message = append(
        &database,
        &mut accounting,
        MessageEvent::MessageCompleted {
            run_id: "run-2".into(),
            text: body.clone(),
        }
        .into(),
        3,
    );

    // Then: one blob holds it, and only the event that created it carries its bytes.
    assert_eq!(
        count(&database.conn, "SELECT COUNT(*) FROM content_blobs"),
        1
    );
    let charged = |id: i64| {
        count(
            &database.conn,
            &format!("SELECT blob_bytes FROM events WHERE id = {id}"),
        )
    };
    assert!(charged(first) > 0);
    assert_eq!((charged(second), charged(message)), (0, 0));
    assert_eq!(
        count(
            &database.conn,
            "SELECT COUNT(*) FROM content_blob_refs_event"
        ),
        3
    );
    assert_accounting(&database.conn);
}

#[test]
fn secret_guard_and_the_plain_size_limit_look_at_the_whole_prompt_and_a_failure_leaves_nothing() {
    let database = database();
    let mut accounting = EventAccounting::default();
    let before = accounting.clone();
    let rows = |table: &str| count(&database.conn, &format!("SELECT COUNT(*) FROM {table}"));

    // A secret inside the long prompt, and inside the long user text, is refused.
    let secret = format!(
        "{} {} {}",
        noise(1, 3_000),
        ["sk", "-", &"a1B2".repeat(12)].concat(),
        noise(2, 3_000)
    );
    for kind in [
        prompt_event("run-1", &secret, None, &[]),
        prompt_event("run-1", "ok", Some(&secret), &[]),
    ] {
        let error = append_event(
            &database.conn,
            Some("s1"),
            &event_at(kind, 1),
            &HardLimits::default(),
            &mut accounting,
        )
        .unwrap_err();
        assert!(
            matches!(error, StorageError::SecretDetected { .. }),
            "{error:?}"
        );
    }

    // The size limit is the plain size: a prompt whose container would fit is refused.
    let limits = HardLimits {
        max_event_bytes: 4_000,
        ..HardLimits::default()
    };
    let error = append_event(
        &database.conn,
        Some("s1"),
        &event_at(prompt_event("run-1", &noise(3, 5_000), None, &[]), 2),
        &limits,
        &mut accounting,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        StorageError::LimitExceeded {
            limit: LimitKind::EventSize,
            ..
        }
    ));

    // The blob that would be created is rolled back with a failed quota check.
    let limits = HardLimits {
        max_session_bytes: 2_000,
        ..HardLimits::default()
    };
    let error = append_event(
        &database.conn,
        Some("s1"),
        &event_at(prompt_event("run-1", &noise(5, 20_000), None, &[]), 3),
        &limits,
        &mut accounting,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        StorageError::LimitExceeded {
            limit: LimitKind::SessionSize,
            ..
        }
    ));
    for table in ["events", "content_blobs", "content_blob_refs_event"] {
        assert_eq!(rows(table), 0, "{table}");
    }
    assert_eq!(accounting, before);
}

#[test]
fn a_prompt_whose_blob_is_lost_costs_that_row_only_and_is_named() {
    for how in ["missing", "corrupt"] {
        // Given: a healthy prompt, a prompt whose blob is damaged, and a healthy one.
        let database = database();
        let mut accounting = EventAccounting::default();
        let (good_a, lost, good_c) = (noise(10, 4_000), noise(11, 4_000), noise(12, 4_000));
        let a = append(
            &database,
            &mut accounting,
            prompt_event("run-a", &good_a, None, &[]),
            1,
        );
        let b = append(
            &database,
            &mut accounting,
            prompt_event("run-b", &lost, None, &[]),
            2,
        );
        let c = append(
            &database,
            &mut accounting,
            prompt_event("run-c", &good_c, None, &[]),
            3,
        );
        damage_blob(&database.conn, &lost, how);

        // Then: the whole-log readers pass the lost row over and go on to the next ones.
        let ids = |events: Vec<super::StoredEvent>| events.iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(ids(list_by_session(&database.conn, "s1").unwrap()), [a, c]);
        assert_eq!(ids(list_all_ordered(&database.conn).unwrap()), [a, c]);
        let page = list_after(&database.conn, 0, 10, None).unwrap();
        assert_eq!(ids(page.events), [a, c]);
        assert_eq!((page.last_id, page.scanned), (c, 3));
        let mut matching = Vec::new();
        database
            .for_each_event_matching(&[("Lifecycle", None)], |stored| matching.push(stored.id))
            .unwrap();
        assert_eq!(matching, [a, c]);

        // And: the isolated reader names the row and the reason, and goes on.
        let mut seen = Vec::new();
        let mut failures = Vec::new();
        first_pass::for_each_isolated(
            &database.conn,
            i64::MAX,
            |stored| seen.push(stored.id),
            |id, run, reason| failures.push((id, run.map(str::to_owned), reason.to_owned())),
        )
        .unwrap();
        assert_eq!(seen, [a, c]);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(
            (failures[0].0, failures[0].1.as_deref()),
            (b, Some("run-b"))
        );
        assert!(
            failures[0].2.contains(&format!("event {b}")),
            "{}",
            failures[0].2
        );

        // And: the deferred reader hands all three over and resolves each body on its own.
        let mut rows = Vec::new();
        for_each_event_ordered_deferred(&database.conn, i64::MAX, |row| rows.push(row)).unwrap();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| matches!(row, DeferredRow::Event(_))));
        let refs: Vec<BodyRef> = [&good_a, &lost, &good_c]
            .into_iter()
            .map(|text| BodyRef::from(BodyToken::of(text)))
            .collect();
        let resolved = resolve_bodies(&database.conn, &refs).unwrap();
        assert_eq!(resolved[0].as_ref().unwrap(), &good_a);
        assert_eq!(resolved[2].as_ref().unwrap(), &good_c);
        assert_eq!(
            resolved[1].as_ref().unwrap_err().class,
            if how == "missing" {
                BodyFailureClass::Missing
            } else {
                BodyFailureClass::Corrupt
            }
        );

        // And: inspect reports the broken row's reason and shows the others resolved.
        let (events, _) = database
            .inspect_events_with(
                EventScope::Window {
                    from_ns: 0,
                    to_ns: i64::MAX,
                },
                10,
                InspectEventsOptions::default(),
            )
            .unwrap();
        assert_eq!(events.len(), 3);
        assert!(events[0].body_error.is_none() && events[2].body_error.is_none());
        let reason = events[1].body_error.as_deref().expect("a reason");
        assert!(reason.contains(&format!("event {b}")), "{reason}");
        assert!(
            !check_bodies(&database.conn, PRODUCTION_OWNERS, BodyScope::All, true)
                .unwrap()
                .is_ok()
        );
    }
}

#[test]
fn a_tokenized_prompt_is_never_decoded_as_a_plain_event() {
    let database = database();
    let mut accounting = EventAccounting::default();
    let tokenized = append(
        &database,
        &mut accounting,
        prompt_event("run-1", &noise(1, 4_000), None, &[]),
        1,
    );
    let inline = append(
        &database,
        &mut accounting,
        prompt_event("run-2", "short", None, &[]),
        2,
    );
    let other = append(
        &database,
        &mut accounting,
        LifecycleEvent::Started {
            session_id: "s1".into(),
        }
        .into(),
        3,
    );
    let plain = |id: i64| {
        database
            .conn
            .query_row(
                "SELECT id,session_id,schema_version,monotonic_ns,wall_clock_ns,kind,payload \
                 FROM events WHERE id = ?1",
                [id],
                |row| Ok(row_to_plain_event(row)),
            )
            .unwrap()
    };

    // The reader that has no `body_format` refuses the row instead of returning a token.
    assert!(plain(tokenized).is_err());
    assert!(plain(inline).is_err());
    assert!(plain(other).is_ok());

    // And the task-retention queries select Lifecycle rows by `task_id`, which no prompt has.
    assert_eq!(
        count(
            &database.conn,
            "SELECT COUNT(*) FROM events WHERE kind = 'Lifecycle' AND json_valid(payload) \
             AND json_type(payload, '$.payload.payload.task_id') IS NOT NULL \
             AND subkind = 'TaskPromptPublished'"
        ),
        0
    );
}
