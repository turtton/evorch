//! `code_symbols`: a read-only declaration index for Rust sources.
//!
//! One `.rs` file is outlined, or a file or directory is searched for
//! declarations by exact name. Results carry positions for `read`, never source
//! text. The result is compact JSON with fixed key order, bounded by fixed
//! limits that are reported rather than applied silently: the same tree always
//! yields the same bytes.

mod scan;
mod syntax;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read as _;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use secret_guard::SecretRedactor;
use serde_json::{Value, json};

use sandbox::pinned::TargetKind;

use crate::error::ToolError;
use crate::executor::ToolExecutionContext;
use crate::file_scope::{FileScope, open_selected};
use crate::result::ToolResult;
use crate::tool::{Permissions, Tool, ToolExecutionMode};
use syntax::Declaration;

const DESCRIPTION: &str = "Rust only: outline one .rs file, or find declarations by exact name in a file or directory. Returns file paths and 1-based line ranges of declarations, not source; use read for source and grep for occurrences. It does not resolve references or calls or rank related files. An empty items list means no match only when complete is true; syntax_error_files counts parsed files with syntax errors, where declarations in the broken parts can be missing.";
const PATH_DESCRIPTION: &str = "A .rs file to outline or search, or a directory to search recursively (entries starting with a dot, target/ and symlinks are skipped). Each result has a file path. For a directory, join this input path with the result path for read; for a single file, pass this input path directly to read.";
const NAME_DESCRIPTION: &str = "Declaration name to find: an exact, case-sensitive match (a leading r# is ignored on both sides), not a pattern or a qualified path. Omit it to outline a single .rs file; a directory needs it. Only declarations at file level and inside inline mod, trait and impl blocks are listed, not those inside function bodies or macros.";

/// The fixed bounds of one call. Tests inject smaller values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    /// Items returned.
    pub items: usize,
    /// Bytes of the whole result.
    pub bytes: usize,
    /// Bytes of one source file.
    pub file_bytes: u64,
    /// Bytes of all source files parsed in one call.
    pub scan_bytes: u64,
    /// Directory entries listed in one call.
    pub entries: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            items: 100,
            bytes: 8 * 1024,
            file_bytes: 1024 * 1024,
            scan_bytes: 64 * 1024 * 1024,
            entries: 16_384,
        }
    }
}

/// A limit that omitted, skipped or cut off something. The derived order is the
/// order of `limits_hit` in the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LimitHit {
    Items,
    Bytes,
    FileBytes,
    ScanBytes,
    Entries,
}

impl LimitHit {
    const fn id(self) -> &'static str {
        match self {
            Self::Items => "items",
            Self::Bytes => "bytes",
            Self::FileBytes => "file_bytes",
            Self::ScanBytes => "scan_bytes",
            Self::Entries => "entries",
        }
    }
}

/// Outlines Rust files and finds Rust declarations by name.
#[derive(Debug, Clone, Default)]
pub struct CodeSymbols {
    limits: Limits,
}

#[cfg(test)]
impl CodeSymbols {
    fn with_limits(limits: Limits) -> Self {
        Self { limits }
    }
}

#[async_trait::async_trait]
impl Tool for CodeSymbols {
    fn name(&self) -> &'static str {
        "code_symbols"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn schema(&self) -> Value {
        super::file_access::with_access_arguments(json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "minLength": 1, "description": PATH_DESCRIPTION },
                "name": { "type": "string", "minLength": 1, "description": NAME_DESCRIPTION }
            },
            "required": ["path"],
            "additionalProperties": false
        }))
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Shared
    }

    async fn execute(&self, args: Value) -> Result<ToolResult, ToolError> {
        self.run(args, &FileScope::Unrestricted).await
    }

    async fn execute_with_context(
        &self,
        ctx: &ToolExecutionContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        self.run(args, &ctx.file_scope).await
    }
}

impl CodeSymbols {
    async fn run(&self, args: Value, scope: &FileScope) -> Result<ToolResult, ToolError> {
        let request = Request::from_args(&args)?;
        let limits = self.limits;
        // Opened here, from what the executor approved, and then handed to the
        // blocking task: what was approved is what is scanned.
        let root = open_root(scope, &request.path)?;
        let report = tokio::task::spawn_blocking(move || {
            search(&request, root, &limits, &SecretRedactor::from_env())
        })
        .await
        .map_err(|error| ToolError::Io {
            detail: format!("code_symbols task failed: {error}"),
        })??;
        Ok(ToolResult::success(report.render()).with_structured_content(true))
    }
}

struct Request {
    path: PathBuf,
    name: Option<String>,
}

impl Request {
    fn from_args(args: &Value) -> Result<Self, ToolError> {
        let invalid = |detail: &str| ToolError::InvalidArgs {
            detail: detail.to_owned(),
        };
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("path must be a string"))?;
        if path.is_empty() {
            return Err(invalid("path must not be empty"));
        }
        let name = match args.get("name") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let name = value
                    .as_str()
                    .ok_or_else(|| invalid("name must be a string"))?;
                if name.is_empty() {
                    return Err(invalid("name must not be empty"));
                }
                Some(name.to_owned())
            }
        };
        Ok(Self {
            path: PathBuf::from(path),
            name,
        })
    }
}

