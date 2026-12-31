//! One cancellable HTML transfer on the desktop control connection. The actor
//! polls `next` alongside its other work; the reader never takes the UI lock.

use std::{future, pin::Pin};

use sha2::{Digest, Sha256};
use tokio::sync::watch;
use workbench_client::{ClientError, ConnectionState, TransportError, WorkbenchClient};
use workbench_protocol::{
    namespaces::artifacts::{ArtifactRef, ArtifactsQuery, ArtifactsReply, MAX_CONTENT_CHUNK_BYTES},
    queries::{Query, QueryReply},
};

const MAX_HTML_BYTES: u64 = 8 * 1024 * 1024;
type ReadResult = Result<(ArtifactRef, Vec<u8>), HtmlReadError>;
type Transfer = Pin<Box<dyn Future<Output = ReadResult> + Send>>;

#[derive(Debug, thiserror::Error)]
#[cfg_attr(test, derive(PartialEq))]
pub enum HtmlReadError {
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("HTML artifact read cancelled")]
    Cancelled,
    /// The reader was busy with another transfer, so a snapshot was not started.
    #[error("HTML artifact reader busy")]
    Busy,
    /// An explicit Open took the reader from a snapshot before it finished.
    #[error("HTML artifact read replaced by an Open")]
    Replaced,
    #[error("unexpected HTML artifact {0} reply")]
    UnexpectedReply(&'static str),
    #[error("HTML artifact reference mismatch")]
    Reference,
    #[error("artifact is not text/html")]
    MediaType,
    #[error("HTML artifact exceeds 8 MiB ({0} bytes)")]
    TooLarge(u64),
    #[error("HTML artifact chunk offset mismatch")]
    Offset,
    #[error("invalid HTML artifact chunk length")]
    ChunkLength,
    #[error("HTML artifact EOF does not match its declared length")]
    Eof,
    #[error("HTML artifact SHA-256 mismatch")]
    Digest,
}

/// Who a read is for. The two share the one reader slot but not its fate: an explicit Open
/// takes the slot from a card snapshot, never the other way round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HtmlReadKind {
    PaneOpen,
    CardSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HtmlReadScope {
    /// A local connection generation, advanced even for same-core reconnects.
    /// Neither the core instance epoch nor the receipt session ID suffices.
    pub connection: u64,
    pub selection: u64,
    /// An ID unique to this local Open or snapshot request, not a reusable tab position.
    pub tab: u64,
    pub kind: HtmlReadKind,
}

/// What the Browser feature asks of the connection actor's single reader.
#[derive(Debug, Clone)]
pub enum HtmlAction {
    /// An explicit Open: starts at once, replacing a card snapshot (which is told).
    Read(HtmlReadScope, ArtifactRef),
    /// A card snapshot: starts only when the reader is free, else is refused as busy.
    Snapshot(HtmlReadScope, ArtifactRef),
    Cancel(HtmlReadScope),
}

/// How [`HtmlArtifactReader::try_start_snapshot`] decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotStart {
    Started,
    /// Another transfer holds the slot: nothing was replaced and no query was sent.
    Busy,
}

pub struct HtmlReadCompletion {
    scope: HtmlReadScope,
    connection: watch::Receiver<ConnectionState>,
    result: ReadResult,
}

impl HtmlReadCompletion {
    /// The read this completion belongs to.
    pub fn scope(&self) -> HtmlReadScope {
        self.scope
    }

    /// Check at delivery against the live scope, not a copy taken before an
    /// await. A switch or close may race completed I/O. Deliver in the same
    /// state transition as the check, without another await.
    pub fn into_current(self, current: Option<HtmlReadScope>) -> ReadResult {
        if current != Some(self.scope) {
            return Err(HtmlReadError::Cancelled);
        }
        if let ConnectionState::Closed(error) = &*self.connection.borrow() {
            return Err(ClientError::from(error.clone()).into());
        }
        if self.connection.has_changed().is_err() {
            return Err(ClientError::from(TransportError::Disconnected).into());
        }
        self.result
    }
}

/// The connection actor owns one slot. Replacement drops the old transfer,
/// including its partial buffer, before polling the new one.
#[derive(Default)]
pub struct HtmlArtifactReader {
    pending: Option<Pending>,
}

struct Pending {
    scope: HtmlReadScope,
    connection: watch::Receiver<ConnectionState>,
    transfer: Transfer,
}

impl HtmlArtifactReader {
    /// Start a read for a current Open (the owner must reject stale queued Opens). A card
    /// snapshot it displaces is returned, to be told in the same transition that it is
    /// back to not taken: it will never complete.
    #[must_use]
    pub fn start(
        &mut self,
        client: &WorkbenchClient,
        scope: HtmlReadScope,
        artifact: ArtifactRef,
    ) -> Option<HtmlReadScope> {
        let displaced = self
            .pending
            .take()
            .map(|active| active.scope)
            .filter(|old| old.kind == HtmlReadKind::CardSnapshot && *old != scope);
        self.install(client, scope, artifact);
        displaced
    }

