//! Errors of the provider boundary.
//!
//! A lower error is kept as `source()` so that it can be inspected (ERR-01), but it may carry
//! free text from outside (a credential store message, an I/O message). `Display` and `Debug`
//! therefore print only fixed words and typed fields, and logs use
//! [`CloudError::kind`] (ERR-02).

use std::fmt;
use std::io;
use std::time::Duration;

use sandbox::CredentialError;

/// The operation an error belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Create,
    Fork,
    Checkpoint,
    Sleep,
    Wake,
    Destroy,
    List,
    Usage,
    SpendLimit,
    Exec,
    Upload,
}

impl Op {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Fork => "fork",
            Self::Checkpoint => "checkpoint",
            Self::Sleep => "sleep",
            Self::Wake => "wake",
            Self::Destroy => "destroy",
            Self::List => "list",
            Self::Usage => "usage",
            Self::SpendLimit => "spend-limit",
            Self::Exec => "exec",
            Self::Upload => "upload",
        }
    }
}

/// A feature a provider may not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    /// Checkpoints and forking from one.
    Fork,
    ReadableSpendLimit,
    UsageApi,
    EgressControl,
}

impl Capability {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fork => "fork",
            Self::ReadableSpendLimit => "readable-spend-limit",
            Self::UsageApi => "usage-api",
            Self::EgressControl => "egress-control",
        }
    }
}

/// Why an upload is known not to have published anything.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum UploadReject {
    #[error("the data to upload could not be read")]
    SourceFailed(#[source] io::Error),
    #[error("the data could not be transferred")]
    TransferFailed,
    #[error("the transferred data does not match")]
    DigestMismatch,
    #[error("the environment answered in an unexpected form")]
    MalformedResponse,
    #[error("the environment answered with too much output")]
    ResponseTooLarge,
    #[error("the destination is a directory")]
    DestinationNotFile,
    #[error("the destination could not be replaced")]
    PublishFailed,
}

impl UploadReject {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::SourceFailed(_) => "source-failed",
            Self::TransferFailed => "transfer-failed",
            Self::DigestMismatch => "digest-mismatch",
            Self::MalformedResponse => "malformed-response",
            Self::ResponseTooLarge => "response-too-large",
            Self::DestinationNotFile => "destination-not-file",
            Self::PublishFailed => "publish-failed",
        }
    }
}

impl fmt::Debug for UploadReject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::SourceFailed(_) => "SourceFailed",
            Self::TransferFailed => "TransferFailed",
            Self::DigestMismatch => "DigestMismatch",
            Self::MalformedResponse => "MalformedResponse",
            Self::ResponseTooLarge => "ResponseTooLarge",
            Self::DestinationNotFile => "DestinationNotFile",
            Self::PublishFailed => "PublishFailed",
        })
    }
}

/// An error of a provider operation or of the provider token.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum CloudError {
    #[error("the provider does not support {}", capability.as_str())]
    Unsupported { capability: Capability },
    #[error("invalid {what}")]
    InvalidInput { what: &'static str },
    #[error("no provider token is stored")]
    TokenMissing,
    #[error("the credential store failed")]
    Credential(#[source] CredentialError),
    #[error("{}: the provider refused the token", op.as_str())]
    Unauthorized { op: Op },
    #[error("{}: not found", op.as_str())]
    NotFound { op: Op },
    #[error("{}: already exists", op.as_str())]
    AlreadyExists { op: Op },
    #[error("{}: the environment is not awake", op.as_str())]
    NotAwake { op: Op },
    #[error("{}: the provider spend limit is reached", op.as_str())]
    SpendLimitReached { op: Op },
    #[error("{}: rate limited", op.as_str())]
    RateLimited {
        op: Op,
        retry_after: Option<Duration>,
    },
    #[error("{}: the provider is unreachable", op.as_str())]
    Unreachable { op: Op },
    /// The request was sent and its effect is unknown. It must not be re-sent automatically.
    #[error("{}: the outcome is unknown", op.as_str())]
    OutcomeUnknown { op: Op },
    /// The provider did not signal completion.
    #[error("{}: completion was not confirmed", op.as_str())]
    NotConfirmed { op: Op },
    /// Nothing was published at the destination.
    #[error("upload rejected: {reason}")]
    UploadRejected {
        #[source]
        reason: UploadReject,
    },
    #[error("{}: the provider failed", op.as_str())]
    Provider { op: Op, status: Option<u16> },
    #[error("{}: local I/O failed", op.as_str())]
    Io {
        op: Op,
        #[source]
        source: io::Error,
    },
}

/// The fixed classification of a [`CloudError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudErrorKind {
    Unsupported,
    InvalidInput,
    TokenMissing,
    Credential,
    Unauthorized,
    NotFound,
    AlreadyExists,
    NotAwake,
    SpendLimitReached,
    RateLimited,
    Unreachable,
    OutcomeUnknown,
    NotConfirmed,
    UploadRejected,
    Provider,
    Io,
}

