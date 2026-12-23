//! Restricted egress relay for a sandboxed inference child (ADR 0048, decision 4).
//!
//! On Linux the child's network namespace has no route at all; its only way out is a
//! Unix socket bound into it, served here. On macOS Seatbelt cannot give the child a
//! private loopback, so the host serves the relay on a TCP listener on `127.0.0.1:0`
//! that it binds before the child's profile names its port, and holds for the
//! launch's lifetime (ADR 0053 D3). The relay accepts HTTP `CONNECT host:port`
//! and nothing else, tunnels bytes unchanged (so the child's own TLS and hostname
//! verification stay in force) and only for destinations on an exact allow list.
//! This is the enforcement; [`crate::NetworkPolicy`] is not.

use std::{
    collections::BTreeSet,
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite},
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UnixListener},
    sync::{Semaphore, watch},
};

const MAX_HEAD_BYTES: usize = 8 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 32;
const MAX_RECORDED_DENIALS: usize = 64;
/// The first and the longest pause after an accept that failed for want of a resource.
const ACCEPT_BACKOFF: (Duration, Duration) = (Duration::from_millis(10), Duration::from_secs(1));

/// Exact `host:port` destinations a child may reach through the relay.
#[derive(Debug, Clone, Default)]
pub struct EgressPolicy {
    allowed: BTreeSet<(String, u16)>,
}

impl EgressPolicy {
    pub fn new<I, S>(destinations: I) -> Self
    where
        I: IntoIterator<Item = (S, u16)>,
        S: AsRef<str>,
    {
        Self {
            allowed: destinations
                .into_iter()
                .map(|(host, port)| (canonical_host(host.as_ref()), port))
                .collect(),
        }
    }

    /// The inference endpoint only. Any further official host (for example for
    /// sign-in) must be added deliberately once its need is confirmed.
    pub fn anthropic_inference() -> Self {
        Self::new([("api.anthropic.com", 443)])
    }

    /// What a launch with a dedicated, officially signed-in profile may reach: inference and
    /// profile lookups on `api.anthropic.com:443`, and the OAuth token refresh Claude Code
    /// (2.1.329, and the pinned 2.1.355 in the expired-profile test) posts to
    /// `https://platform.claude.com/v1/oauth/token` when the access token has expired. Nothing
    /// else is reachable.
    pub fn anthropic_live() -> Self {
        Self::new([("api.anthropic.com", 443), ("platform.claude.com", 443)])
    }

    pub fn allows(&self, host: &str, port: u16) -> bool {
        self.allowed.contains(&(canonical_host(host), port))
    }
}

fn canonical_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

type Connected = Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send>>;

/// Opens the upstream connection for an allowed destination.
pub type Connector = Arc<dyn Fn(String, u16) -> Connected + Send + Sync>;

/// Resolves the name itself and refuses every address that is not globally
/// routable, so an allowed name cannot be turned into loopback/LAN access.
pub fn global_only_connector() -> Connector {
    Arc::new(|host, port| {
        Box::pin(async move {
            let mut last = io::Error::new(
                io::ErrorKind::PermissionDenied,
                "no globally routable address",
            );
            for address in tokio::net::lookup_host((host.as_str(), port)).await? {
                if !is_global(address.ip()) {
                    continue;
                }
                match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await {
                    Ok(Ok(stream)) => return Ok(stream),
                    Ok(Err(error)) => last = error,
                    Err(_) => last = io::ErrorKind::TimedOut.into(),
                }
            }
            Err(last)
        }) as Connected
    })
}

pub(crate) fn is_global(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_global_v4(v4),
            None => is_global_v6(v6),
        },
    }
}

fn is_global_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || (a == 100 && (64..128).contains(&b))
        || a >= 240)
}

fn is_global_v6(ip: Ipv6Addr) -> bool {
    let first = ip.segments()[0];
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (first & 0xfe00) == 0xfc00
        || (first & 0xffc0) == 0xfe80
        || (first == 0x2001 && ip.segments()[1] == 0x0db8))
}

