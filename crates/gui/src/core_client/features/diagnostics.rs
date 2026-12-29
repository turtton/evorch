//! Desktop feature of the `diagnostics` area (PR 13), drawn as the legacy Usage tab
//! (PR 17): the usage of the core over a range, and what a run of the selected thread
//! holds in its saved context. Read only.
//!
//! Both are read operations ([`read`]): the screen asks, the core answers at once
//! with the operation, and the data arrives when the area's event says it
//! settled. Nothing here sends a command.
//!
//! The footer's cost of today is a read of its own, asked whether or not the tab is
//! drawn and again every [`TODAY_REFRESH`], as the embedded workbench refreshes it.
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use web_time::Instant;

use super::layout::{
    ListWindow, Tail, TailAction, following, list_height, list_of_height, list_tail, row_pitch,
};
use super::{
    Availability, Feature, FeatureContext, FeatureId, FeatureReply, Navigation, Visibility,
};
use crate::core_client::cache::Cache;
use crate::core_client::tool_activity::Clock;
use crate::panes::usage_widgets::{SortColumn, segment};
use crate::theme::text::{h3, muted};
use analysis::{AnalysisData, Dimension, Names, Page, TableControls};
use read::{Phase, Read};
use usage::{CostBasis, UsageData};
use workbench_protocol::{
    errors::ErrorCode,
    events::UiEvent,
    handshake::Capability,
    ids::{OperationId, PageCursor, RunId, ThreadId},
    namespaces::diagnostics::{
        ContextMessage, DiagnosticsEvent, DiagnosticsQuery, DiagnosticsReply, GetLiveUsage,
        GetRunContext, GetRunUsage, GetUsageAnalysis, GetUsageRequests, GetUsageSummary, LiveUsage,
        RunContext, RunContextOverview, RunUsage, SystemStats, ThreadUsage, UsageFilter,
        UsageRange, UsageTotals,
    },
    namespaces::settings::SettingsEvent,
    operation::OperationState,
    queries::{PageRequest, Query, QueryReply},
    wire::Revision,
};

mod analysis;
mod choices;
mod context;
mod context_body;
mod context_preview;
mod filter;
mod live;
pub(crate) mod metrics;
pub mod quota;
pub(crate) mod read;
mod request_events;
mod run_measure;
mod run_trend;
mod run_usage;
mod thread_usage;
mod usage;

pub(crate) use metrics::WallSample;
pub(crate) use thread_usage::{cost_hint, cost_text, total_cost};

/// Which surface draws the Context view: the standalone tab reads the run's requests under no
/// period or filter; the Usage tab's own view draws its chart under the tab's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextScope {
    Detached,
    Dashboard,
}

/// The saved context of the run read again beside the one on screen.
#[derive(Default)]
struct ContextReread {
    overview: Option<RunContextOverview>,
    messages: Vec<ContextMessage>,
    /// The next page to ask for, while fewer messages were read than the person looks through.
    next: Option<PageCursor>,
}

/// What the Context view is to show: a thread's latest run, whatever kind it is, or one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextTarget {
    LatestOf(ThreadId),
    Run(RunId),
    /// The base context a new run of a chosen shape would start with, not a run that exists.
    Preview,
}

pub const TODAY_REFRESH: Duration = Duration::from_secs(60);

/// The open tab reads its range again this often, as the legacy Usage tab does.
pub const USAGE_REFRESH: Duration = Duration::from_secs(30);

/// The open Live view reads again this often, so its minutes keep moving.
pub const LIVE_REFRESH: Duration = Duration::from_secs(30);

/// The shortest time between two reads of the Live view, of the request log or of the Context
/// view that a notice asks for. Each read goes through the ledger of the month or a whole saved
/// context, so a busy run must not set the pace.
pub const LIVE_REASK_GAP: Duration = Duration::from_secs(5);

const RANGES: [(UsageRange, &str); 6] = [
    (UsageRange::Today, "Today"),
    (UsageRange::Last7Days, "Last 7 days"),
    (UsageRange::Last30Days, "Last 30 days"),
    (UsageRange::ThisMonth, "This month"),
    (UsageRange::Last90Days, "Last 90 days"),
    (UsageRange::AllTime, "All time"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum View {
    #[default]
    Overview,
    Analysis,
    Requests,
    Live,
    Context,
}

impl View {
    const ALL: [Self; 5] = [
        Self::Overview,
        Self::Analysis,
        Self::Requests,
        Self::Live,
        Self::Context,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Analysis => "Analysis",
            Self::Requests => "Request events",
            Self::Live => "Live",
            Self::Context => "Context",
        }
    }
}

#[derive(Debug)]
enum Pending {
    Quota,
    Usage {
        generation: u64,
    },
    Analysis {
        generation: u64,
    },
    Today {
        generation: u64,
    },
    Thread {
        generation: u64,
    },
    Run(GetRunUsage),
    Live {
        generation: u64,
    },
    Choices {
        generation: u64,
    },
    Requests {
        generation: u64,
    },
    Context {
        generation: u64,
        append: bool,
    },
    Body {
        epoch: u64,
        index: u32,
        generation: u64,
    },
    Trend {
        generation: u64,
        scoped: bool,
    },
    Measure {
        generation: u64,
    },
    Preview(context_preview::AskKind),
}

pub struct DiagnosticsFeature {
    pub quotas: quota::Quotas,
    /// The core machine's latest reading, the one the footer shows; replaced by each event.
    system_stats: Option<SystemStats>,
    next_tag: u64,
    pending: BTreeMap<u64, Pending>,
    view: View,
    range: UsageRange,
    /// What the Overview, the Analysis and the Live view count; kept while the tab is switched.
    filter: UsageFilter,
    /// What the filter can be set to in the period: one set, whatever the filter is.
    choices: choices::Choices,
    /// The period the live usage in `live` was asked for.
    live_range: UsageRange,
    basis: CostBasis,
    analysis_page: Page,
    distribution: Dimension,
    dimension: Dimension,
    show_models: bool,
    sort: Option<(SortColumn, bool)>,
    usage_read: Read,
    usage_request: Option<GetUsageSummary>,
    usage: Option<UsageData>,
    usage_due: bool,
    usage_next: Option<Instant>,
    /// The Analysis view reads its own answer, and only while it is drawn.
    analysis_read: Read,
    analysis_request: Option<GetUsageAnalysis>,
    analysis: Option<AnalysisData>,
    analysis_due: bool,
    analysis_next: Option<Instant>,
    /// The retained requests of the period, read page by page while their view is drawn.
    requests: request_events::RequestLog,
    /// A thread link of the request log was followed: the shell brings the conversation to the front.
    open_conversation: bool,
    run: Option<RunId>,
    /// What the provider measured of `run`'s context, chosen by the core among every retained
    /// request of the run: the card's figure, whatever the chart reads.
    measure: run_measure::RunMeasure,
    /// The newest requests of `run`, for the chart.
    trend: run_trend::RunTrend,
    /// The same run's requests under the Usage tab's period and filters, which only the Usage
    /// tab's Context view asks for, and only while they differ from the trend's own.
    scoped: run_trend::RunTrend,
    /// A request's Open context was pressed: the shell brings the Context tab to the front.
    open_context: bool,
    context_read: Read,
    context_request: Option<GetRunContext>,
    context_missing: bool,
    overview: Option<RunContextOverview>,
    messages: Vec<ContextMessage>,
    /// The role filter of the message list and the bodies opened under it.
    bodies: context_body::Bodies,
    next_cursor: Option<PageCursor>,
    /// What the Context tab shows: a run, the Preview of one shape, or two shapes compared.
    context_mode: context_preview::Mode,
    preview: context_preview::PreviewState,
    context_due: bool,
    /// The run went on since its saved context was read.
    context_stale: bool,
    /// The revision the cache held the run at when its saved context was asked for: a run saves
    /// its last checkpoint after its last request, so its end counts as well as its requests.
    context_revision: Option<Revision>,
    /// When the Context view last began a read of the run, for the gap to the next one.
    context_asked: Option<Instant>,
    /// The saved context that is being read again, until it replaces the one on screen.
    context_reread: Option<ContextReread>,
    more_requested: bool,
    today_read: Read,
    today_request: Option<GetUsageSummary>,
    today: Option<UsageTotals>,
    today_next: Option<Instant>,
    today_hidden: bool,
    thread_usage: thread_usage::ThreadUsageState,
    run_usage: run_usage::RunUsageState,
    live_read: Read,
    live_request: Option<GetLiveUsage>,
    live: Option<LiveUsage>,
    live_due: bool,
    live_asked: Option<Instant>,
    live_next: Option<Instant>,
    live_window: usize,
    messages_window: ListWindow,
    /// The time a wall time is advanced by; a test moves it by hand.
    clock: Clock,
}

impl Default for DiagnosticsFeature {
    fn default() -> Self {
        Self {
            quotas: quota::Quotas::default(),
            system_stats: None,
            next_tag: 0,
            pending: BTreeMap::new(),
            view: View::default(),
            range: UsageRange::Last7Days,
            filter: UsageFilter::default(),
            choices: choices::Choices::default(),
            live_range: UsageRange::Last7Days,
            basis: CostBasis::default(),
            analysis_page: Page::default(),
            distribution: Dimension::Model,
            dimension: Dimension::Day,
            show_models: false,
            sort: None,
            usage_read: Read::default(),
            usage_request: None,
            usage: None,
            usage_due: true,
            usage_next: None,
            analysis_read: Read::default(),
            analysis_request: None,
            analysis: None,
            analysis_due: true,
            analysis_next: None,
            requests: request_events::RequestLog::default(),
            open_conversation: false,
            run: None,
            measure: run_measure::RunMeasure::default(),
            trend: run_trend::RunTrend::default(),
            scoped: run_trend::RunTrend::default(),
            open_context: false,
            context_read: Read::default(),
            context_request: None,
            context_missing: false,
            overview: None,
            messages: Vec::new(),
            bodies: context_body::Bodies::default(),
            context_mode: context_preview::Mode::default(),
            preview: context_preview::PreviewState::default(),
            next_cursor: None,
            context_due: false,
            context_stale: false,
            context_revision: None,
            context_asked: None,
            context_reread: None,
            more_requested: false,
            today_read: Read::default(),
            today_request: None,
            today: None,
            today_next: None,
            today_hidden: false,
            thread_usage: thread_usage::ThreadUsageState::default(),
            run_usage: run_usage::RunUsageState::default(),
            live_read: Read::default(),
            live_request: None,
            live: None,
            live_due: true,
            live_asked: None,
            live_next: None,
            live_window: live::DEFAULT_WINDOW,
            messages_window: ListWindow::default(),
            clock: Clock::default(),
        }
    }
}

fn range_label(range: UsageRange) -> &'static str {
    RANGES
        .iter()
        .find(|(candidate, _)| *candidate == range)
        .map_or("", |(_, label)| label)
}

