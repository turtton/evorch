//! S-exec: ffprobe and ffmpeg run in the run's real bwrap sandbox, on one
//! approved descriptor (`-i fd:`, stdin), and nothing else.
//!
//! The sandbox is the production one (`runtime::build_sandbox`: bwrap, network
//! isolated) and the launch path is the production one (`CommandSpec` ->
//! `Sandbox::wrap` -> `OwnedChild::spawn_blocking` under a `SpawnLedger`).
//! Without ffmpeg/ffprobe or bwrap on the machine the tests return early with a
//! notice; `EVORCH_REQUIRE_FFMPEG=1` (set in CI) turns that into a failure.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use agents::Role;
use runtime::{ExecutionPolicy, build_sandbox};
use sandbox::owned::OwnedChild;
use sandbox::{ChildKind, CommandSpec, Sandbox, SpawnLedger};
use serde_json::json;
use tokio::io::AsyncReadExt;
use tools::tool::Tool;
use tools::video::{FrameRequest, VideoAccess, VideoStore};
use tools::{Read, ToolExecutionContext};

/// Forced demuxer and whitelist of the production probe (plan §3.3).
const PROBE: [&str; 10] = [
    "-v",
    "error",
    "-hide_banner",
    "-protocol_whitelist",
    "fd",
    "-f",
    "mov",
    "-enable_drefs",
    "0",
    "-show_entries",
];
const PROBE_FIELDS: &str = "format=format_name,duration:stream=index,codec_type,width,height";

struct Env {
    sandbox: Arc<dyn Sandbox>,
    ledger: SpawnLedger,
    workspace: tempfile::TempDir,
}

