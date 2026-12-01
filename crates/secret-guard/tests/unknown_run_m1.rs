use secret_guard::{
    SecretRedactor, project_window, project_window_with_origin, redact_text_to_fixed_point,
};

fn bs(count: usize) -> String {
    "\\".repeat(count)
}

#[test]
fn m1_retained_displays_match_complete_context() {
    let tail = ["orchard", "thermometer"].concat();
    let known = [bs(8), [bs(2), tail.clone()].concat(), format!("\"{tail}")];
    let displays = [
        "\\ordinary".to_owned(),
        "ordinary".to_owned(),
        format!("{tail} ordinary"),
    ];
    for known in known {
        let redactor = SecretRedactor::with_known_values([known]);
        for visible in 1..=18 {
            for display in &displays {
                let got = project_window_with_origin(&redactor, &bs(visible), display, "", false);
                if got.omitted {
                    continue;
                }
                for hidden in 0..=18 {
                    let left = ["x".to_owned(), bs(hidden + visible)].concat();
                    let truth = project_window(&redactor, &left, display, "");
                    assert!(
                        !truth.omitted && got.text == truth.text,
                        "retained M1 display differs from complete-context projection"
                    );
                }
            }
        }
    }
}

#[test]
fn m1_irrelevant_spellings_still_omit_unknown_runs() {
    let tail = ["orchard", "thermometer"].concat();
    for (known, visible) in [
        (format!("\"{tail}"), 1),
        (format!("\"{tail}"), 5),
        ([bs(2), tail].concat(), 4),
    ] {
        let redactor = SecretRedactor::with_known_values([known]);
        let display = "ordinary continuation";
        let got = project_window_with_origin(&redactor, &bs(visible), display, "", false);
        assert!(got.omitted, "unknown run retained a harmless display");
        let known = project_window_with_origin(&redactor, &bs(visible), display, "", true);
        for hidden in 0..=18 {
            let truth = project_window(
                &redactor,
                &["x".to_owned(), bs(hidden + visible)].concat(),
                display,
                "",
            );
            assert!(
                !known.omitted && !truth.omitted && known.text == truth.text,
                "known origin changed a harmless M1 display"
            );
        }
    }
}

#[test]
fn m1_fixed_point_chain_matches_complete_context() {
    for visible in [2, 4] {
        assert_chain_case(1, 8, visible, 10 - visible);
    }
}

#[test]
fn m1_chain_can_consume_a_run_long_enough_for_all_spellings() {
    // Both raw spellings start with four backslashes; their JSON aliases
    // start with eight. The visible run meets that upper bound exactly.
    assert_chain_case(4, 4, 8, 4);
}

fn assert_chain_case(first: usize, second: usize, visible: usize, hidden: usize) {
    let tail = ["orchard", "thermometer"].concat();
    let marker = marker_for(&tail);
    let suffix = [" ordinary ", if marker.ends_with('z') { "y" } else { "z" }].concat();
    let display = [tail.clone(), suffix.clone()].concat();
    assert!(
        !marker.starts_with('\\') && !display.starts_with(&marker),
        "fixture marker was already covered by the initial spelling predicate"
    );
    let first = [bs(first), tail].concat();
    let second = [bs(second), marker, suffix.clone()].concat();
    let redactor = SecretRedactor::with_known_values([first, second]);
    let full_left = ["x".to_owned(), bs(visible + hidden)].concat();
    let complete_input = [full_left.as_str(), &display].concat();
    let complete = redact_text_to_fixed_point(&redactor, &complete_input);
    let truth = project_window(&redactor, &full_left, &display, "");
    for extra in [0, 1] {
        let local_input = ["x".to_owned(), bs(visible + extra), display.clone()].concat();
        let local = redact_text_to_fixed_point(&redactor, &local_input);
        assert!(
            !local.omitted
                && !complete.omitted
                && local.text.ends_with(&suffix)
                && !complete.text.ends_with(&suffix)
                && complete.replacements > local.replacements,
            "fixture did not exercise a hidden-run-dependent fixed-point chain"
        );
    }
    let got = project_window_with_origin(&redactor, &bs(visible), &display, "", false);
    assert!(
        got.omitted || (!truth.omitted && got.text == truth.text),
        "retained M1 chain differs from complete-context projection"
    );
}

fn marker_for(tail: &str) -> String {
    redact_text_to_fixed_point(&SecretRedactor::with_known_values([tail.to_owned()]), tail).text
}

#[test]
fn m1_window_omits_when_the_visible_run_cannot_cover_a_spelling() {
    let tail = ["orchard", "thermometer"].concat();
    let redactor = SecretRedactor::with_known_values([[bs(1), tail].concat()]);
    let got = project_window_with_origin(&redactor, &bs(1), "ordinary continuation", "", false);
    assert!(got.omitted, "short unknown run should be omitted");
}

#[test]
fn m1_retained_fixed_point_combinations_match_complete_context() {
    let tail = ["orchard", "thermometer"].concat();
    let marker = marker_for(&tail);
    let suffix = " ordinary continuation";
    let mut retained = 0;
    let mut omitted = 0;
    for first in [1, 2, 4] {
        for second in [1, 2, 4] {
            let redactor = SecretRedactor::with_known_values([
                format!("{}{tail}", bs(first)),
                format!("{}{marker}{suffix}", bs(second)),
            ]);
            for visible_left in 0..=10 {
                for display in [
                    format!("{tail}{suffix}"),
                    format!("\\{tail}{suffix}"),
                    suffix.to_owned(),
                    format!("\\{suffix}"),
                ] {
                    let left = bs(visible_left);
                    let got = project_window_with_origin(&redactor, &left, &display, "", false);
                    let in_run = visible_left > 0 || display.starts_with('\\');
                    if in_run {
                        assert!(got.omitted, "unknown run escaped conservative omission");
                        omitted += 1;
                    }
                    let known = project_window_with_origin(&redactor, &left, &display, "", true);
                    let truth = project_window(
                        &redactor,
                        &["x".to_owned(), left.clone()].concat(),
                        &display,
                        "",
                    );
                    if !known.omitted {
                        assert!(
                            !truth.omitted && known.text == truth.text,
                            "known origin differs from complete-context projection"
                        );
                        retained += 1;
                    }
                    if got.omitted {
                        continue;
                    }
                    // With no visible backslash there is no evidence of a
                    // cut inside a run; only the no-hidden-run control applies.
                    let hidden_max = if in_run { 10 } else { 0 };
                    for hidden in 0..=hidden_max {
                        let full_left = ["x".to_owned(), bs(visible_left + hidden)].concat();
                        let truth = project_window(&redactor, &full_left, &display, "");
                        assert!(
                            !truth.omitted && got.text == truth.text,
                            "retained M1 spelling pair differs from complete-context projection"
                        );
                    }
                }
            }
        }
    }
    assert!(
        retained > 0 && omitted > 0,
        "M1 combinations missed known or unknown origin controls"
    );
}
