//! Agent input rows read the same way on the live scanner, the index and the legacy fold, and
//! across a restart, a schema upgrade between reads and a compaction.
use super::tests::append;
use super::*;
use event_bus::{LifecycleEvent, PresentedInput, PresentedInputKind};
use storage::history::build::{BuildBudget, Clock};
use workbench_protocol::limits::MAX_TITLE_BYTES;

const ROOT: &str = "run-root";
const CHILD: &str = "run-child";
const LANE: &str = "run-lane";

struct FrozenClock;
impl Clock for FrozenClock {
    fn now_ns(&self) -> i64 {
        0
    }
}

/// What a client sees of one row, without the ids that are issued per read.
type Seen = (
    String,
    u64,
    MessageRole,
    Option<Box<AgentInputView>>,
    String,
);

fn seen(message: CommittedMessage) -> Seen {
    message.validate().unwrap();
    let MessageContent::Inline { text } = message.content else {
        panic!("the fixture's rows are short");
    };
    (
        message.run.as_str().to_owned(),
        message.index.get(),
        message.role,
        message.agent_input,
        text,
    )
}

fn view(thread: &str, raw: Vec<RawMessage>) -> Vec<Seen> {
    let thread = ThreadId::new(thread).unwrap();
    raw.into_iter()
        .filter_map(|raw| {
            Bodies::default()
                .message(&thread, raw, &mut |_| panic!("no body is stored"))
                .unwrap()
        })
        .map(seen)
        .collect()
}

fn request(thread: &str) -> ReadCommittedHistory {
    ReadCommittedHistory {
        direction: Default::default(),
        thread: ThreadId::new(thread).unwrap(),
        run: None,
        page: Default::default(),
    }
}

/// The page as `ReadCommittedHistory` selects it, and whether the index served it.
fn paged(db: &storage::Database, thread: &str) -> (bool, Vec<Seen>) {
    let q = request(thread);
    match read_history(db, &Pager::default(), &q, "scope").unwrap() {
        HistoryRead::Indexed { page, .. } => (
            true,
            view(
                thread,
                page.items.into_iter().map(RawMessage::from).collect(),
            ),
        ),
        HistoryRead::Legacy {
            runs, high_water, ..
        } => (
            false,
            view(thread, committed_messages(db, &runs, high_water).unwrap()),
        ),
    }
}

fn folded(db: &storage::Database, thread: &str, run: &str) -> Vec<Seen> {
    let through = db.last_event_id().unwrap();
    view(
        thread,
        committed_messages(db, &[run.to_owned()], through).unwrap(),
    )
}

fn live(db: &storage::Database, scanner: &mut CommitScanner) -> Vec<Seen> {
    let runs = [ROOT.to_owned(), CHILD.to_owned(), LANE.to_owned()];
    let mut rows = Vec::new();
    let changes = Bodies::default()
        .changes(db, scanner, &runs, |message| rows.push(seen(message)))
        .unwrap();
    assert!(!changes.resync && changes.invalidated.is_empty());
    rows
}

fn of<'a>(rows: &'a [Seen], run: &str) -> Vec<&'a Seen> {
    rows.iter().filter(|row| row.0 == run).collect()
}

fn prompt(run: &str, parent: Option<&str>, prompt: &str) -> LifecycleEvent {
    LifecycleEvent::TaskPromptPublished {
        run_id: run.into(),
        parent_run_id: parent.map(Into::into),
        agent_name: "worker".into(),
        role: "Worker".into(),
        prompt: prompt.into(),
        user_text: None,
        skills: vec![],
    }
}

fn presented(sender: &str, summary: &str, text: &str) -> MessageEvent {
    MessageEvent::InputPresented {
        run_id: ROOT.into(),
        source: PresentedInput {
            kind: PresentedInputKind::Send,
            topic: Some("topic".into()),
            summary: Some(summary.into()),
            sender_run_id: Some(sender.into()),
            sender_thread_id: None,
            lane_id: None,
            item_id: Some("msg-1".into()),
            truncated_from_bytes: None,
        },
        text: text.into(),
    }
}

fn compacted() -> event_bus::CompactionEvent {
    event_bus::CompactionEvent::Compacted {
        operation_id: "operation".into(),
        run_id: ROOT.into(),
        reason: event_bus::CompactionReason::Automatic,
        threshold: 0.75,
        context_window_tokens: 200_000,
        window_source: Default::default(),
        estimated_tokens_before: 150_000,
        estimated_tokens_after: 20_000,
        compacted_range_start: 1,
        compacted_range_end: 3,
        checkpoint_id: "checkpoint".into(),
        summary: "summary".into(),
    }
}

