//! Calls a [`RemoteRoute`] runs somewhere else, and what the core does with their results.

use std::path::PathBuf;
use std::sync::Arc;

use event_bus::{Event, EventKind, ToolEvent};
use sandbox::Action;

use super::{
    ToolExecutionContext, ToolExecutor, completed_event_of, escape_completed, omit_output,
    workspace_boundary::isolate_output_artifact_at,
};
use crate::error::ToolError;
use crate::origin::ContentOrigin;
use crate::output::{PREVIEW_BYTES, artifact_path, exceeds_delivery_limit, limit_result};
use crate::remote_route::{RemoteResult, RemoteRoute, Route};
use crate::result::ToolResult;
use crate::tool::Permissions;

const NOT_PREPARED: &str = "The cloud environment returned a result, but the core could not \
                            prepare it; the call is not sent again.";

/// The approval of a remote call: the environment is the isolation, so nothing is asked,
/// and a denial of the policy still holds.
pub(super) fn action(action: Action) -> Action {
    match action {
        Action::Deny => Action::Deny,
        Action::Proceed | Action::AskFirst | Action::AskOnFailure => Action::Proceed,
    }
}

impl ToolExecutor {
    /// Send the calls `route` names elsewhere. For a run-local fork only; its own forks
    /// keep the route.
    #[must_use]
    pub fn with_remote_route(mut self, route: Arc<dyn RemoteRoute>) -> Self {
        self.remote = Some(route);
        self
    }

    pub(super) fn route(
        &self,
        tool_name: &str,
        permissions: &Permissions,
        ctx: &ToolExecutionContext,
    ) -> Route {
        self.remote.as_ref().map_or(Route::Core, |remote| {
            remote.route(tool_name, permissions, ctx.parent_call_id.is_some())
        })
    }

    /// The call of a [`Route::Remote`], after its ToolStarted. The result gets the same
    /// limiting, isolation and escaping as a local one, but on a blocking thread, because an
    /// environment can return more than is delivered and storing that is file I/O.
    pub(super) async fn execute_remote(
        &self,
        ctx: &ToolExecutionContext,
        tool_name: &str,
        call_id: &str,
        args: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        let returned = match &self.remote {
            Some(remote) => remote.call(ctx, tool_name, call_id, args).await,
            None => return self.deny(ctx, tool_name, call_id, "no remote route"),
        };
        let RemoteResult {
            result,
            omission_note,
        } = match returned {
            Ok(returned) => returned,
            Err(error) => {
                self.emit_completed(ctx, tool_name, call_id, Err(&error));
                return Err(error);
            }
        };
        let post = PostProcessing {
            root: self.workspace_boundary_root(),
            run_id: ctx.run_id.clone(),
            parent_call_id: ctx.parent_call_id.clone(),
            tool_name: tool_name.to_owned(),
            call_id: call_id.to_owned(),
            omission_note,
        };
        // A dropped caller publishes nothing: the events leave from here, after the await.
        let error = match tokio::task::spawn_blocking(move || post.run(result)).await {
            Ok(Ok(prepared)) => {
                match prepared.persisted {
                    Some(persisted) => {
                        self.event_bus
                            .emit_with_persistence_copy(prepared.live, persisted);
                    }
                    None => {
                        self.event_bus.emit(prepared.live);
                    }
                }
                return Ok(prepared.result);
            }
            Ok(Err(error)) => error,
            Err(_) => ToolError::Io {
                detail: NOT_PREPARED.into(),
            },
        };
        let error = match omission_note {
            Some(note) => {
                let body = match &error {
                    ToolError::Io { detail } => detail.clone(),
                    other => other.agent_message(),
                };
                ToolError::Io {
                    detail: format!("{body}\n{note}"),
                }
            }
            None => error,
        };
        self.emit_completed(ctx, tool_name, call_id, Err(&error));
        Err(error)
    }
}

struct PostProcessing {
    root: Option<PathBuf>,
    run_id: String,
    parent_call_id: Option<String>,
    tool_name: String,
    call_id: String,
    omission_note: Option<&'static str>,
}

