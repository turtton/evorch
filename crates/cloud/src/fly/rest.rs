//! The transport: one fixed origin, one request per call, and the classification of every
//! answer (ADR 0056).
//!
//! Sources (API version 2026-12-01, read 2026-12-26):
//! <https://api.sprites.dev/openapi.json?version=2026-12-01> and
//! <https://docs.fly.io/sprites/api/2026-12-01>.
//!
//! Nothing is re-sent, no redirect is followed, and no free text of an answer or of a
//! lower error is kept: a diagnostic holds an operation, a status and a fixed kind.

use std::pin::pin;
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue, RETRY_AFTER};
use reqwest::redirect::Policy;
use reqwest::{Method, Request, RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::time::{Instant, timeout_at};
use url::Url;

use super::wire::{self, Event};
use crate::token::Token;
use crate::{CloudError, Op};

/// The only Fly origin production traffic goes to.
pub(super) const API_ORIGIN: &str = "https://api.sprites.dev";
pub(super) const API_VERSION_HEADER: &str = "sprites-api-version";
pub(super) const API_VERSION: &str = "2026-12-01";

// The time limits are safety valves against a hang, far above what an answer takes. They
// never make an operation succeed, and there is no event to wait on instead: a silent
// server sends none.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Every request but create and the NDJSON ones.
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Create may pull an image for minutes.
pub(super) const CREATE_TIMEOUT: Duration = Duration::from_secs(600);
/// A whole NDJSON request.
const STREAM_TIMEOUT: Duration = Duration::from_secs(3_600);
/// The wait for the next NDJSON line.
const LINE_TIMEOUT: Duration = Duration::from_secs(600);

pub(super) const MAX_ERROR_BODY: usize = 64 * 1024;
pub(super) const MAX_JSON: usize = 1024 * 1024;
/// A list page and a usage report.
pub(super) const MAX_PAGE: usize = 4 * 1024 * 1024;
pub(super) const MAX_LINE: usize = 64 * 1024;
pub(super) const MAX_STREAM: usize = 4 * 1024 * 1024;
pub(super) const MAX_LINES: usize = 10_000;
/// A longer `Retry-After` is not reported.
const MAX_RETRY_AFTER: u64 = 3_600;

/// The error codes that change a classification; any other is dropped.
const CODES: [&str; 4] = [
    "already_exists",
    "name_being_deleted",
    "checkpoint_already_exists",
    "not_found",
];

/// The HTTP client could not be set up.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("the Fly client could not be built")]
pub(crate) struct ClientBuildError;

/// The control plane of Fly Sprites. It keeps a connection pool and no other state; the
/// token is borrowed for each call.
pub(crate) struct FlyClient {
    http: reqwest::Client,
    pub(super) origin: Url,
    #[cfg(test)]
    pub(super) sent: std::sync::Mutex<Vec<SentRequest>>,
}

/// What a request carried when it was handed to the HTTP client. Sensitivity of a header
/// is not visible on the wire, so tests read it here.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(super) struct SentRequest {
    pub(super) method: Method,
    pub(super) path: String,
    pub(super) sensitive_authorization: bool,
    pub(super) versioned: bool,
}

impl FlyClient {
    pub(crate) fn new() -> Result<Self, ClientBuildError> {
        Self::at(API_ORIGIN)
    }

