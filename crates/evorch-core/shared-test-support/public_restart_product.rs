//! One public restart of the sealed product, driven only from outside: a
//! desktop-surface client starts an ordinary run, a CLI-surface client asks for
//! the restart over the public wire with the same typed calls the management CLI
//! uses, and the successor is observed through `/proc`, its lifetime lock and
//! its own wire. The predecessor is the product too (the artifact, no feature,
//! no test hook): this is a product-to-product restart on one thread of work.
//!
//! The provider is a mock that derives its cache accounting from the input it
//! receives. The run's first provider response is held at a gate so the run is
//! really in flight when the restart is asked for; the restart then has to wait
//! for the safe point instead of cutting the turn.
#![allow(dead_code)]
use super::product_exec::{
    artifact::ProductArtifact,
    env::IsolatedEnv,
    launch::{KEY_ENV, ProductLaunch},
    observe,
    wire::MockProvider,
};
use mock_openai::{ResponseGate, ScriptedResponse};
use serde_json::Value;
use std::path::Path;
use workbench_client::{
    ClientConfig, UnixTransport, WorkbenchClient,
    restart::session::{AdminError, RestartAdmin},
};
use workbench_protocol::namespaces::lifecycle::restart::{RestartManagementStatus, RestartRequest};
use workbench_protocol::{
    commands::*,
    events::*,
    handshake::{BuildInfo, LocalSurface},
    ids::*,
    namespaces::{
        ConversationCommand, ConversationQuery, ConversationReply, ConversationResult,
        ExecutionCommand, ExecutionEvent,
        conversation::{GetInputDraft, InputDraft},
        lifecycle::AdminId,
    },
    queries::{PageRequest, Query, QueryReply, ThreadQuery},
    views::{InputReceipt, InputReceiptState, RunPhase},
};

/// What the successor says of a follow-up the run left unread before the restart.
pub struct QueuedAfter {
    pub receipt: Option<InputReceipt>,
    /// The words read by id, or the refusal's code.
    pub draft: Result<InputDraft, workbench_protocol::errors::ErrorCode>,
}

/// The mock joins its workers on drop, so a held response must be let go on every exit path.
pub(super) struct ReleaseOnDrop(pub(super) ResponseGate);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

pub fn client_config(name: &str, surface: LocalSurface) -> ClientConfig {
    let mut config = ClientConfig::new(
        ClientId::new(name).unwrap(),
        BuildInfo {
            name: name.into(),
            version: "1".into(),
            revision: None,
        },
    );
    config.local_surface = Some(surface);
    config
}

pub async fn connect(socket: &Path, name: &str, surface: LocalSurface) -> WorkbenchClient {
    WorkbenchClient::connect(
        UnixTransport::connect(socket)
            .await
            .unwrap_or_else(|e| panic!("connect {}: {e}", socket.display())),
        client_config(name, surface),
    )
    .await
    .unwrap_or_else(|e| panic!("handshake as {name}: {e:?}"))
}

pub fn chat(submission: &str, text: &str) -> Command {
    Command::Conversation(ConversationCommand::SendChat(SendChat {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new("restart-thread").unwrap(),
        submission_id: SubmissionId::new(submission).unwrap(),
        composer_role: ComposerRole::Orchestrator,
        text: text.into(),
        skills: vec![],
        attachments: vec![],
        model_preference: None,
        fork_seed: None,
        thread_review: None,
    }))
}

/// Waits for the run's own event; resyncs are answered by a fresh snapshot.
pub async fn until_waiting(client: &WorkbenchClient, subscription: &mut Subscription, run: &str) {
    until_phase(client, subscription, run, RunPhase::WaitingForUser).await;
}

async fn until_phase(
    client: &WorkbenchClient,
    subscription: &mut Subscription,
    run: &str,
    phase: RunPhase,
) {
    while let Some(event) = subscription.next().await {
        if let UiEvent::Projection(
            workbench_protocol::namespaces::ProjectionEvent::ResyncRequired { .. },
        ) = &event.event
        {
            *subscription = client
                .subscribe(Subscribe {
                    scope: SubscriptionScope::All,
                    after: None,
                })
                .await
                .unwrap();
            if phase_in_snapshot(subscription, run, phase) {
                return;
            }
            continue;
        }
        if let UiEvent::Execution(ExecutionEvent::RunChanged { run: summary }) = event.event
            && summary.id.as_str() == run
        {
            match summary.phase {
                current if current == phase => return,
                RunPhase::Failed | RunPhase::Cancelled | RunPhase::Done => {
                    panic!("run ended: {:?}", summary.phase)
                }
                _ => (),
            }
        }
    }
    panic!("subscription ended: {:?}", subscription.end());
}

