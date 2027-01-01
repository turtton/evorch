use super::{fixture::*, result};
use evorch_core::restart::RestartPhase;
use std::{io, os::unix::fs::PermissionsExt, path::PathBuf, sync::atomic::Ordering};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::unix::pipe::{OpenOptions, Receiver, Sender},
};
use workbench_host::admin::AdminFacade;
use workbench_protocol::{
    errors::{ErrorCode, ErrorDetails, RetryAdvice},
    namespaces::lifecycle::{
        AdminOutcome, LifecycleReply,
        restart::{RestartPreAttemptRefusal, RestartRefusalReason, RestartReply},
    },
    wire::Revision,
};
#[path = "../../src/restart/tests/clean_stop_drain/guard_lost.rs"]
mod guard_lost;

pub(super) struct Build {
    started: BufReader<Receiver>,
    release: Sender,
    marker: PathBuf,
}
impl Build {
    fn install(f: &Fixture, output: &str) -> Self {
        let root = f.root();
        let start = root.join("build-start");
        let release = root.join("build-release");
        for fifo in [&start, &release] {
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(fifo)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let script = root.join("resolve");
        let marker = root.join("build-count");
        // argv is explicitly the local test script; the literal metacharacters
        // in its argument only get compared, never interpreted by a shell.
        std::fs::write(&script, format!(
            "#!/bin/sh\nset -eu\n[ \"$1\" = 'literal ; $(exit 99) *' ]\nprintf '1\\n' >> '{marker}'\n( IFS= read -r release < '{release}'; {output} ) &\nprintf '%s %s\\n' \"$$\" \"$!\" > '{start}'\nwait \"$!\"\n",
            marker=marker.display(), release=release.display(), start=start.display(),
        )).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            root.join("config.toml"),
            format!(
                "[core.restart]\ntimeout_secs = 300\n[core.restart.targets.selected]\nargv = [{script:?}, 'literal ; $(exit 99) *']\nresult_suffix = 'target.sh'\nresolve_timeout_secs = 300\n[core.restart.targets.other]\npath = {:?}\n", root.join("target.sh")
            ),
        ).unwrap();
        Self {
            started: BufReader::new(
                OpenOptions::new()
                    .read_write(true)
                    .open_receiver(start)
                    .unwrap(),
            ),
            release: OpenOptions::new()
                .read_write(true)
                .open_sender(release)
                .unwrap(),
            marker,
        }
    }
    pub(super) fn valid(f: &Fixture) -> Self {
        Self::install(f, &format!("printf '%s\\n' '{}'", f.root().display()))
    }
    fn count(&self) -> usize {
        match std::fs::read_to_string(&self.marker) {
            Ok(text) => text.lines().count(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => panic!("{e}"),
        }
    }
    pub(super) async fn started(&mut self) -> Vec<rustix::process::Pid> {
        let mut line = String::new();
        self.started.read_line(&mut line).await.unwrap();
        line.split_whitespace()
            .map(|pid| rustix::process::Pid::from_raw(pid.parse().unwrap()).unwrap())
            .collect()
    }
    pub(super) async fn finish(&mut self) {
        self.release.write_all(b"ok\n").await.unwrap();
    }
}

#[tokio::test]
async fn resolver_waits_for_audit_then_single_flights_without_closing_business() {
    let mut f = Fixture::new().await;
    let mut build = Build::valid(&f);
    let request = f.request("resolve-audited").await;
    let intent = command(request.clone());
    f.leaf
        .inspect(&intent, &f.connection.verified)
        .await
        .unwrap();
    f.leaf.status(&f.connection.verified).unwrap();
    assert_eq!(build.count(), 0);
    let mut unconfirmed = request.clone();
    unconfirmed.confirmed = false;
    assert!(f.submit(command(unconfirmed)).is_err());

    f.port.hold.store(2, Ordering::SeqCst);
    let response = f.submit(intent.clone()).unwrap();
    f.event(2, "resolve-audited").await;
    assert_eq!(build.count(), 0, "Start is not acknowledged");
    f.port.release();
    response.await.unwrap().unwrap();
    build.started().await;
    assert!(f.core.busy(), "idle exit must retain the resolver");

    assert_eq!(f.core.snapshot().phase, RestartPhase::Running);
    let LifecycleReply::Restart(RestartReply::Status(status)) =
        f.leaf.status(&f.connection.verified).unwrap()
    else {
        panic!()
    };
    assert!(
        status.status.restart_id.is_none(),
        "resolving is not a restart phase and has no restart ID"
    );
    let wire = serde_json::to_string(&status).unwrap();
    let resolving = status.resolving.unwrap();
    assert_eq!(resolving.target_id, id("selected"));
    assert_eq!(resolving.operation_id, id("resolve-audited"));
    for private in [f.root().to_str().unwrap(), "target.sh", "literal ;"] {
        assert!(!wire.contains(private), "{wire}");
    }
    assert!(f.host.runtime.learning_gate().is_open());
    assert!(f.host.restart_producers()[1].is_open());
    let _permit = f
        .host
        .host
        .lock()
        .unwrap()
        .service()
        .restart_gate()
        .enter(runtime::quiesce::CommandAccess::NewWork)
        .unwrap();
    drop(_permit);
    let mut join = request.clone();
    join.binding.operation_id = id("resolve-join");
    result(&f, join).await.unwrap();
    result(&f, request.clone()).await.unwrap();
    let mut different_policy = request.clone();
    different_policy.binding.interrupt_on_timeout = true;
    assert_eq!(
        result(&f, different_policy.clone()).await.unwrap_err().code,
        ErrorCode::Conflict,
        "an operation ID cannot be reused with another policy"
    );
    different_policy.binding.operation_id = id("rival-policy");
    let conflict = result(&f, different_policy).await.unwrap_err();
    assert_eq!(
        conflict.details,
        Some(ErrorDetails::RestartRefusal {
            reason: RestartRefusalReason::ConditionsConflict
        })
    );
    assert_eq!(build.count(), 1);
    let mut other = request;
    other.binding.operation_id = id("rival-target");
    other.binding.target_id = id("other");
    assert!(result(&f, other).await.is_err());

    build.finish().await;
    f.finalizer.reached.notified().await;
    assert_eq!(build.count(), 1);
    assert_eq!(f.finalizer.calls.load(Ordering::SeqCst), 1);
    assert!(f.core.snapshot().resolving.is_none());
    {
        let checked = f.finalizer.checked.lock().unwrap();
        let target = checked.as_ref().unwrap();
        assert!(target.before_exec(&f.current).is_ok());
        let file = f.root().join("config.toml");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(
            file,
            text.replace("resolve_timeout_secs = 300", "resolve_timeout_secs = 301"),
        )
        .unwrap();
        assert!(
            target.before_exec(&f.current).is_err(),
            "catalog change rejects exec"
        );
    }
    assert_eq!(build.count(), 1);
    f.shutdown().await;
}

#[tokio::test]
async fn resolver_rechecks_undisposed_binding_invocation_and_catalog_before_admission() {
    for changed in ["graph", "binding", "invocation", "catalog"] {
        let f = Fixture::new().await;
        let mut build = Build::valid(&f);
        let request = f.request(changed).await;
        result(&f, request.clone()).await.unwrap();
        build.started().await;
        let invocation = match changed {
            "graph" => {
                *f.graphs.state.lock().unwrap() = (Revision(2), 1);
                None
            }
            "binding" => {
                f.recipes.1.replace(std::collections::BTreeMap::from([(
                    "new-binding".into(),
                    workbench_host::lane::ThreadBinding {
                        root: runtime::RunId::new(1),
                        project_root: None,
                        goal_project: None,
                    },
                )]));
                None
            }
            "invocation" => Some(
                f.host
                    .host
                    .lock()
                    .unwrap()
                    .service()
                    .restart_gate()
                    .enter_invocation()
                    .unwrap(),
            ),
            "catalog" => {
                let file = f.root().join("config.toml");
                let text = std::fs::read_to_string(&file).unwrap();
                std::fs::write(
                    file,
                    text.replace("resolve_timeout_secs = 300", "resolve_timeout_secs = 301"),
                )
                .unwrap();
                None
            }
            _ => unreachable!(),
        };
        build.finish().await;
        f.service.wait_operation_inactive(changed).await;
        assert_eq!(
            result(&f, request).await.unwrap().into_receipt().outcome,
            AdminOutcome::Conflict,
            "{changed}"
        );
        drop(invocation);
        f.assert_running_untouched();
        assert_eq!(build.count(), 1);
        f.shutdown().await;
    }
}

#[tokio::test]
async fn resolver_refusal_is_retained_for_accepted_joins_without_an_attempt_or_second_spawn() {
    let f = Fixture::new().await;
    let mut invalid = Build::install(
        &f,
        "printf 'secret-build-log\\n' >&2; printf '/one\\n/two\\n'",
    );
    let request = f.request("invalid-output").await;
    result(&f, request.clone()).await.unwrap();
    invalid.started().await;
    let mut joined = request.clone();
    joined.binding.operation_id = id("joined-invalid-output");
    let receipt = result(&f, joined.clone()).await.unwrap().into_receipt();
    assert_eq!(receipt.operation_id, joined.binding.operation_id);
    let live = f.status_for(receipt.operation_id.as_str()).await;
    assert!(live.status.restart_id.is_none());
    assert_eq!(live.resolving.unwrap().operation_id, receipt.operation_id);
    let mut rival = joined.clone();
    rival.binding.operation_id = id("different-policy");
    rival.binding.interrupt_on_timeout = true;
    assert_eq!(
        result(&f, rival).await.unwrap_err().details,
        Some(ErrorDetails::RestartRefusal {
            reason: RestartRefusalReason::ConditionsConflict,
        })
    );
    invalid.finish().await;
    for request in [request, joined] {
        f.service
            .wait_operation_inactive(request.binding.operation_id.as_str())
            .await;
        assert_eq!(
            result(&f, request).await.unwrap().into_receipt().outcome,
            AdminOutcome::Failed,
        );
    }
    for (operation, accepted) in [
        ("invalid-output", true),
        ("joined-invalid-output", true),
        ("different-policy", false),
        ("an-unrelated-operation", false),
    ] {
        let status = f.status_for(operation).await;
        let wire = serde_json::to_string(&status).unwrap();
        for private in [
            "secret-build-log",
            "literal ;",
            "/one",
            "/two",
            f.root().to_str().unwrap(),
        ] {
            assert!(!wire.contains(private), "{wire}");
        }
        assert!(status.status.restart_id.is_none());
        assert!(status.resolving.is_none() && status.diagnostic.is_none());
        assert_eq!(
            status.refusal,
            accepted.then(|| RestartPreAttemptRefusal {
                operation_id: id(operation),
                reason: RestartRefusalReason::ResolutionOutputInvalid,
            })
        );
    }
    f.assert_running_untouched();
    assert_eq!(invalid.count(), 1);
    f.shutdown().await;
}

#[tokio::test]
async fn resolver_target_replacement_does_not_fall_back_or_reexecute() {
    let mut f = Fixture::new().await;
    let mut build = Build::valid(&f);
    let hold = f.host.restart_producers()[1].try_enter().unwrap();
    let request = f.request("replaced-output").await;
    result(&f, request.clone()).await.unwrap();
    build.started().await;
    build.finish().await;
    f.event(3, "replaced-output").await;
    let path = f.root().join("target.sh");
    std::fs::rename(&path, f.root().join("previous.sh")).unwrap();
    std::os::unix::fs::symlink("/bin/sh", path).unwrap();
    drop(hold);
    f.service.wait_operation_inactive("replaced-output").await;
    assert_eq!(
        result(&f, request).await.unwrap().into_receipt().outcome,
        AdminOutcome::Failed
    );
    assert_eq!(f.core.snapshot().phase, RestartPhase::Running);
    assert_eq!(f.finalizer.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        build.count(),
        1,
        "the replaced target was not resolved again"
    );
    f.shutdown().await;
}

#[tokio::test]
async fn resolved_target_with_another_version_fails_once_and_reports_the_refusal() {
    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let captured = Captured::default();
    let writer = captured.clone();
    let _subscriber = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    );
    for protocol in [true, false] {
        captured.0.lock().unwrap().clear();
        let f = Fixture::new().await;
        let mut build = Build::install(&f, &format!("printf '%s\\n' '{}'", f.root().display()));
        if protocol {
            f.describe_target_protocol(16);
        } else {
            f.describe_target_snapshot_format(evorch_core::restart::SNAPSHOT_FORMAT_VERSION + 1);
        }
        let request = f.request("resolved-version").await;
        result(&f, request.clone()).await.unwrap();
        build.started().await;
        build.finish().await;
        f.service.wait_operation_inactive("resolved-version").await;
        let receipt = result(&f, request).await.unwrap().into_receipt();
        assert_eq!(receipt.outcome, AdminOutcome::Failed);
        // What the desktop asks for: a status without an operation id. The
        // refusal is the only place the person is told about it.
        let status = f.status().await;
        assert_eq!(
            status.refusal,
            Some(RestartPreAttemptRefusal {
                operation_id: id("resolved-version"),
                reason: RestartRefusalReason::TargetExecutableChanged,
            })
        );
        assert_eq!(f.core.snapshot().phase, RestartPhase::Running);
        assert_eq!(f.finalizer.calls.load(Ordering::SeqCst), 0);
        f.assert_running_untouched();
        assert_eq!(build.count(), 1, "no fallback or second resolver run");
        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let line = log
            .lines()
            .find(|line| line.contains("restart resolver did not reach preparation"))
            .unwrap_or_else(|| panic!("no diagnostic in {log}"));
        if protocol {
            assert!(
                line.contains(&format!(
                    "reason=Workbench protocol mismatch: running core v{}, restart target v16. A cold restart is required.",
                    workbench_protocol::handshake::ProtocolVersion::CURRENT.0
                )),
                "{line}"
            );
        } else {
            assert!(
                line.contains("reason=target executable or handoff format incompatible"),
                "{line}"
            );
            assert!(!line.contains("cold"), "{line}");
        }
        for leaked in [f.root().to_str().unwrap(), "target.sh", "literal ;"] {
            assert!(!line.contains(leaked), "{line}");
        }
        f.shutdown().await;
    }
}

