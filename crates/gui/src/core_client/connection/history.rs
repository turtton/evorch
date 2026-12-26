//! The read of one page of a thread's committed history, or of one run of it.
use std::sync::{Arc, Mutex};

use super::super::link::CoreLink;
use workbench_protocol::namespaces::{ConversationQuery, ConversationReply};
use workbench_protocol::{
    errors::ErrorCode,
    ids::{PageCursor, RunId, ThreadId},
    queries::{HistoryDirection, PageRequest, Query, QueryReply, ReadCommittedHistory},
    views::CommittedMessage,
};

use super::{Shared, failure_reason, queue, update};
use crate::core_client::cache::RunGeneration;

/// The invalidation contains no body. Keep histories that are already displayed
/// fresh without fetching transcripts for threads the window hasn't opened.
pub(super) async fn refresh_for_reminder(
    client: &impl CoreLink,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    thread: ThreadId,
) {
    refresh_thread(client, shared, ctx, thread, false).await;
}

/// A late delivery renumbered the rows of this thread's history. What is kept of it, and of
/// its runs, is read again and replaced; if that cannot be done the history is marked as
/// unavailable with its rows left as they are. Nothing else is read.
pub(super) async fn refresh_for_renumbering(
    client: &impl CoreLink,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    thread: ThreadId,
) {
    refresh_thread(client, shared, ctx, thread, true).await;
}

async fn refresh_thread(
    client: &impl CoreLink,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    thread: ThreadId,
    renumbered: bool,
) {
    let (thread_open, runs) = {
        let state = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cache = &state.cache;
        let runs = cache
            .runs
            .values()
            .filter(|run| run.thread == thread)
            .filter_map(|run| {
                cache
                    .run_generation(run.id.as_str())
                    .map(|generation| (run.id.clone(), generation))
            })
            .collect::<Vec<_>>();
        // A history that was only filled by events is replaced whole when it is first read.
        let shown = cache.history.contains_key(thread.as_str())
            && (!renumbered || !cache.want_history(thread.as_str()));
        (shown, runs)
    };
    if thread_open {
        refresh(client, shared, ctx, thread.clone(), None, renumbered).await;
    }
    for run in runs {
        refresh(client, shared, ctx, thread.clone(), Some(run), renumbered).await;
    }
}

/// Reads a history again from its newest page back to the oldest row kept, and swaps the
/// rows and the cursor of the oldest page in together. A cursor read before a delivered
/// reminder is not accepted after it, so the old one is not kept; what is shown stays until
/// the chain is complete, and a failed read leaves it as it is. `index` only says how deep
/// to read again: the rows are replaced by the chain, never joined to the old ones by key.
async fn refresh(
    client: &impl CoreLink,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    thread: ThreadId,
    run: Option<(RunId, RunGeneration)>,
    renumbered: bool,
) {
    let reach = {
        let state = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if run
            .as_ref()
            .is_some_and(|(run, generation)| !state.cache.run_is_current(run.as_str(), *generation))
        {
            return;
        }
        match &run {
            None => state.cache.history.get(thread.as_str()),
            Some((run, _)) => state.cache.run_history.get(run.as_str()),
        }
        .and_then(|kept| kept.first())
        .map(|oldest| (oldest.run.clone(), oldest.index))
    };
    let Some(reach) = reach else {
        // Nothing is shown that could be stale: the first read gets the current numbering.
        if renumbered {
            return;
        }
        return read(client, shared, ctx, thread, run, false).await;
    };
    // A refused cursor means the history changed again while it was read back, so the chain
    // starts over from the newest page once. A second refusal leaves what is shown as it is.
    let mut restarted = false;
    let (rows, next_cursor) = loop {
        match read_back(client, &thread, run.as_ref(), &reach).await {
            Ok(chain) => break chain,
            Err(Unread::Stale(_)) if !std::mem::replace(&mut restarted, true) => (),
            Err(Unread::Stale(reason) | Unread::Failed(reason)) => {
                update(shared, ctx, |s| {
                    s.status = format!("Could not read the history: {reason}");
                    if renumbered {
                        match &run {
                            None => s.cache.history_failed(thread.as_str()),
                            Some((run, generation))
                                if s.cache.run_is_current(run.as_str(), *generation) =>
                            {
                                s.cache.run_failed(run.as_str())
                            }
                            Some(_) => {}
                        }
                    }
                });
                return;
            }
        }
    };
    update(shared, ctx, |s| {
        if run
            .as_ref()
            .is_some_and(|(run, generation)| !s.cache.run_is_current(run.as_str(), *generation))
        {
            return;
        }
        match &run {
            None if renumbered => s
                .cache
                .history_renumbered(thread.as_str(), rows, next_cursor),
            None => s.cache.history_replaced(thread.as_str(), rows, next_cursor),
            Some((run, _)) if renumbered => {
                s.cache
                    .run_history_renumbered(run.as_str(), rows, next_cursor)
            }
            Some((run, _)) => s
                .cache
                .run_history_replaced(run.as_str(), rows, next_cursor),
        }
    });
    // The queued inputs are told by their own events; a renumbering changes none of them.
    if run.is_none() && !renumbered {
        queue::read_receipts(client, shared, ctx, thread).await;
    }
}

/// Why a history could not be read back to the row it reached; the text is what the status
/// shows.
enum Unread {
    /// The core refused a cursor: the history changed since it was issued.
    Stale(String),
    Failed(String),
}

