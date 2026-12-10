//! Fakes for the Discord token operations and the form that uses them: a keyring that counts its
//! writes, a Discord that names the owner of a token from a table, a project with a root on disk
//! and a verified local connection that can be revoked. None of it is a real keyring, a real
//! Discord or a real token.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use config::DiscordId;
use sandbox::{CredentialError, CredentialStore, Secret};
use tokio::sync::Notify;

use super::{DiscordEditor, KeyringOpener};
use crate::discord::credential::{BotToken, CredentialFailure, GatedOpenFailure};
use crate::discord::identity::{BotIdentity, IdentityFailure};
use crate::issue_submission::VerifiedLocal;

pub(crate) const BOT: &str = "300";
pub(crate) const OTHER_BOT: &str = "301";
pub(crate) const TOKEN: &str = "fixture-token-AAAA.bbbb.cccc";
pub(crate) const OTHER_TOKEN: &str = "fixture-token-ZZZZ.yyyy.xxxx";

/// A keyring in memory. Every write and delete is counted.
#[derive(Default)]
pub(crate) struct FakeKeyring {
    pub(crate) entries: Mutex<HashMap<String, String>>,
    pub(crate) sets: AtomicUsize,
    pub(crate) deletes: AtomicUsize,
    pub(crate) gets: AtomicUsize,
    pub(crate) opens: AtomicUsize,
    /// Makes the next read tell the test it is in (first sender) and wait for it to go on (the
    /// receiver), the way a keyring that asks the person does.
    pub(crate) hold_get:
        Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    /// Fails opening, as a locked or missing keyring does.
    pub(crate) open_failure: Mutex<Option<CredentialFailure>>,
    /// The next opening says it is in (`open_entered`) and waits for `open_release`.
    pub(crate) hold_open: std::sync::atomic::AtomicBool,
    pub(crate) open_entered: Notify,
    pub(crate) open_release: Notify,
}

impl FakeKeyring {
    pub(crate) fn with(account: &str, value: &str) -> Arc<Self> {
        let keyring = Arc::new(Self::default());
        keyring
            .entries
            .lock()
            .unwrap()
            .insert(account.into(), value.into());
        keyring
    }

    pub(crate) fn value(&self, account: &str) -> Option<String> {
        self.entries.lock().unwrap().get(account).cloned()
    }

    pub(crate) fn writes(&self) -> usize {
        self.sets.load(Ordering::SeqCst) + self.deletes.load(Ordering::SeqCst)
    }

    pub(crate) fn opener(self: &Arc<Self>) -> KeyringOpener {
        let keyring = self.clone();
        Arc::new(move |_proof| {
            let keyring = keyring.clone();
            Box::pin(async move {
                keyring.opens.fetch_add(1, Ordering::SeqCst);
                if keyring.hold_open.swap(false, Ordering::SeqCst) {
                    keyring.open_entered.notify_one();
                    keyring.open_release.notified().await;
                }
                if let Some(failure) = *keyring.open_failure.lock().unwrap() {
                    return Err(GatedOpenFailure::Keyring(failure));
                }
                Ok(keyring as Arc<dyn CredentialStore>)
            })
        })
    }
}

impl CredentialStore for FakeKeyring {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        if let Some((entered, release)) = self.hold_get.lock().unwrap().take() {
            entered.send(()).unwrap();
            release.recv().unwrap();
        }
        Ok(self.value(key).map(Secret::from))
    }
    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.sets.fetch_add(1, Ordering::SeqCst);
        self.entries
            .lock()
            .unwrap()
            .insert(key.into(), value.expose().into());
        Ok(())
    }
    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        self.entries.lock().unwrap().remove(key);
        Ok(())
    }
}

/// Discord's answer to `GET /users/@me`, by token. A token the table does not know is rejected
/// (401). A gate makes the answer wait for the test.
#[derive(Default)]
pub(crate) struct FakeIdentity {
    pub(crate) owners: Mutex<HashMap<String, Result<String, IdentityFailure>>>,
    pub(crate) calls: AtomicUsize,
    pub(crate) entered: Notify,
    pub(crate) release: Notify,
    pub(crate) gated: Mutex<bool>,
    /// The tokens Discord was asked about, in order.
    pub(crate) seen: Mutex<Vec<String>>,
}

impl FakeIdentity {
    pub(crate) fn knowing(token: &str, owner: &str) -> Arc<Self> {
        let identity = Arc::new(Self::default());
        identity.owns(token, Ok(owner));
        identity
    }

