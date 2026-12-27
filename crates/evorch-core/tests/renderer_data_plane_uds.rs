//! The renderer data plane (plan §8, F3) over the core's real Unix socket and
//! the real helper protocol: raw frames, a Capture PNG and the original bytes
//! of an image artifact travel on their own connections, and only the control
//! command of the owning client can bind one. Two clients, A and B, connect
//! through the production `unix::connection`; every wait is an event.
#![cfg(all(target_os = "linux", feature = "renderer-test-helper"))]

use std::sync::Arc;

use evorch_core::{backend::HostBackend, unix};
use runtime::artifacts::{CaptureRequest, store_with_refs};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use workbench_client::{
    FrameSource, Transport, TransportError, UnixSink, UnixSource, UnixTransport,
    renderer::DataClientError,
};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::{
    commands::Command,
    envelope::{ReplyEnvelope, ReplyPayload, ReplyResult, ServerFrame},
    errors::{ErrorCode, RetryAdvice},
    ids::{ProjectId, ThreadId},
    namespaces::{
        artifacts::{ArtifactRef, ArtifactsCommand},
        browser::data::{self, BlobSource, MediaType},
        browser::*,
    },
    queries::QueryReply,
};
use workspace_state::{
    ProjectId as StateProject, SidebarDocument, SidebarStore, ThreadId as StateThread, ThreadRecord,
};

/// What the helper's `capture` returns.
const FAKE_PIXELS: &[u8] = b"\x89PNG\r\n\x1a\nFAKE-PIXELS";
/// A real 1x1 PNG, stored as an image artifact.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

struct Idle;
#[async_trait::async_trait]
impl runtime::AgentModel for Idle {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        unreachable!("no turn runs in this fixture")
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "renderer-data-plane-uds".into()
    }
}
struct Direct;
impl runtime::SandboxFactory for Direct {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

#[path = "renderer_support/cancelled_data.rs"]
mod cancelled_data;
#[path = "renderer_support/data_peer.rs"]
mod data_peer;
use data_peer::{Peer, refusal};

#[test]
fn frames_captures_and_images_travel_on_data_connections_that_only_their_owner_can_bind() {
    // SAFETY: single-threaded at this point; this binary holds one test.
    unsafe {
        std::env::set_var(
            "EVORCH_RENDERER_EXEC",
            std::env::var_os("CARGO_BIN_EXE_evorch-renderer-test-helper").unwrap(),
        )
    };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            run(Scenario::Transfers).await;
            // The terminal record signals revocation, not permit release: a
            // blocking frame read may still own the lease. After shutdown,
            // use a fresh core with its own eight permits for the limit checks.
            run(Scenario::FrameLimits).await;
        });
}

async fn resize(a: &mut Peer, tab: &RendererTab, width: u32, height: u32) {
    let op = a
        .browser(BrowserCommand::ResizeRendererTab {
            tab: tab.reference.clone(),
            viewport: RendererViewport { width, height },
        })
        .await
        .unwrap();
    a.output(&op).await;
}

/// Each input takes the same command and operation-result path as the GUI.
async fn mouse_input(a: &mut Peer, tab: &RendererTab, i: usize, params: serde_json::Value) {
    let kind = params["type"].as_str().unwrap().to_owned();
    let op = a
        .browser(BrowserCommand::RendererCdp {
            tab: tab.reference.clone(),
            method: "Input.dispatchMouseEvent".into(),
            params,
        })
        .await
        .unwrap_or_else(|error| panic!("round {i}, {kind}: {error:?}"));
    assert!(matches!(a.output(&op).await, RendererOutput::Cdp { .. }));
}

fn wheel() -> serde_json::Value {
    serde_json::json!({
        "type": "mouseWheel", "x": 1, "y": 1, "deltaX": 0, "deltaY": 32,
        "modifiers": 0,
    })
}

async fn scroll_repeatedly(a: &mut Peer, tab: &RendererTab) {
    // Exceed the table with wheel events alone. Only one operation is outstanding
    // at a time: mouse_input waits for its terminal result before scrolling again.
    for i in 0..=MAX_RENDERER_OPERATIONS {
        mouse_input(a, tab, i + 1, wheel()).await;
    }
}

