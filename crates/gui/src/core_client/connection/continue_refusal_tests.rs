//! What a refused Continue leaves on the desktop's screen, and which result stands when they
//! settle in another order than they were issued in. The core is scripted on an in-memory pipe,
//! and every wait is for a message it sends.
use super::resync_tests::thread;
use super::tests::{connect, reject_command};
use super::*;
use workbench_protocol::{
    commands::{ComposerRole, ContinueChat, SendChat},
    envelope::{ReplyPayload, ReplyResult, RequestBody},
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    ids::{AttachmentId, SubmissionId},
    queries::CommandReceipt,
};

const REASON: &str = "this run was served by the Claude Agent SDK backend and has finished; start a new run or thread";

fn refusal(reason: &str) -> WorkbenchError {
    WorkbenchError::new(ErrorCode::Internal, reason, RetryAdvice::Never)
}

fn continue_chat(thread: &str) -> Command {
    Command::Conversation(ConversationCommand::ContinueChat(ContinueChat {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new(thread).unwrap(),
        composer_role: ComposerRole::Orchestrator,
        model_preference: None,
    }))
}

fn chat(thread: &str) -> SendChat {
    SendChat {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new(thread).unwrap(),
        submission_id: SubmissionId::new("s").unwrap(),
        composer_role: ComposerRole::Orchestrator,
        text: "hello".into(),
        skills: vec![],
        attachments: vec![],
        model_preference: None,
        fork_seed: None,
        thread_review: None,
    }
}

fn screen() -> (Arc<Mutex<Shared>>, egui::Context) {
    let shared = Arc::new(Mutex::new(Shared::default()));
    shared
        .lock()
        .unwrap()
        .cache
        .threads
        .insert("t".into(), thread("t", "Fix the build"));
    (shared, egui::Context::default())
}

/// Sends `command` as the desktop does, and the core answers `answer`.
async fn answer(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    command: Command,
    draft: Option<(String, u64)>,
    answer: ReplyResult,
) {
    answer_with(shared, ctx, command, draft, answer, &[]).await;
}

/// The discard of one of the uploads in `discards`, answered and struck off; anything else is
/// not expected.
fn answer_discard(
    core: &mut workbench_client::fake::FakeServer,
    request: &workbench_protocol::envelope::RequestEnvelope,
    discards: &mut Vec<AttachmentId>,
) {
    let RequestBody::Command(Command::Conversation(ConversationCommand::DiscardAttachment {
        attachment_id,
    })) = &request.body
    else {
        panic!("unexpected request: {:?}", request.body);
    };
    let at = discards
        .iter()
        .position(|id| id == attachment_id)
        .unwrap_or_else(|| panic!("unexpected discard: {attachment_id}"));
    discards.remove(at);
    core.reply(&request.request_id, accepts());
}

/// Nothing further reaches the core.
async fn nothing_more(client: WorkbenchClient, mut core: workbench_client::fake::FakeServer) {
    drop(client);
    core.close();
    if let Some(request) = core.recv_request().await {
        panic!("nothing was resent, but: {:?}", request.body);
    }
}

/// [`answer`], where the accepted message's files are then discarded from `discards`.
pub(super) async fn answer_with(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    command: Command,
    draft: Option<(String, u64)>,
    answer: ReplyResult,
    discards: &[AttachmentId],
) {
    let mut pending = Pending::command(&command, draft);
    pending.issue(shared);
    let (client, mut core) = connect().await;
    let mut uncertain = Vec::new();
    let mut discards = discards.to_vec();
    tokio::join!(
        send_command(&client, shared, ctx, &mut uncertain, command, pending),
        async {
            let request = core.recv_request().await.unwrap();
            core.reply(&request.request_id, answer);
            while !discards.is_empty() {
                let request = core.recv_request().await.unwrap();
                answer_discard(&mut core, &request, &mut discards);
            }
        },
    );
    assert!(uncertain.is_empty());
    nothing_more(client, core).await;
}

pub(super) fn accepts() -> ReplyResult {
    ReplyResult::Success(ReplyPayload::Command(CommandReply::accepted()))
}

pub(super) fn refuses(reason: &str) -> ReplyResult {
    ReplyResult::Error(refusal(reason))
}

/// Sends `command` as the desktop does and drops the connection before the core answers: its
/// outcome is unknown until a receipt says what became of it.
async fn lose(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    uncertain: &mut Vec<(RequestId, Pending)>,
    command: Command,
) -> RequestId {
    lose_with(shared, ctx, uncertain, command, None).await
}

