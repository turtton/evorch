//! For screen tests: a command the window queued is sent the way the desktop's connection sends
//! it, to a core scripted on an in-memory pipe. Each way of answering also checks that nothing
//! was sent twice.
use super::continue_refusal_tests::{accepts, answer_with, lose_with, refuses};
use super::tests::connect;
use super::*;
use workbench_protocol::envelope::{ReplyPayload, ReplyResult};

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
