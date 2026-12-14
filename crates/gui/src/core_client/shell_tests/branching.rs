//! Branching in the conversation (ADR 0045 E8): the footer under a completed turn, the
//! versions of a turn, and the history a branch shows before anything is sent in it. The
//! screen is driven against a stand-in core that pages each thread's rows as the real one
//! does, so what is asked for, and when, is part of what is checked.
use std::collections::BTreeMap;

use egui_kittest::kittest::Queryable;
use workbench_protocol::commands::Command;
use workbench_protocol::errors::{ErrorCode, RetryAdvice, WorkbenchError};
use workbench_protocol::events::UiEvent;
use workbench_protocol::ids::PageCursor;
use workbench_protocol::namespaces::ConversationCommand;
use workbench_protocol::namespaces::workspace::WorkspaceEvent;

use super::history_refresh::{commit, replace_with_snapshot};
use super::*;
use egui_kittest::kittest::NodeT;

use crate::core_client::connection::tests::reject_command;

const SIZE: egui::Vec2 = egui::vec2(1440.0, 900.0);
const BRANCH: &str = "Branch from here";

fn row(
    thread: &str,
    run: &str,
    index: u64,
    role: &str,
    text: &str,
    len: Option<u64>,
) -> CommittedMessage {
    view(json!({
        "thread": thread, "run": run, "index": index.to_string(), "role": role,
        "content": {"type": "inline", "payload": {"text": text}},
        "context_len": len.map(|len| len.to_string()),
    }))
}

/// A completed turn: the person's message, the reply, and the boundary that ends it.
fn turn(thread: &str, run: &str, first: u64, name: &str, len: u64) -> Vec<CommittedMessage> {
    vec![
        row(
            thread,
            run,
            first,
            "user",
            &format!("{name} question"),
            None,
        ),
        row(
            thread,
            run,
            first + 1,
            "assistant",
            &format!("{name} reply"),
            None,
        ),
        row(thread, run, first + 2, "turn_boundary", "", Some(len)),
    ]
}

fn summary(id: &str, title: &str, origin: Option<(&str, &str, u64)>) -> ThreadSummary {
    view(json!({
        "id": id, "project": "proj-1", "title": title, "state": "idle",
        "branch_origin": origin.map(|(parent, run, len)| json!({
            "parent_thread": parent,
            "point": {"source_run_id": run, "context_len": len.to_string()},
        })),
        "revision": "3", "updated_at": "1793799134000",
    }))
}

fn run(id: &str, thread: &str, role: &str) -> RunSummary {
    view(json!({"id": id, "thread": thread, "role": role, "phase": "done", "revision": "4"}))
}

/// The rows of each thread, paged newest first in pages of `page` rows.
struct Core {
    rows: BTreeMap<String, Vec<CommittedMessage>>,
    page: usize,
}

impl Core {
    fn page(&self, thread: &str, end: Option<usize>) -> Page<CommittedMessage> {
        let all = self.rows.get(thread).cloned().unwrap_or_default();
        let end = end.unwrap_or(all.len());
        let start = end.saturating_sub(self.page);
        Page {
            items: all[start..end].to_vec(),
            next_cursor: (start > 0).then(|| PageCursor::new(start.to_string()).unwrap()),
            snapshot_revision: Revision(1),
        }
    }

    /// Answers one history read the way the core does.
    fn answer(&self, screen: &Screen, thread: &ThreadId, older: bool) {
        let mut shared = screen.shared.lock().unwrap();
        let end = older
            .then(|| shared.cache.older.get(thread.as_str()).cloned().flatten())
            .flatten()
            .map(|cursor| cursor.as_str().parse().unwrap());
        let page = self.page(thread.as_str(), end);
        shared.cache.history_page(thread.as_str(), page, older);
    }
}

/// What the screen asked of the core while it was driven.
#[derive(Default)]
struct Ledger {
    /// Every history read: the thread, and whether it was the next older page.
    reads: Vec<(String, bool)>,
    commands: Vec<Command>,
    /// Commands left through a feature (they go to the core as well, but not as `Action::Command`).
    feature_commands: usize,
}

impl Ledger {
    fn older_reads(&self, thread: &str) -> usize {
        self.reads
            .iter()
            .filter(|(read, older)| read == thread && *older)
            .count()
    }

    fn branch_commands(&self) -> Vec<(ThreadId, String, u64)> {
        self.commands
            .iter()
            .filter_map(|command| match command {
                Command::Conversation(ConversationCommand::BranchThread {
                    thread,
                    fork_seed,
                    ..
                }) => Some((
                    thread.clone(),
                    fork_seed.source_run_id.to_string(),
                    fork_seed.context_len.get(),
                )),
                _ => None,
            })
            .collect()
    }
}

/// Draws, and answers each history read from `core`, until the screen asks for nothing more.
fn drive(screen: &mut Screen, core: &Core, ledger: &mut Ledger) {
    for _ in 0..40 {
        let mut answered = false;
        for action in screen.settle() {
            match action {
                Action::History(thread, None, older) => {
                    ledger.reads.push((thread.to_string(), older));
                    core.answer(screen, &thread, older);
                    answered = true;
                }
                Action::Command { command, .. } => ledger.commands.push(command),
                Action::Feature(FeatureAction {
                    request: FeatureRequest::Command(_),
                    ..
                }) => ledger.feature_commands += 1,
                _ => {}
            }
        }
        if !answered {
            // What was pressed or answered is drawn by the next frames.
            screen.harness.run_steps(2);
            return;
        }
    }
    panic!("the screen kept asking for history");
}

fn select(screen: &mut Screen, thread: &str) {
    screen.harness.state_mut().selected = Some(ThreadId::new(thread).unwrap());
}

fn selected(screen: &Screen) -> String {
    screen
        .harness
        .state()
        .selected
        .as_ref()
        .unwrap()
        .to_string()
}

fn footers(screen: &Screen) -> usize {
    screen.harness.query_all_by_label(BRANCH).count()
}

fn shows(screen: &Screen, text: &str) -> bool {
    screen.harness.query_by_label(text).is_some()
}

/// thr-1 holds three completed turns (boundaries at 2, 5 and 8). `forks` are the other
/// threads, `(id, parent, run, len)`, and `rows` the rows of threads the fixture lacks.
fn world(
    forks: &[(&str, &str, &str, u64)],
    extra: &[(&str, Vec<CommittedMessage>)],
    page: usize,
) -> (Screen, Core) {
    world_selecting(forks, extra, page, "thr-1")
}

/// [`world`] with `selected` the thread the screen is built showing.
fn world_selecting(
    forks: &[(&str, &str, &str, u64)],
    extra: &[(&str, Vec<CommittedMessage>)],
    page: usize,
    selected: &str,
) -> (Screen, Core) {
    let mut rows: BTreeMap<String, Vec<CommittedMessage>> = BTreeMap::new();
    let mut thr_1 = Vec::new();
    for (at, name) in ["one", "two", "three"].iter().enumerate() {
        thr_1.extend(turn(
            "thr-1",
            "run-1",
            at as u64 * 3,
            name,
            at as u64 * 3 + 2,
        ));
    }
    rows.insert("thr-1".into(), thr_1);
    for (thread, thread_rows) in extra {
        rows.insert((*thread).to_owned(), thread_rows.clone());
    }
    let core = Core { rows, page };
    let local = super::super::local::LocalPanes::new(
        Arc::new(crate::diff::FixtureDiffSource::empty()),
        None,
    );
    let forks: Vec<_> = forks
        .iter()
        .map(|f| (f.0.to_owned(), f.1.to_owned(), f.2.to_owned(), f.3))
        .collect();
    let screen = screen_from_outbox_selecting(SIZE, local, 256, selected, |shared| {
        let cache = &mut shared.cache;
        cache.questions.clear();
        cache.approvals.clear();
        cache.history.remove("thr-1");
        cache.history_not_asked("thr-1");
        for (id, parent, run_id, len) in &forks {
            BRANCH_THREADS.with_borrow_mut(|known| known.insert(id.clone()));
            let origin = Some((parent.as_str(), run_id.as_str(), *len));
            cache
                .threads
                .insert(id.clone(), summary(id, &format!("Branch {id}"), origin));
        }
    });
    (screen, core)
}

