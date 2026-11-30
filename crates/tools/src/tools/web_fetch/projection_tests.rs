use super::*;
use crate::tools::projection_test::with_known_value;
use reqwest::{StatusCode, header::HeaderMap};
use truncate::MAX_MODEL_OUTPUT_BYTES as CAP;

fn show(raw: &str) -> ToolResult {
    let url = "https://example.test/";
    process_response(
        &WebFetchArgs {
            url: url.into(),
            selector: None,
            format: OutputFormat::Html,
        },
        GuardedResponse {
            status: StatusCode::OK,
            headers: HeaderMap::from_iter([(CONTENT_LENGTH, "123".parse().expect("valid header"))]),
            body: raw.as_bytes().to_vec(),
            final_url: url.parse().expect("response URL"),
            redirect_count: 0,
        },
    )
}

fn check_metadata(result: &ToolResult, raw_len: usize) {
    let detail = result.detail.as_ref().expect("web fetch detail");
    assert!(
        detail["truncated"] == (raw_len > CAP),
        "raw truncation changed"
    );
    assert!(
        detail["decompressed_bytes"] == raw_len && detail["content_length"] == 123,
        "HTTP size fields changed"
    );
    if raw_len > CAP {
        assert!(
            detail["original_bytes"] == raw_len && detail["truncation_hint"].is_string(),
            "truncation metadata changed"
        );
    } else {
        assert!(
            detail.get("original_bytes").is_none() && detail.get("truncation_hint").is_none(),
            "unexpected truncation metadata"
        );
    }
}

#[test]
fn web_fetch_projects_across_its_extracted_byte_limit() {
    let left = ["fixture", " fragment"].concat();
    let value = [left.as_str(), "界continuation"].concat();
    let case = concat!(
        module_path!(),
        "::web_fetch_projects_across_its_extracted_byte_limit"
    );
    if !with_known_value(
        case,
        &value,
        "web_fetch exposed the crossing value or replenished from beyond the byte limit",
    ) {
        return;
    }
    let pad = "x".repeat(CAP - left.len() - 1);
    let raw = format!("{pad}{value}outside marker");
    let shown = show(&raw);
    assert!(
        shown.content == pad,
        "crossing fragment was shown or the display window grew"
    );
    assert!(
        shown.has_agent_redactions(),
        "boundary projection lost its redaction fact"
    );
    check_metadata(&shown, raw.len());
}

#[test]
fn web_fetch_preserves_budget_after_expanding() {
    let value = ["short", " fixture"].concat();
    let case = concat!(
        module_path!(),
        "::web_fetch_preserves_budget_after_expanding"
    );
    if !with_known_value(
        case,
        &value,
        "web_fetch did not replace the inner value and preserve the byte budget",
    ) {
        return;
    }
    let raw = format!(
        "{value} {}outside marker",
        "界".repeat((CAP - value.len() + 1) / 3)
    );
    let shown = show(&raw);
    assert!(
        !shown.content.starts_with(&value)
            && shown.content.len() <= CAP
            && !shown.content.contains("outside marker"),
        "replacement grew the old display budget or left the value"
    );
    assert!(
        shown.has_agent_redactions(),
        "internal projection lost its redaction fact"
    );
    check_metadata(&shown, raw.len());
    let uncut = show(&value);
    assert!(
        uncut.content == value && !uncut.has_agent_redactions(),
        "uncut response no longer delegates redaction to the unchanged path"
    );
    check_metadata(&uncut, value.len());
}

#[test]
fn web_fetch_does_not_replenish_after_shrinking() {
    let value = ["long ", &"wide".repeat(120)].concat();
    let case = concat!(
        module_path!(),
        "::web_fetch_does_not_replenish_after_shrinking"
    );
    if !with_known_value(
        case,
        &value,
        "web_fetch did not remove the long inner value without replenishing",
    ) {
        return;
    }
    let raw = format!(
        "{value} {}outside marker",
        "x".repeat(CAP - value.len() - 1)
    );
    let shown = show(&raw);
    assert!(
        !shown.content.starts_with(&value)
            && shown.content.len() < CAP
            && !shown.content.contains("outside marker"),
        "shortened window showed the value or was replenished"
    );
    assert!(
        shown.has_agent_redactions(),
        "shrinking projection lost its redaction fact"
    );
    check_metadata(&shown, raw.len());
}

#[test]
fn web_fetch_keeps_its_old_nonsecret_byte_and_character_boundaries() {
    for raw in [
        "x".repeat(CAP - 1),
        "x".repeat(CAP),
        "x".repeat(CAP + 1),
        format!("{}界", "x".repeat(CAP - 1)),
    ] {
        let shown = show(&raw);
        let mut end = raw.len().min(CAP);
        while !raw.is_char_boundary(end) {
            end -= 1;
        }
        assert!(
            shown.content == raw[..end] && !shown.has_agent_redactions(),
            "old non-secret byte window changed"
        );
        check_metadata(&shown, raw.len());
    }
}
