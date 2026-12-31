use crate::restart::{RestartCoordinator, clean_stop::CleanStop};
use tokio::sync::{mpsc, oneshot};
use workbench_host::admin::{AdminFailure, CleanStopIngress, StopDelivery, VerifiedConnection};
use workbench_protocol::{
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    namespaces::lifecycle::restart::{RequestCleanStop, StopFact, StopRejection},
};

pub(super) enum Request {
    Internal(oneshot::Sender<Result<CleanStop, String>>),
    Public(PublicStop),
}

pub(super) struct PublicStop {
    pub intent: RequestCleanStop,
    pub connection: VerifiedConnection,
    delivery: StopDelivery,
}

/// Acceptance transfers ownership to the lifecycle,
/// independently of the caller's future or connection.
#[derive(Clone)]
pub struct StopHandle(
    pub(super) mpsc::UnboundedSender<Request>,
    pub(super) RestartCoordinator,
);

impl StopHandle {
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub(crate) fn coordinator(&self) -> &RestartCoordinator {
        &self.1
    }
    pub async fn request(&self) -> Result<CleanStop, String> {
        let (reply, received) = oneshot::channel();
        self.0
            .send(Request::Internal(reply))
            .map_err(|_| "core stop owner unavailable")?;
        received
            .await
            .map_err(|_| "core stop acceptance unconfirmed")?
    }
}

fn rejected(reason: StopRejection) -> StopFact {
    StopFact::OwnerRejected { reason }
}

impl CleanStopIngress for StopHandle {
    fn inspect(
        &self,
        request: &RequestCleanStop,
        connection: &VerifiedConnection,
    ) -> Option<StopFact> {
        if !connection.matches(connection.epoch()) {
            return Some(rejected(StopRejection::Disconnected));
        }
        let (current, busy) = self.1.clean_stop_status();
        let observation = current
            .as_ref()
            .and_then(|op| op.observation(connection.epoch()));
        match &request.observation {
            Some(supplied) if Some(supplied) != observation.as_ref() => {
                Some(rejected(StopRejection::ObservationChanged))
            }
            None if current.is_some() => Some(StopFact::AlreadyStopping { observation }),
            None if busy => Some(rejected(StopRejection::Busy)),
            _ => None,
        }
    }

    fn submit_audit(
        &self,
        request: &RequestCleanStop,
        connection: &VerifiedConnection,
        submit: &mut dyn FnMut(bool) -> Result<(), AdminFailure>,
    ) -> Result<(), AdminFailure> {
        let busy = || {
            WorkbenchError::new(
                ErrorCode::Busy,
                "clean-stop admission closed",
                RetryAdvice::Never,
            )
        };
        self.1.with_clean_stop_admission(|operation| {
            if !connection.matches(connection.epoch()) {
                return Err(WorkbenchError::new(
                    ErrorCode::PermissionDenied,
                    "local connection ended",
                    RetryAdvice::Never,
                ));
            }
            match (operation, request.observation.as_ref()) {
                (None, None) => submit(false),
                (Some(operation), Some(observed))
                    if operation.observation(connection.epoch()).as_ref() == Some(observed) =>
                {
                    operation
                        .with_natural(|| submit(true))
                        .unwrap_or_else(|| Err(busy()))
                }
                _ => Err(busy()),
            }
        })
    }

    fn dispatch(
        &self,
        intent: RequestCleanStop,
        connection: VerifiedConnection,
        delivery: StopDelivery,
    ) {
        if let Err(error) = self.0.send(Request::Public(PublicStop {
            intent,
            connection,
            delivery,
        })) && let Request::Public(request) = error.0
        {
            request.reject(StopRejection::Busy);
        }
    }
}

impl PublicStop {
    pub fn begin(
        self,
        start: impl FnOnce() -> Result<CleanStop, String>,
    ) -> Option<(Self, CleanStop)> {
        if !self.connection.matches(self.connection.epoch()) {
            self.reject(StopRejection::Disconnected);
        } else if self.intent.observation.is_some() {
            self.reject(StopRejection::ObservationChanged);
        } else {
            match start() {
                Ok(operation) => return Some((self, operation)),
                Err(_) => self.reject(StopRejection::Busy),
            }
        }
        None
    }

    pub fn reject(self, reason: StopRejection) {
        (self.delivery)(rejected(reason), None);
    }

    pub fn accept(self, operation: &CleanStop, first: bool) {
        (self.delivery)(
            StopFact::OwnerAccepted {
                observation: if first {
                    operation.observation(self.connection.epoch())
                } else {
                    None
                },
            },
            Some(operation.terminal()),
        );
    }

    pub fn observe(self, operation: &CleanStop) {
        if !self.connection.matches(self.connection.epoch()) {
            self.reject(StopRejection::Disconnected);
        } else if let Some(observed) = &self.intent.observation {
            if operation.finish_natural(observed, self.connection.epoch()) {
                self.accept(operation, false);
            } else {
                self.reject(StopRejection::ObservationChanged);
            }
        } else {
            (self.delivery)(
                StopFact::AlreadyStopping {
                    observation: operation.observation(self.connection.epoch()),
                },
                None,
            );
        }
    }
}
