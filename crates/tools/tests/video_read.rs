//! `read` opens a video only when the executor passes the run's video access to a
//! plain `read` call. Everything here runs children as `/bin/sh -c` scripts behind a
//! fake sandbox; the real ffmpeg is covered by the runtime's `video_sandbox` tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use event_bus::EventBus;
use sandbox::{CommandSpec, DirectSandbox, Sandbox, SandboxError, SpawnLedger, WrappedCommand};
use serde_json::json;
use tools::tool::Tool;
use tools::video::{VideoAccess, VideoStore};
use tools::{Read, ToolExecutionContext, ToolExecutor};

const PROBE: &str = r#"{"streams":[{"index":0,"codec_type":"video","width":64,"height":48,"avg_frame_rate":"10/1"}],"format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2","duration":"2.000000"}}"#;

#[derive(Default)]
struct Counting {
    launches: AtomicUsize,
}

impl Sandbox for Counting {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        self.launches.fetch_add(1, Ordering::SeqCst);
        let script = if spec.args.iter().any(|arg| arg == "-protocols") {
            "printf 'Input:\\n  fd\\n'".to_owned()
        } else {
            format!("printf '%s' '{PROBE}'")
        };
        DirectSandbox::new_unchecked().wrap(CommandSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script],
            cwd: None,
            extra_env: Vec::new(),
        })
    }
}

struct Setup {
    dir: tempfile::TempDir,
    executor: ToolExecutor,
    sandbox: Arc<Counting>,
    access: VideoAccess,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = Arc::new(Counting::default());
    let store = VideoStore::new("run-1", sandbox.clone(), Some(SpawnLedger::new()));
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(64)),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(dir.path().to_owned()),
    );
    Setup {
        dir,
        executor,
        sandbox,
        access: VideoAccess::new(store, 1 << 30),
    }
}

fn context(video: Option<VideoAccess>, parent: Option<&str>) -> ToolExecutionContext {
    ToolExecutionContext {
        run_id: "run-1".into(),
        parent_call_id: parent.map(str::to_owned),
        video,
        ..Default::default()
    }
}

async fn read(setup: &Setup, ctx: &ToolExecutionContext, name: &str) -> tools::ToolResult {
    let path = setup.dir.path().join(name);
    setup
        .executor
        .execute(ctx, "read", "call-1", json!({"path": path}))
        .await
        .unwrap()
}

const EXTENSIONS: [&str; 5] = ["mp4", "m4v", "mov", "webm", "mkv"];

#[tokio::test]
async fn a_plain_read_opens_a_video_through_the_executor() {
    let setup = setup();
    let ctx = context(Some(setup.access.clone()), None);
    for (extension, media_type) in [
        ("mp4", "video/mp4"),
        ("mov", "video/quicktime"),
        ("webm", "video/webm"),
    ] {
        let name = format!("clip.{extension}");
        std::fs::write(setup.dir.path().join(&name), "not really a video").unwrap();
        let result = read(&setup, &ctx, &name).await;
        // The fake probe answers as a mov, so only mov containers register.
        if extension == "webm" {
            assert!(result.is_error && result.video.is_none());
            continue;
        }
        assert!(!result.is_error, "{}", result.content);
        let video = result.video.expect("a video");
        assert_eq!(video.media_type, media_type);
        assert!(result.content.contains("Audio is not provided."));
        assert!(result.images.is_empty());
    }
}

#[tokio::test]
async fn without_video_access_a_video_file_reads_like_any_file() {
    let setup = setup();
    let ctx = context(None, None);
    for extension in EXTENSIONS {
        let name = format!("clip.{extension}");
        std::fs::write(setup.dir.path().join(&name), "first line\nsecond line\n").unwrap();
        let result = read(&setup, &ctx, &name).await;
        assert!(!result.is_error, "{extension}: {}", result.content);
        assert!(result.video.is_none());
        assert!(result.content.contains("second line"), "{extension}");
    }
    assert_eq!(setup.sandbox.launches.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_call_made_by_another_tool_gets_no_video_access() {
    let setup = setup();
    std::fs::write(setup.dir.path().join("clip.mp4"), "first line\n").unwrap();
    // A `read` started by a `run_js` program carries a parent call id.
    let child = context(Some(setup.access.clone()), Some("call-parent"));
    let result = read(&setup, &child, "clip.mp4").await;
    assert!(result.video.is_none());
    assert!(result.content.contains("first line"));
    assert_eq!(setup.sandbox.launches.load(Ordering::SeqCst), 0);
    // Calling the tool directly, outside the executor, has no access either.
    let direct = Read
        .execute(json!({"path": setup.dir.path().join("clip.mp4")}))
        .await
        .unwrap();
    assert!(direct.video.is_none());
    assert!(direct.content.contains("first line"));
    assert_eq!(setup.sandbox.launches.load(Ordering::SeqCst), 0);
}

fn marked(parent: Option<&str>) -> ToolExecutionContext {
    ToolExecutionContext {
        refuse_video: true,
        ..context(None, parent)
    }
}

#[tokio::test]
async fn a_marked_plain_read_refuses_a_video_file_without_starting_anything() {
    let setup = setup();
    let ctx = marked(None);
    for extension in EXTENSIONS {
        let name = format!("clip.{extension}");
        std::fs::write(setup.dir.path().join(&name), "first line\n").unwrap();
        let result = read(&setup, &ctx, &name).await;
        assert!(result.is_error, "{extension}");
        assert!(result.video.is_none() && result.images.is_empty());
        assert_eq!(
            result.content,
            format!(
                "{name}: video cannot be read in this request; video files can be read only while the run uses a model with native video input and video reading is available for the run."
            ),
            "{extension}"
        );
    }
    std::fs::write(setup.dir.path().join("notes.txt"), "first line\n").unwrap();
    let text = read(&setup, &ctx, "notes.txt").await;
    assert!(!text.is_error && text.content.contains("first line"));
    assert_eq!(setup.sandbox.launches.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_mark_reaches_neither_a_run_js_child_nor_a_direct_call() {
    let setup = setup();
    std::fs::write(setup.dir.path().join("clip.mp4"), "first line\n").unwrap();
    let child = read(&setup, &marked(Some("call-parent")), "clip.mp4").await;
    assert!(!child.is_error && child.content.contains("first line"));
    let direct = Read
        .execute(json!({"path": setup.dir.path().join("clip.mp4")}))
        .await
        .unwrap();
    assert!(!direct.is_error && direct.content.contains("first line"));
    assert_eq!(setup.sandbox.launches.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn video_access_wins_over_the_mark() {
    let setup = setup();
    std::fs::write(setup.dir.path().join("clip.mp4"), "not really a video").unwrap();
    let ctx = ToolExecutionContext {
        refuse_video: true,
        ..context(Some(setup.access.clone()), None)
    };
    let result = read(&setup, &ctx, "clip.mp4").await;
    assert!(!result.is_error, "{}", result.content);
    assert!(result.video.is_some());
}
