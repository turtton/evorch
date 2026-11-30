use workbench_protocol::{namespaces::diagnostics::UsageValue, views::RunContextUsage};

pub(crate) const CACHE_HINT: &str =
    "Billed cache hit rate: cached input tokens / all input tokens in the retained usage ledger.";
pub(crate) const RATE_HINT: &str = "Reported output tokens / full provider request duration (not just visible output or time after the first visible token).";
pub(crate) const TTFT_HINT: &str = "Time to first token, when observed on a completed response.";

pub(crate) fn cache_text(usage: Option<&UsageValue>) -> String {
    let Some(totals) = usage
        .map(|value| &value.totals)
        .filter(|t| t.input_tokens > 0)
    else {
        return "cache —".into();
    };
    if totals.cache_read_tokens == 0 {
        return "cache 0%".into();
    }
    let input = u128::from(totals.input_tokens);
    let tenths = (u128::from(totals.cache_read_tokens) * 1_000 + input / 2) / input;
    format!("cache {}.{}%", tenths / 10, tenths % 10)
}

pub(crate) fn rate_text(tenths: Option<u64>) -> String {
    tenths.map_or_else(
        || "— tok/s".into(),
        |n| format!("{}.{} tok/s", n / 10, n % 10),
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::namespaces::diagnostics::UsageTotals;

    #[test]
    fn cache_hits_use_normalized_total_input_and_distinguish_zero_from_missing() {
        let usage = |input_tokens, cache_read_tokens| UsageValue {
            totals: UsageTotals {
                input_tokens,
                cache_read_tokens,
                cache_write_tokens: 50,
                ..Default::default()
            },
            incomplete: false,
        };
        assert_eq!(cache_text(Some(&usage(100, 25))), "cache 25.0%");
        assert_eq!(cache_text(Some(&usage(100, 0))), "cache 0%");
        assert_eq!(cache_text(Some(&usage(0, 0))), "cache —");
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
