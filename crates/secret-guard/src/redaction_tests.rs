use super::*;

#[test]
fn redacts_multiple_shapes_known_values_and_private_key_bodies() {
    let redactor = SecretRedactor::with_known_values(["configured key with spaces".into()]);
    let source = "before sk-abcdefghijklmnopqrstuvwxyz0123456789 after configured key with spaces\n-----BEGIN OPENSSH PRIVATE KEY-----\nprivate-base64-body\n-----END OPENSSH PRIVATE KEY-----\n終わり";
    let redacted = redactor.redact(source);
    assert_eq!(redacted.count, 3);
    assert_eq!(
        redacted.text,
        "before [REDACTED:openai-style-key] after [REDACTED:known-credential-value]\n[REDACTED:private-key-block]\n終わり"
    );
    assert!(source.contains("private-base64-body"));
    assert_eq!(redactor.redact(&redacted.text).count, 0);
}

#[test]
fn unterminated_private_key_hides_the_remaining_body() {
    let text = "prefix\n-----BEGIN PRIVATE KEY-----\nsecret body";
    assert_eq!(
        SecretRedactor::from_env().redact(text).text,
        "prefix\n[REDACTED:private-key-block]"
    );
}

#[test]
fn markers_cannot_cause_an_infinite_loop_even_when_a_known_value_matches_them() {
    let redactor = SecretRedactor::with_known_values(["REDACTED".into()]);
    assert_eq!(
        redactor.redact("value REDACTED").text,
        "value [REDACTED:known-credential-value]"
    );
}

#[test]
fn configured_kimi_credential_is_redacted_without_a_recognizable_prefix() {
    let key = "kimi-fixture-without-api-key-shape-917362";
    let previous = std::env::var_os("KIMI_API_KEY");
    // SAFETY: This fixture is unique and other tests do not use this credential name.
    unsafe { std::env::set_var("KIMI_API_KEY", key) };
    let redactor = SecretRedactor::from_env();
    unsafe {
        match previous {
            Some(value) => std::env::set_var("KIMI_API_KEY", value),
            None => std::env::remove_var("KIMI_API_KEY"),
        }
    }
    assert_eq!(
        redactor.redact(key).text,
        "[REDACTED:known-credential-value]"
    );
    assert!(!format!("{redactor:?}").contains(key));
}

#[test]
fn private_key_scan_handles_unicode_at_its_window_boundary() {
    let source = format!("-----BEGIN {}日本語", "A".repeat(68));
    assert_eq!(SecretRedactor::from_env().redact(&source).text, source);
}

#[test]
fn repeated_credentials_are_redacted_without_rescanning_the_entire_log() {
    let source = "sk-abcdefghijklmnopqrstuvwxyz0123456789\n".repeat(10_000);
    let redacted = SecretRedactor::with_known_values([]).redact(&source);
    assert_eq!(redacted.count, 10_000);
    assert_eq!(
        redacted.text,
        "[REDACTED:openai-style-key]\n".repeat(10_000)
    );
}

#[test]
fn distinct_secret_json_keys_retain_both_values() {
    let mut value = serde_json::json!({
        "sk-abcdefghijklmnopqrstuvwxyz0123456789": "one",
        "sk-abcdefghijklmnopqrstuvwxyz9876543210": "two"
    });
    let count = SecretRedactor::with_known_values([]).redact_json(&mut value);
    assert_eq!(count, 2);
    assert_eq!(value.as_object().unwrap().len(), 2);
    assert!(!value.to_string().contains("sk-abcdefghijklmnopqrstuvwxyz"));
}

