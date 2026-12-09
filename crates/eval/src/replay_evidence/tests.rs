use serde_json::Value;

use super::*;

fn token() -> String {
    ["gh", "p_", &"E".repeat(36)].concat()
}

fn available(text: &str) -> ReplayEvidence {
    ReplayEvidence::build(
        "candidate",
        2,
        Status::Completed,
        &FinalOutput::Available {
            source: FinalSource::CompletedRun,
            text: text.to_owned(),
        },
        Some(&[]),
    )
}

fn stored(evidence: &ReplayEvidence) -> &str {
    match &evidence.final_report {
        FinalReport::Available { text, .. } => text,
        other => panic!("{other:?}"),
    }
}

fn page(evidence: &ReplayEvidence, part: Part) -> Value {
    answer(evidence, part, &Frame::default()).unwrap()
}

/// Every page of the stored report read through the offsets each answer
/// returns, with the size of each protected answer.
fn read_all(evidence: &ReplayEvidence) -> (String, Vec<usize>) {
    let mut text = String::new();
    let mut sizes = Vec::new();
    let mut offset = 0;
    loop {
        let value = page(evidence, Part::Report(offset));
        sizes.push(safe::json(&value).len());
        let report = &value["final_report"];
        assert_eq!(report["offset"], offset);
        text.push_str(report["text"].as_str().unwrap());
        match report["next_report_offset"].as_u64() {
            Some(next) => {
                assert!(next as usize > offset, "the offset must advance");
                offset = next as usize;
            }
            None => return (text, sizes),
        }
    }
}

fn heavy_row(index: usize) -> ShellRow {
    let noisy = |len: usize| "\u{1}".repeat(len);
    ShellRow {
        run_id: Some(noisy(ID_BYTES)),
        start_call_id: format!("call-{index}-{}", noisy(ID_BYTES - 10)),
        direct: true,
        parent_call_id: None,
        command: Some(noisy(COMMAND_BYTES)),
        command_truncated: false,
        cwd: Some(noisy(CWD_BYTES)),
        job_id: Some(noisy(ID_BYTES)),
        poll_count: 1,
        other_control_count: 0,
        terminal_via: Some(TerminalVia::Poll),
        status: ExecutionStatus::Failed,
        exit_code: Some(1),
        conflict: Some(noisy(CONFLICT_BYTES)),
    }
}

#[test]
fn a_report_over_the_limit_is_cut_at_a_character_and_says_so() {
    // Given: reports of exactly the limit, one byte over, and many characters
    // of three bytes whose boundary does not meet the limit.
    let exact = available(&"a".repeat(FINAL_STORE_BYTES));
    let over = available(&"a".repeat(FINAL_STORE_BYTES + 1));
    let japanese = available(&"あ".repeat(FINAL_STORE_BYTES));

    // When/Then: only the longer ones are truncated, and always at a character.
    let flags = |evidence: &ReplayEvidence| match &evidence.final_report {
        FinalReport::Available {
            total_bytes,
            stored_bytes,
            truncated,
            text,
            ..
        } => (*total_bytes, *stored_bytes, *truncated, text.len()),
        other => panic!("{other:?}"),
    };
    assert_eq!(flags(&exact), (65_536, 65_536, false, 65_536));
    assert_eq!(flags(&over), (65_537, 65_536, true, 65_536));
    let (total, stored, truncated, length) = flags(&japanese);
    assert_eq!(total, 3 * FINAL_STORE_BYTES);
    assert!(
        truncated && stored == length && stored == 65_535,
        "{stored}"
    );
}

#[test]
fn the_pages_of_any_report_join_into_the_stored_text_within_the_limits() {
    // Given: reports of different sizes and shapes, some full of characters
    // that a JSON string escapes.
    let shapes = [
        String::new(),
        "short\n".to_owned(),
        "x".repeat(4_095) + "あ" + &"y".repeat(10),
        "line\n\"quoted\"\t\\ 日本語\n".repeat(900),
        "\u{1}\u{2}".repeat(3_000),
        "z".repeat(FINAL_STORE_BYTES),
        "z".repeat(FINAL_STORE_BYTES + 5_000),
    ];
    for text in shapes {
        let evidence = available(&text);
        if text.is_empty() {
            assert!(matches!(
                evidence.final_report,
                FinalReport::Available { .. }
            ));
        }

        // When: every page is read through the offsets the answers return.
        let (joined, sizes) = read_all(&evidence);

        // Then: nothing is lost or repeated and every answer is small.
        assert_eq!(joined, stored(&evidence));
        assert!(
            sizes.iter().all(|size| *size <= RESPONSE_MAX_BYTES),
            "{sizes:?}"
        );
        let last = page(&evidence, Part::Report(stored(&evidence).len()));
        assert_eq!(last["final_report"]["text"], "");
        assert_eq!(last["final_report"]["next_report_offset"], Value::Null);
    }
}

