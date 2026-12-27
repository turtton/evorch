//! A command replies without reading the models again (#2103): the model task publishes what
//! it changed after the reply, a snapshot taken after the reply shows it, and none of the
//! storage, the receipts or what a restart finds depends on that publication.

use super::*;
use crate::projects::StaticProjects;
use crate::subscriptions::Subscription;
use runtime::{AgentRuntime, Role};
use sandbox::approval::{ApprovalRequest, ApprovalWaitKind, PendingApproval};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use workbench_protocol::commands::{
    AnswerUserQuestionGroup, ApprovalDecision, Command, CommandDisposition, CommandReply,
    ComposerRole, DecideToolApproval, QuestionGroupAnswer, SendChat, StopChat,
};
use workbench_protocol::envelope::{Provenance, Surface};
use workbench_protocol::events::{SnapshotItem, Subscribe, SubscriptionScope, UiEvent};
use workbench_protocol::ids::{
    ApprovalId, ClientId, ProjectId, QuestionGroupId, QuestionId, RequestId, SessionId,
    SubmissionId, ThreadId,
};
use workbench_protocol::namespaces::{
    ApprovalsCommand, ApprovalsEvent, ApprovalsQuery, ApprovalsReply, ConversationCommand,
    ConversationEvent, ConversationQuery, ConversationReply, ExecutionCommand, ExecutionEvent,
    ProjectionQuery, ProjectionReply, QuestionsCommand, QuestionsEvent, QuestionsQuery,
    QuestionsReply, WorkspaceEvent,
};
use workbench_protocol::queries::{
    CommandReceiptState, PendingQuery, Query, QueryReply, ThreadQuery,
};
use workbench_protocol::views::{ApprovalState, RunPhase, ThreadState};
use workbench_protocol::wire::{InstanceEpoch, Revision};

/// Never answers, and counts the requests it was sent.
#[derive(Default)]
struct Counting {
    calls: AtomicUsize,
    reached: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl runtime::AgentModel for Counting {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.reached.notify_one();
        std::future::pending().await
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "counting".into()
    }
}

struct World {
    rt: tokio::runtime::Runtime,
    dir: tempfile::TempDir,
    storage: storage::Storage,
    model: Arc<Counting>,
}

impl World {
    fn new() -> Self {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let storage = storage::Storage::open(Self::config(dir.path())).unwrap();
        Self {
            rt,
            dir,
            storage,
            model: Arc::new(Counting::default()),
        }
    }

    fn config(dir: &Path) -> storage::StorageConfig {
        storage::StorageConfig {
            db_path: dir.join("host.db"),
            ..Default::default()
        }
    }

    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("host.db")).unwrap()
    }

    fn runtime(&self) -> AgentRuntime {
        let bus = Arc::new(event_bus::EventBus::new(256));
        AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            self.model.clone(),
        )
        .with_run_store(
            runtime::RunStore::open(&Self::config(self.dir.path()), self.storage.handle()).unwrap(),
        )
    }

    /// A host over this world's storage, as one incarnation of it.
    fn host(&self, runtime: AgentRuntime, staged: bool) -> CommandHost {
        let service = CommandService::new(runtime, self.rt.handle().clone());
        let host = if staged {
            CommandHost::new_staged(service, None)
        } else {
            CommandHost::new(service)
        };
        let mut projects = StaticProjects::default();
        projects.insert(&project(), self.dir.path().to_path_buf());
        host.with_projects(projects)
    }

    /// Sends `text` to `thread` and waits for its run to reach the model.
    fn send(&self, host: &mut CommandHost, thread: &str, submission: &str) -> CommandReply {
        let reply = host
            .handle_command(send(thread, submission), web())
            .unwrap();
        self.rt.block_on(self.model.reached.notified());
        reply
    }

    fn question(&self, host: &CommandHost, thread: &str) -> event_bus::UserQuestion {
        let run = host.service.bindings.chat_runs[thread];
        host.service
            .runtime()
            .request_user_question(run, "Which format?".into(), vec!["JSON".into()], true)
            .unwrap()
    }

    /// Stops the root run of `thread` and waits for the runtime to finish it.
    fn stop(&self, host: &mut CommandHost, thread: &str) {
        let run = host.service.bindings.chat_runs[thread];
        let stop = StopChat::root_only(
            ThreadId::new(thread).unwrap(),
            workbench_protocol::ids::RunId::new(run.to_string()).unwrap(),
        );
        host.handle_command(Command::Execution(ExecutionCommand::StopChat(stop)), web())
            .unwrap();
        let runtime = host.service.runtime().clone();
        self.rt.block_on(runtime.wait(run)).unwrap();
    }

    fn recv(&self, sub: &mut Subscription) -> UiEvent {
        self.rt
            .block_on(sub.recv())
            .expect("the subscription stands")
            .event
    }
}