async fn scroll_and_click(a: &mut Peer, tab: &RendererTab) {
    // More operations than the whole table can hold. Only one input is
    // outstanding at a time; Peer waits for the terminal result on events.
    for i in 0..MAX_RENDERER_OPERATIONS.div_ceil(3) {
        for params in [
            wheel(),
            serde_json::json!({
                "type": "mousePressed", "x": 1, "y": 1, "button": "left",
                "buttons": 1, "clickCount": 1, "modifiers": 0, "pointerType": "mouse",
            }),
            serde_json::json!({
                "type": "mouseReleased", "x": 1, "y": 1, "button": "left",
                "buttons": 0, "clickCount": 1, "modifiers": 0, "pointerType": "mouse",
            }),
        ] {
            mouse_input(a, tab, i + 1, params).await;
        }
    }
}

type DropReply = Arc<std::sync::Mutex<Option<(RendererId, tokio::sync::oneshot::Sender<()>)>>>;
struct DropOperationReply(UnixTransport, DropReply);
struct DropOperationSource(UnixSource, DropReply);

impl Transport for DropOperationReply {
    type Sink = UnixSink;
    type Source = DropOperationSource;

    fn split(self) -> (Self::Sink, Self::Source) {
        let (sink, source) = self.0.split();
        (sink, DropOperationSource(source, self.1))
    }
}

impl FrameSource for DropOperationSource {
    async fn recv_frame(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        while let Some(frame) = self.0.recv_frame().await? {
            let mut drop_reply = self.1.lock().unwrap();
            if let Some((target, _)) = &*drop_reply
                && let Ok(ServerFrame::Reply(ReplyEnvelope {
                    result:
                        ReplyResult::Success(ReplyPayload::Query(QueryReply::Browser(
                            BrowserReply::Operation(operation),
                        ))),
                    ..
                })) = serde_json::from_slice::<ServerFrame>(&frame)
                && &operation.operation_id == target
                && !matches!(operation.state, RendererOperationState::Running)
            {
                drop_reply.take().unwrap().1.send(()).unwrap();
            } else {
                return Ok(Some(frame));
            }
        }
        Ok(None)
    }

    fn set_max_frame_bytes(&mut self, max_frame_bytes: u32) {
        self.0.set_max_frame_bytes(max_frame_bytes);
    }
}

async fn lost_operation_reply_survives_other_clients(
    a: &mut Peer,
    tab: &RendererTab,
    drop_reply: &DropReply,
    b: &mut Peer,
    page: &ArtifactRef,
) {
    let session = b.session().await;
    let other_tab = b.open(page, &session).await;
    let id = a
        .browser(BrowserCommand::TakeRendererNotices {
            tab: tab.reference.clone(),
        })
        .await
        .unwrap();
    let (sent, received) = tokio::sync::oneshot::channel();
    *drop_reply.lock().unwrap() = Some((id.clone(), sent));
    tokio::select! {
        result = a.output(&id) => panic!("the terminal reply should have been dropped: {result:?}"),
        dropped = received => dropped.expect("the core produced the terminal reply"),
    }

    // A's query was cancelled without seeing the result, and B needs more
    // than a full table of operation slots before A retries the query.
    scroll_and_click(b, &other_tab).await;
    assert!(matches!(
        a.operation(&id).await,
        RendererOperationState::Completed {
            output: RendererOutput::Notices { .. }
        }
    ));
    let close = b
        .browser(BrowserCommand::CloseRendererSession { session })
        .await
        .unwrap();
    b.output(&close).await;
}

async fn subscribe_to(a: &Peer, tab: &RendererTab) -> Result<RendererId, ErrorCode> {
    a.browser(BrowserCommand::SubscribeRendererFrames {
        tab: tab.reference.clone(),
    })
    .await
}

