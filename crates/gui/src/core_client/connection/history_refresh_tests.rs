use super::*;
use crate::core_client::transcript::branching::{Inheritance, inheritance};
use workbench_protocol::{
    commands::ForkSeed,
    envelope::{Control, ReplyPayload, ReplyResult, RequestBody},
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    events::{EventCursor, ResyncReason, SnapshotItem, SubscriptionStarted},
    ids::{PageCursor, RequestId, SnapshotId, SubscriptionId},
    namespaces::{ConversationEvent, ProjectionEvent},
    views::{
        BranchOrigin, CommittedMessage, MessageContent, MessageRole, Page, RunPhase, RunRole,
        RunSummary, ThreadState, ThreadSummary,
    },
    wire::{InstanceEpoch, MessageCount, Revision, Sequence, UnixMillis},
};

fn message(thread: &ThreadId, index: u64, text: &str) -> CommittedMessage {
    CommittedMessage {
        thread: thread.clone(),
        run: RunId::new("root").unwrap(),
        index: Sequence(index),
        role: MessageRole::Assistant,
        content: MessageContent::Inline { text: text.into() },
        context_len: None,
        tool: None,
        presentation: None,
    }
}

fn newest(items: Vec<CommittedMessage>, older: Option<&str>) -> Page<CommittedMessage> {
    Page {
        items,
        next_cursor: older.map(|cursor| PageCursor::new(cursor).unwrap()),
        snapshot_revision: Revision(1),
    }
}

const NEW_CUT: EventCursor = EventCursor {
    core_epoch: InstanceEpoch(7),
    sequence: Sequence(4),
};

fn prior(thread: &ThreadId, old: CommittedMessage) -> Arc<Mutex<Shared>> {
    let mut shared = Shared {
        selected_thread: Some(thread.clone()),
        ..Default::default()
    };
    shared.cache.at(EventCursor {
        core_epoch: InstanceEpoch(6),
        sequence: Sequence(45),
    });
    shared.cache.history_page(
        thread.as_str(),
        newest(vec![old], Some("stale-cursor")),
        false,
    );
    Arc::new(Mutex::new(shared))
}

async fn expect_history(
    core: &mut workbench_client::fake::FakeServer,
    thread: &ThreadId,
) -> RequestId {
    start_snapshot(core, vec![SnapshotItem::Thread(summary(thread))]).await;
    expect_page(core, thread, None).await
}

fn summary(thread: &ThreadId) -> ThreadSummary {
    ThreadSummary {
        id: thread.clone(),
        project: ProjectId::new("project").unwrap(),
        title: "Selected".into(),
        state: ThreadState::Idle,
        lead_thread: None,
        branch_origin: None,
        lane: false,
        revision: Revision(1),
        updated_at: UnixMillis(0),
    }
}

async fn start_snapshot(core: &mut workbench_client::fake::FakeServer, items: Vec<SnapshotItem>) {
    let subscribe = core.recv_request().await.unwrap();
    assert!(matches!(
        subscribe.body,
        RequestBody::Control(Control::Subscribe(Subscribe { after: None, .. }))
    ));
    core.reply(
        &subscribe.request_id,
        ReplyResult::Success(ReplyPayload::SubscriptionStarted(SubscriptionStarted {
            subscription_id: SubscriptionId::new("new-cut").unwrap(),
            snapshot_id: Some(SnapshotId::new("snapshot").unwrap()),
            high_water: NEW_CUT,
            initial_page: Some(Page {
                items,
                next_cursor: None,
                snapshot_revision: Revision(1),
            }),
        })),
    );
}

async fn expect_page(
    core: &mut workbench_client::fake::FakeServer,
    thread: &ThreadId,
    cursor: Option<&str>,
) -> RequestId {
    let read = core.recv_request().await.unwrap();
    assert_eq!(
        read.body,
        RequestBody::Query(Query::Conversation(
            ConversationQuery::ReadCommittedHistory(ReadCommittedHistory {
                thread: thread.clone(),
                run: None,
                direction: HistoryDirection::Backward,
                page: PageRequest {
                    cursor: cursor.map(|cursor| PageCursor::new(cursor).unwrap()),
                    ..Default::default()
                },
            }),
        ))
    );
    read.request_id
}

