//! What ends a model's shell wait, through the real mailbox, host inbox and
//! post-tools presentation of a run: the wait only observes, the run presents.
use super::*;
use crate::mailbox::{CompletionNotice, QuestionNotice, QueuedMessage};
use crate::runtime::user_inbox::RunShellInput;
use event_bus::{AgentMessage, AgentMessageKind};
use futures_util::poll;
use serde_json::json;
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

/// The same job, held by a FIFO, through the real shell tool: after the run has
/// presented what woke a wait, polling it again waits for something new or the
/// job's end, and the next wake follows the same rule.
#[tokio::test(start_paused = true)]
async fn a_held_job_is_polled_again_only_for_new_input_or_its_end() {
    use tools::Tool;
    let (_cancel, cancelled) = watch::channel(RunInterrupt::None);
    let (_runtime, mut state) = super::delegate_cleanup_tests::fixture(cancelled);
    let parent = RunId::new(98);
    state.task.parent = Some(parent);
    let (me, parent_id) = (state.task.run_id.to_string(), parent.to_string());
    let (sender, receiver) = tokio::sync::mpsc::channel(8);
    state.channels.inbox_rx = receiver.into();
    let inbox = state.channels.user_inbox.clone();

    let directory = tempfile::tempdir().unwrap();
    let gate = directory.path().join("gate");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&gate)
            .status()
            .unwrap()
            .success()
    );
    let shell = tools::tools::Shell::new(Arc::new(sandbox::DirectSandbox::new_unchecked()));
    let ctx = tools::ToolExecutionContext {
        run_id: "shell-wake-owner".into(),
        thread_id: Some("thread".into()),
        call_id: Some("call".into()),
        shell_wait_policy: tools::executor::ShellWaitPolicy::AutoYield,
        shell_input: Some(Arc::new(shell_input(&state, parent))),
        ..Default::default()
    };
    let drive = |result: tools::ToolResult| result.content;

    // A start whose wait a parent message ends; the job keeps running.
    let command = format!("IFS= read -r _ < '{}'; printf released", gate.display());
    let mut starting =
        std::pin::pin!(shell.execute_with_context(&ctx, json!({"command": command})));
    assert!(poll!(&mut starting).is_pending());
    state
        .task
        .mailbox
        .try_push(message(
            "p1",
            &parent_id,
            &me,
            AgentMessageKind::Send,
            "first parent body",
        ))
        .unwrap();
    let started = match poll!(&mut starting) {
        std::task::Poll::Ready(result) => result.unwrap(),
        std::task::Poll::Pending => panic!("a parent message must end the start's wait"),
    };
    let handle = started.detail.as_ref().unwrap()["shell_job"]["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(drive(started).contains("A message arrived, so this wait ended"));
    let poll_args = json!({"action": "poll", "job_id": handle});

    // Not presented yet: the same message ends a poll at once.
    {
        let mut unread = std::pin::pin!(shell.execute_with_context(&ctx, poll_args.clone()));
        assert!(poll!(&mut unread).is_ready());
    }

    // The run presents it; the poll of the held job then waits, until new parent
    // input ends it exactly once and its presentation re-arms the wait.
    state.flush_scheduled_user_messages();
    state.inject_parent_messages();
    let mut waiting = std::pin::pin!(shell.execute_with_context(&ctx, poll_args.clone()));
    assert!(poll!(&mut waiting).is_pending());
    state
        .task
        .mailbox
        .try_push(message(
            "p2",
            &parent_id,
            &me,
            AgentMessageKind::Reply,
            "second parent body",
        ))
        .unwrap();
    let woken = match poll!(&mut waiting) {
        std::task::Poll::Ready(result) => result.unwrap(),
        std::task::Poll::Pending => panic!("new parent input must end the poll"),
    };
    assert!(drive(woken).contains("A message arrived, so this wait ended"));
    state.inject_parent_messages();

    // So does new host input.
    let mut waiting = std::pin::pin!(shell.execute_with_context(&ctx, poll_args.clone()));
    assert!(poll!(&mut waiting).is_pending());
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
    assert!(matches!(poll!(&mut waiting), std::task::Poll::Ready(_)));
    state.flush_scheduled_user_messages();
    let history = serde_json::to_string(&state.context.messages).unwrap();
    for body in ["first parent body", "second parent body", "host body"] {
        assert_eq!(history.matches(body).count(), 1, "{body}");
    }

    // Everything is presented: the poll waits for the job's end, and gets it.
    let mut ending = std::pin::pin!(shell.execute_with_context(&ctx, poll_args));
    assert!(poll!(&mut ending).is_pending());
    tokio::time::resume();
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .write(true)
            .open(gate)
            .unwrap()
            .write_all(b"go\n")
            .unwrap();
    })
    .await
    .unwrap();
    let end = drive(ending.await.unwrap());
    assert!(
        end.contains("status: completed") && end.contains("released"),
        "{end}"
    );
    assert!(!end.contains("A message arrived"));
}
