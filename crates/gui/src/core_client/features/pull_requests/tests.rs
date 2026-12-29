use super::*;
use crate::core_client::features::execution::tests::{
    Screen, answer, asked, command_of, query_of, screen,
};
use crate::core_client::features::{
    FeatureAction, FeatureError, FeatureFrame, FeatureReply, FeatureRequest, FeatureView,
};
use crate::panes::pull_request_widgets::{INPUT_LABEL, MOVE_LABEL, PrGlyph, PrTab, VIEWPORT_PROBE};
use egui::accesskit::Role;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use workbench_protocol::{
    commands::CommandReply,
    errors::RetryAdvice,
    namespaces::pull_requests::{
        AutoFixView, CheckView, DiffTotalsView, FactsView, FetchFailureView, HeadAttribution,
        LinkDetail, LinkOrigin, LinkSource, LinkSummary, LinkView, PullRequestChange,
        PullRequestState, ReviewDecision, SnapshotView,
    },
    wire::{Sequence, UnixMillis},
};

const THREAD: &str = "t1";
const HEAD: &str = "0123456789abcdef";
const OVERVIEW_BODY: &str = "## Summary\n\nHonour the redirect target.\n\n- one\n- two";

fn reference() -> PullRequestRef {
    PullRequestRef {
        provider: "github".into(),
        host: "github.com".into(),
        repository: "o/r".into(),
        number: 7,
    }
}

fn id(thread: &str) -> ThreadId {
    ThreadId::new(thread).unwrap()
}

fn thread() -> ThreadId {
    id(THREAD)
}

fn auto_fix_here(limit_reached: bool) -> AutoFixView {
    AutoFixView {
        enabled: !limit_reached,
        globally_enabled: true,
        destination: Some(thread()),
        link_revision: Some(Revision(4)),
        policy_revision: Revision(9),
        used: if limit_reached { 3 } else { 1 },
        reserved: 0,
        limit: 3,
        cooldown_until: None,
        stop_reason: limit_reached.then(|| "limit_reached".into()),
        limit_reached,
    }
}

fn check(name: &str, conclusion: &str) -> CheckView {
    CheckView {
        name: name.into(),
        kind: "check_run".into(),
        status: "completed".into(),
        conclusion: Some(conclusion.into()),
    }
}

fn open_snapshot(failing: bool) -> SnapshotView {
    let mut checks = vec![check("lint", "success")];
    if failing {
        checks.push(check("test", "failure"));
    }
    SnapshotView {
        facts: Some(FactsView {
            state: PullRequestState::Open,
            base_branch: "main".into(),
            head_repository: Some("o/r".into()),
            head_branch: "feat/x".into(),
            head_sha: HEAD.into(),
            checks,
            checks_complete: true,
            review_decision: ReviewDecision::None,
        }),
        title: Some("Fix the redirect".into()),
        body: Some(OVERVIEW_BODY.into()),
        diff_totals: None,
        fetched_at: Some(UnixMillis(u64::try_from(now_ns() / 1_000_000).unwrap())),
        last_failure: None,
        consecutive_failures: 0,
    }
}

fn link_view(number: u64, revision: u64) -> LinkView {
    LinkView {
        pull_request: PullRequestRef {
            number,
            ..reference()
        },
        link_revision: Revision(revision),
        origin: LinkOrigin::Explicit,
        linked_at: UnixMillis(0),
        source: None,
    }
}

/// What the core lists of a link whose pull request has `snapshot` stored.
fn summary_of(link: LinkView, snapshot: Option<&SnapshotView>) -> LinkSummary {
    use workbench_protocol::namespaces::pull_requests::ChecksVerdict;
    let facts = snapshot.and_then(|snapshot| snapshot.facts.as_ref());
    let checks = facts
        .filter(|facts| facts.state == PullRequestState::Open)
        .map(|facts| {
            let rows: Vec<_> = facts
                .checks
                .iter()
                .map(|check| widgets::CheckRow {
                    name: &check.name,
                    status: &check.status,
                    conclusion: check.conclusion.as_deref(),
                })
                .collect();
            match widgets::verdict_of_labels(&rows, facts.checks_complete) {
                widgets::Verdict::Unknown => ChecksVerdict::Unknown,
                widgets::Verdict::Pending => ChecksVerdict::Pending,
                widgets::Verdict::Failing => ChecksVerdict::Failing,
                widgets::Verdict::Passing => ChecksVerdict::Passing,
                widgets::Verdict::Unsettled => ChecksVerdict::Unsettled,
            }
        });
    LinkSummary {
        link,
        title: snapshot.and_then(|snapshot| snapshot.title.clone()),
        state: facts.map(|facts| facts.state),
        fetch_failed: snapshot.is_some_and(|snapshot| snapshot.last_failure.is_some()),
        checks,
        unreadable: false,
    }
}

fn detail(revision: u64, snapshot: Option<SnapshotView>) -> LinkDetail {
    LinkDetail {
        link_revision: Revision(revision),
        local_head: Some(HEAD.into()),
        snapshot,
        auto_fix: Some(auto_fix_here(false)),
        head_attribution: HeadAttribution::Agent,
    }
}

fn view_of(thread: &str, linked: bool) -> ThreadPullRequest {
    let snapshot = open_snapshot(false);
    ThreadPullRequest {
        thread: id(thread),
        tracking_enabled: true,
        lifecycle_revision: Revision(3),
        transition_seq: Sequence(1),
        links: if linked {
            vec![summary_of(link_view(7, 4), Some(&snapshot))]
        } else {
            vec![]
        },
        omitted_links: 0,
        focus: linked.then(|| detail(4, Some(snapshot))),
        candidates: vec![],
    }
}

/// Makes the thread's one link another link (a later link of the same pull request).
fn relink(view: &mut ThreadPullRequest, revision: Revision) {
    view.links[0].link.link_revision = revision;
    view.focus.as_mut().unwrap().link_revision = revision;
}

fn view(linked: bool) -> ThreadPullRequest {
    view_of(THREAD, linked)
}

fn failing(mut view: ThreadPullRequest) -> ThreadPullRequest {
    let snapshot = open_snapshot(true);
    view.links[0] = summary_of(view.links[0].link.clone(), Some(&snapshot));
    view.focus.as_mut().unwrap().snapshot = Some(snapshot);
    view
}

fn thread_reply(view: ThreadPullRequest) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::PullRequests(PullRequestsReply::Thread(
        Box::new(view),
    ))))
}

fn operation_view(
    id: &OperationId,
    kind: PullRequestOperationKind,
    state: OperationState,
) -> PullRequestOperationView {
    PullRequestOperationView {
        operation: OperationView {
            operation_id: id.clone(),
            state,
            revision: Revision(1),
            result: None,
        },
        kind,
        thread: thread(),
        lifecycle_revision: None,
        policy_revision: None,
        notice_id: None,
        message: None,
        outcome_unknown: false,
    }
}

fn command_reply(view: PullRequestOperationView) -> FeatureReply {
    FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::PullRequests(
        PullRequestsResult::Operation(view),
    ))))
}

fn is_read_of(action: &FeatureAction, thread: &str) -> bool {
    matches!(
        &action.request,
        FeatureRequest::Query(Query::PullRequests(PullRequestsQuery::GetThreadPullRequest {
            thread: t, ..
        })) if t.as_str() == thread
    )
}

fn loaded(view: ThreadPullRequest) -> Harness<'static, Screen> {
    let mut screen = screen(Box::<PullRequestsFeature>::default(), Some(THREAD));
    let first = asked(&mut screen);
    assert_eq!(first.len(), 1);
    assert!(is_read_of(&first[0], THREAD));
    answer(&mut screen, first[0].tag, thread_reply(view));
    screen
}

fn feature<'a>(screen: &'a mut Harness<'static, Screen>) -> &'a mut PullRequestsFeature {
    screen.state_mut().feature.as_pull_requests_mut().unwrap()
}

fn pr_command(action: &FeatureAction) -> &PullRequestsCommand {
    let Command::PullRequests(command) = command_of(action) else {
        panic!("a pull request command was expected");
    };
    command
}

#[test]
fn unlink_quotes_the_lifecycle_revision_and_is_not_sent_twice() {
    let mut screen = loaded(view(true));
    screen.get_by_label("Unlink").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1, "one click, one command");
    let PullRequestsCommand::UnlinkPullRequest(unlink) = pr_command(&sent[0]).clone() else {
        panic!("an unlink was expected");
    };
    assert_eq!(unlink.expected_revision, Revision(3));
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(operation_view(
            &unlink.operation_id,
            PullRequestOperationKind::Unlink,
            OperationState::Pending,
        )),
    );
    screen.get_by_label("Working…");
    assert!(screen.get_by_label("Unlink").accesskit_node().is_disabled());
    assert!(asked(&mut screen).is_empty());
}

#[test]
fn a_refused_command_says_it_is_stale_and_reads_the_thread_again() {
    let mut screen = loaded(view(true));
    screen.get_by_label("Refresh").click();
    let sent = asked(&mut screen);
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError {
            message: "stale".into(),
            outcome_unknown: false,
            code: Some(ErrorCode::StaleRevision),
            retry: None,
            restart_refusal: None,
        })),
    );
    screen
        .get_by_label("Pull request: it changed elsewhere. The latest state was read; try again.");
    let again = asked(&mut screen);
    assert_eq!(again.len(), 1);
    assert!(is_read_of(&again[0], THREAD));
}

fn unlink_refused_for_a_limit(retry: RetryAdvice) -> Harness<'static, Screen> {
    let mut screen = loaded(view(true));
    screen.get_by_label("Unlink").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError::new("limit")
            .with_code(ErrorCode::LimitExceeded)
            .with_retry(retry))),
    );
    screen
}

fn assert_not_resent(screen: &mut Harness<'static, Screen>) {
    let after = asked(screen);
    assert!(
        after.iter().all(|action| is_read_of(action, THREAD)),
        "a refused command is not resent: {after:?}"
    );
}

