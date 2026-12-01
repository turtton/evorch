use super::*;

#[tokio::test]
async fn ambiguous_parity_preserves_nonsecret_verification_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let mut bytes = vec![b'\\'; 64 * 1024];
    let mut display = b"ordinary diagnostic\n".to_vec();
    display.resize(TAIL_BYTES, b'.');
    bytes.extend(&display);
    std::fs::write(dir.path().join("diagnostic.bin"), &bytes).unwrap();
    // The base retained exactly the last 8 KiB, decoded them independently,
    // and prefixed this notice whenever earlier raw bytes were discarded.
    let expected = format!(
        "[earlier output omitted]\n{}",
        String::from_utf8_lossy(&bytes[bytes.len() - TAIL_BYTES..])
    );
    let result = run(
        &sandbox::DirectSandbox::new_unchecked(),
        "cat diagnostic.bin; cat diagnostic.bin >&2",
        dir.path(),
        vec![],
        DEFAULT_TIMEOUT,
        None,
    )
    .await;
    assert!(
        result.passed && result.exit_code == Some(0) && result.error.is_none(),
        "nonsecret verification command did not complete normally"
    );
    assert!(
        result.stdout_tail == expected && result.stderr_tail == expected,
        "nonsecret Verification differs from base tail oracle"
    );
}