pub fn waiting_in_snapshot(subscription: &Subscription, run: &str) -> bool {
    phase_in_snapshot(subscription, run, RunPhase::WaitingForUser)
}

fn phase_in_snapshot(subscription: &Subscription, run: &str, phase: RunPhase) -> bool {
    subscription
        .started()
        .initial_page
        .as_ref()
        .is_some_and(|page| {
            page.items.iter().any(|item| {
                matches!(item, SnapshotItem::Run(summary)
                    if summary.id.as_str() == run && summary.phase == phase)
            })
        })
}

pub use workbench_client::Subscription;

pub fn ready_line(line: &str) -> Option<Value> {
    serde_json::from_str::<Value>(line)
        .ok()
        .filter(|v| v["status"] == "ready")
}

pub(super) async fn finish_turn(
    client: &WorkbenchClient,
    run: &str,
    gate: &ResponseGate,
    arrivals: &std::sync::mpsc::Receiver<()>,
) {
    arrivals.recv().expect("the provider received the request");
    // A short Running -> Waiting turn can leave no RunChanged if its
    // subscription still projects the previous Waiting state. Observe the
    // in-flight baseline before releasing the real provider response.
    let mut events = client
        .subscribe(Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .await
        .unwrap();
    if !phase_in_snapshot(&events, run, RunPhase::Running) {
        until_phase(client, &mut events, run, RunPhase::Running).await;
    }
    gate.release();
    until_waiting(client, &mut events, run).await;
    events.unsubscribe().await.unwrap();
}

const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAADUlEQVR4AQECAP3/AAAAAgABfgUN0gAAAABJRU5ErkJggg==";

async fn upload(
    client: &WorkbenchClient,
    name: &str,
    media_type: &str,
    data_base64: &str,
    byte_length: u64,
) -> AttachmentId {
    let conversation = |reply: CommandReply| match reply.result.map(|result| *result) {
        Some(CommandResult::Conversation(result)) => result,
        other => panic!("expected a conversation result, got {other:?}"),
    };
    let begun = client
        .command(Command::Conversation(
            ConversationCommand::BeginAttachment {
                project: ProjectId::new("p").unwrap(),
                thread: ThreadId::new("restart-thread").unwrap(),
                client_upload_id: format!("upload-{name}"),
                filename: name.into(),
                media_type_hint: media_type.into(),
                byte_length,
            },
        ))
        .await
        .expect("the core begins the upload");
    let ConversationResult::AttachmentBegun { upload_id, .. } = conversation(begun) else {
        panic!("the upload begins");
    };
    let appended = client
        .command(Command::Conversation(
            ConversationCommand::AppendAttachment {
                upload_id: upload_id.clone(),
                offset: 0,
                data_base64: data_base64.into(),
            },
        ))
        .await
        .expect("the core takes the bytes");
    let ConversationResult::AttachmentAppended { next_offset } = conversation(appended) else {
        panic!("the bytes are appended");
    };
    assert_eq!(next_offset, byte_length);
    let finished = client
        .command(Command::Conversation(
            ConversationCommand::FinishAttachment { upload_id },
        ))
        .await
        .expect("the core finishes the upload");
    let ConversationResult::AttachmentFinished(reference) = conversation(finished) else {
        panic!("the upload finishes");
    };
    assert_eq!(reference.media_type, media_type);
    reference.id
}

pub(super) fn check_turn_usage(env: &IsolatedEnv, run: &str) {
    // Read only the stopped fixture DB: cache usage is what the provider
    // reported, separate from the test's append-only HTTP assertions.
    let db = rusqlite::Connection::open_with_flags(
        env.config_dir().join("evorch-events.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let usage = db.prepare(
            "SELECT input_tokens, cache_read_tokens FROM usage_requests WHERE run_id=?1 ORDER BY at_ns, rowid"
        ).unwrap().query_map([run], |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?)))
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(usage.len(), 3);
    assert_eq!(usage[0].1, 0);
    for pair in usage.windows(2) {
        assert!(pair[0].0 > 0);
        assert_eq!(
            pair[1].1, pair[0].0,
            "the mock reused the entire previous request"
        );
    }
}

