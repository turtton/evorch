//! The core's own log: why a connection ended, and what the core's lifecycle
//! reports. Before this existed the core had no subscriber, so every `tracing`
//! line was dropped and a lost connection left no trace.
//!
//! Lines go to `<state dir>/evorch/logs/core-<pid>.log` (see
//! [`core_instance::log_file`]), written by a thread of their own so that
//! logging never waits for the disk on the task that logs. When the file cannot
//! be opened the lines go to stderr and the core still starts.
//!
//! Only the targets in [`saved_targets`] are kept. The log is a file that
//! outlives the process and other crates log what they were given, such as the
//! stderr of an external checker, which can hold credentials.
use core_instance::log_file::{Logger, MAX_LOG_BYTES, QUEUE_LINES, RotatingLog, log_dir};
use std::sync::OnceLock;
use tracing::Level;
use tracing_subscriber::{
    Layer,
    filter::Targets,
    fmt::{self, MakeWriter},
    layer::SubscriberExt,
    registry::LookupSpan,
    util::SubscriberInitExt,
};

const LOG_NAME: &str = "core";
pub(crate) const RESTART_DIAGNOSTIC_TARGET: &str = "evorch_core::restart_diagnostic";
/// One line per tool body retention tick (fixed codes, counts and a parsed run ID).
/// Only this target is saved: the broader `thread_retention` ones carry free text.
const TOOL_BODY_RETENTION_TARGET: &str = "thread_retention::tool_bodies";

/// One line per archived-thread seed whose online delete hold reason changes (thread ID,
/// fixed reason code, budget flag), and one per exceeded online budget (fixed codes and
/// numbers). Only this target is saved, not its parent crate.
const ONLINE_RETENTION_HOLD_TARGET: &str = "thread_retention::online";

static LOGGER: OnceLock<Logger<RotatingLog>> = OnceLock::new();

/// The only targets whose lines are saved: the connections and the lifecycle of
/// this crate, and the few modules of other crates that say why a client lost its
/// stream. The lines name ids, counts, error kinds and I/O errors, not request or
/// tool content.
pub fn saved_targets() -> Targets {
    Targets::new()
        .with_target("evorch_core::connection_log", Level::INFO)
        .with_target("evorch_core::lifecycle", Level::INFO)
        .with_target("clean_stop", Level::INFO)
        .with_target("evorch_core::logging", Level::INFO)
        // How long the steps of a cold start and its recovery took: fixed sites and
        // outcomes, generated ids, counts and elapsed times only.
        .with_target(storage::STARTUP_TIMING_LOG_TARGET, Level::INFO)
        // One line per periodic malloc trim: byte counts, the return value and the time taken.
        .with_target("evorch_core::malloc_trim", Level::INFO)
        .with_target("runtime::archive_cache", Level::INFO)
        // Why a client lost its stream: `workbench_host::projection` logs each epoch
        // change and scope revocation as fixed codes and counts; the other three
        // modules log one WARN each (slow subscriber, bus lag, endpoint record).
        // Whole crates stay unsaved, as they log what they were given.
        .with_target("workbench_host::projection", Level::INFO)
        .with_target("workbench_host::subscriptions", Level::WARN)
        .with_target("event_bus::bus", Level::WARN)
        .with_target("evorch_core::backend::endpoint", Level::WARN)
        // Why a draft Codex sign-in was not revoked or saved: fixed codes only.
        .with_target(
            workbench_host::areas::auth::CODEX_DRAFT_LOG_TARGET,
            Level::WARN,
        )
        .with_target("sandbox::cpu_budget", Level::DEBUG)
        .with_target(RESTART_DIAGNOSTIC_TARGET, Level::WARN)
        // Why a delivery wake of a lane root failed: ids and fixed kinds only.
        .with_target(runtime::lane_delivery::WAKE_FAILURE_LOG_TARGET, Level::WARN)
        // Why video reading is not offered to a run: its id and a fixed sentence only.
        .with_target(
            runtime::compose::video::UNAVAILABLE_HISTORY_LOG_TARGET,
            Level::WARN,
        )
        // Keep auth diagnostics while excluding credential material.
        .with_target(
            providers::provider::claude_agent_sdk::AUTH_REFUSAL_LOG_TARGET,
            Level::WARN,
        )
        // Retain release metadata without saving arbitrary error text.
        .with_target(runtime::runtime::RELEASE_RUN_LOG_TARGET, Level::DEBUG)
        .with_target(TOOL_BODY_RETENTION_TARGET, Level::INFO)
        .with_target(ONLINE_RETENTION_HOLD_TARGET, Level::INFO)
}

