//! The Request events view of the Usage tab: the retained requests of the period, newest
//! first, under the filter of the tab, read page by page (`list_usage_requests`).
//!
//! The first page is read when the view is drawn (and again after a condition changes), the
//! next one once, when the end of the rows already read comes into view. A condition that
//! changes drops the rows at once, so a row is never shown under a condition it was not read
//! for. Nothing is read while another view is drawn. A notice that requests were recorded reads
//! the first page again, beside the rows on screen, once the person does not look through them.
use std::collections::BTreeSet;
use std::time::Duration;

use egui::{Align, CornerRadius, Layout, Rect, Sense, TextWrapMode, Ui, UiBuilder, WidgetInfo};
use web_time::Instant;
use workbench_protocol::{
    errors::ErrorCode,
    ids::{PageCursor, ProjectId, RunId, ThreadId},
    namespaces::diagnostics::{
        GetUsageRequests, UsageContextSource, UsageFilter, UsageRange, UsageRequestEvent,
        UsageRequestPage, UsageRequestStatus, UsageTotals,
    },
    operation::OperationView,
    queries::PageRequest,
};

use super::super::layout::{
    ListWindow, Tail, TailAction, list_area, list_tail_sideways, row_pitch,
};
use super::LIVE_REASK_GAP;
use super::read::{Phase, Read, phase_label};
use super::usage::CostBasis;
use crate::core_client::cache::Cache;
use crate::format;
use crate::panes::usage_widgets::segment;
use crate::theme::{
    icons,
    text::{muted, section},
    tokens::{R_SM, ROW_DENSE, SP_2, SP_3, palette},
    widgets::{accessible, row_fill, soft_frame},
};

/// Said while newer requests wait because the person looks through the rows.
const HELD_BACK: &str =
    "Newer requests were recorded. They are shown once no row is open and the list is at its top.";

/// Between two cells of a row, and at the ends of it.
const GAP: f32 = SP_2;
const PAD: f32 = SP_2;

/// The pane width from which the details of a request are set in two columns.
const TWO_COLUMNS_FROM: f32 = 640.0;

/// A column of the table. The detail of a request holds what a column that is not shown
/// would have said.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Column {
    Time,
    Thread,
    Model,
    Cost,
    Status,
    Role,
    Purpose,
    Input,
    Output,
    Cache,
    Reasoning,
    Ttft,
    Duration,
    Speed,
}

impl Column {
    pub(super) const ALL: [Self; 14] = [
        Self::Time,
        Self::Thread,
        Self::Model,
        Self::Cost,
        Self::Status,
        Self::Role,
        Self::Purpose,
        Self::Input,
        Self::Output,
        Self::Cache,
        Self::Reasoning,
        Self::Ttft,
        Self::Duration,
        Self::Speed,
    ];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Time => "Time",
            Self::Thread => "Thread",
            Self::Model => "Model",
            Self::Cost => "Cost",
            Self::Status => "Status",
            Self::Role => "Role",
            Self::Purpose => "Purpose",
            Self::Input => "Input",
            Self::Output => "Output",
            Self::Cache => "Cache",
            Self::Reasoning => "Reasoning",
            Self::Ttft => "TTFT",
            Self::Duration => "Duration",
            Self::Speed => "tok/s",
        }
    }

    const fn width(self) -> f32 {
        match self {
            Self::Time => 148.0,
            Self::Thread => 150.0,
            Self::Model => 140.0,
            Self::Cost => 84.0,
            Self::Status => 96.0,
            Self::Role | Self::Purpose => 88.0,
            Self::Input | Self::Output | Self::Ttft | Self::Duration => 64.0,
            Self::Cache | Self::Speed => 56.0,
            Self::Reasoning => 76.0,
        }
    }

    const fn numeric(self) -> bool {
        matches!(
            self,
            Self::Cost
                | Self::Input
                | Self::Output
                | Self::Cache
                | Self::Reasoning
                | Self::Ttft
                | Self::Duration
                | Self::Speed
        )
    }

    const fn default_visible(self) -> bool {
        matches!(
            self,
            Self::Time
                | Self::Thread
                | Self::Model
                | Self::Cost
                | Self::Status
                | Self::Input
                | Self::Output
                | Self::Ttft
                | Self::Duration
        )
    }

    const fn csv_header(self) -> &'static str {
        match self {
            Self::Time => "time",
            Self::Thread => "thread",
            Self::Model => "model",
            Self::Cost => "cost_usd",
            Self::Status => "status",
            Self::Role => "role",
            Self::Purpose => "purpose",
            Self::Input => "input_tokens",
            Self::Output => "output_tokens",
            Self::Cache => "cache_hit_percent",
            Self::Reasoning => "reasoning_tokens",
            Self::Ttft => "ttft_ms",
            Self::Duration => "duration_ms",
            Self::Speed => "tokens_per_second",
        }
    }
}

