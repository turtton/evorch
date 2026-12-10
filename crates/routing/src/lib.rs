//! メッセージとタスクを適切な処理先へ振り分ける層です。

mod affinity;
mod chain;
pub mod compose;
mod credential;
mod credential_cache;
pub mod env;
mod error;
pub mod factory;
mod failure;
mod health;
mod profile;
mod router;
mod unavailable;

pub use affinity::{RoutePin, SessionAffinity};
pub use chain::{Chain, ChainMember, FallbackCycle, FallbackStep};
pub use compose::{
    ComposeDeps, ComposedProvider, ComposedProviders, compose_provider, compose_providers,
};
pub use credential::CredentialRef;
pub use env::{EnvLookup, MapEnv, ProcessEnv};
pub use error::RoutingError;
pub use failure::{FailureKind, is_access_program_denial, is_transient, retry_after};
pub use health::{Cooldown, ProviderHealth};
pub use profile::{ProviderProfile, protocol_config};
pub use router::{MemberKey, member_key};
pub use router::{ResolvedRoute, Router, pin};
pub use unavailable::UnavailableClient;