struct Outcome {
    success: bool,
    stdout: Vec<u8>,
    stderr: String,
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// Fails when the machine is required to run these tests (CI), otherwise notes why
/// they are skipped.
fn unusable(reason: &str) -> Option<Env> {
    let required = std::env::var_os("EVORCH_REQUIRE_FFMPEG").is_some_and(|value| !value.is_empty());
    assert!(!required, "EVORCH_REQUIRE_FFMPEG: {reason}");
    eprintln!("skipped: {reason}");
    None
}

/// The production sandbox over a scratch workspace, or `None` when bwrap is unusable.
fn sandbox_env() -> Option<Env> {
    let workspace =
        tempfile::tempdir_in(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
            .expect("workspace");
    match build_sandbox(
        &ExecutionPolicy::for_role(Role::Worker),
        workspace.path().into(),
    ) {
        Ok(sandbox) => Some(Env {
            sandbox,
            ledger: SpawnLedger::new(),
            workspace,
        }),
        Err(error) => unusable(&format!("bwrap is unusable: {error}")),
    }
}

/// An environment where ffmpeg and ffprobe run inside the sandbox and the build has
/// the `fd` protocol the arguments depend on; `None` (with a notice) otherwise.
async fn environment() -> Option<Env> {
    if !(on_path("ffmpeg") && on_path("ffprobe")) {
        return unusable("ffmpeg/ffprobe are not on PATH");
    }
    let env = sandbox_env()?;
    for program in ["ffmpeg", "ffprobe"] {
        let outcome = env.run(program, &["-version"], None).await;
        if !outcome.success {
            return unusable(&format!("{program} does not run in the sandbox"));
        }
    }
    for program in ["ffprobe", "ffmpeg"] {
        let protocols = env
            .run(program, &["-hide_banner", "-protocols"], None)
            .await;
        let has_fd = String::from_utf8_lossy(&protocols.stdout)
            .lines()
            .any(|line| line.trim() == "fd");
        if !(protocols.success && has_fd) {
            return unusable(&format!("{program} has no fd protocol in the sandbox"));
        }
    }
    Some(env)
}

impl Env {
    /// Runs `program` in the sandbox with `stdin` as its standard input.
    async fn run(&self, program: &str, args: &[&str], stdin: Option<File>) -> Outcome {
        self.run_with_env(program, args, stdin, vec![]).await
    }

    async fn run_with_env(
        &self,
        program: &str,
        args: &[&str],
        stdin: Option<File>,
        extra_env: Vec<(String, String)>,
    ) -> Outcome {
        let wrapped = self
            .sandbox
            .wrap(CommandSpec {
                program: program.to_owned(),
                args: args.iter().map(|arg| (*arg).to_owned()).collect(),
                cwd: None,
                extra_env,
            })
            .expect("wrap");
        let mut command = wrapped.to_owned_command();
        command
            .stdin(stdin.map_or_else(Stdio::null, Stdio::from))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = OwnedChild::spawn_blocking(
            Some(self.ledger.clone()),
            ChildKind::SandboxSession,
            None,
            command,
        )
        .await
        .expect("spawn");
        let mut stdout = child.take_stdout().expect("stdout");
        let mut stderr = child.take_stderr().expect("stderr");
        let read = async |pipe: &mut (dyn tokio::io::AsyncRead + Unpin + Send)| {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes).await.expect("read");
            bytes
        };
        let (out, err, status) = tokio::join!(read(&mut stdout), read(&mut stderr), child.wait());
        Outcome {
            success: status.expect("wait").success(),
            stdout: out,
            stderr: String::from_utf8_lossy(&err).into_owned(),
        }
    }

    /// `ffprobe` on the descriptor (rewound first, as the store does for each launch).
    async fn probe(&self, file: &File) -> Outcome {
        let mut clone = file.try_clone().expect("dup");
        clone.seek(SeekFrom::Start(0)).expect("seek");
        let mut args = PROBE.to_vec();
        args.extend([PROBE_FIELDS, "-of", "json", "-i", "fd:"]);
        self.run("ffprobe", &args, Some(clone)).await
    }
}

/// A short generated clip. `faststart` puts the index first; without it the moov
/// box is at the end of the file and the demuxer has to seek.
fn make_clip(path: &Path, size: &str, seconds: u32, faststart: bool) {
    let flags: &[&str] = if faststart {
        &["-movflags", "+faststart"]
    } else {
        &[]
    };
    make_clip_with(path, size, seconds, flags);
}

/// A generated clip with extra encoder or muxer arguments; the container follows
/// the file's extension.
fn make_clip_with(path: &Path, size: &str, seconds: u32, extra: &[&str]) {
    let source = format!("testsrc=size={size}:rate=10:duration={seconds}");
    let mut command = std::process::Command::new("ffmpeg");
    command.args(["-v", "error", "-y", "-f", "lavfi", "-i", &source]);
    command.args(["-pix_fmt", "yuv420p"]);
    command.args(extra);
    let status = command.arg(path).status().expect("ffmpeg");
    assert!(status.success(), "fixture generation failed");
}

fn dims(outcome: &Outcome) -> (u64, u64, f64) {
    let json: serde_json::Value = serde_json::from_slice(&outcome.stdout).unwrap_or_else(|error| {
        panic!("probe output is not JSON ({error}): {}", outcome.stderr);
    });
    let stream = &json["streams"][0];
    (
        stream["width"].as_u64().expect("width"),
        stream["height"].as_u64().expect("height"),
        json["format"]["duration"]
            .as_str()
            .expect("duration")
            .parse()
            .expect("number"),
    )
}

fn open(path: &Path) -> File {
    File::open(path).expect("open")
}

#[tokio::test]
async fn a_visible_ffmpeg_and_ffprobe_in_the_sandbox() {
    let Some(env) = environment().await else {
        return;
    };
    for program in ["ffmpeg", "ffprobe"] {
        let outcome = env.run(program, &["-version"], None).await;
        assert!(outcome.success, "{program}: {}", outcome.stderr);
        let version = String::from_utf8_lossy(&outcome.stdout);
        assert!(
            version.starts_with(&format!("{program} version")),
            "{version}"
        );
    }
    // The `fd` protocol the arguments depend on is built in.
    let protocols = env
        .run("ffprobe", &["-hide_banner", "-protocols"], None)
        .await;
    assert!(
        String::from_utf8_lossy(&protocols.stdout)
            .lines()
            .any(|line| line.trim() == "fd"),
        "no fd protocol"
    );
}

#[tokio::test]
async fn an_approved_descriptor_is_used_twice_as_stdin_and_decodes() {
    let Some(env) = environment().await else {
        return;
    };
    let clip = env.workspace.path().join("late-moov.mp4");
    make_clip(&clip, "64x48", 2, false);
    let file = open(&clip);
    // Twice, with a read to the end in between: each launch starts from offset 0.
    for _ in 0..2 {
        let outcome = env.probe(&file).await;
        assert!(outcome.success, "{}", outcome.stderr);
        let (width, height, seconds) = dims(&outcome);
        assert_eq!((width, height), (64, 48));
        assert!((seconds - 2.0).abs() < 0.2, "{seconds}");
    }
    // ffmpeg with `-nostdin` still reads its input from fd 0 through `-i fd:`.
    let mut clone = file.try_clone().expect("dup");
    clone.seek(SeekFrom::Start(0)).expect("seek");
    let decode = [
        "-nostdin",
        "-v",
        "error",
        "-hide_banner",
        "-protocol_whitelist",
        "fd",
        "-f",
        "mov",
        "-enable_drefs",
        "0",
        "-i",
        "fd:",
        "-map",
        "0:v:0",
        "-an",
        "-frames:v",
        "2",
        "-vf",
        "fps=1,scale=32:24",
        "-f",
        "image2pipe",
        "-c:v",
        "mjpeg",
        "pipe:1",
    ];
    let outcome = env.run("ffmpeg", &decode, Some(clone)).await;
    assert!(outcome.success, "{}", outcome.stderr);
    assert_eq!(&outcome.stdout[..2], [0xff, 0xd8], "not a JPEG");
}

#[tokio::test]
async fn replacing_the_path_after_registration_does_not_change_what_is_read() {
    let Some(env) = environment().await else {
        return;
    };
    let dir = env.workspace.path();
    let original = dir.join("clip.mp4");
    make_clip(&original, "64x48", 2, true);
    let approved = open(&original);
    let before = dims(&env.probe(&approved).await);

    // 1. Move the original away and put a different video at its path.
    let moved = dir.join("moved.mp4");
    std::fs::rename(&original, &moved).expect("rename");
    make_clip(&original, "32x24", 5, true);
    assert_eq!(
        dims(&env.probe(&open(&original)).await).0,
        32,
        "fixture sanity"
    );
    assert_eq!(dims(&env.probe(&approved).await), before);

    // 2. Rename a different inode over the path.
    let other: PathBuf = dir.join("other.mp4");
    make_clip(&other, "16x16", 3, true);
    std::fs::rename(&other, &original).expect("rename over");
    assert_eq!(
        dims(&env.probe(&open(&original)).await).0,
        16,
        "fixture sanity"
    );
    assert_eq!(dims(&env.probe(&approved).await), before);
}

#[tokio::test]
async fn a_concat_list_named_mp4_is_not_read_as_one() {
    let Some(env) = environment().await else {
        return;
    };
    let dir = env.workspace.path();
    let canary = dir.join("canary.mp4");
    make_clip(&canary, "48x36", 2, true);
    let list = dir.join("list.mp4");
    let mut text = File::create(&list).expect("list");
    writeln!(text, "ffconcat version 1.0\nfile '{}'", canary.display()).expect("write");
    drop(text);
    let outcome = env.probe(&open(&list)).await;
    assert!(
        !outcome.success,
        "the list was demuxed: {}",
        String::from_utf8_lossy(&outcome.stdout)
    );
    let shown = String::from_utf8_lossy(&outcome.stdout);
    assert!(!shown.contains("48"), "the canary was reached: {shown}");
    // Control: the same list read as a concat list, by path, does reach the canary,
    // so the refusal above comes from the forced demuxer and the fd-only whitelist.
    let list_path = list.to_string_lossy().into_owned();
    let control = env
        .run(
            "ffprobe",
            &[
                "-v",
                "error",
                "-f",
                "concat",
                "-safe",
                "0",
                "-protocol_whitelist",
                "file",
                "-show_entries",
                "stream=width,height",
                "-of",
                "csv=p=0",
                "-i",
                &list_path,
            ],
            None,
        )
        .await;
    assert!(
        String::from_utf8_lossy(&control.stdout).contains("48,36"),
        "control failed: {}",
        control.stderr
    );
}

#[tokio::test]
async fn the_sandbox_has_no_route_to_a_host_loopback_listener() {
    let Some(env) = environment().await else {
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let url = format!(
        "http://127.0.0.1:{}/clip.mp4",
        listener.local_addr().unwrap().port()
    );
    // Spike-only arguments: a whitelist that would allow the connection.
    let outcome = env
        .run(
            "ffprobe",
            &["-v", "error", "-protocol_whitelist", "tcp,http", "-i", &url],
            None,
        )
        .await;
    assert!(!outcome.success, "the probe reached something");
    let accepted = listener.accept();
    assert!(
        matches!(&accepted, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "the listener saw a connection: {accepted:?}"
    );
    // Control: with network access the same command does connect. The listener
    // closes the connection it accepts, which ends the probe.
    let control = TcpListener::bind("127.0.0.1:0").expect("listener");
    let control_url = format!(
        "http://127.0.0.1:{}/clip.mp4",
        control.local_addr().unwrap().port()
    );
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if let Ok((connection, _)) = control.accept() {
            let _ = accepted_tx.send(());
            drop(connection);
        }
    });
    let networked = Env {
        sandbox: env.sandbox.with_network_access().expect("network variant"),
        ledger: env.ledger.clone(),
        workspace: tempfile::tempdir_in(env.workspace.path()).expect("workspace"),
    };
    let _ = networked
        .run(
            "ffprobe",
            &[
                "-v",
                "error",
                "-protocol_whitelist",
                "tcp,http",
                "-i",
                &control_url,
            ],
            None,
        )
        .await;
    assert!(
        accepted_rx.try_recv().is_ok(),
        "control: no connection with network access"
    );
}

#[tokio::test]
async fn the_ledger_is_empty_after_the_children_exit() {
    let Some(env) = environment().await else {
        return;
    };
    let outcome = env.run("ffprobe", &["-version"], None).await;
    assert!(outcome.success);
    env.ledger.reap_all_children().await.expect("reaped");
    assert!(env.ledger.children().is_empty());
}

// --- T7: the video store with the real ffmpeg in the production sandbox ----------

fn video_access(env: &Env) -> VideoAccess {
    let store = VideoStore::new("run-1", Arc::clone(&env.sandbox), Some(env.ledger.clone()));
    VideoAccess::new(store, 1 << 30)
}

/// What the model does first: a plain `read` of the video, with the run's access.
async fn read_video(access: &VideoAccess, path: &Path) -> tools::ToolResult {
    let ctx = ToolExecutionContext {
        video: Some(access.clone()),
        ..Default::default()
    };
    Read.execute_with_context(&ctx, json!({ "path": path }))
        .await
        .expect("read")
}

fn two_seconds() -> FrameRequest {
    FrameRequest {
        start_seconds: 0.0,
        end_seconds: Some(2.0),
        fps: Some(1.0),
        size: None,
        crop_requested: false,
        frames_requested: true,
    }
}

#[tokio::test]
async fn real_clips_of_every_container_are_opened_and_decoded_by_read() {
    let Some(env) = environment().await else {
        return;
    };
    let dir = env.workspace.path();
    // An mp4 whose index is at the end of the file, and the other containers.
    let clips: [(&str, &str, &[&str]); 4] = [
        ("late.mp4", "video/mp4", &[]),
        ("clip.mov", "video/quicktime", &["-movflags", "+faststart"]),
        (
            "clip.webm",
            "video/webm",
            &["-c:v", "libvpx", "-b:v", "200k"],
        ),
        ("clip.mkv", "video/x-matroska", &["-c:v", "mpeg4"]),
    ];
    let access = video_access(&env);
    for (name, media_type, encoder) in clips {
        let path = dir.join(name);
        make_clip_with(&path, "64x48", 2, encoder);
        let opened = read_video(&access, &path).await;
        assert!(!opened.is_error, "{name}: {}", opened.content);
        let video = opened.video.expect("a video");
        assert_eq!(video.media_type, media_type);
        assert!(opened.content.contains("64x48"), "{}", opened.content);

        let frames = access.read_frames(&video.video_id, &two_seconds()).await;
        assert!(!frames.is_error, "{name}: {}", frames.content);
        assert_eq!(frames.images.len(), 2, "{name}");
        for image in &frames.images {
            assert_eq!(image.media_type, "image/jpeg");
            assert!(image.data.starts_with("/9j/"), "{name}: not a JPEG");
        }
        let listed: serde_json::Value = serde_json::from_str(&frames.content).unwrap();
        assert_eq!(listed["frames"].as_array().map(Vec::len), Some(2));
        let metadata = access.metadata(&video.video_id).await;
        assert!(
            metadata.content.contains("\"width\":64"),
            "{}",
            metadata.content
        );
    }
    env.ledger.reap_all_children().await.expect("reaped");
    assert!(env.ledger.children().is_empty());
}

#[tokio::test]
async fn a_concat_list_or_a_playlist_named_mp4_is_not_a_video() {
    let Some(env) = environment().await else {
        return;
    };
    let dir = env.workspace.path();
    let canary = dir.join("canary.mp4");
    make_clip(&canary, "48x36", 2, true);
    let access = video_access(&env);
    let lists = [
        (
            "list.mp4",
            format!("ffconcat version 1.0\nfile '{}'\n", canary.display()),
        ),
        (
            "playlist.mp4",
            format!(
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:1,\nfile://{}\n#EXT-X-ENDLIST\n",
                canary.display()
            ),
        ),
    ];
    for (name, text) in lists {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        let result = read_video(&access, &path).await;
        assert!(result.is_error, "{name} was opened: {}", result.content);
        assert!(result.video.is_none(), "{name}");
        assert!(
            !result.content.contains("48x36"),
            "{name} reached the canary"
        );
    }
}

// --- real decoding details: short ranges and rotation ----------------------------

fn frame_stamps(result: &tools::ToolResult) -> Vec<f64> {
    let listed: serde_json::Value = serde_json::from_str(&result.content).unwrap();
    listed["frames"]
        .as_array()
        .expect("frames")
        .iter()
        .map(|frame| frame["timestamp_seconds"].as_f64().expect("timestamp"))
        .collect()
}

fn decoded_size(image: &tools::ToolImage) -> (u32, u32) {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&image.data)
        .expect("base64");
    let picture = image::load_from_memory(&bytes).expect("a JPEG");
    (picture.width(), picture.height())
}

