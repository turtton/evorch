//! Tests of the video store. Every child is `/bin/sh -c <script>` behind a fake
//! `Sandbox` that records what it was asked to run: nothing here needs ffmpeg.
//! The real ffmpeg and the production bwrap sandbox are exercised by
//! `runtime/tests/tools_shell/video_sandbox.rs`.

use std::future::Future;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;

use sandbox::{CommandSpec, DirectSandbox, SandboxError, WrappedCommand};
use tokio::sync::Notify;

use super::*;

const MOV_PROBE: &str = r#"{"streams":[{"index":0,"codec_type":"video","width":640,"height":480,"avg_frame_rate":"30/1"}],"format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2","duration":"20.000000"}}"#;
const PROTOCOLS: &str = "printf 'Input:\\n  file\\n  fd\\nOutput:\\n  fd\\n'";
/// A JPEG-shaped frame: SOI, `$1` filler bytes, EOI.
const FRAME_FN: &str =
    "f() { printf '\\377\\330'; head -c \"$1\" /dev/zero | tr '\\0' x; printf '\\377\\331'; }";
const HANG_AFTER_SOI: &str = "printf '\\377\\330'; exec sleep 1000";
const SMALL: u64 = 1 << 30;
const TWO_SECONDS: FrameRequest = FrameRequest {
    start_seconds: 0.0,
    end_seconds: Some(2.0),
    fps: Some(1.0),
    size: None,
    crop_requested: false,
    frames_requested: true,
};

type Script = dyn Fn(&CommandSpec) -> Option<String> + Send + Sync;

struct Scripted {
    script: Box<Script>,
    wrapped: Mutex<Vec<CommandSpec>>,
}

impl Sandbox for Scripted {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        self.wrapped.lock().unwrap().push(spec.clone());
        let Some(script) = (self.script)(&spec) else {
            return Err(SandboxError::InvalidSpec {
                detail: "refused".into(),
            });
        };
        DirectSandbox::new_unchecked().wrap(CommandSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script],
            cwd: None,
            extra_env: Vec::new(),
        })
    }
}

fn frames_script(count: u32, size: u32) -> String {
    format!("{FRAME_FN}; i=0; while [ $i -lt {count} ]; do f {size}; i=$((i+1)); done")
}

/// A script set: probe and protocol listing as a plain mov, and `decode(n)` for the
/// n-th ffmpeg call.
fn standard(
    decode: impl Fn(usize) -> String + Send + Sync + 'static,
) -> impl Fn(&CommandSpec) -> Option<String> + Send + Sync + 'static {
    let calls = AtomicUsize::new(0);
    move |spec| {
        let has = |flag: &str| spec.args.iter().any(|arg| arg == flag);
        Some(match spec.program.as_str() {
            "ffprobe" | "ffmpeg" if has("-protocols") => PROTOCOLS.to_owned(),
            "ffprobe" => format!("printf '%s' '{MOV_PROBE}'"),
            "ffmpeg" => decode(calls.fetch_add(1, Ordering::Relaxed)),
            _ => return None,
        })
    }
}

struct Fixture {
    sandbox: Arc<Scripted>,
    store: Arc<VideoStore>,
    ledger: SpawnLedger,
    dir: tempfile::TempDir,
}

fn fixture_in(
    dir: tempfile::TempDir,
    script: impl Fn(&CommandSpec) -> Option<String> + Send + Sync + 'static,
) -> Fixture {
    let sandbox = Arc::new(Scripted {
        script: Box::new(script),
        wrapped: Mutex::new(Vec::new()),
    });
    let ledger = SpawnLedger::new();
    let store = VideoStore::new("run-1", sandbox.clone(), Some(ledger.clone()));
    Fixture {
        sandbox,
        store,
        ledger,
        dir,
    }
}

fn fixture_with(
    script: impl Fn(&CommandSpec) -> Option<String> + Send + Sync + 'static,
) -> Fixture {
    fixture_in(tempfile::tempdir().unwrap(), script)
}

fn fixture(decode: impl Fn(usize) -> String + Send + Sync + 'static) -> Fixture {
    fixture_with(standard(decode))
}

impl Fixture {
    fn access(&self, budget: u64) -> VideoAccess {
        VideoAccess::new(Arc::clone(&self.store), budget)
    }

    async fn open(&self, access: &VideoAccess, name: &str, content: &[u8]) -> String {
        let path = self.dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        let result = access.open(File::open(&path).unwrap(), &path).await;
        assert!(!result.is_error, "{}", result.content);
        result.video.expect("a video").video_id
    }

    fn events(&self) -> Vec<(u64, Event)> {
        self.store.trace.log.lock().unwrap().clone()
    }

    /// What happened to reservations, files and processes: every event but a result's delivery.
    fn work(&self) -> Vec<(u64, Event)> {
        let mut events = self.events();
        events.retain(|(_, event)| !matches!(event, Event::Send(_)));
        events
    }

    fn spawns(&self) -> usize {
        self.events()
            .iter()
            .filter(|(_, event)| *event == Event::SpawnStart)
            .count()
    }

    fn next_operation(&self) -> u64 {
        self.store.operations.load(Ordering::Relaxed)
    }

    /// Everything is cleaned up: the ledger holds no child and the budget is whole.
    async fn assert_clean(&self, access: &VideoAccess, budget: u64) {
        self.ledger.reap_all_children().await.unwrap();
        assert!(self.ledger.children().is_empty());
        assert_eq!(access.remaining(), budget);
    }
}