#[tokio::test]
async fn resync_prepares_the_ancestor_rows_of_an_empty_branch() {
    resync_empty_branch(Parent::Available).await;
}

#[tokio::test]
async fn resync_does_not_show_the_old_prefix_when_the_parent_is_missing_or_unreadable() {
    resync_empty_branch(Parent::Deleted).await;
    resync_empty_branch(Parent::ReadFailed).await;
}

#[derive(Clone, Copy)]
enum Parent {
    Available,
    Deleted,
    ReadFailed,
}

async fn resync_empty_branch(parent_status: Parent) {
    let (client, mut core) = super::tests::connect().await;
    let child = ThreadId::new("selected").unwrap();
    let parent = ThreadId::new("parent").unwrap();
    let mut boundary = message(&parent, 1, "");
    boundary.role = MessageRole::TurnBoundary;
    boundary.context_len = Some(MessageCount(2));
    let mut branch = summary(&child);
    branch.branch_origin = Some(BranchOrigin {
        parent_thread: parent.clone(),
        point: ForkSeed {
            source_run_id: boundary.run.clone(),
            context_len: boundary.context_len.unwrap(),
        },
    });
    let old = message(&parent, 0, "old inherited row");
    let fresh = message(&parent, 0, "current inherited row");
    let shared = Arc::new(Mutex::new(Shared {
        selected_thread: Some(child.clone()),
        ..Default::default()
    }));
    {
        let mut state = shared.lock().unwrap();
        state.cache.snapshot(SnapshotItem::Thread(branch.clone()));
        state.cache.snapshot(SnapshotItem::Thread(summary(&parent)));
        state
            .cache
            .history_page(child.as_str(), newest(vec![], None), false);
        state.cache.history_page(
            parent.as_str(),
            newest(vec![old, boundary.clone()], None),
            false,
        );
        assert!(matches!(
            inheritance(&state.cache, &child),
            Inheritance::Ready { .. }
        ));
    }
    tokio::join!(
        async {
            let opened = open_session(&client, history_to_restore(&shared).as_ref())
                .await
                .ok()
                .unwrap();
            let view = inheritance(&opened.cache, &child);
            match parent_status {
                Parent::Available => assert!(matches!(view,
                    Inheritance::Ready { rows, .. } if rows == [&fresh, &boundary])),
                Parent::Deleted => {
                    assert!(matches!(view, Inheritance::Unreadable { retry: None, .. }))
                }
                Parent::ReadFailed => assert!(matches!(view,
                    Inheritance::Unreadable { retry: Some(Pull::First(thread)), .. } if thread == parent)),
            }
        },
        async {
            let mut items = vec![SnapshotItem::Thread(branch)];
            if !matches!(parent_status, Parent::Deleted) {
                items.push(SnapshotItem::Thread(summary(&parent)));
            }
            start_snapshot(&mut core, items).await;
            let read = expect_page(&mut core, &child, None).await;
            core.reply(&read, committed_page(vec![], None));
            if matches!(parent_status, Parent::Deleted) {
                return;
            }
            let read = expect_page(&mut core, &parent, None).await;
            if matches!(parent_status, Parent::ReadFailed) {
                core.reply(&read, history_error());
                return;
            }
            core.reply(
                &read,
                committed_page(
                    vec![message(&parent, 2, "after branch point")],
                    Some("parent-older"),
                ),
            );
            let read = expect_page(&mut core, &parent, Some("parent-older")).await;
            core.reply(
                &read,
                committed_page(vec![fresh.clone(), boundary.clone()], None),
            );
        },
    );
}