fn project() -> ProjectId {
    ProjectId::new("project-1").unwrap()
}

fn web() -> Provenance {
    Provenance::human(Surface::Web, ClientId::new("web-1").unwrap())
}

fn send(thread: &str, submission: &str) -> Command {
    Command::Conversation(ConversationCommand::SendChat(SendChat {
        project: project(),
        thread: ThreadId::new(thread).unwrap(),
        submission_id: SubmissionId::new(submission).unwrap(),
        composer_role: ComposerRole::Worker,
        text: "hello".into(),
        skills: Vec::new(),
        attachments: Vec::new(),
        model_preference: None,
        fork_seed: None,
        thread_review: None,
    }))
}

fn answer(thread: &str, question: &event_bus::UserQuestion) -> Command {
    Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(
        AnswerUserQuestionGroup {
            thread: ThreadId::new(thread).unwrap(),
            group_id: QuestionGroupId::new(question.group_id.clone()).unwrap(),
            answers: vec![QuestionGroupAnswer {
                question_id: QuestionId::new(question.id.clone()).unwrap(),
                question_revision: Revision(0),
                answer: "JSON".into(),
            }],
        },
    ))
}

fn subscribe(host: &CommandHost, scope: SubscriptionScope) -> Result<Subscription, WorkbenchError> {
    host.projection()
        .subscribe_with_snapshot(&Subscribe { scope, after: None })
}

fn thread_scope(thread: &str) -> SubscriptionScope {
    SubscriptionScope::Thread {
        thread: ThreadId::new(thread).unwrap(),
    }
}

fn snapshot(sub: &Subscription) -> &[SnapshotItem] {
    &sub.started.initial_page.as_ref().unwrap().items
}

fn ended(phase: RunPhase) -> bool {
    matches!(
        phase,
        RunPhase::Cancelled | RunPhase::Done | RunPhase::Failed
    )
}

// Given: a model refresh in flight, started before any of the commands, and a throttle that
//        would keep any later refresh from running for an hour
// When: a message to a new conversation, an answer and a Stop are sent
// Then: all three reply while the refresh is held, and one refresh after it publishes what
//       they changed
#[test]
fn commands_reply_while_a_refresh_is_held_and_their_events_follow() {
    let world = World::new();
    let mut host = world.host(world.runtime(), false);
    let root = world.send(&mut host, "thread-a", "sub-a").run_id.unwrap();
    let question = world.question(&host, "thread-a");
    let mut events = subscribe(&host, SubscriptionScope::All).unwrap();
    let projection = host.projection().clone();
    projection.set_min_refresh_interval(std::time::Duration::from_secs(3600));
    let mut refreshes = projection.completed_refreshes();
    let (entered, release) = projection.hold_next_refresh();
    projection.command_changed_models();
    world.rt.block_on(entered).unwrap();
    let held_at = *refreshes.borrow();

    world.send(&mut host, "thread-new", "sub-new");
    host.handle_command(answer("thread-a", &question), web())
        .unwrap();
    world.stop(&mut host, "thread-a");
    release.send(()).unwrap();

    let (mut thread, mut run, mut receipt, mut answered) = (false, false, false, false);
    while !(thread && run && receipt && answered) {
        match world.recv(&mut events) {
            UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread: t }) => {
                thread |= t.id.as_str() == "thread-new";
            }
            UiEvent::Execution(ExecutionEvent::RunChanged { run: r }) => {
                run |= r.id == root && ended(r.phase);
            }
            UiEvent::Conversation(ConversationEvent::InputReceiptChanged { receipt: r }) => {
                receipt |= r.submission_id.as_str() == "sub-new";
            }
            UiEvent::Questions(QuestionsEvent::QuestionChanged { question: q }) => {
                answered |= q.id.as_str() == question.id
                    && q.answer.is_some_and(|a| a.answered_by == Some(web()));
            }
            _ => {}
        }
    }
    world
        .rt
        .block_on(refreshes.wait_for(|count| *count >= held_at + 2))
        .unwrap();
    assert_eq!(
        *refreshes.borrow(),
        held_at + 2,
        "the held refresh, then one for all three commands"
    );
}

