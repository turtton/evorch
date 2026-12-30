//! The seam through which a run sends some of its tool calls somewhere else (ADR 0056 §10).
//!
//! A [`ToolExecutor`](crate::ToolExecutor) has no route unless one is installed on its
//! run-local fork; without one every call runs as before.

use async_trait::async_trait;

use crate::error::ToolError;
use crate::executor::ToolExecutionContext;
use crate::result::ToolResult;
use crate::tool::Permissions;

/// Where one call goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// The core runs it, as without a route.
    Core,
    /// [`RemoteRoute::call`] runs it. No path of the call is resolved or checked here.
    Remote,
    /// Nothing runs it; the reason is what the call is told.
    Refused(String),
}

/// What a remote call returned.
#[derive(Debug, Clone)]
pub struct RemoteResult {
    /// The result. Its content is untrusted.
    pub result: ToolResult,
    /// A fixed sentence that stays with the call even when the output cannot be kept,
    /// such as that the call has not been proven stopped.
    pub omission_note: Option<&'static str>,
}

#[async_trait]
pub trait RemoteRoute: Send + Sync {
    /// `child` says that another tool call (a `run_js` program) made this one.
    fn route(&self, tool: &str, permissions: &Permissions, child: bool) -> Route;

    /// Runs a call routed [`Route::Remote`]. `args` are the schema-validated arguments as
    /// the model gave them.
    async fn call(
        &self,
        ctx: &ToolExecutionContext,
        tool: &str,
        call_id: &str,
        args: serde_json::Value,
    ) -> Result<RemoteResult, ToolError>;
}
