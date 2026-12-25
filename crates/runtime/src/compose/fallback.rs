use providers::ProviderError;

/// Try another candidate on malformed/unsupported requests, transient failures, exhausted quota,
/// or authentication failure.
/// HTTP eligibility depends only on status, not the response body.
pub(super) fn eligible(error: &ProviderError) -> bool {
    match error {
        ProviderError::Timeout
        | ProviderError::Transport { .. }
        | ProviderError::SignInRequired { .. }
        | ProviderError::RateLimited { .. } => true,
        ProviderError::Http { status, .. } => {
            matches!(status, 400 | 401 | 402 | 403 | 408 | 429 | 500..=599)
        }
        ProviderError::RetriesExhausted { last, .. } => eligible(last),
        ProviderError::Subscription(failure) => {
            matches!(
                failure.status(),
                400 | 401 | 402 | 403 | 408 | 429 | 500..=599
            )
        }
        ProviderError::ResponsesScopeChanged { .. }
        | ProviderError::Request(_)
        | ProviderError::CapabilityRefused { .. }
        | ProviderError::InvalidSse { .. }
        | ProviderError::InvalidJson { .. } => false,
    }
}

/// A failure described only by what is safe to show in a run's end reason: the kind and the
/// HTTP status. The upstream body, which may carry credentials the request-key redaction
/// cannot recognize, is never included.
pub(super) fn safe_summary(error: &ProviderError) -> String {
    match error {
        ProviderError::Http { status, .. } => format!("HTTP {status}"),
        ProviderError::Subscription(failure) => failure.to_string(),
        ProviderError::SignInRequired { .. } => "sign-in required".into(),
        ProviderError::RateLimited { .. } => "rate limited (429)".into(),
        ProviderError::Timeout => "timeout".into(),
        ProviderError::Transport { .. } => "transport error".into(),
        ProviderError::Request(_) => "request error".into(),
        ProviderError::CapabilityRefused { .. } => "unsupported setting".into(),
        ProviderError::InvalidSse { .. } => "invalid SSE stream".into(),
        ProviderError::InvalidJson { .. } => "invalid JSON response".into(),
        ProviderError::ResponsesScopeChanged { .. } => "Responses scope changed".into(),
        ProviderError::RetriesExhausted { attempts, last } => {
            format!("failed after {attempts} attempts: {}", safe_summary(last))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: a capability refusal of the Claude Agent SDK backend / When: the chain asks whether
    // to try another member / Then: it does not (the setting is the refusal), and what is shown
    // of it is a fixed word
    #[test]
    fn a_capability_refusal_is_not_answered_by_another_member() {
        let error = ProviderError::CapabilityRefused {
            detail: "reasoning effort \"max\" is not supported by claude-x".into(),
        };
        assert!(!eligible(&error));
        assert_eq!(safe_summary(&error), "unsupported setting");
        // The same words as a plain request error would fall back no more, but a synchronous
        // refusal of the SDK (a `Request`) is the one that keeps its older meaning.
        assert!(!eligible(&ProviderError::Request("x".into())));
    }
}
