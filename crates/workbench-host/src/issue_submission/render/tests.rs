use super::*;
use issue_report::registry::RunErrorClass;

const VERSION: &str = "0.1.0 (linux/x86_64)";
const KNOWN: &str = "syntheticCredentialValueForRendering";

fn input(
    topic: ReportTopic,
    severity: Severity,
    occurrences: u64,
    facts: TopicFacts,
    local: &str,
) -> IssueDraftInput {
    IssueDraftInput::new(
        topic,
        PublicFacts {
            severity,
            occurrences: NonZeroU64::new(occurrences).unwrap(),
            topic_facts: facts,
        },
        Some(LocalSourceText::new(local.into()).unwrap()),
    )
    .unwrap()
}

macro_rules! fixtures {
    ($name:literal) => {
        (
            include_str!(concat!(
                "../../../../issue-report/fixtures/",
                $name,
                ".confirm.md"
            )),
            include_str!(concat!(
                "../../../../issue-report/fixtures/",
                $name,
                ".auto.md"
            )),
        )
    };
}

#[test]
fn issue_submission_report_fixtures() {
    let redactor = SecretRedactor::with_known_values([KNOWN.into()]);
    for (input, (confirm, auto)) in [
        (
            input(
                ReportTopic::NoProgress,
                Severity::Warning,
                3,
                TopicFacts::NoProgress {
                    detector: ProgressDetector::EscalationDetector,
                    count: Some(5),
                },
                "Repeated tool failures without progress",
            ),
            fixtures!("no_progress"),
        ),
        (
            input(
                ReportTopic::RunError {
                    class: RunErrorClass::Runtime,
                },
                Severity::Error,
                2,
                TopicFacts::None {},
                &format!("runtime unavailable: credential={KNOWN}"),
            ),
            fixtures!("run_error_runtime"),
        ),
        (
            input(
                ReportTopic::LessonPromoted,
                Severity::Info,
                1,
                TopicFacts::None {},
                "再起動後は入力の受領記録を照合してから再送を判断する。",
            ),
            fixtures!("lesson_promoted"),
        ),
        (
            input(
                ReportTopic::AgentRunPanicked,
                Severity::Error,
                1,
                TopicFacts::None {},
                "unexpected empty queue while finishing a run",
            ),
            fixtures!("agent_run_panicked"),
        ),
    ] {
        for (mode, expected) in [(DraftMode::Confirm, confirm), (DraftMode::Auto, auto)] {
            let (title, body) = render(&input, mode, VERSION, &redactor).unwrap();
            assert_eq!(format!("{title}\n\n{body}"), expected);
        }
    }
}

#[test]
fn issue_submission_redacts_before_byte_or_saved_cut_and_fences_markdown() {
    let redactor = SecretRedactor::with_known_values([KNOWN.into()]);
    let prefix = "x".repeat(490);
    let sources = [
        (format!("{prefix} {KNOWN}"), KNOWN[..10].to_owned()),
        (
            format!("value={}…[truncated]", &KNOWN[..16]),
            KNOWN[..16].to_owned(),
        ),
        (
            "value=eyJsynthetic.payloadWithoutSignature…[truncated]".into(),
            "eyJsynthetic".into(),
        ),
        ("value=ey…[truncated]".into(), "value=ey".into()),
    ];
    for (source, fragment) in sources {
        let report = input(
            ReportTopic::AgentRunPanicked,
            Severity::Error,
            1,
            TopicFacts::None {},
            &source,
        );
        let (title, body) = render(&report, DraftMode::Confirm, VERSION, &redactor).unwrap();
        assert!(!title.contains(&fragment) && !body.contains(&fragment));
    }
    let source =
        "@user #123 https://example.invalid <img src=x>\n````\nline\x07\nDO NOT INCLUDE LINE FOUR";
    let report = input(
        ReportTopic::AgentRunPanicked,
        Severity::Error,
        1,
        TopicFacts::None {},
        source,
    );
    let (_, body) = render(&report, DraftMode::Confirm, VERSION, &redactor).unwrap();
    assert!(body.ends_with(
        "\n`````\n@user #123 https://example.invalid <img src=x>\n````\nline…\n`````\n"
    ));
    assert!(
        body.split_once("\n`````\n")
            .unwrap()
            .0
            .find("@user")
            .is_none()
    );
    assert!(!body.contains('\x07'));
    assert!(!body.contains("DO NOT INCLUDE"));
}

#[test]
fn issue_submission_version_omits_unregistered_build_components() {
    assert_eq!(
        version_for(
            "0.1.2-experimental",
            "linux",
            "aarch64",
            Some("aabbCC441122")
        ),
        "0.1.2 (linux/aarch64) rev aabbcc441122"
    );
    assert_eq!(
        version_for("0.1.2+build", "unknown", "unknown", Some("token/example")),
        "0.1.2"
    );
}