fn request(start: f64, end: f64, fps: f64) -> FrameRequest {
    FrameRequest {
        start_seconds: start,
        end_seconds: Some(end),
        fps: Some(fps),
        size: None,
        crop_requested: false,
        frames_requested: true,
    }
}

fn position(
    events: &[(u64, Event)],
    operation: u64,
    wanted: impl Fn(&Event) -> bool,
) -> Option<usize> {
    events
        .iter()
        .position(|(op, event)| *op == operation && wanted(event))
}

fn of(events: &[(u64, Event)], operation: u64) -> Vec<Event> {
    events
        .iter()
        .filter(|(op, event)| *op == operation && !matches!(event, Event::Send(_)))
        .map(|(_, event)| *event)
        .collect()
}

fn is_release(event: &Event) -> bool {
    matches!(event, Event::Release(_))
}

fn is_reserve(event: &Event) -> bool {
    matches!(event, Event::Reserve(_))
}

fn is_commit(event: &Event) -> bool {
    matches!(event, Event::Commit(_))
}

/// Runs `call` while an operation is held at a gate, and lets the held one go on only
/// after `call` has had its first chance to run.
async fn while_held(call: impl Future<Output = ToolResult>, proceed: &Notify) -> ToolResult {
    let resume = async {
        tokio::task::yield_now().await;
        proceed.notify_one();
    };
    let (result, ()) = tokio::join!(call, resume);
    result
}

fn gate() -> (Arc<Notify>, Arc<Notify>) {
    (Arc::new(Notify::new()), Arc::new(Notify::new()))
}

fn jpeg(len: usize) -> Vec<u8> {
    let mut frame = vec![b'x'; len];
    frame[..2].copy_from_slice(&[0xff, 0xd8]);
    frame[len - 2..].copy_from_slice(&[0xff, 0xd9]);
    frame
}

fn write_frames(dir: &Path, sizes: &[usize]) -> String {
    let payload = dir.join("frames.bin");
    let bytes: Vec<u8> = sizes.iter().flat_map(|size| jpeg(*size)).collect();
    std::fs::write(&payload, bytes).unwrap();
    format!("cat '{}'", payload.display())
}

fn open_descriptors_of(path: &Path) -> usize {
    let path = path.canonicalize().unwrap();
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| std::fs::read_link(entry.unwrap().path()).ok())
        .filter(|target| *target == path)
        .count()
}

fn mov() -> VideoKind {
    VideoKind::from_path(Path::new("a.mp4")).unwrap()
}

fn probed() -> Probe {
    args::parse_probe(MOV_PROBE.as_bytes(), mov()).unwrap()
}

// --- units -----------------------------------------------------------------

#[test]
fn data_url_lengths_count_the_prefix_and_padding() {
    assert_eq!(data_url_len("image/jpeg", 8), 23 + 8);
    assert_eq!(jpeg_data_url_len(3), 23 + 4);
    assert_eq!(jpeg_data_url_len(4), 23 + 8);
    assert_eq!(
        jpeg_data_url_len(crate::image::MAX_IMAGE_BYTES as u64),
        5_242_903
    );
    let plan = Plan {
        start: 0.0,
        end: 13.0,
        fps: 1.0,
        frames: 13,
        width: 2,
        height: 2,
    };
    assert_eq!(plan.reserve(), MAX_CALL_DATA_URL_BYTES);
    assert_eq!(Plan { frames: 12, ..plan }.reserve(), 12 * 5_242_903);
}

#[test]
fn the_probe_must_come_from_the_forced_demuxer() {
    let probe = probed();
    assert_eq!(
        (probe.width, probe.height, probe.duration),
        (640, 480, 20.0)
    );
    assert!((probe.source_fps - 30.0).abs() < 1e-9);
    let mkv = VideoKind::from_path(Path::new("a.MKV")).unwrap();
    assert!(args::parse_probe(MOV_PROBE.as_bytes(), mkv).is_err());
    let concat = MOV_PROBE.replace("mov,mp4,m4a,3gp,3g2,mj2", "concat");
    assert!(args::parse_probe(concat.as_bytes(), mov()).is_err());
    let audio_only = MOV_PROBE.replace("\"video\"", "\"audio\"");
    assert!(args::parse_probe(audio_only.as_bytes(), mov()).is_err());
    for duration in ["0.000000", "-1", "nan", "inf"] {
        let bad = MOV_PROBE.replace("20.000000", duration);
        assert!(
            args::parse_probe(bad.as_bytes(), mov()).is_err(),
            "{duration}"
        );
    }
    assert!(args::parse_probe(b"not json", mov()).is_err());
}

