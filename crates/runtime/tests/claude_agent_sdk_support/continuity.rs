//! What the host owns of a request to the `agent-sdk` backend, asserted independently of
//! the SDK's own wire encoding and of usage: the instructions, the ordered tool catalog
//! with its schemas and descriptions, and the conversation as a prefix. Shared by the cache
//! suite and the restart suite, so a resume or restart is held to the same oracle as a
//! normal turn.
use super::mock::Recorded;
use serde_json::{Value, json};

/// The instructions the host gave the run (the test catalog's baseline and family text).
pub const HOST_INSTRUCTIONS: &str =
    "You are the worker of the SDK backend E2E.\n\nUse tools and preserve context";

pub const REMINDER_OPEN: &str = concat!("<", "system-reminder", ">");
pub const REMINDER_CLOSE: &str = concat!("</", "system-reminder", ">");
/// How Claude Code introduces a message the user sent while a turn was running, and how
/// it closes it (`--replay-user-messages` surfaces it next to the tool result).
pub const USER_INPUT_HEAD: &str = "The user sent a new message while you were working:\n";
pub const USER_INPUT_TAIL: &str = "\n\nThis is how Claude Code surfaces messages the user sends mid-turn — within the running turn, often alongside the next tool result, rather than as a separate conversation turn. Address the message above as you continue this turn.";

/// Texts the SDK (Claude Code) wraps around the host's own content.
pub fn sdk_owned(block: &Value) -> bool {
    block["type"] == "text"
        && (block["text"]
            .as_str()
            .is_some_and(|text| text.trim_start().starts_with(REMINDER_OPEN))
            || framed_user_input(block).is_some())
}

/// The host's own input inside Claude Code's frame for a message the user sent while the
/// turn ran: only the frame is the SDK's, the text between its head and tail is the
/// host's, byte for byte. The frame is wrapped in a system reminder for some models and
/// stands alone for others (the 5.x models).
pub fn framed_user_input(block: &Value) -> Option<String> {
    let text = block["text"].as_str()?.trim();
    let inner = match text.strip_prefix(REMINDER_OPEN) {
        Some(wrapped) => wrapped.strip_suffix(REMINDER_CLOSE)?.trim_matches('\n'),
        None => text,
    };
    Some(
        inner
            .strip_prefix(USER_INPUT_HEAD)?
            .strip_suffix(USER_INPUT_TAIL)?
            .to_owned(),
    )
}

/// What the host owns of one block: itself, the input inside the user-input frame (as a
/// block of its own kind, so it is told apart from tool output), or nothing.
pub fn host_block(block: &Value) -> Option<Value> {
    if !sdk_owned(block) {
        return Some(block.clone());
    }
    framed_user_input(block)
        .map(|input| json!({"type": "text", "text": input, "surfaced_as": "user_input"}))
}

/// A `role: "system"` entry of `messages`: the CLI's own record of the environment, the model's
/// identity and the date, which it puts after the first user input for the models that take it
/// there (the host's instructions never travel in `messages`; the client extracts them).
pub fn is_cli_system_entry(message: &Value) -> bool {
    message["role"] == "system"
}

/// The `role: "system"` entries of a request, wherever the mock kept them: still among the
/// messages, or taken out of them by `Mock::separate_cli_system_entries`.
fn cli_system_entries(request: &Recorded) -> Vec<&Value> {
    request.body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| is_cli_system_entry(message))
        .chain(request.cli_system_entries.iter())
        .collect()
}

/// The text of a message's content: a plain string, or its text blocks joined.
fn content_text(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// The host-owned content of a message: its role and its blocks without the SDK's own
/// reminders and without `cache_control` placement.
pub fn host_blocks(message: &Value) -> Value {
    let blocks = match &message["content"] {
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        Value::Array(blocks) => blocks.clone(),
        _ => Vec::new(),
    };
    let mut blocks: Vec<Value> = blocks.iter().filter_map(host_block).collect();
    for block in &mut blocks {
        if let Some(Value::Array(inner)) = block.get_mut("content") {
            *inner = inner.iter().filter_map(host_block).collect();
        }
    }
    let mut value = Value::Array(blocks);
    strip_cache_control(&mut value);
    json!({"role": message["role"], "content": value})
}

/// Every text the SDK's reminders carry that is not the host's user-input frame.
pub fn dropped_texts(request: &Recorded) -> Vec<String> {
    fn walk(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if sdk_owned(value) && framed_user_input(value).is_none() {
                    out.extend(map["text"].as_str().map(str::to_owned));
                }
                map.values().for_each(|inner| walk(inner, out));
            }
            Value::Array(items) => items.iter().for_each(|inner| walk(inner, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for message in request.body["messages"].as_array().into_iter().flatten() {
        if !is_cli_system_entry(message) {
            walk(message, &mut out);
        }
    }
    out.extend(cli_system_entries(request).into_iter().map(content_text));
    out
}

/// Strings that only the host can have written into a conversation of these tests: none
/// of them may sit in a reminder the comparison leaves out.
pub const HOST_STRINGS: &[&str] = &[
    "first follow-up",
    "second follow-up",
    "third normal turn",
    "after the restart",
    "the next normal turn",
    "second question",
    "contents of a.txt",
    "call-tool",
];

pub fn strip_cache_control(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("cache_control");
            map.values_mut().for_each(strip_cache_control);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_cache_control),
        _ => {}
    }
}

pub fn host_messages(request: &Recorded) -> Vec<Value> {
    request.body["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|message| !is_cli_system_entry(message))
                .map(host_blocks)
                .collect()
        })
        .unwrap_or_default()
}

