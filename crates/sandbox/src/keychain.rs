//! OS の資格情報サービスを利用するストアです。
// allow: SIZE_OK — review follow-up の変更先制限により worker と回帰テストを同じファイルに保持する。

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Once, mpsc},
    thread,
    time::{Duration, Instant},
};

use keyring::{Entry, Error};

use crate::{CredentialError, CredentialStore, Secret, credential::KeyringGate};

const SERVICE: &str = "evorch";
const PROBE_KEY: &str = "__evorch_probe__";
const WORKER_TIMEOUT: Duration = Duration::from_secs(30);
static PANIC_HOOK: Once = Once::new();

/// OS の資格情報サービスへ保存するストア。
#[derive(Debug, Clone)]
pub struct KeyringCredentialStore {
    requests: Arc<mpsc::SyncSender<Request>>,
    timeout: Duration,
}

/// worker 内だけで資格情報を操作する差し替え可能な境界。
trait KeyringBackend: Send + 'static {
    fn get(&mut self, key: String) -> Result<String, Error>;
    fn set(&mut self, key: String, value: String) -> Result<(), Error>;
    fn delete(&mut self, key: String) -> Result<(), Error>;
}

/// Entry を呼び出し側へ持ち出さない OS backend。
struct OsKeyring;

impl KeyringBackend for OsKeyring {
    fn get(&mut self, key: String) -> Result<String, Error> {
        Entry::new(SERVICE, &key)?.get_password()
    }
    fn set(&mut self, key: String, value: String) -> Result<(), Error> {
        Entry::new(SERVICE, &key)?.set_password(&value)
    }
    fn delete(&mut self, key: String) -> Result<(), Error> {
        Entry::new(SERVICE, &key)?.delete_credential()
    }
}

/// 所有された文字列だけを運ぶ操作。
enum Operation {
    Get(String),
    Set(String, String),
    Delete(String),
}

/// 操作と、その呼び出し専用の応答先。
struct Request {
    operation: Operation,
    reply: mpsc::Sender<Result<Option<String>, CredentialError>>,
}

impl KeyringCredentialStore {
    /// 専用スレッドを起動し、読み取りでサービスの可用性を確認する。
    pub fn probe() -> Result<Self, CredentialError> {
        let store = Self::spawn(OsKeyring)?;
        store.get(PROBE_KEY)?;
        Ok(store)
    }

    /// MCP composition: typed, safe errors; no plaintext fallback.
    pub fn probe_keychain_only() -> Result<Self, CredentialError> {
        let store = Self::spawn_classified(OsKeyring, WORKER_TIMEOUT, true)?;
        store.get("__evorch_mcp_probe__")?;
        Ok(store)
    }

    /// [`Self::probe_keychain_only`] whose worker asks `gate` right before every backend call, the
    /// probe included: once it says `false` no call reaches the OS keyring.
    pub fn probe_keychain_only_gated(gate: KeyringGate) -> Result<Self, CredentialError> {
        Self::probe_gated(OsKeyring, gate)
    }

    fn probe_gated(
        backend: impl KeyringBackend,
        gate: KeyringGate,
    ) -> Result<Self, CredentialError> {
        let store = Self::spawn_gated(backend, WORKER_TIMEOUT, true, Some(gate))?;
        store.get("__evorch_mcp_probe__")?;
        Ok(store)
    }

    /// backend を一つの通常スレッドへ移し、全操作を直列化する。
    fn spawn(backend: impl KeyringBackend) -> Result<Self, CredentialError> {
        Self::spawn_with_timeout(backend, WORKER_TIMEOUT)
    }

    fn spawn_with_timeout(
        backend: impl KeyringBackend,
        timeout: Duration,
    ) -> Result<Self, CredentialError> {
        Self::spawn_classified(backend, timeout, false)
    }

    fn spawn_classified(
        backend: impl KeyringBackend,
        timeout: Duration,
        strict: bool,
    ) -> Result<Self, CredentialError> {
        Self::spawn_gated(backend, timeout, strict, None)
    }

