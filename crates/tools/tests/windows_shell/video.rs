//! Real descriptor-only video reads in the production Windows sandbox.
use sandbox::{SandboxConfig, SpawnLedger, platform};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};
use tools::{
    Read, Tool, ToolExecutionContext,
    video::{FrameRequest, VideoAccess, VideoStore},
};

fn tools() -> Option<PathBuf> {
    let base = PathBuf::from(std::env::var_os("ProgramFiles").unwrap()).join(r"ffmpeg\bin");
    if !base.exists() && std::env::var_os("GITHUB_ACTIONS").is_none() {
        return None;
    }
    for name in ["ffprobe.exe", "ffmpeg.exe"] {
        windows_security::validate_installation(&base.join(name)).unwrap();
    }
    Some(base.join("ffmpeg.exe"))
}

fn clip(ffmpeg: &Path, path: &Path, codec: &str) {
    let status = Command::new(ffmpeg)
        .current_dir(ffmpeg.parent().unwrap())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=12",
            "-t",
            "3",
            "-c:v",
            codec,
        ])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

async fn read(access: &VideoAccess, path: &Path) -> tools::ToolResult {
    let ctx = ToolExecutionContext {
        video: Some(access.clone()),
        ..Default::default()
    };
    Read.execute_with_context(&ctx, json!({"path":path}))
        .await
        .unwrap()
}

#[tokio::test]
async fn isolated_media_uses_the_same_seekable_file_even_after_replacement() {
    let Some(ffmpeg) = tools() else { return };
    // VideoStore deliberately returns a generic failure to the caller.
    // Capture only its own diagnostics on this test's current-thread runtime.
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("tools::video=debug")
        .with_test_writer()
        .with_ansi(false)
        .without_time()
        .finish();
    let _diagnostics = tracing::subscriber::set_default(subscriber);
    let root = tempfile::tempdir().unwrap();
    let ledger = SpawnLedger::new();
    let policy =
        platform::detect_owned(SandboxConfig::new(root.path().to_owned()), &ledger).unwrap();
    let store = VideoStore::new("native-video", policy, Some(ledger.clone()));
    let access = VideoAccess::new(store, 16 << 20);
    let request = FrameRequest {
        start_seconds: 1.0,
        end_seconds: Some(3.0),
        fps: Some(1.0),
        size: None,
        crop_requested: false,
        frames_requested: true,
    };
    let mut executor = tools::ToolExecutor::new(Arc::new(event_bus::EventBus::new(16)));
    executor.register(Arc::new(Read)).unwrap();
    executor.set_file_boundary(
        &sandbox::SandboxBoundary::new(root.path().to_owned()).without_tool_caches(),
    );
    let mut launches = 0;
    let start = std::time::Instant::now();
    for (name, media, codec) in [
        ("末尾 index.mp4", "video/mp4", "mpeg4"),
        ("track.mkv", "video/x-matroska", "mpeg4"),
        ("track.webm", "video/webm", "libvpx"),
        ("track.mov", "video/quicktime", "mpeg4"),
    ] {
        let path = root.path().join(name);
        clip(&ffmpeg, &path, codec);
        if name.ends_with(".mp4") {
            let data = fs::read(&path).unwrap();
            let position = |tag: &[u8]| data.windows(4).position(|p| p == tag).unwrap();
            assert!(position(b"moov") > position(b"mdat"));
        }
        // Ordinary File::open shares delete, so exercise path replacement
        // there. The bounded executor holds its authorized file against
        // replacement. Use the production file boundary for the other clips.
        let replace = name.ends_with(".mp4");
        let opened = if replace {
            read(&access, &path).await
        } else {
            let ctx = ToolExecutionContext {
                run_id: "native-video".into(),
                video: Some(access.clone()),
                ..Default::default()
            };
            executor
                .execute(&ctx, "read", name, json!({"path":path}))
                .await
                .unwrap()
        };
        assert!(
            !opened.is_error && opened.content.contains("96x64"),
            "{media} probe after {:?}, {:?}, error={}",
            start.elapsed(),
            ledger.child_stats(),
            opened.is_error
        );
        let info = opened.video.unwrap();
        assert_eq!(info.media_type, media);
        launches += if launches == 0 { 3 } else { 1 };
        assert_eq!(ledger.child_stats().registered, launches);
        if replace {
            fs::rename(&path, path.with_file_name(format!("{name}.original"))).unwrap();
            fs::write(&path, "not a video").unwrap();
        }
        let frames = access.read_frames(&info.video_id, &request).await;
        assert!(
            !frames.is_error,
            "{media} decode after {:?}, {:?}: {}",
            start.elapsed(),
            ledger.child_stats(),
            frames.content
        );
        assert_eq!(frames.images.len(), 2);
        for image in frames.images {
            assert_eq!(image.media_type, "image/jpeg");
            assert!(image.data.starts_with("/9j/"));
        }
        launches += 1;
        let before = access.remaining();
        let mut invalid = request.clone();
        invalid.fps = Some(f64::NAN);
        assert!(access.read_frames(&info.video_id, &invalid).await.is_error);
        assert_eq!(access.remaining(), before);
        assert_eq!(ledger.child_stats().registered, launches);
    }
    let path = root.path().join("playlist.mp4");
    fs::write(&path, "ffconcat version 1.0\nfile 'track.mkv'\n").unwrap();
    let invalid = read(&access, &path).await;
    assert!(invalid.is_error && invalid.video.is_none());
    launches += 1;
    ledger.close_fence();
    ledger.join_workers().await.unwrap();
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (launches, launches, 0)
    );
    eprintln!("LPAC video {launches} launches in {:?}", start.elapsed());
    drop(access);
    root.close().unwrap();
}
