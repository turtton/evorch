//! First history pages belong to a projection, not to a one-off selection event.
use super::*;
use crate::core_client::cache::Cache;
use egui::accesskit::Role;
use egui_kittest::kittest::NodeT;
use workbench_protocol::{
    events::{EventEnvelope, UiEvent},
    ids::{PageCursor, SubscriptionId},
    namespaces::ConversationEvent,
};

const OLD_REPLY: &str = "Reply from the previous cut";
const WHITESPACE_CODE: &str = " \n\t\u{2003}";
const CODE_COPY: &str = "🗐";

fn first_pages(actions: &[Action], id: &str) -> usize {
    actions
        .iter()
        .filter(|action| {
            matches!(action,
        Action::History(thread, None, false) if thread.as_str() == id)
        })
        .count()
}

fn new_session(screen: &Screen) {
    replace_with_snapshot(screen, |_| {});
}

pub(super) fn replace_with_snapshot(screen: &Screen, patch: impl FnOnce(&mut Cache)) {
    let mut shared = screen.shared.lock().unwrap();
    let mut snapshot = Cache::default();
    snapshot.projects.clone_from(&shared.cache.projects);
    snapshot.threads.clone_from(&shared.cache.threads);
    snapshot.runs.clone_from(&shared.cache.runs);
    snapshot.questions.clone_from(&shared.cache.questions);
    snapshot.approvals.clone_from(&shared.cache.approvals);
    snapshot.at(EventCursor {
        core_epoch: InstanceEpoch(shared.projection + 2),
        sequence: Sequence(0),
    });
    patch(&mut snapshot);
    shared.begin_session(snapshot, Capability::IMPLEMENTED.to_vec(), &[], Vec::new());
}

fn page(screen: &Screen, id: &str, items: Vec<CommittedMessage>, older: bool, next: Option<&str>) {
    screen.shared.lock().unwrap().cache.history_page(
        id,
        Page {
            items,
            next_cursor: next.map(|c| PageCursor::new(c).unwrap()),
            snapshot_revision: Revision(1),
        },
        older,
    );
}

fn shows(screen: &Screen, label: &str) -> bool {
    screen.harness.query_by_label(label).is_some()
}

pub(super) fn commit(cache: &mut Cache, message: CommittedMessage) {
    assert!(cache.event(EventEnvelope {
        subscription_id: SubscriptionId::new("sub").unwrap(),
        cursor: EventCursor {
            sequence: Sequence(1),
            ..cache.cursor().unwrap()
        },
        caused_by_request_id: None,
        event: UiEvent::Conversation(ConversationEvent::MessageCommitted { message }),
    }));
}

#[test]
fn reconnect_and_resync_keep_the_old_transcript_until_the_first_page_arrives() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.shared.lock().unwrap().drafts.insert(
        "thr-1".into(),
        crate::core_client::Draft {
            text: "keep this unsent draft".into(),
            revision: 1,
            ..Default::default()
        },
    );
    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", OLD_REPLY)],
        false,
        None,
    );
    screen.settle();
    let mut visible_reply = OLD_REPLY;
    for _ in 0..2 {
        screen.shared.lock().unwrap().connected = false;
        new_session(&screen); // Both reconnect and in-session resync replace the cut.
        {
            let shared = screen.shared.lock().unwrap();
            assert!(
                shared.cache.history.is_empty(),
                "no old rows in the fresh cut"
            );
        }
        let asked = screen.settle();
        assert_eq!(first_pages(&asked, "thr-1"), 1);
        assert!(
            shows(&screen, visible_reply),
            "the last displayed cut still shows"
        );
        assert_eq!(first_pages(&screen.settle(), "thr-1"), 0);
        screen.shared.lock().unwrap().cache.history_page(
            "thr-1",
            Page {
                items: vec![message(
                    1,
                    "assistant",
                    "Recovered conversation from the core",
                )],
                next_cursor: None,
                snapshot_revision: Revision(1),
            },
            false,
        );
        screen.settle();
        if visible_reply == OLD_REPLY {
            assert!(!shows(&screen, OLD_REPLY));
        }
        visible_reply = "Recovered conversation from the core";
        screen.harness.get_by_label(visible_reply);
        assert_eq!(
            screen.harness.state().selected.as_ref().unwrap().as_str(),
            "thr-1"
        );
        assert_eq!(
            screen.shared.lock().unwrap().drafts["thr-1"].text,
            "keep this unsent draft"
        );
    }
}