#[test]
fn streaming_redaction_masks_an_unfinished_credential_at_the_end() {
    let redactor = SecretRedactor::with_known_values([]);
    // Too short for any rule yet, but already recognisable as a credential opening.
    let partial = redactor.redact_streaming("{\"token\":\"ghp_ABCD");
    assert_eq!(partial.text, "{\"token\":\"[REDACTED:partial-credential]");
    assert_eq!(partial.count, 1);
    // Complete tokens use the regular rules and ordinary words are untouched.
    let complete = redactor.redact_streaming(&format!("key ghp_{} then risk", "A".repeat(36)));
    assert_eq!(complete.text, "key [REDACTED:github-token] then risk");
    assert_eq!(redactor.redact_streaming("plain text").count, 0);
    // A prefix inside a longer earlier token is not the unfinished tail.
    assert_eq!(redactor.redact_streaming("ghp_ABCD done").count, 0);
}

#[test]
fn streaming_redaction_masks_the_beginning_of_a_known_credential_of_any_shape() {
    let redactor = SecretRedactor::with_known_values(["correct horse battery staple".into()]);
    // Every ending that already shows 4+ characters of the value is withheld,
    // wherever the fragment boundary fell, including inside the spaces.
    for shown in [
        "corr",
        "correct h",
        "correct horse battery",
        "correct horse battery stapl",
    ] {
        let redacted = redactor.redact_streaming(&format!("password={shown}"));
        assert_eq!(
            redacted.text, "password=[REDACTED:partial-credential]",
            "{shown}"
        );
        assert_eq!(redacted.count, 1);
    }
    // Complete values use the regular rule; shorter or unrelated endings stay.
    let complete = redactor.redact_streaming("password=correct horse battery staple");
    assert_eq!(complete.text, "password=[REDACTED:known-credential-value]");
    assert_eq!(redactor.redact_streaming("password=cor").count, 0);
    assert_eq!(
        redactor.redact_streaming("password=correct horse, x").count,
        0
    );
    // A value that is multi-byte never splits a character.
    let japanese = SecretRedactor::with_known_values(["秘密の合言葉です".into()]);
    assert_eq!(
        japanese.redact_streaming("x=秘密の合").text,
        "x=[REDACTED:partial-credential]"
    );
}

/// Every character of a credential body that is not part of its opening.
fn assert_no_body_visible(shown: &str, body: &str, context: &str) {
    // A run of this many body characters is a leak even if the opening is masked.
    const LEAK: usize = 6;
    let chars: Vec<char> = body.chars().collect();
    for window in chars.windows(LEAK) {
        let fragment: String = window.iter().collect();
        assert!(
            !shown.contains(&fragment),
            "{context}: {fragment:?} leaked in {shown:?}"
        );
    }
}

#[test]
fn streaming_redaction_never_shows_a_credential_at_any_fragment_boundary() {
    // Given: credentials of several shapes, surrounded by ordinary text and
    // multi-byte characters.
    let body = "Zx9Qw3Lm7Tb2Vc5Nk8Rd4Hf6Jg1Ps0YaEu";
    let known = "Qv7mK2xT-Wb4nR8sLp-0123456789xyz";
    let redactor = SecretRedactor::with_known_values([known.to_owned()]);
    let cases = [
        (format!("前置き ghp_{body} 後置き"), body.to_owned()),
        (format!("{{\"k\":\"sk-{body}\"}}"), body.to_owned()),
        (
            format!("token=github_pat_{body}{body} end"),
            body.to_owned(),
        ),
        (format!("日本語 {known} 日本語"), known.to_owned()),
    ];
    for (text, secret) in cases {
        // When: the stream is cut after every character boundary.
        for (end, _) in text.char_indices().chain([(text.len(), ' ')]) {
            let shown = redactor.redact_streaming(&text[..end]).text;
            // Then: no stretch of the credential is ever shown, in whole or in part.
            assert_no_body_visible(&shown, &secret[secret.len().min(8)..], &text[..end]);
        }
    }
}

