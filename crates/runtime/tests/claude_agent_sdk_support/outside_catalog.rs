//! What the scenarios of a tool batch outside the host catalog share (ADR 0048, "Calls outside the
//! catalog"): the wire and the stored pair read independently of the mock's cache numbers, the
//! observing bundle's records, the diagnostics of the batch and the run's terminal reason.
use super::mock::{BYTES_PER_TOKEN, Recorded};
use super::no_boundary::owner_of;
use super::{BIG, FAIL, READ, Rig, SHOT, continuity, until_phase};
use event_bus::{AgentRunPhase, DiagnosticEvent, EventKind, EventReceiver};
use providers::provider::claude_agent_sdk as sdk;
use runtime::RunId;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The counting tolerance of ADR 0048: a follow-up may read this many tokens less than the
/// previous turn's whole input.
pub const TOLERANCE_TOKENS: usize = 32;

/// The next request read back the whole input of the previous one, within the tolerance.
pub fn continues(previous: &Recorded, next: &Recorded) -> bool {
    next.cached_bytes + TOLERANCE_TOKENS * BYTES_PER_TOKEN >= previous.prompt_bytes
}

pub fn blocks<'a>(message: &'a Value, kind: &str) -> Vec<&'a Value> {
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == kind)
        .collect()
}

/// The stored pair of one rejected call: its ID and input, and the result's whole text.
pub type Pair = (String, Value, String);

/// Why the wire of `request` does not carry the stored pair as it was recorded, if it does not:
/// the call and its result answer each other by the stored ID, the call keeps its input, and the
/// result is an error whose whole text is the stored text. Read from the request body, not from
/// the mock's summary of it.
pub fn pair_broken(request: &Recorded, id: &str, input: &Value, text: &str) -> Option<String> {
    let mut calls = Vec::new();
    let mut results = Vec::new();
    for message in &continuity::host_messages(request) {
        for block in message["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("tool_use") if block["id"] == id => calls.push(block.clone()),
                Some("tool_result") if block["tool_use_id"] == id => results.push(block.clone()),
                _ => {}
            }
        }
    }
    let [call] = calls.as_slice() else {
        return Some(format!("{} calls with the stored ID", calls.len()));
    };
    let [result] = results.as_slice() else {
        return Some(format!("{} results with the stored ID", results.len()));
    };
    if call["input"] != *input {
        return Some("the call's input changed".into());
    }
    if result["is_error"] != true {
        return Some("the result is not an error".into());
    }
    let wire = match &result["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<String>(),
        _ => String::new(),
    };
    // The stored text is kept whole and first. Only what Claude Code itself appends after it (its
    // own `system-reminder` elements, which the SDK owns) may follow.
    let kept = wire.strip_prefix(text).is_some_and(|rest| {
        rest.is_empty()
            || (rest.starts_with(&format!("\n\n{}", continuity::REMINDER_OPEN))
                && rest.ends_with(continuity::REMINDER_CLOSE))
    });
    (!kept).then(|| format!("the result's text changed: {wire:?}"))
}

/// Every call of the reserved name in a stored history, with the result stored for it.
pub fn reserved_pairs(history: &[Value]) -> Vec<Pair> {
    let mut pairs = Vec::new();
    for (at, message) in history.iter().enumerate() {
        for call in blocks(message, "tool_use") {
            if call["name"] != providers::SDK_UNAVAILABLE_TOOL {
                continue;
            }
            let id = call["id"].as_str().expect("a call ID");
            let result = history[at + 1..]
                .iter()
                .flat_map(|later| blocks(later, "tool_result"))
                .find(|result| result["tool_call_id"] == id)
                .expect("the call has its stored result");
            assert_eq!(result["is_error"], true);
            pairs.push((
                id.to_owned(),
                call["input"].clone(),
                result["content"][0]["text"]
                    .as_str()
                    .expect("the CLI's text")
                    .to_owned(),
            ));
        }
    }
    pairs
}

/// The wire of `request` carries every stored pair intact.
pub fn assert_pairs_kept(request: &Recorded, pairs: &[Pair]) {
    for (id, input, text) in pairs {
        assert_eq!(pair_broken(request, id, input, text), None, "pair {id}");
    }
}

/// `next` keeps what the host owns of `previous` (instructions, ordered catalog, every earlier
/// message as a prefix) and reads the previous input back from the cache, with every stored pair
/// intact in `next`.
pub fn assert_continues(previous: &Recorded, next: &Recorded, pairs: &[Pair]) {
    assert_continues_with(
        previous,
        next,
        pairs,
        &[continuity::HOST_INSTRUCTIONS.to_owned()],
    );
}