#[test]
fn a_quarter_turn_swaps_the_displayed_size() {
    let turned = |degrees: i32| {
        let side_data =
            format!(r#""avg_frame_rate":"30/1","side_data_list":[{{"rotation":{degrees}}}]"#);
        let text = MOV_PROBE.replace(r#""avg_frame_rate":"30/1""#, &side_data);
        let probe = args::parse_probe(text.as_bytes(), mov()).unwrap();
        (probe.width, probe.height)
    };
    assert_eq!(turned(90), (480, 640));
    assert_eq!(turned(-90), (480, 640));
    assert_eq!(turned(270), (480, 640));
    assert_eq!(turned(180), (640, 480));
    assert_eq!(turned(0), (640, 480));
}

#[test]
fn the_extension_alone_picks_the_container() {
    for (name, media_type) in [
        ("a.mp4", "video/mp4"),
        ("a.m4v", "video/mp4"),
        ("a.MOV", "video/quicktime"),
        ("a.webm", "video/webm"),
        ("a.mkv", "video/x-matroska"),
    ] {
        let kind = VideoKind::from_path(Path::new(name)).unwrap();
        assert_eq!(kind.media_type(), media_type, "{name}");
    }
    for name in ["a.avi", "a.mp4.txt", "mp4", "a.png"] {
        assert!(VideoKind::from_path(Path::new(name)).is_none(), "{name}");
    }
}

#[test]
fn a_request_is_planned_within_the_limits() {
    let probe = probed();
    let plan = |request: &FrameRequest| args::plan(request, &probe);
    let whole = FrameRequest {
        end_seconds: None,
        fps: None,
        ..request(0.0, 0.0, 1.0)
    };
    let planned = plan(&whole).unwrap();
    assert_eq!((planned.frames, planned.fps), (20, 1.0));
    assert_eq!((planned.width, planned.height), (640, 480));
    // The end is clamped to the duration, and a fractional count rounds up.
    assert_eq!(plan(&request(0.0, 99.0, 0.5)).unwrap().frames, 10);
    assert_eq!(plan(&request(0.0, 2.55, 1.0)).unwrap().frames, 3);
    assert_eq!(plan(&request(0.0, 3.0, 1.0)).unwrap().frames, 3);
    assert!(
        plan(&request(0.0, 12.8, 10.0)).is_ok(),
        "128 frames are allowed"
    );
    // Odd sizes become even, and a source above 768 is scaled down.
    let sized = FrameRequest {
        size: Some((33, 15)),
        ..request(0.0, 1.0, 1.0)
    };
    assert_eq!(plan(&sized).map(|p| (p.width, p.height)), Ok((34, 16)));
    let wide = Probe {
        width: 1920,
        height: 1080,
        ..probe.clone()
    };
    let scaled = args::plan(&request(0.0, 1.0, 1.0), &wide).unwrap();
    assert_eq!((scaled.width, scaled.height), (768, 432));
    for bad in [
        request(0.0, 1.0, 0.0),
        request(0.0, 1.0, 31.0),
        request(0.0, 1.0, f64::NAN),
        request(-1.0, 1.0, 1.0),
        request(25.0, 30.0, 1.0),
        request(5.0, 5.0, 1.0),
        request(0.0, 20.0, 10.0),
        FrameRequest {
            size: Some((1537, 10)),
            ..request(0.0, 1.0, 1.0)
        },
        FrameRequest {
            crop_requested: true,
            ..request(0.0, 1.0, 1.0)
        },
        FrameRequest {
            frames_requested: false,
            ..request(0.0, 1.0, 1.0)
        },
    ] {
        assert!(plan(&bad).is_err(), "{bad:?}");
    }
}

#[test]
fn the_splitter_cuts_frames_and_enforces_the_limits() {
    let mut splitter = FrameSplitter::new(1 << 30, 2);
    for byte in [jpeg(10), jpeg(7)].concat() {
        splitter.push(&[byte]).unwrap();
    }
    assert_eq!(splitter.frame_count(), 2);
    assert!(!splitter.has_partial_frame());
    assert_eq!(splitter.into_frames(), vec![jpeg(10), jpeg(7)]);

    // Whatever follows the last wanted frame is not looked at.
    let mut done = FrameSplitter::new(1 << 30, 1);
    done.push(&[jpeg(10), b"GIF".to_vec()].concat()).unwrap();
    assert_eq!(done.into_frames(), vec![jpeg(10)]);

    assert_eq!(
        FrameSplitter::new(1 << 30, 2).push(b"GIF"),
        Err(SplitError::NotJpeg)
    );
    let mut endless = FrameSplitter::new(1 << 30, 2);
    endless.push(&[0xff, 0xd8]).unwrap();
    let chunk = vec![b'x'; CHUNK];
    let stopped = (0..64).find_map(|_| endless.push(&chunk).err());
    assert_eq!(stopped, Some(SplitError::FrameTooLarge));
    // The running total is checked as the bytes arrive, the frame in progress included.
    let mut small = FrameSplitter::new(jpeg_data_url_len(30), 2);
    assert_eq!(small.push(&jpeg(30)), Ok(()));
    assert_eq!(small.push(&[0xff, 0xd8]), Err(SplitError::TooLarge));
}

// --- T1, T2: what a child is given -----------------------------------------

#[test]
fn every_command_line_has_the_fixed_shape() {
    for (name, demuxer) in [
        ("a.mp4", "mov"),
        ("a.m4v", "mov"),
        ("a.mov", "mov"),
        ("a.webm", "matroska"),
        ("a.mkv", "matroska"),
    ] {
        let kind = VideoKind::from_path(Path::new(name)).unwrap();
        let mut forced: Vec<String> = ["-protocol_whitelist", "fd", "-f", demuxer]
            .map(String::from)
            .into();
        if demuxer == "mov" {
            forced.extend(["-enable_drefs", "0"].map(String::from));
        }
        let probe = args::probe_args(kind);
        assert!(probe.windows(forced.len()).any(|window| window == forced));
        assert!(probe.ends_with(&["-i".to_owned(), "fd:".to_owned()]));
        let plan = Plan {
            start: 1.5,
            end: 4.0,
            fps: 2.0,
            frames: 5,
            width: 640,
            height: 480,
        };
        let decode = args::decode_args(kind, &plan);
        assert_eq!(decode[0], "-nostdin");
        assert!(decode.windows(forced.len()).any(|window| window == forced));
        let joined = decode.join(" ");
        assert!(
            joined.contains("-ss 1.500 -to 4.000 -i fd: -map 0:v:0 -an -sn -dn"),
            "{joined}"
        );
        assert!(
            joined.contains("-vf fps=2.000000:eof_action=pass,scale=640:480 -frames:v 5"),
            "{joined}"
        );
        assert!(
            joined.ends_with("-f image2pipe -c:v mjpeg -q:v 5 pipe:1"),
            "{joined}"
        );
        for list in [&probe, &decode] {
            assert_eq!(
                list.iter().any(|arg| arg == "-enable_drefs"),
                demuxer == "mov"
            );
            assert!(list.iter().all(|arg| !arg.contains('/')), "{name}");
        }
    }
}

#[tokio::test]
async fn a_child_reads_the_approved_file_from_the_start_every_time() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().to_owned();
    let fx = fixture_in(
        dir,
        standard(move |call| {
            format!(
                "head -c 5 > '{}/first.{call}'; {}",
                out.display(),
                frames_script(2, 20)
            )
        }),
    );
    let access = fx.access(SMALL);
    let id = fx.open(&access, "clip.mp4", b"VIDEO-FILE-DATA").await;
    for _ in 0..2 {
        let result = access.read_frames(&id, &TWO_SECONDS).await;
        assert!(!result.is_error, "{}", result.content);
    }
    // `head` read the shared offset to the end, so a launch without a rewind would see nothing.
    for call in 0..2 {
        let first = std::fs::read(fx.dir.path().join(format!("first.{call}"))).unwrap();
        assert_eq!(first, b"VIDEO", "launch {call} did not start at offset 0");
    }
    let dir = fx.dir.path().to_string_lossy().into_owned();
    for spec in fx.sandbox.wrapped.lock().unwrap().iter() {
        assert!(
            spec.args
                .iter()
                .all(|arg| !arg.contains(&dir) && !arg.contains("clip"))
        );
    }
}

// --- T3: refusals before any launch ------------------------------------------

#[tokio::test]
async fn a_refused_request_never_starts_a_process_or_a_reservation() {
    let fx = fixture(|_| frames_script(1, 10));
    let access = fx.access(SMALL);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    let launched = fx.spawns();
    let events = fx.work().len();
    let bad = [
        request(0.0, 1.0, 31.0),
        request(0.0, 1.0, 0.0),
        request(0.0, 1.0, f64::NAN),
        request(25.0, 30.0, 1.0),
        request(5.0, 5.0, 1.0),
        request(0.0, 20.0, 10.0),
        FrameRequest {
            crop_requested: true,
            ..request(0.0, 1.0, 1.0)
        },
        FrameRequest {
            frames_requested: false,
            ..request(0.0, 1.0, 1.0)
        },
        FrameRequest {
            size: Some((2000, 100)),
            ..request(0.0, 1.0, 1.0)
        },
    ];
    for bad in &bad {
        assert!(access.read_frames(&id, bad).await.is_error, "{bad:?}");
    }
    let stale = access
        .read_frames("v99-ffffffffffffffff", &request(0.0, 1.0, 1.0))
        .await;
    assert!(stale.is_error);
    assert!(
        stale
            .content
            .contains("is no longer open; read the file again")
    );
    assert_eq!(fx.spawns(), launched);
    assert_eq!(fx.work().len(), events, "no reservation, seek or launch");
    fx.assert_clean(&access, SMALL).await;
}

#[tokio::test]
async fn the_budget_boundary_is_the_reservation() {
    // 13 frames reserve the 64 MiB cap exactly.
    let exact = fixture(|_| frames_script(13, 10));
    let access = exact.access(MAX_CALL_DATA_URL_BYTES);
    let id = exact.open(&access, "clip.mp4", b"data").await;
    let result = access.read_frames(&id, &request(0.0, 13.0, 1.0)).await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(result.images.len(), 13);
    assert_eq!(
        access.remaining(),
        MAX_CALL_DATA_URL_BYTES - 13 * jpeg_data_url_len(14)
    );

    let short = fixture(|_| frames_script(13, 10));
    let access = short.access(MAX_CALL_DATA_URL_BYTES - 1);
    let id = short.open(&access, "clip.mp4", b"data").await;
    let launched = short.spawns();
    assert!(
        access
            .read_frames(&id, &request(0.0, 13.0, 1.0))
            .await
            .is_error
    );
    assert_eq!(short.spawns(), launched);
    assert!(short.events().iter().all(|(_, event)| !is_reserve(event)));
    assert_eq!(access.remaining(), MAX_CALL_DATA_URL_BYTES - 1);
}

// --- T4: a child that misbehaves is stopped ------------------------------------

/// Reads a 13-frame request whose decoder misbehaves: it must be stopped for `reason`
/// after reading at most `limit` bytes of the stream that broke the rule, plus one chunk,
/// and its whole reservation must be back once its exit is confirmed.
async fn stopped_cleanly(script: String, reason: Outcome, stream: Stream, limit: usize) {
    let fx = fixture(move |_| script.clone());
    let access = fx.access(SMALL);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    let decode = fx.next_operation();
    let result = access.read_frames(&id, &request(0.0, 13.0, 1.0)).await;
    assert!(result.is_error, "{}", result.content);
    assert!(result.images.is_empty());
    let events = fx.events();
    let ended = position(&events, decode, |e| matches!(e, Event::Ended(_))).unwrap();
    assert_eq!(events[ended].1, Event::Ended(reason), "{events:?}");
    let read = position(&events, decode, |e| matches!(e, Event::Read { .. })).unwrap();
    let Event::Read { stdout, stderr } = events[read].1 else {
        unreachable!()
    };
    let (seen, chunk) = match stream {
        Stream::Stdout => (stdout, CHUNK),
        Stream::Stderr => (stderr, 4096),
    };
    assert!(
        seen <= (limit + chunk) as u64,
        "read {seen} bytes past a limit of {limit}"
    );
    assert!(seen > 0);
    let exit = position(&events, decode, |e| *e == Event::ExitConfirmed).unwrap();
    let reserved = position(&events, decode, is_reserve).unwrap();
    let released = position(&events, decode, is_release).unwrap();
    assert!(reserved < exit && exit < released, "{events:?}");
    assert!(position(&events, decode, is_commit).is_none());
    fx.assert_clean(&access, SMALL).await;
}

#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

#[tokio::test]
async fn output_that_is_not_jpeg_stops_the_decoder() {
    stopped_cleanly("yes".into(), Outcome::BadOutput, Stream::Stdout, 0).await;
}

#[tokio::test]
async fn a_frame_without_an_end_stops_the_decoder() {
    stopped_cleanly(
        "printf '\\377\\330'; yes x".into(),
        Outcome::TooLarge,
        Stream::Stdout,
        crate::image::MAX_IMAGE_BYTES,
    )
    .await;
}

#[tokio::test]
async fn a_noisy_stderr_stops_the_decoder() {
    stopped_cleanly(
        "yes error 1>&2".into(),
        Outcome::BadOutput,
        Stream::Stderr,
        STDERR_LIMIT,
    )
    .await;
}

#[tokio::test]
async fn a_decoder_that_exits_with_an_error_fails_without_its_message() {
    let secret = "SECRET-DECODER-DIAGNOSTIC";
    let fx = fixture(move |_| format!("echo {secret} 1>&2; exit 1"));
    let access = fx.access(SMALL);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    let result = access.read_frames(&id, &request(0.0, 1.0, 1.0)).await;
    assert!(result.is_error);
    assert!(!result.content.contains(secret));
    fx.assert_clean(&access, SMALL).await;
}

#[tokio::test]
async fn data_urls_past_the_call_cap_stop_the_decoder_even_within_48_mib_raw() {
    // 13 frames whose raw sizes sum to exactly 48 MiB: their base64 is exactly
    // 64 MiB, and the 13 `data:image/jpeg;base64,` prefixes are 299 bytes over.
    let sizes = [vec![3_871_665; 12], vec![3_871_668]].concat();
    assert_eq!(sizes.iter().sum::<usize>(), 48 << 20);
    let dir = tempfile::tempdir().unwrap();
    stopped_cleanly(
        write_frames(dir.path(), &sizes),
        Outcome::TooLarge,
        Stream::Stdout,
        48 << 20,
    )
    .await;
}

#[tokio::test]
async fn data_urls_equal_to_the_reservation_are_accepted() {
    // 12 maximal frames are exactly the 12-frame reservation.
    let dir = tempfile::tempdir().unwrap();
    let script = write_frames(dir.path(), &[crate::image::MAX_IMAGE_BYTES; 12]);
    let fx = fixture(move |_| script.clone());
    let reserve = 12 * jpeg_data_url_len(crate::image::MAX_IMAGE_BYTES as u64);
    let access = fx.access(reserve);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    let result = access.read_frames(&id, &request(0.0, 12.0, 1.0)).await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(result.images.len(), 12);
    assert_eq!(access.remaining(), 0);
}

// --- T5: dropping the caller ---------------------------------------------------

#[tokio::test]
async fn dropping_the_caller_kills_the_group_and_returns_the_reservation() {
    let fx = fixture(|_| HANG_AFTER_SOI.into());
    let access = fx.access(SMALL);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    let read_started = fx.store.hooks.read_started.clone();
    let first = fx.next_operation();
    let read = access.read_frames(&id, &TWO_SECONDS);
    tokio::select! {
        _ = read => unreachable!("the child never finishes"),
        () = read_started.notified() => {}
    }
    // The next operation waits for the first one's task, which still owns the child.
    assert!(!access.metadata(&id).await.is_error);
    let events = fx.events();
    let confirmed = position(&events, first, |e| *e == Event::ExitConfirmed).unwrap();
    let released = position(&events, first, is_release).unwrap();
    assert!(confirmed < released, "{events:?}");
    fx.assert_clean(&access, SMALL).await;
}

// --- T6: the store holds at most eight files ----------------------------------

#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "counts open descriptors through /proc"
)]
async fn the_ninth_file_evicts_the_oldest_and_closes_its_descriptor() {
    let fx = fixture(|_| frames_script(1, 10));
    let access = fx.access(SMALL);
    let first = fx.open(&access, "clip0.mp4", b"data").await;
    let first_path = fx.dir.path().join("clip0.mp4");
    assert_eq!(open_descriptors_of(&first_path), 1);
    let mut last = first.clone();
    for index in 1..=MAX_STORE_ENTRIES {
        last = fx.open(&access, &format!("clip{index}.mp4"), b"data").await;
    }
    assert_eq!(open_descriptors_of(&first_path), 0);
    let stale = access.read_frames(&first, &request(0.0, 1.0, 1.0)).await;
    assert!(stale.is_error);
    assert!(stale.content.contains(&format!(
        "video {first} is no longer open; read the file again"
    )));
    assert!(!access.metadata(&last).await.is_error);
    assert!(access.metadata(&first).await.is_error);
    assert_eq!(fx.store.inner.lock().await.entries.len(), MAX_STORE_ENTRIES);
    // An id is a sequence number and a per-store nonce of 16 hex digits.
    assert!(first.starts_with("v1-") && first.len() == 3 + 16, "{first}");
}