/// One record of a data connection that carries no body.
async fn record(stream: &mut tokio::net::UnixStream) -> (data::Kind, Vec<u8>) {
    let mut prefix = [0u8; data::PREFIX_LEN];
    stream.read_exact(&mut prefix).await.unwrap();
    let prefix = data::Prefix::parse(&prefix).unwrap();
    assert_eq!(prefix.body_len, 0);
    let mut meta = vec![0u8; prefix.meta_len];
    stream.read_exact(&mut meta).await.unwrap();
    (prefix.kind, meta)
}

/// An image transfer belongs to the control connection that asked for it, and
/// ends with it.
///
/// The data connection is read raw and never acknowledges, so the core can
/// neither finish the transfer nor wait for anything but its owner: however
/// large the socket buffers are, the connection ends only because the owner
/// left. Reading to the end of the stream is the event that is awaited. What
/// arrives is whole records only (the BlobStart already read, chunks in
/// order, perhaps the End), then the `Error(Closed)` record, then the end of
/// the stream. Ending by the no-progress window instead would lack that record.
async fn image_transfer_ends_with_its_control_connection(
    socket: &std::path::Path,
    image: &ArtifactRef,
    image_len: u64,
) {
    let owner = Peer::connect(socket, "client-c").await;
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    stream.write_all(&data::encode_hello()).await.unwrap();
    let (kind, meta) = record(&mut stream).await;
    assert_eq!(kind, data::Kind::Channel);
    let offer = data::ChannelOffer::decode(&meta).unwrap();
    owner
        .client
        .command(Command::Artifacts(ArtifactsCommand::BindArtifactContent {
            channel_id: offer.channel,
            artifact: image.clone(),
        }))
        .await
        .unwrap();
    let (kind, meta) = record(&mut stream).await;
    assert_eq!(kind, data::Kind::BlobStart);
    assert_eq!(
        data::BlobStart::decode(&meta).unwrap().total_bytes,
        image_len
    );

    drop(owner);
    let mut offset = 0u64;
    loop {
        let mut prefix = [0u8; data::PREFIX_LEN];
        stream.read_exact(&mut prefix).await.unwrap();
        let prefix = data::Prefix::parse(&prefix).unwrap();
        let mut meta = vec![0u8; prefix.meta_len];
        stream.read_exact(&mut meta).await.unwrap();
        let mut body = vec![0u8; prefix.body_len];
        stream.read_exact(&mut body).await.unwrap();
        match prefix.kind {
            data::Kind::Chunk => {
                assert_eq!(data::ChunkMeta::decode(&meta).unwrap().offset, offset);
                offset += body.len() as u64;
            }
            data::Kind::End => assert_eq!(offset, image_len),
            data::Kind::Error => {
                assert_eq!(
                    data::ErrorMeta::decode(&meta).unwrap().code,
                    data::ErrorCode::Closed
                );
                break;
            }
            other => panic!("unexpected record {other:?}"),
        }
    }
    assert_eq!(
        stream.read(&mut [0u8; 1]).await.unwrap(),
        0,
        "the Error record is the last"
    );
}

enum Scenario {
    Transfers,
    FrameLimits,
}

