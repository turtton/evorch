//! The provider contract and its types.

use std::fmt;
use std::time::SystemTime;

use async_trait::async_trait;
use tokio::io::AsyncRead;

use crate::{CloudError, ExecSpec, ExecStream, ProviderKind, RelPath};

/// What a provider supports beyond the basic operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// [`CloudProvider::checkpoint`] and [`CloudProvider::fork`].
    pub fork: bool,
    /// [`CloudProvider::spend_limit`].
    pub readable_spend_limit: bool,
    /// [`CloudProvider::usage`].
    pub usage_api: bool,
    /// Declared only; no operation controls egress yet.
    pub egress_control: bool,
}

/// The name asked for a new environment: `[a-z][a-z0-9-]{0,62}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentName(String);

impl EnvironmentName {
    /// # Errors
    /// The name does not have the required form.
    pub fn new(name: impl Into<String>) -> Result<Self, CloudError> {
        let name = name.into();
        let rest = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
        if !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            || name.len() > 63
            || !name.bytes().all(rest)
        {
            return Err(CloudError::InvalidInput {
                what: "environment name",
            });
        }
        Ok(Self(name))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

macro_rules! provider_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            #[must_use]
            pub fn new(id: impl Into<String>) -> Self {
                Self(id.into())
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

provider_id!(
    /// A provider's identifier of an environment.
    EnvironmentId
);
provider_id!(
    /// A provider's identifier of a checkpoint of one environment.
    CheckpointId
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointRef {
    pub environment: EnvironmentId,
    pub checkpoint: CheckpointId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSpec {
    pub name: EnvironmentName,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvState {
    Awake,
    Asleep,
    Transitioning,
    Failed,
    Unknown,
}

/// Whether the environment has the machine configuration evorch asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineCheck {
    Verified,
    Mismatch,
    /// The provider does not report the configuration.
    NotReported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentInfo {
    pub id: EnvironmentId,
    pub state: EnvState,
    pub machine: MachineCheck,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageQuery {
    /// One environment, or all of them.
    pub environment: Option<EnvironmentId>,
    pub start: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageEntry {
    pub environment: EnvironmentId,
    /// `None` when the provider does not report it.
    pub awake_seconds: Option<u64>,
    /// `None` when the provider does not report it.
    pub cost_usd_micros: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageReport {
    pub entries: Vec<UsageEntry>,
    /// The provider says the report does not cover everything asked for.
    pub partial: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpendLimit {
    Limit { usd_cents: u64 },
    NotReported,
}

/// The contract of a cloud provider (ADR 0056 §9).
///
/// Rules every implementation follows:
///
/// - An operation returns `Ok` only after the completion signal the provider documents.
///   Without one it returns [`CloudError::NotConfirmed`]; a value the provider does not
///   report is `NotReported`.
/// - A mutating operation (create, fork, checkpoint, sleep, wake, destroy) is never re-sent
///   automatically. When its effect is unknown it returns [`CloudError::OutcomeUnknown`].
/// - An operation the capabilities rule out returns [`CloudError::Unsupported`] and has no
///   effect.
/// - No operation wakes an environment on its own. `exec` and `upload` require an awake
///   environment for which the caller holds a slot under its cap.
/// - No operation on an environment that does not exist returns `Ok`. A control operation
///   returns [`CloudError::NotFound`] when the provider can report absence. `exec` may
///   succeed when the provider cannot check beforehand, but its stream never ends as
///   [`crate::ExecOutcome::Exited`]; callers do not use `exec` to test for existence.
/// - `destroy` returns `Ok` only after it verified that the environment is absent. Without
///   that verification it returns [`CloudError::NotConfirmed`]. [`CloudError::NotFound`]
///   does not confirm a destroy.
/// - The [`EnvironmentInfo::id`] that `create` and `fork` return is [`CreateSpec::name`].
#[async_trait]
pub trait CloudProvider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    fn capabilities(&self) -> Capabilities;

    async fn create(&self, spec: &CreateSpec) -> Result<EnvironmentInfo, CloudError>;
    async fn fork(
        &self,
        from: &CheckpointRef,
        spec: &CreateSpec,
    ) -> Result<EnvironmentInfo, CloudError>;
    async fn checkpoint(
        &self,
        env: &EnvironmentId,
        comment: Option<&str>,
    ) -> Result<CheckpointId, CloudError>;
    async fn sleep(&self, env: &EnvironmentId) -> Result<(), CloudError>;
    async fn wake(&self, env: &EnvironmentId) -> Result<(), CloudError>;
    async fn destroy(&self, env: &EnvironmentId) -> Result<(), CloudError>;
    async fn list(&self) -> Result<Vec<EnvironmentInfo>, CloudError>;
    async fn usage(&self, query: &UsageQuery) -> Result<UsageReport, CloudError>;
    async fn spend_limit(&self, env: &EnvironmentId) -> Result<SpendLimit, CloudError>;

    /// Starts a command. `Ok` means only that the stream is established.
    async fn exec(&self, env: &EnvironmentId, spec: &ExecSpec) -> Result<ExecStream, CloudError>;

    /// Replaces the file at `dest` with `data`, atomically.
    ///
    /// `Ok` means the whole, digest-checked file is at `dest` with `mode`.
    /// [`CloudError::UploadRejected`] means nothing was published, and
    /// [`CloudError::OutcomeUnknown`] that `dest` holds either the old or the new whole
    /// file. A dropped or failed upload may leave a hidden temporary file behind.
    ///
    /// The default needs `sh`, `mktemp`, `sha256sum` and GNU `mv` in the environment.
    async fn upload(
        &self,
        env: &EnvironmentId,
        dest: &RelPath,
        mode: u32,
        data: Box<dyn AsyncRead + Send + Unpin>,
    ) -> Result<(), CloudError> {
        crate::upload::over_exec(self, env, dest, mode, data).await
    }
}