/// What the person sees in one frame of the selected thread: the row of the previous cut,
/// the row the new page brings with it, and the commit that came with the snapshot.
fn frame_view(screen: &mut Screen, asked: &mut usize) -> [bool; 3] {
    screen.harness.run_steps(1);
    while let Ok(action) = screen.actions.try_recv() {
        if matches!(&action, Action::History(thread, None, false) if thread.as_str() == "thr-1") {
            *asked += 1;
        }
    }
    [
        shows(screen, OLD_REPLY),
        shows(screen, EARLIER_REPLY),
        shows(screen, NEW_COMMIT),
    ]
}

const EARLIER_REPLY: &str = "Earlier reply read with the first page";
const NEW_COMMIT: &str = "New committed reply";

/// What the person saw, frame by frame, from a new cut that carries a commit before the
/// first page of the thread's history to the page itself.
struct Episode {
    asked: usize,
    /// Frames that showed the new commit without the rows before it, or the reverse.
    incomplete_frames: usize,
    switches: usize,
    views: Vec<[bool; 3]>,
    before_page: usize,
}

fn commit_with_snapshot_episode() -> Episode {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", OLD_REPLY)],
        false,
        None,
    );
    screen.settle();
    assert!(shows(&screen, OLD_REPLY));

    let shown_before = [
        shows(&screen, OLD_REPLY),
        shows(&screen, EARLIER_REPLY),
        shows(&screen, NEW_COMMIT),
    ];
    replace_with_snapshot(&screen, |cache| {
        commit(cache, message(3, "assistant", NEW_COMMIT));
    });
    let mut asked = 0;
    let mut views = Vec::new();
    // Frames while the first page is on its way: the new commit is in the new cut, the
    // rows before it are not, and the person must not see that.
    for _ in 0..6 {
        views.push(frame_view(&mut screen, &mut asked));
    }
    let before_page = views.len();
    page(
        &screen,
        "thr-1",
        vec![
            message(1, "assistant", EARLIER_REPLY),
            message(3, "assistant", NEW_COMMIT),
        ],
        false,
        None,
    );
    for _ in 0..4 {
        views.push(frame_view(&mut screen, &mut asked));
    }
    Episode {
        asked,
        incomplete_frames: views.iter().filter(|view| view[2] != view[1]).count(),
        switches: std::iter::once(&shown_before)
            .chain(&views)
            .collect::<Vec<_>>()
            .windows(2)
            .filter(|pair| pair[0] != pair[1])
            .count(),
        views,
        before_page,
    }
}

#[test]
fn a_commit_delivered_with_the_snapshot_is_not_shown_alone_before_the_first_page() {
    let episode = commit_with_snapshot_episode();
    let views = &episode.views;
    assert_eq!(episode.asked, 1, "the first page is read at once, and once");
    assert!(
        views[..episode.before_page]
            .iter()
            .all(|view| *view == [true, false, false]),
        "the previous cut stays until the page arrives: {views:?}"
    );
    assert_eq!(
        episode.incomplete_frames, 0,
        "an incomplete transcript was shown: {views:?}"
    );
    assert!(
        views[episode.before_page + 1..]
            .iter()
            .all(|view| *view == [false, true, true])
    );
    assert_eq!(
        episode.switches, 1,
        "one switch from the old cut to the new: {views:?}"
    );
}

