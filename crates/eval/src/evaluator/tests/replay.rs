use crate::driver::{FinalOutput, FinalSource, Status};
use crate::replay_evidence::{self, FinalReport, RESPONSE_MAX_BYTES, ReplayEvidence};

use super::*;

fn entry(label: &str, index: u32, finished: bool) -> RunEntry {
    RunEntry {
        label: label.into(),
        index,
        dir: format!("runs/{label}-{index}"),
        nonce: "nonce".into(),
        observed: None,
        started_at: "2026-10-20T00:00:00.000Z".into(),
        finished_at: finished.then(|| "2026-10-20T00:10:00.000Z".into()),
        status: None,
    }
}

/// An evaluation directory of two repeats per arm, with the runs `finished`
/// listed, and no report.json.
fn evaluation(fixture: &Fixture, finished: &[&str]) -> PathBuf {
    let dir = fixture
        .user
        .path()
        .join("eval")
        .join("20261020-000000-thread-1");
    let mut manifest = manifest(true);
    manifest.repeat = 2;
    manifest.runs = finished
        .iter()
        .map(|run| {
            let (label, index) = run.split_once('-').unwrap();
            entry(label, index.parse().unwrap(), true)
        })
        .collect();
    std::fs::create_dir_all(dir.join("runs")).unwrap();
    output::write_json(&dir.join(output::MANIFEST_FILE), &manifest).unwrap();
    dir
}

fn save(dir: &Path, run: &str, text: &str) -> ReplayEvidence {
    let (label, index) = run.split_once('-').unwrap();
    let mut evidence = ReplayEvidence::build(
        label,
        index.parse().unwrap(),
        Status::Completed,
        &FinalOutput::Available {
            source: FinalSource::CompletedTurn,
            text: text.into(),
        },
        Some(&[]),
    );
    let run_dir = dir.join("runs").join(run);
    std::fs::create_dir_all(&run_dir).unwrap();
    evidence.write(&run_dir).unwrap();
    evidence
}

#[tokio::test]
async fn a_report_is_read_page_by_page_from_the_run_record_alone() {
    // Given: an evaluation with no report.json whose runs each hold their own
    // report, one of them long and full of text a JSON string escapes.
    let fixture = Fixture::new();
    let dir = evaluation(
        &fixture,
        &["baseline-1", "baseline-2", "candidate-1", "candidate-2"],
    );
    let long = "行 \"quoted\"\n\t".repeat(9_000);
    for run in ["baseline-1", "baseline-2", "candidate-1"] {
        save(&dir, run, &format!("report of {run}"));
    }
    let stored = save(&dir, "candidate-2", &long);
    let FinalReport::Available { text: stored, .. } = &stored.final_report else {
        panic!("{stored:?}");
    };

    // When: the long report is read through the offsets the tool returns.
    let mut joined = String::new();
    let mut offset = 0;
    let mut calls = 0;
    loop {
        let result = fixture
            .call(
                "eval_report",
                json!({"dir": "20261020-000000-thread-1", "run": "candidate-2", "report_offset": offset}),
            )
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.len() <= RESPONSE_MAX_BYTES);
        let value: Value = serde_json::from_str(&result.content).unwrap();
        let report = &value["final_report"];
        assert_eq!(report["truncated"], long.len() > 65_536);
        joined.push_str(report["text"].as_str().unwrap());
        calls += 1;
        match report["next_report_offset"].as_u64() {
            Some(next) => offset = next as usize,
            None => break,
        }
    }

    // Then: the pages join into the stored report, and each other run answers
    // with its own text.
    assert_eq!(&joined, stored);
    assert!(calls > 1);
    for run in ["baseline-1", "baseline-2", "candidate-1"] {
        let value = fixture
            .json(
                "eval_report",
                json!({"dir": "20261020-000000-thread-1", "run": run}),
            )
            .await;
        assert_eq!(value["final_report"]["text"], format!("report of {run}"));
        assert_eq!(value["state"], "finished");
        assert_eq!(value["final_report"]["next_report_offset"], Value::Null);
    }
}

