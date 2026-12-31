//! The tap points of the browser test's Decisions screens, on the same values its backend
//! serves (`workbench-web/tests/common/decisions_fixture.rs`): each point must lie in the widget
//! it names, and pressing there must do what the browser test waits for.

use super::*;
use crate::core_client::cache::QuestionContext;
use egui::accesskit::Role;
use egui_kittest::kittest::NodeT;
use serde_json::Value;
use workbench_protocol::events::{EventCursor, SnapshotItem};

#[path = "../../../../../workbench-web/tests/common/decisions_fixture.rs"]
mod fixture;

const PHONE_SIZE: egui::Vec2 = egui::vec2(390.0, 844.0);

/// The margin the test harness leaves around the window; the browser's canvas has none, so the
/// harness is that much larger and a point of the page is pressed that far in.
const MARGIN: f32 = 8.0;

/// A page as the browser's: nothing but the served first cut, at the address `hash`.
fn page(size: egui::Vec2, items: Vec<Value>, hash: &str) -> Screen {
    let mut shared = Shared {
        connected: true,
        capabilities: workbench_protocol::handshake::Capability::IMPLEMENTED.to_vec(),
        ..Shared::default()
    };
    for item in items {
        shared.cache.snapshot(view::<SnapshotItem>(item));
    }
    shared.cache.at(EventCursor {
        core_epoch: workbench_protocol::wire::InstanceEpoch(7),
        sequence: workbench_protocol::wire::Sequence(1),
    });
    let shared = Arc::new(Mutex::new(shared));
    let (tx, actions) = tokio::sync::mpsc::channel(256);
    let screen = CoreClientScreen::new(shared.clone(), tx, None, None)
        .with_local_panes(local())
        // The browser tests emulate a touch screen.
        .with_web_shell(WebShell::default().with_coarse_pointer(true));
    let outer = size + egui::Vec2::splat(2.0 * MARGIN);
    let mut screen = build(outer, screen, shared, actions);
    screen
        .harness
        .state_mut()
        .web_shell_mut()
        .expect("the Web shell")
        .apply_hash(hash);
    screen
}

/// The browser test's backend: what it serves, and what it refuses.
struct Backend {
    /// The queries asked, by name.
    asked: Vec<String>,
    commands: Vec<Command>,
    /// The detail served for the lane, where it is not the fixture's own.
    lane_detail: Option<Value>,
    /// The page and data reads the screen asked the connection for.
    content_reads: usize,
}

impl Backend {
    fn answer(&self, name: &str, query: &Value) -> Option<(&'static str, &'static str, Value)> {
        let page = |items: Value| json!({"items": items, "snapshot_revision": "1"});
        match name {
            "read_committed_history" => {
                Some(("conversation", "committed_history", page(json!([]))))
            }
            "get_input_receipts" => Some(("conversation", "input_receipts", page(json!([])))),
            "get_project_layout" => Some((
                "workspace",
                "project_layout",
                json!({"uncategorized": [], "categories": [], "revision": "1"}),
            )),
            "get_lane" if let Some(detail) = &self.lane_detail => {
                Some(("lanes", "lane", detail.clone()))
            }
            _ => fixture::reply(name, query),
        }
    }

    /// Draws and answers until the page asks for nothing more.
    fn serve(&mut self, screen: &mut Screen) {
        for _ in 0..64 {
            screen.harness.run_steps(3);
            let Ok(action) = screen.actions.try_recv() else {
                return;
            };
            match action {
                Action::Feature(feature) => {
                    let FeatureRequest::Query(query) = &feature.request else {
                        continue;
                    };
                    let query = serde_json::to_value(query).unwrap();
                    let name = query["payload"]["type"].as_str().unwrap_or("?").to_owned();
                    let reply = match self.answer(&name, &query["payload"]["payload"]) {
                        Some((namespace, kind, payload)) => FeatureReply::Query(Ok(view(json!({
                            "type": namespace, "payload": {"type": kind, "payload": payload}})))),
                        // Some panes ask again at once after a refusal; refused once is
                        // what the page shows from then on.
                        None if self.asked.contains(&name) => continue,
                        None => FeatureReply::Query(Err(FeatureError::new("scripted refusal"))),
                    };
                    self.asked.push(name);
                    screen.shared.lock().unwrap().features.reply(
                        feature.feature,
                        feature.tag,
                        reply,
                    );
                }
                Action::QuestionContext { group, request, .. } => {
                    let query = json!({"group_id": group.as_str()});
                    let found = match self.answer("get_question_group_context", &query) {
                        Some((_, _, context)) => QuestionContext::Loaded {
                            request,
                            context: Box::new(view(context)),
                        },
                        None => QuestionContext::Failed {
                            request,
                            reason: "scripted refusal".to_owned(),
                        },
                    };
                    self.asked
                        .push(format!("get_question_group_context:{group}"));
                    screen
                        .shared
                        .lock()
                        .unwrap()
                        .cache
                        .question_contexts
                        .insert(group.to_string(), found);
                }
                Action::Command { command, .. } => self.commands.push(command),
                Action::Html(_) | Action::Data(_) => self.content_reads += 1,
                _ => {}
            }
        }
        panic!("the page kept asking: {:?}", self.asked);
    }