    fn spawn_gated(
        mut backend: impl KeyringBackend,
        timeout: Duration,
        strict: bool,
        gate: Option<KeyringGate>,
    ) -> Result<Self, CredentialError> {
        let (requests, receiver) = mpsc::sync_channel::<Request>(0);
        thread::Builder::new()
            .name("evorch-keyring".to_owned())
            .spawn(move || {
                PANIC_HOOK.call_once(|| {
                    let previous = std::panic::take_hook();
                    std::panic::set_hook(Box::new(move |info| {
                        if !should_suppress_panic_output(thread::current().name()) {
                            previous(info);
                        }
                    }));
                });
                for request in receiver {
                    if gate.as_ref().is_some_and(|gate| !gate()) {
                        let _ = request.reply.send(Err(CredentialError::KeychainCancelled));
                        continue;
                    }
                    let result = catch_unwind(AssertUnwindSafe(|| match request.operation {
                        Operation::Get(key) => match backend.get(key) {
                            Ok(value) => Ok(Some(value)),
                            Err(Error::NoEntry) => Ok(None),
                            Err(error) => Err(map_backend_error(error, strict)),
                        },
                        Operation::Set(key, value) => backend
                            .set(key, value)
                            .map(|()| None)
                            .map_err(|error| map_backend_error(error, strict)),
                        Operation::Delete(key) => match backend.delete(key) {
                            Ok(()) | Err(Error::NoEntry) => Ok(None),
                            Err(error) => Err(map_backend_error(error, strict)),
                        },
                    }))
                    .unwrap_or_else(|_| Err(unavailable("資格情報の操作が panic しました")));
                    // 応答先の終了は他の呼び出しの処理を妨げない。
                    if request.reply.send(result).is_err() {
                        continue;
                    }
                }
            })
            .map_err(|error| unavailable(&error.to_string()))?;
        Ok(Self {
            requests: Arc::new(requests),
            timeout,
        })
    }

    /// 送受信の待機時間を制限し、期限超過・切断を利用不可へ変換する。
    /// 送信と応答は独立した budget のため、最悪の待ち時間は timeout の 2 倍。
    fn dispatch(&self, operation: Operation) -> Result<Option<String>, CredentialError> {
        let (reply, response) = mpsc::channel();
        let started = Instant::now();
        let mut request = Request { operation, reply };
        // std の SyncSender に send_timeout がないため、rendezvous を期限付きで試行する。
        loop {
            match self.requests.try_send(request) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(unavailable("資格情報 worker が終了しています"));
                }
                Err(mpsc::TrySendError::Full(pending)) => request = pending,
            }
            let remaining = self.timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(unavailable(
                    "資格情報 worker が要求を受信しません（タイムアウト）",
                ));
            }
            thread::sleep(remaining.min(Duration::from_millis(1)));
        }
        response
            .recv_timeout(self.timeout)
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => {
                    unavailable("資格情報 worker が応答しません（タイムアウト）")
                }
                mpsc::RecvTimeoutError::Disconnected => {
                    unavailable("資格情報 worker の応答がありません")
                }
            })?
    }
}

fn should_suppress_panic_output(thread_name: Option<&str>) -> bool {
    thread_name == Some("evorch-keyring")
}

impl CredentialStore for KeyringCredentialStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        self.dispatch(Operation::Get(key.to_owned()))
            .map(|value| value.map(Secret::from))
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.dispatch(Operation::Set(key.to_owned(), value.expose().to_owned()))
            .map(|_| ())
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.dispatch(Operation::Delete(key.to_owned())).map(|_| ())
    }
}

