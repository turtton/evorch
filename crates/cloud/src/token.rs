//! The provider token in the core's credential store (ADR 0056 §8).
//!
//! One token per provider and config directory, under a key no configuration may name. The
//! value is accepted only where the secret redactor can cover it and an HTTP header can carry
//! it.

use std::fmt;

use sandbox::{CredentialStore, Secret};

use crate::{CloudError, ProviderKind};

const MIN_TOKEN: usize = 8;
/// Longest accepted token, in bytes.
pub const MAX_TOKEN: usize = 8 * 1024;
/// How much of the config identity goes into the key.
const IDENTITY_PREFIX: usize = 32;

/// A provider token. Its `Debug` output hides the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(Secret);

impl Token {
    /// Accepts 8 to 8192 printable ASCII characters after surrounding whitespace is removed.
    ///
    /// # Errors
    /// The value is outside that range.
    pub fn parse(raw: &str) -> Result<Self, CloudError> {
        let value = raw.trim();
        if !(MIN_TOKEN..=MAX_TOKEN).contains(&value.len())
            || !value.bytes().all(|byte| matches!(byte, 0x20..=0x7e))
        {
            return Err(CloudError::InvalidInput { what: "token" });
        }
        Ok(Self(Secret::from(value.to_owned())))
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        self.0.expose()
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Token(<redacted>)")
    }
}

/// The store key of `kind`'s token for the config directory with `identity`.
#[must_use]
pub fn key(kind: ProviderKind, identity: &str) -> String {
    let kind = match kind {
        ProviderKind::Fly => "fly",
        ProviderKind::Local => "local",
    };
    let identity = identity.get(..IDENTITY_PREFIX).unwrap_or(identity);
    format!("{}{kind}-{identity}", config::CLOUD_ACCOUNT_PREFIX)
}

/// # Errors
/// The store failed.
pub fn store(store: &dyn CredentialStore, key: &str, token: &Token) -> Result<(), CloudError> {
    store.set(key, &token.0).map_err(CloudError::Credential)
}

/// Removes the token; removing a token that is not there succeeds.
///
/// # Errors
/// The store failed.
pub fn delete(store: &dyn CredentialStore, key: &str) -> Result<(), CloudError> {
    store.delete(key).map_err(CloudError::Credential)
}

/// # Errors
/// The store failed.
pub fn is_set(store: &dyn CredentialStore, key: &str) -> Result<bool, CloudError> {
    Ok(store.get(key).map_err(CloudError::Credential)?.is_some())
}

/// # Errors
/// [`CloudError::TokenMissing`], a store failure, or a stored value that is not a token.
pub fn load(store: &dyn CredentialStore, key: &str) -> Result<Token, CloudError> {
    let secret = store
        .get(key)
        .map_err(CloudError::Credential)?
        .ok_or(CloudError::TokenMissing)?;
    Token::parse(secret.expose())
}
