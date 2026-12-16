use super::*;
use crate::core_client::transcript::window_metrics;
use workbench_protocol::views::CommittedMessage;

fn words(index: u64) -> CommittedMessage {
    committed(
        "r",
        index,
        "assistant",
        &format!(
            "Reply number {index}: {}.",
            "the available space is used".repeat(2)
        ),
    )
}

fn populated(rows: Vec<CommittedMessage>) -> Cache {
    let mut cache = Cache::default();
    cache.seed_history("thr", rows);
    cache
}

fn room(fixture: &mut Fixture, offset: f32, dpr: f32) -> Measurements {
    for _ in 0..5 {
        fixture.frame(offset, dpr, false, None);
    }
    fixture.frame(offset, dpr, false, None)
}

fn skipped(measured: &Measurements) -> usize {
    measured.units.iter().filter(|unit| unit.skipped).count()
}

fn assert_same_visible(want: &Measurements, got: &Measurements, dpr: f32) {
    let wp = want.pass.as_ref().unwrap();
    let gp = got.pass.as_ref().unwrap();
    fn anchor(p: &Pass) -> Option<&(String, f32)> {
        p.first.as_ref().or(p.spanning.as_ref())
    }
    assert_eq!(anchor(gp).map(|a| &a.0), anchor(wp).map(|a| &a.0));
    let old = visible_rows(want);
    let now = visible_rows(got);
    assert!(!now.is_empty());
    assert_eq!(old.len(), now.len());
    for ((old_key, old_y), (now_key, now_y)) in old.iter().zip(now) {
        assert_eq!(*old_key, now_key);
        assert!(
            ((old_y - wp.viewport_top) - (now_y - gp.viewport_top)).abs() * dpr <= 1.0,
            "{old_key} moved from {old_y} to {now_y}"
        );
    }
}

#[test]
fn t9_t10_accesskit_and_layout_work_follow_the_warmed_window() {
    let offset = 24_000.0;
    let mut fixture = Fixture::windowed(populated((0..1000).map(words).collect()));
    fixture.ctx.enable_accesskit();
    let (cold, before) = fixture.draw(Some(offset), 2.6, false, None, Vec::new());
    assert_eq!(skipped(&cold), 0);
    for _ in 0..4 {
        fixture.frame(offset, 2.6, false, None);
    }
    let (warm, after) = fixture.draw(Some(offset), 2.6, false, None, Vec::new());
    assert_same_visible(&cold, &warm, 2.6);
    let metrics = window_metrics(&fixture.ctx);
    assert!(metrics.skipped > 900, "{metrics:?}");
    assert_eq!(metrics.skipped, skipped(&warm));
    assert_eq!(
        metrics.inside + metrics.unknown_outside + metrics.skipped,
        warm.units.len(),
        "each unit is processed once"
    );
    assert_eq!(metrics.over_one_pixel, 0);
    let before = before.platform_output.accesskit_update.unwrap();
    let after = after.platform_output.accesskit_update.unwrap();
    let has_label = |nodes: &[(egui::accesskit::NodeId, egui::accesskit::Node)], text: &str| {
        nodes.iter().any(|(_, node)| {
            node.label()
                .or_else(|| node.value())
                .is_some_and(|value| value.starts_with(text))
        })
    };
    assert!(has_label(&before.nodes, "Reply number 80:"));
    assert!(!has_label(&after.nodes, "Reply number 80:"));
    let anchor = warm.pass.as_ref().unwrap().first.as_ref().unwrap();
    let index = anchor
        .0
        .trim_start_matches("r/Sequence(")
        .trim_end_matches(')');
    assert!(has_label(&after.nodes, &format!("Reply number {index}:")));
    let idle = fixture.draw(None, 2.6, false, None, Vec::new()).0;
    assert_same_visible(&warm, &idle, 2.6);
}

