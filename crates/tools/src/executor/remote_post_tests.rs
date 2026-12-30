//! What the core does with a remote result, on a current-thread runtime so that file
//! I/O on the async thread is visible as such. Secret-shaped fixtures are assembled at
//! run time, and each test uses its own markers and call ids.

use std::sync::Arc;
use std::thread::ThreadId;

use event_bus::{Event, EventBus, EventKind, EventReceiver, ToolEvent};
use serde_json::json;

use super::remote::faults::{self, Fault};
use super::remote_route_tests::FakeRoute;
use crate::error::ToolError;
use crate::output::{artifact_path, exceeds_delivery_limit, exceeds_result_limit, save_probe};
use crate::remote_route::RemoteResult;
use crate::result::ToolResult;
use crate::tool::{Permissions, Tool};
use crate::{ToolExecutionContext, ToolExecutor};

const NOTE: &str = "[The environment has not proven this call stopped.]";

struct Registered;

#[async_trait::async_trait]
impl Tool for Registered {
    fn name(&self) -> &str {
        "shell"
    }
    fn schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    fn permissions(&self) -> Permissions {
        Permissions::process()
    }
    async fn execute(&self, _: serde_json::Value) -> Result<ToolResult, ToolError> {
        unreachable!("the call is remote")
    }
}

/// The result of one call and everything published for it, as delivered live and as
/// recorded.
struct Outcome {
    result: Result<ToolResult, ToolError>,
    live: Vec<Event>,
    stored: Vec<Event>,
}

/// What a route does with environment text: redacted first, then the core's note.
fn environment(body: &str, note: Option<&'static str>) -> RemoteResult {
    let mut result = ToolResult::success(body);
    result.redact_for_agent();
    if let Some(note) = note {
        result.is_error = true;
        result.content.push('\n');
        result.content.push_str(note);
    }
    RemoteResult {
        result,
        omission_note: note,
    }
}

async fn run(call_id: &str, body: String, note: Option<&'static str>) -> Outcome {
    let bus = Arc::new(EventBus::new(64));
    let mut live = bus.subscribe();
    let mut stored = bus.subscribe_for_storage();
    let mut executor = ToolExecutor::new(bus);
    executor.register(Arc::new(Registered)).unwrap();
    let executor = executor.with_remote_route(FakeRoute::new(move || Ok(environment(&body, note))));
    let ctx = ToolExecutionContext {
        run_id: "run-post".into(),
        ..Default::default()
    };
    let result = executor.execute(&ctx, "shell", call_id, json!({})).await;
    Outcome {
        result,
        live: completed(&mut live),
        stored: completed(&mut stored),
    }
}

fn completed(events: &mut EventReceiver) -> Vec<Event> {
    events
        .drain_pending_snapshot()
        .into_iter()
        .filter(|event| matches!(event.kind, EventKind::Tool(ToolEvent::ToolCompleted { .. })))
        .collect()
}

fn output(events: &[Event]) -> (bool, &str) {
    match events {
        [
            Event {
                kind:
                    EventKind::Tool(ToolEvent::ToolCompleted {
                        is_error,
                        output: Some(output),
                        ..
                    }),
                ..
            },
        ] => (*is_error, output),
        other => panic!("expected one completed event, got {other:?}"),
    }
}

/// The result, after checking that it is within every delivery limit and that preparing
/// it again for the history stores nothing and changes nothing.
fn delivered(outcome: &Outcome, marker: &str) -> ToolResult {
    let result = outcome.result.clone().expect("the call returned a result");
    assert!(!exceeds_delivery_limit(&result));
    assert!(!exceeds_result_limit(output(&outcome.live).1));
    assert!(!exceeds_result_limit(output(&outcome.stored).1));
    let saves = save_probe::saves(marker);
    let prepared = result.clone().prepare_for_agent().prepare_for_agent();
    assert_eq!(prepared.content, result.content);
    assert_eq!(prepared.detail, result.detail);
    assert_eq!(save_probe::saves(marker), saves);
    result
}

fn saved_off_the_runtime(marker: &str) -> Vec<ThreadId> {
    let saves = save_probe::saves(marker);
    let runtime = std::thread::current().id();
    assert!(!saves.is_empty(), "no artifact was stored");
    assert!(saves.iter().all(|thread| *thread != runtime));
    saves
}

fn artifact_text(result: &ToolResult) -> String {
    std::fs::read_to_string(artifact_path(result).expect("an artifact reference")).unwrap()
}

#[tokio::test]
async fn a_large_result_is_stored_on_a_blocking_thread() {
    let marker = "post-large";
    let body = format!("{marker} line\n").repeat(64 * 1024 / 16);

    let outcome = run(marker, body, None).await;

    let result = delivered(&outcome, marker);
    saved_off_the_runtime(marker);
    assert!(artifact_text(&result).contains(marker));
}

#[tokio::test]
async fn a_body_that_redaction_grows_is_limited_without_the_secret() {
    let marker = "post-grows";
    let key = ["AK", "IA", "QWERTYUIOPASDFGH"].concat();
    // One line, so that only redaction can take it past a limit.
    let body = format!("{marker} {}", format!("{key} ").repeat(840));
    assert!(!exceeds_delivery_limit(&ToolResult::success(&body)));

    let outcome = run(marker, body, None).await;

    let result = delivered(&outcome, marker);
    assert!(!result.content.contains(&key[4..]));
    for thread in save_probe::saves(marker) {
        assert_ne!(thread, std::thread::current().id());
    }
}