struct Prepared {
    result: ToolResult,
    live: Event,
    /// Only when it differs from what is delivered live.
    persisted: Option<EventKind>,
}

impl PostProcessing {
    /// Synchronous file I/O. Publishes nothing.
    fn run(self, mut result: ToolResult) -> Result<Prepared, ToolError> {
        #[cfg(test)]
        faults::before_processing(&self.call_id)?;
        result.origin = ContentOrigin::RepositoryUntrusted;
        result = limit_result(result);
        isolate_output_artifact_at(self.root.as_deref(), &mut result)?;
        let live = self.event(&result, true);
        let published = artifact_path(&result).map(str::to_owned);
        result = result.prepare_for_executor();
        escape_completed(&mut result, false);
        result = result.prepare_for_executor();
        // Escaping can grow the body without a redaction to make `prepare` look again.
        if exceeds_delivery_limit(&result) {
            result = limit_result(result);
            result.use_agent_capture();
        }
        let unpublished = artifact_path(&result) != published.as_deref()
            && isolate_output_artifact_at(self.root.as_deref(), &mut result).is_err();
        // Later preparation for the history must find nothing to do: it runs on an async
        // thread, where storing an artifact is not allowed.
        if unpublished || !self.deliverable(&result) {
            omit_output(&mut result);
            if let Some(note) = self.omission_note {
                result.content.push('\n');
                result.content.push_str(note);
            }
        }
        let persisted = self.event(&result, false);
        let oversized = matches!(
            &live.kind,
            EventKind::Tool(ToolEvent::ToolCompleted { output: Some(output), .. })
                if crate::output::exceeds_result_limit(output)
        );
        let (live, persisted) = if oversized {
            (persisted, None)
        } else {
            let persisted = (live.kind != persisted.kind).then_some(persisted.kind);
            (live, persisted)
        };
        Ok(Prepared {
            result,
            live,
            persisted,
        })
    }

    fn event(&self, result: &ToolResult, live: bool) -> Event {
        completed_event_of(
            &self.run_id,
            self.parent_call_id.as_deref(),
            &self.tool_name,
            &self.call_id,
            Ok(result),
            live,
        )
    }

    fn deliverable(&self, result: &ToolResult) -> bool {
        #[cfg(test)]
        if faults::rejects(&self.call_id) {
            return false;
        }
        let mut checked = result.clone();
        checked.redact_for_agent();
        checked.content == result.content
            && checked.detail == result.detail
            && !exceeds_delivery_limit(result)
            && result
                .detail
                .as_ref()
                .is_none_or(|detail| detail.to_string().len() <= PREVIEW_BYTES)
    }
}

/// Failures a test arranges for one call id.
#[cfg(test)]
pub(super) mod faults {
    use std::collections::HashMap;
    use std::sync::{Mutex, PoisonError};

    use crate::error::ToolError;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Fault {
        /// The first publication of the artifact fails.
        Isolate,
        Panic,
        /// The finished result does not pass the last check.
        Reject,
    }

    static FAULTS: Mutex<Option<HashMap<String, Fault>>> = Mutex::new(None);

    pub(crate) fn arm(call_id: &str, fault: Fault) {
        FAULTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_default()
            .insert(call_id.to_owned(), fault);
    }

    fn armed(call_id: &str) -> Option<Fault> {
        FAULTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|faults| faults.get(call_id).copied())
    }

    pub(super) fn before_processing(call_id: &str) -> Result<(), ToolError> {
        match armed(call_id) {
            Some(Fault::Isolate) => Err(ToolError::Io {
                detail: "the artifact cannot be published".into(),
            }),
            Some(Fault::Panic) => panic!("arranged failure of the blocking task"),
            Some(Fault::Reject) | None => Ok(()),
        }
    }

    pub(super) fn rejects(call_id: &str) -> bool {
        armed(call_id) == Some(Fault::Reject)
    }
}
