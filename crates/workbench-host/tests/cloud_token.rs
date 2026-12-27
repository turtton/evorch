//! The cloud provider token of the `auth` area through the production command path (ADR 0056
//! §8): who may use it, what the store holds, and that the value leaves neither the store nor the
//! call that carried it.
#![cfg(unix)]

mod common;

use std::{
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use core_instance::ConfigIdentity;
use sandbox::{CredentialError, CredentialStore, FileCredentialStore, KeyringGate, Secret};
use tokio::sync::Notify;
use workbench_authority::{IngressContext, TransportAuthority, test_support};
use workbench_host::{
    CommandHost,
    areas::{
        AreaTasks, Areas,
        auth::{AuthArea, AuthParts, LoginFailure, LoginFlow, LoginStarter},
    },
    commands::CommandService,
};
use workbench_protocol::{
    WorkbenchError,
    commands::{Command, CommandDisposition, CommandReply, CommandResult},
    envelope::{Provenance, Surface},
    errors::ErrorCode,
    events::{Subscribe, SubscriptionScope, UiEvent},
    ids::{ClientId, OperationId, RequestId, SessionId},
    namespaces::{auth::*, projection::ProjectionQuery},
    operation::OperationState,
    queries::{Query, QueryReply},
};

const SENTINEL: &str = "SENTINEL-cloud-8c1f4e07b2";
const CONFIG: &str = "version = 3\n\
[providers.key]\n\
type = 'openai-compatible'\n\
base_url = 'https://llm.example.invalid/v1'\n\
credential = { type = 'keyring', service = 'evorch', account = 'key-acct' }\n\
models = ['m']\n\
default_model = 'm'\n";

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;
    fn make_writer(&'a self) -> Logs {
        self.clone()
    }
}

/// Everything this process logs. Global, not per thread: the store is used on blocking threads.
fn logs() -> Logs {
    static LOGS: OnceLock<Logs> = OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Logs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("no other subscriber");
        logs
    })
    .clone()
}

/// Holds calls of one kind, as a keychain that waits for its person would.
#[derive(Default)]
struct Hold {
    held: Mutex<bool>,
    released: Condvar,
    entered: Notify,
}

impl Hold {
    fn hold(&self) {
        *self.held.lock().unwrap() = true;
    }

    fn release(&self) {
        *self.held.lock().unwrap() = false;
        self.released.notify_all();
    }

    fn pass(&self) {
        let mut held = self.held.lock().unwrap();
        if *held {
            self.entered.notify_one();
        }
        while *held {
            held = self.released.wait(held).unwrap();
        }
    }
}

/// The product's file store with a spy and levers around it. The gated calls are the cloud
/// token's; the ungated ones are every other credential operation's.
struct Store {
    inner: FileCredentialStore,
    calls: Mutex<Vec<(&'static str, String)>>,
    plain_set: Hold,
    gated: Hold,
    /// The next gated call fails with this once its gate let it through.
    fail: Mutex<Option<CredentialError>>,
    /// Ends the human's connection right after the gate let the next gated call through.
    revoke_after_gate: Mutex<Option<test_support::Lease>>,
}

impl Store {
    fn record(&self, call: &'static str, key: &str) {
        self.calls.lock().unwrap().push((call, key.to_owned()));
    }

    fn count(&self, call: &str) -> usize {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|(name, _)| *name == call).count()
    }

