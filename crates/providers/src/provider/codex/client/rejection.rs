//! A non-success response of the Codex backend, read before anything decides what to do with it.
//!
//! The ChatGPT plan reports its own refusals with a `code`. A 401 carrying one of them must
//! not start a token recovery, so the body is read first, bounded, and only the code, the
//! `param` and the request id are kept from it.

use std::time::Duration;

use crate::error::{ProviderError, SubscriptionCode, SubscriptionFailure, SubscriptionSource};
use crate::http::http_error_from_parts;

/// Longest error body that is read.
const MAX_BODY_BYTES: usize = 64 * 1024;

/// The status, a bounded body and the headers that matter.
pub(super) struct Rejection {
    status: u16,
    body: String,
    request_id: Option<String>,
    retry_after: Option<Duration>,
    x_error_json: Option<String>,
}

impl Rejection {
    /// Reads the response. The body is cut at [`MAX_BODY_BYTES`]; an unreadable body is empty.
    pub(super) async fn read(mut response: reqwest::Response) -> Self {
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        let request_id = header("x-request-id").or_else(|| header("openai-request-id"));
        let x_error_json = (status == 403).then(|| header("x-error-json")).flatten();
        let retry_after = crate::retry_after::from_header_map(response.headers());
        let mut bytes = Vec::new();
        while bytes.len() < MAX_BODY_BYTES {
            match response.chunk().await {
                Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
                Ok(None) | Err(_) => break,
            }
        }
        bytes.truncate(MAX_BODY_BYTES);
        Self {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
            request_id,
            retry_after,
            x_error_json,
        }
    }

    /// The plan refusal this response carries, when its `error.code` is one of the nine.
    pub(super) fn subscription(&self) -> Option<SubscriptionFailure> {
        let value: serde_json::Value = serde_json::from_str(&self.body).ok()?;
        let error = value.get("error")?;
        let code = SubscriptionCode::from_wire(error.get("code")?.as_str()?)?;
        Some(SubscriptionFailure::new(
            SubscriptionSource::Http(self.status),
            code,
            error.get("param").and_then(serde_json::Value::as_str),
            self.request_id.as_deref(),
            self.retry_after,
        ))
    }

    /// The error of this response: the plan refusal when there is one, otherwise the status
    /// classification (and, for an unconfirmed 403, the Daybreak denial normalization).
    pub(super) fn into_error(self) -> ProviderError {
        if let Some(failure) = self.subscription() {
            return ProviderError::Subscription(Box::new(failure));
        }
        let retry_after = (self.status == 429).then_some(self.retry_after).flatten();
        let mut error = http_error_from_parts(self.status, self.body, retry_after);
        if let ProviderError::Http { status: 403, body } = &mut error {
            *body = crate::error::normalize_access_program_denial(
                std::mem::take(body),
                self.x_error_json.as_deref(),
            );
        }
        error
    }
}
