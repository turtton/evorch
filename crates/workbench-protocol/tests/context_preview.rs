use serde_json::json;
use workbench_protocol::handshake::WireLimits;
use workbench_protocol::namespaces::diagnostics::{
    ContextPreview, ContextPreviewSpec, DiagnosticsQuery, DiagnosticsReply, MAX_PREVIEW_SECTIONS,
};

const REF: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const DIGEST: &str = "0123456789abcdef";

fn preview(mutate: impl FnOnce(&mut serde_json::Value)) -> ContextPreview {
    let mut value = json!({
        "role": "worker", "selected_model": "openai/gpt",
        "window": {"tokens": 200_000, "source": "catalog"},
        "sections": [
            {"index": 0, "kind": "Role baseline", "source": "Bundled preset worker",
             "tokens": 10, "in_system_message": true, "digest": DIGEST},
            {"index": 1, "kind": "Rules", "source": "Files AGENTS.md",
             "tokens": 20, "in_system_message": true, "digest": DIGEST}],
        "sections_omitted": 0,
        "tools": [{"name": "read", "tokens": 5, "digest": DIGEST}], "tools_omitted": 0,
        "excluded_tools": [], "exclusions": [], "snapshot_ref": REF,
    });
    mutate(&mut value);
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_preview_is_bounded_and_every_name_it_carries_is_checked() {
    preview(|_| {}).validate().unwrap();

    for bad in ["", "abc", &REF.to_uppercase(), &format!("{REF}0")] {
        preview(|p| p["snapshot_ref"] = json!(bad))
            .validate()
            .unwrap_err();
    }
    for bad in [
        "",
        "0123456789abcde",
        "0123456789abcdeg",
        "0123456789ABCDEF",
    ] {
        preview(|p| p["sections"][1]["digest"] = json!(bad))
            .validate()
            .unwrap_err();
        preview(|p| p["tools"][0]["digest"] = json!(bad))
            .validate()
            .unwrap_err();
    }
    preview(|p| p["window"] = json!({"tokens": 0, "source": "default"}))
        .validate()
        .unwrap_err();
    preview(|p| p["sections"][1]["index"] = json!(5))
        .validate()
        .unwrap_err();
    preview(|p| p["sections"][0]["source"] = json!("two\nlines"))
        .validate()
        .unwrap_err();
    preview(|p| p["exclusions"] = json!([{"item": "x", "reason": "y".repeat(513)}]))
        .validate()
        .unwrap_err();

    let section = |index: usize| {
        json!({"index": index, "kind": "Rules", "source": "",
               "tokens": 1, "in_system_message": true, "digest": DIGEST})
    };
    let full: Vec<_> = (0..MAX_PREVIEW_SECTIONS).map(section).collect();
    preview(|p| p["sections"] = json!(full)).validate().unwrap();
    let over: Vec<_> = (0..=MAX_PREVIEW_SECTIONS).map(section).collect();
    preview(|p| p["sections"] = json!(over))
        .validate()
        .unwrap_err();
}

#[test]
fn the_reference_of_a_section_read_is_checked_wherever_it_travels() {
    let limits = WireLimits::default();
    let query = |snapshot_ref: &str| -> DiagnosticsQuery {
        serde_json::from_value(json!({"type": "get_context_section", "payload": {
            "operation_id": "op-1", "spec": {"role": "worker"},
            "snapshot_ref": snapshot_ref, "index": 0}}))
        .unwrap()
    };
    query(REF).validate(&limits).unwrap();
    query("abc").validate(&limits).unwrap_err();

    let reply = |snapshot_ref: &str, text: serde_json::Value| -> DiagnosticsReply {
        serde_json::from_value(json!({"type": "context_section", "payload": {
            "operation": {"operation_id": "op-1", "state": {"type": "ready"}, "revision": "2"},
            "data": {"snapshot_ref": snapshot_ref, "index": 0, "text": text}}}))
        .unwrap()
    };
    let ok = json!({"text": "hello", "total_bytes": 5, "truncated": false});
    reply(REF, ok.clone()).validate(&limits).unwrap();
    reply("abc", ok).validate(&limits).unwrap_err();
    reply(
        REF,
        json!({"text": "hello", "total_bytes": 9, "truncated": false}),
    )
    .validate(&limits)
    .unwrap_err();
    let long = "x".repeat(64 * 1024 + 1);
    reply(
        REF,
        json!({"text": long, "total_bytes": 64 * 1024 + 1, "truncated": false}),
    )
    .validate(&limits)
    .unwrap_err();
}

#[test]
fn a_spec_names_a_thread_only_with_its_project_and_bounds_its_skills() {
    let spec =
        |value: serde_json::Value| -> ContextPreviewSpec { serde_json::from_value(value).unwrap() };
    spec(json!({"role": "worker"})).validate().unwrap();
    spec(json!({"role": "worker", "project": "p", "thread": "t"}))
        .validate()
        .unwrap();
    spec(json!({"role": "worker", "thread": "t"}))
        .validate()
        .unwrap_err();
    spec(json!({"role": ""})).validate().unwrap_err();
    spec(json!({"role": "worker", "category": "a\nb"}))
        .validate()
        .unwrap_err();
    let skills: Vec<_> = (0..33).map(|n| format!("skill-{n}")).collect();
    spec(json!({"role": "worker", "load_skills": skills}))
        .validate()
        .unwrap_err();
    // A path is not a field of the spec: the core resolves ids itself.
    assert!(
        serde_json::from_value::<ContextPreviewSpec>(
            json!({"role": "worker", "project_root": "/etc"})
        )
        .is_err()
    );

    let query: DiagnosticsQuery = serde_json::from_value(json!({
        "type": "get_context_preview",
        "payload": {"operation_id": "op-1", "spec": {"role": "worker", "thread": "t"}}}))
    .unwrap();
    query.validate(&WireLimits::default()).unwrap_err();
}
