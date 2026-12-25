//! A search-only adapter over the exact provider selected for this invocation.

use std::sync::Arc;

use providers::{HostedWebSearchError, HostedWebSearchRequest, ProviderError, Usage};
use tools::search::{SearchError, SearchOptions, SearchProvider, SearchResults};

use super::{AgentInvocationContext, Role, RoutedModel, RuntimeError, ToolSpec};

pub(super) fn resolve(
    model: &RoutedModel,
    invocation: &AgentInvocationContext,
    role: Role,
    tools: &[ToolSpec],
    usage_sink: Arc<dyn Fn(Usage) + Send + Sync>,
) -> Result<Option<Arc<dyn SearchProvider>>, RuntimeError> {
    // Reuse the invocation snapshot and the run's pinned fallback affinity.
    // No model preference receiver or process-wide credential lookup is involved.
    let resolved = model.resolve_invocation(invocation, role, tools)?;
    let provider = model
        .providers
        .get(&resolved.route.profile)
        .ok_or_else(|| RuntimeError::Model {
            reason: "resolved search provider profile is unavailable".into(),
        })?;
    let (backend, client) = model.run_client(&invocation.run_id, invocation.purpose, provider)?;
    // A run on the SDK searches only where the SDK or the configuration says: its own search
    // session, or the one profile `sdk_fallback.web_search` names. No search service of the
    // environment and no other profile is chosen for it, and a failure is never moved elsewhere.
    let on_sdk = backend == Some(config::SubscriptionBackend::AgentSdk);
    let (client, auth, model_id, reasoning_effort) = if on_sdk
        && client.hosted_web_search().is_none()
    {
        let target = named_search_profile(model, &resolved.route.profile)?;
        let other = model
            .providers
            .get(&target)
            .ok_or_else(|| sdk_search_refused(&resolved.route.profile, &format!("`sdk_fallback.web_search` names {target}, which is not a provider profile of this configuration")))?;
        let (_, other_client) = model.run_client(&invocation.run_id, invocation.purpose, other)?;
        if other_client.hosted_web_search().is_none() {
            return Err(sdk_search_refused(
                &resolved.route.profile,
                &format!(
                    "the profile {target} named by `sdk_fallback.web_search` has no hosted web search"
                ),
            ));
        }
        (
            Arc::clone(other_client),
            other.auth.clone(),
            other.profile.default_model.clone(),
            None,
        )
    } else {
        let Some(_) = client.hosted_web_search() else {
            return Ok(None);
        };
        (
            Arc::clone(client),
            provider.auth.clone(),
            resolved.route.model_id.clone(),
            resolved.reasoning_effort,
        )
    };
    let Some(capability) = client.hosted_web_search() else {
        return Ok(None);
    };
    Ok(Some(Arc::new(HostedSearchProvider {
        provider_name: capability.provider_name(),
        client,
        auth,
        fallback_allowed: !on_sdk,
        request: HostedWebSearchRequest {
            model: model_id,
            query: String::new(),
            max_results: None,
            reasoning_effort,
            observation: Some(providers::ObservationContext {
                attempts: None,
                turn: invocation.turn.clone(),
                run_id: invocation.run_id.clone(),
                purpose: event_bus::RequestPurpose::WebSearch,
                cache_observation: None,
                reasoning_pin: None,
            }),
            usage_sink: Some(usage_sink),
        },
    })))
}

/// The profile `sdk_fallback.web_search` names for `profile`, or the refusal that says to name one.
fn named_search_profile(model: &RoutedModel, profile: &str) -> Result<String, RuntimeError> {
    model
        .provider_configs
        .get(profile)
        .and_then(|config| config.sdk_fallback.as_ref())
        .and_then(|fallback| fallback.web_search.clone())
        .ok_or_else(|| {
            sdk_search_refused(
                profile,
                "`sdk_fallback.web_search` of the profile names no other profile",
            )
        })
}

fn sdk_search_refused(profile: &str, detail: &str) -> RuntimeError {
    RuntimeError::Model {
        reason: format!(
            "profile={profile}: the Claude Agent SDK cannot search the web, and {detail}; the search is refused and nothing was sent"
        ),
    }
}

struct HostedSearchProvider {
    provider_name: &'static str,
    client: Arc<dyn providers::ProviderClient>,
    auth: providers::ProviderAuth,
    /// False for a run on the SDK: its search goes where it was named and is not moved on failure.
    fallback_allowed: bool,
    request: HostedWebSearchRequest,
}

