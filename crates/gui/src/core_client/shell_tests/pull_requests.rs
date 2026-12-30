use super::*;
use egui::accesskit::Role;
use egui_kittest::kittest::NodeT;
use workbench_protocol::ErrorCode;
use workbench_protocol::commands::{Command, CommandReply, CommandResult};
use workbench_protocol::namespaces::pull_requests::{
    AutoFixView, CandidateState, CandidateView, CheckView, ChecksVerdict, FactsView,
    HeadAttribution, LinkDetail, LinkOrigin, LinkSummary, LinkView, PullRequestOperationKind,
    PullRequestOperationView, PullRequestRef, PullRequestState, PullRequestsCommand,
    PullRequestsQuery, PullRequestsReply, PullRequestsResult, ReviewDecision, SnapshotView,
    ThreadPullRequest,
};
use workbench_protocol::operation::{OperationState, OperationView};
use workbench_protocol::wire::UnixMillis;

use crate::panes::pull_request_widgets::INPUT_LABEL;

const LINKED: &str = "thr-1";
const HEAD: &str = "0123456789abcdef";
const INVALID_LOCATOR: &str = "not a pull request reference: o/r";

fn check(name: &str, conclusion: &str) -> CheckView {
    CheckView {
        name: name.into(),
        kind: "check_run".into(),
        status: "completed".into(),
        conclusion: Some(conclusion.into()),
    }
}

fn read_of(thread: &ThreadId, linked: bool) -> ThreadPullRequest {
    let now = crate::panes::pull_request_widgets::now_ns() / 1_000_000;
    let link = LinkView {
        pull_request: PullRequestRef {
            provider: "github".into(),
            host: "github.com".into(),
            repository: "o/r".into(),
            number: 7,
        },
        link_revision: Revision(4),
        origin: LinkOrigin::Explicit,
        linked_at: UnixMillis(0),
        source: None,
    };
    let snapshot = SnapshotView {
        facts: Some(FactsView {
            state: PullRequestState::Open,
            base_branch: "main".into(),
            head_repository: Some("o/r".into()),
            head_branch: "fix/login".into(),
            head_sha: HEAD.into(),
            checks: vec![check("lint", "success"), check("test", "failure")],
            checks_complete: true,
            review_decision: ReviewDecision::None,
        }),
        title: Some("Honour next on login".into()),
        body: Some("## Summary\n\nHonour the redirect target.\n\n- one\n- two".into()),
        diff_totals: None,
        fetched_at: Some(UnixMillis(u64::try_from(now).unwrap())),
        last_failure: None,
        consecutive_failures: 0,
    };
    ThreadPullRequest {
        thread: thread.clone(),
        tracking_enabled: true,
        lifecycle_revision: Revision(3),
        transition_seq: Sequence(1),
        links: linked
            .then(|| LinkSummary {
                link,
                title: snapshot.title.clone(),
                state: Some(PullRequestState::Open),
                fetch_failed: false,
                checks: Some(ChecksVerdict::Failing),
                unreadable: false,
            })
            .into_iter()
            .collect(),
        omitted_links: 0,
        focus: linked.then(|| LinkDetail {
            link_revision: Revision(4),
            local_head: Some(HEAD.into()),
            snapshot: Some(snapshot),
            auto_fix: Some(AutoFixView {
                enabled: false,
                globally_enabled: true,
                destination: None,
                link_revision: Some(Revision(4)),
                policy_revision: Revision(9),
                used: 0,
                reserved: 0,
                limit: 3,
                cooldown_until: None,
                stop_reason: None,
                limit_reached: false,
            }),
            head_attribution: HeadAttribution::Agent,
        }),
        candidates: vec![],
    }
}

fn link_operation_ended_in(command: &PullRequestsCommand, state: OperationState) -> FeatureReply {
    let message = matches!(state, OperationState::Failed { .. }).then(|| INVALID_LOCATOR.into());
    FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::PullRequests(
        PullRequestsResult::Operation(PullRequestOperationView {
            operation: OperationView {
                operation_id: command.operation_id().clone(),
                state,
                revision: Revision(1),
                result: None,
            },
            kind: PullRequestOperationKind::Link,
            thread: ThreadId::new("thr-2").unwrap(),
            lifecycle_revision: None,
            policy_revision: None,
            notice_id: None,
            message,
            outcome_unknown: false,
        }),
    ))))
}