/// Turns thr-1's first page into the one the core would send.
fn read_first_page(screen: &Screen, core: &Core, thread: &str) {
    core.answer(screen, &ThreadId::new(thread).unwrap(), false);
}

/// A thread id and the (parent, run, context_len) it was branched at, if any.
type Seeded<'a> = (&'a str, Option<(&'a str, &'a str, u64)>);

fn add_threads(screen: &Screen, threads: &[Seeded<'_>], runs: &[(&str, &str, &str)]) {
    let mut shared = screen.shared.lock().unwrap();
    for (id, origin) in threads {
        BRANCH_THREADS.with_borrow_mut(|known| known.insert((*id).to_owned()));
        shared
            .cache
            .threads
            .insert((*id).into(), summary(id, &format!("Branch {id}"), *origin));
    }
    for (id, thread, role) in runs {
        shared
            .cache
            .runs
            .insert((*id).into(), run(id, thread, role));
    }
}

// Given: thr-1 with three completed turns
// When: the conversation is drawn
// Then: each completed turn offers one "Branch from here", the boundary rows draw nothing else, and
//       with no fork there is no version control
#[test]
fn every_completed_turn_offers_one_branch_and_no_version_without_a_fork() {
    let (mut screen, core) = world(&[], &[], 100);
    read_first_page(&screen, &core, "thr-1");
    screen.settle();
    assert_eq!(footers(&screen), 3);
    assert!(shows(&screen, "You: one question"));
    assert!(screen.harness.query_by_label_contains("Version ").is_none());
    screen.capture("branch-footers");
}

// Given: a footer pressed, and the core's reply and the thread's announcement arriving in
//        either order
// Then: exactly one BranchThread leaves, for that turn's run and message count and a fresh
//       destination; nothing else is sent; the draft of thr-1 is kept; the new thread is
//       selected when it exists, and shows the turn it was made from and nothing after it
#[test]
fn pressing_a_footer_reserves_the_branch_and_selects_it_with_the_draft_kept() {
    for reply_first in [true, false] {
        let (mut screen, core) = world(&[], &[], 100);
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .runs
            .insert("run-1".into(), run("run-1", "thr-1", "orchestrator"));
        read_first_page(&screen, &core, "thr-1");
        let mut ledger = Ledger::default();
        drive(&mut screen, &core, &mut ledger);
        screen.shared.lock().unwrap().drafts.insert(
            "thr-1".into(),
            crate::core_client::Draft {
                text: "keep this unsent draft".into(),
                revision: 1,
                ..Default::default()
            },
        );
        screen
            .harness
            .query_all_by_label(BRANCH)
            .nth(1)
            .unwrap()
            .click();
        drive(&mut screen, &core, &mut ledger);
        let sent = ledger.branch_commands();
        let [(target, run_id, len)] = &sent[..] else {
            panic!("one BranchThread: {sent:?}");
        };
        let (target, len) = (target.clone(), *len);
        assert_eq!((run_id.as_str(), len), ("run-1", 5));
        assert_eq!(
            selected(&screen),
            "thr-1",
            "nothing is selected before the reply"
        );
        assert!(shows(&screen, "Creating branch…"));
        // A second press while it is being created sends nothing.
        screen
            .harness
            .query_all_by_label(BRANCH)
            .nth(1)
            .unwrap()
            .click();
        drive(&mut screen, &core, &mut ledger);
        assert_eq!(ledger.branch_commands().len(), 1);

        let announce = |screen: &Screen| {
            add_threads(
                screen,
                &[(target.as_str(), Some(("thr-1", "run-1", 5)))],
                &[],
            );
        };
        if !reply_first {
            announce(&screen);
        }
        screen.shared.lock().unwrap().branching.created(&target);
        screen.harness.run_steps(2);
        if reply_first {
            // The core accepted it, but the projection does not hold the thread yet: the
            // composer could not know the role reserved for it, so the screen stays where it
            // is, still creating, and a press of the same turn sends nothing.
            assert_eq!(selected(&screen), "thr-1");
            assert!(shows(&screen, "Creating branch…"));
            screen
                .harness
                .query_all_by_label(BRANCH)
                .nth(1)
                .unwrap()
                .click();
            drive(&mut screen, &core, &mut ledger);
            assert_eq!(ledger.branch_commands().len(), 1);
            announce(&screen);
        }
        drive(&mut screen, &core, &mut ledger);
        assert_eq!(selected(&screen), target.as_str());
        // The first frame the branch is selected in already holds the composer to the role
        // of the conversation it was made from.
        let activity = {
            let shared = screen.shared.lock().unwrap();
            super::super::conversation::activity(&shared.cache, &target, None)
        };
        assert!(activity.started);
        assert_eq!(
            activity.role(workbench_protocol::commands::ComposerRole::Worker),
            workbench_protocol::commands::ComposerRole::Orchestrator
        );
        assert!(shows(&screen, "You: one question"));
        assert!(shows(&screen, "two reply"));
        assert!(
            !shows(&screen, "You: three question"),
            "the parent's next turn is not inherited"
        );
        assert!(shows(
            &screen,
            "Branch point: history above is from “Fix login redirect”. This conversation continues below."
        ));
        assert_eq!(
            screen.shared.lock().unwrap().drafts["thr-1"].text,
            "keep this unsent draft"
        );
        assert_eq!(ledger.commands.len(), 1, "only the reservation was sent");
    }
}

// Given: a BranchThread the core refused
// Then: the reason is shown at that footer, the selection and the draft stay, and pressing
//       again names the same destination
#[tokio::test]
async fn a_refused_branch_shows_why_keeps_the_selection_and_retries_the_same_thread() {
    let (mut screen, core) = world(&[], &[], 100);
    read_first_page(&screen, &core, "thr-1");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    screen.shared.lock().unwrap().drafts.insert(
        "thr-1".into(),
        crate::core_client::Draft {
            text: "typed".into(),
            revision: 1,
            ..Default::default()
        },
    );
    screen
        .harness
        .query_all_by_label(BRANCH)
        .next()
        .unwrap()
        .click();
    drive(&mut screen, &core, &mut ledger);
    reject_command(
        &screen.shared,
        &screen.harness.ctx,
        branch_command(&ledger),
        WorkbenchError::new(
            ErrorCode::InvalidRequest,
            "cannot branch from a thread that belongs to a lane",
            RetryAdvice::Never,
        ),
        false,
    )
    .await;
    screen.harness.run_steps(2);
    let reason = "core refused the request: InvalidRequest: cannot branch from a thread that belongs to a lane";
    assert_painted_and_named(&screen, &format!("Branch not confirmed: {reason}"));
    assert_painted_and_named(&screen, reason);
    assert_eq!(selected(&screen), "thr-1");
    assert_eq!(screen.shared.lock().unwrap().drafts["thr-1"].text, "typed");
    screen.capture("branch-refused");
    hover_reason(&mut screen, &format!("Branch not confirmed: {reason}"));
    assert_eq!(
        screen.harness.query_all_by_label(reason).count(),
        1,
        "an unchanged reason is not duplicated in a tooltip"
    );

    screen
        .harness
        .query_all_by_label(BRANCH)
        .next()
        .unwrap()
        .click();
    drive(&mut screen, &core, &mut ledger);
    let sent = ledger.branch_commands();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1], "a retry names the same destination");
    assert!(
        screen
            .harness
            .query_by_label_contains("Branch not confirmed")
            .is_none()
    );
}

fn assert_painted_and_named(screen: &Screen, expected: &str) {
    fn paints(shape: &egui::Shape, expected: &str) -> bool {
        match shape {
            egui::Shape::Text(text) => text.galley.text() == expected,
            egui::Shape::Vec(shapes) => shapes.iter().any(|shape| paints(shape, expected)),
            _ => false,
        }
    }
    screen.harness.get_by_label(expected);
    assert!(
        screen
            .harness
            .output()
            .shapes
            .iter()
            .any(|shape| paints(&shape.shape, expected)),
        "not painted: {expected}"
    );
}

