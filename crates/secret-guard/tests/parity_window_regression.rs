use secret_guard::{
    SecretRedactor, project_window, project_window_with_origin, redact_text_to_fixed_point,
};

#[test]
fn parity_independent_windows_preserve_their_safe_display() {
    let value = ["orchard-", "thermometer"].concat();
    let redactor = SecretRedactor::with_known_values([value.clone()]);
    let left = "\\".repeat(redactor.max_credential_len() + 12);
    let redacted_display = ["\nordinary ", &value, "\ncontinuation"].concat();
    for display in [
        "ordinary diagnostic\n",
        "\\ordinary diagnostic\n",
        redacted_display.as_str(),
    ] {
        let expected = redact_text_to_fixed_point(&redactor, display);
        for right in ["", " ordinary context"] {
            for safe in [
                project_window(&redactor, &left, display, right),
                project_window_with_origin(&redactor, "\\", display, right, false),
                project_window_with_origin(&redactor, "", display, right, false),
            ] {
                assert!(
                    !safe.omitted
                        && safe.text == expected.text
                        && safe.replacements == expected.replacements,
                    "parity-independent display was omitted or changed"
                );
            }
        }
    }
}

#[test]
fn parity_dependent_windows_omit_only_when_the_safe_displays_differ() {
    let redactor = SecretRedactor::with_known_values([]);
    let value = ["g", "hp", "_", &"a".repeat(36)].concat();
    let display = ["n", &value, "\nordinary continuation"].concat();
    let even = redact_text_to_fixed_point(&redactor, &["p", "\\\\", &display].concat());
    let odd = redact_text_to_fixed_point(&redactor, &["p", "\\", &display].concat());
    assert!(
        even.replacements == 0 && odd.replacements > 0,
        "sample did not exercise the existing escape parity rule"
    );
    let left = "\\".repeat(redactor.max_credential_len() + 12);
    let escaped_display = ["\\", &display].concat();
    for (normal, ambiguous) in [
        (
            project_window(&redactor, &left, "ordinary continuation", ""),
            project_window(&redactor, &left, &display, ""),
        ),
        (
            project_window_with_origin(&redactor, "\\", "ordinary continuation", "", false),
            project_window_with_origin(&redactor, "\\", &display, "", false),
        ),
        (
            project_window_with_origin(&redactor, "", "\\ordinary continuation", "", false),
            project_window_with_origin(&redactor, "", &escaped_display, "", false),
        ),
    ] {
        assert!(
            !normal.omitted && ambiguous.omitted && !ambiguous.text.contains(&value),
            "omission did not distinguish parity-dependent safe displays"
        );
    }
}