const NONE: &str = "—";

/// The cost of one request on `basis`, as the Overview writes a cost: `—` when it is
/// unknown (no price, or no usage reported), a trailing `*` for a lower bound.
fn cost_micro(usage: &UsageTotals, basis: CostBasis) -> Option<(u64, bool)> {
    match basis {
        CostBasis::Recorded => {
            let unknown = usage.unreported_requests > 0 || usage.unpriced_tokens > 0;
            (!unknown).then_some((usage.recorded_cost_micro_usd, false))
        }
        CostBasis::Current => {
            let current = usage.current.as_ref()?;
            (current.priced_requests > 0).then_some((
                current.cost_micro_usd,
                current.partial_requests > 0 || current.unpriced_tokens > 0,
            ))
        }
    }
}

#[allow(clippy::cast_precision_loss)]
fn cost_text(usage: &UsageTotals, basis: CostBasis) -> String {
    match cost_micro(usage, basis) {
        None => NONE.to_owned(),
        Some((micro, lower_bound)) => {
            let usd = micro as f64 / 1_000_000.0;
            // A request costs cents or less: four decimals until a dollar, so 1.25 cents do
            // not read as one. A cost below the last decimal is not a zero.
            let text = if micro > 0 && micro < 100 {
                "<$0.0001".to_owned()
            } else if usd < 1.0 {
                format!("${usd:.4}")
            } else {
                format!("${usd:.2}")
            };
            if lower_bound {
                format!("{text}*")
            } else {
                text
            }
        }
    }
}

/// Why a cost is not a plain figure, for its hover.
fn cost_hint(event: &UsageRequestEvent, basis: CostBasis) -> Option<&'static str> {
    match cost_micro(&event.usage, basis) {
        None if !event.usage_reported => Some("The provider reported no usage for this request."),
        None => Some("No price is known for this request."),
        Some((_, true)) => Some("Some of its tokens have no price: a lower bound."),
        Some(_) => None,
    }
}

fn status_text(event: &UsageRequestEvent) -> String {
    if event.failed {
        event.failure.clone().unwrap_or_else(|| "failed".to_owned())
    } else {
        event
            .finish_reason
            .clone()
            .unwrap_or_else(|| "ok".to_owned())
    }
}

fn cache_hit_percent(event: &UsageRequestEvent) -> Option<f64> {
    #[allow(clippy::cast_precision_loss)]
    (event.usage_reported && event.usage.input_tokens > 0)
        .then(|| event.usage.cache_read_tokens as f64 / event.usage.input_tokens as f64 * 100.0)
}

fn tokens(event: &UsageRequestEvent, count: u64) -> Option<u64> {
    event.usage_reported.then_some(count)
}

fn optional(value: Option<&String>) -> String {
    value.cloned().unwrap_or_else(|| NONE.to_owned())
}