type CommandAnswer<'a> = &'a dyn Fn(&PullRequestsCommand) -> Option<FeatureReply>;

impl Screen {
    fn settle_pull_requests(&mut self) -> Vec<PullRequestsCommand> {
        self.settle_pull_requests_replying_to_commands(&|_| None)
    }

    fn settle_pull_requests_replying_to_commands(
        &mut self,
        reply_to_command: CommandAnswer<'_>,
    ) -> Vec<PullRequestsCommand> {
        self.settle_pull_requests_reading(
            &|thread| read_of(thread, thread.as_str() == LINKED),
            reply_to_command,
        )
    }

    fn settle_pull_requests_reading(
        &mut self,
        read: &dyn Fn(&ThreadId) -> ThreadPullRequest,
        reply_to_command: CommandAnswer<'_>,
    ) -> Vec<PullRequestsCommand> {
        self.settle_reading(read, reply_to_command, false)
    }

    /// Answers what the pull requests ask, and with `plan` also the goal and plan reads of the
    /// execution feature from the band fixture (a goal, a plan half done, a question).
    fn settle_reading(
        &mut self,
        read: &dyn Fn(&ThreadId) -> ThreadPullRequest,
        reply_to_command: CommandAnswer<'_>,
        plan: bool,
    ) -> Vec<PullRequestsCommand> {
        self.settle_reading_with_btw(read, reply_to_command, plan, None)
    }

    /// [`Self::settle_reading`], with `btw` the answer to every side question asked.
    fn settle_reading_with_btw(
        &mut self,
        read: &dyn Fn(&ThreadId) -> ThreadPullRequest,
        reply_to_command: CommandAnswer<'_>,
        plan: bool,
        btw: Option<&str>,
    ) -> Vec<PullRequestsCommand> {
        let mut commands = Vec::new();
        for _ in 0..16 {
            self.harness.run_steps(1);
            while let Ok(action) = self.actions.try_recv() {
                let Action::Feature(FeatureAction {
                    feature,
                    tag,
                    request,
                }) = action
                else {
                    continue;
                };
                let reply = match request {
                    FeatureRequest::Query(Query::Workspace(query)) => {
                        FeatureReply::Query(Ok(QueryReply::Workspace(answer(&query))))
                    }
                    FeatureRequest::Query(Query::PullRequests(
                        PullRequestsQuery::GetThreadPullRequest { thread, .. },
                    )) => FeatureReply::Query(Ok(QueryReply::PullRequests(
                        PullRequestsReply::Thread(Box::new(read(&thread))),
                    ))),
                    FeatureRequest::Command(Command::PullRequests(command)) => {
                        let reply = reply_to_command(&command);
                        commands.push(command);
                        match reply {
                            Some(reply) => reply,
                            None => continue,
                        }
                    }
                    FeatureRequest::Query(Query::Execution(
                        workbench_protocol::namespaces::ExecutionQuery::GetBtw(get),
                    )) if btw.is_some() => FeatureReply::Query(Ok(QueryReply::Execution(
                        workbench_protocol::namespaces::ExecutionReply::Btw(Box::new(
                            super::side_commands::btw_view(&get.operation_id, "ready", btw, true),
                        )),
                    ))),
                    FeatureRequest::Query(Query::Execution(query)) if plan => {
                        match super::progress_band::reply(&query) {
                            Some(answer) => FeatureReply::Query(Ok(QueryReply::Execution(answer))),
                            None => continue,
                        }
                    }
                    _ => continue,
                };
                let mut shared = self.shared.lock().unwrap();
                shared.features.reply(feature, tag, reply);
            }
        }
        commands
    }

    fn button_enabled(&self, label: &str) -> bool {
        !self
            .harness
            .get_by_role_and_label(Role::Button, label)
            .accesskit_node()
            .is_disabled()
    }

    fn capture_with_the_pointer_away(&mut self, suffix: &str) {
        self.harness
            .event(egui::Event::PointerMoved(egui::pos2(1.0, 899.0)));
        self.harness.run_steps(2);
        self.capture(suffix);
    }