/// [`assert_continues`] for a run whose host instructions are `instructions`.
pub fn assert_continues_with(
    previous: &Recorded,
    next: &Recorded,
    pairs: &[Pair],
    instructions: &[String],
) {
    assert_eq!(
        continuity::host_continuity_broken_with(previous, next, instructions),
        None
    );
    assert!(
        continues(previous, next),
        "the cache read {} of {} bytes",
        next.cached_bytes,
        previous.prompt_bytes
    );
    assert_pairs_kept(next, pairs);
}

fn observer_dirs(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if path
            .file_name()
            .is_some_and(|name| name == "evorch-observer")
        {
            found.push(path);
        } else {
            observer_dirs(&path, found);
        }
    }
}

/// The JSON lines of `file` that the observing bundle wrote under the run's copy (every session
/// the copy holds). A copy with no observer directory is a failure of the test, not an empty
/// record: nothing could have been observed.
pub fn observed(copy: &Path, file: &str) -> Vec<Value> {
    let mut dirs = Vec::new();
    observer_dirs(copy, &mut dirs);
    assert!(!dirs.is_empty(), "no observer directory under {copy:?}");
    dirs.sort();
    dirs.iter()
        .flat_map(|dir| {
            std::fs::read_to_string(dir.join(file))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).expect("an observer line"))
                .collect::<Vec<Value>>()
        })
        .collect()
}

/// Every diagnostic `run` emitted since `events` was last read, with none lost.
pub fn run_diagnostics(events: &mut EventReceiver, run: RunId) -> Vec<DiagnosticEvent> {
    let (events, lag) = events.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event was lost");
    events
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Diagnostic(diagnostic)
                if diagnostic.run_id.as_deref() == Some(run.to_string().as_str()) =>
            {
                Some(diagnostic)
            }
            _ => None,
        })
        .collect()
}

/// The diagnostics of a batch outside the catalog among `diagnostics`.
pub fn outside(diagnostics: Vec<DiagnosticEvent>) -> Vec<DiagnosticEvent> {
    diagnostics
        .into_iter()
        .filter(|diagnostic| {
            diagnostic.code == event_bus::event::diagnostic_codes::PROVIDER_TOOL_OUTSIDE_CATALOG
        })
        .collect()
}

/// The diagnostics of a batch outside the catalog that `run` emitted since `events` was last
/// read, with none lost.
pub fn outside_diagnostics(events: &mut EventReceiver, run: RunId) -> Vec<DiagnosticEvent> {
    outside(run_diagnostics(events, run))
}

/// The detail of each diagnostic, after the checks every one of them has to pass: a warning, no
/// thread or call, one line, and no word of a call's input or ID.
pub fn details(diagnostics: &[DiagnosticEvent]) -> Vec<&str> {
    diagnostics
        .iter()
        .map(|diagnostic| {
            assert_eq!(diagnostic.severity, event_bus::DiagnosticSeverity::Warning);
            assert_eq!(diagnostic.source, "providers.claude_agent_sdk");
            assert!(diagnostic.thread_id.is_none() && diagnostic.call_id.is_none());
            assert!(!diagnostic.detail.contains('\n'), "{}", diagnostic.detail);
            assert!(
                !diagnostic.detail.contains("toolu_"),
                "{}",
                diagnostic.detail
            );
            assert!(!diagnostic.detail.contains("path"), "{}", diagnostic.detail);
            diagnostic.detail.as_str()
        })
        .collect()
}

/// Nothing a diagnostic says reaches the model: no request carries one of its words.
pub fn assert_no_diag_in_wire(requests: &[Recorded]) {
    for request in requests {
        let wire = request.body.to_string();
        for word in [
            "ProviderToolOutsideCatalog",
            "outcome=held",
            "outcome=refused",
            " streak=",
            "build=pinned",
        ] {
            assert!(!wire.contains(word), "{word} reached the model: {wire}");
        }
    }
}

/// Every request is the run's: one session, and every setting of the request (all but its
/// messages, instructions, tools and the session's own metadata) the same, as is the affinity key
/// the host recorded for its last input.
pub fn assert_identity(requests: &[Recorded], host_affinity: &str, run: RunId) {
    assert_eq!(
        host_affinity,
        run.to_string(),
        "the logical affinity is the run's"
    );
    let settings = |request: &Recorded| {
        let mut body = request.body.clone();
        let object = body.as_object_mut().expect("a body");
        for key in ["messages", "system", "tools", "metadata", "diagnostics"] {
            object.remove(key);
        }
        body
    };
    let first = &requests[0];
    for (ordinal, request) in requests.iter().enumerate() {
        assert_eq!(owner_of(request), owner_of(first), "request {ordinal}");
        assert_eq!(settings(request), settings(first), "request {ordinal}");
    }
}

