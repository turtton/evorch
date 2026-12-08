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
    /// A refused credential. The CLI sends the refused request again after refreshing the token,
    /// so up to three requests may have arrived (all refused).
    Unauthorized,
    /// Any other failed call: the outcome of the request is not known.
    Failed(Option<u16>),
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

/// The stop a signal is, if it is one. `model` is the planned model.
pub fn from_signal(signal: &SdkSignal, model: &str) -> Option<StopReason> {
    match signal {
        SdkSignal::RateLimit {
            status,
            is_using_overage,
            overage_in_use,
            overage_enabled,
            overage_status,
        } => {
            match status.as_deref() {
                Some("rejected") => return Some(StopReason::RateLimited),
                Some("allowed") | None => {}
                Some(_) => return Some(StopReason::QuotaWarning),
            }
            // `is_using_overage: false` is what the CLI says when the service said nothing, so
            // only a `true` counts; `rejected` overage is what an account without overflow
            // reports, so only a status that allows it (or one not known) counts.
            if *is_using_overage == Some(true) {
                return Some(StopReason::Overage("is_using_overage"));
            }
            if *overage_in_use == Some(true) {
                return Some(StopReason::Overage("overage_in_use"));
            }
            if *overage_enabled == Some(true) {
                return Some(StopReason::Overage("overage_enabled"));
            }
            match overage_status.as_deref() {
                Some("allowed" | "allowed_warning" | "other") => {
                    Some(StopReason::Overage("overage_status"))
                }
                _ => None,
            }
        }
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

    const MODEL: &str = "claude-sonnet-4-6";

    fn window(
        status: &str,
        using: Option<bool>,
        in_use: Option<bool>,
        enabled: Option<bool>,
        overage: Option<&str>,
    ) -> SdkSignal {
        SdkSignal::RateLimit {
            status: Some(status.into()),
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