/// What `column` shows for `event` (the thread is drawn as a link, not through this).
fn display(column: Column, event: &UsageRequestEvent, basis: CostBasis) -> String {
    let count = |value: Option<u64>| value.map_or_else(|| NONE.to_owned(), format::compact_count);
    match column {
        Column::Time => event.local_time.clone(),
        Column::Thread => event
            .thread
            .as_ref()
            .map_or_else(|| NONE.to_owned(), ThreadId::to_string),
        Column::Model => event.model.clone(),
        Column::Cost => cost_text(&event.usage, basis),
        Column::Status => status_text(event),
        Column::Role => optional(event.role.as_ref()),
        Column::Purpose => optional(event.purpose.as_ref()),
        Column::Input => count(tokens(event, event.usage.input_tokens)),
        Column::Output => count(tokens(event, event.usage.output_tokens)),
        Column::Cache => {
            cache_hit_percent(event).map_or_else(|| NONE.to_owned(), |p| format!("{p:.0}%"))
        }
        Column::Reasoning => count(event.reasoning_tokens),
        #[allow(clippy::cast_precision_loss)]
        Column::Ttft => event
            .ttft_ms
            .map_or_else(|| NONE.to_owned(), |ms| format::latency(ms as f64)),
        #[allow(clippy::cast_precision_loss)]
        Column::Duration => format::latency(event.duration_ms as f64),
        #[allow(clippy::cast_precision_loss)]
        Column::Speed => event.tokens_per_second_x10.map_or_else(
            || NONE.to_owned(),
            |x10| format!("{:.0}", x10 as f64 / 10.0),
        ),
    }
}

/// What `column` is in a CSV: the machine's figure, not the abbreviated one.
#[allow(clippy::cast_precision_loss)]
fn csv_value(column: Column, event: &UsageRequestEvent, basis: CostBasis) -> String {
    let number = |value: Option<u64>| value.map(|v| v.to_string()).unwrap_or_default();
    match column {
        Column::Time => event.local_time.clone(),
        Column::Thread => event
            .thread
            .as_ref()
            .map(ThreadId::to_string)
            .unwrap_or_default(),
        Column::Model => event.model.clone(),
        // A lower bound is written as one: `>=` in front of the figure.
        Column::Cost => cost_micro(&event.usage, basis)
            .map(|(micro, lower_bound)| {
                let figure = format!("{:.6}", micro as f64 / 1_000_000.0);
                if lower_bound {
                    format!(">={figure}")
                } else {
                    figure
                }
            })
            .unwrap_or_default(),
        Column::Status => status_text(event),
        Column::Role => event.role.clone().unwrap_or_default(),
        Column::Purpose => event.purpose.clone().unwrap_or_default(),
        Column::Input => number(tokens(event, event.usage.input_tokens)),
        Column::Output => number(tokens(event, event.usage.output_tokens)),
        Column::Cache => cache_hit_percent(event)
            .map(|p| format!("{p:.1}"))
            .unwrap_or_default(),
        Column::Reasoning => number(event.reasoning_tokens),
        Column::Ttft => number(event.ttft_ms),
        Column::Duration => event.duration_ms.to_string(),
        Column::Speed => event
            .tokens_per_second_x10
            .map(|x10| format!("{:.1}", x10 as f64 / 10.0))
            .unwrap_or_default(),
    }
}

/// One CSV field. A text that a spreadsheet would read as a formula is written with a
/// leading apostrophe, so that a model or a thread title cannot run in it.
fn csv_field(value: &str) -> String {
    let guarded = if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{value}")
    } else {
        value.to_owned()
    };
    if guarded.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

/// The rows read so far as CSV, in the order of `visible`, one line per request.
fn csv(rows: &[UsageRequestEvent], visible: &[Column], basis: CostBasis) -> String {
    let mut out = visible
        .iter()
        .map(|column| column.csv_header())
        .collect::<Vec<_>>()
        .join(",");
    out.push('\n');
    for event in rows {
        let line: Vec<String> = visible
            .iter()
            .map(|column| csv_field(&csv_value(*column, event, basis)))
            .collect();
        out.push_str(&line.join(","));
        out.push('\n');
    }
    out
}

