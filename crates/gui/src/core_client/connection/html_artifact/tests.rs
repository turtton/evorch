use super::{super::tests::connect_with_limits, *};
use workbench_client::fake::FakeServer;
use workbench_protocol::{
    envelope::{ReplyPayload, ReplyResult, RequestBody, RequestEnvelope},
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    handshake::WireLimits,
    ids::{ProjectId, ThreadId},
    namespaces::artifacts::ArtifactMetadata,
    wire::Nonce,
};

const SCOPE: HtmlReadScope = HtmlReadScope {
    connection: 1,
    selection: 1,
    tab: 1,
    kind: HtmlReadKind::PaneOpen,
};

fn reference(text: &str) -> ArtifactRef {
    ArtifactRef {
        project: ProjectId::new("project").unwrap(),
        thread: ThreadId::new("A").unwrap(),
        artifact_id: format!("artifact-{:032x}", 1),
        digest: format!("{:x}", Sha256::digest(text.as_bytes())),
    }
}

fn metadata(artifact: &ArtifactRef, len: u64) -> ArtifactsReply {
    ArtifactsReply::Metadata(ArtifactMetadata {
        reference: artifact.clone(),
        title: "HTML".into(),
        media_type: "text/html".into(),
        byte_len: len,
    })
}

fn chunk(artifact: &ArtifactRef, offset: u64, text: &str, eof: bool) -> ArtifactsReply {
    ArtifactsReply::Content {
        artifact: artifact.clone(),
        offset,
        text: text.into(),
        eof,
    }
}

fn answer(core: &FakeServer, request: RequestEnvelope, reply: ArtifactsReply) {
    core.reply(
        &request.request_id,
        ReplyResult::Success(ReplyPayload::Query(QueryReply::Artifacts(reply))),
    );
}

async fn start(
    artifact: &ArtifactRef,
    max_body_chunk_bytes: u32,
) -> (HtmlArtifactReader, WorkbenchClient, FakeServer) {
    let (client, core) = connect_with_limits(
        7,
        WireLimits {
            max_body_chunk_bytes,
            ..WireLimits::default()
        },
    )
    .await;
    let mut reader = HtmlArtifactReader::default();
    let _ = reader.start(&client, SCOPE, artifact.clone());
    (reader, client, core)
}

/// Drive just as far as a request, without allowing the transfer to complete.
/// Losing `select!` here must not drop/restart the transfer.
async fn request(
    reader: &mut HtmlArtifactReader,
    core: &mut FakeServer,
    query: ArtifactsQuery,
) -> RequestEnvelope {
    let request = tokio::select! {
        _ = reader.next() => panic!("completed before sending {query:?}"),
        request = core.recv_request() => request.unwrap(),
    };
    assert_eq!(request.body, RequestBody::Query(Query::Artifacts(query)));
    request
}

fn get(artifact: &ArtifactRef) -> ArtifactsQuery {
    ArtifactsQuery::Get {
        artifact: artifact.clone(),
    }
}

fn content(artifact: &ArtifactRef, offset: u64, max_bytes: u32) -> ArtifactsQuery {
    ArtifactsQuery::ReadContent {
        artifact: artifact.clone(),
        offset,
        max_bytes,
    }
}

async fn full_read(text: &str, advertised: u32, expected_cap: u32) {
    let artifact = reference(text);
    let (mut reader, _client, mut core) = start(&artifact, advertised).await;
    let get = request(&mut reader, &mut core, get(&artifact)).await;
    answer(&core, get, metadata(&artifact, text.len() as u64));
    let mut offset = 0;
    loop {
        let read = request(
            &mut reader,
            &mut core,
            content(&artifact, offset as u64, expected_cap),
        )
        .await;
        let end = text.floor_char_boundary((offset + expected_cap as usize).min(text.len()));
        answer(
            &core,
            read,
            chunk(
                &artifact,
                offset as u64,
                &text[offset..end],
                end == text.len(),
            ),
        );
        if end == text.len() {
            break;
        }
        assert!(end > offset, "the fixture must fit one character per chunk");
        offset = end;
    }
    let result = reader.next().await.into_current(Some(SCOPE)).unwrap();
    assert_eq!(result, (artifact, text.as_bytes().to_vec()));
}

#[tokio::test]
async fn reads_the_entire_html_at_the_limit_with_inline_images_and_a_split_character() {
    let mut text = "<!--".to_owned();
    text.push_str(&" ".repeat(32 * 1024 - 1 - text.len()));
    text.push_str("🦀-->");
    const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aP1sAAAAASUVORK5CYII=";
    text.push_str(&format!(
        "<img src=\"{PNG}\"><style>body{{background:url({PNG})}}</style><!--"
    ));
    let tail = "--><button>past the source-view cap</button>";
    text.push_str(&" ".repeat(8 * 1024 * 1024 - text.len() - tail.len()));
    text.push_str(tail);
    full_read(&text, 64 * 1024, 32 * 1024).await;
}

