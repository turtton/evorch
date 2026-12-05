//! The Context view of a run of the selected thread: what the provider measured of its
//! context, what its saved checkpoint holds, the window and when compaction starts, and the
//! trend of its requests. It is drawn in the Usage tab and in the Context tab alike, from one
//! state of the feature.
use egui::vec2;
use workbench_protocol::{
    ids::{RunId, ThreadId},
    namespaces::diagnostics::{
        ContextMessage, ContextMessageRole, ContextWindow, ContextWindowSource, RunContextOverview,
        UsageContextSource,
    },
    views::{RunRole, RunSummary},
};

use super::read::Phase;
use super::run_trend::{Measured, Summary};
use crate::core_client::cache::Cache;
use crate::format::compact_count as compact_tokens;
use crate::panes::usage_widgets::{
    Occupancy, message_heading, occupancy_bar, segments_bar, trend_chart,
};
use crate::theme::text::{h3, medium, muted, section};
use crate::theme::tokens::{SP_1, SP_3, palette};
use crate::theme::widgets::soft_frame;

const NONE: &str = "—";

pub(super) const NO_THREAD: &str = "Select a thread to inspect its runs.";
pub(super) const NO_RUNS: &str = "No runs in this thread yet.";
pub(super) const NO_CHECKPOINT: &str = "No saved checkpoint for this run yet.";

const SEGMENT_ORDER: [&str; 4] = ["system", "user", "assistant", "tool result"];

fn role_name(role: RunRole) -> &'static str {
    match role {
        RunRole::Orchestrator => "orchestrator",
        RunRole::Worker => "worker",
        RunRole::Planner => "planner",
        RunRole::Reviewer => "reviewer",
        RunRole::Advisor => "advisor",
        RunRole::Other => "other",
    }
}

fn message_role(role: ContextMessageRole) -> &'static str {
    match role {
        ContextMessageRole::System => "system",
        ContextMessageRole::User => "user",
        ContextMessageRole::Assistant => "assistant",
        ContextMessageRole::ToolResult => "tool result",
    }
}

pub(super) struct RunChoice {
    pub run: RunId,
    pub label: String,
}

/// The runs of `thread`: roots first, then the runs they started, each newest first.
pub(super) fn run_choices(cache: &Cache, thread: &ThreadId) -> Vec<RunChoice> {
    let mut runs: Vec<&RunSummary> = cache
        .runs
        .values()
        .filter(|run| run.thread == *thread)
        .collect();
    runs.sort_by(|left, right| {
        left.parent_run
            .is_some()
            .cmp(&right.parent_run.is_some())
            .then_with(|| run_age_key(right).cmp(&run_age_key(left)))
    });
    runs.into_iter()
        .map(|run| RunChoice {
            run: run.id.clone(),
            label: format!("{} · {}", run.id.as_str(), role_name(run.role)),
        })
        .collect()
}

/// A time-ordered id has a 26 digit body and a legacy sequential `run-<n>` a shorter
/// one, so comparing length before text orders both by age.
fn run_age_key(run: &RunSummary) -> (usize, &str) {
    (run.id.as_str().len(), run.id.as_str())
}

pub(super) fn run_picker(
    ui: &mut egui::Ui,
    choices: &[RunChoice],
    current: Option<&RunId>,
) -> Option<RunId> {
    let selected = choices
        .iter()
        .find(|choice| Some(&choice.run) == current)
        .map_or_else(
            || current.map_or("", RunId::as_str).to_owned(),
            |choice| choice.label.clone(),
        );
    let mut picked = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(muted("Run"));
        egui::ComboBox::from_id_salt("context-run")
            .selected_text(selected)
            .show_ui(ui, |ui| {
                for choice in choices {
                    if ui
                        .selectable_label(Some(&choice.run) == current, &choice.label)
                        .clicked()
                    {
                        picked = Some(choice.run.clone());
                    }
                }
            });
    });
    picked
}

