use super::*;
use egui_kittest::kittest::NodeT;
use workbench_protocol::commands::Command;
use workbench_protocol::namespaces::{
    ConversationCommand, ExecutionQuery, LanesCommand, LanesQuery,
};

const LANE_TITLE: &str = "↳ Auth regression tests";

fn lanes_reply(payload: serde_json::Value) -> QueryReply {
    view(json!({"type": "lanes", "payload": payload}))
}

fn lane_summary() -> serde_json::Value {
    json!({"lane_id": "lane-4", "thread_id": "thr-4", "lead_thread_id": "thr-1",
        "policy": "attached", "management_revision": "5", "brief_revision": "2",
        "objective_preview": "Cover the redirect with tests", "generation": "1",
        "start": "started", "last_activity_at": "1", "latest_report_status": "working",
        "revision": "1"})
}

/// The lane's detail as `GetLane` answers it: its lead is stopped with two notices held.
pub(super) fn held_detail() -> serde_json::Value {
    json!({
        "summary": lane_summary(),
        "latest_report": {"seq": "3", "status": "working",
            "summary": "Redirect tests written; running the suite", "needs_human": false,
            "management_revision": "5", "brief_revision": "2", "created_at": "1"},
        "delivery": {"held": true, "pending_count": 2},
        "attention": []})
}

/// A plan of one milestone, not yet done.
fn plan_progress() -> serde_json::Value {
    let zeros = json!({"pending": 0, "in_progress": 0, "completed": 0, "blocked": 0,
        "interrupted": 0});
    let mut counts = zeros.clone();
    counts["pending"] = json!(1);
    json!({"node_count": 1, "leaf_count": 1, "leaf_counts": counts, "weighted_ppm": zeros})
}

/// Answers a lanes query; the lane is listed as `detail` summarizes it.
pub(super) fn answer_lanes(query: &Query, detail: &serde_json::Value) -> QueryReply {
    let summary = detail["summary"].clone();
    match query {
        Query::Lanes(LanesQuery::ListLanes(list)) => {
            let items = if list.detached || list.lead_thread.as_str() != "thr-1" {
                vec![]
            } else {
                vec![summary]
            };
            lanes_reply(json!({"type": "lanes", "payload": {"items": items,
                "snapshot_revision": "1"}}))
        }
        Query::Lanes(LanesQuery::GetLane { .. }) => {
            lanes_reply(json!({"type": "lane", "payload": detail}))
        }
        Query::Lanes(LanesQuery::GetThreadLaneManagement { thread_id }) => {
            assert_eq!(thread_id.as_str(), "thr-4");
            lanes_reply(json!({"type": "lane_management", "payload": {
                "lane_id": "lane-4", "thread_id": "thr-4", "lead_thread_id": "thr-1",
                "policy": "attached", "management_revision": "5", "lead_execution": "stopped"}}))
        }
        Query::Lanes(LanesQuery::GetLaneClosePreview { .. }) => {
            lanes_reply(json!({"type": "lane_close_preview", "payload": {
                "lane_id": "lane-4", "thread_id": "thr-4",
                "objective": "Cover the redirect with tests",
                "acceptance_criteria": ["A `next` inside the site is honoured",
                    "An invalid `next` falls back to /home"],
                "brief_revision": "2", "management_revision": "5", "request_revision": "6",
                "open_question_count": 1, "running": true}}))
        }
        Query::Execution(ExecutionQuery::ListRunDetails(_)) => view(json!({"type": "execution",
            "payload": {"type": "run_details", "payload": {"items": [{
                "summary": {"id": "run-1", "thread": "thr-1", "role": "orchestrator",
                    "phase": "running", "revision": "1"},
                "name": "run-1", "lifecycle": "active", "source": "live", "child_count": 0,
                "revision": "1"}], "snapshot_revision": "1"}}})),
        Query::Lanes(LanesQuery::ListLeadAttention(_)) => {
            lanes_reply(json!({"type": "lead_attention", "payload": {"groups": []}}))
        }
        Query::Lanes(LanesQuery::ListLaneRecordIssues(_)) => lanes_reply(json!({
            "type": "lane_record_issues",
            "payload": {"items": [], "snapshot_revision": "1"}})),
        Query::Execution(ExecutionQuery::GetConversationPlan(q)) => view(json!({
            "type": "execution", "payload": {"type": "conversation_plan", "payload": {
            "thread": q.thread, "plan_id": "plan-1", "revision": "1",
            "progress": plan_progress(), "updated_at_unix_ms": null, "lane_leaves": 1}}})),
        Query::Execution(ExecutionQuery::ReadConversationPlanTree(_)) => view(json!({
            "type": "execution", "payload": {"type": "conversation_plan_tree", "payload": {
            "plan_id": "plan-1", "revision": "1", "progress": plan_progress(),
            "nodes": [], "next_cursor": null}}})),
        other => panic!("the lanes test does not answer {other:?}"),
    }
}

impl Screen {
    fn settle_lanes(&mut self) -> (Vec<Query>, Vec<Action>) {
        self.settle_lanes_with(&held_detail())
    }

    /// Answers the workspace and lanes queries, the lane's `GetLane` with `detail`, for a
    /// fixed number of frames; returns the lanes queries asked and the other actions.
    pub(super) fn settle_lanes_with(
        &mut self,
        detail: &serde_json::Value,
    ) -> (Vec<Query>, Vec<Action>) {
        let (mut asked, mut others) = (Vec::new(), Vec::new());
        for (tag, query) in HELD_LANE_QUERIES.take() {
            let reply = FeatureReply::Query(Ok(answer_lanes(&query, detail)));
            let mut shared = self.shared.lock().unwrap();
            shared.features.reply(FeatureId::Lanes, tag, reply);
            asked.push(query);
        }
        for _ in 0..12 {
            self.harness.run_steps(1);
            while let Ok(action) = self.actions.try_recv() {
                match action {
                    Action::Feature(FeatureAction {
                        feature: FeatureId::Workspace,
                        tag,
                        request: FeatureRequest::Query(Query::Workspace(query)),
                    }) => {
                        let reply = FeatureReply::Query(Ok(QueryReply::Workspace(answer(&query))));
                        let mut shared = self.shared.lock().unwrap();
                        shared.features.reply(FeatureId::Workspace, tag, reply);
                    }
                    Action::Feature(FeatureAction {
                        feature: FeatureId::Lanes,
                        tag,
                        request: FeatureRequest::Query(query),
                    }) => {
                        let reply = FeatureReply::Query(Ok(answer_lanes(&query, detail)));
                        let mut shared = self.shared.lock().unwrap();
                        shared.features.reply(FeatureId::Lanes, tag, reply);
                        asked.push(query);
                    }
                    other => others.push(other),
                }
            }
        }
        (asked, others)
    }

    fn open_lane_menu(&mut self) {
        self.settle();
        self.harness.get_by_label(LANE_TITLE).click_secondary();
        self.harness.run_steps(2);
    }
}

fn lanes_commands(actions: &[Action]) -> Vec<&LanesCommand> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Feature(FeatureAction {
                feature: FeatureId::Lanes,
                request: FeatureRequest::Command(Command::Lanes(command)),
                ..
            }) => Some(command),
            _ => None,
        })
        .collect()
}