#[tokio::test]
async fn arguments_that_do_not_name_one_run_are_refused_with_a_reason() {
    // Given: a finished evaluation with a run record.
    let fixture = Fixture::new();
    let dir = evaluation(&fixture, &["baseline-1"]);
    save(&dir, "baseline-1", "x");
    let name = "20261020-000000-thread-1";
    let cases = [
        (json!({"run": "baseline-1"}), "dir"),
        (
            json!({"group": "g", "dir": name, "run": "baseline-1"}),
            "group",
        ),
        (json!({"dir": name, "report_offset": 0}), "need dir and run"),
        (
            json!({"dir": name, "run": "baseline-1", "report_offset": 0, "shell_offset": 0}),
            "only one",
        ),
        (
            json!({"dir": name, "run": "baseline-1", "report_offset": -1}),
            "non-negative",
        ),
        (
            json!({"dir": name, "run": "baseline-1", "report_offset": 99}),
            "outside",
        ),
        (
            json!({"dir": name, "run": "baseline-1", "shell_offset": 9}),
            "past",
        ),
        (json!({"dir": name, "run": "baseline-0"}), "baseline-N"),
        (json!({"dir": name, "run": "baseline-01"}), "baseline-N"),
        (json!({"dir": name, "run": "Baseline-1"}), "baseline-N"),
        (json!({"dir": name, "run": "baseline-1/.."}), "baseline-N"),
        (json!({"dir": name, "run": "baseline-3"}), "no run"),
        (json!({"dir": "../elsewhere", "run": "baseline-1"}), ""),
    ];

    // When/Then: each is an error that says why.
    for (args, reason) in cases {
        let result = fixture.call("eval_report", args.clone()).await;
        assert!(
            result.is_error && result.content.contains(reason),
            "{args}: {}",
            result.content
        );
    }
}

#[tokio::test]
async fn a_run_without_a_usable_record_is_reported_alone_and_never_read_through_a_link() {
    // Given: runs whose records are missing, malformed, from another schema,
    // linked to a file outside, and one good run.
    let fixture = Fixture::new();
    let dir = evaluation(
        &fixture,
        &["baseline-1", "baseline-2", "candidate-1", "candidate-2"],
    );
    std::fs::create_dir_all(dir.join("runs/baseline-1")).unwrap();
    std::fs::create_dir_all(dir.join("runs/baseline-2")).unwrap();
    std::fs::write(
        dir.join("runs/baseline-2").join(replay_evidence::FILE),
        "{broken",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("runs/candidate-1")).unwrap();
    std::fs::write(
        dir.join("runs/candidate-1").join(replay_evidence::FILE),
        r#"{"schema": 42}"#,
    )
    .unwrap();
    let outside = fixture.user.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    save(&outside, "candidate-2", "SECRET-OUTSIDE");
    std::os::unix::fs::symlink(
        outside.join("runs/candidate-2"),
        dir.join("runs/candidate-2"),
    )
    .unwrap();
    let name = "20261020-000000-thread-1";

    // When: each is read.
    let read = |run: &'static str| {
        let fixture = &fixture;
        async move {
            let result = fixture
                .call("eval_report", json!({"dir": name, "run": run}))
                .await;
            assert!(!result.is_error, "{run}: {}", result.content);
            (
                serde_json::from_str::<Value>(&result.content).unwrap(),
                result.content,
            )
        }
    };
    let (missing, _) = read("baseline-1").await;
    let (broken, _) = read("baseline-2").await;
    let (foreign, _) = read("candidate-1").await;
    let (linked, content) = read("candidate-2").await;

    // Then: each says what is wrong with that run only, and nothing outside is read.
    assert_eq!(missing["evidence"], "missing");
    assert_eq!(broken["evidence"]["problem"], "malformed");
    assert_eq!(foreign["evidence"]["problem"], "unsupported_schema");
    assert!(
        linked["evidence"].is_object() || linked["evidence"] == "missing",
        "{linked}"
    );
    assert!(!content.contains("SECRET-OUTSIDE"));

    // And: a good sibling and the plain directory view still work.
    save(&dir, "baseline-1", "fine");
    let good = fixture
        .json("eval_report", json!({"dir": name, "run": "baseline-1"}))
        .await;
    assert_eq!(good["final_report"]["text"], "fine");
    let plain = fixture.json("eval_report", json!({"dir": name})).await;
    assert_eq!(plain["report"], Value::Null);
    assert!(
        plain["note"].as_str().unwrap().contains("baseline-N"),
        "{plain}"
    );
}

