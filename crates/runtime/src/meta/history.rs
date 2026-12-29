use super::threads::normalize::{is_plan_io, is_plan_refusal};
use super::{DispatchResult, error, parse, serialize};
use crate::RunId;
use crate::agent_loop::LoopState;
use crate::continuity::HistorySource;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

const CHUNK_BYTES: usize = 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    source: Option<String>,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
    #[serde(default)]
    content_offset: usize,
}

pub(super) fn read(state: &LoopState, input: Value) -> DispatchResult {
    let args = match parse::<Args>(input) {
        Ok(args) => args,
        Err(reason) => return error(reason),
    };
    let source = args.source.as_deref().unwrap_or("self");
    let (source_run_id, mut records) = if source == "self" {
        (
            state.caller_run_id().to_string(),
            crate::continuity::evidence_records(&state.context.messages),
        )
    } else if let Some(snapshot) = state
        .continuity
        .sources
        .iter()
        .find(|item| item.source == source)
    {
        let records = match serde_json::from_str::<Vec<Value>>(&snapshot.records_json) {
            Ok(messages) => messages,
            Err(reason) => return error(format!("history_source_invalid: {reason}")),
        };
        (snapshot.source_run_id.clone(), records)
    } else {
        return error(denied(
            source,
            state.caller_run_id(),
            &state.continuity.sources,
        ));
    };
    hide_plan_io(&mut records);
    match page(
        source,
        &source_run_id,
        &records,
        args.offset,
        args.limit.unwrap_or(4),
        args.content_offset,
    ) {
        Ok(value) => serialize(&value),
        Err(reason) => error(reason),
    }
}

/// Replaces plan tool input and output, results whose tool is unknown and the refusal of a named
/// plan task with a placeholder, and drops the plan task a `delegate` or `ask_user` call names,
/// which keeps every other field. Records are kept, so offsets, counts and the other records read
/// exactly as before.
fn hide_plan_io(records: &mut [Value]) {
    let mut tools: HashMap<String, Option<String>> = HashMap::new();
    for content in records.iter().map(|record| &record["content"]) {
        if content["type"] == "tool_use"
            && let (Some(id), Some(name)) = (content["id"].as_str(), content["name"].as_str())
        {
            tools
                .entry(id.to_owned())
                .and_modify(|old| {
                    if old.as_deref() != Some(name) {
                        *old = None;
                    }
                })
                .or_insert_with(|| Some(name.to_owned()));
        }
    }
    for record in records {
        let content = &record["content"];
        let hidden = match content["type"].as_str() {
            Some("tool_use") => is_plan_io(false, content["name"].as_str()),
            Some("tool_result") => {
                let name = content["tool_call_id"]
                    .as_str()
                    .and_then(|id| tools.get(id))
                    .and_then(Option::as_deref);
                is_plan_io(true, name) || is_plan_refusal(name, &result_text(content))
            }
            _ => false,
        };
        if hidden {
            record["content"] = json!({"type":"omitted","reason":"conversation_plan_io"});
        } else if record["content"]["type"] == "tool_use" {
            let name = record["content"]["name"].as_str().map(str::to_owned);
            storage::thread_index::drop_plan_task_id(
                name.as_deref(),
                &mut record["content"]["input"],
            );
        }
    }
}