fn map_backend_error(error: Error, strict: bool) -> CredentialError {
    // Only a confirmed absence of the service or its session is transient; locks and
    // cancelled prompts need the user and keep their own handling in both modes.
    if is_session_absent(&error) {
        return session_unavailable();
    }
    if !strict {
        return unavailable(&error.to_string());
    }
    // Inspect native typed codes without formatting or retaining raw details.
    if let Error::NoStorageAccess(cause) | Error::PlatformFailure(cause) = &error {
        #[cfg(target_os = "linux")]
        if let Some(cause) = cause.downcast_ref::<secret_service::Error>() {
            match cause {
                secret_service::Error::Locked => return CredentialError::KeychainLocked,
                secret_service::Error::Prompt => return CredentialError::KeychainCancelled,
                _ => {}
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(cause) = cause.downcast_ref::<security_framework::base::Error>() {
            match cause.code() {
                -128 | -25293 => return CredentialError::KeychainCancelled,
                -25308 => return CredentialError::KeychainLocked,
                _ => {}
            }
        }
    }
    unavailable("keychain operation unavailable")
}

/// The Secret Service session or provider is gone (e.g. `NoSession`); the detail is fixed text.
fn is_session_absent(error: &Error) -> bool {
    #[cfg(target_os = "linux")]
    if let Error::NoStorageAccess(cause) | Error::PlatformFailure(cause) = error
        && let Some(cause) = cause.downcast_ref::<secret_service::Error>()
    {
        const GONE: [&str; 3] = [
            "org.freedesktop.Secret.Error.NoSession",
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NameHasNoOwner",
        ];
        return match cause {
            secret_service::Error::Unavailable => true,
            secret_service::Error::Zbus(zbus::Error::MethodError(name, ..)) => {
                GONE.contains(&name.as_str())
            }
            secret_service::Error::ZbusFdo(
                zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_),
            ) => true,
            _ => false,
        };
    }
    let _ = error;
    false
}

fn session_unavailable() -> CredentialError {
    CredentialError::KeychainSessionUnavailable {
        detail: "keychain session unavailable".to_owned(),
    }
}

/// 秘密値や panic ペイロードを含めず利用不可を伝える。
fn unavailable(detail: &str) -> CredentialError {
    CredentialError::KeychainUnavailable {
        detail: detail.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, mpsc},
        thread,
    };
    use tempfile::tempdir;

    use super::*;

    /// 実行スレッドを検査し、要求した操作だけを panic させるメモリストア。
    #[derive(Default)]
    struct FakeBackend {
        values: HashMap<String, String>,
        thread: Option<thread::ThreadId>,
    }

    impl FakeBackend {
        fn check(&mut self, key: &str) {
            assert!(tokio::runtime::Handle::try_current().is_err());
            let current = thread::current().id();
            assert_eq!(*self.thread.get_or_insert(current), current);
            assert_ne!(key, "panic", "意図した backend panic");
        }
    }

    impl KeyringBackend for FakeBackend {
        fn get(&mut self, key: String) -> Result<String, Error> {
            self.check(&key);
            self.values.get(&key).cloned().ok_or(Error::NoEntry)
        }
        fn set(&mut self, key: String, value: String) -> Result<(), Error> {
            self.check(&key);
            self.values.insert(key, value);
            Ok(())
        }
        fn delete(&mut self, key: String) -> Result<(), Error> {
            self.check(&key);
            self.values.remove(&key).map(|_| ()).ok_or(Error::NoEntry)
        }
    }

    // Given: a probe that is in the worker when the gate is asked
    // When: the gate holds at the check, the caller is revoked, and the worker is let go
    // Then: the backend is never called (the probe included) and the open ends as cancelled
    #[test]
    fn a_gate_that_closes_before_the_probe_stops_it_before_the_backend() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        struct Counting(Arc<AtomicUsize>);
        impl KeyringBackend for Counting {
            fn get(&mut self, _: String) -> Result<String, Error> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(Error::NoEntry)
            }
            fn set(&mut self, _: String, _: String) -> Result<(), Error> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn delete(&mut self, _: String) -> Result<(), Error> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let live = Arc::new(AtomicBool::new(true));
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let entered_tx = std::sync::Mutex::new(entered_tx);
        let gate: KeyringGate = {
            let live = live.clone();
            Arc::new(move || {
                // The worker is at the check: tell the test, wait for it, then answer from the
                // state the test left.
                let _ = entered_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv();
                live.load(Ordering::SeqCst)
            })
        };
        let opening = {
            let backend = Counting(calls.clone());
            thread::spawn(move || KeyringCredentialStore::probe_gated(backend, gate).map(|_| ()))
        };
        entered_rx.recv().unwrap();
        live.store(false, Ordering::SeqCst);
        release_tx.send(()).unwrap();
        let outcome = opening.join().unwrap();
        assert!(matches!(outcome, Err(CredentialError::KeychainCancelled)));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "the backend was not called"
        );
    }

    // Given: a gate that stays open
    // When: the probe, a write and a read go through the worker
    // Then: each is asked and each is done
    #[test]
    fn an_open_gate_lets_every_call_through_and_is_asked_each_time()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asked = Arc::new(AtomicUsize::new(0));
        let gate: KeyringGate = {
            let asked = asked.clone();
            Arc::new(move || {
                asked.fetch_add(1, Ordering::SeqCst);
                true
            })
        };
        let store = KeyringCredentialStore::probe_gated(FakeBackend::default(), gate)?;
        store.set("token", &Secret::from("kept".to_owned()))?;
        assert_eq!(store.get("token")?.unwrap().expose(), "kept");
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        Ok(())
    }

    // A timed-out/abandoned caller must not kill the serial worker. Explicit
    // channel completion replaces the old 100ms wall-clock race test.
    #[test]
    fn worker_recovers_after_abandoned_reply() -> Result<(), Box<dyn std::error::Error>> {
        let store = KeyringCredentialStore::spawn(FakeBackend::default())?;
        let (reply, response) = mpsc::channel();
        drop(response);
        store.requests.send(Request {
            operation: Operation::Get("missing".into()),
            reply,
        })?;
        store.set("token", &Secret::from("retained".to_owned()))?;
        assert_eq!(store.get("token")?.unwrap().expose(), "retained");
        Ok(())
    }

    // Given: worker と他のスレッド名 / When: hook の判定 / Then: worker のみ出力を抑制する
    #[test]
    fn panic_output_is_suppressed_only_for_keyring_worker() {
        assert!(should_suppress_panic_output(Some("evorch-keyring")));
        for name in [
            None,
            Some("main"),
            Some("tokio-runtime-worker"),
            Some("evorch-keyring-other"),
        ] {
            assert!(!should_suppress_panic_output(name));
        }
    }

    // Given: panic する backend / When: 各操作が panic / Then: エラーへ変換され次の要求も成功する
    #[test]
    fn worker_survives_panicking_operations() -> Result<(), CredentialError> {
        let store = KeyringCredentialStore::spawn(FakeBackend::default())?;
        let secret = Secret::from("retained".to_owned());
        store.set("token", &secret)?;
        for result in [
            store.get("panic").map(|_| ()),
            store.set("panic", &secret),
            store.delete("panic"),
        ] {
            assert!(matches!(
                result,
                Err(CredentialError::KeychainUnavailable { .. })
            ));
            assert_eq!(store.get("token")?, Some(secret.clone()));
        }
        Ok(())
    }

    // Given: 同じ worker を共有するハンドル / When: runtime 内から読み書き / Then: 一つの専用スレッドで往復する
    #[test]
    fn worker_round_trip_from_runtime() -> Result<(), Box<dyn std::error::Error>> {
        let store = KeyringCredentialStore::spawn(FakeBackend::default())?;
        let clone = store.clone();
        drop(store);
        tokio::runtime::Builder::new_current_thread()
            .build()?
            .block_on(async {
                let secret = Secret::from("secret".to_owned());
                clone.set("token", &secret)?;
                assert_eq!(clone.get("token")?, Some(secret));
                clone.delete("token")?;
                assert_eq!(clone.get("token")?, None);
                Ok::<_, CredentialError>(())
            })?;
        Ok(())
    }

    // Given: NoEntry を返す backend / When: 未登録キーを取得・削除 / Then: 欠損は成功として扱われる
    #[test]
    fn no_entry_mapping_is_preserved() -> Result<(), CredentialError> {
        let store = KeyringCredentialStore::spawn(FakeBackend::default())?;
        assert_eq!(store.get("missing")?, None);
        store.delete("missing")?;
        Ok(())
    }

    // Given: 終了済み worker / When: 各操作を要求 / Then: panic せず利用不可を返す
    #[test]
    fn disconnected_worker_returns_errors() {
        let (requests, receiver) = mpsc::sync_channel(0);
        drop(receiver);
        let store = KeyringCredentialStore {
            requests: Arc::new(requests),
            timeout: WORKER_TIMEOUT,
        };
        for result in [
            store.get("token").map(|_| ()),
            store.set("token", &Secret::from("secret".to_owned())),
            store.delete("token"),
        ] {
            assert!(matches!(
                result,
                Err(CredentialError::KeychainUnavailable { .. })
            ));
        }
    }

    // Given: 利用可能な実 keyring / When: 両 runtime の内部から操作 / Then: ネストした runtime panic を起こさない
    #[test]
    #[ignore = "manual OS-keychain smoke; never writes real credentials in CI"]
    fn real_keyring_works_inside_both_runtimes() -> Result<(), Box<dyn std::error::Error>> {
        let store = match KeyringCredentialStore::probe() {
            Ok(store) => store,
            Err(error) => {
                eprintln!("実 keyring テストをスキップ: {error}");
                return Ok(());
            }
        };
        let unique = tempdir()?;
        let key = format!("__evorch_runtime_test__{}", unique.path().display());
        for runtime in [
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?,
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
        ] {
            runtime.block_on(async {
                let secret = Secret::from("runtime-test-secret".to_owned());
                store.set(&key, &secret)?;
                let value = store.get(&key);
                store.delete(&key)?;
                assert_eq!(value?, Some(secret));
                assert_eq!(store.get(&key)?, None);
                Ok::<_, CredentialError>(())
            })?;
        }
        eprintln!("実 keyring: 両 runtime の get/set/delete を実行済み");
        Ok(())
    }

    // Zero is a semantic expired budget, not a wall-clock performance limit.
    // Neither receiver can consume a request until this synchronous call ends.
    #[test]
    fn expired_dispatch_budgets_never_enqueue_unreceived_requests() {
        let (requests, receiver) = mpsc::sync_channel(0);
        let store = KeyringCredentialStore {
            requests: Arc::new(requests),
            timeout: Duration::ZERO,
        };
        assert!(matches!(
            store.get("not-enqueued"),
            Err(CredentialError::KeychainUnavailable { .. })
        ));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        // Buffered acceptance lets the independent response budget be tested
        // deterministically, without scheduling a backend thread or waiting.
        let (requests, receiver) = mpsc::sync_channel(1);
        let store = KeyringCredentialStore {
            requests: Arc::new(requests),
            timeout: Duration::ZERO,
        };
        assert!(matches!(
            store.get("accepted"),
            Err(CredentialError::KeychainUnavailable { .. })
        ));
        let request = receiver.try_recv().unwrap();
        assert!(matches!(request.operation,Operation::Get(key) if key=="accepted"));
        assert!(request.reply.send(Ok(None)).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn strict_errors_preserve_classification_without_native_details() {
        for (native, expected) in [
            (secret_service::Error::Locked, "locked"),
            (secret_service::Error::Prompt, "cancelled"),
            (secret_service::Error::Crypto("x"), "unavailable"),
        ] {
            let error = map_backend_error(Error::NoStorageAccess(Box::new(native)), true);
            assert!(matches!(
                (&error, expected),
                (CredentialError::KeychainLocked, "locked")
                    | (CredentialError::KeychainCancelled, "cancelled")
                    | (CredentialError::KeychainUnavailable { .. }, "unavailable")
            ));
        }
        let raw = "sentinel-native-secret";
        let error = map_backend_error(Error::Invalid("password".into(), raw.into()), true);
        assert!(!format!("{error:?} {error}").contains(raw));
        assert!(matches!(
            map_backend_error(
                Error::NoStorageAccess(Box::new(secret_service::Error::Locked)),
                false
            ),
            CredentialError::KeychainUnavailable { .. }
        ));
    }
    #[cfg(target_os = "linux")]
    fn no_session() -> secret_service::Error {
        let call = zbus::message::Message::method_call("/org/freedesktop/secrets", "OpenSession")
            .and_then(|builder| builder.build(&()))
            .expect("method call");
        let reply =
            zbus::message::Message::error(&call.header(), "org.freedesktop.Secret.Error.NoSession")
                .and_then(|builder| builder.build(&"sentinel-native-secret"))
                .expect("error reply");
        secret_service::Error::Zbus(zbus::Error::from(reply))
    }

    /// 呼び出しごとに用意した native エラーを返す backend。
    #[cfg(target_os = "linux")]
    struct FailingBackend(fn() -> Error);

    #[cfg(target_os = "linux")]
    impl KeyringBackend for FailingBackend {
        fn get(&mut self, _key: String) -> Result<String, Error> {
            Err((self.0)())
        }
        fn set(&mut self, _key: String, _value: String) -> Result<(), Error> {
            Err((self.0)())
        }
        fn delete(&mut self, _key: String) -> Result<(), Error> {
            Err((self.0)())
        }
    }

    // Given: 本番の strict=false 経路 / When: backend が NoSession・サービス不在・ロック・取消を返す
    // Then: セッション不在だけが一時障害に分類され、ロックと取消は一時障害にならない
    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_missing_session_is_classified_transient_through_the_production_store() {
        type Case = (fn() -> Error, bool);
        let cases: [Case; 6] = [
            (|| Error::PlatformFailure(Box::new(no_session())), true),
            (
                || Error::NoStorageAccess(Box::new(secret_service::Error::Unavailable)),
                true,
            ),
            (
                || {
                    Error::PlatformFailure(Box::new(secret_service::Error::ZbusFdo(
                        zbus::fdo::Error::ServiceUnknown("x".into()),
                    )))
                },
                true,
            ),
            (
                || Error::NoStorageAccess(Box::new(secret_service::Error::Locked)),
                false,
            ),
            (
                || Error::NoStorageAccess(Box::new(secret_service::Error::Prompt)),
                false,
            ),
            (
                || Error::PlatformFailure(Box::new(secret_service::Error::Crypto("x"))),
                false,
            ),
        ];
        for (native, transient) in cases {
            for strict in [false, true] {
                let store = KeyringCredentialStore::spawn_classified(
                    FailingBackend(native),
                    WORKER_TIMEOUT,
                    strict,
                )
                .unwrap();
                let error = store.get("claude").unwrap_err();
                assert_eq!(
                    matches!(error, CredentialError::KeychainSessionUnavailable { .. }),
                    transient,
                    "strict={strict}: {error:?}"
                );
                assert!(!format!("{error:?} {error}").contains("sentinel-native-secret"));
            }
        }
    }
}
