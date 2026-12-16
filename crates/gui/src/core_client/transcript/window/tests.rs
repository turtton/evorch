use std::collections::BTreeSet;

use egui::{Context, Id, Pos2, RawInput, Rect, ViewportId, vec2};
use workbench_protocol::ids::{RunId, ThreadId};

use super::{Measurements, ViewAnchor};
use crate::core_client::{
    cache::Cache,
    find::FindFrame,
    transcript::{
        Scope, TranscriptView, render_transcript,
        tests::{committed, history, inline, tool_row},
    },
    web_shell::{Layout as WebLayout, WebShell},
};

mod selection;
mod touch;

pub(super) fn comparison_id() -> Id {
    Id::unique("compare transcript unit layouts")
}

pub(super) fn window_id() -> Id {
    Id::unique("enable transcript window in layout comparisons")
}

#[derive(Clone)]
pub(super) struct Pass {
    origin: f32,
    viewport_top: f32,
    viewport_bottom: f32,
    height: f32,
    previous: Option<(String, f32)>,
    moved_to: Option<f32>,
    first: Option<(String, f32)>,
    spanning: Option<(String, f32)>,
}

impl Pass {
    pub fn new(anchor: &ViewAnchor, height: f32) -> Self {
        Self {
            origin: anchor.origin,
            viewport_top: anchor.top,
            viewport_bottom: anchor.bottom,
            height,
            previous: anchor.previous.clone(),
            moved_to: anchor.moved_to,
            first: anchor.first.clone(),
            spanning: anchor.spanning.clone(),
        }
    }
}

struct Fixture {
    ctx: Context,
    cache: Cache,
    requested: BTreeSet<String>,
    size: egui::Vec2,
    time: Option<f64>,
    web: Option<(WebShell, WebLayout)>,
    marked: Option<String>,
    reveal: bool,
    card_height: f32,
    run: Option<RunId>,
    effects: Vec<crate::core_client::shell::Effect>,
}

impl Fixture {
    fn new(cache: Cache, flat: bool) -> Self {
        let ctx = Context::default();
        crate::theme::install(&ctx);
        ctx.data_mut(|data| data.insert_temp(comparison_id(), flat));
        Self {
            ctx,
            cache,
            requested: BTreeSet::new(),
            size: vec2(370.0, 410.0),
            time: None,
            web: None,
            marked: None,
            reveal: false,
            card_height: 0.0,
            run: None,
            effects: Vec::new(),
        }
    }

    fn windowed(cache: Cache) -> Self {
        let fixture = Self::new(cache, false);
        fixture
            .ctx
            .data_mut(|data| data.insert_temp(window_id(), true));
        fixture
    }

    fn frame(
        &mut self,
        offset: f32,
        ppp: f32,
        read_only: bool,
        previous: Option<&str>,
    ) -> Measurements {
        self.draw(Some(offset), ppp, read_only, previous, Vec::new())
            .0
    }

    fn draw(
        &mut self,
        offset: Option<f32>,
        ppp: f32,
        read_only: bool,
        previous: Option<&str>,
        events: Vec<egui::Event>,
    ) -> (Measurements, egui::FullOutput) {
        let mut input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            time: self.time,
            events,
            ..Default::default()
        };
        input
            .viewports
            .get_mut(&ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(ppp);
        let mut measured = None;
        let thread = ThreadId::new("thr").unwrap();
        let mut output = self.ctx.run_ui(input, |ui| {
            if let Some((web, layout)) = self.web.as_mut() {
                web.begin_frame(ui.ctx(), *layout);
            }
            let (scope, salt) = match &self.run {
                Some(run) => (
                    Scope::Run {
                        thread: &thread,
                        run,
                    },
                    ("core-run-transcript", run.as_str()),
                ),
                None => (Scope::Thread(&thread), ("core-transcript", thread.as_str())),
            };
            let base = ui.make_persistent_id(salt);
            ui.data_mut(|data| {
                if let Some(offset) = offset
                    && data.get_temp::<f32>(base.with("view-offset")).is_none()
                {
                    data.insert_temp(base.with("view-offset"), offset);
                    data.insert_temp(base.with("view-moved"), true);
                }
                if let Some(previous) = previous {
                    let id = base.with("view-anchor");
                    let (_, stamp) = data.get_temp::<(Option<(String, f32)>, u64)>(id).unwrap();
                    data.insert_temp(id, (Some((previous.to_owned(), 0.0_f32)), stamp));
                }
            });
            let find = self
                .marked
                .as_ref()
                .map(|key| FindFrame::with_mark(key.clone(), 3..8, self.reveal));
            self.effects.clear();
            render_transcript(
                ui,
                &mut self.requested,
                TranscriptView {
                    cache: &self.cache,
                    scope,
                    base: None,
                    chips: None,
                    branch: None,
                    find: find.as_ref(),
                    inline: None,
                },
                |_| {},
                |ui, _| {
                    ui.label("Interactive cards after the transcript");
                    ui.add_space(self.card_height);
                },
                &mut self.effects,
                read_only,
            );
            measured = ui.data(|data| data.get_temp(base.with("unit-measurements")));
        });
        output.textures_delta.clear();
        (measured.unwrap(), output)
    }
}

