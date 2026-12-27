//! OS の資格情報サービスを利用するストアです。
// allow: SIZE_OK — review follow-up の変更先制限により worker と回帰テストを同じファイルに保持する。

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, LazyLock, Mutex, Once, PoisonError, mpsc},
    thread,
    time::{Duration, Instant},
};

use keyring::{Entry, Error};

use crate::{CredentialError, CredentialStore, Secret, credential::KeyringGate};

const SERVICE: &str = "evorch";
const PROBE_KEY: &str = "__evorch_probe__";
const WORKER_TIMEOUT: Duration = Duration::from_secs(30);
/// セッション喪失後に backend を作り直す間隔の下限。
const RECONNECT_MIN_INTERVAL: Duration = Duration::from_secs(10);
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
#[derive(Clone)]
enum Operation {
    Get(String),
    Set(String, String),
    Delete(String),
}

/// 操作と、その呼び出し専用の応答先。
struct Request {
    operation: Operation,
    /// The gate of this caller alone, asked together with the worker's own.
    gate: Option<KeyringGate>,
    reply: mpsc::Sender<Result<Option<String>, CredentialError>>,
}

impl KeyringCredentialStore {
    /// 専用スレッドを起動し、読み取りでサービスの可用性を確認する。
    pub fn probe() -> Result<Self, CredentialError> {
        let store =
            Self::spawn_gated(OsKeyring, WORKER_TIMEOUT, false, None, Some(os_reconnect()))?;
        store.get(PROBE_KEY)?;
        Ok(store)
    }

    /// MCP composition: typed, safe errors; no plaintext fallback.
    pub fn probe_keychain_only() -> Result<Self, CredentialError> {
        let store = Self::spawn_gated(OsKeyring, WORKER_TIMEOUT, true, None, Some(os_reconnect()))?;
        store.get("__evorch_mcp_probe__")?;
        Ok(store)
    }

    /// [`Self::probe_keychain_only`] whose worker asks `gate` right before every backend call, the
    /// probe included: once it says `false` no call reaches the OS keyring.
    pub fn probe_keychain_only_gated(gate: KeyringGate) -> Result<Self, CredentialError> {
        Self::probe_gated(OsKeyring, gate, Some(os_reconnect()))
    }

    fn probe_gated(
        backend: impl KeyringBackend,
        gate: KeyringGate,
        reconnect: Option<Reconnect>,
    ) -> Result<Self, CredentialError> {
        let store = Self::spawn_gated(backend, WORKER_TIMEOUT, true, Some(gate), reconnect)?;
        store.get("__evorch_mcp_probe__")?;
        Ok(store)
    }

    /// backend を一つの通常スレッドへ移し、全操作を直列化する。
    #[cfg(test)]
    fn spawn(backend: impl KeyringBackend) -> Result<Self, CredentialError> {
        Self::spawn_with_timeout(backend, WORKER_TIMEOUT)
    }

    #[cfg(test)]
    fn spawn_with_timeout(
        backend: impl KeyringBackend,
        timeout: Duration,
    ) -> Result<Self, CredentialError> {
        Self::spawn_classified(backend, timeout, false)
    }

    #[cfg(test)]
    fn spawn_classified(
        backend: impl KeyringBackend,
        timeout: Duration,
        strict: bool,
    ) -> Result<Self, CredentialError> {
        Self::spawn_gated(backend, timeout, strict, None, None)
    }

