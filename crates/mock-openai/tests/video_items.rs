use mock_openai::ScriptedResponse;
use mock_openai::cache_contract::{CacheProtocol, assert_append_only};
use serde_json::{Value, json};

fn request(input: Vec<Value>) -> Value {
    json!({"model":"m","input":input,"tools":[{"type":"video_read","execution":"client"}]})
}

fn accepted(item: Value) -> bool {
    let request = request(vec![item]);
    assert_append_only(CacheProtocol::Codex, &request, &request).is_ok()
}

fn read_call() -> Value {
    json!({"type":"video_read_call","id":"vrc_1","call_id":"c1","execution":"client","video_id":"v1",
        "start_seconds":0,"end_seconds":2})
}

#[test]
fn the_contract_accepts_well_formed_video_items() {
    assert!(accepted(read_call()));
    assert!(accepted(
        json!({"type":"video_metadata_call","call_id":"c1","execution":"client","video_id":"v1"})
    ));
    assert!(accepted(
        json!({"type":"video_metadata_call_output","call_id":"c1","execution":"client",
            "output":{"duration_seconds":2.0}})
    ));
    assert!(accepted(
        json!({"type":"video_read_call_output","call_id":"c1","execution":"client",
            "status":"completed","output":"the video could not be read"})
    ));
}

#[test]
fn the_contract_rejects_malformed_or_server_side_video_items() {
    let mut cases = Vec::new();
    for (key, value) in [
        ("call_id", json!(null)),
        ("call_id", json!("")),
        ("video_id", json!(null)),
        ("execution", json!("server")),
    ] {
        let mut item = read_call();
        item[key] = value;
        cases.push(item);
    }
    let mut missing_execution = read_call();
    missing_execution
        .as_object_mut()
        .unwrap()
        .remove("execution");
    cases.push(missing_execution);
    for output in [json!(null), json!(7), json!([1])] {
        cases.push(json!({"type":"video_read_call_output","call_id":"c1","execution":"client","output":output}));
    }
    cases.push(json!({"type":"video_read_call_output","execution":"client","output":"x"}));
    cases.push(json!({"type":"video_metadata_call_output","call_id":"c1","execution":"server","output":"x"}));
    cases.push(
        json!({"type":"video_unknown_call","call_id":"c1","execution":"client","video_id":"v"}),
    );
    for item in cases {
        assert!(!accepted(item.clone()), "{item}");
    }
}

#[test]
fn a_video_call_streams_as_added_then_done_before_completion() {
    let item = read_call();
    let frames = ScriptedResponse::video_call("resp_1", "m", 1, item.clone()).responses_frames();
    let events: Vec<Value> = frames
        .iter()
        .map(|frame| {
            let data = frame.split("data: ").nth(1).unwrap().trim_end();
            serde_json::from_str(data).unwrap()
        })
        .collect();
    let types: Vec<_> = events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            "response.created",
            "response.output_item.added",
            "response.output_item.done",
            "response.completed"
        ]
    );
    for event in &events[1..3] {
        assert_eq!(event["output_index"], 1);
        assert_eq!(event["item"], item);
    }
    let chat = ScriptedResponse::video_call("resp_1", "m", 0, item).to_non_streaming_json();
    assert_eq!(chat["choices"][0]["message"]["content"], "");
    assert_eq!(chat["choices"][0]["finish_reason"], "stop");
}
