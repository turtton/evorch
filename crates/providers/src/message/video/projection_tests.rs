use serde_json::{Value, json};

use super::*;

fn call(id: &str, name: &str, input: Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
    }
}

fn metadata_call(id: &str) -> ContentBlock {
    call(
        id,
        METADATA_CALL,
        json!({"type":"video_metadata_call","call_id":id,"execution":"client","video_id":"v1"}),
    )
}

fn text(text: &str) -> ContentBlock {
    ContentBlock::Text { text: text.into() }
}

fn result(id: &str, parts: Vec<ToolResultContent>, is_error: bool) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_call_id: id.into(),
        content: parts,
        is_error,
    }
}

fn result_text(id: &str, body: &str) -> ContentBlock {
    result(
        id,
        vec![ToolResultContent::Text { text: body.into() }],
        false,
    )
}

fn msg(role: Role, content: Vec<ContentBlock>) -> Message {
    Message { role, content }
}

fn video_part() -> ToolResultContent {
    ToolResultContent::Video {
        video_id: "v1".into(),
        media_type: "video/mp4".into(),
        source: Some("/w/clip.mp4".into()),
    }
}

fn read_clip(id: &str) -> Vec<Message> {
    vec![
        msg(
            Role::Assistant,
            vec![call(id, "read", json!({"path":"clip.mp4"}))],
        ),
        msg(
            Role::User,
            vec![result(
                id,
                vec![
                    ToolResultContent::Text {
                        text: "clip".into(),
                    },
                    video_part(),
                ],
                false,
            )],
        ),
    ]
}

fn texts(message: &Message) -> Vec<&str> {
    message
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => text.as_str(),
            other => panic!("not text: {other:?}"),
        })
        .collect()
}

#[test]
fn the_first_of_a_reserved_call_and_a_video_reference_decides_the_class() {
    assert_eq!(classify_history(&[]), HistoryVideo::Eligible);
    let plain = vec![msg(Role::User, vec![text("hi")])];
    assert_eq!(classify_history(&plain), HistoryVideo::Eligible);

    let mut older_call = vec![
        msg(Role::Assistant, vec![metadata_call("c1")]),
        msg(Role::User, vec![result_text("c1", "{}")]),
    ];
    assert_eq!(classify_history(&older_call), HistoryVideo::Unavailable);
    older_call.extend(read_clip("r1"));
    assert_eq!(
        classify_history(&older_call),
        HistoryVideo::Unavailable,
        "a later video reference does not undo an earlier ordinary call"
    );

    let mut reference_first = read_clip("r1");
    reference_first.push(msg(Role::Assistant, vec![metadata_call("c1")]));
    reference_first.push(msg(Role::User, vec![result_text("c1", "{}")]));
    assert_eq!(classify_history(&reference_first), HistoryVideo::Eligible);
    assert!(has_video_reference(&reference_first));
    assert!(!has_video_reference(&older_call[..2]));
    assert_eq!(HistoryVideo::default(), HistoryVideo::Unavailable);
}

