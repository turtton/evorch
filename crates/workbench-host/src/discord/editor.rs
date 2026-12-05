//! What the owner does to the Discord binding of a project from Project settings: store, replace
//! and remove its bot token in the OS keyring, and name the bot a first save binds (ADR 0047 §5,
//! D-09, D-10).
//!
//! * **Keyring only.** The token goes to [`open_keyring`](super::credential::open_keyring)'s
//!   store and nowhere else: no file, no environment, and never a provider's slot.
//! * **Nothing is waited for under a lock.** The keyring (which can ask the person) and Discord
//!   are awaited with no settings writer lock and no ingress or state lock held. The target is
//!   read before the wait and read again right before the side effect; whatever moved in between
//!   (the binding, its account, the file that defines it, the connection that asked) ends the
//!   operation without a change.
//! * **The bot is named by Discord, not by the client.** The token is checked with
//!   `GET /users/@me` ([`super::identity`]) before it is stored. A project that already has a
//!   binding keeps its bot: a token of another bot is refused and the old value stays.
//! * Failures are fixed kinds. A token, a keyring detail or an answer of Discord is in none of them.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use config::DiscordId;
use sandbox::{CredentialStore, Secret};
use workbench_protocol::errors::ErrorCode;
use workbench_protocol::namespaces::auth::DiscordTokenState;

use super::credential::{BotToken, CredentialFailure, open_keyring};
use super::identity::{BotIdentity, IdentityFailure};
use super::target::{Target, TargetError};
use crate::issue_submission::VerifiedLocal;

/// How the OS keyring is opened. Production opens the system keyring; a test supplies a fake.
pub type KeyringOpener = Arc<
    dyn Fn() -> Pin<
            Box<dyn Future<Output = Result<Arc<dyn CredentialStore>, CredentialFailure>> + Send>,
        > + Send
        + Sync,
>;

/// The system keyring and nothing else.
pub fn system_keyring() -> KeyringOpener {
    Arc::new(|| Box::pin(open_keyring()))
}

/// Why a token operation or the resolution of a bot did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorError {
    /// The configuration cannot be read strictly, or the project's root cannot be resolved.
    Unreadable,
    /// More than one binding names the project, or another project's binding has the name a new
    /// one would get.
    Ambiguous,
    /// The keyring account is also named by another binding or a provider.
    AccountShared,
    /// The connection that asked is not a live verified local one any more.
    NotLive,
    /// The binding, its account or its defining file changed while the operation waited.
    Stale,
    /// The value is not something that can be a bot token.
    NotAToken,
    /// Discord did not name the owner of the token as a bot.
    Identity(IdentityFailure),
    /// The token is another bot's than the binding's.
    OtherBot,
    /// The keyring could not do it.
    Keyring(CredentialFailure),
}

impl EditorError {
    pub fn code(self) -> ErrorCode {
        match self {
            Self::Unreadable | Self::Keyring(_) => ErrorCode::StorageUnavailable,
            Self::Ambiguous | Self::AccountShared | Self::NotAToken | Self::OtherBot => {
                ErrorCode::InvalidRequest
            }
            Self::NotLive => ErrorCode::PermissionDenied,
            Self::Stale => ErrorCode::StaleRevision,
            Self::Identity(IdentityFailure::RateLimited | IdentityFailure::Unreachable) => {
                ErrorCode::Busy
            }
            Self::Identity(_) => ErrorCode::InvalidRequest,
        }
    }