    fn open_link_dialog_for_storage_writer(&mut self) {
        self.settle_pull_requests();
        self.harness
            .get_by_label("Refactor storage writer")
            .click_secondary();
        self.harness.run_steps(2);
        // The selected thread's own tab offers "Link PR…" too; the menu's item is drawn last.
        self.harness
            .get_all_by_label("Link PR…")
            .last()
            .unwrap()
            .click();
        self.settle_pull_requests();
    }

    fn type_locator(&mut self, text: &str) {
        self.harness
            .get_by_role_and_label(Role::TextInput, INPUT_LABEL)
            .focus();
        self.harness.run_steps(2);
        self.harness
            .get_by_role_and_label(Role::TextInput, INPUT_LABEL)
            .type_text(text);
        self.harness.run_steps(2);
    }
}

// Given: thr-1, selected, links o/r#7 whose test check failed
// When: the conversation is drawn, its bar expanded, and Refresh pressed
// Then: the band above the composer holds the chip of the pull request (and no controls) until
//       the chip is pressed; its drawer then names the pull request, its state and CI,
//       expands into its tabs locally (nothing is sent: the Overview first, the facts on
//       Details, the checks on Checks), and Refresh asks the core to fetch thr-1's pull request
#[test]
fn a_linked_threads_conversation_draws_its_bar_and_refreshes_it_through_the_core() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    assert!(screen.settle_pull_requests().is_empty());
    screen.harness.get_by_label("o/r#7: failing");
    assert!(screen.harness.query_by_label("Unlink").is_none());
    assert!(screen.harness.query_by_label("CI failing 1/2").is_none());
    screen.harness.get_by_label("o/r#7: failing").click();
    assert!(screen.settle_pull_requests().is_empty());
    screen.harness.get_by_label("#7");
    screen.harness.get_by_label("Open");
    screen.harness.get_by_label("CI failing 1/2");
    screen.harness.get_by_label("Unlink");
    screen.harness.get_by_label("Honour the redirect target.");
    screen
        .harness
        .get_by_label_contains("see the Checks tab for details");
    assert!(screen.harness.query_by_label("main ← fix/login").is_none());
    screen.harness.get_by_label("Details").click();
    assert!(screen.settle_pull_requests().is_empty());
    screen.harness.get_by_label("main ← fix/login");
    screen.harness.get_by_label("Checks").click();
    assert!(screen.settle_pull_requests().is_empty());
    screen.harness.get_by_label_contains("test · failure");
    screen.capture_with_the_pointer_away("bar");
    screen.harness.get_by_label("Refresh").click();
    let commands = screen.settle_pull_requests();
    let [PullRequestsCommand::RefreshPullRequest(refresh)] = &commands[..] else {
        panic!("one refresh was expected: {commands:?}");
    };
    assert_eq!(refresh.thread.as_str(), LINKED);
}

// Given: thr-1's bar, collapsed
// When: its chip is pressed (the drawer opens) and pressed again
// Then: closing hands the drawer's height back, so the pull request row returns to where it
//       was (to the pixel grid: the panel snaps its rect to whole pixels) instead of
//       staying as tall as the open drawer
#[test]
fn closing_the_drawer_gives_back_the_height_it_took() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle_pull_requests();
    let top = |screen: &Screen, label: &str| screen.harness.get_by_label(label).rect().min.y;
    let closed = top(&screen, "Pull requests");
    screen.harness.get_by_label("o/r#7: failing").click();
    screen.settle_pull_requests();
    assert!(top(&screen, "Honour the redirect target.") < closed - 20.0);
    screen.harness.get_by_label("o/r#7: failing").click();
    screen.settle_pull_requests();
    assert!(
        screen
            .harness
            .query_by_label("Honour the redirect target.")
            .is_none()
    );
    let restored = top(&screen, "Pull requests");
    assert!(
        (restored - closed).abs() <= 1.5,
        "pull request row at {restored}, was at {closed}"
    );
}

