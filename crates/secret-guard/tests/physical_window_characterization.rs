use secret_guard::{SecretRedactor, redact_text_to_fixed_point};

// Assemble artificial samples without embedding a complete credential spelling.
#[test]
fn streaming_needs_the_distinguishing_bytes() {
    let prefix_body = "a".repeat(36);
    let structured_body = "A".repeat(16);
    for (label, pieces, configured) in [
        (
            "prefix",
            ["g", "hp_", &prefix_body[..18], &prefix_body[18..]],
            false,
        ),
        (
            "structured",
            ["A", "KIA", &structured_body[..8], &structured_body[8..]],
            false,
        ),
        (
            "multiline",
            [
                "-----BE",
                "GIN PRIVATE KEY-----\n",
                "c2FtcGxl\n",
                "-----END PRIVATE KEY-----",
            ],
            false,
        ),
        ("known", ["orchard", " ", "rain", " gauge"], true),
    ] {
        let value = pieces.concat();
        let redactor = SecretRedactor::with_known_values(configured.then(|| value.clone()));
        let left = "before: ";
        let right = " :after\nordinary";
        let full = [left, &value, right].concat();
        assert!(
            redact_text_to_fixed_point(&redactor, &full).text != full,
            "positive control not detected"
        );
        let mut offsets = vec![left.len()];
        for piece in &pieces[..3] {
            offsets.push(offsets.last().unwrap() + piece.len());
        }
        offsets.extend([
            left.len() + value.len() - 1,
            left.len() + value.len(),
            left.len() + value.len() + 1,
            full.len() - "ordinary".len(),
        ]);
        for (position, &cut) in offsets.iter().enumerate() {
            let head = &full[..cut];
            let full_other = [head, "!", right].concat();
            assert!(head == &full_other[..cut], "different visible heads");
            let negative_control =
                redact_text_to_fixed_point(&redactor, &full_other).text == full_other;
            let plain = redactor.redact_streaming(head).text;
            let after = redactor.redact_streaming_after(head, left.len()).text;
            assert!(plain.starts_with(left), "streaming changed earlier text");
            assert!(
                after == plain[left.len()..],
                "decoded skip did not select the same remainder"
            );

            let tail = &full[cut..];
            let other_tail = ["before: unrelated", tail].concat();
            let resumed = redactor.redact_streaming_after(&full, cut).text;
            let resumed_other = redactor
                .redact_streaming_after(&other_tail, "before: unrelated".len())
                .text;
            let expected = if cut == left.len() {
                redactor.redact(tail).text
            } else if cut < left.len() + value.len() {
                right.to_owned()
            } else {
                tail.to_owned()
            };
            let negative_tail =
                redact_text_to_fixed_point(&redactor, &other_tail).text == other_tail;
            assert!(
                resumed == expected && (!negative_tail || resumed_other == tail),
                "streaming with complete left context changed a control"
            );
            let tail_unchanged = redactor.redact_streaming(tail).text == tail
                && redactor.redact_streaming_after(tail, 0).text == tail;
            println!(
                "{label} cut {position} at {cut} decoded bytes: negative head={negative_control}, negative tail={negative_tail}, head retained (both APIs)={}, tail with no left retained={tail_unchanged}, tail with full left=pass",
                plain == head,
            );
        }
        let streaming_eof = redactor.redact_streaming(&full);
        assert!(
            streaming_eof.text.ends_with(right),
            "normal continuation changed"
        );
        let eof = redact_text_to_fixed_point(&redactor, &full);
        assert!(
            eof.text.ends_with(right),
            "complete input changed normal continuation"
        );
    }
}

#[test]
fn physical_cut_preserves_or_rejects_backslash_parity_without_extra_io() {
    let redactor = SecretRedactor::with_known_values([]);
    let value = ["g", "hp", "_", &"a".repeat(36)].concat();
    let display = ["n", &value, "\nordinary continuation"].concat();
    let odd = secret_guard::project_window_with_origin(&redactor, "\\", &display, "", true);
    let even = secret_guard::project_window_with_origin(&redactor, "\\\\", &display, "", true);
    assert!(
        !odd.omitted && !even.omitted && odd.text != even.text,
        "known escape parities did not retain their distinct safe displays"
    );
    let unknown = secret_guard::project_window_with_origin(&redactor, "\\", &display, "", false);
    assert!(unknown.omitted, "ambiguous sensitive display was retained");
    let ordinary = secret_guard::project_window_with_origin(&redactor, "\\", "ordinary", "", false);
    assert!(
        !ordinary.omitted && ordinary.text == "ordinary" && ordinary.replacements == 0,
        "ambiguous harmless display was changed"
    );
    let old_run = [
        "\\".repeat(redactor.max_credential_len() + 20),
        "x".into(),
        ".".repeat(redactor.max_credential_len() + 20),
    ]
    .concat();
    let ordinary =
        secret_guard::project_window_with_origin(&redactor, &old_run, "ordinary", "", false);
    assert!(
        !ordinary.omitted && ordinary.text == "ordinary",
        "an irrelevant old run changed the display"
    );
}

#[test]
fn separately_decoded_split_character_remains_an_explicit_limitation() {
    use secret_guard::project_window;
    let value = ["orchard", "é", "meter"].concat();
    let redactor = SecretRedactor::with_known_values([value.clone()]);
    let cut = "orchard".len() + 1;
    let head = String::from_utf8_lossy(&value.as_bytes()[..cut]);
    let tail = String::from_utf8_lossy(&value.as_bytes()[cut..]);
    assert!(
        redact_text_to_fixed_point(&redactor, &value).replacements > 0,
        "full input control not detected"
    );
    let head_result = project_window(&redactor, "", &head, &tail);
    let tail_result = project_window(&redactor, &head, &tail, "");
    assert!(
        head_result.text == head && tail_result.text == tail,
        "decoder limitation changed; update the residual ledger"
    );
}