impl DiagnosticsFeature {
    /// The core machine's latest reading; `None` before the first one of this connection.
    pub fn system_stats(&self) -> Option<&SystemStats> {
        self.system_stats.as_ref()
    }

    pub fn today_cost(&self) -> Option<String> {
        self.today
            .as_ref()
            .map(|totals| usage::cells(totals).cost_label())
    }

    /// How long until the cost of today is asked again, so the screen wakes for it.
    pub fn today_refresh_in(&self, now: Instant) -> Option<Duration> {
        if self.today_hidden {
            return None;
        }
        self.today_next
            .map(|next| next.saturating_duration_since(now))
    }

    fn keep_today(&mut self, ctx: &mut FeatureContext<'_>, visibility: Visibility, now: Instant) {
        if !visibility.available {
            return;
        }
        if self.today_next.is_none_or(|next| now >= next) {
            self.today_next = Some(now + TODAY_REFRESH);
            let request = GetUsageSummary {
                operation_id: self.today_read.begin("diagnostics-today"),
                range: UsageRange::Today,
                filter: UsageFilter::default(),
            };
            self.today_request = Some(request);
        } else if !self.today_read.take_ask_again() {
            return;
        }
        if let Some(request) = self.today_request.clone() {
            let tag = self.tag(Pending::Today {
                generation: self.today_read.generation(),
            });
            ctx.query(
                tag,
                Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(request)),
            );
        }
    }

    /// The usage of the range while its view is drawn: asked when due, asked again once
    /// the operation settled, and read anew every [`USAGE_REFRESH`] after an answer.
    fn keep_usage(&mut self, ctx: &mut FeatureContext<'_>, now: Instant) {
        let settled = matches!(self.usage_read.phase(), Phase::Ready | Phase::Failed(_));
        let stale = settled && self.usage_next.is_some_and(|next| now >= next);
        if std::mem::take(&mut self.usage_due) || stale {
            self.usage_next = Some(now + USAGE_REFRESH);
            self.begin_usage(ctx);
        } else if self.usage_read.take_ask_again() {
            self.ask_usage_again(ctx);
        }
    }

    /// The analysis of the range while the Analysis view is drawn, kept as [`Self::keep_usage`]
    /// keeps the summary.
    fn keep_analysis(&mut self, ctx: &mut FeatureContext<'_>, now: Instant) {
        let settled = matches!(self.analysis_read.phase(), Phase::Ready | Phase::Failed(_));
        let stale = settled && self.analysis_next.is_some_and(|next| now >= next);
        if std::mem::take(&mut self.analysis_due) || stale {
            self.analysis_next = Some(now + USAGE_REFRESH);
            self.begin_analysis(ctx);
        } else if self.analysis_read.take_ask_again() {
            self.ask_analysis_again(ctx);
        }
    }

    fn analysis_refresh_in(&self, now: Instant) -> Option<Duration> {
        let settled = matches!(self.analysis_read.phase(), Phase::Ready | Phase::Failed(_));
        self.analysis_next
            .filter(|next| settled && *next > now)
            .map(|next| next - now)
    }

    fn begin_analysis(&mut self, ctx: &mut FeatureContext<'_>) {
        let request = GetUsageAnalysis {
            operation_id: self.analysis_read.begin("diagnostics-analysis"),
            range: self.range,
            filter: self.filter.clone(),
        };
        self.analysis_request = Some(request);
        self.ask_analysis_again(ctx);
    }

    fn ask_analysis_again(&mut self, ctx: &mut FeatureContext<'_>) {
        if let Some(request) = self.analysis_request.clone() {
            let tag = self.tag(Pending::Analysis {
                generation: self.analysis_read.generation(),
            });
            ctx.query(
                tag,
                Query::Diagnostics(DiagnosticsQuery::GetUsageAnalysis(request)),
            );
        }
    }

    /// How long until the settled usage is read again, so the screen wakes for it. A
    /// read that waits wakes the screen with its answer instead.
    fn usage_refresh_in(&self, now: Instant) -> Option<Duration> {
        let settled = matches!(self.usage_read.phase(), Phase::Ready | Phase::Failed(_));
        self.usage_next
            .filter(|next| settled && *next > now)
            .map(|next| next - now)
    }

    /// The cost of `thread`, once the core answered for it.
    pub fn thread_usage(&self, thread: &workbench_protocol::ids::ThreadId) -> Option<&ThreadUsage> {
        self.thread_usage.usage(thread)
    }

    /// The wall time of `thread`, once the core answered for it.
    pub(crate) fn thread_wall(&self, thread: &ThreadId) -> Option<WallSample> {
        self.thread_usage.wall(thread)
    }

    /// The wall time of `run` as the card of `thread` shows it.
    pub(super) fn run_wall(&self, thread: &ThreadId, run: &RunId) -> Option<WallSample> {
        self.run_usage.wall(thread, run)
    }

    /// The moment a wall time is shown at.
    pub(crate) fn now(&self) -> Instant {
        self.clock.now()
    }

    /// Moves the clock a wall time is advanced by, for a test.
    #[cfg(test)]
    pub(crate) fn set_clock(&mut self, clock: Clock) {
        self.clock = clock;
    }

    pub(super) fn observe_root(&mut self, thread: Option<&ThreadId>, root: Option<&RunId>) {
        self.thread_usage.observe_root(thread, root);
    }

    pub(super) fn run_usage(&self, thread: &ThreadId, run: &RunId) -> Option<&RunUsage> {
        self.run_usage.usage(thread, run)
    }

    /// Called after the dock has drawn and maintained its features, so the
    /// thread usage can be sent before we fill any run slots.
    pub(super) fn keep_card_usage(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        visible: BTreeSet<RunId>,
        now: Instant,
    ) -> Option<Duration> {
        self.run_usage.follow(ctx.selection().thread.as_ref());
        if ctx.reads_held() {
            return None;
        }
        let mut requests = self.run_usage.recover();
        requests.extend(self.run_usage.start_visible(visible, now));
        for request in requests {
            let tag = self.tag(Pending::Run(request.clone()));
            ctx.query(
                tag,
                Query::Diagnostics(DiagnosticsQuery::GetRunUsage(request)),
            );
        }
        self.run_usage.wake_in(now)
    }

    /// How long until a notice about the selected thread may be asked, so the screen
    /// wakes for it.
    pub fn thread_usage_wake_in(&self, now: Instant) -> Option<Duration> {
        self.thread_usage.wake_in(now)
    }

    /// Lets a test that drives a real core read the thread again without waiting out the
    /// gap between two reads.
    #[doc(hidden)]
    pub fn set_thread_reask_gap(&mut self, gap: Duration) {
        self.thread_usage.set_gap(gap);
    }

    fn keep_thread_usage(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        visibility: Visibility,
        now: Instant,
    ) {
        let active = visibility.available && !visibility.minimized;
        let selected = ctx.selection().thread.clone();
        if let Some(request) = self
            .thread_usage
            .due(selected.as_ref(), ctx.cache(), now, active)
        {
            let tag = self.tag(Pending::Thread {
                generation: self.thread_usage.generation(),
            });
            ctx.query(
                tag,
                Query::Diagnostics(DiagnosticsQuery::GetThreadUsage(request)),
            );
        }
    }

    /// The live usage while its view is drawn: asked when due (the first time, after a
    /// notice, never sooner than [`LIVE_REASK_GAP`] after the last ask), asked again once
    /// the operation settled, and read anew every [`LIVE_REFRESH`].
    fn keep_live(&mut self, ctx: &mut FeatureContext<'_>, now: Instant) {
        if *self.live_read.phase() == Phase::Waiting {
            if self.live_read.take_ask_again()
                && let Some(request) = self.live_request.clone()
            {
                self.send_live(ctx, request);
            }
            return;
        }
        let refresh = self.live_next.is_some_and(|next| now >= next);
        let gap_over = self
            .live_asked
            .is_none_or(|asked| now >= asked + LIVE_REASK_GAP);
        if refresh || (self.live_due && gap_over) {
            self.live_due = false;
            self.live_asked = Some(now);
            self.live_next = Some(now + LIVE_REFRESH);
            let request = GetLiveUsage {
                operation_id: self.live_read.begin("diagnostics-live"),
                range: self.range,
                filter: self.filter.clone(),
            };
            self.live_request = Some(request.clone());
            self.send_live(ctx, request);
        }
    }

    fn send_live(&mut self, ctx: &mut FeatureContext<'_>, request: GetLiveUsage) {
        let tag = self.tag(Pending::Live {
            generation: self.live_read.generation(),
        });
        ctx.query(
            tag,
            Query::Diagnostics(DiagnosticsQuery::GetLiveUsage(request)),
        );
    }

    /// How long until the settled live usage is read again, so the screen wakes for it.
    fn live_refresh_in(&self, now: Instant) -> Option<Duration> {
        if *self.live_read.phase() == Phase::Waiting {
            return None;
        }
        let mut wake = self
            .live_next
            .map(|next| next.saturating_duration_since(now));
        if self.live_due
            && let Some(asked) = self.live_asked
        {
            let gap = (asked + LIVE_REASK_GAP).saturating_duration_since(now);
            wake = Some(wake.map_or(gap, |wake| wake.min(gap)));
        }
        wake.filter(|wake| !wake.is_zero())
    }

    /// Whether a further page of the run's messages was asked and not yet answered.
    fn paging(&self) -> bool {
        let generation = self.context_read.generation();
        self.pending.values().any(|pending| {
            matches!(pending, Pending::Context { generation: asked, append: true } if *asked == generation)
        })
    }

    fn tag(&mut self, pending: Pending) -> u64 {
        self.next_tag += 1;
        self.pending.insert(self.next_tag, pending);
        self.next_tag
    }

    fn begin_usage(&mut self, ctx: &mut FeatureContext<'_>) {
        let operation_id = self.usage_read.begin("diagnostics-usage");
        let request = GetUsageSummary {
            operation_id,
            range: self.range,
            filter: self.filter.clone(),
        };
        let tag = self.tag(Pending::Usage {
            generation: self.usage_read.generation(),
        });
        ctx.query(
            tag,
            Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(request.clone())),
        );
        self.usage_request = Some(request);
    }

    /// The choices of the filter for the period, asked once when no view has read them: the
    /// view drawn is the Live view, which reads no summary. Nothing else asks for them.
    fn keep_choices(&mut self, ctx: &mut FeatureContext<'_>) {
        let request = self
            .choices
            .due(self.range)
            .or_else(|| self.choices.ask_again());
        if let Some(request) = request {
            let tag = self.tag(Pending::Choices {
                generation: self.choices.generation(),
            });
            ctx.query(
                tag,
                Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(request)),
            );
        }
    }

    fn ask_usage_again(&mut self, ctx: &mut FeatureContext<'_>) {
        if let Some(request) = self.usage_request.clone() {
            let tag = self.tag(Pending::Usage {
                generation: self.usage_read.generation(),
            });
            ctx.query(
                tag,
                Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(request)),
            );
        }
    }

    fn forget_context(&mut self) {
        self.measure.forget();
        self.trend.forget();
        self.scoped.forget();
        self.context_read.forget();
        self.context_request = None;
        self.context_missing = false;
        self.overview = None;
        self.messages.clear();
        self.bodies.reset();
        self.messages_window.reset();
        self.next_cursor = None;
        self.context_stale = false;
        self.context_reread = None;
    }

    fn begin_context(&mut self, ctx: &mut FeatureContext<'_>) {
        self.forget_context();
        let Some(run) = self.run.clone() else {
            return;
        };
        self.context_asked = Some(self.clock.now());
        self.ask_first_page(ctx, run.clone());
        let request = self.measure.begin(run);
        self.send_measure(ctx, request);
    }

    /// Asks for the first page of the run's saved context as it is now.
    fn ask_first_page(&mut self, ctx: &mut FeatureContext<'_>, run: RunId) {
        self.context_stale = false;
        self.context_revision = Self::revision_of(ctx, &run);
        let operation_id: OperationId = self.context_read.begin("diagnostics-context");
        let request = GetRunContext {
            operation_id,
            run: run.clone(),
            page: PageRequest::default(),
        };
        let tag = self.tag(Pending::Context {
            generation: self.context_read.generation(),
            append: false,
        });
        ctx.query(
            tag,
            Query::Diagnostics(DiagnosticsQuery::GetRunContext(request.clone())),
        );
        self.context_request = Some(request);
    }

    fn revision_of(ctx: &FeatureContext<'_>, run: &RunId) -> Option<Revision> {
        ctx.cache()
            .runs
            .get(run.as_str())
            .map(|summary| summary.revision)
    }

    /// Whether the person is looking through the messages: replacing the list would move them, or
    /// take the text they read away.
    fn reading_messages(&self) -> bool {
        !self.messages_window.at_top() || self.bodies.any_open()
    }

    /// Reads again what the run went past, in place: what is on screen stays until the answer
    /// comes. The size and the chart follow the run at once; the list of messages waits while the
    /// person looks through it. Never while a read of the view is on its way, and never sooner
    /// than [`LIVE_REASK_GAP`] after the last one, however many requests the run makes.
    fn follow_run(
        &mut self,
        egui_ctx: &egui::Context,
        ctx: &mut FeatureContext<'_>,
        scope: ContextScope,
    ) {
        let Some(run) = self.run.clone() else {
            return;
        };
        self.context_stale |= self.context_revision != Self::revision_of(ctx, &run);
        let scoped = self.scoped_condition(scope).is_some();
        let chart = if scoped { &self.scoped } else { &self.trend };
        let context = self.context_stale && !self.reading_messages();
        if !(context || chart.stale() || self.measure.stale()) {
            return;
        }
        let waiting = [
            self.context_read.phase(),
            self.measure.phase(),
            chart.phase(),
        ]
        .contains(&&Phase::Waiting);
        if waiting || self.context_reread.is_some() || self.paging() {
            return;
        }
        let now = self.clock.now();
        if let Some(asked) = self.context_asked
            && now < asked + LIVE_REASK_GAP
        {
            egui_ctx.request_repaint_after(asked + LIVE_REASK_GAP - now);
            return;
        }
        self.context_asked = Some(now);
        if self.measure.stale()
            && let Some(request) = self.measure.begin_again()
        {
            self.send_measure(ctx, request);
        }
        let chart = if scoped {
            &mut self.scoped
        } else {
            &mut self.trend
        };
        if chart.stale()
            && let Some(request) = chart.begin_again()
        {
            self.send_trend(ctx, request, scoped);
        }
        if context {
            self.context_reread = Some(ContextReread::default());
            self.ask_first_page(ctx, run);
        }
    }

    /// A page of the saved context. The pages of a context that is read again are held back until
    /// they reach as far as the person looked through the old ones, and then replace them.
    fn context_arrived(&mut self, context: RunContext, append: bool) {
        self.context_missing = false;
        let page = context.messages;
        let Some(mut reread) = self.context_reread.take() else {
            if append {
                self.messages.extend(page.items);
            } else {
                self.overview = Some(context.overview);
                self.messages = page.items;
            }
            self.next_cursor = page.next_cursor;
            return;
        };
        if append {
            reread.messages.extend(page.items);
        } else if reread.overview.is_none() {
            reread.overview = Some(context.overview);
            reread.messages = page.items;
        } else {
            // The first page once more, for an answer that crossed its operation's event.
            self.context_reread = Some(reread);
            return;
        }
        if self.reading_messages()
            && reread.messages.len() < self.messages.len()
            && page.next_cursor.is_some()
        {
            reread.next = page.next_cursor;
            self.context_reread = Some(reread);
            return;
        }
        self.bodies.follow(&self.messages, &reread.messages);
        self.overview = reread.overview;
        self.messages = reread.messages;
        self.next_cursor = page.next_cursor;
    }

    fn send_measure(&mut self, ctx: &mut FeatureContext<'_>, request: GetRunUsage) {
        let tag = self.tag(Pending::Measure {
            generation: self.measure.generation(),
        });
        ctx.query(
            tag,
            Query::Diagnostics(DiagnosticsQuery::GetRunUsage(request)),
        );
    }

    fn send_trend(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        request: GetUsageRequests,
        scoped: bool,
    ) {
        let generation = if scoped {
            self.scoped.generation()
        } else {
            self.trend.generation()
        };
        let tag = self.tag(Pending::Trend { generation, scoped });
        ctx.query(
            tag,
            Query::Diagnostics(DiagnosticsQuery::ListUsageRequests(request)),
        );
    }

    fn ask_context(&mut self, ctx: &mut FeatureContext<'_>, cursor: Option<PageCursor>) {
        if let Some(mut request) = self.context_request.clone() {
            let append = cursor.is_some();
            request.page = PageRequest {
                cursor,
                ..PageRequest::default()
            };
            let tag = self.tag(Pending::Context {
                generation: self.context_read.generation(),
                append,
            });
            ctx.query(
                tag,
                Query::Diagnostics(DiagnosticsQuery::GetRunContext(request)),
            );
        }
    }

    fn active_phase(&self) -> &Phase {
        match self.view {
            View::Context => self.context_read.phase(),
            View::Live => self.live_read.phase(),
            View::Requests => self.requests.phase(),
            View::Analysis => self.analysis_read.phase(),
            View::Overview => self.usage_read.phase(),
        }
    }

    /// No view has a refresh to press: each reads again by itself.
    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let waiting = *self.active_phase() == Phase::Waiting;
        ui.horizontal_wrapped(|ui| {
            ui.label(h3("Usage"));
            if self.view != View::Context {
                let before = self.range;
                egui::ComboBox::from_id_salt("usage-range")
                    .selected_text(range_label(self.range))
                    .show_ui(ui, |ui| {
                        for (range, label) in RANGES {
                            ui.selectable_value(&mut self.range, range, label);
                        }
                    })
                    .response
                    .accessible_name("Usage range");
                if self.range != before {
                    self.choices.range_changed(self.range);
                    self.counting_changed();
                }
                let days = match (self.view, &self.usage, &self.analysis) {
                    (View::Analysis, _, Some(data)) => {
                        Some((&data.analysis.from_day, &data.analysis.to_day))
                    }
                    (View::Overview, Some(data), _) => {
                        Some((&data.summary.from_day, &data.summary.to_day))
                    }
                    _ => None,
                };
                if let Some((from, to)) = days {
                    ui.label(muted(format!("{from} to {to}")));
                }
                ui.label(muted("Cost basis"));
                for basis in CostBasis::ALL {
                    if segment(ui, self.basis == basis, basis.label()) {
                        self.basis = basis;
                        if let Some(data) = &mut self.usage {
                            data.set_basis(basis);
                        }
                        if let Some(data) = &mut self.analysis {
                            data.set_basis(basis);
                        }
                    }
                }
            }
            if waiting {
                crate::theme::widgets::spinner(ui);
            }
        });
    }

    /// What the filter or the period does to the reads: every view that counts them asks
    /// again, and what was read under the old ones is not shown under the new ones, even if
    /// its answer is still on the way.
    fn counting_changed(&mut self) {
        self.usage_read.forget();
        self.usage_due = true;
        self.usage = None;
        self.analysis_read.forget();
        self.analysis_due = true;
        self.analysis = None;
        self.live_read.forget();
        self.live = None;
        self.live_due = true;
        self.live_asked = None;
        self.live_next = None;
        self.requests.counting_changed();
    }

    /// The `+ Filter` menu and chips, and the note of what a thread condition leaves out,
    /// under the view switch of the views a filter applies to.
    fn filter_bar(&mut self, ui: &mut egui::Ui, ctx: &FeatureContext<'_>) {
        let selected = ctx.selection().thread.clone();
        if filter::bar(
            ui,
            &mut self.filter,
            self.choices.facets(),
            ctx.cache(),
            selected.as_ref(),
        ) {
            self.counting_changed();
        }
        if let Some(text) = self.choices.failure().map(str::to_owned) {
            ui.horizontal(|ui| {
                ui.label(muted(format!("Filter choices could not be read: {text}")));
                if ui.small_button("Retry").clicked() {
                    self.choices.retry();
                }
            });
        }
        // The counts belong to the period of the summary, which the Live windows do not
        // follow, so only the Overview and the Analysis say how many requests were left out.
        let (rolled_up, older) = match (&self.usage, &self.analysis, self.view) {
            (Some(data), _, View::Overview) => (
                data.summary.rolled_up_requests_excluded,
                data.summary.older_requests_excluded,
            ),
            (_, Some(data), View::Analysis) => data.excluded(),
            _ => (0, 0),
        };
        if let Some(note) = filter::thread_note(&self.filter, rolled_up, older) {
            ui.label(muted(note));
        }
    }

    fn usage_body(&mut self, ui: &mut egui::Ui) {
        if let Phase::Failed(text) = self.usage_read.phase() {
            crate::theme::widgets::reason_label(ui, crate::theme::tokens::palette().ERROR_FG, text);
        }
        let Some(data) = &self.usage else {
            if *self.usage_read.phase() == Phase::Waiting {
                ui.label(muted("Loading usage…"));
            }
            return;
        };
        if data.summary.totals.requests == 0 {
            ui.label(muted(if self.filter.is_empty() {
                "No usage recorded for this period."
            } else {
                "No usage matches these filters."
            }));
            return;
        }
        ui.separator();
        usage::render_overview(ui, data);
    }

    /// The Analysis view: its Charts and its Table of the one answer of the core.
    fn analysis_body(&mut self, ui: &mut egui::Ui, ctx: &FeatureContext<'_>) {
        if let Phase::Failed(text) = self.analysis_read.phase() {
            crate::theme::widgets::reason_label(ui, crate::theme::tokens::palette().ERROR_FG, text);
            if ui.small_button("Retry").clicked() {
                self.analysis_due = true;
            }
        }
        let Some(data) = &self.analysis else {
            if *self.analysis_read.phase() == Phase::Waiting {
                ui.label(muted("Loading usage…"));
            }
            return;
        };
        if data.analysis.totals.requests == 0 {
            ui.label(muted(if self.filter.is_empty() {
                "No usage recorded for this period."
            } else {
                "No usage matches these filters."
            }));
            return;
        }
        ui.horizontal(|ui| {
            for page in Page::ALL {
                if segment(ui, self.analysis_page == page, page.label()) {
                    self.analysis_page = page;
                }
            }
        });
        ui.separator();
        let names = Names(ctx.cache());
        match self.analysis_page {
            Page::Charts => analysis::render_charts(ui, data, &mut self.distribution, &names),
            Page::Table => analysis::render_table(
                ui,
                data,
                TableControls {
                    dimension: &mut self.dimension,
                    show_models: &mut self.show_models,
                    sort: &mut self.sort,
                },
                &names,
            ),
        }
    }

    /// The Request events view: the first page of the retained requests when it is drawn,
    /// the next one when the end of the rows comes into view, and a row's thread opened on
    /// a click. Nothing is asked while another view is drawn.
    fn requests_view(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        let held = ctx.reads_held();
        if !held {
            self.keep_choices(ctx);
        }
        if let Some(ask) = (!held)
            .then(|| {
                self.requests
                    .next_ask(self.range, &self.filter, self.clock.now())
            })
            .flatten()
        {
            let tag = self.tag(Pending::Requests {
                generation: ask.generation,
            });
            ctx.query(
                tag,
                Query::Diagnostics(DiagnosticsQuery::ListUsageRequests(ask.request)),
            );
        }
        if let Some(wait) = self.requests.refresh_in(self.clock.now()) {
            ui.ctx().request_repaint_after(wait);
        }
        let outcome = self
            .requests
            .render(ui, ctx.cache(), self.basis, !self.filter.is_empty());
        if let Some((project, thread)) = outcome.open {
            ctx.navigate(Navigation::SelectThread { project, thread });
            self.open_conversation = true;
        }
        if let Some(run) = outcome.open_context {
            self.open_run_context(ctx, run);
        }
    }

    /// Open context of a request: the selection moves to the run's thread when it is another
    /// one, so that the Context view follows it (a run of another thread is dropped by the
    /// selection), and the Context tab shows the run.
    fn open_run_context(&mut self, ctx: &mut FeatureContext<'_>, run: RunId) {
        let cache = ctx.cache();
        let Some(summary) = cache.runs.get(run.as_str()) else {
            return;
        };
        let thread = summary.thread.clone();
        let project = cache
            .threads
            .get(thread.as_str())
            .map(|thread| thread.project.clone());
        if ctx.selection().thread.as_ref() != Some(&thread)
            && let Some(project) = project
        {
            ctx.navigate(Navigation::SelectThread { project, thread });
        }
        self.open_context(ctx.cache(), ContextTarget::Run(run));
        self.open_context = true;
    }

    /// Whether a thread link of the request log was followed since the last call: the
    /// selection has moved to that thread and its conversation is to be shown.
    pub fn take_open_conversation(&mut self) -> bool {
        std::mem::take(&mut self.open_conversation)
    }

    /// Whether Open context of a request was pressed since the last call: the Context tab is
    /// to be brought to the front on that run.
    pub fn take_open_context(&mut self) -> bool {
        std::mem::take(&mut self.open_context)
    }

    /// The Context view shows `target`: a run is read (the thread's latest one, a root or one it
    /// started, whatever the picker showed before), and a thread without a run shows none. Reading
    /// it creates no run and asks nothing of a model.
    pub fn open_context(&mut self, cache: &Cache, target: ContextTarget) {
        let run = match target {
            ContextTarget::Preview => {
                self.context_mode = context_preview::Mode::Preview;
                return;
            }
            ContextTarget::LatestOf(thread) => context::latest_run(cache, &thread),
            ContextTarget::Run(run) => Some(run),
        };
        self.context_mode = context_preview::Mode::Run;
        // The run is the one in hand: the tab is only to be shown, and what was read of it, a
        // page of its messages the reader is on included, stays.
        if run.is_some() && run == self.run {
            return;
        }
        self.forget_context();
        self.context_due = run.is_some();
        self.run = run;
    }

    /// The Context tab's body: the view of the run that the Usage tab's Context view draws, from
    /// the same state, so that showing both asks the core once.
    pub(super) fn render_context_tab(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        let waiting = self.context_mode == context_preview::Mode::Run
            && *self.context_read.phase() == Phase::Waiting;
        ui.horizontal_wrapped(|ui| {
            ui.label(h3("Context"));
            for mode in context_preview::Mode::ALL {
                if segment(ui, self.context_mode == mode, mode.label()) {
                    self.context_mode = mode;
                }
            }
            if waiting {
                crate::theme::widgets::spinner(ui);
            }
        });
        if self.context_mode == context_preview::Mode::Run {
            self.context_view(ui, ctx, ContextScope::Detached);
        } else {
            self.preview_view(ui, ctx);
        }
    }

    /// The Preview and Compare roles of the Context tab. They ask the core only while they are
    /// drawn, and make no run and no model request: the core composes what it would send and
    /// describes it.
    fn preview_view(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        self.preview.observe(ui.ctx());
        let selection = ctx.selection();
        let scope = context_preview::Scope {
            project: selection.project.clone(),
            thread: selection.thread.clone(),
        };
        if !ctx.reads_held() {
            for ask in self.preview.keep(self.context_mode, &scope) {
                let tag = self.tag(Pending::Preview(ask.kind));
                ctx.query(tag, ask.query);
            }
        }
        self.preview.render(ui, self.context_mode, &scope);
    }

    fn live_body(&mut self, ui: &mut egui::Ui) {
        if let Phase::Failed(text) = self.live_read.phase() {
            crate::theme::widgets::reason_label(ui, crate::theme::tokens::palette().ERROR_FG, text);
        }
        let Some(live) = &self.live else {
            if *self.live_read.phase() == Phase::Waiting {
                ui.label(muted("Loading usage…"));
            }
            return;
        };
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt("usage-live")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                live::render(
                    ui,
                    live,
                    &mut self.live_window,
                    self.quotas.profiles(),
                    live::Counting {
                        basis: self.basis,
                        filtered: !self.filter.is_empty(),
                        range: self.live_range,
                    },
                );
            });
    }

    fn context_view(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        scope: ContextScope,
    ) {
        let Some(thread) = ctx.selection().thread.clone() else {
            ui.label(muted(context::NO_THREAD));
            return;
        };
        let choices = context::run_choices(ctx.cache(), &thread);
        if choices.is_empty() {
            ui.label(context::NO_RUNS);
            return;
        }
        if self.run.is_none() {
            self.run = context::latest_run(ctx.cache(), &thread);
            self.context_due = true;
        }
        if let Some(run) = context::run_picker(ui, &choices, self.run.as_ref()) {
            self.run = Some(run);
            self.context_due = true;
        }
        let selected = ctx.selection();
        if let (Some(project), Some(run)) = (&selected.project, &self.run)
            && project.as_str() != workbench_protocol::conversation::SETUP_PROJECT_ID
            && ui
                .add_enabled(
                    ctx.connected(),
                    egui::Button::new("Choose a failure for setup support…"),
                )
                .clicked()
        {
            ctx.settings(super::settings::SettingsIntent::ChooseSetupFailure(
                workbench_protocol::namespaces::diagnostics::SetupFailureScope {
                    project: project.clone(),
                    thread,
                    run: run.clone(),
                },
            ));
        }
        ui.separator();
        // What this view reads by itself (the run just picked or opened, an operation that
        // settled, the chart) waits for the replacement.
        let held = ctx.reads_held();
        let mut first_page = false;
        if matches!(self.context_read.phase(), Phase::Failed(_)) {
            self.context_reread = None;
        }
        if !held && std::mem::take(&mut self.context_due) {
            first_page = true;
            self.begin_context(ctx);
        } else if !held && self.context_read.take_ask_again() {
            first_page = true;
            self.ask_context(ctx, None);
        }
        if !held && let Some(request) = self.trend.ask_again() {
            self.send_trend(ctx, request, false);
        }
        if let Some((run, range, filter)) = self.trend.take_retry() {
            let request = self.trend.begin(run, range, filter);
            self.send_trend(ctx, request, false);
        }
        if !held && let Some(request) = self.scoped.ask_again() {
            self.send_trend(ctx, request, true);
        }
        if let Some((run, range, filter)) = self.scoped.take_retry() {
            let request = self.scoped.begin(run, range, filter);
            self.send_trend(ctx, request, true);
        }
        if !held && let Some(request) = self.measure.ask_again() {
            self.send_measure(ctx, request);
        }
        if let Some(run) = self.measure.take_retry() {
            let request = self.measure.begin(run);
            self.send_measure(ctx, request);
        }
        if !held {
            self.keep_chart(ctx, scope);
            if self.bodies.take_changed() && self.context_reread.is_none() {
                self.context_asked = Some(self.clock.now());
                self.context_reread = Some(ContextReread::default());
                if let Some(run) = self.run.clone() {
                    first_page = true;
                    self.ask_first_page(ctx, run);
                }
            }
            self.follow_run(ui.ctx(), ctx, scope);
            if let Some(cursor) = self
                .context_reread
                .as_mut()
                .and_then(|reread| reread.next.take())
            {
                self.ask_context(ctx, Some(cursor));
            }
        }
        self.keep_bodies(ctx);
        // A page past the ones read is asked for with the cursor that is current, and not in
        // the frame that reads the context again from its first page.
        if !held
            && std::mem::take(&mut self.more_requested)
            && !first_page
            && !self.paging()
            && let Some(cursor) = self.next_cursor.clone()
        {
            self.ask_context(ctx, Some(cursor));
        }
        let note = self
            .scoped_condition(scope)
            .map(|_| self.scope_note(ctx.cache()));
        self.context_body(ui, note.as_deref());
    }

    /// Sends the asks of the opened messages: a message just opened or retried, and one whose
    /// operation settled. Only for the list that is in hand, never one that was dropped.
    fn keep_bodies(&mut self, ctx: &mut FeatureContext<'_>) {
        let (Some(run), Some(overview)) = (self.run.clone(), self.overview.as_ref()) else {
            return;
        };
        let snapshot_ref = overview.snapshot_ref.clone();
        let epoch = self.bodies.epoch();
        for ask in self.bodies.due(&run, &snapshot_ref) {
            let tag = self.tag(Pending::Body {
                epoch,
                index: ask.index,
                generation: ask.generation,
            });
            ctx.query(
                tag,
                Query::Diagnostics(DiagnosticsQuery::GetContextMessage(ask.request)),
            );
        }
    }

    /// The period and filter the Usage tab's Context view draws its chart under: the tab's own,
    /// when they narrow anything; the standalone Context tab draws under none.
    fn scoped_condition(&self, scope: ContextScope) -> Option<(UsageRange, UsageFilter)> {
        (scope == ContextScope::Dashboard
            && (self.range != UsageRange::AllTime || !self.filter.is_empty()))
        .then(|| (self.range, self.filter.clone()))
    }

    /// Reads the run's newest requests for the chart when the read in hand is not for exactly
    /// the conditions it is drawn under: the Usage tab's period and filters when they narrow
    /// anything, else the run's own requests, which the Usage tab and the Context tab share.
    fn keep_chart(&mut self, ctx: &mut FeatureContext<'_>, scope: ContextScope) {
        let Some(run) = self.run.clone() else {
            return;
        };
        match self.scoped_condition(scope) {
            Some((range, filter)) => {
                if !self.scoped.is_for(&run, range, &filter) {
                    let request = self.scoped.begin(run, range, filter);
                    self.send_trend(ctx, request, true);
                }
            }
            None => {
                let filter = UsageFilter::default();
                if !self.trend.is_for(&run, UsageRange::AllTime, &filter) {
                    let request = self.trend.begin(run, UsageRange::AllTime, filter);
                    self.send_trend(ctx, request, false);
                }
            }
        }
    }

    /// What narrows the chart, in words: the period and one part per filter.
    fn scope_note(&self, cache: &Cache) -> String {
        let mut parts = vec![range_label(self.range).to_owned()];
        parts.extend(
            filter::Kind::ALL
                .into_iter()
                .filter_map(|kind| filter::chip_text(&self.filter, kind, cache)),
        );
        parts.join(" · ")
    }

    fn context_body(&mut self, ui: &mut egui::Ui, scope_note: Option<&str>) {
        let mut retry_context = false;
        if self.context_missing {
            ui.label(context::NO_CHECKPOINT);
        }
        match self.context_read.phase() {
            // Only the run's own saved context failed: its usage and its requests are read
            // apart, so a failure of one is not the other's.
            Phase::Failed(text) if !self.context_missing => {
                crate::theme::widgets::reason_label(
                    ui,
                    crate::theme::tokens::palette().ERROR_FG,
                    text,
                );
                retry_context = ui.button("Retry").clicked();
            }
            Phase::Waiting if self.overview.is_none() => {
                crate::theme::widgets::spinner(ui);
            }
            _ => {}
        }
        self.context_due |= retry_context;
        if let Some(overview) = &self.overview {
            context::summary(ui, overview);
        }
        // The card and the bar read what the core measured of the run whatever the Usage tab
        // narrows; only the chart follows the tab's period and filters.
        let sizes = context::Sizes {
            measured: self.measure.measured(),
            measure: self.measure.phase(),
            overview: self.overview.as_ref(),
        };
        context::size_panel(ui, &sizes);
        let retry_measure = matches!(self.measure.phase(), Phase::Failed(_))
            && ui.button("Retry the size").clicked();
        let scoped = scope_note.is_some();
        let chart_source = if scoped { &self.scoped } else { &self.trend };
        let chart = chart_source.summary();
        let retry = context::trend_section(ui, &chart, chart_source.phase(), &sizes, scope_note);
        if retry_measure {
            self.measure.retry();
        }
        if retry {
            if scoped {
                self.scoped.retry();
            } else {
                self.trend.retry();
            }
        }
        let Some(overview) = &self.overview else {
            return;
        };
        context::saved_history(ui, overview, &self.messages);
        if self.context_stale && self.reading_messages() {
            ui.label(muted(context::HELD_BACK));
        }
        if self.bodies.filter_bar(ui) {
            self.messages_window.reset();
        }
        let filter = self.bodies.filter;
        let pitch = row_pitch(ui, 1);
        let listed = self
            .messages
            .iter()
            .filter(|message| filter.keeps(message))
            .count();
        let rereading = self.context_reread.is_some();
        let ready = self.context_read.phase() == &Phase::Ready && !rereading;
        if filter != context_body::RoleFilter::All {
            let more = if self.next_cursor.is_some() {
                "; more follow in the saved context"
            } else {
                ""
            };
            ui.label(muted(format!(
                "{listed} {} {} among the {} read so far{more}",
                filter.label().to_lowercase(),
                if listed == 1 { "message" } else { "messages" },
                self.messages
                    .iter()
                    .filter(|message| message.listed)
                    .count(),
            )));
            if listed == 0 && ready && self.next_cursor.is_none() {
                ui.label(muted(format!(
                    "No {} message in this run's saved context.",
                    filter.label().to_lowercase()
                )));
            }
        }
        let shown = self.messages_window.visible(listed, pitch);
        let tail = Tail {
            unshown: shown < listed,
            more: self.next_cursor.is_some() && ready,
            reading: self.paging() || self.more_requested,
            finished: (ready || (rereading && self.next_cursor.is_none())) && listed > 0,
            ..Tail::default()
        };
        let messages = &self.messages;
        let bodies = &mut self.bodies;
        let mut action = TailAction::None;
        let mut toggled = None;
        // A body that is open needs room to be read: the pane scrolls to reach the list.
        let mut height = list_height(ui, &["diagnostics-tools"]);
        if bodies.any_open() {
            height = height.max(context_body::OPEN_LIST_HEIGHT);
        }
        list_of_height(
            ui,
            "diagnostics-messages",
            height,
            Some(&mut self.messages_window),
            |ui| {
                let width = ui.available_width();
                for message in messages
                    .iter()
                    .filter(|message| filter.keeps(message))
                    .take(shown)
                {
                    let open = bodies.is_open(message.index);
                    if context_body::message_row(ui, &context::message_label(message), open) {
                        toggled = Some(message.index);
                    }
                    if open {
                        bodies.show(ui, message, width);
                    }
                }
                action = list_tail(ui, &tail);
            },
        );
        if let Some(index) = toggled {
            self.bodies.toggle(index);
        }
        match action {
            TailAction::Reveal => self.messages_window.reveal(pitch),
            TailAction::Next => self.more_requested = true,
            TailAction::Retry | TailAction::None => {}
        }
        following(ui, "diagnostics-tools", |ui| {
            ui.add_space(6.0);
            context::tools(ui, overview);
        });
    }
}