#[test]
#[ignore = "measurement: prints counts over 20 episodes"]
fn measure_incomplete_transcripts_over_20_episodes() {
    let episodes: Vec<_> = (0..20).map(|_| commit_with_snapshot_episode()).collect();
    println!(
        "MEASURE display: episodes=20 episodes_with_incomplete_frame={} incomplete_frames={} visible_cut_changes_per_episode(min..max)={}..{} first_page_reads(min..max)={}..{}",
        episodes.iter().filter(|e| e.incomplete_frames > 0).count(),
        episodes.iter().map(|e| e.incomplete_frames).sum::<usize>(),
        episodes.iter().map(|e| e.switches).min().unwrap(),
        episodes.iter().map(|e| e.switches).max().unwrap(),
        episodes.iter().map(|e| e.asked).min().unwrap(),
        episodes.iter().map(|e| e.asked).max().unwrap(),
    );
}
#[test]
fn whitespace_only_commits_do_not_replace_held_rows_while_more_history_can_arrive() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", OLD_REPLY)],
        false,
        None,
    );
    screen.settle();
    new_session(&screen);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    assert!(shows(&screen, OLD_REPLY));

    let blank = message(2, "assistant", WHITESPACE_CODE);
    commit(&mut screen.shared.lock().unwrap().cache, blank.clone());
    screen.settle();
    assert!(
        shows(&screen, OLD_REPLY),
        "a blank event has no visible reply"
    );

    page(&screen, "thr-1", vec![blank], false, Some("more"));
    let actions = screen.settle();
    assert!(shows(&screen, OLD_REPLY), "the newest page is still blank");
    assert_eq!(
        actions
            .iter()
            .filter(
                |action| matches!(action, Action::History(t, None, true) if t.as_str() == "thr-1")
            )
            .count(),
        1
    );
    page(
        &screen,
        "thr-1",
        vec![message(
            1,
            "assistant",
            "Visible reply from an earlier page",
        )],
        true,
        None,
    );
    screen.settle();
    assert!(shows(&screen, "Visible reply from an earlier page"));
    assert!(!shows(&screen, OLD_REPLY));
}

#[test]
fn whitespace_code_block_in_the_old_cut_stays_visible_and_read_only() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", WHITESPACE_CODE)],
        false,
        None,
    );
    screen.settle();
    assert!(
        !screen
            .harness
            .get_by_label(CODE_COPY)
            .accesskit_node()
            .is_disabled()
    );

    new_session(&screen);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    assert!(
        shows(&screen, CODE_COPY),
        "the old code block must not disappear"
    );
    assert!(
        screen
            .harness
            .get_by_label(CODE_COPY)
            .accesskit_node()
            .is_disabled()
    );

    page(&screen, "thr-1", vec![], false, None);
    screen.settle();
    assert!(!shows(&screen, CODE_COPY));
}

#[test]
fn consecutive_resyncs_hold_the_cut_showing_a_code_block_when_the_earlier_cut_was_empty() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    page(&screen, "thr-1", vec![], false, None);
    screen.settle();
    new_session(&screen);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    assert!(!shows(&screen, CODE_COPY));

    commit(
        &mut screen.shared.lock().unwrap().cache,
        message(1, "assistant", WHITESPACE_CODE),
    );
    screen.settle();
    assert!(
        !screen
            .harness
            .get_by_label(CODE_COPY)
            .accesskit_node()
            .is_disabled()
    );

    new_session(&screen);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    assert!(
        shows(&screen, CODE_COPY),
        "the intermediate cut was showing a code block"
    );
    assert!(
        screen
            .harness
            .get_by_label(CODE_COPY)
            .accesskit_node()
            .is_disabled()
    );
}

#[test]
fn a_reply_being_composed_stays_in_the_held_view_and_is_not_carried_into_the_new_cut() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", OLD_REPLY)],
        false,
        None,
    );
    screen.shared.lock().unwrap().cache.composing.replace(
        ThreadId::new("thr-1").unwrap(),
        RunId::new("run-1").unwrap(),
        Some(reply_preview("half a reply")),
    );
    screen.settle();
    assert!(shows(&screen, "Composing…"));

    new_session(&screen);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    assert!(shows(&screen, OLD_REPLY));
    assert!(
        shows(&screen, "Composing…"),
        "the preview the person was reading stays with the rows it belongs to"
    );

    page(
        &screen,
        "thr-1",
        vec![message(
            1,
            "assistant",
            "Recovered conversation from the core",
        )],
        false,
        None,
    );
    screen.settle();
    assert!(shows(&screen, "Recovered conversation from the core"));
    assert!(
        !shows(&screen, "Composing…"),
        "nothing of the old cut is carried over"
    );
    assert!(!shows(&screen, OLD_REPLY));
}

