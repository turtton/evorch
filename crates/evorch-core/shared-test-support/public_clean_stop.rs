//! Exercise actual process exit, not a second runtime inside the predecessor.
use super::{
    product_exec::{
        artifact::ProductArtifact,
        env::IsolatedEnv,
        launch::{KEY_ENV, ProductLaunch, ProductProcess, Ready},
        measure::{ms, quantile},
        wire::MockProvider,
    },
    public_restart_product::connect,
};
use rustix::process::Signal;
use std::time::{Duration, Instant};
use workbench_protocol::handshake::LocalSurface;

pub(super) fn boot<'a>(
    artifact: &'a ProductArtifact,
    env: &'a IsolatedEnv,
) -> (ProductProcess<'a>, Ready) {
    let mut product = ProductLaunch::new(artifact, env)
        .env("RUST_LOG", "info,evorch_core=debug")
        .start()
        .unwrap();
    let ready = product.wait_ready_event().unwrap();
    (product, ready)
}

pub(super) fn observe_exit(mut product: ProductProcess<'_>) -> Instant {
    let status = product
        .process
        .wait_exit_event()
        .expect("product exit receipt");
    let at = Instant::now();
    let (report, _) = product.finish();
    assert!(
        status.success() && report.success(),
        "{status:?}: {}",
        report.stderr
    );
    assert!(report.orphans.is_empty(), "{report:?}");
    at
}

pub(super) struct EmptyTimings {
    fresh_ready: Duration,
    fresh_exit: Duration,
    warm_ready: Duration,
    warm_exit: Duration,
}

pub(super) fn empty_cycle(artifact: &ProductArtifact) -> EmptyTimings {
    let env = IsolatedEnv::new();
    let provider = MockProvider::scripted(vec![]);
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let epoch = |ready: &Ready| {
        runtime.block_on(async {
            let client = connect(&ready.socket, "cold-observer", LocalSurface::Desktop).await;
            assert_eq!(client.server_hello().core.as_str(), ready.core);
            client.server_hello().instance_epoch.0
        })
    };

    let (first, first_ready) = boot(artifact, &env);
    let first_pid = first.pid();
    let first_epoch = epoch(&first_ready);
    let fresh_ready = first_ready.at.duration_since(first.started);
    let term = Instant::now();
    assert!(first.process.signal(Signal::TERM));
    let fresh_exit = observe_exit(first).duration_since(term);

    let (second, second_ready) = boot(artifact, &env);
    assert_ne!(second.pid(), first_pid);
    assert_eq!(second_ready.core, first_ready.core);
    assert_ne!(epoch(&second_ready), first_epoch);
    let warm_ready = second_ready.at.duration_since(second.started);
    let term = Instant::now();
    assert!(second.process.signal(Signal::TERM));
    let warm_exit = observe_exit(second).duration_since(term);
    assert!(provider.chat_requests().is_empty());
    EmptyTimings {
        fresh_ready,
        fresh_exit,
        warm_ready,
        warm_exit,
    }
}

pub(super) fn measure_empty_cycles(artifact: &ProductArtifact) {
    let samples = (0..20).map(|_| empty_cycle(artifact)).collect::<Vec<_>>();
    let labels = ["fresh_ready", "fresh_exit", "warm_ready", "warm_exit"];
    for (index, label) in labels.into_iter().enumerate() {
        let mut values = samples
            .iter()
            .map(|s| ms([s.fresh_ready, s.fresh_exit, s.warm_ready, s.warm_exit][index]))
            .collect::<Vec<_>>();
        report_timing(label, &mut values);
    }
}

pub(super) fn report_timing(label: &str, values: &mut [f64]) {
    values.sort_by(f64::total_cmp);
    println!(
        "{label},n={},p50_ms={:.3},p95_ms={:.3},p99_ms={:.3},max_ms={:.3}",
        values.len(),
        quantile(values, 0.50),
        quantile(values, 0.95),
        quantile(values, 0.99),
        values.last().unwrap(),
    );
}

pub(super) fn core_log(env: &IsolatedEnv, pid: i32) -> String {
    std::fs::read_to_string(env.state_dir().join(format!("evorch/logs/core-{pid}.log"))).unwrap()
}

pub(super) fn explicit_stop_survives_cold(artifact: &ProductArtifact) {
    use super::public_restart_product::{chat, until_waiting};
    use mock_openai::ScriptedResponse;
    use workbench_protocol::{
        commands::{Command, CommandDisposition, ThreadTarget},
        ids::ThreadId,
        namespaces::ExecutionCommand,
    };

    let env = IsolatedEnv::new();
    let provider = MockProvider::scripted(vec![ScriptedResponse::text_stream(
        "before",
        "mock-model",
        ["before"],
    )]);
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (old, ready) = boot(artifact, &env);
    let (run, desktop, stream) = rt.block_on(async {
        let desktop = connect(&ready.socket, "stop-before-cut", LocalSurface::Desktop).await;
        let mut stream = crate::product_exec::wire::subscribe_all(&desktop).await;
        let run = desktop
            .command(chat("before-stop", "Become idle"))
            .await
            .unwrap()
            .run_id
            .unwrap();
        until_waiting(&desktop, &mut stream, run.as_str()).await;
        let reply = desktop
            .command(Command::Execution(ExecutionCommand::StopChat(
                ThreadTarget {
                    thread: ThreadId::new("restart-thread").unwrap(),
                },
            )))
            .await
            .unwrap();
        assert_eq!(reply.disposition, CommandDisposition::Accepted);
        (run, desktop, stream)
    });
    assert!(old.process.signal(Signal::TERM));
    observe_exit(old);
    drop((desktop, stream));
    let (new, _) = boot(artifact, &env);
    let db = storage::Database::open_read_only(&env.config_dir().join("evorch-events.db")).unwrap();
    let row = db.resume_intent(run.as_str()).unwrap().unwrap();
    let intent: runtime::quiesce::ResumeIntent = serde_json::from_str(&row.payload).unwrap();
    assert!(!intent.active);
    assert_eq!(
        intent.stop_reason,
        Some(runtime::quiesce::StopReason::OperatorStopped)
    );
    assert_eq!(provider.chat_requests().len(), 1);
    assert!(new.process.signal(Signal::TERM));
    observe_exit(new);
}