// --- T8: one operation at a time ----------------------------------------------

#[tokio::test]
async fn operations_of_one_access_do_not_overlap() {
    let fx = fixture(|_| frames_script(2, 20));
    let access = fx.access(SMALL);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    let base = fx.events().len();
    let (a, b) = tokio::join!(
        access.read_frames(&id, &TWO_SECONDS),
        access.read_frames(&id, &TWO_SECONDS),
    );
    assert!(!a.is_error && !b.is_error);
    let mut blocks: Vec<u64> = fx.events()[base..].iter().map(|(op, _)| *op).collect();
    blocks.dedup();
    assert_eq!(blocks.len(), 2, "the two operations interleave: {blocks:?}");
}

#[tokio::test]
async fn a_second_reservation_sees_what_the_first_spent() {
    let fx = fixture(|_| frames_script(2, 20));
    let reserve = 2 * jpeg_data_url_len(crate::image::MAX_IMAGE_BYTES as u64);
    let access = fx.access(reserve);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    let launched = fx.spawns();
    let (a, b) = tokio::join!(
        access.read_frames(&id, &TWO_SECONDS),
        access.read_frames(&id, &TWO_SECONDS),
    );
    let succeeded = [&a, &b].into_iter().filter(|r| !r.is_error).count();
    assert_eq!(succeeded, 1, "{} / {}", a.content, b.content);
    assert_eq!(fx.spawns(), launched + 1, "the refused call did not launch");
    assert_eq!(access.remaining(), reserve - 2 * jpeg_data_url_len(24));
}

