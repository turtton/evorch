//! For screen tests: a command the window queued is sent the way the desktop's connection sends
//! it, to a core scripted on an in-memory pipe. Each way of answering also checks that nothing
//! was sent twice.
use super::continue_refusal_tests::{accepts, answer_with, lose_with, refuses};
use super::*;

pub(in crate::core_client) enum Answer {
    Accept,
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
            let reply = match answer {
                Answer::Accept => accepts(),
                Answer::Refuse(reason) => refuses(reason),
                Answer::Lose => {
                    lose_with(shared, ctx, &mut Vec::new(), command, None).await;
                    return;
                }
            };
            answer_with(shared, ctx, command, None, reply, &[]).await;
        });
}