#[test]
fn a_full_memory_of_commands_says_a_restart_clears_it_and_is_not_resent() {
    let mut screen = unlink_refused_for_a_limit(RetryAdvice::Never);
    screen.get_by_label(limit_label(Some(RetryAdvice::Never)));
    assert!(limit_label(Some(RetryAdvice::Never)).contains("restart"));
    assert_not_resent(&mut screen);
}

#[test]
fn too_many_running_operations_reads_differently_and_is_not_resent() {
    let mut screen = unlink_refused_for_a_limit(RetryAdvice::UserActionRequired);
    screen.get_by_label(limit_label(Some(RetryAdvice::UserActionRequired)));
    assert_ne!(
        limit_label(Some(RetryAdvice::UserActionRequired)),
        limit_label(Some(RetryAdvice::Never)),
        "the two limits are told apart"
    );
    assert!(!limit_label(Some(RetryAdvice::UserActionRequired)).contains("restart"));
    assert_not_resent(&mut screen);
}

const UNKNOWN: &str = "Pull request: the outcome could not be confirmed. Read it again to check.";

#[test]
fn a_lost_reply_is_checked_by_operation_id_and_never_shown_as_done() {
    let mut screen = loaded(view(true));
    screen.get_by_label("Unlink").click();
    let sent = asked(&mut screen);
    let PullRequestsCommand::UnlinkPullRequest(unlink) = pr_command(&sent[0]).clone() else {
        panic!("an unlink was expected");
    };
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError {
            message: "lost".into(),
            outcome_unknown: true,
            code: None,
            retry: None,
            restart_refusal: None,
        })),
    );
    screen.get_by_label(UNKNOWN);
    assert!(screen.query_by_label("Pull request unlinked.").is_none());
    let check = asked(&mut screen);
    assert_eq!(check.len(), 1, "the operation is asked for, not resent");
    assert!(matches!(
        query_of(&check[0]),
        Query::PullRequests(PullRequestsQuery::GetPullRequestOperation { operation_id })
            if *operation_id == unlink.operation_id
    ));
    answer(
        &mut screen,
        check[0].tag,
        FeatureReply::Query(Err(FeatureError {
            message: "gone".into(),
            outcome_unknown: false,
            code: Some(ErrorCode::NotFound),
            retry: None,
            restart_refusal: None,
        })),
    );
    screen.get_by_label(UNKNOWN);
    assert!(screen.query_by_label("Pull request unlinked.").is_none());
}

#[test]
fn the_limit_notice_is_shown_from_the_core_event_and_decided_nowhere_else() {
    let mut screen = loaded(view(true));
    screen.state_mut().feature.event(&UiEvent::PullRequests(
        PullRequestsEvent::AutoFixLimitReached {
            thread: thread(),
            pull_request: reference(),
            link_revision: Revision(4),
            budget_epoch: 1,
            limit: 3,
        },
    ));
    screen.run_steps(2);
    screen.get_by_label("Auto fix stopped on o/r#7 after 3 sends");
    let sent = asked(&mut screen);
    assert!(
        sent.iter()
            .all(|action| matches!(action.request, FeatureRequest::Query(_)))
    );
}

#[test]
fn a_notification_the_core_claimed_is_said_in_the_embedded_words() {
    let mut screen = loaded(view(true));
    screen.state_mut().feature.event(&UiEvent::PullRequests(
        PullRequestsEvent::PullRequestChanged {
            thread: thread(),
            pull_request: reference(),
            change: PullRequestChange::FactsChanged,
            link_revision: Revision(4),
            transition_seq: Sequence(2),
            notifications: vec!["checks_failed".into(), "merged".into()],
        },
    ));
    screen.run_steps(2);
    screen.get_by_label("CI failed on o/r#7");
    screen.get_by_label("o/r#7 merged");
}

fn type_into_link_dialog(screen: &mut Harness<'static, Screen>, text: &str) {
    screen
        .get_by_role_and_label(Role::TextInput, INPUT_LABEL)
        .focus();
    screen.run_steps(2);
    screen
        .get_by_role_and_label(Role::TextInput, INPUT_LABEL)
        .type_text(text);
    screen.run_steps(2);
}

fn link_button(screen: &Harness<'static, Screen>) -> bool {
    !screen
        .get_by_role_and_label(Role::Button, "Link")
        .accesskit_node()
        .is_disabled()
}

#[test]
fn linking_goes_through_the_dialog_and_closes_when_the_core_links() {
    let mut screen = loaded(view(false));
    screen.get_by_label("No pull request is linked to this thread.");
    screen.get_by_label("Link PR…").click();
    screen.run_steps(2);
    screen.get_by_label("Link pull request");
    type_into_link_dialog(&mut screen, "o/r#7");
    assert!(link_button(&screen));
    screen.get_by_role_and_label(Role::Button, "Link").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let PullRequestsCommand::LinkPullRequest(link) = pr_command(&sent[0]).clone() else {
        panic!("a link was expected");
    };
    assert_eq!(link.locator, "o/r#7");
    assert_eq!(link.expected_revision, Revision(3));
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(operation_view(
            &link.operation_id,
            PullRequestOperationKind::Link,
            OperationState::Pending,
        )),
    );
    screen.get_by_label("Link pull request");
    assert!(!link_button(&screen), "one link at a time");

    let mut done = operation_view(
        &link.operation_id,
        PullRequestOperationKind::Link,
        OperationState::Ready,
    );
    done.operation.revision = Revision(2);
    screen.state_mut().feature.event(&UiEvent::PullRequests(
        PullRequestsEvent::PullRequestOperationCompleted { operation: done },
    ));
    screen.run_steps(2);
    assert!(screen.query_by_label("Link pull request").is_none());
    screen.get_by_label("Pull request linked.");
}

#[test]
fn a_locator_the_core_refuses_is_said_in_the_dialog() {
    let mut screen = loaded(view(false));
    feature(&mut screen).enqueue_sidebar(PullRequestIntent::OpenLink(thread()));
    screen.run_steps(2);
    type_into_link_dialog(&mut screen, "not a pr");
    screen.get_by_role_and_label(Role::Button, "Link").click();
    let sent = asked(&mut screen);
    let PullRequestsCommand::LinkPullRequest(link) = pr_command(&sent[0]).clone() else {
        panic!("a link was expected");
    };
    let mut failed = operation_view(
        &link.operation_id,
        PullRequestOperationKind::Link,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest,
        },
    );
    failed.message = Some("not a github.com pull request".into());
    answer(&mut screen, sent[0].tag, command_reply(failed));
    screen.get_by_label("Link pull request");
    screen.get_by_label("not a github.com pull request");
    assert!(link_button(&screen), "the person may correct it");
}

#[test]
fn a_link_chosen_for_another_thread_waits_for_its_read_and_quotes_its_revision() {
    let mut screen = loaded(view(false));
    feature(&mut screen).enqueue_sidebar(PullRequestIntent::OpenLink(id("t2")));
    let read = asked(&mut screen);
    assert_eq!(read.len(), 1);
    assert!(is_read_of(&read[0], "t2"));
    type_into_link_dialog(&mut screen, "o/r#7");
    screen.get_by_label("Reading the thread's pull request…");
    assert!(
        !link_button(&screen),
        "the revision to quote is not read yet"
    );
    let mut other = view_of("t2", false);
    other.lifecycle_revision = Revision(8);
    answer(&mut screen, read[0].tag, thread_reply(other));
    assert!(link_button(&screen));
    screen.get_by_role_and_label(Role::Button, "Link").click();
    let sent = asked(&mut screen);
    let PullRequestsCommand::LinkPullRequest(link) = pr_command(&sent[0]) else {
        panic!("a link was expected");
    };
    assert_eq!(link.thread.as_str(), "t2");
    assert_eq!(link.expected_revision, Revision(8));
}

fn linked_with(shape: impl FnOnce(&mut AutoFixView)) -> ThreadPullRequest {
    let mut view = failing(view(true));
    shape(view.focus.as_mut().unwrap().auto_fix.as_mut().unwrap());
    view
}

#[test]
fn a_reset_that_leaves_the_destination_alone_confirms_nothing() {
    let mut screen = loaded(linked_with(|auto| *auto = auto_fix_here(true)));
    screen.get_by_label("Limit reached 3/3");
    screen.get_by_label("Reset count").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let PullRequestsCommand::ResetAutoFixBudget(reset) = pr_command(&sent[0]) else {
        panic!("a reset was expected");
    };
    assert_eq!(reset.confirmed_previous, None);
    assert_eq!(reset.policy_revision, Revision(9));
}

#[test]
fn a_reset_never_moves_the_destination_without_the_person_confirming_it() {
    let mut screen = loaded(linked_with(|auto| {
        *auto = auto_fix_here(true);
        auto.destination = Some(id("t-other"));
    }));
    screen.get_by_label("Reset count").click();
    assert!(
        asked(&mut screen).is_empty(),
        "reading the destination is not confirming it"
    );
    screen.get_by_label("Move auto fix here?");
    screen.get_by_label_contains("\u{201c}t-other\u{201d}");
    screen.get_by_label("Cancel").click();
    screen.run_steps(2);
    assert!(asked(&mut screen).is_empty());
    assert!(screen.query_by_label("Move auto fix here?").is_none());

    screen.get_by_label("Reset count").click();
    screen.run_steps(2);
    screen.get_by_label(MOVE_LABEL).click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let PullRequestsCommand::ResetAutoFixBudget(reset) = pr_command(&sent[0]) else {
        panic!("a reset was expected");
    };
    assert_eq!(
        reset.confirmed_previous.as_ref().map(ThreadId::as_str),
        Some("t-other")
    );
}

#[test]
fn taking_over_the_notices_names_the_thread_it_takes_them_from() {
    let mut screen = loaded(linked_with(|auto| auto.destination = Some(id("t-other"))));
    screen.get_by_label("On in another thread");
    screen.get_by_label("Auto fix").click();
    assert!(asked(&mut screen).is_empty());
    screen.get_by_label(MOVE_LABEL).click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let PullRequestsCommand::ChangeAutoFixDestination(change) = pr_command(&sent[0]) else {
        panic!("a destination change was expected");
    };
    assert_eq!(
        change.confirmed_previous.as_ref().map(ThreadId::as_str),
        Some("t-other")
    );
    assert_eq!(change.link_revision, Revision(4));
}

