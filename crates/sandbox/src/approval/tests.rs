use super::*;
use event_bus::{Event, EventKind, ToolEvent};
use std::future::{Future, poll_fn};
use std::task::Poll;

fn request<'a>(run: &'a str, call: &'a str) -> ApprovalRequest<'a> {
    ApprovalRequest {
        kind: ApprovalWaitKind::Prepared,
        run_id: run,
        thread_id: Some("thread-1"),
        tool_name: "shell",
        call_id: call,
        input: Some(serde_json::json!({"command":"echo hello"})),
    }
}
fn register(registry: &Arc<ApprovalRegistry>) -> PendingApproval {
    registry
        .register(request("run-1", "same-call"), Duration::from_secs(60))
        .unwrap()
}
fn decide(
    registry: &ApprovalRegistry,
    id: &ApprovalId,
    decision: ApprovalDecision,
) -> Result<ApprovalSnapshot, ApprovalError> {
    registry.resolve(id, 1, decision, ApprovalProvenance::DESKTOP)
}

fn outcome_for(decision: ApprovalDecision) -> ApprovalOutcome {
    match decision {
        ApprovalDecision::Approve => ApprovalOutcome::Approved,
        ApprovalDecision::Deny => ApprovalOutcome::Denied,
    }
}

#[tokio::test]
async fn shutdown_approval_wait_kinds_are_covered() {
    use ApprovalWaitKind::*;

    for kind in [
        Prepared,
        NetworkScope,
        McpScope,
        ShellStart,
        ShellStdinOrClose,
        FileOperation,
        ExecutorBody,
        Retry,
        EvalStart,
        EvalApplyConfig,
    ] {
        let bus = Arc::new(EventBus::new(16));
        let registry = ApprovalRegistry::for_bus(&bus);
        let gate = ApprovalGate::new(bus.clone(), Duration::from_secs(60));
        let owner = Arc::new(ApprovalOwner::default());
        registry.bind_run("run-1", None, &owner);
        let mut notifications = bus.subscribe();
        let mut changes = registry.subscribe();
        let request = || ApprovalRequest {
            kind,
            ..request("run-1", "call")
        };

        let registered = registry
            .register(request(), Duration::from_secs(60))
            .unwrap();
        let old_id = registered.id().clone();
        assert_eq!(changes.recv().await.unwrap().state, ApprovalState::Pending);
        let _ = notifications.recv().await.unwrap();
        let fence = registry.fence_for_shutdown();
        assert!(fence.belongs_to(&gate.registry()));
        let ended = changes.recv().await.unwrap();
        assert_eq!(ended.id, old_id);
        assert_eq!(ended.revision, 2);
        assert_eq!(ended.state, ApprovalState::Shutdown);
        assert_eq!(ended.decided_by, None);
        assert_eq!(
            decide(&registry, &old_id, ApprovalDecision::Approve).unwrap_err(),
            ApprovalError::Shutdown
        );

        // The registered waiter and the late caller both get the typed result;
        // only the former ever had a token or a pending notification.
        for outcome in [registered.wait().await, gate.request_for(request()).await] {
            let ApprovalOutcome::Shutdown(proof) = outcome else {
                panic!("expected shutdown: {kind:?}");
            };
            assert_eq!(proof.kind(), kind);
            assert!(proof.belongs_to(&registry, &owner, "run-1", "call"));
            assert!(!proof.belongs_to(&registry, &owner, "run-1", "other-call"));
        }
        assert!(registry.fence_for_shutdown().belongs_to(&registry));
        assert!(registry.list_pending(None, PAGE_MAX).is_empty());
        assert!(changes.try_recv().is_err());
        assert!(notifications.drain_pending_snapshot().is_empty());

        // A new core requires a fresh request and a new decision, even for the
        // same call ID. The old token and old fence are not its authority.
        let next_bus = Arc::new(EventBus::new(16));
        let next = ApprovalRegistry::for_bus(&next_bus);
        assert!(!fence.belongs_to(&next));
        assert_eq!(
            decide(&next, &old_id, ApprovalDecision::Approve).unwrap_err(),
            ApprovalError::WrongEpoch
        );
        let fresh = next.register(request(), Duration::from_secs(60)).unwrap();
        assert_ne!(fresh.id(), &old_id);
        assert_eq!(next.get(fresh.id()).unwrap().state, ApprovalState::Pending);
        decide(&next, fresh.id(), ApprovalDecision::Approve).unwrap();
        assert_eq!(fresh.wait().await, ApprovalOutcome::Approved);
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_preserves_prior_human_decisions_expiry_and_owner_stop() {
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    let owner = Arc::new(ApprovalOwner::default());
    registry.bind_run("stopped", None, &owner);
    let stopped = registry
        .register(request("stopped", "call"), Duration::from_secs(120))
        .unwrap();
    let expires_now = register(&registry);
    let approved = register(&registry);
    let denied = register(&registry);
    decide(&registry, approved.id(), ApprovalDecision::Approve).unwrap();
    decide(&registry, denied.id(), ApprovalDecision::Deny).unwrap();
    owner.close();
    tokio::time::advance(Duration::from_secs(60)).await;
    let _ = registry.fence_for_shutdown();
    assert_eq!(stopped.wait().await, ApprovalOutcome::Cancelled);
    assert_eq!(expires_now.wait().await, ApprovalOutcome::TimedOut);
    assert_eq!(approved.wait().await, ApprovalOutcome::Approved);
    assert_eq!(denied.wait().await, ApprovalOutcome::Denied);
}

#[tokio::test]
async fn decision_before_wait_is_retained_and_only_first_decision_wins() {
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    assert!(Arc::ptr_eq(&registry, &ApprovalRegistry::for_bus(&bus)));
    for decision in [ApprovalDecision::Approve, ApprovalDecision::Deny] {
        let pending = register(&registry);
        let snapshot = decide(&registry, &pending.id, decision).unwrap();
        assert_eq!(snapshot.revision, 2);
        assert_eq!(snapshot.decided_by, Some(ApprovalProvenance::DESKTOP));
        assert_eq!(
            decide(&registry, &pending.id, decision).unwrap_err(),
            ApprovalError::AlreadyDecided(snapshot.state)
        );
        assert_eq!(pending.wait().await, outcome_for(decision));
    }
    assert!(registry.list_pending(None, PAGE_MAX).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_decisions_have_exactly_one_winner() {
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    let pending = register(&registry);
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut tasks = tokio::task::JoinSet::new();
    for decision in [ApprovalDecision::Approve, ApprovalDecision::Deny] {
        let (registry, id, barrier) = (registry.clone(), pending.id.clone(), barrier.clone());
        tasks.spawn(async move {
            barrier.wait().await;
            decide(&registry, &id, decision).map(|snapshot| (snapshot, decision))
        });
    }
    let mut winners = Vec::new();
    while let Some(result) = tasks.join_next().await {
        match result.unwrap() {
            Ok((s, decision)) => winners.push((s.state, outcome_for(decision))),
            Err(e) => assert!(matches!(e, ApprovalError::AlreadyDecided(_))),
        }
    }
    assert_eq!(winners.len(), 1);
    assert_eq!(pending.wait().await, winners.pop().unwrap().1);
}

#[tokio::test(start_paused = true)]
async fn deadline_is_inclusive_and_checked_by_cas_not_waiter_scheduling() {
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    let pending = register(&registry);
    tokio::time::advance(Duration::from_secs(60)).await;
    assert_eq!(
        decide(&registry, &pending.id, ApprovalDecision::Approve).unwrap_err(),
        ApprovalError::Expired
    );
    assert_eq!(pending.wait().await, ApprovalOutcome::TimedOut);
    // A decision immediately before the boundary wins even if wait starts later.
    let pending = register(&registry);
    tokio::time::advance(Duration::from_secs(59)).await;
    decide(&registry, &pending.id, ApprovalDecision::Approve).unwrap();
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(pending.wait().await, ApprovalOutcome::Approved);
}

#[tokio::test(start_paused = true)]
async fn gate_timeout_uses_virtual_time() {
    let bus = Arc::new(EventBus::new(16));
    let gate = ApprovalGate::new(bus.clone(), Duration::from_secs(60));
    let mut events = bus.subscribe();
    let task = tokio::spawn(async move { gate.request_for(request("unbound", "call")).await });
    events.recv().await.unwrap();
    tokio::time::advance(Duration::from_secs(60)).await;
    assert_eq!(task.await.unwrap(), ApprovalOutcome::TimedOut);
    assert!(
        ApprovalRegistry::for_bus(&bus)
            .list_pending(None, 10)
            .is_empty()
    );
}

#[tokio::test]
async fn owner_close_drop_and_rebind_fail_closed() {
    let bus = Arc::new(EventBus::new(32));
    let registry = ApprovalRegistry::for_bus(&bus);
    for drop_owner in [false, true] {
        let owner = Arc::new(ApprovalOwner::default());
        registry.bind_run("run-1", Some("canonical-thread".into()), &owner);
        let pending = register(&registry);
        let id = pending.id.clone();
        assert_eq!(
            registry.get(&id).unwrap().thread_id.as_deref(),
            Some("canonical-thread")
        );
        if !drop_owner {
            owner.close();
        }
        drop(owner);
        assert_eq!(
            decide(&registry, &id, ApprovalDecision::Approve).unwrap_err(),
            ApprovalError::Cancelled
        );
        assert_eq!(pending.wait().await, ApprovalOutcome::Cancelled);
        assert_eq!(register(&registry).wait().await, ApprovalOutcome::Cancelled);
    }
    let owner = Arc::new(ApprovalOwner::default());
    registry.bind_run("run-1", None, &owner);
    let old = register(&registry);
    let old_attempt = registry.get(old.id()).unwrap().execution_attempt;
    let resumed_owner = Arc::new(ApprovalOwner::default());
    registry.bind_run("run-1", None, &resumed_owner);
    let resumed = register(&registry);
    assert_ne!(
        registry.get(resumed.id()).unwrap().execution_attempt,
        old_attempt
    );
    assert_ne!(old.id(), resumed.id());
    assert_eq!(old.wait().await, ApprovalOutcome::Cancelled);
    decide(&registry, resumed.id(), ApprovalDecision::Approve).unwrap();
    assert_eq!(resumed.wait().await, ApprovalOutcome::Approved);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_cancellation_racing_a_decision_has_one_terminal_result() {
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    let owner = Arc::new(ApprovalOwner::default());
    registry.bind_run("run-1", None, &owner);
    let pending = register(&registry);
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let (other, other_barrier) = (owner.clone(), barrier.clone());
    let closer = tokio::spawn(async move {
        other_barrier.wait().await;
        other.close();
    });
    barrier.wait().await;
    let result = decide(&registry, &pending.id, ApprovalDecision::Approve);
    closer.await.unwrap();
    let state = pending.wait().await;
    match result {
        Ok(s) => {
            assert_eq!(s.state, ApprovalState::Approved);
            assert_eq!(state, ApprovalOutcome::Approved);
        }
        Err(e) => {
            assert_eq!(e, ApprovalError::Cancelled);
            assert_eq!(state, ApprovalOutcome::Cancelled);
        }
    }
    assert!(registry.list_pending(None, 1).is_empty());
}

#[tokio::test]
async fn future_drop_cleans_up_without_detached_tasks() {
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    let gate = ApprovalGate::new(bus.clone(), Duration::from_secs(60));
    let mut future = Box::pin(gate.request_for(request("run-1", "call")));
    poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    let snapshot = registry.list_pending(None, 1).pop().unwrap();
    drop(future);
    assert_eq!(
        decide(&registry, &snapshot.id, ApprovalDecision::Approve).unwrap_err(),
        ApprovalError::Cancelled
    );
    assert!(registry.list_pending(None, 1).is_empty());
}

#[tokio::test]
async fn forged_resolution_and_replayed_request_cannot_authorize_or_resurrect() {
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    let mut events = bus.subscribe();
    let pending = register(&registry);
    let event = events.recv().await.unwrap();
    assert!(
        matches!(&event.kind, EventKind::Tool(ToolEvent::ApprovalRequested { call_id, .. }) if call_id == &pending.id.value)
    );
    bus.emit(Event::new(ToolEvent::ApprovalResolved {
        correlation: None,
        call_id: pending.id.value.clone(),
        approved: true,
    }));
    assert_eq!(
        registry.get(&pending.id).unwrap().state,
        ApprovalState::Pending
    );
    let id = pending.id.clone();
    drop(pending);
    bus.emit(event);
    let newer = register(&registry);
    assert_ne!(newer.id, id);
    assert_eq!(
        decide(&registry, &id, ApprovalDecision::Approve).unwrap_err(),
        ApprovalError::Cancelled
    );
    assert_eq!(registry.list_pending(None, 10).len(), 1);
    decide(&registry, &newer.id, ApprovalDecision::Deny).unwrap();
    assert_eq!(newer.wait().await, ApprovalOutcome::Denied);
}

#[tokio::test]
async fn revision_epoch_and_restart_are_distinct_from_terminal_errors() {
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    let pending = register(&registry);
    assert_eq!(
        registry
            .resolve(
                &pending.id,
                9,
                ApprovalDecision::Approve,
                ApprovalProvenance::DESKTOP
            )
            .unwrap_err(),
        ApprovalError::RevisionMismatch { current: 1 }
    );
    let other_bus = Arc::new(EventBus::new(16));
    let restarted = ApprovalRegistry::for_bus(&other_bus);
    assert_eq!(
        decide(&restarted, &pending.id, ApprovalDecision::Approve).unwrap_err(),
        ApprovalError::WrongEpoch
    );
    assert!(restarted.list_pending(None, 10).is_empty());
    let new = register(&restarted);
    assert_ne!(new.id.value, pending.id.value);
}

#[tokio::test]
async fn paged_snapshots_and_change_stream_preserve_bounded_metadata_and_provenance() {
    let bus = Arc::new(EventBus::new(512));
    let registry = ApprovalRegistry::for_bus(&bus);
    let mut changes = registry.subscribe();
    let pending = registry
        .register(
            ApprovalRequest {
                input: Some(serde_json::json!({"command":"あ".repeat(SUMMARY_MAX_BYTES)})),
                ..request("run-1", "call")
            },
            Duration::from_secs(60),
        )
        .unwrap();
    let first = changes.recv().await.unwrap();
    assert!(first.summary.len() <= SUMMARY_MAX_BYTES);
    assert_eq!(first.id, pending.id);
    assert_eq!(first.state, ApprovalState::Pending);
    let another = register(&registry);
    let page = registry.list_pending(None, 1);
    assert_eq!(page.len(), 1);
    assert_eq!(
        registry.list_pending(Some(page[0].attempt), 1)[0].id,
        another.id
    );
    assert!(registry.list_pending(None, 0).is_empty());
    let provenance = ApprovalProvenance {
        actor: ApprovalActor::Human,
        surface: ApprovalSurface::Web,
    };
    registry
        .resolve(&pending.id, 1, ApprovalDecision::Approve, provenance)
        .unwrap();
    let _next_pending = changes.recv().await.unwrap();
    let terminal = changes.recv().await.unwrap();
    assert_eq!(terminal.revision, 2);
    assert_eq!(terminal.decided_by, Some(provenance));
    assert_eq!(pending.wait().await, ApprovalOutcome::Approved);
}

#[tokio::test(start_paused = true)]
async fn expiry_and_cancellation_compete_without_reopening_terminal_rows() {
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    let owner = Arc::new(ApprovalOwner::default());
    registry.bind_run("run-1", None, &owner);
    let pending = register(&registry);
    tokio::time::advance(Duration::from_secs(60)).await;
    owner.close();
    assert_eq!(
        decide(&registry, &pending.id, ApprovalDecision::Approve).unwrap_err(),
        ApprovalError::Expired
    );
    assert_eq!(pending.wait().await, ApprovalOutcome::TimedOut);
    let owner = Arc::new(ApprovalOwner::default());
    registry.bind_run("run-1", None, &owner);
    let pending = register(&registry);
    owner.close();
    tokio::time::advance(Duration::from_secs(60)).await;
    assert_eq!(
        decide(&registry, &pending.id, ApprovalDecision::Approve).unwrap_err(),
        ApprovalError::Cancelled
    );
    assert_eq!(pending.wait().await, ApprovalOutcome::Cancelled);
}

#[tokio::test]
async fn page_cap_id_bounds_and_evicted_tombstones_remain_fail_closed() {
    let bus = Arc::new(EventBus::new(512));
    let registry = ApprovalRegistry::for_bus(&bus);
    let first = register(&registry);
    let evicted = first.id.clone();
    drop(first);
    for _ in 0..1024 {
        drop(register(&registry));
    }
    assert!(registry.get(&evicted).is_none());
    assert_eq!(
        decide(&registry, &evicted, ApprovalDecision::Approve).unwrap_err(),
        ApprovalError::Unknown
    );
    let handles: Vec<_> = (0..101).map(|_| register(&registry)).collect();
    assert_eq!(registry.list_pending(None, usize::MAX).len(), PAGE_MAX);
    let run = "あ".repeat(100);
    let call = "\n:".repeat(100);
    let pending = registry
        .register(request(&run, &call), Duration::from_secs(60))
        .unwrap();
    assert!(pending.id.value.len() <= 128);
    assert!(!pending.id.value.chars().any(char::is_control));
    assert_eq!(registry.get(&pending.id).unwrap().call_id, call);
    drop(handles);
}

#[tokio::test]
async fn complete_input_is_available_and_oversize_confirmation_fails_closed() {
    let bus = Arc::new(EventBus::new(32));
    let registry = ApprovalRegistry::for_bus(&bus);
    let mut events = bus.subscribe();
    // JSON quotes count toward the inclusive serialized byte limit.
    for bytes in [
        SUMMARY_MAX_BYTES + 100,
        FULL_INPUT_MAX_BYTES,
        FULL_INPUT_MAX_BYTES + 1,
    ] {
        let input = serde_json::Value::String("x".repeat(bytes - 2));
        let pending = registry
            .register(
                ApprovalRequest {
                    input: Some(input.clone()),
                    ..request("run-1", "call")
                },
                Duration::from_secs(60),
            )
            .unwrap();
        let snapshot = registry.get(&pending.id).unwrap();
        assert_eq!(snapshot.input_bytes, bytes);
        assert!(snapshot.summary.len() <= SUMMARY_MAX_BYTES);
        if bytes > FULL_INPUT_MAX_BYTES {
            assert_eq!(snapshot.state, ApprovalState::Cancelled);
            assert!(
                matches!(registry.full_input(&pending.id, 1), Err(ApprovalError::InputTooLarge { bytes: actual }) if actual == bytes)
            );
            assert!(
                matches!(decide(&registry, &pending.id, ApprovalDecision::Approve), Err(ApprovalError::InputTooLarge { bytes: actual }) if actual == bytes)
            );
            assert_eq!(pending.wait().await, ApprovalOutcome::Cancelled);
            assert!(registry.list_pending(None, 100).is_empty());
            let notification = events.recv().await.unwrap();
            assert!(matches!(
                notification.kind,
                EventKind::Tool(ToolEvent::ApprovalResolved {
                    approved: false,
                    ..
                })
            ));
        } else {
            let complete = registry.full_input(&pending.id, 1).unwrap().unwrap();
            assert_eq!(complete.as_ref(), &input);
            let retained = Arc::downgrade(&complete);
            drop(complete);
            assert!(matches!(
                registry.full_input(&pending.id, 2),
                Err(ApprovalError::RevisionMismatch { current: 1 })
            ));
            let notification = events.recv().await.unwrap();
            assert!(
                matches!(notification.kind, EventKind::Tool(ToolEvent::ApprovalRequested { input: Some(actual), .. }) if actual == input)
            );
            decide(&registry, &pending.id, ApprovalDecision::Deny).unwrap();
            assert!(matches!(
                registry.full_input(&pending.id, 1),
                Err(ApprovalError::AlreadyDecided(ApprovalState::Denied))
            ));
            assert_eq!(pending.wait().await, ApprovalOutcome::Denied);
            let _terminal = events.recv().await.unwrap();
            // Terminal tombstones do not keep the large argument allocation.
            assert!(retained.upgrade().is_none());
        }
    }
}

fn discord_confirmation<'a>(call: &'a str) -> DiscordReplyConfirmation<'a> {
    DiscordReplyConfirmation {
        run_id: "run-1",
        thread_id: Some("thread-1"),
        call_id: call,
        input: serde_json::json!({
            "destination": "guild 100 / channel 200",
            "text": "REPLY-TEXT-MARKER",
        }),
        summary: "Discord reply to message 900".into(),
    }
}

#[tokio::test]
async fn a_discord_reply_is_decided_only_by_the_verified_human_ingress() {
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    let pending = registry
        .register_discord_reply(discord_confirmation("call"), Duration::from_secs(60))
        .unwrap();
    let id = pending.id().clone();
    for refused in [
        // The generic ingress, with a human or an agent label on it.
        registry.resolve(
            &id,
            1,
            ApprovalDecision::Approve,
            ApprovalProvenance::DESKTOP,
        ),
        registry.resolve(
            &id,
            1,
            ApprovalDecision::Approve,
            ApprovalProvenance {
                actor: ApprovalActor::Agent,
                surface: ApprovalSurface::None,
            },
        ),
        // The legacy token bridge.
        registry.resolve_presented(&id.value, true, ApprovalProvenance::CLI),
        // The verified ingress, but not as a human or not from a surface.
        registry.resolve_verified(
            &id,
            1,
            ApprovalDecision::Approve,
            ApprovalProvenance {
                actor: ApprovalActor::Agent,
                surface: ApprovalSurface::Desktop,
            },
        ),
        registry.resolve_verified(
            &id,
            1,
            ApprovalDecision::Approve,
            ApprovalProvenance {
                actor: ApprovalActor::Human,
                surface: ApprovalSurface::None,
            },
        ),
    ] {
        assert_eq!(refused.unwrap_err(), ApprovalError::VerifiedIngressRequired);
    }
    assert_eq!(registry.get(&id).unwrap().state, ApprovalState::Pending);
    assert_eq!(
        registry
            .resolve_verified(
                &id,
                2,
                ApprovalDecision::Approve,
                ApprovalProvenance::DESKTOP
            )
            .unwrap_err(),
        ApprovalError::RevisionMismatch { current: 1 }
    );
    registry
        .resolve_verified(
            &id,
            1,
            ApprovalDecision::Approve,
            ApprovalProvenance::DESKTOP,
        )
        .unwrap();
    assert_eq!(pending.wait().await, ApprovalOutcome::Approved);
}

#[tokio::test]
async fn a_discord_reply_text_is_in_the_full_input_but_in_no_event_or_list_row() {
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    let mut events = bus.subscribe();
    let pending = registry
        .register_discord_reply(discord_confirmation("call"), Duration::from_secs(60))
        .unwrap();
    let requested = events.recv().await.unwrap();
    let EventKind::Tool(ToolEvent::ApprovalRequested {
        input, tool_name, ..
    }) = requested.kind
    else {
        panic!("expected the approval request");
    };
    assert_eq!(tool_name, "discord_reply");
    assert_eq!(input, None, "stored events carry no reply text");
    let row = registry.list_pending(None, 10).pop().unwrap();
    assert!(!row.summary.contains("REPLY-TEXT-MARKER"));
    assert!(row.input_bytes > 0);
    // Not through the plain read, nor as an agent or without an interface.
    for refused in [
        registry.full_input(pending.id(), row.revision),
        registry.full_input_verified(
            pending.id(),
            row.revision,
            ApprovalProvenance {
                actor: ApprovalActor::Agent,
                surface: ApprovalSurface::Desktop,
            },
        ),
        registry.full_input_verified(
            pending.id(),
            row.revision,
            ApprovalProvenance {
                actor: ApprovalActor::Human,
                surface: ApprovalSurface::None,
            },
        ),
    ] {
        assert_eq!(refused.unwrap_err(), ApprovalError::VerifiedIngressRequired);
    }
    let full = registry
        .full_input_verified(pending.id(), row.revision, ApprovalProvenance::DESKTOP)
        .unwrap()
        .unwrap();
    assert_eq!(full["text"], "REPLY-TEXT-MARKER");
    // The decision event does not carry it either.
    registry
        .resolve_verified(
            pending.id(),
            row.revision,
            ApprovalDecision::Deny,
            ApprovalProvenance::DESKTOP,
        )
        .unwrap();
    let resolved = events.recv().await.unwrap();
    assert!(!format!("{resolved:?}").contains("REPLY-TEXT-MARKER"));
    assert_eq!(pending.wait().await, ApprovalOutcome::Denied);
}

#[tokio::test(start_paused = true)]
async fn only_a_discord_reply_waiting_for_the_owner_leaves_the_core_free_to_exit() {
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    assert!(!registry.has_retaining_pending());
    let discord = registry
        .register_discord_reply(discord_confirmation("discord"), Duration::from_secs(60))
        .unwrap();
    assert!(
        !registry.has_retaining_pending(),
        "a Discord confirmation alone does not keep the core up"
    );
    // An ordinary approval behind it, and in front of it, each retain.
    let ordinary = register(&registry);
    assert!(registry.has_retaining_pending());
    decide(&registry, ordinary.id(), ApprovalDecision::Deny).unwrap();
    assert!(!registry.has_retaining_pending());
    let later = register(&registry);
    assert!(registry.has_retaining_pending());
    drop(later);
    assert!(!registry.has_retaining_pending());
    // A lease holds the core while an effect that follows an approval is under way.
    let lease = registry.retain();
    let second = registry.retain();
    assert!(registry.has_retaining_pending());
    drop(lease);
    assert!(registry.has_retaining_pending());
    drop(second);
    assert!(!registry.has_retaining_pending());
    // An expired ordinary approval no longer retains.
    let expiring = registry
        .register(request("run-1", "short"), Duration::from_secs(1))
        .unwrap();
    assert!(registry.has_retaining_pending());
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(!registry.has_retaining_pending());
    drop(expiring);
    drop(discord);
}

#[tokio::test]
async fn a_discord_reply_ends_with_the_core() {
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    let pending = registry
        .register_discord_reply(discord_confirmation("call"), Duration::from_secs(60))
        .unwrap();
    let id = pending.id().clone();
    registry.fence_for_shutdown();
    assert_eq!(
        registry
            .resolve_verified(
                &id,
                2,
                ApprovalDecision::Approve,
                ApprovalProvenance::DESKTOP
            )
            .unwrap_err(),
        ApprovalError::Shutdown
    );
    let ApprovalOutcome::Shutdown(proof) = pending.wait().await else {
        panic!("expected shutdown");
    };
    assert_eq!(proof.kind(), ApprovalWaitKind::DiscordReply);
    assert!(
        registry
            .register_discord_reply(discord_confirmation("again"), Duration::from_secs(60))
            .is_err()
    );
}

#[tokio::test(start_paused = true)]
async fn an_approval_stays_live_only_until_the_run_stops_or_the_deadline_passes() {
    let approve = |registry: &Arc<ApprovalRegistry>, pending: &PendingApproval| {
        registry
            .resolve_verified(
                pending.id(),
                1,
                ApprovalDecision::Approve,
                ApprovalProvenance::DESKTOP,
            )
            .unwrap();
    };
    let bus = Arc::new(EventBus::new(16));
    let registry = ApprovalRegistry::for_bus(&bus);
    let ask = |owner: &Arc<ApprovalOwner>, call: &str| {
        registry.bind_run("run-1", Some("thread-1".into()), owner);
        registry
            .register_discord_reply(discord_confirmation(call), Duration::from_secs(60))
            .unwrap()
    };

    // Not decided yet, or denied: not live.
    let owner = Arc::new(ApprovalOwner::default());
    let undecided = ask(&owner, "undecided");
    assert!(!registry.approval_still_live(undecided.id()));
    // Approved and nothing since: live.
    approve(&registry, &undecided);
    assert!(registry.approval_still_live(undecided.id()));
    // The run is stopped after the decision.
    owner.close();
    assert!(!registry.approval_still_live(undecided.id()));

    // The deadline passes after the decision.
    let owner = Arc::new(ApprovalOwner::default());
    let timed = ask(&owner, "timed");
    approve(&registry, &timed);
    assert!(registry.approval_still_live(timed.id()));
    tokio::time::advance(Duration::from_secs(61)).await;
    assert!(!registry.approval_still_live(timed.id()));

    // An id this registry never issued.
    let other = ApprovalRegistry::for_bus(&bus);
    assert!(!other.approval_still_live(timed.id()));
}