fn hover_reason(screen: &mut Screen, turn_label: &str) {
    screen.harness.ctx.global_style_mut(|style| {
        style.interaction.tooltip_delay = 0.0;
        style.interaction.show_tooltips_only_when_still = false;
    });
    screen.harness.get_by_label(turn_label).hover();
    screen.harness.run_steps(2);
}

fn branch_command(ledger: &Ledger) -> Command {
    ledger
        .commands
        .iter()
        .find(|c| {
            matches!(
                c,
                Command::Conversation(ConversationCommand::BranchThread { .. })
            )
        })
        .expect("branch button sends BranchThread")
        .clone()
}

async fn show_branch_rejection(message: &str, via_receipt: bool) -> Screen {
    let (mut screen, core) = world(&[], &[], 100);
    read_first_page(&screen, &core, "thr-1");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    screen
        .harness
        .query_all_by_label(BRANCH)
        .next()
        .unwrap()
        .click();
    drive(&mut screen, &core, &mut ledger);
    reject_command(
        &screen.shared,
        &screen.harness.ctx,
        branch_command(&ledger),
        WorkbenchError::new(ErrorCode::RestoreBlocked, message, RetryAdvice::Never),
        via_receipt,
    )
    .await;
    screen.harness.run_steps(2);
    screen
}

const RESTORE_REFUSAL: &str =
    "実行 run-1 の復元に失敗しました: run run-old は保持期間を過ぎて削除されたスレッドに属します";

#[tokio::test]
async fn immediate_and_receipt_branch_refusals_are_painted_and_named_in_english() {
    for (via_receipt, framing) in [(false, "core refused the request: "), (true, "")] {
        let screen = show_branch_rejection(RESTORE_REFUSAL, via_receipt).await;
        let reason = format!(
            "{framing}RestoreBlocked: Could not restore run run-1: Run run-old belongs to a thread deleted after its retention period expired."
        );
        assert_painted_and_named(&screen, &format!("Branch not confirmed: {reason}"));
        assert_painted_and_named(&screen, &reason);
    }
}

#[tokio::test]
async fn an_untranslated_branch_refusal_keeps_the_raw_reason_only_on_the_turn_hover() {
    let mut screen = show_branch_rejection("未登録の分岐診断", false).await;
    let raw = "core refused the request: RestoreBlocked: 未登録の分岐診断";
    let shown = format!(
        "core refused the request: RestoreBlocked: {}",
        crate::model::failure_text::UNTRANSLATED,
    );
    let turn_label = format!("Branch not confirmed: {shown}");
    assert_painted_and_named(&screen, &turn_label);
    assert_painted_and_named(&screen, &shown);
    assert!(
        screen
            .harness
            .query_by_label_contains("未登録の分岐診断")
            .is_none()
    );

    hover_reason(&mut screen, &turn_label);
    assert_painted_and_named(&screen, raw);
}

#[tokio::test]
async fn a_non_branch_refusal_keeps_the_footer_reason_untranslated() {
    for (via_receipt, framing) in [(false, "core refused the request: "), (true, "")] {
        let mut screen = screen(SIZE);
        reject_command(
            &screen.shared,
            &screen.harness.ctx,
            Command::Execution(workbench_protocol::namespaces::ExecutionCommand::StopChat(
                workbench_protocol::commands::StopChat::root_only(
                    ThreadId::new("thr-1").unwrap(),
                    RunId::new("run-1").unwrap(),
                ),
            )),
            WorkbenchError::new(
                ErrorCode::RestoreBlocked,
                RESTORE_REFUSAL,
                RetryAdvice::Never,
            ),
            via_receipt,
        )
        .await;
        screen.harness.run_steps(2);
        assert_painted_and_named(
            &screen,
            &format!("{framing}RestoreBlocked: {RESTORE_REFUSAL}"),
        );
        assert!(
            screen
                .harness
                .query_by_label_contains("Branch not confirmed")
                .is_none()
        );
    }
}

// Given: a branch of the first turn that has not been sent anything, and the source run's role
//        is the Orchestrator
// When: it is selected
// Then: before any message it shows the parent's rows through the point and the branch point,
//       asks the core for nothing but history, and its composer is held to the source role
#[test]
fn an_unsent_branch_shows_its_inheritance_and_holds_the_composer_to_the_source_role() {
    let (mut screen, core) = world(&[("thr-branch-f", "thr-1", "run-1", 2)], &[], 100);
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert("run-1".into(), run("run-1", "thr-1", "orchestrator"));
    select(&mut screen, "thr-branch-f");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    assert!(shows(&screen, "You: one question"));
    assert!(shows(&screen, "one reply"));
    assert!(!shows(&screen, "You: two question"));
    assert!(shows(
        &screen,
        "Branch point: history above is from “Fix login redirect”. This conversation continues below."
    ));
    assert!(
        ledger.commands.is_empty(),
        "nothing but reads left: {:?}",
        ledger.commands.len()
    );
    let activity = {
        let shared = screen.shared.lock().unwrap();
        super::super::conversation::activity(
            &shared.cache,
            &ThreadId::new("thr-branch-f").unwrap(),
            None,
        )
    };
    assert!(activity.started);
    assert_eq!(
        activity.role(workbench_protocol::commands::ComposerRole::Worker),
        workbench_protocol::commands::ComposerRole::Orchestrator
    );
    screen.capture("branch-inherited");
}

