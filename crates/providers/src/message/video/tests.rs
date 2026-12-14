use serde_json::{Value, json};

use super::*;
use crate::message::{ContentBlock, Message, Role, ToolResultContent, ToolSpec};

fn metadata_item(call_id: &str) -> Value {
    json!({"type":"video_metadata_call","id":"vmc_1","call_id":call_id,"execution":"client","video_id":"v1-abc"})
}

fn read_item(call_id: &str) -> Value {
    json!({"type":"video_read_call","id":"vrc_1","call_id":call_id,"execution":"client","video_id":"v1-abc",
        "start_seconds":0,"end_seconds":2,"modalities":["frames"],"frames":{"fps":2},"compression":0.05})
}

fn call(id: &str, name: &str, input: Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
    }
}

fn metadata_call(id: &str) -> ContentBlock {
    call(id, METADATA_CALL, metadata_item(id))
}

fn read_call(id: &str) -> ContentBlock {
    call(id, READ_CALL, read_item(id))
}

fn text_result(id: &str, text: &str) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_call_id: id.into(),
        content: vec![ToolResultContent::Text { text: text.into() }],
        is_error: false,
    }
}

fn message(role: Role, content: Vec<ContentBlock>) -> Message {
    Message { role, content }
}

fn assistant(content: Vec<ContentBlock>) -> Message {
    message(Role::Assistant, content)
}

fn user(content: Vec<ContentBlock>) -> Message {
    message(Role::User, content)
}

fn answered_pair() -> Vec<Message> {
    vec![
        assistant(vec![metadata_call("c1")]),
        user(vec![text_result("c1", "{}")]),
    ]
}

#[test]
fn declaration_is_recognized_only_in_its_exact_form() {
    let declaration = declaration();
    assert!(is_declaration(&declaration));
    assert!(declares(std::slice::from_ref(&declaration)));
    let mut other_schema = declaration.clone();
    other_schema.input_schema = json!({"type":"object"});
    assert!(!is_declaration(&other_schema));
    let mut other_name = declaration;
    other_name.name = "openai.video_read2".into();
    assert!(!declares(&[other_name]));
    assert_eq!(
        comparison_definition(),
        json!({"name":"openai.video_read","type":"video_read","execution":"client"})
    );
}

#[test]
fn parse_call_reads_metadata_and_read_items() {
    let metadata = parse_call("c1", METADATA_CALL, &metadata_item("c1")).unwrap();
    assert_eq!(metadata.kind, NativeCallKind::Metadata);
    assert_eq!(metadata.video_id, "v1-abc");
    assert!(metadata.read.is_none());

    let mut item = read_item("c2");
    item["frames"] = json!({"fps":1.5,"size":{"width":768,"height":432},"crop":{"x":0}});
    let read = parse_call("c2", READ_CALL, &item).unwrap();
    assert_eq!(
        read.read,
        Some(ReadArgs {
            start_seconds: 0.0,
            end_seconds: Some(2.0),
            fps: Some(1.5),
            size: Some((768, 432)),
            crop_requested: true,
            frames_requested: true,
        })
    );
    let mut audio_only = read_item("c3");
    audio_only["modalities"] = json!(["audio"]);
    let parsed = parse_call("c3", READ_CALL, &audio_only).unwrap();
    assert!(!parsed.read.unwrap().frames_requested);
}

