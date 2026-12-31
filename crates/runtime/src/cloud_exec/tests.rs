//! Classification of a cloud run's calls, and what is taken over from an environment.
//! Secret-shaped fixtures are assembled at run time.

use std::io::Cursor;
use std::sync::Arc;

use remote_exec::protocol::{
    BlockedReason, CancelCause, MAX_WHOLE_TEXT, RejectReason, WireImage, WireResult,
};
use remote_exec::session::{
    BlockedNotice, JournalError, JournalErrorKind, NotSent, Refusal, RemoteOutcome, Resolution,
    UnknownReason,
};
use serde_json::json;
use tools::{Permissions, RemoteRoute, Route, ToolExecutionContext};

use super::*;
use crate::cloud_exec::testing::{FixedResolver, ScriptedDispatch};

const NETWORK_ONLY: Permissions = Permissions {
    fs_read: false,
    fs_write: false,
    process_spawn: false,
    network: true,
};

async fn route_of(confined: bool, ledger: Arc<CloudInterruptions>) -> CloudRoute {
    let dispatch = ScriptedDispatch::new(|_| ScriptedDispatch::completed("unused"));
    let execution =
        CloudExecution::with_dispatch(Arc::new(FixedResolver::Cloud), Arc::new(dispatch));
    let Ok(Resolution::Cloud(target)) = execution.resolve("run-1", "thread").await else {
        panic!("the fixed resolver answers cloud");
    };
    execution.route(
        "run-1".into(),
        target,
        None,
        ledger,
        confined,
        Arc::default(),
    )
}

#[tokio::test]
async fn calls_are_classified_by_name_and_permissions() {
    let route = route_of(false, Arc::default()).await;
    for tool in ENVIRONMENT_TOOLS {
        assert_eq!(
            route.route(tool, &Permissions::process(), false),
            Route::Remote
        );
    }
    assert_eq!(
        route.route("run_js", &Permissions::process(), false),
        Route::Core
    );
    assert_eq!(route.route("web_search", &NETWORK_ONLY, false), Route::Core);
    for (tool, permissions) in [
        ("lsp_diagnostics", Permissions::read_only()),
        ("mcp__local__tool", Permissions::process()),
        ("browser_upload", Permissions::read_only()),
        ("unknown_writer", Permissions::read_write()),
    ] {
        let Route::Refused(reason) = route.route(tool, &permissions, false) else {
            panic!("{tool} must be refused");
        };
        assert!(reason.starts_with(&format!("tools.{tool} ")), "{reason}");
    }
}

#[tokio::test]
async fn a_child_call_goes_where_a_direct_one_does_and_a_confined_planner_nowhere() {
    let plain = route_of(false, Arc::default()).await;
    let confined = route_of(true, Arc::default()).await;
    for tool in ENVIRONMENT_TOOLS {
        assert_eq!(
            plain.route(tool, &Permissions::read_only(), true),
            Route::Remote
        );
        for child in [false, true] {
            let Route::Refused(reason) = confined.route(tool, &Permissions::read_only(), child)
            else {
                panic!("{tool} must be refused");
            };
            assert!(reason.starts_with(&format!("tools.{tool} ")), "{reason}");
            assert!(reason.contains("scratch-only limits"), "{reason}");
        }
    }
    assert_eq!(
        confined.route("skill_load", &NETWORK_ONLY, false),
        Route::Core
    );
}

#[tokio::test]
async fn a_call_without_a_saved_record_is_not_sent() {
    let ledger = Arc::new(CloudInterruptions::default());
    ledger.issue(&["c1".to_owned()]);
    ledger.arm(["c1"]);
    // No storage: the call cannot be recorded even with a permission.
    let route = route_of(false, ledger).await;
    let ctx = ToolExecutionContext {
        run_id: "run-1".into(),
        ..Default::default()
    };
    let other = ToolExecutionContext {
        run_id: "run-2".into(),
        ..Default::default()
    };

    for (ctx, call_id, words) in [
        (&ctx, "c1", NO_INTERRUPTION_RECORD),
        (&ctx, "c2", NO_INTERRUPTION_RECORD),
        (&other, "c1", "another run"),
    ] {
        let returned = route.call(ctx, "read", call_id, json!({})).await.unwrap();
        assert!(returned.result.is_error);
        assert!(returned.result.content.contains(words), "{call_id}");
    }
}

fn wire(content: &str) -> WireResult {
    WireResult {
        content: content.into(),
        is_error: false,
        images: Vec::new(),
        detail: None,
        whole_text: None,
    }
}