struct Item {
    path: String,
    declaration: Declaration,
}

impl Item {
    fn to_json(&self) -> Value {
        let declaration = &self.declaration;
        json!({
            "path": self.path,
            "kind": declaration.kind,
            "name": declaration.name,
            "start": declaration.start,
            "end": declaration.end,
            "parent_line": declaration.parent_line,
        })
    }
}

#[derive(Default)]
struct Report {
    items: Vec<Item>,
    hits: BTreeSet<LimitHit>,
    scanned_files: usize,
    skipped_files: usize,
    syntax_error_files: usize,
}

impl Report {
    /// Complete means that nothing was left out by a limit or a skipped file.
    /// Files the parser recovered from do not count against it.
    fn complete(&self) -> bool {
        self.hits.is_empty() && self.skipped_files == 0
    }

    /// Keys are listed in sorted order, which is also the order a redacted or
    /// escaped result is serialized in, so the bytes do not depend on that.
    fn render(&self) -> String {
        let mut document = json!({
            "complete": self.complete(),
            "items": self.items.iter().map(Item::to_json).collect::<Vec<_>>(),
            "limits_hit": self.hits.iter().map(|hit| hit.id()).collect::<Vec<_>>(),
            "scanned_files": self.scanned_files,
            "skipped_files": self.skipped_files,
            "syntax_error_files": self.syntax_error_files,
        });
        crate::sanitize::escape_structured_body_markers(&mut document);
        document.to_string()
    }

    /// The size the byte limit is judged on: the larger of the result as
    /// rendered and as the agent receives it. Redaction can make the text longer
    /// (a short secret becomes a longer marker) or shorter, and the executor
    /// applies its own output limit to the rendered text before redacting, so
    /// both forms must fit.
    fn measured_len(&self, redactor: &SecretRedactor) -> usize {
        let rendered = self.render();
        let rendered_len = rendered.len();
        let delivered_len = ToolResult::success(rendered)
            .with_structured_content(true)
            .redacted_for_agent_with(redactor)
            .content
            .len();
        rendered_len.max(delivered_len)
    }

    /// Adds the next matching item unless a limit stops it, and says whether
    /// the scan may go on. The first item that does not fit is left out whole.
    fn accept(&mut self, item: Item, limits: &Limits, redactor: &SecretRedactor) -> bool {
        let count_reached = self.items.len() >= limits.items;
        self.items.push(item);
        let too_large = self.measured_len(redactor) > limits.bytes;
        if !count_reached && !too_large {
            return true;
        }
        self.items.pop();
        if count_reached {
            self.hits.insert(LimitHit::Items);
        }
        if too_large {
            self.hits.insert(LimitHit::Bytes);
        }
        false
    }

    /// The limit notes and counts that came after the last item was accepted
    /// can still push the result over its byte limit; drop whole items until it fits.
    fn fit(&mut self, limits: &Limits, redactor: &SecretRedactor) {
        while self.measured_len(redactor) > limits.bytes && self.items.pop().is_some() {
            self.hits.insert(LimitHit::Bytes);
        }
    }
}

/// What the request names, opened and judged on its descriptor.
enum Root {
    Directory(OwnedFd),
    File(File),
}

/// Opens the file or directory a request names. Under a file boundary only the
/// target the executor approved for `path` is opened, without following a
/// link; without one the path is opened as given.
fn open_root(scope: &FileScope, path: &Path) -> Result<Root, ToolError> {
    let (kind, fd) = match scope.referent("code_symbols", path)? {
        Some(selection) => {
            let opened = open_selected(selection).map_err(|error| path_error(path, &error))?;
            (opened.kind(), opened.into_fd())
        }
        None => {
            let flags = rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NONBLOCK;
            let fd = rustix::fs::open(path, flags, rustix::fs::Mode::empty())
                .map_err(|errno| path_error(path, &std::io::Error::from(errno)))?;
            let metadata = File::from(fd.try_clone().map_err(io_error)?)
                .metadata()
                .map_err(|error| path_error(path, &error))?;
            let kind = if metadata.is_dir() {
                TargetKind::Directory
            } else if metadata.is_file() {
                TargetKind::File
            } else {
                TargetKind::Other
            };
            (kind, fd)
        }
    };
    match kind {
        TargetKind::Directory => Ok(Root::Directory(fd)),
        TargetKind::File => Ok(Root::File(File::from(fd))),
        TargetKind::Other => Err(ToolError::NotAFile {
            path: shown_path(path),
        }),
    }
}

