//! The messages of the Context view: the role filter and the body of one message read when its
//! row is opened. A body belongs to the list it was chosen from: the checkpoint reference travels
//! with the ask, and nothing of an earlier list is shown after the list is read again.
use super::*;
use workbench_protocol::errors::ErrorCode;
use workbench_protocol::namespaces::diagnostics::{
    BoundedText, ContextMessage, ContextMessageBody, GetContextMessage,
};

fn is_body(action: &FeatureAction) -> bool {
    matches!(
        query_of(action),
        Query::Diagnostics(DiagnosticsQuery::GetContextMessage(_))
    )
}

/// What the Context view asked of one message's body.
fn asked_body(screen: &mut Harness<'_, Screen>) -> Vec<FeatureAction> {
    asked(screen).into_iter().filter(is_body).collect()
}

/// What the Context view asked of the run's list, bodies and side reads left out.
fn asked_list(screen: &mut Harness<'_, Screen>) -> Vec<FeatureAction> {
    asked_context(screen)
        .into_iter()
        .filter(|action| !is_body(action))
        .collect()
}

fn body_of(action: &FeatureAction) -> &GetContextMessage {
    let Query::Diagnostics(DiagnosticsQuery::GetContextMessage(get)) = query_of(action) else {
        panic!("a message body was expected");
    };
    get
}

fn body(get: &GetContextMessage, role: ContextMessageRole, text: &str) -> ContextMessageBody {
    ContextMessageBody {
        snapshot_ref: get.snapshot_ref.clone(),
        index: get.index,
        role,
        text: BoundedText {
            text: text.into(),
            total_bytes: text.len() as u64,
            truncated: false,
        },
    }
}

fn body_reply(
    get: &GetContextMessage,
    state: OperationState,
    data: Option<ContextMessageBody>,
) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Diagnostics(
        DiagnosticsReply::ContextMessage(Box::new(ReadOutcome {
            operation: view(&get.operation_id, state),
            data,
        })),
    )))
}

fn ready_body(get: &GetContextMessage, role: ContextMessageRole, text: &str) -> FeatureReply {
    body_reply(get, OperationState::Ready, Some(body(get, role, text)))
}

/// The Context view of run-1 with the messages of its first page read.
fn opened(
    messages: Vec<ContextMessage>,
    next: Option<&str>,
) -> (Harness<'static, Screen>, GetRunContext) {
    let mut screen = answered(Some("t1"));
    add_run(&mut screen, "run-1", None, "orchestrator");
    screen
        .get_by_role_and_label(Role::Button, "Context")
        .click();
    let first = asked_context(&mut screen);
    let get = context_of(&first[0]).clone();
    answer(
        &mut screen,
        first[0].tag,
        context_reply(&get, messages, next),
    );
    (screen, get)
}

fn two_messages() -> Vec<ContextMessage> {
    vec![
        message(0, ContextMessageRole::User, "fix the build", 120),
        message(1, ContextMessageRole::Assistant, "looking at it", 40),
    ]
}

const FIRST: &str = "user · 120 · fix the build";
const SECOND: &str = "assistant · 40 · looking at it";

// Given: a list of two messages
// When: the first row is opened, answered Pending, settled by the area's event, then closed
// Then: the ask names the run, the list's checkpoint and the message; the text shows once it
//       is read, and closing the row drops it and asks nothing
#[test]
fn opening_a_row_asks_for_its_body_with_the_checkpoint_and_shows_the_text() {
    let (mut screen, context) = opened(two_messages(), None);
    assert!(
        asked_body(&mut screen).is_empty(),
        "nothing is read until a row is opened"
    );

    screen.get_by_label(FIRST).click();
    let asks = asked_body(&mut screen);
    assert_eq!(asks.len(), 1);
    let get = body_of(&asks[0]).clone();
    assert_eq!(get.run, context.run);
    assert_eq!(get.snapshot_ref, SNAPSHOT_REF);
    assert_eq!(get.index, 0);
    screen.get_by_label("Reading the message…");

    answer(
        &mut screen,
        asks[0].tag,
        body_reply(&get, OperationState::Pending, None),
    );
    screen.state_mut().feature.event(&UiEvent::Diagnostics(
        DiagnosticsEvent::DiagnosticsOperationChanged {
            view: view(&get.operation_id, OperationState::Ready),
        },
    ));
    let again = asked_body(&mut screen);
    assert_eq!(again.len(), 1, "a settled operation is asked again, once");
    assert_eq!(body_of(&again[0]), &get);
    answer(
        &mut screen,
        again[0].tag,
        ready_body(
            &get,
            ContextMessageRole::User,
            "fix the build\nand run the tests",
        ),
    );
    screen.get_by_label("Message 0");
    screen.get_by_label("31 bytes");
    screen.get_by_label("fix the build\nand run the tests");
    assert!(
        screen.query_by_label("Reading the message…").is_none(),
        "the read is over"
    );
    assert!(
        asked_body(&mut screen).is_empty(),
        "a body that was read is not asked again"
    );
    assert_english(&screen);

    screen.get_by_label(FIRST).click();
    steps(&mut screen);
    assert!(
        screen
            .query_by_label("fix the build\nand run the tests")
            .is_none()
    );
    assert!(asked_body(&mut screen).is_empty());
}

