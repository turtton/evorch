//! Manual host-side performance harness for the Context tab's reads of one saved context. Never
//! asserts on wall-clock time. Run with `cargo test --release --offline -p workbench-host --test
//! context_message_measure -- --ignored --nocapture`. Only synthetic TempDir data is used:
//! `CONTEXT_MEASURE_MESSAGES` (default 1000) messages of 4 KiB, and one tool result of 1 MiB in
//! the middle.
//!
//! One run prints one line, `RESULT messages=.. context_ms=.. small_body_ms=.. large_body_ms=..`:
//! the first page of the run's context, and the body of a small and of the large message. A read
//! is the whole `ask, wait for the counted task, ask again` of a client, and each is read once
//! before it is timed.
#[path = "memory_reads/support.rs"]
mod support;

use std::time::Instant;

use providers::{ContentBlock, Message, Role, ToolResultContent};
use storage::RunContextRecord;
use support::{World, operation, world_with};
use workbench_host::areas::{Areas, diagnostics::DiagnosticsArea};
use workbench_protocol::ids::RunId;
use workbench_protocol::namespaces::diagnostics::{
    DiagnosticsQuery, DiagnosticsReply, GetContextMessage, GetRunContext,
};
use workbench_protocol::queries::{PageRequest, Query, QueryReply};

fn measured_world() -> World {
    world_with(
        |_| {},
        |parts| Areas {
            diagnostics: DiagnosticsArea::from_parts(
                parts.tasks,
                parts.projection.source("diagnostics").unwrap(),
                parts.database,
                parts.runtime,
                &parts.storage,
                90,
                Default::default(),
            ),
            ..Default::default()
        },
    )
}

fn ms(at: Instant) -> f64 {
    at.elapsed().as_secs_f64() * 1000.0
}

fn context(w: &World, id: &str, run: &str) -> String {
    let outcome = w.read(|| {
        w.query(Query::Diagnostics(DiagnosticsQuery::GetRunContext(
            GetRunContext {
                operation_id: operation(id),
                run: RunId::new(run).unwrap(),
                page: PageRequest {
                    cursor: None,
                    limit: 50,
                },
            },
        )))
    });
    match outcome {
        QueryReply::Diagnostics(DiagnosticsReply::Context(outcome)) => {
            outcome
                .data
                .expect("the run's context is read")
                .overview
                .snapshot_ref
        }
        other => panic!("{other:?}"),
    }
}

fn body(w: &World, id: &str, run: &str, snapshot_ref: &str, index: u32) -> u64 {
    let outcome = w.read(|| {
        w.query(Query::Diagnostics(DiagnosticsQuery::GetContextMessage(
            GetContextMessage {
                operation_id: operation(id),
                run: RunId::new(run).unwrap(),
                snapshot_ref: snapshot_ref.into(),
                index,
            },
        )))
    });
    match outcome {
        QueryReply::Diagnostics(DiagnosticsReply::ContextMessage(outcome)) => {
            outcome.data.expect("the body is read").text.total_bytes
        }
        other => panic!("{other:?}"),
    }
}

#[test]
#[ignore = "manual performance measurement"]
fn measure_context_message_reads() {
    let count: usize = std::env::var("CONTEXT_MEASURE_MESSAGES")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(1000);
    let w = measured_world();
    let large = count / 2;
    let messages: Vec<Message> = (0..count)
        .map(|index| {
            let (role, block) = if index == large {
                (
                    Role::User,
                    ContentBlock::ToolResult {
                        tool_call_id: format!("call-{index}"),
                        content: vec![ToolResultContent::Text {
                            text: "x".repeat(1 << 20),
                        }],
                        is_error: false,
                    },
                )
            } else {
                (
                    if index % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    ContentBlock::Text {
                        text: format!("{index}: {}", "あいう abc ".repeat(400)),
                    },
                )
            };
            Message {
                role,
                content: vec![block],
            }
        })
        .collect();
    let run = runtime::RunId::new(7).to_string();
    let record = RunContextRecord {
        run_id: run.clone(),
        role: "worker".into(),
        name: "measure".into(),
        parent_run_id: None,
        config_json: serde_json::json!({
            "role": "Worker", "interactive": false, "keep_alive": false,
            "load_skills": [], "restorable": false,
        })
        .to_string(),
        messages_json: serde_json::to_string(&messages).unwrap(),
        checkpoints_json: "[]".into(),
        terminal_phase: "Done".into(),
        restorable: false,
        updated_at_ns: 1,
        host_inputs_json: "[]".into(),
    };
    w.store.handle().upsert_run_context(&record).unwrap();

    let snapshot = context(&w, "context-warm", &run);
    let at = Instant::now();
    context(&w, "context", &run);
    let context_ms = ms(at);
    let index = |index: usize| u32::try_from(index).unwrap();
    body(&w, "small-warm", &run, &snapshot, index(1));
    let at = Instant::now();
    body(&w, "small", &run, &snapshot, index(1));
    let small_ms = ms(at);
    body(&w, "large-warm", &run, &snapshot, index(large));
    let at = Instant::now();
    body(&w, "large", &run, &snapshot, index(large));
    let large_ms = ms(at);
    println!(
        "RESULT messages={count} context_ms={context_ms:.1} small_body_ms={small_ms:.1} large_body_ms={large_ms:.1}"
    );
}