// --- T9: the task owns the child, the lock and the reservation -----------------

#[tokio::test]
async fn a_caller_dropped_during_the_launch_leaves_the_next_one_waiting() {
    let fx = fixture(|call| {
        if call == 0 {
            frames_script(1, 10)
        } else {
            frames_script(2, 20)
        }
    });
    let access = fx.access(SMALL);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    let (reached, proceed) = gate();
    *fx.store.hooks.launch_gate.lock().unwrap() = Some((reached.clone(), proceed.clone()));
    let (a, b) = (fx.next_operation(), fx.next_operation() + 1);
    let first = access.read_frames(&id, &TWO_SECONDS);
    tokio::select! {
        _ = first => unreachable!("the launch is held"),
        () = reached.notified() => {}
    }
    let second = while_held(access.read_frames(&id, &TWO_SECONDS), &proceed).await;
    assert!(!second.is_error, "{}", second.content);
    let events = fx.events();
    let exit = position(&events, a, |e| *e == Event::ExitConfirmed).unwrap();
    let release = position(&events, a, is_release).unwrap();
    let reserve = position(&events, b, is_reserve).unwrap();
    let seek = position(&events, b, |e| *e == Event::Seek).unwrap();
    let spawn = position(&events, b, |e| *e == Event::SpawnStart).unwrap();
    assert!(exit < release && release < reserve, "{events:?}");
    assert!(reserve < seek && seek < spawn, "{events:?}");
    fx.assert_clean(&access, SMALL - 2 * jpeg_data_url_len(24))
        .await;
}