/// A chat root with a child, and the root of a lane in its own thread.
fn world(config: &storage::StorageConfig) -> storage::Storage {
    let store = storage::Storage::open(config.clone()).unwrap();
    for (thread, run) in [("chat", ROOT), ("lane-thread-run-lane", LANE)] {
        store
            .handle()
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: thread.into(),
                root_run_id: Some(run.into()),
                ..Default::default()
            }])
            .unwrap();
    }
    let sql = rusqlite::Connection::open(&config.db_path).unwrap();
    sql.execute_batch(&format!(
        "INSERT OR IGNORE INTO thread_runs VALUES ('{CHILD}','chat','{ROOT}',1);
         INSERT INTO lanes(lane_id,thread_id,origin_thread_id,origin_run_id,creation_key,
             request_hash,scope,policy,management_revision,brief_json,brief_revision,
             start_seed,created_at_ns,updated_at_ns,last_activity_at_ns)
         VALUES ('lane-{LANE}','lane-thread-run-lane','chat','{ROOT}','key','hash','lane',
             'detached',1,'{{}}',1,'{{\"run_id\":\"{LANE}\"}}',0,0,0);"
    ))
    .unwrap();
    store
}

#[test]
fn live_indexed_and_legacy_reads_agree_across_restart_upgrade_and_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("host.db"),
        ..Default::default()
    };
    let store = world(&config);
    let db = storage::Database::open(&config).unwrap();
    let mut scanner = CommitScanner::default();
    assert_eq!(live(&db, &mut scanner), []);

    append(&store, 1, prompt(ROOT, None, "coordinate"));
    append(&store, 2, prompt(CHILD, Some(ROOT), "Inspect the parser"));
    append(&store, 3, prompt(LANE, None, "[lane brief]"));
    // Longer than a view may carry, but short enough to stay inline in the store.
    let long_summary = "word ".repeat(300);
    assert!(long_summary.len() > MAX_TITLE_BYTES);
    append(&store, 4, presented(CHILD, &long_summary, "child done"));
    append(&store, 5, compacted());
    // An id the protocol cannot carry is left out rather than failing the row.
    append(&store, 6, presented("bad\nid", "second", "again"));

    let live_rows = live(&db, &mut scanner);
    let (indexed, chat) = paged(&db, "chat");
    assert!(indexed);
    let (indexed, lane) = paged(&db, "lane-thread-run-lane");
    assert!(indexed);
    for (thread, run, indexed) in [
        ("chat", ROOT, &chat),
        ("chat", CHILD, &chat),
        ("lane-thread-run-lane", LANE, &lane),
    ] {
        let legacy = folded(&db, thread, run);
        assert_eq!(of(&legacy, run), of(indexed, run), "{run} legacy");
        assert_eq!(of(&live_rows, run), of(indexed, run), "{run} live");
    }

    let child = of(&chat, CHILD);
    let root = of(&chat, ROOT);
    let roles: Vec<_> = root.iter().map(|row| row.2).collect();
    assert_eq!(
        roles,
        [
            MessageRole::User,
            MessageRole::AgentInput,
            MessageRole::Compaction,
            MessageRole::AgentInput
        ]
    );
    let source = root[1].3.as_deref().unwrap();
    assert_eq!(source.kind, AgentInputKind::Send);
    assert_eq!(source.sender_run.as_ref().map(RunId::as_str), Some(CHILD));
    assert_eq!(source.item_id.as_deref(), Some("msg-1"));
    assert!(source.summary.as_ref().unwrap().len() <= MAX_TITLE_BYTES);
    assert_eq!(root[1].4, "child done");
    assert_eq!(root[3].3.as_deref().unwrap().sender_run, None);
    assert_eq!(
        child[0].3.as_deref().unwrap().kind,
        AgentInputKind::TaskPrompt
    );
    assert_eq!(
        lane[0].3.as_deref().unwrap().kind,
        AgentInputKind::LaneBrief
    );

    // A restarted core: a new scanner hydrates and publishes only what comes after its cut.
    drop(db);
    store.close();
    let store = storage::Storage::open(config.clone()).unwrap();
    let db = storage::Database::open(&config).unwrap();
    let mut scanner = CommitScanner::default();
    assert_eq!(live(&db, &mut scanner), []);
    append(&store, 7, presented(CHILD, "third", "once more"));
    let live_rows = live(&db, &mut scanner);
    let (_, after_restart) = paged(&db, "chat");
    assert_eq!(&after_restart[..chat.len()], &chat[..]);
    assert_eq!(live_rows, after_restart[chat.len()..]);

    // The upgrade is applied between two reads: the index is rebuilt, the rows do not change.
    drop(db);
    store.close();
    {
        let sql = rusqlite::Connection::open(&config.db_path).unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v138.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v137.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v135.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v134.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v133.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v132.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v131.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v130.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v129.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v128.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v127.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v126.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v125.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v124.sql"))
            .unwrap();
        sql.execute_batch(include_str!("../../../../storage/undo/undo_v123.sql"))
            .unwrap();
        sql.execute_batch("PRAGMA user_version=122").unwrap();
    }
    let store = storage::Storage::open(config.clone()).unwrap();
    let db = storage::Database::open(&config).unwrap();
    let (_, rebuilding) = paged(&db, "chat");
    assert_eq!(rebuilding, after_restart);
    for run in [ROOT, CHILD] {
        while !db
            .history_build_step(run, BuildBudget::default(), &FrozenClock)
            .unwrap()
            .ready
        {}
    }
    let (indexed, rebuilt) = paged(&db, "chat");
    assert!(indexed);
    assert_eq!(rebuilt, after_restart);
    drop(db);
    store.close();
}