    fn spawn_gated(
        backend: impl KeyringBackend,
        timeout: Duration,
        strict: bool,
        gate: Option<KeyringGate>,
        mut reconnect: Option<Reconnect>,
    ) -> Result<Self, CredentialError> {
        let (requests, receiver) = mpsc::sync_channel::<Request>(0);
        let mut backend: Box<dyn KeyringBackend> = Box::new(backend);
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
                    let result = serve(
                        &mut backend,
                        &mut reconnect,
                        gate.as_ref(),
                        request.gate.as_ref(),
                        request.operation,
                        strict,
                    );
                    // 応答先の終了は他の呼び出しの処理を妨げない。
                    let _ = request.reply.send(result);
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
    fn dispatch(
        &self,
        operation: Operation,
        gate: Option<&KeyringGate>,
    ) -> Result<Option<String>, CredentialError> {
        let (reply, response) = mpsc::channel();
        let started = Instant::now();
        let mut request = Request {
            operation,
            gate: gate.cloned(),
            reply,
        };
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

/// 再接続の頻度制限と直列化の状態。差し替える default store はプロセス全体で共有されるため、
/// この状態も worker 間で共有する（worker を開き直しても制限はリセットされない）。
#[derive(Default)]
struct ReconnectLimiter {
    /// 最後に再接続を試みた時刻と、それが成功したか。
    last: Option<(Instant, bool)>,
}

/// 頻度制限内で別の worker がすでに再接続していたかどうかを含む再接続の結果。
enum Reconnected {
    /// 新しい backend に差し替える。
    Fresh(Box<dyn KeyringBackend>),
    /// 直近に再接続が成功しているので、今の backend のまま再試行する。
    Recent,
    /// 頻度制限内、または再接続に失敗した。
    Declined,
    /// 共有ロックを待つ間に gate が閉じたため、接続を開かなかった。
    Cancelled,
}

/// セッション喪失後に backend を作り直す手段。`limiter` を保持している間だけ再接続するので、
/// 同じ limiter を共有する worker 同士でも再接続は直列化され、同時に重複して行われない。
struct Reconnect {
    connect: Box<dyn FnMut() -> Result<Box<dyn KeyringBackend>, Error> + Send>,
    /// 頻度制限の時計。テストが実時間を待たずに進められるよう注入する。
    now: Box<dyn Fn() -> Instant + Send>,
    min_interval: Duration,
    limiter: Arc<Mutex<ReconnectLimiter>>,
}

impl Reconnect {
    fn new(
        connect: impl FnMut() -> Result<Box<dyn KeyringBackend>, Error> + Send + 'static,
        now: impl Fn() -> Instant + Send + 'static,
        min_interval: Duration,
        limiter: Arc<Mutex<ReconnectLimiter>>,
    ) -> Self {
        Self {
            connect: Box::new(connect),
            now: Box::new(now),
            min_interval,
            limiter,
        }
    }

    /// 前回の試行から `min_interval` 以上経っていれば新しい backend を作る。
    /// 失敗も試行として数え、障害中に再接続を連打しない。
    /// 共有ロックを取った後、実際に接続する直前にも `open` を確かめる（待つ間に閉じた gate の
    /// まま OS に新しいセッションを開かない）。その場合は試行として数えない。
    fn try_connect(&mut self, open: &dyn Fn() -> bool) -> Reconnected {
        let mut limiter = self.limiter.lock().unwrap_or_else(PoisonError::into_inner);
        let now = (self.now)();
        if let Some((last, succeeded)) = limiter.last
            && now.saturating_duration_since(last) < self.min_interval
        {
            return if succeeded {
                Reconnected::Recent
            } else {
                Reconnected::Declined
            };
        }
        if !open() {
            return Reconnected::Cancelled;
        }
        let connected = catch_unwind(AssertUnwindSafe(|| (self.connect)()))
            .ok()
            .and_then(Result::ok);
        limiter.last = Some((now, connected.is_some()));
        connected.map_or(Reconnected::Declined, Reconnected::Fresh)
    }
}

fn os_reconnect() -> Reconnect {
    static LIMITER: LazyLock<Arc<Mutex<ReconnectLimiter>>> = LazyLock::new(Arc::default);
    Reconnect::new(
        connect_os,
        Instant::now,
        RECONNECT_MIN_INTERVAL,
        LIMITER.clone(),
    )
}

/// Secret Service の default store は接続（セッション）を一つ保持し続けるため、新しい store で
/// 差し替えて初めて再接続になる。Entry は操作ごとに作られ build 時点の store の Arc を握るので、
/// 差し替えは処理中の Entry に影響せず、以降の操作から新しい接続を使う。
#[cfg(target_os = "linux")]
fn connect_os() -> Result<Box<dyn KeyringBackend>, Error> {
    // 遅延初期化を先に済ませる。後から走ると差し替えた store を上書きしてしまう。
    let _ = Entry::store_status();
    keyring_core::set_default_store(zbus_secret_service_keyring_store::Store::new()?);
    Ok(Box::new(OsKeyring))
}

#[cfg(not(target_os = "linux"))]
fn connect_os() -> Result<Box<dyn KeyringBackend>, Error> {
    Ok(Box::new(OsKeyring))
}

/// 一件の要求を処理する。セッション喪失なら（頻度制限内で）backend を作り直して一度だけ再試行する。
fn serve(
    backend: &mut Box<dyn KeyringBackend>,
    reconnect: &mut Option<Reconnect>,
    gate: Option<&KeyringGate>,
    request_gate: Option<&KeyringGate>,
    operation: Operation,
    strict: bool,
) -> Result<Option<String>, CredentialError> {
    let open = || gate.is_none_or(|gate| gate()) && request_gate.is_none_or(|gate| gate());
    if !open() {
        return Err(CredentialError::KeychainCancelled);
    }
    let result = attempt(backend.as_mut(), operation.clone(), strict);
    if !matches!(
        result,
        Err(CredentialError::KeychainSessionUnavailable { .. })
    ) {
        return result;
    }
    let Some(reconnect) = reconnect.as_mut() else {
        return result;
    };
    // 再接続も再試行も backend を呼ぶため、gate が閉じたら行わない。再接続が待たされている間に
    // 閉じた場合に備え、再試行の直前にもう一度確かめる。
    if !open() {
        return Err(CredentialError::KeychainCancelled);
    }
    match reconnect.try_connect(&open) {
        Reconnected::Fresh(fresh) => *backend = fresh,
        Reconnected::Recent => {}
        Reconnected::Declined => return result,
        Reconnected::Cancelled => return Err(CredentialError::KeychainCancelled),
    }
    if !open() {
        return Err(CredentialError::KeychainCancelled);
    }
    attempt(backend.as_mut(), operation, strict)
}

fn attempt(
    backend: &mut dyn KeyringBackend,
    operation: Operation,
    strict: bool,
) -> Result<Option<String>, CredentialError> {
    catch_unwind(AssertUnwindSafe(|| match operation {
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
    .unwrap_or_else(|_| Err(unavailable("資格情報の操作が panic しました")))
}

fn should_suppress_panic_output(thread_name: Option<&str>) -> bool {
    thread_name == Some("evorch-keyring")
}

impl CredentialStore for KeyringCredentialStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        self.dispatch(Operation::Get(key.to_owned()), None)
            .map(|value| value.map(Secret::from))
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        let operation = Operation::Set(key.to_owned(), value.expose().to_owned());
        self.dispatch(operation, None).map(|_| ())
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.dispatch(Operation::Delete(key.to_owned()), None)
            .map(|_| ())
    }

    fn get_gated(&self, key: &str, gate: &KeyringGate) -> Result<Option<Secret>, CredentialError> {
        self.dispatch(Operation::Get(key.to_owned()), Some(gate))
            .map(|value| value.map(Secret::from))
    }

    fn set_gated(
        &self,
        key: &str,
        value: &Secret,
        gate: &KeyringGate,
    ) -> Result<(), CredentialError> {
        let operation = Operation::Set(key.to_owned(), value.expose().to_owned());
        self.dispatch(operation, Some(gate)).map(|_| ())
    }

    fn delete_gated(&self, key: &str, gate: &KeyringGate) -> Result<(), CredentialError> {
        self.dispatch(Operation::Delete(key.to_owned()), Some(gate))
            .map(|_| ())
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
    #[cfg(target_os = "linux")]
    use std::sync::atomic::Ordering;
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
            thread::spawn(move || {
                KeyringCredentialStore::probe_gated(backend, gate, None).map(|_| ())
            })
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
        let store = KeyringCredentialStore::probe_gated(FakeBackend::default(), gate, None)?;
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
            gate: None,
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

    /// Secret Service の振る舞いを真似る。再起動で epoch が進み、古い接続は NoSession になる。
    #[cfg(target_os = "linux")]
    struct FakeSecretService {
        up: std::sync::atomic::AtomicBool,
        epoch: std::sync::atomic::AtomicUsize,
        connects: std::sync::atomic::AtomicUsize,
        values: std::sync::Mutex<HashMap<String, String>>,
    }

    #[cfg(target_os = "linux")]
    impl FakeSecretService {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                up: true.into(),
                epoch: 0.into(),
                connects: 0.into(),
                values: Default::default(),
            })
        }
        fn stop(&self) {
            self.up.store(false, Ordering::SeqCst);
        }
        /// 再起動して復旧する。保存済みの値は残り、既存のセッションだけが無効になる。
        fn restart(&self) {
            self.epoch.fetch_add(1, Ordering::SeqCst);
            self.up.store(true, Ordering::SeqCst);
        }
        fn session(self: &Arc<Self>) -> SessionBackend {
            SessionBackend {
                service: self.clone(),
                epoch: self.epoch.load(Ordering::SeqCst),
            }
        }
        fn connect(self: &Arc<Self>) -> Result<Box<dyn KeyringBackend>, Error> {
            self.connects.fetch_add(1, Ordering::SeqCst);
            let backend = self.session();
            backend.check()?;
            Ok(Box::new(backend))
        }
        fn connects(&self) -> usize {
            self.connects.load(Ordering::SeqCst)
        }
    }

    #[cfg(target_os = "linux")]
    struct SessionBackend {
        service: Arc<FakeSecretService>,
        epoch: usize,
    }

    #[cfg(target_os = "linux")]
    impl SessionBackend {
        fn check(&self) -> Result<(), Error> {
            if self.service.up.load(Ordering::SeqCst)
                && self.service.epoch.load(Ordering::SeqCst) == self.epoch
            {
                Ok(())
            } else {
                Err(Error::PlatformFailure(Box::new(no_session())))
            }
        }
    }

    #[cfg(target_os = "linux")]
    impl KeyringBackend for SessionBackend {
        fn get(&mut self, key: String) -> Result<String, Error> {
            self.check()?;
            let values = self.service.values.lock().unwrap();
            values.get(&key).cloned().ok_or(Error::NoEntry)
        }
        fn set(&mut self, key: String, value: String) -> Result<(), Error> {
            self.check()?;
            self.service.values.lock().unwrap().insert(key, value);
            Ok(())
        }
        fn delete(&mut self, key: String) -> Result<(), Error> {
            self.check()?;
            let mut values = self.service.values.lock().unwrap();
            values.remove(&key).map(|_| ()).ok_or(Error::NoEntry)
        }
    }

    /// 実時間を待たずに進められる再接続間隔用の時計。
    #[cfg(target_os = "linux")]
    #[derive(Clone)]
    struct TestClock {
        base: Instant,
        elapsed_ms: Arc<std::sync::atomic::AtomicU64>,
    }

    #[cfg(target_os = "linux")]
    impl TestClock {
        fn new() -> Self {
            Self {
                base: Instant::now(),
                elapsed_ms: Arc::new(0.into()),
            }
        }
        fn advance(&self, by: Duration) {
            let by = u64::try_from(by.as_millis()).unwrap();
            self.elapsed_ms.fetch_add(by, Ordering::SeqCst);
        }
        fn now(&self) -> Instant {
            self.base + Duration::from_millis(self.elapsed_ms.load(Ordering::SeqCst))
        }
    }

    #[cfg(target_os = "linux")]
    fn reconnecting_store(
        service: &Arc<FakeSecretService>,
        clock: &TestClock,
    ) -> KeyringCredentialStore {
        let connect_service = service.clone();
        spawn_reconnecting(
            service.session(),
            move || connect_service.connect(),
            clock,
            Arc::default(),
            None,
        )
    }

    /// `limiter` / `gate` を差し替えられる、再接続付き worker。
    #[cfg(target_os = "linux")]
    fn spawn_reconnecting(
        backend: impl KeyringBackend,
        connect: impl FnMut() -> Result<Box<dyn KeyringBackend>, Error> + Send + 'static,
        clock: &TestClock,
        limiter: Arc<Mutex<ReconnectLimiter>>,
        gate: Option<KeyringGate>,
    ) -> KeyringCredentialStore {
        let clock = clock.clone();
        let reconnect = Reconnect::new(
            connect,
            move || clock.now(),
            RECONNECT_MIN_INTERVAL,
            limiter,
        );
        KeyringCredentialStore::spawn_gated(backend, WORKER_TIMEOUT, false, gate, Some(reconnect))
            .unwrap()
    }

    #[cfg(target_os = "linux")]
    fn is_session_lost<T: std::fmt::Debug>(result: Result<T, CredentialError>) -> bool {
        matches!(
            result,
            Err(CredentialError::KeychainSessionUnavailable { .. })
        )
    }

    // Given: 保存済みの資格情報と、セッションを失った（再起動して復旧済みの）Secret Service
    // When: 再起動せず同じ store で読み書きする
    // Then: worker が再接続し、失敗せずに読み書きできる
    #[cfg(target_os = "linux")]
    #[test]
    fn worker_reconnects_after_the_session_is_lost() -> Result<(), CredentialError> {
        let service = FakeSecretService::new();
        let store = reconnecting_store(&service, &TestClock::new());
        store.set("token", &Secret::from("before".to_owned()))?;
        assert_eq!(service.connects(), 0);

        service.restart();
        assert_eq!(store.get("token")?.unwrap().expose(), "before");
        assert_eq!(service.connects(), 1);

        store.set("token", &Secret::from("after".to_owned()))?;
        assert_eq!(store.get("token")?.unwrap().expose(), "after");
        store.delete("token")?;
        assert_eq!(store.get("token")?, None);
        assert_eq!(service.connects(), 1, "復旧後は再接続しない");
        Ok(())
    }

    // Given: 停止中の Secret Service
    // When: 失敗を繰り返し、時計を進め、復旧させる
    // Then: 間隔内は再接続を試さず、間隔後の最初の呼び出しで復旧する
    #[cfg(target_os = "linux")]
    #[test]
    fn reconnect_attempts_are_rate_limited_by_the_injected_clock() -> Result<(), CredentialError> {
        let service = FakeSecretService::new();
        let clock = TestClock::new();
        let store = reconnecting_store(&service, &clock);
        store.set("token", &Secret::from("kept".to_owned()))?;
        assert_eq!(service.connects(), 0);

        service.stop();
        assert!(is_session_lost(store.get("token")));
        assert_eq!(service.connects(), 1, "最初の失敗で一度だけ試す");
        assert!(is_session_lost(store.get("token")));
        assert!(is_session_lost(store.delete("token")));
        assert!(is_session_lost(
            store.set("token", &Secret::from("x".to_owned()))
        ));
        clock.advance(RECONNECT_MIN_INTERVAL - Duration::from_millis(1));
        assert!(is_session_lost(store.get("token")));
        assert_eq!(service.connects(), 1, "間隔内は再接続しない");

        clock.advance(Duration::from_millis(1));
        assert!(is_session_lost(store.get("token")));
        assert_eq!(service.connects(), 2, "間隔後は再度試す");

        service.restart();
        assert!(is_session_lost(store.get("token")));
        assert_eq!(service.connects(), 2, "復旧直後でも間隔内は試さない");
        clock.advance(RECONNECT_MIN_INTERVAL);
        assert_eq!(store.get("token")?.unwrap().expose(), "kept");
        assert_eq!(service.connects(), 3);
        Ok(())
    }

    // Given: 停止中の Secret Service と、同じ store を共有する複数の同時呼び出し
    // When: 全員がセッション喪失を観測する
    // Then: worker が直列化するため再接続は一度だけで、全員がセッション喪失を受け取る
    #[cfg(target_os = "linux")]
    #[test]
    fn concurrent_callers_do_not_reconnect_more_than_once() {
        let service = FakeSecretService::new();
        let store = reconnecting_store(&service, &TestClock::new());
        service.stop();
        let callers: Vec<_> = (0..8)
            .map(|_| {
                let store = store.clone();
                thread::spawn(move || store.get("token"))
            })
            .collect();
        for caller in callers {
            assert!(is_session_lost(caller.join().unwrap()));
        }
        assert_eq!(service.connects(), 1, "再接続は一度だけ");
    }

    // Given: 再接続が待たされている間に、呼び出し元の接続が失われて gate が閉じる
    // When: 再接続が完了する
    // Then: 再試行は OS 操作を行わず、取消として終わる
    #[cfg(target_os = "linux")]
    #[test]
    fn a_gate_closed_while_reconnecting_stops_the_retry() {
        let service = FakeSecretService::new();
        let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let gate: KeyringGate = {
            let live = live.clone();
            Arc::new(move || live.load(Ordering::SeqCst))
        };
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let connect_service = service.clone();
        let store = spawn_reconnecting(
            service.session(),
            move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                connect_service.connect()
            },
            &TestClock::new(),
            Arc::default(),
            Some(gate),
        );
        service.restart();
        let writer = {
            let store = store.clone();
            thread::spawn(move || store.set("token", &Secret::from("late".to_owned())))
        };
        entered_rx.recv().unwrap();
        live.store(false, Ordering::SeqCst);
        release_tx.send(()).unwrap();

        assert!(matches!(
            writer.join().unwrap(),
            Err(CredentialError::KeychainCancelled)
        ));
        assert!(service.values.lock().unwrap().is_empty());
    }

    /// A request gate that follows `live`, and records the thread of every time it was asked.
    fn request_gate(
        live: &Arc<std::sync::atomic::AtomicBool>,
        asked_on: &Arc<Mutex<Vec<Option<String>>>>,
    ) -> KeyringGate {
        let (live, asked_on) = (live.clone(), asked_on.clone());
        Arc::new(move || {
            let name = thread::current().name().map(str::to_owned);
            asked_on.lock().unwrap().push(name);
            live.load(std::sync::atomic::Ordering::SeqCst)
        })
    }

    // Given: a worker busy with an ungated request and a gated write behind it
    // When: the caller's gate closes before the worker is free
    // Then: the queued write is cancelled without a backend call, the gate having been asked on
    // the worker, and the busy request is done as usual
    #[test]
    fn a_request_gate_closed_while_queued_stops_the_call() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Holding {
            keys: Arc<Mutex<Vec<String>>>,
            entered: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }
        impl KeyringBackend for Holding {
            fn get(&mut self, _: String) -> Result<String, Error> {
                Err(Error::NoEntry)
            }
            fn set(&mut self, key: String, _: String) -> Result<(), Error> {
                if key == "held" {
                    self.entered.send(()).unwrap();
                    self.release.recv().unwrap();
                }
                self.keys.lock().unwrap().push(key);
                Ok(())
            }
            fn delete(&mut self, _: String) -> Result<(), Error> {
                Ok(())
            }
        }
        let keys = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let store = KeyringCredentialStore::spawn(Holding {
            keys: keys.clone(),
            entered: entered_tx,
            release: release_rx,
        })
        .unwrap();
        let live = Arc::new(AtomicBool::new(true));
        let asked_on = Arc::<Mutex<Vec<Option<String>>>>::default();
        let gate = request_gate(&live, &asked_on);

        let busy = {
            let store = store.clone();
            thread::spawn(move || store.set("held", &Secret::from("first".to_owned())))
        };
        entered_rx.recv().unwrap();
        let queued = {
            let store = store.clone();
            thread::spawn(move || {
                store.set_gated("queued", &Secret::from("second".to_owned()), &gate)
            })
        };
        live.store(false, Ordering::SeqCst);
        release_tx.send(()).unwrap();

        busy.join().unwrap().unwrap();
        assert!(matches!(
            queued.join().unwrap(),
            Err(CredentialError::KeychainCancelled)
        ));
        assert_eq!(*keys.lock().unwrap(), ["held"]);
        let asked_on = asked_on.lock().unwrap();
        assert!(!asked_on.is_empty());
        assert!(
            asked_on
                .iter()
                .all(|name| name.as_deref() == Some("evorch-keyring"))
        );
    }