/// A layer that writes the saved targets, in plain text, to `writer`.
pub fn file_layer<S>(writer: impl for<'w> MakeWriter<'w> + 'static) -> impl Layer<S>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fmt::layer()
        .with_ansi(false)
        .with_writer(writer)
        .with_filter(saved_targets())
}

/// Install the process-wide subscriber. Call once, early; a second call (or a
/// subscriber installed by an embedder) is ignored. Nothing is written until
/// [`start`]: the entry of a planned successor must stay single-threaded until
/// its descriptors are adopted, so the writing thread starts later.
pub fn init() {
    init_in(log_dir());
}

/// [`init`] with the log directory chosen by the caller.
pub fn init_in(dir: Option<std::path::PathBuf>) {
    let opened =
        dir.and_then(|dir| RotatingLog::open_for_process(&dir, LOG_NAME, MAX_LOG_BYTES).ok());
    match opened {
        Some(file) => {
            let logger = Logger::new(file, QUEUE_LINES);
            let sink = logger.sink();
            let installed = tracing_subscriber::registry()
                .with(file_layer(move || sink.make_writer()))
                .try_init()
                .is_ok();
            if installed {
                let _ = LOGGER.set(logger);
            }
        }
        None => {
            let _ = tracing_subscriber::registry()
                .with(
                    fmt::layer()
                        .with_writer(std::io::stderr)
                        .with_filter(saved_targets()),
                )
                .try_init();
        }
    }
    tracing::info!(
        pid = std::process::id(),
        version = env!("CARGO_PKG_VERSION"),
        "evorch-core logging started"
    );
}

/// Start the thread that writes the queued lines. Idempotent.
pub fn start() {
    if let Some(logger) = LOGGER.get() {
        logger.start();
    }
}

/// [`flush`] without a bound, for tests that read the file afterwards.
#[doc(hidden)]
pub fn flush_unbounded() {
    if let Some(logger) = LOGGER.get() {
        logger.flush_unbounded();
    }
}