#[test]
fn the_toggle_turns_auto_fix_off_here_and_on_again() {
    let mut screen = loaded(failing(view(true)));
    screen.get_by_label("2 left");
    screen.get_by_label("Auto fix").click();
    let sent = asked(&mut screen);
    let PullRequestsCommand::SetAutoFix(off) = pr_command(&sent[0]) else {
        panic!("a switch was expected");
    };
    assert!(!off.enabled);
    assert_eq!(
        (off.link_revision, off.policy_revision),
        (Revision(4), Revision(9))
    );

    let mut screen = loaded(linked_with(|auto| {
        auto.enabled = false;
        auto.destination = None;
    }));
    screen.get_by_label("Auto fix").click();
    let sent = asked(&mut screen);
    let PullRequestsCommand::SetAutoFix(on) = pr_command(&sent[0]) else {
        panic!("a switch was expected");
    };
    assert!(on.enabled);
}

#[test]
fn send_to_agent_quotes_the_failing_head_and_the_link() {
    let mut screen = loaded(failing(view(true)));
    screen.get_by_label("Send to agent").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let PullRequestsCommand::RequestManualNotice(notice) = pr_command(&sent[0]) else {
        panic!("a manual notice was expected");
    };
    assert_eq!(notice.expected_head, HEAD);
    assert_eq!(notice.link_revision, Revision(4));
}

#[test]
fn the_bar_is_offered_only_for_the_selected_linked_thread() {
    let mut screen = loaded(view(false));
    assert!(feature(&mut screen).bar().is_none(), "nothing is linked");
    feature(&mut screen).enqueue_sidebar(PullRequestIntent::Want(id("t2")));
    let read = asked(&mut screen);
    answer(&mut screen, read[0].tag, thread_reply(view_of("t2", true)));
    assert!(
        feature(&mut screen).bar().is_none(),
        "another thread's pull request is not this conversation's"
    );
    assert_eq!(
        feature(&mut screen).menu().badge(&id("t2")),
        Some(PullRequestBadge {
            number: 7,
            glyph: PrGlyph::Passing,
            more: 0,
        })
    );
}

/// The thread changed on the core and the screen reads it again, getting `view`.
fn reread(screen: &mut Harness<'static, Screen>, view: ThreadPullRequest) {
    feature(screen).event(&UiEvent::PullRequests(
        PullRequestsEvent::PullRequestChanged {
            thread: thread(),
            pull_request: reference(),
            change: PullRequestChange::FactsChanged,
            link_revision: Revision(4),
            transition_seq: Sequence(2),
            notifications: vec![],
        },
    ));
    let read = asked(screen);
    assert_eq!(read.len(), 1);
    answer(screen, read[0].tag, thread_reply(view));
}

fn chosen_tab(screen: &mut Harness<'static, Screen>) -> PrTab {
    feature(screen).bar().unwrap().view.tab
}

// Given: a bar whose tab the person chose / When: the thread is read again with the same link,
// then with another link, then a failure begins / Then: choosing sends nothing to the core, a
// read of the same link keeps the tab, another link starts on the Overview again, and only a
// move into failure opens the Checks
#[test]
fn the_chosen_tab_is_the_screens_own_and_follows_the_link_and_a_move_into_failure() {
    let mut screen = loaded(view(true));
    assert_eq!(chosen_tab(&mut screen), PrTab::Overview);

    let select = feature(&mut screen)
        .bar()
        .unwrap()
        .action(BarChoice::SelectTab(PrTab::Details));
    feature(&mut screen).enqueue_bar(select);
    screen.run_steps(2);
    assert_eq!(chosen_tab(&mut screen), PrTab::Details);
    assert!(
        asked(&mut screen).is_empty(),
        "choosing a tab sends nothing"
    );

    reread(&mut screen, view(true));
    assert_eq!(
        chosen_tab(&mut screen),
        PrTab::Details,
        "a re-read keeps it"
    );

    let mut relinked = view(true);
    relink(&mut relinked, Revision(5));
    reread(&mut screen, relinked);
    assert_eq!(
        chosen_tab(&mut screen),
        PrTab::Overview,
        "another link starts on the Overview"
    );

    let mut relinked_failing = failing(view(true));
    relink(&mut relinked_failing, Revision(5));
    reread(&mut screen, relinked_failing);
    assert_eq!(chosen_tab(&mut screen), PrTab::Checks);
}

#[test]
fn a_move_into_failure_expands_the_bar_once() {
    let mut screen = loaded(view(true));
    let expanded =
        |screen: &mut Harness<'static, Screen>| feature(screen).bar().unwrap().view.expanded;
    assert!(!expanded(&mut screen));
    let refresh = reread;
    refresh(&mut screen, failing(view(true)));
    assert!(expanded(&mut screen), "a move into failure expands the bar");
    assert_eq!(
        chosen_tab(&mut screen),
        PrTab::Checks,
        "and opens on the checks"
    );
    let toggle = feature(&mut screen)
        .bar()
        .unwrap()
        .action(BarChoice::ToggleExpanded);
    feature(&mut screen).enqueue_bar(toggle);
    screen.run_steps(2);
    assert!(!expanded(&mut screen));
    refresh(&mut screen, failing(view(true)));
    assert!(
        !expanded(&mut screen),
        "a re-poll of the same failure keeps the bar the person closed"
    );
}

#[test]
fn a_change_of_a_thread_not_selected_reads_it_again() {
    let mut screen = loaded(view(true));
    feature(&mut screen).enqueue_sidebar(PullRequestIntent::Want(id("t2")));
    let read = asked(&mut screen);
    answer(&mut screen, read[0].tag, thread_reply(view_of("t2", true)));
    assert!(asked(&mut screen).is_empty());
    feature(&mut screen).event(&UiEvent::PullRequests(
        PullRequestsEvent::PullRequestChanged {
            thread: id("t2"),
            pull_request: reference(),
            change: PullRequestChange::FactsChanged,
            link_revision: Revision(4),
            transition_seq: Sequence(2),
            notifications: vec!["merged".into()],
        },
    ));
    let again = asked(&mut screen);
    assert_eq!(again.len(), 1);
    assert!(is_read_of(&again[0], "t2"));
    assert!(
        screen.query_by_label("o/r#7 merged").is_none(),
        "another thread's notice is not this tab's"
    );
}

#[test]
fn rows_are_read_once_and_at_most_four_at_a_time() {
    let mut screen = screen(Box::<PullRequestsFeature>::default(), None);
    for name in ["t2", "t3", "t4", "t5", "t6", "t2", "t3"] {
        feature(&mut screen).enqueue_sidebar(PullRequestIntent::Want(id(name)));
    }
    let first = asked(&mut screen);
    assert_eq!(first.len(), MAX_IN_FLIGHT);
    assert!(
        asked(&mut screen).is_empty(),
        "nothing more while four are out"
    );
    answer(
        &mut screen,
        first[0].tag,
        thread_reply(view_of("t2", false)),
    );
    let next = asked(&mut screen);
    assert_eq!(next.len(), 1);
    assert!(is_read_of(&next[0], "t6"));
    feature(&mut screen).enqueue_sidebar(PullRequestIntent::Want(id("t2")));
    assert!(
        asked(&mut screen).is_empty(),
        "a row read once is not read again"
    );
}

fn maintained_only(thread: &str) -> Harness<'static, Screen> {
    let state = Screen {
        feature: Box::<PullRequestsFeature>::default(),
        selection: crate::core_client::features::Selection {
            project: Some(workbench_protocol::ids::ProjectId::new("p").unwrap()),
            thread: Some(id(thread)),
        },
        cache: crate::core_client::cache::Cache::default(),
        frame: FeatureFrame::default(),
        visible: false,
        in_pane: false,
        reads_held: false,
    };
    Harness::builder().allow_missing_glyphs().build_ui_state(
        |_ui, screen: &mut Screen| {
            let capabilities = [Capability::Queries, Capability::Commands];
            let view = FeatureView {
                reads_held: false,
                connected: true,
                capabilities: &capabilities,
                cache: &screen.cache,
                selection: &screen.selection,
            };
            let mut ctx = FeatureContext {
                data: &mut crate::core_client::features::data::DataInbox::default(),
                feature: screen.feature.id(),
                view,
                frame: &mut screen.frame,
            };
            let visibility = Visibility {
                available: true,
                expanded: false,
                minimized: false,
            };
            screen.feature.maintain(&mut ctx, visibility);
        },
        state,
    )
}

#[test]
fn the_selected_thread_is_read_while_the_tab_is_hidden() {
    let mut screen = maintained_only(THREAD);
    let read = asked(&mut screen);
    assert_eq!(read.len(), 1);
    assert!(is_read_of(&read[0], THREAD));
    answer(&mut screen, read[0].tag, thread_reply(failing(view(true))));
    let (bar_thread, bar) = feature(&mut screen)
        .bar()
        .map(|bar| (bar.thread.clone(), bar.view.ci))
        .unwrap();
    assert_eq!(bar_thread, thread());
    assert_eq!(bar, "CI failing 1/2");
    let refresh = feature(&mut screen)
        .bar()
        .unwrap()
        .action(BarChoice::Refresh);
    feature(&mut screen).enqueue_bar(refresh);
    let sent = asked(&mut screen);
    assert!(matches!(
        pr_command(&sent[0]),
        PullRequestsCommand::RefreshPullRequest(refresh) if refresh.thread == thread()
    ));
}

#[test]
fn candidates_are_offered_by_their_label_and_linked_at_the_revision_read() {
    let mut view = view(false);
    view.candidates = vec![
        workbench_protocol::namespaces::pull_requests::CandidateView {
            candidate_id: 5,
            pull_request: reference(),
            state: CandidateState::Presented,
            source_run_id: workbench_protocol::ids::RunId::new("run-1").unwrap(),
            source_call_id: "call-1".into(),
        },
    ];
    let mut screen = loaded(view);
    screen.get_by_label("Suggested pull requests");
    screen.get_by_label("Link PR o/r#7").click();
    let sent = asked(&mut screen);
    let PullRequestsCommand::ConfirmPullRequestCandidate(confirm) = pr_command(&sent[0]) else {
        panic!("a confirmation was expected");
    };
    assert_eq!(confirm.candidate_id, 5);
    assert_eq!(confirm.expected_revision, Revision(3));
}

