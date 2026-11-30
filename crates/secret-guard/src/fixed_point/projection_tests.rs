use super::*;

#[test]
fn projects_from_the_old_window_on_either_side() {
    let left = ["fixture", " left"].concat();
    let right = ["fixture", " right"].concat();
    let redactor = SecretRedactor::with_known_values([left.clone(), right.clone()]);
    let (l, left_tail) = left.split_at(5);
    let (right_head, r) = right.split_at(5);
    let middle = " |界| ";
    for (l, window, r) in [
        (l, format!("{left_tail}{middle}"), ""),
        ("", format!("{middle}{right_head}"), r),
        (l, format!("{left_tail}{middle}{right_head}"), r),
    ] {
        let safe = project_window(&redactor, l, &window, r);
        assert!(
            safe.text == middle && safe.replacements == 1 && !safe.omitted,
            "projected window did not keep just the ordinary middle"
        );
    }
    let safe = project_window(&redactor, &left[..3], &left[3..8], &left[8..]);
    assert!(
        safe.text.is_empty() && safe.replacements == 1 && !safe.omitted,
        "window fully inside a match must be empty and changed"
    );
}

#[test]
fn counts_only_the_windows_replacements_with_a_floor_for_contextual_removal() {
    let inside = ["first", " inside"].concat();
    let outside = ["second", " outside"].concat();
    let redactor = SecretRedactor::with_known_values([inside.clone(), outside.clone()]);
    let display = format!("{inside} 中 {inside}");
    let expected = redact_text_to_fixed_point(&redactor, &display);
    assert!(
        expected.replacements == 2 && !expected.omitted,
        "fixture was not recognized twice"
    );
    for (left, right) in [("", ""), (outside.as_str(), outside.as_str())] {
        let safe = project_window(&redactor, left, &display, right);
        assert!(
            safe.text == expected.text && safe.replacements == 2 && !safe.omitted,
            "unchanged projection did not preserve the standalone count"
        );
    }
    let safe = project_window(&redactor, &outside, " safe 中 ", &outside);
    assert!(
        safe.text == " safe 中 " && safe.replacements == 0 && !safe.omitted,
        "context-only matches contributed to the window"
    );
    let (first, rest) = outside.split_at(6);
    let safe = project_window(&redactor, "", &format!("{display} {first}"), rest);
    assert!(
        safe.text == format!("{} ", expected.text) && safe.replacements == 2,
        "contextual removal inflated the standalone count"
    );
}

#[test]
fn aligns_equal_bytes_without_copying_an_outer_occurrence() {
    let value = ["[", "plain fixture]"].concat();
    let redactor = SecretRedactor::with_known_values([value.clone()]);
    let (head, tail) = value.split_at(4);
    let safe = project_window(
        &redactor,
        "",
        &format!("safe {head}"),
        &format!("{tail}safe outside"),
    );
    assert!(
        safe.text == "safe [" && safe.replacements == 1,
        "equal boundary byte was not projected in place"
    );
    // The two pairs each match one byte of a different scalar at an edge.
    assert!(
        projected_interval("Aé", "Aê", "Aê") == (0..1),
        "prefix must round inward"
    );
    assert!(
        projected_interval("éA", "éA", "ĩA") == (2..3),
        "suffix must round inward"
    );
}

#[test]
fn context_is_bounded_at_whole_characters_before_scanning() {
    assert!(
        bounded_context("outside界xy", "xy界outside", 2) == Some(("界xy", "xy界")),
        "one neighboring character was not kept"
    );
    assert!(
        bounded_context("outside界xy", "xy界outside", 3) == Some(("界xy", "xy界")),
        "a character crossing the byte limit was cut or an extra character was kept"
    );
    let probe = ["probe", " fixture"].concat();
    let marker = SecretRedactor::with_known_values([probe.clone()])
        .redact(&probe)
        .text;
    let redactor = SecretRedactor::with_known_values([marker.clone()]);
    let pad = "x".repeat(redactor.max_credential_len() + 4);
    let safe = project_window(
        &redactor,
        &format!("{marker}{pad}"),
        " safe ",
        &format!("{pad}{marker}"),
    );
    assert!(
        safe.text == " safe " && !safe.omitted && safe.replacements == 0,
        "far context was scanned"
    );
}

#[test]
fn keeps_escape_parity_when_the_left_bound_splits_a_backslash_run() {
    let redactor = SecretRedactor::with_known_values([]);
    let prefix = ["gh", "p_"].concat();
    let tail = "qq";
    let body = "q".repeat(redactor.max_credential_len() - prefix.len() - tail.len());
    let ordinary = " ordinary text";
    let display = format!("{tail}{ordinary}");
    // Before adjusting the cut, exactly two of the three slashes survive.
    let left = format!("context:{}n{prefix}{body}", "\\".repeat(3));
    let full = redact_text_to_fixed_point(&redactor, &format!("{left}{display}"));
    assert!(
        full.replacements > 0 && !full.omitted,
        "complete escape fixture was not detected"
    );
    let safe = project_window(&redactor, &left, &display, "");
    assert!(
        safe.text == ordinary && safe.replacements == 1 && !safe.omitted,
        "cut changed escape parity and exposed a crossing fragment"
    );

    let even = format!("context:{}n{prefix}{body}", "\\".repeat(4));
    let safe = project_window(&redactor, &even, &display, "");
    assert!(
        safe.text == display && safe.replacements == 0 && !safe.omitted,
        "cut treated an escaped backslash as a boundary"
    );
}

#[test]
fn omits_when_a_split_backslash_run_reaches_the_start_of_the_read_context() {
    let redactor = SecretRedactor::with_known_values([]);
    let left = format!("{}n", "\\".repeat(redactor.max_credential_len() + 2));
    let safe = project_window(&redactor, &left, "ordinary text", "");
    assert!(
        safe.omitted && safe.text == OMITTED,
        "unknown escape parity did not omit the display"
    );
}

#[test]
fn permits_replacement_length_changes_but_gives_omission_priority() {
    let short = ["short", " one"].concat();
    let long = ["long ", &"wide".repeat(32)].concat();
    let redactor = SecretRedactor::with_known_values([short.clone(), long.clone()]);
    for (raw, expands) in [(&short, true), (&long, false)] {
        let safe = project_window(&redactor, "outside left ", raw, " outside right");
        assert!(
            safe.replacements == 1 && !safe.omitted,
            "fixed-point replacement was not retained"
        );
        assert!(
            (safe.text.len() > raw.len()) == expands && safe.text.len() != raw.len(),
            "projection changed replacement length"
        );
    }
    let marker = redactor.redact(&short).text;
    let stuck = SecretRedactor::with_known_values([short.clone(), marker.clone()]);
    let split = short.len() - 2;
    let safe = project_window(&stuck, "", &short[..split], &short[split..]);
    assert!(
        safe.omitted && safe.text == OMITTED,
        "contextual nonconvergence must omit the window"
    );
    let blocked = SecretRedactor::with_known_values([short.clone(), marker, OMITTED.into()]);
    let safe = project_window(&blocked, "", &short[..split], &short[split..]);
    assert!(
        safe.omitted && safe.text.is_empty(),
        "omission text was not checked"
    );
}
