//! Run/catalog 共用 client の接続再利用の実測。
//!
//! reqwest の `Client` を clone したことや `remote_addr()` の一致は再利用の証拠にならない。
//! 新規接続の成功を connector 層で観測して (local, remote) の socket pair を未使用として
//! 登録し、応答の拡張に載る同じ組が最初に現れたとき `false`、以後 `true` とする。
//! アドレスはメモリ内の照合にだけ使い、出力しない。追跡できない応答は `None`。

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use hyper_util::client::legacy::connect::{Connection, HttpInfo};
use tower::{Layer, Service};

type SocketPair = (SocketAddr, SocketAddr);

/// 追跡する接続の上限。超えたら古い順に忘れ、その接続の応答は `None` になる。
const TRACKED_CONNECTIONS: usize = 128;

#[derive(Default)]
struct Tracked {
    used: HashMap<SocketPair, bool>,
    order: VecDeque<SocketPair>,
}

/// Run/catalog 共用 client と、その接続の使用状況。
#[derive(Clone)]
pub(super) struct ObservedHttp {
    pub(super) client: reqwest::Client,
    pub(super) connections: Arc<ConnectionTracker>,
}

/// client ごとの、接続が既に使われたかの有界な表。
#[derive(Default)]
pub(super) struct ConnectionTracker(Mutex<Tracked>);

impl ConnectionTracker {
    fn tracked(&self) -> std::sync::MutexGuard<'_, Tracked> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 新規接続の成功。同じ組が再登場した場合も未使用へ戻す。
    fn register_new(&self, pair: SocketPair) {
        let mut tracked = self.tracked();
        if tracked.used.insert(pair, false).is_some() {
            tracked.order.retain(|known| *known != pair);
        }
        tracked.order.push_back(pair);
        while tracked.order.len() > TRACKED_CONNECTIONS {
            if let Some(oldest) = tracked.order.pop_front() {
                tracked.used.remove(&oldest);
            }
        }
    }

    /// 応答が載った接続を使用済みにし、これが最初の使用でなければ `Some(true)`。
    /// 追跡していない接続は `None`。
    pub(super) fn note_response(&self, response: &reqwest::Response) -> Option<bool> {
        let info = response.extensions().get::<HttpInfo>()?;
        self.note_pair((info.local_addr(), info.remote_addr()))
    }

    fn note_pair(&self, pair: SocketPair) -> Option<bool> {
        let mut tracked = self.tracked();
        let used = tracked.used.get_mut(&pair)?;
        Some(std::mem::replace(used, true))
    }
}

/// reqwest の connector へ差し込み、新規接続の成功を [`ConnectionTracker`] へ登録する層。
#[derive(Clone)]
pub(super) struct ObserveConnections(pub(super) Arc<ConnectionTracker>);

impl<S> Layer<S> for ObserveConnections {
    type Service = ObservedConnector<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ObservedConnector {
            inner,
            tracker: self.0.clone(),
        }
    }
}

#[derive(Clone)]
pub(super) struct ObservedConnector<S> {
    inner: S,
    tracker: Arc<ConnectionTracker>,
}

impl<S, Request> Service<Request> for ObservedConnector<S>
where
    S: Service<Request>,
    S::Response: Connection + Send + 'static,
    S::Error: Send + 'static,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        let connecting = self.inner.call(request);
        let tracker = self.tracker.clone();
        Box::pin(async move {
            let connection = connecting.await?;
            let mut extensions = http::Extensions::new();
            connection.connected().get_extras(&mut extensions);
            if let Some(info) = extensions.get::<HttpInfo>() {
                tracker.register_new((info.local_addr(), info.remote_addr()));
            }
            Ok(connection)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(local: u16, remote: u16) -> SocketPair {
        (
            SocketAddr::from(([127, 0, 0, 1], local)),
            SocketAddr::from(([127, 0, 0, 1], remote)),
        )
    }

    // Given: a connection registered as new / When: responses arrive on it
    // Then: the first is a first use, the rest are reuse, and an unknown connection is unknown
    #[test]
    fn first_response_on_a_new_connection_is_not_a_reuse() {
        let tracker = ConnectionTracker::default();
        tracker.register_new(pair(1, 80));

        assert_eq!(tracker.note_pair(pair(1, 80)), Some(false));
        assert_eq!(tracker.note_pair(pair(1, 80)), Some(true));
        assert_eq!(tracker.note_pair(pair(2, 80)), None);
    }

    // Given: a used connection / When: the same socket pair is connected again
    // Then: it is a new connection and its first use is not a reuse
    #[test]
    fn a_reappearing_socket_pair_starts_over() {
        let tracker = ConnectionTracker::default();
        tracker.register_new(pair(1, 80));
        assert_eq!(tracker.note_pair(pair(1, 80)), Some(false));

        tracker.register_new(pair(1, 80));

        assert_eq!(tracker.note_pair(pair(1, 80)), Some(false));
        assert_eq!(tracker.tracked().order.len(), 1);
    }

    // Given: more connections than the table holds / When: the oldest one answers
    // Then: it is forgotten (unknown) and the table stays bounded
    #[test]
    fn the_table_is_bounded_and_forgets_the_oldest_connection() {
        let tracker = ConnectionTracker::default();
        for port in 0..=TRACKED_CONNECTIONS as u16 {
            tracker.register_new(pair(port, 80));
        }

        assert_eq!(tracker.tracked().used.len(), TRACKED_CONNECTIONS);
        assert_eq!(tracker.note_pair(pair(0, 80)), None);
        assert_eq!(
            tracker.note_pair(pair(TRACKED_CONNECTIONS as u16, 80)),
            Some(false)
        );
    }
}