#[test]
fn enter_sends_to_the_branch_while_workspace_details_refresh() {
    let child = "thr-branch-f";
    let (mut screen, core) = world(&[(child, "thr-1", "run-1", 2)], &[], 100);
    select(&mut screen, child);
    drive(&mut screen, &core, &mut Ledger::default());

    screen.harness.get_by_label("Message").focus();
    screen.harness.step();
    screen
        .harness
        .get_by_label("Message")
        .type_text("child message");
    screen.harness.step();
    assert!(screen.harness.get_by_label("Message").is_focused());
    {
        let mut shared = screen.shared.lock().unwrap();
        assert_eq!(shared.drafts[child].text, "child message");
        assert!(
            shared
                .features
                .workspace()
                .unwrap()
                .model()
                .details
                .contains_key(child)
        );
        // A background invalidation is not a model edit. Hold the detail reply until
        // after Enter so that the refresh and the keystroke always overlap.
        shared
            .features
            .event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
                revision: Revision(2),
            }));
    }

    screen.harness.key_press(egui::Key::Enter);
    screen.harness.step();
    let actions: Vec<_> = std::iter::from_fn(|| screen.actions.try_recv().ok()).collect();
    assert!(actions.iter().any(|action| matches!(
        action,
        Action::Feature(FeatureAction {
            feature: FeatureId::Workspace,
            request: FeatureRequest::Query(Query::Workspace(WorkspaceQuery::GetThreadDetail(target))),
            ..
        }) if target.thread.as_str() == child
    )));
    assert!(!actions.iter().any(|action| matches!(
        action,
        Action::Feature(FeatureAction {
            feature: FeatureId::Workspace,
            request: FeatureRequest::Command(_),
            ..
        })
    )));
    let chats: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Command {
                command: Command::Conversation(ConversationCommand::SendChat(chat)),
                ..
            } => Some((chat.thread.as_str(), chat.text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(chats, [(child, "child message")]);
}

// Given: a branch of the first of three turns, the parent's newest page holding only the last
//        turn, and pages of three rows
// When: the branch is selected
// Then: the older pages are asked for one at a time and without any press until the point is in
//       a page, each once while it is on its way, and no row after the point is shown
#[test]
fn an_old_branch_point_is_found_by_reading_older_pages_by_itself() {
    let (mut screen, core) = world(&[("thr-branch-f", "thr-1", "run-1", 2)], &[], 3);
    read_first_page(&screen, &core, "thr-1");
    select(&mut screen, "thr-branch-f");
    let mut seen = Ledger::default();
    // The branch's own first page, then the first older page of thr-1 is asked for.
    for _ in 0..4 {
        for action in screen.settle() {
            if let Action::History(thread, None, older) = action {
                seen.reads.push((thread.to_string(), older));
                if thread.as_str() == "thr-branch-f" {
                    core.answer(&screen, &thread, older);
                }
            }
        }
    }
    assert_eq!(
        seen.older_reads("thr-1"),
        1,
        "one ask while the page is on its way"
    );
    assert!(
        !shows(&screen, "You: one question"),
        "nothing is inherited before the point is in"
    );
    let mut ledger = Ledger::default();
    core.answer(&screen, &ThreadId::new("thr-1").unwrap(), true);
    drive(&mut screen, &core, &mut ledger);
    assert_eq!(seen.older_reads("thr-1") + ledger.older_reads("thr-1"), 2);
    assert!(shows(&screen, "You: one question"));
    assert!(shows(&screen, "one reply"));
    assert!(!shows(&screen, "You: two question"));
    assert!(!shows(&screen, "three reply"));
}

fn displaying_only_inherited_history() -> (Screen, Core) {
    let (mut screen, core) = world(&[("fork", "thr-1", "run-1", 2)], &[], 100);
    select(&mut screen, "fork");
    drive(&mut screen, &core, &mut Ledger::default());
    assert!(shows(&screen, "one reply"));
    (screen, core)
}

#[test]
fn refresh_keeps_inherited_messages_past_sixteen_pages_and_a_boundary_only_page() {
    let (mut screen, mut core) = displaying_only_inherited_history();
    core.page = 1;
    // The parent grew since the last cut. One-row pages put the branch point on a
    // different page from its reply, beyond even the previous sixteen-page limit.
    let mut parent = turn("thr-1", "run-1", 0, "refreshed", 2);
    parent.extend((3..22).map(|i| row("thr-1", "run-1", i, "assistant", "after fork", None)));
    let pages_to_the_point = parent.len() - 2;
    core.rows.insert("thr-1".into(), parent);
    replace_with_snapshot(&screen, |_| {});

    let ask = |screen: &mut Screen, expected: &str, earlier: bool| {
        let reads: Vec<_> = screen
            .settle()
            .into_iter()
            .filter_map(|action| match action {
                Action::History(thread, None, older) => Some((thread.to_string(), older)),
                _ => None,
            })
            .collect();
        assert!(
            shows(screen, "one reply"),
            "waiting for {expected}, {reads:?}"
        );
        assert!(!shows(screen, "refreshed reply"));
        assert_eq!(reads, [(expected.into(), earlier)]);
        assert!(
            screen
                .harness
                .get_by_label(BRANCH)
                .accesskit_node()
                .is_disabled()
        );
        core.answer(screen, &ThreadId::new(expected).unwrap(), earlier);
    };
    ask(&mut screen, "fork", false);
    for count in 0..pages_to_the_point {
        ask(&mut screen, "thr-1", count != 0);
    }
    // The point is now present, but even its branch footer is not a replacement for
    // the inherited reply. The next page must come without scrolling the old cut.
    ask(&mut screen, "thr-1", true);
    screen.settle();
    assert!(!shows(&screen, "one reply"));
    assert!(shows(&screen, "refreshed reply"));
    assert!(!shows(&screen, "after fork"));
    assert!(
        !screen
            .harness
            .get_by_label(BRANCH)
            .accesskit_node()
            .is_disabled()
    );
}

#[test]
fn refresh_does_not_keep_history_from_a_deleted_parent() {
    let (mut screen, core) = displaying_only_inherited_history();
    replace_with_snapshot(&screen, |cache| {
        cache.threads.remove("thr-1");
    });
    let initial = screen.settle();
    assert!(!shows(&screen, "one reply"));
    assert!(
        !initial
            .iter()
            .any(|a| matches!(a, Action::History(t, _, _) if t.as_str() == "thr-1"))
    );
    read_first_page(&screen, &core, "fork");
    screen.settle();
    assert!(
        screen
            .harness
            .query_by_label_contains("Could not read inherited history")
            .is_some()
    );
    assert!(!shows(&screen, "one reply"));
}

#[test]
fn refresh_releases_inherited_rows_on_a_failed_parent_read() {
    let (mut screen, mut core) = displaying_only_inherited_history();
    core.page = 1;
    replace_with_snapshot(&screen, |_| {});
    screen.settle();
    read_first_page(&screen, &core, "fork");
    screen.settle();
    read_first_page(&screen, &core, "thr-1");
    assert!(
        screen
            .settle()
            .iter()
            .any(|a| matches!(a, Action::History(t, None, true) if t.as_str() == "thr-1"))
    );
    assert!(shows(&screen, "one reply"));
    screen.shared.lock().unwrap().cache.older_failed("thr-1");
    assert!(
        !screen
            .settle()
            .iter()
            .any(|a| matches!(a, Action::History(..)))
    );
    assert!(
        screen
            .harness
            .query_by_label_contains("Could not read inherited history")
            .is_some()
    );
    assert!(!shows(&screen, "one reply"));
}

// Given: a branch whose point is found in the parent's second older page, which still has older
//        rows above it
// Then: the rows above the point are read like any thread's older pages, as the view reaches them
#[test]
fn rows_above_the_found_point_are_read_as_older_pages_of_the_parent() {
    let (mut screen, core) = world(&[("thr-branch-f", "thr-1", "run-1", 5)], &[], 3);
    read_first_page(&screen, &core, "thr-1");
    select(&mut screen, "thr-branch-f");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    assert!(shows(&screen, "You: one question"), "{:?}", ledger.reads);
    assert!(shows(&screen, "two reply"));
    assert!(!shows(&screen, "You: three question"));
}

// Given: a branch whose parent is not read yet
// When: the branch is selected, another thread is selected before the parent's page arrives, and the
//       page arrives
// Then: the other thread shows none of the parent's rows; coming back shows the inheritance without
//       asking for the page again
#[test]
fn a_late_page_never_lands_in_another_threads_view() {
    let (mut screen, core) = world(&[("thr-branch-f", "thr-1", "run-1", 2)], &[], 100);
    select(&mut screen, "thr-branch-f");
    let mut seen = Ledger::default();
    for _ in 0..3 {
        for action in screen.settle() {
            if let Action::History(thread, None, older) = action {
                seen.reads.push((thread.to_string(), older));
                if thread.as_str() == "thr-branch-f" {
                    core.answer(&screen, &thread, older);
                }
            }
        }
    }
    assert!(seen.reads.contains(&("thr-1".to_owned(), false)));
    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    screen.settle();
    assert_eq!(selected(&screen), "thr-2");
    read_first_page(&screen, &core, "thr-1");
    screen.settle();
    assert!(!shows(&screen, "You: one question"));
    assert!(!shows(&screen, "one reply"));
    select(&mut screen, "thr-branch-f");
    let mut after = Ledger::default();
    drive(&mut screen, &core, &mut after);
    assert!(shows(&screen, "You: one question"));
    assert!(!after.reads.contains(&("thr-1".to_owned(), false)));
}

// Given: thr-1 with forks of its first turn, a fork of its second, a fork of another project's
//        namesake, a thread that was a rewind (no branch origin), and a branch of a branch
// When: the versions are chosen with the arrows and the list
// Then: the first turn has three versions in id order and the second two, only a selection is made
//       each time (no command leaves), and the grandchild's own turn lists its own fork
#[test]
fn versions_are_chosen_by_selection_alone_across_siblings_turns_and_generations() {
    let own = vec![
        row("thr-branch-a", "run-a", 0, "user", "a question", None),
        row("thr-branch-a", "run-a", 1, "assistant", "a reply", None),
        row("thr-branch-a", "run-a", 2, "turn_boundary", "", Some(4)),
    ];
    let (mut screen, core) = world(
        &[
            ("thr-branch-b", "thr-1", "run-1", 2),
            ("thr-branch-a", "thr-1", "run-1", 2),
            ("thr-branch-c", "thr-1", "run-1", 5),
            ("thr-branch-gc", "thr-branch-a", "run-a", 4),
        ],
        &[("thr-branch-a", own)],
        100,
    );
    add_threads(
        &screen,
        &[("thr-branch-rewind", None)],
        &[("run-a", "thr-branch-a", "worker")],
    );
    read_first_page(&screen, &core, "thr-1");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    screen.harness.get_by_label("Version 1/3");
    screen.harness.get_by_label("Version 1/2");
    assert_eq!(
        screen
            .harness
            .query_all_by_label_contains("Version ")
            .count(),
        2
    );
    screen.capture("branch-versions");

    screen
        .harness
        .query_all_by_label("Next version")
        .next()
        .unwrap()
        .click();
    drive(&mut screen, &core, &mut ledger);
    assert_eq!(selected(&screen), "thr-branch-a");
    screen.harness.get_by_label("Version 2/3");
    screen.harness.get_by_label("Version 1/2");
    assert!(shows(&screen, "a reply"));
    assert!(!shows(&screen, "You: two question"));
    screen.capture("branch-version-2");

    screen.harness.get_by_label("Version 2/3").click();
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label_contains("Version 3: Branch thr-branch-b")
        .click();
    drive(&mut screen, &core, &mut ledger);
    assert_eq!(selected(&screen), "thr-branch-b");
    screen.harness.get_by_label("Version 3/3");
    assert!(shows(&screen, "one reply"));
    assert!(!shows(&screen, "a reply"));

    screen
        .harness
        .query_all_by_label("Previous version")
        .next()
        .unwrap()
        .click();
    drive(&mut screen, &core, &mut ledger);
    assert_eq!(selected(&screen), "thr-branch-a");
    screen
        .harness
        .query_all_by_label("Previous version")
        .next()
        .unwrap()
        .click();
    drive(&mut screen, &core, &mut ledger);
    assert_eq!(selected(&screen), "thr-1");

    select(&mut screen, "thr-branch-gc");
    drive(&mut screen, &core, &mut ledger);
    assert!(shows(&screen, "You: one question"));
    assert!(shows(&screen, "a reply"));
    assert!(!shows(&screen, "two reply"));
    assert!(
        ledger.commands.is_empty(),
        "choosing versions sent {:?}",
        ledger.commands.len()
    );
}

// Given: thr-1 with one fork of its first turn
// When: the first turn's footer is pressed again
// Then: one more BranchThread leaves, for that turn's run and message count and a destination
//       other than the existing fork; nothing else is sent
#[test]
fn branching_a_turn_again_reserves_a_new_sibling_destination() {
    let (mut screen, core) = world(&[("thr-branch-a", "thr-1", "run-1", 2)], &[], 100);
    read_first_page(&screen, &core, "thr-1");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    screen
        .harness
        .query_all_by_label(BRANCH)
        .next()
        .unwrap()
        .click();
    drive(&mut screen, &core, &mut ledger);
    let sent = ledger.branch_commands();
    let [(target, run_id, len)] = &sent[..] else {
        panic!("one BranchThread: {sent:?}");
    };
    assert_eq!((run_id.as_str(), *len), ("run-1", 2));
    assert_ne!(target.as_str(), "thr-branch-a");
    assert_eq!(ledger.commands.len(), 1, "only the reservation was sent");
}

// Given: a branch of the first turn that was sent a message (its own turn is committed), and
//        thr-1 holding later turns; a new connection that is built showing that branch
// When: its history is read
// Then: the screen shows the inherited first turn and the branch point, then the branch's own
//       turn, and nothing of the parent's later turns; only history reads leave the screen,
//       whether as a command or through a feature
#[test]
fn a_sent_branch_opened_by_a_new_connection_shows_its_inheritance_and_sends_nothing() {
    let child = "thr-branch-f";
    let own = turn(child, "run-f", 0, "own", 2);
    let (mut screen, core) =
        world_selecting(&[(child, "thr-1", "run-1", 2)], &[(child, own)], 100, child);
    add_threads(&screen, &[], &[("run-f", child, "worker")]);
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    assert_eq!(selected(&screen), child);
    assert!(shows(&screen, "You: one question"));
    assert!(shows(&screen, "one reply"));
    assert!(shows(
        &screen,
        "Branch point: history above is from “Fix login redirect”. This conversation continues below."
    ));
    assert!(shows(&screen, "You: own question"));
    assert!(shows(&screen, "own reply"));
    for later in [
        "You: two question",
        "two reply",
        "You: three question",
        "three reply",
    ] {
        assert!(
            !shows(&screen, later),
            "a later parent turn is shown: {later}"
        );
    }
    assert!(ledger.commands.is_empty(), "{:?}", ledger.commands.len());
    assert_eq!(ledger.feature_commands, 0, "a feature command left");
}

// Given: an unsent branch on screen, and the core then committing the person's message in it
// When: the committed row arrives as an event
// Then: the message shows at once below the inherited turn and the branch point, and still
//       nothing of the parent's later turns
#[test]
fn a_message_sent_in_a_branch_shows_at_once_below_what_it_inherited() {
    let child = "thr-branch-f";
    let (mut screen, core) = world(&[(child, "thr-1", "run-1", 2)], &[], 100);
    add_threads(&screen, &[], &[("run-f", child, "worker")]);
    select(&mut screen, child);
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    assert!(shows(&screen, "You: one question"));
    assert!(!shows(&screen, "You: child message"));

    {
        let cache = &mut screen.shared.lock().unwrap().cache;
        if cache.cursor().is_none() {
            cache.at(EventCursor {
                core_epoch: InstanceEpoch(1),
                sequence: Sequence(0),
            });
        }
        commit(cache, row(child, "run-f", 0, "user", "child message", None));
    }
    drive(&mut screen, &core, &mut ledger);
    assert!(shows(&screen, "You: child message"));
    assert!(shows(&screen, "You: one question"));
    assert!(shows(
        &screen,
        "Branch point: history above is from “Fix login redirect”. This conversation continues below."
    ));
    for later in [
        "You: two question",
        "two reply",
        "You: three question",
        "three reply",
    ] {
        assert!(
            !shows(&screen, later),
            "a later parent turn is shown: {later}"
        );
    }
    assert!(ledger.commands.is_empty(), "{:?}", ledger.commands.len());
    assert_eq!(ledger.feature_commands, 0, "a feature command left");
}

// Given: thr-1 with two forks of its first turn, each with a turn of its own
// When: the versions are walked with Next version from the parent to the last and back with
//       Previous version
// Then: each version shows its own turn after the inherited first turn and nothing of another
//       version's turn or of the parent's later turns, the position reads 1/3, 2/3, 3/3 on the
//       way, and no command leaves, as a command or through a feature
#[test]
fn walking_the_versions_with_the_arrows_shows_each_one_alone_and_sends_nothing() {
    let (a, b) = ("thr-branch-a", "thr-branch-b");
    let (mut screen, core) = world(
        &[(a, "thr-1", "run-1", 2), (b, "thr-1", "run-1", 2)],
        &[
            (a, turn(a, "run-a", 0, "alpha", 2)),
            (b, turn(b, "run-b", 0, "beta", 2)),
        ],
        100,
    );
    add_threads(
        &screen,
        &[],
        &[("run-a", a, "worker"), ("run-b", b, "worker")],
    );
    read_first_page(&screen, &core, "thr-1");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);

    let press = |screen: &mut Screen, ledger: &mut Ledger, arrow: &str| {
        screen
            .harness
            .query_all_by_label(arrow)
            .next()
            .unwrap_or_else(|| panic!("no {arrow:?} on screen"))
            .click();
        drive(screen, &core, ledger);
    };
    let alone = |screen: &Screen, version: &str, own: Option<&str>| {
        screen.harness.get_by_label(version);
        assert!(shows(screen, "You: one question"), "{version}");
        for other in ["alpha", "beta"] {
            assert_eq!(
                shows(screen, &format!("You: {other} question")),
                own == Some(other),
                "{version}: the turn of {other}"
            );
        }
        for parent_later in ["You: two question", "two reply", "You: three question"] {
            assert_eq!(
                shows(screen, parent_later),
                own.is_none(),
                "{version}: {parent_later}"
            );
        }
    };

    alone(&screen, "Version 1/3", None);
    assert_eq!(selected(&screen), "thr-1");
    press(&mut screen, &mut ledger, "Next version");
    assert_eq!(selected(&screen), a);
    alone(&screen, "Version 2/3", Some("alpha"));
    press(&mut screen, &mut ledger, "Next version");
    assert_eq!(selected(&screen), b);
    alone(&screen, "Version 3/3", Some("beta"));
    press(&mut screen, &mut ledger, "Previous version");
    assert_eq!(selected(&screen), a);
    alone(&screen, "Version 2/3", Some("alpha"));
    press(&mut screen, &mut ledger, "Previous version");
    assert_eq!(selected(&screen), "thr-1");
    alone(&screen, "Version 1/3", None);
    assert!(ledger.commands.is_empty(), "{:?}", ledger.commands.len());
    assert_eq!(ledger.feature_commands, 0, "a feature command left");
}