    /// Presses at `point`, which must lie in the button named `label`.
    fn tap(&mut self, screen: &mut Screen, point: (f64, f64), label: &str) {
        let pos = egui::pos2(point.0 as f32, point.1 as f32) + egui::Vec2::splat(MARGIN);
        let rects: Vec<egui::Rect> = screen
            .harness
            .query_all_by_role(Role::Button)
            .filter(|node| {
                node.accesskit_node()
                    .label()
                    .is_some_and(|found| found.contains(label))
            })
            .map(|node| node.rect())
            .collect();
        assert!(
            rects.iter().any(|rect| rect.contains(pos)),
            "{pos:?} is in no button {label:?}: {rects:?}"
        );
        screen.harness.event(egui::Event::PointerMoved(pos));
        for pressed in [true, false] {
            screen.harness.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
        }
        self.serve(screen);
    }
}

fn with_a_question() -> Vec<Value> {
    let mut items = fixture::thread_items();
    items.extend(fixture::question_items());
    items
}

// Given: the phone page of the Inbox tests this screen replaced, with a question
// When: it is tapped from the conversation to Decisions, its row, the answer and Send
// Then: each point is in the widget it names, and the typed answer is sent
#[test]
fn the_points_of_a_question_on_a_phone() {
    let mut backend = Backend {
        asked: Vec::new(),
        commands: Vec::new(),
        lane_detail: None,
        content_reads: 0,
    };
    let mut screen = page(PHONE_SIZE, with_a_question(), "#/t/thr-1");
    backend.serve(&mut screen);
    backend.tap(&mut screen, fixture::DECISIONS_BUTTON, "Decisions");
    assert_eq!(
        screen.harness.state_mut().web_shell_mut().unwrap().route(),
        &Route::Decisions
    );
    backend.tap(&mut screen, fixture::QUESTION_ROW, "Which fallback?");
    backend.tap(&mut screen, fixture::ANSWER_FIELD, "Type an answer");
    screen.harness.get_by_role(Role::MultilineTextInput).focus();
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_role(Role::MultilineTextInput)
        .type_text("Use home");
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Done").click();
    backend.serve(&mut screen);
    backend.tap(&mut screen, fixture::SEND_ANSWER, "Send answer");
    assert!(
        backend
            .commands
            .iter()
            .any(|command| serde_json::to_string(command).unwrap().contains("Use home")),
        "{:?}",
        backend.commands
    );
}

// Given: the pages of the browser test of a lead, its lane and what waits, on a phone and wide
// When: they are tapped as the browser test taps them
// Then: each point is in the widget it names; the lane's item reads its report and draws
//       it, and the lead's question is answered
#[test]
fn the_points_of_a_leads_decisions() {
    // The dock edits an answer in an element of the page, which is taller than what is drawn
    // where there is no page.
    let _dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
    for points in [&fixture::LEAD_PHONE, &fixture::LEAD_WIDE] {
        let size = egui::vec2(points.size.0 as f32, points.size.1 as f32);
        let mut backend = Backend {
            asked: Vec::new(),
            commands: Vec::new(),
            lane_detail: None,
            content_reads: 0,
        };
        let mut screen = page(size, fixture::lead_snapshot(), "#/t/thr-lead");
        backend.serve(&mut screen);
        match points.collapse_below {
            None => backend.tap(&mut screen, fixture::DECISIONS_BUTTON, "Decisions"),
            Some(_) => {
                screen
                    .harness
                    .state_mut()
                    .web_shell_mut()
                    .expect("the Web shell")
                    .apply_hash("#/decisions");
                backend.serve(&mut screen);
            }
        }
        let asked = |backend: &Backend, name: &str| {
            backend.asked.iter().filter(|asked| *asked == name).count()
        };
        assert_eq!(asked(&backend, "list_lead_attention"), 1, "{size:?}");
        for group in ["g-lead", "g-1"] {
            let read = format!("get_question_group_context:{group}");
            assert!(asked(&backend, &read) >= 1, "{group} {size:?}");
        }
        if let Some(collapse) = points.collapse_below {
            backend.tap(&mut screen, collapse, "Collapse leaf");
        }
        assert_eq!(asked(&backend, "get_lane"), 0, "{size:?}");
        backend.tap(&mut screen, points.lane_item, points.lane_label);
        // A later tick may read it again, so how often is left to the tests with a clock.
        assert!(asked(&backend, "get_lane") >= 1, "{size:?}");
        let evidence = screen
            .harness
            .query_all_by(|node| node.value().is_some_and(|value| value.starts_with("#3 · ")))
            .next()
            .expect("the report's evidence")
            .rect();
        assert!(
            egui::Rect::from_min_size(egui::pos2(MARGIN, MARGIN), size).contains_rect(evidence),
            "{evidence:?}"
        );
        backend.tap(&mut screen, points.lead_row, "Ship it this week?");
        backend.tap(&mut screen, points.option, "Yes");
        backend.tap(&mut screen, points.send, "Send answer");
        let sent = serde_json::to_string(&backend.commands).unwrap();
        assert!(
            sent.contains("answer_user_question_group") && sent.contains("g-lead"),
            "{sent}"
        );
    }
}

