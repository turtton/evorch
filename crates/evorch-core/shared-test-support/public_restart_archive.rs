//! Product cold cache scenarios and archived roots across repeated restarts.
use super::public_cold_cache::{Origin, cold_case};
use super::{product_exec, public_restart_product as common};

use mock_openai::{
    ResponseGate, ScriptedResponse,
    cache_contract::{CacheProtocol, assert_append_only},
};
use product_exec::{
    artifact::ProductArtifact,
    env::IsolatedEnv,
    launch::{KEY_ENV, ProductLaunch},
    wire::MockProvider,
};
use workbench_client::{
    WorkbenchClient,
    restart::{
        confirmation::confirm,
        intent::{TargetSelector, plan_restart, request_restart},
        session::RestartAdmin,
    },
};
use workbench_protocol::commands::{ContinueChat, StopChat};
use workbench_protocol::{
    commands::Command,
    events::{Subscribe, SubscriptionScope},
    handshake::LocalSurface,
    ids::{ProjectId, ThreadId},
    namespaces::{ConversationCommand, ExecutionCommand, lifecycle::AdminId},
};

#[test]
fn cold_same_catalog_different_build_keeps_context_without_consuming_a_boundary() {
    cold_case(Origin::Same);
}

#[test]
fn cold_hidden_setup_addition_is_not_an_effective_change() {
    cold_case(Origin::BeforeSetup);
}

#[test]
fn cold_archived_waiting_changes_tools_only_after_unarchive() {
    cold_case(Origin::Archived);
}

#[test]
fn cold_retired_idle_records_one_archive_cache_boundary() {
    cold_case(Origin::Retired);
}

#[test]
fn cold_successor_public_stop_activates_only_its_captured_graph() {
    cold_case(Origin::Cold);
}

async fn archive(client: &WorkbenchClient, archived: bool) {
    set_family_archived(client, ThreadId::new("restart-thread").unwrap(), archived).await;
}

pub(crate) use super::public_cold_cache::set_family_archived;

async fn events(client: &WorkbenchClient) -> workbench_client::Subscription {
    client
        .subscribe(Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .await
        .unwrap()
}

use super::public_clean_stop::{PublicSeal, boot, observe_exit, stop_on_socket};
use product_exec::launch::{ProductProcess, Ready};

struct Transition {
    cli: WorkbenchClient,
    seal: Option<PublicSeal>,
}

impl Transition {
    fn successor<'a>(
        &self,
        rt: &tokio::runtime::Runtime,
        artifact: &'a ProductArtifact,
        env: &'a IsolatedEnv,
        mut product: ProductProcess<'a>,
    ) -> (ProductProcess<'a>, Ready) {
        if let Some(seal) = &self.seal {
            observe_exit(product);
            seal.check_before_boot(&read_db(env));
            let (product, ready) = boot(artifact, env);
            let client = rt.block_on(common::connect(
                &ready.socket,
                "archive-cold-check",
                LocalSurface::Cli,
            ));
            let epoch = client.server_hello().instance_epoch;
            assert_ne!(epoch, self.cli.server_hello().instance_epoch);
            seal.check_adopted(&read_db(env), epoch.get());
            (product, ready)
        } else {
            let ready = product
                .wait_ready_event()
                .unwrap_or_else(|err| panic!("{err:?}: {}", product.process.stderr()));
            (product, ready)
        }
    }
}

async fn restart(cold: bool, socket: &std::path::Path, operation: &str) -> Transition {
    let cli = common::connect(socket, operation, LocalSurface::Cli).await;
    if cold {
        return Transition {
            cli,
            seal: Some(stop_on_socket(socket, operation).await),
        };
    }
    let admin = RestartAdmin::new(&cli);
    let binding = plan_restart(
        &admin.targets().await.unwrap(),
        &TargetSelector::Current,
        AdminId::new(operation).unwrap(),
        false,
    )
    .unwrap();
    let req = request_restart(binding, confirm(false, true, false).unwrap());
    admin
        .send(req)
        .await
        .unwrap_or_else(|error| panic!("{operation}: {error:?}"));
    Transition { cli, seal: None }
}

fn read_db(env: &IsolatedEnv) -> storage::Database {
    storage::Database::open_read_only(&env.config_dir().join("evorch-events.db")).unwrap()
}