/// Counters a test or the host can inspect.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EgressStats {
    /// Tunnels opened to an allowed destination.
    pub allowed: u64,
    /// Requests refused (not CONNECT, not on the allow list, or malformed).
    pub denied: u64,
    /// Destinations refused, as `host:port`, at most 64, for diagnosis.
    pub denied_destinations: Vec<String>,
    /// Tunnels opened per allowed destination, as `host:port`.
    pub allowed_destinations: std::collections::BTreeMap<String, u64>,
}

#[derive(Default)]
struct Counters {
    allowed: AtomicU64,
    denied: AtomicU64,
    denied_destinations: Mutex<Vec<String>>,
    allowed_destinations: Mutex<std::collections::BTreeMap<String, u64>>,
}

/// A running relay. Dropping it stops accepting and removes the socket (a loopback
/// relay closes its listener).
///
/// The relay holds its listener itself, not only through its accept task, so the
/// binding (and the loopback port a child's profile names) stays owned for the
/// relay's whole life. The task retries the accept errors that concern one
/// connection or a passing want of resources; any other ends it, and the relay then
/// reports the failure through [`failure`](Self::failure) and [`failed`](Self::failed)
/// instead of looking as if it still served.
pub struct EgressRelay {
    endpoint: Endpoint,
    counters: Arc<Counters>,
    _binding: Arc<dyn std::any::Any + Send + Sync>,
    failure: watch::Receiver<Option<String>>,
    task: tokio::task::JoinHandle<()>,
}

/// Where a relay accepts its connections.
enum Endpoint {
    Socket(PathBuf),
    Loopback(SocketAddr),
}

impl EgressRelay {
    /// Listens on `socket` (which must not exist). Must run inside a Tokio runtime.
    ///
    /// # Errors
    /// The socket cannot be created.
    pub fn start(socket: PathBuf, policy: EgressPolicy, connector: Connector) -> io::Result<Self> {
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        Ok(Self::serving(
            listener,
            Endpoint::Socket(socket),
            policy,
            connector,
        ))
    }

    /// Listens on a fresh TCP port of `127.0.0.1`, which the relay holds until it is
    /// dropped (ADR 0053 D3). Must run inside a Tokio runtime.
    ///
    /// Any local process of any user can connect to it; it reaches only the policy's
    /// destinations, with nothing added, as the socket relay does.
    ///
    /// # Errors
    /// The port cannot be bound.
    pub fn start_loopback(policy: EgressPolicy, connector: Connector) -> io::Result<Self> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let listener = TcpListener::from_std(listener)?;
        let address = listener.local_addr()?;
        Ok(Self::serving(
            listener,
            Endpoint::Loopback(address),
            policy,
            connector,
        ))
    }

    fn serving(
        listener: impl Accepting,
        endpoint: Endpoint,
        policy: EgressPolicy,
        connector: Connector,
    ) -> Self {
        let listener = Arc::new(listener);
        let counters = Arc::new(Counters::default());
        let (report, failure) = watch::channel(None);
        let task = accept_loop(
            Arc::clone(&listener),
            policy,
            connector,
            Arc::clone(&counters),
            report,
        );
        Self {
            endpoint,
            counters,
            _binding: listener,
            failure,
            task,
        }
    }

    /// Why the relay stopped accepting, once it has; `None` while it serves.
    pub fn failure(&self) -> Option<String> {
        let failure = self.failure.borrow();
        match &*failure {
            Some(why) => Some(why.clone()),
            None if self.failure.has_changed().is_err() => Some(ACCEPT_TASK_ENDED.to_owned()),
            None => None,
        }
    }

    /// Resolves once the relay has stopped accepting, with why; never while it serves.
    pub async fn failed(&self) -> String {
        let mut failure = self.failure.clone();
        loop {
            if let Some(why) = failure.borrow_and_update().clone() {
                return why;
            }
            if failure.changed().await.is_err() {
                return failure
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| ACCEPT_TASK_ENDED.to_owned());
            }
        }
    }

    /// The socket of a relay started with [`start`](Self::start).
    pub fn socket_path(&self) -> Option<&Path> {
        match &self.endpoint {
            Endpoint::Socket(socket) => Some(socket),
            Endpoint::Loopback(_) => None,
        }
    }

    /// The port of a relay started with [`start_loopback`](Self::start_loopback).
    pub fn loopback_port(&self) -> Option<u16> {
        match &self.endpoint {
            Endpoint::Socket(_) => None,
            Endpoint::Loopback(address) => Some(address.port()),
        }
    }

    pub fn stats(&self) -> EgressStats {
        EgressStats {
            allowed: self.counters.allowed.load(Ordering::Relaxed),
            denied: self.counters.denied.load(Ordering::Relaxed),
            denied_destinations: self
                .counters
                .denied_destinations
                .lock()
                .map(|list| list.clone())
                .unwrap_or_default(),
            allowed_destinations: self
                .counters
                .allowed_destinations
                .lock()
                .map(|map| map.clone())
                .unwrap_or_default(),
        }
    }
}