// Given: thr-1's drawer, with auto fix off and the failing head pushed by the agent
// When: Unlink, Send to agent or the Auto fix checkbox is pressed
// Then: each sends its one command, quoting the revisions and head the core gave
#[test]
fn the_bars_actions_send_their_commands_with_the_revisions_read() {
    for label in ["Unlink", "Send to agent", "Auto fix"] {
        let mut screen = screen(egui::vec2(1440.0, 900.0));
        screen.settle_pull_requests();
        screen.harness.get_by_label("o/r#7: failing").click();
        screen.settle_pull_requests();
        assert!(
            label == "Auto fix" || screen.button_enabled(label),
            "{label}"
        );
        screen.harness.get_by_label(label).click();
        let commands = screen.settle_pull_requests();
        match (label, &commands[..]) {
            ("Unlink", [PullRequestsCommand::UnlinkPullRequest(unlink)]) => {
                assert_eq!(unlink.thread.as_str(), LINKED);
                assert_eq!(unlink.expected_revision, Revision(3));
            }
            ("Send to agent", [PullRequestsCommand::RequestManualNotice(send)]) => {
                assert_eq!(send.thread.as_str(), LINKED);
                assert_eq!(send.link_revision, Revision(4));
                assert_eq!(send.expected_head, HEAD);
            }
            ("Auto fix", [PullRequestsCommand::SetAutoFix(set)]) => {
                assert_eq!(set.thread.as_str(), LINKED);
                assert!(set.enabled);
                assert_eq!(set.link_revision, Revision(4));
                assert_eq!(set.policy_revision, Revision(9));
            }
            _ => panic!("{label} sent {commands:?}"),
        }
    }
}

#[test]
fn the_sidebar_row_shows_the_linked_pull_request_and_its_checks() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle_pull_requests();
    screen.harness.get_by_label("Pull request #7: failing");
    assert!(
        screen
            .harness
            .query_all_by_label_contains("Pull request #")
            .count()
            == 1,
        "only thr-1 is linked"
    );
}

#[test]
fn an_unlinked_threads_conversation_has_no_bar() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle_pull_requests();
    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    screen.settle_pull_requests();
    screen.harness.run_steps(2);
    assert!(screen.harness.query_by_label("CI failing 1/2").is_none());
    assert!(screen.harness.query_by_label("Unlink").is_none());
}

#[test]
fn link_pr_in_a_threads_menu_opens_the_dialog_in_the_pull_requests_tab() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.open_link_dialog_for_storage_writer();
    screen.harness.get_by_label("Link pull request");
    assert_eq!(
        screen.front_of_leaf(CoreTab::Feature(FeatureId::PullRequests)),
        CoreTab::Feature(FeatureId::PullRequests),
        "the Pull requests tab is in front"
    );
}

// Given: the "Link PR…" dialog opened from thr-2's menu
// When: a locator is typed and linked, the core refuses it, and a corrected one is linked
// Then: Link waits for text; the first link quotes thr-2's lifecycle revision and the
//       core's refusal is said in the dialog, which stays open; the second link closes it
//       without reporting it on the selected thr-1's tab
#[test]
fn the_link_dialog_sends_the_locator_says_the_cores_refusal_and_closes_once_linked() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.open_link_dialog_for_storage_writer();
    assert!(!screen.button_enabled("Link"), "nothing to link yet");

    screen.type_locator("o/r");
    assert!(screen.button_enabled("Link"));
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Link")
        .click();
    let refused = |command: &PullRequestsCommand| {
        Some(link_operation_ended_in(
            command,
            OperationState::Failed {
                code: ErrorCode::InvalidRequest,
            },
        ))
    };
    let commands = screen.settle_pull_requests_replying_to_commands(&refused);
    let [PullRequestsCommand::LinkPullRequest(link)] = &commands[..] else {
        panic!("one link was expected: {commands:?}");
    };
    assert_eq!(link.thread.as_str(), "thr-2");
    assert_eq!(link.locator, "o/r");
    assert_eq!(link.expected_revision, Revision(3));
    screen.harness.get_by_label("Link pull request");
    screen.harness.get_by_label(INVALID_LOCATOR);
    screen.capture_with_the_pointer_away("link-dialog");

    screen.type_locator("#8");
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Link")
        .click();
    let linked = |command: &PullRequestsCommand| {
        Some(link_operation_ended_in(command, OperationState::Ready))
    };
    let commands = screen.settle_pull_requests_replying_to_commands(&linked);
    let [PullRequestsCommand::LinkPullRequest(link)] = &commands[..] else {
        panic!("one link was expected: {commands:?}");
    };
    assert_eq!(link.locator, "o/r#8");
    assert!(screen.harness.query_by_label("Link pull request").is_none());
    assert!(
        screen
            .harness
            .query_by_label("Pull request linked.")
            .is_none(),
        "the selected thr-1's tab says nothing of thr-2's link"
    );
}

