//! What stops a measurement. Every rule is a stop for everything that has not been sent: the
//! measurement has no retry, no wait-and-try-again and no other model. A signal that did not
//! arrive is "not observed", recorded as such, and is not a reason to go on either way.

use crate::{ProviderError, provider::claude_agent_sdk::SdkSignal};

use super::judge::Reported;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// HTTP 429, or the SDK's quota notice reporting a rejection.
    RateLimited,
    /// The quota notice says the allowance is nearly used (`allowed_warning`), or a status this
    /// plan does not know: the measurement does not go on into a window that is closing.
    QuotaWarning,
    /// The CLI told of a 401 it then sent the request again after (the credential was refused
    /// once and the send may have gone through): the refusal is not undone by a later success.
    RefusedAndResent,
    /// A refused credential. The CLI sends the refused request again after refreshing the token,
    /// so up to three requests may have arrived (all refused).
    Unauthorized,
    /// Any other failed call: the outcome of the request is not known.
    Failed(Option<u16>),
    /// The call failed in its launch before any process of it existed: nothing can have been
    /// sent. The attempt stays reserved.
    NotSent,
    /// The host side of a launch is not as a launch needs it (the word says which): found before
    /// anything was reserved or sent.
    LocalCheck(&'static str),
    /// The service said the account is using, or may use, paid overflow.
    Overage(&'static str),
    /// The CLI announced that it will send a request again.
    RetryAnnounced,
    /// A model other than the planned one was called, or too many to list.
    UnexpectedModel,
    /// A model call that is not this step's: the models' totals grew by more than the step used.
    AuxiliaryInference,
    /// The answer asks for a tool, or ends in anything but text.
    UnexpectedToolCall,
    /// The usage the plan judges by was not fully reported.
    UsageMissing(Vec<&'static str>),
    /// The host's usage and the result's disagree.
    UsageMismatch,
    /// A signal was lost (a receiver fell behind): nothing can be said of what it carried.
    SignalLost,
    /// More output than the limit of the call.
    OutputOverLimit,
    /// One call's input reached the stop line, or the total did.
    InputLine,
    /// The request is larger than the host input limit: refused before sending.
    InputBytesOver,
    /// Time or the count of attempts is used up.
    BudgetUsed,
    /// The agreed end of the measurement came while a call was out: the outcome of the call is
    /// not known and it stays in the denominator.
    Deadline,
    /// The sessions of the first pair could not be confirmed gone, so the repeat was not started.
    NotReclaimed,
    /// A follow-up read less than its line, or was answered with the other session's marker.
    CacheFailed,
    /// The pair could not be judged and may not (or could not) be repeated.
    Unjudgeable,
    /// Both the repeat and the first pair were unjudgeable.
    UnjudgeableTwice,
}

/// The kind of a failed call as a word of a closed set: never the error's text, which for a live
/// launch may carry what the service or the profile said.
pub const fn failure_class(error: &ProviderError, cut: bool) -> &'static str {
    if cut {
        return "deadline";
    }
    match error {
        ProviderError::ResponsesScopeChanged { .. } => "scope_changed",
        ProviderError::RateLimited { .. } => "rate_limited",
        ProviderError::Http { .. } => "http",
        ProviderError::Timeout => "timeout",
        ProviderError::InvalidSse { .. } => "invalid_stream",
        ProviderError::InvalidJson { .. } => "invalid_json",
        ProviderError::Subscription(_) => "subscription",
        ProviderError::SignInRequired { .. } => "sign_in_required",
        ProviderError::Request(_) => "request",
        ProviderError::CapabilityRefused { .. } => "capability_refused",
        ProviderError::Transport { .. } => "transport",
        ProviderError::RetriesExhausted { .. } => "retries_exhausted",
    }
}

/// The stop a failed call is.
pub fn from_error(error: &ProviderError) -> StopReason {
    match error {
        ProviderError::RateLimited { .. } | ProviderError::Http { status: 429, .. } => {
            StopReason::RateLimited
        }
        ProviderError::Http { status: 401, .. } => StopReason::Unauthorized,
        ProviderError::Http { status, .. } => StopReason::Failed(Some(*status)),
        _ => StopReason::Failed(None),
    }
}

/// What the measurement does with the ordinary window's `allowed_warning`. The CLI says it once
/// the window is past a warning threshold (or the CLI's own early estimate of the pace says so),
/// which is not the window being used up: only the person's explicit choice for one measurement
/// turns a stop into a record. Every other quota status keeps its stop either way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaWarningPolicy {
    /// `allowed_warning` ends the measurement (the default).
    #[default]
    Stop,
    /// `allowed_warning` of the ordinary window is only recorded, and the measurement goes on.
    Record,
}