// Given: a projection the model task refreshes, and a second one nothing refreshes
// When: the same commands are applied and each projection reads the models once
// Then: both publish the same model events in the same order
#[test]
fn the_deferred_refresh_publishes_what_a_direct_one_does() {
    let world = World::new();
    let runtime = world.runtime();
    let mut host = world.host(runtime.clone(), true);
    let direct =
        crate::projection::Projection::staged(runtime, world.rt.handle(), Default::default(), None);
    direct.configure(vec![(project(), world.dir.path().to_path_buf())]);
    let mut deferred_events = subscribe(&host, SubscriptionScope::All).unwrap();
    let mut direct_events = direct
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .unwrap();
    world.send(&mut host, "thread-a", "sub-a");
    let question = world.question(&host, "thread-a");
    host.handle_command(answer("thread-a", &question), web())
        .unwrap();
    // One refresh each of the same storage and runtime: through the model task, and directly.
    host.projection().start_background();
    direct.refresh_models().unwrap();

    let until_receipt = |sub: &mut Subscription| {
        let mut seen = Vec::new();
        loop {
            let event = world.recv(sub);
            let kind = match &event {
                UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }) => {
                    format!("thread {}", thread.id.as_str())
                }
                UiEvent::Execution(ExecutionEvent::RunChanged { run }) => {
                    format!("run {}", run.id.as_str())
                }
                UiEvent::Questions(QuestionsEvent::QuestionChanged { question }) => {
                    format!("question {}", question.id.as_str())
                }
                UiEvent::Conversation(ConversationEvent::InputReceiptChanged { receipt }) => {
                    format!("receipt {}", receipt.submission_id.as_str())
                }
                _ => continue,
            };
            let last = kind.starts_with("receipt ");
            seen.push(kind);
            if last {
                return seen;
            }
        }
    };
    assert_eq!(
        until_receipt(&mut deferred_events),
        until_receipt(&mut direct_events)
    );
}

// Given: a refresh in flight that started before a command that made a conversation
// When: the conversation's thread scope is subscribed to after the reply
// Then: the subscribe waits for a refresh that covers the command and shows the thread
#[test]
fn a_subscribe_after_the_reply_waits_for_a_refresh_that_covers_the_command() {
    let world = World::new();
    let mut host = world.host(world.runtime(), false);
    drop(subscribe(&host, SubscriptionScope::All).unwrap());
    let projection = host.projection().clone();
    let (entered, release) = projection.hold_next_refresh();
    projection
        .source("workspace")
        .unwrap()
        .sidebar_summaries_changed();
    world.rt.block_on(entered).unwrap();

    world.send(&mut host, "thread-new", "sub-new");
    let mut waits = projection.snapshot_waits();
    let subscriber = {
        let projection = projection.clone();
        std::thread::spawn(move || {
            projection.subscribe_with_snapshot(&Subscribe {
                scope: thread_scope("thread-new"),
                after: None,
            })
        })
    };
    world
        .rt
        .block_on(waits.wait_for(|count| *count >= 1))
        .unwrap();
    release.send(()).unwrap();

    let sub = subscriber.join().unwrap().unwrap();
    assert!(snapshot(&sub).iter().any(|item| matches!(
        item,
        SnapshotItem::Thread(t) if t.id.as_str() == "thread-new"
    )));

    // Nothing is left unpublished: a subscribe takes the models as they are, without
    // waiting for the refresh in flight.
    let (entered, release) = projection.hold_next_refresh();
    projection
        .source("workspace")
        .unwrap()
        .sidebar_summaries_changed();
    world.rt.block_on(entered).unwrap();
    subscribe(&host, thread_scope("thread-new")).unwrap();
    release.send(()).unwrap();
}

