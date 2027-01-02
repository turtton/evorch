//! What becomes of the desktop's bubble of a composer message as the core answers it, or does
//! not. The message goes through the composer's hold and the real queue, and the core is
//! scripted on an in-memory pipe: every wait is for a message it sends.
use super::continue_refusal_tests::{
    accepts, answer_with, applied, lose_with, reconcile_with, refuses, rejected,
};
use super::resync_tests::thread;
use super::*;
use crate::core_client::conversation::{HeldSend, Reattach, ready_files};
use crate::core_client::web_shell::outbox::{Intent, State};
use crate::core_client::{ClientAttachmentDraft, Draft, QUEUE_FULL, apply_outbox};
use workbench_protocol::{
    commands::{AttachmentRef, ComposerRole, SendChat},
    ids::{AttachmentId, SubmissionId},
};

/// A connected desktop window with the thread `t`, and a new conversation `n` open.
fn window() -> (Arc<Mutex<Shared>>, egui::Context) {
    let mut shared = Shared {
        connected: true,
        ..Shared::default()
    };
    shared.web_outbox.set_desktop(true);
    shared
        .cache
        .threads
        .insert("t".into(), thread("t", "Fix the build"));
    shared
        .new_conversations
        .insert(ProjectId::new("p").unwrap(), ThreadId::new("n").unwrap());
    (Arc::new(Mutex::new(shared)), egui::Context::default())
}

fn upload() -> AttachmentId {
    AttachmentId::new("up-a").unwrap()
}

fn ready_file() -> ClientAttachmentDraft {
    let mut file = ClientAttachmentDraft::new(
        ProjectId::new("p").unwrap(),
        crate::attachments::AttachmentFile {
            draft_id: "a".into(),
            filename: "a.txt".into(),
            media_type: "text/plain".into(),
            bytes: b"hello".to_vec(),
        },
    );
    file.upload_id = Some(upload());
    file.reference = Some(AttachmentRef {
        id: upload(),
        filename: "a.txt".into(),
        media_type: "text/plain".into(),
        byte_length: 5,
        sha256: String::new(),
    });
    file
}

/// Types `text` into the composer of `id` and presses Send: the hold, the flush and the queue
/// `tx`. A thread the core does not have is sent as its first message.
fn send_into(
    shared: &Arc<Mutex<Shared>>,
    id: &str,
    text: &str,
    reattach: Reattach,
    files: Vec<ClientAttachmentDraft>,
    tx: &mpsc::Sender<Action>,
) {
    let mut s = shared.lock().unwrap();
    if !files.is_empty() {
        s.attachment_drafts.insert(id.into(), files);
    }
    let attachments = ready_files(&s.attachment_drafts, id);
    let exists = s.cache.threads.contains_key(id);
    let context = (
        s.projection,
        s.cache.cursor().map(|cursor| cursor.core_epoch),
        s.syncing(),
    );
    let submission = uuid::Uuid::new_v4().to_string();
    let chat = SendChat {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new(id).unwrap(),
        submission_id: SubmissionId::new(submission.clone()).unwrap(),
        composer_role: ComposerRole::Orchestrator,
        text: text.into(),
        skills: vec![],
        attachments: attachments.clone(),
        model_preference: None,
        fork_seed: None,
        thread_review: None,
    };
    let command = Command::Conversation(if exists {
        ConversationCommand::SendChat(chat)
    } else {
        ConversationCommand::CreateExecution(chat)
    });
    let draft = s.drafts.entry(id.into()).or_default();
    *draft = Draft {
        text: text.into(),
        revision: draft.revision + 1,
        reattach,
    };
    let action = Action::Command {
        command,
        draft: Some((id.into(), draft.revision)),
    };
    let held = HeldSend::take(
        draft,
        ThreadId::new(id).unwrap(),
        submission,
        action,
        context,
        attachments,
    );
    s.flush_held(tx, held);
}

/// [`send_into`] an open queue, and what the connection takes from it.
fn via_composer(
    shared: &Arc<Mutex<Shared>>,
    id: &str,
    text: &str,
    reattach: Reattach,
    files: Vec<ClientAttachmentDraft>,
) -> (Command, Option<(String, u64)>) {
    let (tx, mut rx) = mpsc::channel(4);
    send_into(shared, id, text, reattach, files, &tx);
    let Ok(Action::Command { command, draft }) = rx.try_recv() else {
        panic!("the message was not queued");
    };
    (command, draft)
}

