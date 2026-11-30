use super::*;
use crate::agent::{Activity, DialogAnswer};
use std::os::unix::fs::PermissionsExt;

struct NoopTarget;
#[async_trait::async_trait]
impl CdpTarget for NoopTarget {
    async fn call(&self, _: &str, _: Value) -> Result<Value, AgentError> {
        Ok(Value::Null)
    }

    async fn navigate(&self, _: &str) -> Result<(), AgentError> {
        Ok(())
    }
}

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

#[tokio::test]
async fn dialog_page_text_is_not_recorded_in_notifications() {
    let message = "page-private-dialog-message";
    let default_prompt = "page-private-default-prompt";
    let (connection, mut commands) = Connection::test_pair();
    let agent = Arc::new(PageAgent::new(Arc::new(NoopTarget)));
    agent.answer_next_dialog(DialogAnswer {
        accept: true,
        prompt_text: None,
    });
    let page = Arc::new(TabPage {
        target: "target".into(),
        session: "session".into(),
        agent: Arc::clone(&agent),
        connection: Arc::clone(&connection),
        ready: watch::channel(None).0,
        creation: None,
        id: "tab".into(),
        metadata: Mutex::new((String::new(), String::new())),
        streaming: Arc::new(tokio::sync::Mutex::new(())),
    });

    let handling = tokio::spawn(answer_dialog(
        page,
        json!({
            "type": "prompt",
            "message": message,
            "defaultPrompt": default_prompt,
        }),
    ));
    let command: Value = serde_json::from_str(&commands.recv().await.unwrap()).unwrap();
    assert_eq!(command["method"], "Page.handleJavaScriptDialog");
    assert_eq!(
        command["params"],
        json!({"accept": true, "promptText": default_prompt})
    );
    connection.deliver(json!({"id": command["id"], "result": {}}));
    handling.await.unwrap();

    let dialogs = agent.take_dialogs();
    assert_eq!(dialogs, ["prompt (accepted)"]);
    let activity_dialogs = agent
        .activity()
        .into_iter()
        .filter_map(|entry| match entry {
            Activity::Dialog(dialog) => Some(dialog),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(activity_dialogs, dialogs);
    for private_text in [message, default_prompt] {
        assert!(
            !activity_dialogs
                .iter()
                .any(|dialog| dialog.contains(private_text)),
            "{activity_dialogs:?}"
        );
    }
}