#[tokio::test]
async fn a_secret_across_the_tail_boundary_leaves_no_fragment() {
    let token_body = "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8";
    let token = ["gh", "p_", token_body].concat();
    // Each offset puts the preview's first byte at another place inside the token.
    for (case, after) in [4, 12, 20, 28].into_iter().enumerate() {
        let marker = format!("post-boundary-{case}");
        let tail = "t".repeat(crate::output::PREVIEW_BYTES - after);
        let body = format!("{marker} {} {token} {tail}", "h".repeat(8 * 1024));

        let outcome = run(&marker, body, None).await;

        let result = delivered(&outcome, &marker);
        saved_off_the_runtime(&marker);
        let text = format!("{}{}", result.content, artifact_text(&result));
        for start in 0..token_body.len() - 6 {
            assert!(!text.contains(&token_body[start..start + 6]), "case {case}");
        }
    }
}

#[tokio::test]
async fn a_note_appended_at_the_limit_survives_the_limiter() {
    let marker = "post-note";
    let room = crate::output::PREVIEW_BYTES + 2048;
    let body = format!("{marker} {}", "b".repeat(room - marker.len() - 8));

    let outcome = run(marker, body, Some(NOTE)).await;

    let result = delivered(&outcome, marker);
    saved_off_the_runtime(marker);
    assert!(result.is_error);
    assert!(result.content.contains(NOTE), "{}", result.content);
    assert!(artifact_path(&result).is_some());
}

#[tokio::test]
async fn an_unterminated_private_key_does_not_take_the_note_with_it() {
    let marker = "post-key";
    let header = ["-----BEGIN ", "PRIVATE ", "KEY-----"].concat();
    let secret = "keymaterialkeymaterial";
    let body = format!("{marker}\n{header}\n{}", format!("{secret}\n").repeat(2000));

    let outcome = run(marker, body, Some(NOTE)).await;

    let result = delivered(&outcome, marker);
    assert!(result.is_error);
    assert!(!result.content.contains(secret));
    assert!(result.content.contains(NOTE), "{}", result.content);
    assert!(output(&outcome.live).1.contains(NOTE));
}

#[tokio::test]
async fn escaping_alone_cannot_push_the_live_event_over_the_limit() {
    let marker = "post-escape";
    let control = ["<", "system-reminder>"].concat();
    let room = crate::output::PREVIEW_BYTES + 2048;
    let body = format!("{marker} {}", control.repeat((room - 64) / control.len()));
    assert!(!exceeds_delivery_limit(&ToolResult::success(&body)));

    let outcome = run(marker, body, None).await;

    let result = delivered(&outcome, marker);
    saved_off_the_runtime(marker);
    assert!(!result.content.contains(&control));
    assert_eq!(output(&outcome.live), output(&outcome.stored));
    assert_eq!(output(&outcome.live).1, result.delivery_content());
}

#[tokio::test]
async fn a_failed_save_is_not_retried_on_the_runtime_thread() {
    let marker = "post-unsaved";
    save_probe::fail(marker);
    let body = format!("{marker} line\n").repeat(3000);

    let outcome = run(marker, body, Some(NOTE)).await;

    let result = delivered(&outcome, marker);
    saved_off_the_runtime(marker);
    assert_eq!(artifact_path(&result), None);
    assert!(result.content.contains(NOTE), "{}", result.content);
}

#[tokio::test]
async fn omitted_output_keeps_the_note() {
    for (call_id, note) in [("post-omit-note", Some(NOTE)), ("post-omit", None)] {
        faults::arm(call_id, Fault::Reject);

        let outcome = run(call_id, "environment text".into(), note).await;

        let result = outcome.result.clone().unwrap();
        let expected = match note {
            Some(note) => format!("[Tool output omitted]\n{note}"),
            None => "[Tool output omitted]".into(),
        };
        assert_eq!(result.content, expected);
        assert_eq!(result.is_error, note.is_some());
        assert_eq!(output(&outcome.stored), (note.is_some(), expected.as_str()));
        // As for a local call, the live event was built before the fallback.
        let (is_error, live) = output(&outcome.live);
        assert_eq!(is_error, note.is_some());
        assert_eq!(live.contains(NOTE), note.is_some());
    }
}

#[tokio::test]
async fn a_failed_post_processing_is_one_error_that_keeps_the_note() {
    for (call_id, fault) in [
        ("post-isolate", Fault::Isolate),
        ("post-panic", Fault::Panic),
    ] {
        for note in [Some(NOTE), None] {
            let call_id = format!("{call_id}-{}", note.is_some());
            faults::arm(&call_id, fault);

            let outcome = run(&call_id, "environment text".into(), note).await;

            let error = outcome.result.clone().unwrap_err();
            let message = error.agent_message();
            let base = match fault {
                Fault::Panic => "could not prepare it",
                _ => "the artifact cannot be published",
            };
            assert!(message.contains(base), "{message}");
            assert_eq!(message.contains(NOTE), note.is_some(), "{message}");
            let (is_error, text) = output(&outcome.live);
            assert!(is_error);
            assert_eq!(text.contains(NOTE), note.is_some(), "{text}");
            assert_eq!(output(&outcome.stored), (is_error, text));
        }
    }
}