    pub(crate) fn owns(&self, token: &str, owner: Result<&str, IdentityFailure>) {
        self.owners
            .lock()
            .unwrap()
            .insert(token.into(), owner.map(str::to_owned));
    }

    /// The next answers wait until [`Self::release`] is notified; [`Self::entered`] says one
    /// arrived.
    pub(crate) fn gate(&self) {
        *self.gated.lock().unwrap() = true;
    }
}

#[async_trait::async_trait]
impl BotIdentity for FakeIdentity {
    async fn bot_of(&self, token: &BotToken) -> Result<DiscordId, IdentityFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(token.expose().to_owned());
        if *self.gated.lock().unwrap() {
            self.entered.notify_one();
            self.release.notified().await;
        }
        let answer = self
            .owners
            .lock()
            .unwrap()
            .get(token.expose())
            .cloned()
            .unwrap_or(Err(IdentityFailure::Rejected));
        answer.map(|id| DiscordId::try_from(id).expect("a fixture ID"))
    }
}

/// A project root and a configuration directory on disk, and an editor over them.
pub(crate) struct Fixture {
    pub(crate) config: tempfile::TempDir,
    pub(crate) project: tempfile::TempDir,
    pub(crate) keyring: Arc<FakeKeyring>,
    pub(crate) identity: Arc<FakeIdentity>,
    pub(crate) editor: Arc<DiscordEditor>,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        Self::with(
            Arc::new(FakeKeyring::default()),
            FakeIdentity::knowing(TOKEN, BOT),
        )
    }

    pub(crate) fn with(keyring: Arc<FakeKeyring>, identity: Arc<FakeIdentity>) -> Self {
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let editor = DiscordEditor::new(
            config.path().to_path_buf(),
            identity.clone(),
            keyring.opener(),
        );
        Self {
            config,
            project,
            keyring,
            identity,
            editor,
        }
    }

    pub(crate) fn root(&self) -> PathBuf {
        self.project.path().to_path_buf()
    }

    pub(crate) fn config_file(&self) -> PathBuf {
        self.config.path().join("config.toml")
    }

    pub(crate) fn config_text(&self) -> String {
        std::fs::read_to_string(self.config_file()).unwrap_or_default()
    }

    /// A hand-written binding of this project with its own name and account.
    pub(crate) fn write_binding(&self, name: &str, account: &str, bot: &str) {
        std::fs::write(
            self.config_file(),
            binding_text(&self.root(), name, account, bot, "thread-1", "200"),
        )
        .unwrap();
    }
}

pub(crate) fn binding_text(
    root: &std::path::Path,
    name: &str,
    account: &str,
    bot: &str,
    thread: &str,
    channel: &str,
) -> String {
    format!(
        "[discord.bindings.{name}]\nproject_root = \"{}\"\nbot_user_id = \"{bot}\"\nintake_thread = \"{thread}\"\n[discord.bindings.{name}.credential]\ntype = \"keyring\"\nservice = \"evorch\"\naccount = \"{account}\"\n[discord.bindings.{name}.guilds.100.channels.{channel}]\n",
        root.display()
    )
}

/// A live verified local connection, and the lease that revokes it.
pub(crate) fn local_proof() -> (VerifiedLocal, workbench_authority::test_support::Lease) {
    use workbench_authority::{IngressContext, test_support};
    use workbench_protocol::{
        envelope::{Provenance, Surface},
        ids::ClientId,
    };
    let (authority, lease) = test_support::local();
    let person = Provenance::human(Surface::Desktop, ClientId::new("operator").unwrap());
    let proof = crate::issue_submission::verified_local(&IngressContext::new(person, authority))
        .expect("a verified local connection");
    (proof, lease)
}

impl FakeKeyring {
    /// The next read waits inside the keyring: the first value says it is there, and sending on
    /// the second lets it go on.
    pub(crate) fn hold_next_get(
        &self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *self.hold_get.lock().unwrap() = Some((entered_tx, release_rx));
        (entered_rx, release_tx)
    }
}

impl Fixture {
    /// How often the keyring was opened, read and written and Discord was asked, so far.
    pub(crate) fn counts(&self) -> (usize, usize, usize, usize) {
        (
            self.keyring.opens.load(Ordering::SeqCst),
            self.keyring.gets.load(Ordering::SeqCst),
            self.identity.calls.load(Ordering::SeqCst),
            self.keyring.writes(),
        )
    }
}

impl FakeKeyring {
    /// Take back a hold on the next read that the test does not use.
    pub(crate) fn hold_next_get_cancel(&self) {
        self.hold_get.lock().unwrap().take();
    }
}