impl Feature for DiagnosticsFeature {
    fn id(&self) -> FeatureId {
        FeatureId::Diagnostics
    }

    fn title(&self) -> &'static str {
        "Usage"
    }

    fn availability(&self) -> Availability {
        Availability::Implemented {
            required: &[Capability::Queries],
        }
    }

    fn as_diagnostics(&self) -> Option<&DiagnosticsFeature> {
        Some(self)
    }

    fn as_diagnostics_mut(&mut self) -> Option<&mut DiagnosticsFeature> {
        Some(self)
    }

    fn hide_chrome_reads(&mut self, hidden: bool) {
        self.today_hidden = hidden;
        self.quotas.hide_chrome_reads(hidden);
    }

    fn maintain(&mut self, ctx: &mut FeatureContext<'_>, visibility: Visibility) {
        // While the cut is replaced the reads that keep the numbers fresh are not made: what
        // makes them due stays, and the install makes every one due again.
        if ctx.reads_held() {
            return;
        }
        let now = Instant::now();
        if !self.today_hidden {
            self.keep_today(ctx, visibility, now);
        }
        self.keep_thread_usage(ctx, visibility, now);
        self.quotas
            .maintain(ctx, visibility, &mut self.next_tag, &mut self.pending);
    }

    fn selection_changed(&mut self, ctx: &mut FeatureContext<'_>) {
        let thread = ctx.selection().thread.as_ref();
        self.thread_usage.follow(thread);
        self.run_usage.follow(thread);
        let kept = self.run.as_ref().is_some_and(|run| {
            ctx.cache()
                .runs
                .get(run.as_str())
                .is_some_and(|summary| Some(&summary.thread) == thread)
        });
        if !kept {
            self.run = None;
            self.context_due = false;
            self.forget_context();
        }
    }

    fn reset(&mut self) {
        self.quotas = quota::Quotas::default();
        self.system_stats = None;
        self.pending.clear();
        self.today_read.forget();
        self.today = None;
        self.today_next = None;
        self.usage_read.forget();
        self.usage = None;
        self.choices.reset();
        self.usage_due = true;
        self.usage_next = None;
        self.analysis_read.forget();
        self.analysis = None;
        self.analysis_due = true;
        self.analysis_next = None;
        self.thread_usage.forget();
        self.run_usage = run_usage::RunUsageState::default();
        self.live_read.forget();
        self.live = None;
        self.live_due = true;
        self.live_asked = None;
        self.live_next = None;
        self.requests.reset();
        self.preview.reset();
        self.forget_context();
        self.context_due = self.run.is_some();
    }

    /// The settings too: a context preview is composed from them.
    fn listens_to(&self, namespace: &str) -> bool {
        matches!(namespace, "diagnostics" | "settings")
    }

    fn event(&mut self, event: &UiEvent) {
        self.quotas.event(event);
        if let UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged { .. }) = event {
            self.preview.inputs_changed();
        }
        let UiEvent::Diagnostics(event) = event else {
            return;
        };
        match event {
            DiagnosticsEvent::DiagnosticsOperationChanged { view } => {
                self.usage_read.event(view);
                self.analysis_read.event(view);
                self.context_read.event(view);
                self.bodies.event(view);
                self.preview.event(view);
                self.today_read.event(view);
                self.thread_usage.read().event(view);
                self.run_usage.event(view);
                self.live_read.event(view);
                self.requests.event(view);
                self.measure.event(view);
                self.trend.event(view);
                self.scoped.event(view);
                self.choices.read().event(view);
            }
            DiagnosticsEvent::UsageChanged { change } => {
                // The live usage changes with every request; the selected thread's only
                // when the notice names it, which needs the cache and is decided when asking.
                self.live_due = true;
                self.context_stale |= self
                    .run
                    .as_ref()
                    .is_some_and(|run| change.all_runs || change.runs.contains(run));
                self.requests.notice();
                self.measure.notice(change);
                self.trend.notice(change);
                self.scoped.notice(change);
                self.thread_usage.notice(change);
                self.run_usage.notice(change);
            }
            DiagnosticsEvent::ProviderQuotasChanged {} => self.live_due = true,
            DiagnosticsEvent::SystemStatsChanged { stats } => self.system_stats = Some(*stats),
        }
    }

    fn disconnected(&mut self) {
        self.system_stats = None;
    }

    fn reply(&mut self, tag: u64, reply: FeatureReply) {
        let Some(pending) = self.pending.remove(&tag) else {
            return;
        };
        if matches!(pending, Pending::Quota) {
            self.quotas.reply(reply);
            return;
        }
        let FeatureReply::Query(result) = reply else {
            return;
        };
        let pending = match pending {
            Pending::Preview(kind) => {
                self.preview.answer(&kind, result);
                return;
            }
            other => other,
        };
        let reply = match result {
            Ok(QueryReply::Diagnostics(reply)) => reply,
            Ok(_) => return,
            Err(error) => {
                match pending {
                    Pending::Quota => {}
                    Pending::Usage { generation } => {
                        self.usage_read.fail(generation, error.message);
                    }
                    Pending::Analysis { generation } => {
                        self.analysis_read.fail(generation, error.message);
                    }
                    Pending::Today { generation } => {
                        self.today_read.fail(generation, error.message);
                    }
                    Pending::Thread { generation } => {
                        self.thread_usage.reject(
                            generation,
                            error.code.unwrap_or(ErrorCode::Busy),
                            error.message,
                        );
                    }
                    Pending::Run(request) => {
                        self.run_usage.reply(
                            &request,
                            Err(error.code.unwrap_or(ErrorCode::Busy)),
                            self.clock.now(),
                        );
                    }
                    Pending::Live { generation } => {
                        self.live_read.fail(generation, error.message);
                    }
                    Pending::Choices { generation } => {
                        self.choices.refused(generation, error.message);
                    }
                    Pending::Requests { generation } => {
                        self.requests.refused(generation, error.code, error.message);
                    }
                    Pending::Context { generation, .. } => {
                        self.context_read.fail(generation, error.message);
                    }
                    Pending::Body {
                        epoch,
                        index,
                        generation,
                    } => {
                        self.bodies.refused(epoch, index, generation, error.message);
                    }
                    Pending::Measure { generation } => {
                        self.measure.fail(generation, error.message);
                    }
                    Pending::Preview(_) => {}
                    Pending::Trend { generation, scoped } => {
                        if scoped {
                            self.scoped.fail(generation, error.message);
                        } else {
                            self.trend.fail(generation, error.message);
                        }
                    }
                }
                return;
            }
        };
        match (pending, reply) {
            (Pending::Usage { generation }, DiagnosticsReply::Usage(outcome)) => {
                if let Some(summary) =
                    self.usage_read
                        .accept(generation, &outcome.operation, outcome.data)
                {
                    self.choices
                        .adopt(summary.range, &summary.to_day, &summary.facets);
                    self.usage = Some(UsageData::new(summary, self.basis));
                }
            }
            (Pending::Analysis { generation }, DiagnosticsReply::UsageAnalysis(outcome)) => {
                if let Some(analysis) =
                    self.analysis_read
                        .accept(generation, &outcome.operation, outcome.data)
                {
                    self.choices.observe_day(&analysis.to_day);
                    self.analysis = Some(AnalysisData::new(analysis, self.basis));
                }
            }
            (Pending::Measure { generation }, DiagnosticsReply::RunUsage(outcome)) => {
                self.measure
                    .adopt(generation, &outcome.operation, outcome.data);
            }
            (Pending::Trend { generation, scoped }, DiagnosticsReply::UsageRequests(outcome)) => {
                let trend = if scoped {
                    &mut self.scoped
                } else {
                    &mut self.trend
                };
                trend.adopt(generation, &outcome.operation, outcome.data);
            }
            (Pending::Requests { generation }, DiagnosticsReply::UsageRequests(outcome)) => {
                self.requests
                    .adopt(generation, &outcome.operation, outcome.data);
            }
            (Pending::Choices { generation }, DiagnosticsReply::Usage(outcome)) => {
                let summary = outcome
                    .data
                    .map(|summary| (summary.range, summary.to_day, summary.facets));
                self.choices
                    .answered(generation, &outcome.operation, summary);
            }
            (Pending::Today { generation }, DiagnosticsReply::Usage(outcome)) => {
                if let Some(summary) =
                    self.today_read
                        .accept(generation, &outcome.operation, outcome.data)
                {
                    self.today = Some(summary.totals);
                }
            }
            (Pending::Thread { generation }, DiagnosticsReply::ThreadUsage(outcome)) => {
                let received_at = self.clock.now();
                self.thread_usage.reply(generation, *outcome, received_at);
            }
            (Pending::Run(request), DiagnosticsReply::RunUsage(outcome)) => {
                let received_at = self.clock.now();
                self.run_usage.reply(&request, Ok(*outcome), received_at);
            }
            (Pending::Live { generation }, DiagnosticsReply::LiveUsage(outcome)) => {
                if let Some(live) =
                    self.live_read
                        .accept(generation, &outcome.operation, outcome.data)
                {
                    self.choices.observe_day(&live.local_day);
                    self.live_range = self
                        .live_request
                        .as_ref()
                        .map_or(self.range, |request| request.range);
                    self.live = Some(live);
                }
            }
            (Pending::Context { generation, append }, DiagnosticsReply::Context(outcome)) => {
                let not_found = matches!(
                    outcome.operation.state,
                    OperationState::Failed {
                        code: ErrorCode::NotFound
                    }
                );
                if let Some(context) =
                    self.context_read
                        .accept(generation, &outcome.operation, outcome.data)
                {
                    self.context_arrived(context, append);
                } else if not_found
                    && generation == self.context_read.generation()
                    && matches!(self.context_read.phase(), Phase::Failed(_))
                {
                    self.context_missing = true;
                } else if append
                    && outcome.operation.state == OperationState::Pending
                    && generation == self.context_read.generation()
                    && *self.context_read.phase() == Phase::Ready
                {
                    // The core evicted the settled operation the pages came from and began
                    // it anew, so its settling is never awaited here: read the run afresh.
                    self.context_due = true;
                }
            }
            (
                Pending::Body {
                    epoch,
                    index,
                    generation,
                },
                DiagnosticsReply::ContextMessage(outcome),
            ) => {
                self.bodies
                    .answer(epoch, index, generation, &outcome.operation, outcome.data);
            }
            _ => {}
        }
    }

    fn render(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        self.toolbar(ui);
        ui.horizontal(|ui| {
            for view in View::ALL {
                if segment(ui, self.view == view, view.label()) {
                    self.view = view;
                }
            }
        });
        if self.view == View::Context {
            if !self.filter.is_empty() {
                ui.label(muted(filter::CONTEXT_NOTE));
            }
            self.context_view(ui, ctx, ContextScope::Dashboard);
            return;
        }
        self.filter_bar(ui, ctx);
        if self.view == View::Requests {
            self.requests_view(ui, ctx);
            return;
        }
        if self.view == View::Live {
            let now = Instant::now();
            if !ctx.reads_held() {
                self.keep_choices(ctx);
                self.keep_live(ctx, now);
            }
            if let Some(wait) = self.live_refresh_in(now) {
                ui.ctx().request_repaint_after(wait);
            }
            self.live_body(ui);
            return;
        }
        let now = Instant::now();
        if self.view == View::Analysis {
            if !ctx.reads_held() {
                self.keep_choices(ctx);
                self.keep_analysis(ctx, now);
            }
            if let Some(wait) = self.analysis_refresh_in(now) {
                ui.ctx().request_repaint_after(wait);
            }
            self.analysis_body(ui, ctx);
            return;
        }
        if !ctx.reads_held() {
            self.keep_usage(ctx, now);
        }
        if let Some(wait) = self.usage_refresh_in(now) {
            ui.ctx().request_repaint_after(wait);
        }
        self.usage_body(ui);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod live_tests;