// Given: a body longer than the reply bound
// When: it is read / Then: the text is the cut one and the screen says how much of how many bytes
#[test]
fn a_body_the_core_cut_says_how_much_of_it_is_shown() {
    let (mut screen, _) = opened(two_messages(), None);
    screen.get_by_label(SECOND).click();
    let asks = asked_body(&mut screen);
    let get = body_of(&asks[0]).clone();
    let mut cut = body(&get, ContextMessageRole::Assistant, "あいうえお");
    cut.text.total_bytes = 90_000;
    cut.text.truncated = true;
    answer(
        &mut screen,
        asks[0].tag,
        body_reply(&get, OperationState::Ready, Some(cut)),
    );
    screen.get_by_label("あいうえお");
    screen.get_by_label("Showing the first 15 of 90000 bytes.");
    screen.get_by_label("90000 bytes");
}

// Given: a body read for another message or another checkpoint than the one asked
// When: the core answers it / Then: it is not shown as the row's text
#[test]
fn an_answer_for_another_message_or_checkpoint_is_never_shown() {
    let other = "f".repeat(64);
    for (index, snapshot) in [(1, SNAPSHOT_REF), (0, other.as_str())] {
        let (mut screen, _) = opened(two_messages(), None);
        screen.get_by_label(FIRST).click();
        let asks = asked_body(&mut screen);
        let get = body_of(&asks[0]).clone();
        let mut wrong = body(&get, ContextMessageRole::User, "somebody else's text");
        wrong.index = index;
        wrong.snapshot_ref = snapshot.into();
        answer(
            &mut screen,
            asks[0].tag,
            body_reply(&get, OperationState::Ready, Some(wrong)),
        );
        assert!(screen.query_by_label("somebody else's text").is_none());
        screen.get_by_label("The core answered another message than the one asked for.");
        screen.get_by_role_and_label(Role::Button, "Retry");
    }
}

/// What was asked of the run's saved context. The reads of its size and of its chart that go with
/// it are refused, so that none of them stays under way.
fn asked_alone(screen: &mut Harness<'_, Screen>) -> Vec<FeatureAction> {
    let (sides, asks): (Vec<_>, Vec<_>) = asked(screen)
        .into_iter()
        .partition(|action| is_trend(action) || is_measure(action));
    for side in sides {
        let refusal = FeatureReply::Query(Err(FeatureError::new("not read here")));
        answer(screen, side.tag, refusal);
    }
    asks
}

/// The Context view of run-1 with its two messages read, nothing under way and a clock that
/// stands still.
fn settled() -> Harness<'static, Screen> {
    let mut screen = answered(Some("t1"));
    add_run(&mut screen, "run-1", None, "orchestrator");
    pass(&mut screen, Duration::ZERO);
    screen
        .get_by_role_and_label(Role::Button, "Context")
        .click();
    let asks = asked_alone(&mut screen);
    let get = context_of(&asks[0]).clone();
    answer(
        &mut screen,
        asks[0].tag,
        context_reply(&get, two_messages(), None),
    );
    screen
}

fn conflict(get: &GetContextMessage) -> FeatureReply {
    let code = ErrorCode::Conflict;
    body_reply(get, OperationState::Failed { code }, None)
}

const NEWER: &str = "user · 9 · and the tests";

fn three_messages() -> Vec<ContextMessage> {
    let mut messages = two_messages();
    messages.push(message(2, ContextMessageRole::User, "and the tests", 9));
    messages
}