fn search(
    request: &Request,
    root: Root,
    limits: &Limits,
    redactor: &SecretRedactor,
) -> Result<Report, ToolError> {
    let query = request.name.as_deref().map(syntax::bare);
    let mut report = Report::default();
    match root {
        Root::Directory(root) => {
            if query.is_none() {
                return Err(ToolError::InvalidArgs {
                    detail: "name is required to search a directory; to outline a file, pass the .rs file as path".into(),
                });
            }
            match scan::list_rust_files(&root, limits.entries).map_err(io_error)? {
                scan::Listing::TooManyEntries => {
                    report.hits.insert(LimitHit::Entries);
                }
                scan::Listing::Files(files) => scan_files(
                    &mut report,
                    files,
                    |relative| scan::open_listed_file(&root, relative),
                    query,
                    limits,
                    redactor,
                    false,
                )?,
            }
        }
        Root::File(file) => {
            if request.path.extension() != Some("rs".as_ref()) {
                return Err(ToolError::InvalidArgs {
                    detail: "path must be a .rs file or a directory".into(),
                });
            }
            let shown = request
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            scan_files(
                &mut report,
                vec![shown],
                |_| file.try_clone(),
                query,
                limits,
                redactor,
                true,
            )?;
        }
    }
    report.fit(limits, redactor);
    Ok(report)
}

/// Parses `candidates` in order and collects the matching declarations.
///
/// `explicit` marks a file the caller named: failing to read it is an error,
/// whereas a listed file that cannot be read is skipped and counted.
fn scan_files(
    report: &mut Report,
    candidates: Vec<String>,
    open: impl Fn(&str) -> std::io::Result<File>,
    query: Option<&str>,
    limits: &Limits,
    redactor: &SecretRedactor,
    explicit: bool,
) -> Result<(), ToolError> {
    let mut parser = syntax::new_parser()?;
    let mut parsed_bytes = 0u64;
    for relative in candidates {
        let read = open(&relative).and_then(|file| {
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(std::io::Error::other("not a regular file"));
            }
            Ok((file, metadata.len()))
        });
        let (mut file, size) = match read {
            Ok(opened) => opened,
            Err(error) if explicit => return Err(io_error(error)),
            Err(_) => {
                report.skipped_files += 1;
                continue;
            }
        };
        if size > limits.file_bytes {
            report.skipped_files += 1;
            report.hits.insert(LimitHit::FileBytes);
            continue;
        }
        if parsed_bytes.saturating_add(size) > limits.scan_bytes {
            report.hits.insert(LimitHit::ScanBytes);
            break;
        }
        let bytes = match read_source(&mut file, parsed_bytes, limits) {
            Ok(Source::Bytes(bytes)) => bytes,
            Ok(Source::FileTooLarge) => {
                report.skipped_files += 1;
                report.hits.insert(LimitHit::FileBytes);
                continue;
            }
            Ok(Source::OverScanBudget) => {
                report.hits.insert(LimitHit::ScanBytes);
                break;
            }
            Err(error) if explicit => return Err(io_error(error)),
            Err(_) => {
                report.skipped_files += 1;
                continue;
            }
        };
        let Ok(text) = String::from_utf8(bytes) else {
            if explicit {
                return Err(ToolError::Io {
                    detail: "the file is not valid UTF-8".into(),
                });
            }
            report.skipped_files += 1;
            continue;
        };
        // Only a file that was read and decoded uses the scan budget.
        parsed_bytes += text.len() as u64;
        report.scanned_files += 1;
        let analysis = syntax::analyze(&mut parser, &text);
        if analysis.has_error {
            report.syntax_error_files += 1;
        }
        for declaration in analysis.declarations {
            if query.is_some_and(|query| declaration.bare_name() != Some(query)) {
                continue;
            }
            let item = Item {
                path: relative.clone(),
                declaration,
            };
            if !report.accept(item, limits, redactor) {
                return Ok(());
            }
        }
    }
    Ok(())
}

enum Source {
    Bytes(Vec<u8>),
    FileTooLarge,
    OverScanBudget,
}

/// Reads the file and judges its size by the bytes actually read: the length
/// seen at open time can be stale by the time the content is read.
fn read_source(file: &mut File, parsed_bytes: u64, limits: &Limits) -> std::io::Result<Source> {
    let mut bytes = Vec::new();
    file.take(limits.file_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    let read = bytes.len() as u64;
    Ok(if read > limits.file_bytes {
        Source::FileTooLarge
    } else if parsed_bytes.saturating_add(read) > limits.scan_bytes {
        Source::OverScanBudget
    } else {
        Source::Bytes(bytes)
    })
}

fn shown_path(path: &Path) -> String {
    path.to_string_lossy().chars().take(512).collect()
}

fn path_error(path: &Path, error: &std::io::Error) -> ToolError {
    if error.kind() == std::io::ErrorKind::NotFound {
        ToolError::PathNotFound {
            path: shown_path(path),
        }
    } else {
        io_error(std::io::Error::new(error.kind(), error.to_string()))
    }
}

fn io_error(error: std::io::Error) -> ToolError {
    ToolError::Io {
        detail: error.to_string(),
    }
}