    fn wait_then_ask(&self, gate: &KeyringGate) -> Result<(), CredentialError> {
        self.gated.pass();
        if !gate() {
            return Err(CredentialError::KeychainCancelled);
        }
        if let Some(lease) = self.revoke_after_gate.lock().unwrap().take() {
            lease.revoke();
        }
        match self.fail.lock().unwrap().take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl CredentialStore for Store {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        self.record("get", key);
        self.inner.get(key)
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.record("set", key);
        self.plain_set.pass();
        self.inner.set(key, value)
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.record("delete", key);
        self.inner.delete(key)
    }

    fn get_gated(&self, key: &str, gate: &KeyringGate) -> Result<Option<Secret>, CredentialError> {
        self.wait_then_ask(gate)?;
        self.record("get_gated", key);
        self.inner.get(key)
    }

    fn set_gated(
        &self,
        key: &str,
        value: &Secret,
        gate: &KeyringGate,
    ) -> Result<(), CredentialError> {
        self.wait_then_ask(gate)?;
        self.record("set_gated", key);
        self.inner.set(key, value)
    }

    fn delete_gated(&self, key: &str, gate: &KeyringGate) -> Result<(), CredentialError> {
        self.wait_then_ask(gate)?;
        self.record("delete_gated", key);
        self.inner.delete(key)
    }
}

struct NoLogin;

impl LoginStarter for NoLogin {
    fn begin(&self, _: LoginMethod, _: &str) -> Result<Arc<dyn LoginFlow>, LoginFailure> {
        Err(LoginFailure::Unavailable)
    }
}

/// A verified local human on a connection the test can end.
struct Human {
    context: IngressContext,
    provenance: Provenance,
    lease: test_support::Lease,
}

fn human() -> Human {
    let (authority, lease) = test_support::local();
    let provenance = Provenance::human(Surface::Desktop, ClientId::new("desktop-1").unwrap());
    Human {
        context: IngressContext::new(provenance.clone(), authority),
        provenance,
        lease,
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    host: CommandHost,
    auth: AuthArea,
    store: Arc<Store>,
    events: workbench_host::subscriptions::Subscription,
    /// Everything answered and published, for the sentinel.
    seen: Mutex<Vec<String>>,
    requests: AtomicUsize,
}

impl Fixture {
    fn new() -> Self {
        logs();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), CONFIG).unwrap();
        let inner = FileCredentialStore::open(dir.path().join("credentials")).unwrap();
        inner
            .set("other-acct", &Secret::from("other-value".to_owned()))
            .unwrap();
        let store = Arc::new(Store {
            inner,
            calls: Mutex::default(),
            plain_set: Hold::default(),
            gated: Hold::default(),
            fail: Mutex::default(),
            revoke_after_gate: Mutex::default(),
        });
        let service = CommandService::new(common::runtime(), tokio::runtime::Handle::current());
        let host = CommandHost::new(service);
        let source = host.projection().source("auth").unwrap();
        let auth = AuthArea::with_parts(AuthParts {
            config_dir: dir.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            credentials: store.clone(),
            tasks: AreaTasks::new(tokio::runtime::Handle::current()),
            source,
            starter: Arc::new(NoLogin),
            login_timeout: std::time::Duration::from_secs(3600),
            claude_sdk: workbench_host::areas::auth::ClaudeSdk::product(
                dir.path().to_path_buf(),
                sandbox::SpawnLedger::new(),
            ),
        });
        let host = host.with_areas(Areas {
            auth: auth.clone(),
            ..Default::default()
        });
        let events = host
            .projection()
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .unwrap();
        Self {
            dir,
            host,
            auth,
            store,
            events,
            seen: Mutex::default(),
            requests: AtomicUsize::new(0),
        }
    }

    fn see(&self, value: impl std::fmt::Debug) {
        self.seen.lock().unwrap().push(format!("{value:?}"));
    }

    fn send(
        &mut self,
        command: AuthCommand,
        provenance: &Provenance,
        context: &IngressContext,
    ) -> Result<CommandReply, WorkbenchError> {
        let n = self.requests.fetch_add(1, Ordering::SeqCst);
        let session = SessionId::new("session").unwrap();
        let request = RequestId::new(format!("request-{n}")).unwrap();
        let (reply, _) = self.host.handle_verified_request_preparing_archive(
            &session,
            &request,
            Command::Auth(command),
            provenance.clone(),
            Some(context),
        );
        self.see(&reply);
        let receipt = self.host.handle_query(
            &session,
            &Query::Projection(ProjectionQuery::GetCommandReceipt {
                request_id: request,
            }),
            provenance,
        );
        self.see(&receipt);
        reply
    }

    fn run(&mut self, command: AuthCommand, human: &Human) -> Result<CommandReply, WorkbenchError> {
        self.send(command, &human.provenance.clone(), &human.context.clone())
    }

