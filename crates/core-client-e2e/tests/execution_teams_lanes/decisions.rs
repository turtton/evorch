//! Decisions over the real core, on the desktop page and on a Web page of one lead: what waits
//! for the person is made the way runs and the person make it (`lane_open`, `render_artifact`,
//! `lane_report`, `ask_user`, `lane_answer`, the approval registry), and every answer is read
//! back from the core.

use super::report_refs::{Refs, fetched, hold, key, returned, tool};
use super::*;

use egui::accesskit::{Role, Toggled};
use gui::core_client::cache::{Cache, OldQuestions, QuestionContext};
use gui::core_client::tool_activity::Clock;
use gui::core_client::web_shell::{Route, WebShell};
use sandbox::approval::{ApprovalOutcome, ApprovalRegistry, ApprovalRequest, ApprovalSurface};
use serde_json::{Value, json};
use std::time::Duration;
use workbench_protocol::events::SnapshotItem;
use workbench_protocol::lane_management::LaneManagementAction;
use workbench_protocol::namespaces::projection::{ProjectionQuery, ProjectionReply};
use workbench_protocol::namespaces::pull_requests::PullRequestsCommand;
use workbench_protocol::namespaces::questions::QuestionGroupContextQuery;
use workbench_protocol::namespaces::{
    ApprovalsQuery, ApprovalsReply, QuestionsQuery, QuestionsReply,
};
use workbench_protocol::queries::{PageRequest, PendingQuery, ReadSnapshot};

const G1: &str = "Ship the refs";
const G2: &str = "Ship the refs now";
const ROUTED_D: &str = "Routed to the desktop?";
const ROUTED_W: &str = "Routed to the browser?";
const BOX: &str = "Your draft for the earlier question · read-only · not sent";
const HINT: &str = "Type an answer (free text or pick an option)";
const REPORT: &str = "X is ready";

/// The right-hand column of the desktop's dock, where Decisions is, begins here.
fn column(d: &Desktop) -> f32 {
    d.harness.get_by_label("Decisions tab").rect().left() - 30.0
}

/// The centre of the first widget of `role` and `label` in the Decisions column.
fn in_decisions(d: &Desktop, role: Role, label: &str) -> egui::Pos2 {
    let left = column(d);
    d.harness
        .query_all_by_role_and_label(role, label)
        .find(|node| node.rect().left() >= left)
        .unwrap_or_else(|| panic!("no {role:?} {label:?} in Decisions"))
        .rect()
        .center()
}

fn lit(d: &Desktop, option: &str) -> bool {
    let left = column(d);
    d.harness
        .query_all_by_role_and_label(Role::Button, option)
        .any(|node| {
            node.rect().left() >= left && node.accesskit_node().toggled() == Some(Toggled::True)
        })
}

/// The widgets of the Decisions column whose text holds `part`.
pub(super) fn count_in_decisions(d: &Desktop, part: &str) -> usize {
    let left = column(d);
    d.harness
        .query_all_by_label_contains(part)
        .filter(|node| node.accesskit_node().role() != Role::TextRun && node.rect().left() >= left)
        .count()
}

/// What the answer field of the open card in Decisions holds.
fn answer_text(d: &Desktop) -> String {
    let left = column(d);
    d.harness
        .query_all_by_role(Role::MultilineTextInput)
        .find(|node| node.rect().left() >= left)
        .expect("an answer field in Decisions")
        .accesskit_node()
        .value()
        .unwrap_or_default()
}

async fn write_answer(d: &mut Desktop, text: &str) {
    let field = |d: &Desktop| {
        let left = column(d);
        d.harness
            .query_all_by_role(Role::MultilineTextInput)
            .find(|node| node.rect().left() >= left)
            .expect("an answer field in Decisions")
            .focus();
    };
    field(d);
    d.harness.run_steps(2);
    let left = column(d);
    d.harness
        .query_all_by_role(Role::MultilineTextInput)
        .find(|node| node.rect().left() >= left)
        .expect("an answer field in Decisions")
        .type_text(text);
    d.harness.run_steps(3);
    d.flush().await;
    assert_eq!(answer_text(d), text);
}

/// Presses the button `label` of the Decisions column by its identity: the cards above it take
/// their reports and pictures from the core at any time, and a press by position made while one
/// arrives can miss.
async fn press(d: &mut Desktop, label: &str) {
    let left = column(d);
    d.harness
        .query_all_by_role_and_label(Role::Button, label)
        .find(|node| node.rect().left() >= left)
        .unwrap_or_else(|| panic!("no button {label:?} in Decisions"))
        .click_accesskit();
    d.harness.run_steps(2);
    d.flush().await;
}

