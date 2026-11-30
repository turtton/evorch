use secret_guard::SecretRedactor;

use super::*;
use crate::inspection::InspectionLimits;

struct Fixture {
    root: tempfile::TempDir,
    record: GroupRecord,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("evaluation fixture directory");
        let dir = root.path().join(GROUPS_DIR).join("window-test");
        let member = root.path().join("evaluation");
        std::fs::create_dir_all(&dir).expect("create group directory");
        std::fs::create_dir(&member).expect("create member directory");
        let record = GroupRecord {
            schema: GROUP_SCHEMA,
            id: "window-test".into(),
            run_id: "run-test".into(),
            started_at: "2026-10-20T00:00:00.000Z".into(),
            finished_at: None,
            notice: None,
            candidate: dir.join(OVERLAY_FILE),
            members: vec![Member {
                thread_id: "thread-test".into(),
                purpose: Purpose::Target,
                repeat: 1,
                dir: member,
                pid: None,
                stdout: dir.join("stdout.log"),
                stderr: dir.join("stderr.log"),
                exit: Some(Exit::now(Some(1), None, None)),
            }],
        };
        record.save();
        Self { root, record }
    }

    fn stderr(&self) -> &Path {
        &self.record.members[0].stderr
    }

    fn snapshot(&self, limits: InspectionLimits) -> EvaluationGroupSnapshot {
        EvaluationInspector::new(self.root.path())
            .with_limits(limits)
            .group(&self.record.id)
            .into_present()
            .expect("inspect recorded group")
    }

    fn notice(&self) -> String {
        completion_notice(&self.record).0
    }

    fn inspected_stderr(&self) -> String {
        let snapshot = self.snapshot(InspectionLimits::default());
        let value = group_value(&snapshot, &[None]);
        value["evaluations"][0]["stderr_tail"]
            .as_str()
            .expect("stderr_tail field")
            .into()
    }
}