    fn accept(&mut self, command: AuthCommand, human: &Human) -> AuthOperationView {
        let result = self.run(command, human).unwrap().result;
        match *result.expect("a result") {
            CommandResult::Auth(AuthResult::Operation(view)) => view,
            other => panic!("{other:?}"),
        }
    }

    async fn settled(&self, id: &str) -> AuthOperationView {
        let view = self.auth.wait_operation(&op(id)).await.unwrap();
        self.see(&view);
        view
    }

    async fn ready(&self, id: &str) {
        let view = self.settled(id).await;
        assert_eq!(view.operation.state, OperationState::Ready, "{view:?}");
    }

    async fn failed(&self, id: &str, code: ErrorCode) -> String {
        let view = self.settled(id).await;
        assert_eq!(
            view.operation.state,
            OperationState::Failed { code },
            "{view:?}"
        );
        view.message.unwrap()
    }

    fn query(
        &self,
        query: AuthQuery,
        provenance: &Provenance,
        context: Option<&IngressContext>,
    ) -> Result<AuthReply, WorkbenchError> {
        let session = SessionId::new("session").unwrap();
        let reply =
            self.host
                .handle_verified_query(&session, &Query::Auth(query), provenance, context);
        self.see(&reply);
        reply.map(|reply| match reply {
            QueryReply::Auth(reply) => reply,
            other => panic!("{other:?}"),
        })
    }

    fn state(&self) -> CloudTokenState {
        let human = human();
        let query = AuthQuery::GetCloudCredential {
            provider: CloudProvider::Fly,
        };
        match self.query(query, &human.provenance, Some(&human.context)) {
            Ok(AuthReply::CloudCredential(credential)) => credential.state,
            other => panic!("{other:?}"),
        }
    }

    /// The events up to the completion of `count` operations: how many of them said that the
    /// cloud credential changed.
    async fn cloud_events(&mut self, count: usize) -> usize {
        let (mut completed, mut cloud) = (0, 0);
        while completed < count {
            let envelope = self.events.recv().await.expect("the subscription is open");
            self.see(&envelope.event);
            match envelope.event {
                UiEvent::Auth(AuthEvent::CloudCredentialChanged { .. }) => cloud += 1,
                UiEvent::Auth(AuthEvent::AuthOperationCompleted { .. }) => completed += 1,
                _ => {}
            }
        }
        cloud
    }

    fn credentials_dir(&self) -> PathBuf {
        self.dir.path().join("credentials")
    }

    /// The key the CLI would use for this config directory.
    fn key(&self) -> String {
        let identity = ConfigIdentity::new(self.dir.path()).unwrap();
        format!("evorch-cloud-fly-{}", &identity.identity()[..32])
    }

    /// The store as a process that opens it next would see it.
    fn stored(&self, key: &str) -> Option<String> {
        FileCredentialStore::open(self.credentials_dir())
            .unwrap()
            .get(key)
            .unwrap()
            .map(|secret| secret.expose().to_owned())
    }

    fn assert_not_leaked(&self) {
        for line in self.seen.lock().unwrap().iter() {
            assert!(!line.contains(SENTINEL), "{line}");
        }
        let log = String::from_utf8_lossy(&logs().0.lock().unwrap()).into_owned();
        assert!(!log.contains(SENTINEL));
        let mut pending = vec![self.dir.path().to_path_buf()];
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                pending.extend(std::fs::read_dir(path).unwrap().map(|e| e.unwrap().path()));
            } else if path != self.credentials_dir().join("credentials.json") {
                let bytes = std::fs::read(&path).unwrap();
                assert!(
                    !String::from_utf8_lossy(&bytes).contains(SENTINEL),
                    "{path:?}"
                );
            }
        }
    }
}

fn store_token(id: &str, value: &str) -> AuthCommand {
    AuthCommand::StoreCloudToken(StoreCloudToken {
        operation_id: op(id),
        provider: CloudProvider::Fly,
        value: SecretValue::new(value),
    })
}

fn remove_token(id: &str) -> AuthCommand {
    AuthCommand::RemoveCloudToken(RemoveCloudToken {
        operation_id: op(id),
        provider: CloudProvider::Fly,
    })
}

