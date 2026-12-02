//! ファイルの新規作成と全文置換。部分置換には edit を使う。

use std::sync::Arc;

use crate::post_edit::{
    PostEditHook, PostEditInput, UnavailableReason, apply_post_edit, apply_unavailable, input_fits,
};

use std::path::Path;

use super::edit::{required_str, write_atomically, write_pinned};
use super::file_diff::{self, MAX_DIFF_INPUT_BYTES, PreviousError};
use crate::executor::ToolExecutionContext;
use crate::file_observation::{FileAccess, FileAccessObserver, report};
use crate::file_scope::FileScope;
use crate::{Permissions, Tool, ToolError, ToolExecutionMode, ToolResult};

/// UTF-8 ファイルを原子的に作成・上書きするツール。
#[derive(Clone, Default)]
pub struct Write {
    post_edit: Option<Arc<dyn PostEditHook>>,
}

// Preserve the existing hook-free value constructor as well as the type name.
#[allow(non_upper_case_globals)]
pub const Write: Write = Write { post_edit: None };

impl std::fmt::Debug for Write {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Write")
            .field("post_edit", &self.post_edit.is_some())
            .finish()
    }
}

impl Write {
    pub fn with_post_edit_hook(mut self, hook: Arc<dyn PostEditHook>) -> Self {
        self.post_edit = Some(hook);
        self
    }
}

#[async_trait::async_trait]
impl Tool for Write {
    fn name(&self) -> &'static str {
        "write"
    }

    fn description(&self) -> &str {
        "Create a UTF-8 file or replace its entire contents atomically using path and content. Prefer this over shell heredocs, redirection or scripts for writing files. The parent directory must already exist. Use edit for targeted replacements in an existing file."
    }

    fn schema(&self) -> serde_json::Value {
        super::file_access::with_access_arguments(serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" }
            },
            "required": ["path", "content"],
            "additionalProperties": false
        }))
    }

    /// 編集の承認分類は不変。追加検査のプロセス起動は executor が別途承認する。
    fn permissions(&self) -> Permissions {
        Permissions::read_write()
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Exclusive
    }

    async fn execute(&self, args: serde_json::Value) -> Result<ToolResult, ToolError> {
        self.run(args, &FileScope::Unrestricted, None).await
    }

    async fn execute_with_context(
        &self,
        ctx: &ToolExecutionContext,
        args: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        self.run(args, &ctx.file_scope, ctx.file_access_observer.as_deref())
            .await
    }
}

impl Write {
    async fn run(
        &self,
        args: serde_json::Value,
        scope: &FileScope,
        observer: Option<&dyn FileAccessObserver>,
    ) -> Result<ToolResult, ToolError> {
        let path = required_str(&args, "path")?;
        let content = required_str(&args, "content")?;
        // Under a file boundary the old contents and permissions are read from,
        // and the new file is put in place by, the directories the executor
        // approved for this path. A name that changed since is refused, which is
        // not the same as old contents that could not be read.
        let (before, mode) = match scope.referent("write", Path::new(path))? {
            Some(selection) => {
                let referent =
                    file_diff::read_referent(selection, Some(MAX_DIFF_INPUT_BYTES as u64))
                        .map_err(|error| ToolError::Io {
                            detail: format!(
                                "対象を安全に確定できないため、何も変更していません: {error}"
                            ),
                        })?;
                let before = referent.previous.map_err(|error| match error {
                    PreviousError::TooLarge => {
                        format!("previous file exceeds {MAX_DIFF_INPUT_BYTES} bytes")
                    }
                    PreviousError::Io(error) => {
                        format!("could not read previous contents: {error}")
                    }
                });
                (before, referent.mode)
            }
            None => (file_diff::read_previous(Path::new(path)), None),
        };
        match scope.entry("write", Path::new(path))? {
            Some(selection) => write_pinned(selection, content, mode)?,
            None => write_atomically(Path::new(path), content)?,
        }
        report(observer, FileAccess::Written(Path::new(path)));
        let output = match &before {
            Ok(previous) => file_diff::changed_file(path, previous.as_deref(), content),
            Err(reason) => format!("Wrote {path}; diff unavailable: {reason}"),
        };
        let mut result = ToolResult::success(output);
        if let Some(hook) = &self.post_edit {
            let previous = match before {
                Ok(previous) => previous,
                Err(reason) => {
                    apply_unavailable(
                        hook.as_ref(),
                        UnavailableReason::PreviousContentsUnavailable,
                        reason,
                        &mut result,
                    );
                    return Ok(result);
                }
            };
            if previous.as_deref() == Some(content) {
                return Ok(result);
            }
            if !input_fits(
                Path::new(path),
                &[previous.as_deref().unwrap_or_default(), content],
            ) {
                apply_unavailable(
                    hook.as_ref(),
                    UnavailableReason::InputTooLarge,
                    "checker input exceeds 2 MiB",
                    &mut result,
                );
                return Ok(result);
            }
            // Existing files use upstream Edit to protect unchanged old comments.
            let input = match previous {
                Some(previous) => PostEditInput {
                    tool_name: "Edit",
                    file_path: path.into(),
                    content: None,
                    old_string: Some(previous),
                    new_string: Some(content.to_owned()),
                    edits: None,
                },
                None => PostEditInput {
                    tool_name: "Write",
                    file_path: path.into(),
                    content: Some(content.to_owned()),
                    old_string: None,
                    new_string: None,
                    edits: None,
                },
            };
            apply_post_edit(hook.as_ref(), &input, &mut result).await;
        }
        Ok(result)
    }
}