#[tokio::test]
async fn resolver_joiners_read_back_the_owner_failure_after_promotion_without_another_spawn() {
    let mut f = Fixture::new().await;
    let mut build = Build::valid(&f);
    let hold = f.host.restart_producers()[1].try_enter().unwrap();
    let request = f.request("resolve-owner").await;
    result(&f, request.clone()).await.unwrap();
    build.started().await;
    let mut early_join = request.clone();
    early_join.binding.operation_id = id("resolve-early");
    result(&f, early_join.clone()).await.unwrap();
    build.finish().await;
    f.event(3, "resolve-owner").await;
    let mut late_join = request.clone();
    late_join.binding.operation_id = id("resolve-late");
    result(&f, late_join.clone()).await.unwrap();
    f.event(3, "resolve-late").await;
    let owner = f.status_for("resolve-owner").await.diagnostic.unwrap();
    for operation in ["resolve-early", "resolve-late"] {
        let diagnostic = f.status_for(operation).await.diagnostic.unwrap();
        assert_eq!(diagnostic.operation_id, Some(id(operation)));
        assert_eq!(diagnostic.restart_id, owner.restart_id);
        assert!(diagnostic.reason.is_none());
    }
    let path = f.root().join("target.sh");
    std::fs::remove_file(&path).unwrap();
    drop(hold);
    for request in [request, early_join, late_join] {
        f.service
            .wait_operation_inactive(request.binding.operation_id.as_str())
            .await;
        assert_eq!(
            result(&f, request).await.unwrap().into_receipt().outcome,
            AdminOutcome::Failed,
        );
    }
    assert_eq!(build.count(), 1);
    assert_eq!(f.finalizer.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.core.snapshot().phase, RestartPhase::Running);
    let mut owner = f.status_for("resolve-owner").await.diagnostic.unwrap();
    assert!(owner.reason.is_some() && owner.admission_reopened);
    for operation in ["resolve-early", "resolve-late"] {
        owner.operation_id = Some(id(operation));
        assert_eq!(
            f.status_for(operation).await.diagnostic,
            Some(owner.clone())
        );
    }
    assert!(f.status_for("unrelated").await.diagnostic.is_none());
    f.shutdown().await;
}

