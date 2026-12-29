//! LLM provider クライアントを統一的に扱うための抽象を提供します。

pub mod auth;
pub mod cache_observation;
pub mod client;
mod compaction;
pub(crate) mod dedup;
pub mod error;
mod hosted_web_search;
pub mod http;
mod image_generation;
pub mod message;
mod models;
pub(crate) mod observe;
pub mod provider;
pub mod reasoning_pin;
pub mod reasoning_replay;
pub mod responses_replay;
pub mod retry;
mod retry_after;
pub mod sdk_boundary;
pub mod sse;
pub mod stream;
pub mod wire;

pub use auth::ProviderAuth;
pub use client::{
    LaunchAdmission, LaunchPart, LaunchPlace, LaunchTicket, ModelDisplayName, PrepareGuard,
    PreparedLaunch, ProviderClient, QueuedLaunch, ResidentLaunchHost, SetupProblem, SideQuestion,
    SummaryBoundaryHost,
};
pub use compaction::{CompactionResult, Compactor};
pub use error::{ProviderError, SubscriptionCode, SubscriptionFailure, SubscriptionSource};
pub use hosted_web_search::{
    HostedWebSearch, HostedWebSearchCitation, HostedWebSearchError, HostedWebSearchRequest,
    HostedWebSearchResponse,
};
pub use image_generation::{
    ImageBackground, ImageGeneration, ImageGenerationError, ImageGenerationRequest,
    ImageGenerationResponse, InlineImage,
};
pub use message::{
    AttemptLog, AttemptOutcome, AttemptRecord, ChatRequest, ChatResponse, ContentBlock,
    FinishReason, JsonSchema, Message, ObservationContext, ProviderCapabilities,
    RequestTurnContext, Role, SDK_UNAVAILABLE_TOOL, ServiceTier, ToolChoice, ToolResultContent,
    ToolSpec, Usage,
};
pub use models::{
    AdvertisedValues, CatalogSupport, CodexCatalogCache, CodexModelCapabilities, CodexModelInfo,
    DaybreakProgram, SERVICE_TIER_PRIORITY, SERVICE_TIER_ULTRAFAST, account_daybreak_support,
    default_codex_catalog_cache, list_codex_models, list_codex_models_with_cache, list_models,
    verify_connectivity,
};
pub use reasoning_replay::ReplayMarker;
pub use responses_replay::{
    CompactionOrigin, ResolvedResponsesScope, ResponsesAccount, ResponsesDialect,
    ResponsesOutputPosition, ResponsesReplayContext, ResponsesReplayOrigin, ResponsesSpeed,
};
pub use retry::RetryPolicy;
pub use stream::{DeltaStream, MalformedToolCall, StreamAccumulator, StreamEvent};

#[cfg(test)]
use config::types::provider as corpus_defaults;
#[cfg(test)]
#[path = "../../config/shared-test-support/model_id_corpus.rs"]
mod model_id_corpus;
