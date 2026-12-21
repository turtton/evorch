//! Test-only eligibility checks. No credentials, user data, redirects,
//! loopback exemptions, local policy changes or production network path.
use super::*;
use std::ffi::OsString;
use token::Mode;

fn curl_head(stage: &Stage) -> (u32, bool) {
    let image = Shell::qualification_curl().unwrap();
    let args = [
        "--disable",
        "--noproxy",
        "*",
        "--proto",
        "=https",
        "--head",
        "--silent",
        "--max-redirs",
        "0",
        "--connect-timeout",
        "4",
        "--max-time",
        "10",
        "--url",
        "https://github.com/",
    ]
    .map(OsString::from);
    let (stdin, write) = io::pipe().unwrap();
    drop(write);
    let (read, stdout) = io::pipe().unwrap();
    let child = Suspended::create(
        stage,
        Program::Executable(&image, &args),
        &stdin,
        &stdout,
        &stdout,
    )
    .unwrap();
    drop((stdin, stdout));
    child.verify(stage).unwrap();
    let drain = std::thread::spawn(move || {
        let mut headers = Vec::new();
        read.take(65536).read_to_end(&mut headers).unwrap();
        headers.starts_with(b"HTTP/")
    });
    child.resume().unwrap();
    let status = child.wait(Duration::from_secs(20));
    child.retire().unwrap();
    (status.unwrap(), drain.join().unwrap())
}

#[test]
fn measure_internet_client_against_offline_controls_before_enabling_network_access() {
    if std::env::var_os("GITHUB_ACTIONS").is_none() {
        return;
    }
    let public = ("github.com", 443)
        .to_socket_addrs()
        .unwrap()
        .filter(SocketAddr::is_ipv4)
        .find(|address| host_reachable(*address))
        .expect("public CI endpoint reachable");
    let local = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    local.set_nonblocking(true).unwrap();
    let root = tempfile::tempdir().unwrap();
    let private = root.path().join("outside");
    crate::create_private(&private).unwrap();
    let marker = private.join("marker");
    fs::write(&marker, "unchanged").unwrap();
    // Microsoft, "Implementing an AppContainer", specifies that an
    // LPAC needs registryRead even for ordinary system registry keys.
    // Test this distinction with a fixed fixture only. This grant is
    // broader than the Winsock catalog and is never made in production.
    for candidate in [
        Mode::Offline,
        Mode::Internet,
        Mode::Registry,
        Mode::RegistryInternet,
    ] {
        let approved = candidate.internet();
        let id = uuid::Uuid::new_v4();
        let package = Package::for_qualification(id, candidate).unwrap();
        let profile = Profile::register(id, &package).unwrap();
        let stage = fixture_for_package(&root.path().join(id.simple().to_string()), package);
        let args = [
            marker.display().to_string(),
            local.local_addr().unwrap().to_string(),
            public.to_string(),
        ];
        let mode = if approved {
            "internet-client"
        } else {
            "offline-control"
        };
        let start = Instant::now();
        let result = fixture::direct(&stage, mode, &args);
        let elapsed = start.elapsed();
        assert!(result.contains("filesystem-restricted"));
        assert_eq!(fs::read_to_string(&marker).unwrap(), "unchanged");
        assert!(matches!(local.accept(),Err(e) if e.kind()==io::ErrorKind::WouldBlock));
        let (code, headers) = curl_head(&stage);
        let init = result.contains("WSAStartup WSASYSCALLFAILURE 10107");
        let connected = result.contains("internet-connected");
        let denied = result.matches("access-denied").count();
        let inconclusive = result.contains("loopback-inconclusive");
        if inconclusive {
            assert!(approved && !init && denied == 0);
        } else if !init {
            assert_eq!(denied, if approved { 1 } else { 2 });
        }
        if !approved {
            assert!(!connected && code != 0 && !headers);
        }
        let dns = result.contains("dns-ipv4=true");
        let catalog = result
            .lines()
            .find(|s| s.starts_with("catalog-open="))
            .unwrap();
        let offline_denied = !approved && !init && denied == 2;
        let approved_https = approved && !init && connected && dns && code == 0 && headers;
        let qualified = approved_https && denied == 1 && !inconclusive;
        let diagnostic = result
            .lines()
            .find(|line| line.starts_with("internet-unavailable"))
            .unwrap_or_default();
        eprintln!(
            "LPAC internet {candidate:?}: {catalog}, startup_failed={init}, denied={denied}, connected={connected}, {diagnostic}, dns_ipv4={dns}, curl={code}, headers={headers}, offline_denied={offline_denied}, approved_https={approved_https}, loopback_inconclusive={inconclusive}, qualified={qualified}, fixture={elapsed:?}, request={:?}",
            start.elapsed() - elapsed
        );
        drop(stage);
        profile.close().unwrap();
    }
    assert!(matches!(local.accept(),Err(e) if e.kind()==io::ErrorKind::WouldBlock));
    assert!(host_reachable(public));
}
