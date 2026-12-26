//! One run of the Execution tab, drawn as a card of the Subagents column.
use web_time::Instant;

use crate::core_client::cache::Cache;
use crate::core_client::click_ops::{ClickOps, STOP_UNCONFIRMED, STOPPING, Stage};
use crate::core_client::features::diagnostics::{
    WallSample, cost_hint, cost_text,
    metrics::{
        RUN_WALL_HINT, TTFT_HINT, WALL_REPAINT, cache_hint, cache_notice, cache_text,
        context_metric, generation_rate_value, rate_value, tps_tooltip, tps_value, ttft_text,
        wall_text,
    },
};
use crate::core_client::subagent_panes::scope::role_name;
use crate::panes::phase_glyph::Glyph;
use crate::panes::run_card_widgets::{
    RunCardHeader, RunMark, StatusTone, open_pane_button, role_label, run_card as card,
    run_card_header, stop_run_button,
};
use crate::panes::tab_attention::run_phase;
use crate::theme::text::muted;
use crate::theme::tokens::{ThreadRunPhase, palette, phase_color, phase_hint, phase_label};
use crate::theme::widgets::{ghost, metric_detailed, status_lines_in_view};
use workbench_protocol::{
    namespaces::{
        diagnostics::RunUsage,
        execution::{CacheMissNoticeView, RunDetail, RunLifecycle, RunSource},
    },
    views::{QuestionTarget, RunContextUsage, RunPhase, RunWaitingKind},
};

const DRILL_HINT: &str = "Show this run's subagents";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CardAction {
    Drill,
    Open,
    Stop,
}

/// What a run card shows besides the run itself.
#[derive(Clone, Copy)]
pub(super) struct CardMetrics<'a> {
    pub usage: Option<&'a RunUsage>,
    pub wall: Option<WallSample>,
    pub now: Instant,
    pub context: Option<RunContextUsage>,
    pub notice: Option<&'a CacheMissNoticeView>,
    pub idle_compact_due_at: Option<workbench_protocol::wire::UnixMillis>,
}

fn metrics(ui: &mut egui::Ui, shown: CardMetrics<'_>) {
    let CardMetrics {
        usage,
        wall,
        now,
        context,
        notice,
        idle_compact_due_at,
    } = shown;
    let total = usage.map(|usage| &usage.total);
    let latest = usage.map_or_else(Default::default, |usage| usage.latest);
    let average = usage.map_or_else(Default::default, |usage| usage.average);
    let (ctx, ctx_hint) = context_metric(context);
    // The metric labels are one short line each: keep the row pitch to the text, so the card's
    // actions stay in the list of the default dock at 1024×768 without scrolling.
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = 14.0;
        ui.spacing_mut().item_spacing = egui::vec2(2.0, 0.0);
        ui.horizontal_wrapped(|ui| {
        let show = |ui: &mut egui::Ui, label: &str, hint: &str| {
            metric_detailed(ui, label, hint, false);
        };
        show(ui, &cost_text(total), &cost_hint("Run cost", total));
        show(ui, &cache_text(&latest), &cache_hint(total));
        if let Some(notice) = notice {
            let (label, hint) = cache_notice(notice);
            metric_detailed(ui, &label, &hint, true);
        }
        if let Some(average_tps) = tps_value(
            average.generation_tokens_per_second_x10,
            average.tokens_per_second_x10,
        ) {
            let hint = tps_tooltip(
                &format!(
                    "Average: {} tok/s; latest: {} tok/s",
                    generation_rate_value(average.generation_tokens_per_second_x10),
                    generation_rate_value(latest.generation_tokens_per_second_x10),
                ),
                &format!(
                    "Average: {} tok/s; latest: {} tok/s",
                    rate_value(average.tokens_per_second_x10),
                    rate_value(latest.tokens_per_second_x10),
                ),
            );
            metric_detailed(ui, &format!("TPS avg {average_tps} tok/s"), &hint, false);
        }
        metric_detailed(
            ui,
            &format!("TTFT avg {}", ttft_text(average.generation_ttft_ms)),
            &format!(
                "{TTFT_HINT}\nShown: average of the run's retained requests. Latest request: {}",
                ttft_text(latest.generation_ttft_ms)
            ),
            false,
        );
        show(ui, &ctx, &ctx_hint);
        show(ui, &wall_text(wall.as_ref(), now), RUN_WALL_HINT);
        crate::core_client::idle_countdown::show(ui, idle_compact_due_at);
        });
    });
}