    /// A fixed sentence for the person; it names a kind and what to do, never a value.
    pub fn message(self) -> &'static str {
        match self {
            Self::Unreadable => {
                "the configuration cannot be read; fix config.toml and open the screen again"
            }
            Self::Ambiguous => {
                "the configuration has more than one Discord binding for this project, or a name \
                 clash; fix it in the Config file"
            }
            Self::AccountShared => {
                "another Discord binding or a provider uses this keyring account, so it is not \
                 changed here; change it in the Config file or with the OS's own keyring tool"
            }
            Self::NotLive => "this needs the verified local connection that is no longer there",
            Self::Stale => {
                "the Discord settings changed while this was waiting; nothing was changed. Open \
                 the settings again"
            }
            Self::NotAToken => "that is not a Discord bot token",
            Self::Identity(IdentityFailure::Rejected) => "Discord does not accept that token",
            Self::Identity(IdentityFailure::Forbidden) => "Discord denied checking that token",
            Self::Identity(IdentityFailure::RateLimited) => {
                "Discord asked to slow down; try again in a moment"
            }
            Self::Identity(IdentityFailure::Unreachable) => {
                "Discord could not be reached to check the token; nothing was changed"
            }
            Self::Identity(IdentityFailure::NotABot) => "that token does not belong to a bot",
            Self::Identity(IdentityFailure::Unexpected | IdentityFailure::Unavailable) => {
                "Discord did not answer the token check as expected; nothing was changed"
            }
            Self::OtherBot => {
                "that token belongs to another bot than this project's binding; nothing was \
                 changed. To use another bot, edit the binding in the Config file"
            }
            Self::Keyring(CredentialFailure::Locked) => "the OS keyring is locked",
            Self::Keyring(CredentialFailure::Denied) => "the OS keyring request was denied",
            Self::Keyring(CredentialFailure::Missing) => {
                "no bot token is stored for this project; store one first"
            }
            Self::Keyring(CredentialFailure::Malformed) => {
                "the stored value is not a Discord bot token"
            }
            Self::Keyring(
                CredentialFailure::Unavailable | CredentialFailure::NotKeyringReference,
            ) => "the OS keyring is not available",
        }
    }
}

fn state_of(failure: CredentialFailure) -> DiscordTokenState {
    match failure {
        CredentialFailure::Locked => DiscordTokenState::Locked,
        CredentialFailure::Denied => DiscordTokenState::Denied,
        CredentialFailure::Missing => DiscordTokenState::Missing,
        CredentialFailure::Malformed => DiscordTokenState::Malformed,
        CredentialFailure::Unavailable | CredentialFailure::NotKeyringReference => {
            DiscordTokenState::Unavailable
        }
    }
}

impl From<TargetError> for EditorError {
    fn from(error: TargetError) -> Self {
        match error {
            TargetError::Unreadable | TargetError::RootUnavailable => Self::Unreadable,
            TargetError::Ambiguous | TargetError::NameTaken => Self::Ambiguous,
        }
    }
}

/// What the core last learned of each project's token, by canonical root. Never the token.
type Known = HashMap<PathBuf, (String, DiscordTokenState)>;

pub struct DiscordEditor {
    dir: PathBuf,
    identity: Arc<dyn BotIdentity>,
    keyring: KeyringOpener,
    known: Mutex<Known>,
}

impl DiscordEditor {
    pub fn new(dir: PathBuf, identity: Arc<dyn BotIdentity>, keyring: KeyringOpener) -> Arc<Self> {
        Arc::new(Self {
            dir,
            identity,
            keyring,
            known: Mutex::default(),
        })
    }

    /// The target of the project at `root` as the files say now. File I/O only.
    pub(crate) fn target(&self, root: &Path) -> Result<Target, EditorError> {
        Target::read(&self.dir, root).map_err(EditorError::from)
    }

    async fn read_target(&self, root: &Path) -> Result<Target, EditorError> {
        let (dir, root) = (self.dir.clone(), root.to_path_buf());
        tokio::task::spawn_blocking(move || Target::read(&dir, &root))
            .await
            .map_err(|_| EditorError::Unreadable)?
            .map_err(EditorError::from)
    }

    fn remember(&self, root: &Path, account: &str, state: DiscordTokenState) {
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(root.to_path_buf(), (account.to_owned(), state));
    }

