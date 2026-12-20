//! Owned control-drain request. Only the lifecycle owning the listener and all
//! local connection tasks can acknowledge it. A caller's boolean is not proof.
use crate::backend::HostBackend;
use std::{io, sync::Arc};
use tokio::sync::{mpsc, oneshot};
pub(super) struct Request {
    pub restart: Option<(String, u64)>,
    pub deadline: tokio::time::Instant,
    pub reply: oneshot::Sender<io::Result<ControlDrained>>,
}
#[derive(Clone)]
pub struct ControlDrainHandle(pub(super) mpsc::UnboundedSender<Request>);
pub struct ControlDrained {
    pub(super) backend: Arc<HostBackend>,
}
impl ControlDrainHandle {
    pub async fn drain(&self, deadline: tokio::time::Instant) -> io::Result<ControlDrained> {
        self.request(deadline, None).await
    }
    /// Only the owner of the armed transaction, after the durable restarting receipt.
    pub(crate) async fn drain_for_restart(
        &self,
        deadline: tokio::time::Instant,
        identity: &str,
        epoch: u64,
    ) -> io::Result<ControlDrained> {
        self.request(deadline, Some((identity.to_owned(), epoch)))
            .await
    }
    async fn request(
        &self,
        deadline: tokio::time::Instant,
        restart: Option<(String, u64)>,
    ) -> io::Result<ControlDrained> {
        let (send, reply) = oneshot::channel();
        self.0
            .send(Request {
                deadline,
                restart,
                reply: send,
            })
            .map_err(|_| io::Error::other("control owner unavailable"))?;
        reply
            .await
            .map_err(|_| io::Error::other("control drain unconfirmed"))?
    }
}
impl ControlDrained {
    pub fn validate(&self, identity: &str, epoch: u64) -> io::Result<()> {
        if self.backend.identity() != identity || self.backend.instance_epoch() != epoch {
            return Err(io::Error::other(
                "control drain belongs to another core/epoch",
            ));
        }
        Ok(())
    }
}