pub(super) fn run_card(
    ui: &mut egui::Ui,
    run: &RunDetail,
    shown: Shown,
    card_metrics: CardMetrics<'_>,
    stops: &ClickOps<workbench_protocol::ids::RunId, ()>,
) -> (Option<CardAction>, bool) {
    let wall = card_metrics.wall;
    let id = run.summary.id.as_str();
    let drillable = run.child_count > 0;
    let status = format!(
        "{} · {}",
        role_label(role_name(run.summary.role), run.category.as_deref()),
        status_text(run, shown)
    );
    let model = run
        .model
        .as_deref()
        .filter(|model| !model.is_empty())
        .unwrap_or("unknown");
    let header = RunCardHeader {
        run_id: id,
        name: &run.name,
        drill_hint: drillable.then_some(DRILL_HINT),
        mark: status_mark(run, shown),
        status: &status,
        status_tone: if shown.phase.needs_user() && run.lifecycle != RunLifecycle::Recovering {
            StatusTone::Attention
        } else {
            StatusTone::Muted
        },
        status_hover: None,
        model,
        model_hover: None,
    };
    let row = ui.scope(|ui| {
        card(ui, id, |ui| {
            let mut action = run_card_header(ui, &header).then_some(CardAction::Drill);
            metrics(ui, card_metrics);
            ui.horizontal_wrapped(|ui| {
                if open_pane_button(ui) {
                    action = Some(CardAction::Open);
                }
                if drillable
                    && ui
                        .add(ghost(muted(format!("Subagents ({})", run.child_count))))
                        .clicked()
                {
                    action = Some(CardAction::Drill);
                }
                let waiting = stops.get(&run.summary.id).map(|_| STOPPING);
                if stop_run_button(ui, id, is_stoppable(run), waiting) {
                    action = Some(CardAction::Stop);
                }
            });
            if is_stoppable(run) {
                let lost = stops
                    .get(&run.summary.id)
                    .filter(|op| matches!(op.stage, Stage::Unknown(_)))
                    .map(|_| STOP_UNCONFIRMED);
                let lines: Vec<&str> = lost
                    .into_iter()
                    .chain(stops.note(&run.summary.id))
                    .collect();
                let place = ui.scope_id().with(("stop-lines", id));
                status_lines_in_view(ui, place, &lines);
            }
            action
        })
    });
    let visible = ui.is_visible() && ui.clip_rect().intersect(row.response.rect).is_positive();
    if visible && wall.is_some_and(|wall| wall.running()) {
        ui.ctx().request_repaint_after(WALL_REPAINT);
    }
    (row.inner, visible)
}

/// Whether Stop is offered: only a run the runtime still holds and that is
/// active. Anything else cannot be stopped from here.
pub(super) fn is_stoppable(run: &RunDetail) -> bool {
    run.source == RunSource::Live && run.lifecycle == RunLifecycle::Active
}

/// What a card shows of a run's state: the phase as the GUI tells it apart, and for a run that
/// asks a question, how many of its own questions to the user are unanswered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Shown {
    pub phase: ThreadRunPhase,
    pub questions: usize,
    /// A running run whose model request waits for a free slot of its provider.
    pub provider_slot: bool,
    /// A running run whose model request waits in line for a resident Claude Agent SDK place.
    pub resident_slot: bool,
}

/// A live run is shown as the core's projection holds it now, which also carries an approval
/// the run's own detail does not; the detail's summary stands in until the projection has the
/// run, and for a run only history knows.
pub(super) fn shown(run: &RunDetail, cache: &Cache) -> Shown {
    let summary = match run.source {
        RunSource::Live => cache
            .runs
            .get(run.summary.id.as_str())
            .unwrap_or(&run.summary),
        RunSource::HistoryOnly => &run.summary,
    };
    let phase = run_phase(summary);
    let questions = if phase == ThreadRunPhase::Question {
        cache
            .questions
            .values()
            .filter(|question| {
                question.requester.run == run.summary.id
                    && question.is_pending()
                    && question.target == QuestionTarget::User
            })
            .count()
    } else {
        0
    };
    let provider_slot = summary.phase == RunPhase::Running
        && summary.waiting_kind == Some(RunWaitingKind::ProviderCapacity);
    let resident_slot = summary.phase == RunPhase::Running
        && summary.waiting_kind == Some(RunWaitingKind::ResidentSession);
    Shown {
        phase,
        questions,
        provider_slot,
        resident_slot,
    }
}

pub(super) fn status_text(run: &RunDetail, shown: Shown) -> String {
    let mut status = if run.lifecycle == RunLifecycle::Recovering {
        "Waiting for recovery".to_owned()
    } else if shown.provider_slot {
        "Waiting for provider slot".to_owned()
    } else if shown.resident_slot {
        "Waiting for SDK session slot".to_owned()
    } else {
        phase_label(shown.phase).to_owned()
    };
    if run.lifecycle != RunLifecycle::Recovering && shown.questions > 0 {
        let noun = if shown.questions == 1 {
            "question"
        } else {
            "questions"
        };
        status = format!("{status} · {} {noun}", shown.questions);
    }
    match run.source {
        RunSource::Live => status,
        RunSource::HistoryOnly => format!("{status} (history only)"),
    }
}