/// Write what is queued, when the process is about to end. Bounded.
pub fn flush() {
    if let Some(logger) = LOGGER.get() {
        logger.flush();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::SubscriberExt;

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The product filter keeps the wake failure's line (ids and fixed kinds) and still
    /// drops the rest of the delivery module's output.
    #[test]
    fn the_saved_log_keeps_the_lane_wake_failure_and_not_other_delivery_lines() {
        let sink = Sink::default();
        let writer = sink.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(super::file_layer(move || writer.clone())),
        );
        tracing::warn!(
            target: runtime::lane_delivery::WAKE_FAILURE_LOG_TARGET,
            run_id = "run-1",
            reason_kind = "corrupt_context",
            "lane delivery wake failed"
        );
        tracing::warn!(target: "runtime::lane_delivery", "free text of another line");
        let saved = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert!(
            saved.contains("lane delivery wake failed")
                && saved.contains("run-1")
                && saved.contains("corrupt_context"),
            "{saved}"
        );
        assert!(!saved.contains("free text of another line"), "{saved}");
    }

    #[test]
    fn the_saved_log_keeps_the_unavailable_video_line_and_not_other_video_output() {
        let sink = Sink::default();
        let writer = sink.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(super::file_layer(move || writer.clone())),
        );
        tracing::warn!(
            target: runtime::compose::video::UNAVAILABLE_HISTORY_LOG_TARGET,
            run_id = "run-9",
            "video reading is not offered in this run: its history holds an earlier call under a reserved video name"
        );
        tracing::warn!(target: "runtime::video", "free text of another line");
        let saved = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert!(
            saved.contains("run-9") && saved.contains("video reading is not offered in this run"),
            "{saved}"
        );
        assert!(!saved.contains("free text of another line"), "{saved}");
    }

    /// The cloud sync enumeration reads project files, and the libraries it matches ignore
    /// patterns with log what they compile: none of it may reach the saved log at any level.
    #[test]
    fn the_saved_log_drops_the_cloud_sync_and_its_pattern_libraries_at_every_level() {
        use tracing::Level;
        for target in ["globset", "ignore", "cloud", "cloud::sync"] {
            for level in [
                Level::TRACE,
                Level::DEBUG,
                Level::INFO,
                Level::WARN,
                Level::ERROR,
            ] {
                assert!(
                    !super::saved_targets().would_enable(target, &level),
                    "{target} at {level}"
                );
            }
        }
    }

    #[test]
    fn the_saved_log_keeps_startup_timing_spans_and_sections_at_info_only() {
        use crate::startup_timing::{ServeClock, Timeline};
        let target = storage::STARTUP_TIMING_LOG_TARGET;
        assert!(super::saved_targets().would_enable(target, &tracing::Level::INFO));
        assert!(!super::saved_targets().would_enable(target, &tracing::Level::DEBUG));

        let sink = Sink::default();
        let writer = sink.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(super::file_layer(move || writer.clone())),
        );
        tracing::info_span!(target: storage::STARTUP_TIMING_LOG_TARGET, "recovery_group", group = 1)
            .in_scope(|| {
                storage::timed_startup_step("a.site", Some("capture/run-1"), || Err::<(), _>("text"))
            })
            .unwrap_err();
        Timeline::new(ServeClock::start()).mark("bind_publish");
        let saved = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert!(
            saved.contains("recovery_group{group=1}: startup_timing: site=\"a.site\"")
                && saved.contains("manifest_id=\"capture/run-1\" outcome=\"err\" elapsed_us=")
                && saved.contains("site=\"serve.bind_publish\" step_ms=")
                && saved.contains("since_serve_ms="),
            "{saved}"
        );
        assert!(!saved.contains("text"), "{saved}");
    }

    #[test]
    fn the_saved_log_keeps_the_codex_draft_codes_and_not_other_auth_output() {
        let sink = Sink::default();
        let writer = sink.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(super::file_layer(move || writer.clone())),
        );
        tracing::warn!(
            target: workbench_host::areas::auth::CODEX_DRAFT_LOG_TARGET,
            code = "revocation_unconfirmed"
        );
        tracing::warn!(target: "workbench_host::areas::auth", "free text of another line");
        let saved = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert!(
            saved.contains("workbench_host::codex_draft")
                && saved.contains("code=\"revocation_unconfirmed\""),
            "{saved}"
        );
        assert!(!saved.contains("free text of another line"), "{saved}");
    }

    #[test]
    fn the_saved_log_keeps_sdk_auth_refusal_and_release_diagnostics() {
        let sink = Sink::default();
        let writer = sink.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(super::file_layer(move || writer.clone())),
        );
        tracing::warn!(
            target: providers::provider::claude_agent_sdk::AUTH_REFUSAL_LOG_TARGET,
            auth_kind = ?providers::provider::claude_agent_sdk::AuthKind::NoUsableLogin,
            plan_label = "unlisted",
            "the Claude Agent SDK sign-in is not a plan login"
        );
        tracing::debug!(
            target: runtime::runtime::RELEASE_RUN_LOG_TARGET,
            run_id = "run-1",
            to = ?event_bus::AgentRunPhase::Done,
            reason_kind = "none",
            "releasing Claude Agent SDK run"
        );
        let saved = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert!(
            saved.contains("auth_kind=NoUsableLogin")
                && saved.contains("plan_label=\"unlisted\"")
                && saved.contains("the Claude Agent SDK sign-in is not a plan login")
                && saved.contains("run_id=\"run-1\"")
                && saved.contains("to=Done")
                && saved.contains("reason_kind=\"none\""),
            "{saved}"
        );
    }
}