#[test]
fn truncated_means_dropped_at_storage_not_that_another_page_follows() {
    // Given: a report that fits the store and one that does not.
    let fits = available(&"a".repeat(10_000));
    let cut = available(&"a".repeat(FINAL_STORE_BYTES + 100));

    // When: their first and last pages are read.
    let first = page(&fits, Part::Report(0));
    let end = page(&cut, Part::Report(FINAL_STORE_BYTES - 1));

    // Then: the first has a next page and is not truncated; the last page of
    // the other has no next page yet is truncated.
    assert_eq!(first["final_report"]["truncated"], false);
    assert_eq!(first["final_report"]["next_report_offset"], 4_096);
    assert_eq!(end["final_report"]["truncated"], true);
    assert_eq!(end["final_report"]["next_report_offset"], Value::Null);
}

#[test]
fn offsets_outside_the_stored_report_are_refused_with_a_reason() {
    // Given: a report whose second character is three bytes long.
    let evidence = available("aあb");

    // When/Then: past the end and inside a character are refused; the end is
    // an empty last page.
    let past = answer(&evidence, Part::Report(6), &Frame::default()).unwrap_err();
    assert!(past.contains("outside the 5 stored bytes"), "{past}");
    let inside = answer(&evidence, Part::Report(2), &Frame::default()).unwrap_err();
    assert!(inside.contains("inside a character"), "{inside}");
    assert_eq!(
        page(&evidence, Part::Report(5))["final_report"]["returned_bytes"],
        0
    );
}

#[test]
fn a_run_without_a_final_report_answers_with_its_state_not_an_error() {
    // Given: replays that have no report for different reasons.
    for (output, state) in [
        (FinalOutput::NotStarted, "not_started"),
        (FinalOutput::NotCompleted, "not_completed"),
        (FinalOutput::NoFinalOutput, "no_final_output"),
    ] {
        let evidence = ReplayEvidence::build("baseline", 1, Status::Failed, &output, None);

        // When: a report offset is asked for.
        let value = page(&evidence, Part::Report(4_096));

        // Then: the state and its reason come back.
        assert_eq!(value["final_report"]["state"], state);
        assert!(value["final_report"]["note"].is_string());
    }
}

#[test]
fn a_credential_across_the_storage_limit_or_a_page_boundary_never_appears() {
    // Given: a credential that straddles the 64 KiB storage limit and one that
    // straddles the first page boundary.
    let secret = token();
    let at_limit = "x".repeat(FINAL_STORE_BYTES - 10) + " " + &secret + "tail";
    let at_page = "x".repeat(PAGE_BYTES - 10) + " " + &secret + &"y".repeat(100);

    for text in [at_limit, at_page] {
        let evidence = available(&text);

        // When: the stored text, and every page of it, are read.
        let (joined, _) = read_all(&evidence);

        // Then: no piece of the credential is stored or shown.
        for shown in [stored(&evidence), joined.as_str()] {
            assert!(!shown.contains("ghp_") && !shown.contains(&"E".repeat(8)));
        }
        let bytes = serde_json::to_vec(&evidence).unwrap();
        assert!(!String::from_utf8(bytes).unwrap().contains(&"E".repeat(8)));
    }
}

#[test]
fn a_cut_that_creates_a_credential_shape_protects_the_page_and_keeps_the_offsets() {
    // Given: a token directly after a letter, which a whole-text scan does not
    // see but a page that starts at the token does.
    let text = "x".repeat(PAGE_BYTES - 1) + "a" + &token() + "tail";
    let evidence = available(&text);
    assert_eq!(
        stored(&evidence),
        text,
        "the whole text is stored unchanged"
    );

    // When: the page that starts at the token is read.
    let value = page(&evidence, Part::Report(PAGE_BYTES));

    // Then: it is protected on its own, says so, and still continues by offset.
    let report = &value["final_report"];
    assert!(
        !report["text"].as_str().unwrap().contains("ghp_"),
        "{report}"
    );
    assert!(report["page_note"].is_string(), "{report}");
    assert_eq!(
        report["returned_bytes"].as_u64().unwrap() as usize,
        text.len() - PAGE_BYTES
    );
}

