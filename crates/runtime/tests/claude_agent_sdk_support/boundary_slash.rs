//! Slash-looking user input at the pinned CLI: which forms it treats as data, which as its
//! own commands, and what each leaves in the history. Raw SDK observations, not product
//! behavior: the product bridge sends text only, and nothing here protects the host.
use super::boundary::Harness;
use super::claude_agent_sdk_support::{continuity, mock::Recorded};
use serde_json::{Value, json};

pub const SAMPLES: &[(&str, &str)] = &[
    ("compact", "/compact"),
    ("compact-args", "/compact 引数"),
    ("clear", "/clear"),
    ("init", "/init"),
    ("unknown", "/x"),
    ("path", "/a/b"),
    ("leading-space", " /compact"),
    ("leading-newline", "\n/compact"),
    ("mid-sentence", "please run /compact now"),
];

/// Forms around the listed names: another separator, another case, a longer name, an alias
/// (`/reset` is an alias of `/clear`), and listed commands other than the four of `SAMPLES`.
pub const EDGE_SAMPLES: &[(&str, &str)] = &[
    ("compact-newline-args", "/compact\n引数"),
    ("compact-tab-args", "/compact\t引数"),
    ("compact-upper", "/COMPACT"),
    ("compact-longer", "/compactx"),
    ("alias-reset", "/reset"),
    ("context", "/context"),
    ("effort", "/effort high"),
    ("slash-only", "/"),
    ("slash-space", "/ compact"),
    ("trailing-newline", "/compact\n"),
];

/// Where the sample sits in a block input: beside an image, or another text, first or last.
pub const BLOCK_SHAPES: [&str; 4] = ["text-image", "image-text", "text-text", "lead-text"];

pub const SHAPES: [&str; 2] = ["string", "blocks"];
pub const DELIVERIES: [&str; 2] = ["normal", "queue"];

/// The smallest frame that says the user sent this string, byte for byte between the
/// markers, and that cannot itself begin with a slash.
pub fn quoted(sample: &str) -> String {
    format!("The user sent this exact text between the markers.\n<<<\n{sample}\n>>>")
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    pub sample: String,
    pub shape: String,
    pub delivery: String,
    /// Messages requests that arrived while the sample was processed, and for the follow-up.
    pub sample_requests: usize,
    pub follow_requests: usize,
    /// A user text of a request sent from the sample on contains the sample (trimmed).
    pub reached_model: bool,
    /// ... and it is there byte for byte (framed input unwrapped).
    pub exact: bool,
    /// ... and it is in the message of a `tool_result` (delivered inside the running turn), not
    /// a turn of its own.
    pub inside_tool_result: bool,
    /// `<command-name>` of a recorded command invocation, if the CLI ran one.
    pub command: Option<String>,
    pub compact_boundary: bool,
    pub local_output: Vec<String>,
    pub result_text: Vec<String>,
    /// The follow-up request: the old turn is still in it, a summary replaced it, local
    /// command output / a command record is in it, and how many messages it carries.
    pub follow_keeps_old: bool,
    pub follow_has_summary: bool,
    pub follow_has_local_output: bool,
    /// The text between `<local-command-stdout>` tags in the follow-up request, if any.
    pub follow_local_output: Option<String>,
    /// The host-visible text of the last user message of the last request made for the sample
    /// (the first 160 bytes): what the model was asked.
    pub prompt: String,
    pub follow_has_command_record: bool,
    pub follow_messages: usize,
    pub session_ids: usize,
}

/// Texts inside the `tool_result` blocks, and the host's text of a user-input frame beside them in
/// the message that holds the result: where the CLI delivers a message the user sent while the
/// turn ran (nested in the result for some models, a block of its own after it for others).
fn tool_result_texts(request: &Recorded) -> Vec<String> {
    let mut out = Vec::new();
    for message in request.body["messages"].as_array().into_iter().flatten() {
        let blocks = message["content"].as_array().into_iter().flatten();
        if !blocks.clone().any(|block| block["type"] == "tool_result") {
            continue;
        }
        for block in blocks {
            if block["type"] == "tool_result" {
                for inner in block["content"].as_array().into_iter().flatten() {
                    out.extend(inner["text"].as_str().map(str::to_owned));
                    out.extend(continuity::framed_user_input(inner));
                }
            } else {
                out.extend(continuity::framed_user_input(block));
            }
        }
    }
    out
}

