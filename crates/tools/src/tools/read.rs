//! 行範囲を指定できる UTF-8 ファイル読み取り。本文と読み取りバッファに上限を設ける。

use std::io::{BufRead, BufReader, ErrorKind, Read as IoRead};

use secret_guard::{SecretRedactor, json_redacted, project_window};

use crate::error::ToolError;
use crate::executor::ToolExecutionContext;
use crate::file_observation::{FileAccess, FileAccessObserver, report};
use crate::result::{ProducerRedactions, ToolResult};
use crate::tool::{Permissions, Tool, ToolExecutionMode};

#[cfg(test)]
mod projection_tests;

pub const MAX_READ_LINES: u64 = 300;
pub const MAX_READ_BYTES: usize = 16 * 1024;

/// ファイルを読み取るツール。
#[derive(Debug, Clone, Copy)]
pub struct Read;

#[async_trait::async_trait]
impl Tool for Read {
    fn name(&self) -> &'static str {
        "read"
    }

    fn description(&self) -> &str {
        "Read a bounded range of a UTF-8 file. Prefer this over shell cat. offset is a 1-based line number; limit defaults to 300 lines (maximum 300). Returns at most 16 KiB of file text and continuation arguments when truncated. byte_offset continues within an oversized line. Use the returned offset and byte_offset together to read the next range. A .png, .jpg/.jpeg, .gif or .webp file (up to 3.75 MiB, longest side 8000 px) is returned as an image instead; range arguments are ignored."
    }

    fn schema(&self) -> serde_json::Value {
        super::file_access::with_access_arguments(serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "offset": { "type": "integer", "minimum": 1, "description": "First line to read (1-based; default 1)." },
                "limit": { "type": "integer", "minimum": 1, "description": "Maximum lines to return (default 300; larger values are capped at 300)." },
                "byte_offset": { "type": "integer", "minimum": 0, "description": "Bytes to skip within the selected line (default 0). Use the continuation value returned for a long line; must be a UTF-8 boundary." }
            },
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
        self.run(args, None).await
    }

    async fn execute_with_context(
        &self,
        ctx: &ToolExecutionContext,
        args: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        self.run(args, ctx.file_access_observer.as_deref()).await
    }
}

impl Read {
    /// Reads a range, then tells `observer` the file was read when the read succeeded.
    async fn run(
        &self,
        args: serde_json::Value,
        observer: Option<&dyn FileAccessObserver>,
    ) -> Result<ToolResult, ToolError> {
        // 直接呼び出しでも別名は executor と同じ規則で path に畳む（異なる値は拒否）。
        let mut args = args;
        crate::path_args::canonicalize_path_aliases(self.name(), &mut args)?;
        // キーの存在はここで検証し、スキーマの一般エラーではなく修正可能なヒントを返す。
        let Some(path) = args.get("path").and_then(serde_json::Value::as_str) else {
            return Err(ToolError::InvalidArgs {
                detail: "引数 path は文字列である必要があります".to_string(),
            });
        };
        let offset = unsigned_arg(&args, "offset", 1, 1)?;
        let limit = unsigned_arg(&args, "limit", MAX_READ_LINES, 1)?.min(MAX_READ_LINES);
        let byte_offset = unsigned_arg(&args, "byte_offset", 0, 0)?;
        let path = path.to_owned();
        let read_path = path.clone();
        // 大きなファイルの offset 探索は async executor を塞がない。
        let result = tokio::task::spawn_blocking(move || {
            match crate::image::ImageFormat::from_extension(std::path::Path::new(&read_path)) {
                Some(format) => read_image(&read_path, format),
                None => read_range(&read_path, offset, limit, byte_offset),
            }
        })
        .await
        .map_err(|error| ToolError::Io {
            detail: format!("read task failed: {error}"),
        })??;
        if !result.is_error {
            report(observer, FileAccess::Read(std::path::Path::new(&path)));
        }
        Ok(result)
    }
}

fn unsigned_arg(
    args: &serde_json::Value,
    key: &str,
    default: u64,
    minimum: u64,
) -> Result<u64, ToolError> {
    match args.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .filter(|value| *value >= minimum)
            .ok_or_else(|| ToolError::InvalidArgs {
                detail: format!("{key} must be an integer >= {minimum}"),
            }),
    }
}

fn file_metadata(path: &str) -> Result<std::fs::Metadata, ToolError> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            ToolError::PathNotFound {
                path: path.to_owned(),
            }
        } else {
            io_error(path, error)
        }
    })?;
    if !metadata.is_file() {
        return Err(ToolError::NotAFile {
            path: path.to_owned(),
        });
    }
    Ok(metadata)
}