/// The text parts of a saved tool result, as the other history tools join them.
fn result_text(content: &Value) -> String {
    content["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Builds the denial guidance; `history_source_denied` stays first for callers
/// that match on the code.
fn denied(source: &str, caller: RunId, sources: &[HistorySource]) -> String {
    let mut message = String::from("history_source_denied: ");
    if let Some(handle) = suggestion(source, caller, sources) {
        message.push_str(&format!("did you mean \"{handle}\"? "));
    }
    message.push_str("Source must be \"self\" or a handoff:<run-id> handle listed in [history-sources]. Available: \"self\" (this run's history)");
    if sources.is_empty() {
        message.push_str("; no handoff handles in this run.");
    } else {
        // freeze enforces the same cap, so this lists every handle.
        for item in sources.iter().take(crate::continuity::MAX_SOURCES) {
            message.push_str(&format!(", \"{}\"", item.source));
        }
        message.push('.');
    }
    message.push_str(" Run IDs and GUI thread IDs (escalation-run-<id>, thread-<n>) are not handles; other threads' and runs' histories cannot be read with this tool. Use run_output for a direct child or parent. For another thread's conversation, use thread_read with its thread ID or a run ID in it. If thread_read denies a thread outside your project, ask the user to name its ID in this conversation or to share the needed part.");
    message
}

/// Maps a run ID, or an escalation thread ID named after one, to the source
/// that reads that run's history.
fn suggestion<'a>(source: &str, caller: RunId, sources: &'a [HistorySource]) -> Option<&'a str> {
    let run = source
        .strip_prefix("escalation-")
        .unwrap_or(source)
        .parse::<RunId>()
        .ok()?;
    if run == caller {
        return Some("self");
    }
    sources
        .iter()
        .find(|item| {
            item.source_run_id
                .parse::<RunId>()
                .is_ok_and(|id| id == run)
        })
        .map(|item| item.source.as_str())
}