#[test]
fn a_reply_being_composed_alone_holds_the_transcript_during_refresh() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    page(&screen, "thr-1", vec![], false, None);
    screen.shared.lock().unwrap().cache.composing.replace(
        ThreadId::new("thr-1").unwrap(),
        RunId::new("run-1").unwrap(),
        Some(reply_preview("half a reply")),
    );
    screen.settle();
    assert!(shows(&screen, "Composing…"));

    new_session(&screen);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    assert!(
        shows(&screen, "Composing…"),
        "with no row yet, the preview is what is held until the first page is in"
    );

    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", "Reply after the preview")],
        false,
        None,
    );
    screen.settle();
    assert!(shows(&screen, "Reply after the preview"));
    assert!(
        !shows(&screen, "Composing…"),
        "nothing of the old cut is carried over"
    );
}
#[test]
fn a_running_tool_card_alone_holds_the_transcript_during_refresh() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    page(&screen, "thr-1", vec![], false, None);
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .live_tools
        .start(view(json!({
            "thread": "thr-1", "run": "run-1", "call_id": "running",
            "tool_name": "shell", "input_summary": "Call without a committed row", "elapsed_ms": 0,
        })));
    screen.settle();
    assert!(shows(&screen, "Call without a committed row"));
    new_session(&screen);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    assert!(shows(&screen, "Call without a committed row"));

    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", "Reply after the call")],
        false,
        None,
    );
    screen.settle();
    assert!(shows(&screen, "Reply after the call"));
    assert!(!shows(&screen, "Call without a committed row"));
}

#[test]
fn old_rows_survive_a_subagent_only_page_and_another_resync_until_a_root_row_arrives() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", OLD_REPLY)],
        false,
        None,
    );
    screen.settle();
    let subagent: RunSummary = view(json!({
        "id": "subagent", "thread": "thr-1", "parent_run": "run-1", "role": "worker",
        "phase": "done", "revision": "3"
    }));
    let mut subagent_reply = message(3, "assistant", "Only in the run tab");
    subagent_reply.run = subagent.id.clone();
    replace_with_snapshot(&screen, |cache| {
        cache.runs.insert("subagent".into(), subagent);
    });
    for cut in 0..2 {
        assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
        page(
            &screen,
            "thr-1",
            vec![subagent_reply.clone()],
            false,
            Some("more"),
        );
        let asked = screen.settle();
        assert!(
            shows(&screen, OLD_REPLY),
            "cut {cut}, first page contained only a subagent"
        );
        assert!(!shows(&screen, "Only in the run tab"));
        assert_eq!(
            asked
                .iter()
                .filter(|a| matches!(a, Action::History(t, None, true) if t.as_str() == "thr-1"))
                .count(),
            1
        );
        assert!(
            !screen
                .settle()
                .iter()
                .any(|a| matches!(a, Action::History(..)))
        );
        if cut == 0 {
            // The latest visible cut is still the original one, not the first replacement.
            new_session(&screen);
        }
    }
    page(
        &screen,
        "thr-1",
        vec![message(0, "assistant", "Older root reply in new cut")],
        true,
        None,
    );
    screen.settle();
    assert!(!shows(&screen, OLD_REPLY));
    assert!(shows(&screen, "Older root reply in new cut"));
}