#[tokio::test]
async fn resync_reads_past_a_child_only_tail_to_the_visible_root() {
    let (client, mut core) = super::tests::connect().await;
    let thread = ThreadId::new("selected").unwrap();
    let shared = prior(&thread, message(&thread, 0, "an old root row"));
    let mut child = message(&thread, 0, "not shown in the conversation");
    child.run = RunId::new("child").unwrap();
    let root = message(&thread, 0, "a visible root row");
    tokio::join!(
        async {
            let opened = open_session(&client, history_to_restore(&shared).as_ref())
                .await
                .ok()
                .unwrap();
            let visible: Vec<_> = opened.cache.history[thread.as_str()]
                .iter()
                .filter(|row| opened.cache.shows_in_thread(row))
                .collect();
            assert_eq!(visible, [&root]);
        },
        async {
            start_snapshot(
                &mut core,
                vec![
                    SnapshotItem::Thread(summary(&thread)),
                    SnapshotItem::Run(RunSummary {
                        id: child.run.clone(),
                        thread: thread.clone(),
                        parent_run: Some(root.run.clone()),
                        role: RunRole::Worker,
                        phase: RunPhase::Running,
                        revision: Revision(1),
                    }),
                ],
            )
            .await;
            let read = expect_page(&mut core, &thread, None).await;
            core.reply(
                &read,
                committed_page(vec![child.clone()], Some("older-root")),
            );
            let read = expect_page(&mut core, &thread, Some("older-root")).await;
            core.reply(
                &read,
                committed_page(vec![root.clone()], Some("still-older")),
            );
        },
    );
}

#[tokio::test]
async fn resync_checks_for_a_new_selection_before_publishing() {
    let (client, mut core) = super::tests::connect().await;
    let first = ThreadId::new("first").unwrap();
    let next = ThreadId::new("next").unwrap();
    let shared = prior(&first, message(&first, 0, "old first"));
    let old_next = message(&next, 0, "old next");
    let new_next = message(&next, 0, "new next");
    shared.lock().unwrap().cache.history_page(
        next.as_str(),
        newest(vec![old_next.clone()], None),
        false,
    );
    tokio::join!(
        async {
            let opened = open_session(&client, history_to_restore(&shared).as_ref())
                .await
                .ok()
                .unwrap();
            let installed = install_session(
                &client,
                &shared,
                &egui::Context::default(),
                opened,
                &mut Vec::new(),
            )
            .await
            .ok()
            .unwrap();
            assert_eq!(installed.selected_history.as_ref(), Some(&next));
            assert_eq!(
                shared.lock().unwrap().cache.history.get(next.as_str()),
                Some(&vec![new_next.clone()])
            );
        },
        async {
            start_snapshot(
                &mut core,
                vec![
                    SnapshotItem::Thread(summary(&first)),
                    SnapshotItem::Thread(summary(&next)),
                ],
            )
            .await;
            let read = expect_page(&mut core, &first, None).await;
            shared.lock().unwrap().selected_thread = Some(next.clone());
            core.reply(
                &read,
                committed_page(vec![message(&first, 0, "new first")], None),
            );
            let read = expect_page(&mut core, &next, None).await;
            {
                let state = shared.lock().unwrap();
                assert_eq!(
                    state.projection, 0,
                    "do not publish while the new selection is loading"
                );
                assert_eq!(state.cache.history[next.as_str()], [old_next]);
            }
            core.reply(&read, committed_page(vec![new_next.clone()], None));
        },
    );
}

fn committed_page(items: Vec<CommittedMessage>, older: Option<&str>) -> ReplyResult {
    ReplyResult::Success(ReplyPayload::Query(QueryReply::Conversation(
        ConversationReply::CommittedHistory(newest(items, older)),
    )))
}

fn history_error() -> ReplyResult {
    ReplyResult::Error(WorkbenchError::new(
        ErrorCode::StorageUnavailable,
        "history unavailable",
        RetryAdvice::Never,
    ))
}