// Given: a fork whose own history is longer than a page
// Then: what it inherited appears once its own rows are all read, above them and not inside them
#[test]
fn what_a_branch_inherited_appears_above_its_own_rows_once_they_are_all_read() {
    let own: Vec<_> = (0..4)
        .flat_map(|at| {
            turn(
                "thr-branch-f",
                "run-f",
                at * 3,
                &format!("own{at}"),
                at * 3 + 2,
            )
        })
        .collect();
    let (mut screen, core) = world(
        &[("thr-branch-f", "thr-1", "run-1", 2)],
        &[("thr-branch-f", own)],
        6,
    );
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert("run-f".into(), run("run-f", "thr-branch-f", "worker"));
    select(&mut screen, "thr-branch-f");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    assert!(shows(&screen, "own3 reply"));
    assert!(
        ledger.older_reads("thr-branch-f") >= 1,
        "{:?}",
        ledger.reads
    );
    assert!(shows(&screen, "You: one question"));
    assert!(shows(&screen, "You: own0 question"));
}

// Given: a thread that was a rewind (no branch origin) next to the conversation it came from
// Then: the footer offers no version
#[test]
fn a_rewind_thread_is_not_a_version() {
    let (mut screen, core) = world(&[], &[], 100);
    add_threads(&screen, &[("thr-branch-rewind", None)], &[]);
    read_first_page(&screen, &core, "thr-1");
    screen.settle();
    assert!(screen.harness.query_by_label_contains("Version ").is_none());
}