// Given: thr-1 selected and linked, then thr-2 selected, which links nothing
// When: the Pull requests tab is brought to the front
// Then: it shows thr-1's facts in English (state, branches, checks), then for thr-2
//       says nothing is linked and offers "Link PR…"
#[test]
fn the_pull_requests_tab_shows_the_facts_in_english() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle_pull_requests();
    shell::focus(
        &mut screen.harness.state_mut().dock,
        CoreTab::Feature(FeatureId::PullRequests),
    );
    screen.settle_pull_requests();
    let shown = |screen: &Screen, label: &str| {
        assert!(
            screen.harness.query_all_by_label_contains(label).count() > 0,
            "{label}"
        );
    };
    for label in [
        "Review: ",
        "Honour next on login",
        "Honour the redirect target.",
    ] {
        shown(&screen, label);
    }
    screen.harness.get_by_label("Details").click();
    screen.settle_pull_requests();
    for label in ["State", "main ← fix/login"] {
        shown(&screen, label);
    }
    screen.harness.get_by_label("Checks").click();
    screen.settle_pull_requests();
    for label in ["test · failure", "1 passed"] {
        shown(&screen, label);
    }
    screen.capture_with_the_pointer_away("tab");

    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    screen.settle_pull_requests();
    screen
        .harness
        .get_by_label("No pull request is linked to this thread.");
    assert!(screen.button_enabled("Link PR…"));
}

// Given: thr-1 whose root's calls are a shell result and a change, with a pull request
//        suggested by the first (call-2 of run-1), one by a call of another run that has
//        the same call id, and one by a call that is not in the conversation
// When: the group of calls is opened, and the first's Link PR is pressed
// Then: only the first call's card offers its suggestion, pressing it sends that
//       suggestion's confirmation at the revision read and leaves the card closed
#[test]
fn a_suggestion_is_offered_on_the_card_of_the_call_that_made_it() {
    let candidate = |id: u64, run: &str, call: &str| CandidateView {
        candidate_id: id,
        pull_request: PullRequestRef {
            provider: "github".into(),
            host: "github.com".into(),
            repository: "o/r".into(),
            number: 40 + id,
        },
        state: CandidateState::Presented,
        source_run_id: RunId::new(run).unwrap(),
        source_call_id: call.into(),
    };
    let read = |thread: &ThreadId| {
        let mut read = read_of(thread, false);
        read.candidates = vec![
            candidate(1, "run-1", "call-2"),
            candidate(2, "run-2", "call-2"),
            candidate(3, "run-1", "call-99"),
        ];
        read
    };
    let mut screen = screen(egui::vec2(1440.0, 1200.0));
    screen.settle_pull_requests_reading(&read, &|_| None);
    screen.harness.get_by_label("2 tool calls").click();
    screen.settle_pull_requests_reading(&read, &|_| None);
    screen.harness.get_by_label("Link PR o/r#41");
    screen.capture_with_the_pointer_away("suggestion");
    screen.harness.get_by_label("Link PR o/r#41").click();
    let commands = screen.settle_pull_requests_reading(&read, &|_| None);
    let [PullRequestsCommand::ConfirmPullRequestCandidate(confirm)] = &commands[..] else {
        panic!("one confirmation was expected: {commands:?}");
    };
    assert_eq!(confirm.candidate_id, 1);
    assert_eq!(confirm.expected_revision, Revision(3));
    assert!(
        screen.harness.query_by_label("Output").is_none(),
        "pressing a button on the card does not open it"
    );
    assert!(screen.harness.query_by_label("Link PR o/r#42").is_none());
    assert!(screen.harness.query_by_label("Link PR o/r#43").is_none());
}

