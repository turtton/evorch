//! 行範囲を指定できる UTF-8 ファイル読み取り。本文と読み取りバッファに上限を設ける。

use std::io::{BufRead, BufReader, ErrorKind, Read as IoRead};

use secret_guard::{SecretRedactor, json_redacted};

use crate::error::ToolError;
use sandbox::pinned::TargetKind;

use crate::executor::ToolExecutionContext;
use crate::file_observation::{FileAccess, FileAccessObserver, report};
use crate::file_scope::{FileScope, open_selected};
use crate::result::{ProducerRedactions, ToolResult};
use crate::tool::{Permissions, Tool, ToolExecutionMode};

#[cfg(test)]
mod projection_tests;

pub const MAX_READ_LINES: u64 = 300;
pub const MAX_READ_BYTES: usize = 16 * 1024;

/// The line window one `read` call applies: where it starts, the maximum
/// number of lines and the bytes skipped within the first line, after defaults
/// and the line cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadRange {
    pub offset: u64,
    pub limit: u64,
    pub byte_offset: u64,
}

impl ReadRange {
    /// The single place that resolves `offset`/`limit`/`byte_offset`, shared by
    /// the read itself and by the file-access review so both see the same window.
    ///
    /// # Errors
    /// Returns `InvalidArgs` when `offset`, `limit` or `byte_offset` is not a
    /// valid integer.
    pub fn from_args(args: &serde_json::Value) -> Result<Self, ToolError> {
        Ok(Self {
            offset: unsigned_arg(args, "offset", 1, 1)?,
            limit: unsigned_arg(args, "limit", MAX_READ_LINES, 1)?.min(MAX_READ_LINES),
            byte_offset: unsigned_arg(args, "byte_offset", 0, 0)?,
        })
    }

    /// The window a `read` call with these arguments applies, or `None` when
    /// none applies: an image (decided by the same extension check the read
    /// uses) is returned whole, and invalid arguments make the read fail before
    /// it reads anything.
    #[must_use]
    pub fn applied(args: &serde_json::Value) -> Option<Self> {
        let mut args = args.clone();
        crate::path_args::canonicalize_path_aliases("read", &mut args).ok()?;
        let path = args.get("path")?.as_str()?;
        if crate::image::ImageFormat::from_extension(std::path::Path::new(path)).is_some() {
            return None;
        }
        Self::from_args(&args).ok()
    }
}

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
        self.run(args, &FileScope::Unrestricted, None, None, false)
            .await
    }

    async fn execute_with_context(
        &self,
        ctx: &ToolExecutionContext,
        args: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        self.run(
            args,
            &ctx.file_scope,
            ctx.file_access_observer.as_deref(),
            ctx.video.as_ref(),
            ctx.refuse_video,
        )
        .await
    }
}