    // Given: an open request gate, and a worker whose own gate is closed
    // When: gated calls are made
    // Then: an open gate reaches the backend as an ungated call does, and a closed worker gate
    // refuses a call whose own gate is open
    #[test]
    fn a_request_gate_does_not_replace_the_worker_gate() -> Result<(), CredentialError> {
        use std::sync::atomic::{AtomicBool, Ordering};
        let open: KeyringGate = Arc::new(|| true);
        let store = KeyringCredentialStore::spawn(FakeBackend::default())?;
        store.set_gated("token", &Secret::from("kept".to_owned()), &open)?;
        assert_eq!(store.get_gated("token", &open)?.unwrap().expose(), "kept");
        store.delete_gated("token", &open)?;
        assert_eq!(store.get("token")?, None);

        let live = Arc::new(AtomicBool::new(true));
        let worker_gate = request_gate(&live, &Arc::default());
        let store = KeyringCredentialStore::probe_gated(FakeBackend::default(), worker_gate, None)?;
        store.set("token", &Secret::from("kept".to_owned()))?;
        live.store(false, Ordering::SeqCst);
        assert!(matches!(
            store.set_gated("token", &Secret::from("late".to_owned()), &open),
            Err(CredentialError::KeychainCancelled)
        ));
        live.store(true, Ordering::SeqCst);
        assert_eq!(store.get("token")?.unwrap().expose(), "kept");
        Ok(())
    }

