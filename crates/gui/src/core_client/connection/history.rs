//! The read of one page of a thread's committed history, or of one run of it.
use std::sync::{Arc, Mutex};

use workbench_client::WorkbenchClient;
use workbench_protocol::namespaces::{ConversationQuery, ConversationReply};
use workbench_protocol::{
    ids::{RunId, ThreadId},
    queries::{HistoryDirection, PageRequest, Query, QueryReply, ReadCommittedHistory},
};

use super::{Shared, failure_reason, queue, update};
use crate::core_client::cache::RunGeneration;

/// The invalidation contains no body. Keep histories that are already displayed
/// fresh without fetching transcripts for threads the window hasn't opened.
pub(super) async fn refresh_for_reminder(
    client: &WorkbenchClient,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    thread: ThreadId,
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
        (cache.history.contains_key(thread.as_str()), runs)
    };
    if thread_open {
        read_page(client, shared, ctx, thread.clone(), None, Read::Refresh).await;
    }
    for run in runs {
        read_page(
            client,
            shared,
            ctx,
            thread.clone(),
            Some(run),
            Read::Refresh,
        )
        .await;
    }
}

/// Reads the page on the connection's task and gives the answer to the history it was
/// asked for. A run is asked for in one generation of its kept history
/// ([`crate::core_client::cache::Cache::want_run`]): a read queued before that history was
/// dropped never reaches the wire, and an answer that comes after it was dropped (and
/// perhaps kept again) changes nothing, whether it is a page or a failure.
pub(super) async fn read(
    client: &WorkbenchClient,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    thread: ThreadId,
    run: Option<(RunId, RunGeneration)>,
    older: bool,
) {
    let which = if older { Read::Older } else { Read::Newest };
    read_page(client, shared, ctx, thread, run, which).await;
}

/// Which page of a history is read, and how the answer joins the rows already kept.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
    /// The newest page, which replaces what is kept.
    Newest,
    /// The newest page read again after a change: it replaces only the tail it covers.
    Refresh,
    /// The page before the oldest kept row.
    Older,
}

async fn read_page(
    client: &WorkbenchClient,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    thread: ThreadId,
    run: Option<(RunId, RunGeneration)>,
    which: Read,
) {
    let older = which == Read::Older;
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
                None if which == Read::Refresh => s.cache.history_refreshed(thread.as_str(), page),
                None => s.cache.history_page(thread.as_str(), page, older),
                Some((run, _)) if which == Read::Refresh => {
                    s.cache.run_history_refreshed(run.as_str(), page);
                }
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

    fn rows_page(indices: &[u64], older: &str) -> ReplyResult {
        ReplyResult::Success(ReplyPayload::Query(QueryReply::Conversation(
            ConversationReply::CommittedHistory(Page {
                items: indices.iter().map(|index| message(*index)).collect(),
                next_cursor: Some(PageCursor::new(older).unwrap()),
                snapshot_revision: Revision(2),
            }),
        )))
    }

    // Given: a thread whose newest page and one older page are shown
    // When: a reminder fires and the bodyless change re-reads the newest page, which now holds
    //       the card
    // Then: the card is added once and the older rows and their cursor stay
    #[tokio::test]
    async fn a_reminder_change_keeps_the_older_pages_already_read() {
        let (thread, _) = ids();
        let shared = connected();
        {
            let mut state = shared.lock().unwrap();
            state.cache.history_page(
                "thr-1",
                Page {
                    items: (5..=8).map(message).collect(),
                    next_cursor: Some(PageCursor::new("older-1").unwrap()),
                    snapshot_revision: Revision(1),
                },
                false,
            );
            state.cache.history_page(
                "thr-1",
                Page {
                    items: (1..=4).map(message).collect(),
                    next_cursor: Some(PageCursor::new("older-2").unwrap()),
                    snapshot_revision: Revision(1),
                },
                true,
            );
        }
        let (client, mut core) = connect().await;
        let ctx = egui::Context::default();
        tokio::join!(
            refresh_for_reminder(&client, &shared, &ctx, thread),
            async {
                let request = core.recv_request().await.unwrap();
                core.reply(&request.request_id, rows_page(&[7, 8, 9], "older-1"));
                let receipts = core.recv_request().await.unwrap();
                core.reply(&receipts.request_id, unusable());
            },
        );
        let state = shared.lock().unwrap();
        let kept: Vec<u64> = state.cache.history["thr-1"]
            .iter()
            .map(|m| m.index.get())
            .collect();
        assert_eq!(kept, (1..=9).collect::<Vec<_>>());
        let cursor = state.cache.older["thr-1"].as_ref().unwrap();
        assert_eq!(cursor.as_str(), "older-2");
    }
}