// Given: the pages of the browser test of a lead's Lanes board, on a phone and wide
// When: they are loaded at the lead's board and tapped as the browser test taps them
// Then: the board draws the one managed lane without a detached list or a failed read, its
//       title expands it and reads its report, and on a phone "Needs you" opens Decisions
#[test]
fn the_points_of_a_leads_board() {
    for points in [&fixture::BOARD_PHONE, &fixture::BOARD_WIDE] {
        let size = egui::vec2(points.size.0 as f32, points.size.1 as f32);
        let mut backend = Backend {
            asked: Vec::new(),
            commands: Vec::new(),
            lane_detail: None,
            content_reads: 0,
        };
        let mut screen = page(size, fixture::board_snapshot(), "#/t/thr-lead/lanes");
        backend.serve(&mut screen);
        backend.serve(&mut screen);
        let asked = |backend: &Backend, name: &str| {
            backend.asked.iter().filter(|asked| *asked == name).count()
        };
        // The board reads the managed and the detached list; the dock reads one more.
        assert!(asked(&backend, "list_lanes") >= 2, "{size:?}");
        for read in ["list_run_details", "list_lead_attention"] {
            assert_eq!(asked(&backend, read), 1, "{read} {size:?}");
        }
        assert!(asked(&backend, "get_conversation_plan") >= 1, "{size:?}");
        screen.harness.get_by_label("1 / 3 milestones");
        screen.harness.get_by_label("Milestones 1/2");
        for absent in [
            "Detached lanes",
            "Retry loading lanes",
            "Retry loading detached lanes",
            "Could not read",
            "Reading",
        ] {
            assert_eq!(
                screen.harness.query_all_by_label_contains(absent).count(),
                0,
                "{absent} {size:?}"
            );
        }
        assert_eq!(asked(&backend, "get_lane"), 0, "{size:?}");
        backend.tap(
            &mut screen,
            points.row_title,
            "Cover the redirect with tests",
        );
        // A later tick may read it again, so how often is left to the tests with a clock.
        assert!(asked(&backend, "get_lane") >= 1, "{size:?}");
        screen.harness.get_by_label("Report asks for a person");
        screen.harness.get_by_label("Write the redirect tests");
        if let Some(needs_you) = points.needs_you {
            backend.tap(&mut screen, needs_you, "Needs you · 1");
            assert_eq!(
                screen.harness.state_mut().web_shell_mut().unwrap().route(),
                &Route::Decisions
            );
            // The lane's item is in view, open with its report.
            let evidence = screen
                .harness
                .query_all_by(|node| node.value().is_some_and(|value| value.starts_with("#3 · ")))
                .next()
                .expect("the report of the lane jumped to")
                .rect();
            assert!(
                egui::Rect::from_min_size(egui::pos2(MARGIN, MARGIN), size).contains_rect(evidence),
                "{evidence:?}"
            );
        }
    }
}

// Given: the pages of the browser test of a lane's page on the board, on a phone and wide
// When: the lane is expanded as the browser test expands it
// Then: its row draws the page and the picture by title and media type alone, and reads and
//       opens neither
#[test]
fn the_points_of_a_lanes_page() {
    for points in [&fixture::BOARD_PHONE, &fixture::BOARD_WIDE] {
        let size = egui::vec2(points.size.0 as f32, points.size.1 as f32);
        let mut backend = Backend {
            asked: Vec::new(),
            commands: Vec::new(),
            lane_detail: Some(fixture::lane_with_page()),
            content_reads: 0,
        };
        let mut screen = page(size, fixture::board_snapshot(), "#/t/thr-lead/lanes");
        backend.serve(&mut screen);
        backend.serve(&mut screen);
        backend.tap(
            &mut screen,
            points.row_title,
            "Cover the redirect with tests",
        );
        screen.harness.get_by_label("text/html");
        let window = egui::Rect::from_min_size(egui::pos2(MARGIN, MARGIN), size);
        for label in ["page.html", "text/html", "shot.png", "image/png"] {
            let rect = screen.harness.get_by_label(label).rect();
            eprintln!("{size:?} {label}: {rect:?}");
            assert!(window.contains_rect(rect), "{label} {rect:?} {size:?}");
        }
        for absent in [
            "Preview of",
            "Loading preview",
            "Preview not available",
            "Picture shown in its own conversation",
            "Open page.html",
            "Open shot.png",
        ] {
            assert_eq!(
                screen.harness.query_all_by_label_contains(absent).count(),
                0,
                "{absent} {size:?}"
            );
        }
        assert_eq!(backend.content_reads, 0, "{size:?}");
        assert!(
            backend.asked.iter().all(|name| !name.contains("artifact")),
            "{:?}",
            backend.asked
        );
    }
}
