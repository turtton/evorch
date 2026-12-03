//! ProviderClient の各プロバイダ実装を提供します。

pub mod anthropic;
pub mod codex;
pub mod openai;
pub mod openai_compatible;

pub mod kimi_quota;
pub mod neuralwatt_quota;
pub mod opencode_go_quota;

mod api_key_quota;
pub use api_key_quota::ApiKeyQuotaWindow;

pub mod claude;
pub mod cursor;

// ADR 0048: resident Claude Agent SDK bridge. Not connected to routing yet.
#[cfg(target_os = "linux")]
pub mod claude_agent_sdk;