#[tokio::test]
async fn a_range_shorter_than_one_frame_period_still_returns_its_first_frame() {
    let Some(env) = environment().await else {
        return;
    };
    let clip = env.workspace.path().join("ten-fps.mp4");
    make_clip(&clip, "64x48", 2, true);
    let access = video_access(&env);
    let opened = read_video(&access, &clip).await;
    let id = opened.video.expect("a video").video_id;
    // 0.2 s at the default 1 fps: the fps filter's default end rounding would drop it.
    let request = FrameRequest {
        end_seconds: Some(0.2),
        fps: None,
        ..two_seconds()
    };
    let frames = access.read_frames(&id, &request).await;
    assert!(!frames.is_error, "{}", frames.content);
    assert_eq!(frames.images.len(), 1);
    assert_eq!(frame_stamps(&frames), [0.0]);
    // A longer range is unchanged: one frame per second.
    let frames = access.read_frames(&id, &two_seconds()).await;
    assert_eq!(frames.images.len(), 2);
    assert_eq!(frame_stamps(&frames), [0.0, 1.0]);
}

#[tokio::test]
async fn a_rotated_video_keeps_its_displayed_proportions() {
    let Some(env) = environment().await else {
        return;
    };
    let dir = env.workspace.path();
    let plain = dir.join("plain.mp4");
    make_clip(&plain, "64x48", 2, true);
    let rotated = dir.join("rotated.mp4");
    let status = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-display_rotation", "90", "-i"])
        .arg(&plain)
        .args(["-c", "copy"])
        .arg(&rotated)
        .status()
        .expect("ffmpeg");
    assert!(status.success(), "fixture generation failed");
    let access = video_access(&env);
    let opened = read_video(&access, &rotated).await;
    assert!(!opened.is_error, "{}", opened.content);
    assert!(opened.content.contains("48x64"), "{}", opened.content);
    let id = opened.video.expect("a video").video_id;
    let metadata: serde_json::Value =
        serde_json::from_str(&access.metadata(&id).await.content).unwrap();
    assert_eq!(
        (metadata["width"].as_u64(), metadata["height"].as_u64()),
        (Some(48), Some(64))
    );
    let frames = access.read_frames(&id, &two_seconds()).await;
    assert!(!frames.is_error, "{}", frames.content);
    for image in &frames.images {
        assert_eq!(decoded_size(image), (48, 64));
    }
    // The same clip without rotation is not turned.
    let id = read_video(&access, &plain)
        .await
        .video
        .expect("a video")
        .video_id;
    let frames = access.read_frames(&id, &two_seconds()).await;
    assert_eq!(decoded_size(&frames.images[0]), (64, 48));
}