/// How many answers the window has sent.
fn answers_sent(d: &Desktop) -> usize {
    d.commands.iter().filter(|sent| **sent == "answer").count()
}

/// The core's own view of a group of `thread`.
fn group_context(refs: &Refs, thread: &str, group: &str) -> usize {
    let ReplyPayload::Query(QueryReply::Questions(QuestionsReply::GroupContext(view))) = request(
        &refs.world.backend,
        "independent-context",
        RequestBody::Query(Query::Questions(QuestionsQuery::GetQuestionGroupContext(
            QuestionGroupContextQuery {
                thread: ThreadId::new(thread).unwrap(),
                group_id: QuestionGroupId::new(group).unwrap(),
            },
        ))),
    ) else {
        panic!("a group context was expected");
    };
    view.refs
        .iter()
        .filter(|r| r.origin != workbench_protocol::QuestionRefOrigin::Wake)
        .count()
}

/// The answers the core holds for `group` of `thread`.
fn answers(refs: &Refs, thread: &str, group: &str) -> Vec<String> {
    let ReplyPayload::Query(QueryReply::Questions(QuestionsReply::Questions(page))) = request(
        &refs.world.backend,
        "independent-questions",
        RequestBody::Query(Query::Questions(QuestionsQuery::ListQuestions(
            PendingQuery {
                thread: Some(ThreadId::new(thread).unwrap()),
                pending_only: false,
                page: Default::default(),
            },
        ))),
    ) else {
        panic!("questions were expected");
    };
    page.items
        .into_iter()
        .filter(|q| q.group.id.as_str() == group)
        .filter_map(|q| q.answer.map(|answer| answer.text))
        .collect()
}

/// `run` asks `input`; the question whose body is `body` is returned.
async fn asked(
    refs: &mut Refs,
    run: runtime::RunId,
    input: Value,
    body: &str,
) -> event_bus::UserQuestion {
    let (_, mut questions) = refs.call_asking(run, "ask_user", input).await;
    questions.retain(|question| question.body == body);
    questions.pop().expect("the question was announced")
}

/// X's root asks with a reference and its lead hands the question to the person.
async fn routed(refs: &mut Refs, body: &str, png: &str) -> event_bus::UserQuestion {
    let root = refs.l1.root_run_id;
    let question = asked(
        refs,
        root,
        json!({"title": body, "refs": [{"kind": "artifact", "id": png}],
            "questions": [{"heading": "Scope", "body": body, "blocking": false}]}),
        body,
    )
    .await;
    let lead = refs.world.lead;
    refs.call(
        lead,
        "lane_answer",
        json!({
            "group_id": question.group_id,
            "management_revision": question.management_revision.unwrap(),
            "routing_revision": question.routing_revision,
            "operation_id": format!("route-{}", question.group_id),
            "action": {"kind": "route_to_user", "note": "your call"},
        }),
    )
    .await;
    question
}

async fn report(refs: &mut Refs, status: &str, summary: &str, claims: Value) {
    let root = refs.l1.root_run_id;
    refs.call(
        root,
        "lane_report",
        json!({"status": status, "summary": summary, "artifact_refs": claims}),
    )
    .await;
}

fn register(
    registry: &std::sync::Arc<ApprovalRegistry>,
    run: runtime::RunId,
    thread: &str,
    tool: &str,
) -> sandbox::approval::PendingApproval {
    registry
        .register(
            ApprovalRequest {
                kind: sandbox::approval::ApprovalWaitKind::Prepared,
                run_id: &run.to_string(),
                thread_id: Some(thread),
                tool_name: tool,
                call_id: tool,
                input: Some(json!({"command": "true"})),
            },
            // The registry's own expiry; the test decides the approval long before it.
            Duration::from_secs(3600),
        )
        .unwrap()
}

/// The person approves the request of `tool` in Decisions.
async fn approve(d: &mut Desktop, tool: &str) {
    press(d, tool).await;
    let show = |d: &Desktop| d.shows_part("Show full input");
    d.drawn(show).await;
    d.press(|d| {
        d.harness
            .query_all_by_label_contains("Show full input")
            .next()
            .expect("the full input's button")
            .rect()
            .center()
    })
    .await;
    d.drawn(|d| !d.shows_part("Show full input")).await;
    press(d, "Approve").await;
}

