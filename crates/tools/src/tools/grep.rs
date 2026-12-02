//! grep ツールの実装。
//!
//! 一致を `path:行番号:行` で path 順に返す。注記を含めて最大 200 行 / 8 KiB。
//! 検索は 60 秒で打ち切る。
//!
//! 検索対象は executor が境界確認で選んだ対象（`FileScope`）から開く。単一
//! ファイルは開いた FD から、ディレクトリはその FD を起点に一成分ずつ
//! シンボリックリンクを辿らずに開いて走査する。ignore 規則も同じ FD から読む。

mod search;
mod walk;

use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use regex::Regex;
use sandbox::pinned::{TargetKind, TargetSelection};

use self::search::{Flow, Hit, Mode, ScanError, Scanner};
use crate::error::ToolError;
use crate::executor::ToolExecutionContext;
use crate::file_scope::{FileScope, open_selected_with_ancestors};
use crate::result::ToolResult;
use crate::tool::{Permissions, Tool, ToolExecutionMode};

/// 正規表現でファイル内容を検索するツール。
#[derive(Debug, Clone, Default)]
pub struct Grep {
    #[cfg(test)]
    probe: Option<tests::Probe>,
}

const MAX_LINES: usize = 200;
const MAX_BYTES: usize = 8192;
const SUMMARY_RESERVE: usize = 64;

#[async_trait::async_trait]
impl Tool for Grep {
    fn name(&self) -> &'static str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search file contents at a path with a regular expression and return matching lines."
    }

    fn schema(&self) -> serde_json::Value {
        super::file_access::with_access_arguments(serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string" },
                "path": { "type": "string" }
            },
            "required": ["pattern", "path"],
            "additionalProperties": false
        }))
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Shared
    }

    async fn execute(&self, args: serde_json::Value) -> Result<ToolResult, ToolError> {
        self.run(args, &FileScope::Unrestricted).await
    }

    async fn execute_with_context(
        &self,
        ctx: &ToolExecutionContext,
        args: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        self.run(args, &ctx.file_scope).await
    }
}

/// Stops the blocking search when the call ends in any way: a result, the 60
/// second limit, a cancellation or the future being dropped.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// What the approved path turned out to be, with the directories of its region
/// above it when there are any whose ignore files apply.
struct Opened {
    target: sandbox::pinned::OpenedTarget,
    ancestors: Vec<sandbox::pinned::Ancestor>,
    location: std::path::PathBuf,
}

impl Grep {
    async fn run(
        &self,
        args: serde_json::Value,
        scope: &FileScope,
    ) -> Result<ToolResult, ToolError> {
        // スキーマ検証は ToolExecutor（wave 3）が担うため、ここでは生の引数から
        // 必要フィールドを取り出す。欠落時の InvalidArgs は直接呼び出しの防御。
        let pattern = string_arg(&args, "pattern")?;
        let path = string_arg(&args, "path")?;

        let regex = Regex::new(pattern).map_err(|error| ToolError::InvalidPattern {
            detail: error.to_string(),
        })?;

        let opened = open_path(scope, path)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let _stop = StopOnDrop(Arc::clone(&cancel));
        let shown = path.to_owned();
        #[cfg(test)]
        let probe = self.probe.clone();
        let search = tokio::task::spawn_blocking(move || match opened.target.kind() {
            TargetKind::File => search_file(opened, &shown, &regex, &cancel),
            TargetKind::Directory => {
                let walk = walk::Walk {
                    regex: &regex,
                    cancel: &cancel,
                    #[cfg(test)]
                    probe: probe.as_ref().map(|probe| probe.0.as_ref()),
                };
                search_directory(&walk, opened, &shown)
            }
            TargetKind::Other => Err(ToolError::NotAFile { path: shown }),
        });
        let finished = tokio::time::timeout(Duration::from_secs(60), search)
            .await
            .map_err(|_| ToolError::Timeout { timeout_ms: 60_000 })?;
        finished
            .map_err(|error| ToolError::Io {
                detail: format!("grep task failed: {error}"),
            })?
            .map(ToolResult::success)
    }
}