#[tokio::test]
async fn honors_the_negotiated_chunk_limit_and_verifies_empty_content() {
    full_read("xx🦀é日", 5, 5).await;
    full_read("", 5, 5).await;
}

#[tokio::test]
async fn bad_metadata_never_reaches_the_content_request() {
    let artifact = reference("");
    let ArtifactsReply::Metadata(good) = metadata(&artifact, 0) else {
        unreachable!();
    };
    for (meta, expected) in [
        (
            ArtifactMetadata {
                reference: ArtifactRef {
                    thread: ThreadId::new("B").unwrap(),
                    ..artifact.clone()
                },
                ..good.clone()
            },
            HtmlReadError::Reference,
        ),
        (
            ArtifactMetadata {
                media_type: "text/plain".into(),
                ..good.clone()
            },
            HtmlReadError::MediaType,
        ),
        (
            ArtifactMetadata {
                byte_len: 8 * 1024 * 1024 + 1,
                ..good
            },
            HtmlReadError::TooLarge(8 * 1024 * 1024 + 1),
        ),
    ] {
        let (mut reader, _client, mut core) = start(&artifact, 5).await;
        let get = request(&mut reader, &mut core, get(&artifact)).await;
        answer(&core, get, ArtifactsReply::Metadata(meta));
        let error = reader.next().await.into_current(Some(SCOPE)).unwrap_err();
        assert_eq!(error, expected);
    }
}

#[tokio::test]
async fn rejects_reference_offset_length_eof_and_digest_mismatches() {
    let artifact = reference("abcdef");
    // Fail after a valid first piece, not just at offset zero.
    for (reply, expected) in [
        (
            chunk(&reference("other"), 2, "cdef", true),
            HtmlReadError::Reference,
        ),
        (chunk(&artifact, 3, "cdef", true), HtmlReadError::Offset),
        (chunk(&artifact, 2, "", false), HtmlReadError::ChunkLength),
        (
            chunk(&artifact, 2, "cdefg", true),
            HtmlReadError::ChunkLength,
        ),
        (chunk(&artifact, 2, "cde", true), HtmlReadError::Eof),
        (chunk(&artifact, 2, "cdef", false), HtmlReadError::Eof),
        (chunk(&artifact, 2, "CDEF", true), HtmlReadError::Digest),
        (
            metadata(&artifact, 6),
            HtmlReadError::UnexpectedReply("content"),
        ),
    ] {
        let (mut reader, _client, mut core) = start(&artifact, 5).await;
        let get = request(&mut reader, &mut core, get(&artifact)).await;
        answer(&core, get, metadata(&artifact, 6));
        let first = request(&mut reader, &mut core, content(&artifact, 0, 5)).await;
        answer(&core, first, chunk(&artifact, 0, "ab", false));
        let second = request(&mut reader, &mut core, content(&artifact, 2, 5)).await;
        answer(&core, second, reply);
        let error = reader.next().await.into_current(Some(SCOPE)).unwrap_err();
        assert_eq!(error, expected);
    }
}

#[tokio::test]
async fn preserves_core_refusal_and_discards_partial_bytes_on_disconnect() {
    let artifact = reference("abcdef");
    let (mut reader, client, mut core) = start(&artifact, 5).await;
    let first = request(&mut reader, &mut core, get(&artifact)).await;
    core.reply(
        &first.request_id,
        ReplyResult::Error(WorkbenchError::new(
            ErrorCode::PermissionDenied,
            "denied",
            RetryAdvice::Never,
        )),
    );
    assert!(matches!(
        reader.next().await.into_current(Some(SCOPE)),
        Err(HtmlReadError::Client(ClientError::Server(error)))
            if error.code == ErrorCode::PermissionDenied
    ));

    let _ = reader.start(&client, SCOPE, artifact.clone());
    let first = request(&mut reader, &mut core, get(&artifact)).await;
    answer(&core, first, metadata(&artifact, 6));
    let first = request(&mut reader, &mut core, content(&artifact, 0, 5)).await;
    answer(&core, first, chunk(&artifact, 0, "abcde", false));
    let _unanswered = request(&mut reader, &mut core, content(&artifact, 5, 5)).await;
    core.close();
    assert!(matches!(
        reader.next().await.into_current(Some(SCOPE)),
        Err(HtmlReadError::Client(ClientError::Transport(_)))
    ));
}

