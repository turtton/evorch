//! `CursorToolObservation` is record-only: every test checks both the diagnostic and
//! that the response and the bytes sent to Cursor are what they were without it.
use super::*;
use event_bus::{DiagnosticEvent, DiagnosticSeverity, event::diagnostic_codes};
use futures_util::FutureExt;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const SENTINELS: [&str; 9] = [
    "TEXT-SECRET",
    "ARG-SECRET",
    "PATH-SECRET",
    "COMMAND-SECRET",
    "NAME-SECRET",
    "ENVELOPE-SECRET",
    "CALL-SECRET",
    "MODEL-CALL-SECRET",
    "EXEC-ID-SECRET",
];

struct Observed {
    result: Result<ChatResponse, ProviderError>,
    diagnostics: Vec<DiagnosticEvent>,
    /// The message of every BidiAppend, in send order.
    appends: Vec<Vec<u8>>,
}

async fn run(frames: Vec<Proto>, with_bus: bool) -> Observed {
    run_request(frames, with_bus, request(), token()).await
}

async fn run_request(
    frames: Vec<Proto>,
    with_bus: bool,
    request: ChatRequest,
    credentials: CursorTokenBundle,
) -> Observed {
    let server = MockServer::start().await;
    Mock::given(path("/agent.v1.AgentService/RunSSE"))
        .respond_with(response(frames))
        .mount(&server)
        .await;
    Mock::given(path("/aiserver.v1.BidiService/BidiAppend"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let store = Arc::new(InMemoryCursorTokenStore::new());
    store.save(&credentials).unwrap();
    let bus = Arc::new(event_bus::EventBus::new(256));
    let mut receiver = bus.subscribe();
    let client = CursorClient::new(
        CursorConfig {
            base_url: server.uri(),
            event_bus: with_bus.then_some(bus),
        },
        store,
    )
    .unwrap();
    let result = client.send(&ProviderAuth::new(""), &request).await;
    let mut diagnostics = Vec::new();
    while let Some(Ok(event)) = receiver.recv().now_or_never() {
        if let event_bus::EventKind::Diagnostic(diagnostic) = event.kind
            && diagnostic.code == diagnostic_codes::CURSOR_TOOL_OBSERVATION
        {
            diagnostics.push(diagnostic);
        }
    }
    let appends = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().ends_with("/BidiAppend"))
        .map(|r| child(&r.body, 4).to_vec())
        .collect();
    Observed {
        result,
        diagnostics,
        appends,
    }
}

fn interaction(update: Proto) -> Proto {
    Proto::new().message(1, update)
}
fn text_delta(text: &str) -> Proto {
    interaction(Proto::new().message(1, Proto::new().string(1, text)))
}
fn reasoning_delta(text: &str) -> Proto {
    interaction(Proto::new().message(4, Proto::new().string(1, text)))
}
/// A tool-call start (2) or complete (3) notice.
pub(super) fn notice(number: u32, envelope: &str, call: Proto, model_call: &str) -> Proto {
    let mut update = Proto::new().string(1, envelope).message(2, call);
    if !model_call.is_empty() {
        update = update.string(3, model_call);
    }
    interaction(Proto::new().message(number, update))
}
fn partial(envelope: &str, arguments: &str, model_call: &[u8]) -> Proto {
    interaction(
        Proto::new().message(
            7,
            Proto::new()
                .string(1, envelope)
                .string(3, arguments)
                .bytes(4, model_call),
        ),
    )
}
fn delta(envelope: &str, model_call: &[u8]) -> Proto {
    interaction(
        Proto::new().message(
            15,
            Proto::new()
                .string(1, envelope)
                .message(2, Proto::new())
                .bytes(3, model_call),
        ),
    )
}
pub(super) fn mcp_call(name: &str, id: &str) -> Proto {
    let args = Proto::new().string(1, name).string(3, id).string(5, name);
    Proto::new().message(15, Proto::new().message(1, args))
}
fn mcp_call_without_id(name: &str) -> Proto {
    let args = Proto::new().string(1, name).string(5, name);
    Proto::new().message(15, Proto::new().message(1, args))
}
fn read_call(id: &str) -> Proto {
    Proto::new()
        .message(8, Proto::new().message(1, Proto::new().string(1, "x")))
        .string(57, id)
}
fn exec(id: u64, message: Proto) -> Proto {
    Proto::new().message(
        2,
        message
            .integer(1, id)
            .string(15, &format!("EXEC-ID-SECRET-{id}")),
    )
}
fn exec_mcp(id: u64, name: &str, call_id: &str, probe: bool) -> Proto {
    let mut args = Proto::new()
        .string(1, name)
        .string(3, call_id)
        .string(5, name)
        .message(
            2,
            Proto::new()
                .string(1, "query")
                .message(2, wire::encode_value(&json!("ARG-SECRET"))),
        );
    if probe {
        args = args.integer(7, 1);
    }
    exec(id, Proto::new().message(11, args))
}
fn read_args(call_id: &str) -> Proto {
    Proto::new().string(1, "/PATH-SECRET").string(2, call_id)
}
fn shell_args(call_id: &str) -> Proto {
    Proto::new().string(1, "COMMAND-SECRET").string(4, call_id)
}
pub(super) fn exec_read(id: u64, call_id: &str) -> Proto {
    exec(id, Proto::new().message(7, read_args(call_id)))
}
fn exec_shell(id: u64, call_id: &str) -> Proto {
    exec(id, Proto::new().message(2, shell_args(call_id)))
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn fields(diagnostic: &DiagnosticEvent) -> BTreeMap<String, String> {
    diagnostic
        .detail
        .split(' ')
        .map(|pair| {
            let (key, value) = pair.split_once('=').expect("key=value");
            (key.to_owned(), value.to_owned())
        })
        .collect()
}
pub(super) fn kinds(diagnostics: &[DiagnosticEvent]) -> Vec<String> {
    diagnostics
        .iter()
        .map(|d| fields(d)["kind"].clone())
        .collect()
}

#[tokio::test]
async fn unknown_mcp_names_are_recorded_by_hash_and_still_answered_not_found() {
    // Given: field 5 overrides an advertised field 1; another name only has field 1.
    let preferred = Proto::new()
        .string(1, "lookup")
        .string(3, "c1")
        .string(5, "NAME-SECRET");
    let fallback = Proto::new().string(1, "fallback-name").string(3, "c2");
    let observed = run(
        vec![
            exec(1, Proto::new().message(11, preferred)),
            exec(2, Proto::new().message(11, fallback)),
            end(),
        ],
        true,
    )
    .await;

    // Then: the turn is unchanged and each effective name is recorded by length and hash.
    let response = observed.result.unwrap();
    assert_eq!(response.finish_reason, FinishReason::Stop);
    assert_eq!(kinds(&observed.diagnostics), ["mcp_name_mismatch"; 2]);
    for (diagnostic, name) in observed
        .diagnostics
        .iter()
        .zip(["NAME-SECRET", "fallback-name"])
    {
        let fields = fields(diagnostic);
        assert_eq!(fields["tool"], "unknown");
        assert_eq!(fields["len"], name.len().to_string());
        assert_eq!(fields["sha256"], digest(name.as_bytes()));
    }
    // And: Cursor still gets the existing not-found answer for each name.
    let not_found: Vec<_> = observed
        .appends
        .iter()
        .filter_map(|m| wire::nested(m, 2).unwrap())
        .filter_map(|result| wire::nested(result, 11).unwrap())
        .map(|result| wire::string(child(result, 5), 1).unwrap())
        .collect();
    assert_eq!(not_found, ["NAME-SECRET", "fallback-name"]);
}

#[tokio::test]
async fn native_exec_is_recorded_after_the_unchanged_throw_and_close() {
    // Given: native Read and Shell (Read repeated), mixed with context, state and
    // precheck requests that are not rejections.
    let observed = run(
        vec![
            exec(1, Proto::new().message(10, Proto::new())),
            exec(2, Proto::new().message(36, Proto::new())),
            exec(3, Proto::new().message(41, Proto::new())),
            exec_read(4, "r1"),
            exec_read(4, "r1"),
            exec_shell(5, "s1"),
            end(),
        ],
        true,
    )
    .await;

    // Then: exactly Read and Shell are recorded, hashed over their argument payload.
    observed.result.unwrap();
    assert_eq!(kinds(&observed.diagnostics), ["unsupported_native_exec"; 2]);
    let expected = [("read", read_args("r1")), ("shell", shell_args("s1"))];
    for (diagnostic, (tool, args)) in observed.diagnostics.iter().zip(expected) {
        let fields = fields(diagnostic);
        assert_eq!(fields["tool"], tool);
        assert_eq!(fields["len"], args.0.len().to_string());
        assert_eq!(fields["sha256"], digest(&args.0));
    }
    // And: each native id gets one throw then one streamClose, in that order.
    let sequence: Vec<(u64, &str)> = observed
        .appends
        .iter()
        .filter_map(|m| wire::nested(m, 5).unwrap())
        .map(|m| match wire::nested(m, 2).unwrap() {
            Some(throw) => {
                assert_eq!(wire::string(throw, 4).unwrap(), "UNSUPPORTED_EXEC");
                (wire::integer(throw, 1).unwrap().unwrap(), "throw")
            }
            None => (wire::integer(child(m, 1), 1).unwrap().unwrap(), "close"),
        })
        .collect();
    assert_eq!(
        sequence,
        [(4, "throw"), (4, "close"), (5, "throw"), (5, "close")]
    );
}

async fn notification_kinds(frames: Vec<Proto>) -> Vec<String> {
    let observed = run(frames, true).await;
    observed.result.unwrap();
    kinds(&observed.diagnostics)
}

#[tokio::test]
async fn a_notice_is_reported_only_when_the_run_ends_without_its_exec_request() {
    let missing = "notification_without_exec";
    let call = || mcp_call("lookup", "c1");
    // Given/Then: start, complete, or both without any exec request is one finding.
    for frames in [
        vec![notice(2, "e1", call(), ""), end()],
        vec![notice(3, "e1", call(), ""), end()],
        vec![
            notice(2, "e1", call(), ""),
            notice(3, "e1", call(), ""),
            end(),
        ],
    ] {
        assert_eq!(notification_kinds(frames).await, [missing]);
    }
    // A partial update alone is not a notice.
    assert!(
        notification_kinds(vec![partial("e1", "", b""), end()])
            .await
            .is_empty()
    );
    // The exec request before the notice, after it, or after turnEnded matches by ID.
    for frames in [
        vec![
            notice(2, "e1", call(), ""),
            exec_mcp(1, "lookup", "c1", false),
            end(),
        ],
        vec![
            exec_mcp(1, "lookup", "c1", false),
            notice(3, "e1", call(), ""),
            end(),
        ],
        vec![
            notice(3, "e1", call(), ""),
            end(),
            exec_mcp(1, "lookup", "c1", false),
        ],
    ] {
        assert!(notification_kinds(frames).await.is_empty());
    }
    // Only the call without an exec request is reported, with its own payload hash.
    let observed = run(
        vec![
            notice(2, "e1", call(), ""),
            notice(2, "e2", mcp_call("lookup", "c2"), ""),
            exec_mcp(1, "lookup", "c1", false),
            end(),
        ],
        true,
    )
    .await;
    assert_eq!(kinds(&observed.diagnostics), [missing]);
    let fields = fields(&observed.diagnostics[0]);
    assert_eq!(fields["tool"], "lookup");
    assert_eq!(fields["sha256"], digest(&mcp_call("lookup", "c2").0));
    // A name mismatch or a native rejection is still an exec request that arrived.
    assert_eq!(
        notification_kinds(vec![
            notice(2, "e1", call(), ""),
            exec_mcp(1, "ghost", "c1", false),
            end()
        ])
        .await,
        ["mcp_name_mismatch"]
    );
    assert_eq!(
        notification_kinds(vec![
            notice(2, "e1", read_call("r1"), ""),
            exec_read(1, "r1"),
            end()
        ])
        .await,
        ["unsupported_native_exec"]
    );
    // A permission probe is not an execution request.
    assert_eq!(
        notification_kinds(vec![
            notice(2, "e1", call(), ""),
            exec_mcp(1, "lookup", "c1", true),
            end()
        ])
        .await,
        [missing]
    );
    // Context, state, and precheck requests are neither executions nor candidates.
    assert_eq!(
        notification_kinds(vec![
            notice(2, "e1", call(), ""),
            exec(1, Proto::new().message(10, Proto::new())),
            exec(2, Proto::new().message(36, Proto::new())),
            exec(3, Proto::new().message(41, Proto::new())),
            exec(4, Proto::new().message(42, Proto::new())),
            exec(5, Proto::new().message(43, Proto::new())),
            end()
        ])
        .await,
        [missing]
    );
}

#[tokio::test]
async fn a_notice_is_not_matched_to_an_exec_by_guesswork() {
    let missing = "notification_without_exec";
    // 1. No tool-call ID on the notice, and an exec request no notice accounts for.
    assert!(
        notification_kinds(vec![
            notice(2, "e1", mcp_call_without_id("lookup"), ""),
            exec_mcp(1, "lookup", "other", false),
            end()
        ])
        .await
        .is_empty()
    );
    // 2. No tool-call ID on the notice, and no exec request at all.
    assert_eq!(
        notification_kinds(vec![
            notice(2, "e1", mcp_call_without_id("lookup"), ""),
            end()
        ])
        .await,
        [missing]
    );
    // 3. A tool-call ID on the notice, but none readable on the exec request.
    assert!(
        notification_kinds(vec![
            notice(2, "e1", mcp_call("lookup", "c1"), ""),
            exec_mcp(1, "lookup", "", false),
            end()
        ])
        .await
        .is_empty()
    );
}

#[tokio::test]
async fn serialized_calls_in_the_final_text_are_recorded_without_acting() {
    // Given: a call split across deltas, right after a full stop.
    let split = [
        "結果です。call:def",
        "ault_api:lookup{query:\"TEXT-SECRET\"}",
    ];
    let observed = run(
        vec![text_delta(split[0]), text_delta(split[1]), end()],
        true,
    )
    .await;

    // Then: it is recorded once, hashed over the whole block, and nothing else happens.
    let response = observed.result.unwrap();
    let whole = split.concat();
    assert_eq!(kinds(&observed.diagnostics), ["serialized_call_in_text"]);
    let fields = fields(&observed.diagnostics[0]);
    assert_eq!(fields["len"], whole.len().to_string());
    assert_eq!(fields["sha256"], digest(whole.as_bytes()));
    assert_eq!(
        response.finish_reason,
        FinishReason::Other(SERIALIZED_CALL_FINISH_REASON.into())
    );
    assert_eq!(
        response.message.content,
        [ContentBlock::Text { text: whole }]
    );
    assert_eq!(observed.appends.len(), 1, "only the run request is sent");
}

// Given: a serialized default_api call as the response, in both shapes, with and without a bus
// When: the Run ends without a structured call / Then: it is a failed stop, the text is kept, and
// nothing is executed or sent back
#[tokio::test]
async fn a_serialized_call_without_a_structured_call_is_a_failed_stop() {
    for text in [
        "call:default_api:read{limit:400}",
        "I will read it.\ndefault_api.read(path=\"a\")",
        "call:default_api:shell{command:\"rg -F 'fn main() {' crates\"}",
        "default_api.shell(command=\"rg -F 'fn main(' crates\")",
        "call:default_api:grep{path:crates,pattern:don't} -> oops, I'll call it properly.",
    ] {
        for with_bus in [false, true] {
            let observed = run(vec![text_delta(text), end()], with_bus).await;
            let response = observed.result.unwrap();
            assert_eq!(
                response.finish_reason,
                FinishReason::Other(SERIALIZED_CALL_FINISH_REASON.into()),
                "{text} bus={with_bus}"
            );
            assert_eq!(
                response.message.content,
                [ContentBlock::Text { text: text.into() }]
            );
            assert_eq!(observed.appends.len(), 1, "only the run request is sent");
        }
    }
}

// Given: prose, code and a non-default_api call / When: the Run ends / Then: an ordinary stop
#[tokio::test]
async fn text_that_is_not_a_serialized_call_still_stops_normally() {
    for text in [
        "The default_api namespace is what Gemini uses.",
        "Use default_api.read to see it, or call:default_api:read as a name.",
        "The form is `call:default_api:read{...}` or `default_api.read(...)`.",
        "```\ncall:default_api:read{limit:1}\ndefault_api.read(x)\n```\ndone",
        "> call:default_api:read{limit:1}",
        "see foo.default_api.read(x) in the docs",
        "mydefault_api.read(x)",
        "call:other_api:lookup{query:1}",
        "The trace ends at \"call:default_api:read{\" before any arguments are returned.",
        "It stops at default_api.read( before any arguments are returned.",
        "Both call:default_api:read{ and default_api.read( appear, unfinished.",
        "It stops at default_api.read( and doesn't return (it's truncated).",
    ] {
        let observed = run(vec![text_delta(text), end()], true).await;
        assert_eq!(
            observed.result.unwrap().finish_reason,
            FinishReason::Stop,
            "{text}"
        );
    }
}

// Given: a serialized call in the text next to a real MCP call / When: the Run ends
// Then: the structured call decides: a tool-use finish, never a failure
#[tokio::test]
async fn a_serialized_call_beside_a_structured_call_is_not_a_failure() {
    let observed = run(
        vec![
            text_delta("call:default_api:read{limit:1}"),
            exec_mcp(1, "lookup", "c1", false),
            end(),
        ],
        false,
    )
    .await;
    assert_eq!(
        observed.result.unwrap().finish_reason,
        FinishReason::ToolUse
    );
}

#[tokio::test]
async fn text_that_only_mentions_a_call_is_not_recorded() {
    for frames in [
        vec![text_delta("The answer is 42"), end()],
        vec![text_delta("the call: prefix names a tool"), end()],
        vec![
            text_delta("出力の形が `call:default_api:grep{...}` になっていて"),
            end(),
        ],
        vec![reasoning_delta("call:default_api:lookup{query:1}"), end()],
        // Fragments in different blocks never join.
        vec![
            text_delta("call:def"),
            reasoning_delta("thinking"),
            text_delta("ault_api:lookup{query:1}"),
            end(),
        ],
    ] {
        assert!(notification_kinds(frames).await.is_empty());
    }
}

#[tokio::test]
async fn model_calls_are_counted_as_a_lower_bound_of_distinct_ids() {
    // Given: ids on start, complete, partial (field 4) and delta, with repeats and an
    // empty one; the partial's field 3 is argument text and must not count.
    let observed = run(
        vec![
            notice(2, "e1", mcp_call("lookup", "c1"), "m1"),
            notice(3, "e1", mcp_call("lookup", "c1"), "m1"),
            partial("e1", "{}", b"m2"),
            delta("e1", b"m3"),
            delta("e1", b""),
            exec_read(1, "r1"),
            end(),
        ],
        true,
    )
    .await;
    // Then: every finding of the Run carries the same bound.
    observed.result.unwrap();
    assert_eq!(
        kinds(&observed.diagnostics),
        ["unsupported_native_exec", "notification_without_exec"]
    );
    for diagnostic in &observed.diagnostics {
        assert_eq!(fields(diagnostic)["observed_model_calls_lower_bound"], "3");
    }

    // A late id still counts for a rejection confirmed before it.
    let late = run(
        vec![
            exec_read(1, "r1"),
            notice(2, "e1", mcp_call("lookup", "c1"), "late"),
            end(),
        ],
        true,
    )
    .await;
    assert_eq!(
        fields(&late.diagnostics[0])["observed_model_calls_lower_bound"],
        "1"
    );
    // The next Run starts from nothing, and no id means no field.
    let next = run(vec![exec_read(1, "r1"), end()], true).await;
    assert!(!fields(&next.diagnostics[0]).contains_key("observed_model_calls_lower_bound"));
}

#[tokio::test]
async fn unreadable_model_call_ids_skip_only_that_observation() {
    // Given: model-call ids that are not UTF-8, in a delta (field 3) and a partial (field 4).
    let frames = || {
        vec![
            delta("e1", &[0xff, 0xfe]),
            partial("e1", "", &[0xff]),
            exec_read(1, "r1"),
            end(),
        ]
    };
    let without_bus = run(frames(), false).await;
    let with_bus = run(frames(), true).await;

    // Then: the turn completes the same way with or without a bus.
    assert_eq!(
        format!("{:?}", without_bus.result.unwrap()),
        format!("{:?}", with_bus.result.unwrap())
    );
    // And: the rest of the Run is still observed, without a bound.
    assert_eq!(kinds(&with_bus.diagnostics), ["unsupported_native_exec"]);
    assert!(!fields(&with_bus.diagnostics[0]).contains_key("observed_model_calls_lower_bound"));
}

#[tokio::test]
async fn diagnostics_carry_only_fixed_keys_and_no_wire_content() {
    // Given: sentinels in the text, arguments, path, command, names, ids and model-call id.
    let observed = run(
        vec![
            text_delta("call:default_api:lookup{query:\"TEXT-SECRET\"}"),
            notice(
                2,
                "ENVELOPE-SECRET",
                mcp_call("lookup", "CALL-SECRET"),
                "MODEL-CALL-SECRET",
            ),
            exec_mcp(1, "NAME-SECRET", "c1", false),
            exec_read(2, "r1"),
            exec_shell(3, "s1"),
            end(),
        ],
        true,
    )
    .await;
    observed.result.unwrap();

    // Then: all four kinds appear and none of the sentinels or the token does.
    assert_eq!(
        kinds(&observed.diagnostics),
        [
            "mcp_name_mismatch",
            "unsupported_native_exec",
            "unsupported_native_exec",
            "notification_without_exec",
            "serialized_call_in_text"
        ]
    );
    let dump = format!("{:?}", observed.diagnostics);
    for sentinel in SENTINELS
        .iter()
        .copied()
        .chain([token().access_token.as_str()])
    {
        assert!(!dump.contains(sentinel), "{sentinel} leaked");
    }
    let allowed = [
        "kind",
        "provider",
        "model",
        "tool",
        "len",
        "sha256",
        "observed_model_calls_lower_bound",
    ];
    for diagnostic in &observed.diagnostics {
        assert_eq!(diagnostic.source, "providers.cursor");
        assert_eq!(diagnostic.severity, DiagnosticSeverity::Warning);
        assert_eq!(diagnostic.run_id.as_deref(), Some("cursor-contract"));
        assert_eq!((&diagnostic.thread_id, &diagnostic.call_id), (&None, &None));
        let fields = fields(diagnostic);
        assert!(fields.keys().all(|key| allowed.contains(&key.as_str())));
        assert_eq!(fields["provider"], "cursor");
        assert_eq!(fields["model"], "model-1");
        assert_eq!(fields["sha256"].len(), 16);
        assert!(
            fields["sha256"]
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
    }
}

#[tokio::test]
async fn known_credentials_in_advertised_tool_and_model_labels_are_redacted() {
    // Given: each credential is embedded in an advertised name and requested model.
    let mut credentials = token();
    credentials.api_key = Some("synthetic-api-secret".into());
    for secret in [
        &credentials.access_token,
        &credentials.refresh_token,
        credentials.api_key.as_ref().unwrap(),
    ] {
        let name = format!("mcp_{secret}");
        let mut request = request();
        request.model = format!("model_{secret}");
        request.tools[0].name = name.clone();
        let observed = run_request(
            vec![notice(2, "e1", mcp_call(&name, "c1"), ""), end()],
            true,
            request,
            credentials.clone(),
        )
        .await;
        observed.result.unwrap();
        assert_eq!(kinds(&observed.diagnostics), ["notification_without_exec"]);
        let fields = fields(&observed.diagnostics[0]);
        assert_eq!(fields["model"], "redacted");
        assert_eq!(fields["tool"], "redacted");
        // Then: no part of the new diagnostic event exposes the credential.
        assert!(!format!("{:?}", observed.diagnostics).contains(secret));
    }
}

#[tokio::test]
async fn the_bus_changes_neither_the_response_nor_what_is_sent_to_cursor() {
    // Given: every observed shape in one Run, including a real MCP call.
    let frames = || {
        vec![
            text_delta("call:default_api:lookup{query:1}"),
            notice(2, "e1", mcp_call("lookup", "c1"), "m1"),
            exec_mcp(1, "ghost", "c2", false),
            exec_mcp(2, "lookup", "c3", false),
            exec_read(3, "r1"),
            end(),
        ]
    };
    let without_bus = run(frames(), false).await;
    let with_bus = run(frames(), true).await;

    // Then: same response, same exec answers (the first append is the run request,
    // which carries per-run ids).
    assert_eq!(
        format!("{:?}", without_bus.result.unwrap()),
        format!("{:?}", with_bus.result.unwrap())
    );
    assert!(without_bus.diagnostics.is_empty());
    assert_eq!(without_bus.appends[1..], with_bus.appends[1..]);
}