impl QuotaWarningPolicy {
    /// The word of the start file and of the sheet.
    pub fn word(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Record => "record",
        }
    }
}

/// The windows of the plan's own allowance, the only ones whose warning `Record` lets through.
/// A warning of an overage window, of `seven_day_overage_included` (which counts overflow), or
/// of a window that is not named or not known is not an ordinary window's: it stops.
const ORDINARY_WINDOWS: [&str; 4] = [
    "five_hour",
    "seven_day",
    "seven_day_opus",
    "seven_day_sonnet",
];

/// Every window name the pinned SDK's types list; the sheet keeps these and nothing else.
const KNOWN_WINDOWS: [&str; 6] = [
    "five_hour",
    "seven_day",
    "seven_day_opus",
    "seven_day_sonnet",
    "seven_day_overage_included",
    "overage",
];

/// The window name as the sheet keeps it: a known name as it is, any other text as `other`
/// (the CLI can carry text of the service's there).
fn window_word(window: &str) -> &'static str {
    KNOWN_WINDOWS
        .iter()
        .find(|known| **known == window)
        .copied()
        .unwrap_or("other")
}

/// The stop a signal is, if it is one, with the default policy (a warning stops). `model` is the
/// planned model.
pub fn from_signal(signal: &SdkSignal, model: &str) -> Option<StopReason> {
    from_signal_with(signal, model, QuotaWarningPolicy::Stop)
}

/// [`from_signal`] under the policy the start chose for the ordinary window's warning.
pub fn from_signal_with(
    signal: &SdkSignal,
    model: &str,
    quota_warning: QuotaWarningPolicy,
) -> Option<StopReason> {
    match signal {
        SdkSignal::RateLimit {
            status,
            rate_limit_type,
            utilization: _,
            resets_at: _,
            is_using_overage,
            overage_in_use,
            overage_enabled,
            overage_status,
        } => {
            match status.as_deref() {
                Some("rejected") => return Some(StopReason::RateLimited),
                Some("allowed") | None => {}
                Some("allowed_warning")
                    if quota_warning == QuotaWarningPolicy::Record
                        && rate_limit_type
                            .as_deref()
                            .is_some_and(|window| ORDINARY_WINDOWS.contains(&window)) => {}
                Some(_) => return Some(StopReason::QuotaWarning),
            }
            // `is_using_overage: false` is what the CLI says when the service said nothing, so
            // only a `true` counts; `rejected` overage is what an account without overflow
            // reports, so only a status that allows it (or one not known) counts.
            overage_word(
                *is_using_overage,
                *overage_in_use,
                *overage_enabled,
                overage_status.as_deref(),
            )
            .map(StopReason::Overage)
        }
        SdkSignal::ApiRetry {
            error_status: Some(401),
            ..
        } => Some(StopReason::RefusedAndResent),
        SdkSignal::ApiRetry { .. } => Some(StopReason::RetryAnnounced),
        SdkSignal::ModelUsage { models } => {
            let models = models.as_ref()?;
            let planned = models.iter().all(|entry| entry.model == model);
            (!planned || models.len() >= MODEL_LIST_LIMIT).then_some(StopReason::UnexpectedModel)
        }
        SdkSignal::TurnUsage { .. } => None,
    }
}

/// The bridge lists at most this many models of a result; a list that long may be cut.
const MODEL_LIST_LIMIT: usize = 8;

