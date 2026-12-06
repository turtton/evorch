//! `ToolStarted` and `ToolCompleted` payloads are compressed from 256 stored bytes, every other
//! kind from 2 KiB, and rows written either way read back together.

use std::time::{Duration, UNIX_EPOCH};

use event_bus::{Event, EventMeta, ToolEvent};
use rusqlite::Connection;
use rusqlite::types::Value;

use super::deferred::{DeferredRow, StoredEventFailureReason, for_each_event_ordered_deferred};
use super::{
    EventAccounting, TOOL_EVENT_MIN_COMPRESSED_BYTES, append_event, encode_payload, list_by_session,
};
use crate::codec::tests::varied_text;
use crate::codec::{Encoded, text_column};
use crate::inspect::EventScope;
use crate::{Database, HardLimits, StorageConfig};

fn event_at(kind: impl Into<event_bus::EventKind>, nanos: u64) -> Event {
    Event {
        meta: EventMeta {
            schema_version: event_bus::SCHEMA_VERSION,
            monotonic: Duration::from_nanos(nanos),
            wall_clock: UNIX_EPOCH + Duration::from_nanos(nanos),
        },
        kind: kind.into(),
    }
}

fn started(tool_name: &str, call: &str, run: &str, input: String, nanos: u64) -> Event {
    started_with(
        tool_name,
        call,
        run,
        serde_json::Value::String(input),
        nanos,
    )
}

fn started_with(
    tool_name: &str,
    call: &str,
    run: &str,
    input: serde_json::Value,
    nanos: u64,
) -> Event {
    event_at(
        ToolEvent::ToolStarted {
            tool_name: tool_name.into(),
            call_id: call.into(),
            input: Some(input),
            run_id: Some(run.into()),
            parent_call_id: None,
        },
        nanos,
    )
}

fn completed(tool_name: &str, call: &str, run: &str, output: String, nanos: u64) -> Event {
    event_at(
        ToolEvent::ToolCompleted {
            tool_name: tool_name.into(),
            call_id: call.into(),
            is_error: false,
            output: Some(output),
            detail: None,
            run_id: Some(run.into()),
            parent_call_id: None,
        },
        nanos,
    )
}

fn open_with_session(connection: &Connection) {
    connection
        .execute(
            "INSERT OR IGNORE INTO sessions (id, status, created_at_ns, updated_at_ns) \
             VALUES ('s1', 'running', 0, 0)",
            [],
        )
        .unwrap();
}

fn append(connection: &Connection, accounting: &mut EventAccounting, event: &Event) -> i64 {
    append_event(
        connection,
        Some("s1"),
        event,
        &HardLimits::default(),
        accounting,
    )
    .unwrap()
    .id
}

fn stored(connection: &Connection, id: i64) -> Value {
    connection
        .query_row("SELECT payload FROM events WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .unwrap()
}

fn class(connection: &Connection, id: i64) -> &'static str {
    match stored(connection, id) {
        Value::Text(_) => "text",
        Value::Blob(_) => "blob",
        other => panic!("unexpected payload value {other:?}"),
    }
}

fn plaintext(connection: &Connection, id: i64) -> String {
    connection
        .query_row("SELECT payload FROM events WHERE id = ?1", [id], |row| {
            text_column(row, 0)
        })
        .unwrap()
}

