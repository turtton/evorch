//! What the host learns from the SDK about billing, retries and models while a run's turn is
//! served (ADR 0048, stage 2): the overage fields of the rate-limit notice, the CLI's notice that
//! it will send a request again, and the per-model totals of a turn's result.
//!
//! Only booleans, a closed set of words and numbers travel (see `sidecars/claude-agent-sdk/
//! signals.mjs`); a field the SDK did not report is `None`, which is "not observed" and never
//! "off". The measurement harness subscribes and stops on them; nothing else consumes them.

use std::sync::OnceLock;

use tokio::sync::broadcast;

use super::protocol::{BridgeFrame, ModelUsageSeen};

/// One signal of one run's turn.
#[derive(Debug, Clone, PartialEq)]
pub enum SdkSignal {
    /// The plan window notice with its overage fields.
    RateLimit {
        status: Option<String>,
        /// Which window the notice is about (`five_hour`, `seven_day`, ...) as the CLI names it.
        rate_limit_type: Option<String>,
        /// The fraction of that window used, as the CLI reports it.
        utilization: Option<f64>,
        /// Unix seconds at which that window resets.
        resets_at: Option<f64>,
        is_using_overage: Option<bool>,
        overage_in_use: Option<bool>,
        overage_enabled: Option<bool>,
        overage_status: Option<String>,
    },
    /// The CLI will send an API request again.
    ApiRetry {
        attempt: Option<u64>,
        max_retries: Option<u64>,
        error_status: Option<u64>,
    },
    /// The usage of the turn's own call as the result reports it: a count the result does not
    /// carry is `None`, which the host's own `Usage` (a missing count is 0 there) cannot say.
    TurnUsage {
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cache_read_input_tokens: Option<u64>,
        cache_creation_input_tokens: Option<u64>,
    },
    /// The models a turn called, with their counts; `None` when the result carried none.
    ModelUsage { models: Option<Vec<ModelUsageSeen>> },
}

/// A signal and the run it belongs to.
#[derive(Debug, Clone, PartialEq)]
pub struct SdkSignalEvent {
    pub run_id: String,
    pub signal: SdkSignal,
}

const CAPACITY: usize = 256;

fn channel() -> &'static broadcast::Sender<SdkSignalEvent> {
    static CHANNEL: OnceLock<broadcast::Sender<SdkSignalEvent>> = OnceLock::new();
    CHANNEL.get_or_init(|| broadcast::channel(CAPACITY).0)
}

/// Receives the signals of every run from now on. A receiver that falls more than the channel's
/// capacity behind loses the oldest (the receiver is told); a harness treats that as a missing
/// signal, never as "no signal".
#[must_use]
pub fn subscribe_signals() -> broadcast::Receiver<SdkSignalEvent> {
    channel().subscribe()
}

/// The signals a frame carries, in the order they are told.
fn signals_of(frame: &BridgeFrame) -> Vec<SdkSignal> {
    if let BridgeFrame::TurnResult { usage, .. } = frame {
        let count = |key: &str| usage[key].as_u64();
        let mut signals = vec![SdkSignal::TurnUsage {
            input_tokens: count("input_tokens"),
            output_tokens: count("output_tokens"),
            cache_read_input_tokens: count("cache_read_input_tokens"),
            cache_creation_input_tokens: count("cache_creation_input_tokens"),
        }];
        signals.extend(signal_of(frame));
        return signals;
    }
    signal_of(frame).into_iter().collect()
}

pub(super) fn signal_of(frame: &BridgeFrame) -> Option<SdkSignal> {
    match frame {
        BridgeFrame::RateLimit {
            status,
            rate_limit_type,
            utilization,
            resets_at,
            is_using_overage,
            overage_in_use,
            overage_enabled,
            overage_status,
            ..
        } => Some(SdkSignal::RateLimit {
            status: status.clone(),
            rate_limit_type: rate_limit_type.clone(),
            utilization: *utilization,
            resets_at: *resets_at,
            is_using_overage: *is_using_overage,
            overage_in_use: *overage_in_use,
            overage_enabled: *overage_enabled,
            overage_status: overage_status.clone(),
        }),
        BridgeFrame::ApiRetry {
            attempt,
            max_retries,
            error_status,
        } => Some(SdkSignal::ApiRetry {
            attempt: *attempt,
            max_retries: *max_retries,
            error_status: *error_status,
        }),
        BridgeFrame::TurnResult { model_usage, .. } => Some(SdkSignal::ModelUsage {
            models: model_usage.clone(),
        }),
        _ => None,
    }
}