/// The word of the overage field that says the account is using, or may use, paid overflow: a
/// closed set, never the service's text. `is_using_overage: false` is what the CLI says when the
/// service said nothing, so only a `true` counts; `rejected` overage is what an account without
/// overflow reports, so only a status that allows it (or one not known) counts.
fn overage_word(
    is_using_overage: Option<bool>,
    overage_in_use: Option<bool>,
    overage_enabled: Option<bool>,
    overage_status: Option<&str>,
) -> Option<&'static str> {
    if is_using_overage == Some(true) {
        return Some("is_using_overage");
    }
    if overage_in_use == Some(true) {
        return Some("overage_in_use");
    }
    if overage_enabled == Some(true) {
        return Some("overage_enabled");
    }
    matches!(
        overage_status,
        Some("allowed" | "allowed_warning" | "other")
    )
    .then_some("overage_status")
}

/// The billing sign of a signal, whatever the ordinary window says: the word of the overflow
/// field that says paid overflow is, or may be, in use. This is the one judgement the
/// product's frame handling shares with the measurement; the window's own status (a warning of
/// the plan's allowance, a rejection) is not a billing sign.
pub fn billing_word(signal: &SdkSignal) -> Option<&'static str> {
    match signal {
        SdkSignal::RateLimit {
            is_using_overage,
            overage_in_use,
            overage_enabled,
            overage_status,
            ..
        } => overage_word(
            *is_using_overage,
            *overage_in_use,
            *overage_enabled,
            overage_status.as_deref(),
        ),
        _ => None,
    }
}

/// What was observed of a call's signals, typed, for the sheet: a value that arrived (an explicit
/// `false` or 0 included) is `Some`, one that did not is `None`. `is_using_overage` is `Some` only
/// when `true`: a `false` of it is what the CLI says when the service said nothing, so it is no
/// observation of the service.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Observed {
    /// The ordinary window's status, as one of the bridge's closed words.
    pub quota_status: Option<String>,
    /// Which window the notice of `quota_status` is about, as the CLI names it.
    pub quota_window: Option<String>,
    /// The fraction of that window used, and when it resets (unix seconds), as reported.
    pub quota_utilization: Option<f64>,
    pub quota_resets_at: Option<f64>,
    pub is_using_overage: Option<bool>,
    pub overage_in_use: Option<bool>,
    pub overage_enabled: Option<bool>,
    pub overage_status: Option<String>,
    /// The CLI's notice that it sends a request again.
    pub retry_notice: Option<RetryNotice>,
    /// The models the turn called, with their counts as reported.
    pub models: Option<Vec<crate::provider::claude_agent_sdk::ModelUsageSeen>>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RetryNotice {
    pub attempt: Option<u64>,
    pub max_retries: Option<u64>,
    pub error_status: Option<u64>,
}

fn status_rank(status: Option<&str>) -> u8 {
    match status {
        Some("allowed") => 1,
        Some("allowed_warning") => 2,
        Some("rejected") => 3,
        _ => 4,
    }
}

fn keep_true(slot: &mut Option<bool>, value: Option<bool>) {
    match value {
        Some(true) => *slot = Some(true),
        Some(false) if *slot != Some(true) => *slot = Some(false),
        _ => {}
    }
}

/// What the signals of a call showed, whether the call succeeded or failed.
pub fn observed(signals: &[SdkSignal]) -> Observed {
    let mut seen = Observed::default();
    for signal in signals {
        match signal {
            SdkSignal::RateLimit {
                status,
                rate_limit_type,
                utilization,
                resets_at,
                is_using_overage,
                overage_in_use,
                overage_enabled,
                overage_status,
            } => {
                // The notice that says the most is the one kept: a later plain `allowed` of
                // another window does not hide a warning.
                if status.is_some()
                    && (seen.quota_status.is_none()
                        || status_rank(status.as_deref())
                            >= status_rank(seen.quota_status.as_deref()))
                {
                    seen.quota_status.clone_from(status);
                    seen.quota_window = rate_limit_type
                        .as_deref()
                        .map(|w| window_word(w).to_owned());
                    seen.quota_utilization = *utilization;
                    seen.quota_resets_at = *resets_at;
                }
                if *is_using_overage == Some(true) {
                    seen.is_using_overage = Some(true);
                }
                keep_true(&mut seen.overage_in_use, *overage_in_use);
                keep_true(&mut seen.overage_enabled, *overage_enabled);
                if overage_status.is_some() {
                    seen.overage_status.clone_from(overage_status);
                }
            }
            SdkSignal::ApiRetry {
                attempt,
                max_retries,
                error_status,
            } => {
                seen.retry_notice = Some(RetryNotice {
                    attempt: *attempt,
                    max_retries: *max_retries,
                    error_status: *error_status,
                });
            }
            SdkSignal::ModelUsage {
                models: Some(models),
            } => seen.models = Some(models.clone()),
            SdkSignal::ModelUsage { models: None } | SdkSignal::TurnUsage { .. } => {}
        }
    }
    seen
}