// Given: the Context view of a run that is read
// When: the run records requests again and again, and another run does too
// Then: its context is read again from the first page once the gap is over, one read at a time;
//       the old list stays until the answer replaces it
#[test]
fn the_context_follows_its_run_in_place_once_per_gap() {
    let mut screen = settled();
    recorded(&mut screen, "run-2");
    pass(&mut screen, LIVE_REASK_GAP);
    assert!(asked_alone(&mut screen).is_empty(), "another run's request");

    recorded(&mut screen, "run-1");
    recorded(&mut screen, "run-1");
    let reread = asked_alone(&mut screen);
    assert_eq!(reread.len(), 1);
    let get = context_of(&reread[0]).clone();
    assert!(get.page.cursor.is_none());
    screen.get_by_label(FIRST);

    recorded(&mut screen, "run-1");
    pass(&mut screen, LIVE_REASK_GAP);
    assert!(asked_alone(&mut screen).is_empty(), "one is under way");
    answer(
        &mut screen,
        reread[0].tag,
        context_reply(&get, three_messages(), None),
    );
    screen.get_by_label(NEWER);
    assert_eq!(
        asked_alone(&mut screen).len(),
        1,
        "what was recorded meanwhile is read as well"
    );
    recorded(&mut screen, "run-1");
    assert!(asked_alone(&mut screen).is_empty());
}

// Given: a message that is open and read while its run goes on
// Then: the list waits and says so, and is read again once the message is closed
#[test]
fn a_list_with_an_open_message_waits_until_it_is_closed() {
    let mut screen = settled();
    screen.get_by_label(FIRST).click();
    let ask = asked_alone(&mut screen).remove(0);
    let get = body_of(&ask).clone();
    answer(
        &mut screen,
        ask.tag,
        ready_body(&get, ContextMessageRole::User, "the text"),
    );
    recorded(&mut screen, "run-1");
    pass(&mut screen, LIVE_REASK_GAP);
    assert!(asked_alone(&mut screen).is_empty());
    screen.get_by_label("the text");
    screen.get_by_label(context::HELD_BACK);

    pass(&mut screen, LIVE_REASK_GAP);
    screen.get_by_label(FIRST).click();
    let asks = asked_alone(&mut screen);
    assert_eq!(asks.len(), 1);
    assert!(!is_body(&asks[0]));
}

// Given: a message asked after the run saved another checkpoint
// When: the core answers it as a conflict / Then: the context is read again by itself, the
//       message is asked for once more under the new list, and a second conflict is told with a
//       Retry instead of being chased
#[test]
fn a_changed_checkpoint_has_the_context_read_again_once() {
    let mut screen = settled();
    screen.get_by_label(SECOND).click();
    let ask = asked_alone(&mut screen).remove(0);
    let get = body_of(&ask).clone();
    answer(&mut screen, ask.tag, conflict(&get));
    screen.get_by_label(context_body::FOLLOWING);
    let reread = asked_alone(&mut screen);
    assert_eq!(reread.len(), 1);
    let fresh = context_of(&reread[0]).clone();
    answer(
        &mut screen,
        reread[0].tag,
        context_reply(&fresh, three_messages(), None),
    );
    screen.get_by_label(NEWER);

    let again = asked_alone(&mut screen);
    assert_eq!(again.len(), 1);
    let second = body_of(&again[0]).clone();
    assert_eq!(second.index, get.index);
    assert_ne!(second.operation_id, get.operation_id);
    answer(&mut screen, again[0].tag, conflict(&second));
    assert!(asked_alone(&mut screen).is_empty());
    screen.get_by_label(context_body::CHANGED);
    // The refused chart has a Retry of its own, above the messages.
    screen
        .get_all_by_role_and_label(Role::Button, "Retry")
        .last()
        .expect("the row has a Retry")
        .click();
    let retried = asked_alone(&mut screen);
    assert_eq!(retried.len(), 1);
    assert!(is_body(&retried[0]));
}

// Given: two open messages, the second of which has the context read again
// When: the new list no longer has the first as it was, and its old answer then arrives
// Then: the first is closed and its answer dropped
#[test]
fn an_answer_that_arrives_after_the_list_was_read_again_is_not_applied() {
    let mut screen = settled();
    screen.get_by_label(FIRST).click();
    let old = asked_alone(&mut screen).remove(0);
    let old_get = body_of(&old).clone();
    screen.get_by_label(SECOND).click();
    let ask = asked_alone(&mut screen).remove(0);
    let get = body_of(&ask).clone();
    answer(&mut screen, ask.tag, conflict(&get));
    let reread = asked_alone(&mut screen).remove(0);
    let fresh = context_of(&reread).clone();
    let mut messages = two_messages();
    messages[0] = message(0, ContextMessageRole::User, "a summary", 30);
    answer(
        &mut screen,
        reread.tag,
        context_reply(&fresh, messages, None),
    );
    answer(
        &mut screen,
        old.tag,
        ready_body(&old_get, ContextMessageRole::User, "text of the old list"),
    );
    assert!(screen.query_by_label("text of the old list").is_none());
    screen.get_by_label("user · 30 · a summary");
    let again = asked_alone(&mut screen);
    assert_eq!(again.len(), 1);
    assert_eq!(body_of(&again[0]).index, 1, "only the second is still open");
}