fn summary_line(overview: &RunContextOverview) -> String {
    let category = overview
        .category
        .as_deref()
        .map(|category| format!(" · {category}"))
        .unwrap_or_default();
    let model = overview
        .selected_model
        .as_deref()
        .unwrap_or("model not recorded");
    format!(
        "{}{category} · {model} · {} messages · {} compaction checkpoints · saved at {}",
        overview.role, overview.message_count, overview.compaction_checkpoints, overview.phase
    )
}

pub(super) fn summary(ui: &mut egui::Ui, overview: &RunContextOverview) {
    ui.label(muted(summary_line(overview)));
}

/// The estimate of the saved history: the tokens of its messages by serialized size.
pub(super) fn estimated_tokens(overview: &RunContextOverview) -> u64 {
    overview.segments.iter().map(|segment| segment.tokens).sum()
}

/// The latest run of `thread` by age, a root or one it started: the run a person means by
/// "this thread's run".
pub(super) fn latest_run(cache: &Cache, thread: &ThreadId) -> Option<RunId> {
    cache
        .runs
        .values()
        .filter(|run| run.thread == *thread)
        .max_by(|left, right| run_age_key(left).cmp(&run_age_key(right)))
        .map(|run| run.id.clone())
}

fn tokens_label(tokens: u64) -> String {
    format!("{} tokens", compact_tokens(tokens))
}

fn source_label(source: UsageContextSource) -> &'static str {
    match source {
        UsageContextSource::ProviderContext => "Provider context",
        UsageContextSource::ReportedInput => "Reported input incl. cache",
    }
}

fn window_detail(window: Option<ContextWindow>, overview: bool) -> String {
    match window {
        Some(window) if window.source.resolved_from_settings() => {
            let origin = match window.source {
                ContextWindowSource::Override => "a model override",
                ContextWindowSource::Catalog => "the model catalog",
                _ => "the default window",
            };
            format!("Resolved from the current settings ({origin}), not read from the run")
        }
        Some(_) => "Observed on the run's last request".to_owned(),
        None if !overview => "Not known: the run's saved context is not available".to_owned(),
        None => {
            "Not resolved: the model catalog is not loaded yet, or the run's model is not recorded"
                .to_owned()
        }
    }
}

/// What the Context size panel says of a run, each figure with what it is.
pub(super) struct Sizes<'a> {
    pub measured: Option<&'a Measured>,
    /// How the read of the run's requests stands, which says why nothing was measured.
    pub trend: &'a Phase,
    pub requests_read: usize,
    /// Requests older than the ones read are retained.
    pub older: bool,
    pub overview: Option<&'a RunContextOverview>,
}

impl Sizes<'_> {
    fn window(&self) -> Option<ContextWindow> {
        self.overview.and_then(|overview| overview.window)
    }

    /// The size at which compaction would start; none when it is off or the window is not known.
    fn threshold_tokens(&self) -> Option<u64> {
        let compaction = self.overview?.compaction;
        let window = self.window()?;
        compaction.enabled.then(|| {
            u64::try_from(
                u128::from(window.tokens) * u128::from(compaction.threshold_percent) / 100,
            )
            .unwrap_or(u64::MAX)
        })
    }
}

fn figure_row(ui: &mut egui::Ui, label: &str, value: &str, detail: &str) {
    ui.label(muted(label));
    ui.horizontal_wrapped(|ui| {
        ui.label(medium(value));
        ui.label(muted(detail));
    });
    ui.end_row();
}