/// Every user text of the request, also inside `tool_result` blocks, and the host's own text
/// of every user-input frame.
fn user_texts(request: &Recorded) -> Vec<String> {
    let mut out = Vec::new();
    for message in request.body["messages"].as_array().into_iter().flatten() {
        if message["role"] != "user" {
            continue;
        }
        match &message["content"] {
            Value::String(text) => out.push(text.clone()),
            Value::Array(blocks) => {
                for block in blocks {
                    if let Some(text) = block["text"].as_str() {
                        out.push(text.to_owned());
                        out.extend(continuity::framed_user_input(block));
                    }
                }
            }
            _ => {}
        }
    }
    out.extend(tool_result_texts(request));
    out
}

fn last_prompt(request: &Recorded) -> String {
    let last = continuity::host_messages(request).pop().unwrap_or_default();
    let text: String = last["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    text.chars().take(160).collect()
}

fn strings<'a>(rows: &'a [&'a Value], key: &str) -> Vec<&'a str> {
    rows.iter().filter_map(|r| r[key].as_str()).collect()
}

fn between<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    Some(&text[start..start + text[start..].find(close)?])
}

pub async fn observe_cell(sample: &str, shape: &str, delivery: &str, input: &str) -> Cell {
    let harness = Harness::start().await;
    let ran = harness
        .run(
            "slash",
            12,
            json!({"sample": input, "shape": shape, "delivery": delivery}),
            None,
        )
        .await;
    let trace = ran.trace.clone().unwrap();
    let wire = harness.mock.requests();
    let (before, after_sample, after_follow) = (
        ran.checkpoint("before-sample").requests,
        ran.checkpoint("after-sample").requests,
        ran.checkpoint("after-follow-up").requests,
    );
    assert_eq!(wire.len(), after_follow);
    let rows: Vec<&Value> = trace
        .iter()
        .filter(|r| r["type"] == "sdk-event" && r["stage"] == "sample")
        .collect();
    let blocks_text = |row: &Value| -> String {
        row["blocks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("")
    };
    let user_rows: Vec<String> = rows
        .iter()
        .filter(|r| r["kind"] == "user")
        .map(|r| blocks_text(r))
        .collect();
    let command = user_rows
        .iter()
        .find_map(|t| between(t, "<command-name>", "</command-name>").map(str::to_owned));
    let local_output = user_rows
        .iter()
        .filter_map(|t| {
            between(t, "<local-command-stdout>", "</local-command-stdout>")
                .or_else(|| between(t, "<local-command-stderr>", "</local-command-stderr>"))
                .map(str::to_owned)
        })
        .collect();
    let window = &wire[before..after_sample];
    let sent: Vec<String> = window
        .iter()
        .flat_map(user_texts)
        .filter(|t| !t.contains("<command-name>") && !t.contains("<local-command-"))
        .collect();
    let needle = input.trim();
    let follow = wire.last().unwrap();
    let follow_text = user_texts(follow).join("\n");
    let mut sessions: Vec<&str> = trace
        .iter()
        .filter(|r| r["type"] == "sdk-event")
        .filter_map(|r| r["session_id"].as_str())
        .collect();
    sessions.sort_unstable();
    sessions.dedup();
    Cell {
        sample: sample.to_owned(),
        shape: shape.to_owned(),
        delivery: delivery.to_owned(),
        sample_requests: after_sample - before,
        follow_requests: after_follow - after_sample,
        reached_model: sent.iter().any(|t| t.contains(needle)),
        exact: sent.iter().any(|t| t == input),
        inside_tool_result: window
            .iter()
            .any(|r| tool_result_texts(r).iter().any(|t| t == input)),
        follow_local_output: between(
            &follow_text,
            "<local-command-stdout>",
            "</local-command-stdout>",
        )
        .map(str::to_owned),
        prompt: window.last().map(last_prompt).unwrap_or_default(),
        command,
        compact_boundary: rows.iter().any(|r| r["subtype"] == "compact_boundary"),
        local_output,
        result_text: strings(
            &rows
                .iter()
                .copied()
                .filter(|r| r["kind"] == "result")
                .collect::<Vec<_>>(),
            "text",
        )
        .into_iter()
        .map(str::to_owned)
        .collect(),
        follow_keeps_old: follow_text.contains("SLASH-old-"),
        follow_has_summary: follow_text.contains("This session is being continued"),
        follow_has_local_output: follow_text.contains("<local-command-std"),
        follow_has_command_record: follow_text.contains("<command-name>"),
        follow_messages: follow.body["messages"].as_array().map_or(0, Vec::len),
        session_ids: sessions.len(),
    }
}

pub async fn list() -> Value {
    let harness = Harness::start().await;
    let ran = harness.run("slash-list", 0, json!({}), None).await;
    assert!(harness.mock.requests().is_empty());
    ran.trace
        .unwrap()
        .into_iter()
        .find(|r| r["type"] == "slash-list")
        .unwrap()
}