impl Read {
    /// Reads a range, then tells `observer` the file was read when the read succeeded.
    async fn run(
        &self,
        args: serde_json::Value,
        scope: &FileScope,
        observer: Option<&dyn FileAccessObserver>,
        video: Option<&crate::video::VideoAccess>,
        refuse_video: bool,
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
        let ReadRange {
            offset,
            limit,
            byte_offset,
        } = ReadRange::from_args(&args)?;
        let path = path.to_owned();
        let read_path = path.clone();
        // The file is opened here, from what the executor approved, and only then
        // handed to the blocking task: checking and reading use the same descriptor.
        let file = open_source(scope, &path)?;
        if let Some(access) = video
            && crate::video::VideoKind::from_path(std::path::Path::new(&path)).is_some()
        {
            let result = access.open(file, std::path::Path::new(&path)).await;
            if !result.is_error {
                report(observer, FileAccess::Read(std::path::Path::new(&path)));
            }
            return Ok(result);
        }
        if video.is_none()
            && refuse_video
            && crate::video::VideoKind::from_path(std::path::Path::new(&path)).is_some()
        {
            let name = std::path::Path::new(&path)
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or_default();
            return Ok(ToolResult::error(format!(
                "{name}: video cannot be read in this request; video files can be read only while the run uses a model with native video input and video reading is available for the run."
            )));
        }
        // 大きなファイルの offset 探索は async executor を塞がない。
        let result = tokio::task::spawn_blocking(move || {
            match crate::image::ImageFormat::from_extension(std::path::Path::new(&read_path)) {
                Some(format) => read_image(&read_path, file, format),
                None => read_range_from(
                    &read_path,
                    file,
                    offset,
                    limit,
                    byte_offset,
                    &SecretRedactor::from_env(),
                ),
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

/// Opens the file to read. Under a file boundary only the target the executor
/// approved for `path` is opened, without following a link; without one the
/// path is opened as given. Either way the type is judged on the descriptor.
fn open_source(scope: &FileScope, path: &str) -> Result<std::fs::File, ToolError> {
    let not_found = |error: std::io::Error| {
        if error.kind() == ErrorKind::NotFound {
            ToolError::PathNotFound {
                path: path.to_owned(),
            }
        } else {
            io_error(path, error)
        }
    };
    let file = match scope.referent("read", std::path::Path::new(path))? {
        Some(selection) => {
            let opened = open_selected(selection).map_err(not_found)?;
            if opened.kind() != TargetKind::File {
                return Err(ToolError::NotAFile {
                    path: path.to_owned(),
                });
            }
            opened.into_file()
        }
        None => {
            // O_NONBLOCK keeps a FIFO from stalling the open before it is judged.
            let flags = rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NONBLOCK;
            let fd = rustix::fs::open(path, flags, rustix::fs::Mode::empty())
                .map_err(|errno| not_found(std::io::Error::from(errno)))?;
            let file = std::fs::File::from(fd);
            if !file
                .metadata()
                .map_err(|error| io_error(path, error))?
                .is_file()
            {
                return Err(ToolError::NotAFile {
                    path: path.to_owned(),
                });
            }
            file
        }
    };
    Ok(file)
}

fn read_image(
    path: &str,
    file: std::fs::File,
    format: crate::image::ImageFormat,
) -> Result<ToolResult, ToolError> {
    let limit = crate::image::MAX_IMAGE_BYTES;
    let length = file
        .metadata()
        .map_err(|error| io_error(path, error))?
        .len();
    if length > limit as u64 {
        return Ok(ToolResult::error(format!(
            "{path} is {length} bytes; images are limited to {limit} bytes. Save a smaller or downscaled copy and read that instead."
        )));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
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

fn read_range_from(
    path: &str,
    source: impl IoRead,
    offset: u64,
    limit: u64,
    byte_offset: u64,
    redactor: &SecretRedactor,
) -> Result<ToolResult, ToolError> {
    let mut reader = BufReader::new(source);
    let max_credential_len = redactor.max_credential_len();
    let mut left = crate::output_context::Context::new(max_credential_len.saturating_add(4));
    // read_until / lines は巨大な 1 行を丸ごと確保するため使わない。
    for _ in 1..offset {
        if !skip_line(&mut reader, &mut left).map_err(|error| io_error(path, error))? {
            break;
        }
    }
    skip_line_bytes(&mut reader, byte_offset, &mut left).map_err(|error| io_error(path, error))?;

    let bytes =
        read_window_bytes(reader, max_credential_len).map_err(|error| io_error(path, error))?;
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
    if !content.is_empty() && (truncated || !left.bytes.is_empty()) {
        let lookahead = &bytes[end..];
        let right = std::str::from_utf8(lookahead).unwrap_or_else(|error| {
            // Ignore everything after the first invalid or incomplete character.
            // The bytes selected for display were already validated separately.
            std::str::from_utf8(&lookahead[..error.valid_up_to()]).expect("valid UTF-8 prefix")
        });
        // Decode skipped bytes separately, leaving the display's strict decoder
        // and raw cursor unchanged.
        let left_text = String::from_utf8_lossy(&left.bytes);
        content = notes.text(secret_guard::project_window_with_origin(
            redactor,
            &left_text,
            &content,
            right,
            !left.dropped,
        ));
        let display_line_end = content
            .match_indices('\n')
            .nth((limit - 1) as usize)
            .map_or(content.len(), |(index, _)| index + 1);
        content.truncate(content.floor_char_boundary(display_line_end.min(MAX_READ_BYTES)));
    }
    if truncated {
        let next = serde_json::json!({"path": path, "offset": next_offset, "byte_offset": next_byte_offset, "limit": limit});
        let next = notes.text(json_redacted(redactor, &next));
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

fn read_window_bytes(
    reader: BufReader<impl IoRead>,
    max_credential_len: usize,
) -> std::io::Result<Vec<u8>> {
    let read_limit = (MAX_READ_BYTES + 4).saturating_add(max_credential_len);
    let mut bytes = vec![0; read_limit];
    // Keep unread bytes fetched by the line skips, then bypass the buffer so
    // a refill cannot fetch past the remaining allowance.
    let buffered = reader.buffer();
    let mut end = buffered.len().min(bytes.len());
    bytes[..end].copy_from_slice(&buffered[..end]);
    let mut source = reader.into_inner();
    // A short read is not EOF. Don't project the window without its available
    // right context, even if the bytes for display have already been read.
    while end < read_limit {
        match source.read(&mut bytes[end..]) {
            Ok(0) => break,
            Ok(count) => end += count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    bytes.truncate(end);
    Ok(bytes)
}

/// 改行までを定数メモリで捨てる。EOF なら false。
fn skip_line(
    reader: &mut impl BufRead,
    left: &mut crate::output_context::Context,
) -> std::io::Result<bool> {
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(false);
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let consumed = newline.map(|index| index + 1).unwrap_or(buffer.len());
        left.push(&buffer[..consumed]);
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

fn skip_line_bytes(
    reader: &mut impl BufRead,
    mut remaining: u64,
    left: &mut crate::output_context::Context,
) -> std::io::Result<()> {
    while remaining > 0 {
        let buffer = reader.fill_buf()?;
        let consumed = remaining.min(buffer.len() as u64) as usize;
        if consumed == 0 || buffer[..consumed].contains(&b'\n') {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "byte_offset extends beyond the selected line",
            ));
        }
        left.push(&buffer[..consumed]);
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

#[cfg(test)]
#[test]
fn physical_window_read_continuation() {
    let (first, last) = ("orchard station", "rain gauge");
    let value = [first, "\n", last].concat();
    if !crate::physical_window_tests::with_known_value(
        module_path!(),
        "physical_window_read_continuation",
        &value,
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ordinary.txt");
    std::fs::write(&path, ["before\n", &value, " safe continuation\n"].concat()).unwrap();
    let path = path.to_str().unwrap();
    let first = read_range(path, 1, 2, 0).expect("read first window");
    let cursor = first.detail.expect("cursor detail");
    let offset = cursor["next_offset"].as_u64().unwrap();
    let byte_offset = cursor["next_byte_offset"].as_u64().unwrap();
    let second = read_range(path, offset, 1, byte_offset).expect("read continuation");
    assert!(
        !second.content.contains(last),
        "continuation contains fragment"
    );
    assert!(
        second.content == " safe continuation\n",
        "ordinary suffix changed"
    );
    assert!(
        second.has_agent_redactions(),
        "continuation did not note projection"
    );
}

#[cfg(test)]
#[test]
fn physical_window_read_middle_line_and_raw_cursors() {
    let value = [
        "orchard station",
        "\n",
        "middle reading",
        "\n",
        "rain gauge",
    ]
    .concat();
    if !crate::physical_window_tests::with_known_value(
        module_path!(),
        "physical_window_read_middle_line_and_raw_cursors",
        &value,
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ordinary.txt");
    std::fs::write(&path, [&value, "\nordinary next\n"].concat()).unwrap();
    let path = path.to_str().unwrap();
    let middle = read_range(path, 2, 1, 0).unwrap();
    assert!(
        middle.content.starts_with("\n\n[Output truncated"),
        "middle line was not wholly removed"
    );
    assert!(
        middle.has_agent_redactions(),
        "empty projection lost its change fact"
    );
    let cursor = middle.detail.unwrap();
    assert!(
        cursor["bytes_returned"].as_u64() == Some("middle reading\n".len() as u64),
        "raw count changed"
    );
    assert!(
        cursor["next_offset"].as_u64() == Some(3),
        "raw cursor changed"
    );
    let next = read_range(path, 3, 300, 0).unwrap();
    assert!(
        next.content == "\nordinary next\n",
        "normal continuation lost"
    );
    assert!(
        next.has_agent_redactions(),
        "left fragment removal was not noted"
    );
    assert!(
        read_range(path, 2, 1, 1000).is_err(),
        "invalid byte offset became valid"
    );

    std::fs::write(
        path,
        [b"invalid\xff\n".as_slice(), b"ordinary next\n"].concat(),
    )
    .unwrap();
    let next = read_range(path, 2, 300, 0).unwrap();
    assert!(
        next.content == "ordinary next\n",
        "invalid skipped bytes changed successful read"
    );
    assert!(
        !next.has_agent_redactions(),
        "invalid skipped bytes gained a replacement"
    );
    std::fs::write(path, "\\".repeat(20_000)).unwrap();
    let beyond_eof = read_range(path, 2, 300, 0).unwrap();
    assert!(
        beyond_eof.content.is_empty() && !beyond_eof.has_agent_redactions(),
        "empty display gained an omission from discarded context"
    );
}

#[cfg(test)]
fn read_range(
    path: &str,
    offset: u64,
    limit: u64,
    byte_offset: u64,
) -> Result<ToolResult, ToolError> {
    let file = open_source(&FileScope::Unrestricted, path)?;
    read_range_from(
        path,
        file,
        offset,
        limit,
        byte_offset,
        &SecretRedactor::from_env(),
    )
}
