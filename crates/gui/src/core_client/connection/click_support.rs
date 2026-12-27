//! For screen tests: a command the window queued is sent the way the desktop's connection sends
//! it, to a core scripted on an in-memory pipe. Each way of answering also checks that nothing
//! was sent twice.
use super::continue_refusal_tests::{accepts, answer_with, lose_with, refuses};
use super::tests::connect;
use super::*;
use workbench_protocol::envelope::{ReplyPayload, ReplyResult, RequestBody};
use workbench_protocol::events::{EventCursor, EventEnvelope, UiEvent};
use workbench_protocol::ids::SubscriptionId;
use workbench_protocol::wire::{InstanceEpoch, Sequence};

pub(in crate::core_client) enum Answer {
    Accept,
    /// Accepted, with this reply.
    With(Box<workbench_protocol::commands::CommandReply>),
    Refuse(&'static str),
    /// The connection drops before the core answers.
    Lose,
}

pub(in crate::core_client) fn deliver(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    command: Command,
    answer: Answer,
) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let Some(reply) = scripted(answer) else {
                lose_with(shared, ctx, &mut Vec::new(), command, None).await;
                return;
            };
            answer_with(shared, ctx, command, None, reply, &[]).await;
        });
}

/// What the core sends for `answer`; nothing when the connection drops instead.
fn scripted(answer: Answer) -> Option<ReplyResult> {
    Some(match answer {
        Answer::Accept => accepts(),
        Answer::With(reply) => ReplyResult::Success(ReplyPayload::Command(*reply)),
        Answer::Refuse(reason) => refuses(reason),
        Answer::Lose => return None,
    })
}

/// [`deliver`] for a command a feature asked for, whose reply goes back to that feature.
pub(in crate::core_client) fn deliver_feature(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    action: FeatureAction,
    answer: Answer,
) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (client, mut core) = connect().await;
            let reply = scripted(answer);
            let mut uncertain = Vec::new();
            tokio::join!(
                send_feature(&client, shared, ctx, &mut uncertain, action),
                async {
                    let request = core.recv_request().await.unwrap();
                    match reply {
                        Some(reply) => core.reply(&request.request_id, reply),
                        None => core.close(),
                    }
                },
            );
            drop(client);
            core.close();
            if let Some(request) = core.recv_request().await {
                panic!("nothing was resent, but: {:?}", request.body);
            }
        });
}

/// [`deliver`] for a command as it left the window, with the draft it was written in.
pub(in crate::core_client) fn deliver_action(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    action: Action,
    answer: Answer,
) {
    let Action::Command { command, draft } = action else {
        panic!("a command was expected");
    };
    let reply = scripted(answer).expect("an answer");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(answer_with(shared, ctx, command, draft, reply, &[]));
}

/// Runs the queued read `action` as the connection does, against a core that answers `result`;
/// returns what was asked.
pub(in crate::core_client) fn deliver_read(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    action: Action,
    result: ReplyResult,
) -> RequestBody {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (client, mut core) = connect().await;
            let (_, asked) = tokio::join!(read_forwarded(&client, shared, ctx, action), async {
                let request = core.recv_request().await.unwrap();
                core.reply(&request.request_id, result);
                request.body
            });
            drop(client);
            core.close();
            if let Some(request) = core.recv_request().await {
                panic!("one read only, but also: {:?}", request.body);
            }
            asked
        })
}

/// Applies `events` as the connection applies one run of them that arrived together.
pub(in crate::core_client) fn apply(shared: &Arc<Mutex<Shared>>, events: Vec<UiEvent>) {
    let cursor = |sequence| EventCursor {
        core_epoch: InstanceEpoch(7),
        sequence: Sequence(sequence),
    };
    let events = (1..)
        .zip(events)
        .map(|(sequence, event)| EventEnvelope {
            subscription_id: SubscriptionId::new("sub").unwrap(),
            cursor: cursor(sequence),
            caused_by_request_id: None,
            event,
        })
        .collect();
    let mut shared = shared.lock().unwrap();
    shared.cache.at(cursor(0));
    let applied = catch_up::apply(
        |_| true,
        &mut shared,
        events,
        false,
        web_time::Instant::now(),
    );
    assert!(applied.end.is_none(), "the events were applied");
}

/// [`deliver`] of an accepted command whose `events` arrive while the core has not replied yet.
pub(in crate::core_client) fn deliver_behind(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    command: Command,
    events: Vec<UiEvent>,
) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (client, mut core) = connect().await;
            let pending = Pending::command(&command, None);
            let mut uncertain = Vec::new();
            tokio::join!(
                send_command(&client, shared, ctx, &mut uncertain, command, pending),
                async {
                    let request = core.recv_request().await.unwrap();
                    apply(shared, events);
                    core.reply(&request.request_id, accepts());
                },
            );
            drop(client);
            core.close();
            if let Some(request) = core.recv_request().await {
                panic!("nothing was resent, but: {:?}", request.body);
            }
        });
}

/// An error answer to a read.
pub(in crate::core_client) fn read_refused() -> ReplyResult {
    refuses("the run could not be read")
}
