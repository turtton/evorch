//! The web search of the SDK backend (ADR 0048 §4, the exception for `WebSearch`): one disposable
//! session that has the Claude Code's own `WebSearch` as its only tool, asked to search once for
//! the query a run's `web_search` call carries.
//!
//! The run's own session keeps no built-in tool; this session is the only one that has one, and it
//! serves nothing else. A search that cannot be answered here is an error of the tool call: it
//! is never moved to another search service by this module (the caller does not either).

use async_trait::async_trait;

use super::{
    auxiliary,
    client::{ClaudeAgentSdkClient, Generation, effort_for, unavailable},
};
use crate::{
    ContentBlock, HostedWebSearch, HostedWebSearchCitation, HostedWebSearchError,
    HostedWebSearchRequest, HostedWebSearchResponse, ProviderAuth, ProviderError,
};

/// What the session is told. The search is the CLI's own; the answer is the model's account of it.
const INSTRUCTIONS: &str = "You are the search step of a coding agent. Use the WebSearch tool exactly once for the query the user gives you, then answer with a concise summary of what the results say, naming each source by its title. Do not answer from memory, do not search again and do not use any other tool.";

#[async_trait]
impl HostedWebSearch for ClaudeAgentSdkClient {
    fn provider_name(&self) -> &'static str {
        "claude-agent-sdk"
    }

    async fn search(
        &self,
        _auth: &ProviderAuth,
        request: &HostedWebSearchRequest,
    ) -> Result<HostedWebSearchResponse, HostedWebSearchError> {
        let provider = HostedWebSearchError::Provider;
        let Some(observation) = &request.observation else {
            return Err(provider(unavailable(
                "a search needs the run it belongs to",
            )));
        };
        if request.query.trim().is_empty() {
            return Err(provider(unavailable("a search needs a query")));
        }
        let effort =
            effort_for(&request.model, request.reasoning_effort.as_deref()).map_err(provider)?;
        let answered = auxiliary::search(
            &self.settings,
            auxiliary::Request {
                owner: observation.run_id.clone(),
                run_owned: true,
                model: request.model.clone(),
                system: INSTRUCTIONS.to_owned(),
                user: format!("Search query: {}", request.query),
                schema: None,
                search: true,
                usage_sink: request.usage_sink.clone(),
                generation: Generation {
                    max_output_tokens: None,
                    effort,
                },
                fork: None,
            },
        )
        .await
        .map_err(|error| match error {
            // The setting was refused by what the search session reported; the text is the host's
            // own and says what to change.
            ProviderError::CapabilityRefused { detail } => HostedWebSearchError::Refused(detail),
            other => provider(other),
        })?;
        let text: String = answered
            .response
            .message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let usage = answered
            .response
            .usage_reported
            .then_some(answered.response.usage);
        // The inference was spent, so it is counted once, whether or not the search found
        // anything.
        if let (Some(sink), Some(usage)) = (&request.usage_sink, &usage) {
            sink(*usage);
        }
        // A search whose result lists nothing is no answer: the CLI reports a refused or empty
        // search the same way, and the model's text would then rest on nothing.
        if answered.hits.is_empty() {
            return Err(provider(unavailable("the search found nothing")));
        }
        Ok(HostedWebSearchResponse {
            response_id: None,
            text,
            citations: answered
                .hits
                .into_iter()
                .map(|hit| HostedWebSearchCitation {
                    url: hit.url,
                    title: hit.title,
                })
                .collect(),
            usage,
        })
    }
}