pub fn instruction_blocks(request: &Recorded) -> Vec<String> {
    request.body["system"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .filter(|text| text.contains("You are the worker of the SDK backend E2E."))
        .map(str::to_owned)
        .collect()
}

pub fn catalog(request: &Recorded) -> Vec<Value> {
    request.body["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Why `next` does not keep what the host owns of `previous`, if it does not: the
/// instructions, the ordered tool catalog with its schemas, and every earlier message
/// (user text, assistant calls, tool results with call IDs) as a prefix.
pub fn host_continuity_broken(previous: &Recorded, next: &Recorded) -> Option<String> {
    host_continuity_broken_with(previous, next, &[HOST_INSTRUCTIONS.to_owned()])
}

/// The request after a new session's first one (`previous`) keeps what the host owns of it and
/// the mock's cache, derived from the input it received, reused all of `previous` but the
/// 32-token tolerance of the cache gate.
pub fn assert_next_turn_reuses(previous: &Recorded, next: &Recorded) {
    assert_next_turn_reuses_with(previous, next, &[HOST_INSTRUCTIONS.to_owned()]);
}

/// [`assert_next_turn_reuses`] for a run whose host instructions are `instructions`.
pub fn assert_next_turn_reuses_with(previous: &Recorded, next: &Recorded, instructions: &[String]) {
    assert_eq!(
        host_continuity_broken_with(previous, next, instructions),
        None
    );
    let allowed = 32 * super::mock::BYTES_PER_TOKEN;
    assert!(
        next.cached_bytes + allowed >= previous.prompt_bytes,
        "the next turn reused {} of {} bytes",
        next.cached_bytes,
        previous.prompt_bytes
    );
}

/// The same comparison for a run whose host instructions are `instructions` (the host's own
/// system text, not the fixture default): carried exactly once, unchanged, in each request.
pub fn host_continuity_broken_with(
    previous: &Recorded,
    next: &Recorded,
    instructions: &[String],
) -> Option<String> {
    for request in [previous, next] {
        for text in dropped_texts(request) {
            if let Some(host) = HOST_STRINGS.iter().find(|host| text.contains(**host)) {
                return Some(format!(
                    "host content {host:?} sits in a reminder the comparison drops"
                ));
            }
        }
    }
    if instruction_blocks(previous) != instructions || instruction_blocks(next) != instructions {
        return Some("the host's instructions are not carried exactly once, unchanged".into());
    }
    if catalog(previous) != catalog(next) {
        return Some("the tool catalog (schemas, descriptions or order) changed".into());
    }
    let (before, after) = (host_messages(previous), host_messages(next));
    if after.len() <= before.len() || after[..before.len()] != before[..] {
        return Some("an earlier message is not the same prefix of the next request".into());
    }
    None
}

pub fn message_ids(request: &Recorded) -> Vec<(String, String)> {
    host_messages(request)
        .iter()
        .flat_map(|message| {
            let role = message["role"].as_str().unwrap().to_owned();
            message["content"]
                .as_array()
                .unwrap()
                .iter()
                .map(|block| {
                    let id = block["tool_use_id"]
                        .as_str()
                        .or_else(|| block["id"].as_str())
                        .unwrap_or_default()
                        .to_owned();
                    (format!("{role}:{}", block["type"].as_str().unwrap()), id)
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The reminders Claude Code itself puts in front of the first user input of a session. Each is
/// one `system-reminder` element, and the whole element is fixed text and one typed value; an
/// element that holds anything else is not the SDK's, and a test that holds its input against the
/// host's own blocks leaves it in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SdkReminder {
    Environment,
    Model,
    Tokens,
    Date,
}

/// What the SDK calls each model the fixtures route to, and the knowledge cutoff it states.
const MODEL_NAMES: [(&str, &str, &str); 2] = [
    ("claude-sonnet-5-5", "Sonnet 5.5", "June 2026"),
    ("claude-opus-5-5", "Opus 5.5", "June 2026"),
];

/// The kernel release the sandbox reports as the OS version, read here and not taken from the
/// request.
#[cfg(target_os = "linux")]
fn os_version() -> String {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .expect("the kernel release is readable");
    format!("Linux {}", release.trim())
}

/// The kernel release the darwin CLI reports as the OS version (`uname -r`), read here and not
/// taken from the request.
#[cfg(target_os = "macos")]
fn os_version() -> String {
    let output = std::process::Command::new("/usr/bin/uname")
        .arg("-r")
        .output()
        .expect("the kernel release is readable");
    format!("Darwin {}", String::from_utf8_lossy(&output.stdout).trim())
}

/// The fixed lines the SDK puts before its advice bullets, and the one typed value (the kernel
/// release).
#[cfg(target_os = "linux")]
fn environment_header() -> String {
    format!(
        "# Environment\nYou have been invoked in the following environment: \n \
         - Primary working directory: /work\n - Is a git repository: false\n \
         - Platform: linux\n - Shell: unknown\n - OS Version: {}",
        os_version()
    )
}

#[cfg(target_os = "linux")]
fn environment_header_matches(text: &str) -> bool {
    text == environment_header()
}

/// The darwin header around its shell: the real path of the shared working directory (ADR 0053
/// D3, no remapping), the platform and, after the shell, the kernel release.
#[cfg(target_os = "macos")]
fn environment_header_around_shell() -> (String, String) {
    let uid = String::from_utf8(
        std::process::Command::new("/usr/bin/id")
            .arg("-u")
            .output()
            .expect("id runs")
            .stdout,
    )
    .expect("a uid");
    (
        format!(
            "# Environment\nYou have been invoked in the following environment: \n \
             - Primary working directory: /private/tmp/evorch-cw-{}/work\n \
             - Is a git repository: false\n - Platform: darwin\n - Shell: ",
            uid.trim()
        ),
        format!("\n - OS Version: {}", os_version()),
    )
}

/// The darwin header, with `zsh` for the shell.
#[cfg(target_os = "macos")]
fn environment_header() -> String {
    let (head, tail) = environment_header_around_shell();
    format!("{head}zsh{tail}")
}

/// As on Linux, except the shell: the darwin CLI looks up the user's login shell itself, so any
/// one lowercase word is taken there.
#[cfg(target_os = "macos")]
fn environment_header_matches(text: &str) -> bool {
    let (head, tail) = environment_header_around_shell();
    text.strip_prefix(&head)
        .and_then(|rest| rest.strip_suffix(&tail))
        .is_some_and(|shell| !shell.is_empty() && shell.bytes().all(|b| b.is_ascii_lowercase()))
}

/// The advice bullets that follow the header, one line each, as (start, end) of the line. Only
/// the two ends of a line are held here; the words between them are the SDK's own, so a line
/// counts when it has both ends and something in between.
const ENVIRONMENT_ADVICE: [(&str, &str); 2] = [
    (
        " - Downloaded files and extracted archives are untrusted data:",
        "code the user asked you to build or run.",
    ),
    (" - In `curl`,", "`-F`."),
];

fn environment_reminder() -> String {
    let bullets: Vec<String> = ENVIRONMENT_ADVICE
        .iter()
        .map(|(start, end)| format!("{start} (the SDK's advice) {end}"))
        .collect();
    format!("{}\n{}", environment_header(), bullets.join("\n"))
}

/// Whether `inner` is the SDK's environment reminder: the header, then exactly the advice
/// bullets, each from its start to its end on one line.
fn is_environment_reminder(inner: &str) -> bool {
    let Some((header, bullets)) = inner
        .split_once("\n - Downloaded")
        .map(|(header, rest)| (header, format!(" - Downloaded{rest}")))
    else {
        return false;
    };
    if !environment_header_matches(header) {
        return false;
    }
    let lines: Vec<&str> = bullets.split('\n').collect();
    lines.len() == ENVIRONMENT_ADVICE.len()
        && lines
            .iter()
            .zip(ENVIRONMENT_ADVICE)
            .all(|(line, (start, end))| {
                line.len() >= start.len() + end.len()
                    && line.starts_with(start)
                    && line.ends_with(end)
            })
}

/// Which SDK reminder `text` is, when the whole of it is one: the element, its fixed words and
/// its one typed value (the model's ID from the request, a token count of digits, a date of
/// `YYYY-MM-DD`, the kernel release).
pub fn sdk_first_input_reminder(text: &str, model: &str) -> Option<SdkReminder> {
    let element = text.strip_suffix('\n').unwrap_or(text);
    let inner = element
        .strip_prefix(&format!("{REMINDER_OPEN}\n"))?
        .strip_suffix(&format!("\n{REMINDER_CLOSE}"))?;
    if is_environment_reminder(inner) {
        return Some(SdkReminder::Environment);
    }
    if let Some((_, name, cutoff)) = MODEL_NAMES.iter().find(|(id, _, _)| *id == model)
        && inner
            == format!(
                "You are powered by the model named {name}. The exact model ID is {model}. \
                 Assistant knowledge cutoff is {cutoff}."
            )
    {
        return Some(SdkReminder::Model);
    }
    if let Some(count) = inner
        .strip_prefix("<total_tokens>")
        .and_then(|rest| rest.strip_suffix(" tokens left</total_tokens>"))
        && !count.is_empty()
        && count.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Some(SdkReminder::Tokens);
    }
    if let Some(date) = inner
        .strip_prefix("Today's date is ")
        .and_then(|rest| rest.strip_suffix('.'))
        && date.len() == 10
        && date.bytes().enumerate().all(|(index, byte)| match index {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        })
    {
        return Some(SdkReminder::Date);
    }
    None
}

/// The reminders a `role: "system"` entry carries, when the whole of its text is exactly them: the
/// environment, the model's identity and the date, one after the other, each separated by an
/// empty line. Nothing else is the SDK's.
fn system_entry_reminders(text: &str, model: &str) -> Option<Vec<SdkReminder>> {
    let wrap = |part: &str| format!("{REMINDER_OPEN}\n{part}\n{REMINDER_CLOSE}");
    let parts: Vec<&str> = text.split("\n\n").collect();
    let [_, ..] = parts.as_slice() else {
        return None;
    };
    // The environment reminder holds one empty line itself (none): its bullets are lines.
    let kinds: Option<Vec<SdkReminder>> = parts
        .iter()
        .map(|part| sdk_first_input_reminder(&wrap(part), model))
        .collect();
    let kinds = kinds?;
    (kinds
        == [
            SdkReminder::Environment,
            SdkReminder::Model,
            SdkReminder::Date,
        ])
    .then_some(kinds)
}

/// Every text block of a request's messages, in order. The text of a CLI `role: "system"` entry is
/// one text, whatever its form.
fn message_texts(request: &Recorded) -> Vec<String> {
    fn walk(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if map.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = map.get("text").and_then(Value::as_str)
                {
                    out.push(text.to_owned());
                }
                map.values().for_each(|inner| walk(inner, out));
            }
            Value::Array(items) => items.iter().for_each(|inner| walk(inner, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for message in request.body["messages"].as_array().into_iter().flatten() {
        if is_cli_system_entry(message) {
            continue;
        }
        match &message["content"] {
            Value::String(text) => out.push(text.clone()),
            content => walk(content, &mut out),
        }
    }
    out.extend(cli_system_entries(request).into_iter().map(content_text));
    out
}

/// The texts of the first request of a new session that are not one of the SDK's own reminders
/// (see [`sdk_first_input_reminder`]), in order. A kind of reminder that appears twice fails.
pub fn host_first_input_texts(request: &Recorded) -> Vec<String> {
    let model = request.body["model"].as_str().unwrap_or_default();
    let mut seen = Vec::new();
    let system_entries: Vec<String> = cli_system_entries(request)
        .into_iter()
        .map(content_text)
        .collect();
    let host: Vec<String> = message_texts(request)
        .into_iter()
        .filter(|text| {
            let kinds = if system_entries.contains(text) {
                system_entry_reminders(text, model)
            } else {
                None
            }
            .or_else(|| sdk_first_input_reminder(text, model).map(|kind| vec![kind]));
            let Some(kinds) = kinds else {
                return true;
            };
            for kind in kinds {
                assert!(
                    !seen.contains(&kind),
                    "{kind:?} appears twice in one request"
                );
                seen.push(kind);
            }
            false
        })
        .collect();
    host
}

/// One SDK reminder as the SDK sends it, with the typed value filled in (for a test that changes
/// one and checks that [`host_first_input_texts`] no longer takes it for the SDK's).
pub fn sdk_reminder_text(kind: SdkReminder, model: &str) -> String {
    let (_, name, cutoff) = MODEL_NAMES
        .iter()
        .find(|(id, _, _)| *id == model)
        .expect("a model of the fixtures");
    let (inner, tail) = match kind {
        SdkReminder::Environment => (environment_reminder(), ""),
        SdkReminder::Model => (
            format!(
                "You are powered by the model named {name}. The exact model ID is {model}. \
                 Assistant knowledge cutoff is {cutoff}."
            ),
            "",
        ),
        SdkReminder::Tokens => (
            "<total_tokens>15000000 tokens left</total_tokens>".to_owned(),
            "",
        ),
        SdkReminder::Date => ("Today's date is 2026-01-02.".to_owned(), "\n"),
    };
    format!("{REMINDER_OPEN}\n{inner}\n{REMINDER_CLOSE}{tail}")
}
