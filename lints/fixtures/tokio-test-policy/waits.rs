#![allow(dead_code)]
use std::time::Duration;
use tokio::test as async_test;
use tokio::time::{pause as freeze, sleep as nap, timeout};

const ONE: Duration = Duration::from_secs(1);

#[async_test]
async fn fixed_wait() {
    nap(ONE).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn polling_wait() {
    loop {
        tokio::time::sleep(ONE).await;
        if std::hint::black_box(true) {
            break;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn paused_attribute() {
    nap(ONE).await;
    timeout(ONE, std::future::pending::<()>())
        .await
        .unwrap_err();
}

#[async_test(start_paused = false)]
async fn explicit_real_time() {
    nap(ONE).await;
}

#[async_test]
async fn paused_statement() {
    freeze();
    tokio::time::advance(ONE).await;
    nap(ONE).await;
    let _ = timeout(ONE, std::future::ready(())).await;
}

#[async_test]
async fn pause_later() {
    let _ = timeout(ONE, std::future::ready(())).await;
    nap(ONE).await;
    freeze();
}

#[async_test(start_paused = true)]
async fn resume_later() {
    nap(ONE).await;
    tokio::time::resume();
    nap(ONE).await;
}

#[async_test]
async fn conditional_pause() {
    if std::hint::black_box(true) {
        freeze();
    }
    nap(ONE).await;
}

struct ManualClock;
impl ManualClock {
    async fn pause() -> Self {
        freeze();
        Self
    }
}
impl Drop for ManualClock {
    fn drop(&mut self) {
        tokio::time::resume();
    }
}

#[async_test]
async fn virtual_clock_wrapper() {
    let _clock = ManualClock::pause().await;
    nap(ONE).await;
    let _ = timeout(ONE, std::future::ready(())).await;
}

trait Stream {
    async fn next(&self);
}
struct SlowStream;
impl Stream for SlowStream {
    async fn next(&self) {
        nap(ONE).await;
    }
}

#[async_test(start_paused = true)]
async fn virtual_trait_helper() {
    SlowStream.next().await;
}

#[async_test]
async fn nested_future_and_spawn() {
    let _ = tokio::spawn(async {
        nap(ONE).await;
    })
    .await;
    async {
        nap(ONE).await;
    }
    .await;
}

#[async_test]
async fn other_runtime() {
    std::thread::spawn(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(async {
                nap(ONE).await;
            });
    })
    .join()
    .unwrap();
    nap(ONE).await;
}

#[async_test]
async fn no_wait_and_same_name() {
    async fn sleep(_: Duration) {}
    sleep(ONE).await;
    let _timer = nap(ONE);
}

#[tokio::main]
async fn product_function() {
    nap(ONE).await;
}

#[async_test]
#[cfg_attr(
    dylint_lib = "evorch_lints",
    allow(
        evorch_tokio_real_time_sleep,
        reason = "the external process does not signal when its PID file is ready"
    )
)]
async fn justified_external_wait() {
    nap(ONE).await;
}

fn task() -> tokio::task::JoinHandle<()> {
    tokio::spawn(async {})
}

#[async_test]
async fn fixed_completion_wait() {
    timeout(ONE, task())
        .await
        .expect("task must finish")
        .unwrap();
}

#[async_test]
async fn local_fixed_duration() {
    let bound = Duration::from_secs(30);
    timeout(bound, task()).await.unwrap().unwrap();
}

#[async_test]
async fn mutable_duration_is_not_fixed() {
    let mut bound = Duration::from_secs(30);
    if std::hint::black_box(true) {
        bound = Duration::ZERO;
    }
    timeout(bound, task()).await.unwrap().unwrap();
}

// Same definition path as the type in the runtime unit-test target. The
// workspace check also tests against the actual AgentRuntime in that crate.
mod runtime {
    pub struct AgentRuntime;

    impl AgentRuntime {
        pub async fn wait(&self) {}
    }
}

#[async_test]
async fn local_agent_runtime_wait() {
    timeout(ONE, runtime::AgentRuntime.wait()).await.unwrap();
}

#[async_test]
#[cfg_attr(
    dylint_lib = "evorch_lints",
    allow(
        evorch_tokio_fixed_completion_timeout,
        reason = "this fixture simulates an external process that cannot signal readiness"
    )
)]
async fn justified_completion_deadline() {
    timeout(ONE, task()).await.unwrap().unwrap();
}

#[async_test(start_paused = true)]
async fn virtual_completion_wait() {
    timeout(ONE, task()).await.unwrap().unwrap();
}

#[async_test]
async fn mixed_completion_wait() {
    timeout(ONE, task()).await.unwrap().unwrap();
    freeze();
    timeout(ONE, task()).await.unwrap().unwrap();
    tokio::time::resume();
}

#[async_test]
async fn wrapper_completion_wait() {
    let _clock = ManualClock::pause().await;
    timeout(ONE, task()).await.unwrap().unwrap();
}

#[async_test]
async fn not_a_fixed_completion_deadline() {
    // A zero-duration probe, an observed timeout result, and a deliberate
    // wait for timer expiration are not fixed completion assertions.
    timeout(Duration::ZERO, task()).await.unwrap().unwrap();
    let _observed = timeout(ONE, task()).await;
    timeout(ONE, std::future::pending::<()>())
        .await
        .unwrap_err();
}

#[async_test]
#[should_panic(expected = "task exceeded the deadline")]
async fn deadline_panic_is_expected() {
    let task = tokio::spawn(std::future::pending::<()>());
    timeout(ONE, task)
        .await
        .expect("task exceeded the deadline")
        .unwrap();
}