    /// What the core knows of the token of `target`: `Unchecked` unless an operation of this core
    /// asked the keyring about this very account. It never reads the keyring.
    pub(crate) fn state(&self, target: &Target) -> DiscordTokenState {
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&target.root)
            .filter(|(account, _)| account == &target.account)
            .map_or(DiscordTokenState::Unchecked, |(_, state)| *state)
    }

    async fn open(&self) -> Result<Arc<dyn CredentialStore>, EditorError> {
        (self.keyring)().await.map_err(EditorError::Keyring)
    }

    /// The target is still the one an earlier reading named, and the connection that asked is
    /// still live: the last thing asked before a side effect.
    async fn still(
        &self,
        root: &Path,
        before: &Target,
        proof: &VerifiedLocal,
    ) -> Result<(), EditorError> {
        if !proof.is_live() {
            return Err(EditorError::NotLive);
        }
        let now = self.read_target(root).await?;
        if now.key() != before.key() {
            return Err(EditorError::Stale);
        }
        Ok(())
    }

    /// Store `value` as the bot token of the project at `root`, replacing what is stored.
    ///
    /// # Errors
    /// [`EditorError`]; the keyring and the configuration are as they were.
    pub async fn store(
        &self,
        root: &Path,
        value: Secret,
        proof: &VerifiedLocal,
    ) -> Result<(), EditorError> {
        if !proof.is_live() {
            return Err(EditorError::NotLive);
        }
        let target = self.read_target(root).await?;
        if target.account_shared {
            return Err(EditorError::AccountShared);
        }
        let token = BotToken::from_secret(value.clone()).map_err(|_| EditorError::NotAToken)?;
        let bot = self
            .identity
            .bot_of(&token)
            .await
            .map_err(EditorError::Identity)?;
        drop(token);
        if let Some(existing) = &target.existing
            && existing.bot_user_id != bot
        {
            return Err(EditorError::OtherBot);
        }
        let store = self.open().await?;
        self.still(root, &target, proof).await?;
        let account = target.account.clone();
        tokio::task::spawn_blocking(move || store.set(&account, &value))
            .await
            .map_err(|_| EditorError::Keyring(CredentialFailure::Unavailable))?
            .map_err(|error| EditorError::Keyring(CredentialFailure::from(&error)))?;
        self.remember(&target.root, &target.account, DiscordTokenState::Present);
        Ok(())
    }

    /// Remove the token under `confirmed`, which must still be the account of the project.
    ///
    /// # Errors
    /// [`EditorError`]; the keyring is as it was.
    pub async fn remove(
        &self,
        root: &Path,
        confirmed: &str,
        proof: &VerifiedLocal,
    ) -> Result<(), EditorError> {
        if !proof.is_live() {
            return Err(EditorError::NotLive);
        }
        let target = self.read_target(root).await?;
        if target.account_shared {
            return Err(EditorError::AccountShared);
        }
        if target.account != confirmed {
            return Err(EditorError::Stale);
        }
        let store = self.open().await?;
        self.still(root, &target, proof).await?;
        let account = target.account.clone();
        tokio::task::spawn_blocking(move || store.delete(&account))
            .await
            .map_err(|_| EditorError::Keyring(CredentialFailure::Unavailable))?
            .map_err(|error| EditorError::Keyring(CredentialFailure::from(&error)))?;
        self.remember(&target.root, &target.account, DiscordTokenState::Missing);
        Ok(())
    }

    /// Ask the keyring whether a token is stored for the project, which may make it ask the
    /// person, and remember the answer. The value is read and dropped.
    ///
    /// # Errors
    /// [`EditorError::Unreadable`] and its kin; a keyring that answers "locked" is an answer.
    pub async fn refresh(&self, root: &Path) -> Result<(), EditorError> {
        let target = self.read_target(root).await?;
        let state = match self.stored_token(&target).await {
            Ok(_) => DiscordTokenState::Present,
            Err(EditorError::Keyring(failure)) => state_of(failure),
            Err(other) => return Err(other),
        };
        self.remember(&target.root, &target.account, state);
        Ok(())
    }

    async fn stored_token(&self, target: &Target) -> Result<BotToken, EditorError> {
        let store = self.open().await?;
        let account = target.account.clone();
        let read = tokio::task::spawn_blocking(move || store.get(&account))
            .await
            .map_err(|_| EditorError::Keyring(CredentialFailure::Unavailable))?;
        match read {
            Ok(Some(secret)) => BotToken::from_secret(secret)
                .map_err(|_| EditorError::Keyring(CredentialFailure::Malformed)),
            Ok(None) => Err(EditorError::Keyring(CredentialFailure::Missing)),
            Err(error) => Err(EditorError::Keyring(CredentialFailure::from(&error))),
        }
    }

    /// The bot a first save binds: the owner of the token stored under the target's account, as
    /// Discord names it now. Waits for the keyring and for Discord, so the caller holds no lock.
    ///
    /// # Errors
    /// [`EditorError::Keyring`] when nothing usable is stored, [`EditorError::Identity`] when
    /// Discord does not name a bot.
    pub(crate) async fn resolve_bot(&self, target: &Target) -> Result<DiscordId, EditorError> {
        if target.account_shared {
            return Err(EditorError::AccountShared);
        }
        let token = match self.stored_token(target).await {
            Ok(token) => {
                self.remember(&target.root, &target.account, DiscordTokenState::Present);
                token
            }
            Err(error) => {
                if let EditorError::Keyring(failure) = error {
                    self.remember(&target.root, &target.account, state_of(failure));
                }
                return Err(error);
            }
        };
        self.identity
            .bot_of(&token)
            .await
            .map_err(EditorError::Identity)
    }
}

#[cfg(test)]
pub(crate) mod fixtures;
#[cfg(test)]
mod tests;