#[test]
fn a_stored_report_that_protection_would_change_is_not_shown() {
    // Given: a record whose text still holds a credential, as if saved before
    // the protection knew it.
    let mut evidence = available("clean");
    evidence.final_report = FinalReport::Available {
        source: FinalSource::CompletedRun,
        total_bytes: 40,
        stored_bytes: 40,
        truncated: false,
        text: format!("{} and more", token()),
    };
    if let FinalReport::Available {
        text,
        stored_bytes,
        total_bytes,
        ..
    } = &mut evidence.final_report
    {
        *stored_bytes = text.len();
        *total_bytes = text.len();
    }

    // When/Then: no text is returned from any offset.
    let value = page(&evidence, Part::Report(0));
    assert_eq!(value["final_report"]["state"], "withheld_on_read");
    assert!(!value.to_string().contains("ghp_"));
}

#[test]
fn shell_rows_are_read_in_pages_that_cover_each_row_once() {
    // Given: twenty rows, so three pages of at most eight.
    let mut evidence = available("done");
    evidence.shell.rows = (0..20).map(heavy_row).collect();
    evidence.shell.total_starts = 20;
    for row in &mut evidence.shell.rows {
        row.run_id = Some("w".into());
        row.command = Some("make".into());
        row.cwd = None;
        row.job_id = None;
        row.conflict = None;
    }

    // When: the pages are read through next_shell_offset.
    let mut seen = Vec::new();
    let mut offset = 0;
    loop {
        let value = page(&evidence, Part::Shell(offset));
        let shell = &value["shell"];
        let rows = shell["executions"].as_array().unwrap();
        assert!(!rows.is_empty() && rows.len() <= SHELL_PAGE_ROWS);
        seen.extend(
            rows.iter()
                .map(|row| row["start_call_id"].as_str().unwrap().to_owned()),
        );
        match shell["next_shell_offset"].as_u64() {
            Some(next) => offset = next as usize,
            None => break,
        }
    }

    // Then: every row appeared once, in order.
    let expected: Vec<_> = (0..20)
        .map(|index| format!("call-{index}-{}", "\u{1}".repeat(ID_BYTES - 10)))
        .collect();
    assert_eq!(seen, expected);
    assert!(answer(&evidence, Part::Shell(21), &Frame::default()).is_err());
}

