use std::collections::BTreeSet;

use egui::{Context, Id, Pos2, RawInput, Rect, ViewportId, vec2};
use workbench_protocol::ids::ThreadId;

use super::{Measurements, ViewAnchor};
use crate::core_client::{
    cache::Cache,
    transcript::{
        Scope, TranscriptView, render_transcript,
        tests::{committed, history, inline, tool_row},
    },
};

pub(super) fn comparison_id() -> Id {
    Id::unique("compare transcript unit layouts")
}

#[derive(Clone)]
pub(super) struct Pass {
    origin: f32,
    viewport_top: f32,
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
        }
    }

    fn frame(
        &mut self,
        offset: f32,
        ppp: f32,
        read_only: bool,
        previous: Option<&str>,
    ) -> Measurements {
        let mut input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(370.0, 410.0))),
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
            let base = ui.make_persistent_id(("core-transcript", thread.as_str()));
            ui.data_mut(|data| {
                data.insert_temp(base.with("view-offset"), offset);
                if let Some(previous) = previous {
                    let id = base.with("view-anchor");
                    let (_, stamp) = data.get_temp::<(Option<(String, f32)>, u64)>(id).unwrap();
                    data.insert_temp(id, (Some((previous.to_owned(), 0.0_f32)), stamp));
                }
            });
            render_transcript(
                ui,
                &mut self.requested,
                TranscriptView {
                    cache: &self.cache,
                    scope: Scope::Thread(&thread),
                    base: None,
                    chips: None,
                    branch: None,
                    find: None,
                    inline: None,
                },
                |_| {},
                |ui, _| {
                    ui.label("Interactive cards after the transcript");
                },
                &mut Vec::new(),
                read_only,
            );
            measured = ui.data(|data| data.get_temp(base.with("unit-measurements")));
        });
        output.textures_delta.clear();
        measured.unwrap()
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