#[test]
fn switching_selection_during_reads_uses_the_old_rows_of_the_current_thread() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let visits = [
        ("thr-1", "Fix login redirect"),
        ("thr-2", "Refactor storage writer"),
        ("thr-6", "Rebuild the search index"),
        ("thr-7", "Migrate the lane table"),
    ];
    for (id, title) in visits {
        let mut row = message(1, "assistant", &format!("Old reply: {title}"));
        row.thread = ThreadId::new(id).unwrap();
        page(&screen, id, vec![row], false, None);
    }
    screen.settle();
    new_session(&screen);
    for (index, (id, title)) in visits.into_iter().enumerate() {
        if index != 0 {
            screen.harness.get_by_label(title).click();
        }
        assert_eq!(first_pages(&screen.settle(), id), 1, "first read for {id}");
        screen.harness.run_steps(2);
        assert!(shows(&screen, &format!("Old reply: {title}")), "{id}");
    }
    // A late answer for the original selection must not end the current hold.
    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", "Reply to the original read")],
        false,
        None,
    );
    screen.settle();
    assert!(shows(&screen, "Old reply: Migrate the lane table"));
    assert!(!shows(&screen, "Reply to the original read"));
    let mut row = message(1, "assistant", "Reply for the current selection");
    row.thread = ThreadId::new("thr-7").unwrap();
    page(&screen, "thr-7", vec![row], false, None);
    screen.settle();
    assert!(!shows(&screen, "Old reply: Migrate the lane table"));
    assert!(shows(&screen, "Reply for the current selection"));
}

#[test]
fn consecutive_resyncs_hold_the_new_selection_as_soon_as_its_page_arrives() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", OLD_REPLY)],
        false,
        None,
    );
    screen.settle();
    new_session(&screen);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    assert!(shows(&screen, OLD_REPLY));

    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    assert_eq!(first_pages(&screen.settle(), "thr-2"), 1);
    screen.harness.run_steps(2);
    assert!(!shows(&screen, OLD_REPLY));
    let mut row = message(1, "assistant", "Reply received by the intermediate cut");
    row.thread = ThreadId::new("thr-2").unwrap();
    page(&screen, "thr-2", vec![row], false, None);
    // The actor can replace a cut again before the view observes its latest page.
    new_session(&screen);
    assert_eq!(first_pages(&screen.settle(), "thr-2"), 1);
    assert!(shows(&screen, "Reply received by the intermediate cut"));

    let mut row = message(1, "assistant", "Reply received by the latest cut");
    row.thread = ThreadId::new("thr-2").unwrap();
    page(&screen, "thr-2", vec![row], false, None);
    screen.settle();
    assert!(shows(&screen, "Reply received by the latest cut"));
    assert!(!shows(&screen, "Reply received by the intermediate cut"));
}

#[test]
fn returning_to_the_held_thread_after_a_second_resync_keeps_its_old_rows_read_only() {
    use workbench_protocol::{
        ids::BodyId,
        views::{BodyRef, MessageContent},
        wire::ByteOffset,
    };
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let body = BodyId::new("unread").unwrap();
    let mut unloaded = message(2, "assistant", "");
    unloaded.content = MessageContent::Body(BodyRef {
        body_id: body.clone(),
        total_bytes: ByteOffset(20480),
    });
    let body_reads = |actions: &[Action]| {
        actions
            .iter()
            .filter(|a| matches!(a, Action::Body(id) if id == &body))
            .count()
    };
    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", OLD_REPLY), unloaded],
        false,
        None,
    );
    assert_eq!(body_reads(&screen.settle()), 1);

    // First resync: the old cut still shows thr-1 while its new page is unread.
    new_session(&screen);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    assert!(shows(&screen, OLD_REPLY));

    // thr-2 has no rows in that cut; a second resync arrives before its page does.
    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    assert_eq!(first_pages(&screen.settle(), "thr-2"), 1);
    screen.harness.run_steps(2);
    assert!(!shows(&screen, OLD_REPLY), "thr-2 must not show thr-1 rows");
    new_session(&screen);
    assert_eq!(first_pages(&screen.settle(), "thr-2"), 1);
    assert!(!shows(&screen, OLD_REPLY), "thr-2 must not show thr-1 rows");

    // Back on thr-1 before its newest page: the rows from the first cut remain.
    screen.harness.get_by_label("Fix login redirect").click();
    let asked = screen.settle();
    assert_eq!(first_pages(&asked, "thr-1"), 1);
    assert_eq!(body_reads(&asked), 0, "held rows are read-only");
    screen.harness.run_steps(2);
    assert!(shows(&screen, OLD_REPLY));
    assert_eq!(body_reads(&screen.settle()), 0, "held rows are read-only");

    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", "Reply from the latest cut")],
        false,
        None,
    );
    screen.settle();
    assert!(!shows(&screen, OLD_REPLY));
    assert!(shows(&screen, "Reply from the latest cut"));
}