/// thr-1 linking three pull requests: #9 (not fetched yet, the newest), #8 (merged) and #7 (open,
/// failing: the one the core shows first), the last one inherited from a parent.
fn read_of_three(thread: &ThreadId) -> ThreadPullRequest {
    let mut read = read_of(thread, thread.as_str() == LINKED);
    if read.links.is_empty() {
        return read;
    }
    let link = |number: u64, revision: u64, origin: LinkOrigin| {
        let mut link = read.links[0].link.clone();
        link.pull_request.number = number;
        link.link_revision = Revision(revision);
        link.origin = origin;
        link
    };
    let open = read.links[0].clone();
    let mut merged = read.links[0].clone();
    merged.link = link(8, 5, LinkOrigin::Explicit);
    merged.title = Some("Reconnect wait as a constant".into());
    merged.state = Some(PullRequestState::Merged);
    merged.checks = None;
    let fresh = LinkSummary {
        link: link(9, 6, LinkOrigin::Explicit),
        title: None,
        state: None,
        fetch_failed: false,
        checks: None,
        unreadable: false,
    };
    let mut older = open;
    older.link.origin = LinkOrigin::Inherited;
    read.links = vec![fresh, merged, older];
    read
}

// Given: thr-1 with three linked pull requests
// When: the conversation, the tab and the sidebar's badge are drawn, and a chip is pressed
// Then: the badge is the newest one with the rest counted, the bar switches between chips,
//       the tab lists every link with its origin, and pressing a chip reads that link
#[test]
fn several_linked_pull_requests_show_as_chips_a_list_and_a_counted_badge() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle_pull_requests_reading(&|thread| read_of_three(thread), &|_| None);
    shell::focus(
        &mut screen.harness.state_mut().dock,
        CoreTab::Feature(FeatureId::PullRequests),
    );
    screen.settle_pull_requests_reading(&|thread| read_of_three(thread), &|_| None);
    screen
        .harness
        .get_by_label("Pull request #9: unknown, and 2 more");
    screen.harness.get_by_label("Linked 3");
    screen.harness.get_by_label("Link another PR");
    screen.harness.get_by_label("o/r#8: merged");
    screen.harness.get_by_label("Unlink o/r#8");
    screen.harness.get_by_label("Unlink o/r#9");
    screen.harness.get_by_label("Waiting for the first fetch");
    screen.capture_with_the_pointer_away("multi");
    screen
        .harness
        .get_by_label("Pull request #9: unknown, and 2 more")
        .hover();
    screen.harness.run_steps(4);
    screen.harness.get_by_label_contains("o/r#7 \u{b7} Open");
    screen.capture("multi-hover");
}

// Given: thr-1 with thirty linked pull requests, in a narrow window
// When: the conversation is drawn
// Then: the chips are one row that scrolls sideways, the "+" stays at its end, and the
//       conversation above keeps its room
#[test]
fn thirty_linked_pull_requests_keep_the_bar_to_one_row_of_chips() {
    let mut screen = screen(egui::vec2(900.0, 700.0));
    let many = |thread: &ThreadId| {
        let mut read = read_of(thread, thread.as_str() == LINKED);
        if let Some(first) = read.links.first().cloned() {
            read.links = (0..30u64)
                .map(|i| {
                    let mut summary = first.clone();
                    summary.link.pull_request.number = 130 - i;
                    summary.link.link_revision = Revision(40 - i);
                    summary
                })
                .collect();
            if let Some(focus) = read.focus.as_mut() {
                focus.link_revision = Revision(40);
            }
        }
        read
    };
    screen.settle_pull_requests_reading(&many, &|_| None);
    screen.harness.get_by_label("Link another PR");
    screen.capture_with_the_pointer_away("many");
}

/// `read` with every check of the pull request the core shows first passing.
fn passing_read(mut read: ThreadPullRequest) -> ThreadPullRequest {
    if let Some(snapshot) = read
        .focus
        .as_mut()
        .and_then(|focus| focus.snapshot.as_mut())
        .and_then(|snapshot| snapshot.facts.as_mut())
    {
        snapshot.checks = vec![check("lint", "success"), check("test", "success")];
    }
    for summary in &mut read.links {
        if summary.checks == Some(ChecksVerdict::Failing) {
            summary.checks = Some(ChecksVerdict::Passing);
        }
    }
    read
}

fn facts_changed() -> workbench_protocol::events::UiEvent {
    use workbench_protocol::namespaces::pull_requests::{PullRequestChange, PullRequestsEvent};
    workbench_protocol::events::UiEvent::PullRequests(PullRequestsEvent::PullRequestChanged {
        thread: ThreadId::new(LINKED).unwrap(),
        pull_request: PullRequestRef {
            provider: "github".into(),
            host: "github.com".into(),
            repository: "o/r".into(),
            number: 7,
        },
        change: PullRequestChange::FactsChanged,
        link_revision: Revision(4),
        transition_seq: Sequence(2),
        notifications: vec![],
    })
}