// Given: the threads of an attached lane and of a detached one, each marked as a lane in its
//        summary and holding a completed turn of its own root run; no lane was listed or
//        announced to the lanes feature (a lane opened by a client that just connected)
// Then: neither offers a branch, while the same thread without the mark does
#[test]
fn a_lane_thread_offers_no_branch_even_when_it_was_opened_cold() {
    let (mut screen, core) = world(
        &[],
        &[
            ("thr-4", turn("thr-4", "run-4", 0, "lane", 2)),
            ("thr-7", turn("thr-7", "run-7b", 0, "lane", 2)),
        ],
        100,
    );
    add_threads(
        &screen,
        &[],
        &[("run-4", "thr-4", "worker"), ("run-7b", "thr-7", "worker")],
    );
    let mark = |screen: &Screen, thread: &str, lane: bool| {
        let mut shared = screen.shared.lock().unwrap();
        shared.cache.threads.get_mut(thread).unwrap().lane = lane;
    };
    for thread in ["thr-4", "thr-7"] {
        mark(&screen, thread, true);
    }
    let mut ledger = Ledger::default();
    for (thread, reply, kind) in [
        ("thr-4", "lane reply", "an attached lane's thread"),
        ("thr-7", "lane reply", "a detached lane's thread"),
    ] {
        select(&mut screen, thread);
        drive(&mut screen, &core, &mut ledger);
        assert!(shows(&screen, reply), "{kind}");
        assert_eq!(footers(&screen), 0, "{kind}");
    }
    // Without the mark the same completed turn offers its branch.
    mark(&screen, "thr-7", false);
    select(&mut screen, "thr-7");
    drive(&mut screen, &core, &mut ledger);
    assert_eq!(footers(&screen), 1, "an ordinary thread");
}

// Given: a root run's tab and a subagent's, each holding a boundary row, beside the conversation
// Then: the tabs draw no footer: only the conversation's own turns offer one
#[test]
fn a_run_tab_draws_no_footer() {
    let (mut screen, core) = world(&[], &[], 100);
    read_first_page(&screen, &core, "thr-1");
    screen.settle();
    let in_conversation = footers(&screen);
    assert_eq!(in_conversation, 3);
    {
        let state = screen.harness.state_mut();
        let tab = state.run_tabs.open(super::super::run_tabs::RunPane {
            thread: ThreadId::new("thr-1").unwrap(),
            run: RunId::new("run-1").unwrap(),
            name: "root".into(),
            child: false,
        });
        shell::focus_beside(
            &mut state.dock,
            CoreTab::Run(tab),
            CoreTab::Feature(FeatureId::Execution),
        );
    }
    screen.harness.run_steps(3);
    let rows = turn("thr-1", "run-1", 0, "tab", 2);
    screen.shared.lock().unwrap().cache.run_history_page(
        "run-1",
        Page {
            items: rows,
            next_cursor: None,
            snapshot_revision: Revision(1),
        },
        false,
    );
    screen.harness.run_steps(3);
    assert!(
        screen.harness.query_all_by_label("tab reply").count() >= 1,
        "the run tab shows its rows"
    );
    assert_eq!(footers(&screen), in_conversation);
}

// Given: a branch whose own history has older pages not read, its newest page tall enough to
//        fill the view, and a parent not read yet
// When: the branch is selected, and its own older page is not read (nothing is scrolled to it)
// Then: the parent's pages are asked for one after another until the branch point is found,
//       nothing of the parent shows above the unread rows of the branch, and the unread
//       stretch of the branch is named
#[test]
fn a_branch_with_its_own_unread_history_still_reads_the_parent_without_scrolling() {
    let tall = "line\n".repeat(120);
    let own: Vec<_> = (0..4)
        .map(|at| {
            row(
                "thr-branch-f",
                "run-f",
                at,
                "assistant",
                &format!("{tall}own{at}"),
                None,
            )
        })
        .collect();
    let (mut screen, core) = world(
        &[("thr-branch-f", "thr-1", "run-1", 2)],
        &[("thr-branch-f", own)],
        3,
    );
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert("run-f".into(), run("run-f", "thr-branch-f", "worker"));
    select(&mut screen, "thr-branch-f");
    // The branch's own older page is never answered: whatever asks for it, its history stays
    // unread, as before a person scrolls up to it. Everything else is answered.
    let mut ledger = Ledger::default();
    for _ in 0..40 {
        let mut answered = false;
        for action in screen.settle() {
            if let Action::History(thread, None, older) = action {
                ledger.reads.push((thread.to_string(), older));
                if !(thread.as_str() == "thr-branch-f" && older) {
                    core.answer(&screen, &thread, older);
                    answered = true;
                }
            }
        }
        if !answered {
            break;
        }
    }
    screen.harness.run_steps(2);
    assert!(
        ledger.reads.contains(&("thr-1".to_owned(), false)),
        "{:?}",
        ledger.reads
    );
    assert!(
        ledger.older_reads("thr-1") >= 1,
        "the parent is read back to the point: {:?}",
        ledger.reads
    );
    assert!(
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .older
            .get("thr-branch-f")
            .is_some_and(Option::is_some)
    );
    assert!(!shows(&screen, "You: one question"));
    assert!(
        matches!(
            super::super::transcript::branching::inheritance(
                &screen.shared.lock().unwrap().cache,
                &ThreadId::new("thr-branch-f").unwrap()
            ),
            super::super::transcript::branching::Inheritance::OwnUnread
        ),
        "the unread stretch of the branch's own history is named"
    );
}