#[test]
fn exhaustive_empty_history_replaces_the_old_transcript() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", OLD_REPLY)],
        false,
        None,
    );
    screen.settle();
    replace_with_snapshot(&screen, |snapshot| {
        snapshot.approvals.clear();
        snapshot.questions.clear();
    });
    screen.settle();
    assert!(shows(&screen, OLD_REPLY));
    page(&screen, "thr-1", vec![], false, Some("still-reading"));
    assert!(
        screen
            .settle()
            .iter()
            .any(|a| matches!(a, Action::History(_, None, true)))
    );
    assert!(shows(&screen, OLD_REPLY));
    page(&screen, "thr-1", vec![], true, None);
    screen.settle();
    assert!(!shows(&screen, OLD_REPLY));
    assert!(shows(&screen, "Start the conversation"));
}

#[test]
fn failed_older_history_replaces_the_old_transcript_without_automatically_retrying() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", OLD_REPLY)],
        false,
        None,
    );
    screen.settle();
    new_session(&screen);
    screen.settle();
    page(&screen, "thr-1", vec![], false, Some("more"));
    assert!(
        screen.settle().iter().any(
            |a| matches!(a, Action::History(thread, None, true) if thread.as_str() == "thr-1")
        )
    );
    assert!(shows(&screen, OLD_REPLY));
    screen.shared.lock().unwrap().cache.older_failed("thr-1");
    assert!(
        !screen
            .settle()
            .iter()
            .any(|a| matches!(a, Action::History(..)))
    );
    assert!(!shows(&screen, OLD_REPLY));
    assert!(shows(&screen, "Could not read earlier messages"));
}

#[test]
fn held_rows_cannot_request_bodies_but_the_new_question_can_be_answered() {
    use workbench_protocol::{
        commands::Command,
        ids::BodyId,
        namespaces::QuestionsCommand,
        views::{BodyRef, MessageContent},
        wire::ByteOffset,
    };
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let body = BodyId::new("unread").unwrap();
    let mut unloaded = message(2, "assistant", "");
    unloaded.content = MessageContent::Body(BodyRef {
        body_id: body.clone(),
        total_bytes: ByteOffset(20480),
    });
    let body_reads = |actions: &[Action]| {
        actions
            .iter()
            .filter(|a| matches!(a, Action::Body(id) if id == &body))
            .count()
    };
    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", OLD_REPLY), unloaded.clone()],
        false,
        None,
    );
    assert_eq!(body_reads(&screen.settle()), 1);
    replace_with_snapshot(&screen, |cache| {
        let question = cache.questions.get_mut("q-1").unwrap();
        question.body = "New question for the user".into();
        question.routing_revision = Revision(9);
        cache.approvals.clear();
    });
    assert_eq!(body_reads(&screen.settle()), 0);
    assert!(shows(&screen, OLD_REPLY));
    assert!(shows(&screen, "New question for the user"));
    assert!(!shows(
        &screen,
        "Should an invalid `next` fall back to /home or to /?"
    ));
    screen.harness.get_by_label("/home").click();
    screen.settle();
    // The question scrolls inside its card: Send may sit below what the card shows.
    screen.harness.get_by_label("Send answer").scroll_to_me();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Send answer").click();
    assert!(screen.settle().iter().any(|action| matches!(
        action,
        Action::Command {
            command: Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(answer)),
            ..
        } if answer.answers.len() == 1
            && answer.answers[0].question_revision == Revision(9)
            && answer.answers[0].answer == "/home"
    )));

    page(&screen, "thr-1", vec![unloaded], false, None);
    assert_eq!(body_reads(&screen.settle()), 1);
    assert!(!shows(&screen, OLD_REPLY));
}