// Given: `EVORCH_CORE_CLIENT_CAPTURE` names a file (otherwise nothing is done)
// When: the band is drawn with no pull request, with one expanded, with three of which the
// older one turns failing (so its drawer opens by itself), with no plan, at a narrow window and
// as the Web's phone column
// Then: each frame is saved with `-band-<scene>` on the stem, for a person to look at
#[test]
fn band_captures() {
    if std::env::var("EVORCH_CORE_CLIENT_CAPTURE").is_err() {
        return;
    }
    let none = |_: &PullRequestsCommand| None;
    let desktop = egui::vec2(1440.0, 900.0);

    let mut scene = screen(desktop);
    scene.settle_reading(&|thread| read_of(thread, false), &none, true);
    scene.capture_with_the_pointer_away("band-pr0");

    let mut scene = screen(desktop);
    scene.settle_reading(
        &|thread| read_of(thread, thread.as_str() == LINKED),
        &none,
        true,
    );
    scene.capture_with_the_pointer_away("band-pr1-closed");
    scene.harness.get_by_label("o/r#7: failing").click();
    scene.settle_reading(
        &|thread| read_of(thread, thread.as_str() == LINKED),
        &none,
        true,
    );
    scene.capture_with_the_pointer_away("band-pr1-open");

    let mut scene = screen(desktop);
    let failing_now = std::cell::Cell::new(false);
    let three = |thread: &ThreadId| {
        let read = read_of_three(thread);
        if failing_now.get() {
            read
        } else {
            passing_read(read)
        }
    };
    scene.settle_reading(&three, &none, true);
    scene.capture_with_the_pointer_away("band-pr3-passing");
    failing_now.set(true);
    scene
        .shared
        .lock()
        .unwrap()
        .features
        .event(&facts_changed());
    scene.settle_reading(&three, &none, true);
    scene.capture_with_the_pointer_away("band-pr3-failing-opened");

    let mut scene = screen(desktop);
    scene.settle_pull_requests();
    scene.harness.get_by_label("o/r#7: failing").click();
    scene.settle_pull_requests();
    scene.capture_with_the_pointer_away("band-noplan-open");

    let mut scene = screen(egui::vec2(760.0, 820.0));
    scene.settle_reading(&|thread| read_of_three(thread), &none, true);
    scene.harness.get_by_label("o/r#7: failing").click();
    scene.settle_reading(&|thread| read_of_three(thread), &none, true);
    scene.capture_with_the_pointer_away("band-narrow");

    let phone = egui::vec2(390.0, 844.0);
    let mut scene = super::web_shell::web_screen(
        phone,
        crate::core_client::web_shell::WebShell::default().with_route(
            crate::core_client::web_shell::Route::Conversation(ThreadId::new(LINKED).unwrap()),
        ),
    );
    scene.settle_reading(
        &|thread| read_of(thread, thread.as_str() == LINKED),
        &none,
        true,
    );
    scene.capture_with_the_pointer_away("band-compact-closed");
    scene.harness.get_by_label("o/r#7: failing").click();
    scene.settle_reading(
        &|thread| read_of(thread, thread.as_str() == LINKED),
        &none,
        true,
    );
    scene.capture_with_the_pointer_away("band-compact-open");
}

/// The panels the conversation drew in its last pass.
struct Panels {
    log: egui::Rect,
    dock: egui::Rect,
    band: egui::Rect,
    composer: egui::Rect,
}

impl Screen {
    fn panels(&self) -> Panels {
        use crate::core_client::conversation::layout_probe::{Slot, rect};
        let of = |slot| rect(&self.harness.ctx, slot);
        Panels {
            log: of(Slot::Log).expect("the log is drawn"),
            dock: of(Slot::Dock).expect("the question dock is drawn"),
            band: of(Slot::Band).expect("the band is drawn"),
            composer: of(Slot::Composer).expect("the composer is drawn"),
        }
    }

