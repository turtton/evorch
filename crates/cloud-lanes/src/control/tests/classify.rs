use std::io;

use cloud::{
    Capability, CloudError, EnvState, EnvironmentId, EnvironmentInfo, MachineCheck, Op,
    UploadReject,
};
use sandbox::CredentialError;
use storage::cloud_ledger::{DestroyOutcomeTag, StartOutcomeTag};

use crate::cap::Evidence;
use crate::control::classify::{create_result, destroy_result, sleep_result, wake_result};
use crate::control::{NoOpCause, OpResult};

fn provider_failure(status: Option<u16>) -> CloudError {
    CloudError::Provider {
        op: Op::Create,
        status,
    }
}

// S4 and the destroy table of U3b-3c
// Given: every error of a provider and its successes
// When: the answer of a create, a wake, a sleep and a destroy is classified
// Then: each has one result, only what proves no effect is a no-op and only a success
// confirms a destroy
#[test]
fn every_provider_result_has_one_class() {
    let op = Op::Create;
    let unsent = OpResult::NoOp(NoOpCause::Unsent);
    let refused = OpResult::NoOp(NoOpCause::NoEffect);
    let absent = OpResult::NoOp(NoOpCause::Absent);
    let mut cases = vec![
        (
            CloudError::Unsupported {
                capability: Capability::Fork,
            },
            unsent,
        ),
        (CloudError::InvalidInput { what: "name" }, unsent),
        (CloudError::TokenMissing, unsent),
        (
            CloudError::Credential(CredentialError::KeychainLocked),
            unsent,
        ),
        (CloudError::Unreachable { op }, unsent),
        (CloudError::Unauthorized { op }, refused),
        (CloudError::AlreadyExists { op }, refused),
        (CloudError::NotAwake { op }, refused),
        (CloudError::SpendLimitReached { op }, refused),
        (
            CloudError::RateLimited {
                op,
                retry_after: None,
            },
            refused,
        ),
        (CloudError::NotFound { op }, absent),
        (CloudError::OutcomeUnknown { op }, OpResult::Unknown),
        (CloudError::NotConfirmed { op }, OpResult::Unknown),
        (
            CloudError::Io {
                op,
                source: io::ErrorKind::BrokenPipe.into(),
            },
            OpResult::Unknown,
        ),
        (
            CloudError::UploadRejected {
                reason: UploadReject::TransferFailed,
            },
            OpResult::Unknown,
        ),
        (provider_failure(None), OpResult::Unknown),
    ];
    for status in [400, 404, 499] {
        cases.push((provider_failure(Some(status)), refused));
    }
    for status in [100, 204, 302, 399, 500, 503, 600] {
        cases.push((provider_failure(Some(status)), OpResult::Unknown));
    }
    for (error, expected) in &cases {
        assert_eq!(create_result(Err(error)), *expected, "{error:?}");
        assert_eq!(wake_result(Err(error)), *expected, "{error:?}");
        assert_eq!(sleep_result(Err(error)), *expected, "{error:?}");
        let destroyed = match (error, expected) {
            (CloudError::NotFound { .. }, _) => DestroyOutcomeTag::NotFound,
            (CloudError::NotConfirmed { .. }, _) => DestroyOutcomeTag::NotConfirmed,
            (_, OpResult::NoOp(_)) => DestroyOutcomeTag::NotSent,
            _ => DestroyOutcomeTag::Unknown,
        };
        assert_eq!(destroy_result(Err(error)), destroyed, "{error:?}");
    }
    assert_eq!(destroy_result(Ok(())), DestroyOutcomeTag::Confirmed);

    for state in [
        EnvState::Awake,
        EnvState::Asleep,
        EnvState::Transitioning,
        EnvState::Failed,
        EnvState::Unknown,
    ] {
        let info = EnvironmentInfo {
            id: EnvironmentId::new("env"),
            state,
            machine: MachineCheck::NotReported,
        };
        assert_eq!(create_result(Ok(&info)), OpResult::Effect { state });
    }
    let awake = OpResult::Effect {
        state: EnvState::Awake,
    };
    assert_eq!(wake_result(Ok(())), awake);
    assert_eq!(
        sleep_result(Ok(())),
        OpResult::Effect {
            state: EnvState::Asleep
        }
    );

    for (result, outcome, evidence) in [
        (awake, StartOutcomeTag::Effect, Evidence::DefinitiveEffect),
        (unsent, StartOutcomeTag::NoOp, Evidence::ProvenNoOp),
        (refused, StartOutcomeTag::NoOp, Evidence::ProvenNoOp),
        (absent, StartOutcomeTag::NoOp, Evidence::ProvenNoOp),
        (
            OpResult::Unknown,
            StartOutcomeTag::Unknown,
            Evidence::Unknown,
        ),
    ] {
        assert_eq!(
            (result.outcome(), result.evidence()),
            (outcome, evidence),
            "{result:?}"
        );
    }
}
