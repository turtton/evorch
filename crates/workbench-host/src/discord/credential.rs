//! Reading the bot token from the OS keyring and nowhere else (ADR 0047 §5, D-10).
//!
//! A binding names a keyring entry; only this module turns the name into a value, and
//! only the REST transport ever sees the value. There is no environment, file or
//! plaintext fallback: a locked, missing, denied or unsupported keyring stops the
//! connection. Every failure here is a fixed kind with no keyring detail, because the
//! detail of a platform error can name the entry or the service.

use std::fmt;
use std::sync::Arc;

use config::{DISCORD_KEYRING_SERVICE, DiscordCredentialKind, DiscordCredentialRef};
use sandbox::{CredentialError, CredentialStore, Secret};

/// The longest token accepted. Real bot tokens are about 70 characters.
const MAX_TOKEN_BYTES: usize = 256;

/// Why the token is not usable. Deliberately coarse and free of secrets and of keyring
/// detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CredentialFailure {
    /// The reference does not name an entry this connection may read: not the OS keyring service
    /// evorch reads, or an account reserved for another use (an OpenRouter Management key).
    ///
    #[error("the Discord credential reference is not an entry the bot token may be read from")]
    NotKeyringReference,
    /// The OS keyring is locked.
    #[error("the OS keyring is locked")]
    Locked,
    /// The OS keyring request was cancelled or denied.
    #[error("the OS keyring request was denied")]
    Denied,
    /// There is no usable OS keyring.
    #[error("the OS keyring is not available")]
    Unavailable,
    /// The keyring has no entry under the referenced account.
    #[error("the Discord bot token is not stored in the OS keyring")]
    Missing,
    /// The stored value cannot be a bot token.
    #[error("the stored Discord bot token is malformed")]
    Malformed,
}

impl From<&CredentialError> for CredentialFailure {
    fn from(error: &CredentialError) -> Self {
        match error {
            CredentialError::KeychainLocked => Self::Locked,
            CredentialError::KeychainCancelled => Self::Denied,
            CredentialError::Io { .. }
            | CredentialError::Malformed { .. }
            | CredentialError::KeychainUnavailable { .. }
            | CredentialError::KeychainSessionUnavailable { .. } => Self::Unavailable,
        }
    }
}

/// A resolved bot token. It cannot be printed, serialized or compared by content.
#[derive(Clone)]
pub struct BotToken(Secret);

impl BotToken {
    /// A token is one run of visible ASCII: it goes into one header value, so anything
    /// else (whitespace, control characters, a pasted `Bot ` prefix) is refused.
    pub(crate) fn from_secret(secret: Secret) -> Result<Self, CredentialFailure> {
        let text = secret.expose();
        if text.is_empty()
            || text.len() > MAX_TOKEN_BYTES
            || !text.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(CredentialFailure::Malformed);
        }
        Ok(Self(secret))
    }

    /// The only way to read the value: the transport's `Authorization` header and the
    /// redactor's list of known values.
    pub(crate) fn expose(&self) -> &str {
        self.0.expose()
    }

    /// The value, for a fake Discord in a test that names the owner of a token by its value.
    #[cfg(any(test, feature = "test-support"))]
    pub fn expose_for_test(&self) -> &str {
        self.expose()
    }

    /// A token for tests that run against a mock Discord.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(value: &str) -> Self {
        Self::from_secret(Secret::from(value.to_owned())).expect("a well-formed test token")
    }
}

impl fmt::Debug for BotToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BotToken(<redacted>)")
    }
}

/// Whether the reference names an entry the bot token may be read from: the OS keyring service
/// evorch reads, and not an account reserved for another use.
///
/// # Errors
/// [`CredentialFailure::NotKeyringReference`] when it does not.
pub(crate) fn check_reference(credential: &DiscordCredentialRef) -> Result<(), CredentialFailure> {
    if credential.kind != DiscordCredentialKind::Keyring
        || credential.service != DISCORD_KEYRING_SERVICE
        || config::types::provider::is_management_account(&credential.account)
    {
        return Err(CredentialFailure::NotKeyringReference);
    }
    Ok(())
}

/// Read the token a binding names from `store`, off the async runtime: the keyring
/// worker can wait on an OS prompt.
///
/// # Errors
/// [`CredentialFailure`] naming only the kind of problem.
pub async fn resolve_token(
    store: Arc<dyn CredentialStore>,
    credential: &DiscordCredentialRef,
) -> Result<BotToken, CredentialFailure> {
    check_reference(credential)?;
    let account = credential.account.clone();
    let read = tokio::task::spawn_blocking(move || store.get(&account))
        .await
        .map_err(|_| CredentialFailure::Unavailable)?;
    match read {
        Ok(Some(secret)) => BotToken::from_secret(secret),
        Ok(None) => Err(CredentialFailure::Missing),
        Err(error) => Err(CredentialFailure::from(&error)),
    }
}