    /// A client of a loopback fake.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn for_test(origin: &str) -> Self {
        Self::at(origin).expect("test client")
    }

    fn at(origin: &str) -> Result<Self, ClientBuildError> {
        let http = reqwest::Client::builder()
            .redirect(Policy::none())
            // One mutating call must stay one request on the wire.
            .retry(reqwest::retry::never())
            // Verbose connection logs would print the Authorization header.
            .connection_verbose(false)
            // The destination is the origin, not whatever a proxy variable names.
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|_| ClientBuildError)?;
        Ok(Self {
            http,
            origin: Url::parse(origin).map_err(|_| ClientBuildError)?,
            #[cfg(test)]
            sent: std::sync::Mutex::default(),
        })
    }

    /// The origin followed by one path segment for each of `segments`.
    pub(super) fn url(&self, segments: &[&str]) -> Result<Url, CloudError> {
        let mut url = self.origin.clone();
        url.path_segments_mut()
            .map_err(|()| CloudError::InvalidInput { what: "url" })?
            .pop_if_empty()
            .extend(segments);
        debug_assert_eq!(url.origin(), self.origin.origin());
        debug_assert_eq!(
            url.path_segments().map(Iterator::count),
            Some(segments.len())
        );
        Ok(url)
    }

    /// A request with the token and the API version.
    pub(super) fn request(
        &self,
        method: Method,
        url: Url,
        token: &Token,
    ) -> Result<RequestBuilder, CloudError> {
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
            .map_err(|_| CloudError::InvalidInput { what: "token" })?;
        authorization.set_sensitive(true);
        Ok(self
            .http
            .request(method, url)
            .header(AUTHORIZATION, authorization)
            .header(API_VERSION_HEADER, API_VERSION))
    }

    /// The only place a request leaves this client.
    async fn execute(&self, request: Request) -> Result<Response, reqwest::Error> {
        #[cfg(test)]
        self.sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(SentRequest {
                method: request.method().clone(),
                path: request.url().path().to_owned(),
                sensitive_authorization: request
                    .headers()
                    .get(AUTHORIZATION)
                    .is_some_and(HeaderValue::is_sensitive),
                versioned: request.headers().contains_key(API_VERSION_HEADER),
            });
        self.http.execute(request).await
    }

    /// Sends once and returns the response only when its status is one of `accept`.
    pub(super) async fn send(
        &self,
        op: Op,
        request: RequestBuilder,
        accept: &[StatusCode],
        deadline: Instant,
    ) -> Result<Response, CloudError> {
        let request = request
            .build()
            .map_err(|_| CloudError::InvalidInput { what: "request" })?;
        let response = match timeout_at(deadline, self.execute(request)).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) if error.is_connect() => return Err(CloudError::Unreachable { op }),
            Ok(Err(_)) | Err(_) => return Err(no_answer(op)),
        };
        let status = response.status();
        tracing::debug!(op = op.as_str(), status = status.as_u16(), "fly answered");
        if accept.contains(&status) {
            return Ok(response);
        }
        let error = refusal(op, response, deadline).await;
        tracing::debug!(
            op = op.as_str(),
            status = status.as_u16(),
            kind = error.kind().as_str(),
            "fly request failed"
        );
        Err(error)
    }

    /// One JSON object answered with a status of `accept`.
    pub(super) async fn answer<T: DeserializeOwned>(
        &self,
        op: Op,
        request: RequestBuilder,
        accept: &[StatusCode],
        limit: Duration,
        max: usize,
    ) -> Result<T, CloudError> {
        let deadline = Instant::now() + limit;
        let response = self.send(op, request, accept, deadline).await?;
        let body = read_body(response, max, deadline)
            .await
            .map_err(|fail| fail.error(op))?;
        serde_json::from_slice(&body)
            .ok()
            .and_then(wire::object)
            .ok_or_else(|| BodyFail::Invalid.error(op))
    }

    /// The last line of an NDJSON answer that ended cleanly without an error event.
    pub(super) async fn final_event(
        &self,
        op: Op,
        request: RequestBuilder,
    ) -> Result<Event, CloudError> {
        let deadline = Instant::now() + STREAM_TIMEOUT;
        let response = self.send(op, request, &[StatusCode::OK], deadline).await?;
        if too_long(&response, MAX_STREAM) {
            return Err(BodyFail::Invalid.error(op));
        }
        read_events(op, response.bytes_stream(), deadline).await
    }
}

/// Whether `op` changes something, so that a lost answer leaves its effect unknown.
fn mutating(op: Op) -> bool {
    matches!(
        op,
        Op::Create | Op::Fork | Op::Checkpoint | Op::Sleep | Op::Wake | Op::Destroy
    )
}

/// The request may have arrived and no answer came.
fn no_answer(op: Op) -> CloudError {
    if mutating(op) {
        CloudError::OutcomeUnknown { op }
    } else {
        CloudError::Unreachable { op }
    }
}

/// The error for a status the operation does not accept.
async fn refusal(op: Op, response: Response, deadline: Instant) -> CloudError {
    let status = response.status().as_u16();
    let plain = CloudError::Provider {
        op,
        status: Some(status),
    };
    match status {
        401 | 403 => CloudError::Unauthorized { op },
        404 => match error_code(response, deadline).await {
            Some("not_found") => CloudError::NotFound { op },
            _ => plain,
        },
        409 if mutating(op) => match error_code(response, deadline).await {
            Some("already_exists" | "name_being_deleted" | "checkpoint_already_exists") => {
                CloudError::AlreadyExists { op }
            }
            _ => plain,
        },
        429 => CloudError::RateLimited {
            op,
            retry_after: retry_after(response.headers()),
        },
        400..=499 => plain,
        // A success that is not the one this operation completes with.
        200..=299 if mutating(op) => CloudError::NotConfirmed { op },
        _ if mutating(op) => CloudError::OutcomeUnknown { op },
        _ => plain,
    }
}

/// The allow-listed code of an error body, from `error.code` or the top-level `code`.
async fn error_code(response: Response, deadline: Instant) -> Option<&'static str> {
    let body = read_body(response, MAX_ERROR_BODY, deadline).await.ok()?;
    allowed_code(&body)
}