// --- S-exec (a): the PATH locations a real machine installs ffmpeg in ------------

/// Where a command is found by name, as the sandbox's PATH sees it: the per-user
/// profiles under /etc, /usr/bin and Nix store paths are mounted; the NixOS system
/// profile (`/run/current-system/sw/bin`) and directories under `$HOME` outside the
/// workspace (for example `~/.nix-profile/bin`) are not. A directory that does not
/// exist on this machine is not checked.
#[cfg(unix)]
fn usual_path_directories() -> Vec<(PathBuf, bool)> {
    let mut directories = vec![(PathBuf::from("/run/current-system/sw/bin"), false)];
    if let Ok(profiles) = std::fs::read_dir("/etc/profiles/per-user") {
        let mut users: Vec<PathBuf> = profiles
            .flatten()
            .map(|entry| entry.path().join("bin"))
            .collect();
        users.sort();
        directories.extend(users.into_iter().map(|directory| (directory, true)));
    }
    if let Some(home) = std::env::var_os("HOME") {
        directories.push((PathBuf::from(home).join(".nix-profile/bin"), false));
    }
    directories.push((PathBuf::from("/usr/bin"), true));
    if let Some(path) = std::env::var_os("PATH") {
        let store = std::env::split_paths(&path).find(|dir| dir.starts_with("/nix/store"));
        directories.extend(store.map(|directory| (directory, true)));
    }
    directories.retain(|(directory, _)| directory.is_dir());
    directories
}