/// A count with thousands separators, as the details write one.
fn plain(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The facts of a request that its row does not carry, as `(label, value)`: what the
/// details say, in order. The thread is drawn apart, because it is a link.
fn detail_fields(event: &UsageRequestEvent) -> Vec<(&'static str, String)> {
    let usage = &event.usage;
    let mut fields = vec![
        ("Time", event.local_time.clone()),
        ("Request", event.request_id.clone()),
        (
            "Run",
            event
                .run
                .as_ref()
                .map_or_else(|| NONE.to_owned(), ToString::to_string),
        ),
        (
            "Provider",
            match &event.profile {
                Some(profile) => format!("{} · profile {profile}", event.provider),
                None => event.provider.clone(),
            },
        ),
        (
            "Model",
            match &event.service_tier {
                Some(tier) => format!("{} · {tier} tier", event.model),
                None => event.model.clone(),
            },
        ),
        (
            "Role / purpose",
            format!(
                "{} / {}",
                optional(event.role.as_ref()),
                optional(event.purpose.as_ref())
            ),
        ),
        (
            "Outcome",
            if event.failed {
                format!(
                    "Failed — {}",
                    event.failure.as_deref().unwrap_or("no reason recorded")
                )
            } else {
                format!(
                    "Finished — {}",
                    event.finish_reason.as_deref().unwrap_or("ok")
                )
            },
        ),
    ];
    if event.usage_reported {
        fields.push((
            "Input",
            format!(
                "{} tokens, cache read {} / cache write {}",
                plain(usage.input_tokens),
                plain(usage.cache_read_tokens),
                plain(usage.cache_write_tokens)
            ),
        ));
        fields.push((
            "Output",
            match event.reasoning_tokens {
                Some(reasoning) => format!(
                    "{} tokens, reasoning {}",
                    plain(usage.output_tokens),
                    plain(reasoning)
                ),
                None => format!("{} tokens", plain(usage.output_tokens)),
            },
        ));
    } else {
        fields.push(("Tokens", "The provider reported no usage.".to_owned()));
    }
    #[allow(clippy::cast_precision_loss)]
    {
        fields.push((
            "TTFT",
            event
                .ttft_ms
                .map_or_else(|| NONE.to_owned(), |ms| format::latency(ms as f64)),
        ));
        fields.push(("Duration", format::latency(event.duration_ms as f64)));
        fields.push((
            "Speed",
            event.tokens_per_second_x10.map_or_else(
                || NONE.to_owned(),
                |x10| format!("{:.1} tokens/s", x10 as f64 / 10.0),
            ),
        ));
    }
    fields.push(("Recorded cost", cost_text(usage, CostBasis::Recorded)));
    fields.push((
        "Cost at current prices",
        match &usage.current {
            Some(current) if current.approx_requests > 0 => {
                format!("{} (approximate)", cost_text(usage, CostBasis::Current))
            }
            _ => cost_text(usage, CostBasis::Current),
        },
    ));
    fields.push((
        "Context",
        match event.context {
            Some(context) => format!(
                "{} tokens, {} at {}",
                plain(context.tokens),
                match context.source {
                    UsageContextSource::ProviderContext => "context the provider reported",
                    UsageContextSource::ReportedInput =>
                        "input the provider reported, cache included",
                },
                event.local_time
            ),
            None => "Not reported".to_owned(),
        },
    ));
    fields
}

/// What a row asked for.
#[derive(Default)]
pub(super) struct Outcome {
    /// An existing thread whose link was clicked.
    pub open: Option<(ProjectId, ThreadId)>,
    /// The run whose Context a request's Open context asked for.
    pub open_context: Option<RunId>,
}

/// A question the feature is to send.
pub(super) struct Ask {
    pub request: GetUsageRequests,
    pub generation: u64,
}

pub(super) struct RequestLog {
    read: Read,
    /// The ask in flight (or the last one), asked again once its operation settled.
    request: Option<GetUsageRequests>,
    status: UsageRequestStatus,
    rows: Vec<UsageRequestEvent>,
    /// The request ids of `rows`: a row that comes twice is held once.
    seen: BTreeSet<String>,
    next_cursor: Option<PageCursor>,
    expanded: BTreeSet<String>,
    visible: BTreeSet<Column>,
    window: ListWindow,
    /// The first page is to be asked.
    due: bool,
    /// The end of the rows came into view: the next page is to be asked.
    more_requested: bool,
    /// The ask in flight (or the last one) is a next page.
    appending: bool,
    /// Requests were recorded since the first page was asked for.
    stale: bool,
    /// When the first page was last asked for, for the gap to the next time.
    asked: Option<Instant>,
    /// The core no longer knew the cursor, or it did not fit the conditions: only the first
    /// page can be read again.
    cursor_lost: bool,
}

impl Default for RequestLog {
    fn default() -> Self {
        Self {
            read: Read::default(),
            request: None,
            status: UsageRequestStatus::All,
            rows: Vec::new(),
            seen: BTreeSet::new(),
            next_cursor: None,
            expanded: BTreeSet::new(),
            visible: Column::ALL
                .into_iter()
                .filter(|column| column.default_visible())
                .collect(),
            window: ListWindow::default(),
            due: true,
            more_requested: false,
            appending: false,
            stale: false,
            asked: None,
            cursor_lost: false,
        }
    }
}

impl RequestLog {
    pub(super) fn phase(&self) -> &Phase {
        self.read.phase()
    }

    /// Drops what was read and what was asked: the rows are read again under what counts now.
    pub(super) fn counting_changed(&mut self) {
        self.read.forget();
        self.request = None;
        self.rows.clear();
        self.seen.clear();
        self.next_cursor = None;
        self.expanded.clear();
        self.window.reset();
        self.due = true;
        self.more_requested = false;
        self.appending = false;
        self.stale = false;
        self.cursor_lost = false;
    }

    /// A new connection: nothing read before it counts.
    pub(super) fn reset(&mut self) {
        self.counting_changed();
    }

    pub(super) fn event(&mut self, view: &OperationView) {
        self.read.event(view);
    }

    /// Requests were recorded: the rows read, or on their way, are not the newest any more.
    pub(super) fn notice(&mut self) {
        self.stale |= self.request.is_some();
    }

    /// Whether the person looks through the rows: newer ones would move them, or close a row
    /// that is open.
    fn reading(&self) -> bool {
        !self.window.at_top() || !self.expanded.is_empty()
    }

    fn idle(&self) -> bool {
        matches!(self.read.phase(), Phase::Ready | Phase::Failed(_))
    }

    /// How long until the newest requests may be read again, if that is all it waits for.
    pub(super) fn refresh_in(&self, now: Instant) -> Option<Duration> {
        let next = self.asked? + LIVE_REASK_GAP;
        (self.stale && self.idle() && !self.reading() && now < next).then(|| next - now)
    }

    /// The question to send now, if one is due: the first page, the same ask again once its
    /// operation settled, the next page once the end of the rows came into view, or the first
    /// page again once newer requests were recorded. The last waits while the person looks
    /// through the rows, and is asked no sooner than [`LIVE_REASK_GAP`] after the last one.
    pub(super) fn next_ask(
        &mut self,
        range: UsageRange,
        filter: &UsageFilter,
        now: Instant,
    ) -> Option<Ask> {
        if std::mem::take(&mut self.due) {
            self.asked = Some(now);
            return Some(self.begin(range, filter, None));
        }
        if self.read.take_ask_again() {
            let request = self.request.clone()?;
            return Some(Ask {
                request,
                generation: self.read.generation(),
            });
        }
        if self.idle() && std::mem::take(&mut self.more_requested) {
            let cursor = self.next_cursor.clone()?;
            return Some(self.begin(range, filter, Some(cursor)));
        }
        let gap_over = self.asked.is_none_or(|asked| now >= asked + LIVE_REASK_GAP);
        if self.stale && self.idle() && !self.reading() && gap_over {
            self.asked = Some(now);
            return Some(self.begin(range, filter, None));
        }
        None
    }

    fn begin(
        &mut self,
        range: UsageRange,
        filter: &UsageFilter,
        cursor: Option<PageCursor>,
    ) -> Ask {
        let append = cursor.is_some();
        let request = GetUsageRequests {
            operation_id: self.read.begin("diagnostics-requests"),
            range,
            filter: filter.clone(),
            run: None,
            status: self.status,
            page: PageRequest {
                cursor,
                ..PageRequest::default()
            },
        };
        self.appending = append;
        self.stale &= append;
        self.cursor_lost = false;
        self.more_requested = false;
        self.request = Some(request.clone());
        Ask {
            request,
            generation: self.read.generation(),
        }
    }

    /// The answer of the ask made at `generation`. The rows of a page are added to the ones
    /// held without the ones already held, and a page read again replaces them.
    pub(super) fn adopt(
        &mut self,
        generation: u64,
        operation: &OperationView,
        data: Option<UsageRequestPage>,
    ) {
        if self.read.is_applied(generation) {
            return;
        }
        let append = self.appending;
        let Some(page) = self.read.accept(generation, operation, data) else {
            return;
        };
        if !append {
            self.rows.clear();
            self.seen.clear();
            // A row opened while its answer was on its way stays open if it is still listed.
            self.expanded
                .retain(|open| page.items.iter().any(|event| event.request_id == *open));
        }
        for event in page.items {
            if self.seen.insert(event.request_id.clone()) {
                self.rows.push(event);
            }
        }
        self.next_cursor = page.next_cursor;
    }

    /// The ask of `generation` was refused or lost.
    pub(super) fn refused(&mut self, generation: u64, code: Option<ErrorCode>, message: String) {
        // A refusal of an earlier ask says nothing about the one now waited for.
        if !self.read.is_current(generation) {
            return;
        }
        self.cursor_lost = code == Some(ErrorCode::Conflict);
        self.read.fail(generation, message);
    }

    /// Reads again after a failure: the same page, or the first one when the cursor is gone.
    fn retry(&mut self) {
        if self.cursor_lost || !self.appending || self.next_cursor.is_none() {
            self.due = true;
        } else {
            self.more_requested = true;
        }
    }

    fn set_status(&mut self, status: UsageRequestStatus) {
        if self.status != status {
            self.status = status;
            self.counting_changed();
        }
    }

    fn shown(&self) -> Vec<Column> {
        Column::ALL
            .into_iter()
            .filter(|column| self.visible.contains(column))
            .collect()
    }

    fn controls(&mut self, ui: &mut Ui, basis: CostBasis) {
        ui.horizontal_wrapped(|ui| {
            for (status, label) in [
                (UsageRequestStatus::All, "All"),
                (UsageRequestStatus::Failed, "Failed"),
            ] {
                if segment(ui, self.status == status, label) {
                    self.set_status(status);
                }
            }
            let columns = ui.menu_button(icons::with_icon(icons::COLUMNS, "Columns"), |ui| {
                for column in Column::ALL {
                    let mut on = self.visible.contains(&column);
                    let only = on && self.visible.len() == 1;
                    if ui
                        .add_enabled(!only, egui::Checkbox::new(&mut on, column.label()))
                        .changed()
                    {
                        if on {
                            self.visible.insert(column);
                        } else {
                            self.visible.remove(&column);
                        }
                    }
                }
            });
            accessible(&columns.response, "Choose the columns");
            let copy = ui
                .add_enabled(
                    !self.rows.is_empty(),
                    egui::Button::new(icons::with_icon(icons::COPY, "Copy CSV")),
                )
                .on_hover_text(
                    "Copy the rows read so far, with the shown columns, to the clipboard",
                );
            if copy.clicked() {
                ui.ctx().copy_text(csv(&self.rows, &self.shown(), basis));
            }
            ui.label(muted(format!(
                "{} requests read{}",
                self.rows.len(),
                if self.next_cursor.is_some() {
                    ", older ones follow"
                } else {
                    ""
                }
            )));
        });
        if self.stale && self.reading() {
            ui.label(muted(HELD_BACK));
        }
    }

    /// The view: its controls, the table and the end of the list. `filtered` is whether the
    /// tab holds a condition, for what an empty list says.
    pub(super) fn render(
        &mut self,
        ui: &mut Ui,
        cache: &Cache,
        basis: CostBasis,
        filtered: bool,
    ) -> Outcome {
        let mut outcome = Outcome::default();
        self.controls(ui, basis);
        let waiting_first = *self.read.phase() == Phase::Waiting && self.rows.is_empty();
        if waiting_first {
            phase_label(ui, self.read.phase());
            return outcome;
        }
        if let Phase::Failed(text) = self.read.phase().clone()
            && (self.rows.is_empty() || !self.appending)
        {
            ui.horizontal_wrapped(|ui| {
                crate::theme::widgets::reason_label(ui, palette().ERROR_FG, &text);
                if ui.button("Retry").clicked() {
                    self.retry();
                }
            });
            if self.rows.is_empty() {
                return outcome;
            }
        }
        if self.rows.is_empty() {
            if *self.read.phase() == Phase::Ready {
                ui.label(muted(if filtered {
                    "No requests match these filters."
                } else {
                    "No individual requests are retained for this period."
                }));
                ui.label(muted("Rolled-up days are not listed."));
            }
            return outcome;
        }
        ui.separator();
        self.table(ui, cache, basis, &mut outcome);
        outcome
    }

    fn table(&mut self, ui: &mut Ui, cache: &Cache, basis: CostBasis, outcome: &mut Outcome) {
        let visible = self.shown();
        let pane_width = ui.available_width();
        let width = table_width(&visible);
        let pitch = row_pitch(ui, 1);
        let shown = self.window.visible(self.rows.len(), pitch);
        let ready = *self.read.phase() == Phase::Ready;
        let failure = match self.read.phase() {
            Phase::Failed(text) if self.appending => Some(text.clone()),
            _ => None,
        };
        let tail = Tail {
            unshown: shown < self.rows.len(),
            more: self.next_cursor.is_some() && ready,
            reading: *self.read.phase() == Phase::Waiting,
            failure: failure.as_deref(),
            finished: ready,
            retry: "Retry",
            ..Tail::default()
        };
        let mut action = TailAction::None;
        let mut toggled = None;
        egui::ScrollArea::horizontal()
            .id_salt("usage-requests-columns")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                header(ui, &visible);
                list_area(ui, "usage-requests", &[], Some(&mut self.window), |ui| {
                    for event in self.rows.iter().take(shown) {
                        let open = self.expanded.contains(&event.request_id);
                        if row(ui, event, &visible, basis, cache, open, &mut outcome.open) {
                            toggled = Some(event.request_id.clone());
                        }
                        if open {
                            detail(ui, event, cache, pane_width.min(width), outcome);
                        }
                    }
                    action = list_tail_sideways(ui, &tail, width);
                });
            });
        if let Some(id) = toggled
            && !self.expanded.remove(&id)
        {
            self.expanded.insert(id);
        }
        match action {
            TailAction::Reveal => self.window.reveal(pitch),
            TailAction::Next => self.more_requested = true,
            TailAction::Retry => self.retry(),
            TailAction::None => {}
        }
    }
}