/// The items of a call that did not arrive, as closed words. A value that did not arrive is "not
/// observed" and never "clear"; `is_using_overage` is listed unless it is `true` because a
/// `false` is also what the CLI says when the service said nothing. An item is listed whether
/// the call succeeded or failed.
pub fn unobserved(signals: &[SdkSignal]) -> Vec<&'static str> {
    let mut window = false;
    let (mut using, mut in_use, mut enabled, mut overage_status) = (false, false, false, false);
    let (mut retry, mut models) = (false, false);
    for signal in signals {
        match signal {
            SdkSignal::RateLimit {
                status,
                is_using_overage,
                overage_in_use,
                overage_enabled,
                overage_status: overage,
                ..
            } => {
                window |= status.is_some();
                using |= *is_using_overage == Some(true);
                in_use |= overage_in_use.is_some();
                enabled |= overage_enabled.is_some();
                overage_status |= overage.is_some();
            }
            SdkSignal::ApiRetry { .. } => retry = true,
            SdkSignal::ModelUsage { models: Some(_) } => models = true,
            SdkSignal::ModelUsage { models: None } | SdkSignal::TurnUsage { .. } => {}
        }
    }
    let mut missing = Vec::new();
    for (seen, name) in [
        (window, "rate_limit_window"),
        (using, "is_using_overage"),
        (in_use, "overage_in_use"),
        (enabled, "overage_enabled"),
        (overage_status, "overage_status"),
        (models, "model_usage"),
        (retry, "retry_notice"),
    ] {
        if !seen {
            missing.push(name);
        }
    }
    missing
}

/// The usage of a call as the result reported it.
pub fn reported_of(signals: &[SdkSignal]) -> Option<Reported> {
    signals.iter().find_map(|signal| match signal {
        SdkSignal::TurnUsage {
            input_tokens,
            output_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
        } => Some(Reported {
            input: *input_tokens,
            output: *output_tokens,
            read: *cache_read_input_tokens,
            creation: *cache_creation_input_tokens,
        }),
        _ => None,
    })
}