/// The affinity key of the run's last provider input, as the runtime holds it.
pub fn host_affinity(rig: &Rig, run: RunId) -> String {
    rig.runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .and_then(|intent| intent.provider_input)
        .expect("the run's last provider input is held")
        .affinity_key
}

/// The run's terminal reason is the one the design guarantees: at most 500 characters, the reason
/// code before the names, the first name in it, and the premises of the bound read from the text
/// itself (one failed attempt; for a boundary's first request a checkpoint of at most 40
/// characters and an outer prefix of at most 134, otherwise an outer prefix of at most 265).
pub fn assert_reason_shape(reason: &str, code: &str, name: &str, boundary: bool) {
    assert!(reason.chars().count() <= 500, "{reason}");
    assert!(reason.contains(&format!("reason={code}")), "{reason}");
    let (at_reason, at_calls) = (
        reason.find("reason=").expect("the reason"),
        reason.find("calls=").expect("the names"),
    );
    assert!(at_reason < at_calls, "{reason}");
    assert!(reason.contains(name), "{reason}");
    assert_eq!(reason.matches("profile=").count(), 1, "{reason}");
    assert!(!reason.contains("; fell back to "), "{reason}");
    let outer = &reason[..reason.find("request failed: ").expect("the display")];
    if boundary {
        let after = &reason[reason.find("the first request after checkpoint ").unwrap()
            + "the first request after checkpoint ".len()..];
        let checkpoint = &after[..after.find(" has an unknown outcome").unwrap()];
        assert!(checkpoint.chars().count() <= 40, "{checkpoint}");
        assert!(outer.chars().count() <= 134, "{outer}");
    } else {
        assert!(outer.chars().count() <= 265, "{outer}");
    }
}

/// The run's SDK session is suspended and its process is gone; the next input resumes the same
/// session from the run's own copy with the stored pairs intact, a request that keeps the whole
/// input of the one before it, and nothing run.
pub async fn assert_resumes(rig: &Rig, events: &mut EventReceiver, run: RunId, pairs: &[Pair]) {
    assert_resumes_with(
        rig,
        events,
        run,
        pairs,
        &[continuity::HOST_INSTRUCTIONS.to_owned()],
    )
    .await;
}

/// [`assert_resumes`] for a run whose host instructions are `instructions`.
pub async fn assert_resumes_with(
    rig: &Rig,
    events: &mut EventReceiver,
    run: RunId,
    pairs: &[Pair],
    instructions: &[String],
) {
    let before = rig.mock.requests();
    let last = before.last().expect("a request");
    let session = owner_of(last);
    let executed = rig.executed.count();
    sdk::suspend_all().await;
    rig.settle().await;
    assert_eq!(sdk::live_sessions(), 0);
    rig.runtime
        .send_message(run, "a question after the resume".into())
        .unwrap();
    until_phase(events, run, AgentRunPhase::Waiting).await;
    let after = rig.mock.requests();
    assert_eq!(
        after.len(),
        before.len() + 1,
        "one request for the new input"
    );
    let resumed = after.last().unwrap();
    assert_eq!(owner_of(resumed), session, "the same SDK session");
    assert_continues_with(last, resumed, pairs, instructions);
    assert_eq!(rig.executed.count(), executed, "nothing was run");
}

/// The tools as the MCP server must list them to the CLI, built from the host's own tool specs of
/// the run's last provider input (name, description and schema, in the host's order), not from
/// what the server was observed to say. The host's test tools must be among them.
pub fn host_mcp_listing(rig: &Rig, run: RunId) -> Value {
    let listing = run_mcp_listing(rig, run);
    for name in [READ, SHOT, BIG, FAIL] {
        assert!(
            listing
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == name)),
            "the host's own {name} is in the catalog"
        );
    }
    listing
}

/// [`host_mcp_listing`] for a run whose role does not have all of the host's test tools.
pub fn run_mcp_listing(rig: &Rig, run: RunId) -> Value {
    let input = rig
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .and_then(|intent| intent.provider_input)
        .expect("the run's last provider input is held");
    let listing: Vec<Value> = input
        .request
        .tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool.input_schema,
            })
        })
        .collect();
    Value::Array(listing)
}

/// Every `tools/list` reply the MCP server gave (at least one) is the whole `expected` catalog.
pub fn assert_mcp_listings(lists: &[Value], expected: &Value) {
    assert!(!lists.is_empty(), "the CLI listed the tools");
    assert!(
        expected.as_array().is_some_and(|tools| !tools.is_empty()),
        "a catalog is expected"
    );
    for list in lists {
        assert_eq!(list, expected, "the MCP server's catalog");
    }
}