#[async_trait::async_trait]
impl SearchProvider for HostedSearchProvider {
    fn name(&self) -> &str {
        self.provider_name
    }

    fn uses_credentials(&self) -> bool {
        true
    }

    fn hosted_fallback_allowed(&self) -> bool {
        self.fallback_allowed
    }

    async fn search(
        &self,
        query: &str,
        options: &SearchOptions,
    ) -> Result<SearchResults, SearchError> {
        let capability = self.client.hosted_web_search().ok_or_else(|| {
            SearchError::Protocol("selected hosted-search capability is unavailable".into())
        })?;
        let mut request = self.request.clone();
        request.query = query.to_owned();
        request.max_results = options.max_results;
        let response =
            capability
                .search(&self.auth, &request)
                .await
                .map_err(|error| match error {
                    HostedWebSearchError::Unsupported => SearchError::HostedSearchUnsupported,
                    HostedWebSearchError::Refused(reason) => SearchError::ProviderRejected(reason),
                    HostedWebSearchError::Provider(error) => search_error(error),
                })?;
        let limit = usize::try_from(options.max_results.unwrap_or(10).clamp(1, 10)).unwrap_or(10);
        let mut seen = std::collections::HashSet::new();
        let citations: Vec<_> = response
            .citations
            .into_iter()
            .filter(|citation| seen.insert(citation.url.clone()))
            .take(limit)
            .collect();
        let mut content = response.text;
        for citation in &citations {
            use std::fmt::Write;
            // Writing into String is infallible.
            let _ = write!(
                content,
                "\n\nTitle: {}\nURL: {}",
                citation.title, citation.url
            );
        }
        Ok(SearchResults {
            content,
            result_count: citations.len(),
            request_id: response.response_id,
            usage: response.usage.map(|usage| serde_json::json!(usage)),
        })
    }
}

fn search_error(error: ProviderError) -> SearchError {
    // Never expose upstream error bodies, URLs, or credentials in tool output.
    match error {
        ProviderError::RateLimited { .. } => SearchError::HttpStatus(429),
        ProviderError::Http { status, .. } => SearchError::HttpStatus(status),
        ProviderError::Timeout => SearchError::Timeout,
        ProviderError::RetriesExhausted { last, .. } => search_error(*last),
        ProviderError::InvalidSse { .. } | ProviderError::InvalidJson { .. } => {
            SearchError::Protocol("invalid hosted-search response".into())
        }
        ProviderError::ResponsesScopeChanged { .. } => {
            SearchError::Protocol("Responses scope changed".into())
        }
        ProviderError::Subscription(failure) => SearchError::HttpStatus(failure.status()),
        ProviderError::SignInRequired { .. } => SearchError::HttpStatus(401),
        ProviderError::CapabilityRefused { detail } => SearchError::ProviderRejected(detail),
        ProviderError::Request(_) | ProviderError::Transport { .. } => {
            SearchError::Transport("hosted-search request failed".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_error_mapping_preserves_fallback_classes_without_returning_private_detail() {
        for (error, fallback) in [
            (
                ProviderError::Http {
                    status: 400,
                    body: "private-token".into(),
                },
                false,
            ),
            (
                ProviderError::Http {
                    status: 403,
                    body: "private-token".into(),
                },
                false,
            ),
            (
                ProviderError::Http {
                    status: 503,
                    body: "private-token".into(),
                },
                true,
            ),
            (ProviderError::RateLimited { retry_after: None }, true),
            (ProviderError::Timeout, true),
            (
                ProviderError::InvalidSse {
                    detail: "private-token".into(),
                },
                false,
            ),
            (
                ProviderError::InvalidJson {
                    detail: "private-token".into(),
                },
                false,
            ),
            (ProviderError::Request("private-token".into()), false),
            (
                ProviderError::Transport {
                    message: "private-token".into(),
                },
                false,
            ),
            (
                ProviderError::RetriesExhausted {
                    attempts: 2,
                    last: Box::new(ProviderError::Timeout),
                },
                true,
            ),
        ] {
            let result = search_error(error);
            assert_eq!(result.is_fallback_trigger(), fallback);
            assert!(!result.to_string().contains("private-token"));
        }
    }
}
