//! What the answer to a create, wake or sleep proves, under the rules of
//! [`cloud::CloudProvider`]. An error proves that there was no effect only when it says so;
//! every other one leaves the effect unknown.

use cloud::{CloudError, EnvState, EnvironmentInfo};

use super::{NoOpCause, OpResult};

#[must_use]
pub fn create_result(answer: Result<&EnvironmentInfo, &CloudError>) -> OpResult {
    answer.map_or_else(failed, |info| OpResult::Effect { state: info.state })
}

#[must_use]
pub fn wake_result(answer: Result<(), &CloudError>) -> OpResult {
    answer.map_or_else(failed, |()| OpResult::Effect {
        state: EnvState::Awake,
    })
}

#[must_use]
pub fn sleep_result(answer: Result<(), &CloudError>) -> OpResult {
    answer.map_or_else(failed, |()| OpResult::Effect {
        state: EnvState::Asleep,
    })
}

fn failed(error: &CloudError) -> OpResult {
    OpResult::NoOp(match error {
        CloudError::Unsupported { .. }
        | CloudError::InvalidInput { .. }
        | CloudError::TokenMissing
        | CloudError::Credential(_)
        | CloudError::Unreachable { .. } => NoOpCause::Unsent,
        CloudError::Unauthorized { .. }
        | CloudError::AlreadyExists { .. }
        | CloudError::NotAwake { .. }
        | CloudError::SpendLimitReached { .. }
        | CloudError::RateLimited { .. }
        | CloudError::Provider {
            status: Some(400..=499),
            ..
        } => NoOpCause::NoEffect,
        CloudError::NotFound { .. } => NoOpCause::Absent,
        // An unknown or unconfirmed outcome, a local I/O failure, any other provider status
        // and whatever this build does not know.
        _ => return OpResult::Unknown,
    })
}
