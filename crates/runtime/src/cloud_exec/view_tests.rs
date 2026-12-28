use super::*;

fn stored(call_id: &str, parent: Option<&str>, interruption: &str) -> CloudDispatch {
    CloudDispatch {
        record_id: format!("record-{call_id}"),
        run_id: "run".into(),
        interruption: interruption.into(),
        call_id: call_id.into(),
        parent_call_id: parent.map(str::to_owned),
        tool: "read".into(),
        env_id: "env".into(),
        incarnation: 7,
        recorded_at_ns: 1,
    }
}

fn row(call_id: &str, parent: Option<&str>, interruption: &str) -> JournalRow {
    JournalRow {
        entry: DispatchEntry {
            record_id: format!("record-{call_id}"),
            key: SessionKey {
                env: EnvironmentId::new("env"),
                incarnation: Incarnation(7),
            },
            run_id: "run".into(),
            call_id: call_id.into(),
            parent_call_id: parent.map(str::to_owned),
            tool: "read".into(),
        },
        interruption: InterruptionId::new(interruption),
    }
}

// Given: readable rows between an unreadable row and rows whose interruption is over the
// bound of 256 bytes, though within 256 characters
// When: they are viewed
// Then: the readable rows keep what was stored and every other row is counted
#[test]
fn stored_values_are_kept_and_bad_rows_counted() {
    let view = journal_view(Ok(vec![
        CloudDispatchRead::Readable(stored("a", None, "first")),
        CloudDispatchRead::Unreadable { record_id: None },
        CloudDispatchRead::Readable(stored("bad", None, &"é".repeat(129))),
        CloudDispatchRead::Readable(stored("b", Some("a"), "second")),
        CloudDispatchRead::Unreadable {
            record_id: Some("record".into()),
        },
    ]));

    assert_eq!(
        view,
        JournalView {
            rows: vec![row("a", None, "first"), row("b", Some("a"), "second")],
            unreadable_rows: 3,
            available: true,
        }
    );
}

// Given: a run without rows and a read that failed
// When: they are viewed
// Then: only the first is a journal that is there
#[test]
fn an_empty_journal_is_not_a_missing_one() {
    assert_eq!(
        journal_view(Ok(Vec::new())),
        JournalView {
            available: true,
            ..JournalView::default()
        }
    );
    assert_eq!(
        journal_view(Err(StorageError::WriterClosed)),
        JournalView::default()
    );
    assert!(!JournalView::default().available);
}