impl Drop for EgressRelay {
    fn drop(&mut self) {
        self.task.abort();
        if let Endpoint::Socket(socket) = &self.endpoint {
            let _ = std::fs::remove_file(socket);
        }
    }
}

const ACCEPT_TASK_ENDED: &str = "the egress relay's accept task ended";

/// A listener the relay accepts on.
trait Accepting: Send + Sync + 'static {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    fn next(&self) -> impl Future<Output = io::Result<Self::Stream>> + Send;
}

impl Accepting for UnixListener {
    type Stream = tokio::net::UnixStream;
    async fn next(&self) -> io::Result<Self::Stream> {
        self.accept().await.map(|(stream, _)| stream)
    }
}

impl Accepting for TcpListener {
    type Stream = TcpStream;
    async fn next(&self) -> io::Result<Self::Stream> {
        self.accept().await.map(|(stream, _)| stream)
    }
}

/// What an accept error means for the listener.
#[derive(Debug, PartialEq, Eq)]
enum AcceptError {
    /// It concerns the one connection being accepted (aborted, reset, interrupted).
    Connection,
    /// The process or the system is short of a resource for now; retry after a pause.
    Exhausted,
    /// The listener itself is broken; nothing more can be accepted.
    Terminal,
}

fn classify(error: &io::Error) -> AcceptError {
    use io::ErrorKind;
    match error.raw_os_error() {
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM) => {
            return AcceptError::Exhausted;
        }
        Some(libc::EPROTO | libc::ENETDOWN | libc::ENETUNREACH | libc::EHOSTUNREACH) => {
            return AcceptError::Connection;
        }
        _ => {}
    }
    match error.kind() {
        ErrorKind::ConnectionAborted
        | ErrorKind::ConnectionReset
        | ErrorKind::Interrupted
        | ErrorKind::WouldBlock
        | ErrorKind::TimedOut => AcceptError::Connection,
        ErrorKind::OutOfMemory => AcceptError::Exhausted,
        _ => AcceptError::Terminal,
    }
}

/// Accepts on `listener` until it breaks, serving each connection under the connection
/// limit, and reports the break through `report`.
fn accept_loop<L: Accepting>(
    listener: Arc<L>,
    policy: EgressPolicy,
    connector: Connector,
    counters: Arc<Counters>,
    report: watch::Sender<Option<String>>,
) -> tokio::task::JoinHandle<()> {
    let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let policy = Arc::new(policy);
    tokio::spawn(async move {
        let mut backoff = ACCEPT_BACKOFF.0;
        loop {
            let stream = match listener.next().await {
                Ok(stream) => stream,
                Err(error) => match classify(&error) {
                    AcceptError::Connection => {
                        tracing::debug!(%error, "egress relay accept failed for one connection");
                        tokio::task::yield_now().await;
                        continue;
                    }
                    AcceptError::Exhausted => {
                        tracing::warn!(%error, ?backoff, "egress relay accept is short of resources");
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(ACCEPT_BACKOFF.1);
                        continue;
                    }
                    AcceptError::Terminal => {
                        tracing::error!(%error, "egress relay stopped accepting");
                        report.send_replace(Some(format!(
                            "the egress relay stopped accepting: {error}"
                        )));
                        return;
                    }
                },
            };
            backoff = ACCEPT_BACKOFF.0;
            let Ok(permit) = Arc::clone(&limit).try_acquire_owned() else {
                continue; // over the limit: close the connection
            };
            let (policy, connector, counters) = (
                Arc::clone(&policy),
                Arc::clone(&connector),
                Arc::clone(&counters),
            );
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(error) = serve(stream, &policy, &connector, &counters).await {
                    tracing::debug!(%error, "egress relay connection ended");
                }
            });
        }
    })
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    mut client: S,
    policy: &EgressPolicy,
    connector: &Connector,
    counters: &Counters,
) -> io::Result<()> {
    let (head, rest) = match tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut client)).await {
        Ok(Ok(parts)) => parts,
        Ok(Err(error)) => return Err(error),
        Err(_) => return Err(io::ErrorKind::TimedOut.into()),
    };
    let deny = |destination: String| {
        counters.denied.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut list) = counters.denied_destinations.lock()
            && list.len() < MAX_RECORDED_DENIALS
        {
            list.push(destination);
        }
    };
    let (host, port) = match parse_connect(&head) {
        Ok(destination) => destination,
        Err(status) => {
            deny("<malformed>".to_owned());
            return respond(&mut client, status).await;
        }
    };
    if !policy.allows(&host, port) {
        deny(format!("{host}:{port}"));
        return respond(&mut client, "403 Forbidden").await;
    }
    let mut upstream =
        match tokio::time::timeout(CONNECT_TIMEOUT, connector(host.clone(), port)).await {
            Ok(Ok(stream)) => stream,
            _ => return respond(&mut client, "502 Bad Gateway").await,
        };
    counters.allowed.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut map) = counters.allowed_destinations.lock() {
        *map.entry(format!("{host}:{port}")).or_default() += 1;
    }
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    if !rest.is_empty() {
        upstream.write_all(&rest).await?;
    }
    tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
    Ok(())
}

