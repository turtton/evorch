//! The network section of both variants (ADR 0052, "The network variant"):
//! local TCP, UDP and Unix-socket listeners of the host, the sandbox's own
//! loopback, and on macOS name resolution, the resolver's socket and a TLS
//! handshake. A host listener is reached when it holds the connection or the
//! datagram once the sandboxed command has exited.

use std::io::ErrorKind;
use std::net::UdpSocket;
use std::os::unix::net::UnixListener;

use super::*;

/// Runs a Perl client in `sandbox`; its exit status is not the verdict, as a
/// datagram to an unreachable host can still be sent.
fn client(sandbox: &dyn Sandbox, script: &str, args: &[String]) -> Output {
    let mut all = vec![
        "-MIO::Socket::INET".to_owned(),
        "-MIO::Socket::UNIX".to_owned(),
    ];
    all.extend(["-e".to_owned(), script.to_owned()]);
    all.extend(args.iter().cloned());
    run(sandbox
        .wrap(CommandSpec {
            program: "perl".into(),
            args: all,
            cwd: None,
            extra_env: Vec::new(),
        })
        .expect("コマンドを包めるはずです"))
}

fn pending<T>(result: std::io::Result<T>) -> bool {
    match result {
        Ok(_) => true,
        Err(error) if error.kind() == ErrorKind::WouldBlock => false,
        Err(error) => panic!("{error}"),
    }
}

struct Reached {
    tcp: bool,
    udp: bool,
    unix_inside: bool,
    unix_outside: bool,
}

fn reach(sandbox: &dyn Sandbox, workspace: &Path) -> Reached {
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    tcp.set_nonblocking(true).unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.set_nonblocking(true).unwrap();
    let outside = tempdir().unwrap();
    let unix = |path: std::path::PathBuf| {
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        (listener, path.display().to_string())
    };
    let (inside, inside_path) = unix(workspace.join("s.sock"));
    let (outside_listener, outside_path) = unix(outside.path().join("s.sock"));
    let completed = client(
        sandbox,
        r#"IO::Socket::INET->new(PeerAddr => "127.0.0.1", PeerPort => $ARGV[0], Proto => "tcp");
        my $u = IO::Socket::INET->new(PeerAddr => "127.0.0.1", PeerPort => $ARGV[1], Proto => "udp");
        $u->send("x") if $u;
        IO::Socket::UNIX->new(Peer => $_) for @ARGV[2, 3];
        print "tried";"#,
        &[
            tcp.local_addr().unwrap().port().to_string(),
            udp.local_addr().unwrap().port().to_string(),
            inside_path,
            outside_path,
        ],
    );
    assert!(
        completed.status.success() && completed.stdout == b"tried",
        "the client must try every listener: {completed:?}"
    );
    let reached = Reached {
        tcp: pending(tcp.accept()),
        udp: pending(udp.recv(&mut [0; 1])),
        unix_inside: pending(inside.accept()),
        unix_outside: pending(outside_listener.accept()),
    };
    fs::remove_file(workspace.join("s.sock")).unwrap();
    reached
}

// Given: TCP and UDP listeners on the host's loopback, and Unix-socket listeners inside and outside
// the boundary / When: the isolated sandbox and its network variant connect to each / Then: the
// isolated one reaches no host listener, the network variant reaches the host's TCP and UDP, and
// neither reaches a Unix socket outside the boundary; one inside it is a bound file with bubblewrap
// and denied by Seatbelt in both variants.
#[ignore = "needs the platform sandbox backend"]
#[test]
fn host_listeners_are_reached_only_through_the_network_variant() {
    let workspace = workspace();
    let isolated = platform::detect_at(workspace.path());
    let network = isolated.with_network_access().unwrap();
    for (sandbox, networked) in [(&isolated, false), (&network, true)] {
        let reached = reach(sandbox.as_ref(), workspace.path());
        assert_eq!(reached.tcp, networked, "TCP, network variant: {networked}");
        assert_eq!(reached.udp, networked, "UDP, network variant: {networked}");
        assert_eq!(
            reached.unix_inside, CONTRACT.boundary_unix_sockets,
            "Unix socket inside the boundary, network variant: {networked}"
        );
        assert!(
            !reached.unix_outside,
            "Unix socket outside the boundary, network variant: {networked}"
        );
    }
}

// Given: a sandboxed command that listens on loopback / When: it connects to its own listener / Then:
// the network variant always can; the isolated sandbox can only where it has a loopback of its own
// (bubblewrap), as Seatbelt's would be the host's.
#[ignore = "needs the platform sandbox backend"]
#[test]
fn a_command_reaches_its_own_loopback_server_where_the_variant_allows_it() {
    let workspace = workspace();
    let isolated = platform::detect_at(workspace.path());
    let network = isolated.with_network_access().unwrap();
    let own = r#"my $l = IO::Socket::INET->new(Listen => 1, LocalAddr => "127.0.0.1", LocalPort => 0, Proto => "tcp") or die "listen: $!\n";
        IO::Socket::INET->new(PeerAddr => "127.0.0.1", PeerPort => $l->sockport, Proto => "tcp") or die "connect: $!\n";
        $l->accept or die "accept: $!\n";"#;
    for (sandbox, expected) in [(&isolated, CONTRACT.private_loopback), (&network, true)] {
        let output = client(sandbox.as_ref(), own, &[]);
        assert_eq!(output.status.success(), expected, "{output:?}");
    }
}