fn send(shared: &Arc<Mutex<Shared>>, id: &str, text: &str) -> (Command, Option<(String, u64)>) {
    via_composer(shared, id, text, Reattach::default(), Vec::new())
}

/// The words and states of the bubbles of `id`.
fn bubbles(shared: &Arc<Mutex<Shared>>, id: &str) -> Vec<(String, State)> {
    let s = shared.lock().unwrap();
    let id = ThreadId::new(id).unwrap();
    s.web_outbox
        .of_thread(&id)
        .map(|entry| (entry.text.clone(), entry.state.clone()))
        .collect()
}

fn only_state(shared: &Arc<Mutex<Shared>>, id: &str) -> State {
    let bubbles = bubbles(shared, id);
    assert_eq!(bubbles.len(), 1, "{bubbles:?}");
    bubbles[0].1.clone()
}

fn not_sent_with(state: &State, part: &str) -> bool {
    matches!(state, State::NotSent(reason) if reason.contains(part))
}

fn sending(shared: &Arc<Mutex<Shared>>, id: &str) -> bool {
    shared.lock().unwrap().sending.contains(id)
}

fn draft(shared: &Arc<Mutex<Shared>>, id: &str) -> String {
    shared.lock().unwrap().drafts[id].text.clone()
}

fn type_again(shared: &Arc<Mutex<Shared>>, id: &str, text: &str) {
    let mut s = shared.lock().unwrap();
    let draft = s.drafts.get_mut(id).unwrap();
    draft.text = text.into();
    draft.revision += 1;
}

fn is_new(shared: &Arc<Mutex<Shared>>) -> bool {
    !shared.lock().unwrap().new_conversations.is_empty()
}

#[tokio::test]
async fn a_refused_message_is_not_sent_with_the_cores_reason_and_new_typing_is_kept() {
    let (shared, ctx) = window();
    let (command, pending) = send(&shared, "t", "hello");
    assert_eq!(only_state(&shared, "t"), State::Sending);
    type_again(&shared, "t", "next");
    answer_with(&shared, &ctx, command, pending, refuses("nope"), &[]).await;
    assert!(not_sent_with(&only_state(&shared, "t"), "nope"));
    assert!(!sending(&shared, "t"));
    assert_eq!(draft(&shared, "t"), "next");
}

// Given: a message with a ready file
// When: the core accepts it, or says it already applied it
// Then: its bubble waits for its row, its file is taken and that upload alone is discarded
#[tokio::test]
async fn an_accepted_message_waits_for_its_row_and_takes_its_files() {
    for disposition in [
        CommandDisposition::Accepted,
        CommandDisposition::AlreadyApplied,
    ] {
        let (shared, ctx) = window();
        let (command, pending) = via_composer(
            &shared,
            "t",
            "hello",
            Reattach::default(),
            vec![ready_file()],
        );
        type_again(&shared, "t", "next");
        let mut reply = CommandReply::accepted();
        reply.disposition = disposition;
        let answer = workbench_protocol::envelope::ReplyResult::Success(
            workbench_protocol::envelope::ReplyPayload::Command(reply),
        );
        answer_with(&shared, &ctx, command, pending, answer, &[upload()]).await;
        assert_eq!(only_state(&shared, "t"), State::Accepted);
        assert!(!sending(&shared, "t"));
        assert!(!shared.lock().unwrap().attachment_drafts.contains_key("t"));
        assert_eq!(draft(&shared, "t"), "next");
    }
}

#[tokio::test]
async fn a_lost_reply_stays_unconfirmed_until_its_receipt_and_nothing_is_resent() {
    for receipt in [applied(), rejected("late no"), CommandReceiptState::Unknown] {
        let (shared, ctx) = window();
        let (command, pending) = send(&shared, "t", "hello");
        let mut uncertain = Vec::new();
        let request = lose_with(&shared, &ctx, &mut uncertain, command, pending).await;
        assert_eq!(only_state(&shared, "t"), State::Unconfirmed);
        assert!(sending(&shared, "t"));
        let states = vec![(request, receipt.clone())];
        reconcile_with(&shared, &ctx, &mut uncertain, states, &[]).await;
        match receipt {
            CommandReceiptState::Applied { .. } => {
                assert_eq!(only_state(&shared, "t"), State::Accepted);
                assert!(!sending(&shared, "t"));
            }
            CommandReceiptState::Rejected { .. } => {
                assert!(not_sent_with(&only_state(&shared, "t"), "late no"));
                assert!(!sending(&shared, "t"));
            }
            CommandReceiptState::Unknown => {
                assert_eq!(only_state(&shared, "t"), State::Unconfirmed);
                assert!(sending(&shared, "t"));
                assert_eq!(uncertain.len(), 1);
            }
        }
    }
}

