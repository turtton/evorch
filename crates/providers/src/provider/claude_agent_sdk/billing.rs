//! The product's billing stop (ADR 0048): once the service tells that paid overflow ("Extra
//! Usage") is, or may be, in use for a run's account, nothing more is handed to that run's
//! session: not its next input, not the results that continue a tool wait, not a session started
//! for it. The judgement is the measurement's own ([`super::measure::stop::billing_word`]); only
//! a closed word of the overflow fields reaches the run, never the service's text.
//!
//! The stop is held in memory for the life of the core: whoever reads the reason checks the
//! account's Extra Usage setting on the subscription page, and a restart of the core is the
//! person's decision to go on. A signal the service did not send is "not observed", never a stop.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use super::measure::stop::billing_word;
use super::signals::SdkSignal;
use crate::ProviderError;

static HALTED: Mutex<BTreeMap<String, &'static str>> = Mutex::new(BTreeMap::new());

fn halted() -> MutexGuard<'static, BTreeMap<String, &'static str>> {
    HALTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What the run's session must not be handed anything after, if `signal` is one: the word of the
/// overflow field that said so.
pub(super) fn sign_of(signal: &SdkSignal) -> Option<&'static str> {
    billing_word(signal)
}

/// Stops `run_id`: every later request of the run is refused before anything reaches a session.
pub(super) fn halt(run_id: &str, word: &'static str) {
    halted().insert(run_id.to_owned(), word);
}

/// The refusal a request of `run_id` gets, if the run is stopped.
pub(super) fn refusal(run_id: &str) -> Option<ProviderError> {
    halted().get(run_id).map(|word| error_for(word))
}

/// The run's thread was deleted: nothing of its stop stays.
pub(super) fn forget(run_id: &str) {
    halted().remove(run_id);
}

/// The error of the stopped step and of every request after it. The reason is one of a closed set
/// of words; the instruction is the person's to follow.
pub(super) fn error_for(word: &str) -> ProviderError {
    ProviderError::Request(format!(
        "Claude Agent SDK backend: stopped because the service reported that paid overflow usage \
         (Extra Usage) is or may be in use for this account ({word}). Nothing more is sent for \
         this run. Check the Extra Usage setting of the account on its subscription page and turn \
         it off if it is on; once it is off, restart the core to continue. To use the native \
         client instead, set `backend = {{ type = \"native\" }}` on the profile."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(
        status: &str,
        using: Option<bool>,
        in_use: Option<bool>,
        enabled: Option<bool>,
        overage: Option<&str>,
    ) -> SdkSignal {
        SdkSignal::RateLimit {
            status: Some(status.into()),
            rate_limit_type: Some("five_hour".into()),
            utilization: None,
            resets_at: None,
            is_using_overage: using,
            overage_in_use: in_use,
            overage_enabled: enabled,
            overage_status: overage.map(Into::into),
        }
    }

    // Given: the notices a plan account's ordinary window sends: allowed, a warning of the
    //        allowance, a rejection of the window, and an overage status of `rejected` alone
    // When: each is judged for billing
    // Then: none stops (the allowance warning, the rejection and an account without overflow are
    //       not billing), while each field that says overflow is or may be in use does
    #[test]
    fn only_a_sign_of_paid_overflow_is_a_billing_stop() {
        for ordinary in [
            notice("allowed", Some(false), None, None, None),
            notice("allowed_warning", Some(false), None, None, None),
            notice("rejected", Some(false), None, None, None),
            notice("allowed", None, None, None, Some("rejected")),
            notice("allowed", None, None, None, None),
        ] {
            assert_eq!(sign_of(&ordinary), None, "{ordinary:?}");
        }
        for (signal, word) in [
            (
                notice("allowed", Some(true), None, None, None),
                "is_using_overage",
            ),
            (
                notice("allowed", None, Some(true), None, None),
                "overage_in_use",
            ),
            (
                notice("allowed", None, None, Some(true), None),
                "overage_enabled",
            ),
            (
                notice("allowed", None, None, None, Some("allowed")),
                "overage_status",
            ),
            (
                notice("allowed_warning", None, None, None, Some("other")),
                "overage_status",
            ),
        ] {
            assert_eq!(sign_of(&signal), Some(word), "{signal:?}");
        }
        assert_eq!(
            sign_of(&SdkSignal::ApiRetry {
                attempt: Some(1),
                max_retries: None,
                error_status: Some(529)
            }),
            None
        );
    }

    // Given: a run that was stopped
    // When: its requests are checked, and another run's
    // Then: only the stopped run is refused, with the closed word and what to do, and a deleted
    //       thread's stop is gone
    #[test]
    fn a_stopped_run_is_refused_and_another_run_is_not() {
        halt("run-billing-a", "overage_in_use");
        let refused = refusal("run-billing-a").unwrap().to_string();
        assert!(refused.contains("overage_in_use") && refused.contains("Extra Usage"));
        assert!(refused.contains("native"));
        assert!(refusal("run-billing-b").is_none());
        forget("run-billing-a");
        assert!(refusal("run-billing-a").is_none());
    }
}