fn table_width(visible: &[Column]) -> f32 {
    #[allow(clippy::cast_precision_loss)]
    let gaps = visible.len().saturating_sub(1) as f32;
    visible.iter().map(|column| column.width()).sum::<f32>() + GAP * gaps + 2.0 * PAD
}

/// A cell's own area, in which its text is laid out and cut.
fn cell_ui(ui: &mut Ui, rect: Rect, column: Column) -> Ui {
    let layout = if column.numeric() {
        Layout::right_to_left(Align::Center)
    } else {
        Layout::left_to_right(Align::Center)
    };
    let mut cell = ui.new_child(UiBuilder::new().max_rect(rect).layout(layout));
    cell.set_clip_rect(rect.intersect(ui.clip_rect()));
    cell.style_mut().wrap_mode = Some(TextWrapMode::Truncate);
    cell
}

fn header(ui: &mut Ui, visible: &[Column]) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(table_width(visible), ROW_DENSE), Sense::hover());
    let mut x = rect.left() + PAD;
    for column in visible {
        let cell = Rect::from_min_size(
            egui::pos2(x, rect.top()),
            egui::vec2(column.width(), ROW_DENSE),
        );
        x += column.width() + GAP;
        cell_ui(ui, cell, *column).label(section(column.label()));
    }
}