fn status_mark(run: &RunDetail, shown: Shown) -> RunMark<'static> {
    if run.lifecycle == RunLifecycle::Recovering {
        return RunMark::Dot {
            color: palette().WARNING_FG,
            active: false,
        };
    }
    match Glyph::of(shown.phase) {
        Some(glyph) => RunMark::Glyph {
            glyph,
            color: phase_color(shown.phase),
            hint: phase_hint(shown.phase),
        },
        None => RunMark::Dot {
            color: phase_color(shown.phase),
            active: run.source == RunSource::Live && shown.phase == ThreadRunPhase::Running,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};
    use workbench_protocol::{
        ids::RunId,
        namespaces::diagnostics::{RequestTiming, UsageTotals, UsageValue},
    };

    #[test]
    fn metric_row_shows_preferred_tps_and_tooltips_both_rates() {
        let usage = RunUsage {
            measured: None,
            wall_ms: 0,
            running: false,
            run: RunId::new("child").unwrap(),
            total: UsageValue {
                totals: UsageTotals {
                    input_tokens: 100,
                    cache_read_tokens: 30,
                    ..Default::default()
                },
                incomplete: false,
            },
            latest: RequestTiming {
                tokens_per_second_x10: Some(333),
                ttft_ms: Some(840),
                generation_tokens_per_second_x10: Some(1_234),
                // Deliberately different from `ttft_ms` (840): the card shows the
                // generation-inclusive TTFT.
                generation_ttft_ms: Some(500),
                input_tokens: Some(200),
                cache_read_tokens: Some(150),
            },
            average: RequestTiming {
                tokens_per_second_x10: Some(500),
                ttft_ms: Some(1_200),
                generation_tokens_per_second_x10: Some(987),
                // Deliberately different from `ttft_ms` (1_200).
                generation_ttft_ms: Some(900),
                ..Default::default()
            },
        };
        let context = RunContextUsage {
            used_tokens: 3_000,
            window_tokens: 12_000,
        };
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(230.0, 220.0))
            .build_ui(|ui| {
                ui.style_mut().interaction.tooltip_delay = 0.0;
                metrics(
                    ui,
                    CardMetrics {
                        usage: Some(&usage),
                        wall: None,
                        now: Instant::now(),
                        context: Some(context),
                        notice: None,
                        idle_compact_due_at: None,
                    },
                );
            });
        harness.run();
        harness.get_by_label("cache 75.0%");
        harness.get_by_label("TPS avg ~98.7 tok/s");
        harness.get_by_label("TTFT avg 900ms");
        harness.get_by_label("ctx 25%");
        assert!(harness.query_by_label("TTFT 840ms").is_none());
        let away = egui::pos2(220.0, 200.0);
        harness.get_by_label("TPS avg ~98.7 tok/s").hover();
        harness.run();
        harness.get_by_label_contains("Generation: output speed after first token");
        harness.get_by_label_contains("Average: ~98.7 tok/s; latest: ~123.4 tok/s");
        harness.get_by_label_contains("Effective: output tokens ÷ total request time");
        harness.get_by_label_contains("Average: 50.0 tok/s; latest: 33.3 tok/s");
        harness.hover_at(away);
        harness.run();
        harness.get_by_label("TTFT avg 900ms").hover();
        harness.run();
        harness.get_by_label_contains("Latest request: 500ms");
        assert!(harness.query_by_label("cache 30.0%").is_none());
        harness.get_by_label("cache 75.0%").hover();
        harness.run();
        harness.get_by_label_contains("Cumulative cached / all input tokens: 30 / 100");
    }

    #[test]
    fn a_missing_tps_average_omits_tps_and_keeps_missing_ttft() {
        let usage = RunUsage {
            measured: None,
            wall_ms: 0,
            running: false,
            run: RunId::new("child").unwrap(),
            total: Default::default(),
            latest: Default::default(),
            average: Default::default(),
        };
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(230.0, 220.0))
            .build_ui(|ui| {
                metrics(
                    ui,
                    CardMetrics {
                        usage: Some(&usage),
                        wall: None,
                        now: Instant::now(),
                        context: None,
                        notice: None,
                        idle_compact_due_at: None,
                    },
                );
            });
        harness.run();
        assert!(harness.query_by_label("TPS avg — tok/s").is_none());
        harness.get_by_label("TTFT avg —");
    }

    #[test]
    fn a_missing_generation_falls_back_to_effective_tps() {
        let usage = RunUsage {
            measured: None,
            wall_ms: 0,
            running: false,
            run: RunId::new("child").unwrap(),
            total: Default::default(),
            latest: RequestTiming {
                tokens_per_second_x10: Some(333),
                ..Default::default()
            },
            average: RequestTiming {
                tokens_per_second_x10: Some(500),
                ..Default::default()
            },
        };
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(230.0, 220.0))
            .build_ui(|ui| {
                ui.style_mut().interaction.tooltip_delay = 0.0;
                metrics(
                    ui,
                    CardMetrics {
                        usage: Some(&usage),
                        wall: None,
                        now: Instant::now(),
                        context: None,
                        notice: None,
                        idle_compact_due_at: None,
                    },
                );
            });
        harness.run();
        harness.get_by_label("TPS avg 50.0 tok/s").hover();
        harness.run();
        harness.get_by_label_contains("Generation: output speed after first token");
        harness.get_by_label_contains("Average: — tok/s; latest: — tok/s");
        harness.get_by_label_contains("Effective: output tokens ÷ total request time");
        harness.get_by_label_contains("Average: 50.0 tok/s; latest: 33.3 tok/s");
    }

    // Given: a run whose latest request changed an input nothing explains
    // Then: a small mark sits beside the cache rate and names the components; a run without a
    //       notice shows none
    #[test]
    fn a_cache_notice_sits_beside_the_cache_rate_only_when_there_is_one() {
        use workbench_protocol::namespaces::execution::{
            CacheMissComponentView, CacheMissNoticeView, CacheMissReasonView,
        };
        let notice = CacheMissNoticeView {
            request_id: "req-1".into(),
            reason: CacheMissReasonView::UnexplainedInputChange,
            components: vec![CacheMissComponentView::Tools],
        };
        for shown in [false, true] {
            let notice = shown.then_some(&notice);
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(330.0, 220.0))
                .build_ui(|ui| {
                    ui.style_mut().interaction.tooltip_delay = 0.0;
                    metrics(
                        ui,
                        CardMetrics {
                            usage: None,
                            wall: None,
                            now: Instant::now(),
                            context: None,
                            notice,
                            idle_compact_due_at: None,
                        },
                    );
                });
            harness.run();
            harness.get_by_label("cache —");
            assert_eq!(harness.query_by_label("cache changed").is_some(), shown);
            if shown {
                harness.get_by_label("cache changed").hover();
                harness.run();
                harness.get_by_label_contains("changed its tools");
            }
        }
    }

    #[test]
    fn the_ttft_hover_names_the_latest_request_and_a_missing_one_is_a_dash() {
        let usage = |latest_ttft_ms| RunUsage {
            measured: None,
            wall_ms: 0,
            running: false,
            run: RunId::new("child").unwrap(),
            total: UsageValue::default(),
            latest: RequestTiming {
                generation_ttft_ms: latest_ttft_ms,
                ..Default::default()
            },
            average: RequestTiming {
                tokens_per_second_x10: Some(500),
                generation_ttft_ms: Some(1_200),
                ..Default::default()
            },
        };
        for (latest, hover) in [
            (Some(840), "Latest request: 840ms"),
            (None, "Latest request: —"),
        ] {
            let usage = usage(latest);
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(230.0, 220.0))
                .build_ui(|ui| {
                    ui.style_mut().interaction.tooltip_delay = 0.0;
                    metrics(
                        ui,
                        CardMetrics {
                            usage: Some(&usage),
                            wall: None,
                            now: Instant::now(),
                            context: None,
                            notice: None,
                            idle_compact_due_at: None,
                        },
                    );
                });
            harness.run();
            harness.get_by_label("TTFT avg 1.2s").hover();
            harness.run();
            harness.get_by_label_contains(hover);
        }
    }

    // Given: a run card whose run has a compaction planned a quarter of an hour away
    // When: the metrics are drawn
    // Then: the card says `compact in …m` in full, as the status row does, not a bare `…m`
    #[test]
    fn the_card_names_the_planned_compaction_in_full() {
        let due = web_time::SystemTime::now()
            .duration_since(web_time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64)
            + 15 * 60_000;
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(330.0, 220.0))
            .build_ui(|ui| {
                metrics(
                    ui,
                    CardMetrics {
                        usage: None,
                        wall: None,
                        now: Instant::now(),
                        context: None,
                        notice: None,
                        idle_compact_due_at: Some(workbench_protocol::wire::UnixMillis(due)),
                    },
                );
            });
        harness.run();
        harness.get_by_label_contains("compact in 15m");
    }
}