async fn run(scenario: Scenario) {
    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    let project_root = root.join("one");
    let other_root = root.join("two");
    let store = SidebarStore::new(root.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    for (project, path, thread) in [("p1", &project_root, "t1"), ("p2", &other_root, "t2")] {
        std::fs::create_dir_all(path).unwrap();
        document
            .sidebar
            .add_project(StateProject::new(project), project, path)
            .unwrap();
        document.sidebar.threads.push(ThreadRecord::new(
            StateThread::new(thread),
            StateProject::new(project),
            thread,
        ));
    }
    document.sidebar.refresh_derived();
    {
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }
    let mut core = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: root.clone(),
            project_root: project_root.clone(),
            ownership_root: dir.sockets().into(),
        },
        TestSeams {
            model: Arc::new(Idle),
            sandbox: Arc::new(Direct),
        },
    )
    .await
    .unwrap();
    let writer = core.composition.storage_writer.clone();
    for (project, path, thread, run) in [
        ("p1", &project_root, "t1", "r1"),
        ("p2", &other_root, "t2", "r2"),
    ] {
        writer
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: thread.into(),
                project_id: Some(project.into()),
                project_root: Some(path.to_string_lossy().into_owned()),
                title: Some(thread.into()),
                root_run_id: Some(run.into()),
                ..Default::default()
            }])
            .unwrap();
    }
    std::fs::write(
        project_root.join("page.html"),
        r#"<main style="height:4000px"><p>one</p></main>"#,
    )
    .unwrap();
    std::fs::write(project_root.join("tiny.png"), TINY_PNG).unwrap();
    let mut large = TINY_PNG.to_vec();
    large.resize(6 * 1024 * 1024, 0);
    std::fs::write(project_root.join("large.png"), &large).unwrap();
    let artifacts = store_with_refs(root.join("artifacts"), writer).unwrap();
    let capture = |file: &str| {
        let record = artifacts
            .capture(
                &project_root,
                None,
                &project_root.join(file),
                CaptureRequest {
                    title: file,
                    caption: None,
                    run_id: "r1".into(),
                    root_run_id: "r1".into(),
                    thread_id: Some("t1".into()),
                },
            )
            .unwrap();
        let reference = ArtifactRef {
            project: ProjectId::new("p1").unwrap(),
            thread: ThreadId::new("t1").unwrap(),
            artifact_id: record.artifact_id.clone(),
            digest: record.sha256.clone(),
        };
        (reference, record)
    };
    let (page, _) = capture("page.html");
    let (image, image_record) = capture("tiny.png");
    let (large_image, _) = capture("large.png");
    assert_eq!(image_record.media_type, "image/png");

    let socket = dir.sockets().join("renderer-data-plane.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let backend = Arc::new(HostBackend::new(core.host.clone(), "data-plane".into()));
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let cancellation_backend = backend.clone();
    let cancellation_shutdown = stopped.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (backend, stopped) = (backend.clone(), stopped.clone());
            tokio::spawn(async move {
                let _ = unix::connection(stream, backend, stopped).await;
            });
        }
    });

    let shutdown = async move {
        let _ = stop.send(true);
        server.abort();
        core.shutdown().await.unwrap();
    };
    if matches!(scenario, Scenario::FrameLimits) {
        let a = Peer::connect(&socket, "client-a").await;
        frame_limits(a, page).await;
        return shutdown.await;
    }

    let drop_reply = DropReply::default();
    let transport = DropOperationReply(
        UnixTransport::connect(&socket).await.unwrap(),
        drop_reply.clone(),
    );
    let mut a = Peer::with_transport(&socket, "client-a", transport).await;
    let mut b = Peer::connect(&socket, "client-b").await;
    let session_a = a.session().await;
    let tab = a.open(&page, &session_a).await;
    cancelled_data::verify(
        dir.sockets(),
        &cancellation_backend,
        &cancellation_shutdown,
        &a.client,
        &large_image,
    )
    .await;

    // Frames: the subscription's owner binds a data connection with the
    // token it was given, and reads raw BGRA frames from it.
    let subscribe = a
        .browser(BrowserCommand::SubscribeRendererFrames {
            tab: tab.reference.clone(),
        })
        .await
        .unwrap();
    let RendererOutput::Subscription {
        subscription,
        token,
        ..
    } = a.output(&subscribe).await
    else {
        panic!("not a subscription")
    };
    // At most eight subscriptions are live at once; the ninth is refused
    // until one is released, and a refusal leaves the others untouched.
    for _ in 1..data::MAX_FRAME_SUBSCRIPTIONS {
        a.browser(BrowserCommand::SubscribeRendererFrames {
            tab: tab.reference.clone(),
        })
        .await
        .unwrap();
    }
    assert_eq!(
        a.browser(BrowserCommand::SubscribeRendererFrames {
            tab: tab.reference.clone(),
        })
        .await
        .unwrap_err(),
        ErrorCode::Busy
    );

    // Another client cannot use what A was given, even knowing the token;
    // a refused binding does not consume it.
    assert_eq!(
        refusal(
            b.channel()
                .await
                .bind_frames(&b.client, subscription.clone(), token.clone())
                .await
        ),
        ErrorCode::PermissionDenied
    );

    let mut frames = a
        .channel()
        .await
        .bind_frames(&a.client, subscription.clone(), token.clone())
        .await
        .unwrap();
    let start = a
        .browser(BrowserCommand::SetRendererStreaming {
            tab: tab.reference.clone(),
            enabled: true,
        })
        .await
        .unwrap();
    assert_eq!(a.output(&start).await, RendererOutput::Done);
    let first = frames.next_frame().await.unwrap().expect("a frame");
    assert_eq!((first.start.width, first.start.height), (4, 2));
    assert_eq!(first.start.stride, 16);
    assert_eq!(first.bgra.len(), 32);
    assert!(
        first.bgra.iter().all(|byte| *byte == first.bgra[0]) && first.bgra[0] != 0,
        "the pixels are the helper's, unchanged"
    );
    // The token is consumed by the first binding.
    assert_eq!(
        refusal(
            a.channel()
                .await
                .bind_frames(&a.client, subscription.clone(), token.clone())
                .await
        ),
        ErrorCode::PermissionDenied
    );
    // A resize makes the helper paint again: a newer frame arrives.
    a.browser(BrowserCommand::ResizeRendererTab {
        tab: tab.reference.clone(),
        viewport: RendererViewport {
            width: 800,
            height: 600,
        },
    })
    .await
    .unwrap();
    let second = frames.next_frame().await.unwrap().expect("a newer frame");
    assert!(second.start.sequence > first.start.sequence);
    assert_ne!(second.bgra, first.bgra);

    scroll_repeatedly(&mut a, &tab).await;
    lost_operation_reply_survives_other_clients(&mut a, &tab, &drop_reply, &mut b, &page).await;

    // Capture: the PNG travels on a data connection of the same client.
    let capture_op = a
        .browser(BrowserCommand::CaptureRendererTab {
            tab: tab.reference.clone(),
        })
        .await
        .unwrap();
    let RendererOutput::Capture {
        capture_id,
        byte_len,
    } = a.output(&capture_op).await
    else {
        panic!("not a capture")
    };
    assert_eq!(byte_len, FAKE_PIXELS.len() as u64);
    assert_eq!(
        refusal(
            b.channel()
                .await
                .bind_capture(&b.client, capture_op.clone(), capture_id.clone())
                .await
        ),
        ErrorCode::PermissionDenied
    );
    let png = a
        .channel()
        .await
        .bind_capture(&a.client, capture_op.clone(), capture_id.clone())
        .await
        .unwrap();
    assert_eq!(png.start().source, BlobSource::Capture);
    assert_eq!(png.start().media_type, MediaType::Png);
    assert_eq!(png.read_to_end(1 << 20).await.unwrap(), FAKE_PIXELS);

    // An image artifact: the original bytes and the stored digest.
    let blob = a
        .channel()
        .await
        .bind_artifact(&a.client, image.clone())
        .await
        .unwrap();
    assert_eq!(blob.start().source, BlobSource::Artifact);
    let digest: String = blob
        .start()
        .digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(digest, image_record.sha256);
    assert_eq!(blob.read_to_end(1 << 20).await.unwrap(), TINY_PNG);
    // An artifact that is not an image has no data-connection form, and a
    // reference naming another thread is verified against the stored one.
    assert_eq!(
        refusal(
            a.channel()
                .await
                .bind_artifact(&a.client, page.clone())
                .await
        ),
        ErrorCode::InvalidRequest
    );
    let mut claimed = image.clone();
    claimed.project = ProjectId::new("p2").unwrap();
    claimed.thread = ThreadId::new("t2").unwrap();
    assert!(
        a.channel()
            .await
            .bind_artifact(&a.client, claimed)
            .await
            .is_err()
    );

    // Closing the tab ends the frame stream: the core says why, then closes.
    let close = a
        .browser(BrowserCommand::CloseRendererTab {
            tab: tab.reference.clone(),
        })
        .await
        .unwrap();
    a.output(&close).await;
    loop {
        match frames.next_frame().await {
            Ok(Some(_)) => continue,
            Ok(None) | Err(DataClientError::Remote(_)) => break,
            Err(other) => panic!("unexpected end of the frames: {other:?}"),
        }
    }

    close_session(&mut a, session_a).await;
    image_transfer_ends_with_its_control_connection(&socket, &large_image, large.len() as u64)
        .await;

    drop((a, b));
    shutdown.await;
}