// Given: thr-4, a lane its lead thr-1 manages
// When: its row's menu opens, the lane is read, and Detach lane is chosen, and the core
//       refuses it
// Then: the menu says it reads the lane, then offers the lane's operations as the embedded
//       workbench does, and the detach names the revision the core listed; its refusal is said
//       under the projects, where it was chosen
#[test]
fn a_lane_threads_menu_reads_its_lane_and_detaches_it_at_the_listed_revision() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.open_lane_menu();
    screen.harness.get_by_label("Reading lane…");
    let (asked, _) = screen.settle_lanes();
    assert!(asked.iter().any(|query| matches!(query,
        Query::Lanes(LanesQuery::ListLanes(list)) if list.lead_thread.as_str() == "thr-1")));
    for label in [
        "Report milestones (attached)",
        "Report completion only (summary)",
        "Detach lane",
        "Close by human decision…",
        "Discard…",
        "Rename…",
        "Copy thread ID",
    ] {
        screen.harness.get_by_label(label);
    }
    assert!(screen.harness.query_by_label("Reading lane…").is_none());

    screen.harness.get_by_label("Detach lane").click();
    let (_, others) = screen.settle_lanes();
    let [LanesCommand::ManageLane(manage)] = lanes_commands(&others)[..] else {
        panic!("one lane command was expected: {}", others.len());
    };
    assert_eq!(manage.request.lane_id.as_str(), "lane-4");
    assert_eq!(manage.request.expected_management_revision, Revision(5));
    assert!(matches!(
        manage.request.action,
        workbench_protocol::lane_management::LaneManagementAction::Detach
    ));

    let refusal = crate::core_client::features::FeatureError::new("the lane changed")
        .with_code(workbench_protocol::errors::ErrorCode::StaleRevision);
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Lanes,
        command_tag(&others),
        FeatureReply::Command(Err(refusal)),
    );
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Detach lane: the lane changed");
}

// Given: thr-2, a thread that is no lane
// When: its row's menu opens
// Then: it offers no lane item and reads nothing of the lanes beyond what the rows asked
#[test]
fn a_thread_that_is_no_lane_has_no_lane_items() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.settle_lanes();
    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click_secondary();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Rename…");
    let (asked, _) = screen.settle_lanes();
    assert!(asked.is_empty());
    assert!(screen.harness.query_by_label("Reading lane…").is_none());
    assert!(screen.harness.query_by_label("Detach lane").is_none());
}

// Given: thr-4's menu, its lane read
// When: Close by human decision… is chosen
// Then: the Lanes tab comes to the front and draws the confirmation, which reads the lane's
//       preview from the core
#[test]
fn a_close_chosen_from_a_lane_threads_menu_opens_the_confirmation_in_the_lanes_tab() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.open_lane_menu();
    screen.settle_lanes();
    screen
        .harness
        .get_by_label("Close by human decision…")
        .click();
    let (asked, others) = screen.settle_lanes();
    assert!(
        asked.iter().any(|query| matches!(query,
        Query::Lanes(LanesQuery::GetLaneClosePreview { lane_id }) if lane_id.as_str() == "lane-4"))
    );
    assert!(
        lanes_commands(&others).is_empty(),
        "opening records nothing"
    );
    screen.harness.get_by_label("Close lane (unverified)");
    screen.harness.get_by_label("Auth regression tests");
    screen
        .harness
        .get_by_label(crate::panes::lane_widgets::NO_READY_WARNING);
    screen
        .harness
        .get_by_label(crate::panes::lane_widgets::RUNNING_WARNING);
    screen
        .harness
        .get_by_label("1 question from this lane is still unanswered. It stays open.");
    screen.capture("close-dialog");
    let dock = &screen.harness.state().dock;
    let path = dock
        .find_tab(&CoreTab::Feature(FeatureId::Lanes))
        .expect("the Lanes tab");
    let leaf = dock.leaf(path.node_path()).expect("a leaf");
    assert_eq!(
        leaf.tabs[leaf.active.0],
        CoreTab::Feature(FeatureId::Lanes),
        "the Lanes tab is in front"
    );
}

// Given: thr-4, whose lead is stopped with two notices held
// When: thr-4 is selected, and Continue lead is pressed on its card
// Then: the card under the header says the notices are held and, as a stopped lead is
//       continued rather than resumed, offers Continue lead but no Resume notifications;
//       continuing sends the lead's Continue
#[test]
fn a_lane_threads_conversation_shows_its_card_and_continues_a_stopped_lead() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.harness.get_by_label(LANE_TITLE).click();
    screen.settle_lanes();
    screen.harness.get_by_label("lane · attached");
    screen.harness.get_by_label("Lead stopped · 2 held");
    screen.harness.get_by_label("working");
    screen
        .harness
        .get_by_label("#3 Redirect tests written; running the suite");
    assert!(
        screen
            .harness
            .query_by_label("Resume notifications")
            .is_none()
    );
    screen.capture("conversation");

    screen.harness.get_by_label("Continue lead").click();
    let (_, others) = screen.settle_lanes();
    let continued = others.iter().find_map(|action| match action {
        Action::Command {
            command: Command::Conversation(ConversationCommand::ContinueChat(chat)),
            ..
        } => Some(chat),
        _ => None,
    });
    let chat = continued.expect("the lead is continued");
    assert_eq!(chat.thread.as_str(), "thr-1");
    assert_eq!(chat.project.as_str(), "proj-1");
}

// Given: thr-4, whose lead thr-1 is stopped, and a Continue refusal recorded for thr-1
// When: thr-4's conversation is drawn, and again with a refusal recorded for another thread
// Then: the card says the lead's Continue was refused, with the reason, and still offers
//       Continue lead as before; a refusal of an unrelated thread shows nowhere
#[test]
fn a_refused_continue_of_the_lead_is_shown_on_the_card_which_still_offers_the_button() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.harness.get_by_label(LANE_TITLE).click();
    screen.settle_lanes();
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.continue_outcomes.insert(
            "thr-2".into(),
            (1, Some("the other thread's reason".into())),
        );
    }
    screen.harness.run_steps(2);
    assert!(
        screen
            .harness
            .query_by_label_contains("the other thread's reason")
            .is_none()
    );

    {
        let mut shared = screen.shared.lock().unwrap();
        shared
            .continue_outcomes
            .insert("thr-1".into(), (2, Some("its SDK session ended".into())));
    }
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label("Continue lead was refused: its SDK session ended");
    let button = screen.harness.get_by_label("Continue lead");
    assert!(!button.accesskit_node().is_disabled());
}

fn command_tag(actions: &[Action]) -> u64 {
    actions
        .iter()
        .find_map(|action| match action {
            Action::Feature(FeatureAction {
                feature: FeatureId::Lanes,
                tag,
                request: FeatureRequest::Command(_),
            }) => Some(*tag),
            _ => None,
        })
        .expect("a lanes command")
}

fn is_close_dialog_open(screen: &Screen, title: &str) -> bool {
    screen
        .harness
        .query_by_role_and_label(egui::accesskit::Role::Label, title)
        .is_some()
}