impl CloudErrorKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::InvalidInput => "invalid-input",
            Self::TokenMissing => "token-missing",
            Self::Credential => "credential",
            Self::Unauthorized => "unauthorized",
            Self::NotFound => "not-found",
            Self::AlreadyExists => "already-exists",
            Self::NotAwake => "not-awake",
            Self::SpendLimitReached => "spend-limit-reached",
            Self::RateLimited => "rate-limited",
            Self::Unreachable => "unreachable",
            Self::OutcomeUnknown => "outcome-unknown",
            Self::NotConfirmed => "not-confirmed",
            Self::UploadRejected => "upload-rejected",
            Self::Provider => "provider",
            Self::Io => "io",
        }
    }
}

impl CloudError {
    #[must_use]
    pub const fn kind(&self) -> CloudErrorKind {
        match self {
            Self::Unsupported { .. } => CloudErrorKind::Unsupported,
            Self::InvalidInput { .. } => CloudErrorKind::InvalidInput,
            Self::TokenMissing => CloudErrorKind::TokenMissing,
            Self::Credential(_) => CloudErrorKind::Credential,
            Self::Unauthorized { .. } => CloudErrorKind::Unauthorized,
            Self::NotFound { .. } => CloudErrorKind::NotFound,
            Self::AlreadyExists { .. } => CloudErrorKind::AlreadyExists,
            Self::NotAwake { .. } => CloudErrorKind::NotAwake,
            Self::SpendLimitReached { .. } => CloudErrorKind::SpendLimitReached,
            Self::RateLimited { .. } => CloudErrorKind::RateLimited,
            Self::Unreachable { .. } => CloudErrorKind::Unreachable,
            Self::OutcomeUnknown { .. } => CloudErrorKind::OutcomeUnknown,
            Self::NotConfirmed { .. } => CloudErrorKind::NotConfirmed,
            Self::UploadRejected { .. } => CloudErrorKind::UploadRejected,
            Self::Provider { .. } => CloudErrorKind::Provider,
            Self::Io { .. } => CloudErrorKind::Io,
        }
    }
}

impl fmt::Debug for CloudError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported { capability } => formatter
                .debug_struct("Unsupported")
                .field("capability", capability)
                .finish(),
            Self::InvalidInput { what } => formatter
                .debug_struct("InvalidInput")
                .field("what", what)
                .finish(),
            Self::TokenMissing => formatter.write_str("TokenMissing"),
            Self::Credential(_) => formatter.write_str("Credential"),
            Self::Unauthorized { op } => op_debug(formatter, "Unauthorized", *op),
            Self::NotFound { op } => op_debug(formatter, "NotFound", *op),
            Self::AlreadyExists { op } => op_debug(formatter, "AlreadyExists", *op),
            Self::NotAwake { op } => op_debug(formatter, "NotAwake", *op),
            Self::SpendLimitReached { op } => op_debug(formatter, "SpendLimitReached", *op),
            Self::RateLimited { op, retry_after } => formatter
                .debug_struct("RateLimited")
                .field("op", op)
                .field("retry_after", retry_after)
                .finish(),
            Self::Unreachable { op } => op_debug(formatter, "Unreachable", *op),
            Self::OutcomeUnknown { op } => op_debug(formatter, "OutcomeUnknown", *op),
            Self::NotConfirmed { op } => op_debug(formatter, "NotConfirmed", *op),
            Self::UploadRejected { reason } => formatter
                .debug_struct("UploadRejected")
                .field("reason", reason)
                .finish(),
            Self::Provider { op, status } => formatter
                .debug_struct("Provider")
                .field("op", op)
                .field("status", status)
                .finish(),
            Self::Io { op, .. } => op_debug(formatter, "Io", *op),
        }
    }
}

fn op_debug(formatter: &mut fmt::Formatter<'_>, name: &str, op: Op) -> fmt::Result {
    formatter.debug_struct(name).field("op", &op).finish()
}
