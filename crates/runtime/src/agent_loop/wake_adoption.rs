use super::LoopState;
use super::idle_compaction::{IdleEvent, IdleWait};
use crate::runtime::user_inbox::UserInput;
use tokio::sync::watch;

type Changed = Result<(), watch::error::RecvError>;

pub(super) enum InputWake {
    Quiesce,
    Cancel(Changed),
    Deliveries(Changed),
    Answers(Changed),
    Inbox(Option<UserInput>),
    Mailbox(Changed),
    Idle(IdleEvent),
}

impl LoopState {
    #[cfg(test)]
    pub(super) async fn next_input_wake(
        &mut self,
        quiesce: &mut watch::Receiver<u64>,
        deliveries: &mut watch::Receiver<u64>,
        answers: &mut watch::Receiver<u64>,
    ) -> InputWake {
        self.next_input_wake_with_idle(quiesce, deliveries, answers, &mut None)
            .await
    }

    pub(super) async fn next_input_wake_with_idle(
        &mut self,
        quiesce: &mut watch::Receiver<u64>,
        deliveries: &mut watch::Receiver<u64>,
        answers: &mut watch::Receiver<u64>,
        idle: &mut Option<IdleWait>,
    ) -> InputWake {
        // A wake that did not resume execution has finished handling its input.
        // Resuming and terminal paths instead release after publication or drop.
        #[cfg(any(test, feature = "idle-test-support"))]
        if self.wake_adoption.is_some() {
            self.channels.user_inbox.hold_ignored_wake_adoption_gate();
        }
        self.wake_adoption = None;
        let inbox = self.channels.user_inbox.clone();
        let (wake, adoption) = inbox
            .adopt_wake(async {
                tokio::select! {
                    biased;
                    _ = quiesce.changed() => InputWake::Quiesce,
                    changed = self.channels.cancel_rx.changed() => InputWake::Cancel(changed),
                    changed = deliveries.changed() => InputWake::Deliveries(changed),
                    changed = answers.changed() => InputWake::Answers(changed),
                    message = self.channels.inbox_rx.recv() => InputWake::Inbox(message),
                    changed = self.channels.mailbox_version_rx.changed() => InputWake::Mailbox(changed),
                    event = super::idle_compaction::next_event(idle) => InputWake::Idle(event),
                }
            })
            .await;
        self.wake_adoption = Some(adoption);
        wake
    }
}

#[cfg(test)]
mod tests;