// Given: thr-4's menu, its lane read
// When: Discard… is chosen and cancelled, then chosen again from the Lanes tab it brought
//       forward, a reason typed and confirmed
// Then: cancelling sends nothing; the discard is sent as a discard naming the revisions the
//       preview read and the reason, and the core's answer is said in the legacy words
#[test]
fn a_discard_from_a_lane_threads_menu_is_cancelled_or_sent_with_its_reason() {
    use egui::accesskit::Role;
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.open_lane_menu();
    screen.settle_lanes();
    screen.harness.get_by_label("Discard…").click();
    screen.settle_lanes();
    assert!(is_close_dialog_open(&screen, "Discard lane"));
    screen
        .harness
        .get_by_label(crate::panes::lane_widgets::MEANING);
    // No claim of completion: the Ready warning belongs to closing as done.
    assert!(
        screen
            .harness
            .query_by_label(crate::panes::lane_widgets::NO_READY_WARNING)
            .is_none()
    );
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Cancel")
        .click();
    let (_, others) = screen.settle_lanes();
    assert!(
        lanes_commands(&others).is_empty(),
        "a cancel records nothing"
    );
    assert!(!is_close_dialog_open(&screen, "Discard lane"));

    // The Lanes tab stays in front: its row offers the same Discard….
    screen.harness.get_by_label("Discard…").click();
    screen.settle_lanes();
    assert!(
        screen
            .harness
            .get_by_role_and_label(Role::Button, "Discard lane")
            .accesskit_node()
            .is_disabled(),
        "a reason is required first"
    );
    screen
        .harness
        .get_by_role_and_label(Role::TextInput, crate::panes::lane_widgets::NOTE_LABEL)
        .focus();
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_role_and_label(Role::TextInput, crate::panes::lane_widgets::NOTE_LABEL)
        .type_text("superseded by the session work");
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Discard lane")
        .click();
    let (queries, others) = screen.settle_lanes();
    assert_eq!(
        queries
            .iter()
            .filter(|query| matches!(query, Query::Lanes(LanesQuery::GetLaneClosePreview { .. })))
            .count(),
        1,
        "the lane is read once more before the close is sent"
    );
    let [LanesCommand::CloseLane(close)] = lanes_commands(&others)[..] else {
        panic!("one close was expected: {}", others.len());
    };
    assert_eq!(close.lane_id.as_str(), "lane-4");
    assert_eq!(
        close.kind,
        workbench_protocol::lane_management::HumanLaneCloseKind::Discard
    );
    assert_eq!(close.expected_management_revision, Revision(5));
    assert_eq!(close.expected_request_revision, Revision(6));
    assert_eq!(close.note, "superseded by the session work");

    let reply = serde_json::from_value(json!({"disposition": "accepted", "result": {
        "type": "lanes", "payload": {"type": "closed", "payload": {"lane_id": "lane-4",
        "close_id": "close-1", "kind": "discarded", "management_revision": "6",
        "request_revision": "7", "already_closed": false}}}}))
    .expect("a close reply");
    let tag = command_tag(&others);
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Lanes,
        tag,
        FeatureReply::Command(Ok(reply)),
    );
    screen.settle_lanes();
    screen
        .harness
        .get_by_label("Lane ended: discarded. No run was stopped and nothing was deleted.");
    assert!(!is_close_dialog_open(&screen, "Discard lane"));
}

// Given: thr-1, the lead of lane-4, selected
// When: the Lanes tab is brought forward, the lane is expanded, and its policy is changed
// Then: the board lists the lane in English with its badges and the operations the embedded
//       workbench offers, expands its detail in place, and the policy change names the listed
//       revision
#[test]
fn the_lanes_tab_lists_a_leads_lanes_in_english_and_opens_one() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    shell::focus(
        &mut screen.harness.state_mut().dock,
        CoreTab::Feature(FeatureId::Lanes),
    );
    screen.settle_lanes();
    for label in [
        "Cover the redirect with tests",
        "working",
        "lane · attached",
        "Detach lane",
        "Close by human decision…",
        "Discard…",
    ] {
        screen.harness.get_by_label(label);
    }
    assert!(
        screen
            .harness
            .query_by_label("This thread manages no lanes.")
            .is_none()
    );

    screen
        .harness
        .get_by_role_and_label(
            egui::accesskit::Role::Button,
            "Cover the redirect with tests",
        )
        .click();
    screen.settle_lanes();
    // The detail is headed by the objective, and the lane's id and revisions are on hover.
    screen
        .harness
        .get_by_role_and_label(
            egui::accesskit::Role::Label,
            "Cover the redirect with tests",
        )
        .hover();
    screen.harness.run_steps(4);
    screen
        .harness
        .get_by_label("lane-4 · management revision 5 · brief revision 2 · generation 1");
    for label in [
        "started",
        "Report milestones (attached)",
        "Report completion only (summary)",
    ] {
        screen.harness.get_by_label(label);
    }
    screen.harness.get_by_label("Open lane");
    screen.harness.get_by_label("Resume notifications");
    // The lead's own conversation already continues it: the tab offers no Continue lead.
    assert!(screen.harness.query_by_label("Continue lead").is_none());
    screen.capture("tab");

    // The detail takes the height; the list above it is short, and the button is scrolled to.
    screen
        .harness
        .get_by_label("Report completion only (summary)")
        .scroll_to_me();
    screen.harness.run_steps(6);
    screen
        .harness
        .get_by_label("Report completion only (summary)")
        .click();
    let (_, others) = screen.settle_lanes();
    let [LanesCommand::ManageLane(manage)] = lanes_commands(&others)[..] else {
        panic!("one lane command was expected: {}", others.len());
    };
    assert_eq!(manage.request.expected_management_revision, Revision(5));
    assert!(matches!(
        manage.request.action,
        workbench_protocol::lane_management::LaneManagementAction::SetPolicy {
            policy: workbench_protocol::lane_management::ManagedLanePolicy::Summary
        }
    ));
}

// Given: thr-1, the lead of lane-4, selected in the default layout, its board in front with
//        the lane expanded
// When: Open lane is pressed
// Then: thr-4 is selected and its conversation is in front of the board
#[test]
fn open_lane_on_the_board_brings_the_lanes_conversation_forward() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    let board = CoreTab::Feature(FeatureId::Lanes);
    shell::focus(&mut screen.harness.state_mut().dock, board);
    screen.settle_lanes();
    screen
        .harness
        .get_by_role_and_label(
            egui::accesskit::Role::Button,
            "Cover the redirect with tests",
        )
        .click();
    screen.settle_lanes();

    screen.harness.get_by_label("Open lane").scroll_to_me();
    screen.harness.run_steps(6);
    screen.harness.get_by_label("Open lane").click();
    screen.settle_lanes();

    let state = screen.harness.state();
    assert_eq!(state.selected.as_ref().map(ThreadId::as_str), Some("thr-4"));
    let path = state
        .dock
        .find_tab(&CoreTab::Conversation)
        .expect("the Conversation tab");
    let leaf = state.dock.leaf(path.node_path()).unwrap();
    assert!(leaf.tabs.contains(&board), "the board shares its leaf");
    assert_eq!(leaf.tabs[leaf.active.0], CoreTab::Conversation);
}