// Given: a command whose refresh has not been published, and storage that cannot be read
//        for the subscriber's own refresh
// When: a subscribe waits for it
// Then: it fails instead of waiting for ever or showing the models from before the command
#[test]
fn a_subscribe_whose_own_refresh_fails_is_refused() {
    let world = World::new();
    let mut host = world.host(world.runtime(), false);
    drop(subscribe(&host, SubscriptionScope::All).unwrap());
    let projection = host.projection().clone();
    let (entered, release) = projection.hold_next_refresh();
    projection
        .source("workspace")
        .unwrap()
        .sidebar_summaries_changed();
    world.rt.block_on(entered).unwrap();

    world.send(&mut host, "thread-new", "sub-new");
    let mut waits = projection.snapshot_waits();
    let subscriber = {
        let projection = projection.clone();
        std::thread::spawn(move || {
            projection
                .subscribe_with_snapshot(&Subscribe {
                    scope: thread_scope("thread-new"),
                    after: None,
                })
                .map(|_| ())
        })
    };
    world
        .rt
        .block_on(waits.wait_for(|count| *count >= 1))
        .unwrap();
    // The held refresh has read the storage already; the next read fails.
    world.sql().execute_batch("DROP TABLE lanes").unwrap();
    release.send(()).unwrap();

    let error = subscriber.join().unwrap().unwrap_err();
    assert_eq!(
        error.code,
        workbench_protocol::errors::ErrorCode::StorageUnavailable
    );
}

// Given: a host that published nothing after a message, an answer and a Stop
// When: a new incarnation on the same storage reads the session, and the message is sent
//       again as after a lost reply
// Then: it finds the conversation, its run, the open question, the receipt and the answer;
//       only what lived in memory is gone, and the model was sent the message once
#[test]
fn a_restart_before_publication_loses_only_what_was_in_memory() {
    let world = World::new();
    let session = SessionId::new("session-1").unwrap();
    let request = RequestId::new("request-1").unwrap();
    let mut first = world.host(world.runtime(), true);
    let accepted = first
        .handle_request(&session, &request, send("thread-a", "sub-a"), web())
        .unwrap();
    world.rt.block_on(world.model.reached.notified());
    let answered = world.question(&first, "thread-a");
    let open = world.question(&first, "thread-a");
    first
        .handle_command(answer("thread-a", &answered), web())
        .unwrap();
    world.stop(&mut first, "thread-a");
    drop(first);

    let mut second = world.host(world.runtime(), false);
    let sub = subscribe(&second, SubscriptionScope::All).unwrap();
    let items = snapshot(&sub);
    assert!(
        items
            .iter()
            .any(|i| matches!(i, SnapshotItem::Thread(t) if t.id.as_str() == "thread-a"))
    );
    assert!(
        items
            .iter()
            .any(|i| matches!(i, SnapshotItem::Run(r) if Some(&r.id) == accepted.run_id.as_ref()))
    );
    assert!(items.iter().any(
        |i| matches!(i, SnapshotItem::Question(q) if q.id.as_str() == open.id && q.answer.is_none())
    ));
    let query = |query: Query| second.handle_query(&session, &query, &web()).unwrap();
    let QueryReply::Conversation(ConversationReply::InputReceipts(receipts)) = query(
        Query::Conversation(ConversationQuery::GetInputReceipts(ThreadQuery {
            thread: ThreadId::new("thread-a").unwrap(),
            page: Default::default(),
        })),
    ) else {
        panic!("receipts");
    };
    assert!(
        receipts
            .items
            .iter()
            .any(|r| r.submission_id.as_str() == "sub-a")
    );
    let QueryReply::Questions(QuestionsReply::Questions(questions)) = query(Query::Questions(
        QuestionsQuery::ListQuestions(PendingQuery {
            thread: None,
            pending_only: false,
            page: Default::default(),
        }),
    )) else {
        panic!("questions");
    };
    let saved = questions
        .items
        .iter()
        .find(|q| q.id.as_str() == answered.id)
        .and_then(|q| q.answer.as_ref())
        .expect("the answer is stored");
    assert_eq!(saved.answered_by, None, "who answered was kept in memory");
    let QueryReply::Projection(ProjectionReply::CommandReceipt(receipt)) =
        query(Query::Projection(ProjectionQuery::GetCommandReceipt {
            request_id: request.clone(),
        }))
    else {
        panic!("receipt");
    };
    assert_eq!(receipt.state, CommandReceiptState::Unknown);
    assert_eq!(world.model.calls.load(Ordering::SeqCst), 1);

    // A lost reply is resolved by the person sending the same submission again.
    let again = second
        .handle_command(send("thread-a", "sub-a"), web())
        .unwrap();
    assert_eq!(again.disposition, CommandDisposition::AlreadyApplied);
    assert_eq!(again.run_id, accepted.run_id);
    assert_eq!(world.model.calls.load(Ordering::SeqCst), 1);
}