/// Open the OS keyring, and only the OS keyring. This never opens the file store that
/// the provider credentials may fall back to.
///
/// # Errors
/// [`CredentialFailure`] when the keyring cannot be used.
pub async fn open_keyring() -> Result<Arc<dyn CredentialStore>, CredentialFailure> {
    tokio::task::spawn_blocking(sandbox::credential::open_keychain_only)
        .await
        .map_err(|_| CredentialFailure::Unavailable)?
        .map_err(|error| CredentialFailure::from(&error))
}

/// Why the keyring could not be opened for a verified local connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatedOpenFailure {
    /// The connection that asked is not live any more; the keyring was not asked (again).
    NotLive,
    Keyring(CredentialFailure),
}

/// Open a keychain on a blocking thread for `proof`: the connection is checked first, inside the
/// same blocking task, and `open` receives a gate that the keyring worker asks right before each
/// call to the OS (the probe included). A request refused by the gate is not a keyring failure.
pub(crate) fn open_gated(
    live: sandbox::KeyringGate,
    open: impl FnOnce(sandbox::KeyringGate) -> Result<Arc<dyn CredentialStore>, CredentialError>,
) -> Result<Arc<dyn CredentialStore>, GatedOpenFailure> {
    if !live() {
        return Err(GatedOpenFailure::NotLive);
    }
    open(live.clone()).map_err(|error| {
        if live() {
            GatedOpenFailure::Keyring(CredentialFailure::from(&error))
        } else {
            GatedOpenFailure::NotLive
        }
    })
}

/// [`open_keyring`] for the Project settings editor: the verified local connection is checked in
/// the blocking task itself, and again by the keyring worker right before it calls the OS.
pub async fn open_keyring_for(
    proof: crate::issue_submission::VerifiedLocal,
) -> Result<Arc<dyn CredentialStore>, GatedOpenFailure> {
    tokio::task::spawn_blocking(move || {
        let live: sandbox::KeyringGate = Arc::new(move || proof.is_live());
        open_gated(live, sandbox::credential::open_keychain_only_gated)
    })
    .await
    .map_err(|_| GatedOpenFailure::Keyring(CredentialFailure::Unavailable))?
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    /// A store that answers from a map or fails the way a keyring does.
    enum Fake {
        Entries(Mutex<HashMap<String, String>>),
        Failing(fn() -> CredentialError),
    }

    impl CredentialStore for Fake {
        fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
            match self {
                Self::Entries(map) => Ok(map.lock().unwrap().get(key).cloned().map(Secret::from)),
                Self::Failing(error) => Err(error()),
            }
        }
        fn set(&self, _: &str, _: &Secret) -> Result<(), CredentialError> {
            unreachable!("the adapter never writes credentials")
        }
        fn delete(&self, _: &str) -> Result<(), CredentialError> {
            unreachable!("the adapter never deletes credentials")
        }
    }

    fn reference(account: &str) -> DiscordCredentialRef {
        DiscordCredentialRef {
            kind: DiscordCredentialKind::Keyring,
            service: DISCORD_KEYRING_SERVICE.into(),
            account: account.into(),
        }
    }

    fn with_entry(account: &str, value: &str) -> Arc<dyn CredentialStore> {
        Arc::new(Fake::Entries(Mutex::new(HashMap::from([(
            account.to_owned(),
            value.to_owned(),
        )]))))
    }

    // Given: a keyring that holds a value under an account a Management key is stored under
    // When: a binding names that account and the connection resolves its token
    // Then: it is refused as not a bot token entry, and the keyring is never read
    #[tokio::test]
    async fn a_management_key_account_is_never_read_for_a_bot_token() {
        use crate::discord::editor::fixtures::FakeKeyring;
        use std::sync::atomic::Ordering;
        let account = "evorch-management-00000000000000000000000000000001";
        let keyring = FakeKeyring::with(account, "MTIzNDU2.abcdef.ghijklmnop");
        let failure = resolve_token(keyring.clone(), &reference(account))
            .await
            .unwrap_err();
        assert_eq!(failure, CredentialFailure::NotKeyringReference);
        assert_eq!(keyring.gets.load(Ordering::SeqCst), 0);
        assert_eq!(check_reference(&reference(account)), Err(failure));
        assert_eq!(check_reference(&reference("discord-bot")), Ok(()));
    }

    #[tokio::test]
    async fn the_referenced_account_resolves_and_never_prints() {
        let token = resolve_token(
            with_entry("discord-bot", "MTIzNDU2.abcdef.ghijklmnop"),
            &reference("discord-bot"),
        )
        .await
        .expect("resolves");
        assert_eq!(token.expose(), "MTIzNDU2.abcdef.ghijklmnop");
        assert_eq!(format!("{token:?}"), "BotToken(<redacted>)");
        assert_eq!(format!("{token:#?}"), "BotToken(<redacted>)");
    }

    #[tokio::test]
    async fn locked_missing_denied_and_unavailable_keyrings_each_stop_with_a_fixed_kind() {
        let cases: [(Arc<dyn CredentialStore>, CredentialFailure); 5] = [
            (with_entry("other", "x.y.z"), CredentialFailure::Missing),
            (
                Arc::new(Fake::Failing(|| CredentialError::KeychainLocked)),
                CredentialFailure::Locked,
            ),
            (
                Arc::new(Fake::Failing(|| CredentialError::KeychainCancelled)),
                CredentialFailure::Denied,
            ),
            (
                Arc::new(Fake::Failing(|| CredentialError::KeychainUnavailable {
                    detail: "secret-service entry evorch/discord-bot".into(),
                })),
                CredentialFailure::Unavailable,
            ),
            (
                Arc::new(Fake::Failing(|| CredentialError::Io {
                    detail: "disk".into(),
                })),
                CredentialFailure::Unavailable,
            ),
        ];
        for (store, expected) in cases {
            let failure = resolve_token(store, &reference("discord-bot"))
                .await
                .unwrap_err();
            assert_eq!(failure, expected);
            // The message is fixed text; it carries nothing of the platform's detail.
            let text = format!("{failure} {failure:?}");
            assert!(!text.contains("secret-service") && !text.contains("discord-bot"));
        }
    }

    #[tokio::test]
    async fn only_the_evorch_keyring_service_is_read() {
        let mut other_service = reference("discord-bot");
        other_service.service = "someone-else".into();
        assert_eq!(
            resolve_token(with_entry("discord-bot", "a.b.c"), &other_service)
                .await
                .unwrap_err(),
            CredentialFailure::NotKeyringReference
        );
    }

    #[tokio::test]
    async fn a_value_that_cannot_be_a_header_token_is_malformed_without_echoing_it() {
        for value in [
            "",
            " ",
            "Bot abc.def.ghi",
            "abc.def\n.ghi",
            "tökén.with.unicode",
            &"a".repeat(MAX_TOKEN_BYTES + 1),
        ] {
            let failure = resolve_token(with_entry("a", value), &reference("a"))
                .await
                .unwrap_err();
            assert_eq!(failure, CredentialFailure::Malformed, "{value:?}");
            assert!(!format!("{failure} {failure:?}").contains("abc.def"));
        }
    }
}