// Given: thr-4, whose lane wants attention for a question and a paused wake, its lead
//        running and its latest Report blocked on a person
// When: thr-4 is selected
// Then: the card names each attention item as the Notifications section words it, offers
//       Resume notifications for the paused wake but no Continue lead, and shows the Report
#[test]
fn a_lane_card_names_what_wants_attention_and_offers_the_operation_that_clears_it() {
    let mut summary = lane_summary();
    summary["latest_report_status"] = json!("blocked");
    let detail = json!({
    "summary": summary,
    "latest_report": {"seq": "4", "status": "blocked",
        "summary": "Which fixture user should the tests log in as?", "needs_human": true,
        "management_revision": "5", "brief_revision": "2", "created_at": "1"},
    "delivery": {"held": false, "pending_count": 0},
    "attention": [
        {"tag": "question_pending", "summary": "Which fixture user?", "revision": "1",
            "since": "1", "available_actions": ["answer", "route_to_user"]},
        {"tag": "wake_suppressed", "summary": "3 notices in a row woke no progress",
            "revision": "1", "since": "1", "available_actions": ["resume"]},
    ]});
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.harness.get_by_label(LANE_TITLE).click();
    screen.settle_lanes_with(&detail);
    screen.harness.get_by_label("blocked");
    // The question is left to the dock and the Lanes tab.
    assert!(
        screen
            .harness
            .query_by_label("Question: Which fixture user?")
            .is_none()
    );
    screen
        .harness
        .get_by_label("Wake paused: 3 notices in a row woke no progress");
    screen
        .harness
        .get_by_label("#4 Which fixture user should the tests log in as?");
    assert!(screen.harness.query_all_by_label("Needs you").count() >= 1);
    assert!(
        screen
            .harness
            .query_by_label_contains("Lead stopped")
            .is_none()
    );
    assert!(screen.harness.query_by_label("Continue lead").is_none());

    screen.harness.get_by_label("Resume notifications").click();
    let (_, others) = screen.settle_lanes_with(&detail);
    let [LanesCommand::ResumeLaneDeliveries(resume)] = lanes_commands(&others)[..] else {
        panic!("one resume was expected: {}", others.len());
    };
    assert_eq!(resume.lane_id.as_str(), "lane-4");
    assert_eq!(resume.expected_management_revision, Revision(5));
    assert_eq!(resume.lead_thread_id.as_str(), "thr-1");
    assert_eq!(resume.expected_lead_root_run_id.as_str(), "run-1");
}

// Given: thr-4, whose lane has more questions than the lead may have open, and one whose
//        notices are held and whose lead is stalled
// When: thr-4 is selected
// Then: the card names the limit and the held notices, leaves the stall to the Lanes tab, and
//       offers no way to resume or retry, since nothing
//       here can lift a question limit
#[test]
fn a_lane_card_says_a_question_limit_and_a_stall_and_offers_no_retry() {
    let detail = json!({
    "summary": lane_summary(),
    "delivery": {"held": false, "pending_count": 0},
    "attention": [
        {"tag": "question_capacity_blocked", "summary": "8 questions are open",
            "revision": "1", "since": "1", "available_actions": []},
        {"tag": "stall", "summary": "no report for 2 hours",
            "revision": "1", "since": "1", "available_actions": []},
        {"tag": "stop_pending", "summary": "2 notices wait for the lead",
            "revision": "1", "since": "1", "available_actions": []},
    ]});
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.harness.get_by_label(LANE_TITLE).click();
    screen.settle_lanes_with(&detail);
    screen
        .harness
        .get_by_label("Question limit: 8 questions are open");
    assert!(
        screen
            .harness
            .query_by_label("Stalled: no report for 2 hours")
            .is_none()
    );
    screen
        .harness
        .get_by_label("Notices held: 2 notices wait for the lead");
    assert!(
        screen
            .harness
            .query_by_label("Resume notifications")
            .is_none()
    );
    let (_, others) = screen.settle_lanes_with(&detail);
    assert!(lanes_commands(&others).is_empty());
}

/// The lane as `ListLanes` lists it, with the close that stands, if any.
fn detail_closed(kind: Option<&str>) -> serde_json::Value {
    let mut detail = held_detail();
    if let Some(kind) = kind {
        detail["summary"]["current_close"] = json!({"close_id": "close-1", "kind": kind});
    }
    detail
}

fn close_badges(screen: &Screen) -> usize {
    screen
        .harness
        .query_all_by_label_contains("Lane close:")
        .count()
}

fn announce(screen: &mut Screen, detail: &serde_json::Value) {
    let lane = serde_json::from_value(detail["summary"].clone()).expect("a lane summary");
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&workbench_protocol::events::UiEvent::Lanes(
            workbench_protocol::namespaces::LanesEvent::LaneChanged {
                lane,
                also_for: vec![],
            },
        ));
    screen.harness.run_steps(2);
}

// Given: thr-4, a lane whose standing close the core lists, and thr-1 selected, with no
//        lane menu, Lanes tab or lane card open
// When: the sidebar is drawn
// Then: the rows asked once for the lead's lanes, and nothing else of the lanes, and thr-4's
//       row alone carries its badge
#[test]
fn a_closed_lane_threads_row_shows_its_badge_without_a_menu_a_tab_or_a_card() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let others = screen.settle();
    assert!(lanes_commands(&others).is_empty());
    assert_eq!(close_badges(&screen), 0, "nothing is shown before the read");
    let (asked, others) = screen.settle_lanes_with(&detail_closed(Some("lead_closed")));
    assert!(lanes_commands(&others).is_empty());
    assert!(
        matches!(&asked[..], [Query::Lanes(LanesQuery::ListLanes(list))]
        if list.lead_thread.as_str() == "thr-1" && !list.detached)
    );
    assert_eq!(close_badges(&screen), 1);
    screen.harness.get_by_label("Lane close: closed");
    // The Lanes tab and the lane card are not what draws it.
    assert!(screen.harness.query_by_label("Detach lane").is_none());
    assert!(
        screen
            .harness
            .query_by_label("lane \u{b7} attached")
            .is_none()
    );
    // The row keeps its title and its place.
    screen.harness.get_by_label(LANE_TITLE);
    screen.capture("sidebar-close-badge");
    let (asked, others) = screen.settle_lanes_with(&detail_closed(Some("lead_closed")));
    assert!(
        asked.is_empty() && others.is_empty(),
        "nothing is asked again"
    );
}

// Given: a lane the ledger closed, whose run does not work, with the Continue button, a
//        supplement or a notice making it work while the close stands
// When: the sidebar is drawn, then the lane's run works, then a message clears the close
// Then: the row says closed, then closed · running, then carries no badge and the run's own
//       state alone
#[test]
fn a_closed_lane_that_runs_says_so_and_a_cleared_close_leaves_no_badge() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.shared.lock().unwrap().cache.runs.insert(
        "run-4".into(),
        view(
            json!({"id": "run-4", "thread": "thr-4", "role": "orchestrator",
            "phase": "waiting_for_user", "revision": "1"}),
        ),
    );
    screen.settle_lanes_with(&detail_closed(Some("lead_closed")));
    screen.harness.get_by_label("Lane close: closed");

    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .get_mut("run-4")
        .unwrap()
        .phase = RunPhase::Running;
    screen.harness.run_steps(2);
    assert_eq!(close_badges(&screen), 1);
    screen
        .harness
        .get_by_label("Lane close: closed \u{b7} running");

    announce(&mut screen, &detail_closed(None));
    assert_eq!(close_badges(&screen), 0);
}

// Given: a lane the ledger closed in each of the three ways
// When: the sidebar is drawn
// Then: the row says closed, closed (unverified) or discarded
#[test]
fn each_kind_of_close_reads_as_its_own_word() {
    for (kind, word) in [
        ("lead_closed", "closed"),
        ("human_closed", "closed (unverified)"),
        ("discarded", "discarded"),
    ] {
        let mut screen = screen(egui::vec2(1440.0, 900.0));
        screen.settle();
        screen.settle_lanes_with(&detail_closed(Some(kind)));
        assert_eq!(close_badges(&screen), 1, "{kind}");
        screen.harness.get_by_label(&format!("Lane close: {word}"));
    }
}

