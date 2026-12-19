//! The HTTP boundary of the API-key Anthropic client.

use std::pin::Pin;

use bytes::Bytes;
use futures_core::Stream;
use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::ProviderError;
use crate::http::{map_request_error, map_response_error};

pub(super) enum PreparedRequest {
    Api(reqwest::Client, reqwest::Request),
}

impl PreparedRequest {
    pub fn api(builder: reqwest::RequestBuilder) -> Result<Self, ProviderError> {
        let (client, request) = builder.build_split();
        Ok(Self::Api(client, request.map_err(map_request_error)?))
    }

    pub async fn execute(self) -> Result<HttpResponse, ProviderError> {
        let Self::Api(client, request) = self;
        client
            .execute(request)
            .await
            .map(HttpResponse::Api)
            .map_err(map_request_error)
    }
}

pub(super) enum HttpResponse {
    Api(reqwest::Response),
}

impl HttpResponse {
    pub fn status(&self) -> u16 {
        let Self::Api(response) = self;
        response.status().as_u16()
    }

    pub fn retry_after(&self) -> Option<std::time::Duration> {
        let Self::Api(response) = self;
        response
            .headers()
            .get(reqwest::header::RETRY_AFTER)?
            .to_str()
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
            .map(std::time::Duration::from_secs)
    }

    pub fn is_success(&self) -> bool {
        let Self::Api(response) = self;
        response.status().is_success()
    }

    /// The raw body is kept: structured-output and context-window classification parse it.
    pub async fn error(self) -> ProviderError {
        let Self::Api(response) = self;
        map_response_error(response).await
    }

    pub async fn json<T: DeserializeOwned>(self) -> Result<T, ProviderError> {
        let Self::Api(response) = self;
        response
            .json()
            .await
            .map_err(|error| ProviderError::InvalidJson {
                detail: error.to_string(),
            })
    }

    pub async fn bounded_json(self) -> Result<Value, ProviderError> {
        let Self::Api(response) = self;
        bounded_json(response).await.map_err(|()| invalid_models())
    }

    pub fn bytes_stream(self) -> Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send>> {
        let Self::Api(response) = self;
        Box::pin(
            response
                .bytes_stream()
                .map(|chunk| chunk.map_err(map_request_error)),
        )
    }
}

/// Reads a JSON body of at most 1 MiB; anything longer or not JSON is an error.
async fn bounded_json(mut response: reqwest::Response) -> Result<Value, ()> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if bytes.len().saturating_add(chunk.len()) > 1024 * 1024 {
            return Err(());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| ())
}

fn invalid_models() -> ProviderError {
    ProviderError::InvalidJson {
        detail: "invalid Anthropic models response".into(),
    }
}