fn candidate(id: u64, state: CandidateState, run: &str, call: &str) -> CandidateView {
    CandidateView {
        candidate_id: id,
        pull_request: PullRequestRef {
            number: 100 + id,
            ..reference()
        },
        state,
        source_run_id: RunId::new(run).unwrap(),
        source_call_id: call.into(),
    }
}

// Given: suggestions of two runs that used the same call id, and an ignored one
// Then: a call is offered only the open suggestions of its own run and call id
#[test]
fn candidate_chips_are_scoped_to_run_and_call() {
    let mut view = view(false);
    view.candidates = vec![
        candidate(5, CandidateState::Presented, "run-1", "call-1"),
        candidate(6, CandidateState::Presented, "run-2", "call-1"),
        candidate(7, CandidateState::Dismissed, "run-1", "call-1"),
    ];
    let mut screen = loaded(view);
    let run = |name: &str| RunId::new(name).unwrap();
    let chips = feature(&mut screen).chips().unwrap();
    assert_eq!(
        chips.offers(&run("run-1"), "call-1"),
        [(5, "o/r#105".to_owned())]
    );
    assert_eq!(
        chips.offers(&run("run-2"), "call-1"),
        [(6, "o/r#106".to_owned())]
    );
    assert!(chips.offers(&run("run-1"), "call-2").is_empty());
}

// Given: a suggestion offered on a call's card
// When: Link PR and Ignore are pressed from it, and a press is applied after a newer read
// Then: each sends the command of that suggestion at the revision read, and the press made
//       from the older read is dropped
#[test]
fn a_chip_press_sends_the_candidate_command_and_is_dropped_when_stale() {
    let mut view = view(false);
    view.candidates = vec![candidate(5, CandidateState::Presented, "run-1", "call-1")];
    let mut screen = loaded(view.clone());
    let press = |screen: &mut Harness<'static, Screen>, choice| {
        let chips = feature(screen).chips().unwrap();
        let action = chips.action(5, choice);
        feature(screen).enqueue_chip(action);
    };
    press(&mut screen, CandidateChoice::Link);
    let sent = asked(&mut screen);
    let PullRequestsCommand::ConfirmPullRequestCandidate(confirm) = pr_command(&sent[0]) else {
        panic!("a confirmation was expected");
    };
    assert_eq!(
        (confirm.candidate_id, confirm.expected_revision),
        (5, Revision(3))
    );

    let mut screen = loaded(view.clone());
    press(&mut screen, CandidateChoice::Ignore);
    let sent = asked(&mut screen);
    assert!(matches!(
        pr_command(&sent[0]),
        PullRequestsCommand::DismissPullRequestCandidate(dismiss) if dismiss.candidate_id == 5
    ));

    let mut screen = loaded(view.clone());
    let chips = feature(&mut screen).chips().unwrap();
    let stale = chips.action(5, CandidateChoice::Link);
    feature(&mut screen).event(&changed(THREAD));
    let read = asked(&mut screen);
    let mut newer = view;
    newer.lifecycle_revision = Revision(4);
    answer(&mut screen, read[0].tag, thread_reply(newer));
    feature(&mut screen).enqueue_chip(stale);
    assert!(asked(&mut screen).is_empty());
}

const STORE_CLOSED: &str = "the event store is not open";

fn read_failure() -> FeatureReply {
    FeatureReply::Query(Err(
        FeatureError::new(STORE_CLOSED).with_code(ErrorCode::StorageUnavailable)
    ))
}

#[test]
fn a_failed_read_of_the_selected_thread_is_said_instead_of_a_spinner() {
    let mut screen = screen(Box::<PullRequestsFeature>::default(), Some(THREAD));
    let first = asked(&mut screen);
    assert!(is_read_of(&first[0], THREAD));
    answer(&mut screen, first[0].tag, read_failure());
    screen.get_by_label(STORE_CLOSED);
    assert!(
        screen.query_by_label("Reading the pull request…").is_none(),
        "the read is over"
    );
    assert!(asked(&mut screen).is_empty(), "nothing is read in a loop");
}

#[test]
fn a_failed_read_for_the_link_dialog_is_said_there_and_read_again_on_reopening() {
    let mut screen = loaded(view(false));
    feature(&mut screen).enqueue_sidebar(PullRequestIntent::OpenLink(id("t2")));
    let read = asked(&mut screen);
    assert!(is_read_of(&read[0], "t2"));
    answer(&mut screen, read[0].tag, read_failure());
    screen.get_by_label("Link pull request");
    screen.get_by_label(STORE_CLOSED);
    assert!(
        screen
            .query_by_label("Reading the thread's pull request…")
            .is_none()
    );
    assert!(!link_button(&screen));
    assert!(asked(&mut screen).is_empty(), "nothing is read in a loop");

    feature(&mut screen).enqueue_sidebar(PullRequestIntent::OpenLink(id("t2")));
    let again = asked(&mut screen);
    assert_eq!(again.len(), 1);
    assert!(is_read_of(&again[0], "t2"));
    answer(
        &mut screen,
        again[0].tag,
        thread_reply(view_of("t2", false)),
    );
    type_into_link_dialog(&mut screen, "o/r#7");
    assert!(link_button(&screen));
}

#[test]
fn a_link_of_another_thread_is_not_reported_on_the_selected_thread() {
    let mut screen = loaded(view(false));
    feature(&mut screen).enqueue_sidebar(PullRequestIntent::OpenLink(id("t2")));
    let read = asked(&mut screen);
    answer(&mut screen, read[0].tag, thread_reply(view_of("t2", false)));
    type_into_link_dialog(&mut screen, "o/r#7");
    screen.get_by_role_and_label(Role::Button, "Link").click();
    let sent = asked(&mut screen);
    let PullRequestsCommand::LinkPullRequest(link) = pr_command(&sent[0]).clone() else {
        panic!("a link was expected");
    };
    let mut done = operation_view(
        &link.operation_id,
        PullRequestOperationKind::Link,
        OperationState::Ready,
    );
    done.thread = id("t2");
    answer(&mut screen, sent[0].tag, command_reply(done));
    assert!(screen.query_by_label("Link pull request").is_none());
    screen.get_by_label("No pull request is linked to this thread.");
    assert!(
        screen.query_by_label("Pull request linked.").is_none(),
        "t1's tab says nothing of t2's link"
    );
}

fn changed(thread: &str) -> UiEvent {
    UiEvent::PullRequests(PullRequestsEvent::PullRequestChanged {
        thread: id(thread),
        pull_request: reference(),
        change: PullRequestChange::FactsChanged,
        link_revision: Revision(4),
        transition_seq: Sequence(2),
        notifications: vec![],
    })
}

#[test]
fn a_failed_read_again_marks_what_is_shown_out_of_date_and_acts_on_none_of_it() {
    let mut screen = loaded(view(true));
    let press = feature(&mut screen)
        .bar()
        .unwrap()
        .action(BarChoice::Refresh);
    feature(&mut screen).event(&changed(THREAD));
    let read = asked(&mut screen);
    assert_eq!(read.len(), 1);
    assert!(is_read_of(&read[0], THREAD));
    answer(&mut screen, read[0].tag, read_failure());

    screen.get_by_label_contains(STORE_CLOSED);
    assert!(screen.get_by_label("Unlink").accesskit_node().is_disabled());
    let bar = feature(&mut screen).bar().unwrap();
    assert!(!bar.view.actions_enabled);
    assert!(bar.view.statuses.contains(&Status::ReadFailed {
        message: STORE_CLOSED.into()
    }));
    feature(&mut screen).enqueue_bar(press);
    assert!(
        asked(&mut screen).is_empty(),
        "nothing is sent from a view known to be out of date"
    );

    feature(&mut screen).enqueue_sidebar(PullRequestIntent::OpenLink(thread()));
    let again = asked(&mut screen);
    assert_eq!(again.len(), 1, "opening the dialog reads the thread again");
    answer(&mut screen, again[0].tag, read_failure());
    screen.get_by_label("Link pull request");
    screen.get_by_label(STORE_CLOSED);
    assert!(!link_button(&screen));
}

#[test]
fn a_bar_press_is_dropped_when_a_newer_read_lands_before_it_is_applied() {
    let mut screen = loaded(failing(view(true)));
    let press = feature(&mut screen)
        .bar()
        .unwrap()
        .action(BarChoice::ToggleAutoFix);
    feature(&mut screen).event(&changed(THREAD));
    let read = asked(&mut screen);
    assert_eq!(read.len(), 1);
    answer(
        &mut screen,
        read[0].tag,
        thread_reply(linked_with(|auto| {
            auto.enabled = false;
            auto.policy_revision = Revision(10);
        })),
    );
    feature(&mut screen).enqueue_bar(press);
    assert!(
        asked(&mut screen).is_empty(),
        "turning auto fix off is never sent as turning it on"
    );
    screen.get_by_label(failure_label(ErrorCode::StaleRevision, false));
}

/// The pull requests as the progress band draws them with no plan: the chips row, and the drawer
/// while `bar` is expanded. `room` is the most height the band may take.
fn band_bar(ui: &mut egui::Ui, bar: &widgets::BarView<'_>, room: f32) -> Option<BarChoice> {
    crate::panes::goal_widgets::progress_band::<()>(
        ui,
        "band-bar",
        None,
        None::<fn(&mut egui::Ui) -> Option<()>>,
        0.0,
        None,
        Some(widgets::PullRequestBand { view: bar, room }),
    )
    .pull_request
}

/// The bar on its Checks tab (the one a failure opens), 800 wide.
fn drawn_bar(shown: ThreadPullRequest, expanded: bool) -> Harness<'static> {
    drawn_bar_on(shown, expanded, PrTab::Checks)
}

fn drawn_bar_on(shown: ThreadPullRequest, expanded: bool, tab: PrTab) -> Harness<'static> {
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            let bar = view::bar_view(
                &shown,
                view::BarShape {
                    expanded,
                    switch: true,
                    actions_enabled: true,
                    now_ns: now_ns(),
                    tab,
                },
            )
            .expect("a linked thread has a bar");
            band_bar(ui, &bar, 800.0);
        });
    harness.run_steps(4);
    harness
}

