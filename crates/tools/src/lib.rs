//! ツールレイヤの実装クレート。
//!
//! LLM エージェントが呼び出す標準ツール（read / write / edit / apply_patch / grep / shell /
//! git_diff）の定義、引数スキーマ、権限モデル、出力サニタイズ、そして実行の窓口である
//! ToolExecutor を提供する。web_search / web_fetch は
//! [`executor::ToolExecutor::with_web_tools`] で追加登録する。
//! 各ツールは [`tool::Tool`] トレイトを実装し、引数の
//! スキーマ検証と結果の正規化（制御マーカのエスケープ）は [`executor::ToolExecutor`]
//! が担う（ADR 0008）。

pub mod error;
pub mod executor;
pub mod file_observation;
pub mod file_scope;
pub mod image;
pub mod lsp;
pub mod mcp;
pub mod network_guard;
pub mod origin;
pub mod output;
mod output_context;
mod patch_fs;
mod path_args;
#[cfg(test)]
mod physical_window_tests;
pub mod post_edit;
pub mod result;
pub mod sanitize;
pub(crate) mod schema;
pub mod search;
mod shell_handles;
mod shell_jobs;
#[cfg(all(test, unix))]
mod test_fifo;
#[cfg(all(test, windows))]
fn test_symlink(
    target: impl AsRef<std::path::Path>,
    link: impl AsRef<std::path::Path>,
) -> std::io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let target = target.as_ref();
    let link = link.as_ref();
    if link.parent().unwrap().join(target).is_dir() {
        symlink_dir(target, link)
    } else {
        symlink_file(target, link)
    }
}
pub use shell_jobs::{ShellJobIdentity, ShellJobResult, ShellJobSnapshot, ShellJobState};
pub mod tool;
pub mod tools;
pub mod video;

pub use error::ToolError;
pub use executor::{ToolExecutionContext, ToolExecutor};
pub use file_observation::{FileAccess, FileAccessObserver};
pub use network_guard::{
    DnsResolver, GuardedResponse, MAX_REDIRECTS, MAX_RESPONSE_BYTES, NetworkGuard,
    NetworkGuardError,
};
pub use origin::{ContentOrigin, derive_content_origin};
pub use result::{CutOffTold, Progress, RuntimeOnly, ToolImage, ToolResult, ToolVideo};
pub use sanitize::escape_control_markers;
pub use search::{
    ExaKeylessProvider, McpToolSuccess, McpTransport, NetworkGuardMcpTransport,
    NetworkGuardResponsesTransport, OpenAiResponsesProvider, OpenAiSearchCredential,
    ResponsesTransport, SearchError, SearchOptions, SearchProvider, SearchResults,
    TavilyKeylessProvider, count_search_results,
};
pub use shell_handles::{MAX_RESTORED_HANDLE_FLOOR, set_shell_job_handle_dir};
pub use tool::{BuiltinTool, Permissions, Tool, ToolExecutionMode};
pub use tools::run_js::{ChildCall, ChildOutcome, RunJsHost};
pub use tools::{
    ApplyPatch, BROWSER_TOOL_NAMES, BrowserTool, BrowserToolOptions, CodeSymbols, Edit, GitDiff,
    Grep, GuardPolicy, Read, RunJs, Shell, WebFetch, WebSearch, Write, browser_tools,
};

/// Side-effect-free identity of the compiled standard tools; not an effective run catalog.
pub mod compiled_catalog;

#[cfg(windows)]
mod windows;