#[cfg(test)]
mod gated_tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    // Given: a connection revoked before the blocking task starts
    // When: the keyring is opened for it
    // Then: the open (the probe of the OS keyring) is not started and the answer is NotLive
    #[test]
    fn a_connection_that_is_gone_starts_no_probe() {
        let probes = AtomicUsize::new(0);
        let outcome = open_gated(Arc::new(|| false), |_| {
            probes.fetch_add(1, Ordering::SeqCst);
            Err(CredentialError::KeychainCancelled)
        });
        assert_eq!(outcome.err(), Some(GatedOpenFailure::NotLive));
        assert_eq!(probes.load(Ordering::SeqCst), 0);
    }

    // Given: a connection that is revoked while the probe is in flight (the keyring worker's
    //        gate refused it)
    // When: the probe answers cancelled
    // Then: that is NotLive, not a keyring that denied the person
    #[test]
    fn a_probe_refused_by_the_gate_is_not_a_keyring_failure() {
        let live = Arc::new(AtomicBool::new(true));
        let gate: sandbox::KeyringGate = {
            let live = live.clone();
            Arc::new(move || live.load(Ordering::SeqCst))
        };
        let outcome = open_gated(gate, |gate| {
            live.store(false, Ordering::SeqCst);
            assert!(!gate(), "the worker would be refused");
            Err(CredentialError::KeychainCancelled)
        });
        assert_eq!(outcome.err(), Some(GatedOpenFailure::NotLive));
    }

    // Given: a connection that stays live
    // When: the OS keyring is locked
    // Then: that stays a keyring failure
    #[test]
    fn a_locked_keyring_stays_a_keyring_failure() {
        let outcome = open_gated(Arc::new(|| true), |_| Err(CredentialError::KeychainLocked));
        assert_eq!(
            outcome.err(),
            Some(GatedOpenFailure::Keyring(CredentialFailure::Locked))
        );
    }
}
