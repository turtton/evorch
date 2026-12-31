//! Calls a [`RemoteRoute`] runs somewhere else, and what the core does with their results.

use std::path::PathBuf;
use std::sync::Arc;

use event_bus::{Event, EventKind, ToolEvent};
use sandbox::Action;
use secret_guard::SecretRedactor;
use serde_json::Value;

use super::{
    ToolExecutionContext, ToolExecutor, completed_event_of, escape_completed, omit_output,
    workspace_boundary::isolate_output_artifact_at,
};
use crate::error::ToolError;
use crate::origin::ContentOrigin;
use crate::output::{
    FULL_CONTENT_BYTES, PREVIEW_BYTES, artifact_path, artifact_reference, exceeds_delivery_limit,
    limit_result,
};
use crate::remote_route::{RemoteResult, RemoteRoute, Route};
use crate::result::{ToolResult, redact_agent_text};
use crate::sanitize::escape_control_markers;
use crate::tool::Permissions;
use crate::tools::run_js::normalize::{READ_NOTE, unsaved_note_start};

const NOT_PREPARED: &str = "The cloud environment returned a result, but the core could not \
                            prepare it; the call is not sent again.";
const NOT_WHOLE: &str = "This call ran in the cloud environment, but run_js could not get its \
                         whole output or where it continues, so none of it is returned. It is \
                         not sent again.";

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
        // A call a run_js program made: it must not be handed a path of this machine.
        let child = self.parent_call_id.is_some();
        // Before the limit or the escaping can drop it or make another.
        let whole = take_whole(&mut result, child);
        result = limit_result(result);
        isolate_output_artifact_at(self.root.as_deref(), &mut result)?;
        let live = if child {
            let mut shown = result.clone();
            remove_core_artifact(&mut shown);
            self.event(&shown, true)
        } else {
            self.event(&result, true)
        };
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
        let omitted = unpublished || !self.deliverable(&result);
        if omitted {
            omit_output(&mut result);
            if let Some(note) = self.omission_note {
                result.content.push('\n');
                result.content.push_str(note);
            }
        }
        // Only the core's artifact is ever in the detail of an environment's result.
        let cut_by_core = omitted
            || result
                .detail
                .as_ref()
                .is_some_and(|detail| detail.get("output_artifact").is_some());
        if child {
            remove_core_artifact(&mut result);
        }
        if let Some(only) = &mut result.runtime_only {
            only.whole_text = None;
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
        if child {
            result = for_program(result, &self.tool_name, whole, cut_by_core);
        }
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

/// Takes the whole text the environment sent out of the result. It is returned for a program
/// only if it can be handed over as it is: nothing of it left out by redaction, and within the
/// ceiling after escaping.
fn take_whole(result: &mut ToolResult, child: bool) -> Option<String> {
    let whole = result.runtime_only.as_mut()?.whole_text.take()?;
    if !child {
        return None;
    }
    let safe = redact_agent_text(&SecretRedactor::from_env(), &whole);
    result.note_agent_redactions(safe.replacements > 0);
    if safe.omitted {
        return None;
    }
    let escaped = escape_control_markers(&safe.text);
    (escaped.len() <= FULL_CONTENT_BYTES).then_some(escaped)
}

/// Takes the artifact the core stored, and its reference, out of the result.
fn remove_core_artifact(result: &mut ToolResult) {
    let length = artifact_path(result).and_then(|path| {
        artifact_reference(&result.content)
            .filter(|reference| reference.contains(path))
            .map(str::len)
    });
    if let Some(length) = length {
        result.content.truncate(result.content.len() - length);
        if result.content.ends_with('\n') {
            result.content.pop();
        }
    }
    if let Some(detail) = result.detail.as_mut().and_then(Value::as_object_mut) {
        detail.remove("output_artifact");
    }
}

/// The result a program gets. A success it could take for the whole output, or could not
/// continue from, is a failure instead.
fn for_program(
    mut result: ToolResult,
    tool: &str,
    whole: Option<String>,
    cut_by_core: bool,
) -> ToolResult {
    if !result.agent_body_omitted()
        && let Some(whole) = whole
    {
        result.set_whole_text(whole);
    }
    if result.is_error {
        return result;
    }
    let lost = cut_by_core && result.whole_text().is_none();
    let broken_page = tool == "read" && result.images.is_empty() && !is_whole_page(&result);
    if !lost && !broken_page {
        return result;
    }
    let mut refused = ToolResult::error(NOT_WHOLE);
    refused.origin = result.origin;
    refused.note_agent_redactions(result.has_agent_redactions());
    refused
}

/// Whether `run_js` gets all of this `read` page, and both positions of the next one.
fn is_whole_page(result: &ToolResult) -> bool {
    let Some(detail) = &result.detail else {
        return false;
    };
    let Some(truncated) = detail.get("truncated").and_then(Value::as_bool) else {
        return false;
    };
    let text = result.whole_text().unwrap_or(&result.content);
    let continues = ["next_offset", "next_byte_offset"]
        .iter()
        .all(|key| detail.get(key).is_some_and(Value::is_u64))
        && text.contains(READ_NOTE);
    !result.agent_body_omitted()
        && (!truncated || continues)
        // Without a whole text `run_js` cuts from such a note on, footer included.
        && (result.whole_text().is_some() || unsaved_note_start(&result.content).is_none())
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
