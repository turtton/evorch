//! Run only from the private Win64 bundle built by windows/renderer.ps1.
//! Use the GUI's production launcher, with its Job, inherited IPC and lease.
#![cfg(windows)]

use renderer_ipc::{
    ClientConfig, ClientError, CloseReason, ErrorKind, OpenArtifact, RendererClient,
    RendererGeneration, SessionId, TabId, Viewport, stdio_channels, windows::Helper,
};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

fn render(client: &RendererClient, generation: u64) {
    let tab = TabId(1);
    let (red, blue) = if generation == 1 {
        (240, 30)
    } else {
        (30, 240)
    };
    // Keep repainting a small corner. The center identifies this generation
    // even if an empty frame arrived while the document was loading.
    let html = format!(
        r#"<!doctype html><meta charset="utf-8"><title>確認{generation}</title>
        <style>body {{background: rgb({red}, 80, {blue});}}</style>
        <body><canvas width="8" height="8"></canvas><script>
        const ctx = document.querySelector("canvas").getContext("2d");
        function paint(t) {{
          ctx.fillStyle = 'rgb(' + (Math.floor(t) % 255) + ',0,0)';
          ctx.fillRect(0,0,8,8);
          requestAnimationFrame(paint);
        }}
        requestAnimationFrame(paint);
        </script>"#
    );
    let viewport = Viewport {
        width: 320,
        height: 240,
    };
    let (open, body) = OpenArtifact::with_files(
        SessionId(1),
        tab,
        viewport,
        30,
        30_000,
        vec![("index.html".into(), "text/html".into(), html.into_bytes())],
    );
    let started = Instant::now();
    let size = client.open_artifact(open, &body).unwrap();
    assert_eq!((size.width, size.height), (320, 240));
    client.set_streaming(tab, true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("page never painted");
        let frame = client
            .wait_frame_for(tab, Some(remaining))
            .expect("CEF frame");
        assert_eq!((frame.tab, frame.width, frame.height), (tab, 320, 240));
        assert_eq!(frame.bgra.len(), 320 * 240 * 4);
        let center = 4 * (120 * 320 + 160);
        let painted = frame.bgra[center..center + 4] == [blue, 80, red, 255];
        client.recycle_frame(frame);
        if painted {
            break;
        }
    }
    println!("Generation {generation} painted in {:?}", started.elapsed());
    let value = client
        .cdp(
            tab,
            "Runtime.evaluate",
            json!({
                "expression": "[document.title, location.origin, typeof RTCPeerConnection]",
                "returnByValue": true
            }),
            10_000,
        )
        .unwrap();
    assert_eq!(
        value["result"]["value"],
        json!([
            format!("確認{generation}"),
            "https://artifact.evorch.invalid",
            "undefined"
        ])
    );
    let png = client.capture_png(tab, 10_000).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    match client.cdp(
        tab,
        "Page.navigate",
        json!({"url": "https://blocked.invalid/"}),
        2_000,
    ) {
        Err(ClientError::Remote(error)) => assert_eq!(error.kind, ErrorKind::Unsupported),
        other => panic!("unexpected navigation result {other:?}"),
    }
    client.close_tab(tab).unwrap();
}

fn generation(config: &Path, number: u64) -> PathBuf {
    let channels = stdio_channels().unwrap();
    let helper = Helper::launch(config, channels.helper_stdin, channels.helper_stdout).unwrap();
    let profiles = config.join("gui-preview-profiles");
    let result = std::panic::catch_unwind(|| {
        let (client, _) = RendererClient::connect(
            channels.control,
            channels.frames,
            ClientConfig::new(RendererGeneration(number)),
        )
        .unwrap();
        helper.confirm().unwrap();
        let mut entries = fs::read_dir(&profiles).unwrap();
        let profile = entries.next().unwrap().unwrap().path();
        assert!(entries.next().is_none() && profile.join("confirmed").is_file());
        assert!(!profile.join("DevToolsActivePort").exists());
        render(&client, number);
        assert_eq!(
            client.shutdown(Duration::from_secs(15)),
            CloseReason::ShutdownAcknowledged
        );
        client.close();
        profile
    });
    let retirement = Instant::now();
    helper
        .stop()
        .expect("retire renderer Job and private profile");
    println!("Generation {number} retired in {:?}", retirement.elapsed());
    let profile = result.unwrap_or_else(|error| std::panic::resume_unwind(error));
    assert!(fs::read_dir(profiles).unwrap().next().is_none());
    profile
}

#[test]
#[ignore = "needs the packaged Windows CEF bootstrap in the sibling renderer directory"]
fn packaged_renderer_paints_offline_and_restarts() {
    let install = std::env::current_exe().unwrap();
    let config = install
        .parent()
        .unwrap()
        .join(format!("config-{}", uuid::Uuid::new_v4()));
    windows_security::create_private(&config).unwrap();
    let first = generation(&config, 1);
    let second = generation(&config, 2);
    assert_ne!(first, second);
    fs::remove_dir(config.join("gui-preview-profiles")).unwrap();
    fs::remove_dir(config).unwrap();
}