fn verify_retained(cold: bool, env: &IsolatedEnv, count: usize, stderr: &str) {
    use storage::recovery::restart::{RestartDisposition, RestartPhase};
    let db = read_db(env);
    let tx = db.restart_transactions().unwrap();
    assert_eq!(tx.len(), count, "{tx:?}");
    for t in tx {
        if cold {
            assert!(t.adopted_epoch.is_some());
        } else {
            assert_eq!(t.phase, RestartPhase::Completed, "{t:?}\n{stderr}");
        }
        assert_eq!(t.components.len(), 1, "{t:?}");
        let c = &t.components[0];
        assert_eq!(c.disposition, RestartDisposition::ArchivedWaiting, "{c:?}");
        assert!(c.claim_id.is_none(), "{c:?}");
    }
    assert!(!db.has_pending_adopted_restart().unwrap());
}

#[test]
fn cold_repeated_archive_and_idle_unarchive_keep_the_prefix() {
    drive_archive(&ProductArtifact::require(), true);
}

pub fn drive(artifact: &ProductArtifact) {
    drive_archive(artifact, false);
}

fn drive_archive(artifact: &ProductArtifact, cold: bool) {
    let env = IsolatedEnv::new();
    let (after_gate, after_arrivals) = ResponseGate::new();
    let (next_gate, next_arrivals) = ResponseGate::new();
    let provider = MockProvider::scripted(vec![
        ScriptedResponse::text_stream("before-archive", "mock-model", ["before-archive"]),
        ScriptedResponse::text_stream("after-unarchive", "mock-model", ["after-unarchive"])
            .with_gate(after_gate.clone()),
        ScriptedResponse::text_stream("following-turn", "mock-model", ["following-turn"])
            .with_gate(next_gate.clone()),
    ]);
    let _release = [
        common::ReleaseOnDrop(after_gate.clone()),
        common::ReleaseOnDrop(next_gate.clone()),
    ];
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let mut product = ProductLaunch::new(artifact, &env).start().unwrap();
    let ready = product.wait_ready_event().unwrap();
    let pid = product.pid();
    let (run, first_epoch, retained_clients) = rt.block_on(async {
        let client = common::connect(&ready.socket, "archive-desktop", LocalSurface::Desktop).await;
        let mut events = events(&client).await;
        let run = client
            .command(common::chat(
                "original",
                "Remember this archived conversation.",
            ))
            .await
            .unwrap()
            .run_id
            .unwrap();
        common::until_waiting(&client, &mut events, run.as_str()).await;
        archive(&client, true).await;
        let transition = restart(cold, &ready.socket, "archive-first-restart").await;
        (
            run,
            transition.cli.server_hello().instance_epoch,
            (client, transition, events),
        )
    });
    let (product, first) = retained_clients.1.successor(&rt, artifact, &env, product);
    drop(retained_clients);
    verify_retained(cold, &env, 1, &product.process.stderr());
    let retained_clients = rt.block_on(async {
        let client = common::connect(&first.socket, "first-successor", LocalSurface::Desktop).await;
        if cold {
            assert_ne!(client.server_hello().instance_epoch, first_epoch);
        } else {
            assert!(client.server_hello().instance_epoch > first_epoch);
        }
        assert_eq!(provider.chat_requests().len(), 1);
        for command in [
            common::chat("refused-archived-send", "Do not start archived work."),
            Command::Conversation(ConversationCommand::ContinueChat(ContinueChat {
                project: ProjectId::new("p").unwrap(),
                thread: ThreadId::new("restart-thread").unwrap(),
                composer_role: Default::default(),
                model_preference: None,
            })),
        ] {
            let refused = client.command(command).await.unwrap_err();
            assert!(
                refused
                    .to_string()
                    .contains("retained conversation is archived"),
                "{refused:?}"
            );
        }
        // No intervening Send, Continue, release or unarchive may make this pass.
        let cli = restart(cold, &first.socket, "archive-second-restart").await;
        (client, cli)
    });
    let (product, second) = retained_clients.1.successor(&rt, artifact, &env, product);
    let second_epoch = retained_clients.0.server_hello().instance_epoch;
    drop(retained_clients);
    verify_retained(cold, &env, 2, &product.process.stderr());
    if !cold {
        assert_eq!(
            pid,
            product.pid(),
            "both successors exec in the original process"
        );
    }
    let third_clients = rt.block_on(async {
        let client =
            common::connect(&second.socket, "second-successor", LocalSurface::Desktop).await;
        if cold {
            assert_ne!(client.server_hello().instance_epoch, second_epoch);
        } else {
            assert!(client.server_hello().instance_epoch > second_epoch);
        }
        assert_eq!(provider.chat_requests().len(), 1);
        archive(&client, false).await;
        // Binding-only unarchive must make the passive root a valid recipe
        // before the command replies, without an explicit Send or Continue.
        let cli = restart(cold, &second.socket, "unarchived-idle-restart").await;
        assert_eq!(provider.chat_requests().len(), 1);
        (client, cli)
    });
    let (product, third) = third_clients.1.successor(&rt, artifact, &env, product);
    let third_epoch = third_clients.0.server_hello().instance_epoch;
    drop(third_clients);
    rt.block_on(async {
        let client = common::connect(&third.socket, "third-successor", LocalSurface::Desktop).await;
        if cold {
            assert_ne!(client.server_hello().instance_epoch, third_epoch);
        } else {
            assert!(client.server_hello().instance_epoch > third_epoch);
        }
        assert_eq!(provider.chat_requests().len(), 1);
        for (id, input, gate, arrivals) in [
            (
                "after",
                "Continue this same conversation.",
                &after_gate,
                &after_arrivals,
            ),
            (
                "again",
                "Confirm the same history.",
                &next_gate,
                &next_arrivals,
            ),
        ] {
            let reply = client.command(common::chat(id, input)).await.unwrap();
            assert_eq!(reply.run_id.as_ref(), Some(&run), "{reply:?}");
            common::finish_turn(&client, run.as_str(), gate, arrivals).await;
        }
    });
    let (report, footprint) = product.stop_on_exit_event();
    assert!(report.success(), "{:?}\n{}", report.status, report.stderr);
    let requests = provider.chat_requests();
    assert_eq!(requests.len(), 3);
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0].body, &pair[1].body).unwrap();
    }
    let db = read_db(&env);
    let usage = db.usage_requests_for_runs(&[run.to_string()]).unwrap();
    assert_eq!(usage.len(), 3, "{usage:?}");
    assert_eq!(usage[0].record.cache_read_tokens, 0);
    assert!(
        usage[1].record.cache_read_tokens > 0 && usage[2].record.cache_read_tokens > 0,
        "{usage:?}"
    );
    assert!(!db.has_pending_adopted_restart().unwrap());
    drop(db);
    drop(env);
    assert!(footprint.remains().is_empty());
}

