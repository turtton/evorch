//! The boot failure kinds of the on-disk restart receipt.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BootFailure {
    BeforeAdopt,
    AdoptRejected,
    AdoptAckUnknown,
    /// Includes claim, recovery preparation, endpoint bind and Ready ACK loss.
    AdoptedBeforeReady,
    /// Control Ready was durable, but no activation is allowed after this failure.
    SandboxProbe,
    Interrupt,
    Terminate,
}
impl BootFailure {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::BeforeAdopt => 70,
            Self::AdoptRejected => 71,
            Self::AdoptAckUnknown => 72,
            Self::AdoptedBeforeReady | Self::SandboxProbe => 73,
            Self::Interrupt => 130,
            Self::Terminate => 143,
        }
    }
}