#[test]
fn a_first_page_asked_for_while_offline_is_read_after_the_new_projection() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    let tx = screen.harness.state().actions.clone();
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.connected = false;
        crate::core_client::enqueue(
            &tx,
            &mut shared,
            Action::History(ThreadId::new("thr-1").unwrap(), None, false),
        );
    }
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 0);
    new_session(&screen);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 0);
}

#[test]
fn a_full_queue_does_not_lose_the_selected_first_page_read() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    new_session(&screen);
    let tx = screen.harness.state().actions.clone();
    while tx.try_send(Action::Reconnect).is_ok() {}
    screen.harness.run_steps(1); // The automatic first page meets the full queue.
    assert!(screen.shared.lock().unwrap().cache.want_history("thr-1"));
    while screen.actions.try_recv().is_ok() {}
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 0);
}

#[test]
fn a_failed_first_page_offers_retry_and_a_new_projection_retries_it_once() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    page(
        &screen,
        "thr-1",
        vec![message(1, "assistant", OLD_REPLY)],
        false,
        None,
    );
    screen.settle();
    new_session(&screen);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    assert!(shows(&screen, OLD_REPLY));
    screen.shared.lock().unwrap().cache.history_failed("thr-1");
    assert!(
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .history_read_failed("thr-1")
    );
    assert_eq!(
        first_pages(&screen.settle(), "thr-1"),
        0,
        "a failure is not a hot retry loop"
    );

    // The failure replaces the empty-conversation text, and Retry history is the
    // only way back besides a new projection.
    screen.harness.get_by_label("History unavailable");
    assert!(!shows(&screen, OLD_REPLY));
    assert!(
        screen
            .harness
            .query_by_label("Start the conversation")
            .is_none()
    );
    assert!(screen.harness.query_by_label("Refresh history").is_none());
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Retry history")
        .click();
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    screen.harness.run_steps(2);
    // The retry is out: it is still told from an empty conversation, and it cannot be
    // sent twice.
    {
        let shared = screen.shared.lock().unwrap();
        assert!(shared.cache.history_read_failed("thr-1"));
        assert!(shared.cache.history_loading("thr-1"));
    }
    screen.harness.get_by_label("History unavailable");
    assert!(
        screen
            .harness
            .query_by_label("Start the conversation")
            .is_none()
    );
    assert!(
        screen
            .harness
            .get_by_role_and_label(Role::Button, "Retry history")
            .accesskit_node()
            .is_disabled()
    );
    // Off while it reads, the button still says what it is when it is hovered.
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Retry history")
        .hover();
    screen.harness.run_steps(6);
    assert_eq!(
        screen
            .harness
            .query_all_by_role_and_label(Role::Label, "Retry history")
            .count(),
        1,
        "the tooltip of the disabled button"
    );
    screen.capture("history-unavailable");
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Retry history")
        .click();
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 0);

    // A retry that fails again can be tried once more.
    screen.shared.lock().unwrap().cache.history_failed("thr-1");
    screen.harness.run_steps(2);
    assert!(
        !screen
            .harness
            .get_by_role_and_label(Role::Button, "Retry history")
            .accesskit_node()
            .is_disabled()
    );
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Retry history")
        .click();
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);

    screen.shared.lock().unwrap().cache.history_page(
        "thr-1",
        Page {
            items: vec![message(
                1,
                "assistant",
                "History recovered after a failed read",
            )],
            next_cursor: None,
            snapshot_revision: Revision(1),
        },
        false,
    );
    screen.settle();
    screen
        .harness
        .get_by_label("History recovered after a failed read");
    assert!(
        screen
            .harness
            .query_by_role_and_label(Role::Button, "Retry history")
            .is_none()
    );
    {
        let shared = screen.shared.lock().unwrap();
        assert!(!shared.cache.history_read_failed("thr-1"));
        assert!(!shared.cache.history_loading("thr-1"));
    }

    screen.shared.lock().unwrap().cache.history_failed("thr-1");
    new_session(&screen);
    assert!(
        !screen
            .shared
            .lock()
            .unwrap()
            .cache
            .history_read_failed("thr-1")
    );
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 1);
    assert_eq!(first_pages(&screen.settle(), "thr-1"), 0);
}
