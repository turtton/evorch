//! The core-side Discord connection (ADR 0047, PRs 2, 4 and 5 of Phase 1).
//!
//! The pieces are the keyring-only token ([`credential`]), the HTTP transport with its
//! limits ([`rest`]) and the adapter over the binding's channel ([`adapter`]). The reply
//! side ([`reply`]) decides, budgets and records every send, and [`read`] builds what
//! `discord_read` returns. [`host`] binds them to one running core: it judges the owner's
//! bindings afresh at every use, polls the channel, answers the two intake tools and
//! starts nothing for a core without an enabled binding (no connection, no request).

pub mod adapter;
pub mod candidate;
pub mod credential;
pub mod delete;
pub mod editor;
pub mod host;
pub mod identity;
pub mod names;
mod place;
pub mod read;
pub mod refs;
pub mod reply;
pub mod rest;
pub mod role;
pub mod status;
pub(crate) mod target;

#[cfg(test)]
mod adapter_tests;
#[cfg(test)]
mod host_cache_tests;
#[cfg(test)]
mod host_tests;
#[cfg(test)]
mod identity_tests;
#[cfg(test)]
mod reply_tests;
#[cfg(test)]
mod transport_tests;

pub use adapter::{
    Baseline, DeleteOutcome, DetectionPage, DiscordAdapter, HistoryScan, MemberRoles, PAGE_LIMIT,
    PageAnchor, PostOutcome, ReadMessage, ReadPage, RoleCheck, RoleWriteOutcome, ScanStep,
    SendRefused, VerifyError,
};
pub use candidate::{CandidateCall, CandidateRecheck, CandidateService, Proposed, RereadCall};
pub use credential::{BotToken, CredentialFailure, open_keyring, resolve_token};
pub use delete::{DeleteCall, DeleteService, DeleteStatus};
pub use host::{
    Connector, DiscordHost, DiscordHostParts, KeyringConnector, POLL_INTERVAL, install,
};
pub use refs::IssuedRefs;
pub use reply::{
    ApprovedReplyOutcome, BindingSource, CONFIRMATION_TTL, Clock, CurrentBinding,
    MAX_PENDING_CONFIRMATIONS, ReplyCall, ReplyError, ReplyService, ReplyStatus, SystemClock,
};
pub use rest::{API_ORIGIN, RestError};
pub use role::{RoleCall, RoleService, RoleStatus};
pub use status::{StatusHub, StatusPublisher, StatusSignal, StatusSource};