fn completed(result: WireResult, settled: bool) -> RemoteOutcome {
    RemoteOutcome::Completed {
        result,
        settled,
        recovered: false,
    }
}

#[test]
fn no_outcome_is_worded_more_strongly_than_it_was_proven() {
    let journal = JournalError {
        kind: JournalErrorKind::Failed,
        detail: "host detail".into(),
    };
    let blocked = BlockedNotice {
        holder: Some("untrusted".into()),
        holder_state: None,
        reason: BlockedReason::Held,
    };
    let cancelled = |cause, settled| RemoteOutcome::Cancelled {
        cause,
        settled,
        recovered: false,
    };
    for (outcome, text) in [
        (
            cancelled(Some(CancelCause::Requested), true),
            "Stopped in the cloud environment (a cancel was requested).",
        ),
        (
            cancelled(Some(CancelCause::ExecLimit), true),
            "Stopped in the cloud environment (the execution limit was reached).",
        ),
        (
            cancelled(None, true),
            "Stopped in the cloud environment (the cause was not recorded).",
        ),
        (cancelled(None, false), UNCONFIRMED_CANCEL),
        (
            RemoteOutcome::NotStarted(Refusal::Blocked(blocked)),
            "Not run in the cloud environment (another call holds the environment). \
             It is not sent again.",
        ),
        (
            RemoteOutcome::NotStarted(Refusal::Rejected(RejectReason::Tool)),
            "Not run in the cloud environment (the tool is not available there). \
             It is not sent again.",
        ),
        (
            RemoteOutcome::NotSent(NotSent::Journal(journal)),
            "Not run in the cloud environment (the call could not be recorded before sending). \
             It is not sent again.",
        ),
        (
            RemoteOutcome::NotSent(NotSent::Connect("untrusted".into())),
            "Not run in the cloud environment (the environment could not be reached). \
             It is not sent again.",
        ),
        (
            RemoteOutcome::Unknown {
                reason: UnknownReason::Expired,
                observed: None,
                settled: false,
            },
            "May have run; outcome unknown (no answer arrived in time). It is not sent again.",
        ),
    ] {
        let returned = to_remote_result("shell", outcome, false);
        assert_eq!(returned.result.content, text);
        assert!(returned.result.is_error);
        // Only what is not proven stopped must survive an omitted output.
        assert_eq!(
            returned.omission_note.is_some(),
            text == UNCONFIRMED_CANCEL,
            "{text}"
        );
    }
}