fn check_geometry(wrapped: &Measurements, flat: &Measurements) {
    let pass = wrapped.pass.as_ref().unwrap();
    let flat_pass = flat.pass.as_ref().unwrap();
    assert_eq!(pass.height, flat_pass.height);
    assert_eq!(pass.moved_to, flat_pass.moved_to);
    assert_eq!(pass.first, flat_pass.first);
    assert_eq!(pass.spanning, flat_pass.spanning);
    assert_eq!(wrapped.units.len(), flat.units.len());
    let mut y = pass.origin;
    for (unit, reference) in wrapped.units.iter().zip(&flat.units) {
        assert_eq!(unit.id, reference.id);
        assert_eq!(unit.top, reference.top, "unit {:?} moved", unit.id);
        assert_eq!(unit.top, y, "gap or overlap before unit {:?}", unit.id);
        assert_eq!(
            unit.height, reference.height,
            "unit {:?} changed height",
            unit.id
        );
        y += unit.height;
    }
    assert_eq!(y - pass.origin, pass.height);
}

fn check_anchors(measured: &Measurements) {
    let pass = measured.pass.as_ref().unwrap();
    let mut replay = ViewAnchor {
        origin: pass.origin,
        top: pass.viewport_top,
        previous: pass.previous.clone(),
        ..ViewAnchor::default()
    };
    for unit in &measured.units {
        for visit in &measured.visits[unit.visits.clone()] {
            replay.observe(
                &visit.key,
                &visit.replaced,
                unit.top + visit.top,
                unit.top + visit.bottom,
                visit.chosen,
            );
        }
    }
    assert_eq!(replay.moved_to, pass.moved_to);
    assert_eq!(replay.first, pass.first);
    assert_eq!(replay.spanning, pass.spanning);
}

#[test]
fn all_units_are_measured_again_at_a_distant_fractional_dpr_offset() {
    let text = "abc ".repeat(37);
    let cache = history(
        (0..1000)
            .map(|i| committed("r", i, "assistant", &text))
            .collect(),
    );
    let mut wrapped = Fixture::new(cache.clone(), false);
    let mut flat = Fixture::new(cache, true);
    // Warm the earlier position, then move well beyond it. These are measurements,
    // not Known heights: none of the earlier pass's rows may be substituted here.
    for offset in [20_000.25, 20_000.25, 50_053.375, 50_053.375] {
        let wrapped = wrapped.frame(offset, 2.6, false, None);
        let flat = flat.frame(offset, 2.6, false, None);
        assert_eq!(wrapped.visits.len(), 1000);
        assert!(wrapped.pass.as_ref().unwrap().height > offset + 410.0);
        assert!(wrapped.pass.as_ref().unwrap().first.is_some());
        check_geometry(&wrapped, &flat);
        check_anchors(&wrapped);
    }
}

fn visible_rows(measurements: &Measurements) -> Vec<(&str, f32)> {
    let pass = measurements.pass.as_ref().unwrap();
    let mut rows = Vec::new();
    for unit in &measurements.units {
        for visit in &measurements.visits[unit.visits.clone()] {
            let y = unit.top + visit.top;
            if unit.top + visit.bottom > pass.viewport_top && y < pass.viewport_bottom {
                assert!(!unit.skipped, "visible unit skipped: {:?}", unit.id);
                rows.push((visit.key.as_str(), y));
            }
        }
    }
    rows
}