/// The total input the planned model's cumulative usage grew by in this call, from the models of
/// the result and the totals before it. `None` when the result does not carry the counts.
pub fn model_total(signals: &[SdkSignal], model: &str) -> Option<u64> {
    signals.iter().find_map(|signal| match signal {
        SdkSignal::ModelUsage {
            models: Some(models),
        } => {
            let entry = models.iter().find(|entry| entry.model == model)?;
            entry
                .input_tokens?
                .checked_add(entry.cache_read_input_tokens?)?
                .checked_add(entry.cache_creation_input_tokens?)
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::claude_agent_sdk::ModelUsageSeen;

    const MODEL: &str = "claude-sonnet-5-6";

    fn window(
        status: &str,
        using: Option<bool>,
        in_use: Option<bool>,
        enabled: Option<bool>,
        overage: Option<&str>,
    ) -> SdkSignal {
        SdkSignal::RateLimit {
            status: Some(status.into()),
            rate_limit_type: None,
            utilization: None,
            resets_at: None,
            is_using_overage: using,
            overage_in_use: in_use,
            overage_enabled: enabled,
            overage_status: overage.map(str::to_owned),
        }
    }

    // Given: each overage field alone, set to the value that contradicts "off"
    // Then: it stops; the CLI's own default (`is_using_overage: false`), an overage that is
    //       rejected, and fields the service did not report do not
    #[test]
    fn only_a_signal_that_contradicts_off_stops_and_a_default_false_does_not() {
        let stop = |s: SdkSignal| from_signal(&s, MODEL);
        assert_eq!(stop(window("allowed", Some(false), None, None, None)), None);
        assert_eq!(stop(window("allowed", None, None, None, None)), None);
        assert_eq!(
            stop(window(
                "allowed",
                Some(false),
                Some(false),
                Some(false),
                Some("rejected")
            )),
            None
        );
        assert!(stop(window("allowed", Some(true), None, None, None)).is_some());
        assert!(stop(window("allowed", None, Some(true), None, None)).is_some());
        assert!(stop(window("allowed", None, None, Some(true), None)).is_some());
        for word in ["allowed", "allowed_warning", "other"] {
            assert!(
                stop(window("allowed", None, None, None, Some(word))).is_some(),
                "{word}"
            );
        }
        assert_eq!(
            stop(window("rejected", None, None, None, None)),
            Some(StopReason::RateLimited)
        );
    }

    // Given: the quota notice of the ordinary window alone (no overage field at all)
    // Then: `allowed_warning` and a status that is not known stop; `allowed` does not
    #[test]
    fn a_quota_warning_alone_stops() {
        let stop = |status: &str| from_signal(&window(status, None, None, None, None), MODEL);
        assert_eq!(stop("allowed"), None);
        assert_eq!(stop("allowed_warning"), Some(StopReason::QuotaWarning));
        assert_eq!(stop("something_new"), Some(StopReason::QuotaWarning));
        assert_eq!(stop("rejected"), Some(StopReason::RateLimited));
    }

    // Given: the start chose to record the ordinary window's warning
    // Then: only `allowed_warning` of that window stops being a stop; a rejected window, an
    //       unknown status, every overage field (also next to a warning), and a retry notice
    //       still stop, and an overage that is `rejected` (not usable: the wanted state) does not
    //       stop with or without the warning
    #[test]
    fn recording_a_warning_leaves_every_other_stop_in_place() {
        use QuotaWarningPolicy::{Record, Stop};
        let with = |s: SdkSignal, policy| from_signal_with(&s, MODEL, policy);
        let warning = |using, in_use, enabled, overage: Option<&str>| {
            let mut notice = window("allowed_warning", using, in_use, enabled, overage);
            if let SdkSignal::RateLimit {
                rate_limit_type, ..
            } = &mut notice
            {
                *rate_limit_type = Some("five_hour".into());
            }
            notice
        };
        let warning_of = |window: Option<&str>| {
            let mut notice = window_notice("allowed_warning", window);
            if let SdkSignal::RateLimit { overage_status, .. } = &mut notice {
                *overage_status = Some("rejected".into());
            }
            notice
        };
        // The default and the explicit `Stop` are the same stop.
        assert_eq!(QuotaWarningPolicy::default(), Stop);
        assert_eq!(
            with(warning(None, None, None, None), Stop),
            Some(StopReason::QuotaWarning)
        );
        assert_eq!(with(warning(None, None, None, None), Record), None);
        // Overage `rejected` is what an account without overflow reports: no stop, ever.
        for policy in [Stop, Record] {
            assert_eq!(
                with(
                    window(
                        "allowed",
                        Some(false),
                        Some(false),
                        Some(false),
                        Some("rejected")
                    ),
                    policy
                ),
                None,
                "{policy:?}"
            );
        }
        assert_eq!(
            with(
                warning(Some(false), Some(false), Some(false), Some("rejected")),
                Record
            ),
            None
        );
        // Only the ordinary windows' warning is let through: an overage window's, one of the
        // window that counts overflow, one of no window and one of an unknown window stop with
        // or without the choice, whatever the other fields say.
        for window in [
            "five_hour",
            "seven_day",
            "seven_day_opus",
            "seven_day_sonnet",
        ] {
            assert_eq!(with(warning_of(Some(window)), Record), None, "{window}");
            assert_eq!(
                with(warning_of(Some(window)), Stop),
                Some(StopReason::QuotaWarning),
                "{window}"
            );
        }
        for window in [
            Some("overage"),
            Some("seven_day_overage_included"),
            Some("MARKER-window"),
            Some(""),
            None,
        ] {
            for policy in [Stop, Record] {
                assert_eq!(
                    with(warning_of(window), policy),
                    Some(StopReason::QuotaWarning),
                    "{window:?} {policy:?}"
                );
            }
        }
        // An overage that is rejected alone (no warning) still does not stop.
        let mut alone = window_notice("allowed", Some("overage"));
        if let SdkSignal::RateLimit { overage_status, .. } = &mut alone {
            *overage_status = Some("rejected".into());
        }
        assert_eq!(with(alone, Record), None);
        // What stays a stop under `Record`.
        assert_eq!(
            with(window("rejected", None, None, None, None), Record),
            Some(StopReason::RateLimited)
        );
        assert_eq!(
            with(window("something_new", None, None, None, None), Record),
            Some(StopReason::QuotaWarning)
        );
        assert_eq!(
            with(warning(Some(true), None, None, None), Record),
            Some(StopReason::Overage("is_using_overage"))
        );
        assert_eq!(
            with(warning(None, Some(true), None, None), Record),
            Some(StopReason::Overage("overage_in_use"))
        );
        assert_eq!(
            with(warning(None, None, Some(true), None), Record),
            Some(StopReason::Overage("overage_enabled"))
        );
        for word in ["allowed", "allowed_warning", "other"] {
            assert_eq!(
                with(warning(None, None, None, Some(word)), Record),
                Some(StopReason::Overage("overage_status")),
                "{word}"
            );
        }
        assert_eq!(
            with(
                SdkSignal::ApiRetry {
                    attempt: None,
                    max_retries: None,
                    error_status: Some(529)
                },
                Record
            ),
            Some(StopReason::RetryAnnounced)
        );
    }

    fn window_notice(status: &str, window: Option<&str>) -> SdkSignal {
        let mut notice = window_signal(status);
        if let SdkSignal::RateLimit {
            rate_limit_type, ..
        } = &mut notice
        {
            *rate_limit_type = window.map(str::to_owned);
        }
        notice
    }

    fn window_signal(status: &str) -> SdkSignal {
        window(status, None, None, None, None)
    }

    // Given: a window name the service (or anything on the way) can make up
    // Then: the sheet keeps a known name as it is and any other text as `other`, never the text
    #[test]
    fn the_sheet_keeps_only_a_known_window_name() {
        for known in KNOWN_WINDOWS {
            let seen = observed(&[window_notice("allowed", Some(known))]);
            assert_eq!(seen.quota_window.as_deref(), Some(known));
        }
        for text in ["MARKER-0123456789", "FIVE_HOUR", "five_hour ", ""] {
            let seen = observed(&[window_notice("allowed_warning", Some(text))]);
            assert_eq!(seen.quota_window.as_deref(), Some("other"), "{text:?}");
            let json = serde_json::to_string(&seen).unwrap();
            assert!(!json.contains("MARKER"), "{json}");
        }
        assert_eq!(
            observed(&[window_notice("allowed", None)]).quota_window,
            None
        );
    }

    // Given: a warning of one window and a plain notice of another after it
    // Then: the sheet keeps the warning with its window, utilization and reset; a value that did
    //       not arrive stays empty
    #[test]
    fn the_warning_is_kept_with_its_window_and_values() {
        let notice =
            |status: &str, kind: &str, utilization: f64, resets: f64| SdkSignal::RateLimit {
                status: Some(status.into()),
                rate_limit_type: Some(kind.into()),
                utilization: Some(utilization),
                resets_at: Some(resets),
                is_using_overage: None,
                overage_in_use: None,
                overage_enabled: None,
                overage_status: None,
            };
        let seen = observed(&[
            notice("allowed_warning", "seven_day", 0.14, 1_800_000_000.0),
            notice("allowed", "five_hour", 0.02, 1_790_000_000.0),
        ]);
        assert_eq!(seen.quota_status.as_deref(), Some("allowed_warning"));
        assert_eq!(seen.quota_window.as_deref(), Some("seven_day"));
        assert_eq!(seen.quota_utilization, Some(0.14));
        assert_eq!(seen.quota_resets_at, Some(1_800_000_000.0));
        // A rejection outranks a warning; an unreported detail is not made up.
        let seen = observed(&[
            notice("allowed_warning", "five_hour", 0.9, 1.0),
            window("rejected", None, None, None, None),
        ]);
        assert_eq!(seen.quota_status.as_deref(), Some("rejected"));
        assert_eq!(seen.quota_window, None);
        assert_eq!(seen.quota_utilization, None);
        let json = serde_json::to_value(observed(&[notice(
            "allowed_warning",
            "seven_day",
            0.14,
            5.0,
        )]))
        .unwrap();
        assert_eq!(json["quota_window"], "seven_day");
        assert_eq!(json["quota_utilization"], 0.14);
        assert_eq!(json["quota_resets_at"], 5.0);
    }

    // Given: signals of a call, with and without each item
    // Then: what did not arrive is listed, a CLI-default `false` does not count as observed
    #[test]
    fn what_did_not_arrive_is_listed_and_a_default_false_is_not_an_observation() {
        let all = [
            "rate_limit_window",
            "is_using_overage",
            "overage_in_use",
            "overage_enabled",
            "overage_status",
            "model_usage",
            "retry_notice",
        ];
        assert_eq!(unobserved(&[]), all);
        // Only the ordinary window and a default `false`.
        let plain = unobserved(&[window("allowed", Some(false), None, None, None)]);
        assert_eq!(
            plain,
            [
                "is_using_overage",
                "overage_in_use",
                "overage_enabled",
                "overage_status",
                "model_usage",
                "retry_notice"
            ]
        );
        let full = unobserved(&[
            window(
                "allowed",
                Some(true),
                Some(false),
                Some(false),
                Some("rejected"),
            ),
            SdkSignal::ModelUsage {
                models: Some(vec![]),
            },
            SdkSignal::ApiRetry {
                attempt: None,
                max_retries: None,
                error_status: None,
            },
        ]);
        assert!(full.is_empty(), "{full:?}");
    }

    // Given: a 401 the CLI told of, and another retry notice
    // Then: the 401 is its own stop (a refusal that a later success does not undo)
    #[test]
    fn a_retried_401_is_a_refusal_and_another_retry_notice_is_not() {
        let retry = |status| SdkSignal::ApiRetry {
            attempt: Some(0),
            max_retries: Some(0),
            error_status: status,
        };
        assert_eq!(
            from_signal(&retry(Some(401)), MODEL),
            Some(StopReason::RefusedAndResent)
        );
        assert_eq!(
            from_signal(&retry(Some(529)), MODEL),
            Some(StopReason::RetryAnnounced)
        );
        assert_eq!(
            from_signal(&retry(None), MODEL),
            Some(StopReason::RetryAnnounced)
        );
    }

    // Given: signals with explicit false values, a CLI default false, a retry notice and models
    // Then: the observed values keep an explicit false and 0, drop the CLI's default false, and
    //       leave a field that did not arrive empty
    #[test]
    fn observed_values_keep_an_explicit_false_and_leave_the_missing_empty() {
        let seen = observed(&[
            window(
                "allowed_warning",
                Some(false),
                Some(false),
                None,
                Some("rejected"),
            ),
            SdkSignal::ApiRetry {
                attempt: Some(1),
                max_retries: Some(2),
                error_status: Some(529),
            },
            SdkSignal::ModelUsage {
                models: Some(vec![ModelUsageSeen {
                    model: MODEL.into(),
                    input_tokens: Some(0),
                    output_tokens: Some(3),
                    cache_read_input_tokens: None,
                    cache_creation_input_tokens: Some(0),
                }]),
            },
        ]);
        assert_eq!(seen.quota_status.as_deref(), Some("allowed_warning"));
        assert_eq!(
            seen.is_using_overage, None,
            "a CLI default false is no observation"
        );
        assert_eq!(seen.overage_in_use, Some(false));
        assert_eq!(seen.overage_enabled, None);
        assert_eq!(seen.overage_status.as_deref(), Some("rejected"));
        assert_eq!(seen.retry_notice.as_ref().unwrap().error_status, Some(529));
        let models = seen.models.unwrap();
        assert_eq!(models[0].input_tokens, Some(0));
        assert_eq!(models[0].cache_read_input_tokens, None);
        assert_eq!(observed(&[]), Observed::default());
        // A true is kept over a later false.
        let both = observed(&[
            window("allowed", None, Some(true), None, None),
            window("allowed", None, Some(false), None, None),
        ]);
        assert_eq!(both.overage_in_use, Some(true));
    }

    #[test]
    fn a_retry_notice_and_an_unplanned_model_stop() {
        assert_eq!(
            from_signal(
                &SdkSignal::ApiRetry {
                    attempt: None,
                    max_retries: None,
                    error_status: None
                },
                MODEL
            ),
            Some(StopReason::RetryAnnounced)
        );
        let seen = |name: &str| ModelUsageSeen {
            model: name.into(),
            input_tokens: Some(1),
            output_tokens: Some(1),
            cache_read_input_tokens: Some(0),
            cache_creation_input_tokens: Some(0),
        };
        let usage = |models: Vec<ModelUsageSeen>| {
            from_signal(
                &SdkSignal::ModelUsage {
                    models: Some(models),
                },
                MODEL,
            )
        };
        assert_eq!(usage(vec![seen(MODEL)]), None);
        assert_eq!(
            usage(vec![seen(MODEL), seen("claude-haiku")]),
            Some(StopReason::UnexpectedModel)
        );
        assert_eq!(
            usage(vec![seen("claude-haiku")]),
            Some(StopReason::UnexpectedModel)
        );
        assert_eq!(
            usage((0..8).map(|_| seen(MODEL)).collect()),
            Some(StopReason::UnexpectedModel)
        );
        assert_eq!(
            from_signal(&SdkSignal::ModelUsage { models: None }, MODEL),
            None
        );
    }

    // Given: every kind of failed call
    // Then: each has its own class word, a cut call is a deadline whatever its error, and
    //       the word never carries the error's text
    #[test]
    fn a_failed_call_has_a_class_word_and_never_its_text() {
        let text = "SYNTHETIC-MARKER-9e1b";
        let cases: Vec<(ProviderError, &str)> = vec![
            (
                ProviderError::RateLimited { retry_after: None },
                "rate_limited",
            ),
            (
                ProviderError::Http {
                    status: 503,
                    body: text.into(),
                },
                "http",
            ),
            (ProviderError::Timeout, "timeout"),
            (
                ProviderError::InvalidSse {
                    detail: text.into(),
                },
                "invalid_stream",
            ),
            (
                ProviderError::InvalidJson {
                    detail: text.into(),
                },
                "invalid_json",
            ),
            (ProviderError::Request(text.into()), "request"),
            (
                ProviderError::Transport {
                    message: text.into(),
                },
                "transport",
            ),
            (
                ProviderError::RetriesExhausted {
                    attempts: 3,
                    last: Box::new(ProviderError::Timeout),
                },
                "retries_exhausted",
            ),
        ];
        for (error, word) in cases {
            assert_eq!(failure_class(&error, false), word);
            assert_eq!(failure_class(&error, true), "deadline");
            assert!(!word.contains("MARKER"));
        }
    }

    #[test]
    fn a_failed_call_is_a_stop_with_its_kind() {
        assert_eq!(
            from_error(&ProviderError::RateLimited { retry_after: None }),
            StopReason::RateLimited
        );
        assert_eq!(
            from_error(&ProviderError::Http {
                status: 429,
                body: String::new()
            }),
            StopReason::RateLimited
        );
        assert_eq!(
            from_error(&ProviderError::Http {
                status: 401,
                body: String::new()
            }),
            StopReason::Unauthorized
        );
        assert_eq!(
            from_error(&ProviderError::Http {
                status: 529,
                body: String::new()
            }),
            StopReason::Failed(Some(529))
        );
        assert_eq!(
            from_error(&ProviderError::Timeout),
            StopReason::Failed(None)
        );
    }
}