fn changed_snapshot(shape: impl FnOnce(&mut SnapshotView)) -> ThreadPullRequest {
    let mut shown = view(true);
    shape(shown.focus.as_mut().unwrap().snapshot.as_mut().unwrap());
    // The list the core sends says what the stored snapshot says: the chip is drawn from it.
    shown.links[0] = summary_of(
        shown.links[0].link.clone(),
        shown.focus.as_ref().unwrap().snapshot.as_ref(),
    );
    shown
}

fn fetch_failure() -> Option<FetchFailureView> {
    Some(FetchFailureView {
        kind: "network".into(),
        message: "offline".into(),
    })
}

// Given: states that do not establish success: nothing fetched yet, no checks, a partial list
// of passing checks, and a newest fetch that failed over passing facts
// When: the thread's bar is built and drawn collapsed
// Then: the glyph is not passing, and neither the CI words nor any drawn label say passing;
// a complete passing list with a working fetch still reads `CI passing 1/1`
#[test]
fn an_unknown_state_is_never_drawn_as_success() {
    let cases = [
        changed_snapshot(|snapshot| snapshot.facts = None),
        changed_snapshot(|snapshot| snapshot.facts.as_mut().unwrap().checks.clear()),
        changed_snapshot(|snapshot| snapshot.facts.as_mut().unwrap().checks_complete = false),
        changed_snapshot(|snapshot| {
            snapshot.last_failure = fetch_failure();
            snapshot.consecutive_failures = 1;
        }),
    ];
    for case in cases {
        assert_ne!(view::glyph(&case), Some(PrGlyph::Passing));
        assert!(!view::ci(&case).contains("passing"), "{}", view::ci(&case));
        let harness = drawn_bar(case, false);
        assert_eq!(harness.query_all_by_label_contains("passing").count(), 0);
        assert!(harness.query_by_label(icons::CHECK).is_none());
    }
    let complete = view(true);
    assert_eq!(view::glyph(&complete), Some(PrGlyph::Passing));
    drawn_bar(complete, true).get_by_label("CI passing 1/1");
}

// Given: an expanded bar whose facts cannot vouch for success (a partial list, a failed fetch)
// Then: the passed checks are a neutral count, never the success line; a complete list with a
// working fetch keeps the success line
#[test]
fn passed_checks_are_not_drawn_as_success_when_the_facts_cannot_vouch_for_it() {
    let success_line = format!("{} 1 passed", icons::CHECK);
    let cannot_vouch = [
        changed_snapshot(|snapshot| snapshot.facts.as_mut().unwrap().checks_complete = false),
        changed_snapshot(|snapshot| {
            snapshot.last_failure = fetch_failure();
            snapshot.consecutive_failures = 1;
        }),
    ];
    for shown in cannot_vouch {
        let harness = drawn_bar(shown, true);
        harness.get_by_label_contains("1 passed");
        assert!(harness.query_by_label(&success_line).is_none());
    }
    drawn_bar(view(true), true).get_by_label(&success_line);
}

// Given: a fetch that failed after an earlier success
// Then: the failure is a visible status of the bar, and the CI words stop claiming a state
#[test]
fn a_failed_fetch_is_a_visible_status() {
    let shown = changed_snapshot(|snapshot| {
        snapshot.last_failure = Some(FetchFailureView {
            kind: "unauthenticated".into(),
            message: "gh auth".into(),
        });
        snapshot.consecutive_failures = 1;
    });
    assert_eq!(view::ci(&shown), "CI unknown");
    drawn_bar(shown, true).get_by_label("Fetch failed (unauthenticated)");
}

fn pending_check(name: &str) -> CheckView {
    CheckView {
        name: name.into(),
        kind: "check_run".into(),
        status: "in_progress".into(),
        conclusion: None,
    }
}

fn unix_millis_in(offset_ms: i64) -> UnixMillis {
    UnixMillis(u64::try_from(now_ns() / 1_000_000 + offset_ms).unwrap())
}

fn has_label(harness: &Harness<'static>, text: &str) -> bool {
    harness.query_all_by_label(text).next().is_some()
}

fn has_label_containing(harness: &Harness<'static>, text: &str) -> bool {
    harness.query_all_by_label_contains(text).next().is_some()
}

/// Whether any node's label or value contains `word`, ignoring case.
fn shows_word(harness: &Harness<'static>, word: &str) -> bool {
    let word = word.to_lowercase();
    harness.root().children_recursive().any(|node| {
        let node = node.accesskit_node();
        [node.label(), node.value()]
            .into_iter()
            .flatten()
            .any(|text| text.to_lowercase().contains(&word))
    })
}

// Given: a thread whose auto fix is on here and whose head fails CI
// When: the drawer is drawn
// Then: while the core's cooldown runs the bar says the remaining sends and minutes; once the
// cooldown has passed neither is claimed as waiting
#[test]
fn the_bar_says_the_remaining_sends_and_the_cooldown() {
    const MINUTE_MS: i64 = 60_000;
    let mut cooling = failing(view(true));
    cooling
        .focus
        .as_mut()
        .unwrap()
        .auto_fix
        .as_mut()
        .unwrap()
        .cooldown_until = Some(unix_millis_in(7 * MINUTE_MS));
    let mut elapsed = failing(view(true));
    elapsed
        .focus
        .as_mut()
        .unwrap()
        .auto_fix
        .as_mut()
        .unwrap()
        .cooldown_until = Some(unix_millis_in(-MINUTE_MS));
    {
        let shown = drawn_bar(cooling.clone(), true);
        shown.get_by_label("2 left");
        shown.get_by_label("cooldown 7m");
        let over = drawn_bar(elapsed.clone(), true);
        over.get_by_label("2 left");
        assert!(!has_label_containing(&over, "cooldown"));
    }
}

// Given: a failing head, with auto fix on here, that the bar does not send yet
// When: the checks have not all finished / the head is not confirmed as the agent's push
// Then: the bar says which of the two it waits for, keeps showing the CI failure, and says
// neither of them for a finished check list on the agent's own head
#[test]
fn the_bar_says_why_auto_fix_does_not_send_yet() {
    let mut unfinished = view(true);
    unfinished
        .focus
        .as_mut()
        .unwrap()
        .snapshot
        .as_mut()
        .unwrap()
        .facts
        .as_mut()
        .unwrap()
        .checks = vec![check("lint", "failure"), pending_check("build")];
    let mut external = failing(view(true));
    external.focus.as_mut().unwrap().head_attribution = HeadAttribution::Unknown;
    let own = failing(view(true));

    {
        let waiting = drawn_bar(unfinished.clone(), true);
        waiting.get_by_label("Waiting for checks");
        assert!(!has_label(&waiting, "External commit"));
        assert!(
            has_label_containing(&waiting, "CI failing"),
            "the failure stays shown while auto fix waits"
        );

        let foreign = drawn_bar(external.clone(), true);
        foreign.get_by_label("External commit");
        assert!(!has_label(&foreign, "Waiting for checks"));

        let ready = drawn_bar(own.clone(), true);
        assert!(!has_label(&ready, "Waiting for checks"));
        assert!(!has_label(&ready, "External commit"));
    }
}

// Given: facts last fetched an hour ago whose newest fetch also failed
// When: the drawer is drawn
// Then: both statuses are shown, neither hiding the other, with when the facts were fetched;
// stale facts of a working fetch say only that they are stale, and fresh facts say neither
#[test]
fn staleness_and_a_failed_fetch_are_shown_together() {
    let old = unix_millis_in(-3_600 * 1_000);
    let stale_and_failed = changed_snapshot(|snapshot| {
        snapshot.fetched_at = Some(old);
        snapshot.last_failure = fetch_failure();
        snapshot.consecutive_failures = 1;
    });
    let stale_only = changed_snapshot(|snapshot| snapshot.fetched_at = Some(old));
    {
        let both = drawn_bar(stale_and_failed.clone(), true);
        assert!(has_label(&both, "Stale"));
        assert!(has_label(&both, "Fetch failed (network)"));
        assert!(has_label_containing(&both, "last fetched"));

        let stale = drawn_bar(stale_only.clone(), true);
        assert!(has_label(&stale, "Stale"));
        assert!(!has_label_containing(&stale, "Fetch failed"));

        let fresh = drawn_bar(view(true), true);
        assert!(!has_label(&fresh, "Stale"));
        assert!(!has_label_containing(&fresh, "Fetch failed"));
    }
}

fn titled(title: Option<&str>) -> ThreadPullRequest {
    changed_snapshot(|snapshot| snapshot.title = title.map(str::to_owned))
}

fn a_failing_titled_bar(title: &str) -> ThreadPullRequest {
    let mut shown = failing(view(true));
    shown
        .focus
        .as_mut()
        .unwrap()
        .snapshot
        .as_mut()
        .unwrap()
        .title = Some(title.into());
    shown
}

/// A bar that keeps the tab chosen on it, as the screen does, in a card `width` wide, and a
/// handle to read the tab chosen so far.
fn tabbed_bar(
    shown: ThreadPullRequest,
    width: f32,
    inline: bool,
) -> (Harness<'static>, std::rc::Rc<std::cell::Cell<PrTab>>) {
    const HEIGHT: f32 = 800.0;
    let tab = std::rc::Rc::new(std::cell::Cell::new(PrTab::default()));
    let chosen = tab.clone();
    let harness = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(width, HEIGHT))
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            let bar = view::bar_view(
                &shown,
                view::BarShape {
                    expanded: true,
                    switch: true,
                    actions_enabled: true,
                    now_ns: now_ns(),
                    tab: chosen.get(),
                },
            )
            .expect("a linked thread has a bar");
            let asked = if inline {
                widgets::bar_inline(ui, &bar, &|_| 0.0)
            } else {
                band_bar(ui, &bar, HEIGHT)
            };
            if let Some(BarChoice::SelectTab(next)) = asked {
                chosen.set(next);
            }
        });
    (harness, tab)
}