// Given: lanes with no standing close, in any state the core reports
// When: the sidebar is drawn
// Then: no row carries a badge, and the lane's own states stay where they were
#[test]
fn a_lane_with_no_standing_close_and_a_plain_thread_get_no_badge() {
    for report in ["working", "ready", "blocked", "failed"] {
        let mut detail = detail_closed(None);
        detail["summary"]["latest_report_status"] = json!(report);
        let mut screen = screen(egui::vec2(1440.0, 900.0));
        screen.settle();
        screen.settle_lanes_with(&detail);
        assert_eq!(close_badges(&screen), 0, "{report}");
        screen.harness.get_by_label(LANE_TITLE);
    }
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.settle_lanes_with(&detail_closed(None));
    assert_eq!(close_badges(&screen), 0);
}

// Given: thr-4's badge shown while another thread is selected and the Lanes tab is hidden
// When: the core announces the lane without a close, then discarded, then closed again
// Then: the row follows each announcement with nothing read in between
#[test]
fn the_badge_follows_the_lane_events_without_reading_again() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.settle_lanes_with(&detail_closed(Some("human_closed")));
    screen
        .harness
        .get_by_label("Lane close: closed (unverified)");

    for (kind, word) in [
        (None, None),
        (Some("discarded"), Some("discarded")),
        (None, None),
        (Some("lead_closed"), Some("closed")),
    ] {
        announce(&mut screen, &detail_closed(kind));
        match word {
            Some(word) => {
                assert_eq!(close_badges(&screen), 1);
                screen.harness.get_by_label(&format!("Lane close: {word}"));
            }
            None => assert_eq!(close_badges(&screen), 0),
        }
        let (asked, others) = screen.settle_lanes();
        assert!(asked.is_empty() && others.is_empty());
    }
}

// Given: a lane thread whose row asked for its lane and is waiting for the answer
// When: frames go by, then the core refuses the read
// Then: the row asks once only and queues no more asks (each would repaint the window);
//       after the refusal it draws no badge and asks nothing again
#[test]
fn a_row_waiting_for_its_lane_and_one_the_core_refused_ask_no_more() {
    let queued = |screen: &Screen| {
        let mut shared = screen.shared.lock().unwrap();
        shared
            .features
            .lanes_mut()
            .map(|lanes| lanes.queued_sidebar_intents())
    };
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    assert_eq!(HELD_LANE_QUERIES.with_borrow(Vec::len), 1);
    for _ in 0..4 {
        screen.harness.run_steps(1);
        assert_eq!(queued(&screen), Some(0), "a waiting row asks no more");
    }
    assert!(
        screen.actions.try_recv().is_err(),
        "nothing more was asked while waiting"
    );
    let (tag, _) = HELD_LANE_QUERIES.with_borrow_mut(|held| held.remove(0));
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Lanes,
        tag,
        FeatureReply::Query(Err(crate::core_client::features::FeatureError::new("busy"))),
    );
    for _ in 0..4 {
        screen.harness.run_steps(1);
        assert_eq!(queued(&screen), Some(0), "a refused row asks no more");
    }
    let (asked, others) = screen.settle_lanes_with(&detail_closed(Some("lead_closed")));
    assert!(asked.is_empty() && others.is_empty());
    assert_eq!(close_badges(&screen), 0);
}

// Given: thr-4's badge shown
// When: a new session replaces the projection
// Then: the old badge is gone until the row reads the lane again, and the new answer shows
//       the close it lists
#[test]
fn a_new_session_drops_the_badge_and_the_row_reads_the_lane_again() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.settle_lanes_with(&detail_closed(Some("lead_closed")));
    assert_eq!(close_badges(&screen), 1);
    {
        let mut shared = screen.shared.lock().unwrap();
        let cache = populated().cache;
        shared.begin_session(cache, Capability::IMPLEMENTED.to_vec(), &[], Vec::new());
    }
    screen.settle();
    assert_eq!(close_badges(&screen), 0);
    assert_eq!(HELD_LANE_QUERIES.with_borrow(Vec::len), 1);
    let (asked, _) = screen.settle_lanes_with(&detail_closed(Some("discarded")));
    assert_eq!(asked.len(), 1);
    screen.harness.get_by_label("Lane close: discarded");
}

// Given: thr-4's lane closed, in a window as narrow as the sidebar's
// When: the sidebar is drawn
// Then: the title and the badge are still both there
#[test]
fn the_badge_and_the_title_stay_in_a_narrow_window() {
    let mut screen = screen(egui::vec2(640.0, 600.0));
    screen.settle();
    screen.settle_lanes_with(&detail_closed(Some("human_closed")));
    screen
        .harness
        .get_by_label("Lane close: closed (unverified)");
    screen.harness.get_by_label(LANE_TITLE);
}

// Given: thr-4 archived, with its Archived section folded, and its lane read
// When: the section is folded, then opened
// Then: the folded row is not drawn, and the opened row carries the badge
#[test]
fn an_archived_lane_threads_row_shows_its_badge_once_the_section_is_open() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .threads
        .get_mut("thr-4")
        .unwrap()
        .archived = true;
    screen.settle();
    assert!(screen.harness.query_by_label(LANE_TITLE).is_none());
    screen.harness.get_by_label_contains("Archived (").click();
    screen.settle();
    screen.harness.get_by_label(LANE_TITLE);
    screen.settle_lanes_with(&detail_closed(Some("discarded")));
    screen.harness.get_by_label("Lane close: discarded");
    assert_eq!(close_badges(&screen), 1);
}

// Given: a thread row's menu, its lane read
// Then: the items keep their names, each with its icon in the new order: the title above the ID
#[test]
fn the_thread_menu_lists_the_title_above_the_id() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.open_lane_menu();
    screen.settle_lanes();
    let top = |screen: &Screen, label: &str| screen.harness.get_by_label(label).rect().min.y;
    assert!(top(&screen, "Rename…") < top(&screen, "Copy thread title"));
    assert!(top(&screen, "Copy thread title") < top(&screen, "Copy thread ID"));
    screen.capture("thread-menu");
}

// Given: a lane the core refused to list
// When: its row's menu opens, then Read lane again is pressed
// Then: a disabled line says the lane is unavailable, and the retry asks for the lane's lead
//       again
#[test]
fn an_unreadable_lane_offers_a_disabled_line_and_reads_again() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    let (tag, _) = HELD_LANE_QUERIES.with_borrow_mut(|held| held.remove(0));
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Lanes,
        tag,
        FeatureReply::Query(Err(crate::core_client::features::FeatureError::new("busy"))),
    );
    screen.harness.run_steps(3);
    screen.harness.get_by_label(LANE_TITLE).click_secondary();
    screen.harness.run_steps(2);

    assert!(
        screen
            .harness
            .get_by_label("Lane unavailable")
            .accesskit_node()
            .is_disabled()
    );
    screen.harness.get_by_label("Read lane again").click();
    let (asked, _) = screen.settle_lanes();
    assert!(asked.iter().any(|query| matches!(query,
        Query::Lanes(LanesQuery::ListLanes(list)) if list.lead_thread.as_str() == "thr-1")));
}