// Given: a body that is being read for a run of the selected thread
// When: another thread is selected / Then: the old text is gone and its late answer is dropped
#[test]
fn a_body_of_a_thread_that_is_no_longer_selected_is_not_shown() {
    let (mut screen, _) = opened(two_messages(), None);
    screen.get_by_label(FIRST).click();
    let asks = asked_body(&mut screen);
    let get = body_of(&asks[0]).clone();

    {
        let state = screen.state_mut();
        state.selection.thread = Some(ThreadId::new("t2").unwrap());
        let view = FeatureView {
            reads_held: false,
            connected: true,
            capabilities: &[Capability::Queries],
            cache: &state.cache,
            selection: &state.selection,
        };
        let mut ctx = FeatureContext {
            data: &mut super::super::super::data::DataInbox::default(),
            feature: FeatureId::Diagnostics,
            view,
            frame: &mut state.frame,
        };
        state.feature.selection_changed(&mut ctx);
    }
    steps(&mut screen);
    answer(
        &mut screen,
        asks[0].tag,
        ready_body(&get, ContextMessageRole::User, "text of the old thread"),
    );
    assert!(screen.query_by_label("text of the old thread").is_none());
    assert!(screen.query_by_label(FIRST).is_none());
}

// Given: a list of two pages where the first holds no system message
// When: System is chosen / Then: the next page is read by itself, the message of it is listed,
//       and the others are not; a role with no message at all says so once everything was read
#[test]
fn the_role_filter_follows_the_pages_and_says_when_nothing_matches() {
    let (mut screen, context) = opened(two_messages(), Some("next"));
    screen.get_by_label(FIRST);
    screen.get_by_label(SECOND);

    screen.get_by_role_and_label(Role::Button, "System").click();
    steps(&mut screen);
    assert!(screen.query_by_label(FIRST).is_none());
    assert!(screen.query_by_label(SECOND).is_none());
    let more = asked_list(&mut screen);
    assert_eq!(more.len(), 1, "an empty filtered list reads the next page");
    assert_eq!(
        context_of(&more[0])
            .page
            .cursor
            .as_ref()
            .map(PageCursor::as_str),
        Some("next")
    );
    answer(
        &mut screen,
        more[0].tag,
        context_reply(
            &context,
            vec![message(
                2,
                ContextMessageRole::System,
                "you are a worker",
                900,
            )],
            None,
        ),
    );
    screen.get_by_label("system · 900 · you are a worker");
    screen.get_by_label("1 system message among the 3 read so far");
    assert!(screen.query_by_label(FIRST).is_none());

    screen
        .get_by_role_and_label(Role::Button, "Tool result")
        .click();
    steps(&mut screen);
    screen.get_by_label("No tool result message in this run's saved context.");
    screen.get_by_label("0 tool result messages among the 3 read so far");
    assert!(
        asked_list(&mut screen).is_empty(),
        "everything was read: nothing more is asked"
    );

    screen.get_by_role_and_label(Role::Button, "All").click();
    steps(&mut screen);
    screen.get_by_label(FIRST);
    screen.get_by_label(SECOND);
    screen.get_by_label("system · 900 · you are a worker");
    assert_english(&screen);
}

// Given: nine opened rows
// Then: the first is closed when the ninth is opened, so at most eight bodies are held
#[test]
fn at_most_eight_bodies_are_held_and_the_oldest_is_closed_first() {
    let mut bodies = context_body::Bodies::default();
    for index in 0..=8 {
        bodies.toggle(index);
    }
    assert!(!bodies.is_open(0), "the oldest was closed");
    assert!((1..=8).all(|index| bodies.is_open(index)));
    let run = RunId::new("run-1").unwrap();
    let asks = bodies.due(&run, SNAPSHOT_REF);
    assert_eq!(asks.len(), context_body::MAX_OPEN);
    assert!(
        bodies.due(&run, SNAPSHOT_REF).is_empty(),
        "each is asked once"
    );
    bodies.reset();
    assert!((0..=8).all(|index| !bodies.is_open(index)));
}

