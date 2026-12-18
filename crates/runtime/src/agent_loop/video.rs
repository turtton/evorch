//! Native `video_read` in the agent loop: which responses are accepted, and the execution of
//! the reserved calls they hold.
//!
//! A response is judged before it joins the history ([`check_response`]); a refusal ends the
//! turn through `finish_error` and leaves the history untouched, so the run is continued like
//! after any other error. Only the ids a response was confirmed to hold are ever executed,
//! through the video access of this run and never through the tool executor.

use std::collections::BTreeSet;
use std::sync::Arc;

use providers::message::video::{self, HistoryVideo, NativeCallKind, VideoItemError};
use providers::{ContentBlock, Message, ToolResultContent};
use serde_json::Value;
use tools::ToolResult;
use tools::video::{BATCH_DATA_URL_BUDGET, FrameRequest, VideoAccess, VideoStore, data_url_len};

/// What a run keeps of video reading. Nothing of it is stored with the run.
#[derive(Default)]
pub(crate) struct VideoRun {
    /// The run's opened videos. `None` when the run has no sandbox of its own.
    pub(crate) store: Option<Arc<VideoStore>>,
    /// Whether the request that produced the response being run offered video reading.
    pub(crate) declared: bool,
    /// The reserved calls of that response, once it was accepted. Only these run.
    pub(crate) native_calls: BTreeSet<String>,
    /// A benchmark run (recording or replaying): it has no video access, so nothing about
    /// video reading is offered to it and its wire is what it was without this feature.
    pub(crate) benchmark: bool,
}

impl VideoRun {
    /// What a request of this run says about its history: a benchmark run offers no video.
    pub(crate) fn history(&self, messages: &[Message]) -> HistoryVideo {
        if self.benchmark {
            HistoryVideo::Unavailable
        } else {
            video::classify_history(messages)
        }
    }

    /// Whether `id` named under `name` is a call this run may execute natively.
    pub(crate) fn is_native(&self, id: &str, name: &str) -> bool {
        video::is_reserved_name(name) && self.native_calls.contains(id)
    }

    /// The access the tools of one batch share: the run's store and what is left of the
    /// data URL budget after the images the history already holds.
    pub(crate) fn access(&self, history: &[Message]) -> Option<VideoAccess> {
        let held: u64 = history
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => Some(content),
                _ => None,
            })
            .flatten()
            .map(|part| match part {
                ToolResultContent::Image {
                    media_type, data, ..
                } => data_url_len(media_type, data.len() as u64),
                _ => 0,
            })
            .sum();
        self.store.as_ref().map(|store| {
            VideoAccess::new(
                Arc::clone(store),
                BATCH_DATA_URL_BUDGET.saturating_sub(held),
            )
        })
    }
}

/// Judges a response that arrived, in the order of the plan: whether video reading was
/// offered (`declared`) and the run still is eligible with a video it opened, then the
/// reserved calls (authorization, form, ids), then the ids of the history's native calls.
/// Returns the ids of the reserved calls to execute.
///
/// # Errors
/// The [`VideoItemError`] that refuses the whole response.
pub(crate) fn check_response(
    raw: &[Message],
    response: &Message,
    declared: bool,
) -> Result<BTreeSet<String>, VideoItemError> {
    let history = video::classify_history(raw);
    let authorized =
        declared && history == HistoryVideo::Eligible && video::has_video_reference(raw);
    video::validate_batch(raw, response, authorized)?;
    if history == HistoryVideo::Eligible {
        check_reused_native_ids(raw, response)?;
    }
    Ok(response
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, .. } if video::is_reserved_name(name) => {
                Some(id.clone())
            }
            _ => None,
        })
        .collect())
}