/// The figures that say how full the run's context is, side by side and told apart: what the
/// provider measured, the estimate from the saved history, the window and when compaction
/// starts, over a bar that shows them against the window.
pub(super) fn size_panel(ui: &mut egui::Ui, sizes: &Sizes<'_>) {
    ui.label(section("Context size"));
    soft_frame(palette().SURFACE_RAISED).show(ui, |ui| {
        ui.set_width(ui.available_width());
        egui::Grid::new("core-context-sizes")
            .num_columns(2)
            .spacing(vec2(SP_3, SP_1))
            .show(ui, |ui| {
                match sizes.measured {
                    Some(measured) => figure_row(
                        ui,
                        "Provider-measured",
                        &tokens_label(measured.tokens),
                        &format!("{} · {}", source_label(measured.source), measured.time),
                    ),
                    None => figure_row(
                        ui,
                        "Provider-measured",
                        NONE,
                        match sizes.trend {
                            Phase::Waiting | Phase::Idle => "Reading the run's requests…",
                            Phase::Failed(_) => "The run's requests could not be read",
                            Phase::Ready if sizes.requests_read == 0 => {
                                "No request of this run is retained"
                            }
                            Phase::Ready if sizes.older => {
                                "None in the newest requests read; older ones are not loaded"
                            }
                            Phase::Ready => "No request of the conversation reported a context size",
                        },
                    ),
                }
                match sizes.overview {
                    Some(overview) => figure_row(
                        ui,
                        "Checkpoint estimate",
                        &tokens_label(estimated_tokens(overview)),
                        "serialized bytes / 4, not a measurement",
                    ),
                    None => figure_row(ui, "Checkpoint estimate", NONE, "No saved checkpoint is read"),
                }
                match sizes.window() {
                    Some(window) => figure_row(
                        ui,
                        "Window",
                        &tokens_label(window.tokens),
                        &window_detail(Some(window), true),
                    ),
                    None => figure_row(
                        ui,
                        "Window",
                        NONE,
                        &window_detail(None, sizes.overview.is_some()),
                    ),
                }
                if let Some(overview) = sizes.overview {
                    let compaction = overview.compaction;
                    if compaction.enabled {
                        let detail = match sizes.threshold_tokens() {
                            Some(tokens) => format!(
                                "= {} · from the current settings",
                                tokens_label(tokens)
                            ),
                            None => "of the window, which is not resolved · from the current settings"
                                .to_owned(),
                        };
                        figure_row(
                            ui,
                            "Compaction",
                            &format!("starts at {}%", compaction.threshold_percent),
                            &detail,
                        );
                    } else {
                        figure_row(
                            ui,
                            "Compaction",
                            "Off",
                            "Automatic compaction is off in the current settings: no threshold is drawn",
                        );
                    }
                }
            });
        match sizes.window() {
            Some(window) => occupancy_bar(
                ui,
                Occupancy {
                    window: window.tokens,
                    measured: sizes.measured.map(|measured| measured.tokens),
                    estimate: sizes.overview.map(estimated_tokens),
                    threshold: sizes.threshold_tokens(),
                },
            ),
            None => {
                ui.label(muted("The bar against the window is not drawn: the window is not known."));
            }
        }
    });
}