/// A retained wait of a thread reserved for a GitHub intake takes no explicit input, and takes it
/// again once `[github]` no longer names the thread.
#[test]
fn explicit_send_or_continue_to_designated_retained_wait_is_refused_before_publish() {
    let artifact = ProductArtifact::require();
    let env = IsolatedEnv::new();
    let (gate, arrivals) = ResponseGate::new();
    let provider = MockProvider::scripted(vec![
        ScriptedResponse::text_stream("before-reservation", "mock-model", ["before-reservation"]),
        ScriptedResponse::text_stream("after-release", "mock-model", ["after-release"])
            .with_gate(gate.clone()),
    ]);
    let _release = common::ReleaseOnDrop(gate.clone());
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let config = env.config_dir().join("config.toml");
    let undesignated = std::fs::read_to_string(&config).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let mut product = ProductLaunch::new(&artifact, &env).start().unwrap();
    let ready = product.wait_ready_event().unwrap();
    let (run, clients) = rt.block_on(async {
        let client =
            common::connect(&ready.socket, "reserved-desktop", LocalSurface::Desktop).await;
        let mut events = events(&client).await;
        let run = client
            .command(common::chat("original", "Remember this conversation."))
            .await
            .unwrap()
            .run_id
            .unwrap();
        common::until_waiting(&client, &mut events, run.as_str()).await;
        archive(&client, true).await;
        let transition = restart(true, &ready.socket, "reserved-restart").await;
        (run, (client, transition, events))
    });
    let (product, successor) = clients.1.successor(&rt, &artifact, &env, product);
    drop(clients);
    verify_retained(true, &env, 1, &product.process.stderr());
    let client = rt.block_on(async {
        let client = common::connect(
            &successor.socket,
            "reserved-successor",
            LocalSurface::Desktop,
        )
        .await;
        archive(&client, false).await;
        std::fs::write(
            &config,
            format!(
                "{undesignated}\n[github.bindings.main]\nintake_thread = \"restart-thread\"\n\
                 project_root = \"/reserved\"\nrepos = [\"owner/name\"]\n"
            ),
        )
        .unwrap();
        for command in [
            common::chat("refused-reserved-send", "Do not deliver this."),
            Command::Conversation(ConversationCommand::ContinueChat(ContinueChat {
                project: ProjectId::new("p").unwrap(),
                thread: ThreadId::new("restart-thread").unwrap(),
                composer_role: Default::default(),
                model_preference: None,
            })),
        ] {
            let refused = client.command(command).await.unwrap_err();
            assert!(
                refused.to_string().contains("reserved for a GitHub intake"),
                "{refused:?}"
            );
        }
        assert_eq!(provider.chat_requests().len(), 1);
        let adopted: i64 = rusqlite::Connection::open(env.config_dir().join("evorch-events.db"))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM host_chat_submissions WHERE submission_id = ?1",
                ["refused-reserved-send"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(adopted, 0);
        std::fs::write(&config, &undesignated).unwrap();
        let reply = client
            .command(common::chat("released", "Continue this same conversation."))
            .await
            .unwrap();
        assert_eq!(reply.run_id.as_ref(), Some(&run), "{reply:?}");
        common::finish_turn(&client, run.as_str(), &gate, &arrivals).await;
        client
    });
    drop(client);
    let (report, _) = product.stop_on_exit_event();
    assert!(report.success(), "{:?}\n{}", report.status, report.stderr);
    let requests = provider.chat_requests();
    assert_eq!(requests.len(), 2);
    assert_append_only(CacheProtocol::OpenAi, &requests[0].body, &requests[1].body).unwrap();
}

pub enum RetainedStop {
    Explicit,
    ColdCarry,
    FailedRetirement,
}

#[test]
fn cold_retained_explicit_stop_retires_without_wake() {
    retained(&ProductArtifact::require(), RetainedStop::Explicit, true);
}
#[test]
fn cold_retained_clean_stop_carries_without_wake() {
    retained(&ProductArtifact::require(), RetainedStop::ColdCarry, true);
}
#[test]
fn cold_failed_retirement_is_rejected_without_wake() {
    retained(
        &ProductArtifact::require(),
        RetainedStop::FailedRetirement,
        true,
    );
}

pub fn stop_retained(artifact: &ProductArtifact, kind: RetainedStop) {
    retained(artifact, kind, false);
}

fn retained(artifact: &ProductArtifact, kind: RetainedStop, cold: bool) {
    let env = IsolatedEnv::new();
    let provider = MockProvider::scripted(vec![ScriptedResponse::text_stream(
        "before-stop",
        "mock-model",
        ["before-stop"],
    )]);
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut product = ProductLaunch::new(artifact, &env).start().unwrap();
    let ready = product.wait_ready_event().unwrap();
    let (run, clients) = rt.block_on(async {
        let client =
            common::connect(&ready.socket, "archive-before-stop", LocalSurface::Desktop).await;
        let mut stream = events(&client).await;
        let run = client
            .command(common::chat("before-stop", "Become idle."))
            .await
            .unwrap()
            .run_id
            .unwrap();
        common::until_waiting(&client, &mut stream, run.as_str()).await;
        archive(&client, true).await;
        let cli = restart(cold, &ready.socket, "archive-restart-before-stop").await;
        (run, (client, stream, cli))
    });
    let (product, after) = clients.2.successor(&rt, artifact, &env, product);
    let first_id = clients.2.seal.as_ref().map(|seal| seal.id.clone());
    drop(clients);
    verify_retained(cold, &env, 1, &product.process.stderr());
    let before_failure = if matches!(kind, RetainedStop::FailedRetirement) {
        let before = read_db(&env).resume_intent(run.as_str()).unwrap().unwrap();
        rusqlite::Connection::open(env.config_dir().join("evorch-events.db"))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_retirement BEFORE UPDATE ON resume_intents
                 WHEN json_extract(NEW.payload, '$.active') = 0
                 BEGIN SELECT RAISE(ABORT, 'fixture refused durable retirement'); END;",
            )
            .unwrap();
        Some(before)
    } else {
        None
    };
    if !matches!(kind, RetainedStop::ColdCarry) {
        rt.block_on(async {
            use workbench_client::ClientError;
            use workbench_protocol::{commands::CommandDisposition, errors::ErrorCode};
            let client = common::connect(
                &after.socket,
                "archive-explicit-stop",
                LocalSurface::Desktop,
            )
            .await;
            let reply = client
                .command(Command::Execution(ExecutionCommand::StopChat(
                    StopChat::root_only(ThreadId::new("restart-thread").unwrap(), run.clone()),
                )))
                .await;
            if let Some(before) = &before_failure {
                assert!(
                    matches!(
                        &reply,
                        Err(ClientError::Server(error)) if error.code == ErrorCode::Internal
                    ),
                    "{reply:?}"
                );
                assert_eq!(
                    read_db(&env).resume_intent(run.as_str()).unwrap().as_ref(),
                    Some(before)
                );
            } else {
                assert_eq!(reply.unwrap().disposition, CommandDisposition::Accepted);
                assert_retired(&env, run.as_str());
                archive(&client, false).await;
                assert_retired(&env, run.as_str());
            }
        });
    }
    if before_failure.is_some() {
        rusqlite::Connection::open(env.config_dir().join("evorch-events.db"))
            .unwrap()
            .execute_batch("DROP TRIGGER refuse_retirement")
            .unwrap();
    }
    let public_seal = if matches!(kind, RetainedStop::ColdCarry) {
        let seal = rt.block_on(super::public_clean_stop::stop_on_socket(
            &after.socket,
            "public-stop-after-planned",
        ));
        super::public_clean_stop::observe_exit(product);
        seal.check_before_boot(&read_db(&env));
        Some(seal)
    } else {
        let (report, _) = product.stop_on_exit_event();
        assert!(report.success(), "{:?}\n{}", report.status, report.stderr);
        None
    };
    if matches!(kind, RetainedStop::Explicit) {
        assert_retired(&env, run.as_str());
    } else {
        let row = read_db(&env).resume_intent(run.as_str()).unwrap().unwrap();
        let intent: runtime::quiesce::ResumeIntent = serde_json::from_str(&row.payload).unwrap();
        assert!(intent.active && intent.stop_reason.is_none());
        let mut cold = ProductLaunch::new(artifact, &env).start().unwrap();
        let cold_ready = cold.wait_ready_event().unwrap();
        if let Some(seal) = &public_seal {
            rt.block_on(async {
                let client = common::connect(
                    &cold_ready.socket,
                    "archive-after-public-stop",
                    LocalSurface::Desktop,
                )
                .await;
                seal.check_adopted(&read_db(&env), client.server_hello().instance_epoch.get());
            });
        }
        let tx = read_db(&env).restart_transactions().unwrap();
        use storage::recovery::restart::{RestartDisposition, RestartPurpose};
        let clean = tx.iter().find(|tx| {
            matches!(tx.metadata.purpose, RestartPurpose::CleanStop)
                && first_id
                    .as_ref()
                    .is_none_or(|id| tx.metadata.restart_id != id.as_str())
        });
        if matches!(kind, RetainedStop::ColdCarry) {
            assert!(
                clean.is_some_and(|tx| tx
                    .components
                    .iter()
                    .any(|component| component.disposition == RestartDisposition::ArchivedWaiting)),
                "{tx:?}"
            );
        } else {
            assert!(clean.is_none(), "{tx:?}");
        }
        let (report, _) = cold.stop_on_exit_event();
        assert!(report.success(), "{:?}\n{}", report.status, report.stderr);
    }
    assert_eq!(
        provider.chat_requests().len(),
        1,
        "no wake from Stop or passive recovery"
    );
}

fn assert_retired(env: &IsolatedEnv, run: &str) {
    let row = read_db(env).resume_intent(run).unwrap().unwrap();
    let intent: runtime::quiesce::ResumeIntent = serde_json::from_str(&row.payload).unwrap();
    assert!(!intent.active);
    assert_eq!(
        intent.stop_reason,
        Some(runtime::quiesce::StopReason::OperatorStopped)
    );
}