fn refresh(id: &str) -> AuthCommand {
    AuthCommand::RefreshCloudCredential(RefreshCloudCredential {
        operation_id: op(id),
        provider: CloudProvider::Fly,
    })
}

fn save_key(id: &str) -> AuthCommand {
    AuthCommand::SaveApiKey(SaveApiKey {
        operation_id: op(id),
        profile: "key".into(),
        value: SecretValue::new("provider-value"),
    })
}

// Given: a verified local human / When: a token is stored / Then: the change is announced, the
// state is set, and the store holds the trimmed value under the CLI's key beside the others.
#[tokio::test]
async fn storing_puts_the_token_under_the_cli_key() {
    let mut fixture = Fixture::new();
    let human = human();
    let view = fixture.accept(store_token("store", &format!("  {SENTINEL}  ")), &human);
    assert_eq!(view.kind, AuthOperationKind::StoreCloudToken);
    assert_eq!(view.operation.state, OperationState::Pending);
    fixture.ready("store").await;
    assert_eq!(fixture.cloud_events(1).await, 1);
    assert_eq!(fixture.state(), CloudTokenState::Set);
    assert_eq!(fixture.stored(&fixture.key()).as_deref(), Some(SENTINEL));
    assert_eq!(fixture.stored("other-acct").as_deref(), Some("other-value"));
    fixture.assert_not_leaked();
}

// Given: a stored token, then none / When: it is removed each time / Then: both succeed and the
// state is unset.
#[tokio::test]
async fn removing_is_done_whether_or_not_a_token_is_there() {
    let mut fixture = Fixture::new();
    let human = human();
    fixture.accept(store_token("store", SENTINEL), &human);
    fixture.ready("store").await;
    for id in ["remove", "again"] {
        fixture.accept(remove_token(id), &human);
        fixture.ready(id).await;
        assert_eq!(fixture.state(), CloudTokenState::Unset);
        assert_eq!(fixture.stored(&fixture.key()), None);
    }
    assert_eq!(fixture.stored("other-acct").as_deref(), Some("other-value"));
}

// Given: a state nobody asked for / When: it is refreshed with no token, with one, and against a
// failing store / Then: unchecked, unset, set, then unavailable with fixed words, also when the
// human left after the store's gate let the call through.
#[tokio::test]
async fn refreshing_reads_the_store_and_reports_its_failure() {
    let mut fixture = Fixture::new();
    let person = human();
    assert_eq!(fixture.state(), CloudTokenState::Unchecked);
    assert_eq!(fixture.store.count("get_gated"), 0);
    fixture.accept(refresh("unset"), &person);
    fixture.ready("unset").await;
    assert_eq!(fixture.state(), CloudTokenState::Unset);

    fixture
        .store
        .inner
        .set(&fixture.key(), &Secret::from(SENTINEL.to_owned()))
        .unwrap();
    fixture.accept(refresh("set"), &person);
    fixture.ready("set").await;
    assert_eq!(fixture.state(), CloudTokenState::Set);

    *fixture.store.fail.lock().unwrap() = Some(CredentialError::KeychainLocked);
    fixture.accept(refresh("failing"), &person);
    let message = fixture
        .failed("failing", ErrorCode::StorageUnavailable)
        .await;
    assert_eq!(message, "the credential store could not be used");
    assert_eq!(fixture.state(), CloudTokenState::Unavailable);

    fixture.accept(refresh("back"), &person);
    fixture.ready("back").await;
    let leaving = human();
    *fixture.store.fail.lock().unwrap() = Some(CredentialError::KeychainUnavailable {
        detail: SENTINEL.to_owned(),
    });
    fixture.accept(refresh("left"), &leaving);
    *fixture.store.revoke_after_gate.lock().unwrap() = Some(leaving.lease);
    fixture.failed("left", ErrorCode::StorageUnavailable).await;
    assert_eq!(fixture.state(), CloudTokenState::Unavailable);
    fixture.assert_not_leaked();
}