#[tokio::test]
async fn known_unconfirmed_reap_refuses_restart_before_preparation_or_resolver_spawn() {
    if !guard_lost::controller() {
        return;
    }
    let mut f = Fixture::new().await;
    let build = Build::valid(&f);
    let request = f.request("guard-lost-before-commit").await;
    f.port.hold.store(2, Ordering::SeqCst);
    let response = f.submit(command(request.clone())).unwrap();
    f.event(2, "guard-lost-before-commit").await;
    let family = guard_lost::lose_guard(&f.host.spawn_ledger).await;
    drop(family);
    assert_eq!(f.host.spawn_ledger.child_stats().unconfirmed, 1);
    f.port.release();
    let assert_refusal = |error: workbench_protocol::errors::WorkbenchError, op: &str| {
        assert_eq!(error.code, ErrorCode::Conflict);
        assert_eq!(error.retry, RetryAdvice::Never);
        assert!(error.message.contains(op));
        assert!(error.message.contains("owned child reap unconfirmed"));
        assert!(error.message.contains("retrying restart cannot clear"));
    };
    assert_refusal(
        response.await.unwrap().unwrap_err(),
        "guard-lost-before-commit",
    );
    for target in ["selected", "other", "current"] {
        let mut retry = request.clone();
        let op = format!("guard-lost-retry-{target}");
        retry.binding.operation_id = id(&op);
        retry.binding.target_id = id(target);
        assert_refusal(result(&f, retry).await.unwrap_err(), &op);
    }
    assert_eq!(build.count(), 0);
    f.assert_running_untouched();
    f.shutdown().await;
}