// Given: a closed lane whose run does not work, then one whose run works
// When: the close badge is hovered
// Then: the hover says the close is recorded only, and only for the working lane that a message
//       clears it
#[test]
fn the_close_badge_hover_is_short() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.settle_lanes_with(&detail_closed(Some("lead_closed")));
    let hover = |screen: &mut Screen, name: &str| {
        screen.harness.get_by_label(name).hover();
        screen.harness.run_steps(6);
    };
    let has = |screen: &Screen, text: &str| {
        screen
            .harness
            .query_all_by_role_and_label(egui::accesskit::Role::Label, text)
            .next()
            .is_some()
    };
    hover(&mut screen, "Lane close: closed");
    assert!(has(
        &screen,
        "closed by lead\nRecorded only \u{2014} the run was not stopped"
    ));

    screen.shared.lock().unwrap().cache.runs.insert(
        "run-4".into(),
        view(
            json!({"id": "run-4", "thread": "thr-4", "role": "orchestrator",
                "phase": "running", "revision": "1"}),
        ),
    );
    screen.harness.run_steps(2);
    hover(&mut screen, "Lane close: closed \u{b7} running");
    assert!(has(
        &screen,
        "closed by lead\nRecorded only \u{2014} the run was not stopped\nStill running \u{b7} a message clears it"
    ));
}

impl Screen {
    /// The core marks the lane's thread as a lane; the shared fixture does not.
    fn mark_lane(&mut self, thread: &str) {
        let mut shared = self.shared.lock().unwrap();
        shared
            .cache
            .threads
            .get_mut(thread)
            .expect("the thread")
            .lane = true;
    }

    /// Picks the lane row up, carries it over `to` and releases it there.
    fn drag_lane_to(&mut self, to: &str) {
        let from = self.harness.get_by_label(LANE_TITLE).rect().center();
        let to = self.harness.get_by_label(to).rect().center();
        self.harness.hover_at(from);
        self.harness.run_steps(2);
        self.harness.drag_at(from);
        self.harness.run_steps(2);
        self.harness.hover_at(to);
        self.harness.run_steps(2);
        self.harness.drop_at(to);
        self.harness.run_steps(3);
    }
}

// Given: thr-4, a lane of the stopped lead thr-1, and thr-7, a root Orchestrator of the project
// When: the lane row is dragged onto thr-7's row and released
// Then: the drag read the lane's state, and the move names thr-7 and its root run at the
//       revision read, with no confirmation
#[test]
fn a_lane_row_dropped_on_a_root_orchestrator_is_moved_to_it() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.mark_lane("thr-4");
    screen.settle();
    screen.settle_lanes();
    screen.drag_lane_to("Migrate the lane table");
    let (asked, others) = screen.settle_lanes();
    assert!(asked.iter().any(|query| matches!(
        query,
        Query::Lanes(LanesQuery::GetThreadLaneManagement { .. })
    )));
    let [LanesCommand::ManageLane(manage)] = lanes_commands(&others)[..] else {
        panic!("one lane command was expected: {}", others.len());
    };
    assert_eq!(manage.request.lane_id.as_str(), "lane-4");
    assert_eq!(manage.request.expected_management_revision, Revision(5));
    assert!(matches!(
        &manage.request.action,
        workbench_protocol::lane_management::LaneManagementAction::Move {
            lead_thread_id,
            expected_lead_root_run_id,
            confirmed_live_lead: None,
        } if lead_thread_id.as_str() == "thr-7" && expected_lead_root_run_id.as_str() == "run-7"
    ));
}

// Given: the same lane
// When: it is dropped on a thread whose root run is unknown (a refusal told in the Lanes tab),
//       and when a drag is ended with Escape
// Then: no command is sent; the refusal's reason is shown and Escape sends nothing
#[test]
fn a_lane_row_dropped_where_it_cannot_lead_says_why_and_escape_puts_it_back() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.mark_lane("thr-4");
    screen.settle();
    screen.settle_lanes();
    screen.drag_lane_to("Refactor storage writer");
    let (_, others) = screen.settle_lanes();
    assert!(lanes_commands(&others).is_empty());
    screen
        .harness
        .get_by_label("The destination's root run is not known yet; refresh and drag again.");

    let mut screen = self::screen(egui::vec2(1440.0, 900.0));
    screen.mark_lane("thr-4");
    screen.settle();
    screen.settle_lanes();
    let from = screen.harness.get_by_label(LANE_TITLE).rect().center();
    let to = screen
        .harness
        .get_by_label("Migrate the lane table")
        .rect()
        .center();
    screen.harness.hover_at(from);
    screen.harness.run_steps(2);
    screen.harness.drag_at(from);
    screen.harness.run_steps(2);
    screen.harness.hover_at(to);
    screen.harness.run_steps(2);
    screen.harness.key_press(egui::Key::Escape);
    screen.harness.run_steps(2);
    screen.harness.drop_at(to);
    screen.harness.run_steps(3);
    let (_, others) = screen.settle_lanes();
    assert!(lanes_commands(&others).is_empty());
}

impl Screen {
    /// thr-2, a root Orchestrator that manages no lane, whose root run-2 works: its sidebar
    /// record names `named` as its root, and the cache holds run-2's summary when `cached`.
    fn thr_2_works(&mut self, named: Option<&str>, cached: bool) {
        let mut shared = self.shared.lock().unwrap();
        if cached {
            shared.cache.runs.insert(
                "run-2".into(),
                view(
                    json!({"id": "run-2", "thread": "thr-2", "role": "orchestrator",
                    "phase": "running", "revision": "4"}),
                ),
            );
        }
        shared
            .cache
            .threads
            .get_mut("thr-2")
            .and_then(|thread| thread.tree.as_mut())
            .expect("thr-2 has a sidebar record")
            .root_run = named.map(|root| RunId::new(root).unwrap());
    }
}

/// The one lane command of a drop on thr-2: a move of lane-4 that names thr-2 and `root`.
fn assert_moved_to_thr_2(others: &[Action], root: &str) {
    let [LanesCommand::ManageLane(manage)] = lanes_commands(others)[..] else {
        panic!("one lane command was expected: {}", others.len());
    };
    assert_eq!(manage.request.lane_id.as_str(), "lane-4");
    assert!(matches!(
        &manage.request.action,
        workbench_protocol::lane_management::LaneManagementAction::Move {
            lead_thread_id,
            expected_lead_root_run_id,
            confirmed_live_lead: None,
        } if lead_thread_id.as_str() == "thr-2" && expected_lead_root_run_id.as_str() == root
    ));
}

// Given: thr-2, a new thread that manages no lane, whose root Orchestrator run-2 works and is
//        cached, while its sidebar record names no root yet
// When: the lane row is dragged onto thr-2's row and released
// Then: the drop is not refused as "not started": the move names thr-2 and its root run-2, and
//       when the core finds the root replaced, the person reads the core's words for it
#[test]
fn a_lane_row_dropped_on_a_working_root_that_its_record_does_not_name_yet_is_moved_to_it() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.mark_lane("thr-4");
    screen.thr_2_works(None, true);
    screen.settle();
    screen.settle_lanes();
    screen.drag_lane_to("Refactor storage writer");
    let (_, others) = screen.settle_lanes();
    assert_moved_to_thr_2(&others, "run-2");
    assert!(
        screen
            .harness
            .query_by_label("The destination has not started yet.")
            .is_none()
    );

    // The core's refusal, as the connection frames it, is told in the words of the move.
    let mut refusal = crate::core_client::features::FeatureError::new(
        "core refused the request: Conflict: invalid_attach_target",
    );
    refusal.code = Some(workbench_protocol::errors::ErrorCode::Conflict);
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Lanes,
        command_tag(&others),
        FeatureReply::Command(Err(refusal)),
    );
    screen.harness.run_steps(2);
    screen.harness.get_by_label(
        "The destination is not an eligible root Orchestrator or its root was replaced; \
         refresh and drag again.",
    );
}