    /// A lost session whose first call also ends the caller's right to go on.
    #[cfg(target_os = "linux")]
    struct RevokingBackend {
        inner: SessionBackend,
        live: Arc<std::sync::atomic::AtomicBool>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[cfg(target_os = "linux")]
    impl KeyringBackend for RevokingBackend {
        fn get(&mut self, key: String) -> Result<String, Error> {
            self.inner.get(key)
        }
        fn set(&mut self, key: String, value: String) -> Result<(), Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.live.store(false, Ordering::SeqCst);
            self.inner.set(key, value)
        }
        fn delete(&mut self, key: String) -> Result<(), Error> {
            self.inner.delete(key)
        }
    }

    // Given: a lost session and a request gate that closes during the first attempt
    // When: the worker would reconnect
    // Then: no connection is opened and nothing is counted as a try, and the next ungated call
    // reconnects once and succeeds
    #[cfg(target_os = "linux")]
    #[test]
    fn a_request_gate_closed_before_reconnecting_opens_no_connection() -> Result<(), CredentialError>
    {
        let service = FakeSecretService::new();
        let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let limiter = Arc::<Mutex<ReconnectLimiter>>::default();
        let connecting = service.clone();
        let store = spawn_reconnecting(
            RevokingBackend {
                inner: service.session(),
                live: live.clone(),
                calls: calls.clone(),
            },
            move || connecting.connect(),
            &TestClock::new(),
            limiter.clone(),
            None,
        );
        service.restart();
        let gate = request_gate(&live, &Arc::default());

        assert!(matches!(
            store.set_gated("token", &Secret::from("late".to_owned()), &gate),
            Err(CredentialError::KeychainCancelled)
        ));
        assert_eq!(service.connects(), 0);
        assert!(limiter.lock().unwrap().last.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(service.values.lock().unwrap().is_empty());

        store.set("token", &Secret::from("after".to_owned()))?;
        assert_eq!(service.connects(), 1);
        assert_eq!(store.get("token")?.unwrap().expose(), "after");
        Ok(())
    }

    // Given: a lost session and the shared reconnect limit held by someone else
    // When: the request gate closes while the worker waits for it
    // Then: no connection is opened and nothing is counted as a try, and the next ungated call
    // reconnects once and succeeds
    #[cfg(target_os = "linux")]
    #[test]
    fn a_request_gate_closed_while_waiting_for_the_limit_opens_no_connection()
    -> Result<(), CredentialError> {
        let service = FakeSecretService::new();
        let limiter = Arc::<Mutex<ReconnectLimiter>>::default();
        let connecting = service.clone();
        let store = spawn_reconnecting(
            service.session(),
            move || connecting.connect(),
            &TestClock::new(),
            limiter.clone(),
            None,
        );
        service.restart();
        let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (waiting_tx, waiting_rx) = mpsc::channel::<()>();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gate: KeyringGate = {
            let live = live.clone();
            Arc::new(move || {
                // The second ask is the one right before reconnecting: the lock comes next.
                if asked.fetch_add(1, Ordering::SeqCst) == 1 {
                    waiting_tx.send(()).unwrap();
                    return true;
                }
                live.load(Ordering::SeqCst)
            })
        };

        let held = limiter.lock().unwrap();
        let writer = {
            let store = store.clone();
            thread::spawn(move || store.set_gated("token", &Secret::from("late".to_owned()), &gate))
        };
        waiting_rx.recv().unwrap();
        live.store(false, Ordering::SeqCst);
        drop(held);

        assert!(matches!(
            writer.join().unwrap(),
            Err(CredentialError::KeychainCancelled)
        ));
        assert_eq!(service.connects(), 0);
        assert!(limiter.lock().unwrap().last.is_none());
        assert!(service.values.lock().unwrap().is_empty());

        store.set("token", &Secret::from("after".to_owned()))?;
        assert_eq!(service.connects(), 1);
        assert_eq!(store.get("token")?.unwrap().expose(), "after");
        Ok(())
    }

    // Given: a worker without a gate of its own, reconnecting for a gated write
    // When: the request gate alone closes while the connection is being opened
    // Then: the reconnection is done, the retry is not, and the call ends as cancelled
    #[cfg(target_os = "linux")]
    #[test]
    fn a_request_gate_closed_while_reconnecting_stops_the_retry() {
        let service = FakeSecretService::new();
        let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let connect_service = service.clone();
        let store = spawn_reconnecting(
            service.session(),
            move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                connect_service.connect()
            },
            &TestClock::new(),
            Arc::default(),
            None,
        );
        service.restart();
        let gate = request_gate(&live, &Arc::default());
        let writer = {
            let store = store.clone();
            thread::spawn(move || store.set_gated("token", &Secret::from("late".to_owned()), &gate))
        };
        entered_rx.recv().unwrap();
        live.store(false, Ordering::SeqCst);
        release_tx.send(()).unwrap();

        assert!(matches!(
            writer.join().unwrap(),
            Err(CredentialError::KeychainCancelled)
        ));
        assert_eq!(service.connects(), 1);
        assert!(service.values.lock().unwrap().is_empty());
    }