async fn frame_limits(mut a: Peer, page: ArtifactRef) {
    let session_a = a.session().await;
    // A 4K stream at 30fps has at most four subscriptions of its own; any
    // other size keeps the general limit of eight.
    let tab4k = a.open(&page, &session_a).await;
    let other_tab = a.open(&page, &session_a).await;
    for _ in 0..data::MAX_FOUR_K_FRAME_SUBSCRIPTIONS {
        subscribe_to(&a, &other_tab).await.unwrap();
    }
    // A 4K stream is exclusive: the other tab stops streaming (its subscriptions stay).
    let stopped_streaming = a
        .browser(BrowserCommand::SetRendererStreaming {
            tab: other_tab.reference.clone(),
            enabled: false,
        })
        .await
        .unwrap();
    a.output(&stopped_streaming).await;
    resize(&mut a, &tab4k, 3840, 2160).await;
    let mut held = Vec::new();
    for _ in 0..data::MAX_FOUR_K_FRAME_SUBSCRIPTIONS {
        let op = subscribe_to(&a, &tab4k).await.unwrap();
        held.push(a.output(&op).await);
    }
    let subscribe_cmd = |tab: &RendererTab| BrowserCommand::SubscribeRendererFrames {
        tab: tab.reference.clone(),
    };
    assert_eq!(
        a.refused(subscribe_cmd(&tab4k)).await,
        (ErrorCode::Busy, RetryAdvice::AfterResync)
    );
    // With the core-wide limit also reached by another tab, the 4K tab still
    // hears its own advice, and the other tab the general one.
    assert_eq!(
        a.refused(subscribe_cmd(&other_tab)).await,
        (ErrorCode::Busy, RetryAdvice::Never)
    );
    let close = a
        .browser(BrowserCommand::CloseRendererTab {
            tab: other_tab.reference.clone(),
        })
        .await
        .unwrap();
    a.output(&close).await;
    assert_eq!(subscribe_to(&a, &tab4k).await.unwrap_err(), ErrorCode::Busy);
    // The refusal leaves the four as they were: the first still binds.
    let RendererOutput::Subscription {
        subscription,
        token,
        ..
    } = held[0].clone()
    else {
        panic!("not a subscription")
    };
    // The stream stays open until the end of the test: a subscription whose
    // data connection has ended is released by the service, and the count of
    // eight below must not depend on when that happens.
    let _first_held_stream = a
        .channel()
        .await
        .bind_frames(&a.client, subscription, token)
        .await
        .unwrap();
    // Below 4K the same tab takes eight, and the ninth meets the general limit.
    resize(&mut a, &tab4k, 1920, 1080).await;
    for _ in data::MAX_FOUR_K_FRAME_SUBSCRIPTIONS..data::MAX_FRAME_SUBSCRIPTIONS {
        subscribe_to(&a, &tab4k).await.unwrap();
    }
    assert_eq!(subscribe_to(&a, &tab4k).await.unwrap_err(), ErrorCode::Busy);
    // Growing to 4K keeps all eight; only a new one is refused.
    resize(&mut a, &tab4k, 3840, 2160).await;
    assert_eq!(subscribe_to(&a, &tab4k).await.unwrap_err(), ErrorCode::Busy);
    let RendererOutput::Subscription {
        subscription,
        token,
        ..
    } = held[1].clone()
    else {
        panic!("not a subscription")
    };
    let _second_held_stream = a
        .channel()
        .await
        .bind_frames(&a.client, subscription, token)
        .await
        .unwrap();

    close_session(&mut a, session_a).await;
}

async fn close_session(a: &mut Peer, session: RendererSessionRef) {
    let close = a
        .browser(BrowserCommand::CloseRendererSession { session })
        .await
        .unwrap();
    a.output(&close).await;
}