// E-D. Given: lane X of the lead, whose pictures a delegated Worker rendered, reporting Ready;
//             the lead's question replaced by a newer one; two questions of X routed to the
//             person; two approvals of X
// When: the person drafts, reads and answers on the desktop and on the Web, and X reports again
//       or is detached while its report is being read
// Then: each screen lists what the core holds, the old drafts stay where they were typed, every
//       answer arrives with its surface, and no report of an older state is drawn
#[tokio::test(flavor = "multi_thread")]
async fn decisions_answers_and_follows_the_real_core_on_the_desktop_and_the_web() {
    let mut refs = Refs::start().await;
    let lead = refs.world.lead;
    let x_root = refs.l1.root_run_id;
    let x_thread = refs.l1.thread_id.clone();
    let x_lane = refs.l1.lane_id.clone();
    let [png, _page] =
        <[String; 2]>::try_from(refs.capture(x_root, &["shot.png", "page.html"]).await).unwrap();
    refs.link(LEAD, 1, Some(fetched(1, "lead-branch"))).await;
    let plan: Value = serde_json::from_str(
        &refs
            .call(
                lead,
                "plan_update",
                json!({"expected_revision": 0, "operations": [
                    {"op": "add", "client_ref": "t", "title": "Ship the references"}]}),
            )
            .await,
    )
    .unwrap();
    let task = plan["created"][0][1].as_str().expect("the task").to_owned();
    // The call returns before the lead's turn ends; the next queued call must be the woken one.
    waiting(&refs.world.boot.runtime, lead).await;

    // The report wakes the lead, which asks while its turn stays open. The words that prompt
    // X to report also reach the lead as the person's intervention, so X is held until the
    // lead has taken that notice and is idle again: only the report wakes it then.
    let report_ref = json!({"kind": "lane_report", "lane_id": x_lane, "seq": 1});
    refs.script.queue(x_root, hold());
    refs.script.queue(
        x_root,
        tool(
            "report-1",
            "lane_report",
            json!({"status": "ready", "summary": REPORT, "artifact_refs": [
                {"kind": "artifact", "id": png},
                {"kind": "pull_request", "repo": "owner/repo", "number": 7}]}),
        ),
    );
    let mut phases = refs.world.boot.runtime.event_bus().subscribe();
    refs.world
        .boot
        .runtime
        .send_message(x_root, "next".into())
        .unwrap();
    phase_changed(&mut phases, lead, AgentRunPhase::Waiting).await;
    let mut events = refs.world.boot.runtime.event_bus().subscribe();
    refs.script.queue(
        lead,
        tool(
            "ask-g1",
            "ask_user",
            json!({"title": G1, "refs": [report_ref], "questions": [
                {"heading": "Notes", "body": "Anything to add?", "blocking": false},
                {"heading": "Ship", "body": "Ship it?", "options": ["Yes", "No"],
                    "blocking": false}]}),
        ),
    );
    refs.script.queue(lead, hold());
    refs.script.release.notify_one();
    let mut questions = Vec::new();
    returned(&mut events, "ask-g1", &mut questions).await;
    let g1 = questions
        .first()
        .expect("G1 was announced")
        .group_id
        .clone();
    assert_eq!(refs.detail().await.latest_report.unwrap().seq.0, 1);

    // A periodic attention read adds a line above the lane, changing its buttons' AccessKit
    // IDs between finding one and delivering the click on the next frame. Keep the board
    // clock still from the first frame; the real core's events still drive all updates.
    let now = Clock::default().now();
    refs.world
        .shared
        .lock()
        .unwrap()
        .features
        .lanes_mut()
        .expect("the lanes feature")
        .set_clock(Clock::from_fn(move || now));
    let mut desktop = refs.page(LEAD);
    desktop.forward_answers = true;
    desktop.forward_approvals = true;
    // Tall enough that nothing of Decisions is below the panes under its column.
    desktop.harness.set_size(egui::vec2(1440.0, 4800.0));
    desktop.drawn(|d| d.shows("From your lead · 1")).await;
    press(&mut desktop, G1).await;
    desktop
        .drawn(|d| d.shows_part("Attached by the lead · 1"))
        .await;
    write_answer(&mut desktop, "d-text").await;
    press(&mut desktop, "2/2 Ship").await;
    press(&mut desktop, "Yes").await;
    assert!(lit(&desktop, "Yes"));

    let mut web = WebPage::open(&refs);
    web.install(&refs).await;
    web.until(&refs, |w| w.shows("From your lead · 1")).await;
    web.click(&refs, G1).await;
    web.write(&refs, "w-text").await;

    // The same turn replaces the question and attaches one of each kind.
    refs.script.queue(
        lead,
        tool(
            "ask-g2",
            "ask_user",
            json!({"title": G2, "supersedes": g1, "refs": [
                    report_ref,
                    {"kind": "artifact", "id": png},
                    {"kind": "pull_request", "repo": "owner/repo", "number": 1},
                    {"kind": "plan_task", "task_id": task},
                    {"kind": "run", "run_id": x_root.to_string()}],
                "questions": [
                    {"heading": "Notes", "body": "Anything to add now?", "blocking": false},
                    {"heading": "Ship", "body": "Ship it now?", "options": ["Yes", "Maybe"],
                        "blocking": false}]}),
        ),
    );
    refs.script.release.notify_one();
    let mut questions = Vec::new();
    returned(&mut events, "ask-g2", &mut questions).await;
    let g2 = questions
        .iter()
        .find(|q| q.body == "Ship it now?")
        .expect("G2 was announced")
        .group_id
        .clone();

    let routed_d = routed(&mut refs, ROUTED_D, &png).await;
    let routed_w = routed(&mut refs, ROUTED_W, &png).await;
    let registry = ApprovalRegistry::for_bus(&refs.world.boot.runtime.event_bus());
    let approval_d = register(&registry, x_root, &x_thread, "shell-d");
    let approval_w = register(&registry, x_root, &x_thread, "shell-w");

    // The sections.
    desktop
        .drawn(|d| {
            d.shows("From your lead · 1")
                && d.shows("Questions from lanes · 2")
                && d.shows("Approvals · 2")
                && d.shows("Lanes waiting on you · 1")
        })
        .await;
    assert!(desktop.shows_part("Ready (awaiting close)"));
    assert!(desktop.shows_part("via lead"));
    assert!(
        !desktop
            .harness
            .query_all_by_role_and_label(Role::Button, G1)
            .any(|_| true)
    );

    // G2: what the core holds, the wake, and the drafts of the question it replaced.
    press(&mut desktop, G2).await;
    let attached = group_context(&refs, LEAD, &g2);
    desktop
        .drawn(move |d| d.shows(&format!("Attached by the lead · {attached}")))
        .await;
    assert_eq!(attached, 5);
    assert!(desktop.shows_part("Replaces an earlier question"));
    desktop
        .drawn(|d| d.shows_part("Woke the lead on 1 source · it is shown above"))
        .await;
    assert!(desktop.shows_part("also woke the lead"));
    desktop.drawn(|d| count_in_decisions(d, BOX) == 2).await;
    assert!(desktop.shows("d-text"));
    assert!(desktop.shows("Chose: Yes"));
    assert_eq!(count_in_decisions(&desktop, "Copy to reply"), 1);
    press(&mut desktop, "2/2 Ship").await;
    assert!(!lit(&desktop, "Yes"), "the new option is not picked");
    press(&mut desktop, "1/2 Notes").await;
    press(&mut desktop, "Copy to reply").await;
    assert_eq!(answer_text(&desktop), "d-text");

    // A change of the pull request and of the plan is read again.
    refs.source.push_ok(&key(1), {
        let mut newer = fetched(1, "lead-branch");
        newer.display.title = storage::pull_requests::DisplayTitle::from_untrusted("Newer title");
        newer
    });
    let view = refs.pull_requests(LEAD);
    request(
        &refs.world.backend,
        "refresh-1",
        RequestBody::Command(Command::PullRequests(
            PullRequestsCommand::RefreshPullRequest(
                serde_json::from_value(json!({
                    "operation_id": "refresh-1",
                    "thread": LEAD,
                    "link_revision": view.links[0].link.link_revision,
                }))
                .unwrap(),
            ),
        )),
    );
    desktop.drawn(|d| d.shows_part("Newer title")).await;
    refs.call(
        lead,
        "plan_update",
        json!({"expected_revision": plan["revision"], "operations": [
            {"op": "update", "task": {"id": task}, "status": "completed"}]}),
    )
    .await;
    desktop
        .drawn(|d| d.shows_part("Plan: Ship the references · completed"))
        .await;

    // The lane's report: no detail is read before the item is opened.
    assert!(
        !desktop.lane_reads.contains(&x_lane),
        "{:?}",
        desktop.lane_reads
    );
    let item = |d: &mut Desktop| {
        let left = column(d);
        d.harness
            .query_all_by_role(Role::Button)
            .find(|node| {
                node.rect().left() >= left
                    && node.accesskit_node().label().as_deref() == Some(OBJECTIVE)
            })
            .expect("the lane's item")
            .rect()
            .center()
    };
    let at = item(&mut desktop);
    desktop.press(move |_| at).await;
    desktop
        .drawn(|d| d.shows(REPORT) && d.shows("Preview of shot.png"))
        .await;
    assert!(desktop.lane_reads.contains(&x_lane));
    desktop
        .drawn(|d| d.shows_part("owner/repo#7 · Add refs"))
        .await;

    // X's question carries its picture, and the answer reaches the core.
    press(&mut desktop, ROUTED_D).await;
    desktop
        .drawn(|d| d.shows_part("Attached by the lane · 1"))
        .await;
    desktop.drawn(|d| d.thumbnails().len() >= 2).await;
    write_answer_of(&mut desktop, "yes, from the desktop").await;
    let sent = answers_sent(&desktop);
    press(&mut desktop, "Send answer").await;
    assert_eq!(answers_sent(&desktop), sent + 1, "the answer was sent");
    desktop.drawn(|d| d.shows("Answered · 1")).await;
    assert_eq!(
        answers(&refs, &x_thread, &routed_d.group_id),
        ["yes, from the desktop"]
    );

    // An approval, and the lane's close dialog.
    approve(&mut desktop, "shell-d").await;
    assert_eq!(approval_d.wait().await, ApprovalOutcome::Approved);
    desktop
        .drawn(|d| d.shows("Approvals · 1") && d.shows("Lanes waiting on you · 1"))
        .await;
    press(&mut desktop, "Close lane…").await;
    desktop.drawn(|d| d.shows("Close lane")).await;
    desktop.click_button("Cancel").await;

    web_checks(
        &refs,
        &mut web,
        &WebChecks {
            x_lane: x_lane.clone(),
            x_thread: x_thread.clone(),
            g2: g2.clone(),
            routed_d,
            routed_w,
        },
    )
    .await;
    let approval_w_id = approval_w.id().clone();
    assert_eq!(approval_w.wait().await, ApprovalOutcome::Approved);
    assert_eq!(
        registry
            .get(&approval_w_id)
            .and_then(|record| record.decided_by)
            .map(|by| by.surface),
        Some(ApprovalSurface::Web)
    );

    evidence_lifecycle(&mut refs, &mut desktop).await;
}