    fn handle_end(&mut self) {
        self.harness
            .get_by_role_and_label(
                Role::Splitter,
                crate::panes::pull_request_widgets::RESIZE_LABEL,
            )
            .focus();
        self.harness.run_steps(2);
        self.harness.key_press(egui::Key::End);
        self.harness.run_steps(3);
    }
}

/// thr-1 asking a question long enough to fill the dock's share, in a window of `size`.
fn screen_with_a_long_question(size: egui::Vec2) -> Screen {
    screen_from(
        size,
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            let body = (0..60)
                .map(|line| format!("Line {line} of a long question"))
                .collect::<Vec<_>>()
                .join("\n\n");
            let question: QuestionView = view(json!({
                "id": "q-1",
                "requester": {"run": "run-1", "thread": "thr-1", "root_run": "run-1"},
                "target": {"type": "user"},
                "management_revision": "1", "routing_revision": "1", "blocking": true,
                "group": {"id": "qgroup-1", "title": "Long", "index": 0, "size": 1},
                "heading": "Long",
                "body": body,
                "options": ["a", "b"],
                "revision": "2",
                "sequence": "1",
                "raised_by": {"actor": "agent", "agent_run_id": "run-1", "surface": "none"},
            }));
            shared.cache.questions.insert("q-1".into(), question);
        },
    )
}

// Given: thr-1 with a goal, a plan, one failing pull request, a question that fills the dock's
// share, and (in half the windows) a long /btw answer, drawn in a window 900 high
// When: the drawer is opened, the window is made lower, and End is pressed on the handle
// Then: in every window the log keeps 96 points above the dock, the dock keeps its share
// above the band, and the composer keeps the height it had and stays in the window; what the
// band does not fit scrolls inside it
#[test]
fn the_log_keeps_its_least_with_the_drawer_open_beside_the_dock_and_a_side_card() {
    let read = |thread: &ThreadId| read_of(thread, thread.as_str() == LINKED);
    let least = crate::panes::pull_request_widgets::LOG_MIN_HEIGHT;
    let answer = (0..40)
        .map(|line| format!("Side answer line {line}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    for btw in [None, Some(answer.as_str())] {
        let mut screen = screen_with_a_long_question(egui::vec2(1100.0, 900.0));
        screen.settle_reading_with_btw(&read, &|_| None, true, btw);
        if btw.is_some() {
            screen.send_text("/btw what changed?");
            screen.settle_reading_with_btw(&read, &|_| None, true, btw);
        }
        let composer_height = screen.panels().composer.height();
        screen.harness.get_by_label("o/r#7: failing").click();
        screen.settle_reading_with_btw(&read, &|_| None, true, btw);
        for height in [1300.0, 900.0, 700.0, 600.0, 520.0] {
            for end in [false, true] {
                screen.harness.set_size(egui::vec2(1100.0, height));
                screen.settle_reading_with_btw(&read, &|_| None, true, btw);
                if end {
                    screen.handle_end();
                    screen.settle_reading_with_btw(&read, &|_| None, true, btw);
                }
                let at = format!("btw {} at {height} (End: {end})", btw.is_some());
                let panels = screen.panels();
                assert_eq!(
                    screen
                        .harness
                        .query_all_by_label_contains("what changed?")
                        .count()
                        > 0,
                    btw.is_some(),
                    "{at}: the side card is drawn when asked for"
                );
                if end && height >= 1300.0 {
                    assert!(
                        (panels.log.height() - least).abs() <= 2.0,
                        "{at}: End takes the room up to the log's least: {:?}",
                        panels.log
                    );
                }
                assert!(
                    panels.log.height() >= least - 1.0,
                    "{at}: the log keeps its least: {:?}",
                    panels.log
                );
                assert!(
                    panels.log.bottom() <= panels.dock.top() + 1.0
                        && panels.dock.bottom() <= panels.band.top() + 1.0
                        && panels.band.bottom() <= panels.composer.top() + 1.0,
                    "{at}: log, dock, band and composer in order, apart: {:?} {:?} {:?} {:?}",
                    panels.log,
                    panels.dock,
                    panels.band,
                    panels.composer
                );
                assert!(
                    (panels.composer.height() - composer_height).abs() <= 1.0
                        && panels.composer.bottom() <= height + 1.0,
                    "{at}: the composer is whole in the window: {:?}",
                    panels.composer
                );
            }
        }
    }
}