/// Tells the subscribers what `frame` signals for `run_id`.
pub(super) fn observe(run_id: &str, frame: &BridgeFrame) {
    for signal in signals_of(frame) {
        emit(run_id, signal);
    }
}

fn emit(run_id: &str, signal: SdkSignal) {
    // No receiver is the normal case outside a measurement.
    let _ = channel().send(SdkSignalEvent {
        run_id: run_id.to_owned(),
        signal,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(json: serde_json::Value) -> BridgeFrame {
        serde_json::from_value(json).unwrap()
    }

    // Given: the frames the bridge sends for the notices, as JSON
    // When: the host reads them
    // Then: a reported overage field keeps its value (false stays false), a field the bridge
    //       left out is not observed, and an api_retry carries its counters
    #[test]
    fn a_frame_is_read_into_its_signal_without_turning_unreported_into_off() {
        let seen = signal_of(&frame(serde_json::json!({
            "type": "rate_limit", "status": "allowed", "resets_at": null,
            "rate_limit_type": "five_hour", "utilization": 0.1,
            "is_using_overage": false, "overage_in_use": true,
            "overage_enabled": null, "overage_status": "other"
        })))
        .unwrap();
        assert_eq!(
            seen,
            SdkSignal::RateLimit {
                status: Some("allowed".into()),
                rate_limit_type: Some("five_hour".into()),
                utilization: Some(0.1),
                resets_at: None,
                is_using_overage: Some(false),
                overage_in_use: Some(true),
                overage_enabled: None,
                overage_status: Some("other".into()),
            }
        );
        let older = signal_of(&frame(
            serde_json::json!({"type": "rate_limit", "status": "allowed"}),
        ))
        .unwrap();
        assert_eq!(
            older,
            SdkSignal::RateLimit {
                status: Some("allowed".into()),
                rate_limit_type: None,
                utilization: None,
                resets_at: None,
                is_using_overage: None,
                overage_in_use: None,
                overage_enabled: None,
                overage_status: None,
            }
        );
        assert_eq!(
            signal_of(&frame(serde_json::json!(
                {"type": "api_retry", "attempt": 1, "max_retries": 2, "error_status": 529}
            ))),
            Some(SdkSignal::ApiRetry {
                attempt: Some(1),
                max_retries: Some(2),
                error_status: Some(529)
            })
        );
        let result = signal_of(&frame(serde_json::json!({
            "type": "turn_result", "turn_id": "t1", "subtype": "success", "is_error": false,
            "model_usage": [{"model": "claude-sonnet-4-6", "input_tokens": 3, "output_tokens": null}]
        })))
        .unwrap();
        let SdkSignal::ModelUsage {
            models: Some(models),
        } = result
        else {
            panic!("model usage was reported");
        };
        assert_eq!(models[0].model, "claude-sonnet-4-6");
        assert_eq!(models[0].input_tokens, Some(3));
        assert_eq!(
            models[0].output_tokens, None,
            "an unreported count is not zero"
        );
        let without = signal_of(&frame(serde_json::json!(
            {"type": "turn_result", "turn_id": null, "subtype": "success", "is_error": false}
        )));
        assert_eq!(without, Some(SdkSignal::ModelUsage { models: None }));
        assert_eq!(signal_of(&BridgeFrame::Bye), None);
        let usage = signals_of(&frame(serde_json::json!({
            "type": "turn_result", "turn_id": "t1", "subtype": "success", "is_error": false,
            "usage": {"input_tokens": 2, "cache_read_input_tokens": 0, "output_tokens": 9}
        })));
        assert_eq!(
            usage[0],
            SdkSignal::TurnUsage {
                input_tokens: Some(2),
                output_tokens: Some(9),
                cache_read_input_tokens: Some(0),
                cache_creation_input_tokens: None,
            },
            "a count the result lacks is not 0"
        );
    }

    // Given: a subscriber and a run's signal
    // When: the frame is observed
    // Then: the subscriber gets it with the run it belongs to
    #[tokio::test]
    async fn a_subscriber_gets_the_signal_with_its_run() {
        let mut receiver = subscribe_signals();
        observe(
            "run-x",
            &frame(serde_json::json!({"type": "api_retry", "attempt": 1})),
        );
        let event = receiver.recv().await.unwrap();
        assert_eq!(event.run_id, "run-x");
        assert!(matches!(
            event.signal,
            SdkSignal::ApiRetry {
                attempt: Some(1),
                ..
            }
        ));
    }
}
