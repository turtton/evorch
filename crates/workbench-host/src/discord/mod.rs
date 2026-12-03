//! The core-side Discord REST adapter (ADR 0047, PR 2 of Phase 1).
//!
//! Nothing here starts by itself: no bootstrap code constructs an adapter, no tool is
//! registered and nothing polls. The pieces are the keyring-only token ([`credential`]),
//! the HTTP transport with its limits ([`rest`]) and the adapter over the binding's
//! channel ([`adapter`]). Delivery, the reply ledger and the tools build on them in the
//! later PRs.

pub mod adapter;
pub mod credential;
pub mod rest;

#[cfg(test)]
mod adapter_tests;
#[cfg(test)]
mod transport_tests;

pub use adapter::{
    Baseline, DetectionPage, DiscordAdapter, HistoryScan, MemberRoles, PAGE_LIMIT, PageAnchor,
    PostOutcome, ReadMessage, ReadPage, ScanStep, SendRefused, VerifyError,
};
pub use credential::{BotToken, CredentialFailure, open_keyring, resolve_token};
pub use rest::{API_ORIGIN, RestError};