/// One walk from the newest page of a history to the page that holds `reach`, or to the
/// oldest page. Gives the rows, oldest first, and the cursor of the oldest page.
async fn read_back(
    client: &impl CoreLink,
    thread: &ThreadId,
    run: Option<&(RunId, RunGeneration)>,
    reach: &(RunId, workbench_protocol::wire::Sequence),
) -> Result<(Vec<CommittedMessage>, Option<PageCursor>), Unread> {
    let mut pages = Vec::new();
    let mut cursor = None;
    let next_cursor = loop {
        let reply = query_page(client, thread, run, cursor.take()).await;
        let Ok(QueryReply::Conversation(ConversationReply::CommittedHistory(page))) = reply else {
            let reason = failure_reason(&reply);
            return Err(match reply {
                Err(workbench_client::ClientError::Server(error))
                    if error.code == ErrorCode::Conflict =>
                {
                    Unread::Stale(reason)
                }
                _ => Unread::Failed(reason),
            });
        };
        let reached = page
            .items
            .iter()
            .any(|message| message.run == reach.0 && message.index == reach.1);
        pages.push(page.items);
        match page.next_cursor {
            Some(next) if !reached => cursor = Some(next),
            next => break next,
        }
    };
    Ok((pages.into_iter().rev().flatten().collect(), next_cursor))
}

async fn query_page(
    client: &impl CoreLink,
    thread: &ThreadId,
    run: Option<&(RunId, RunGeneration)>,
    cursor: Option<PageCursor>,
) -> Result<QueryReply, workbench_client::ClientError> {
    client
        .query(Query::Conversation(
            ConversationQuery::ReadCommittedHistory(ReadCommittedHistory {
                thread: thread.clone(),
                run: run.map(|(run, _)| run.clone()),
                direction: HistoryDirection::Backward,
                page: PageRequest {
                    cursor,
                    ..Default::default()
                },
            }),
        ))
        .await
}

