//! Same sealed product on both sides of an explicit Stop. Keep the old cursor
//! and compare it with a cursor obtained from the cold successor.
use super::{
    product_exec::{
        artifact::ProductArtifact, env::IsolatedEnv, launch::KEY_ENV, observe, wire::MockProvider,
    },
    public_clean_stop::{boot, observe_exit, stop_on_socket_with},
    public_restart_product::*,
};
use mock_openai::{ResponseGate, ScriptedResponse};
use workbench_protocol::{
    events::{ResyncReason, Subscribe, SubscriptionScope, UiEvent},
    handshake::LocalSurface,
    namespaces::ProjectionEvent,
};

#[test]
fn cold_same_build_preserves_chat_and_settings() {
    drive(Cut::Waiting)
}

#[test]
fn cold_stop_during_a_turn_keeps_the_reply_and_prefix() {
    drive(Cut::InFlight)
}

#[test]
fn cold_boot_restores_a_dropped_follow_up() {
    drive(Cut::Dropped)
}

#[test]
fn cold_boot_does_not_publish_a_sealed_chat_without_its_current_binding() {
    drive(Cut::MissingRoot)
}

enum Cut {
    MissingRoot,
    Waiting,
    InFlight,
    Dropped,
}

fn drive(cut: Cut) {
    let artifact = ProductArtifact::require();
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

    let db =
        || storage::Database::open_read_only(&env.config_dir().join("evorch-events.db")).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (product, before) = boot(&artifact, &env);
    let subscribe = |after| Subscribe {
        scope: SubscriptionScope::All,
        after,
    };
    let (run, old, seal) = runtime.block_on(async {
        let desktop = connect(&before.socket, "before-cold", LocalSurface::Desktop).await;
        let mut events = desktop.subscribe(subscribe(None)).await.unwrap();
        let old = events.started().high_water;
        assert_eq!(old.core_epoch, desktop.server_hello().instance_epoch);
        let run = desktop
            .command(chat("first", "start the work"))
            .await
            .unwrap()
            .run_id
            .unwrap()
            .to_string();
        match cut {
            Cut::Waiting | Cut::MissingRoot => finish_turn(&desktop, &run, &gate, &arrivals).await,
            Cut::InFlight => arrivals.recv().unwrap(),
            Cut::Dropped => {
                arrivals.recv().unwrap();
                drop_follow_up(&before.socket, &desktop, &mut events, &run).await;
            }
        }
        let seal = stop_on_socket_with(&before.socket, "cold-turn-stop", || gate.release())
            .await
            .unwrap();
        (run, old, seal)
    });
    observe_exit(product);
    seal.check_before_boot(&db());
    if !matches!(cut, Cut::Dropped) {
        let tx = db().restart_transaction(seal.id.as_str()).unwrap().unwrap();
        assert_eq!(tx.expected.len(), 1);
        assert_eq!(tx.expected[0].run_id, run);
        assert!(tx.expected[0].snapshot.is_some());
    }
    if matches!(cut, Cut::MissingRoot) {
        // Remove only the current binding from the stopped fixture. A valid
        // capture and its saved recipe alone must not authorize routing.
        let conn = rusqlite::Connection::open(env.config_dir().join("evorch-events.db")).unwrap();
        let removed = conn.execute(
            "UPDATE threads SET root_run_id=NULL WHERE thread_id='restart-thread' AND root_run_id=?1",
            [&run],
        ).unwrap();
        assert_eq!(removed, 1);
        db().validate_restart_capture_digest(seal.id.as_str())
            .unwrap();
    }
    let (product, after) = boot(&artifact, &env);
    assert_eq!(before.socket, after.socket);
    let pid = product.pid();
    assert!(observe::same_file(
        std::path::Path::new(&format!("/proc/{pid}/exe")),
        &artifact.path
    ));
    assert!(!observe::descendants(pid).into_iter().any(|p| {
        p.exe
            .as_deref()
            .is_some_and(|exe| observe::same_file(exe, &artifact.path))
    }));
    let config = core_instance::ConfigIdentity::new(&env.config_dir()).unwrap();
    assert!(
        !core_instance::LaunchGuard::acquire(&config)
            .unwrap()
            .lifetime_available()
            .unwrap()
    );
    runtime.block_on(async {
        let desktop = connect(&after.socket, "after-cold", LocalSurface::Desktop).await;
        let epoch = desktop.server_hello().instance_epoch;
        assert_ne!(old.core_epoch, epoch);
        assert_eq!(config.read_record().unwrap().unwrap().epoch, epoch.0);
        seal.check_adopted(&db(), epoch.0);
        let mut events = desktop.subscribe(subscribe(None)).await.unwrap();
        let fresh = events.started().high_water;
        assert_eq!(fresh.core_epoch, epoch);
        let replay = desktop.subscribe(subscribe(Some(fresh))).await.unwrap();
        assert!(replay.started().snapshot_id.is_none());
        let mut stale = desktop.subscribe(subscribe(Some(old))).await.unwrap();
        assert!(stale.started().snapshot_id.is_some());
        assert_eq!(
            stale.next().await.unwrap().event,
            UiEvent::Projection(ProjectionEvent::ResyncRequired {
                reason: ResyncReason::EpochChanged
            })
        );
        if matches!(cut, Cut::MissingRoot) {
            check_unpublished(&desktop, &run).await;
            let claims = db().recovery_claims().unwrap();
            assert!(
                claims
                    .iter()
                    .all(|claim| claim.state != storage::recovery::RecoveryClaimState::Activated)
            );
            return;
        }
        if matches!(cut, Cut::Dropped) {
            super::check_dropped(observe_queued(&desktop).await);
            return;
        }
        if !waiting_in_snapshot(&events, &run) {
            until_waiting(&desktop, &mut events, &run).await;
        }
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
        }
    });
    let (report, footprint) = product.stop();
    assert!(report.success(), "{}", report.stderr);
    assert!(report.orphans.is_empty());
    let requests: Vec<_> = provider
        .chat_requests()
        .into_iter()
        .map(|r| r.body)
        .collect();
    if matches!(cut, Cut::Dropped | Cut::MissingRoot) {
        assert_eq!(requests.len(), 1);
    } else {
        assert_eq!(provider.remaining_scripts(), 0);
        super::check_requests(&requests);
        for request in &requests[1..] {
            let replies = super::messages(request)
                .iter()
                .filter(|m| m["role"] == "assistant" && m["content"] == "first");
            assert_eq!(replies.count(), 1, "the first reply must survive once");
        }
        check_turn_usage(&env, &run);
    }

    drop(env);
    assert!(footprint.remains().is_empty());
}

async fn check_unpublished(desktop: &workbench_client::WorkbenchClient, run: &str) {
    use workbench_protocol::{
        commands::{Command, WithdrawFollowUp},
        ids::{RunId, SubmissionId, ThreadId},
        namespaces::conversation::ConversationCommand,
    };
    let probe = WithdrawFollowUp {
        thread: ThreadId::new("restart-thread").unwrap(),
        run: RunId::new(run).unwrap(),
        submission_id: SubmissionId::new("never-submitted").unwrap(),
    };
    let error = desktop
        .command(Command::Conversation(
            ConversationCommand::WithdrawFollowUp(probe),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(error, workbench_client::ClientError::Server(ref error)
            if error.message == "the run is not the active conversation root of this thread"),
        "{error:?}"
    );
}
