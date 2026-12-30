use super::*;
use std::sync::{Weak, atomic::AtomicUsize, atomic::Ordering};
use tokio::sync::mpsc;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

/// A credential store in memory.
#[derive(Default)]
struct Memory(Mutex<std::collections::HashMap<String, String>>);

impl CredentialStore for Memory {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        Ok(guarded(&self.0).get(key).cloned().map(Secret::from))
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        guarded(&self.0).insert(key.into(), value.expose().into());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        guarded(&self.0).remove(key);
        Ok(())
    }
}

/// The lines logged on this thread, one message each.
struct Logs(mpsc::UnboundedReceiver<String>);

#[derive(Clone)]
struct Line(mpsc::UnboundedSender<String>);

impl std::io::Write for Line {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let _ = self.0.send(String::from_utf8_lossy(bytes).into_owned());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    /// Captures what this thread logs while the guard lives. The tasks of a current-thread
    /// runtime run on it.
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let (sender, lines) = mpsc::unbounded_channel();
        let writer = Line(sender);
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (Self(lines), tracing::subscriber::set_default(subscriber))
    }

    async fn code(&mut self) -> String {
        let line = self.0.recv().await.expect("the subscriber lives");
        assert!(line.contains(CODEX_DRAFT_LOG_TARGET), "{line}");
        line
    }

    fn silent(&mut self) -> bool {
        self.0.try_recv().is_err()
    }
}

struct Issuer {
    server: MockServer,
    revoked: mpsc::UnboundedReceiver<String>,
    revokes: Arc<AtomicUsize>,
}

impl Issuer {
    /// Answers each revoke after `delay`.
    async fn start(delay: std::time::Duration) -> Self {
        let server = MockServer::start().await;
        let (sender, revoked) = mpsc::unbounded_channel();
        let revokes = Arc::new(AtomicUsize::new(0));
        let count = revokes.clone();
        Mock::given(method("POST"))
            .and(path("/api/accounts/oauth/revoke"))
            .respond_with(move |request: &Request| {
                count.fetch_add(1, Ordering::SeqCst);
                let _ = sender.send(String::from_utf8_lossy(&request.body).into_owned());
                ResponseTemplate::new(200).set_delay(delay)
            })
            .mount(&server)
            .await;
        Self {
            server,
            revoked,
            revokes,
        }
    }

    fn requests(&self) -> usize {
        self.revokes.load(Ordering::SeqCst)
    }
}

/// A sign-in held in memory, the way the flow of a draft makes it.
fn held(tasks: &AreaTasks, issuer: &Issuer) -> (Box<HeldCodex>, Weak<HeldStore>, Arc<Memory>) {
    let url = issuer.server.uri();
    let store = Arc::new(HeldStore::new("login-u5"));
    let record = serde_json::json!({
        "issuer": url,
        "client_id": "issued-client",
        "subject": "user-1",
        "tokens": {
            "access_token": "access-0",
            "refresh_token": "refresh-0",
            "scopes": ["chatgpt.tokens.use.direct"],
            "expires_at": 4_000_000_000_u64,
        },
    });
    store
        .set(store.key(), &Secret::from(record.to_string()))
        .unwrap();
    let options = FactoryOptions {
        auth_base_url_override: Some(url),
        ..FactoryOptions::default()
    };
    let siwc = options.codex_account(store.clone(), store.key()).unwrap();
    let weak = Arc::downgrade(&store);
    let real = Arc::new(Memory::default());
    let held = HeldCodex::new(
        HeldParts {
            siwc: Arc::new(siwc),
            store,
            real_store: real.clone(),
            options,
        },
        tasks.clone(),
    );
    (Box::new(held), weak, real)
}

/// Waits for the task that held the store to be gone. A drop has no signal of its own; each turn
/// yields to that task, and a hang is the runner's to end.
async fn released(store: &Weak<HeldStore>) {
    while store.strong_count() > 0 {
        tokio::task::yield_now().await;
    }
}

fn tasks() -> AreaTasks {
    AreaTasks::new(tokio::runtime::Handle::current())
}

const NEVER: std::time::Duration = std::time::Duration::from_secs(3600);

// Given: the store of one draft login / When: asked for another key / Then: it holds nothing and
// takes nothing for it
#[test]
fn a_held_store_answers_for_its_own_key_only() {
    let store = HeldStore::new("login-1");
    let other = HeldStore::new("login-2");
    assert_ne!(store.key(), other.key());
    let value = Secret::from("v".to_owned());
    store.set(store.key(), &value).unwrap();
    assert!(store.set(other.key(), &value).is_err());
    assert!(store.delete(other.key()).is_err());
    assert!(store.get(other.key()).unwrap().is_none());
    assert_eq!(store.get(store.key()).unwrap().unwrap().expose(), "v");
    store.delete(store.key()).unwrap();
    assert!(store.get(store.key()).unwrap().is_none());
}