pub(super) async fn drop_follow_up(
    socket: &Path,
    desktop: &WorkbenchClient,
    events: &mut Subscription,
    run: &str,
) {
    // Uploads are conversation commands, which a client asks for explicitly.
    let mut config = client_config("scenario-uploader", LocalSurface::Desktop);
    config
        .optional_capabilities
        .push(workbench_protocol::handshake::Capability::Conversation);
    let uploader = WorkbenchClient::connect(UnixTransport::connect(socket).await.unwrap(), config)
        .await
        .expect("the uploader's handshake");
    let image = upload(&uploader, "shot.png", "image/png", PNG_1X1, 70).await;
    let notes = upload(&uploader, "notes.txt", "text/plain", "ZGF0YQ==", 4).await;
    let mut follow_up = chat("queued", "words to edit later");
    if let Command::Conversation(ConversationCommand::SendChat(send)) = &mut follow_up {
        send.attachments = vec![image, notes];
    }
    let queued_reply = desktop
        .command(follow_up)
        .await
        .expect("the core accepts the follow-up");
    assert_eq!(queued_reply.disposition, CommandDisposition::Accepted);
    drop(uploader);
    // The run ends with the follow-up unread: the core drops it, which is the state
    // a person restores it from. The wait is for the core's own events.
    desktop
        .command(Command::Execution(ExecutionCommand::StopChat(
            workbench_protocol::commands::StopChat::root_only(
                ThreadId::new("restart-thread").unwrap(),
                workbench_protocol::ids::RunId::new(run.to_owned()).unwrap(),
            ),
        )))
        .await
        .expect("the core stops the run");
    let (thread, id) = (
        ThreadId::new("restart-thread").unwrap(),
        SubmissionId::new("queued").unwrap(),
    );
    while receipt_of(desktop, &thread, &id)
        .await
        .is_none_or(|r| r.state != InputReceiptState::Dropped)
    {
        events
            .next()
            .await
            .expect("the subscription lasts until the follow-up is dropped");
    }
}

/// The follow-up dropped before the restart, as the successor lists it and gives its words
/// back, asked over the successor's wire only.
pub(super) async fn observe_queued(client: &WorkbenchClient) -> QueuedAfter {
    let thread = ThreadId::new("restart-thread").unwrap();
    let submission = SubmissionId::new("queued").unwrap();
    let receipt = receipt_of(client, &thread, &submission).await;
    let draft = match client
        .query(Query::Conversation(ConversationQuery::GetInputDraft(
            GetInputDraft {
                thread: thread.clone(),
                submission_id: submission.clone(),
            },
        )))
        .await
    {
        Ok(QueryReply::Conversation(ConversationReply::InputDraft(draft))) => Ok(draft),
        Err(workbench_client::ClientError::Server(error)) => Err(error.code),
        other => panic!("unexpected answer to the words of the input: {other:?}"),
    };
    QueuedAfter { receipt, draft }
}

/// The receipt of `submission` among the thread's, read page by page.
async fn receipt_of(
    client: &WorkbenchClient,
    thread: &ThreadId,
    submission: &SubmissionId,
) -> Option<InputReceipt> {
    let mut cursor = None;
    loop {
        let Ok(QueryReply::Conversation(ConversationReply::InputReceipts(page))) = client
            .query(Query::Conversation(ConversationQuery::GetInputReceipts(
                ThreadQuery {
                    thread: thread.clone(),
                    page: PageRequest {
                        cursor: cursor.take(),
                        ..Default::default()
                    },
                },
            )))
            .await
        else {
            panic!("the successor lists the thread's input receipts");
        };
        if let Some(found) = page
            .items
            .into_iter()
            .find(|r| &r.submission_id == submission)
        {
            return Some(found);
        }
        cursor = page.next_cursor;
        cursor.as_ref()?;
    }
}

/// What the product looked like after it was asked for a planned restart it does not offer.
pub struct Refusals {
    pub pid_before: i32,
    pub pid_after: i32,
    pub epoch_before: u64,
    pub epoch_after: u64,
    pub run: String,
    /// The refusal of each operation, in the order asked: targets, a confirmed request and an
    /// unconfirmed one.
    pub refusals: [AdminError; 3],
    /// The restart status after every refusal.
    pub statuses: Vec<RestartManagementStatus>,
    /// The run the follow-up reached, after the refusals.
    pub follow_up_run: String,
    pub extra_artifact_processes: usize,
    pub provider_requests: usize,
    /// Restart transaction rows while the core is still serving.
    pub restart_transactions: u64,
}

