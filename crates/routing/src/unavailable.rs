//! 起動材料が足りない backend の代役 client。
//!
//! 既定が `agent-sdk` の `anthropic-subscription` profile に専用 profile の設定がなくても、設定全体や
//! core の起動、他の run を止めない。その backend を使う run の推論要求だけが理由付きで失敗する。
//! 旧 token の転用・native や API key への暗黙の fallback・子プロセスの起動はしない。

use async_trait::async_trait;
use providers::{
    ChatRequest, ChatResponse, DeltaStream, ProviderAuth, ProviderCapabilities, ProviderClient,
    ProviderError,
};

/// 常に同じ理由で推論を断る client。モデル一覧は設定済みの ID を返し、通信しない。
pub struct UnavailableClient {
    reason: String,
    needs_setup: bool,
    models: Vec<String>,
    capabilities: ProviderCapabilities,
}

impl UnavailableClient {
    /// `reason` で断る client。`models` は設定済みのモデル ID、`capabilities` は代役先の対応機能。
    pub fn new(reason: String, models: Vec<String>, capabilities: ProviderCapabilities) -> Self {
        Self {
            reason,
            needs_setup: false,
            models,
            capabilities,
        }
    }

    /// A client of a backend the user has not set up (as opposed to one that failed to build):
    /// [`ProviderClient::setup_readiness`] says so, so a run that would use it is refused before it
    /// starts and is not treated as a transient failure.
    pub fn not_set_up(
        reason: String,
        models: Vec<String>,
        capabilities: ProviderCapabilities,
    ) -> Self {
        Self {
            needs_setup: true,
            ..Self::new(reason, models, capabilities)
        }
    }

    fn refusal(&self) -> ProviderError {
        ProviderError::Request(if self.needs_setup {
            event_bus::setup_required::run_refusal(&self.reason)
        } else {
            self.reason.clone()
        })
    }
}

#[async_trait]
impl ProviderClient for UnavailableClient {
    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities
    }

    fn setup_readiness(&self) -> Result<(), providers::SetupProblem> {
        if self.needs_setup {
            return Err(providers::SetupProblem {
                reason: self.reason.clone(),
            });
        }
        Ok(())
    }

    fn retry_policy(&self) -> providers::RetryPolicy {
        providers::RetryPolicy::no_retry()
    }

    async fn list_models(
        &self,
        _auth: &ProviderAuth,
    ) -> Result<Option<Vec<String>>, ProviderError> {
        Ok(Some(self.models.clone()))
    }

    async fn send(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        Err(self.refusal())
    }

    async fn stream(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        Err(self.refusal())
    }
}