fn body_format(connection: &Connection, id: i64) -> i64 {
    connection
        .query_row(
            "SELECT body_format FROM events WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
}

fn is_compressed(encoded: &Encoded<'_>) -> bool {
    matches!(encoded, Encoded::Compressed(_))
}

#[test]
fn the_bound_is_256_stored_bytes_for_the_two_tool_events_and_2_kib_for_everything_else() {
    assert_eq!(TOOL_EVENT_MIN_COMPRESSED_BYTES, 256);
    let of = |len: usize| "a".repeat(len);

    // Given/When/Then: the two Tool events switch at exactly 255 / 256 bytes ...
    for subkind in ["ToolStarted", "ToolCompleted"] {
        assert!(!is_compressed(&encode_payload("Tool", subkind, &of(255))));
        assert!(is_compressed(&encode_payload("Tool", subkind, &of(256))));
    }
    // ... other compressible kinds, including other Tool events, keep switching at 2047 / 2048 ...
    for (kind, subkind) in [
        ("Tool", "ArtifactsPresented"),
        ("Message", "MessageCompleted"),
        ("compaction", "Compacted"),
    ] {
        assert!(
            !is_compressed(&encode_payload(kind, subkind, &of(2047))),
            "{kind}/{subkind} at 2047"
        );
        assert!(
            is_compressed(&encode_payload(kind, subkind, &of(2048))),
            "{kind}/{subkind} at 2048"
        );
    }
    // ... and a kind that is not compressible stays TEXT whatever its length, including the
    // tokenized task prompt and the approvals that SQL reads inside.
    for (kind, subkind) in [
        ("Lifecycle", "TaskPromptPublished"),
        ("Tool", "ApprovalRequested"),
        ("Tool", "ApprovalResolved"),
        ("Tool", "ExecutionDenied"),
        ("AgentMessage", "Delivered"),
    ] {
        assert!(
            !is_compressed(&encode_payload(kind, subkind, &of(4096))),
            "{kind}/{subkind} must stay TEXT"
        );
    }
}

#[test]
fn appended_tool_events_are_stored_by_their_stored_length_for_inline_and_tokenized_rows() {
    // Given: the four combinations of body format and stored length around the bound.
    let database = Database::open_in_memory().unwrap();
    let connection = &database.conn;
    open_with_session(connection);
    let mut accounting = EventAccounting::default();
    let long_name = "shell-".repeat(50);
    let events = [
        // inline, short
        (
            started("shell", "c0", "run-a", varied_text(40, 1), 1),
            0,
            "text",
        ),
        // inline, long
        (
            started("shell", "c1", "run-a", varied_text(500, 2), 2),
            0,
            "blob",
        ),
        // tokenized (the output is longer than the token threshold), short skeleton
        (
            completed("t", "c2", "run-a", varied_text(2600, 3), 3),
            1,
            "text",
        ),
        // tokenized, long skeleton
        (
            completed(&long_name, "c3", "run-a", varied_text(2600, 4), 4),
            1,
            "blob",
        ),
    ];

    // When: they are appended and read back.
    let ids: Vec<i64> = events
        .iter()
        .map(|(event, ..)| append(connection, &mut accounting, event))
        .collect();
    let read = list_by_session(connection, "s1").unwrap();

    // Then: the representation follows the length of what is stored, whatever the format, the
    // read-back events are the originals, and the stored plaintext is on the right side of 256.
    assert_eq!(
        read.iter().map(|row| &row.event).collect::<Vec<_>>(),
        events.iter().map(|(event, ..)| event).collect::<Vec<_>>()
    );
    for (id, (_, format, expected)) in ids.iter().zip(&events) {
        assert_eq!(body_format(connection, *id), *format, "format of {id}");
        assert_eq!(class(connection, *id), *expected, "class of {id}");
        let text = plaintext(connection, *id);
        assert_eq!(
            text.len() >= TOOL_EVENT_MIN_COMPRESSED_BYTES,
            *expected == "blob",
            "stored plaintext of {id} is {} bytes",
            text.len()
        );
        match (
            stored(connection, *id),
            encode_payload("Tool", "ToolStarted", &text),
        ) {
            (Value::Blob(bytes), Encoded::Compressed(expected)) => assert_eq!(bytes, expected),
            (Value::Text(text_value), Encoded::Plain(expected)) => {
                assert_eq!(text_value, expected);
            }
            (other, _) => panic!("row {id} is not what the writer policy stores: {other:?}"),
        }
    }
}

#[test]
fn text_rows_of_an_older_writer_and_new_blob_rows_share_a_call_across_a_reopen() {
    // Given: a database file whose first rows were stored the way the previous version did:
    // an inline start and a tokenized completion as TEXT, and a large compressed completion.
    let directory = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: directory.path().join("mixed.db"),
        ..Default::default()
    };
    let (legacy_start, legacy_tokenized, large);
    let first_start = started("shell", "call-1", "run-a", varied_text(500, 5), 1);
    let first_tokenized = completed("shell", "call-0", "run-a", varied_text(2600, 6), 2);
    let first_large = started_with(
        "shell",
        "call-2",
        "run-a",
        serde_json::Value::Array(vec![
            serde_json::Value::String("large output\n".repeat(120));
            4
        ]),
        3,
    );
    {
        let database = Database::open(&config).unwrap();
        open_with_session(&database.conn);
        let mut accounting = EventAccounting::default();
        legacy_start = append(&database.conn, &mut accounting, &first_start);
        legacy_tokenized = append(&database.conn, &mut accounting, &first_tokenized);
        large = append(&database.conn, &mut accounting, &first_large);
        for id in [legacy_start, legacy_tokenized] {
            let text = plaintext(&database.conn, id);
            database
                .conn
                .execute(
                    "UPDATE events SET payload = ?1 WHERE id = ?2",
                    rusqlite::params![text, id],
                )
                .unwrap();
            assert_eq!(class(&database.conn, id), "text");
        }
        assert_eq!(class(&database.conn, large), "blob");
    }

    // When: the file is reopened and the run goes on: the open call completes, and a next call
    // starts and completes.
    let database = Database::open(&config).unwrap();
    let mut accounting = EventAccounting::default();
    let completion = completed("shell", "call-1", "run-a", varied_text(400, 7), 4);
    let next_start = started("shell", "call-3", "run-a", varied_text(300, 8), 5);
    let next_completion = completed("shell", "call-3", "run-a", varied_text(60, 9), 6);
    let completion_id = append(&database.conn, &mut accounting, &completion);
    let next_start_id = append(&database.conn, &mut accounting, &next_start);
    let next_completion_id = append(&database.conn, &mut accounting, &next_completion);

    // Then: old TEXT rows stay as they were, new rows follow the new bound, and one read sees
    // all of them in order, equal to what was written.
    let ids = [
        legacy_start,
        legacy_tokenized,
        large,
        completion_id,
        next_start_id,
        next_completion_id,
    ];
    let classes: Vec<_> = ids.iter().map(|id| class(&database.conn, *id)).collect();
    assert_eq!(classes, ["text", "text", "blob", "blob", "blob", "text"]);
    let events = [
        &first_start,
        &first_tokenized,
        &first_large,
        &completion,
        &next_start,
        &next_completion,
    ];
    let read = list_by_session(&database.conn, "s1").unwrap();
    assert_eq!(
        read.iter().map(|row| &row.event).collect::<Vec<_>>(),
        events
    );
    assert_eq!(
        read.iter().map(|row| row.id).collect::<Vec<_>>(),
        ids.to_vec()
    );
}