#[test]
fn parse_call_refuses_items_that_are_not_what_their_name_says() {
    let cases: Vec<(&str, &str, Value, &str)> = vec![
        ("c1", "read", metadata_item("c1"), "name"),
        ("c1", METADATA_CALL, json!("x"), "item"),
        ("c1", METADATA_CALL, read_item("c1"), "type"),
        (
            "c1",
            METADATA_CALL,
            json!({"type":"video_metadata_call","call_id":"c1","execution":"server","video_id":"v"}),
            "execution",
        ),
        ("c1", METADATA_CALL, metadata_item("other"), "call_id"),
        (
            "c1",
            METADATA_CALL,
            json!({"type":"video_metadata_call","call_id":"c1","execution":"client"}),
            "video_id",
        ),
    ];
    for (id, name, input, reason) in cases {
        assert_eq!(
            parse_call(id, name, &input),
            Err(VideoItemError::Malformed {
                call_id: id.into(),
                reason
            }),
            "{reason}"
        );
    }
    let mut bad_size = read_item("c1");
    bad_size["frames"] = json!({"size":[768,432]});
    assert!(matches!(
        parse_call("c1", READ_CALL, &bad_size),
        Err(VideoItemError::Malformed { reason: "size", .. })
    ));
    let mut bad_start = read_item("c1");
    bad_start["start_seconds"] = json!("0");
    assert!(matches!(
        parse_call("c1", READ_CALL, &bad_start),
        Err(VideoItemError::Malformed {
            reason: "start_seconds",
            ..
        })
    ));
}

#[test]
fn validate_batch_accepts_an_unanswered_authorized_response() {
    let response = assistant(vec![metadata_call("c1"), read_call("c2")]);
    assert_eq!(validate_batch(&[], &response, true), Ok(()));
    assert_eq!(
        validate_batch(&[], &response, false),
        Err(VideoItemError::Unauthorized {
            call_id: "c1".into()
        })
    );
    let plain = assistant(vec![call("p1", "read", json!({}))]);
    assert_eq!(validate_batch(&[], &plain, false), Ok(()));
}

#[test]
fn validate_batch_refuses_reused_ids_and_malformed_items() {
    let in_response = assistant(vec![metadata_call("c1"), call("c1", "read", json!({}))]);
    assert_eq!(
        validate_batch(&[], &in_response, true),
        Err(VideoItemError::DuplicateId {
            call_id: "c1".into()
        })
    );
    let history = vec![assistant(vec![call("c1", "read", json!({}))])];
    assert_eq!(
        validate_batch(&history, &assistant(vec![metadata_call("c1")]), true),
        Err(VideoItemError::DuplicateId {
            call_id: "c1".into()
        })
    );
    let malformed = assistant(vec![call("c1", METADATA_CALL, json!({"type":"x"}))]);
    assert!(matches!(
        validate_batch(&[], &malformed, true),
        Err(VideoItemError::Malformed { .. })
    ));
}

#[test]
fn validate_history_checks_form_ids_and_the_order_of_results() {
    assert_eq!(validate_history(&answered_pair()), Ok(()));
    assert_eq!(
        validate_history(&answered_pair()[..1]),
        Ok(()),
        "a running batch is fine for a restored history"
    );
    let before = vec![
        user(vec![text_result("c1", "{}")]),
        assistant(vec![metadata_call("c1")]),
    ];
    assert_eq!(
        validate_history(&before),
        Err(VideoItemError::OrphanResult {
            call_id: "c1".into()
        })
    );
    let mut twice = answered_pair();
    twice.push(user(vec![text_result("c1", "{}")]));
    assert_eq!(
        validate_history(&twice),
        Err(VideoItemError::DuplicateResult {
            call_id: "c1".into()
        })
    );
    let reused = vec![
        assistant(vec![metadata_call("c1")]),
        assistant(vec![call("c1", "read", json!({}))]),
    ];
    assert_eq!(
        validate_history(&reused),
        Err(VideoItemError::DuplicateId {
            call_id: "c1".into()
        })
    );
    let malformed = vec![assistant(vec![call("c1", READ_CALL, json!({}))])];
    assert!(matches!(
        validate_history(&malformed),
        Err(VideoItemError::Malformed { .. })
    ));
}