#[tokio::test]
async fn a_late_reply_and_cancel_from_the_first_a_do_not_affect_the_new_a() {
    let artifact = reference("same A");
    let (mut reader, client, mut core) = start(&artifact, 32).await;
    let old = request(&mut reader, &mut core, get(&artifact)).await;
    answer(&core, old, metadata(&artifact, 6));
    let old = request(&mut reader, &mut core, content(&artifact, 0, 32)).await;
    answer(&core, old, chunk(&artifact, 0, "same ", false));
    let late = request(&mut reader, &mut core, content(&artifact, 5, 32)).await;

    // A → B → A, with the first A's final chunk still in flight.
    let middle = HtmlReadScope {
        selection: 2,
        tab: 2,
        ..SCOPE
    };
    reader.cancel(SCOPE);
    let mut artifact_b = reference("B");
    artifact_b.thread = ThreadId::new("B").unwrap();
    let _ = reader.start(&client, middle, artifact_b.clone());
    let late_b = request(&mut reader, &mut core, get(&artifact_b)).await;
    let fresh = HtmlReadScope {
        selection: 3,
        tab: 3,
        ..SCOPE
    };
    let _ = reader.start(&client, fresh, artifact.clone());
    reader.cancel(SCOPE);
    let current = request(&mut reader, &mut core, get(&artifact)).await;
    assert_ne!(current.request_id, late.request_id);
    answer(&core, late, chunk(&artifact, 5, "A", true));
    answer(&core, late_b, metadata(&artifact_b, 1));
    answer(&core, current, metadata(&artifact, 6));
    let current = request(&mut reader, &mut core, content(&artifact, 0, 32)).await;
    answer(&core, current, chunk(&artifact, 0, "same A", true));
    assert_eq!(
        reader.next().await.into_current(Some(fresh)).unwrap(),
        (artifact, b"same A".to_vec())
    );
}