/// Reads the page on the connection's task and gives the answer to the history it was
/// asked for. A run is asked for in one generation of its kept history
/// ([`crate::core_client::cache::Cache::want_run`]): a read queued before that history was
/// dropped never reaches the wire, and an answer that comes after it was dropped (and
/// perhaps kept again) changes nothing, whether it is a page or a failure.
pub(super) async fn read(
    client: &impl CoreLink,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    thread: ThreadId,
    run: Option<(RunId, RunGeneration)>,
    older: bool,
) {
    let cursor = {
        let state = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if run
            .as_ref()
            .is_some_and(|(run, generation)| !state.cache.run_is_current(run.as_str(), *generation))
        {
            return;
        }
        if older {
            match &run {
                None => state.cache.older.get(thread.as_str()),
                Some((run, _)) => state.cache.run_older.get(run.as_str()),
            }
            .cloned()
            .flatten()
        } else {
            None
        }
    };
    let reply = client
        .query(Query::Conversation(
            ConversationQuery::ReadCommittedHistory(ReadCommittedHistory {
                thread: thread.clone(),
                run: run.as_ref().map(|(run, _)| run.clone()),
                direction: HistoryDirection::Backward,
                page: PageRequest {
                    cursor,
                    ..Default::default()
                },
            }),
        ))
        .await;
    update(shared, ctx, |s| {
        if run
            .as_ref()
            .is_some_and(|(run, generation)| !s.cache.run_is_current(run.as_str(), *generation))
        {
            return;
        }
        match reply {
            Ok(QueryReply::Conversation(ConversationReply::CommittedHistory(page))) => match &run {
                None => s.cache.history_page(thread.as_str(), page, older),
                Some((run, _)) => s.cache.run_history_page(run.as_str(), page, older),
            },
            other => {
                s.status = format!("Could not read the history: {}", failure_reason(&other));
                if older {
                    s.cache.older_failed(
                        run.as_ref()
                            .map_or(thread.as_str(), |(run, _)| run.as_str()),
                    );
                } else if let Some((run, _)) = &run {
                    s.cache.run_failed(run.as_str());
                } else {
                    s.cache.history_failed(thread.as_str());
                }
            }
        }
    });
    // Receipts belong to the thread, not to one run of it.
    if run.is_none() && !older {
        queue::read_receipts(client, shared, ctx, thread).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_client::connection::tests::connect;
    use workbench_protocol::{
        envelope::{ReplyPayload, ReplyResult},
        ids::{PageCursor, RequestId},
        namespaces::ProjectionReply,
        queries::{CommandReceipt, CommandReceiptState},
        views::{CommittedMessage, Page},
        wire::Revision,
    };

    fn message(index: u64) -> CommittedMessage {
        serde_json::from_value(serde_json::json!({
            "thread": "thr-1", "run": "run-a", "index": index.to_string(), "role": "assistant",
            "content": {"type": "inline", "payload": {"text": format!("run-a#{index}")}},
        }))
        .unwrap()
    }

    fn newest(index: u64, older: &str) -> Page<CommittedMessage> {
        Page {
            items: vec![message(index)],
            next_cursor: Some(PageCursor::new(older).unwrap()),
            snapshot_revision: Revision(1),
        }
    }

    fn page(index: u64, older: &str) -> ReplyResult {
        ReplyResult::Success(ReplyPayload::Query(QueryReply::Conversation(
            ConversationReply::CommittedHistory(newest(index, older)),
        )))
    }

    /// An answer the history read cannot use: it counts as a failed read.
    fn unusable() -> ReplyResult {
        ReplyResult::Success(ReplyPayload::Query(QueryReply::Projection(
            ProjectionReply::CommandReceipt(CommandReceipt {
                request_id: RequestId::new("receipt").unwrap(),
                state: CommandReceiptState::Unknown,
            }),
        )))
    }

    fn ids() -> (ThreadId, RunId) {
        (
            ThreadId::new("thr-1").unwrap(),
            RunId::new("run-a").unwrap(),
        )
    }

    /// A tab wants run-a: the generation its history is kept in.
    fn keep(shared: &Arc<Mutex<Shared>>) -> RunGeneration {
        let mut state = shared.lock().unwrap();
        assert!(state.cache.want_run("run-a"));
        state.cache.run_generation("run-a").unwrap()
    }

    /// The tab is closed and shown again: run-a's history is kept anew.
    fn reopen(shared: &Arc<Mutex<Shared>>) -> RunGeneration {
        shared.lock().unwrap().cache.forget_run("run-a");
        keep(shared)
    }

    fn rows(shared: &Arc<Mutex<Shared>>) -> Vec<u64> {
        let state = shared.lock().unwrap();
        state.cache.run_history["run-a"]
            .iter()
            .map(|m| m.index.get())
            .collect()
    }

    fn connected() -> Arc<Mutex<Shared>> {
        Arc::new(Mutex::new(Shared {
            connected: true,
            ..Default::default()
        }))
    }

    // Given: the first read of run-a is out, and its tab was closed and shown again
    // When: the old read's page arrives
    // Then: the new history of run-a gets neither its rows nor its cursor, and the
    //       read of the new generation is applied as usual
    #[tokio::test]
    async fn a_page_read_before_the_run_was_shown_again_is_not_applied_to_it() {
        let (thread, run) = ids();
        let shared = connected();
        let old = keep(&shared);
        let (client, mut core) = connect().await;
        let ctx = egui::Context::default();
        tokio::join!(
            read(
                &client,
                &shared,
                &ctx,
                thread.clone(),
                Some((run.clone(), old)),
                false
            ),
            async {
                let request = core.recv_request().await.unwrap();
                assert!(reopen(&shared) != old);
                core.reply(&request.request_id, page(1, "old-cursor"));
            },
        );
        assert!(rows(&shared).is_empty());
        assert_eq!(shared.lock().unwrap().cache.run_older["run-a"], None);

        let new = shared
            .lock()
            .unwrap()
            .cache
            .run_generation("run-a")
            .unwrap();
        tokio::join!(
            read(&client, &shared, &ctx, thread, Some((run, new)), false),
            async {
                let request = core.recv_request().await.unwrap();
                core.reply(&request.request_id, page(2, "new-cursor"));
            },
        );
        assert_eq!(rows(&shared), [2]);
        let state = shared.lock().unwrap();
        assert_eq!(
            state.cache.run_older["run-a"]
                .as_ref()
                .map(PageCursor::as_str),
            Some("new-cursor")
        );
    }

    // Given: the first read of run-a is out, and its tab was closed and shown again, whose
    //        own read is out too
    // When: the new read is answered, and then the old one
    // Then: the history shows the new read's page
    #[tokio::test]
    async fn an_old_answer_arriving_after_the_new_read_does_not_replace_its_page() {
        let (thread, run) = ids();
        let shared = connected();
        let old = keep(&shared);
        let (client, mut core) = connect().await;
        let ctx = egui::Context::default();
        let (shown_again, new) = tokio::sync::oneshot::channel();
        tokio::join!(
            read(
                &client,
                &shared,
                &ctx,
                thread.clone(),
                Some((run.clone(), old)),
                false
            ),
            async {
                let new = new.await.unwrap();
                read(
                    &client,
                    &shared,
                    &ctx,
                    thread.clone(),
                    Some((run.clone(), new)),
                    false,
                )
                .await;
            },
            async {
                let first = core.recv_request().await.unwrap();
                shown_again.send(reopen(&shared)).unwrap();
                let second = core.recv_request().await.unwrap();
                core.reply(&second.request_id, page(2, "new-cursor"));
                core.reply(&first.request_id, page(1, "old-cursor"));
            },
        );
        assert_eq!(rows(&shared), [2]);
        let state = shared.lock().unwrap();
        assert_eq!(
            state.cache.run_older["run-a"]
                .as_ref()
                .map(PageCursor::as_str),
            Some("new-cursor")
        );
    }

    // Given: the first read of run-a is out, and its tab was closed and shown again
    // When: the old read fails
    // Then: the failure shows nowhere: not in the status, not as a failed read of the tab
    #[tokio::test]
    async fn a_failure_of_an_old_read_does_not_fail_the_run_shown_again() {
        let (thread, run) = ids();
        let shared = connected();
        let old = keep(&shared);
        let status = shared.lock().unwrap().status.clone();
        let (client, mut core) = connect().await;
        let ctx = egui::Context::default();
        tokio::join!(
            read(&client, &shared, &ctx, thread, Some((run, old)), false),
            async {
                let request = core.recv_request().await.unwrap();
                reopen(&shared);
                core.reply(&request.request_id, unusable());
            },
        );
        let state = shared.lock().unwrap();
        assert_eq!(state.status, status);
        assert!(!state.cache.run_read_failed("run-a"));
    }

    // Given: the first read of run-a is out
    // When: the read, of the generation that is current, fails
    // Then: the failure is recorded: the tab offers its Retry and the status says so
    #[tokio::test]
    async fn a_failure_of_the_current_read_is_recorded() {
        let (thread, run) = ids();
        let shared = connected();
        let current = keep(&shared);
        let (client, mut core) = connect().await;
        let ctx = egui::Context::default();
        tokio::join!(
            read(&client, &shared, &ctx, thread, Some((run, current)), false),
            async {
                let request = core.recv_request().await.unwrap();
                core.reply(&request.request_id, unusable());
            },
        );
        let state = shared.lock().unwrap();
        assert!(state.cache.run_read_failed("run-a"));
        assert!(state.status.starts_with("Could not read the history"));
    }

    // Given: run-a has a page and an older one behind it, and the older read is out; the tab
    //        was closed and shown again, and its own older read is out
    // When: the old older read is answered
    // Then: the new generation still has its older read out, and keeps its rows and cursor
    #[tokio::test]
    async fn an_old_older_page_does_not_end_the_older_read_of_the_new_generation() {
        let (thread, run) = ids();
        let shared = connected();
        let old = keep(&shared);
        {
            let mut state = shared.lock().unwrap();
            state
                .cache
                .run_history_page("run-a", newest(3, "older"), false);
            state.cache.older_asked("run-a");
        }
        let (client, mut core) = connect().await;
        let ctx = egui::Context::default();
        tokio::join!(
            read(&client, &shared, &ctx, thread, Some((run, old)), true),
            async {
                let request = core.recv_request().await.unwrap();
                reopen(&shared);
                {
                    let mut state = shared.lock().unwrap();
                    state.cache.older_asked("run-a");
                }
                core.reply(&request.request_id, page(1, "older-still"));
            },
        );
        let state = shared.lock().unwrap();
        assert!(state.cache.older_loading("run-a"));
        assert!(state.cache.run_history["run-a"].is_empty());
        assert_eq!(state.cache.run_older["run-a"], None);
    }

    // Given: reads of run-a queued, then its tab closed and shown again
    // When: the connection takes the queued reads
    // Then: none reaches the core: a read of the old history would be sent with the new
    //       history's cursor
    #[tokio::test]
    async fn a_read_queued_for_an_old_generation_is_not_sent() {
        let (thread, run) = ids();
        let shared = connected();
        let old = keep(&shared);
        reopen(&shared);
        let (client, mut core) = connect().await;
        let ctx = egui::Context::default();
        for older in [false, true] {
            read(
                &client,
                &shared,
                &ctx,
                thread.clone(),
                Some((run.clone(), old)),
                older,
            )
            .await;
        }
        drop(client);
        core.close();
        assert!(core.recv_request().await.is_none());
        assert!(rows(&shared).is_empty());
    }

    // Given: a thread whose history is read, with no run involved
    // When: its first page is answered
    // Then: it is applied, as the run generations leave a thread's reads alone
    #[tokio::test]
    async fn a_thread_history_read_is_not_held_to_a_run_generation() {
        let (thread, _) = ids();
        let shared = connected();
        let (client, mut core) = connect().await;
        let ctx = egui::Context::default();
        tokio::join!(read(&client, &shared, &ctx, thread, None, false), async {
            let request = core.recv_request().await.unwrap();
            core.reply(&request.request_id, page(1, "older"));
            let receipts = core.recv_request().await.unwrap();
            core.reply(&receipts.request_id, unusable());
        },);
        let state = shared.lock().unwrap();
        assert_eq!(state.cache.history["thr-1"].len(), 1);
    }

    fn row(index: u64) -> CommittedMessage {
        message(index)
    }

    /// The row a delivered reminder adds, as the core sends it.
    fn card(index: u64) -> CommittedMessage {
        use workbench_protocol::{
            ids::ReminderId,
            namespaces::conversation::{ReminderCreator, ReminderDeliveryView, ReminderWake},
            views::{MessageContent, MessageRole},
            wire::{Sequence, UnixMillis},
        };
        CommittedMessage {
            agent_input: None,
            thread: ThreadId::new("thr-1").unwrap(),
            run: RunId::new("run-a").unwrap(),
            index: Sequence(index),
            role: MessageRole::Reminder,
            content: MessageContent::Inline {
                text: "Review the results".into(),
            },
            submission_id: None,
            context_len: None,
            tool: None,
            presentation: None,
            compaction: None,
            reminder: Some(Box::new(ReminderDeliveryView {
                id: ReminderId::new("rem-1").unwrap(),
                management_id: ReminderId::new("rem-1").unwrap(),
                creator: ReminderCreator::Human,
                due_at: UnixMillis(1_000),
                delivered_at: UnixMillis(2_000),
                late_ms: 1_000,
                delay_reason: None,
                receiver_run: RunId::new("run-a").unwrap(),
                wake: ReminderWake::Running,
                occurrences: None,
            })),
        }
    }

    fn rows_page(rows: Vec<CommittedMessage>, older: Option<&str>) -> ReplyResult {
        ReplyResult::Success(ReplyPayload::Query(QueryReply::Conversation(
            ConversationReply::CommittedHistory(Page {
                items: rows,
                next_cursor: older.map(|cursor| PageCursor::new(cursor).unwrap()),
                snapshot_revision: Revision(2),
            }),
        )))
    }

    /// What the core answers after the reminder was delivered: pages of four rows from the
    /// snapshot that holds the card. Any cursor it did not issue is a conflict.
    fn after_delivery(cursor: Option<&str>) -> ReplyResult {
        let rows = |range: std::ops::RangeInclusive<u64>| range.map(row).collect::<Vec<_>>();
        match cursor {
            None => rows_page([rows(10..=12), vec![card(13)]].concat(), Some("new-9")),
            Some("new-9") => rows_page(rows(6..=9), Some("new-5")),
            Some("new-5") => rows_page(rows(2..=5), Some("new-1")),
            Some("new-1") => rows_page(rows(0..=1), None),
            Some(_) => ReplyResult::Error(workbench_protocol::errors::WorkbenchError::new(
                workbench_protocol::errors::ErrorCode::Conflict,
                "history snapshot changed",
                workbench_protocol::errors::RetryAdvice::Never,
            )),
        }
    }

    /// The cursor of a history read, after the thread and the run it asks for were checked.
    fn asked_cursor(
        request: &workbench_protocol::envelope::RequestEnvelope,
        run: Option<&RunId>,
    ) -> Option<String> {
        let workbench_protocol::envelope::RequestBody::Query(Query::Conversation(
            ConversationQuery::ReadCommittedHistory(read),
        )) = &request.body
        else {
            panic!("not a history read: {request:?}");
        };
        assert_eq!(read.thread.as_str(), "thr-1");
        assert_eq!(read.run.as_ref(), run);
        assert!(matches!(read.direction, HistoryDirection::Backward));
        read.page
            .cursor
            .as_ref()
            .map(|cursor| cursor.as_str().to_owned())
    }

    fn kept(shared: &Arc<Mutex<Shared>>, run: Option<&RunId>) -> (Vec<u64>, Option<String>) {
        let state = shared.lock().unwrap();
        let (rows, cursor) = match run {
            None => (&state.cache.history["thr-1"], &state.cache.older["thr-1"]),
            Some(run) => (
                &state.cache.run_history[run.as_str()],
                &state.cache.run_older[run.as_str()],
            ),
        };
        (
            rows.iter().map(|m| m.index.get()).collect(),
            cursor.as_ref().map(|cursor| cursor.as_str().to_owned()),
        )
    }

    // Given: a thread (or a run) shown with rows 5..=12 read in two pages, and the cursor
    //        of the page before row 5
    // When: a reminder fires, so the history is read again from the newest page back to the
    //       page that holds row 5, which takes three pages now that the card is in it
    // Then: the rows stay, the card is in once, the cursor of the old snapshot is gone, and
    //       reading further back with the new cursor returns the rows before, with no
    //       conflict and no row lost or repeated
    async fn a_reminder_change_leaves_older_reads_working(scope_is_run: bool) {
        let (thread, run) = ids();
        let shared = connected();
        let generation = keep(&shared);
        let scope = scope_is_run.then(|| (run.clone(), generation));
        {
            let mut state = shared.lock().unwrap();
            let rows = |range: std::ops::RangeInclusive<u64>| range.map(row).collect::<Vec<_>>();
            let page = |rows, cursor: &str| Page {
                items: rows,
                next_cursor: Some(PageCursor::new(cursor).unwrap()),
                snapshot_revision: Revision(2),
            };
            if scope_is_run {
                state
                    .cache
                    .run_history_page("run-a", page(rows(9..=12), "old-8"), false);
                state
                    .cache
                    .run_history_page("run-a", page(rows(5..=8), "old-4"), true);
            } else {
                state
                    .cache
                    .history_page("thr-1", page(rows(9..=12), "old-8"), false);
                state
                    .cache
                    .history_page("thr-1", page(rows(5..=8), "old-4"), true);
            }
        }
        let (client, mut core) = connect().await;
        let ctx = egui::Context::default();
        let asked_run = scope_is_run.then_some(&run);
        tokio::join!(
            refresh(&client, &shared, &ctx, thread.clone(), scope.clone(), false),
            async {
                for expected in [None, Some("new-9"), Some("new-5")] {
                    let request = core.recv_request().await.unwrap();
                    let cursor = asked_cursor(&request, asked_run);
                    assert_eq!(cursor.as_deref(), expected);
                    core.reply(&request.request_id, after_delivery(expected));
                    if expected.is_some() {
                        // The rows shown stay until the chain is complete.
                        assert_eq!(kept(&shared, asked_run).0, (5..=12).collect::<Vec<_>>());
                    }
                }
                if !scope_is_run {
                    let receipts = core.recv_request().await.unwrap();
                    core.reply(&receipts.request_id, unusable());
                }
            },
        );
        let (rows, cursor) = kept(&shared, asked_run);
        assert_eq!(rows, (2..=13).collect::<Vec<_>>());
        assert_eq!(cursor.as_deref(), Some("new-1"));
        let cards = |shared: &Arc<Mutex<Shared>>| {
            let state = shared.lock().unwrap();
            let history = match asked_run {
                None => &state.cache.history["thr-1"],
                Some(run) => &state.cache.run_history[run.as_str()],
            };
            history.iter().filter(|m| m.reminder.is_some()).count()
        };
        assert_eq!(cards(&shared), 1);

        // Reading further back is the ordinary older read, on the cursor the chain returned.
        tokio::join!(read(&client, &shared, &ctx, thread, scope, true), async {
            let request = core.recv_request().await.unwrap();
            let cursor = asked_cursor(&request, asked_run);
            assert_eq!(cursor.as_deref(), Some("new-1"));
            core.reply(&request.request_id, after_delivery(cursor.as_deref()));
        },);
        let (rows, cursor) = kept(&shared, asked_run);
        assert_eq!(rows, (0..=13).collect::<Vec<_>>());
        assert_eq!(cursor, None);
        assert_eq!(cards(&shared), 1);
    }

    #[tokio::test]
    async fn a_reminder_change_leaves_the_threads_older_reads_working() {
        a_reminder_change_leaves_older_reads_working(false).await;
    }

    #[tokio::test]
    async fn a_reminder_change_leaves_a_runs_older_reads_working() {
        a_reminder_change_leaves_older_reads_working(true).await;
    }

    /// Rows 5..=12 shown in two pages, with the cursor of the page before row 5.
    fn shown_before_delivery(shared: &Arc<Mutex<Shared>>, scope_is_run: bool) {
        let mut state = shared.lock().unwrap();
        let rows = |range: std::ops::RangeInclusive<u64>| range.map(row).collect::<Vec<_>>();
        let page = |rows, cursor: &str| Page {
            items: rows,
            next_cursor: Some(PageCursor::new(cursor).unwrap()),
            snapshot_revision: Revision(2),
        };
        if scope_is_run {
            let cache = &mut state.cache;
            cache.run_history_page("run-a", page(rows(9..=12), "old-8"), false);
            cache.run_history_page("run-a", page(rows(5..=8), "old-4"), true);
        } else {
            let cache = &mut state.cache;
            cache.history_page("thr-1", page(rows(9..=12), "old-8"), false);
            cache.history_page("thr-1", page(rows(5..=8), "old-4"), true);
        }
    }

    /// The reply of a core whose snapshot changes while a history is read back: the first
    /// `times` reads of the cursor `refused` are a conflict, as a cursor of the snapshot
    /// before the change is, and any other read is answered from the new snapshot.
    fn changing_snapshot(
        cursor: Option<&str>,
        refused: &str,
        times: usize,
        seen: &mut usize,
    ) -> ReplyResult {
        if cursor == Some(refused) && *seen < times {
            *seen += 1;
            return after_delivery(Some("stale"));
        }
        after_delivery(cursor)
    }

    /// Reads the history again, answering what it asks until it returns, and gives the
    /// cursors of its history reads in order. The input receipts that follow a thread's
    /// are answered with an unusable reply.
    async fn refreshed(
        client: &impl CoreLink,
        core: &mut workbench_client::fake::FakeServer,
        shared: &Arc<Mutex<Shared>>,
        scope: Option<(RunId, RunGeneration)>,
        answer: impl FnMut(Option<&str>) -> ReplyResult,
    ) -> Vec<Option<String>> {
        refreshed_as(client, core, shared, scope, false, answer)
            .await
            .0
    }

    /// [`refreshed`] for a history renumbered or not, which also counts the requests that
    /// were not history reads.
    async fn refreshed_as(
        client: &impl CoreLink,
        core: &mut workbench_client::fake::FakeServer,
        shared: &Arc<Mutex<Shared>>,
        scope: Option<(RunId, RunGeneration)>,
        renumbered: bool,
        mut answer: impl FnMut(Option<&str>) -> ReplyResult,
    ) -> (Vec<Option<String>>, usize) {
        let (thread, _) = ids();
        let ctx = egui::Context::default();
        let asked_run = scope.as_ref().map(|(run, _)| run.clone());
        let (done, mut finished) = tokio::sync::oneshot::channel::<()>();
        let refreshing = async {
            refresh(client, shared, &ctx, thread, scope, renumbered).await;
            done.send(()).unwrap();
        };
        let answering = async {
            let mut asked = Vec::new();
            let mut others = 0;
            loop {
                tokio::select! {
                    request = core.recv_request() => {
                        let request = request.unwrap();
                        let is_history_read = matches!(
                            &request.body,
                            workbench_protocol::envelope::RequestBody::Query(
                                Query::Conversation(ConversationQuery::ReadCommittedHistory(_))
                            )
                        );
                        if is_history_read {
                            let cursor = asked_cursor(&request, asked_run.as_ref());
                            core.reply(&request.request_id, answer(cursor.as_deref()));
                            asked.push(cursor);
                        } else {
                            others += 1;
                            core.reply(&request.request_id, unusable());
                        }
                    }
                    _ = &mut finished => break (asked, others),
                }
            }
        };
        tokio::join!(refreshing, answering).1
    }

    fn cursors(asked: &[Option<&str>]) -> Vec<Option<String>> {
        asked
            .iter()
            .map(|cursor| cursor.map(str::to_owned))
            .collect()
    }

    // Given: a thread (or a run) shown with rows 5..=12, and a reminder that fires
    // When: the snapshot changes while the history is read back, so the core refuses the
    //       cursor of the second page once
    // Then: the history is read again from the newest page, the rows stay, the card is in
    //       once, and reading further back with the new cursor returns the rows before
    async fn a_conflict_while_reading_back_starts_again_from_the_newest_page(scope_is_run: bool) {
        let (thread, run) = ids();
        let shared = connected();
        let generation = keep(&shared);
        let scope = scope_is_run.then(|| (run.clone(), generation));
        shown_before_delivery(&shared, scope_is_run);
        let (client, mut core) = connect().await;
        let asked_run = scope_is_run.then_some(&run);
        let mut refused = 0;
        let asked = refreshed(&client, &mut core, &shared, scope.clone(), |cursor| {
            changing_snapshot(cursor, "new-9", 1, &mut refused)
        })
        .await;
        assert_eq!(
            asked,
            cursors(&[None, Some("new-9"), None, Some("new-9"), Some("new-5")])
        );
        let (rows, cursor) = kept(&shared, asked_run);
        assert_eq!(rows, (2..=13).collect::<Vec<_>>());
        assert_eq!(cursor.as_deref(), Some("new-1"));
        let cards = {
            let state = shared.lock().unwrap();
            let history = match asked_run {
                None => &state.cache.history["thr-1"],
                Some(run) => &state.cache.run_history[run.as_str()],
            };
            history.iter().filter(|m| m.reminder.is_some()).count()
        };
        assert_eq!(cards, 1);

        let ctx = egui::Context::default();
        tokio::join!(read(&client, &shared, &ctx, thread, scope, true), async {
            let request = core.recv_request().await.unwrap();
            let cursor = asked_cursor(&request, asked_run);
            assert_eq!(cursor.as_deref(), Some("new-1"));
            core.reply(&request.request_id, after_delivery(cursor.as_deref()));
        },);
        let (rows, cursor) = kept(&shared, asked_run);
        assert_eq!(rows, (0..=13).collect::<Vec<_>>());
        assert_eq!(cursor, None);
    }

    #[tokio::test]
    async fn a_conflict_while_reading_a_threads_history_back_starts_again() {
        a_conflict_while_reading_back_starts_again_from_the_newest_page(false).await;
    }

    #[tokio::test]
    async fn a_conflict_while_reading_a_runs_history_back_starts_again() {
        a_conflict_while_reading_back_starts_again_from_the_newest_page(true).await;
    }

    // Given: a thread (or a run) shown with rows 5..=12, and a reminder that fires
    // When: the core refuses the cursor of the second page again on the second walk
    // Then: it is not walked a third time: the rows and the cursor stay as they were, and
    //       the status says the read failed
    async fn a_second_conflict_leaves_the_history_as_it_was(scope_is_run: bool) {
        let (_, run) = ids();
        let shared = connected();
        let generation = keep(&shared);
        let scope = scope_is_run.then(|| (run.clone(), generation));
        shown_before_delivery(&shared, scope_is_run);
        let (client, mut core) = connect().await;
        let mut refused = 0;
        let asked = refreshed(&client, &mut core, &shared, scope, |cursor| {
            changing_snapshot(cursor, "new-9", 2, &mut refused)
        })
        .await;
        assert_eq!(asked, cursors(&[None, Some("new-9"), None, Some("new-9")]));
        let (rows, cursor) = kept(&shared, scope_is_run.then_some(&run));
        assert_eq!(rows, (5..=12).collect::<Vec<_>>());
        assert_eq!(cursor.as_deref(), Some("old-4"));
        let state = shared.lock().unwrap();
        assert!(state.status.starts_with("Could not read the history"));
    }

    #[tokio::test]
    async fn a_second_conflict_leaves_a_threads_history_as_it_was() {
        a_second_conflict_leaves_the_history_as_it_was(false).await;
    }

    #[tokio::test]
    async fn a_second_conflict_leaves_a_runs_history_as_it_was() {
        a_second_conflict_leaves_the_history_as_it_was(true).await;
    }

    /// The row a thread or run holds at `index` after the delivery moved the rows.
    fn renumbered_row(index: u64) -> CommittedMessage {
        serde_json::from_value(serde_json::json!({
            "thread": "thr-1", "run": "run-a", "index": index.to_string(), "role": "assistant",
            "content": {"type": "inline", "payload": {"text": format!("renumbered#{index}")}},
        }))
        .unwrap()
    }

    /// The core after a late delivery put one row in front of the rows shown: every index
    /// from the shown 5..=12 on names another row, and there is one more at the end.
    fn after_renumbering(cursor: Option<&str>) -> ReplyResult {
        let rows =
            |range: std::ops::RangeInclusive<u64>| range.map(renumbered_row).collect::<Vec<_>>();
        match cursor {
            None => rows_page(rows(10..=13), Some("new-9")),
            Some("new-9") => rows_page(rows(6..=9), Some("new-5")),
            Some("new-5") => rows_page(rows(2..=5), Some("new-1")),
            Some(_) => after_delivery(Some("stale")),
        }
    }

    fn texts(shared: &Arc<Mutex<Shared>>, run: Option<&RunId>) -> Vec<String> {
        let state = shared.lock().unwrap();
        let rows = match run {
            None => &state.cache.history["thr-1"],
            Some(run) => &state.cache.run_history[run.as_str()],
        };
        rows.iter()
            .map(|m| match &m.content {
                workbench_protocol::views::MessageContent::Inline { text } => text.clone(),
                other => panic!("unexpected content {other:?}"),
            })
            .collect()
    }

    // Given: a thread (or a run) shown with rows 5..=12 of the numbering before a late
    //        delivery, and a row 13 that arrived by event after the delivery was read
    // When: the history is read again for the renumbering
    // Then: the rows and the cursor are the read chain's, no row of the old numbering is
    //       among them, the row newer than the read stays, and no input receipt is read
    async fn a_renumbered_history_is_replaced_whole(scope_is_run: bool) {
        let (_, run) = ids();
        let shared = connected();
        let generation = keep(&shared);
        let scope = scope_is_run.then(|| (run.clone(), generation));
        shown_before_delivery(&shared, scope_is_run);
        {
            let mut state = shared.lock().unwrap();
            let newer = renumbered_row(14);
            if scope_is_run {
                state
                    .cache
                    .run_history
                    .get_mut("run-a")
                    .unwrap()
                    .push(newer);
            } else {
                state.cache.history.get_mut("thr-1").unwrap().push(newer);
            }
        }
        let (client, mut core) = connect().await;
        let (asked, others) = refreshed_as(&client, &mut core, &shared, scope, true, |cursor| {
            after_renumbering(cursor)
        })
        .await;
        assert_eq!(asked, cursors(&[None, Some("new-9"), Some("new-5")]));
        assert_eq!(others, 0, "the receipts are not read again");
        let asked_run = scope_is_run.then_some(&run);
        let (rows, cursor) = kept(&shared, asked_run);
        assert_eq!(rows, (2..=14).collect::<Vec<_>>());
        assert_eq!(cursor.as_deref(), Some("new-1"));
        assert!(
            texts(&shared, asked_run)
                .iter()
                .all(|text| text.starts_with("renumbered#")),
            "no row of the old numbering is left"
        );
    }

    #[tokio::test]
    async fn a_renumbered_threads_history_is_replaced_whole() {
        a_renumbered_history_is_replaced_whole(false).await;
    }

    #[tokio::test]
    async fn a_renumbered_runs_history_is_replaced_whole() {
        a_renumbered_history_is_replaced_whole(true).await;
    }

    // Given: a thread (or a run) shown with rows 5..=12, renumbered by a late delivery
    // When: the core refuses the cursor of the second page once, then answers
    // Then: the read starts again from the newest page once and the history is replaced
    async fn a_conflict_while_reading_a_renumbered_history_starts_again(scope_is_run: bool) {
        let (_, run) = ids();
        let shared = connected();
        let generation = keep(&shared);
        let scope = scope_is_run.then(|| (run.clone(), generation));
        shown_before_delivery(&shared, scope_is_run);
        let (client, mut core) = connect().await;
        let mut refused = 0;
        let (asked, _) = refreshed_as(&client, &mut core, &shared, scope, true, |cursor| {
            if cursor == Some("new-9") && refused < 1 {
                refused += 1;
                return after_delivery(Some("stale"));
            }
            after_renumbering(cursor)
        })
        .await;
        assert_eq!(
            asked,
            cursors(&[None, Some("new-9"), None, Some("new-9"), Some("new-5")])
        );
        let asked_run = scope_is_run.then_some(&run);
        assert_eq!(kept(&shared, asked_run).0, (2..=13).collect::<Vec<_>>());
        assert!(
            texts(&shared, asked_run)
                .iter()
                .all(|text| text.starts_with("renumbered#"))
        );
    }

    #[tokio::test]
    async fn a_conflict_while_reading_a_renumbered_threads_history_starts_again() {
        a_conflict_while_reading_a_renumbered_history_starts_again(false).await;
    }

    #[tokio::test]
    async fn a_conflict_while_reading_a_renumbered_runs_history_starts_again() {
        a_conflict_while_reading_a_renumbered_history_starts_again(true).await;
    }

    // Given: a thread (or a run) shown with rows 5..=12, renumbered by a late delivery
    // When: the core refuses the second page's cursor on both walks
    // Then: the old rows and the cursor stay, that history (and only it) is marked as
    //       unavailable, and the other is untouched
    async fn a_renumbered_history_that_cannot_be_read_is_marked_unavailable(scope_is_run: bool) {
        let (_, run) = ids();
        let shared = connected();
        let generation = keep(&shared);
        let scope = scope_is_run.then(|| (run.clone(), generation));
        shown_before_delivery(&shared, !scope_is_run);
        shown_before_delivery(&shared, scope_is_run);
        let (client, mut core) = connect().await;
        let mut refused = 0;
        refreshed_as(&client, &mut core, &shared, scope, true, |cursor| {
            changing_snapshot(cursor, "new-9", 2, &mut refused)
        })
        .await;
        let asked_run = scope_is_run.then_some(&run);
        let (rows, cursor) = kept(&shared, asked_run);
        assert_eq!(rows, (5..=12).collect::<Vec<_>>());
        assert_eq!(cursor.as_deref(), Some("old-4"));
        let state = shared.lock().unwrap();
        assert_eq!(state.cache.history_read_failed("thr-1"), !scope_is_run);
        assert_eq!(state.cache.run_read_failed("run-a"), scope_is_run);
    }

    #[tokio::test]
    async fn a_renumbered_threads_history_that_cannot_be_read_is_marked_unavailable() {
        a_renumbered_history_that_cannot_be_read_is_marked_unavailable(false).await;
    }

    #[tokio::test]
    async fn a_renumbered_runs_history_that_cannot_be_read_is_marked_unavailable() {
        a_renumbered_history_that_cannot_be_read_is_marked_unavailable(true).await;
    }

    // Given: a run's history read again for a renumbering, whose tab is closed and shown
    //        again while the read is out, and which the core then cannot answer
    // When: the failure arrives
    // Then: the history kept anew is neither replaced nor marked as unavailable
    #[tokio::test]
    async fn a_failed_renumbering_read_of_a_run_closed_meanwhile_changes_nothing() {
        let (thread, run) = ids();
        let shared = connected();
        let old = keep(&shared);
        shown_before_delivery(&shared, true);
        let (client, mut core) = connect().await;
        let ctx = egui::Context::default();
        tokio::join!(
            refresh(&client, &shared, &ctx, thread, Some((run, old)), true),
            async {
                for _ in 0..2 {
                    let request = core.recv_request().await.unwrap();
                    assert!(reopen(&shared) != old);
                    core.reply(&request.request_id, after_delivery(Some("stale")));
                }
            },
        );
        let state = shared.lock().unwrap();
        assert!(!state.cache.run_read_failed("run-a"));
        assert!(state.cache.run_history["run-a"].is_empty());
    }
}