// Given: a turn owned by an old rewind with two forks
// When: the rewind's conversation is opened
// Then: its versions are the two forks, the rewind itself is not listed as the original, and
//       the footer still offers to branch from it
#[test]
fn an_old_rewind_that_owns_the_turn_is_not_listed_among_its_versions() {
    let own = turn("thr-branch-rw", "run-rw", 0, "rewound", 2);
    let (mut screen, core) = world(
        &[
            ("thr-branch-wa", "thr-branch-rw", "run-rw", 2),
            ("thr-branch-wb", "thr-branch-rw", "run-rw", 2),
        ],
        &[("thr-branch-rw", own)],
        100,
    );
    add_threads(
        &screen,
        &[("thr-branch-rw", None)],
        &[("run-rw", "thr-branch-rw", "worker")],
    );
    select(&mut screen, "thr-branch-rw");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    assert!(shows(&screen, "rewound reply"));
    assert_eq!(footers(&screen), 1);
    screen.harness.get_by_label("Version -/2").click();
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label_contains("Version 1: Branch thr-branch-wa");
    screen
        .harness
        .get_by_label_contains("Version 2: Branch thr-branch-wb");
    assert!(
        screen
            .harness
            .query_by_label_contains("(original)")
            .is_none()
    );
    assert!(
        screen
            .harness
            .query_by_label_contains("Version 3")
            .is_none()
    );
}

// Given: a branch whose point is in an older page of the parent, and the parent's older page
//        refused (its cursor went stale)
// When: Retry beside the notice is pressed
// Then: the parent's newest page is asked for again, the search runs on to the point, and the
//       inherited rows appear
#[test]
fn retrying_an_inheritance_whose_cursor_went_stale_reads_the_parent_again_from_its_newest_page() {
    let (mut screen, core) = world(&[("thr-branch-f", "thr-1", "run-1", 2)], &[], 3);
    select(&mut screen, "thr-branch-f");
    let mut ledger = Ledger::default();
    for _ in 0..6 {
        for action in screen.settle() {
            if let Action::History(thread, None, older) = action {
                ledger.reads.push((thread.to_string(), older));
                // The parent's older page is never answered: it fails below.
                if !(thread.as_str() == "thr-1" && older) {
                    core.answer(&screen, &thread, older);
                }
            }
        }
    }
    assert_eq!(ledger.older_reads("thr-1"), 1, "{:?}", ledger.reads);
    screen.shared.lock().unwrap().cache.older_failed("thr-1");
    screen.harness.run_steps(3);
    assert!(!shows(&screen, "You: one question"));
    screen.harness.get_by_label("Retry").click();
    let mut again = Ledger::default();
    drive(&mut screen, &core, &mut again);
    assert!(
        again.reads.contains(&("thr-1".to_owned(), false)),
        "{:?}",
        again.reads
    );
    assert!(shows(&screen, "You: one question"));
    assert!(shows(&screen, "one reply"));
    assert!(!shows(&screen, "You: two question"));
}

// Given: an old rewind that owns a turn with one fork, shown on screen
// Then: the fork is offered as the only version, none is current, and the arrow selects it
//       (a selection only: no command leaves); from the fork the original is not offered
#[test]
fn the_only_fork_of_an_old_rewind_can_be_chosen_from_it() {
    let own = turn("thr-branch-rw", "run-rw", 0, "rewound", 2);
    let (mut screen, core) = world(
        &[("thr-branch-wa", "thr-branch-rw", "run-rw", 2)],
        &[("thr-branch-rw", own)],
        100,
    );
    add_threads(
        &screen,
        &[("thr-branch-rw", None)],
        &[("run-rw", "thr-branch-rw", "worker")],
    );
    select(&mut screen, "thr-branch-rw");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    assert!(shows(&screen, "rewound reply"));
    screen.harness.get_by_label("Version -/1");
    screen.harness.get_by_label("Next version").click();
    drive(&mut screen, &core, &mut ledger);
    assert_eq!(selected(&screen), "thr-branch-wa");
    assert!(ledger.commands.is_empty(), "{:?}", ledger.commands.len());
    assert!(screen.harness.query_by_label_contains("Version ").is_none());
}

// Given: an old rewind R with two turns, a fork A of its first turn and a fork B of its second,
//        and B on screen (it inherits both turns of R)
// Then: at the first turn, whose only version is A, the fork is offered with none current, and
//       choosing it is a selection only; at the second turn, B is the only version and the
//       thread shown, so nothing is offered there
#[test]
fn a_lone_fork_of_an_inherited_turn_of_an_old_rewind_can_be_chosen_from_a_later_fork() {
    let mut own = turn("thr-branch-rw", "run-rw", 0, "r1", 2);
    own.extend(turn("thr-branch-rw", "run-rw", 3, "r2", 5));
    let (mut screen, core) = world(
        &[
            ("thr-branch-wa", "thr-branch-rw", "run-rw", 2),
            ("thr-branch-wb", "thr-branch-rw", "run-rw", 5),
        ],
        &[("thr-branch-rw", own)],
        100,
    );
    add_threads(
        &screen,
        &[("thr-branch-rw", None)],
        &[("run-rw", "thr-branch-rw", "worker")],
    );
    select(&mut screen, "thr-branch-wb");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    assert!(shows(&screen, "r1 reply"));
    assert!(shows(&screen, "r2 reply"));
    assert_eq!(
        screen
            .harness
            .query_all_by_label_contains("Version ")
            .count(),
        1
    );
    screen.harness.get_by_label("Version -/1");
    screen.harness.get_by_label("Next version").click();
    drive(&mut screen, &core, &mut ledger);
    assert_eq!(selected(&screen), "thr-branch-wa");
    assert!(ledger.commands.is_empty(), "{:?}", ledger.commands.len());
    assert!(shows(&screen, "r1 reply"));
    assert!(!shows(&screen, "r2 reply"));
}