#[tokio::test]
async fn cancellation_without_replacement_drops_a_partially_received_read() {
    let artifact = reference("abcdef");
    let (mut reader, client, mut core) = start(&artifact, 5).await;
    let get = request(&mut reader, &mut core, get(&artifact)).await;
    answer(&core, get, metadata(&artifact, 6));
    let first = request(&mut reader, &mut core, content(&artifact, 0, 5)).await;
    answer(&core, first, chunk(&artifact, 0, "abcde", false));
    let late = request(&mut reader, &mut core, content(&artifact, 5, 5)).await;
    reader.cancel(SCOPE);
    answer(&core, late, chunk(&artifact, 5, "f", true));

    // The pong is ordered behind the late reply, so it has already been read
    // when we check that there is no completion to deliver.
    let nonce = Nonce(42);
    let (pong, ()) = tokio::join!(client.ping(nonce), async {
        let ping = core.recv_request().await.unwrap();
        core.reply(
            &ping.request_id,
            ReplyResult::Success(ReplyPayload::Pong { nonce }),
        );
    });
    pong.unwrap();
    let mut next = std::pin::pin!(reader.next());
    future::poll_fn(|cx| {
        assert!(next.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
}

#[tokio::test]
async fn a_verified_completion_still_needs_the_live_connection_selection_and_open() {
    let artifact = reference("A");
    let (mut reader, client, mut core) = start(&artifact, 5).await;
    for live_scope in [
        Some(HtmlReadScope {
            connection: 2,
            ..SCOPE
        }),
        Some(HtmlReadScope {
            selection: 3,
            ..SCOPE
        }),
        Some(HtmlReadScope { tab: 2, ..SCOPE }),
        None,
        Some(SCOPE),
    ] {
        let _ = reader.start(&client, SCOPE, artifact.clone());
        let get = request(&mut reader, &mut core, get(&artifact)).await;
        answer(&core, get, metadata(&artifact, 1));
        let body = request(&mut reader, &mut core, content(&artifact, 0, 5)).await;
        answer(&core, body, chunk(&artifact, 0, "A", true));
        let completed = reader.next().await;
        if live_scope == Some(SCOPE) {
            core.close();
            client.closed().await;
            assert!(matches!(
                completed.into_current(live_scope),
                Err(HtmlReadError::Client(ClientError::Transport(_)))
            ));
        } else {
            assert!(matches!(
                completed.into_current(live_scope),
                Err(HtmlReadError::Cancelled)
            ));
        }
    }
}

const SNAPSHOT: HtmlReadScope = HtmlReadScope {
    connection: 1,
    selection: 1,
    tab: 9,
    kind: HtmlReadKind::CardSnapshot,
};

fn reference_in(text: &str, thread: &str) -> ArtifactRef {
    let mut artifact = reference(text);
    artifact.thread = ThreadId::new(thread).unwrap();
    artifact
}

// Given: an explicit Open is mid-transfer on the one reader
// When: a card snapshot asks to start
// Then: it is refused as busy, sends no `Get`, and the Open completes unharmed
#[tokio::test]
async fn a_snapshot_never_starts_over_a_transfer_in_progress() {
    let open = reference("open");
    let card = reference_in("card", "B");
    let (mut reader, client, mut core) = start(&open, 32).await;
    let get_open = request(&mut reader, &mut core, get(&open)).await;
    answer(&core, get_open, metadata(&open, 4));

    assert_eq!(
        reader.try_start_snapshot(&client, SNAPSHOT, card.clone()),
        SnapshotStart::Busy
    );

    // Every request that follows is the Open's: a `Get` of the card would fail this match.
    let body = request(&mut reader, &mut core, content(&open, 0, 32)).await;
    answer(&core, body, chunk(&open, 0, "open", true));
    assert_eq!(
        reader.next().await.into_current(Some(SCOPE)).unwrap(),
        (open, b"open".to_vec())
    );
    // The slot is free again: the snapshot starts, and only now sends its `Get`.
    assert_eq!(
        reader.try_start_snapshot(&client, SNAPSHOT, card.clone()),
        SnapshotStart::Started
    );
    let get_card = request(&mut reader, &mut core, get(&card)).await;
    answer(&core, get_card, metadata(&card, 4));
    let body = request(&mut reader, &mut core, content(&card, 0, 32)).await;
    answer(&core, body, chunk(&card, 0, "card", true));
    assert_eq!(
        reader.next().await.into_current(Some(SNAPSHOT)).unwrap(),
        (card, b"card".to_vec())
    );
}

// Given: a snapshot waits for the reply to its chunk request
// When: an explicit Open starts, then the old snapshot's reply and cancel arrive late
// Then: the Open's `Get` is sent without waiting for the old reply, the displaced snapshot is
//       named, the late reply and the old cancel leave the Open alone, and once it completes
//       a new snapshot request can start
#[tokio::test]
async fn an_open_takes_the_slot_from_a_waiting_snapshot_and_a_late_cancel_cannot_undo_it() {
    let card = reference_in("card", "B");
    let open = reference("open");
    let (mut reader, client, mut core) = start(&card, 32).await;
    // `start` used the pane scope; replace it by a snapshot in the same slot.
    reader.cancel(SCOPE);
    assert_eq!(
        reader.try_start_snapshot(&client, SNAPSHOT, card.clone()),
        SnapshotStart::Started
    );
    let get_card = request(&mut reader, &mut core, get(&card)).await;
    answer(&core, get_card, metadata(&card, 4));
    let waiting = request(&mut reader, &mut core, content(&card, 0, 32)).await;

    let displaced = reader.start(&client, SCOPE, open.clone());
    assert_eq!(displaced, Some(SNAPSHOT));
    let get_open = request(&mut reader, &mut core, get(&open)).await;
    answer(&core, waiting, chunk(&card, 0, "card", true));
    reader.cancel(SNAPSHOT);
    answer(&core, get_open, metadata(&open, 4));
    let body = request(&mut reader, &mut core, content(&open, 0, 32)).await;
    answer(&core, body, chunk(&open, 0, "open", true));
    let completed = reader.next().await;
    assert_eq!(completed.scope(), SCOPE);
    assert_eq!(
        completed.into_current(Some(SCOPE)).unwrap(),
        (open, b"open".to_vec())
    );
    assert_eq!(
        reader.try_start_snapshot(
            &client,
            HtmlReadScope {
                tab: 10,
                ..SNAPSHOT
            },
            card.clone()
        ),
        SnapshotStart::Started
    );
    let _ = request(&mut reader, &mut core, get(&card)).await;
}

// Given: a snapshot read finished and was dequeued
// When: its scope is no longer the live one
// Then: it is delivered as cancelled, never as a page
#[tokio::test]
async fn a_finished_snapshot_of_a_replaced_request_is_not_delivered() {
    let card = reference_in("card", "B");
    let (mut reader, client, mut core) = start(&card, 32).await;
    reader.cancel(SCOPE);
    let _ = reader.try_start_snapshot(&client, SNAPSHOT, card.clone());
    let get_card = request(&mut reader, &mut core, get(&card)).await;
    answer(&core, get_card, metadata(&card, 4));
    let body = request(&mut reader, &mut core, content(&card, 0, 32)).await;
    answer(&core, body, chunk(&card, 0, "card", true));
    let completed = reader.next().await;
    assert!(matches!(
        completed.into_current(Some(HtmlReadScope {
            tab: 10,
            ..SNAPSHOT
        })),
        Err(HtmlReadError::Cancelled)
    ));
}