#[test]
fn warmed_far_apart_scroll_positions_keep_visible_rows_and_anchor_at_fractional_dpr() {
    for (repeats, is_web) in [(13, false), (37, false), (13, true), (37, true)] {
        let text = "abc ".repeat(repeats);
        let mut cache = Cache::default();
        cache.seed_history(
            "thr",
            (0..1_000)
                .map(|i| committed("r", i, "assistant", &text))
                .collect(),
        );
        let mut window = Fixture::windowed(cache.clone());
        let mut full = Fixture::new(cache, false);
        if is_web {
            for fixture in [&mut window, &mut full] {
                fixture.web = Some((
                    WebShell::default().with_coarse_pointer(true),
                    WebLayout::Compact,
                ));
            }
        }
        for max_passes in [1, 2] {
            let max_passes = std::num::NonZeroUsize::new(max_passes).unwrap();
            for fixture in [&window, &full] {
                fixture
                    .ctx
                    .options_mut(|options| options.max_passes = max_passes);
            }
            let mut did_skip = false;
            for offset in [
                20_000.0, 20_000.0, 20_000.25, 50_000.0, 50_053.375, 50_053.375, 0.0, 200.0,
                20_000.0,
            ] {
                let got = window.frame(offset, 2.6, false, None);
                let want = full.frame(offset, 2.6, false, None);
                did_skip |= got.units.iter().any(|unit| unit.skipped);
                let gp = got.pass.as_ref().unwrap();
                let wp = want.pass.as_ref().unwrap();
                assert_eq!(
                    gp.first.as_ref().map(|(k, _)| k),
                    wp.first.as_ref().map(|(k, _)| k),
                    "anchor mismatch at {offset}, {repeats} repeats"
                );
                let mut y = gp.origin;
                for unit in &got.units {
                    assert_eq!(unit.top, y, "gap before {:?}", unit.id);
                    y += unit.height;
                }
                let got = visible_rows(&got);
                let want = visible_rows(&want);
                assert!(!got.is_empty(), "empty view at {offset}");
                assert_eq!(
                    got.iter().map(|(k, _)| k).collect::<Vec<_>>(),
                    want.iter().map(|(k, _)| k).collect::<Vec<_>>(),
                    "visible rows at {offset}, {repeats} repeats"
                );
                let anchor =
                    |p: &Pass| p.first.as_ref().or(p.spanning.as_ref()).unwrap().1 + p.origin;
                for ((key, y), (_, expected_y)) in got.into_iter().zip(want) {
                    let diff = ((y - anchor(gp)) - (expected_y - anchor(wp))).abs();
                    assert!(
                        diff * 2.6 <= 1.0,
                        "{key} moved {diff}pt relative to anchor at {offset}"
                    );
                }
            }
            assert!(did_skip, "the test did not actually skip any warm rows");
        }
    }
}

mod scenarios;

#[test]
fn prepending_an_older_call_does_not_close_a_folded_group() {
    let rows = vec![
        tool_row(
            "r",
            2,
            serde_json::json!({}),
            inline("previously first result"),
        ),
        tool_row("r", 3, serde_json::json!({}), inline("last result")),
        committed("r", 4, "assistant", "The result is ready."),
    ];
    let mut fixture = Fixture::new(history(rows.clone()), false);
    let closed = fixture.frame(0.0, 1.0, false, None);
    assert_eq!(closed.units[1].visits.len(), 1);
    let id = closed.units[1].id;
    fixture
        .ctx
        .run_ui(RawInput::default(), |ui| {
            let base = ui.make_persistent_id(("core-transcript", "thr"));
            ui.data_mut(|data| data.insert_temp(base.with(("tools-open", "r", 3_u64)), true));
        })
        .textures_delta
        .clear();
    let open = fixture.frame(0.0, 1.0, false, None);
    assert_eq!(open.units[1].visits.len(), 3);
    fixture.cache = history(
        [tool_row(
            "r",
            1,
            serde_json::json!({}),
            inline("newly arrived older result"),
        )]
        .into_iter()
        .chain(rows)
        .collect(),
    );
    let after_prepend = fixture.frame(0.0, 1.0, false, None);
    assert_eq!(after_prepend.units[1].id, id);
    assert_eq!(after_prepend.units[1].visits.len(), 4);
    check_anchors(&after_prepend);
}

#[test]
fn tool_group_visits_replay_the_replacement_and_visible_anchor() {
    let cache = history(vec![
        tool_row("r", 1, serde_json::json!({}), inline("the first result")),
        tool_row("r", 2, serde_json::json!({}), inline("the second result")),
        committed(
            "r",
            3,
            "assistant",
            "The result is ready.\n\nThe second paragraph.",
        ),
    ]);
    let mut wrapped = Fixture::new(cache.clone(), false);
    let mut flat = Fixture::new(cache, true);
    for read_only in [false, true] {
        let initial = wrapped.frame(0.0, 1.0, read_only, None);
        let header = &initial.visits[0];
        assert_eq!(header.replaced.len(), 4);
        let key = &header.replaced[1];
        flat.frame(0.0, 1.0, read_only, None);
        let wrapped = wrapped.frame(14.0, 1.0, read_only, Some(key));
        let flat = flat.frame(14.0, 1.0, read_only, Some(key));
        let pass = wrapped.pass.as_ref().unwrap();
        assert!(pass.moved_to.is_some());
        check_geometry(&wrapped, &flat);
        check_anchors(&wrapped);
    }
}