#[test]
fn a_result_without_a_proven_stop_is_an_error_that_keeps_its_note() {
    let header = ["-----BEGIN ", "PRIVATE ", "KEY-----"].concat();
    let body = format!("output\n{header}\nkeymaterial");

    let settled = to_remote_result("read", completed(wire("output"), true), false);
    let unsettled = to_remote_result("read", completed(wire(&body), false), false);

    assert!(!settled.result.is_error);
    assert_eq!(settled.result.content, "output");
    assert_eq!(settled.omission_note, None);
    assert!(unsettled.result.is_error);
    assert!(!unsettled.result.content.contains("keymaterial"));
    assert!(unsettled.result.content.ends_with(UNCONFIRMED_STOP_NOTE));
    assert_eq!(unsettled.omission_note, Some(UNCONFIRMED_STOP_NOTE));
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    image::GrayImage::new(width, height)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

fn image_of(media_type: &str, bytes: &[u8]) -> WireImage {
    WireImage {
        media_type: media_type.into(),
        data_b64: base64::engine::general_purpose::STANDARD.encode(bytes),
    }
}

#[test]
fn only_a_checked_image_is_taken_over() {
    let good = png(2, 2);
    let mut oversized = good.clone();
    oversized.resize(tools::image::MAX_IMAGE_BYTES + 1, 0);
    let mut result = wire("images");
    result.images = vec![
        image_of("image/png", &good),
        image_of("image/png", b"not a png"),
        image_of("image/png", &oversized),
        image_of("image/png", &png(tools::image::MAX_IMAGE_SIDE + 1, 1)),
        image_of("image/untrusted-type", &good),
        WireImage {
            media_type: "image/png".into(),
            data_b64: "%%%".into(),
        },
    ];

    let rebuilt = to_remote_result("read", completed(result, true), false).result;

    assert_eq!(rebuilt.images.len(), 1);
    assert_eq!(rebuilt.images[0].media_type, "image/png");
    assert_eq!(rebuilt.images[0].path, None);
    assert_eq!(
        rebuilt
            .content
            .matches("[environment image dropped: ")
            .count(),
        5
    );
    assert!(!rebuilt.content.contains("untrusted-type"));
}

#[test]
fn only_typed_shell_fields_of_the_detail_are_kept() {
    let artifact = json!({"path": "/etc/passwd"});
    for (detail, kept) in [
        (
            json!({"shell": {"exit_code": 3, "timed_out_ms": 50, "header": true},
                   "output_artifact": artifact}),
            Some(json!({"shell": {"exit_code": 3, "timed_out_ms": 50, "header": true}})),
        ),
        (
            json!({"shell": {"exit_code": i64::MAX, "timed_out_ms": -1, "header": "yes",
                             "extra": "x"}}),
            Some(json!({"shell": {}})),
        ),
        (json!({"shell": "text"}), None),
        (
            json!({"output_artifact": artifact, "whole_text": "x"}),
            None,
        ),
    ] {
        let mut result = wire("out");
        result.detail = Some(detail.clone());
        result.whole_text = Some("whole".into());

        let shell = to_remote_result("shell", completed(result.clone(), true), false).result;
        let read = to_remote_result("read", completed(result, true), false).result;

        assert_eq!(shell.detail, kept, "{detail}");
        assert_eq!(read.detail, None);
        assert_eq!(shell.whole_text(), None);
    }
}

#[test]
fn only_a_settled_child_call_takes_over_its_whole_text() {
    let mut result = wire("preview");
    result.whole_text = Some("whole".into());
    let whole = |result: WireResult, settled, child| {
        to_remote_result("shell", completed(result, settled), child)
            .result
            .whole_text()
            .map(str::to_owned)
    };

    assert_eq!(whole(result.clone(), true, true).as_deref(), Some("whole"));
    assert_eq!(whole(result.clone(), true, false), None);
    assert_eq!(whole(result.clone(), false, true), None);
    let mut dropped = result.clone();
    dropped.images = vec![image_of("image/png", b"not a png")];
    assert_eq!(whole(dropped, true, true), None);
    for (length, kept) in [(MAX_WHOLE_TEXT, true), (MAX_WHOLE_TEXT + 1, false)] {
        result.whole_text = Some("x".repeat(length));
        assert_eq!(
            whole(result.clone(), true, true).is_some(),
            kept,
            "{length}"
        );
    }
}

#[test]
fn a_child_read_keeps_only_the_typed_positions_of_its_page() {
    let read = |detail| {
        let mut result = wire("page");
        result.detail = Some(detail);
        to_remote_result("read", completed(result, true), true)
            .result
            .detail
    };

    assert_eq!(
        read(
            json!({"path": "/remote/file", "offset": 1, "byte_offset": 0, "bytes_returned": 4,
                    "truncated": true, "next_offset": 2, "next_byte_offset": 3, "extra": 1})
        ),
        Some(json!({"offset": 1, "byte_offset": 0, "bytes_returned": 4,
                    "truncated": true, "next_offset": 2, "next_byte_offset": 3}))
    );
    assert_eq!(
        read(
            json!({"truncated": "yes", "offset": -1, "next_offset": "2", "next_byte_offset": null,
                    "byte_offset": 5})
        ),
        Some(json!({"byte_offset": 5}))
    );
    assert_eq!(read(json!({"media_type": "image/png"})), None);
}

#[test]
fn a_child_call_is_not_given_the_artifact_of_the_environment() {
    let path = "/remote/artifacts/out.txt";
    let content = format!("tail\n[Output artifact: {path}; captured 9 of 9 bytes; complete]");
    let mut result = wire(&content);
    result.detail = Some(json!({"output_artifact": {"path": path}}));

    let child = to_remote_result("shell", completed(result.clone(), true), true).result;
    let direct = to_remote_result("shell", completed(result.clone(), true), false).result;
    let unsettled = to_remote_result("shell", completed(result, false), true).result;

    assert_eq!(child.content, format!("tail{OUTPUT_LEFT_THERE}"));
    assert_eq!(child.detail, None);
    assert_eq!(direct.content, content);
    // The note of the unproven stop stays in front of the one `run_js` cuts from.
    assert_eq!(
        unsettled.content,
        format!("tail\n{UNCONFIRMED_STOP_NOTE}{OUTPUT_LEFT_THERE}")
    );
}