// Given: a set token / When: callers without a verified local human ask / Then: the cloud query
// and commands are refused while the other auth reads answer as before.
#[tokio::test]
async fn only_a_verified_local_human_reaches_the_cloud_token() {
    let mut fixture = Fixture::new();
    let person = human();
    fixture.accept(store_token("store", SENTINEL), &person);
    fixture.ready("store").await;

    let query = AuthQuery::GetCloudCredential {
        provider: CloudProvider::Fly,
    };
    let desktop = workbench_host::provenance::local_desktop();
    let (principal, _web_lease) = test_support::web(
        "web-human",
        tokio::time::Instant::now() + std::time::Duration::from_secs(3600),
    );
    let web = IngressContext::new(
        common::web(),
        TransportAuthority::from_web_context(Some(&principal)),
    );
    for (provenance, context) in [(desktop.clone(), None), (common::web(), Some(&web))] {
        let refused = fixture
            .query(query.clone(), &provenance, context)
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::PermissionDenied);
    }
    assert_eq!(fixture.state(), CloudTokenState::Set);
    for other in [
        AuthQuery::GetCredentialStatus {},
        AuthQuery::ListAuthOperations {},
    ] {
        fixture.query(other, &desktop, None).unwrap();
    }
    for command in [
        store_token("web-store", SENTINEL),
        remove_token("web-remove"),
        refresh("web-refresh"),
    ] {
        let refused = fixture.send(command, &common::web(), &web).unwrap_err();
        assert_eq!(refused.code, ErrorCode::PermissionDenied);
    }
    assert_eq!(fixture.auth.operations().unwrap().len(), 1);
    assert_eq!(fixture.stored(&fixture.key()).as_deref(), Some(SENTINEL));
    fixture.assert_not_leaked();
}

// Given: a store command waiting behind another cloud operation / When: its human leaves before
// its turn / Then: it is refused without touching the store, and the state is the other's.
#[tokio::test]
async fn a_human_who_left_while_queued_stores_nothing() {
    let mut fixture = Fixture::new();
    let (first, second) = (human(), human());
    fixture.store.gated.hold();
    fixture.accept(refresh("holding"), &first);
    fixture.store.gated.entered.notified().await;
    fixture.accept(store_token("queued", SENTINEL), &second);
    second.lease.revoke();
    fixture.store.gated.release();

    fixture.ready("holding").await;
    let message = fixture.failed("queued", ErrorCode::PermissionDenied).await;
    assert_eq!(message, "the cloud token needs a verified local human");
    assert_eq!(fixture.state(), CloudTokenState::Unset);
    assert_eq!(fixture.store.count("set_gated"), 0);
}

// Given: a cloud operation waiting inside the store / When: its human leaves before the store
// asks the gate / Then: nothing is done and the state stays, and an ungated save of another
// credential on the same store is not disturbed.
#[tokio::test]
async fn the_store_refuses_a_human_who_left_while_it_waited() {
    for (name, command, before) in [
        (
            "store",
            store_token("held", SENTINEL),
            CloudTokenState::Unset,
        ),
        ("remove", remove_token("held"), CloudTokenState::Set),
        ("refresh", refresh("held"), CloudTokenState::Set),
    ] {
        let mut fixture = Fixture::new();
        let person = human();
        if before == CloudTokenState::Set {
            fixture.accept(store_token("seed", SENTINEL), &person);
            fixture.ready("seed").await;
        } else {
            fixture.accept(refresh("seed"), &person);
            fixture.ready("seed").await;
        }
        let leaving = human();
        fixture.store.gated.hold();
        fixture.accept(command, &leaving);
        fixture.store.gated.entered.notified().await;
        fixture.accept(save_key("key"), &person);
        fixture.ready("key").await;
        leaving.lease.revoke();
        fixture.store.gated.release();

        fixture.failed("held", ErrorCode::PermissionDenied).await;
        assert_eq!(fixture.state(), before, "{name}");
        assert_eq!(
            fixture.stored("key-acct").as_deref(),
            Some("provider-value")
        );
        assert_eq!(
            fixture.stored(&fixture.key()).is_some(),
            before == CloudTokenState::Set,
            "{name}"
        );
        fixture.assert_not_leaked();
    }
}