#[tokio::test]
async fn a_receipt_applied_takes_the_files_and_discards_only_their_uploads() {
    let (shared, ctx) = window();
    let (command, pending) = via_composer(
        &shared,
        "t",
        "hello",
        Reattach::default(),
        vec![ready_file()],
    );
    let mut uncertain = Vec::new();
    let request = lose_with(&shared, &ctx, &mut uncertain, command, pending).await;
    let states = vec![(request, applied())];
    reconcile_with(&shared, &ctx, &mut uncertain, states, &[upload()]).await;
    assert_eq!(only_state(&shared, "t"), State::Accepted);
    assert!(!sending(&shared, "t"));
    assert!(!shared.lock().unwrap().attachment_drafts.contains_key("t"));
}

// Given: a message whose answer was lost, and a newer one still being sent
// When: the receipt of the first says it was applied
// Then: the first alone is accepted
#[tokio::test]
async fn an_applied_receipt_accepts_its_own_message_alone() {
    let (shared, ctx) = window();
    let (command, pending) = send(&shared, "t", "first");
    let mut uncertain = Vec::new();
    let request = lose_with(&shared, &ctx, &mut uncertain, command, pending).await;
    shared.lock().unwrap().web_outbox.begin_desktop(
        ThreadId::new("t").unwrap(),
        "second".into(),
        "newer".into(),
        Reattach::default(),
    );
    let states = vec![(request, applied())];
    reconcile_with(&shared, &ctx, &mut uncertain, states, &[]).await;
    assert_eq!(
        bubbles(&shared, "t"),
        [
            ("first".to_owned(), State::Accepted),
            ("second".to_owned(), State::Sending)
        ]
    );
}

// Given: a queued message that the install of a new cut refuses
// When: the new session begins, replacing the status
// Then: the reason is still in the bubble
#[tokio::test]
async fn a_message_refused_by_the_install_keeps_its_reason_after_the_session_begins() {
    let (shared, _) = window();
    let (command, pending) = send(&shared, "t", "hello");
    {
        let mut s = shared.lock().unwrap();
        s.begin_resync_at(web_time::Instant::now());
        refuse_in(
            &mut s,
            Action::Command {
                command,
                draft: pending,
            },
        );
        s.begin_session(Cache::default(), vec![], &[], vec![]);
        assert_eq!(s.status, crate::core_client::CONNECTED);
    }
    assert!(not_sent_with(&only_state(&shared, "t"), HELD_REREAD));
    assert!(!sending(&shared, "t"));
}

#[test]
fn a_message_refused_while_disconnected_is_not_sent() {
    let (shared, ctx) = window();
    let (command, pending) = send(&shared, "t", "hello");
    shared.lock().unwrap().disconnect();
    refuse_while_disconnected(
        &shared,
        &ctx,
        Action::Command {
            command,
            draft: pending,
        },
    );
    assert!(not_sent_with(&only_state(&shared, "t"), HELD_DISCONNECTED));
    assert!(!sending(&shared, "t"));
}

#[tokio::test]
async fn a_refusal_leaves_another_not_sent_bubble_of_the_thread_alone() {
    let (shared, ctx) = window();
    for (text, reason) in [("one", "first no"), ("two", "second no")] {
        let (command, pending) = send(&shared, "t", text);
        answer_with(&shared, &ctx, command, pending, refuses(reason), &[]).await;
    }
    let bubbles = bubbles(&shared, "t");
    assert_eq!(bubbles.len(), 2);
    assert!(bubbles[0].0 == "one" && not_sent_with(&bubbles[0].1, "first no"));
    assert!(bubbles[1].0 == "two" && not_sent_with(&bubbles[1].1, "second no"));
}