#[tokio::test]
async fn a_caller_dropped_while_reading_leaves_the_next_one_waiting() {
    let fx = fixture(|call| {
        if call == 0 {
            HANG_AFTER_SOI.into()
        } else {
            frames_script(2, 20)
        }
    });
    let access = fx.access(SMALL);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    let read_started = fx.store.hooks.read_started.clone();
    let (a, b) = (fx.next_operation(), fx.next_operation() + 1);
    let first = access.read_frames(&id, &TWO_SECONDS);
    tokio::select! {
        _ = first => unreachable!("the child never finishes"),
        () = read_started.notified() => {}
    }
    let second = access.read_frames(&id, &TWO_SECONDS).await;
    assert!(!second.is_error, "{}", second.content);
    let events = fx.events();
    let exit = position(&events, a, |e| *e == Event::ExitConfirmed).unwrap();
    let release = position(&events, a, is_release).unwrap();
    let reserve = position(&events, b, is_reserve).unwrap();
    let seek = position(&events, b, |e| *e == Event::Seek).unwrap();
    assert!(
        exit < release && release < reserve && reserve < seek,
        "{events:?}"
    );
    assert!(position(&events, a, is_commit).is_none());
}

#[tokio::test]
async fn a_caller_dropped_while_waiting_for_the_lock_never_runs() {
    let fx = fixture(|call| {
        if call == 0 {
            HANG_AFTER_SOI.into()
        } else {
            frames_script(2, 20)
        }
    });
    let access = fx.access(SMALL);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    let read_started = fx.store.hooks.read_started.clone();
    let a = fx.next_operation();
    let mut first = Box::pin(access.read_frames(&id, &TWO_SECONDS));
    tokio::select! {
        _ = &mut first => unreachable!("the child never finishes"),
        () = read_started.notified() => {}
    }
    // The first caller stays, so its task certainly holds the lock. Wait until the
    // second one's task is queued behind it, then let that caller go.
    let b = fx.next_operation();
    let queued = fx.store.hooks.lock_pending.clone();
    let mut abandoned = Box::pin(access.read_frames(&id, &TWO_SECONDS));
    assert!(futures_util::FutureExt::now_or_never(&mut abandoned).is_none());
    queued.notified().await;
    drop(abandoned);
    drop(first);
    let third = access.read_frames(&id, &TWO_SECONDS).await;
    assert!(!third.is_error, "{}", third.content);
    let events = fx.events();
    assert_eq!(
        of(&events, b),
        Vec::new(),
        "the abandoned call ran: {events:?}"
    );
    assert!(position(&events, a, |e| *e == Event::ExitConfirmed).is_some());
    assert_eq!(
        fx.spawns(),
        5,
        "two protocol checks, probe, first decode, third decode"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_launch_whose_cleanup_is_unconfirmed_stops_the_store_before_the_lock_is_released() {
    let fx = fixture(|_| frames_script(1, 10));
    let access = fx.access(SMALL);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    *fx.store.hooks.launch_fault.lock().unwrap() = Some(std::io::Error::other(
        sandbox::owned::LaunchCleanupUnconfirmed,
    ));
    let (a, b) = (fx.next_operation(), fx.next_operation() + 1);
    assert!(
        access
            .read_frames(&id, &request(0.0, 1.0, 1.0))
            .await
            .is_error
    );
    let launched = fx.spawns();
    let second = access.read_frames(&id, &request(0.0, 1.0, 1.0)).await;
    assert!(second.is_error);
    assert!(second.content.contains("start a new run to read videos"));
    let events = fx.events();
    let poisoned = position(&events, a, |e| *e == Event::Poisoned).unwrap();
    let released = position(&events, a, is_release).unwrap();
    assert!(poisoned < released, "{events:?}");
    assert_eq!(of(&events, b), Vec::new(), "no seek, launch or reservation");
    assert_eq!(fx.spawns(), launched);
    assert!(
        access
            .metadata(&id)
            .await
            .content
            .contains("start a new run")
    );
    assert_eq!(access.remaining(), SMALL);
}

#[tokio::test]
async fn a_launch_failure_with_confirmed_cleanup_leaves_the_store_usable() {
    let fx = fixture(|_| frames_script(1, 10));
    let access = fx.access(SMALL);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    *fx.store.hooks.launch_fault.lock().unwrap() = Some(std::io::Error::other("no such program"));
    assert!(
        access
            .read_frames(&id, &request(0.0, 1.0, 1.0))
            .await
            .is_error
    );
    assert_eq!(access.remaining(), SMALL);
    let retry = access.read_frames(&id, &request(0.0, 1.0, 1.0)).await;
    assert!(!retry.is_error, "{}", retry.content);
}

#[tokio::test]
async fn an_unconfirmed_exit_stops_the_store() {
    let fx = fixture(|_| frames_script(1, 10));
    let access = fx.access(SMALL);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    fx.store
        .hooks
        .wait_fault
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (a, b) = (fx.next_operation(), fx.next_operation() + 1);
    assert!(
        access
            .read_frames(&id, &request(0.0, 1.0, 1.0))
            .await
            .is_error
    );
    let launched = fx.spawns();
    assert!(
        access
            .read_frames(&id, &request(0.0, 1.0, 1.0))
            .await
            .is_error
    );
    assert!(
        access
            .metadata(&id)
            .await
            .content
            .contains("start a new run")
    );
    let events = fx.events();
    assert!(position(&events, a, |e| *e == Event::Poisoned).is_some());
    assert_eq!(of(&events, b), Vec::new());
    assert_eq!(fx.spawns(), launched);
    assert_eq!(access.remaining(), SMALL);
}

#[tokio::test]
async fn a_result_that_cannot_be_delivered_is_not_charged() {
    let fx = fixture(|call| {
        if call == 0 {
            frames_script(2, 20)
        } else {
            frames_script(2, 21)
        }
    });
    let access = fx.access(SMALL);
    let id = fx.open(&access, "clip.mp4", b"data").await;
    let (reached, proceed) = gate();
    *fx.store.hooks.before_send.lock().unwrap() = Some((reached.clone(), proceed.clone()));
    let (a, b) = (fx.next_operation(), fx.next_operation() + 1);
    let first = access.read_frames(&id, &TWO_SECONDS);
    tokio::select! {
        _ = first => unreachable!("the result is held back"),
        () = reached.notified() => {}
    }
    let second = while_held(access.read_frames(&id, &TWO_SECONDS), &proceed).await;
    assert!(!second.is_error, "{}", second.content);
    let events = fx.events();
    assert!(events.contains(&(a, Event::Send(false))));
    assert!(position(&events, a, is_commit).is_none());
    let release = position(&events, a, is_release).unwrap();
    let reserve = position(&events, b, is_reserve).unwrap();
    assert!(release < reserve, "{events:?}");
    let committed: u64 = events
        .iter()
        .filter_map(|(_, event)| match event {
            Event::Commit(bytes) => Some(*bytes),
            _ => None,
        })
        .sum();
    assert_eq!(committed, 2 * jpeg_data_url_len(25));
    assert_eq!(access.remaining(), SMALL - committed);
}

// --- R3, R4: no host fallback, no leaked diagnostics -----------------------------

async fn open_refused(
    script: impl Fn(&CommandSpec) -> Option<String> + Send + Sync + 'static,
) -> (Fixture, ToolResult) {
    let fx = fixture_with(script);
    let access = fx.access(SMALL);
    let path = fx.dir.path().join("clip.mp4");
    std::fs::write(&path, b"data").unwrap();
    let result = access.open(File::open(&path).unwrap(), &path).await;
    (fx, result)
}

#[tokio::test]
async fn missing_tools_are_refused_with_a_reason() {
    let (fx, result) = open_refused(|_| Some("exit 127".into())).await;
    assert!(result.is_error);
    assert_eq!(result.content, TOOLS_MISSING);
    assert!(result.video.is_none());
    let wrapped = fx.sandbox.wrapped.lock().unwrap();
    assert_eq!(
        wrapped.len(),
        1,
        "only the protocol check ran, in the sandbox"
    );
}

#[tokio::test]
async fn ffprobe_without_ffmpeg_is_refused_without_registering_anything() {
    let (fx, result) = open_refused(|spec| match spec.program.as_str() {
        "ffprobe" => Some(PROTOCOLS.to_owned()),
        _ => Some("exit 127".into()),
    })
    .await;
    assert!(result.is_error);
    assert_eq!(result.content, TOOLS_MISSING);
    assert!(result.video.is_none());
    let programs: Vec<String> = fx
        .sandbox
        .wrapped
        .lock()
        .unwrap()
        .iter()
        .map(|spec| spec.program.clone())
        .collect();
    assert_eq!(
        programs,
        ["ffprobe", "ffmpeg"],
        "both checked, in the sandbox"
    );
    assert!(
        !fx.work().iter().any(|(_, event)| *event == Event::Seek),
        "the file was never handed to a child"
    );
    assert!(fx.store.inner.lock().await.entries.is_empty());
}

#[tokio::test]
async fn an_ffmpeg_without_the_fd_protocol_is_refused() {
    let (_, result) = open_refused(|spec| match spec.program.as_str() {
        "ffprobe" => Some(PROTOCOLS.to_owned()),
        _ => Some("printf 'Input:\\n  file\\n'".into()),
    })
    .await;
    assert!(result.is_error);
    assert_eq!(result.content, TOOLS_MISSING);
}

#[tokio::test]
async fn a_build_without_the_fd_protocol_is_refused() {
    let (_, result) = open_refused(|_| Some("printf 'Input:\\n  file\\n  http\\n'".into())).await;
    assert!(result.is_error);
    assert_eq!(result.content, TOOLS_MISSING);
}

#[tokio::test]
async fn a_sandbox_that_cannot_wrap_never_falls_back_to_the_host() {
    let (fx, result) = open_refused(|_| None).await;
    assert!(result.is_error);
    assert_eq!(result.content, UNAVAILABLE);
    assert!(fx.work().is_empty(), "nothing was launched");
}

#[tokio::test]
async fn failure_text_never_carries_stderr_or_the_environment() {
    let script = standard(|_| String::new());
    let (_, result) = open_refused(move |spec| {
        if spec.program == "ffprobe" && spec.args.iter().any(|arg| arg == "-show_entries") {
            Some("echo SECRET-PROBE-DIAGNOSTIC $HOME $USER 1>&2; exit 1".into())
        } else {
            script(spec)
        }
    })
    .await;
    assert!(result.is_error);
    assert!(!result.content.contains("SECRET-PROBE-DIAGNOSTIC"));
    for variable in ["HOME", "USER"] {
        let value = std::env::var(variable).unwrap_or_default();
        assert!(
            value.len() < 2 || !result.content.contains(&value),
            "{variable}"
        );
    }
}

#[tokio::test]
async fn a_file_that_is_not_the_named_container_is_not_registered() {
    let concat = MOV_PROBE.replace("mov,mp4,m4a,3gp,3g2,mj2", "concat");
    let (_, result) = open_refused(move |spec| {
        let listing = spec.args.iter().any(|arg| arg == "-protocols");
        Some(if listing {
            PROTOCOLS.to_owned()
        } else {
            format!("printf '%s' '{concat}'")
        })
    })
    .await;
    assert!(result.is_error);
    assert!(result.video.is_none());
}

#[tokio::test]
async fn metadata_and_the_summary_describe_the_opened_video() {
    let fx = fixture(|_| frames_script(1, 10));
    let access = fx.access(SMALL);
    let path = fx.dir.path().join("clip.mp4");
    std::fs::write(&path, b"data").unwrap();
    let opened = access.open(File::open(&path).unwrap(), &path).await;
    assert_eq!(
        opened.content,
        format!(
            "Video {} (video/mp4, 20.0 s, 640x480). Audio is not provided.",
            path.display()
        )
    );
    let video = opened.video.unwrap();
    assert_eq!(video.media_type, "video/mp4");
    assert_eq!(video.path.as_deref(), Some(path.as_path()));
    let metadata = access.metadata(&video.video_id).await;
    let json: serde_json::Value = serde_json::from_str(&metadata.content).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "duration_seconds": 20.0, "width": 640, "height": 480,
            "source_fps": 30.0, "has_audio": false,
        })
    );
    let frames = access
        .read_frames(&video.video_id, &request(1.0, 3.0, 1.0))
        .await;
    let listed: serde_json::Value = serde_json::from_str(&frames.content).unwrap();
    assert_eq!(
        listed,
        serde_json::json!({"frames": [{"timestamp_seconds": 1.0}]})
    );
    assert_eq!(frames.images.len(), 1, "the script emitted one frame");
    assert_eq!(frames.images[0].media_type, "image/jpeg");
}

// --- R2: who may use it ------------------------------------------------------

#[test]
fn only_a_plain_read_is_given_the_video_access() {
    use crate::executor::{ToolExecutionContext, video_for_call};
    let fx = fixture(|_| String::new());
    let context = |parent: Option<&str>| ToolExecutionContext {
        video: Some(fx.access(SMALL)),
        parent_call_id: parent.map(str::to_owned),
        ..Default::default()
    };
    assert!(video_for_call(&context(None), "read").is_some());
    for tool in ["grep", "shell", "write", "edit", "run_js", "web_fetch"] {
        assert!(video_for_call(&context(None), tool).is_none(), "{tool}");
    }
    assert!(video_for_call(&context(Some("call-parent")), "read").is_none());
    assert!(video_for_call(&ToolExecutionContext::default(), "read").is_none());
}