#[tokio::test]
async fn a_run_that_has_not_finished_is_not_reported_as_having_lost_its_record() {
    // Given: an evaluation that started its first run only.
    let fixture = Fixture::new();
    let dir = evaluation(&fixture, &[]);
    let mut manifest = manifest(false);
    manifest.repeat = 2;
    output::write_json(&dir.join(output::MANIFEST_FILE), &manifest).unwrap();
    let name = "20261020-000000-thread-1";

    // When: the started run and one not yet started are read.
    let started = fixture
        .json("eval_report", json!({"dir": name, "run": "baseline-1"}))
        .await;
    let later = fixture
        .json("eval_report", json!({"dir": name, "run": "candidate-2"}))
        .await;

    // Then: neither claims a finished replay.
    assert_ne!(started["state"], "finished", "{started}");
    assert_eq!(later["state"], "not_started");
    assert_eq!(later["evidence"], "missing");
}

#[tokio::test]
async fn shell_executions_are_read_in_pages_from_the_run_record() {
    // Given: a run record with twenty shell starts.
    let fixture = Fixture::new();
    let dir = evaluation(&fixture, &["baseline-1"]);
    let events: Vec<Event> = (0..20)
        .map(|index| {
            Event::new(ToolEvent::ToolStarted {
                tool_name: "shell".into(),
                call_id: format!("c{index}"),
                input: Some(json!({"command": format!("step {index}")})),
                run_id: Some("w".into()),
                parent_call_id: None,
            })
        })
        .collect();
    let mut evidence = ReplayEvidence::build(
        "baseline",
        1,
        Status::Completed,
        &FinalOutput::NoFinalOutput,
        Some(&events),
    );
    std::fs::create_dir_all(dir.join("runs/baseline-1")).unwrap();
    evidence.write(&dir.join("runs/baseline-1")).unwrap();

    // When: the table is read from each next_shell_offset.
    let mut commands = Vec::new();
    let mut offset = 0;
    loop {
        let value = fixture
            .json("eval_report", json!({"dir": "20261020-000000-thread-1", "run": "baseline-1", "shell_offset": offset}))
            .await;
        commands.extend(
            value["shell"]["executions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["command"].as_str().unwrap().to_owned()),
        );
        match value["shell"]["next_shell_offset"].as_u64() {
            Some(next) => offset = next as usize,
            None => break,
        }
    }

    // Then: every start appears once, in order, and none is marked as ended.
    let expected: Vec<String> = (0..20).map(|index| format!("step {index}")).collect();
    assert_eq!(commands, expected);
}

#[tokio::test]
async fn an_evaluation_directory_replaced_by_a_link_is_never_followed() {
    // Given: a real evaluation outside the evaluation root with its own
    // manifest and report, and the root's entry for it a link to that place;
    // beside them, a good evaluation and a nested path to it.
    let fixture = Fixture::new();
    let good = evaluation(&fixture, &["baseline-1"]);
    save(&good, "baseline-1", "the report under the root");
    let root = good.parent().unwrap().to_path_buf();
    let outside = fixture.user.path().join("outside");
    std::fs::create_dir_all(outside.join("runs")).unwrap();
    std::fs::copy(
        good.join(output::MANIFEST_FILE),
        outside.join(output::MANIFEST_FILE),
    )
    .unwrap();
    save(&outside, "baseline-1", "a report from outside the root");
    std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
    let name = "20261020-000000-thread-1";

    // When/Then: neither the link, nor the absolute path through it, nor a
    // path that leaves the root reads the outside report; the plain name and
    // the absolute path of the real directory still do.
    for dir in [
        "linked".to_owned(),
        root.join("linked").display().to_string(),
        outside.display().to_string(),
        format!("{name}/../linked"),
        format!("{name}/runs"),
    ] {
        let result = fixture
            .call("eval_report", json!({"dir": dir, "run": "baseline-1"}))
            .await;
        assert!(result.is_error, "{dir}: {}", result.content);
        assert!(!result.content.contains("outside the root"), "{dir}");
    }
    for dir in [name.to_owned(), good.display().to_string()] {
        let value = fixture
            .json("eval_report", json!({"dir": dir, "run": "baseline-1"}))
            .await;
        assert_eq!(value["final_report"]["text"], "the report under the root");
    }

    // And: the directory swapped for a link after a first successful read is
    // refused on the next one.
    let moved = root.join("moved");
    std::fs::rename(&good, &moved).unwrap();
    std::os::unix::fs::symlink(&outside, &good).unwrap();
    let result = fixture
        .call("eval_report", json!({"dir": name, "run": "baseline-1"}))
        .await;
    assert!(result.is_error, "{}", result.content);
    assert!(!result.content.contains("outside the root"));
}