// Given: a cloud operation the store's gate let through / When: its human leaves and the store
// then fails, as a keyring that stopped answering does / Then: the operation fails on the store
// and the state is unavailable, never the earlier answer.
#[tokio::test]
async fn a_failure_after_the_gate_is_unavailable_even_if_the_human_left() {
    for (name, command, seeded) in [
        ("store", store_token("late", SENTINEL), false),
        ("remove", remove_token("late"), true),
        ("refresh", refresh("late"), true),
    ] {
        let mut fixture = Fixture::new();
        let person = human();
        if seeded {
            fixture.accept(store_token("seed", SENTINEL), &person);
        } else {
            fixture.accept(refresh("seed"), &person);
        }
        fixture.ready("seed").await;
        let leaving = human();
        *fixture.store.fail.lock().unwrap() = Some(CredentialError::KeychainUnavailable {
            detail: SENTINEL.to_owned(),
        });
        fixture.store.gated.hold();
        fixture.accept(command, &leaving);
        fixture.store.gated.entered.notified().await;
        *fixture.store.revoke_after_gate.lock().unwrap() = Some(leaving.lease);
        fixture.store.gated.release();

        fixture.failed("late", ErrorCode::StorageUnavailable).await;
        assert_eq!(fixture.state(), CloudTokenState::Unavailable, "{name}");
        fixture.assert_not_leaked();
    }
}

// Given: values that cannot be a token / When: they are stored / Then: each is refused without an
// operation and without an echo, and a padded token is stored trimmed.
#[tokio::test]
async fn a_value_that_cannot_be_a_token_is_refused_before_anything() {
    let mut fixture = Fixture::new();
    let person = human();
    for (id, bad) in [
        ("short", "abcdefg"),
        ("blank", "        "),
        ("wide", "abcdefgh\u{e9}"),
    ] {
        let refused = fixture.run(store_token(id, bad), &person).unwrap_err();
        assert_eq!(refused.code, ErrorCode::InvalidRequest, "{id}");
        if !bad.trim().is_empty() {
            assert!(!format!("{refused:?}").contains(bad), "{id}");
        }
    }
    assert!(fixture.auth.operations().unwrap().is_empty());
    assert_eq!(fixture.store.count("set_gated"), 0);

    fixture.accept(store_token("padded", "  abcdefgh  "), &person);
    fixture.ready("padded").await;
    assert_eq!(fixture.stored(&fixture.key()).as_deref(), Some("abcdefgh"));
}

// Given: an accepted store / When: the same operation id comes with another value / Then: it is
// the same operation and the store is written once.
#[tokio::test]
async fn a_repeated_operation_id_is_not_run_twice() {
    let mut fixture = Fixture::new();
    let person = human();
    fixture.accept(store_token("once", "first-token"), &person);
    let again = fixture
        .run(store_token("once", "second-token"), &person)
        .unwrap();
    assert_eq!(again.disposition, CommandDisposition::AlreadyApplied);
    fixture.ready("once").await;
    assert_eq!(fixture.store.count("set_gated"), 1);
    assert_eq!(
        fixture.stored(&fixture.key()).as_deref(),
        Some("first-token")
    );
}

// Given: one store shared with the provider keys / When: a cloud store or remove overlaps a
// provider key save in either order / Then: every write is on disk afterwards.
#[tokio::test]
async fn concurrent_cloud_and_provider_writes_lose_nothing() {
    for (case, cloud_first) in [("store", false), ("store", true), ("remove", true)] {
        let mut fixture = Fixture::new();
        let person = human();
        if case == "remove" {
            fixture.accept(store_token("seed", "seed-token"), &person);
            fixture.ready("seed").await;
        }
        let cloud = if case == "remove" {
            remove_token("cloud")
        } else {
            store_token("cloud", "cloud-token")
        };
        if case == "remove" {
            // Both are held, then both go.
            fixture.store.gated.hold();
            fixture.store.plain_set.hold();
            fixture.accept(cloud, &person);
            fixture.accept(save_key("key"), &person);
            fixture.store.gated.entered.notified().await;
            fixture.store.plain_set.entered.notified().await;
            fixture.store.gated.release();
            fixture.store.plain_set.release();
            fixture.ready("cloud").await;
            fixture.ready("key").await;
        } else if cloud_first {
            fixture.store.gated.hold();
            fixture.accept(cloud, &person);
            fixture.store.gated.entered.notified().await;
            fixture.accept(save_key("key"), &person);
            fixture.ready("key").await;
            fixture.store.gated.release();
            fixture.ready("cloud").await;
        } else {
            fixture.store.plain_set.hold();
            fixture.accept(save_key("key"), &person);
            fixture.store.plain_set.entered.notified().await;
            fixture.accept(cloud, &person);
            fixture.ready("cloud").await;
            fixture.store.plain_set.release();
            fixture.ready("key").await;
        }
        let token = (case == "store").then_some("cloud-token");
        assert_eq!(fixture.stored(&fixture.key()).as_deref(), token);
        assert_eq!(fixture.stored("other-acct").as_deref(), Some("other-value"));
        assert_eq!(
            fixture.stored("key-acct").as_deref(),
            Some("provider-value")
        );
        assert_eq!(
            fixture.store.count("set"),
            1,
            "the shared store saved the key"
        );
        assert!(fixture.store.count("set_gated") + fixture.store.count("delete_gated") >= 1);
    }
}

