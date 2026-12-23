use std::time::Duration;
use web_time::Instant;

use workbench_protocol::{
    namespaces::{
        diagnostics::{RequestTiming, UsageValue},
        execution::{CacheMissComponentView, CacheMissNoticeView, CacheMissReasonView},
    },
    views::RunContextUsage,
};

/// The small mark beside the cache rate when a request changed an input no known boundary
/// (compaction, role switch, restart) explains, or lost reuse with the input unchanged.
/// Wording is fixed here from the typed notice; the core sends no prose.
pub(crate) fn cache_notice(notice: &CacheMissNoticeView) -> (String, String) {
    let parts: Vec<&str> = notice
        .components
        .iter()
        .map(|component| match component {
            CacheMissComponentView::System => "system prompt",
            CacheMissComponentView::Tools => "tools",
            CacheMissComponentView::History => "history",
            CacheMissComponentView::ModelSettings => "model or settings",
            CacheMissComponentView::AffinityKey => "cache key",
        })
        .collect();
    match notice.reason {
        CacheMissReasonView::UnexplainedInputChange => (
            "cache changed".into(),
            format!(
                "The latest request changed its {} without a known reason (compaction, model switch, restart), so the prompt cache may have restarted.",
                if parts.is_empty() {
                    "input".to_owned()
                } else {
                    parts.join(", ")
                },
            ),
        ),
        CacheMissReasonView::ReuseDropWithoutInputChange => (
            "cache dropped".into(),
            "The latest request reused much less of the prompt cache than the one before it, although its input did not change.".into(),
        ),
    }
}

pub(crate) const CACHE_HINT: &str =
    "Cache hit rate of the latest request: its cached input tokens / all its input tokens.";
pub(crate) const EFFECTIVE_TPS_HINT: &str = "Effective: output tokens ÷ total request time";
pub(crate) const GENERATION_TPS_HINT: &str = "Generation: output speed after first token";
pub(crate) const TTFT_HINT: &str = "TTFT: time to the first observed reasoning, text or tool-call output (unlike the usage analysis' TTFT, which counts only visible output). Average: mean of the requests that observed one.";

/// The cache hit rate of the latest request, `cache 80.0%`: `cache —` when no request
/// reported its tokens, `cache 0%` when it hit nothing.
pub(crate) fn cache_text(latest: &RequestTiming) -> String {
    match (latest.input_tokens, latest.cache_read_tokens) {
        (Some(input), Some(cached)) if input > 0 => cache_percent(cached, input),
        _ => "cache —".into(),
    }
}

/// What the cache hover says: the latest request's rate, and the cached and all input tokens
/// the retained usage ledger holds for the scope, as exact counts such as `1,200,000 / 1,500,000`.
pub(crate) fn cache_hint(cumulative: Option<&UsageValue>) -> String {
    let totals = cumulative
        .map(|value| &value.totals)
        .filter(|totals| totals.input_tokens > 0);
    match totals {
        Some(totals) => format!(
            "{CACHE_HINT}\nCumulative cached / all input tokens: {} / {}",
            grouped(totals.cache_read_tokens),
            grouped(totals.input_tokens),
        ),
        None => format!("{CACHE_HINT}\nCumulative cached / all input tokens: —"),
    }
}

/// A count with thousands separators, so the hover says the exact number of tokens.
fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn cache_percent(cached: u64, input: u64) -> String {
    if cached == 0 {
        return "cache 0%".into();
    }
    let input = u128::from(input);
    let tenths = (u128::from(cached) * 1_000 + input / 2) / input;
    format!("cache {}.{}%", tenths / 10, tenths % 10)
}

/// The numeric part of a rate, `33.3` or `—`, so a label can name the metric in front of it.
pub(crate) fn rate_value(tenths: Option<u64>) -> String {
    tenths.map_or_else(|| "—".into(), |n| format!("{}.{}", n / 10, n % 10))
}

/// An estimated rate's numeric part, marked with `~`; a missing one stays a bare dash.
pub(crate) fn generation_rate_value(tenths: Option<u64>) -> String {
    tenths.map_or_else(|| "—".into(), |n| format!("~{}.{}", n / 10, n % 10))
}

/// One display value: prefer Generation; use unmarked Effective only as fallback.
pub(crate) fn tps_value(generation: Option<u64>, effective: Option<u64>) -> Option<String> {
    if generation.is_some() {
        Some(generation_rate_value(generation))
    } else if effective.is_some() {
        Some(rate_value(effective))
    } else {
        None
    }
}

pub(crate) fn tps_tooltip(generation: &str, effective: &str) -> String {
    format!("{GENERATION_TPS_HINT}\n{generation}\n{EFFECTIVE_TPS_HINT}\n{effective}")
}

pub(crate) fn ttft_text(ms: Option<u64>) -> String {
    match ms {
        None => "—".into(),
        Some(ms) if ms < 1_000 => format!("{ms}ms"),
        Some(ms) => {
            let tenths = (u128::from(ms) + 50) / 100;
            format!("{}.{}s", tenths / 10, tenths % 10)
        }
    }
}

pub(crate) fn context_metric(context: Option<RunContextUsage>) -> (String, String) {
    let hint = "Most recent request's token usage / effective context window.";
    let Some(context) = context.filter(|usage| usage.window_tokens > 0) else {
        return ("ctx —".into(), hint.into());
    };
    let window = u128::from(context.window_tokens);
    let percent = (100 * u128::from(context.used_tokens) + window / 2) / window;
    (
        format!("ctx {percent}%"),
        format!(
            "{hint}\n{} / {}",
            crate::format::compact_count(context.used_tokens),
            crate::format::compact_count(context.window_tokens),
        ),
    )
}