#[test]
fn t7_t14_horizontal_scrolls_images_and_wide_user_rows_are_never_spacers() {
    let mut rows: Vec<_> = (0..400).map(words).collect();
    rows[12] = committed(
        "r",
        12,
        "assistant",
        &format!("```text\n{}\n```", "very wide command argument ".repeat(22)),
    );
    let wide = "wide table cell ".repeat(18);
    rows[16] = committed(
        "r",
        16,
        "assistant",
        &format!(
            "| A | B | C | D | E | F |\n| --- | --- | --- | --- | --- | --- |\n| {wide} | {wide} | {wide} | {wide} | {wide} | {wide} |"
        ),
    );
    rows[20] = committed(
        "r",
        20,
        "assistant",
        "![Image](data:image/png;base64,aW52YWxpZA==)",
    );
    rows[0] = committed("r", 0, "user", &"lengthy wrapped user message ".repeat(60));
    let cache = populated(rows);
    let mut fixture = Fixture::windowed(cache.clone());
    let mut full = Fixture::new(cache, false);
    let offset = 10_300.0;
    let warm = room(&mut fixture, offset, 2.6);
    let baseline = room(&mut full, offset, 2.6);
    assert!(skipped(&warm) > 250);
    for row in [0, 12, 16, 20] {
        assert!(
            !warm.units[row + 1].skipped,
            "unsafe to skip input row {row}"
        );
    }
    let metrics = window_metrics(&fixture.ctx);
    assert_eq!(metrics.images, 1, "{metrics:?}");
    assert_eq!(metrics.horizontal_scroll, 2, "{metrics:?}");
    assert!(metrics.horizontal_growth >= 1, "{metrics:?}");
    assert_same_visible(&baseline, &warm, 2.6);
}