fn read_image(path: &str, format: crate::image::ImageFormat) -> Result<ToolResult, ToolError> {
    let metadata = file_metadata(path)?;
    let limit = crate::image::MAX_IMAGE_BYTES;
    if metadata.len() > limit as u64 {
        return Ok(ToolResult::error(format!(
            "{path} is {} bytes; images are limited to {limit} bytes. Save a smaller or downscaled copy and read that instead.",
            metadata.len()
        )));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(limit as u64 + 1).read_to_end(&mut bytes))
        .map_err(|error| io_error(path, error))?;
    let checked = match crate::image::check(format, &bytes) {
        Ok(checked) => checked,
        Err(reason) => return Ok(ToolResult::error(format!("{path}: {reason}"))),
    };
    let detail = serde_json::json!({
        "path": path,
        "media_type": checked.format.media_type(),
        "width": checked.width,
        "height": checked.height,
        "bytes": checked.bytes,
    });
    Ok(
        ToolResult::success(format!("Image {path} ({})", checked.summary()))
            .with_detail(detail)
            .with_image(checked.into_tool_image(Some(path.into()))),
    )
}

fn read_range(
    path: &str,
    offset: u64,
    limit: u64,
    byte_offset: u64,
) -> Result<ToolResult, ToolError> {
    file_metadata(path)?;
    let file = std::fs::File::open(path).map_err(|error| io_error(path, error))?;
    let mut reader = BufReader::new(file);
    // read_until / lines は巨大な 1 行を丸ごと確保するため使わない。
    for _ in 1..offset {
        if !skip_line(&mut reader).map_err(|error| io_error(path, error))? {
            break;
        }
    }
    skip_line_bytes(&mut reader, byte_offset).map_err(|error| io_error(path, error))?;

    // UTF-8 の最大 4 バイト文字と、続きの存在判定に必要な先読みだけを確保する。
    let mut bytes = Vec::with_capacity(MAX_READ_BYTES + 4);
    reader
        .take((MAX_READ_BYTES + 4) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| io_error(path, error))?;
    let line_end = bytes
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'\n')
        .nth((limit - 1) as usize)
        .map(|(index, _)| index + 1)
        .unwrap_or(bytes.len());
    let mut end = line_end.min(MAX_READ_BYTES);
    match std::str::from_utf8(&bytes[..end]) {
        Ok(_) => {}
        Err(error) if error.error_len().is_none() && end < bytes.len() => {
            end = error.valid_up_to();
        }
        Err(error) => {
            return Err(io_error(
                path,
                std::io::Error::new(ErrorKind::InvalidData, error),
            ));
        }
    }
    let truncated = end < bytes.len();
    let selected = &bytes[..end];
    let newline_count = selected.iter().filter(|byte| **byte == b'\n').count() as u64;
    let next_offset = offset.saturating_add(newline_count);
    let next_byte_offset = selected
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map(|index| (end - index - 1) as u64)
        .unwrap_or_else(|| byte_offset.saturating_add(end as u64));
    let mut content = String::from_utf8(selected.to_vec())
        .map_err(|error| io_error(path, std::io::Error::new(ErrorKind::InvalidData, error)))?;
    let mut notes = ProducerRedactions::default();
    if truncated {
        let redactor = SecretRedactor::from_env();
        let lookahead = &bytes[end..];
        let right = std::str::from_utf8(lookahead).unwrap_or_else(|error| {
            // Ignore everything after the first invalid or incomplete character.
            // The bytes selected for display were already validated separately.
            std::str::from_utf8(&lookahead[..error.valid_up_to()]).expect("valid UTF-8 prefix")
        });
        content = notes.text(project_window(&redactor, "", &content, right));
        let display_line_end = content
            .match_indices('\n')
            .nth((limit - 1) as usize)
            .map_or(content.len(), |(index, _)| index + 1);
        content.truncate(content.floor_char_boundary(display_line_end.min(MAX_READ_BYTES)));

        let next = serde_json::json!({"path": path, "offset": next_offset, "byte_offset": next_byte_offset, "limit": limit});
        let next = notes.text(json_redacted(&redactor, &next));
        content.push_str(&format!("\n\n[Output truncated (range limit: {limit} lines / {MAX_READ_BYTES} bytes). Continue with read({next}).]"));
    }
    let mut result = ToolResult::success(content).with_detail(serde_json::json!({
        "path": path,
        "offset": offset,
        "byte_offset": byte_offset,
        "bytes_returned": end,
        "truncated": truncated,
        "next_offset": truncated.then_some(next_offset),
        "next_byte_offset": truncated.then_some(next_byte_offset)
    }));
    notes.apply(&mut result);
    Ok(result)
}

/// 改行までを定数メモリで捨てる。EOF なら false。
fn skip_line(reader: &mut impl BufRead) -> std::io::Result<bool> {
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(false);
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let consumed = newline.map(|index| index + 1).unwrap_or(buffer.len());
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

fn skip_line_bytes(reader: &mut impl BufRead, mut remaining: u64) -> std::io::Result<()> {
    while remaining > 0 {
        let buffer = reader.fill_buf()?;
        let consumed = remaining.min(buffer.len() as u64) as usize;
        if consumed == 0 || buffer[..consumed].contains(&b'\n') {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "byte_offset extends beyond the selected line",
            ));
        }
        reader.consume(consumed);
        remaining -= consumed as u64;
    }
    Ok(())
}

fn io_error(path: &str, error: std::io::Error) -> ToolError {
    ToolError::Io {
        detail: format!("{path} の読み取りに失敗しました: {error}"),
    }
}