// Given: a message accepted while its fingerprint could not be stored, and a host that
//        published nothing
// When: a new incarnation reads the receipts and the message is sent again
// Then: there is no receipt and the resend is refused: the model was sent it once
#[test]
fn a_fingerprint_that_could_not_be_stored_is_neither_listed_nor_sent_twice() {
    let world = World::new();
    world
        .sql()
        .execute_batch(
            "CREATE TRIGGER injected_failure BEFORE INSERT ON host_chat_submissions \
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
    let mut first = world.host(world.runtime(), true);
    let accepted = world.send(&mut first, "thread-a", "sub-a");
    assert_eq!(accepted.disposition, CommandDisposition::Accepted);
    drop(first);

    let mut second = world.host(world.runtime(), false);
    drop(subscribe(&second, SubscriptionScope::All).unwrap());
    let QueryReply::Conversation(ConversationReply::InputReceipts(receipts)) = second
        .handle_query(
            &SessionId::new("session-1").unwrap(),
            &Query::Conversation(ConversationQuery::GetInputReceipts(ThreadQuery {
                thread: ThreadId::new("thread-a").unwrap(),
                page: Default::default(),
            })),
            &web(),
        )
        .unwrap()
    else {
        panic!("receipts");
    };
    assert!(
        receipts
            .items
            .iter()
            .all(|r| r.submission_id.as_str() != "sub-a")
    );
    let refused = second
        .handle_command(send("thread-a", "sub-a"), web())
        .unwrap_err();
    assert_eq!(
        refused.code,
        workbench_protocol::errors::ErrorCode::Conflict
    );
    assert_eq!(world.model.calls.load(Ordering::SeqCst), 1);
}

// Given: a throttle that a test cannot wait out, and no refresh yet
// When: a command's refresh has run, and something else then says the models changed
// Then: that is published too: the command's refresh started no throttle window
#[test]
fn a_command_refresh_starts_no_throttle_window() {
    let world = World::new();
    let host = world.host(world.runtime(), true);
    let projection = host.projection();
    projection.set_min_refresh_interval(std::time::Duration::from_secs(3600));
    projection.start_background();
    let mut completed = projection.completed_refreshes();
    let source = projection.source("workspace").unwrap();
    world.rt.block_on(async {
        projection.command_changed_models();
        completed.changed().await.unwrap();
        source.sidebar_summaries_changed();
        completed.changed().await.unwrap();
    });
}

/// Registers an approval of `thread`'s root run. Dropping the handle would cancel it.
fn approval(host: &CommandHost, thread: &str, call: &str) -> PendingApproval {
    let run = host.service.bindings.chat_runs[thread].to_string();
    host.projection()
        .approval_registry()
        .register(
            ApprovalRequest {
                kind: ApprovalWaitKind::Prepared,
                run_id: &run,
                thread_id: Some(thread),
                tool_name: "shell",
                call_id: call,
                input: Some(serde_json::json!({"command": "echo hi"})),
            },
            std::time::Duration::from_secs(3600),
        )
        .unwrap()
}

fn id_of(approval: &PendingApproval) -> ApprovalId {
    ApprovalId::new(approval.id().value.clone()).unwrap()
}

fn decide(host: &CommandHost, approval: &PendingApproval, decision: ApprovalDecision) -> Command {
    let saved = host
        .projection()
        .approval_registry()
        .get(approval.id())
        .unwrap();
    Command::Approvals(ApprovalsCommand::DecideToolApproval(DecideToolApproval {
        approval_id: id_of(approval),
        core_epoch: InstanceEpoch(approval.id().core_epoch),
        approval_revision: Revision(saved.revision),
        decision,
    }))
}

/// A host with a running conversation and two pending approvals of its root, published to
/// the models before the model task starts.
fn two_pending_approvals(world: &World) -> (CommandHost, PendingApproval, PendingApproval) {
    let mut host = world.host(world.runtime(), true);
    world.send(&mut host, "thread-a", "sub-a");
    let a = approval(&host, "thread-a", "call-a");
    let b = approval(&host, "thread-a", "call-b");
    let sub = subscribe(&host, SubscriptionScope::All).unwrap();
    for approval in [&a, &b] {
        assert!(snapshot(&sub).iter().any(|item| matches!(
            item,
            SnapshotItem::Approval(view) if view.id == id_of(approval)
        )));
    }
    (host, a, b)
}

// Given: two published pending approvals and a model refresh in flight, with a throttle that
//        would keep any later refresh from running for an hour
// When: one is approved and the other denied
// Then: both reply while the refresh is held, and their events and the run's and the thread's
//       state follow with one more refresh
#[test]
fn decisions_reply_while_a_refresh_is_held_and_their_events_follow() {
    let world = World::new();
    let (mut host, a, b) = two_pending_approvals(&world);
    let root = host.service.bindings.chat_runs["thread-a"].to_string();
    let mut events = subscribe(&host, SubscriptionScope::All).unwrap();
    let projection = host.projection().clone();
    projection.set_min_refresh_interval(std::time::Duration::from_secs(3600));
    let mut refreshes = projection.completed_refreshes();
    let (entered, release) = projection.hold_next_refresh();
    // Every command is published, so what the model task reads first is no command refresh.
    projection.start_background();
    world.rt.block_on(entered).unwrap();
    let held_at = *refreshes.borrow();

    let approve = decide(&host, &a, ApprovalDecision::Approve);
    host.handle_command(approve, web()).unwrap();
    let deny = decide(&host, &b, ApprovalDecision::Deny);
    host.handle_command(deny, web()).unwrap();
    release.send(()).unwrap();

    let (mut approved, mut denied, mut run, mut thread) = (false, false, false, false);
    while !(approved && denied && run && thread) {
        match world.recv(&mut events) {
            UiEvent::Approvals(ApprovalsEvent::ApprovalChanged { approval }) => {
                if approval.id == id_of(&a) && approval.state == ApprovalState::Approved {
                    assert_eq!(approval.decided_by.unwrap().surface, Surface::Web);
                    approved = true;
                } else if approval.id == id_of(&b) {
                    denied |= approval.state == ApprovalState::Denied;
                }
            }
            UiEvent::Execution(ExecutionEvent::RunChanged { run: r }) => {
                run |= r.id.as_str() == root && r.phase != RunPhase::WaitingForApproval;
            }
            UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread: t }) => {
                thread |= t.id.as_str() == "thread-a" && t.state != ThreadState::WaitingForApproval;
            }
            _ => {}
        }
    }
    world
        .rt
        .block_on(refreshes.wait_for(|count| *count >= held_at + 2))
        .unwrap();
    assert_eq!(*refreshes.borrow(), held_at + 2);
}

