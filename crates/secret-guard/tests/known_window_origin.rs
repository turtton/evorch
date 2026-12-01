use secret_guard::{SecretRedactor, project_window_with_origin, redact_text_to_fixed_point};

#[test]
fn known_origin_keeps_harmless_window_byte_exact() {
    let redactor = SecretRedactor::with_known_values([]);
    let left = "\\".repeat(redactor.max_credential_len() + 2);
    let display = " harmless window: café\n";

    let base = redact_text_to_fixed_point(&redactor, display);
    let projected = project_window_with_origin(&redactor, &left, display, "", true);
    assert!(
        !projected.omitted && projected.text.as_bytes() == base.text.as_bytes(),
        "known-origin projection changed the harmless display"
    );
}

#[test]
fn known_origin_still_protects_window() {
    let first = "orchard survey";
    let last = " reference station";
    let value = [first, last].concat();
    let redactor = SecretRedactor::with_known_values([value.clone()]);
    let left = "\\".repeat(redactor.max_credential_len() + 2);
    let trailing = " follows\n";
    let display = [" note: ", &value, trailing].concat();

    let projected = project_window_with_origin(&redactor, &left, &display, "", true);
    assert!(
        !projected.omitted
            && projected.replacements > 0
            && !projected.text.contains(&value)
            && projected.text.ends_with(trailing),
        "known-origin projection failed to retain only protected display"
    );
}