// Given: a store held in the keyring / When: a remove is sent behind it / Then: the state agrees
// with the store afterwards and each operation announced the change once.
#[tokio::test]
async fn overlapping_cloud_operations_leave_the_state_of_the_last_one() {
    let mut fixture = Fixture::new();
    let person = human();
    fixture.store.gated.hold();
    fixture.accept(store_token("store", SENTINEL), &person);
    fixture.store.gated.entered.notified().await;
    fixture.accept(remove_token("remove"), &person);
    fixture.store.gated.release();

    assert_eq!(fixture.cloud_events(2).await, 2);
    fixture.ready("store").await;
    fixture.ready("remove").await;
    let stored = fixture.store.inner.get(&fixture.key()).unwrap().is_some();
    assert!(!stored);
    assert_eq!(fixture.state(), CloudTokenState::Unset);
    fixture.assert_not_leaked();
}

// Given: a sentinel token and a store whose error quotes it / When: the operations fail / Then:
// the sentinel is in no reply, event, operation, receipt, log line or file but the store's.
#[tokio::test]
async fn a_failing_store_does_not_leak_the_token() {
    let mut fixture = Fixture::new();
    let person = human();
    *fixture.store.fail.lock().unwrap() = Some(CredentialError::Io {
        detail: format!("could not write {SENTINEL}"),
    });
    fixture.accept(store_token("failing", SENTINEL), &person);
    fixture.cloud_events(1).await;
    fixture
        .failed("failing", ErrorCode::StorageUnavailable)
        .await;
    let query = AuthQuery::ListAuthOperations {};
    fixture
        .query(query, &person.provenance, Some(&person.context))
        .unwrap();
    assert!(
        String::from_utf8_lossy(&logs().0.lock().unwrap())
            .contains("the cloud token operation failed")
    );
    fixture.assert_not_leaked();
}

// Given: a stored token and a store directory that cannot be written / When: the token is removed
// / Then: the failure leaves the token in memory and on disk, a refresh finds it again, and a
// later write of another key keeps it.
#[tokio::test]
async fn a_remove_that_cannot_be_written_keeps_the_token() {
    let mut fixture = Fixture::new();
    let person = human();
    fixture.accept(store_token("store", SENTINEL), &person);
    fixture.ready("store").await;

    let dir = fixture.credentials_dir();
    let backup = fixture.dir.path().join("backup");
    std::fs::rename(&dir, &backup).unwrap();
    fixture.accept(remove_token("remove"), &person);
    fixture
        .failed("remove", ErrorCode::StorageUnavailable)
        .await;
    assert_eq!(fixture.state(), CloudTokenState::Unavailable);
    std::fs::rename(&backup, &dir).unwrap();

    fixture.accept(refresh("refresh"), &person);
    fixture.ready("refresh").await;
    assert_eq!(fixture.state(), CloudTokenState::Set);
    fixture.accept(save_key("key"), &person);
    fixture.ready("key").await;
    assert_eq!(fixture.stored(&fixture.key()).as_deref(), Some(SENTINEL));
}