/// The request trend: its caption (how many requests, which period, what was left out), the
/// chart, and the reading's own failure. Returns whether Retry was pressed.
pub(super) fn trend_section(
    ui: &mut egui::Ui,
    summary: &Summary,
    phase: &Phase,
    stale: bool,
    sizes: &Sizes<'_>,
    scope: Option<&str>,
) -> bool {
    let mut retry = false;
    ui.label(section("Request trend"));
    if let Some(scope) = scope {
        ui.label(muted(format!(
            "Under the Usage period and filters: {scope}. The size above is not narrowed by them."
        )));
    }
    match phase {
        Phase::Failed(text) => {
            ui.horizontal_wrapped(|ui| {
                crate::theme::widgets::reason_label(ui, palette().ERROR_FG, text);
                retry = ui.button("Retry").clicked();
            });
            return retry;
        }
        Phase::Waiting | Phase::Idle if summary.read == 0 => {
            ui.horizontal(|ui| {
                crate::theme::widgets::spinner(ui);
                ui.label(muted("Loading the run's requests…"));
            });
            return retry;
        }
        _ => {}
    }
    if stale {
        ui.label(muted(
            "Requests were recorded since these were read. Refresh to see them.",
        ));
    }
    let Some((from, to)) = &summary.period else {
        ui.label(muted(if scope.is_some() {
            "No retained request of this run matches the Usage period and filters."
        } else {
            "No individual request of this run is retained. Rolled-up days keep none."
        }));
        return retry;
    };
    ui.label(muted(if summary.older {
        format!(
            "The newest {} requests of this run, {from} to {to}. Older requests are not loaded.",
            summary.read
        )
    } else {
        format!(
            "All {} retained requests of this run, {from} to {to}.",
            summary.read
        )
    }));
    let mut left_out = Vec::new();
    if summary.auxiliary > 0 {
        left_out.push(format!(
            "{} side requests (a title, a routing choice)",
            summary.auxiliary
        ));
    }
    if summary.unreported > 0 {
        left_out.push(format!(
            "{} that reported no context size",
            summary.unreported
        ));
    }
    ui.label(muted(if left_out.is_empty() {
        format!(
            "{} points drawn, one per request, oldest first (the axis is the order, not the time).",
            summary.points.len()
        )
    } else {
        format!(
            "{} points drawn, one per request, oldest first (the axis is the order, not the time); left out: {}.",
            summary.points.len(),
            left_out.join(" and ")
        )
    }));
    if summary.points.is_empty() {
        return retry;
    }
    trend_chart(
        ui,
        "core-context-trend",
        &summary.points,
        sizes.window().map(|window| window.tokens),
        sizes.threshold_tokens(),
    );
    retry
}

/// `messages` are the pages read so far; the heading counts what they list against
/// every saved message, as the legacy run view does once all are read.
pub(super) fn saved_history(
    ui: &mut egui::Ui,
    overview: &RunContextOverview,
    messages: &[ContextMessage],
) {
    let segments: Vec<(&str, u64)> = SEGMENT_ORDER
        .iter()
        .filter_map(|label| {
            overview
                .segments
                .iter()
                .find(|segment| segment.label == *label)
                .map(|segment| (*label, segment.tokens))
        })
        .chain(
            overview
                .segments
                .iter()
                .filter(|segment| !SEGMENT_ORDER.contains(&segment.label.as_str()))
                .map(|segment| (segment.label.as_str(), segment.tokens)),
        )
        .filter(|(_, tokens)| *tokens > 0)
        .collect();
    let estimated: u64 = segments.iter().map(|(_, tokens)| tokens).sum();
    ui.horizontal_wrapped(|ui| {
        ui.label(h3(format!("Saved history {}", compact_tokens(estimated))));
        ui.label(muted("estimate: serialized bytes / 4"));
    });
    segments_bar(ui, &segments, None);
    let listed = messages.iter().filter(|message| message.listed).count();
    let (heading, hidden) = message_heading(
        listed,
        messages.len() - listed,
        overview.message_count as usize,
    );
    ui.label(section(heading));
    if let Some(hidden) = hidden {
        ui.label(muted(hidden));
    }
}

pub(super) fn message_row(ui: &mut egui::Ui, message: &ContextMessage) {
    let text = format!(
        "{} · {} · {}",
        message_role(message.role),
        compact_tokens(message.tokens),
        message.summary
    );
    crate::theme::widgets::compact_row(ui, false, |ui| {
        crate::theme::widgets::fill_label(
            ui,
            text,
            crate::theme::tokens::ROW_DENSE,
            egui::Sense::hover(),
        );
    });
}

pub(super) fn tools(ui: &mut egui::Ui, overview: &RunContextOverview) {
    let count = overview.tools.len() + overview.tools_omitted as usize;
    egui::CollapsingHeader::new(format!("Tools ({count})"))
        .id_salt("core-context-run-tools")
        .show(ui, |ui| {
            if overview.tools.is_empty() && overview.tools_omitted == 0 {
                ui.label(muted("Not recorded for this snapshot."));
            }
            for name in &overview.tools {
                ui.label(name);
            }
            if overview.tools_omitted > 0 {
                ui.label(muted(format!("{} more not listed", overview.tools_omitted)));
            }
        });
}