/// The answer field of the open card that is empty, filled with `text`.
async fn write_answer_of(d: &mut Desktop, text: &str) {
    let find = |d: &Desktop| {
        let left = column(d);
        d.harness
            .query_all_by_role(Role::MultilineTextInput)
            .filter(|node| node.rect().left() >= left)
            .find(|node| node.accesskit_node().value().unwrap_or_default().is_empty())
            .expect("an empty answer field in Decisions")
            .rect()
            .center()
    };
    d.press(find).await;
    d.harness.event(egui::Event::Text(text.to_owned()));
    d.harness.run_steps(3);
    d.flush().await;
}

/// Whether the item's report evidence of the report `seq` is drawn: its own line of sequence
/// and age, in the Decisions column (the lanes board previews the report on its row).
fn evidence_of(d: &Desktop, seq: u64) -> bool {
    let start = format!("#{seq} · ");
    let left = column(d);
    d.harness
        .query_all_by(|node| node.value().is_some_and(|value| value.starts_with(&start)))
        .any(|node| node.rect().left() >= left)
}

/// The report that was being read is no longer the lane's: it is never drawn.
async fn evidence_lifecycle(refs: &mut Refs, desktop: &mut Desktop) {
    let lane = refs.l1.lane_id.clone();
    let socket = refs.world.socket.clone();
    let item = |d: &Desktop| in_decisions(d, Role::Button, OBJECTIVE);
    // The lead's question also names the report: folded, only the item's evidence is left.
    press(desktop, G2).await;
    desktop.drawn(|d| evidence_of(d, 1)).await;
    // Folded, the report is let go; opened again, its read is held back.
    desktop.press(item).await;
    desktop.drawn(|d| !evidence_of(d, 1)).await;
    desktop.hold_reply(&lane, &socket).await;
    desktop.press(item).await;
    desktop.drawn(|d| d.shows("Reading the report…")).await;
    report(refs, "working", "X goes on", json!([])).await;
    desktop
        .drawn(|d| !d.shows_part("Lanes waiting on you"))
        .await;
    assert!(!evidence_of(desktop, 1));
    desktop.release_reply().await;
    desktop.harness.run_steps(3);
    assert!(!evidence_of(desktop, 1));

    report(refs, "ready", "X is ready again", json!([])).await;
    desktop.drawn(|d| d.shows("Lanes waiting on you · 1")).await;
    desktop.hold_reply(&lane, &socket).await;
    desktop.press(item).await;
    desktop.drawn(|d| d.shows("Reading the report…")).await;
    let revision = refs.detail().await.summary.management_revision;
    refs.manage("decisions-detach", revision, LaneManagementAction::Detach);
    desktop
        .drawn(|d| !d.shows_part("Lanes waiting on you"))
        .await;
    desktop.release_reply().await;
    desktop.harness.run_steps(3);
    assert!(!evidence_of(desktop, 3));
}