/// Refuses a response that gives any call, of whatever name, the id of a native call the
/// history already holds: the wire would answer two calls with one result.
///
/// # Errors
/// [`VideoItemError::DuplicateId`] for the first such id.
pub(crate) fn check_reused_native_ids(
    raw: &[Message],
    response: &Message,
) -> Result<(), VideoItemError> {
    let native: BTreeSet<&str> = raw
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, .. } if video::is_reserved_name(name) => {
                Some(id.as_str())
            }
            _ => None,
        })
        .collect();
    for block in &response.content {
        if let ContentBlock::ToolUse { id, .. } = block
            && native.contains(id.as_str())
        {
            return Err(VideoItemError::DuplicateId {
                call_id: id.clone(),
            });
        }
    }
    Ok(())
}

/// The reason a refused response ends the turn with. Fixed text; it never reaches the model.
pub(crate) fn refusal_reason(error: &VideoItemError) -> String {
    let (head, explanation) = match error {
        VideoItemError::Unauthorized { .. } => (
            error.to_string(),
            "The model called a reserved native video item that this run could not accept: video reading was not offered for this request, or no video had been read in this run yet.",
        ),
        VideoItemError::DuplicateId { .. } => (
            error.to_string(),
            "The response used a tool call ID that another call of this response or of the history already uses, and at least one of them is a native video call.",
        ),
        VideoItemError::Malformed { reason, .. } => (
            format!("{error} ({reason})"),
            "The model returned a native video item in a form this run cannot accept.",
        ),
        _ => (
            error.to_string(),
            "The model returned a native video item in a form this run cannot accept.",
        ),
    };
    format!(
        "{head}. {explanation} The response was not added to the history and no tool ran. Continue or send a new message to go on in this run."
    )
}

/// Runs one confirmed reserved call. The result is shaped as the history keeps it: the
/// facts as text for a metadata call, the timestamps as text and the frames as images for a
/// read.
pub(crate) async fn execute_native(
    access: Option<&VideoAccess>,
    id: &str,
    name: &str,
    input: &Value,
) -> ToolResult {
    let call = match video::parse_call(id, name, input) {
        Ok(call) => call,
        Err(error) => {
            return ToolResult::error(match &error {
                VideoItemError::Malformed { reason, .. } => {
                    format!("{error} ({reason})")
                }
                _ => error.to_string(),
            });
        }
    };
    let Some(access) = access else {
        return ToolResult::error("Video processing is unavailable in this run.");
    };
    match (call.kind, call.read) {
        (NativeCallKind::Metadata, _) => access.metadata(&call.video_id).await,
        (NativeCallKind::Read, Some(read)) => {
            access
                .read_frames(
                    &call.video_id,
                    &FrameRequest {
                        start_seconds: read.start_seconds,
                        end_seconds: read.end_seconds,
                        fps: read.fps,
                        size: read.size,
                        crop_requested: read.crop_requested,
                        frames_requested: read.frames_requested,
                    },
                )
                .await
        }
        (NativeCallKind::Read, None) => {
            ToolResult::error(format!("video_read: malformed call_id={id} (item)"))
        }
    }
}

/// [`execute_native`] that gives way to a Stop or Cancel of the run. The interrupted call's
/// future is dropped, which is what the video operation is built for: its own task kills the
/// child's process group and returns the reservation, so nothing outlives the call.
pub(crate) async fn execute_native_until_interrupted(
    cancel: &mut tokio::sync::watch::Receiver<crate::state::RunInterrupt>,
    access: Option<&VideoAccess>,
    id: &str,
    name: &str,
    input: &Value,
) -> ToolResult {
    run_until_interrupted(cancel, execute_native(access, id, name, input)).await
}

async fn run_until_interrupted(
    cancel: &mut tokio::sync::watch::Receiver<crate::state::RunInterrupt>,
    work: impl std::future::Future<Output = ToolResult>,
) -> ToolResult {
    tokio::select! {
        biased;
        interrupt = cancel.wait_for(|interrupt| interrupt.is_interrupted()) => {
            let reason = match interrupt.ok().and_then(|value| value.kind()) {
                Some(crate::state::InterruptKind::Stop) => "stopped",
                _ => "cancelled",
            };
            ToolResult::error(reason)
        }
        result = work => result,
    }
}