/// The product is asked to list planned-restart targets and to run a planned restart, confirmed
/// and not. None may start anything: the core stays the same process and epoch, and the run
/// goes on.
pub fn drive_refusals(artifact: &ProductArtifact) -> Refusals {
    use workbench_protocol::namespaces::lifecycle::{
        LifecycleCommand, LifecycleQuery,
        restart::{RequestRestart, RestartBinding, RestartCommand, RestartQuery},
    };
    let env = IsolatedEnv::new();
    let (gate, arrivals) = ResponseGate::new();
    let provider = MockProvider::scripted(vec![
        ScriptedResponse::text_stream("turn-1", "mock-model", ["first"]),
        ScriptedResponse::text_stream("turn-2", "mock-model", ["second"]).with_gate(gate.clone()),
    ]);
    let _release = ReleaseOnDrop(gate.clone());
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let mut product = ProductLaunch::new(artifact, &env).start().unwrap();
    let ready = product
        .wait_ready_event()
        .expect("the product reports Ready");
    let pid_before = product.pid();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (run, epoch_before, epoch_after, refusals, statuses, follow_up_run) =
        runtime.block_on(async {
            let desktop = connect(&ready.socket, "refusal-desktop", LocalSurface::Desktop).await;
            let mut events = desktop
                .subscribe(Subscribe {
                    scope: SubscriptionScope::All,
                    after: None,
                })
                .await
                .unwrap();
            let reply = desktop
                .command(chat("first", "start the work"))
                .await
                .unwrap();
            let run = reply.run_id.expect("a run").as_str().to_owned();
            until_waiting(&desktop, &mut events, &run).await;
            events.unsubscribe().await.unwrap();
            let admin_client = connect(&ready.socket, "refusal-cli", LocalSurface::Cli).await;
            let admin = RestartAdmin::new(&admin_client);
            let epoch_before = admin_client.server_hello().instance_epoch.0;
            let binding = |operation: &str| RestartBinding {
                target_id: AdminId::new("current").unwrap(),
                expected_core_epoch: workbench_protocol::wire::InstanceEpoch(epoch_before),
                target_revision: workbench_protocol::wire::Revision(1),
                operation_id: AdminId::new(operation).unwrap(),
                interrupt_on_timeout: false,
            };
            let unconfirmed = Command::Lifecycle(LifecycleCommand::Restart(
                RestartCommand::Request(RestartRequest::Planned(RequestRestart {
                    binding: binding("refusal-unconfirmed"),
                    confirmed: false,
                })),
            ));
            let mut statuses = vec![];
            let targets = admin_client
                .query(Query::Lifecycle(LifecycleQuery::Restart(
                    RestartQuery::Targets,
                )))
                .await
                .map_err(AdminError::from)
                .expect_err("targets are refused");
            statuses.push(admin.status().await.unwrap());
            let confirmed = admin
                .send(Command::Lifecycle(LifecycleCommand::Restart(
                    RestartCommand::Request(RestartRequest::Planned(RequestRestart {
                        binding: binding("refusal-confirmed"),
                        confirmed: true,
                    })),
                )))
                .await
                .expect_err("a planned request is refused");
            statuses.push(admin.status().await.unwrap());
            let unconfirmed = admin
                .send(unconfirmed)
                .await
                .expect_err("an unconfirmed request is refused");
            statuses.push(admin.status().await.unwrap());
            let epoch_after = admin_client.server_hello().instance_epoch.0;
            let reply = desktop
                .command(chat("second", "continue"))
                .await
                .expect("the core that refused still serves the run");
            let follow_up_run = reply.run_id.expect("a run").as_str().to_owned();
            finish_turn(&desktop, &follow_up_run, &gate, &arrivals).await;
            (
                run,
                epoch_before,
                epoch_after,
                [targets, confirmed, unconfirmed],
                statuses,
                follow_up_run,
            )
        });
    let pid_after = product.pid();
    let extra_artifact_processes = observe::descendants(pid_after)
        .into_iter()
        .filter(|p| {
            p.exe
                .as_deref()
                .is_some_and(|exe| observe::same_file(exe, &artifact.path))
        })
        .count();
    let provider_requests = provider.chat_requests().len();
    // Read while the core still serves, before the clean stop below writes anything.
    let restart_transactions = rusqlite::Connection::open_with_flags(
        env.config_dir().join("evorch-events.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
    .query_row("SELECT count(*) FROM restart_transactions", [], |row| {
        row.get(0)
    })
    .unwrap();
    let (report, footprint) = product.stop_on_exit_event();
    assert!(report.success(), "{:?} {}", report.status, report.stderr);
    drop(env);
    assert!(footprint.remains().is_empty());
    Refusals {
        pid_before,
        pid_after,
        epoch_before,
        epoch_after,
        run,
        refusals,
        statuses,
        follow_up_run,
        extra_artifact_processes,
        provider_requests,
        restart_transactions,
    }
}