struct WebChecks {
    x_lane: String,
    x_thread: String,
    g2: String,
    routed_d: event_bus::UserQuestion,
    routed_w: event_bus::UserQuestion,
}

async fn web_checks(refs: &Refs, web: &mut WebPage, made: &WebChecks) {
    web.install(refs).await;
    web.until(refs, |w| {
        w.shows("From your lead · 1") && w.shows("Questions from lanes · 1")
    })
    .await;
    assert!(web.shows("Approvals · 1"));
    assert!(!web.shows(ROUTED_D), "answered on the desktop");
    assert_eq!(
        answers(refs, &made.x_thread, &made.routed_d.group_id),
        ["yes, from the desktop"]
    );

    // The box holds what was typed in this window.
    web.click(refs, G2).await;
    web.until(refs, |w| w.shows("w-text")).await;
    assert!(!web.shows("d-text"));

    web.click(refs, ROUTED_W).await;
    web.write(refs, "yes, from the browser").await;
    web.click(refs, "Send answer").await;
    let host = refs.world.boot.host.clone();
    assert_eq!(
        answers(refs, &made.x_thread, &made.routed_w.group_id),
        ["yes, from the browser"]
    );
    assert_eq!(
        host.lock()
            .unwrap()
            .answer_provenance(&made.routed_w.id)
            .unwrap()
            .surface,
        Surface::Web
    );
    web.install(refs).await;
    web.until(refs, |w| !w.shows(ROUTED_W)).await;

    web.click(refs, "shell-w").await;
    web.click_part(refs, "Show full input").await;
    web.click(refs, "Approve").await;

    // The lane's report over HTTP: its artifacts by name, and no picture.
    // The page has listed no lanes, so the lane's item is named by its id until it is read.
    web.click(refs, &made.x_lane).await;
    web.until(refs, |w| w.shows(REPORT) && w.shows_part("image/png"))
        .await;
    assert!(web.lane_reads.contains(&made.x_lane));
    assert!(web.thumbnails() == 0);
    assert!(
        web.shared
            .lock()
            .unwrap()
            .features
            .wanted_previews()
            .is_empty()
    );

    // A reconnection to a cut without the replaced question reads it once more.
    web.install(refs).await;
    let read = web.old_reads;
    web.until(refs, |w| w.shows("w-text")).await;
    assert_eq!(web.old_reads, read + 1, "{}", made.g2);
}