// Given: a branch whose point was found and whose inherited rows were read further back by
//        scrolling, until an older page of the parent was refused (its cursor went stale)
// When: Retry is pressed
// Then: the parent is read again from its newest page, the point is found again, and the pages
//       in between are read back by themselves to the oldest row that was held before, then the
//       page whose read failed is read again (nothing being scrolled)
#[test]
fn a_failed_older_read_of_an_inherited_section_is_retried_from_the_newest_page_and_read_back() {
    let tall = "line\n".repeat(120);
    let rows: Vec<_> = (0..3)
        .flat_map(|turn| {
            let first = turn * 3;
            [
                row("thr-1", "run-1", first, "user", &format!("q{turn}"), None),
                row(
                    "thr-1",
                    "run-1",
                    first + 1,
                    "assistant",
                    &format!("{tall}a{turn}"),
                    None,
                ),
                row(
                    "thr-1",
                    "run-1",
                    first + 2,
                    "turn_boundary",
                    "",
                    Some(first + 2),
                ),
            ]
        })
        .collect();
    let (mut screen, core) = world(
        &[("thr-branch-f", "thr-1", "run-1", 5)],
        &[("thr-1", rows)],
        2,
    );
    select(&mut screen, "thr-branch-f");
    // The point is found by itself, and the view reads on back to row 1 (the page that holds
    // row 0 is left).
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    assert_eq!(ledger.older_reads("thr-1"), 3, "{:?}", ledger.reads);
    {
        let shared = screen.shared.lock().unwrap();
        assert_eq!(
            shared.cache.history["thr-1"].first().unwrap().index.get(),
            1
        );
    }
    // The next older page, asked for as the view nears its top, is refused.
    let _ = screen.settle();
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.cache.older_asked("thr-1");
        shared.cache.older_failed("thr-1");
    }
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Retry").click();
    let mut again = Ledger::default();
    for _ in 0..40 {
        let mut answered = false;
        for action in screen.settle() {
            if let Action::History(thread, None, older) = action {
                again.reads.push((thread.to_string(), older));
                core.answer(&screen, &thread, older);
                answered = true;
            }
        }
        if !answered {
            break;
        }
    }
    screen.harness.run_steps(2);
    assert_eq!(
        again.reads,
        [
            ("thr-1".to_owned(), false),
            ("thr-1".to_owned(), true),
            ("thr-1".to_owned(), true),
            ("thr-1".to_owned(), true),
            ("thr-1".to_owned(), true),
        ],
        "the newest page, the page with the point, the pages back to row 1, and the page that failed"
    );
    let shared = screen.shared.lock().unwrap();
    assert_eq!(
        shared.cache.history["thr-1"].first().unwrap().index.get(),
        0,
        "the page whose read failed (row 0) is read again without any scrolling"
    );
    assert!(shared.cache.older["thr-1"].is_none());
    drop(shared);
    assert!(!shows(&screen, "Could not read earlier messages"));
}
// Given: a branch whose own history was read back by scrolling until an older page was refused
//        because its cursor went stale (the core accepting only the cursors of the newest page
//        it last sent), the parent not being read further
// When: Retry is pressed
// Then: the branch is read again from its newest page rather than with the stale cursor, and
//       the pages in between are read back by themselves to the oldest row held before, then
//       the page whose read failed is read again (nothing being scrolled)
#[test]
fn a_failed_older_read_of_a_branchs_own_history_is_retried_from_the_newest_page_and_read_back() {
    let tall = "line\n".repeat(120);
    let rows: Vec<_> = (0..3)
        .flat_map(|turn| {
            let first = turn * 3;
            [
                row(
                    "thr-branch-c",
                    "run-c",
                    first,
                    "user",
                    &format!("q{turn}"),
                    None,
                ),
                row(
                    "thr-branch-c",
                    "run-c",
                    first + 1,
                    "assistant",
                    &format!("{tall}a{turn}"),
                    None,
                ),
                row(
                    "thr-branch-c",
                    "run-c",
                    first + 2,
                    "turn_boundary",
                    "",
                    Some(first + 2),
                ),
            ]
        })
        .collect();
    let (mut screen, core) = world(
        &[("thr-branch-c", "thr-1", "run-1", 5)],
        &[("thr-branch-c", rows)],
        2,
    );
    select(&mut screen, "thr-branch-c");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    assert!(
        ledger.reads.contains(&("thr-branch-c".to_owned(), false)),
        "{:?}",
        ledger.reads
    );
    // Scrolling read older pages back to row 3; the next one is refused.
    let child = ThreadId::new("thr-branch-c").unwrap();
    while screen.shared.lock().unwrap().cache.history["thr-branch-c"]
        .first()
        .unwrap()
        .index
        .get()
        > 3
    {
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .older_asked("thr-branch-c");
        core.answer(&screen, &child, true);
    }
    let stale = {
        let _ = screen.settle();
        let mut shared = screen.shared.lock().unwrap();
        assert_eq!(
            shared.cache.history["thr-branch-c"]
                .first()
                .unwrap()
                .index
                .get(),
            3
        );
        shared.cache.older_asked("thr-branch-c");
        shared.cache.older_failed("thr-branch-c");
        shared.cache.older["thr-branch-c"].clone().unwrap()
    };
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label("Could not read earlier messages");
    screen.harness.get_by_label("Retry").click();

    // The cursors a newest page came with are valid until the next newest page.
    let mut stale = Some(stale);
    let mut again = Vec::new();
    for _ in 0..40 {
        let mut answered = false;
        for action in screen.settle() {
            let Action::History(thread, None, older) = action else {
                continue;
            };
            again.push((thread.to_string(), older));
            answered = true;
            let refused = older && {
                let shared = screen.shared.lock().unwrap();
                shared.cache.older.get(thread.as_str()).cloned().flatten() == stale
            };
            if refused {
                let mut shared = screen.shared.lock().unwrap();
                shared.cache.older_failed(thread.as_str());
            } else {
                if !older {
                    stale = None;
                }
                core.answer(&screen, &thread, older);
            }
        }
        if !answered {
            break;
        }
    }
    screen.harness.run_steps(2);
    let branch = |older| ("thr-branch-c".to_owned(), older);
    assert_eq!(
        again,
        [branch(false), branch(true), branch(true), branch(true)],
        "the newest page, the pages back to row 3, and the page that failed"
    );
    {
        let shared = screen.shared.lock().unwrap();
        assert_eq!(
            shared.cache.history["thr-branch-c"]
                .first()
                .unwrap()
                .index
                .get(),
            1,
            "the page whose read failed (rows 1 and 2) is read again without any scrolling"
        );
        assert!(!shared.cache.regains("thr-branch-c"));
    }
    assert!(!shows(&screen, "Could not read earlier messages"));
}

// Given: a branch whose own older read failed, and Retry pressed, so its newest page is being
//        read again
// When: frames are drawn before the page arrives, then the page arrives
// Then: no Retry is offered meanwhile, so the newest page is asked for once; the failure is
//       gone once the page is in
#[test]
fn a_branch_does_not_offer_older_retry_while_its_newest_page_is_read_again() {
    let rows: Vec<_> = (0..3)
        .flat_map(|index| {
            turn(
                "thr-branch-r",
                "run-r",
                index * 3,
                &format!("q{index}"),
                index * 3 + 2,
            )
        })
        .collect();
    let (mut screen, core) = world(
        &[("thr-branch-r", "thr-1", "run-1", 5)],
        &[("thr-branch-r", rows)],
        2,
    );
    select(&mut screen, "thr-branch-r");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    {
        let mut shared = screen.shared.lock().unwrap();
        assert!(matches!(
            shared.cache.older.get("thr-branch-r"),
            Some(Some(_))
        ));
        shared.cache.older_asked("thr-branch-r");
        shared.cache.older_failed("thr-branch-r");
    }
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label("Could not read earlier messages");
    screen.harness.get_by_label("Retry").click();

    let newest = |actions: &[Action]| {
        actions
            .iter()
            .filter(|action| {
                matches!(action, Action::History(thread, None, false)
                    if thread.as_str() == "thr-branch-r")
            })
            .count()
    };
    assert_eq!(newest(&screen.settle()), 1);
    screen.harness.run_steps(3);
    assert!(
        !shows(&screen, "Retry"),
        "the newest page is being read, a second Retry would ask for it again"
    );
    assert_eq!(newest(&screen.settle()), 0);

    core.answer(&screen, &ThreadId::new("thr-branch-r").unwrap(), false);
    screen.harness.run_steps(3);
    assert!(!shows(&screen, "Could not read earlier messages"));
}

// Given: a branch of the first of three turns, whose parent holds "question" in every turn
// When: the find bar searches "question" in the branch, and in the parent
// Then: the branch counts only the turns through its branch point (the parent's later turns
//       are not its text), the parent counts all three, and neither shows the other's hits
#[test]
fn find_counts_what_the_branch_inherited_and_not_what_came_after_the_point() {
    let (mut screen, core) = world(&[("thr-branch-f", "thr-1", "run-1", 2)], &[], 100);
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert("run-1".into(), run("run-1", "thr-1", "orchestrator"));
    select(&mut screen, "thr-branch-f");
    let mut ledger = Ledger::default();
    drive(&mut screen, &core, &mut ledger);
    screen
        .harness
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label(crate::core_client::find::QUERY_LABEL)
        .type_text("question");
    drive(&mut screen, &core, &mut ledger);
    let find = &screen.harness.state().conversation.find;
    assert_eq!(find.count(), 1, "only the first turn is the branch's");
    assert!(
        find.drawn().iter().all(|mark| mark.text == "question"),
        "{:?}",
        find.drawn()
    );

    select(&mut screen, "thr-1");
    drive(&mut screen, &core, &mut ledger);
    assert!(
        !screen.harness.state().conversation.find.is_open(),
        "the bar is the branch's and closes with it"
    );
    screen
        .harness
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label(crate::core_client::find::QUERY_LABEL)
        .type_text("question");
    drive(&mut screen, &core, &mut ledger);
    assert_eq!(screen.harness.state().conversation.find.count(), 3);
}
