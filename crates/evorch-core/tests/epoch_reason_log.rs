//! Every way the projection epoch is moved from outside its own tests, against a real
//! bootstrapped host: after each one, the core log as the product saves it must say why.
//! The injection is public API only (an explicit invalidation, a flood of the host bus, a
//! flood of approval changes), so the same file runs against an older commit to count how
//! many of the same injections it left an identifiable line for.
use sandbox::approval::{ApprovalRegistry, ApprovalRequest, ApprovalWaitKind};
use std::sync::{Arc, Mutex};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost};

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

const REPEATS: usize = 4;

#[tokio::test(flavor = "current_thread")]
async fn every_injected_epoch_change_leaves_a_saved_line_with_its_reason() {
    let log = Log::default();
    let sink = log.clone();
    tracing_subscriber::registry()
        .with(evorch_core::logging::file_layer(move || sink.clone()))
        .init();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut boot = BootstrappedHost::open(BootstrapOptions {
        config_dir: root.clone(),
        project_root: root.clone(),
        ownership_root: root.join("threads"),
    })
    .await
    .unwrap();
    let projection = boot.host.lock().unwrap().projection().clone();
    let bus = boot.runtime.event_bus();
    let registry = ApprovalRegistry::for_bus(&bus);
    let mut epochs = projection.epoch_changes();
    let first = projection.instance_epoch().get();

    // (reason that must be named, the epoch it was injected at)
    let mut injected: Vec<(&str, u64)> = Vec::new();
    for round in 0..REPEATS {
        for reason in ["Explicit", "BusLagged", "ApprovalLagged"] {
            let before = projection.instance_epoch().get();
            match reason {
                "Explicit" => projection.invalidate(),
                // Nothing reads the bus or the approval channel until this task
                // awaits: the flood overflows both rings.
                "BusLagged" => {
                    for n in 0..5000 {
                        bus.emit(event_bus::Event::new(
                            event_bus::LifecycleEvent::BackgroundTaskCompleted {
                                task_id: format!("task-{n}"),
                            },
                        ));
                    }
                }
                _ => {
                    let held: Vec<_> = (0..300)
                        .map(|n| {
                            registry
                                .register(
                                    ApprovalRequest {
                                        kind: ApprovalWaitKind::Prepared,
                                        run_id: "run",
                                        thread_id: None,
                                        tool_name: "shell",
                                        call_id: &format!("call-{round}-{n}"),
                                        input: None,
                                    },
                                    std::time::Duration::from_secs(3600),
                                )
                                .unwrap()
                        })
                        .collect();
                    std::mem::forget(held);
                }
            }
            epochs.wait_for(|epoch| *epoch != before).await.unwrap();
            injected.push((reason, before));
            // A flood of the bus can end in a second change (the lag fault it raises is
            // itself an event), so the next injection starts only when the epoch has
            // stayed put for a run of scheduler turns.
            let mut quiet = 0;
            let mut seen = projection.instance_epoch().get();
            while quiet < 64 {
                tokio::task::yield_now().await;
                let now = projection.instance_epoch().get();
                quiet = if now == seen { quiet + 1 } else { 0 };
                seen = now;
            }
        }
    }
    let changes = projection.instance_epoch().get() - first;
    boot.shutdown().await.unwrap();
    evorch_core::logging::flush_unbounded();

    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let named_lines = text
        .lines()
        .filter(|line| line.contains("event=\"epoch_changed\"") && line.contains(" reason=\""))
        .count();
    let identified = injected
        .iter()
        .filter(|(reason, before)| {
            text.lines().any(|line| {
                line.contains(&format!("previous_epoch={before} "))
                    && line.contains(&format!("reason=\"{reason}\""))
            })
        })
        .count();
    eprintln!(
        "MEASURE injected={} epoch_changes={changes} change_lines_with_a_reason={named_lines} injections_named_by_their_reason={identified}",
        injected.len()
    );
    assert_eq!(injected.len(), 3 * REPEATS);
    assert_eq!(identified, injected.len(), "{text}");
    assert_eq!(
        named_lines as u64, changes,
        "every epoch change has its line: {text}"
    );
}