/// A Web page of the lead on a phone, drawn whole. Its reads and commands go over HTTP, and it
/// takes a cut of the core's projection when the test asks, as a page does on connecting.
pub(super) struct WebPage {
    pub(super) shared: Arc<Mutex<Shared>>,
    harness: Harness<'static>,
    inbox: tokio::sync::mpsc::Receiver<Action>,
    lane_reads: Vec<String>,
    old_reads: usize,
    requests: usize,
}

impl WebPage {
    fn open(refs: &Refs) -> Self {
        Self::open_at(refs, Route::Decisions)
    }

    pub(super) fn open_at(refs: &Refs, route: Route) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (outbox, inbox) = tokio::sync::mpsc::channel(256);
        let mut screen = CoreClientScreen::new(
            shared.clone(),
            outbox,
            Some(refs.world.project.clone()),
            Some(ThreadId::new(LEAD).unwrap()),
        )
        .without_first_run_onboarding()
        .with_web_shell(WebShell::default().with_route(route));
        let harness = Harness::builder()
            .with_accessibility_check(false)
            .allow_missing_glyphs()
            .with_size(egui::vec2(390.0, 2600.0))
            .with_step_dt(FRAME)
            .build_ui(move |ui| screen.ui(ui));
        Self {
            shared,
            harness,
            inbox,
            lane_reads: Vec::new(),
            old_reads: 0,
            requests: 0,
        }
    }

    async fn post(&mut self, world: &World, body: RequestBody) -> ReplyResult {
        self.requests += 1;
        let reply: ReplyEnvelope = world
            .http
            .post(format!("{}/api/v1/request", world.root))
            .header("Origin", &world.root)
            .json(&RequestEnvelope {
                request_id: RequestId::new(format!("web-page-{}", self.requests)).unwrap(),
                session_id: SessionId::new("web").unwrap(),
                body,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        reply.result
    }

    async fn query(&mut self, world: &World, query: Query) -> QueryReply {
        match self.post(world, RequestBody::Query(query)).await {
            ReplyResult::Success(ReplyPayload::Query(reply)) => reply,
            other => panic!("{other:?}"),
        }
    }

    /// Takes the core's present projection, its later pages over HTTP.
    pub(super) async fn install(&mut self, refs: &Refs) {
        let subscription = refs.changes();
        let started = subscription.started.clone();
        let id = started.snapshot_id.expect("a cut");
        let mut page = started.initial_page.expect("its first page");
        let mut cache = Cache::default();
        loop {
            for item in page.items {
                cache.snapshot(item as SnapshotItem);
            }
            let Some(cursor) = page.next_cursor else {
                break;
            };
            let QueryReply::Projection(ProjectionReply::Snapshot(next)) = self
                .query(
                    &refs.world,
                    Query::Projection(ProjectionQuery::ReadSnapshot(ReadSnapshot {
                        snapshot_id: id.clone(),
                        page: PageRequest {
                            cursor: Some(cursor),
                            limit: 100,
                        },
                    })),
                )
                .await
            else {
                panic!("a page of the cut");
            };
            page = next.page;
        }
        cache.at(started.high_water);
        let capabilities = refs.world.shared.lock().unwrap().capabilities.clone();
        self.shared
            .lock()
            .unwrap()
            .begin_session(cache, capabilities, &[], Vec::new());
    }

    /// Draws and answers what the page asks for until it asks for nothing more. Returns
    /// whether it asked for anything.
    async fn pump(&mut self, refs: &Refs) -> bool {
        let world = &refs.world;
        let mut asked = false;
        loop {
            self.harness.run_steps(FRAMES_PER_FLUSH);
            let Ok(action) = self.inbox.try_recv() else {
                return asked;
            };
            asked = true;
            match action {
                Action::Feature(feature) => {
                    let reply = match feature.request.clone() {
                        FeatureRequest::Query(query) => {
                            if let Query::Lanes(LanesQuery::GetLane { lane_id }) = &query {
                                self.lane_reads.push(lane_id.to_string());
                            }
                            if feature.feature == FeatureId::Lanes
                                && let Some(lanes) =
                                    self.shared.lock().unwrap().features.lanes_mut()
                            {
                                lanes.query_sending(feature.tag);
                            }
                            FeatureReply::Query(Ok(self.query(world, query).await))
                        }
                        FeatureRequest::Command(command) => {
                            match self.post(world, RequestBody::Command(command)).await {
                                ReplyResult::Success(ReplyPayload::Command(reply)) => {
                                    FeatureReply::Command(Ok(reply))
                                }
                                other => panic!("{other:?}"),
                            }
                        }
                    };
                    self.shared
                        .lock()
                        .unwrap()
                        .features
                        .reply(feature.feature, feature.tag, reply);
                }
                Action::Command { command, .. } => {
                    let result = self.post(world, RequestBody::Command(command)).await;
                    assert!(matches!(result, ReplyResult::Success(_)), "{result:?}");
                }
                Action::QuestionContext {
                    thread,
                    group,
                    request,
                    ..
                } => {
                    let QueryReply::Questions(QuestionsReply::GroupContext(context)) = self
                        .query(
                            world,
                            Query::Questions(QuestionsQuery::GetQuestionGroupContext(
                                QuestionGroupContextQuery {
                                    thread,
                                    group_id: group.clone(),
                                },
                            )),
                        )
                        .await
                    else {
                        panic!("a group context");
                    };
                    self.shared.lock().unwrap().cache.question_contexts.insert(
                        group.to_string(),
                        QuestionContext::Loaded {
                            request,
                            context: Box::new(context),
                        },
                    );
                }
                Action::OldQuestions { thread, group, .. } => {
                    self.old_reads += 1;
                    let QueryReply::Questions(QuestionsReply::Questions(listed)) = self
                        .query(
                            world,
                            Query::Questions(QuestionsQuery::ListQuestions(PendingQuery {
                                thread: Some(thread),
                                pending_only: false,
                                page: Default::default(),
                            })),
                        )
                        .await
                    else {
                        panic!("the thread's questions");
                    };
                    let found = listed
                        .items
                        .into_iter()
                        .filter(|q| q.group.id == group)
                        .collect();
                    self.shared
                        .lock()
                        .unwrap()
                        .cache
                        .old_questions
                        .insert(group.to_string(), OldQuestions::Loaded(found));
                }
                Action::ApprovalInput(approval) => {
                    let QueryReply::Approvals(ApprovalsReply::ApprovalInput(chunk)) = self
                        .query(
                            world,
                            Query::Approvals(ApprovalsQuery::GetApprovalInput(
                                workbench_protocol::queries::GetApprovalInput {
                                    approval_id: approval.id.clone(),
                                    core_epoch: approval.core_epoch,
                                    approval_revision: approval.revision,
                                    offset: workbench_protocol::wire::ByteOffset(0),
                                    max_bytes: 65536,
                                },
                            )),
                        )
                        .await
                    else {
                        panic!("the approval's input");
                    };
                    self.shared
                        .lock()
                        .unwrap()
                        .cache
                        .approval_inputs
                        .insert(approval.id.to_string(), chunk.text);
                }
                _ => {}
            }
        }
    }

    /// Pumps until `done`. Nothing reaches the page but what it asks for, so a page that asks
    /// for nothing and is not there yet never will be.
    #[track_caller]
    pub(super) fn until<'a>(
        &'a mut self,
        refs: &'a Refs,
        done: impl Fn(&WebPage) -> bool + 'a,
    ) -> impl std::future::Future<Output = ()> + 'a {
        let waited_at = std::panic::Location::caller();
        async move {
            loop {
                let asked = self.pump(refs).await;
                if done(self) {
                    return;
                }
                assert!(
                    asked,
                    "the wait at {waited_at} has nothing left to read; drawn: {:?}",
                    self.harness
                        .query_all_by_role(Role::Label)
                        .chain(self.harness.query_all_by_role(Role::Button))
                        .filter_map(|node| {
                            let node = node.accesskit_node();
                            node.label().or_else(|| node.value())
                        })
                        .collect::<Vec<_>>()
                );
            }
        }
    }

    pub(super) fn shows(&self, label: &str) -> bool {
        self.harness.query_all_by_label(label).next().is_some()
    }

    pub(super) fn shows_part(&self, part: &str) -> bool {
        self.harness
            .query_all_by_label_contains(part)
            .next()
            .is_some()
    }

    pub(super) fn thumbnails(&self) -> usize {
        self.harness
            .query_all_by_role(Role::Image)
            .filter(|node| {
                node.accesskit_node()
                    .label()
                    .is_some_and(|label| label.contains(".png"))
            })
            .count()
    }

    pub(super) async fn click(&mut self, refs: &Refs, label: &str) {
        self.until(refs, |w| {
            w.harness
                .query_all_by_role_and_label(Role::Button, label)
                .next()
                .is_some()
        })
        .await;
        self.harness
            .query_all_by_role_and_label(Role::Button, label)
            .next()
            .expect("the button")
            .click();
        self.pump(refs).await;
    }

    async fn click_part(&mut self, refs: &Refs, part: &str) {
        self.until(refs, |w| w.shows_part(part)).await;
        self.harness
            .query_all_by_label_contains(part)
            .next()
            .expect("the button")
            .click();
        self.pump(refs).await;
    }

    /// Writes `text` into the answer of the lowest open card that has none, through the edit
    /// sheet.
    async fn write(&mut self, refs: &Refs, text: &str) {
        self.until(refs, |w| w.shows(HINT)).await;
        self.harness
            .query_all_by_role_and_label(Role::Button, HINT)
            .last()
            .expect("an empty answer")
            .click();
        self.pump(refs).await;
        self.harness.get_by_role(Role::MultilineTextInput).focus();
        self.harness.run_steps(2);
        self.harness
            .get_by_role(Role::MultilineTextInput)
            .type_text(text);
        self.harness.run_steps(2);
        self.click(refs, "Done").await;
    }
}