/// What the thread's wall time hover says.
pub(crate) const THREAD_WALL_HINT: &str = "Wall time: how long this thread was running. Runs that overlap count once; waiting is not counted. A lower bound when the history is incomplete.";
/// What a run's wall time hover says.
pub(crate) const RUN_WALL_HINT: &str = "Wall time: how long this run was running, waiting excluded. The runs it started are not included. A lower bound when the history is incomplete.";

/// The wall time the core answered, and the moment the client took it: a running one is
/// advanced by the time since then, so the screen moves without asking the core again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WallSample {
    wall_ms: u64,
    running: bool,
    received_at: Instant,
}

impl WallSample {
    pub(crate) fn new(wall_ms: u64, running: bool, received_at: Instant) -> Self {
        Self {
            wall_ms,
            running,
            received_at,
        }
    }

    /// Whether the figure still grows, so the screen must be drawn again.
    pub(crate) fn running(&self) -> bool {
        self.running
    }

    /// The time to show at `now`. A sample that is not running does not move, and a new sample
    /// replaces this figure whatever it says: nothing here keeps the larger of two.
    pub(crate) fn shown(&self, now: Instant) -> Duration {
        let answered = Duration::from_millis(self.wall_ms);
        if self.running {
            answered.saturating_add(now.saturating_duration_since(self.received_at))
        } else {
            answered
        }
    }
}

/// The wall time label, `wall 1m 5s`; `wall —` when the core has not answered for a scope
/// that exists.
pub(crate) fn wall_text(sample: Option<&WallSample>, now: Instant) -> String {
    sample.map_or_else(
        || "wall —".to_owned(),
        |sample| format!("wall {}", crate::format::duration(sample.shown(now))),
    )
}

/// How often a running wall time is drawn again.
pub(crate) const WALL_REPAINT: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::namespaces::diagnostics::UsageTotals;

    #[test]
    fn the_cache_rate_is_the_latest_requests_and_distinguishes_zero_from_missing() {
        let latest = |input_tokens, cache_read_tokens| RequestTiming {
            input_tokens,
            cache_read_tokens,
            ..Default::default()
        };
        assert_eq!(cache_text(&latest(Some(100), Some(25))), "cache 25.0%");
        assert_eq!(cache_text(&latest(Some(3), Some(2))), "cache 66.7%");
        assert_eq!(cache_text(&latest(Some(100), Some(100))), "cache 100.0%");
        assert_eq!(cache_text(&latest(Some(100), Some(0))), "cache 0%");
        assert_eq!(cache_text(&latest(Some(0), Some(0))), "cache —");
        assert_eq!(cache_text(&latest(None, None)), "cache —");
        assert_eq!(cache_text(&latest(Some(100), None)), "cache —");
        assert_eq!(cache_text(&RequestTiming::default()), "cache —");
    }

    #[test]
    fn the_cache_hover_gives_the_cumulative_cached_and_all_input_tokens() {
        let usage = |input_tokens, cache_read_tokens| UsageValue {
            totals: UsageTotals {
                input_tokens,
                cache_read_tokens,
                cache_write_tokens: 50,
                ..Default::default()
            },
            incomplete: false,
        };
        let hint = cache_hint(Some(&usage(1_500_000, 1_200_000)));
        assert!(hint.starts_with(CACHE_HINT), "{hint}");
        assert!(hint.ends_with("1,200,000 / 1,500,000"), "{hint}");
        assert!(cache_hint(Some(&usage(0, 0))).ends_with(": —"));
        assert!(cache_hint(None).ends_with(": —"));
    }

    #[test]
    fn tps_prefers_generation_then_falls_back_to_effective_and_omits_missing_rates() {
        assert_eq!(tps_value(Some(456), Some(333)).as_deref(), Some("~45.6"));
        assert_eq!(tps_value(None, Some(333)).as_deref(), Some("33.3"));
        assert_eq!(tps_value(None, None), None);
    }

    #[test]
    fn a_running_wall_time_runs_on_from_when_it_was_taken_and_a_stopped_one_stands_still() {
        let taken = Instant::now();
        let later = taken + Duration::from_secs(90);
        let running = WallSample::new(65_000, true, taken);
        assert_eq!(wall_text(Some(&running), taken), "wall 1m 5s");
        assert_eq!(wall_text(Some(&running), later), "wall 2m 35s");
        let stopped = WallSample::new(65_000, false, taken);
        assert_eq!(wall_text(Some(&stopped), later), "wall 1m 5s");
        // A clock that reads before the sample adds nothing instead of subtracting.
        assert_eq!(
            running.shown(taken - Duration::from_secs(5)),
            Duration::from_secs(65)
        );
        assert_eq!(wall_text(None, later), "wall —");
        assert_eq!(
            wall_text(Some(&WallSample::new(0, false, taken)), later),
            "wall 0s"
        );
    }

    #[test]
    fn context_keeps_overflow_past_the_window_and_does_not_divide_by_zero() {
        let metric = |used_tokens, window_tokens| {
            context_metric(Some(RunContextUsage {
                used_tokens,
                window_tokens,
            }))
        };
        let (label, hint) = metric(3_000, 12_000);
        assert_eq!(label, "ctx 25%");
        assert!(hint.contains("3.0K / 12.0K"));
        assert_eq!(metric(12_200, 12_000).0, "ctx 102%");
        assert_eq!(metric(1, 0).0, "ctx —");
    }
}