/// Opens the target the executor approved for `path`, without following a link.
/// Without a boundary the path is resolved once here and then opened the same
/// way, so the search itself never differs.
fn open_path(scope: &FileScope, path: &str) -> Result<Opened, ToolError> {
    let io = |error: std::io::Error| {
        if error.kind() == ErrorKind::NotFound {
            ToolError::PathNotFound {
                path: shown_path(path),
            }
        } else {
            io_error(error)
        }
    };
    let (target, ancestors, location) = match scope.referent("grep", Path::new(path))? {
        Some(selection) => {
            let (target, ancestors) = open_selected_with_ancestors(selection).map_err(io)?;
            // Only directories of the region that covers the target hold rules
            // that may be read; a target outside every region gets none.
            let ancestors = if selection.access().is_some() {
                ancestors
            } else {
                Vec::new()
            };
            (target, ancestors, selection.location())
        }
        None => {
            let resolved = Path::new(path).canonicalize().map_err(io)?;
            let selection =
                TargetSelection::select(&[], &resolved).ok_or_else(|| ToolError::InvalidArgs {
                    detail: "path must resolve to an absolute location".into(),
                })?;
            let target = selection.open().map_err(io)?;
            (target, Vec::new(), resolved)
        }
    };
    Ok(Opened {
        target,
        ancestors,
        location,
    })
}

fn shown_path(path: &str) -> String {
    let shown = if path.chars().nth(512).is_some() {
        secret_guard::redact_text_to_fixed_point(&secret_guard::SecretRedactor::from_env(), path)
            .text
    } else {
        path.to_owned()
    };
    shown.chars().take(512).collect()
}

fn search_file(
    opened: Opened,
    shown: &str,
    regex: &Regex,
    cancel: &AtomicBool,
) -> Result<String, ToolError> {
    let mut file = opened.target.into_file();
    let mut matches = Matches::default();
    let mut scanner = Scanner::new();
    scanner
        .scan(&mut file, regex, Mode::Whole, cancel, &mut |number, hit| {
            matches.add(shown, number, &hit);
            Flow::Continue
        })
        .map_err(scan_error)?;
    Ok(matches.finish(false))
}

fn search_directory(
    walk: &walk::Walk<'_>,
    opened: Opened,
    shown: &str,
) -> Result<String, ToolError> {
    let mut matches = Matches::default();
    let mut capped = false;
    walk.run(
        opened.target.into_fd(),
        &opened.location,
        &opened.ancestors,
        shown,
        &mut |path, number, hit| {
            if matches.add(path, number, &hit) {
                Flow::Continue
            } else {
                capped = true;
                Flow::Stop
            }
        },
    )
    .map_err(scan_error)?;
    Ok(matches.finish(capped))
}

fn scan_error(error: ScanError) -> ToolError {
    match error {
        ScanError::Cancelled => ToolError::Timeout { timeout_ms: 60_000 },
        ScanError::InvalidUtf8 => io_error(std::io::Error::new(
            ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )),
        ScanError::Io(error) => io_error(error),
    }
}

/// 引数オブジェクトから文字列型のフィールドを取り出す。
///
/// スキーマ適合は ToolExecutor（wave 3）が保証するため通常は失敗しない。直接
/// 呼び出しの場合の防御として `InvalidArgs` を返す。
fn string_arg<'a>(args: &'a serde_json::Value, key: &str) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| ToolError::InvalidArgs {
            detail: format!("引数 {key} は文字列である必要があります"),
        })
}

#[derive(Default)]
struct Matches {
    lines: Vec<(String, String)>,
    bytes: usize,
    omitted: usize,
}

impl Matches {
    /// Records a hit; `false` when it did not fit and was only counted.
    fn add(&mut self, path: &str, number: u64, hit: &Hit<'_>) -> bool {
        match hit {
            Hit::Line(text) => {
                self.push(path, &format!("{number}:{}", text.trim_end_matches('\r')))
            }
            Hit::TooLong => {
                self.omitted += 1;
                false
            }
        }
    }

    fn push(&mut self, path: &str, hit: &str) -> bool {
        let bytes = path.len() + 1 + hit.len() + 1;
        if self.omitted > 0
            || self.lines.len() == MAX_LINES
            || self.bytes + bytes > MAX_BYTES - SUMMARY_RESERVE
        {
            self.omitted += 1;
            return false;
        }
        self.bytes += bytes;
        self.lines.push((path.to_owned(), hit.to_owned()));
        true
    }

    fn finish(mut self, capped: bool) -> String {
        if self.omitted > 0 && self.lines.len() == MAX_LINES {
            self.lines.pop();
            self.omitted += 1;
        }
        self.lines.sort_by(|a, b| a.0.cmp(&b.0));
        let mut output = self
            .lines
            .iter()
            .map(|(path, hit)| format!("{path}:{hit}"))
            .collect::<Vec<_>>()
            .join("\n");
        if self.omitted > 0 {
            if !output.is_empty() {
                output.push('\n');
            }
            let qualifier = if capped { "at least " } else { "" };
            output.push_str(&format!(
                "[truncated: {qualifier}{} more lines]",
                self.omitted
            ));
        }
        output
    }
}

fn io_error(error: std::io::Error) -> ToolError {
    ToolError::Io {
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod tests;