#[test]
fn validate_request_history_needs_exactly_one_result_in_the_right_roles() {
    assert_eq!(validate_request_history(&answered_pair()), Ok(()));
    assert_eq!(
        validate_request_history(&answered_pair()[..1]),
        Err(VideoItemError::UnansweredCall {
            call_id: "c1".into()
        })
    );
    let mut twice = answered_pair();
    twice.push(user(vec![text_result("c1", "{}")]));
    assert_eq!(
        validate_request_history(&twice),
        Err(VideoItemError::DuplicateResult {
            call_id: "c1".into()
        })
    );
    let role = |messages: Vec<Message>| {
        assert_eq!(
            validate_request_history(&messages),
            Err(VideoItemError::Malformed {
                call_id: "c1".into(),
                reason: "role"
            })
        );
    };
    role(vec![
        user(vec![metadata_call("c1")]),
        user(vec![text_result("c1", "{}")]),
    ]);
    role(vec![
        message(Role::System, vec![metadata_call("c1")]),
        user(vec![text_result("c1", "{}")]),
    ]);
    role(vec![
        assistant(vec![metadata_call("c1")]),
        message(Role::System, vec![text_result("c1", "{}")]),
    ]);
    role(vec![
        assistant(vec![metadata_call("c1")]),
        assistant(vec![text_result("c1", "{}")]),
    ]);
    role(vec![
        user(vec![text_result("c1", "{}")]),
        assistant(vec![metadata_call("c1")]),
    ]);
    role(vec![assistant(vec![
        metadata_call("c1"),
        text_result("c1", "{}"),
    ])]);
}

#[test]
fn check_unsupported_refuses_exactly_the_declaration() {
    let mut request: crate::ChatRequest =
        serde_json::from_value(json!({"model":"m","messages":[]})).unwrap();
    assert!(check_unsupported(&request).is_ok());
    request.tools = vec![declaration()];
    assert!(matches!(
        check_unsupported(&request),
        Err(crate::ProviderError::Request(detail)) if detail == "video_read: declaration_unsupported"
    ));
}

fn plain_tool() -> ToolSpec {
    ToolSpec {
        name: "read".into(),
        description: "d".into(),
        description_overridden: false,
        codex_nullable_closed_v1: false,
        input_schema: json!({"type":"object"}),
    }
}

fn mixed_history() -> Vec<Message> {
    vec![
        user(vec![ContentBlock::Text {
            text: "look".into(),
        }]),
        assistant(vec![
            call("p1", "read", json!({"path":"a.png"})),
            read_call("c1"),
        ]),
        user(vec![
            ContentBlock::ToolResult {
                tool_call_id: "p1".into(),
                content: vec![ToolResultContent::Image {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                    source: None,
                }],
                is_error: false,
            },
            ContentBlock::ToolResult {
                tool_call_id: "c1".into(),
                content: vec![
                    ToolResultContent::Text {
                        text: r#"{"frames":[{"timestamp_seconds":0}]}"#.into(),
                    },
                    ToolResultContent::Image {
                        media_type: "image/jpeg".into(),
                        data: "BBBB".into(),
                        source: None,
                    },
                ],
                is_error: false,
            },
        ]),
        assistant(vec![call("p2", "read", json!({"path":"b.png"}))]),
        user(vec![ContentBlock::ToolResult {
            tool_call_id: "p2".into(),
            content: vec![ToolResultContent::Image {
                media_type: "image/png".into(),
                data: "CCCC".into(),
                source: None,
            }],
            is_error: false,
        }]),
    ]
}

#[test]
fn textualize_projects_video_batches_and_keeps_everything_else() {
    let history = mixed_history();
    let projected = textualize_batches(
        &history,
        &[plain_tool()],
        TextProjectionUse::UnsupportedFork,
    )
    .unwrap();
    assert_eq!(projected.len(), history.len());
    assert_eq!(projected[0], history[0]);
    assert_eq!(projected[3], history[3]);
    assert_eq!(
        projected[4], history[4],
        "an image of a batch without video stays an image"
    );
    for index in [1, 2] {
        for block in &projected[index].content {
            let ContentBlock::Text { text } = block else {
                panic!("a projected block is text: {block:?}");
            };
            assert!(!text.contains("data:"));
            assert!(!text.contains("AAAA") && !text.contains("BBBB"));
        }
    }
    let ContentBlock::Text { text } = &projected[2].content[0] else {
        unreachable!()
    };
    assert_eq!(
        text,
        "[tool result id=p1 is_error=false]\n[image image/png]"
    );
}