fn page(
    source: &str,
    run: &str,
    records: &[Value],
    offset: usize,
    limit: usize,
    content_offset: usize,
) -> Result<Value, String> {
    if !(1..=4).contains(&limit) {
        return Err("history_limit_invalid: limit must be 1-4".into());
    }
    if offset > records.len() || (offset == records.len() && content_offset != 0) {
        return Err("history_offset_invalid".into());
    }
    let mut result = Vec::new();
    let mut next_offset = offset;
    let mut next_content_offset = None;
    for (index, record) in records.iter().enumerate().skip(offset).take(limit) {
        let text = serde_json::to_string(record).map_err(|e| e.to_string())?;
        let start = if index == offset { content_offset } else { 0 };
        if start > text.len() || !text.is_char_boundary(start) {
            return Err("history_content_offset_invalid: expected a UTF-8 boundary".into());
        }
        let mut end = start.saturating_add(CHUNK_BYTES).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        result.push(json!({"offset":index, "content_offset":start, "content":&text[start..end], "total_bytes":text.len()}));
        if end < text.len() {
            next_offset = index;
            next_content_offset = Some(end);
            break;
        }
        next_offset = index + 1;
    }
    Ok(
        json!({"source":source,"source_run_id":run,"record_count":records.len(),"records":result,
        "next_offset":(next_offset < records.len()).then_some(next_offset),"next_content_offset":next_content_offset}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &str = "history_source_denied: ";
    const ULID_RUN: &str = "run-01m5mazm28w62cwmpqh16nkh8s";

    fn handle(run: &str) -> HistorySource {
        HistorySource {
            source: format!("handoff:{run}"),
            source_run_id: run.into(),
            records_json: "[]".into(),
            message_count: 0,
        }
    }

    #[test]
    fn denial_without_handles_offers_only_self_and_says_there_are_none() {
        let message = denied(&format!("escalation-{ULID_RUN}"), RunId::new(1), &[]);
        assert!(message.starts_with(CODE), "{message}");
        assert!(message.contains(r#""self""#), "{message}");
        assert!(message.contains("no handoff handles"), "{message}");
        assert!(!message.contains("did you mean"), "{message}");
        assert!(!message.contains(r#""handoff:"#), "{message}");
    }

    #[test]
    fn denial_lists_handles_and_suggests_the_matching_one_for_run_or_thread_ids() {
        let caller = RunId::new(1);
        let sources = [handle(ULID_RUN), handle("run-7")];
        let escalation_thread = format!("escalation-{ULID_RUN}");
        for (source, suggestion) in [
            (ULID_RUN, Some("handoff:run-01m5mazm28w62cwmpqh16nkh8s")),
            (
                escalation_thread.as_str(),
                Some("handoff:run-01m5mazm28w62cwmpqh16nkh8s"),
            ),
            ("run-7", Some("handoff:run-7")),
            ("run-1", Some("self")),
            ("escalation-run-1", Some("self")),
            ("run-8", None),
            ("escalation-run-8", None),
            ("handoff:run-8", None),
            ("thread-3", None),
        ] {
            let message = denied(source, caller, &sources);
            assert!(message.starts_with(CODE), "{message}");
            for listed in [
                "self",
                "handoff:run-01m5mazm28w62cwmpqh16nkh8s",
                "handoff:run-7",
            ] {
                assert!(message.contains(&format!("\"{listed}\"")), "{message}");
            }
            assert!(!message.contains("no handoff handles"), "{message}");
            match suggestion {
                Some(handle) => assert!(
                    message.contains(&format!("did you mean \"{handle}\"?")),
                    "{source}: {message}"
                ),
                None => assert!(!message.contains("did you mean"), "{source}: {message}"),
            }
        }
    }

    #[test]
    fn denial_points_other_threads_to_thread_read_without_calling_them_unreadable() {
        let caller = RunId::new(1);
        for (source, sources) in [
            ("thread-3", Vec::new()),
            ("escalation-run-8", vec![handle("run-7")]),
            (ULID_RUN, vec![handle(ULID_RUN)]),
        ] {
            let message = denied(source, caller, &sources);
            assert!(message.starts_with(CODE), "{message}");
            assert!(
                message.contains("For another thread's conversation, use thread_read"),
                "{message}"
            );
            assert!(message.contains("run_output"), "{message}");
            assert!(!message.contains("cannot be read here"), "{message}");
            assert!(
                message.contains("name its ID in this conversation"),
                "{message}"
            );
        }
        let message = denied(ULID_RUN, caller, &[handle(ULID_RUN)]);
        assert!(message.starts_with(&format!("{CODE}did you mean \"handoff:{ULID_RUN}\"? ")));
    }

    #[test]
    fn pages_reassemble_long_utf8_evidence_and_exclude_hidden_content() {
        let mut context = crate::AgentContext::new(crate::RunId::new(1), crate::Role::Worker);
        context.push_system("hidden instructions");
        context.push_user(&"日本語証拠".repeat(1800));
        context.push_user("last evidence");
        let expected =
            serde_json::to_string(&crate::continuity::evidence_records(&context.messages)[0])
                .unwrap();
        let mut gathered = String::new();
        let mut cursor = 0;
        loop {
            let result = page(
                "self",
                "run-1",
                &crate::continuity::evidence_records(&context.messages),
                0,
                1,
                cursor,
            )
            .unwrap();
            let chunk = result["records"][0]["content"].as_str().unwrap();
            assert!(chunk.len() <= CHUNK_BYTES);
            gathered.push_str(chunk);
            match result["next_content_offset"].as_u64() {
                Some(next) => cursor = next as usize,
                None => {
                    assert_eq!(result["next_offset"], 1);
                    break;
                }
            }
        }
        assert_eq!(gathered, expected);
        assert!(!gathered.contains("hidden instructions"));
        let text_offset = expected.find('日').unwrap();
        assert!(
            page(
                "self",
                "run-1",
                &crate::continuity::evidence_records(&context.messages),
                0,
                1,
                text_offset + 1
            )
            .is_err()
        );
        assert!(
            page(
                "self",
                "run-1",
                &crate::continuity::evidence_records(&context.messages),
                usize::MAX,
                1,
                0
            )
            .is_err()
        );
        assert!(
            page(
                "self",
                "run-1",
                &crate::continuity::evidence_records(&context.messages),
                0,
                5,
                0
            )
            .is_err()
        );
    }

    fn plan_history() -> Vec<providers::Message> {
        use providers::{ContentBlock, Message, Role, ToolResultContent};
        let result = |id: &str, body: &str| ContentBlock::ToolResult {
            tool_call_id: id.into(),
            content: vec![ToolResultContent::Text { text: body.into() }],
            is_error: false,
        };
        let call = |id: &str, name: &str, input: Value| ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        };
        vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "ORDINARYTEXT".into(),
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    call("u", "plan_update", json!({"title":"PLANCANARY-IN"})),
                    call("r", "plan_read", json!({})),
                    call("s", "shell", json!({"cmd":"OTHERTOOLINPUT"})),
                ],
            },
            Message {
                role: Role::User,
                content: vec![
                    result("u", "PLANCANARY-UPDATE"),
                    result("r", "PLANCANARY-READ"),
                    result("s", "OTHERTOOLRESULT"),
                    result("lost", "PLANCANARY-ORPHAN"),
                ],
            },
        ]
    }

    #[test]
    fn plan_input_and_output_are_replaced_in_place_for_self_and_handoff_records() {
        let records = crate::continuity::evidence_records(&plan_history());
        // A handoff source is frozen JSON, read back at call time.
        let frozen: Vec<Value> =
            serde_json::from_str(&serde_json::to_string(&records).unwrap()).unwrap();
        for mut records in [records, frozen] {
            let before = records.len();
            hide_plan_io(&mut records);
            assert_eq!(records.len(), before);
            let mut shown = String::new();
            let mut offset = 0;
            while offset < records.len() {
                let result = page("self", "run-1", &records, offset, 4, 0).unwrap();
                assert_eq!(result["record_count"], before);
                shown.push_str(&result["records"].to_string());
                match result["next_offset"].as_u64() {
                    Some(next) => offset = next as usize,
                    None => break,
                }
            }
            assert!(!shown.contains("PLANCANARY"), "{shown}");
            assert!(!shown.contains("plan_update"), "{shown}");
            assert!(!shown.contains("plan_read"), "{shown}");
            for kept in ["ORDINARYTEXT", "OTHERTOOLINPUT", "OTHERTOOLRESULT"] {
                assert!(shown.contains(kept), "{kept}: {shown}");
            }
            assert_eq!(shown.matches("conversation_plan_io").count(), 5, "{shown}");
            // Positions of the kept records do not move.
            assert_eq!(records[3]["content"]["name"], "shell");
            assert_eq!(records[3]["block_index"], 2);
        }
    }

    #[test]
    fn a_delegate_loses_only_the_plan_leaf_it_names_and_its_refusal_is_replaced_in_place() {
        use providers::{ContentBlock, Message, Role, ToolResultContent};
        let refusal = format!(
            "{} cannot be used: PLANLINK-REFUSAL",
            crate::conversation_plan::link::PLAN_LINK_REFUSAL
        );
        let call = |id: &str, input: Value| ContentBlock::ToolUse {
            id: id.into(),
            name: "delegate".into(),
            input,
        };
        let result = |id: &str, text: &str, is_error: bool| ContentBlock::ToolResult {
            tool_call_id: id.into(),
            content: vec![ToolResultContent::Text { text: text.into() }],
            is_error,
        };
        let target = json!({"role": "explorer"});
        let history = vec![
            Message {
                role: Role::Assistant,
                content: vec![
                    call(
                        "linked",
                        json!({"target": target, "prompt": "SAMEPROMPT", "plan_task_id": "PLANLINK-ID"}),
                    ),
                    call("plain", json!({"target": target, "prompt": "SAMEPROMPT"})),
                    call(
                        "mention",
                        json!({
                            "target": {"role": "explorer", "plan_task_id": "NESTED-KEEP"},
                            "prompt": "explain plan_task_id",
                            "plan_task_id": "PLANLINK-ID",
                        }),
                    ),
                ],
            },
            Message {
                role: Role::User,
                content: vec![
                    result("linked", &refusal, true),
                    result("plain", "ORDINARYANSWER", false),
                    result("mention", "MENTIONANSWER", false),
                ],
            },
        ];
        let saved = serde_json::to_string(&history).unwrap();
        let mut records = crate::continuity::evidence_records(&history);
        let before: Vec<_> = records
            .iter()
            .map(|record| {
                (
                    record["block_index"].clone(),
                    record["content"]["id"].clone(),
                )
            })
            .collect();
        hide_plan_io(&mut records);
        // Same records at the same positions; only the contents changed.
        assert_eq!(records.len(), before.len());
        let after: Vec<_> = records
            .iter()
            .map(|record| {
                (
                    record["block_index"].clone(),
                    record["content"]["id"].clone(),
                )
            })
            .collect();
        assert_eq!(before.iter().filter(|(_, id)| !id.is_null()).count(), 3);
        assert_eq!(after.iter().filter(|(_, id)| !id.is_null()).count(), 3);
        let content = |index: usize| records[index]["content"].clone();
        let linked = content(0);
        let plain = content(1);
        assert_eq!(linked["input"], plain["input"], "only the leaf differs");
        assert_eq!(linked["input"]["prompt"], "SAMEPROMPT");
        assert!(content(2)["input"]["target"]["plan_task_id"] == "NESTED-KEEP");
        assert!(content(2)["input"].get("plan_task_id").is_none());
        assert_eq!(content(3)["type"], "omitted");
        assert_eq!(content(4)["content"][0]["text"], "ORDINARYANSWER");
        assert_eq!(content(5)["content"][0]["text"], "MENTIONANSWER");
        // The same text whatever the page size.
        let read = |limit: usize| {
            let mut shown = Vec::new();
            let mut offset = 0;
            loop {
                let result = page("self", "run-1", &records, offset, limit, 0).unwrap();
                assert_eq!(result["record_count"], records.len());
                shown.extend(result["records"].as_array().unwrap().clone());
                match result["next_offset"].as_u64() {
                    Some(next) => offset = next as usize,
                    None => break,
                }
            }
            serde_json::to_string(&shown).unwrap()
        };
        let whole = read(4);
        assert_eq!(whole, read(1));
        assert!(!whole.contains("PLANLINK"), "{whole}");
        assert_eq!(whole.matches("conversation_plan_io").count(), 1, "{whole}");
        // The saved messages are what they were.
        assert_eq!(saved, serde_json::to_string(&history).unwrap());
        assert!(saved.contains("PLANLINK-ID"));
    }

    #[test]
    fn an_ask_user_call_loses_its_plan_ref_and_the_refusal_of_one_is_replaced_in_place() {
        use providers::{ContentBlock, Message, Role, ToolResultContent};
        let call = |id: &str, refs: Value| ContentBlock::ToolUse {
            id: id.into(),
            name: "ask_user".into(),
            input: json!({"title": "ASKTITLE", "refs": refs}),
        };
        let result = |id: &str, text: String| ContentBlock::ToolResult {
            tool_call_id: id.into(),
            content: vec![ToolResultContent::Text { text }],
            is_error: true,
        };
        let task = json!({"kind": "plan_task", "task_id": "PLANREF-ID"});
        let artifact = json!({"kind": "artifact", "id": "artifact-kept"});
        let history = vec![
            Message {
                role: Role::Assistant,
                content: vec![
                    call("a0", json!([task, artifact])),
                    call("a1", task.clone()),
                    call("a2", json!([{"kind": "run", "task_id": "PLANREF-ID"}])),
                ],
            },
            Message {
                role: Role::User,
                content: vec![
                    result(
                        "a0",
                        format!(
                            "{} 1 cannot be used: PLANREF-REFUSAL",
                            crate::meta::ASK_PLAN_REF_REFUSAL
                        ),
                    ),
                    result("a1", "invalid arguments: refs".into()),
                    result("a2", "invalid arguments: refs[0]".into()),
                ],
            },
        ];
        let mut records = crate::continuity::evidence_records(&history);
        hide_plan_io(&mut records);
        let content = |index: usize| records[index]["content"].clone();
        assert_eq!(records.len(), 6);
        assert_eq!(content(0)["input"]["refs"], json!([artifact]));
        for index in [1, 2] {
            assert_eq!(content(index)["input"], json!({"title": "ASKTITLE"}));
        }
        assert_eq!(content(3)["type"], "omitted");
        assert_eq!(content(4)["content"][0]["text"], "invalid arguments: refs");
        let shown = serde_json::to_string(&records).unwrap();
        assert!(!shown.contains("PLANREF"), "{shown}");
    }

    #[test]
    fn a_call_id_used_by_two_tools_hides_its_result() {
        use providers::{ContentBlock, Message, Role, ToolResultContent};
        let mut records = crate::continuity::evidence_records(&[
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::ToolUse {
                        id: "x".into(),
                        name: "shell".into(),
                        input: json!({}),
                    },
                    ContentBlock::ToolUse {
                        id: "x".into(),
                        name: "read".into(),
                        input: json!({}),
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: "x".into(),
                    content: vec![ToolResultContent::Text {
                        text: "AMBIGUOUS".into(),
                    }],
                    is_error: false,
                }],
            },
        ]);
        hide_plan_io(&mut records);
        assert!(
            !serde_json::to_string(&records)
                .unwrap()
                .contains("AMBIGUOUS")
        );
        assert_eq!(records[0]["content"]["name"], "shell");
    }
}
