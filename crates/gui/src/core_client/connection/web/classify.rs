//! What an answer of the adapter means (plan v3 §2.2).
//!
//! The adapter answers a request in one of four ways: a reply of the core, an error of the core
//! that carries the request id, an error of the adapter itself that carries none (it refused
//! before the backend saw the request: 413, 403, 429), or something that is no answer (a proxy's
//! 502, a body that is not JSON, a reply to another request, no answer at all). Each is turned
//! into the [`ClientError`] the shared connection code already handles, so what follows is the
//! code of the desktop.
//!
//! A command whose answer is lost or malformed is [`TransportError::OutcomeUnknown`], and so is
//! one the core failed on after taking it (`internal`, `storage_unavailable`): it may have been
//! applied, so it is never sent again under a new id. A query has no effect to lose: its answer
//! is read, or the link counts as disconnected.

use serde::Deserialize;
use workbench_client::{ClientError, TransportError};
use workbench_protocol::{
    commands::CommandReply,
    envelope::{ReplyEnvelope, ReplyPayload, ReplyResult},
    errors::{ErrorCode, WorkbenchError},
    handshake::{ProtocolVersion, ServerHello},
    ids::RequestId,
    namespaces::settings::SettingsReply,
    queries::QueryReply,
};

use super::transport::{HttpReply, NetworkError};

/// The answer to a request, read as far as it can be trusted.
enum Answer {
    Success(ReplyPayload),
    /// An error of the core or of the adapter. `request_id` is the one the answer names, if any.
    Error {
        request_id: Option<RequestId>,
        error: WorkbenchError,
    },
    /// Not an answer to this request.
    Unreadable,
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    request_id: Option<RequestId>,
    payload: WorkbenchError,
}

fn read(sent: &RequestId, reply: Result<HttpReply, NetworkError>) -> Answer {
    let Ok(reply) = reply else {
        return Answer::Unreadable;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&reply.body) else {
        return Answer::Unreadable;
    };
    match value.get("status").and_then(serde_json::Value::as_str) {
        Some("success") if (200..300).contains(&reply.status) => {
            match serde_json::from_value::<ReplyEnvelope>(value) {
                Ok(ReplyEnvelope {
                    request_id,
                    result: ReplyResult::Success(payload),
                }) if &request_id == sent => Answer::Success(payload),
                _ => Answer::Unreadable,
            }
        }
        Some("error") => match serde_json::from_value::<ErrorBody>(value) {
            Ok(ErrorBody {
                request_id,
                payload,
            }) => Answer::Error {
                request_id,
                error: payload,
            },
            Err(_) => Answer::Unreadable,
        },
        _ => Answer::Unreadable,
    }
}

/// The codes with which the core says it failed after it took a command in.
fn may_have_applied(code: ErrorCode) -> bool {
    matches!(code, ErrorCode::Internal | ErrorCode::StorageUnavailable)
}

fn outcome_unknown(sent: &RequestId) -> ClientError {
    TransportError::OutcomeUnknown {
        request_id: sent.clone(),
    }
    .into()
}

/// The result of a command: its reply, the core's refusal, or an unknown outcome.
pub(super) fn command_outcome(
    sent: &RequestId,
    reply: Result<HttpReply, NetworkError>,
) -> Result<CommandReply, ClientError> {
    match read(sent, reply) {
        Answer::Success(ReplyPayload::Command(reply)) => Ok(reply),
        Answer::Success(_) | Answer::Unreadable => Err(outcome_unknown(sent)),
        Answer::Error { request_id, error } => match request_id {
            Some(named) if &named != sent => Err(outcome_unknown(sent)),
            _ if may_have_applied(error.code) => Err(outcome_unknown(sent)),
            _ => Err(ClientError::Server(error)),
        },
    }
}

/// The result of a query: its reply, or an error that can be asked again. A reply that is not
/// the answer counts as a lost connection.
pub(super) fn query_outcome(
    sent: &RequestId,
    reply: Result<HttpReply, NetworkError>,
) -> Result<QueryReply, ClientError> {
    match read(sent, reply) {
        Answer::Success(ReplyPayload::Query(reply)) => {
            // The image input warnings point into the view by index, which the screen follows.
            // The desktop validates every frame; here only the reply that carries them is.
            if let QueryReply::Settings(SettingsReply::BindingSettings(view)) = &reply
                && view.image_input.is_some()
                && view.validate().is_err()
            {
                return Err(TransportError::Disconnected.into());
            }
            Ok(reply)
        }
        Answer::Success(_) | Answer::Unreadable => Err(TransportError::Disconnected.into()),
        Answer::Error { request_id, error } => match request_id {
            Some(named) if &named != sent => Err(TransportError::Disconnected.into()),
            _ => Err(ClientError::Server(error)),
        },
    }
}

/// Why `GET /api/v1/health` gave no hello.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthFailure {
    Network(String),
    /// Not the body of a healthy adapter.
    Unreadable,
    /// The adapter answered, but with an error.
    Refused(WorkbenchError),
    /// A healthy core that speaks another protocol version (named) than this
    /// page, whose hello this page may not be able to read.
    Incompatible(u32),
}

impl std::fmt::Display for HealthFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Network(error) => write!(f, "the core could not be reached: {error}"),
            Self::Unreadable => f.write_str("the answer of the web adapter was not understood"),
            Self::Refused(error) => write!(f, "the web adapter refused: {}", error.message),
            Self::Incompatible(core) => write!(
                f,
                "the core speaks protocol version {core}, this page {}",
                ProtocolVersion::CURRENT.0
            ),
        }
    }
}

#[derive(Deserialize)]
struct Health {
    status: String,
    hello: ServerHello,
}

#[derive(Deserialize)]
struct HealthVersion {
    status: String,
    hello: HelloVersion,
}

#[derive(Deserialize)]
struct HelloVersion {
    protocol_version: ProtocolVersion,
}

/// The core's hello, from the health answer.
pub(super) fn health_outcome(
    reply: Result<HttpReply, NetworkError>,
) -> Result<ServerHello, HealthFailure> {
    let reply = reply.map_err(|error| HealthFailure::Network(error.0))?;
    if let Ok(health) = serde_json::from_slice::<Health>(&reply.body)
        && health.status == "ok"
        && (200..300).contains(&reply.status)
    {
        return Ok(health.hello);
    }
    if let Ok(health) = serde_json::from_slice::<HealthVersion>(&reply.body)
        && health.status == "ok"
        && (200..300).contains(&reply.status)
        && health.hello.protocol_version != ProtocolVersion::CURRENT
    {
        return Err(HealthFailure::Incompatible(health.hello.protocol_version.0));
    }
    match serde_json::from_slice::<ErrorBody>(&reply.body) {
        Ok(error) => Err(HealthFailure::Refused(error.payload)),
        Err(_) => Err(HealthFailure::Unreadable),
    }
}