// Use the production configuration route without changing the runner's environment.
fn with_known_value(case: &str, value: &str, failure: &str) -> bool {
    let case = case.split_once("::").expect("test name includes crate").1;
    if std::env::var("EVORCH_WINDOW_TEST").as_deref() == Ok(case) {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", case, "--nocapture"])
        .env_clear()
        .env("EVORCH_WINDOW_TEST", case)
        .env("OPENAI_API_KEY", value)
        .output()
        .expect("start isolated evaluation test");
    assert!(output.status.success(), "{failure}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "isolated test did not run"
    );
    false
}

fn check_stderr_windows(show: impl Fn(&Fixture) -> String, label: &str) {
    let outside = "out";
    let fragment = " tail";
    let trailing = "  ";
    let value = [outside, fragment, trailing].concat();
    if !with_known_value(
        label,
        &value,
        "eval stderr leaked a fragment at the 1,200-char or trim boundary",
    ) {
        return;
    }
    let f = Fixture::new();
    let end = "界".repeat(TAIL_CHARS - fragment.chars().count() - trailing.chars().count());
    std::fs::write(f.stderr(), format!("{value}{end}  \n")).expect("write stderr");
    assert!(
        show(&f) == end,
        "stderr tail included text before the window, exposed a fragment, or lost its normal continuation"
    );
    std::fs::write(f.stderr(), format!("ordinary {value}"))
        .expect("write stderr with trailing whitespace");
    assert!(
        show(&f) == "ordinary ",
        "stderr trim lost right-hand context"
    );

    let end = "界".repeat(TAIL_CHARS - value.chars().count() - 1);
    let window = format!("Z{value}{end}");
    let expanded = SecretRedactor::with_known_values([value])
        .redact(&window)
        .text;
    assert!(
        expanded.chars().count() > TAIL_CHARS,
        "fixture must grow after redaction"
    );
    std::fs::write(f.stderr(), format!("outside marker {window}")).expect("write expanding stderr");
    let expected: String = expanded
        .chars()
        .skip(expanded.chars().count() - TAIL_CHARS)
        .collect();
    assert!(
        show(&f) == expected,
        "expanded stderr did not retain the old tail direction and character bound"
    );
}

#[test]
fn eval_notice_projects_its_stderr_tail() {
    check_stderr_windows(
        |f| {
            f.notice()
                .split_once("; stderr ends with: ")
                .expect("stderr in notification")
                .1
                .split_once('\n')
                .expect("notice line ending")
                .0
                .into()
        },
        concat!(module_path!(), "::eval_notice_projects_its_stderr_tail"),
    );
}

#[test]
fn eval_report_projects_independently_read_stderr_tail() {
    check_stderr_windows(
        Fixture::inspected_stderr,
        concat!(
            module_path!(),
            "::eval_report_projects_independently_read_stderr_tail"
        ),
    );
}

#[test]
fn eval_report_projects_the_candidate_head_with_or_without_a_truncated_overlay() {
    let left = "fragment";
    let value = [left, "界", "end"].concat();
    let case = concat!(
        module_path!(),
        "::eval_report_projects_the_candidate_head_with_or_without_a_truncated_overlay"
    );
    if !with_known_value(
        case,
        &value,
        "eval candidate leaked a fragment at the 800-char limit",
    ) {
        return;
    }
    let f = Fixture::new();
    let pad = "界".repeat(crate::evaluator::ANALYSIS_CHARS - left.chars().count());
    let raw = format!("{pad}{value}outside marker");
    std::fs::write(&f.record.candidate, &raw).expect("write overlay");
    for (truncated, cap) in [(false, raw.len()), (true, raw.len() - 4)] {
        let snapshot = f.snapshot(InspectionLimits {
            max_overlay_bytes: cap as u64,
            ..Default::default()
        });
        let candidate = snapshot.candidate.present().expect("overlay");
        assert!(
            candidate.truncated == truncated && candidate.text == raw[..cap],
            "recorded overlay was modified"
        );
        let shown = group_value(&snapshot, &[None]);
        assert!(
            shown["candidate"].as_str() == Some(pad.as_str()),
            "candidate leaked a fragment or copied data from beyond the display window"
        );
    }

    let limit = crate::evaluator::ANALYSIS_CHARS;
    let end = "界".repeat(limit - value.chars().count());
    let window = format!("{value}{end}");
    let expanded = SecretRedactor::with_known_values([value])
        .redact(&window)
        .text;
    assert!(
        expanded.chars().count() > limit,
        "fixture must grow after redaction"
    );
    std::fs::write(&f.record.candidate, format!("{window}outside marker"))
        .expect("write expanding overlay");
    let snapshot = f.snapshot(InspectionLimits::default());
    let shown = group_value(&snapshot, &[None]);
    let expected: String = expanded.chars().take(limit).collect();
    assert!(
        shown["candidate"].as_str() == Some(expected.as_str()),
        "expanded overlay did not retain the old head direction and character bound"
    );
}

#[test]
fn eval_report_preserves_the_redaction_notice_for_an_uncut_candidate() {
    let value = ["short", " overlay fixture"].concat();
    if !with_known_value(
        concat!(
            module_path!(),
            "::eval_report_preserves_the_redaction_notice_for_an_uncut_candidate"
        ),
        &value,
        "uncut candidate lost its ToolResult redaction fact",
    ) {
        return;
    }
    let f = Fixture::new();
    std::fs::write(&f.record.candidate, &value).expect("write uncut overlay");
    let snapshot = f.snapshot(InspectionLimits::default());
    let shown = crate::safe::success(&group_value(&snapshot, &[None]));
    assert!(
        !shown.content.contains(&value),
        "uncut candidate exposed the configured value"
    );
    assert!(
        shown.has_agent_redactions(),
        "uncut candidate lost its ToolResult redaction fact"
    );
}

#[test]
fn eval_stderr_keeps_each_old_lossy_decoder_and_problem_handling() {
    let f = Fixture::new();
    let mut raw = "界�".as_bytes().to_vec();
    raw.extend([0xff, b'!']);
    raw.resize(TAIL_BYTES as usize + 1, b' ');
    std::fs::write(f.stderr(), &raw).expect("write lossy stderr");
    let old_tail = |text: &str| -> String {
        let trimmed = text.trim();
        trimmed
            .chars()
            .skip(trimmed.chars().count().saturating_sub(TAIL_CHARS))
            .collect()
    };
    let group_decoded = String::from_utf8_lossy(&raw[1..]);
    let inspection_decoded = group_decoded.strip_prefix('�').unwrap_or(&group_decoded);
    let notice = f.notice();
    assert!(
        notice.contains(&format!(
            "; stderr ends with: {}\n",
            old_tail(&group_decoded)
        )),
        "group lossy tail changed"
    );
    assert!(
        f.inspected_stderr() == old_tail(inspection_decoded),
        "inspection did not drop exactly one leading replacement character"
    );
    std::fs::remove_file(f.stderr()).expect("remove stderr log");
    assert!(
        f.inspected_stderr().is_empty() && !f.notice().contains("; stderr ends with:"),
        "missing stderr is shown"
    );
    let missing = f.snapshot(InspectionLimits::default());
    std::fs::create_dir(f.stderr()).expect("replace stderr by a directory");
    let problem = f.snapshot(InspectionLimits::default());
    assert!(
        f.inspected_stderr().is_empty()
            && problem.members[0].problems.len() == missing.members[0].problems.len() + 1,
        "stderr problem was not recorded"
    );
}
