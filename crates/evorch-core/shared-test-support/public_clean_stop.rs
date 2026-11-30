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
    assert!(epoch(&second_ready) > first_epoch);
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
        values.sort_by(f64::total_cmp);
        println!(
            "{label},n={},p50_ms={:.3},p95_ms={:.3},p99_ms={:.3},max_ms={:.3}",
            values.len(),
            quantile(&values, 0.50),
            quantile(&values, 0.95),
            quantile(&values, 0.99),
            values.last().unwrap(),
        );
    }
}