// Given: thr-2, a new thread that manages no lane, whose sidebar record names its working root
//        run-2 while the cache does not hold run-2's summary yet
// When: the lane row is dragged onto thr-2's row and released
// Then: the move names thr-2 and the root its record names
#[test]
fn a_lane_row_dropped_on_a_root_whose_summary_is_not_cached_is_moved_to_the_recorded_root() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.mark_lane("thr-4");
    screen.thr_2_works(Some("run-2"), false);
    screen.settle();
    screen.settle_lanes();
    screen.drag_lane_to("Refactor storage writer");
    let (_, others) = screen.settle_lanes();
    assert_moved_to_thr_2(&others, "run-2");
}

// Given: thr-2, whose sidebar record names no root and whose cached runs do not make one (two
//        runs without a parent)
// When: the lane row is dropped on it
// Then: no command is sent, and the refusal does not say it has not started: it says the root is
//       not known yet and what to do
#[test]
fn a_lane_row_dropped_on_a_root_that_cannot_be_told_is_not_called_unstarted() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.mark_lane("thr-4");
    screen.thr_2_works(None, true);
    screen.shared.lock().unwrap().cache.runs.insert(
        "run-2b".into(),
        view(
            json!({"id": "run-2b", "thread": "thr-2", "role": "orchestrator",
            "phase": "done", "revision": "4"}),
        ),
    );
    screen.settle();
    screen.settle_lanes();
    screen.drag_lane_to("Refactor storage writer");
    let (_, others) = screen.settle_lanes();
    assert!(lanes_commands(&others).is_empty());
    assert!(
        screen
            .harness
            .query_by_label("The destination has not started yet.")
            .is_none()
    );
    screen
        .harness
        .get_by_label("The destination's root run is not known yet; refresh and drag again.");
}

// Given: thr-7, an archived root Orchestrator of the project, shown in the opened Archived
//        section, and thr-4, a lane of the stopped lead thr-1 in the main section
// When: the lane row is dragged onto the archived row and released
// Then: the archived row is a drop target: the move names thr-7 and its root run
#[test]
fn a_lane_row_dropped_on_an_archived_root_orchestrator_is_moved_to_it() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.mark_lane("thr-4");
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .threads
        .get_mut("thr-7")
        .unwrap()
        .archived = true;
    screen.settle();
    screen.harness.get_by_label_contains("Archived (").click();
    screen.settle();
    screen.settle_lanes();
    screen.drag_lane_to("Migrate the lane table");
    let (_, others) = screen.settle_lanes();
    let [LanesCommand::ManageLane(manage)] = lanes_commands(&others)[..] else {
        panic!("one lane command was expected: {}", others.len());
    };
    assert_eq!(manage.request.lane_id.as_str(), "lane-4");
    assert!(matches!(
        &manage.request.action,
        workbench_protocol::lane_management::LaneManagementAction::Move {
            lead_thread_id,
            expected_lead_root_run_id,
            confirmed_live_lead: None,
        } if lead_thread_id.as_str() == "thr-7" && expected_lead_root_run_id.as_str() == "run-7"
    ));
}

/// The lane's detail with a pending question, a stall and a failure on its attention list.
fn attention_detail() -> serde_json::Value {
    let mut detail = held_detail();
    detail["delivery"] = json!({"held": false, "pending_count": 0});
    detail["attention"] = json!([
        {"tag": "question_pending", "summary": "Which redirect target?", "revision": "1",
            "since": "1", "available_actions": ["inspect"]},
        {"tag": "stall", "summary": "stall", "revision": "1", "since": "1",
            "available_actions": ["inspect", "continue"]},
        {"tag": "failed", "summary": "The test suite failed", "revision": "1", "since": "1",
            "available_actions": ["inspect"]}]);
    detail
}

// Given: thr-4, a lane with a pending question, a stall and a failure
// When: its conversation is drawn
// Then: the card under the title has no routing, question or stall line, and keeps the failure
#[test]
fn a_lane_conversation_header_has_no_routing_question_or_stall_line() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.mark_lane("thr-4");
    screen.harness.state_mut().selected = Some(ThreadId::new("thr-4").unwrap());
    for _ in 0..3 {
        screen.settle();
        screen.settle_lanes_with(&attention_detail());
    }
    screen.capture("lane-header");
    screen.harness.get_by_label("Failed: The test suite failed");
    for label in [
        "Questions → lead first",
        "About lane routing",
        "Question: Which redirect target?",
        "Stalled: stall",
    ] {
        assert!(
            screen.harness.query_by_label(label).is_none(),
            "{label} is still drawn"
        );
    }
}

// Given: a phone on thr-4, a lane whose attention list holds only a question and a stall
// When: its details are collapsed, then opened
// Then: the row raises no Attention chip and the card draws no routing, question or stall line
#[test]
fn a_phone_lane_has_no_attention_for_a_question_and_a_stall() {
    let mut detail = attention_detail();
    detail["attention"]
        .as_array_mut()
        .expect("the attention list")
        .truncate(2);
    let mut screen = super::web_shell::web_screen(
        egui::vec2(390.0, 844.0),
        crate::core_client::web_shell::WebShell::default().with_route(
            crate::core_client::web_shell::Route::Conversation(ThreadId::new("thr-4").unwrap()),
        ),
    );
    screen.mark_lane("thr-4");
    for _ in 0..3 {
        screen.settle();
        screen.settle_lanes_with(&detail);
    }
    screen.capture("lane-phone-collapsed");
    assert!(screen.harness.query_by_label("Attention").is_none());
    screen.harness.get_by_label("Show lane details").click();
    screen.settle_lanes_with(&detail);
    screen.capture("lane-phone-open");
    screen.harness.get_by_label("Brief");
    for label in [
        "Questions → lead first",
        "Question: Which redirect target?",
        "Stalled: stall",
    ] {
        assert!(
            screen.harness.query_by_label(label).is_none(),
            "{label} is still drawn"
        );
    }
}

