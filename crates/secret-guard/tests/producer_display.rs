use secret_guard::{SecretRedactor, json_redacted, quote_redacted};
use serde_json::json;

#[test]
fn producer_display_keeps_original_serialization_when_no_rule_matches() {
    let redactor = SecretRedactor::with_known_values([]);
    let text = "left\u{7}\t界\nright";
    let value = json!({"one": [text, 2], "two": null});
    let debug = quote_redacted(&redactor, text);
    let json = json_redacted(&redactor, &value);
    assert!(
        debug.text == format!("{text:?}"),
        "Rust Debug format changed"
    );
    let compact = value.to_string();
    assert!(json.text == compact, "compact JSON format changed");
    assert!(
        !debug.omitted && debug.replacements == 0,
        "unexpected text redaction"
    );
    assert!(
        !json.omitted && json.replacements == 0,
        "unexpected JSON redaction"
    );
    assert!(
        debug.text != serde_json::to_string(text).unwrap(),
        "formats not distinguished"
    );
}

#[test]
fn producer_display_protects_decoded_values_and_keys() {
    let sample = ["gh", "p_", &"g".repeat(36)].concat();
    let redactor = SecretRedactor::with_known_values([]);
    let plain = format!("\t{sample}");
    let nested = json!([{"nested": {plain.clone(): format!("\n{sample}")}}]);
    assert!(
        !redactor.redaction_counts(&plain).is_empty(),
        "decoded sample not detected"
    );
    for (display, expected) in [(format!("{plain:?}"), 1), (nested.to_string(), 2)] {
        let safe = redactor.redact(&display);
        assert!(
            safe.count == expected && !safe.text.contains(&sample),
            "the escaped display must protect the same slots as decoded text"
        );
    }
    let safe_debug = quote_redacted(&redactor, &plain);
    assert!(
        safe_debug.replacements == 1 && !safe_debug.omitted && !safe_debug.text.contains(&sample),
        "Debug missed decoded value"
    );
    let safe_json = json_redacted(&redactor, &nested);
    let parsed: serde_json::Value =
        serde_json::from_str(&safe_json.text).unwrap_or_else(|_| panic!("safe JSON did not parse"));
    assert!(
        safe_json.replacements == 2 && !safe_json.omitted && !parsed.to_string().contains(&sample),
        "JSON missed decoded key or value"
    );
    let known = ["local fixture", "\t", "with controls"].concat();
    let configured = SecretRedactor::with_known_values([known.clone()]);
    let quoted = quote_redacted(&configured, &format!("before {known} after"));
    assert!(
        quoted.replacements == 1 && !quoted.omitted && !quoted.text.contains("local fixture"),
        "known control string survived quote"
    );
}

#[test]
fn producer_display_omits_instead_of_returning_a_quoted_notice_or_null() {
    let known = ["local fixture", "\t", "with controls"].concat();
    let marker = SecretRedactor::with_known_values([known.clone()])
        .redact(&known)
        .text;
    let redactor = SecretRedactor::with_known_values([known.clone(), marker]);
    let quote = quote_redacted(&redactor, &known);
    let json = json_redacted(&redactor, &json!({"value": known}));
    for safe in [quote, json] {
        assert!(
            safe.omitted && safe.text == "[Tool output omitted]",
            "bad fixed-point omission"
        );
    }
}
