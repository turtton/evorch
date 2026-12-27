//! The handshake of a connection accepted while the core still starts. Nothing
//! here reaches the host: no lock, no `hello()`, no client registration and no
//! request dispatch happen before `Ready`.
use crate::backend::HostBackend;
use crate::startup_gate::{Gate, Phase, code};
use std::io;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::unix::{OwnedReadHalf, OwnedWriteHalf},
    sync::watch,
};
use workbench_protocol::{framing::encode_frame, handshake::*};

/// Hold the connection until the core is ready. `Some` is the number of
/// `Starting` frames sent before going on with the handshake; `None` means the
/// connection is over.
///
/// The hello is checked for what the version and identity decide before the
/// first `Starting`, so an earlier client is never sent one. A renderer data
/// hello is only held: it has no handshake reply.
pub(super) async fn hold_until_ready(
    first: &[u8],
    read: &mut OwnedReadHalf,
    write: &mut OwnedWriteHalf,
    backend: &HostBackend,
    shutdown: &mut watch::Receiver<bool>,
    gate: &mut Gate,
) -> io::Result<Option<u32>> {
    let phase = *gate.phase.borrow_and_update();
    let mut step = match phase {
        Phase::Ready => return Ok(Some(0)),
        Phase::Failed => return Ok(None),
        Phase::Step(step) => step,
    };
    #[cfg(test)]
    gate.probes.held();
    let max = backend.wire_limits().max_frame_bytes;
    let data = workbench_protocol::namespaces::browser::data::is_hello(first);
    let mut sent = 0;
    if !data {
        let client: ClientHello = serde_json::from_slice(first).map_err(super::malformed_hello)?;
        if let Err(rejected) = negotiate(
            &client,
            &ServerOffer {
                core: backend.core_identity(),
                versions: &[ProtocolVersion::CURRENT],
                // What the core will offer is only known when it is ready.
                capabilities: &Capability::ALL,
            },
        ) {
            send(write, &HandshakeReply::Rejected(rejected), max, shutdown).await?;
            return Ok(None);
        }
        if !send(write, &HandshakeReply::Starting(step), max, shutdown).await? {
            return Ok(None);
        }
        sent = 1;
        tracing::info!(
            target: storage::STARTUP_TIMING_LOG_TARGET,
            site = "startup.starting_sent",
            step = code(Phase::Step(step)).as_str(),
            since_serve_ms = gate.clock.since_serve_ms(),
        );
    }
    loop {
        tokio::select! {
            changed = gate.phase.changed() => {
                if changed.is_err() {
                    return Ok(None);
                }
                let phase = *gate.phase.borrow_and_update();
                match phase {
                    Phase::Ready => return Ok(Some(sent)),
                    Phase::Failed => return Ok(None),
                    Phase::Step(next) if !data && next != step => {
                        step = next;
                        if !send(write, &HandshakeReply::Starting(step), max, shutdown).await? {
                            return Ok(None);
                        }
                        sent += 1;
                    }
                    Phase::Step(_) => {}
                }
            }
            _ = shutdown.changed() => return Ok(None),
            // The client sends nothing before the final answer: a byte or the
            // end of the stream closes the connection.
            _ = read.read_u8(), if !data => return Ok(None),
        }
    }
}

/// `false` when the core began to stop instead.
async fn send(
    write: &mut OwnedWriteHalf,
    reply: &HandshakeReply,
    max: u32,
    shutdown: &mut watch::Receiver<bool>,
) -> io::Result<bool> {
    let frame = encode_frame(reply, max).map_err(super::invalid)?;
    tokio::select! {
        written = write.write_all(&frame) => written.map(|()| true),
        _ = shutdown.changed() => Ok(false),
    }
}
