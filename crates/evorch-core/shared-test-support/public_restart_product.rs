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
    restart::{
        confirmation::confirm,
        intent::{TargetSelector, plan_restart, request_restart},
        session::RestartAdmin,
    },
};
use workbench_protocol::namespaces::lifecycle::restart::RestartRequest;
use workbench_protocol::{
    commands::*,
    events::*,
    handshake::{BuildInfo, LocalSurface},
    ids::*,
    namespaces::{
        ConversationCommand, ConversationQuery, ConversationReply, ConversationResult,
        ExecutionCommand, ExecutionEvent,
        conversation::{GetInputDraft, InputDraft},
        lifecycle::{AdminId, AdminOperationState},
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

pub struct Evidence {
    pub pid_before: i32,
    pub pid_after: i32,
    pub exe_is_artifact_after: bool,
    pub epoch_before: u64,
    pub epoch_after: u64,
    pub run: String,
    /// Chat-completion request bodies in the order the provider received them.
    pub requests: Vec<Value>,
    /// The provider's own scripts still unused when the scenario ended.
    pub remaining_scripts: usize,
    /// The artifact's processes below the product, besides the product itself.
    pub extra_artifact_processes: usize,
    pub lifetime_free_while_running: bool,
    pub receipt_state: AdminOperationState,
    /// Set by [`drive_queued_input`]: the follow-up as the successor shows it.
    pub queued: Option<QueuedAfter>,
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

/// Starts the product, runs the whole scenario and takes the product back.
pub fn drive_with(artifact: &ProductArtifact, in_flight: bool) -> Evidence {
    drive(artifact, in_flight, false, false)
}

pub fn drive_resolved(artifact: &ProductArtifact) -> Evidence {
    drive(artifact, false, false, true)
}

/// [`drive_with`] for a run held at the provider with a follow-up queued behind it and then
/// stopped, so the core drops the follow-up unread. The restart has to carry that over: the
/// follow-up is read from the successor, over its own wire, after the restart. The follow-up
/// carries an image and a text file.
pub fn drive_queued_input(artifact: &ProductArtifact) -> Evidence {
    drive(artifact, true, true, false)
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

fn drive(artifact: &ProductArtifact, in_flight: bool, queued: bool, resolved: bool) -> Evidence {
    let env = IsolatedEnv::new();
    let (gate, arrivals) = ResponseGate::new();
    let (second_gate, second_arrivals) = ResponseGate::new();
    let (third_gate, third_arrivals) = ResponseGate::new();
    let scripts = vec![
        ScriptedResponse::text_stream("turn-1", "mock-model", ["first"]).with_gate(gate.clone()),
        ScriptedResponse::text_stream("turn-2", "mock-model", ["second"])
            .with_gate(second_gate.clone()),
        ScriptedResponse::text_stream("turn-3", "mock-model", ["third"])
            .with_gate(third_gate.clone()),
    ];
    let provider = MockProvider::scripted(scripts);
    let _release = [
        ReleaseOnDrop(gate.clone()),
        ReleaseOnDrop(second_gate.clone()),
        ReleaseOnDrop(third_gate.clone()),
    ];
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let resolver_marker = env.config_dir().join("resolver-count");
    let selector = if resolved {
        use std::io::Write as _;
        let output = artifact.path.parent().unwrap().canonicalize().unwrap();
        let suffix = artifact.path.file_name().unwrap().to_str().unwrap();
        let argv = [
            "/bin/sh",
            "-c",
            r#"printf 'once\n' >> "$1"; printf '%s\n' "$2""#,
            "local-resolver",
            resolver_marker.to_str().unwrap(),
            output.to_str().unwrap(),
        ];
        let mut config = std::fs::OpenOptions::new()
            .append(true)
            .open(env.config_dir().join("config.toml"))
            .unwrap();
        writeln!(
            config,
            "\n[core.restart.targets.resolved]\nargv = {argv:?}\nresult_suffix = {suffix:?}\nresolve_timeout_secs = 300"
        )
        .unwrap();
        TargetSelector::parse("resolved").unwrap()
    } else {
        TargetSelector::Current
    };
    let mut product = ProductLaunch::new(artifact, &env)
        .env(
            "RUST_LOG",
            "info,evorch_core=debug,workbench_host=debug,core_launcher=debug",
        )
        .start()
        .unwrap();
    let ready = product
        .wait_ready_event()
        .expect("the product reports Ready");
    eprintln!("public restart: predecessor ready");
    let pid_before = product.pid();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let (run, epoch_before, receipt_state, keep_open) = runtime.block_on(async {
        let desktop = connect(&ready.socket, "scenario-desktop", LocalSurface::Desktop).await;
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
            .expect("the core accepts the chat");
        let run = reply.run_id.expect("a run").as_str().to_owned();
        if in_flight {
            arrivals
                .recv()
                .expect("the provider received the first request");
        } else {
            finish_turn(&desktop, &run, &gate, &arrivals).await;
        }
        eprintln!("public restart: first turn observed (in_flight={in_flight})");
        if queued {
            // Uploads are conversation commands, which a client asks for explicitly.
            let mut config = client_config("scenario-uploader", LocalSurface::Desktop);
            config
                .optional_capabilities
                .push(workbench_protocol::handshake::Capability::Conversation);
            let uploader = WorkbenchClient::connect(
                UnixTransport::connect(&ready.socket).await.unwrap(),
                config,
            )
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
        }
        if queued {
            // The run ends with the follow-up unread: the core drops it, which is the state
            // a person restores it from. The wait is for the core's own events.
            desktop
                .command(Command::Execution(ExecutionCommand::StopChat(
                    workbench_protocol::commands::StopChat::root_only(
                        ThreadId::new("restart-thread").unwrap(),
                        workbench_protocol::ids::RunId::new(run.clone()).unwrap(),
                    ),
                )))
                .await
                .expect("the core stops the run");
            let (thread, id) = (
                ThreadId::new("restart-thread").unwrap(),
                SubmissionId::new("queued").unwrap(),
            );
            while receipt_of(&desktop, &thread, &id)
                .await
                .is_none_or(|r| r.state != InputReceiptState::Dropped)
            {
                events
                    .next()
                    .await
                    .expect("the subscription lasts until the follow-up is dropped");
            }
        }

        let admin_client = connect(&ready.socket, "scenario-cli", LocalSurface::Cli).await;
        let admin = RestartAdmin::new(&admin_client);
        assert!(
            admin.offers_restart(),
            "a verified local peer is offered safe restart"
        );
        let epoch_before = admin_client.server_hello().instance_epoch.0;
        let targets = admin.targets().await.unwrap();
        let operation = AdminId::new("scenario-restart-1").unwrap();
        let binding = plan_restart(&targets, &selector, operation.clone(), false).unwrap();
        let proof = confirm(false, true, false).unwrap();
        let receipt = admin
            .send(request_restart(binding, proof))
            .await
            .expect("the request is accepted");
        assert_eq!(receipt.operation_id, operation);
        eprintln!("public restart: operation accepted");
        // The run is in flight: the restart is under way but still before capture,
        // waiting for the safe point instead of cutting the turn.
        // A run that was stopped has no turn for the restart to wait for, so the old core
        // is not asked how far the restart got.
        if !queued && !resolved {
            let status = admin.status().await.unwrap();
            assert!(
                workbench_client::restart::intent::cancellable(status.status.phase),
                "restart phase {:?}",
                status.status.phase
            );
        }
        gate.release();
        eprintln!("public restart: waiting for successor Ready");
        let state = receipt.state;
        (run, epoch_before, state, (admin_client, events, desktop))
    });

    // The successor reports Ready on the stdout the predecessor had.
    let (line, _) = product
        .process
        .wait_for_event(ready_line)
        .unwrap_or_else(|error| {
            let status = runtime.block_on(async {
                let c = connect(&ready.socket, "scenario-diag", LocalSurface::Cli).await;
                let a = RestartAdmin::new(&c);
                format!(
                    "{:?}\noperation: {:?}",
                    a.status().await,
                    a.operation(&AdminId::new("scenario-restart-1").unwrap())
                        .await
                )
            });
            panic!(
                "the successor reports Ready: {error:?}\nstatus: {status}\nproduct stderr:\n{}",
                product.process.stderr()
            )
        });
    if resolved {
        assert_eq!(std::fs::read_to_string(&resolver_marker).unwrap(), "once\n");
    }
    eprintln!("public restart: successor ready");
    drop(keep_open);
    let socket = std::path::PathBuf::from(line["socket"].as_str().unwrap());
    assert_eq!(
        socket, ready.socket,
        "the successor serves the same endpoint"
    );
    let pid_after = product.pid();
    let exe_is_artifact_after =
        observe::same_file(Path::new(&format!("/proc/{pid_after}/exe")), &artifact.path);
    let extra_artifact_processes = observe::descendants(pid_after)
        .into_iter()
        .filter(|p| {
            p.exe
                .as_deref()
                .is_some_and(|exe| observe::same_file(exe, &artifact.path))
        })
        .count();
    let config = core_instance::ConfigIdentity::new(&env.config_dir()).unwrap();
    let lifetime_free_while_running = core_instance::LaunchGuard::acquire(&config)
        .and_then(|guard| guard.lifetime_available())
        .unwrap_or(false);

    let (epoch_after, queued_after) = runtime.block_on(async {
        let desktop = connect(&socket, "scenario-desktop-2", LocalSurface::Desktop).await;
        let epoch_after = desktop.server_hello().instance_epoch.0;
        let mut events = desktop
            .subscribe(Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .await
            .unwrap();
        if queued {
            return (epoch_after, Some(observe_queued(&desktop).await));
        }
        // The successor reports Ready before it has finished restoring the run, so a
        // client may meet the run in the snapshot or by its event, never not at all.
        if !waiting_in_snapshot(&events, &run) {
            until_waiting(&desktop, &mut events, &run).await;
        }
        eprintln!("public restart: restored run is waiting");
        for (submission, text, gate, arrivals) in [
            ("second", "continue", &second_gate, &second_arrivals),
            ("third", "continue again", &third_gate, &third_arrivals),
        ] {
            let reply = desktop
                .command(chat(submission, text))
                .await
                .expect("the successor accepts the follow-up");
            assert_eq!(
                reply.run_id.expect("a run").as_str(),
                run,
                "the follow-up continues the captured run, not a cold conversation"
            );
            finish_turn(&desktop, &run, gate, arrivals).await;
            eprintln!("public restart: observed follow-up {submission}");
        }
        (epoch_after, None)
    });
    let requests: Vec<Value> = provider
        .chat_requests()
        .into_iter()
        .map(|r| r.body)
        .collect();
    let remaining_scripts = provider.remaining_scripts();
    eprintln!("public restart: stopping successor");
    let (report, footprint) = product.stop();
    assert!(report.success(), "{:?} {}", report.status, report.stderr);
    assert!(report.orphans.is_empty());
    if resolved {
        // Read only the stopped fixture DB: cache usage is what the provider
        // reported, separate from the test's append-only HTTP assertions.
        let db = rusqlite::Connection::open_with_flags(
            env.config_dir().join("evorch-events.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let usage = db.prepare(
            "SELECT input_tokens, cache_read_tokens FROM usage_requests WHERE run_id=?1 ORDER BY at_ns, rowid"
        ).unwrap().query_map([&run], |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?)))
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
    drop(env);
    assert!(footprint.remains().is_empty());
    Evidence {
        pid_before,
        pid_after,
        exe_is_artifact_after,
        epoch_before,
        epoch_after,
        run,
        requests,
        remaining_scripts,
        extra_artifact_processes,
        lifetime_free_while_running,
        receipt_state,
        queued: queued_after,
    }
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

/// The follow-up dropped before the restart, as the successor lists it and gives its words
/// back, asked over the successor's wire only.
async fn observe_queued(client: &WorkbenchClient) -> QueuedAfter {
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

/// What the product looked like after it was asked to restart in ways it must refuse.
pub struct Refusals {
    pub pid_before: i32,
    pub pid_after: i32,
    pub epoch_before: u64,
    pub epoch_after: u64,
    pub run: String,
    /// One entry per refused request, in the order asked: how the core answered.
    pub answers: Vec<String>,
    /// The restart status after every refusal (no restart is under way).
    pub phases_after: Vec<workbench_protocol::namespaces::lifecycle::RestartPhase>,
    /// The run the follow-up reached, after the refusals.
    pub follow_up_run: String,
    pub extra_artifact_processes: usize,
    pub provider_requests: usize,
}

/// The product is asked to restart with a stale target revision, a stale core
/// epoch and a request that was not confirmed. None may start a restart: the
/// core stays the same process and epoch, and the run goes on.
pub fn drive_refusals(artifact: &ProductArtifact) -> Refusals {
    use workbench_protocol::namespaces::lifecycle::{
        LifecycleCommand,
        restart::{RequestRestart, RestartCommand},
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
    let (run, epoch_before, epoch_after, answers, phases_after, follow_up_run) =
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
            let targets = admin.targets().await.unwrap();
            let base = |n: u32| {
                plan_restart(
                    &targets,
                    &TargetSelector::Current,
                    AdminId::new(format!("refusal-{n}")).unwrap(),
                    false,
                )
                .unwrap()
            };
            let mut stale_revision = base(1);
            stale_revision.target_revision =
                workbench_protocol::wire::Revision(stale_revision.target_revision.get() + 1000);
            let mut stale_epoch = base(2);
            stale_epoch.expected_core_epoch =
                workbench_protocol::wire::InstanceEpoch(stale_epoch.expected_core_epoch.get() + 1);
            let unconfirmed = Command::Lifecycle(LifecycleCommand::Restart(
                RestartCommand::Request(RestartRequest::Planned(RequestRestart {
                    binding: base(3),
                    confirmed: false,
                })),
            ));
            let proof = confirm(false, true, false).unwrap();
            let mut answers = vec![];
            let mut phases_after = vec![];
            for command in [
                request_restart(stale_revision, proof),
                request_restart(stale_epoch, proof),
                unconfirmed,
            ] {
                answers.push(match admin.send(command).await {
                    Ok(receipt) => format!("accepted {:?}", receipt.outcome),
                    Err(error) => format!("refused {error:?}"),
                });
                let status = admin.status().await.unwrap();
                assert!(status.status.restart_id.is_none(), "{status:?}");
                phases_after.push(status.status.phase);
            }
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
                answers,
                phases_after,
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
        answers,
        phases_after,
        follow_up_run,
        extra_artifact_processes,
        provider_requests,
    }
}