/// Answers the board's reads with three lanes in different states, for the screenshots.
fn answer_board(query: &Query) -> QueryReply {
    let recent = web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
        .saturating_sub(300_000)
        .to_string();
    let lane = |id: &str, thread: &str, status: &str, objective: &str| {
        let mut lane = lane_summary();
        for (key, value) in [
            ("lane_id", id),
            ("thread_id", thread),
            ("latest_report_status", status),
            ("objective_preview", objective),
            (
                "latest_report_preview",
                "Redirect tests written; running the suite",
            ),
            ("latest_report_seq", "3"),
            ("last_activity_at", &recent),
        ] {
            lane[key] = json!(value);
        }
        lane
    };
    let working = lane(
        "lane-4",
        "thr-4",
        "working",
        "Cover the redirect with tests",
    );
    match query {
        Query::Lanes(LanesQuery::ListLanes(list)) if list.detached => {
            lanes_reply(json!({"type": "lanes", "payload": {"items": [
                lane("lane-9", "thr-9", "waiting", "Try the cache in another crate")],
                "snapshot_revision": "1"}}))
        }
        Query::Lanes(LanesQuery::ListLanes(_)) => {
            lanes_reply(json!({"type": "lanes", "payload": {"items": [working,
                lane("lane-7", "thr-7", "blocked", "Move the session store"),
                lane("lane-8", "thr-8", "ready", "Write the migration guide")],
                "snapshot_revision": "1"}}))
        }
        Query::Lanes(LanesQuery::ListLeadAttention(_)) => {
            let group = |lane: &str, items: usize| {
                let items: Vec<_> = (0..items)
                    .map(|index| {
                        json!({"id": format!("{lane}-{index}"), "lane": lane,
                            "lead_thread": "thr-1", "management_revision": "5", "revision": "1",
                            "kind": {"type": "wake_suppressed",
                                "payload": {"guard_revision": "1"}},
                            "since": "1", "summary": "s", "evidence_refs": [],
                            "available_actions": []})
                    })
                    .collect();
                json!({"lane": lane, "management_revision": "5", "items": items})
            };
            lanes_reply(json!({"type": "lead_attention", "payload": {"groups": [
                group("lane-4", 0), group("lane-7", 2), group("lane-8", 1)]}}))
        }
        Query::Lanes(LanesQuery::GetLane { .. }) => {
            let refs: Vec<serde_json::Value> =
                serde_json::from_str(include_str!("../ref_chips/h1_refs.json")).unwrap();
            let mut detail = held_detail();
            detail["summary"] = working;
            detail["latest_report"]["artifact_refs"] = json!(&refs[..2]);
            detail["latest_report"]["created_at"] = json!(recent);
            lanes_reply(json!({"type": "lane", "payload": detail}))
        }
        Query::Execution(ExecutionQuery::GetConversationPlan(q)) => {
            let mut progress = plan_progress();
            progress["node_count"] = json!(5);
            progress["leaf_count"] = json!(5);
            progress["leaf_counts"]["completed"] = json!(2);
            view(
                json!({"type": "execution", "payload": {"type": "conversation_plan",
                "payload": {"thread": q.thread, "plan_id": "plan-1", "revision": "1",
                "progress": progress, "updated_at_unix_ms": null, "lane_leaves": 2}}}),
            )
        }
        Query::Execution(ExecutionQuery::ReadConversationPlanTree(_)) => {
            let zeros = plan_progress()["weighted_ppm"].clone();
            let node = |id: &str, status: &str| {
                json!({"task_id": id, "position": 0, "depth": 0, "title": id, "weight": 1,
                    "status": status, "child_count": 0, "progress_ppm": zeros})
            };
            view(
                json!({"type": "execution", "payload": {"type": "conversation_plan_tree",
                "payload": {"plan_id": "plan-1", "revision": "1", "progress": plan_progress(),
                "nodes": [node("Read the redirect rules", "completed"),
                    node("Write the tests", "in_progress"),
                    node("Run the suite", "pending")], "next_cursor": null}}}),
            )
        }
        other => answer_lanes(other, &held_detail()),
    }
}

impl Screen {
    fn serve_board(&mut self) {
        for _ in 0..12 {
            for (tag, query) in HELD_LANE_QUERIES.take() {
                let reply = FeatureReply::Query(Ok(answer_board(&query)));
                let mut shared = self.shared.lock().unwrap();
                shared.features.reply(FeatureId::Lanes, tag, reply);
            }
            self.settle();
        }
    }

    fn save_board(&mut self, dir: &std::path::Path, name: &str) {
        self.harness.run_steps(3);
        self.harness
            .render()
            .unwrap()
            .save(dir.join(format!("{name}.png")))
            .unwrap();
    }
}

// Given: a lead with three lanes, one of them with a report that names a picture
// When: the board is drawn collapsed, expanded and with the picture in place, at two widths by
//       the desktop and in one column and in the dock by the Web
// Then: each is saved into EVORCH_BOARD_CAPTURE
#[test]
#[ignore = "screenshots for review; set EVORCH_BOARD_CAPTURE to a directory"]
fn capture_board() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("EVORCH_BOARD_CAPTURE").expect("EVORCH_BOARD_CAPTURE"),
    );
    std::fs::create_dir_all(&dir).unwrap();
    let board = CoreTab::Feature(FeatureId::Lanes);
    let patch = |shared: &mut Shared| {
        for run in [
            json!({"id": "run-4", "thread": "thr-4", "role": "orchestrator",
                "phase": "running", "revision": "1"}),
            json!({"id": "run-4a", "thread": "thr-4", "role": "explorer",
                "parent_run": "run-4", "phase": "done", "revision": "1"}),
            json!({"id": "run-4b", "thread": "thr-4", "role": "worker",
                "parent_run": "run-4", "phase": "running", "revision": "1"}),
        ] {
            let id = run["id"].as_str().unwrap().to_owned();
            shared
                .cache
                .runs
                .insert(id, serde_json::from_value(run).unwrap());
        }
        shared
            .cache
            .threads
            .get_mut("thr-4")
            .expect("thr-4")
            .plan_progress = Some(workbench_protocol::views::ThreadPlanProgress {
            completed: 1,
            total: 3,
        });
    };
    for (width, web) in [
        (400.0, false),
        (900.0, false),
        (400.0, true),
        (1280.0, true),
    ] {
        // Tall enough for an expanded row with its report.
        let size = egui::vec2(width, 1500.0);
        let mut screen = if web {
            super::web_shell::web_screen_from(size, Default::default(), patch)
        } else {
            let local = super::super::local::LocalPanes::new(
                Arc::new(crate::diff::FixtureDiffSource::empty()),
                None,
            );
            screen_from(size, local, patch)
        };
        screen.settle();
        if web {
            let window = screen.harness.state_mut();
            let shell = window.web_shell_mut().expect("the Web shell");
            shell.apply_hash("#/t/thr-1");
            screen.harness.run_steps(3);
            let window = screen.harness.state_mut();
            window
                .web_shell_mut()
                .expect("the Web shell")
                .apply_hash("#/t/thr-1/lanes");
        } else {
            screen.harness.state_mut().dock = egui_dock::DockState::new(vec![board]);
        }
        screen.serve_board();
        let renderer = if web { "web" } else { "desktop" };
        screen.save_board(&dir, &format!("board-collapsed-{renderer}-{width}"));
        screen
            .harness
            .get_by_role_and_label(
                egui::accesskit::Role::Button,
                "Cover the redirect with tests",
            )
            .click();
        screen.serve_board();
        if !web {
            let refs: Vec<serde_json::Value> =
                serde_json::from_str(include_str!("../ref_chips/h1_refs.json")).unwrap();
            let reference =
                serde_json::from_value(refs[0]["resolution"]["metadata"]["reference"].clone())
                    .unwrap();
            let picture = egui::ColorImage::filled([640, 360], egui::Color32::from_gray(128));
            assert!(screen.shared.lock().unwrap().cache.card_snapshots.ready(
                &reference,
                picture,
                &[]
            ));
        }
        screen.save_board(&dir, &format!("board-expanded-{renderer}-{width}"));
        if !web {
            screen.harness.get_by_label("Preview of shot.png").click();
            screen.serve_board();
            screen.save_board(&dir, &format!("board-picture-{renderer}-{width}"));
        }
    }
    let local = super::super::local::LocalPanes::new(
        Arc::new(crate::diff::FixtureDiffSource::empty()),
        None,
    );
    let mut screen = screen_from(egui::vec2(1440.0, 900.0), local, patch);
    screen.settle();
    shell::focus(&mut screen.harness.state_mut().dock, board);
    screen.serve_board();
    screen.save_board(&dir, "board-window-desktop-1440");
}
