use super::*;
use workbench_protocol::{
    envelope::{Control, ReplyPayload, ReplyResult, RequestBody},
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    events::{EventCursor, ResyncReason, SnapshotItem, SubscriptionStarted},
    ids::{PageCursor, RequestId, SnapshotId, SubscriptionId},
    namespaces::{ConversationEvent, ProjectionEvent},
    views::{CommittedMessage, MessageContent, MessageRole, Page, ThreadState, ThreadSummary},
    wire::{InstanceEpoch, Revision, Sequence, UnixMillis},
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
                items: vec![SnapshotItem::Thread(ThreadSummary {
                    id: thread.clone(),
                    project: ProjectId::new("project").unwrap(),
                    title: "Selected".into(),
                    state: ThreadState::Idle,
                    lead_thread: None,
                    branch_origin: None,
                    lane: false,
                    revision: Revision(1),
                    updated_at: UnixMillis(0),
                })],
                next_cursor: None,
                snapshot_revision: Revision(1),
            }),
        })),
    );
    let read = core.recv_request().await.unwrap();
    assert_eq!(
        read.body,
        RequestBody::Query(Query::Conversation(
            ConversationQuery::ReadCommittedHistory(ReadCommittedHistory {
                thread: thread.clone(),
                run: None,
                direction: HistoryDirection::Backward,
                page: PageRequest::default(),
            }),
        ))
    );
    read.request_id
}

fn committed_page(items: Vec<CommittedMessage>, older: Option<&str>) -> ReplyResult {
    ReplyResult::Success(ReplyPayload::Query(QueryReply::Conversation(
        ConversationReply::CommittedHistory(newest(items, older)),
    )))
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
                assert_eq!(opened.history.as_ref(), Some(&thread));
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
                    ReplyResult::Error(WorkbenchError::new(
                        ErrorCode::StorageUnavailable,
                        "history unavailable",
                        RetryAdvice::Never,
                    ))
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