#[test]
fn t7_touch_code_in_a_warm_spacer_neither_paints_nor_steals_its_horizontal_state() {
    use egui::epaint::Primitive;
    const ROW: usize = 90;
    let mut rows: Vec<_> = (0..260).map(words).collect();
    rows[ROW] = committed(
        "r",
        ROW as u64,
        "assistant",
        &format!(
            "```plain\n{}\n```",
            "code_row_for_horizontal_scroll ".repeat(16)
        ),
    );
    let mut fixture = Fixture::windowed(populated(rows));
    fixture.web = Some((
        WebShell::default().with_coarse_pointer(true),
        WebLayout::Compact,
    ));
    let initial = room(&mut fixture, 0.0, 2.6);
    let visible = initial.units[ROW + 1].top - initial.pass.as_ref().unwrap().origin - 130.0;
    let code = |frame: &egui::FullOutput| {
        frame
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text)
                    if text
                        .galley
                        .text()
                        .starts_with("code_row_for_horizontal_scroll") =>
                {
                    Some(text.pos)
                }
                _ => None,
            })
            .expect("visible horizontally scrolling code")
    };
    for _ in 0..4 {
        fixture.frame(visible, 2.6, false, None);
    }
    let original = code(&fixture.draw(Some(visible), 2.6, false, None, Vec::new()).1);
    fixture.draw(
        Some(visible),
        2.6,
        false,
        None,
        vec![
            egui::Event::PointerMoved(egui::pos2(100.0, original.y + 4.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(-160.0, 0.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    for _ in 0..24 {
        fixture.frame(visible, 2.6, false, None);
    }
    let scrolled = code(&fixture.draw(Some(visible), 2.6, false, None, Vec::new()).1);
    assert!(
        scrolled.x < original.x - 80.0,
        "scroll the code before hiding it"
    );

    let meshes = |ctx: &Context, output: egui::FullOutput| {
        ctx.tessellate(output.shapes, output.pixels_per_point)
            .into_iter()
            .filter_map(|p| {
                if let Primitive::Mesh(mesh) = p.primitive {
                    Some((p.clip_rect, mesh))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
    };
    for far in [visible - 2600.0, visible + 2600.0] {
        room(&mut fixture, far, 2.6);
        let (windowed, output) =
            fixture.draw(Some(far), 2.6, false, None, vec![egui::Event::PointerGone]);
        assert!(
            windowed.units[ROW + 1].skipped,
            "clipped code is eligible as a warm spacer"
        );
        let actual = meshes(&fixture.ctx, output);
        fixture
            .ctx
            .data_mut(|data| data.insert_temp(window_id(), false));
        fixture.frame(far, 2.6, false, None);
        let (full, output) = fixture.draw(Some(far), 2.6, false, None, Vec::new());
        assert!(!full.units[ROW + 1].skipped);
        assert!(
            actual == meshes(&fixture.ctx, output),
            "omitting offscreen code changed the visible paint at {far}"
        );
        fixture
            .ctx
            .data_mut(|data| data.insert_temp(window_id(), true));
    }
    let after = code(&fixture.draw(Some(visible), 2.6, false, None, Vec::new()).1);
    assert_eq!(
        after.x, scrolled.x,
        "horizontal state must survive the window moving away"
    );
}

#[test]
fn t14_layout_dependencies_and_row_versions_force_fresh_measurement() {
    let offset = 8200.0;
    for change in [
        "width",
        "dpr",
        "style",
        "fonts",
        "enabled",
        "touch",
        "threads",
        "row",
        "unversioned",
    ] {
        let rows: Vec<_> = (0..320).map(words).collect();
        let mut fixture = Fixture::windowed(populated(rows.clone()));
        assert!(skipped(&room(&mut fixture, offset, 2.6)) > 200);
        let (new_dpr, read_only) = match change {
            "width" => {
                fixture.size.x = 315.0;
                (2.6, false)
            }
            "dpr" => (1.25, false),
            "style" => {
                fixture
                    .ctx
                    .all_styles_mut(|style| style.spacing.item_spacing.y += 2.0);
                (2.6, false)
            }
            "fonts" => {
                fixture.ctx.data_mut(|data| {
                    data.remove::<bool>(Id::unique("evorch.theme.fonts.installed"))
                });
                crate::theme::fonts::install(&fixture.ctx);
                (2.6, false)
            }
            "enabled" => (2.6, true),
            "touch" => {
                fixture.web = Some((
                    WebShell::default().with_coarse_pointer(true),
                    WebLayout::Compact,
                ));
                (2.6, false)
            }
            "threads" => {
                fixture.cache.threads.insert(
                    "another".into(),
                    serde_json::from_value(serde_json::json!({
                        "id": "another", "project": "p", "title": "A link target", "state": "idle",
                        "revision": "1", "updated_at": "1",
                    }))
                    .unwrap(),
                );
                (2.6, false)
            }
            "row" => {
                let mut replacement = rows;
                let text = match &replacement[7].content {
                    workbench_protocol::views::MessageContent::Inline { text } => text.clone(),
                    _ => unreachable!(),
                };
                replacement[7] = committed("r", 7, "assistant", &text.replace("space", "SPACE"));
                fixture.cache.seed_history("thr", replacement);
                (2.6, false)
            }
            "unversioned" => {
                fixture.cache = history(rows);
                (2.6, false)
            }
            _ => unreachable!(),
        };
        let measured = fixture.frame(offset, new_dpr, read_only, None);
        assert_eq!(
            skipped(&measured),
            0,
            "{change} invalidates the measurement"
        );
    }
}

#[test]
fn t15_unmarked_heights_survive_a_long_find_and_the_live_cards_are_laid_out() {
    let mut rows: Vec<_> = (0..220).map(words).collect();
    rows[218] = committed("r", 218, "assistant", &"worldwide falconry ".repeat(30));
    let cache = populated(rows);
    let mut fixture = Fixture::windowed(cache.clone());
    let mut full = Fixture::new(cache, false);
    let offset = 10_500.0;
    for fixture in [&mut fixture, &mut full] {
        fixture.card_height = 500.0;
    }
    let warm = room(&mut fixture, offset, 2.6);
    assert!(skipped(&warm) > 140);
    let key = "r/Sequence(218)".to_owned();
    for _ in 0..8 {
        for fixture in [&mut fixture, &mut full] {
            fixture.marked = Some(key.clone());
        }
        let marked = fixture.frame(offset, 2.6, false, None);
        let baseline = full.frame(offset, 2.6, false, None);
        assert_eq!(skipped(&marked), 0);
        assert_same_visible(&baseline, &marked, 2.6);
    }
    for fixture in [&mut fixture, &mut full] {
        fixture.card_height = 8.0;
        fixture.marked = None;
    }
    let compact = fixture.frame(offset, 2.6, false, None);
    let baseline = full.frame(offset, 2.6, false, None);
    assert!(
        skipped(&compact) > 140,
        "Find must not clear or rewrite the normal index"
    );
    assert_same_visible(&baseline, &compact, 2.6);
    assert!(!compact.units.last().unwrap().skipped);
    assert_eq!(
        warm.units.last().unwrap().height - compact.units.last().unwrap().height,
        492.0
    );
    assert_eq!(
        warm.pass.as_ref().unwrap().height - compact.pass.as_ref().unwrap().height,
        492.0
    );
    let pass = compact.pass.as_ref().unwrap();
    let end = pass.height - (pass.viewport_bottom - pass.viewport_top);
    let tail = fixture.frame(end, 2.6, false, None);
    let pass = tail.pass.as_ref().unwrap();
    assert!(!tail.units.last().unwrap().skipped);
    assert!((pass.origin + pass.height - pass.viewport_bottom).abs() * 2.6 <= 1.0);
}

#[test]
fn t3_t14_the_web_window_survives_the_keyboard_and_a_long_compact_dock_switch() {
    let cache = populated((0..400).map(words).collect());
    let mut window = Fixture::windowed(cache.clone());
    let mut full = Fixture::new(cache, false);
    for fixture in [&mut window, &mut full] {
        fixture.web = Some((
            WebShell::default().with_coarse_pointer(true),
            WebLayout::Compact,
        ));
    }
    let warm = room(&mut window, 0.0, 2.6);
    assert!(skipped(&warm) > 360);
    for fixture in [&mut window, &mut full] {
        fixture.size.y = 245.0;
    }
    let got = window.frame(0.0, 2.6, false, None);
    let want = full.frame(0.0, 2.6, false, None);
    assert_same_visible(&want, &got, 2.6);
    let work = window_metrics(&window.ctx);
    assert!(
        work.touch_height_miss > 0 && work.touch_height_miss < 20,
        "{work:?}"
    );
    assert!(
        work.skipped > 360 && !work.cold && !work.environment_changed,
        "{work:?}"
    );
    let middle = warm.units[200 + 1].top - warm.pass.as_ref().unwrap().origin - 18.0;
    for fixture in [&mut window, &mut full] {
        fixture.size.y = 410.0;
        room(fixture, middle, 2.6);
        fixture.web.as_mut().unwrap().1 = WebLayout::Dock;
        fixture.size.x = 690.0;
    }
    let (mut want, _) = full.draw(None, 2.6, false, None, Vec::new());
    let (mut got, _) = window.draw(None, 2.6, false, None, Vec::new());
    for _ in 0..4 {
        want = full.draw(None, 2.6, false, None, Vec::new()).0;
        got = window.draw(None, 2.6, false, None, Vec::new()).0;
    }
    assert_same_visible(&want, &got, 2.6);
    assert!(
        visible_rows(&got)
            .iter()
            .any(|(key, _)| *key == "r/Sequence(200)")
    );
    assert!(skipped(&got) > 300);
}

#[test]
fn t6_find_reveals_a_hit_far_above_the_warmed_window() {
    let cache = populated((0..400).map(words).collect());
    let mut fixture = Fixture::windowed(cache);
    let previous = room(&mut fixture, 14_000.0, 2.6);
    assert!(previous.units[2 + 1].skipped);
    fixture.marked = Some("r/Sequence(2)".into());
    fixture.reveal = true;
    let mut shown = fixture.draw(None, 2.6, false, None, Vec::new()).0;
    fixture.reveal = false;
    for _ in 0..36 {
        shown = fixture.draw(None, 2.6, false, None, Vec::new()).0;
    }
    assert_eq!(skipped(&shown), 0);
    assert!(
        visible_rows(&shown)
            .iter()
            .any(|(key, _)| *key == "r/Sequence(2)")
    );
}

#[test]
fn closing_a_run_releases_its_measurements_even_without_another_transcript() {
    use workbench_protocol::{views::Page, wire::Revision};
    let mut cache = Cache::default();
    cache.want_run("r");
    cache.run_history_page(
        "r",
        Page {
            items: (0..240).map(words).collect(),
            next_cursor: None,
            snapshot_revision: Revision(1),
        },
        false,
    );
    let mut fixture = Fixture::windowed(cache);
    fixture.run = Some(RunId::new("r").unwrap());
    assert!(skipped(&room(&mut fixture, 6900.0, 2.6)) > 160);
    assert_eq!(super::super::reuse::retained_entries(&fixture.ctx), 240);
    fixture.cache.forget_run("r");
    let mut output = fixture.ctx.run_ui(RawInput::default(), |_| ());
    output.textures_delta.clear();
    assert_eq!(super::super::reuse::retained_entries(&fixture.ctx), 0);
}

#[test]
fn t11_t14_an_unread_body_is_read_offscreen_natively_and_versioned_on_arrival() {
    use crate::core_client::{Action, shell::Effect};
    use workbench_protocol::{ids::BodyId, views::MessageContent};
    let mut rows: Vec<_> = (0..240).map(words).collect();
    rows[8].content = serde_json::from_value(super::super::super::tests::body("body-8")).unwrap();
    let cache = populated(rows);
    for web in [false, true] {
        let mut fixture = Fixture::windowed(cache.clone());
        if web {
            fixture.web = Some((WebShell::default(), WebLayout::Compact));
        }
        let offset = 8200.0;
        let first = fixture.frame(offset, 2.6, false, None);
        let id = BodyId::new("body-8").unwrap();
        assert!(!first.units[9].skipped);
        assert_eq!(
            fixture.effects.iter().any(|effect| matches!(effect, Effect::Send(action) if matches!(action.as_ref(), Action::Body(body) if body == &id))),
            !web,
            "only native reads an offscreen body"
        );
        fixture
            .cache
            .body_read(id.as_str(), "fully loaded body".into());
        let read = room(&mut fixture, offset, 2.6);
        assert!(read.units[9].skipped);
        fixture
            .cache
            .body_read(id.as_str(), "FULLY loaded body".into());
        let replacement = fixture.frame(offset, 2.6, false, None);
        assert!(
            !replacement.units[9].skipped,
            "equal-length replacement needs measurement"
        );
        assert!(matches!(
            fixture.cache.history["thr"][8].content,
            MessageContent::Body(_)
        ));
    }
}

#[test]
fn t12_drag_across_two_messages_copies_the_same_text_as_the_window_moves() {
    let mut fixture = Fixture::windowed(populated((0..500).map(words).collect()));
    let offset = 10_000.0;
    let warm = room(&mut fixture, offset, 1.0);
    let first_drawn = |m: &Measurements| {
        let viewport_top = m.pass.as_ref().unwrap().viewport_top;
        m.units
            .iter()
            .position(|unit| !unit.skipped && unit.top >= viewport_top - 410.0)
    };
    let visible = visible_rows(&warm);
    let indices: Vec<_> = visible
        .iter()
        .skip(2)
        .take(2)
        .map(|(key, _)| {
            key.trim_start_matches("r/Sequence(")
                .trim_end_matches(')')
                .parse::<u64>()
                .unwrap()
        })
        .collect();
    assert_eq!(indices.len(), 2);
    let (_, frame) = fixture.draw(Some(offset), 1.0, false, None, Vec::new());
    let painted_at = |index: u64, column: usize| {
        let pattern = format!("Reply number {index}:");
        let shape = frame
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text().starts_with(&pattern) => Some(text),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing label {pattern}"));
        shape.pos
            + shape
                .galley
                .pos_from_cursor(egui::text::CCursor::new(column))
                .center()
                .to_vec2()
    };
    let a = painted_at(indices[0], 5);
    let b = painted_at(indices[1], 12);
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    for events in [
        vec![egui::Event::PointerMoved(a)],
        vec![button(a, true)],
        vec![egui::Event::PointerMoved(b)],
        vec![button(b, false)],
    ] {
        fixture.draw(Some(offset), 1.0, false, None, events);
    }
    let copy = |fixture: &mut Fixture, at: f32| {
        fixture
            .draw(Some(at), 1.0, false, None, vec![egui::Event::Copy])
            .1
            .platform_output
            .commands
            .into_iter()
            .find_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text),
                _ => None,
            })
            .expect("copy a selection")
    };
    let initial = copy(&mut fixture, offset);
    assert!(initial.contains("available space"));
    let before = warm.units.iter().position(|u| u.skipped);
    let after = fixture.frame(offset + 68.0, 1.0, false, None);
    assert_ne!(first_drawn(&warm), first_drawn(&after));
    assert!(before.is_some() && skipped(&after) > 0);
    assert_eq!(copy(&mut fixture, offset + 68.0), initial);
    fixture
        .ctx
        .data_mut(|data| data.insert_temp(window_id(), false));
    assert_eq!(copy(&mut fixture, offset + 68.0), initial);
}

#[test]
fn t2_t4_t8_t15_reading_inside_a_tool_group_survives_a_large_prepend() {
    use workbench_protocol::{views::Page, wire::Revision};
    let tool = |index: u64, name: &str, content| {
        tool_row("r", index, serde_json::json!({"tool_name": name}), content)
    };
    let rows: Vec<_> = (200..380)
        .map(words)
        .chain([
            tool(380, "first-call", inline("first result")),
            tool(381, "read-this-call", inline("its result")),
            committed("r", 382, "assistant", "The grouped calls finished."),
        ])
        .chain((383..600).map(words))
        .collect();
    let mut cache = populated(rows);
    let thread = ThreadId::new("thr").unwrap();
    cache.older.insert(
        thread.to_string(),
        Some(workbench_protocol::ids::PageCursor::new("older").unwrap()),
    );
    let mut window = Fixture::windowed(cache.clone());
    let mut full = Fixture::new(cache, false);
    let body = super::super::super::tests::body("earlier-tool-body");
    let setup = |fixture: &mut Fixture| {
        fixture
            .ctx
            .run_ui(RawInput::default(), |ui| {
                let base = ui.make_persistent_id(("core-transcript", "thr"));
                ui.data_mut(|data| {
                    data.insert_temp(base.with(("tools-open", "r", 381_u64)), true);
                    data.insert_temp(base.with(("tools-open", "r", 130_u64)), true);
                    for call in ["call-130", "call-380", "call-381"] {
                        data.insert_temp(
                            crate::core_client::transcript::cards::open_id(
                                &RunId::new("r").unwrap(),
                                call,
                            ),
                            true,
                        );
                    }
                });
            })
            .textures_delta
            .clear();
    };
    setup(&mut window);
    setup(&mut full);
    let first = room(&mut window, 9000.0, 2.6);
    let geometry = |m: &Measurements, target: &str| {
        let pass = m.pass.as_ref().unwrap();
        m.units
            .iter()
            .find_map(|unit| {
                m.visits[unit.visits.clone()]
                    .iter()
                    .find(|visit| visit.key == target)
                    .map(|visit| unit.top + visit.top - pass.viewport_top)
            })
            .unwrap_or_else(|| panic!("unexpected closed group hiding {target}"))
    };
    let key = "r/Sequence(381)";
    let offset = 9000.0 + geometry(&first, key) - 20.0;
    let previous = room(&mut window, offset, 2.6);
    room(&mut full, offset, 2.6);
    assert!(skipped(&previous) > 300);
    assert_eq!(
        previous.pass.as_ref().unwrap().first.as_ref().unwrap().0,
        key
    );
    for fixture in [&mut window, &mut full] {
        let mut older: Vec<_> = (0..130).map(words).collect();
        older.insert(30, tool(130, "older-call", body.clone()));
        fixture.cache.history_page(
            "thr",
            Page {
                items: older,
                next_cursor: None,
                snapshot_revision: Revision(1),
            },
            true,
        );
    }
    let got = window.draw(None, 2.6, false, None, Vec::new()).0;
    let want = full.draw(None, 2.6, false, None, Vec::new()).0;
    assert_same_visible(&want, &got, 2.6);
    assert!((geometry(&got, key) - 20.0).abs() * 2.6 <= 1.0);
    for fixture in [&mut window, &mut full] {
        fixture.cache.body_read(
            "earlier-tool-body",
            "the older body took more space\n".repeat(200),
        );
    }
    let got = window.draw(None, 2.6, false, None, Vec::new()).0;
    let want = full.draw(None, 2.6, false, None, Vec::new()).0;
    assert_same_visible(&want, &got, 2.6);
}

#[test]
fn t1_t3_wheel_thumb_and_touch_fling_match_full_layout_during_resize_and_idle() {
    use egui::{Event, MouseWheelSource, MouseWheelUnit, PointerButton, TouchPhase};
    let rows: Vec<_> = (0..400).map(words).collect();
    for coarse in [false, true] {
        let cache = populated(rows.clone());
        let mut window = Fixture::windowed(cache.clone());
        let mut full = Fixture::new(cache, false);
        for fixture in [&mut window, &mut full] {
            fixture.ctx.enable_accesskit();
            if coarse {
                fixture.web = Some((
                    WebShell::default().with_coarse_pointer(true),
                    WebLayout::Compact,
                ));
            }
        }
        let offset = 9700.0;
        room(&mut window, offset, 2.6);
        room(&mut full, offset, 2.6);
        let step = |window: &mut Fixture, full: &mut Fixture, events: Vec<Event>| {
            let (got, output) = window.draw(None, 2.6, false, None, events.clone());
            let (want, _) = full.draw(None, 2.6, false, None, events);
            assert_same_visible(&want, &got, 2.6);
            (got, output)
        };
        let at = egui::pos2(180.0, 220.0);
        let mut seed = 32_u32;
        for n in 0..16 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let delta = (seed % 217) as f32 - 108.0;
            step(
                &mut window,
                &mut full,
                vec![
                    Event::PointerMoved(at),
                    Event::MouseWheel {
                        unit: MouseWheelUnit::Point,
                        delta: vec2(0.0, delta),
                        phase: TouchPhase::Move,
                        source: MouseWheelSource::Wheel,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            if n == 8 {
                // Native width changes are compared to the legacy full layout,
                // not to a new width-change anchor rule.
                window.size.x = 320.0;
                full.size.x = 320.0;
            }
        }
        for _ in 0..24 {
            step(&mut window, &mut full, Vec::new());
        }
        let (before, output) = step(&mut window, &mut full, Vec::new());
        let settled_origin = before.pass.as_ref().unwrap().origin;
        let pointer = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        if coarse {
            let touch = |phase, pos| Event::Touch {
                device_id: egui::TouchDeviceId(1),
                id: egui::TouchId(1),
                phase,
                pos,
                force: None,
            };
            let start = at + vec2(0.0, 70.0);
            step(
                &mut window,
                &mut full,
                vec![Event::PointerMoved(start), touch(TouchPhase::Start, start)],
            );
            step(&mut window, &mut full, vec![pointer(start, true)]);
            for n in 1..=5 {
                let pos = start - vec2(0.0, 37.0 * n as f32);
                step(
                    &mut window,
                    &mut full,
                    vec![Event::PointerMoved(pos), touch(TouchPhase::Move, pos)],
                );
            }
            let end = start - vec2(0.0, 185.0);
            step(
                &mut window,
                &mut full,
                vec![
                    touch(TouchPhase::End, end),
                    pointer(end, false),
                    Event::PointerGone,
                ],
            );
        } else {
            let bar = output
                .platform_output
                .accesskit_update
                .unwrap()
                .nodes
                .into_iter()
                .find_map(|(_, node)| {
                    (node.role() == egui::accesskit::Role::ScrollBar)
                        .then(|| node.bounds())
                        .flatten()
                })
                .expect("vertical scrollbar");
            let pass = before.pass.as_ref().unwrap();
            let ratio = ((pass.viewport_top - pass.origin) / pass.height).clamp(0.0, 1.0);
            let start = egui::pos2(
                ((bar.x0 + bar.x1) * 0.5) as f32,
                (bar.y0 + (bar.y1 - bar.y0) * f64::from(ratio)) as f32 + 3.0,
            );
            let end = start + vec2(0.0, 60.0);
            step(&mut window, &mut full, vec![Event::PointerMoved(start)]);
            step(&mut window, &mut full, vec![pointer(start, true)]);
            step(&mut window, &mut full, vec![Event::PointerMoved(end)]);
            step(&mut window, &mut full, vec![pointer(end, false)]);
        }
        let (after, _) = step(&mut window, &mut full, Vec::new());
        if coarse {
            for (phase, delta) in [
                (TouchPhase::Start, -66.0),
                (TouchPhase::Move, -53.0),
                (TouchPhase::Move, -37.0),
                (TouchPhase::End, -21.0),
            ] {
                step(
                    &mut window,
                    &mut full,
                    vec![
                        Event::PointerMoved(at),
                        Event::MouseWheel {
                            unit: MouseWheelUnit::Point,
                            delta: vec2(0.0, delta),
                            phase,
                            source: MouseWheelSource::Momentum,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        }
        // Let the coast settle on egui's clock, independent of test runtime.
        // Physics caps each step at 100 ms; forty steps at that size bring
        // even this gesture's fastest velocity below a half-point of travel.
        let advance = |window: &mut Fixture, full: &mut Fixture, i| {
            window.time = Some(10.0 + f64::from(i) * 0.1);
            full.time = window.time;
        };
        for i in 0..40 {
            advance(&mut window, &mut full, i);
            step(&mut window, &mut full, Vec::new());
        }
        advance(&mut window, &mut full, 40);
        let (idle_a, _) = step(&mut window, &mut full, Vec::new());
        advance(&mut window, &mut full, 41);
        let (idle_b, _) = step(&mut window, &mut full, Vec::new());
        assert!(
            (idle_b.pass.as_ref().unwrap().origin - settled_origin).abs() > 25.0,
            "coarse={coarse}: expected the gesture to scroll from {settled_origin}, ended at {}",
            idle_b.pass.as_ref().unwrap().origin,
        );
        if coarse {
            assert!(
                (idle_b.pass.as_ref().unwrap().origin - after.pass.as_ref().unwrap().origin).abs()
                    > 1.0
            );
        }
        assert_eq!(
            idle_a.pass.as_ref().unwrap().origin,
            idle_b.pass.as_ref().unwrap().origin
        );
        assert_eq!(visible_rows(&idle_a), visible_rows(&idle_b));
    }
}