#[test]
fn a_small_corrupt_blob_is_one_failed_row_that_neither_stops_the_log_nor_hides_its_id() {
    // Given: a healthy start, a small BLOB that claims to be a zstd frame but is not one, and a
    // healthy completion that follows.
    let database = Database::open_in_memory().unwrap();
    let connection = &database.conn;
    open_with_session(connection);
    let mut accounting = EventAccounting::default();
    let first = append(
        connection,
        &mut accounting,
        &started("shell", "call-1", "run-a", varied_text(500, 10), 1),
    );
    let mut frame = vec![0x28, 0xB5, 0x2F, 0xFD];
    frame.extend_from_slice(b"not a frame");
    connection
        .execute(
            "INSERT INTO events (session_id, schema_version, monotonic_ns, wall_clock_ns, kind, \
             payload, subkind, run_id) VALUES ('s1', ?1, 2, 2, 'Tool', ?2, 'ToolCompleted', 'run-b')",
            rusqlite::params![event_bus::SCHEMA_VERSION, frame],
        )
        .unwrap();
    let broken = connection.last_insert_rowid();
    let last = append(
        connection,
        &mut accounting,
        &completed("shell", "call-1", "run-a", varied_text(400, 11), 3),
    );
    assert_eq!(class(connection, last), "blob");

    // When: the log is read in sequence, the ordinary reader lists the session, and the window is
    // inspected.
    let mut rows = Vec::new();
    for_each_event_ordered_deferred(connection, i64::MAX, |row| rows.push(row)).unwrap();
    let (inspected, _) = database
        .inspect_events(
            EventScope::Window {
                from_ns: 0,
                to_ns: i64::MAX,
            },
            10,
        )
        .unwrap();

    // Then: the failure keeps its place with its id, run and the reason, the rows around it
    // are events, the ordinary readers pass the row over as any undecodable row, and inspect
    // names it as undecodable.
    assert_eq!(rows.len(), 3);
    assert!(matches!(&rows[0], DeferredRow::Event(event) if event.id == first));
    let DeferredRow::Failed(failure) = &rows[1] else {
        panic!("the broken row must be a failure: {rows:?}");
    };
    assert_eq!(failure.id, broken);
    assert_eq!(failure.run_id.as_deref(), Some("run-b"));
    assert_eq!(failure.subkind.as_deref(), Some("ToolCompleted"));
    assert!(matches!(
        failure.reason,
        StoredEventFailureReason::Payload(_)
    ));
    assert!(matches!(&rows[2], DeferredRow::Event(event) if event.id == last));
    let readable: Vec<_> = list_by_session(connection, "s1")
        .unwrap()
        .iter()
        .map(|row| row.id)
        .collect();
    assert_eq!(readable, [first, last]);
    let row = inspected.iter().find(|event| event.id == broken).unwrap();
    assert!(
        row.payload["undecodable"].is_string(),
        "inspect must show why: {row:?}"
    );
}