#[tokio::test]
async fn resolver_sigterm_reaps_the_group_before_lifecycle_returns() {
    if std::env::var_os("EVORCH_MASKED_TEST_CHILD").is_none() {
        let name = std::thread::current().name().unwrap().to_owned();
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env("EVORCH_MASKED_TEST_CHILD", "1")
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }

    let f = Fixture::new().await;
    let mut build = Build::valid(&f);
    let ledger = f.host.spawn_ledger.clone();
    let mut children = ledger.watch_children();
    let before = ledger.child_stats();
    let request = f.request("sigterm").await;
    result(&f, request).await.unwrap();
    let deaths: Vec<_> = build
        .started()
        .await
        .into_iter()
        .map(|pid| {
            let fd =
                rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).unwrap();
            tokio::io::unix::AsyncFd::new(fd).unwrap()
        })
        .collect();
    assert_eq!(deaths.len(), 2);
    loop {
        children.borrow_and_update();
        if ledger
            .children()
            .iter()
            .any(|child| child.kind == sandbox::ChildKind::RestartResolver)
        {
            break;
        }
        children.changed().await.unwrap();
    }
    let mut driver = evorch_core::lifecycle::LifecycleDriver::new(&f.host);
    let backend = std::sync::Arc::new(evorch_core::backend::HostBackend::new(
        f.host.host.clone(),
        "test".into(),
    ));
    let listener = tokio::net::UnixListener::bind(f.root().join("core.sock")).unwrap();
    let signals =
        evorch_core::lifecycle::OperatorSignals::new(crate::signal_entry::mask()).unwrap();
    let (result, ()) = tokio::join!(
        driver.run(&f.host, backend, listener, false, signals),
        async {
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::TERM)
                .unwrap();
        }
    );
    result.unwrap();
    assert!(f.core.snapshot().resolving.is_none());
    let after = ledger.child_stats();
    assert_eq!(after.registered - before.registered, 1);
    assert_eq!(after.reaped - before.reaped, 1);
    assert_eq!(after.unconfirmed, before.unconfirmed);
    for death in deaths {
        assert!(death.readable().await.unwrap().ready().is_readable());
    }
    assert_eq!(f.finalizer.calls.load(Ordering::SeqCst), 0);
    f.shutdown().await;
}

#[tokio::test]
async fn resolver_user_stop_cancels_and_resend_does_not_repeat() {
    let f = Fixture::new().await;
    let mut build = Build::valid(&f);
    let request = f.request("stop-during-build").await;
    result(&f, request.clone()).await.unwrap();
    build.started().await;
    let runtime = &f.host.runtime;
    let mut events = runtime.event_bus().subscribe();
    let run = runtime.delegate_background(
        runtime::Role::Worker,
        "new work during build".into(),
        runtime::RunConfig {
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
    );
    loop {
        if matches!(events.recv().await.unwrap().kind, event_bus::EventKind::Lifecycle(
            event_bus::LifecycleEvent::AgentRunStateChanged {
                run_id, to: event_bus::AgentRunPhase::Waiting, ..
            }
        ) if run_id == run.to_string())
        {
            break;
        }
    }
    runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    assert_eq!(
        runtime.wait(run).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    f.service.wait_operation_inactive("stop-during-build").await;
    assert_eq!(
        result(&f, request).await.unwrap().into_receipt().outcome,
        AdminOutcome::Cancelled
    );
    assert_eq!(build.count(), 1);
    f.assert_running_untouched();
    f.shutdown().await;
}
