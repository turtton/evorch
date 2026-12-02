//! What ends a model's shell wait, through the real mailbox, host inbox and
//! post-tools presentation of a run: the wait only observes, the run presents.
use super::*;
use crate::mailbox::{CompletionNotice, QuestionNotice, QueuedMessage};
use crate::runtime::user_inbox::RunShellInput;
use event_bus::{AgentMessage, AgentMessageKind};
use futures_util::poll;
use tools::executor::ShellInputControl;

fn message(id: &str, from: &str, to: &str, kind: AgentMessageKind, content: &str) -> AgentMessage {
    AgentMessage {
        message_id: id.into(),
        sender_run_id: from.into(),
        recipient_run_id: to.into(),
        reply_to: (kind == AgentMessageKind::Reply).then(|| "earlier".into()),
        kind,
        content: content.into(),
    }
}

fn shell_input(state: &LoopState, parent: RunId) -> RunShellInput {
    RunShellInput {
        inbox: state.channels.user_inbox.clone(),
        mailbox: state.task.mailbox.clone(),
        parent: Some(parent.to_string()),
    }
}

#[tokio::test]
async fn only_host_input_and_the_direct_parents_messages_end_a_shell_wait() {
    let (_cancel, cancelled) = watch::channel(RunInterrupt::None);
    let (_runtime, mut state) = super::delegate_cleanup_tests::fixture(cancelled);
    let (parent, child) = (RunId::new(98), RunId::new(99));
    state.task.parent = Some(parent);
    let me = state.task.run_id.to_string();
    let input = shell_input(&state, parent);
    for kind in [
        AgentMessageKind::Send,
        AgentMessageKind::Reply,
        AgentMessageKind::Steering,
    ] {
        let wake = input.wait_for_input();
        tokio::pin!(wake);
        assert!(poll!(&mut wake).is_pending());
        // A child's message, its typed completion and a runtime question
        // notice reach the run by their own paths and never end the wait.
        state
            .task
            .mailbox
            .try_push(message(
                "c1",
                &child.to_string(),
                &me,
                kind.clone(),
                "from child",
            ))
            .unwrap();
        let notice = CompletionNotice::new(Some(state.task.run_id), child, 1);
        state
            .task
            .mailbox
            .try_push_completion(
                message(
                    "c2",
                    &child.to_string(),
                    &me,
                    AgentMessageKind::Send,
                    "child finished",
                ),
                notice,
            )
            .unwrap();
        state
            .task
            .mailbox
            .try_push_queued(QueuedMessage::question(
                message(
                    "question-notice-q",
                    "runtime",
                    &me,
                    AgentMessageKind::Steering,
                    "a question",
                ),
                Arc::new(QuestionNotice::new(
                    "q".into(),
                    state.task.run_id,
                    child,
                    true,
                )),
            ))
            .unwrap();
        assert!(poll!(&mut wake).is_pending(), "{kind:?}");
        state
            .task
            .mailbox
            .try_push(message(
                "p1",
                &parent.to_string(),
                &me,
                kind.clone(),
                "from parent",
            ))
            .unwrap();
        assert!(poll!(&mut wake).is_ready(), "{kind:?}");
        state.task.mailbox.drain_queued_where(|_| true);
    }
}

#[tokio::test]
async fn presented_input_ends_a_wait_once_and_is_never_replayed() {
    let (_cancel, cancelled) = watch::channel(RunInterrupt::None);
    let (_runtime, mut state) = super::delegate_cleanup_tests::fixture(cancelled);
    let parent = RunId::new(98);
    state.task.parent = Some(parent);
    let me = state.task.run_id.to_string();
    let (sender, receiver) = tokio::sync::mpsc::channel(8);
    state.channels.inbox_rx = receiver.into();
    let inbox = state.channels.user_inbox.clone();
    let input = shell_input(&state, parent);

    let wake = input.wait_for_input();
    tokio::pin!(wake);
    assert!(poll!(&mut wake).is_pending());
    // Three arrivals during one wait: two from the parent, one from the host.
    for (id, kind, text) in [
        ("p1", AgentMessageKind::Send, "parent body one"),
        ("p2", AgentMessageKind::Steering, "parent body two"),
    ] {
        state
            .task
            .mailbox
            .try_push(message(id, &parent.to_string(), &me, kind, text))
            .unwrap();
    }
    inbox
        .enqueue(Some("host"), |seq| {
            sender.try_send((
                "host body".into(),
                true,
                Some("host".into()),
                seq,
                crate::ModelPreferenceUpdate::Keep,
            ))
        })
        .unwrap();
    assert!(poll!(&mut wake).is_ready());
    // The wait consumed nothing: every body is still waiting to be presented.
    assert_eq!(state.task.mailbox.len(), 2);
    assert_eq!(inbox.status().pending, 1);

    // The post-tools boundary presents each body exactly once.
    state.flush_scheduled_user_messages();
    state.inject_parent_messages();
    let history = serde_json::to_string(&state.context.messages).unwrap();
    for body in ["parent body one", "parent body two", "host body"] {
        assert_eq!(history.matches(body).count(), 1, "{body}");
    }
    assert_eq!(inbox.status().pending, 0);
    assert!(state.task.mailbox.is_empty());

    // Polling the same job again waits for something new.
    let again = input.wait_for_input();
    tokio::pin!(again);
    assert!(poll!(&mut again).is_pending());
    state
        .task
        .mailbox
        .try_push(message(
            "p3",
            &parent.to_string(),
            &me,
            AgentMessageKind::Reply,
            "parent body three",
        ))
        .unwrap();
    assert!(poll!(&mut again).is_ready());
}