/// One row of the table. True when it was clicked to open or close its details.
fn row(
    ui: &mut Ui,
    event: &UsageRequestEvent,
    visible: &[Column],
    basis: CostBasis,
    cache: &Cache,
    open: bool,
    open_thread: &mut Option<(ProjectId, ThreadId)>,
) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(table_width(visible), ROW_DENSE), Sense::click());
    let name = format!("Request {} {}", event.local_time, event.model);
    response.widget_info(|| WidgetInfo::selected(egui::Role::Button, true, open, &name));
    if ui.is_rect_visible(rect) {
        let fill = row_fill(ui, response.id, response.hovered(), open);
        ui.painter()
            .rect_filled(rect, CornerRadius::same(R_SM), fill);
        let mut x = rect.left() + PAD;
        for column in visible {
            let cell = Rect::from_min_size(
                egui::pos2(x, rect.top()),
                egui::vec2(column.width(), ROW_DENSE),
            );
            x += column.width() + GAP;
            let mut cell_ui = cell_ui(ui, cell, *column);
            draw_cell(&mut cell_ui, *column, event, basis, cache, open_thread);
        }
    }
    response
        .on_hover_text("Show or hide the details of this request")
        .clicked()
}

fn draw_cell(
    ui: &mut Ui,
    column: Column,
    event: &UsageRequestEvent,
    basis: CostBasis,
    cache: &Cache,
    open_thread: &mut Option<(ProjectId, ThreadId)>,
) {
    match column {
        Column::Thread => thread_cell(ui, event, cache, open_thread),
        Column::Status if event.failed => {
            ui.colored_label(palette().ERROR_FG, status_text(event));
        }
        Column::Cost => {
            let response = ui.label(display(column, event, basis));
            if let Some(hint) = cost_hint(event, basis) {
                response.on_hover_text(hint);
            }
        }
        _ => {
            ui.label(display(column, event, basis));
        }
    }
}