/// The allow-listed code in the bytes of an error body.
pub(super) fn allowed_code(body: &[u8]) -> Option<&'static str> {
    let body: Value = serde_json::from_slice(body).ok()?;
    let code = body
        .get("error")
        .and_then(|error| error.get("code"))
        .or_else(|| body.get("code"))?
        .as_str()?;
    CODES.into_iter().find(|known| *known == code)
}

pub(super) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?;
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let seconds = value.parse().ok()?;
    (seconds <= MAX_RETRY_AFTER).then(|| Duration::from_secs(seconds))
}

/// Why the body of an accepted answer could not be used.
#[derive(Debug, Clone, Copy)]
pub(super) enum BodyFail {
    /// The transfer broke off.
    Cut,
    /// Over a limit, not in the documented form, or a safety valve ran out.
    Invalid,
}

impl BodyFail {
    pub(super) fn error(self, op: Op) -> CloudError {
        match self {
            _ if mutating(op) => CloudError::OutcomeUnknown { op },
            Self::Cut => CloudError::Unreachable { op },
            Self::Invalid => CloudError::Provider { op, status: None },
        }
    }
}

fn too_long(response: &Response, max: usize) -> bool {
    response
        .content_length()
        .is_some_and(|length| length > max as u64)
}

/// At most `max` bytes. The declared length is checked before anything is read, and the
/// bytes received are counted either way.
async fn read_body(
    mut response: Response,
    max: usize,
    deadline: Instant,
) -> Result<Vec<u8>, BodyFail> {
    if too_long(&response, max) {
        return Err(BodyFail::Invalid);
    }
    let mut body = Vec::new();
    loop {
        let chunk = timeout_at(deadline, response.chunk())
            .await
            .map_err(|_| BodyFail::Invalid)?
            .map_err(|_| BodyFail::Cut)?;
        let Some(chunk) = chunk else {
            return Ok(body);
        };
        if chunk.len() > max - body.len() {
            return Err(BodyFail::Invalid);
        }
        body.extend_from_slice(&chunk);
    }
}

/// Reads NDJSON to its end and judges it in this order: a broken, malformed, oversized or
/// timed-out stream; an error event anywhere; otherwise the last line, which the caller
/// compares with the completion signal of its operation.
pub(super) async fn read_events<S, B, E>(
    op: Op,
    stream: S,
    deadline: Instant,
) -> Result<Event, CloudError>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    let lines = read_lines(stream, deadline)
        .await
        .map_err(|fail| fail.error(op))?;
    match lines.last {
        Some(last) if !lines.failed => Ok(last),
        _ => Err(CloudError::NotConfirmed { op }),
    }
}

#[derive(Default)]
struct Lines {
    count: usize,
    /// An error event was seen. Nothing of it is kept, and nothing later undoes it.
    failed: bool,
    last: Option<Event>,
}

impl Lines {
    fn take(&mut self, line: &[u8]) -> Result<(), BodyFail> {
        self.count += 1;
        if self.count > MAX_LINES {
            return Err(BodyFail::Invalid);
        }
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            return Ok(());
        }
        let event: Event = serde_json::from_slice(line)
            .ok()
            .and_then(wire::object)
            .ok_or(BodyFail::Invalid)?;
        if event.kind == "error" {
            self.failed = true;
        } else {
            self.last = Some(event);
        }
        Ok(())
    }
}

async fn read_lines<S, B, E>(stream: S, deadline: Instant) -> Result<Lines, BodyFail>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    let mut stream = pin!(stream);
    let mut lines = Lines::default();
    let mut line = Vec::new();
    let mut total = 0;
    let mut line_deadline = Instant::now() + LINE_TIMEOUT;
    loop {
        let chunk = timeout_at(line_deadline.min(deadline), stream.next())
            .await
            .map_err(|_| BodyFail::Invalid)?;
        let Some(chunk) = chunk else {
            break;
        };
        let chunk = chunk.map_err(|_| BodyFail::Cut)?;
        let chunk = chunk.as_ref();
        total += chunk.len();
        if total > MAX_STREAM {
            return Err(BodyFail::Invalid);
        }
        for piece in chunk.split_inclusive(|byte| *byte == b'\n') {
            line.extend_from_slice(piece);
            let complete = line.ends_with(b"\n");
            if line.len() - usize::from(complete) > MAX_LINE {
                return Err(BodyFail::Invalid);
            }
            if complete {
                lines.take(&line)?;
                line.clear();
                line_deadline = Instant::now() + LINE_TIMEOUT;
            }
        }
    }
    if !line.is_empty() {
        lines.take(&line)?;
    }
    Ok(lines)
}
