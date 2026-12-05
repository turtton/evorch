//! Who a candidate bot token belongs to, asked before the token is stored (ADR 0047 §5, D-10).
//!
//! The only request a token that is not stored yet may make is `GET /users/@me` to the fixed
//! Discord origin: no redirect is followed, the answer and the time are bounded, and `401` and
//! `429` are told apart. The answer is read exactly as a connection reads it when it verifies its
//! binding ([`super::adapter::parse_me`]), so "a bot" and "this bot's ID" mean the same thing in
//! both places. Nothing here keeps the token: it lives for the one request.

use std::sync::Arc;

use config::DiscordId;

use super::adapter::{me_call, parse_me};
use super::credential::BotToken;
use super::rest::{CredentialGuard, DiscordRest, RestError};

/// Why the owner of a token could not be named. Kinds only: no URL, header, token or answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum IdentityFailure {
    /// Discord does not accept the token (401).
    #[error("Discord does not accept the token")]
    Rejected,
    /// Discord denied the request (403).
    #[error("Discord denied the request")]
    Forbidden,
    /// Discord asked to slow down (429).
    #[error("Discord asked to slow down")]
    RateLimited,
    /// Discord could not be reached, failed or did not answer in time.
    #[error("Discord could not be reached")]
    Unreachable,
    /// Discord answered something that is not a user (a redirect, an oversized or malformed
    /// body, another 4xx).
    #[error("Discord answered something unexpected")]
    Unexpected,
    /// The token belongs to a user that is not a bot.
    #[error("the token does not belong to a bot")]
    NotABot,
    /// The request could not be made at all.
    #[error("the request could not be made")]
    Unavailable,
}

impl IdentityFailure {
    fn of(error: RestError) -> Self {
        match error {
            RestError::Unauthorized => Self::Rejected,
            RestError::Forbidden => Self::Forbidden,
            RestError::RateLimited { .. } => Self::RateLimited,
            RestError::NotSent
            | RestError::TimedOut
            | RestError::Interrupted
            | RestError::Server(_) => Self::Unreachable,
            RestError::NotFound
            | RestError::Rejected(_)
            | RestError::Redirected
            | RestError::TooLarge
            | RestError::Malformed => Self::Unexpected,
            RestError::InvalidRequest
            | RestError::CredentialLost
            | RestError::NotAuthorized
            | RestError::HistoryUnavailable => Self::Unavailable,
        }
    }
}

/// Names the bot a token belongs to.
#[async_trait::async_trait]
pub trait BotIdentity: Send + Sync + 'static {
    /// The user ID of the bot `token` belongs to.
    ///
    /// # Errors
    /// [`IdentityFailure`] when Discord does not say it is a bot's token.
    async fn bot_of(&self, token: &BotToken) -> Result<DiscordId, IdentityFailure>;
}

/// The candidate is not in the keyring yet, so there is nothing to compare it with: the guard
/// every other transport has holds for it by construction.
struct Candidate;

#[async_trait::async_trait]
impl CredentialGuard for Candidate {
    async fn holds(&self) -> bool {
        true
    }
}

/// The production check: HTTPS to `https://discord.com` only. A test build may point it at a mock
/// on the loopback interface, and nothing else can.
#[derive(Debug, Default, Clone)]
pub struct DiscordIdentity {
    #[cfg(any(test, feature = "test-support"))]
    loopback: Option<(String, std::time::Duration)>,
}

impl DiscordIdentity {
    /// The check against a mock Discord on `origin` (`http://127.0.0.1:<port>`). Test builds
    /// only; any other origin makes every check fail.
    #[cfg(any(test, feature = "test-support"))]
    pub fn against_loopback_mock(origin: &str, timeout: std::time::Duration) -> Self {
        Self {
            loopback: Some((origin.to_owned(), timeout)),
        }
    }

    fn transport(&self, token: BotToken) -> Result<DiscordRest, RestError> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some((origin, timeout)) = &self.loopback {
            return DiscordRest::for_loopback_mock(origin, token, *timeout, None);
        }
        DiscordRest::new(token, Arc::new(Candidate))
    }
}

#[async_trait::async_trait]
impl BotIdentity for DiscordIdentity {
    async fn bot_of(&self, token: &BotToken) -> Result<DiscordId, IdentityFailure> {
        let rest = self.transport(token.clone()).map_err(IdentityFailure::of)?;
        let me = rest.execute(me_call()).await.map_err(IdentityFailure::of)?;
        let me = parse_me(&me).map_err(IdentityFailure::of)?;
        if !me.bot {
            return Err(IdentityFailure::NotABot);
        }
        Ok(me.id)
    }
}