/// The thread of a request: a link to its conversation when the client knows the thread, the
/// plain id when it does not (a deleted thread opens nothing).
fn thread_cell(
    ui: &mut Ui,
    event: &UsageRequestEvent,
    cache: &Cache,
    open_thread: &mut Option<(ProjectId, ThreadId)>,
) {
    let Some(thread) = &event.thread else {
        ui.label(muted(NONE));
        return;
    };
    match cache.threads.get(thread.as_str()) {
        Some(summary) => {
            if ui
                .link(summary.title.as_str())
                .on_hover_text("Open this conversation")
                .clicked()
            {
                *open_thread = Some((summary.project.clone(), thread.clone()));
            }
        }
        None => {
            ui.label(muted(thread.as_str()))
                .on_hover_text("This thread is not open in this client (it may have been deleted)");
        }
    }
}

/// The details of a request, under its row: every fact the table can leave out.
fn detail(
    ui: &mut Ui,
    event: &UsageRequestEvent,
    cache: &Cache,
    width: f32,
    outcome: &mut Outcome,
) {
    let open_thread = &mut outcome.open;
    let fields = detail_fields(event);
    ui.scope(|ui| {
        ui.set_max_width(width);
        soft_frame(palette().SURFACE_RAISED).show(ui, |ui| {
            ui.set_width(width - 2.0 * SP_3);
            let line = |ui: &mut Ui, label: &str, value: &str| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(muted(label));
                    ui.label(value);
                });
            };
            let thread = |ui: &mut Ui, open_thread: &mut Option<(ProjectId, ThreadId)>| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(muted("Thread"));
                    thread_cell(ui, event, cache, open_thread);
                });
            };
            if width >= TWO_COLUMNS_FROM {
                let half = fields.len().div_ceil(2);
                ui.columns(2, |columns| {
                    thread(&mut columns[0], open_thread);
                    for (label, value) in &fields[..half] {
                        line(&mut columns[0], label, value);
                    }
                    for (label, value) in &fields[half..] {
                        line(&mut columns[1], label, value);
                    }
                });
            } else {
                thread(ui, open_thread);
                for (label, value) in &fields {
                    line(ui, label, value);
                }
            }
            open_context_button(ui, event, cache, &mut outcome.open_context);
        });
    });
}

/// Open context: the Context tab on the run that made the request. Only a run this client
/// knows can be opened, as a thread link opens only a thread it knows.
fn open_context_button(
    ui: &mut Ui,
    event: &UsageRequestEvent,
    cache: &Cache,
    open_context: &mut Option<RunId>,
) {
    let known = event
        .run
        .as_ref()
        .filter(|run| cache.runs.contains_key(run.as_str()));
    let button = ui.add_enabled(
        known.is_some(),
        egui::Button::new(icons::with_icon(icons::STACK, "Open context")),
    );
    let reason = match (&event.run, known) {
        (_, Some(_)) => "Show what this run's context holds",
        (Some(_), None) => "This run is not open in this client (it may have been deleted)",
        (None, None) => "The ledger records no run for this request",
    };
    if known.is_some() {
        button.clone().on_hover_text(reason);
    } else {
        button.clone().on_disabled_hover_text(reason);
    }
    if button.clicked() {
        *open_context = known.cloned();
    }
}

#[cfg(test)]
mod tests;
