//! The core-side Discord REST adapter and reply guard (ADR 0047, PRs 2 and 4 of Phase 1).
//!
//! Nothing here starts by itself: no bootstrap code constructs an adapter, no tool is
//! registered and nothing polls. The pieces are the keyring-only token ([`credential`]),
//! the HTTP transport with its limits ([`rest`]) and the adapter over the binding's
//! channel ([`adapter`]). The reply side ([`reply`]) decides, budgets and records every
//! send. The tools and the polling build on them in the last PR.

pub mod adapter;
pub mod credential;
pub mod host;
pub mod read;
pub mod reply;
pub mod rest;

#[cfg(test)]
mod adapter_tests;
#[cfg(test)]
mod host_tests;
#[cfg(test)]
mod reply_tests;
#[cfg(test)]
mod transport_tests;

pub use adapter::{
    Baseline, DetectionPage, DiscordAdapter, HistoryScan, MemberRoles, PAGE_LIMIT, PageAnchor,
    PostOutcome, ReadMessage, ReadPage, ScanStep, SendRefused, VerifyError,
};
pub use credential::{BotToken, CredentialFailure, open_keyring, resolve_token};
pub use host::{
    Connector, DiscordHost, DiscordHostParts, KeyringConnector, POLL_INTERVAL, install,
};
pub use reply::{
    ApprovedReplyOutcome, BindingSource, CONFIRMATION_TTL, Clock, CurrentBinding,
    MAX_PENDING_CONFIRMATIONS, ReplyCall, ReplyError, ReplyService, ReplyStatus, SystemClock,
};
pub use rest::{API_ORIGIN, RestError};
