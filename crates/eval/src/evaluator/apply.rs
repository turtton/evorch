use std::path::PathBuf;
use std::sync::Arc;

use config::binding_change::prepare_overlay;
use serde::Deserialize;
use serde_json::{Value, json};
use tools::{Permissions, Tool, ToolError, ToolExecutionContext, ToolResult};

use super::{EvaluatorHost, Shared, parse};
use crate::metrics;
use crate::runner;

const DIFF_CHARS: usize = 6_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyArgs {
    overlay: String,
}

struct Change {
    path: PathBuf,
    before: String,
    after: String,
    sections: Vec<String>,
    overridden: Vec<String>,
}

/// The write of an approved change to the user configuration and the reload after it, under
/// [`EvaluatorHost::config_writer`] (#1750): no settings save of this core lands between the
/// compare, the write and the reload. Called only after the approval, so the lock never waits
/// on a person; the owned guard lives in the blocking closure, so a dropped call keeps it until
/// its reload ends.
///
/// # Errors
/// The commit failed, or the blocking task did not finish.
pub async fn commit_and_reload<T: Send + 'static>(
    host: Arc<dyn EvaluatorHost>,
    commit: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<(T, Result<(), String>), String> {
    let writer = match host.config_writer() {
        Some(writer) => Some(writer.lock_owned().await),
        None => None,
    };
    tokio::task::spawn_blocking(move || {
        let _writer = writer;
        let written = commit()?;
        Ok((written, host.reload_config()))
    })
    .await
    .map_err(|error| error.to_string())?
}

fn diff(change: &Change) -> String {
    let name = change.path.display().to_string();
    similar::TextDiff::from_lines(&change.before, &change.after)
        .unified_diff()
        .context_radius(3)
        .header(&name, &name)
        .to_string()
}

fn summary(change: &Change, diff: &str) -> String {
    let mut text = format!(
        "Apply the adopted configuration to {} ({}).\n\n{diff}",
        change.path.display(),
        change.sections.join(", ")
    );
    if !change.overridden.is_empty() {
        text.push_str(&format!(
            "\nAn included file still overrides {}, so that part will not take effect.\n",
            change.overridden.join(", ")
        ));
    }
    text
}

pub(super) struct ApplyConfig(pub(super) Arc<Shared>);

#[async_trait::async_trait]
impl Tool for ApplyConfig {
    fn fixed_host_description(&self) -> bool {
        true
    }
    fn name(&self) -> &'static str {
        "eval_apply_config"
    }

    fn description(&self) -> &'static str {
        "Write an adopted overlay into the user's config.toml through the settings savers. The user is shown the change as a diff and must approve; the call waits for that answer. Only agents, routing and role_profiles.<name>.agents / routing can be applied, for profiles that already exist."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "overlay": {"type": "string", "minLength": 1, "description": "The overlay as TOML, typically the evaluated candidate."},
            },
            "required": ["overlay"],
            "additionalProperties": false,
        })
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_write()
    }

    async fn execute(&self, _args: Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::error("eval_apply_config needs the calling run"))
    }

    async fn execute_with_context(
        &self,
        ctx: &ToolExecutionContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let ApplyArgs { overlay: text } = parse(args)?;
        let user = self.0.context.user_config_dir.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            let (overlay, section) = runner::parse_overlay(&text, Some(&user))
                .map_err(|error| format!("the overlay is unusable: {error}"))?;
            // Applying the rest of it would apply something else than was evaluated.
            if section.is_some() {
                return Err(
                    "`eval_candidate` is evaluation-only (it replaces prompt bodies for \
                     an evaluation) and cannot be applied; apply the agents/routing part alone"
                        .to_owned(),
                );
            }
            prepare_overlay(&user, &overlay, crate::safe::quoted)
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|prepared| prepared);
        let prepared = match prepared {
            Ok(Some(prepared)) => prepared,
            Ok(None) => {
                return Ok(crate::safe::success(
                    &json!({"changed": false, "note": "the user configuration already holds this overlay"}),
                ));
            }
            Err(message) => return Ok(ToolResult::error(message)),
        };
        let mut change = Change {
            path: prepared.prepared.path().to_owned(),
            before: prepared.prepared.before().to_owned(),
            after: prepared.prepared.text().to_owned(),
            sections: prepared.sections(),
            overridden: prepared.overridden(),
        };
        let diff = diff(&change);
        match super::ask(&self.0, ctx, summary(&change, &diff)).await {
            Ok(()) => {}
            Err(super::ApprovalFailure::Declined(declined)) => {
                return Ok(ToolResult::error(format!(
                    "{declined}; nothing was written"
                )));
            }
            Err(super::ApprovalFailure::Shutdown(error)) => return Err(error),
        }
        let user = self.0.context.user_config_dir.clone();
        let (overridden, reloaded) =
            match commit_and_reload(Arc::clone(&self.0.context.host), move || {
                prepared.commit_approved(&user)
            })
            .await
            {
                Ok(done) => done,
                Err(message) => return Ok(ToolResult::error(message)),
            };
        change.overridden = overridden;
        let note = match &reloaded {
            Ok(()) => {
                "The models were recomposed as after a settings save, so runs use the new bindings from their next model request."
            }
            Err(_) => {
                "The models could not be recomposed; the change applies after the GUI restarts or the settings are saved again."
            }
        };
        Ok(crate::safe::success(&json!({
            "changed": true,
            "written": change.path,
            "sections": change.sections,
            "diff": metrics::clip(&diff, DIFF_CHARS),
            "overridden_by_included_files": change.overridden,
            "reload_error": reloaded.err(),
            "note": format!("{note} A project's .agents/evorch/config.toml role_profile selection still decides which profile a project uses."),
        })))
    }
}