pub(super) async fn lose_with(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    uncertain: &mut Vec<(RequestId, Pending)>,
    command: Command,
    draft: Option<(String, u64)>,
) -> RequestId {
    let mut pending = Pending::command(&command, draft);
    pending.issue(shared);
    let (client, mut core) = connect().await;
    let (_, request_id) = tokio::join!(
        send_command(&client, shared, ctx, uncertain, command, pending),
        async {
            let request = core.recv_request().await.unwrap();
            core.close();
            request.request_id
        },
    );
    request_id
}

/// A reconnect that asks for every receipt still wanted and gets `states`. Nothing is resent.
async fn reconcile(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    uncertain: &mut Vec<(RequestId, Pending)>,
    states: Vec<(RequestId, CommandReceiptState)>,
) {
    reconcile_with(shared, ctx, uncertain, states, &[]).await;
}

/// [`reconcile`], where a message found applied then has its files discarded from `discards`.
pub(super) async fn reconcile_with(
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    uncertain: &mut Vec<(RequestId, Pending)>,
    mut states: Vec<(RequestId, CommandReceiptState)>,
    discards: &[AttachmentId],
) {
    let (client, mut core) = connect().await;
    let mut held = Vec::new();
    let mut discards = discards.to_vec();
    tokio::join!(
        reconcile_uncertain(&client, shared, ctx, uncertain, &mut held),
        async {
            while !states.is_empty() || !discards.is_empty() {
                let query = core.recv_request().await.unwrap();
                let RequestBody::Query(Query::Projection(ProjectionQuery::GetCommandReceipt {
                    request_id,
                })) = &query.body
                else {
                    answer_discard(&mut core, &query, &mut discards);
                    continue;
                };
                let at = states.iter().position(|(id, _)| id == request_id).unwrap();
                let (_, state) = states.remove(at);
                core.reply(
                    &query.request_id,
                    ReplyResult::Success(ReplyPayload::Query(QueryReply::Projection(
                        ProjectionReply::CommandReceipt(CommandReceipt {
                            request_id: request_id.clone(),
                            state,
                        }),
                    ))),
                );
            }
        },
    );
    assert!(held.is_empty());
    nothing_more(client, core).await;
}

fn outcome(shared: &Arc<Mutex<Shared>>, thread: &str) -> Option<(u64, Option<String>)> {
    shared
        .lock()
        .unwrap()
        .continue_outcomes
        .get(thread)
        .cloned()
}

pub(super) fn applied() -> CommandReceiptState {
    CommandReceiptState::Applied {
        reply: CommandReply::accepted(),
    }
}

pub(super) fn rejected(reason: &str) -> CommandReceiptState {
    CommandReceiptState::Rejected {
        error: refusal(reason),
    }
}

// Given: a Continue the core refused, by its reply and by a receipt after a lost reply
// When: the refusal settles, and then a new session is read
// Then: it is recorded for that thread alone, with the core's reason; the status names the
//       thread by its title; and the session read does not clear it
#[tokio::test]
async fn a_refused_continue_is_recorded_for_its_thread_and_survives_a_session_read() {
    for via_receipt in [false, true] {
        let (shared, ctx) = screen();
        reject_command(
            &shared,
            &ctx,
            continue_chat("t"),
            refusal(REASON),
            via_receipt,
        )
        .await;
        {
            let state = shared.lock().unwrap();
            assert_eq!(state.continue_outcomes.len(), 1);
            let (_, reason) = &state.continue_outcomes["t"];
            assert!(reason.as_deref().unwrap().contains(REASON), "{reason:?}");
            assert!(
                state
                    .status
                    .starts_with("Continue refused (Fix the build): "),
                "{}",
                state.status
            );
            assert!(state.status.contains(REASON), "{}", state.status);
        }
        shared
            .lock()
            .unwrap()
            .begin_session(Cache::default(), vec![], &[], vec![]);
        assert!(outcome(&shared, "t").unwrap().1.is_some(), "{via_receipt}");
    }
}

// Given: a Continue whose reply was lost, and a refused message to the same thread
// When: they settle
// Then: an unknown outcome records nothing, and a refused message is not a refused Continue
#[tokio::test]
async fn an_unknown_outcome_and_a_refused_message_record_no_refusal() {
    let (shared, ctx) = screen();
    let mut uncertain = Vec::new();
    lose(&shared, &ctx, &mut uncertain, continue_chat("t")).await;
    assert_eq!(uncertain.len(), 1);
    assert_eq!(outcome(&shared, "t"), None);

    let message = Command::Conversation(ConversationCommand::SendChat(chat("t")));
    answer(&shared, &ctx, message, None, refuses("nope")).await;
    assert_eq!(outcome(&shared, "t"), None);
}