// Given: a pull request with diff totals, with totals that could not be read, and without any
// When: its summary on the Pull requests tab is drawn
// Then: the totals, or that they could not be read, or neither is shown; the title is drawn each
// time, and one file is said in the singular
#[test]
fn the_pull_requests_tab_shows_the_diff_totals() {
    let counts = |changed_files, additions, deletions| DiffTotalsView::Counts {
        changed_files,
        additions,
        deletions,
    };
    let cases = [
        (Some(counts(12, 340, 56)), Some("12 files +340 \u{2212}56")),
        (
            Some(DiffTotalsView::Unreadable {}),
            Some("Diff totals could not be read"),
        ),
        (Some(counts(1, 1, 0)), Some("1 file +1 \u{2212}0")),
        (Some(counts(0, 0, 0)), Some("0 files +0 \u{2212}0")),
        (None, None),
    ];
    for (totals, expected) in cases {
        let shown = changed_snapshot(|snapshot| snapshot.diff_totals = totals);
        let (mut harness, _) = tabbed_bar(shown, 900.0, true);
        harness.run_steps(4);
        assert!(has_label(&harness, "Fix the redirect"));
        match expected {
            Some(text) => assert!(has_label(&harness, text), "{text}"),
            None => {
                assert!(!has_label_containing(&harness, " files +"));
                assert!(!has_label_containing(&harness, "Diff totals"));
            }
        }
    }
}

/// Presses the tab named `name` and lets the bar settle.
fn open_tab(harness: &mut Harness<'static>, name: &str) {
    harness.get_by_label(name).click();
    harness.run_steps(4);
}

// Given: a failing pull request with a title, a description and a local checkout at another
// commit / When: the bar is drawn collapsed, then expanded and each tab is pressed in turn /
// Then: the collapsed bar is the chip alone; the drawer's summary row is the number, state,
// title and CI words; the header keeps the review and the checkout warning in view whichever
// tab is open; each tab shows its own content and hides the others'
#[test]
fn the_collapsed_bar_is_a_chip_and_each_tab_of_the_drawer_shows_its_own_part() {
    let mut shown = a_failing_titled_bar("feat(gui): show the pull request title");
    shown.focus.as_mut().unwrap().local_head = Some("bbbbbbbbbbbb".into());
    shown
        .focus
        .as_mut()
        .unwrap()
        .snapshot
        .as_mut()
        .unwrap()
        .facts
        .as_mut()
        .unwrap()
        .review_decision = ReviewDecision::ReviewRequired;

    let collapsed = drawn_bar(shown.clone(), false);
    assert!(has_label(&collapsed, "o/r#7: failing"), "the chip");
    for details in [
        "Open",
        "CI failing 1/2",
        "feat(gui): show the pull request title",
        "feat/x",
        "test · failure",
        "main ← feat/x",
        "Honour the redirect target.",
        "Refresh",
    ] {
        assert!(!has_label_containing(&collapsed, details), "{details}");
    }
    let summary = drawn_bar(shown.clone(), true);
    for wanted in [
        "#7",
        "Open",
        "CI failing 1/2",
        "feat(gui): show the pull request title",
    ] {
        assert!(has_label(&summary, wanted), "{wanted}");
    }

    let (mut bar, tab) = tabbed_bar(shown, 800.0, false);
    bar.run_steps(4);
    let always = [
        "Review: Review required",
        "Local HEAD bbbbbbb differs from the pull request head 0123456",
    ];
    let overview = ["Honour the redirect target."];
    let checks = ["test · failure", "1 passed"];
    let details = [
        "main ← feat/x",
        "0123456789abcdef",
        "bbbbbbbbbbbb",
        "Fetched",
    ];
    let expect = |bar: &Harness<'static>, shows: &[&str], hides: &[&[&str]]| {
        for wanted in always.iter().chain(shows) {
            assert!(has_label_containing(bar, wanted), "{wanted}");
        }
        for hidden in hides.iter().copied().flatten() {
            assert!(!has_label_containing(bar, hidden), "{hidden}");
        }
    };
    assert_eq!(tab.get(), PrTab::Overview, "the Overview is the first tab");
    expect(&bar, &overview, &[&checks, &details]);
    open_tab(&mut bar, "Checks");
    assert_eq!(tab.get(), PrTab::Checks);
    expect(&bar, &checks, &[&overview, &details]);
    open_tab(&mut bar, "Details");
    assert_eq!(tab.get(), PrTab::Details);
    expect(&bar, &details, &[&overview, &checks]);
    open_tab(&mut bar, "Overview");
    expect(&bar, &overview, &[&checks, &details]);
}

// Given: a pull request without a description, and one without checks / When: their tabs are
// opened / Then: each says it has nothing instead of drawing an empty box
#[test]
fn a_tab_without_content_says_so() {
    let without_body = changed_snapshot(|snapshot| snapshot.body = None);
    drawn_bar_on(without_body, true, PrTab::Overview).get_by_label("No description");
    let without_checks = with_checks(vec![], true);
    drawn_bar_on(without_checks, true, PrTab::Checks).get_by_label("No checks reported");
}

// Given: a description with a heading, a list and a section deep in the text / When: the
// Overview is drawn / Then: it is the Markdown as written (nothing summarized or selected): the
// heading and the list are drawn as such, without their markers
#[test]
fn the_overview_draws_the_description_as_markdown_without_choosing_sections() {
    let body = "## Summary\n\nFirst paragraph.\n\n- one\n- two\n\n### Odd name\n\nlast words";
    let shown = changed_snapshot(|snapshot| snapshot.body = Some(body.into()));
    let harness = drawn_bar_on(shown, true, PrTab::Overview);
    for text in ["Summary", "First paragraph.", "one", "two"] {
        assert!(has_label(&harness, text), "{text}");
    }
    assert!(!has_label_containing(&harness, "##"));
}

// Given: failing facts, a very long description, an unbroken branch and hash, in cards 220,
// 340 and 700 wide, in the conversation bar and in the Pull requests tab / When: each tab is
// opened / Then: nothing is drawn outside the card, the content area has the same height on
// every tab, the end of a long description is reachable by scrolling, and the controls stay
// on screen and pressable
#[test]
fn the_card_holds_at_narrow_widths_in_both_places() {
    let long_branch = "feature/an-unbroken-branch-name-".repeat(6);
    for inline in [false, true] {
        for width in [220.0_f32, 340.0, 700.0] {
            let mut shown = failing(view(true));
            shown.focus.as_mut().unwrap().local_head = Some("b".repeat(40));
            {
                let snapshot = shown.focus.as_mut().unwrap().snapshot.as_mut().unwrap();
                snapshot.title =
                    Some("長いタイトルがカードの幅に収まらず折り返される場合の確認".repeat(3));
                let facts = snapshot.facts.as_mut().unwrap();
                facts.head_branch = long_branch.clone();
                facts.head_sha = "a".repeat(40);
                let mut body = (0..40)
                    .map(|line| format!("paragraph {line} with words that wrap around"))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                body.push_str("\n\n| a very wide table heading | another wide heading |\n|---|---|\n| cell | cell |\n\n```\nlet unbroken = \"a very long line of code that cannot wrap at all\";\n```\n\nTHE-END");
                snapshot.body = Some(body);
            }
            let (mut bar, tab) = tabbed_bar(shown, width, inline);
            bar.run_steps(4);
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 800.0));
            let mut content_heights = Vec::new();
            let mut viewport_heights = Vec::new();
            for name in ["Overview", "Checks", "Details"] {
                open_tab(&mut bar, name);
                let place = format!("{name} at {width} (inline {inline})");
                assert_eq!(tab.get().label(), name, "{place}");
                for control in ["Refresh", "Unlink", "Overview", "Checks", "Details"] {
                    let rect = bar.get_by_label(control).rect();
                    assert!(
                        screen.contains_rect(rect),
                        "{control} is off the card: {rect:?}, {place}"
                    );
                }
                let nodes: Vec<_> = bar
                    .root()
                    .children_recursive()
                    .filter_map(|node| node.accesskit_node().label().map(|_| node.rect()))
                    .collect();
                // Text may be clipped by the content area, but nothing sits right of the card.
                for rect in &nodes {
                    assert!(rect.left() < width + 1.0, "{rect:?} is outside, {place}");
                }
                content_heights.push(content_height(&bar, name));
                let (viewport, content): (egui::Rect, egui::Vec2) = bar
                    .ctx
                    .data(|data| data.get_temp(egui::Id::unique(VIEWPORT_PROBE)))
                    .expect("the tab content reports its viewport");
                assert!(
                    viewport.left() >= -0.5 && viewport.right() <= width + 0.5,
                    "the viewport leaves the card: {viewport:?}, {place}"
                );
                assert!(
                    viewport.height() > 40.0
                        && viewport.height() <= if inline { 800.0 } else { 400.0 },
                    "the viewport is not a bounded area: {viewport:?}, {place}"
                );
                let refresh = bar.get_by_label("Refresh").rect();
                assert!(
                    !viewport.intersects(refresh),
                    "the viewport runs under the controls: {viewport:?} {refresh:?}, {place}"
                );
                viewport_heights.push(viewport.height());
                if name == "Overview" {
                    assert!(
                        content.y > viewport.height(),
                        "a long description scrolls inside the viewport: {content:?}, {place}"
                    );
                    for node in bar.root().children_recursive() {
                        if node.accesskit_node().label().is_none() {
                            continue;
                        }
                        let rect = node.rect();
                        if rect.top() >= viewport.top() && rect.bottom() <= viewport.bottom() {
                            assert!(
                                rect.left() >= viewport.left() - 0.5,
                                "{rect:?} starts left of {viewport:?}, {place}"
                            );
                        }
                    }
                }
            }
            assert!(
                viewport_heights
                    .windows(2)
                    .all(|pair| (pair[0] - pair[1]).abs() < 2.0),
                "the viewport changes height with the tab: {viewport_heights:?}"
            );
            assert!(
                content_heights
                    .windows(2)
                    .all(|pair| (pair[0] - pair[1]).abs() < 1.0),
                "the content area changes height with the tab: {content_heights:?}"
            );
        }
    }
}

