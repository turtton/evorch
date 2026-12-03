//! Endpoint-local eligibility, single-flight negotiation, and typed fallback policy.
use super::super::status_error;
use crate::ProviderError;
use event_bus::CursorRunSseReason;
use http::{StatusCode, Uri};
use hyper_util::client::proxy::matcher::Matcher;
use reqwest::Url;
use std::{
    collections::HashMap,
    io,
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    time::Duration,
};
use tokio::time::Instant;

const COOLDOWN: Duration = Duration::from_secs(600);
const MAX_ENDPOINTS: usize = 128;
static MEMORY: LazyLock<Arc<Memory>> = LazyLock::new(Arc::default);

#[derive(Clone)]
pub(in crate::provider::cursor) enum Selection {
    H1(CursorRunSseReason),
    H2(H2Target),
}

impl Selection {
    pub(in crate::provider::cursor) fn new(endpoint: Url) -> Self {
        Self::with_matcher(endpoint, &Matcher::from_system())
    }

    pub(in crate::provider::cursor) fn with_matcher(endpoint: Url, matcher: &Matcher) -> Self {
        if endpoint.scheme() != "https" {
            return Self::H1(CursorRunSseReason::PlainHttp);
        }
        match endpoint.as_str().parse::<Uri>() {
            Ok(uri) if matcher.intercept(&uri).is_none() => Self::H2(H2Target {
                key: endpoint.as_str().trim_end_matches('/').into(),
                endpoint,
                memory: MEMORY.clone(),
            }),
            _ => Self::H1(CursorRunSseReason::Proxy),
        }
    }
}

#[derive(Default)]
struct Memory(Mutex<HashMap<String, Entry>>);

impl Memory {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct Entry {
    active: usize,
    probing: bool,
    supported: bool,
    cooldown: Option<Instant>,
    last_use: Instant,
}

#[derive(Clone)]
pub(in crate::provider::cursor) struct H2Target {
    key: String,
    pub(super) endpoint: Url,
    memory: Arc<Memory>,
}

impl H2Target {
    pub(super) fn acquire(&self) -> Result<Lease, CursorRunSseReason> {
        let mut entries = self.memory.lock();
        let now = Instant::now();
        if !entries.contains_key(&self.key) && entries.len() >= MAX_ENDPOINTS {
            // Never evict an active negotiation or an unexpired cooldown.
            let victim = entries
                .iter()
                .filter(|(_, entry)| entry.active == 0 && !entry.is_cooling(now))
                .min_by_key(|(_, entry)| entry.last_use)
                .map(|(key, _)| key.clone());
            entries.remove(&victim.ok_or(CursorRunSseReason::Negotiating)?);
        }
        let entry = entries.entry(self.key.clone()).or_insert(Entry {
            active: 0,
            probing: false,
            supported: false,
            cooldown: None,
            last_use: now,
        });
        if entry.is_cooling(now) {
            return Err(CursorRunSseReason::Cooldown);
        }
        if entry.probing {
            return Err(CursorRunSseReason::Negotiating);
        }
        entry.last_use = now;
        entry.active += 1;
        entry.probing = !entry.supported;
        Ok(Lease {
            target: self.clone(),
            probe: entry.probing,
        })
    }

