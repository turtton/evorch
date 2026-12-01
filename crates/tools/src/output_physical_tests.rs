use super::*;

#[test]
fn head_overlap_is_bounded_and_append_never_uses_the_true_tail_across_a_gap() {
    for size in [1, 8192, CAPTURE_BYTES * 2] {
        let mut capture = Capture::default();
        let input = vec![b'x'; CAPTURE_BYTES + capture.context_limit + 30];
        for chunk in input.chunks(size) {
            capture.push(chunk);
            assert!(
                capture.overlap.len() <= capture.context_limit,
                "head overlap exceeded bound"
            );
        }
        assert!(capture.prefix.len() == CAPTURE_BYTES, "head changed");
        assert!(
            capture.overlap.len() == capture.context_limit,
            "missing contiguous head context"
        );
        let mut later = Capture::default();
        later.push(b"after-gap");
        capture.append(&later);
        assert!(
            capture.overlap.iter().all(|byte| *byte == b'x'),
            "append crossed a gap"
        );
        assert!(capture.tail.ends_with(b"\nafter-gap"), "true tail changed");
    }
    for newline in [false, true] {
        let mut first = Capture::default();
        first.push(&vec![b'x'; CAPTURE_BYTES - 3]);
        if newline {
            first.push(b"\n");
        }
        let before = first.bytes;
        let mut second = Capture::default();
        second.push(b"abcdefghijk");
        first.append(&second);
        let separator = u64::from(!newline);
        assert!(
            first.bytes == before + separator + second.bytes,
            "append double-counted raw bytes"
        );
        assert!(
            first.prefix.ends_with(b"ab"),
            "append changed the logical separator"
        );
        assert!(
            first.overlap == b"cdefghijk",
            "append lost the adjacent overlap"
        );
    }
}

#[test]
fn physical_window_capture_with_source_and_append() {
    let value = ["orchard-", "thermometer"].concat();
    if !crate::physical_window_tests::with_known_value(
        module_path!(),
        "physical_window_capture_with_source_and_append",
        &value,
    ) {
        return;
    }
    let first = "orchard-";
    let mut capture = Capture::default();
    capture.push(&vec![b'x'; CAPTURE_BYTES - first.len() - 1]);
    let mut second = Capture::default();
    second.push(value.as_bytes());
    second.push(b" OUTSIDE");
    capture.append(&second);
    let source = ToolResult::success("source is not a substitute for captured context");
    let (live, agent) = capture.finish_with_agent_capture(Some(&source), true);
    let path = artifact_path(&live).unwrap();
    let saved = std::fs::read_to_string(path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(
        !saved.contains(first) && !saved.contains("OUTSIDE"),
        "artifact escaped the old display"
    );
    assert!(
        live.has_agent_redactions(),
        "live capture lost the contextual replacement"
    );
    assert!(
        saved.starts_with("xx"),
        "plain source replaced the captured head"
    );
    let prepared = live.clone().prepare_for_agent();
    assert!(
        !prepared.content.contains(first) && prepared.has_agent_redactions(),
        "prepared agent capture lost physical-boundary protection"
    );
    assert!(
        artifact_path(&prepared) == artifact_path(&live),
        "agent preparation replaced the saved artifact"
    );
    assert!(
        agent
            .as_ref()
            .is_none_or(|result| !result.content.contains(first)),
        "agent capture leaked"
    );
    assert!(
        live.whole_text().is_none(),
        "incomplete capture became whole text"
    );
    let retry = with_retry_notice(&live.content, "\nretry notice");
    assert!(!retry.contains(first), "retry leaked the removed fragment");
}

#[test]
fn non_secret_capture_preserves_lossy_head_and_raw_metadata() {
    for delta in [-1, 0, 1] {
        let length = (CAPTURE_BYTES as isize + delta) as usize;
        let mut input = vec![b'x'; length];
        input[CAPTURE_BYTES - 2] = 0xff;
        let retained = String::from_utf8_lossy(&input[..length.min(CAPTURE_BYTES)]);
        let end = retained.floor_char_boundary(retained.len().min(CAPTURE_BYTES));
        let expected = &retained[..end];
        let mut capture = Capture::default();
        capture.push(&input);
        let result = capture.finish();
        let path = artifact_path(&result).unwrap();
        let saved = std::fs::read_to_string(path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(saved == expected, "non-secret lossy artifact changed");
        let detail = &result.detail.as_ref().unwrap()["output_artifact"];
        assert!(
            detail["original_bytes"].as_u64() == Some(length as u64),
            "raw byte count changed"
        );
        assert!(
            detail["saved_bytes"].as_u64() == Some(saved.len() as u64),
            "saved byte count changed"
        );
        assert!(
            !result.has_agent_redactions(),
            "non-secret capture gained a redaction"
        );
    }
}

#[test]
fn physical_window_capture_remains_safe_when_artifact_saving_fails() {
    let value = ["orchard-", "thermometer"].concat();
    let dir = tempfile::tempdir().unwrap();
    let not_directory = dir.path().join("blocked");
    std::fs::write(&not_directory, b"occupied").unwrap();
    if !crate::physical_window_tests::with_known_value_and_env(
        module_path!(),
        "physical_window_capture_remains_safe_when_artifact_saving_fails",
        &value,
        &[("EVORCH_OUTPUT_DIR", not_directory.as_os_str())],
    ) {
        return;
    }
    let mut capture = Capture::default();
    capture.push(&vec![b'x'; CAPTURE_BYTES - "orchard-".len() - 1]);
    capture.push(b" ");
    capture.push(value.as_bytes());
    let result = capture.finish();
    assert!(
        artifact_path(&result).is_none() && result.has_agent_redactions(),
        "failed save lost the projection fact"
    );
    assert!(
        !result.content.contains("orchard-") && result.content.contains("Artifact unavailable"),
        "failed-save preview exposed the fragment or lost its notice"
    );
    let detail = &result.detail.as_ref().unwrap()["output_artifact"];
    assert!(
        detail["saved_bytes"] == 0 && detail["complete"] == false && result.whole_text().is_none(),
        "failed save reported a complete artifact"
    );
}