#[test]
fn textualize_refuses_a_declared_request_and_never_changes_its_input() {
    let history = mixed_history();
    let before = history.clone();
    assert_eq!(
        textualize_batches(
            &history,
            &[declaration()],
            TextProjectionUse::IndependentSummary
        ),
        Err(TextProjectionRefused)
    );
    let first = textualize_batches(&history, &[], TextProjectionUse::IndependentSummary).unwrap();
    let second = textualize_batches(&history, &[], TextProjectionUse::IndependentSummary).unwrap();
    assert_eq!(first, second);
    assert_eq!(history, before);
}

#[test]
fn textualize_of_a_prefix_is_a_prefix_of_the_textualization() {
    let history = mixed_history();
    let whole = textualize_batches(&history, &[], TextProjectionUse::UnsupportedFork).unwrap();
    for cut in [2, 3, 4] {
        let prefix =
            textualize_batches(&history[..cut], &[], TextProjectionUse::UnsupportedFork).unwrap();
        assert_eq!(prefix[..], whole[..prefix.len()], "cut at {cut}");
    }
}

#[test]
fn evidence_block_drops_native_state_and_describes_tool_blocks() {
    assert_eq!(
        evidence_block(&ContentBlock::Compaction {
            encrypted_content: "x".into(),
            origin: None
        }),
        None
    );
    assert_eq!(
        evidence_block(&ContentBlock::Text { text: "t".into() }),
        Some(ContentBlock::Text { text: "t".into() })
    );
    assert_eq!(
        evidence_block(&ContentBlock::ToolResult {
            tool_call_id: "c".into(),
            content: vec![
                ToolResultContent::Text { text: "a".into() },
                ToolResultContent::Video {
                    video_id: "v1".into(),
                    media_type: "video/mp4".into(),
                    source: Some("/w/a.mp4".into()),
                },
            ],
            is_error: true,
        }),
        Some(ContentBlock::Text {
            text: "[tool result id=c is_error=true]\na\n[video video/mp4: /w/a.mp4]".into()
        })
    );
}

#[test]
fn video_content_round_trips_and_leaves_other_serializations_alone() {
    let video = ToolResultContent::Video {
        video_id: "v1".into(),
        media_type: "video/webm".into(),
        source: None,
    };
    let value = serde_json::to_value(&video).unwrap();
    assert_eq!(
        value,
        json!({"type":"video","video_id":"v1","media_type":"video/webm"})
    );
    assert_eq!(
        serde_json::from_value::<ToolResultContent>(value).unwrap(),
        video
    );
    assert_eq!(
        serde_json::to_value(ToolResultContent::Text { text: "t".into() }).unwrap(),
        json!({"type":"text","text":"t"})
    );
    assert_eq!(
        serde_json::to_value(ToolResultContent::Image {
            media_type: "image/png".into(),
            data: "AA".into(),
            source: None
        })
        .unwrap(),
        json!({"type":"image","media_type":"image/png","data":"AA"})
    );
    assert_eq!(video.text_or_image_note(), "[video video/webm]");
    let stripped = ContentBlock::ToolResult {
        tool_call_id: "c".into(),
        content: vec![video],
        is_error: false,
    }
    .without_image_data();
    assert_eq!(
        stripped,
        ContentBlock::ToolResult {
            tool_call_id: "c".into(),
            content: vec![ToolResultContent::Text {
                text: "[video video/webm]".into()
            }],
            is_error: false
        }
    );
}