// Given: a guard / When: cancel, hold and rearm come in each order / Then: a cancel forbids what
// follows it, and a cancel after the hold is told of the held sign-in
#[test]
fn a_cancel_is_ordered_with_the_hold_and_the_rearm() {
    let cancelled = DraftLoginGuard::default();
    assert_eq!(cancelled.cancel(|before| before), Before::Open);
    assert!(cancelled.is_cancelled());
    let mut rearmed = false;
    assert!(!cancelled.rearm_with(&mut || {
        rearmed = true;
        true
    }));
    assert!(!rearmed);
    assert_eq!(
        cancelled.settle_hold("sign-in", |_| (true, ())),
        Err("sign-in")
    );
    assert_eq!(cancelled.cancel(|before| before), Before::Cancelled);

    let held = DraftLoginGuard::default();
    assert!(held.rearm_with(&mut || true));
    // A hold that did not keep leaves the login as it was.
    assert_eq!(held.settle_hold("a", |_| (false, ())), Ok((false, ())));
    assert_eq!(held.settle_hold("b", |_| (true, ())), Ok((true, ())));
    assert!(!held.is_cancelled());
    assert_eq!(held.cancel(|before| before), Before::Held);
}

// Given: a held sign-in / When: dropped unsaved / Then: its refresh token is revoked in the
// background, the real store is not touched and the memory store is released
#[tokio::test]
async fn a_dropped_sign_in_is_revoked() {
    let mut issuer = Issuer::start(std::time::Duration::ZERO).await;
    let tasks = tasks();
    let (held, store, real) = held(&tasks, &issuer);

    drop(held);

    assert!(issuer.revoked.recv().await.unwrap().contains("refresh-0"));
    released(&store).await;
    assert!(guarded(&real.0).is_empty());
}

// Given: a held sign-in / When: saved / Then: the real store has it under the account chosen for
// it and nothing is revoked
#[tokio::test]
async fn a_committed_sign_in_is_not_revoked() {
    let issuer = Issuer::start(std::time::Duration::ZERO).await;
    let tasks = tasks();
    let (held, store, real) = held(&tasks, &issuer);
    let account = held.target_account().unwrap().to_owned();
    assert!(account.starts_with("evorch-codex-"));

    tokio::task::spawn_blocking(move || held.commit("any name"))
        .await
        .unwrap()
        .unwrap();

    assert!(guarded(&real.0).contains_key(&account));
    assert_eq!(store.strong_count(), 0);
    assert_eq!((tasks.active(), issuer.requests()), (0, 0));
}

// Given: a host that is stopping, or a task table with no room / When: a held sign-in is dropped /
// Then: no revoke is started, the skip is logged and the store is released at once
#[tokio::test]
async fn a_revoke_that_cannot_start_is_skipped() {
    let issuer = Issuer::start(std::time::Duration::ZERO).await;
    let (mut logs, _guard) = Logs::capture();

    let stopping = tasks();
    let (sign_in, store, _) = held(&stopping, &issuer);
    stopping.request_stop();
    drop(sign_in);
    assert_eq!(store.strong_count(), 0);
    let line = logs.code().await;
    assert!(
        line.contains("revoke_skipped") && line.contains("stopping"),
        "{line}"
    );

    let full = tasks();
    while full
        .spawn("filler", |mut stop| async move {
            stop.stopped().await;
            Ok(())
        })
        .is_ok()
    {}
    let (sign_in, store, _) = held(&full, &issuer);
    drop(sign_in);
    assert_eq!(store.strong_count(), 0);
    let line = logs.code().await;
    assert!(
        line.contains("revoke_skipped") && line.contains("refused"),
        "{line}"
    );

    assert_eq!(issuer.requests(), 0);
    assert!(logs.silent());
    full.shutdown().await.unwrap();
}

// Given: a revoke that waits for its answer / When: the tasks are told to stop / Then: it is
// given up without the answer and the store is released
#[tokio::test]
async fn a_revoke_under_way_is_abandoned_at_a_stop() {
    let mut issuer = Issuer::start(NEVER).await;
    let (mut logs, _guard) = Logs::capture();
    let tasks = tasks();
    let (sign_in, store, _) = held(&tasks, &issuer);
    drop(sign_in);
    issuer.revoked.recv().await.unwrap();

    tasks.request_stop();

    let line = logs.code().await;
    assert!(line.contains("revoke_abandoned"), "{line}");
    released(&store).await;
    tasks.shutdown().await.unwrap();
}