#[cfg(target_os = "macos")]
const RESOLVER: &str = "/private/var/run/mDNSResponder";

// Given: the isolated sandbox and its network variant / When: each resolves a public name, connects
// straight to the resolver's socket, and completes a TLS handshake with curl and with the system's
// URL loading (nscurl), whose certificate evaluation asks the user's trust agent / Then: all of it
// works in the network variant and fails in the isolated one; the socket is tried directly, as a
// resolution can succeed through a cache. nscurl exits 0 on failure too, so the fetched body decides.
// Needs the internet.
#[cfg(target_os = "macos")]
#[ignore = "needs the platform sandbox backend and the internet"]
#[test]
fn names_resolve_and_tls_completes_only_in_the_network_variant() {
    let workspace = workspace();
    let isolated = platform::detect_at(workspace.path());
    let network = isolated.with_network_access().unwrap();
    for (sandbox, networked) in [(&isolated, false), (&network, true)] {
        let resolved = client(
            sandbox.as_ref(),
            r#"use Socket qw(getaddrinfo); my ($e) = getaddrinfo("github.com", "443"); die "$e\n" if $e;"#,
            &[],
        );
        assert_eq!(resolved.status.success(), networked, "{resolved:?}");
        let resolver = client(
            sandbox.as_ref(),
            r#"IO::Socket::UNIX->new(Peer => $ARGV[0]) or die "connect: $!\n";"#,
            &[RESOLVER.to_owned()],
        );
        assert_eq!(resolver.status.success(), networked, "{resolver:?}");
        let tls = sh(
            sandbox.as_ref(),
            "curl --silent --show-error --output /dev/null https://github.com",
        );
        assert_eq!(tls.status.success(), networked, "{tls:?}");
        let system = sh(
            sandbox.as_ref(),
            "nscurl https://github.com/robots.txt 2>/dev/null",
        );
        let fetched = String::from_utf8_lossy(&system.stdout).contains("User-agent:");
        assert_eq!(fetched, networked, "{system:?}");
    }
}

/// System V objects the host creates for one test, removed when it ends.
#[cfg(target_os = "macos")]
struct HostIpc {
    key: libc::key_t,
    ids: [libc::c_int; 2],
}

#[cfg(target_os = "macos")]
impl HostIpc {
    fn create() -> Self {
        let key = 0x4576_0000 | (std::process::id() & 0xffff) as libc::key_t;
        let flags = libc::IPC_CREAT | libc::IPC_EXCL | 0o600;
        // SAFETY: plain System V calls with a fresh key; each id is checked.
        let ids = unsafe { [libc::shmget(key, 64, flags), libc::semget(key, 1, flags)] };
        assert!(
            ids.iter().all(|id| *id >= 0),
            "{}",
            std::io::Error::last_os_error()
        );
        Self { key, ids }
    }
}

#[cfg(target_os = "macos")]
impl Drop for HostIpc {
    fn drop(&mut self) {
        // SAFETY: removes only the objects `create` made.
        unsafe {
            libc::shmctl(self.ids[0], libc::IPC_RMID, std::ptr::null_mut());
            libc::semctl(self.ids[1], 0, libc::IPC_RMID);
        }
    }
}

// Given: a System V shared memory segment and semaphore set the host created / When:
// the isolated sandbox and its network variant open each by its key / Then: the same lookup finds
// both outside the sandbox, and every open is denied in both variants, as the network variant changes only the network section. (bubblewrap's shell shares the host's
// IPC namespace, a Linux gap outside this design.)
#[cfg(target_os = "macos")]
#[ignore = "needs the platform sandbox backend"]
#[test]
fn host_ipc_objects_stay_closed_in_both_variants() {
    let host = HostIpc::create();
    let lookup = r#"my $k = shift; print join(",", (defined(shmget($k, 0, 0)) ? "shm" : ()), (defined(semget($k, 0, 0)) ? "sem" : ()));"#;
    let control = Command::new("perl")
        .args(["-e", lookup, &host.key.to_string()])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&control.stdout),
        "shm,sem",
        "{control:?}"
    );
    let workspace = workspace();
    let isolated = platform::detect_at(workspace.path());
    let network = isolated.with_network_access().unwrap();
    for sandbox in [&isolated, &network] {
        let opened = client(sandbox.as_ref(), lookup, &[host.key.to_string()]);
        assert!(opened.status.success(), "{opened:?}");
        assert_eq!(String::from_utf8_lossy(&opened.stdout), "", "{opened:?}");
    }
}