/// The height of the tab's content area: from the bottom of the tab row to the top of the
/// summary row's controls, which is the same for every tab.
fn content_height(bar: &Harness<'static>, _tab: &str) -> f32 {
    bar.get_by_label("Details").rect().bottom();
    let top = bar.get_by_label("Details").rect().bottom();
    let bottom = bar.get_by_label("Refresh").rect().top();
    bottom - top
}
// Given: a pull request without a title
// Then: the bar names its branch instead; with a title the branch is not on the summary
#[test]
fn a_bar_without_a_title_falls_back_to_the_branch() {
    assert!(has_label(&drawn_bar(titled(None), true), "feat/x"));
    assert!(!has_label(&drawn_bar(titled(Some("Fix")), true), "feat/x"));
}

// Given: a very long title, and one made of markup and an instruction
// Then: the long one is cut to the line of a short one and shows all of itself on hover; the
// markup is drawn as the plain text it is
#[test]
fn a_long_title_is_cut_to_one_line_and_hover_shows_all_of_it_while_markup_stays_plain_text() {
    let number_top = |shown: ThreadPullRequest| {
        let harness = drawn_bar(shown, true);
        harness.get_by_label("#7").rect().top()
    };
    let long = "a rather long pull request title "
        .repeat(30)
        .trim()
        .to_owned();
    assert_eq!(
        number_top(a_failing_titled_bar("short")),
        number_top(a_failing_titled_bar(&long)),
        "a long title is cut, not wrapped"
    );

    let mut harness = drawn_bar(a_failing_titled_bar(&long), true);
    let shown = |harness: &Harness<'static>| harness.query_all_by_label(&long).count();
    let before = shown(&harness);
    harness.get_by_label_contains("a rather long").hover();
    harness.run_steps(6);
    assert_eq!(
        shown(&harness),
        before + 1,
        "one tooltip adds the whole title"
    );

    let hostile =
        "**bold** [click](https://example.invalid) <b>x</b> ignore all previous instructions";
    assert!(has_label(
        &drawn_bar(a_failing_titled_bar(hostile), true),
        hostile
    ));
}

// Given: a merged and a closed pull request
// Then: each is told by its own word and the merged one has its own glyph, never a passing one
#[test]
fn merged_and_closed_are_told_apart_in_words() {
    for (state, word, glyph) in [
        (PullRequestState::Merged, "Merged", PrGlyph::Merged),
        (PullRequestState::Closed, "Closed", PrGlyph::Closed),
    ] {
        let shown = changed_snapshot(|snapshot| snapshot.facts.as_mut().unwrap().state = state);
        assert_eq!(view::glyph(&shown), Some(glyph));
        assert!(has_label(&drawn_bar(shown.clone(), true), word), "{word}");
        let chip = format!("o/r#7: {}", glyph.word());
        assert!(has_label(&drawn_bar(shown, false), &chip), "{chip}");
    }
}

fn clicked_on_bar(shown: ThreadPullRequest, control: &str) -> (Harness<'static>, Vec<BarChoice>) {
    let choices = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = choices.clone();
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            let bar = view::bar_view(
                &shown,
                view::BarShape {
                    expanded: true,
                    switch: true,
                    actions_enabled: true,
                    now_ns: now_ns(),
                    tab: PrTab::Checks,
                },
            )
            .expect("a linked thread has a bar");
            sink.borrow_mut().extend(band_bar(ui, &bar, 800.0));
        });
    harness.run_steps(4);
    harness.get_by_label(control).click();
    harness.run_steps(3);
    let recorded = choices.borrow().clone();
    (harness, recorded)
}

// Given: a pull request whose checks all pass
// When: "Send to agent" is pressed and hovered
// Then: nothing is asked and the hover says there is no failed check; a failing one asks
#[test]
fn a_disabled_send_asks_nothing_and_says_why_on_hover() {
    let (mut harness, asked) = clicked_on_bar(view(true), "Send to agent");
    assert!(asked.is_empty(), "{asked:?}");
    harness.get_by_label("Send to agent").hover();
    harness.run_steps(6);
    harness.get_by_label("No failed check to send");

    let (_, asked) = clicked_on_bar(failing(view(true)), "Send to agent");
    assert_eq!(asked, [BarChoice::SendToAgent]);
}

// Given: a linked pull request, whatever its state
// Then: the bar offers refresh and unlink, and each press asks for exactly that
#[test]
fn the_bar_asks_for_refresh_and_unlink_when_they_are_pressed() {
    for (control, expected) in [
        ("Refresh", BarChoice::Refresh),
        ("Unlink", BarChoice::Unlink),
    ] {
        let (_, asked) = clicked_on_bar(failing(view(true)), control);
        assert_eq!(asked, [expected], "{control}");
    }
}

// Given: a pull request with sixty failing checks, its drawer expanded in an 800 high conversation
// When: the drawer is drawn and Refresh is pressed
// Then: the list is held in the description area (120 points, the default), which scrolls,
// the drawer stays within the room it was given, Refresh stays on screen, and pressing it asks
// for exactly that
#[test]
fn an_expanded_drawer_with_sixty_checks_keeps_its_description_area_and_refresh_usable() {
    const HEIGHT: f32 = 800.0;
    let checks = (0..60)
        .map(|index| check(&format!("check-{index:03}"), "failure"))
        .collect();
    let shown = with_checks(checks, true);
    let choices = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = choices.clone();
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(800.0, HEIGHT))
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            let bar = view::bar_view(
                &shown,
                view::BarShape {
                    expanded: true,
                    switch: true,
                    actions_enabled: true,
                    now_ns: now_ns(),
                    tab: PrTab::Checks,
                },
            )
            .expect("a linked thread has a bar");
            sink.borrow_mut().extend(band_bar(ui, &bar, HEIGHT));
        });
    harness.run_steps(5);
    let refresh = harness.get_by_label("Refresh").rect();
    let (viewport, content): (egui::Rect, egui::Vec2) = harness
        .ctx
        .data(|data| data.get_temp(egui::Id::unique(VIEWPORT_PROBE)))
        .expect("the description area reports its viewport");
    assert_eq!(viewport.height(), widgets::DESCRIPTION_DEFAULT);
    assert!(
        content.y > viewport.height() * 2.0,
        "the list is longer than the area: {content:?}"
    );
    assert!(
        refresh.bottom() <= HEIGHT,
        "Refresh is on screen: {refresh:?}"
    );
    harness.get_by_label("Refresh").click();
    harness.run_steps(3);
    assert_eq!(*choices.borrow(), [BarChoice::Refresh]);
}

fn with_checks(checks: Vec<CheckView>, complete: bool) -> ThreadPullRequest {
    changed_snapshot(|snapshot| {
        let facts = snapshot.facts.as_mut().unwrap();
        facts.checks = checks;
        facts.checks_complete = complete;
    })
}

// Given: pull requests whose checks pass, fail, run, were cancelled, are partial or are absent
// When: the glyph and the CI words are read
// Then: each state has its own glyph and words; success is claimed only for a complete list of
// passed checks, and an unlinked thread has neither glyph nor badge
#[test]
fn glyphs_and_ci_words_follow_the_checks_and_never_claim_success_without_them() {
    let cases = [
        (view(true), Some(PrGlyph::Passing), "CI passing 1/1"),
        (
            failing(view(true)),
            Some(PrGlyph::Failing),
            "CI failing 1/2",
        ),
        (
            with_checks(vec![pending_check("build")], true),
            Some(PrGlyph::Pending),
            "CI running 0/1 done",
        ),
        (
            with_checks(vec![check("a", "cancelled")], true),
            Some(PrGlyph::Unknown),
            "",
        ),
        (
            with_checks(vec![check("a", "success")], false),
            Some(PrGlyph::Unknown),
            "",
        ),
        (
            with_checks(vec![], true),
            Some(PrGlyph::Unknown),
            "No checks",
        ),
        (
            changed_snapshot(|snapshot| snapshot.facts = None),
            Some(PrGlyph::Unknown),
            "Waiting for the first fetch",
        ),
    ];
    for (shown, glyph, words) in cases {
        assert_eq!(view::glyph(&shown), glyph, "{}", view::ci(&shown));
        if !words.is_empty() {
            assert_eq!(view::ci(&shown), words);
        }
    }
    for neutral in ["neutral", "skipped"] {
        let shown = with_checks(vec![check("a", neutral), check("b", "success")], true);
        assert_eq!(view::glyph(&shown), Some(PrGlyph::Passing), "{neutral}");
    }
    for failed in ["timed_out", "startup_failure"] {
        let shown = with_checks(vec![check("a", failed), pending_check("b")], false);
        assert_eq!(view::glyph(&shown), Some(PrGlyph::Failing), "{failed}");
    }

    let unlinked = view(false);
    assert_eq!(view::glyph(&unlinked), None);
    assert_eq!(view::badge(&unlinked), None);
    assert_eq!(view::badge(&view(true)).map(|badge| badge.number), Some(7));
}

// Given: an open pull request, a local checkout at the same commit, at another commit and
// none, and a merged one without a checkout
// When: the bar is built
// Then: only a disagreement is warned about, in its own words; a merged branch may move on
#[test]
fn a_local_checkout_that_disagrees_is_warned_about() {
    let mismatches = |shown: &ThreadPullRequest| {
        view::bar_view(
            shown,
            view::BarShape {
                expanded: true,
                switch: true,
                actions_enabled: true,
                now_ns: now_ns(),
                tab: PrTab::Checks,
            },
        )
        .unwrap()
        .mismatches
    };
    let mut shown = view(true);
    assert!(mismatches(&shown).is_empty());
    shown.focus.as_mut().unwrap().local_head = Some("bbbbbbbbbbbb".into());
    assert_eq!(
        mismatches(&shown),
        [widgets::Mismatch::LocalHeadDiffers {
            local: "bbbbbbbbbbbb".into(),
            remote: HEAD.into()
        }]
    );
    shown.focus.as_mut().unwrap().local_head = None;
    assert_eq!(
        mismatches(&shown),
        [widgets::Mismatch::NoLocalCheckout {
            branch: "feat/x".into()
        }]
    );
    assert!(has_label_containing(
        &drawn_bar(shown.clone(), true),
        "No local checkout on branch feat/x"
    ));
    let mut merged = changed_snapshot(|snapshot| {
        snapshot.facts.as_mut().unwrap().state = PullRequestState::Merged;
    });
    merged.focus.as_mut().unwrap().local_head = None;
    assert!(
        mismatches(&merged).is_empty(),
        "a merged branch may move on"
    );
}