#[test]
fn heavy_shell_rows_and_reports_still_fit_one_answer() {
    // Given: a full-size escape-heavy report and eight escape-heavy rows.
    let mut evidence = available(&"\u{1}".repeat(FINAL_STORE_BYTES));
    evidence.shell.rows = (0..SHELL_PAGE_ROWS).map(heavy_row).collect();
    evidence.shell.total_starts = SHELL_PAGE_ROWS;

    // and a long directory path and state that the answer itself carries.
    let dir = "d".repeat(3000);
    let frame = Frame {
        dir: &dir,
        state: "finished",
    };
    let built = |part| answer(&evidence, part, &frame).unwrap();
    let answers = [
        built(Part::Overview),
        built(Part::Report(0)),
        built(Part::Shell(0)),
    ];
    assert!(answers.iter().all(|value| value["dir"] == dir.as_str()));

    // Then: all fit, and the overview kept the report and cut the rows.
    for value in &answers {
        assert!(
            safe::json(value).len() <= RESPONSE_MAX_BYTES,
            "{}",
            safe::json(value).len()
        );
    }
    assert!(
        answers[0]["final_report"]["returned_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(
        answers[0]["shell"]["next_shell_offset"].is_number()
            || answers[0]["shell"]["returned"] == 0
    );
}

#[test]
fn the_file_never_exceeds_its_limit_and_drops_rows_from_the_end() {
    // Given: a report and 128 rows that together serialize over 1 MiB.
    let mut evidence = available(&"\u{1}".repeat(FINAL_STORE_BYTES));
    evidence.shell.rows = (0..SHELL_ROWS_MAX).map(heavy_row).collect();
    evidence.shell.total_starts = SHELL_ROWS_MAX;
    assert!(serde_json::to_vec(&evidence).unwrap().len() > FILE_MAX_BYTES);

    // When: it is serialized for writing.
    let bytes = evidence.to_bytes().unwrap();

    // Then: it fits, the report is whole, and the omitted rows are counted.
    assert!(bytes.len() <= FILE_MAX_BYTES);
    assert_eq!(stored(&evidence).len(), FINAL_STORE_BYTES);
    assert!(evidence.shell.omitted > 0);
    assert_eq!(
        evidence.shell.rows.len() + evidence.shell.omitted,
        SHELL_ROWS_MAX
    );
    assert_eq!(
        evidence.shell.rows[0].start_call_id,
        heavy_row(0).start_call_id
    );
}

#[test]
fn a_record_without_events_has_unavailable_shell_and_keeps_the_report() {
    // Given: a completed replay whose database could not be read.
    let evidence = ReplayEvidence::build(
        "baseline",
        1,
        Status::Completed,
        &FinalOutput::Available {
            source: FinalSource::CompletedTurn,
            text: "the report".into(),
        },
        None,
    );

    // When/Then: the report is kept and the shell is marked unavailable.
    assert_eq!(evidence.shell.state, ShellState::Unavailable);
    assert_eq!(stored(&evidence), "the report");
    let value = page(&evidence, Part::Overview);
    assert_eq!(value["shell"]["state"], "unavailable");
}

#[test]
fn the_record_round_trips_and_unusable_files_are_reported_one_by_one() {
    // Given: a run directory holding a written record.
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("candidate-1");
    std::fs::create_dir(&dir).unwrap();
    let mut evidence = available("hello");
    evidence.write(&dir).unwrap();
    let pinned = PinnedDir::open_root(&dir).unwrap();

    // When/Then: it reads back as written.
    match load(&pinned) {
        Loaded::Present(read) => assert_eq!(*read, evidence),
        other => panic!("{other:?}"),
    }

    // And: a missing, malformed, foreign-schema, oversized or linked file is
    // told apart and never read through.
    let replace = |bytes: &[u8]| std::fs::write(dir.join(FILE), bytes).unwrap();
    std::fs::remove_file(dir.join(FILE)).unwrap();
    assert!(matches!(load(&pinned), Loaded::Missing));
    replace(b"{not json");
    assert!(matches!(
        load(&pinned),
        Loaded::Problem {
            kind: "malformed",
            ..
        }
    ));
    replace(br#"{"schema": 99}"#);
    assert!(matches!(
        load(&pinned),
        Loaded::Problem {
            kind: "unsupported_schema",
            ..
        }
    ));
    replace(&vec![b' '; FILE_MAX_BYTES + 1]);
    assert!(matches!(
        load(&pinned),
        Loaded::Problem {
            kind: "too_large",
            ..
        }
    ));
    std::fs::remove_file(dir.join(FILE)).unwrap();
    let outside = root.path().join("outside.json");
    std::fs::write(&outside, serde_json::to_vec(&evidence).unwrap()).unwrap();
    std::os::unix::fs::symlink(&outside, dir.join(FILE)).unwrap();
    assert!(matches!(load(&pinned), Loaded::Missing));
}

#[test]
fn many_starts_are_kept_to_the_row_limit_and_the_rest_counted() {
    // Given: more shell starts than rows are stored.
    let events: Vec<Event> = (0..SHELL_ROWS_MAX + 5)
        .map(|index| {
            Event::new(event_bus::ToolEvent::ToolStarted {
                tool_name: "shell".into(),
                call_id: format!("c{index}"),
                input: Some(serde_json::json!({"command": "make"})),
                run_id: Some("w".into()),
                parent_call_id: None,
            })
        })
        .collect();

    // When/Then: the first rows are kept and the rest is counted.
    let evidence = ReplayEvidence::build(
        "baseline",
        1,
        Status::Completed,
        &FinalOutput::NoFinalOutput,
        Some(&events),
    );
    assert_eq!(evidence.shell.rows.len(), SHELL_ROWS_MAX);
    assert_eq!(
        (evidence.shell.total_starts, evidence.shell.omitted),
        (SHELL_ROWS_MAX + 5, 5)
    );
    assert_eq!(
        evidence.shell.rows[0].status,
        ExecutionStatus::TerminalUnobserved
    );
}
