use super::*;
use std::os::unix::fs::PermissionsExt;

struct Loopback;
#[async_trait::async_trait]
impl RequestPolicy for Loopback {
    async fn check(&self, _: &url::Url) -> Result<(), String> {
        Ok(())
    }
    async fn resolve(&self, _: &str, _: u16, _: bool) -> Result<Vec<std::net::SocketAddr>, String> {
        Ok(Vec::new())
    }
}

/// The product launch path, entered through the ordinary constructor, waits 20
/// seconds for an endpoint that never comes. The clock is paused, so the
/// deadline fires when the runtime idles on the silent child; no time passes.
#[tokio::test(start_paused = true)]
async fn the_ordinary_constructor_gives_chromium_twenty_seconds_to_announce_its_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let silent = dir.path().join("silent-chromium");
    std::fs::write(&silent, "#!/bin/sh\nexec sleep 86400\n").unwrap();
    std::fs::set_permissions(&silent, std::fs::Permissions::from_mode(0o755)).unwrap();
    let browser = AgentBrowser::new(LaunchOptions {
        executable: Some(silent),
        policy: Arc::new(Loopback),
        max_pages: 1,
        max_tabs: 1,
    });
    let started = tokio::time::Instant::now();
    let error = browser
        .launch()
        .await
        .err()
        .expect("a child without an endpoint cannot launch");
    assert_eq!(started.elapsed(), Duration::from_secs(20));
    assert!(
        matches!(&error, AgentError::Launch(message) if message.contains("20s")),
        "{error}"
    );
}