#[cfg(test)]
mod tests {
    use providers::Role;
    use serde_json::json;

    use super::*;

    fn text(text: &str) -> ContentBlock {
        ContentBlock::Text { text: text.into() }
    }

    fn call(id: &str, name: &str, input: Value) -> ContentBlock {
        ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        }
    }

    fn item(id: &str) -> Value {
        json!({"type":"video_metadata_call","call_id":id,"execution":"client","video_id":"v1"})
    }

    fn assistant(content: Vec<ContentBlock>) -> Message {
        Message {
            role: Role::Assistant,
            content,
        }
    }

    fn user(content: Vec<ContentBlock>) -> Message {
        Message {
            role: Role::User,
            content,
        }
    }

    fn answered(id: &str) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_call_id: id.into(),
            content: vec![ToolResultContent::Text { text: "ok".into() }],
            is_error: false,
        }
    }

    fn opened() -> Vec<Message> {
        vec![
            assistant(vec![call("r1", "read", json!({"path":"c.mp4"}))]),
            user(vec![ContentBlock::ToolResult {
                tool_call_id: "r1".into(),
                content: vec![ToolResultContent::Video {
                    video_id: "v1".into(),
                    media_type: "video/mp4".into(),
                    source: None,
                }],
                is_error: false,
            }]),
        ]
    }

    fn with_native(mut history: Vec<Message>, id: &str) -> Vec<Message> {
        history.push(assistant(vec![call(id, video::METADATA_CALL, item(id))]));
        history.push(user(vec![answered(id)]));
        history
    }

    fn ordinary(history: &mut Vec<Message>, id: &str) {
        history.push(assistant(vec![call(id, "grep", json!({}))]));
        history.push(user(vec![answered(id)]));
    }

    fn native_response(id: &str) -> Message {
        assistant(vec![call(id, video::METADATA_CALL, item(id))])
    }

    fn plain_response(id: &str) -> Message {
        assistant(vec![call(id, "grep", json!({}))])
    }

    #[test]
    fn a_native_call_runs_only_when_offered_eligible_and_after_a_video_was_opened() {
        let response = native_response("c2");
        for (raw, declared, accepted) in [
            (opened(), true, true),
            (opened(), false, false),
            (vec![user(vec![text("hi")])], true, false),
            (Vec::new(), true, false),
        ] {
            let outcome = check_response(&raw, &response, declared);
            assert_eq!(
                outcome.is_ok(),
                accepted,
                "declared={declared}: {outcome:?}"
            );
            if accepted {
                assert_eq!(outcome.unwrap(), BTreeSet::from(["c2".to_owned()]));
            } else {
                assert_eq!(
                    outcome,
                    Err(VideoItemError::Unauthorized {
                        call_id: "c2".into()
                    })
                );
            }
        }
        let mut unavailable = vec![
            assistant(vec![call("old", video::METADATA_CALL, item("old"))]),
            user(vec![answered("old")]),
        ];
        unavailable.extend(opened());
        assert!(matches!(
            check_response(&unavailable, &response, true),
            Err(VideoItemError::Unauthorized { .. })
        ));
    }

    #[test]
    fn an_id_a_native_call_holds_is_never_used_again() {
        let mut raw = with_native(opened(), "c1");
        for (response, name) in [
            (native_response("c1"), "native"),
            (plain_response("c1"), "ordinary"),
        ] {
            for declared in [true, false] {
                let expected = if name == "native" && !declared {
                    VideoItemError::Unauthorized {
                        call_id: "c1".into(),
                    }
                } else {
                    VideoItemError::DuplicateId {
                        call_id: "c1".into(),
                    }
                };
                assert_eq!(
                    check_response(&raw, &response, declared),
                    Err(expected),
                    "{name} declared={declared}"
                );
            }
        }
        ordinary(&mut raw, "g1");
        assert!(check_response(&raw, &plain_response("g2"), false).is_ok());
    }

    #[test]
    fn an_ordinary_id_a_native_response_reuses_is_a_duplicate_only_when_authorized() {
        let mut raw = opened();
        ordinary(&mut raw, "g1");
        for (declared, expected) in [
            (
                true,
                VideoItemError::DuplicateId {
                    call_id: "g1".into(),
                },
            ),
            (
                false,
                VideoItemError::Unauthorized {
                    call_id: "g1".into(),
                },
            ),
        ] {
            assert_eq!(
                check_response(&raw, &native_response("g1"), declared),
                Err(expected)
            );
        }
        assert!(check_response(&raw, &plain_response("g1"), true).is_ok());
    }

    #[test]
    fn an_unavailable_history_keeps_the_rules_of_ordinary_calls() {
        let mut raw = vec![
            assistant(vec![call("old", video::METADATA_CALL, item("old"))]),
            user(vec![answered("old")]),
        ];
        assert_eq!(video::classify_history(&raw), HistoryVideo::Unavailable);
        raw.extend(opened());
        assert!(check_response(&raw, &plain_response("old"), true).is_ok());
    }

    #[test]
    fn a_malformed_native_item_is_refused() {
        let raw = opened();
        let response = assistant(vec![call(
            "c2",
            video::METADATA_CALL,
            json!({"type":"video_metadata_call","call_id":"other","execution":"client","video_id":"v1"}),
        )]);
        assert!(matches!(
            check_response(&raw, &response, true),
            Err(VideoItemError::Malformed { .. })
        ));
    }

    #[test]
    fn the_refusal_is_a_fixed_text_that_names_the_code_and_the_call() {
        let reason = refusal_reason(&VideoItemError::Unauthorized {
            call_id: "c9".into(),
        });
        assert!(
            reason.starts_with("video_read: unauthorized call_id=c9. "),
            "{reason}"
        );
        assert!(reason.contains("The response was not added to the history and no tool ran."));
        let reason = refusal_reason(&VideoItemError::Malformed {
            call_id: "c9".into(),
            reason: "item",
        });
        assert!(
            reason.starts_with("video_read: malformed call_id=c9 (item). "),
            "{reason}"
        );
    }

    #[test]
    fn only_a_confirmed_reserved_call_is_native_and_a_run_without_a_store_has_no_access() {
        let mut run = VideoRun::default();
        assert!(run.access(&[]).is_none());
        assert!(!run.is_native("c1", video::METADATA_CALL));
        run.native_calls.insert("c1".into());
        assert!(run.is_native("c1", video::READ_CALL));
        assert!(!run.is_native("c1", "read"));
        assert!(!run.is_native("c2", video::READ_CALL));
    }

    struct Dropped(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn a_stop_or_cancel_ends_a_native_call_and_drops_its_work() {
        for (interrupt, reason) in [
            (crate::state::RunInterrupt::Stop, "stopped"),
            (crate::state::RunInterrupt::Cancel, "cancelled"),
        ] {
            let (sender, mut receiver) =
                tokio::sync::watch::channel(crate::state::RunInterrupt::None);
            let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let guard = Dropped(Arc::clone(&dropped));
            let (started, entered) = tokio::sync::oneshot::channel();
            let work = async move {
                let _guard = guard;
                let _ = started.send(());
                std::future::pending::<ToolResult>().await
            };
            let waiting =
                tokio::spawn(async move { run_until_interrupted(&mut receiver, work).await });
            entered.await.unwrap();
            assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));
            sender.send(interrupt).unwrap();
            let result = waiting.await.unwrap();
            assert!(result.is_error);
            assert_eq!(result.content, reason);
            assert!(
                dropped.load(std::sync::atomic::Ordering::SeqCst),
                "the call's future was dropped"
            );
        }
    }

    #[tokio::test]
    async fn a_native_call_that_nothing_interrupts_returns_its_result() {
        let (_sender, mut receiver) = tokio::sync::watch::channel(crate::state::RunInterrupt::None);
        let result =
            run_until_interrupted(&mut receiver, async { ToolResult::success("done") }).await;
        assert_eq!(result.content, "done");
        assert!(!result.is_error);
    }
}