    // Given: 同じ limiter を共有する、別々に開いた二つの worker と、停止中の Secret Service
    // When: それぞれがセッション喪失を観測する
    // Then: 頻度制限内の再接続は一度だけで、間隔後にはどちらも復旧できる
    #[cfg(target_os = "linux")]
    #[test]
    fn separately_opened_workers_share_one_reconnect_limit() -> Result<(), CredentialError> {
        let service = FakeSecretService::new();
        let clock = TestClock::new();
        let limiter = Arc::<Mutex<ReconnectLimiter>>::default();
        let open = || {
            let connect_service = service.clone();
            spawn_reconnecting(
                service.session(),
                move || connect_service.connect(),
                &clock,
                limiter.clone(),
                None,
            )
        };
        let (first, second) = (open(), open());
        service.stop();

        assert!(is_session_lost(first.get("token")));
        assert!(is_session_lost(second.get("token")));
        assert_eq!(service.connects(), 1);

        service.restart();
        clock.advance(RECONNECT_MIN_INTERVAL);
        assert_eq!(second.get("token")?, None);
        assert_eq!(service.connects(), 2);
        Ok(())
    }

    // Given: 別の worker が共有ロックを持って再接続している間に、gate を通過して待っている worker
    // When: その待機中に gate が閉じ、再接続間隔が経過した状態で共有ロックが解放される
    // Then: 待っていた worker は接続を開かず取消になり、頻度制限の試行にも数えない
    #[cfg(target_os = "linux")]
    #[test]
    fn a_gate_closed_while_waiting_for_the_shared_limit_opens_no_connection() {
        let service = FakeSecretService::new();
        service.stop();
        let clock = TestClock::new();
        let limiter = Arc::<Mutex<ReconnectLimiter>>::default();
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let connecting = service.clone();
        let holder = spawn_reconnecting(
            service.session(),
            move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                connecting.connect()
            },
            &clock,
            limiter.clone(),
            None,
        );
        let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (waiting_tx, waiting_rx) = mpsc::channel::<()>();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gate: KeyringGate = {
            let live = live.clone();
            Arc::new(move || {
                // 2 回目の確認（再接続の直前）で、共有ロックの待機に入ることを知らせる。
                if asked.fetch_add(1, Ordering::SeqCst) == 1 {
                    waiting_tx.send(()).unwrap();
                    return true;
                }
                live.load(Ordering::SeqCst)
            })
        };
        let waiter = spawn_reconnecting(
            service.session(),
            || unreachable!("a closed gate must not open a connection"),
            &clock,
            limiter.clone(),
            Some(gate),
        );

