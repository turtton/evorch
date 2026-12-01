use crate::restart::clean_stop::CleanStop;
use tokio::sync::{mpsc, oneshot};

pub(super) type Request = oneshot::Sender<Result<CleanStop, String>>;

/// Internal operation only. Acceptance transfers ownership to the lifecycle,
/// independently of the caller's future or connection.
#[derive(Clone)]
pub struct StopHandle(pub(super) mpsc::UnboundedSender<Request>);

impl StopHandle {
    pub async fn request(&self) -> Result<CleanStop, String> {
        let (reply, received) = oneshot::channel();
        self.0
            .send(reply)
            .map_err(|_| "core stop owner unavailable")?;
        received
            .await
            .map_err(|_| "core stop acceptance unconfirmed")?
    }
}