#[test]
fn every_prefix_hides_the_body_of_an_unterminated_pem_or_long_jwt() {
    let begin = ["-----", "BEGIN ", "TEST PRIVATE", " KEY", "-----"].concat();
    let body = "Z".repeat(MAX_CREDENTIAL_BYTES + 32);
    let known = ["partial", "fixture", "value"].concat();
    let jwt_opening = ["e", "y", "J", "ZZZZZZZZZZ"].concat();
    let pem = format!("前置き\n{begin}\n{body}");
    let jwt = format!(
        "前置き label_{jwt_opening}.{known}{body}.{}",
        "Z".repeat(24)
    );
    let redactor = SecretRedactor::with_known_values([known]);

    for (name, text) in [("PEM", pem), ("JWT", jwt)] {
        for (end, _) in text.char_indices().chain([(text.len(), ' ')]) {
            let shown = redactor.redact_streaming(&text[..end]).text;
            assert!(
                !shown.contains('Z'),
                "{name} body visible in redaction at a prefix of {end} bytes"
            );
        }
    }
}

#[test]
fn streaming_redaction_masks_credentials_cut_by_a_window_only_past_the_guard() {
    // Given: a credential whose opening was cut off by a bounded window.
    let redactor = SecretRedactor::with_known_values([]);
    let remnant = "Zx9Qw3Lm7Tb2Vc5Nk8Rd4Hf6Jg1Ps0YaEu";
    // Then: without its opening it is unrecognisable, which is why a caller
    // must keep its shown text at least `max_credential_len` from the cut.
    assert_eq!(redactor.redact_streaming(remnant).count, 0);
    assert!(redactor.max_credential_len() >= crate::MAX_CREDENTIAL_BYTES);
    // A longer configured value widens the guard.
    let long = "v".repeat(crate::MAX_CREDENTIAL_BYTES + 5);
    let wide = SecretRedactor::with_known_values([long.clone(), "short-value-1".into()]);
    assert_eq!(wide.max_credential_len(), long.len());
}

#[test]
fn streaming_after_a_boundary_drops_a_credential_that_straddles_it_whole() {
    let redactor = SecretRedactor::with_known_values(["correct horse battery staple".into()]);
    let token = format!("ghp_{}", "Zx9Qw3Lm7Tb2Vc5Nk8Rd4Hf6Jg1Ps0YaEu");
    let text = format!("head {token} tail {token}!");
    // The boundary falls inside the first token: it is dropped, not shown in part.
    let inside = text.find("ghp_").unwrap() + 12;
    let shown = redactor.redact_streaming_after(&text, inside);
    assert_eq!(shown.text, " tail [REDACTED:github-token]!");
    // A boundary at the token's very start or end keeps the text on its side.
    let start = text.find("ghp_").unwrap();
    assert!(
        redactor
            .redact_streaming_after(&text, start)
            .text
            .starts_with("[REDACTED:github-token] tail")
    );
    let end = start + token.len();
    assert!(
        redactor
            .redact_streaming_after(&text, end)
            .text
            .starts_with(" tail")
    );
    // Without a boundary it is the ordinary streaming redaction.
    assert_eq!(
        redactor.redact_streaming_after(&text, 0),
        redactor.redact_streaming(&text)
    );
    // A boundary inside a multi-byte character moves on to the next character.
    assert_eq!(redactor.redact_streaming_after("あいう", 1).text, "いう");
    // A boundary past the end leaves nothing.
    assert_eq!(redactor.redact_streaming_after("abc", 99).text, "");
    // A known value straddling the boundary is dropped whole too.
    let known = "pw=correct horse battery staple ok";
    assert_eq!(redactor.redact_streaming_after(known, 8).text, " ok");
}

#[test]
fn streaming_after_a_boundary_masks_an_unfinished_credential_that_began_before_it() {
    let redactor = SecretRedactor::with_known_values([]);
    // The token is still being written and began before the boundary, so
    // what follows the boundary would be an unrecognisable fragment of it.
    let shown = redactor.redact_streaming_after("some words ghp_AbCdEf", 17);
    assert_eq!(shown.text, "[REDACTED:partial-credential]");
    assert!(!shown.text.contains("EfGh"));
}
