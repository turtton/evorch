use secret_guard::SecretRedactor;

#[test]
fn an_escape_match_cannot_skip_an_earlier_copy_of_a_later_credential() {
    let guard = SecretRedactor::with_known_values([]);
    let first = ["gh", "p_", &"A".repeat(36)].concat();
    let escaped = ["gh", "p_", &"B".repeat(36)].concat();
    let input = format!(r"word{first} \n{escaped} {first}!");
    assert!(
        !guard.redact(&input).text.contains(&first),
        "earlier identical value survived"
    );
}

#[test]
fn an_escape_match_cannot_hide_the_boundary_evidence_for_an_earlier_copy() {
    let guard = SecretRedactor::with_known_values([]);
    let inner = ["s", "k-", &"I".repeat(24)].concat();
    let outer = ["s", "k-", &"B".repeat(24), "-", &inner].concat();
    let input = format!(r"word{inner} \n{outer}!");
    assert!(
        !guard.redact(&input).text.contains(&inner),
        "earlier inner value survived"
    );
}

#[test]
fn a_duplicate_match_end_can_open_the_next_legacy_match() {
    let guard = SecretRedactor::with_known_values([]);
    let first = ["s", "k-", &"A".repeat(24)].concat();
    let next = ["s", "k-", &"C".repeat(24)].concat();
    let input = format!("word{first}{next} {first}!");
    assert!(
        !guard.redact(&input).text.contains(&next),
        "adjacent value after the duplicate survived"
    );
}
