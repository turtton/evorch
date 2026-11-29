//! Authenticated model discovery for the OpenCode Go and Neuralwatt endpoints.

use std::time::Duration;

use serde::Deserialize;

use super::Gateway;
use crate::http::build_http_client_without_redirects;
use crate::{ProviderAuth, ProviderError};

const CATALOG_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
struct ModelList {
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
    /// OpenCode Go: `chat`, `embedding`, `image`, `decision`, ...
    #[serde(default, rename = "type")]
    kind: Option<serde_json::Value>,
    /// Neuralwatt: `metadata.capabilities.task` is present only on non-text models.
    #[serde(default)]
    metadata: Option<serde_json::Value>,
}

impl ModelEntry {
    fn is_chat(&self, gateway: Gateway) -> bool {
        match gateway {
            Gateway::OpenCodeGo => self
                .kind
                .as_ref()
                .is_none_or(|kind| kind.as_str() == Some("chat")),
            Gateway::Neuralwatt => self
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.pointer("/capabilities/task"))
                .is_none_or(serde_json::Value::is_null),
        }
    }
}

/// Fetch the chat models the credential can use. The key is only ever sent to the
/// configured gateway; a failure is reported as is, never retried elsewhere.
pub(super) async fn list_chat_models(
    gateway: Gateway,
    base_url: &str,
    auth: &ProviderAuth,
) -> Result<Vec<String>, ProviderError> {
    let request = build_http_client_without_redirects(Some(CATALOG_TIMEOUT))?
        .get(gateway.models_url(base_url))
        .bearer_auth(&auth.api_key);
    let list: ModelList = crate::models::fetch_list(request).await?;
    Ok(list
        .data
        .into_iter()
        .filter(|entry| entry.is_chat(gateway))
        .map(|entry| entry.id)
        .collect())
}