#[test]
fn a_native_batch_becomes_text_and_the_other_results_stay_where_they_were() {
    let mut history = read_clip("r1");
    history.extend([
        msg(
            Role::Assistant,
            vec![
                text("looking"),
                call("p1", "read", json!({"path":"a.png"})),
                metadata_call("c1"),
            ],
        ),
        msg(
            Role::User,
            vec![result_text("c1", "{\"duration_seconds\":2}")],
        ),
        msg(
            Role::User,
            vec![result(
                "p1",
                vec![ToolResultContent::Image {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                    source: None,
                }],
                false,
            )],
        ),
        msg(Role::Assistant, vec![text("done")]),
    ]);
    let before = history.clone();
    let projected = project_for_unsupported_member(&history).unwrap();
    assert_eq!(history, before, "the input is never changed");

    assert_eq!(
        projected[1].content[0],
        result(
            "r1",
            vec![
                ToolResultContent::Text {
                    text: "clip".into()
                },
                ToolResultContent::Text {
                    text: "[video video/mp4: /w/clip.mp4]".into()
                },
            ],
            false
        )
    );
    assert_eq!(
        projected[2].content[0],
        text("looking"),
        "the call text goes before the remaining tool call"
    );
    assert!(
        matches!(&projected[2].content[1], ContentBlock::Text { text }
            if text.starts_with("[native video call id=c1; not available to this model]\n")
                && !text.contains("openai.video"))
    );
    assert!(matches!(&projected[2].content[2], ContentBlock::ToolUse { id, .. } if id == "p1"));
    // The image result is untouched, then the native result follows it as its own message.
    assert_eq!(projected[3], history[4]);
    assert_eq!(projected[4].role, Role::User);
    assert_eq!(
        texts(&projected[4])[..],
        ["[native video result id=c1 is_error=false]\n{\"duration_seconds\":2}"]
    );
    assert_eq!(projected[5], history[5]);
    assert_eq!(projected.len(), 6);
}

#[test]
fn without_other_results_the_native_results_take_the_first_taken_place() {
    let history = vec![
        msg(
            Role::Assistant,
            vec![metadata_call("c1"), metadata_call("c2")],
        ),
        msg(Role::User, vec![result_text("c2", "b")]),
        msg(
            Role::User,
            vec![result(
                "c1",
                vec![ToolResultContent::Text { text: "a".into() }],
                true,
            )],
        ),
        msg(Role::Assistant, vec![text("next")]),
    ];
    let projected = project_for_unsupported_member(&history).unwrap();
    assert_eq!(projected.len(), 3);
    assert_eq!(
        texts(&projected[0])
            .iter()
            .map(|t| t.lines().next().unwrap())
            .collect::<Vec<_>>(),
        [
            "[native video call id=c1; not available to this model]",
            "[native video call id=c2; not available to this model]"
        ]
    );
    assert_eq!(
        texts(&projected[1])[..],
        [
            "[native video result id=c1 is_error=true]\na",
            "[native video result id=c2 is_error=false]\nb"
        ],
        "one message, in the calls' order"
    );
    assert_eq!(projected[2], history[3]);
}

#[test]
fn a_native_call_nothing_answers_is_refused() {
    let history = vec![msg(Role::Assistant, vec![metadata_call("c1")])];
    assert_eq!(
        project_for_unsupported_member(&history),
        Err(VideoItemError::UnansweredCall {
            call_id: "c1".into()
        })
    );
}

#[test]
fn a_prefix_that_ends_after_a_response_projects_to_a_prefix() {
    let mut history = read_clip("r1");
    history.extend([
        msg(Role::Assistant, vec![metadata_call("c1")]),
        msg(Role::User, vec![result_text("c1", "{}")]),
        msg(Role::Assistant, vec![metadata_call("c2")]),
        msg(Role::User, vec![result_text("c2", "{}")]),
        msg(Role::Assistant, vec![text("done")]),
    ]);
    let whole = project_for_unsupported_member(&history).unwrap();
    for cut in [2, 4, 6] {
        let prefix = project_for_unsupported_member(&history[..cut]).unwrap();
        assert_eq!(prefix[..], whole[..prefix.len()], "cut at {cut}");
    }
}

#[test]
fn a_history_without_a_reserved_call_only_loses_its_video_notes() {
    let history = read_clip("r1");
    let projected = project_for_unsupported_member(&history).unwrap();
    assert_eq!(projected[0], history[0]);
    assert!(
        matches!(&projected[1].content[0], ContentBlock::ToolResult { content, .. }
        if content.iter().all(|part| matches!(part, ToolResultContent::Text { .. })))
    );
    let plain = vec![msg(Role::User, vec![text("hi")])];
    assert_eq!(project_for_unsupported_member(&plain).unwrap(), plain);
}
