//! The completion notice of a group and the monitor's single view of a launched group.

use super::*;

#[test]
fn a_notice_the_evaluator_wrote_is_taken_apart_and_anything_else_is_not_guessed() {
    // Given / When / Then: the sentences it writes come back as what they said.
    assert_eq!(
        parse_notice(&delivered_notice("run-9")),
        NoticeOutcome::Delivered {
            run: "run-9".into()
        }
    );
    assert_eq!(
        parse_notice(&undelivered_notice(HOST_STOPPED)),
        NoticeOutcome::HostStopped
    );
    assert_eq!(
        parse_notice(&undelivered_notice("the run ended")),
        NoticeOutcome::NotDelivered {
            reason: "the run ended".into()
        }
    );

    // And: a sentence of another shape stays as it was written.
    for text in [
        "",
        "notice delivered to ",
        "notice not delivered (x)",
        "something else",
    ] {
        assert_eq!(
            parse_notice(text),
            NoticeOutcome::Unrecognized { text: text.into() }
        );
    }
}

fn finished_launch(fixture: &Fixture) -> (EvaluationInspector, Arc<Mutex<GroupRecord>>) {
    let record = fixture.group(GROUP, &[("thread-1", "member-1", None)]);
    let (monitor, live) = fixture.launched(record);
    (fixture.inspector().with_monitor(monitor), live)
}

#[test]
fn a_launched_group_gives_its_phase_notice_and_pending_flag_from_one_view() {
    // Given: a launched group whose process has ended and whose notice is not written yet.
    let fixture = Fixture::new();
    let (inspector, live) = finished_launch(&fixture);
    lock(&live).members[0].exit = Some(exit(Some(0), None, None));

    // When / Then: it is waiting for its notice.
    let group = inspector.group(GROUP).into_present().unwrap();
    assert_eq!(group.notice, None);
    assert!(group.notice_pending);

    // And: once the notice is recorded, the same read shows it and no longer waits.
    lock(&live).notice = Some(delivered_notice("run-9"));
    let group = inspector.group(GROUP).into_present().unwrap();
    assert_eq!(group.notice.as_deref(), Some("notice delivered to run-9"));
    assert!(!group.notice_pending);
}

#[test]
fn a_group_this_process_did_not_launch_shows_its_recorded_notice_and_never_waits() {
    // Given: a group on disk with a notice, and an inspector that launched nothing.
    let fixture = Fixture::new();
    let mut record = fixture.group(GROUP, &[("thread-1", "member-1", None)]);
    record.notice = Some(delivered_notice("run-3"));
    output::write_json(&fixture.group_dir(GROUP).join(GROUP_FILE), &record).unwrap();

    // When / Then: the recorded notice is shown, and nothing is pending.
    let group = fixture.inspector().group(GROUP).into_present().unwrap();
    assert_eq!(group.notice.as_deref(), Some("notice delivered to run-3"));
    assert!(!group.notice_pending);
}

#[test]
fn one_member_is_read_alone_by_its_directory_name() {
    // Given: a group of two members.
    let fixture = Fixture::new();
    fixture.group(
        GROUP,
        &[
            ("thread-1", "member-1", None),
            ("thread-2", "member-2", None),
        ],
    );

    // When / Then: each is found by name, and an unknown name is missing.
    let inspector = fixture.inspector();
    let second = inspector.member(GROUP, "member-2").into_present().unwrap();
    assert_eq!((second.index, second.thread_id.as_str()), (1, "thread-2"));
    assert!(inspector.member(GROUP, "member-3").is_missing());
}