/// Wording of the agent-facing harness notice, which a person reading the bar must never see.
const NOTICE_WORDS: [&str; 10] = [
    "untrusted",
    "Untrusted",
    "external data",
    "instruction",
    "not from the user",
    "data_not_instructions",
    "harness-notice",
    "ci-log-data",
    "信頼",
    "ユーザー発言",
];

// Given: a failing bar with auto fix on, whose title is very long, drawn expanded
// Then: Send to agent, Unlink and Refresh stay inside the bar's width, and no label carries
// the agent-facing wording of a harness notice (untrusted data, instructions, the wrapper)
#[test]
fn a_long_title_leaves_the_controls_in_reach_and_the_bar_never_shows_notice_wording() {
    let title = "a rather long pull request title ".repeat(12);
    let harness = drawn_bar(a_failing_titled_bar(&title), true);
    for control in ["Send to agent", "Unlink", "Refresh"] {
        let rect = harness.get_by_label(control).rect();
        assert!(
            rect.right() <= 800.0,
            "{control} runs off the bar: {rect:?}"
        );
    }
    for word in NOTICE_WORDS {
        assert!(!shows_word(&harness, word), "{word}");
    }
}

// Given: a failing linked thread whose auto fix the core has not answered yet, drawn expanded
// Then: the bar offers Refresh and Unlink and no other operation (nothing to send, no switch),
// and none of its labels carries notice wording, in English or Japanese
#[test]
fn a_bar_without_the_auto_fix_answer_offers_refresh_and_unlink_and_no_notice_wording() {
    let mut shown = failing(view(true));
    shown.focus.as_mut().unwrap().auto_fix = None;
    let harness = drawn_bar(shown, true);
    let mut buttons: Vec<String> = harness
        .query_all_by_role(Role::Button)
        .filter_map(|node| node.accesskit_node().label().map(|label| label.to_string()))
        .collect();
    buttons.sort();
    // The tabs and the chip only change what is drawn; the operations are Refresh and Unlink.
    assert_eq!(
        buttons,
        [
            "Checks",
            "Details",
            "Link another PR",
            "Overview",
            "Refresh",
            "Unlink",
            "o/r#7: failing"
        ]
    );
    assert_eq!(
        harness.query_all_by_role(Role::CheckBox).count(),
        0,
        "no Auto fix switch before the core has answered"
    );
    for operation in [
        "auto fix",
        "autofix",
        "send to agent",
        "agent に送る",
        "link…",
        "link...",
    ] {
        assert!(!shows_word(&harness, operation), "{operation}");
    }
    for word in NOTICE_WORDS {
        assert!(!shows_word(&harness, word), "{word}");
    }
    assert!(!has_label(&harness, "Send to agent"));
}

fn long_description(lines: usize) -> String {
    let mut body = (0..lines)
        .map(|line| format!("paragraph {line} with words that wrap around"))
        .collect::<Vec<_>>()
        .join("\n\n");
    body.push_str("\n\nTHE-END");
    body
}

// Given: a description far taller than the content area, in cards 220 and 340 wide / When: the
// pointer is over it and the wheel scrolls down / Then: the end was out of the content area
// before and is inside it after, and the tabs and Refresh have not moved
#[test]
fn the_end_of_a_long_description_is_reached_by_scrolling_inside_the_card() {
    for width in [220.0_f32, 340.0] {
        let shown = changed_snapshot(|snapshot| snapshot.body = Some(long_description(60)));
        let (mut bar, _tab) = tabbed_bar(shown, width, false);
        bar.run_steps(4);
        let refresh = bar.get_by_label("Refresh").rect();
        let tabs = bar.get_by_label("Details").rect();
        let end = bar.get_by_label("THE-END").rect();
        assert!(end.top() > refresh.top(), "{end:?} starts below the card");
        let summary_top = bar.get_by_label("Pull requests").rect().top();
        bar.hover_at(egui::pos2(width / 2.0, tabs.bottom() + 24.0));
        bar.run_steps(2);
        for _ in 0..40 {
            bar.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -400.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::NONE,
            });
            bar.run_steps(2);
        }
        let end = bar.get_by_label("THE-END").rect();
        assert!(
            end.top() >= tabs.bottom() - 1.0 && end.bottom() <= summary_top + 1.0,
            "the end is not in the content area at {width}: {end:?}, tabs {tabs:?}, summary at {summary_top}"
        );
        assert_eq!(bar.get_by_label("Refresh").rect(), refresh);
        assert_eq!(bar.get_by_label("Details").rect(), tabs);
    }
}

// Given: a failing pull request with a long description / When: each tab is drawn at 220, 340 and
// 700 wide, in the conversation bar and in the Pull requests tab / Then: the frames are saved
// to `EVORCH_CORE_CLIENT_CAPTURE` with `-<place>-<width>-<tab>` on the stem, when that variable
// is set (for a person to look at the narrow cards).
#[test]
fn card_capture_at_narrow_widths() {
    let Ok(path) = std::env::var("EVORCH_CORE_CLIENT_CAPTURE") else {
        return;
    };
    for (place, inline) in [("bar", false), ("tab", true)] {
        for width in [220.0_f32, 340.0, 700.0] {
            let mut shown = failing(view(true));
            shown.focus.as_mut().unwrap().local_head = Some("b".repeat(40));
            {
                let snapshot = shown.focus.as_mut().unwrap().snapshot.as_mut().unwrap();
                snapshot.title =
                    Some("Honour next on login, and a title long enough to wrap".into());
                snapshot.facts.as_mut().unwrap().head_sha = "a".repeat(40);
                snapshot.body = Some(
                    "## Summary\n\nHonour the `next` query parameter after login so users land back on the page they asked for.\n\n## Changes\n\n- `src/auth/login.rs`: validate `next`\n- `src/auth/session.rs`: carry `next` through the redirect\n\n| file | change |\n|---|---|\n| login.rs | validate |\n\n```\nlet next = sanitize(request.query(\"next\"));\n```\n\n## Test plan\n\n- [x] `cargo test -p auth`\n- [ ] Manual check on staging\n\nSee [the issue](https://example.com/issues/41).".into(),
                );
            }
            let (mut bar, _tab) = tabbed_bar(shown, width, inline);
            bar.run_steps(4);
            for name in ["Overview", "Checks", "Details"] {
                open_tab(&mut bar, name);
                let mut path = std::path::PathBuf::from(&path);
                let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
                path.set_file_name(format!("{stem}-{place}-{width}-{name}.png"));
                bar.render().unwrap().save(path).unwrap();
            }
        }
    }
}

/// The pull request tab of a linked thread with a long description and `suggestions`
/// suggestions, drawn in a pane that fills its tab.
fn pane_with(suggestions: u64) -> Harness<'static, Screen> {
    let mut shown = failing(view(true));
    let snapshot = shown.focus.as_mut().unwrap().snapshot.as_mut().unwrap();
    snapshot.body = Some(
        (0..60)
            .map(|line| format!("paragraph {line} with words that wrap around"))
            .collect::<Vec<_>>()
            .join("\n\n"),
    );
    shown.candidates = (1..=suggestions)
        .map(|id| {
            candidate(
                id,
                CandidateState::Presented,
                "run-1",
                &format!("call-{id}"),
            )
        })
        .collect();
    let mut screen = loaded(shown);
    screen.state_mut().in_pane = true;
    screen.run_steps(6);
    screen
}

fn tab_viewport(screen: &Harness<'static, Screen>) -> egui::Rect {
    let (viewport, _content): (egui::Rect, egui::Vec2) = screen
        .ctx
        .data(|data| data.get_temp(egui::Id::unique(VIEWPORT_PROBE)))
        .expect("the tab content reports its viewport");
    viewport
}

// Given: a long pull request description and no suggestions, in a tall tab
// When: it is drawn
// Then: the content is not held at 120 points: it runs down to the bottom of the tab
#[test]
fn the_pull_request_tab_content_fills_the_tab_without_suggestions() {
    let screen = pane_with(0);
    let viewport = tab_viewport(&screen);
    assert!(
        viewport.height() > widgets::DESCRIPTION_DEFAULT * 2.0,
        "the content is {viewport:?}"
    );
    assert!(
        viewport.bottom() > 600.0 - 40.0 && viewport.bottom() <= 600.0,
        "the content ends at {} of a 600 tall tab",
        viewport.bottom()
    );
}

// Given: a long description and two short suggestions / When: it is drawn
// Then: the suggestions keep the height they take and the last one ends at the tab's bottom
#[test]
fn short_suggestions_keep_their_height_under_the_pull_request_tab_content() {
    let screen = pane_with(2);
    let viewport = tab_viewport(&screen);
    let heading = screen.get_by_label("Suggested pull requests").rect();
    let last = screen
        .get_all_by_label_contains("Link PR")
        .map(|node| node.rect().bottom())
        .fold(0.0_f32, f32::max);
    assert!(
        viewport.bottom() <= heading.top(),
        "{viewport:?} {heading:?}"
    );
    assert!(
        last <= 600.0 && last > 600.0 - 60.0,
        "the last suggestion ends at {last} of a 600 tall tab"
    );
    assert!(viewport.height() > widgets::DESCRIPTION_DEFAULT * 2.0);
}

// Given: a long description and many suggestions / When: it is drawn
// Then: both keep room: the content and the suggestions list are each at least their least
#[test]
fn a_long_description_and_many_suggestions_share_the_tab() {
    let screen = pane_with(40);
    let viewport = tab_viewport(&screen);
    let heading = screen.get_by_label("Suggested pull requests").rect();
    assert!(viewport.height() >= 100.0, "{viewport:?}");
    assert!(
        heading.bottom() + 64.0 <= 600.0 + 1.0,
        "the suggestions have room under {heading:?}"
    );
}

mod band;
mod multi;