/// A program in `directory` that a lookup by name through `PATH=directory` resolves to
/// `directory/<name>`: an executable file that is not also a shell builtin or function
/// (those resolve to a bare name). The first one by name.
#[cfg(unix)]
fn first_program_in(directory: &Path) -> Option<String> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .ok()?
        .flatten()
        .filter(|entry| {
            entry
                .path()
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
        .collect();
    names.sort();
    names.into_iter().find(|name| {
        let resolved = std::process::Command::new("/bin/sh")
            .args(["-c", "command -v \"$1\"", "sh", name])
            .env_clear()
            .env("PATH", directory)
            .output();
        resolved.is_ok_and(|output| {
            String::from_utf8_lossy(&output.stdout).trim() == directory.join(name).to_string_lossy()
        })
    })
}

/// Looks `name` up with `command -v` in the sandbox with `PATH=path`. The shell says
/// explicitly whether it found something and where, so a shell that did not run is told
/// apart from a command that is not there.
#[cfg(unix)]
async fn lookup(env: &Env, path: &str, name: &str) -> Result<Option<String>, String> {
    let script = "if p=$(command -v \"$1\"); then printf 'FOUND\\t%s\\n' \"$p\"; else printf 'NOTFOUND\\n'; fi";
    let outcome = env
        .run_with_env(
            "/bin/sh",
            &["-c", script, "sh", name],
            None,
            vec![("PATH".into(), path.to_owned())],
        )
        .await;
    interpret_lookup(&outcome)
}

fn interpret_lookup(outcome: &Outcome) -> Result<Option<String>, String> {
    if !outcome.success {
        return Err(format!("the lookup did not run: {}", outcome.stderr));
    }
    let text = String::from_utf8_lossy(&outcome.stdout);
    let text = text.trim_end();
    if text == "NOTFOUND" {
        return Ok(None);
    }
    match text.strip_prefix("FOUND\t") {
        Some(resolved) => Ok(Some(resolved.to_owned())),
        None => Err(format!("unexpected lookup output: {text:?}")),
    }
}

/// Visible means the lookup resolved to exactly `directory/<name>` as written on PATH.
/// The sandbox appends `/tmp/home/.cargo/bin` to PATH, and other PATH elements may hold
/// the same name, so "found something" does not say the directory is visible.
#[cfg(unix)]
fn resolves_in(resolved: &Option<String>, directory: &Path, name: &str) -> bool {
    resolved.as_deref() == Some(&*directory.join(name).to_string_lossy())
}

#[cfg(unix)]
#[tokio::test]
async fn path_locations_are_visible_or_not_in_the_sandbox_as_documented() {
    let Some(env) = sandbox_env() else { return };
    let mut unexpected = Vec::new();
    for (directory, expect_visible) in usual_path_directories() {
        let Some(name) = first_program_in(&directory) else {
            eprintln!("{}: no program to look up", directory.display());
            continue;
        };
        let resolved = lookup(&env, &directory.to_string_lossy(), &name)
            .await
            .unwrap_or_else(|error| panic!("{}: {error}", directory.display()));
        let visible = resolves_in(&resolved, &directory, &name);
        eprintln!(
            "PATH={} -> {name}: resolved={resolved:?} visible={visible} (expected {expect_visible})",
            directory.display()
        );
        if visible != expect_visible {
            unexpected.push(format!("{} ({name}) -> {resolved:?}", directory.display()));
        }
    }
    assert!(
        unexpected.is_empty(),
        "visibility differs from the documented one: {unexpected:?}"
    );
}

/// The classification against a machine-independent layout: an executable in the
/// workspace (always visible), a directory that does not exist in the sandbox, and the
/// same name reachable through another PATH element.
#[cfg(unix)]
#[tokio::test]
async fn a_command_found_elsewhere_does_not_make_a_directory_visible() {
    use std::os::unix::fs::PermissionsExt as _;
    let Some(env) = sandbox_env() else { return };
    let seen = env.workspace.path().join("seen-bin");
    std::fs::create_dir(&seen).expect("dir");
    let name = "evorch-path-probe";
    let program = seen.join(name);
    std::fs::write(&program, "#!/bin/sh\n").expect("write");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    assert_eq!(
        first_program_in(&seen).as_deref(),
        Some(name),
        "a plain executable is a usable candidate"
    );
    let unseen = Path::new("/evorch-test-unseen/bin");

    // Visible: the lookup resolves to the target's own file.
    let resolved = lookup(&env, &seen.to_string_lossy(), name).await.unwrap();
    assert!(resolves_in(&resolved, &seen, name), "{resolved:?}");

    // Not visible, though something is found: the name resolves in another element.
    let both = format!("{}:{}", unseen.display(), seen.display());
    let resolved = lookup(&env, &both, name).await.unwrap();
    assert!(
        resolved.is_some(),
        "the lookup must find the name elsewhere: {resolved:?}"
    );
    assert!(!resolves_in(&resolved, unseen, name), "{resolved:?}");
    assert!(resolves_in(&resolved, &seen, name), "{resolved:?}");

    // Not visible: nothing is found (the sandbox's own fallback does not hold the name).
    let resolved = lookup(&env, &unseen.to_string_lossy(), name).await.unwrap();
    assert_eq!(resolved, None);
    assert!(!resolves_in(&resolved, unseen, name));
}

#[test]
fn a_lookup_that_did_not_run_is_a_failed_check_not_an_invisible_directory() {
    let outcome = |success: bool, stdout: &str| Outcome {
        success,
        stdout: stdout.as_bytes().to_vec(),
        stderr: "boom".into(),
    };
    assert_eq!(
        interpret_lookup(&outcome(true, "FOUND\t/a/b\n")),
        Ok(Some("/a/b".into()))
    );
    assert_eq!(interpret_lookup(&outcome(true, "NOTFOUND\n")), Ok(None));
    // The shell failed (or was never started): never "not found".
    assert!(interpret_lookup(&outcome(false, "")).is_err());
    assert!(interpret_lookup(&outcome(false, "NOTFOUND\n")).is_err());
    assert!(interpret_lookup(&outcome(true, "")).is_err());
    assert!(interpret_lookup(&outcome(true, "/a/b\n")).is_err());
}