#[tokio::test]
async fn the_first_message_of_a_new_conversation_settles_by_answer_or_receipt() {
    // Accepted: the conversation is no longer new. Refused: it stays new.
    let (shared, ctx) = window();
    let (command, pending) = send(&shared, "n", "first");
    assert!(matches!(
        command,
        Command::Conversation(ConversationCommand::CreateExecution(_))
    ));
    answer_with(&shared, &ctx, command, pending, accepts(), &[]).await;
    assert!(only_state(&shared, "n") == State::Accepted && !is_new(&shared));

    let (shared, ctx) = window();
    let (command, pending) = send(&shared, "n", "first");
    answer_with(&shared, &ctx, command, pending, refuses("nope"), &[]).await;
    assert!(not_sent_with(&only_state(&shared, "n"), "nope") && is_new(&shared));

    // Held back by the window or the queue.
    for why in [QUEUE_FULL, HELD_REREAD, HELD_DISCONNECTED] {
        let (shared, _) = window();
        let (tx, mut rx) = mpsc::channel(1);
        match why {
            QUEUE_FULL => tx.try_send(Action::Reconnect).ok().unwrap(),
            HELD_REREAD => shared
                .lock()
                .unwrap()
                .begin_resync_at(web_time::Instant::now()),
            _ => shared.lock().unwrap().disconnect(),
        }
        send_into(&shared, "n", "first", Reattach::default(), Vec::new(), &tx);
        assert!(not_sent_with(&only_state(&shared, "n"), why), "{why}");
        assert!(!sending(&shared, "n") && is_new(&shared));
        if why != QUEUE_FULL {
            assert!(rx.try_recv().is_err(), "{why}");
        }
    }

    // Refused by the install of a new cut after it was queued.
    let (shared, ctx) = window();
    let (command, pending) = send(&shared, "n", "first");
    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send(Action::Command {
        command,
        draft: pending,
    })
    .ok()
    .unwrap();
    shared
        .lock()
        .unwrap()
        .begin_resync_at(web_time::Instant::now());
    let cut = (Cache::default(), vec![], vec![]);
    assert!(install(&shared, &ctx, &mut rx, true, vec![], cut).is_none());
    assert!(not_sent_with(&only_state(&shared, "n"), HELD_REREAD) && is_new(&shared));

    for receipt in [applied(), rejected("late no"), CommandReceiptState::Unknown] {
        let (shared, ctx) = window();
        let (command, pending) = send(&shared, "n", "first");
        let mut uncertain = Vec::new();
        let request = lose_with(&shared, &ctx, &mut uncertain, command, pending).await;
        assert!(is_new(&shared));
        let states = vec![(request, receipt.clone())];
        reconcile_with(&shared, &ctx, &mut uncertain, states, &[]).await;
        match receipt {
            CommandReceiptState::Applied { .. } => {
                assert!(only_state(&shared, "n") == State::Accepted && !is_new(&shared));
            }
            CommandReceiptState::Rejected { .. } => {
                assert!(not_sent_with(&only_state(&shared, "n"), "late no") && is_new(&shared));
            }
            CommandReceiptState::Unknown => {
                assert_eq!(only_state(&shared, "n"), State::Unconfirmed);
                assert!(sending(&shared, "n") && is_new(&shared));
            }
        }
    }
}

// Given: a message whose reply was lost, with a reattach note and a file
// When: a reconnect cannot say what became of it, and a later one says it was rejected
// Then: it stays unconfirmed, then Restore gives the words and the note back once
#[tokio::test]
async fn unknown_then_a_reconnect_that_rejects_restores_everything() {
    for id in ["t", "n"] {
        let (shared, ctx) = window();
        let (command, pending) = via_composer(
            &shared,
            id,
            "hello",
            Reattach::from_counts(1, 2),
            vec![ready_file()],
        );
        let mut uncertain = Vec::new();
        let request = lose_with(&shared, &ctx, &mut uncertain, command, pending).await;
        let states = vec![(request.clone(), CommandReceiptState::Unknown)];
        reconcile_with(&shared, &ctx, &mut uncertain, states, &[]).await;
        assert_eq!(only_state(&shared, id), State::Unconfirmed);
        assert!(sending(&shared, id));
        let states = vec![(request, rejected("late no"))];
        reconcile_with(&shared, &ctx, &mut uncertain, states, &[]).await;
        assert!(not_sent_with(&only_state(&shared, id), "late no"));
        assert!(!sending(&shared, id));

        let (tx, mut rx) = mpsc::channel(1);
        let mut s = shared.lock().unwrap();
        let entry = s.web_outbox.entries()[0].id;
        apply_outbox(&tx, &mut s, None, Intent::Restore(entry));
        apply_outbox(&tx, &mut s, None, Intent::Restore(entry));
        assert_eq!(s.drafts[id].text, "hello");
        assert_eq!(s.drafts[id].reattach, Reattach::from_counts(1, 2));
        assert!(s.web_outbox.entries().is_empty());
        assert_eq!(s.attachment_drafts[id].len(), 1);
        assert!(rx.try_recv().is_err());
    }
}