async fn respond<S: AsyncWrite + Unpin>(client: &mut S, status: &str) -> io::Result<()> {
    client
        .write_all(
            format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .as_bytes(),
        )
        .await?;
    client.shutdown().await
}

/// Reads up to the blank line; returns the head and any bytes read past it.
async fn read_head<S: AsyncRead + Unpin>(client: &mut S) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buffer = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let rest = buffer.split_off(end + 4);
            return Ok((buffer, rest));
        }
        if buffer.len() > MAX_HEAD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request head too large",
            ));
        }
        let read = client.read(&mut chunk).await?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// `CONNECT host:port HTTP/1.x`, the only request the relay understands.
fn parse_connect(head: &[u8]) -> Result<(String, u16), &'static str> {
    let line = head
        .split(|byte| *byte == b'\r')
        .next()
        .and_then(|line| std::str::from_utf8(line).ok())
        .ok_or("400 Bad Request")?;
    let mut parts = line.split(' ');
    let (method, target, version) = (parts.next(), parts.next(), parts.next());
    if parts.next().is_some() || !version.is_some_and(|v| v.starts_with("HTTP/1.")) {
        return Err("400 Bad Request");
    }
    if method != Some("CONNECT") {
        return Err("405 Method Not Allowed");
    }
    let (host, port) = target
        .and_then(|t| t.rsplit_once(':'))
        .ok_or("400 Bad Request")?;
    let port: u16 = port.parse().map_err(|_| "400 Bad Request")?;
    // Literal addresses, bracketed or not, are never a destination name.
    if host.is_empty()
        || host.starts_with('[')
        || host.parse::<SocketAddr>().is_ok()
        || host.parse::<IpAddr>().is_ok()
    {
        return Err("403 Forbidden");
    }
    Ok((canonical_host(host), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_requests_parse_and_everything_else_is_refused() {
        assert_eq!(
            parse_connect(b"CONNECT API.Anthropic.com.:443 HTTP/1.1\r\nHost: x\r\n\r\n"),
            Ok(("api.anthropic.com".to_owned(), 443))
        );
        assert_eq!(
            parse_connect(b"GET http://api.anthropic.com/ HTTP/1.1\r\n\r\n"),
            Err("405 Method Not Allowed")
        );
        assert_eq!(
            parse_connect(b"CONNECT 192.0.2.1:443 HTTP/1.1\r\n\r\n"),
            Err("403 Forbidden")
        );
        assert_eq!(
            parse_connect(b"CONNECT [::1]:443 HTTP/1.1\r\n\r\n"),
            Err("403 Forbidden")
        );
        assert_eq!(
            parse_connect(b"CONNECT api.anthropic.com HTTP/1.1\r\n\r\n"),
            Err("400 Bad Request")
        );
        assert_eq!(
            parse_connect(b"CONNECT a:b:443 HTTP/1.1 extra\r\n\r\n"),
            Err("400 Bad Request")
        );
        assert_eq!(parse_connect(b"\xff\xfe\r\n\r\n"), Err("400 Bad Request"));
    }

    #[test]
    fn the_policy_is_an_exact_host_and_port_match() {
        let policy = EgressPolicy::anthropic_inference();
        assert!(policy.allows("api.anthropic.com", 443));
        assert!(policy.allows("API.ANTHROPIC.COM.", 443));
        assert!(!policy.allows("api.anthropic.com", 80));
        assert!(!policy.allows("evil.api.anthropic.com", 443));
        assert!(!policy.allows("anthropic.com", 443));
        assert!(!EgressPolicy::default().allows("api.anthropic.com", 443));
    }

    #[test]
    fn only_globally_routable_addresses_pass_the_default_connector_filter() {
        for local in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "2001:db8::1",
        ] {
            assert!(!is_global(local.parse().unwrap()), "{local}");
        }
        for public in ["160.79.104.10", "8.8.8.8", "2606:4700::1"] {
            assert!(is_global(public.parse().unwrap()), "{public}");
        }
    }

    async fn relay_with(
        policy: EgressPolicy,
        target: SocketAddr,
    ) -> (tempfile::TempDir, EgressRelay) {
        let dir = tempfile::tempdir().unwrap();
        let connector: Connector = Arc::new(move |_, _| {
            Box::pin(async move { TcpStream::connect(target).await }) as Connected
        });
        let relay = EgressRelay::start(dir.path().join("relay.sock"), policy, connector).unwrap();
        (dir, relay)
    }

    async fn exchange(relay: &EgressRelay, request: &[u8]) -> Vec<u8> {
        match relay.socket_path() {
            Some(socket) => {
                exchange_on(
                    tokio::net::UnixStream::connect(socket).await.unwrap(),
                    request,
                )
                .await
            }
            None => {
                let port = relay.loopback_port().unwrap();
                exchange_on(
                    TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                        .await
                        .unwrap(),
                    request,
                )
                .await
            }
        }
    }

    async fn exchange_on<S: AsyncRead + AsyncWrite + Unpin>(
        mut client: S,
        request: &[u8],
    ) -> Vec<u8> {
        // The relay may close before it has read all of a refused request; the
        // rest then cannot be sent, which is not the outcome under test.
        if let Err(error) = client.write_all(request).await {
            assert!(
                matches!(
                    error.kind(),
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                ),
                "{error}"
            );
        }
        let mut response = Vec::new();
        let mut chunk = [0u8; 256];
        while let Ok(Ok(read)) =
            tokio::time::timeout(Duration::from_millis(500), client.read(&mut chunk)).await
        {
            if read == 0 {
                break;
            }
            response.extend_from_slice(&chunk[..read]);
            if response.windows(4).any(|w| w == b"\r\n\r\n")
                && !response.ends_with(b"Established\r\n\r\n")
            {
                break;
            }
            if response.ends_with(b"pong") {
                break;
            }
        }
        response
    }

    /// An upstream that answers `ping` with `pong`.
    async fn pong_upstream() -> SocketAddr {
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = upstream.accept().await {
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4];
                    if stream.read_exact(&mut buffer).await.is_ok() && &buffer == b"ping" {
                        let _ = stream.write_all(b"pong").await;
                    }
                });
            }
        });
        target
    }

    #[tokio::test]
    async fn an_allowed_destination_is_tunnelled_and_others_are_refused() {
        let target = pong_upstream().await;
        let (_dir, relay) = relay_with(EgressPolicy::anthropic_inference(), target).await;

        let tunnelled = exchange(
            &relay,
            b"CONNECT api.anthropic.com:443 HTTP/1.1\r\n\r\nping",
        )
        .await;
        assert!(tunnelled.starts_with(b"HTTP/1.1 200 Connection Established\r\n\r\n"));
        assert!(tunnelled.ends_with(b"pong"));

        let denied = exchange(&relay, b"CONNECT example.com:443 HTTP/1.1\r\n\r\n").await;
        assert!(denied.starts_with(b"HTTP/1.1 403 Forbidden"));
        let not_connect = exchange(&relay, b"GET / HTTP/1.1\r\n\r\n").await;
        assert!(not_connect.starts_with(b"HTTP/1.1 405"));

        let stats = relay.stats();
        assert_eq!(stats.allowed, 1);
        assert_eq!(stats.denied, 2);
        assert!(
            stats
                .denied_destinations
                .contains(&"example.com:443".to_owned())
        );
    }

    #[tokio::test]
    async fn the_live_policy_tunnels_the_two_official_hosts_and_refuses_everything_else() {
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = upstream.accept().await {
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4];
                    if stream.read_exact(&mut buffer).await.is_ok() {
                        let _ = stream.write_all(b"pong").await;
                    }
                });
            }
        });
        let (_dir, relay) = relay_with(EgressPolicy::anthropic_live(), target).await;
        for host in ["api.anthropic.com:443", "platform.claude.com:443"] {
            let request = format!("CONNECT {host} HTTP/1.1\r\n\r\nping");
            let tunnelled = exchange(&relay, request.as_bytes()).await;
            assert!(tunnelled.ends_with(b"pong"), "{host}");
        }
        for refused in [
            "claude.ai:443",
            "console.anthropic.com:443",
            "platform.claude.com:80",
            "api.anthropic.com:8443",
            "platform.claude.com.evil.example:443",
            "160.79.104.10:443",
            "[2606:4700::1]:443",
        ] {
            let request = format!("CONNECT {refused} HTTP/1.1\r\n\r\n");
            let denied = exchange(&relay, request.as_bytes()).await;
            assert!(denied.starts_with(b"HTTP/1.1 403 Forbidden"), "{refused}");
        }
        let stats = relay.stats();
        assert_eq!(stats.allowed, 2);
        assert_eq!(stats.denied, 7);
        assert_eq!(
            stats
                .allowed_destinations
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["api.anthropic.com:443", "platform.claude.com:443"]
        );
    }

    #[test]
    fn the_inference_policy_does_not_reach_the_refresh_host() {
        assert!(!EgressPolicy::anthropic_inference().allows("platform.claude.com", 443));
        assert!(EgressPolicy::anthropic_live().allows("api.anthropic.com", 443));
    }

    #[tokio::test]
    async fn an_oversized_head_is_dropped_and_the_socket_is_removed_with_the_relay() {
        let (dir, relay) = relay_with(
            EgressPolicy::anthropic_inference(),
            "127.0.0.1:9".parse().unwrap(),
        )
        .await;
        let mut huge = b"CONNECT api.anthropic.com:443 HTTP/1.1\r\nX: ".to_vec();
        huge.extend(std::iter::repeat_n(b'a', MAX_HEAD_BYTES * 2));
        assert!(exchange(&relay, &huge).await.is_empty());
        let socket = relay.socket_path().unwrap().to_path_buf();
        assert!(socket.exists());
        assert_eq!(relay.loopback_port(), None);
        drop(relay);
        assert!(!socket.exists());
        drop(dir);
    }

    // Given: a relay served on loopback (macOS, ADR 0053 D3)
    // When: a client connects to its port and asks for an allowed and a refused destination
    // Then: the port is a loopback one, the same policy applies as on the socket relay, and the
    //       port is closed once the relay is dropped
    #[tokio::test]
    async fn a_loopback_relay_applies_the_policy_and_closes_its_port_when_dropped() {
        let target = pong_upstream().await;
        let connector: Connector = Arc::new(move |_, _| {
            Box::pin(async move { TcpStream::connect(target).await }) as Connected
        });
        let relay =
            EgressRelay::start_loopback(EgressPolicy::anthropic_inference(), connector).unwrap();
        assert_eq!(relay.socket_path(), None);
        let port = relay.loopback_port().unwrap();
        assert_ne!(port, 0);

        let tunnelled = exchange(
            &relay,
            b"CONNECT api.anthropic.com:443 HTTP/1.1\r\n\r\nping",
        )
        .await;
        assert!(tunnelled.starts_with(b"HTTP/1.1 200 Connection Established\r\n\r\n"));
        assert!(tunnelled.ends_with(b"pong"));
        let denied = exchange(&relay, b"CONNECT example.com:443 HTTP/1.1\r\n\r\n").await;
        assert!(denied.starts_with(b"HTTP/1.1 403 Forbidden"));
        assert_eq!(relay.stats().allowed, 1);
        assert_eq!(relay.stats().denied, 1);

        drop(relay);
        tokio::task::yield_now().await;
        let refused = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await;
        assert!(refused.is_err(), "the port still accepts after the drop");
    }

    /// A listener that hands out a scripted sequence of accepts, then none, and records
    /// when it is dropped.
    struct Scripted {
        accepts: Mutex<std::collections::VecDeque<io::Result<tokio::io::DuplexStream>>>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Scripted {
        fn new(
            accepts: Vec<io::Result<tokio::io::DuplexStream>>,
        ) -> (Self, Arc<std::sync::atomic::AtomicBool>) {
            let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let listener = Self {
                accepts: Mutex::new(accepts.into()),
                dropped: Arc::clone(&dropped),
            };
            (listener, dropped)
        }
    }

    impl Drop for Scripted {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl Accepting for Scripted {
        type Stream = tokio::io::DuplexStream;
        async fn next(&self) -> io::Result<Self::Stream> {
            let next = self.accepts.lock().unwrap().pop_front();
            match next {
                Some(accept) => accept,
                None => std::future::pending().await,
            }
        }
    }

    fn scripted_relay(listener: Scripted) -> EgressRelay {
        let connector: Connector = Arc::new(|_, _| {
            Box::pin(async { Err(io::ErrorKind::Unsupported.into()) }) as Connected
        });
        EgressRelay::serving(
            listener,
            Endpoint::Loopback((Ipv4Addr::LOCALHOST, 9).into()),
            EgressPolicy::anthropic_inference(),
            connector,
        )
    }

    #[test]
    fn accept_errors_of_one_connection_or_of_resources_are_recoverable() {
        let os = io::Error::from_raw_os_error;
        assert_eq!(classify(&os(libc::ECONNABORTED)), AcceptError::Connection);
        assert_eq!(classify(&os(libc::EPROTO)), AcceptError::Connection);
        assert_eq!(classify(&os(libc::EINTR)), AcceptError::Connection);
        assert_eq!(classify(&os(libc::EMFILE)), AcceptError::Exhausted);
        assert_eq!(classify(&os(libc::ENFILE)), AcceptError::Exhausted);
        assert_eq!(classify(&os(libc::ENOBUFS)), AcceptError::Exhausted);
        assert_eq!(classify(&os(libc::EBADF)), AcceptError::Terminal);
        assert_eq!(classify(&os(libc::EINVAL)), AcceptError::Terminal);
    }

    // Given: a listener whose first accepts fail with an aborted connection and with too
    //        many open files, and whose next accept is a client
    // When: the client sends a request
    // Then: the relay still serves it, and reports no failure
    #[tokio::test]
    async fn the_relay_keeps_accepting_after_a_recoverable_accept_error() {
        let (client, server) = tokio::io::duplex(4096);
        let (listener, _dropped) = Scripted::new(vec![
            Err(io::ErrorKind::ConnectionAborted.into()),
            Err(io::Error::from_raw_os_error(libc::EMFILE)),
            Ok(server),
        ]);
        let relay = scripted_relay(listener);

        let response = exchange_on(client, b"GET / HTTP/1.1\r\n\r\n").await;

        assert!(response.starts_with(b"HTTP/1.1 405"), "{response:?}");
        assert_eq!(relay.stats().denied, 1);
        assert_eq!(relay.failure(), None);
    }

    // Given: a listener whose accept fails with an error of the listener itself
    // When: the relay meets it
    // Then: the relay reports the failure to its owner, and still holds the listener (and
    //       with it the port) until the relay is dropped
    #[tokio::test]
    async fn a_terminal_accept_error_is_reported_and_the_binding_stays_owned() {
        let (listener, dropped) =
            Scripted::new(vec![Err(io::Error::from_raw_os_error(libc::EBADF))]);
        let relay = scripted_relay(listener);

        let why = relay.failed().await;

        assert!(
            why.starts_with("the egress relay stopped accepting"),
            "{why}"
        );
        assert_eq!(relay.failure(), Some(why));
        assert!(
            !dropped.load(Ordering::SeqCst),
            "the listener went with the task"
        );
        drop(relay);
        assert!(dropped.load(Ordering::SeqCst));
    }
}