// Given: two published pending approvals and a model refresh in flight
// When: one is approved and the conversation is subscribed to after the reply
// Then: the snapshot does not show the decided one as pending, and its decision can be listed
#[test]
fn a_subscribe_after_a_decision_does_not_show_it_pending() {
    let world = World::new();
    let (mut host, a, b) = two_pending_approvals(&world);
    let projection = host.projection().clone();
    let (entered, release) = projection.hold_next_refresh();
    projection.start_background();
    world.rt.block_on(entered).unwrap();

    let approve = decide(&host, &a, ApprovalDecision::Approve);
    host.handle_command(approve, web()).unwrap();
    let mut waits = projection.snapshot_waits();
    let subscriber = {
        let projection = projection.clone();
        std::thread::spawn(move || {
            projection.subscribe_with_snapshot(&Subscribe {
                scope: thread_scope("thread-a"),
                after: None,
            })
        })
    };
    world
        .rt
        .block_on(waits.wait_for(|count| *count >= 1))
        .unwrap();
    release.send(()).unwrap();

    let sub = subscriber.join().unwrap().unwrap();
    let pending: Vec<_> = snapshot(&sub)
        .iter()
        .filter_map(|item| match item {
            SnapshotItem::Approval(view) => Some((view.id.clone(), view.state)),
            _ => None,
        })
        .collect();
    assert_eq!(pending, [(id_of(&b), ApprovalState::Pending)]);
    let QueryReply::Approvals(ApprovalsReply::Approvals(listed)) = host
        .handle_query(
            &SessionId::new("session-1").unwrap(),
            &Query::Approvals(ApprovalsQuery::ListApprovals(PendingQuery {
                thread: None,
                pending_only: false,
                page: Default::default(),
            })),
            &web(),
        )
        .unwrap()
    else {
        panic!("approvals");
    };
    let decided = listed
        .items
        .iter()
        .find(|view| view.id == id_of(&a))
        .unwrap();
    assert_eq!(decided.state, ApprovalState::Approved);
    assert_eq!(decided.decided_by.as_ref().unwrap().surface, Surface::Web);
}