    pub(super) fn fail(&self, failure: H2Failure) -> ProviderError {
        if failure.action() != FailureAction::Return {
            let mut entries = self.memory.lock();
            let entry = entries
                .get_mut(&self.key)
                .expect("H2 failure during active Run");
            entry.supported = false;
            entry.cooldown = Some(Instant::now() + COOLDOWN);
        }
        failure.into_provider()
    }
}

impl Entry {
    fn is_cooling(&self, now: Instant) -> bool {
        self.cooldown.is_some_and(|until| now < until)
    }
}

pub(super) struct Lease {
    target: H2Target,
    probe: bool,
}

impl Lease {
    pub(super) fn supported(&mut self) {
        if self.probe {
            let mut entries = self.target.memory.lock();
            let entry = entries
                .get_mut(&self.target.key)
                .expect("active negotiation");
            entry.probing = false;
            if !entry.is_cooling(Instant::now()) {
                entry.supported = true;
                entry.cooldown = None;
            }
            self.probe = false;
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut entries = self.target.memory.lock();
        let entry = entries.get_mut(&self.target.key).expect("active Run");
        entry.active -= 1;
        if self.probe {
            entry.probing = false;
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FailureAction {
    Fallback,
    Cooldown,
    Return,
}

#[derive(Debug)]
pub(super) enum H2Failure {
    // Used only before successfully submitting request HEADERS to h2.
    Negotiation,
    ConnectTimeout,
    Certificate,
    // Only opening response HEADERS can carry a definitive refusal. The
    // caller has not received any server messages at this stage.
    OpeningStatus(StatusCode),
    Stream(h2::Error),
    ConnectionIo(io::Error),
    SendTimeout,
    DrainTimeout,
    ReadTimeout,
    Application(ProviderError),
}

impl From<h2::Error> for H2Failure {
    fn from(error: h2::Error) -> Self {
        if error.is_io() {
            Self::ConnectionIo(error.into_io().expect("h2 I/O error"))
        } else {
            Self::Stream(error)
        }
    }
}

impl H2Failure {
    pub(super) fn action(&self) -> FailureAction {
        match self {
            Self::Negotiation
            | Self::ConnectTimeout
            | Self::OpeningStatus(StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED) => {
                FailureAction::Fallback
            }
            Self::Stream(_) | Self::ConnectionIo(_) | Self::SendTimeout | Self::DrainTimeout => {
                FailureAction::Cooldown
            }
            Self::Certificate
            | Self::OpeningStatus(_)
            | Self::ReadTimeout
            | Self::Application(_) => FailureAction::Return,
        }
    }

    fn into_provider(self) -> ProviderError {
        match self {
            Self::Negotiation => transport_error("Cursor H2 negotiation failed"),
            Self::Certificate => transport_error("Cursor H2 certificate validation failed"),
            Self::ConnectTimeout | Self::SendTimeout | Self::DrainTimeout | Self::ReadTimeout => {
                ProviderError::Timeout
            }
            Self::OpeningStatus(status) => status_error(status.as_u16(), "Cursor Run failed"),
            // h2's Display includes peer-controlled GOAWAY debug bytes.
            Self::Stream(error) => match error.reason() {
                Some(reason) => transport_error(&format!("Cursor H2 stream failed: {reason}")),
                None => transport_error("Cursor H2 stream failed"),
            },
            Self::ConnectionIo(error) => {
                transport_error(&format!("Cursor H2 connection failed: {}", error.kind()))
            }
            Self::Application(error) => error,
        }
    }
}

fn transport_error(message: &str) -> ProviderError {
    ProviderError::Transport {
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(url: &str, memory: &Arc<Memory>) -> H2Target {
        let Selection::H2(mut target) =
            Selection::with_matcher(url.parse().unwrap(), &Matcher::builder().build())
        else {
            panic!("test endpoint must be eligible for H2");
        };
        target.memory = memory.clone();
        target
    }

    #[tokio::test(start_paused = true)]
    async fn cooldown_is_endpoint_scoped_and_renegotiated_only_on_demand_after_ten_minutes() {
        let memory = Arc::new(Memory::default());
        let original = target("https://LOCALHOST:443/api/", &memory);
        let same = target("https://localhost/api", &memory);
        let other = target("https://localhost/other", &memory);
        let lease = original.acquire().unwrap();
        assert!(matches!(
            same.acquire(),
            Err(CursorRunSseReason::Negotiating)
        ));
        assert!(other.acquire().is_ok());
        drop(lease); // Cancel before deciding support; release the trial slot.
        let lease = same.acquire().unwrap();
        assert!(matches!(
            original.fail(H2Failure::ConnectTimeout),
            ProviderError::Timeout
        ));
        drop(lease);
        tokio::time::advance(COOLDOWN - Duration::from_millis(1)).await;
        assert!(matches!(
            original.acquire(),
            Err(CursorRunSseReason::Cooldown)
        ));
        assert!(other.acquire().is_ok());
        tokio::time::advance(Duration::from_millis(1)).await;
        let mut lease = same.acquire().unwrap();
        assert!(matches!(
            original.acquire(),
            Err(CursorRunSseReason::Negotiating)
        ));
        lease.supported();
        assert!(
            original.acquire().is_ok(),
            "success releases the negotiation slot, not the Run"
        );
    }

    #[test]
    fn memory_stays_bounded_without_evicting_cooldowns_or_active_trials() {
        let memory = Arc::new(Memory::default());
        let targets: Vec<_> = (0..MAX_ENDPOINTS)
            .map(|id| target(&format!("https://localhost/{id}"), &memory))
            .collect();
        let mut leases: Vec<_> = targets
            .iter()
            .map(|target| target.acquire().unwrap())
            .collect();
        let extra = target("https://localhost/extra", &memory);
        assert!(matches!(
            extra.acquire(),
            Err(CursorRunSseReason::Negotiating)
        ));
        targets.last().unwrap().fail(H2Failure::Negotiation);
        leases.pop();
        assert!(matches!(
            extra.acquire(),
            Err(CursorRunSseReason::Negotiating)
        ));
        leases.pop();
        assert!(extra.acquire().is_ok());
        assert_eq!(memory.lock().len(), MAX_ENDPOINTS);
        assert!(matches!(
            targets.last().unwrap().acquire(),
            Err(CursorRunSseReason::Cooldown)
        ));
    }

    #[test]
    fn proxy_matcher_honors_no_proxy_without_probing() {
        let matcher = Matcher::builder()
            .https("http://localhost:9080")
            .no("example.test,127.0.0.0/8")
            .build();
        let route = |url: &str| Selection::with_matcher(url.parse().unwrap(), &matcher);
        assert!(matches!(
            route("https://example.test/path"),
            Selection::H2(_)
        ));
        assert!(matches!(route("https://127.0.0.1/path"), Selection::H2(_)));
        assert!(matches!(
            route("https://other.test/path"),
            Selection::H1(CursorRunSseReason::Proxy)
        ));
        assert!(matches!(
            route("http://example.test/path"),
            Selection::H1(CursorRunSseReason::PlainHttp)
        ));
    }

    #[test]
    fn only_typed_h2_and_send_or_drain_failures_latch_after_headers() {
        let cases = [
            (H2Failure::Negotiation, FailureAction::Fallback),
            (H2Failure::ConnectTimeout, FailureAction::Fallback),
            (
                H2Failure::OpeningStatus(StatusCode::METHOD_NOT_ALLOWED),
                FailureAction::Fallback,
            ),
            (
                H2Failure::OpeningStatus(StatusCode::NOT_IMPLEMENTED),
                FailureAction::Fallback,
            ),
            (H2Failure::Certificate, FailureAction::Return),
            (
                H2Failure::Stream(h2::Reason::REFUSED_STREAM.into()),
                FailureAction::Cooldown,
            ),
            (
                H2Failure::ConnectionIo(io::ErrorKind::ConnectionReset.into()),
                FailureAction::Cooldown,
            ),
            (H2Failure::SendTimeout, FailureAction::Cooldown),
            (H2Failure::DrainTimeout, FailureAction::Cooldown),
            (H2Failure::ReadTimeout, FailureAction::Return),
            (
                H2Failure::OpeningStatus(StatusCode::TOO_MANY_REQUESTS),
                FailureAction::Return,
            ),
            (
                H2Failure::Application(status_error(501, "Connect unimplemented")),
                FailureAction::Return,
            ),
            (
                H2Failure::Application(super::super::protocol_error("Malformed frame")),
                FailureAction::Return,
            ),
        ];
        for (failure, action) in cases {
            let target = target("https://localhost", &Arc::new(Memory::default()));
            let initial = target.acquire().unwrap();
            assert_eq!(failure.action(), action, "{failure:?}");
            target.fail(failure);
            drop(initial);
            assert_eq!(
                matches!(target.acquire(), Err(CursorRunSseReason::Cooldown)),
                action != FailureAction::Return
            );
        }
    }
}