#[tokio::test]
async fn resync_publishes_the_selected_history_with_the_new_snapshot() {
    let (client, mut core) = super::tests::connect().await;
    let thread = ThreadId::new("selected").unwrap();
    let old = message(&thread, 0, "previously visible");
    let current = message(&thread, 0, "validated by the new cut");
    let committed = message(&thread, 1, "committed while opening the session");
    let shared = prior(&thread, old.clone());
    tokio::join!(
        async {
            let Opened {
                cache,
                capabilities,
                delivered,
                ..
            } = open_session(&client, history_to_restore(&shared).as_ref())
                .await
                .ok()
                .unwrap();
            let mut state = shared.lock().unwrap();
            state.begin_session(cache, capabilities, &delivered, Vec::new());
            assert_eq!(
                state.cache.history.get(thread.as_str()),
                Some(&vec![current.clone(), committed.clone()])
            );
            assert_eq!(
                state.cache.older[thread.as_str()]
                    .as_ref()
                    .unwrap()
                    .as_str(),
                "new-cursor"
            );
            assert!(!state.cache.want_history(thread.as_str()));
        },
        async {
            let read = expect_history(&mut core, &thread).await;
            assert_eq!(shared.lock().unwrap().cache.history[thread.as_str()], [old]);
            for (sequence, message) in [(5, current.clone()), (6, committed.clone())] {
                core.event(EventEnvelope {
                    subscription_id: SubscriptionId::new("new-cut").unwrap(),
                    cursor: EventCursor {
                        sequence: Sequence(sequence),
                        ..NEW_CUT
                    },
                    caused_by_request_id: None,
                    event: UiEvent::Conversation(ConversationEvent::MessageCommitted { message }),
                });
            }
            core.reply(
                &read,
                committed_page(vec![current.clone()], Some("new-cursor")),
            );
        }
    );
}

#[tokio::test]
async fn resync_does_not_hide_empty_or_failed_history_with_old_rows() {
    for failed in [false, true] {
        let (client, mut core) = super::tests::connect().await;
        let thread = ThreadId::new("selected").unwrap();
        let shared = prior(&thread, message(&thread, 0, "previously visible"));
        tokio::join!(
            async {
                let opened = open_session(&client, history_to_restore(&shared).as_ref())
                    .await
                    .ok()
                    .unwrap();
                assert!(opened.history.contains(&thread));
                let mut state = shared.lock().unwrap();
                state.begin_session(
                    opened.cache,
                    opened.capabilities,
                    &opened.delivered,
                    Vec::new(),
                );
                assert!(
                    state
                        .cache
                        .history
                        .get(thread.as_str())
                        .is_none_or(Vec::is_empty)
                );
                assert!(
                    state
                        .cache
                        .older
                        .get(thread.as_str())
                        .and_then(Option::as_ref)
                        .is_none()
                );
                assert_eq!(state.cache.history_read_failed(thread.as_str()), failed);
                assert!(!state.cache.want_history(thread.as_str()));
            },
            async {
                let read = expect_history(&mut core, &thread).await;
                let reply = if failed {
                    history_error()
                } else {
                    committed_page(Vec::new(), None)
                };
                core.reply(&read, reply);
            },
        );
    }
}

#[tokio::test]
async fn a_resync_during_the_history_read_rejects_the_uninstalled_cut() {
    let (client, mut core) = super::tests::connect().await;
    let thread = ThreadId::new("selected").unwrap();
    tokio::join!(
        async {
            assert!(matches!(
                open_session(&client, Some(&thread)).await,
                Err(OpenFailed::Ended(events)) if matches!(
                    events.last().map(|envelope| &envelope.event),
                    Some(UiEvent::Projection(ProjectionEvent::ResyncRequired {
                        reason: ResyncReason::EpochChanged,
                    }))
                )
            ));
        },
        async {
            let read = expect_history(&mut core, &thread).await;
            core.event(EventEnvelope {
                subscription_id: SubscriptionId::new("new-cut").unwrap(),
                cursor: EventCursor {
                    core_epoch: InstanceEpoch(8),
                    sequence: Sequence(0),
                },
                caused_by_request_id: None,
                event: UiEvent::Projection(ProjectionEvent::ResyncRequired {
                    reason: ResyncReason::EpochChanged,
                }),
            });
            core.reply(
                &read,
                committed_page(vec![message(&thread, 0, "obsolete cut")], None),
            );
        }
    );
}