    /// Start a card snapshot only into a free slot, in one step with the check: a transfer in
    /// progress (of an Open or another snapshot) is left alone and no `Get` is sent.
    pub fn try_start_snapshot(
        &mut self,
        client: &WorkbenchClient,
        scope: HtmlReadScope,
        artifact: ArtifactRef,
    ) -> SnapshotStart {
        if self.pending.is_some() {
            return SnapshotStart::Busy;
        }
        self.install(client, scope, artifact);
        SnapshotStart::Started
    }

    fn install(&mut self, client: &WorkbenchClient, scope: HtmlReadScope, artifact: ArtifactRef) {
        let client = client.clone();
        self.pending = Some(Pending {
            scope,
            connection: client.watch_connection(),
            transfer: Box::pin(async move { read(&client, artifact).await }),
        });
    }

    /// The scope of the read in the slot, finished or not.
    pub fn held(&self) -> Option<HtmlReadScope> {
        self.pending.as_ref().map(|active| active.scope)
    }

    /// Invalidate a transfer on selection change, tab close or reconnect. A
    /// delayed cancellation for an old Open cannot cancel its replacement.
    /// The owner must also invalidate the live scope for any completion already
    /// dequeued.
    /// An already-sent query may finish in core, but no more chunks are sent
    /// and WorkbenchClient discards the cancelled query's reply.
    pub fn cancel(&mut self, scope: HtmlReadScope) {
        if self
            .pending
            .as_ref()
            .is_some_and(|active| active.scope == scope)
        {
            self.pending = None;
        }
    }

    /// Safe to poll in `select!`: dropping `next` while pending leaves the
    /// transfer in the slot. Only a completion (or explicit cancellation)
    /// removes it. An empty slot waits indefinitely, so it cannot spin.
    pub async fn next(&mut self) -> HtmlReadCompletion {
        let Some(pending) = &mut self.pending else {
            return future::pending().await;
        };
        let result = pending.transfer.as_mut().await;
        let Pending {
            scope, connection, ..
        } = self.pending.take().expect("the completed transfer");
        HtmlReadCompletion {
            scope,
            connection,
            result,
        }
    }
}

async fn read(client: &WorkbenchClient, artifact: ArtifactRef) -> ReadResult {
    let reply = client
        .query(Query::Artifacts(ArtifactsQuery::Get {
            artifact: artifact.clone(),
        }))
        .await?;
    let QueryReply::Artifacts(ArtifactsReply::Metadata(meta)) = reply else {
        return Err(HtmlReadError::UnexpectedReply("metadata"));
    };
    if meta.reference != artifact {
        return Err(HtmlReadError::Reference);
    }
    if meta.media_type != "text/html" {
        return Err(HtmlReadError::MediaType);
    }
    if meta.byte_len > MAX_HTML_BYTES {
        return Err(HtmlReadError::TooLarge(meta.byte_len));
    }

    let mut bytes = Vec::with_capacity(meta.byte_len as usize);
    let mut hash = Sha256::new();
    let max_bytes =
        (MAX_CONTENT_CHUNK_BYTES as u32).min(client.server_hello().limits.max_body_chunk_bytes);
    loop {
        let offset = bytes.len() as u64;
        let reply = client
            .query(Query::Artifacts(ArtifactsQuery::ReadContent {
                artifact: artifact.clone(),
                offset,
                max_bytes,
            }))
            .await?;
        let QueryReply::Artifacts(ArtifactsReply::Content {
            artifact: reference,
            offset: returned_offset,
            text,
            eof,
        }) = reply
        else {
            return Err(HtmlReadError::UnexpectedReply("content"));
        };
        if reference != artifact {
            return Err(HtmlReadError::Reference);
        }
        if returned_offset != offset {
            return Err(HtmlReadError::Offset);
        }
        // UTF-8 chunks may be shorter than requested to avoid splitting a
        // scalar. Offset, digest and length all refer to its original bytes.
        let len = text.len() as u64;
        let end = offset + len;
        if len > u64::from(max_bytes) || end > meta.byte_len || (len == 0 && !eof) {
            return Err(HtmlReadError::ChunkLength);
        }
        if eof != (end == meta.byte_len) {
            return Err(HtmlReadError::Eof);
        }
        hash.update(text.as_bytes());
        bytes.extend_from_slice(text.as_bytes());
        if eof {
            break;
        }
    }
    if format!("{:x}", hash.finalize()) != artifact.digest {
        return Err(HtmlReadError::Digest);
    }
    Ok((artifact, bytes))
}

#[cfg(test)]
mod tests;