        let first = thread::spawn(move || holder.get("token"));
        entered_rx.recv().unwrap();
        let second = thread::spawn(move || waiter.get("token"));
        waiting_rx.recv().unwrap();
        live.store(false, Ordering::SeqCst);
        clock.advance(RECONNECT_MIN_INTERVAL);
        release_tx.send(()).unwrap();

        assert!(is_session_lost(first.join().unwrap()));
        assert!(matches!(
            second.join().unwrap(),
            Err(CredentialError::KeychainCancelled)
        ));
        let (last, _) = limiter.lock().unwrap().last.unwrap();
        assert_eq!(last, clock.base, "取消は試行として数えない");
    }

    /// 接続を持たず、サービスの稼働だけを見る backend。OS の default store のように
    /// 一度の再接続で全 worker が直る場合を表す。失敗は `failed` へ通知する。
    #[cfg(target_os = "linux")]
    struct SharedConnection {
        service: Arc<FakeSecretService>,
        failed: Option<mpsc::Sender<()>>,
    }

    #[cfg(target_os = "linux")]
    impl SharedConnection {
        fn check(&self) -> Result<(), Error> {
            if self.service.up.load(Ordering::SeqCst) {
                return Ok(());
            }
            if let Some(failed) = &self.failed {
                let _ = failed.send(());
            }
            Err(Error::PlatformFailure(Box::new(no_session())))
        }
    }

    #[cfg(target_os = "linux")]
    impl KeyringBackend for SharedConnection {
        fn get(&mut self, key: String) -> Result<String, Error> {
            self.check()?;
            let values = self.service.values.lock().unwrap();
            values.get(&key).cloned().ok_or(Error::NoEntry)
        }
        fn set(&mut self, _: String, _: String) -> Result<(), Error> {
            self.check()
        }
        fn delete(&mut self, _: String) -> Result<(), Error> {
            self.check()
        }
    }

    // Given: 一方の worker が再接続中に、同じ障害を観測したもう一方の worker
    // When: 再接続が成功して共有の接続が直る
    // Then: もう一方は再接続せず、自分の操作を再試行して成功する
    #[cfg(target_os = "linux")]
    #[test]
    fn a_worker_that_lost_the_race_retries_on_the_shared_reconnection() {
        let service = FakeSecretService::new();
        service
            .values
            .lock()
            .unwrap()
            .insert("token".to_owned(), "kept".to_owned());
        service.stop();
        let clock = TestClock::new();
        let limiter = Arc::<Mutex<ReconnectLimiter>>::default();
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (failed_tx, failed_rx) = mpsc::channel::<()>();
        let connecting = service.clone();
        let first = spawn_reconnecting(
            SharedConnection {
                service: service.clone(),
                failed: None,
            },
            move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                connecting.connects.fetch_add(1, Ordering::SeqCst);
                connecting.up.store(true, Ordering::SeqCst);
                Ok(Box::new(SharedConnection {
                    service: connecting.clone(),
                    failed: None,
                }))
            },
            &clock,
            limiter.clone(),
            None,
        );
        let second = spawn_reconnecting(
            SharedConnection {
                service: service.clone(),
                failed: Some(failed_tx),
            },
            || unreachable!("the second worker must not reconnect"),
            &clock,
            limiter,
            None,
        );

        let reader = thread::spawn(move || first.get("token"));
        entered_rx.recv().unwrap();
        let waiting = thread::spawn(move || second.get("token"));
        failed_rx.recv().unwrap();
        release_tx.send(()).unwrap();

        assert_eq!(reader.join().unwrap().unwrap().unwrap().expose(), "kept");
        assert_eq!(waiting.join().unwrap().unwrap().unwrap().expose(), "kept");
        assert_eq!(service.connects(), 1);
    }
}