// Given: a Continue that was accepted after one that was refused, and another thread's refusal
// When: the accepted one settles
// Then: the refusal of that thread is gone and the other thread's stays; a `/run` accepted
//       from the thread's composer leaves the thread's own refusal alone
#[tokio::test]
async fn an_accepted_continue_clears_only_its_thread_and_a_run_clears_none() {
    let (shared, ctx) = screen();
    answer(&shared, &ctx, continue_chat("t"), None, refuses("RT")).await;
    answer(&shared, &ctx, continue_chat("u"), None, refuses("RU")).await;
    answer(&shared, &ctx, continue_chat("t"), None, accepts()).await;
    assert_eq!(outcome(&shared, "t").unwrap().1, None);
    assert!(outcome(&shared, "u").unwrap().1.is_some());

    answer(&shared, &ctx, continue_chat("t"), None, refuses("RT again")).await;
    let run = Command::Conversation(ConversationCommand::CreateExecution(chat("background")));
    answer(&shared, &ctx, run, Some(("t".into(), 1)), accepts()).await;
    assert!(outcome(&shared, "t").unwrap().1.is_some());
    assert_eq!(outcome(&shared, "background"), None);
}

// Given: a Continue sent by the empty-composer Continue button
// When: the core refuses it
// Then: the refusal is recorded the same way
#[tokio::test]
async fn an_empty_composer_continue_that_is_refused_is_recorded_too() {
    let (shared, ctx) = screen();
    answer(
        &shared,
        &ctx,
        continue_chat("t"),
        Some(("t".into(), 1)),
        refuses(REASON),
    )
    .await;
    assert!(outcome(&shared, "t").unwrap().1.unwrap().contains(REASON));
}

// Given: a Continue A whose outcome is unknown, then a Continue B that is refused
// When: A's receipt first says Unknown, and later Applied
// Then: B's reason stands after A is applied
#[tokio::test]
async fn a_continue_applied_late_does_not_clear_a_later_refusal() {
    let (shared, ctx) = screen();
    let mut uncertain = Vec::new();
    let a = lose(&shared, &ctx, &mut uncertain, continue_chat("t")).await;
    reconcile(
        &shared,
        &ctx,
        &mut uncertain,
        vec![(a.clone(), CommandReceiptState::Unknown)],
    )
    .await;
    assert_eq!(
        uncertain.len(),
        1,
        "still unconfirmed, not asked again as new"
    );
    answer(&shared, &ctx, continue_chat("t"), None, refuses("RB")).await;
    reconcile(&shared, &ctx, &mut uncertain, vec![(a, applied())]).await;
    assert!(uncertain.is_empty());
    let (_, reason) = outcome(&shared, "t").unwrap();
    assert!(reason.unwrap().contains("RB"));
}

// Given: a Continue A whose outcome is unknown, then a Continue B that is accepted
// When: A's receipt says Rejected
// Then: nothing is shown: B is the later command, and it went through
#[tokio::test]
async fn a_continue_refused_late_does_not_show_after_a_later_one_was_accepted() {
    let (shared, ctx) = screen();
    let mut uncertain = Vec::new();
    let a = lose(&shared, &ctx, &mut uncertain, continue_chat("t")).await;
    answer(&shared, &ctx, continue_chat("t"), None, accepts()).await;
    assert_eq!(outcome(&shared, "t").unwrap().1, None);
    reconcile(&shared, &ctx, &mut uncertain, vec![(a, rejected("RA"))]).await;
    assert!(uncertain.is_empty());
    assert_eq!(outcome(&shared, "t").unwrap().1, None);
}

// Given: a Continue A whose outcome is unknown, then a Continue B that is refused
// When: A's receipt says Rejected
// Then: B's reason, not A's, is what is shown
#[tokio::test]
async fn a_continue_refused_late_does_not_replace_a_later_refusal() {
    let (shared, ctx) = screen();
    let mut uncertain = Vec::new();
    let a = lose(&shared, &ctx, &mut uncertain, continue_chat("t")).await;
    answer(&shared, &ctx, continue_chat("t"), None, refuses("RB")).await;
    reconcile(&shared, &ctx, &mut uncertain, vec![(a, rejected("RA"))]).await;
    let (_, reason) = outcome(&shared, "t").unwrap();
    assert!(reason.as_deref().unwrap().contains("RB"), "{reason:?}");
}

// Given: a message A to a thread whose outcome is unknown, then a refused Continue B
// When: A's receipt says Applied
// Then: B's refusal stands: A was issued before it
#[tokio::test]
async fn a_message_applied_late_does_not_clear_a_later_refusal() {
    let (shared, ctx) = screen();
    let mut uncertain = Vec::new();
    let message = Command::Conversation(ConversationCommand::SendChat(chat("t")));
    let a = lose(&shared, &ctx, &mut uncertain, message).await;
    answer(&shared, &ctx, continue_chat("t"), None, refuses("RB")).await;
    reconcile(&shared, &ctx, &mut uncertain, vec![(a, applied())]).await;
    assert!(outcome(&shared, "t").unwrap().1.is_some());
}