// Given: a row that failed to read / When: Retry is pressed
// Then: it is asked again as a new operation, and only then
#[test]
fn a_failed_body_is_read_again_only_on_retry() {
    let (mut screen, _) = opened(two_messages(), None);
    screen.get_by_label(FIRST).click();
    let asks = asked_body(&mut screen);
    let get = body_of(&asks[0]).clone();
    answer(
        &mut screen,
        asks[0].tag,
        body_reply(
            &get,
            OperationState::Failed {
                code: ErrorCode::StorageUnavailable,
            },
            None,
        ),
    );
    screen.get_by_label("The run's saved context could not be read.");
    assert!(
        asked_body(&mut screen).is_empty(),
        "a failure is not asked again by drawing"
    );

    screen.get_by_role_and_label(Role::Button, "Retry").click();
    let retry = asked_body(&mut screen);
    assert_eq!(retry.len(), 1);
    assert_ne!(body_of(&retry[0]).operation_id, get.operation_id);
    assert_eq!(body_of(&retry[0]).index, get.index);
    assert_eq!(body_of(&retry[0]).snapshot_ref, get.snapshot_ref);
}

/// A press of the primary button at `pos`, in two frames as a real click is.
fn press_at(screen: &mut Harness<'_, Screen>, pos: egui::Pos2) {
    screen.hover_at(pos);
    screen.step();
    for pressed in [true, false] {
        screen.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
        screen.step();
    }
}

// Given: a row whose caret is left of its label
// When: the caret is pressed, and pressed again / Then: the body opens and closes as with the label
#[test]
fn pressing_the_caret_of_a_row_opens_and_closes_its_body() {
    let (mut screen, _) = opened(two_messages(), None);
    let label = screen.get_by_label(FIRST).rect();
    let caret = egui::pos2(label.left() - 12.0, label.center().y);

    press_at(&mut screen, caret);
    let asks = asked_body(&mut screen);
    assert_eq!(asks.len(), 1, "the caret opens the row");
    let get = body_of(&asks[0]).clone();
    answer(
        &mut screen,
        asks[0].tag,
        ready_body(&get, ContextMessageRole::User, "fix the build"),
    );
    screen.get_by_label("Message 0");

    press_at(&mut screen, caret);
    steps(&mut screen);
    assert!(
        screen.query_by_label("Message 0").is_none(),
        "the caret closes the row"
    );
    assert!(asked_body(&mut screen).is_empty());
}

// Given: a row that was opened, closed and opened again while its first ask was in flight
// When: the answer and the refusal of the first ask arrive / Then: neither is applied to the second
#[test]
fn a_late_answer_of_an_earlier_opening_is_not_applied_to_the_row_opened_again() {
    let (mut screen, _) = opened(two_messages(), None);
    screen.get_by_label(FIRST).click();
    let first = asked_body(&mut screen);
    let early = body_of(&first[0]).clone();
    screen.get_by_label(FIRST).click();
    steps(&mut screen);
    screen.get_by_label(FIRST).click();
    let second = asked_body(&mut screen);
    assert_eq!(second.len(), 1);
    assert_ne!(body_of(&second[0]).operation_id, early.operation_id);

    answer(
        &mut screen,
        first[0].tag,
        FeatureReply::Query(Err(FeatureError::new("the first ask was lost"))),
    );
    answer(
        &mut screen,
        first[0].tag,
        ready_body(
            &early,
            ContextMessageRole::User,
            "text of the first opening",
        ),
    );
    assert!(screen.query_by_label("the first ask was lost").is_none());
    assert!(screen.query_by_label("text of the first opening").is_none());
    screen.get_by_label("Reading the message…");
}

// Given: the first page of a context list that has more pages, and a replacement of the cut
//        that starts before the end of the list is in view
// When: the frames run during the replacement, then after the install
// Then: nothing is asked and no failure is shown meanwhile; the next page is asked once, from the
//       cursor of the first page, after the install
#[test]
fn the_next_page_waits_for_the_install_and_is_asked_once_after_it() {
    let mut screen = answered(Some("t1"));
    add_run(&mut screen, "run-1", None, "orchestrator");
    screen
        .get_by_role_and_label(Role::Button, "Context")
        .click();
    let first = asked_context(&mut screen);
    let get = context_of(&first[0]).clone();
    screen.state_mut().reads_held = true;
    answer(
        &mut screen,
        first[0].tag,
        context_reply(&get, two_messages(), Some("next")),
    );
    for _ in 0..3 {
        assert!(
            asked(&mut screen).is_empty(),
            "asked during the replacement"
        );
    }
    assert!(screen.query_by_label_contains("Retry").is_none());

    screen.state_mut().reads_held = false;
    let after = asked_list(&mut screen);
    assert_eq!(after.len(), 1, "{after:?}");
    assert_eq!(
        context_of(&after[0])
            .page
            .cursor
            .as_ref()
            .map(PageCursor::as_str),
        Some("next")
    );
    assert!(asked_list(&mut screen).is_empty(), "asked twice");
}
