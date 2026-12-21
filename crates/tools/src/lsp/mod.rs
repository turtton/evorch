//! One-shot sandboxed LSP diagnostics. Each invocation opens a fresh document version.

mod client;
mod detail;
mod protocol;

use crate::file_scope::FileScope;
use crate::file_scope::open_selected;
use crate::{Permissions, Tool, ToolError, ToolExecutionContext, ToolResult};
use event_bus::event::diagnostic_codes;
use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, EventBus};
use sandbox::pinned::TargetKind;
use sandbox::{CommandSpec, Sandbox, SpawnLedger};
use serde::Deserialize;
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

pub(crate) const NAME: &str = "lsp_diagnostics";

#[derive(Debug, thiserror::Error)]
pub enum LspError {
    #[error("LSP session failed: {0}")]
    Session(#[from] sandbox::SessionError),
    #[error("LSP I/O failed")]
    Io(#[from] std::io::Error),
    #[error("invalid LSP frame or diagnostics")]
    Protocol,
    #[error("LSP server closed its output")]
    Closed,
    #[error("LSP server request failed")]
    Server,
    #[error("LSP operation timed out")]
    Timeout,
    #[error("LSP worker failed")]
    Worker,
    #[error("LSP requires an absolute regular-file path")]
    Path,
    /// The run's file boundary did not approve the file for this call.
    #[error("{0}")]
    Denied(ToolError),
}

/// Constructor-injected server configuration; register explicitly with ToolExecutor.
pub struct LspDiagnostics {
    sandbox: Arc<dyn Sandbox>,
    command: CommandSpec,
    language: String,
    timeout: Duration,
    event_bus: Option<Arc<EventBus>>,
    ledger: std::sync::RwLock<Option<SpawnLedger>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: PathBuf,
}

impl LspDiagnostics {
    pub fn new(sandbox: Arc<dyn Sandbox>, command: CommandSpec, language: String) -> Self {
        Self {
            sandbox,
            command,
            language,
            timeout: Duration::from_secs(10),
            event_bus: None,
            ledger: std::sync::RwLock::new(None),
        }
    }

    /// Register every server this tool starts in the core's ledger; once its
    /// spawn fence is closed no server starts.
    pub fn with_ledger(self, ledger: SpawnLedger) -> Self {
        self.set_ledger(ledger);
        self
    }

    fn set_ledger(&self, ledger: SpawnLedger) {
        *self
            .ledger
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ledger);
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Inject the diagnostic emitter; correlation comes from execution context.
    pub fn with_event_bus(mut self, event_bus: Arc<EventBus>) -> Self {
        self.event_bus = Some(event_bus);
        self
    }

    async fn run(
        &self,
        args: Args,
        scope: &FileScope,
        ctx: Option<&ToolExecutionContext>,
    ) -> Result<ToolResult, LspError> {
        if !args.path.is_absolute() {
            return Err(LspError::Path);
        }
        let uri = reqwest::Url::from_file_path(&args.path).map_err(|_| LspError::Path)?;
        // Opened here, from what the executor approved and before any server
        // starts: the text sent to the server comes from this descriptor only.
        let file = open_document_file(scope, &args.path)?;
        let ledger = self
            .ledger
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let deadline = tokio::time::Instant::now() + self.timeout;
        let mut client =
            client::Connection::spawn(self.sandbox.clone(), self.command.clone(), ledger, deadline)
                .await?;
        let result = self
            .diagnose(&mut client, args, ctx, uri, file, deadline)
            .await;
        if result.is_err() {
            client.abort().await?;
        }
        result
    }

    async fn diagnose(
        &self,
        client: &mut client::Connection,
        args: Args,
        ctx: Option<&ToolExecutionContext>,
        uri: reqwest::Url,
        file: File,
        deadline: tokio::time::Instant,
    ) -> Result<ToolResult, LspError> {
        let batch = tokio::time::timeout_at(deadline, async {
            let text = read_document(file).await?;
            client.open_document(&uri, &self.language, text).await
        })
        .await
        .map_err(|_| LspError::Timeout)??;
        let content = batch.render(&args.path)?;
        let detail = serde_json::json!({"file":detail::file(&args.path),"count":batch.diagnostics.len(),"codes":batch.diagnostics.iter().filter_map(|d| d.code.as_ref()).map(detail::code).collect::<Vec<_>>()});
        if let Some(bus) = &self.event_bus {
            let severity = if batch
                .diagnostics
                .iter()
                .any(|d| matches!(d.severity, Some(protocol::Severity::Error)))
            {
                DiagnosticSeverity::Error
            } else if batch
                .diagnostics
                .iter()
                .any(|d| matches!(d.severity, Some(protocol::Severity::Warning)))
            {
                DiagnosticSeverity::Warning
            } else {
                DiagnosticSeverity::Info
            };
            bus.emit(Event::new(DiagnosticEvent {
                source: "lsp".into(),
                severity,
                code: diagnostic_codes::PUBLISH_DIAGNOSTICS.into(),
                detail: detail.to_string(),
                run_id: ctx.map(|ctx| ctx.run_id.clone()),
                thread_id: ctx.and_then(|ctx| ctx.thread_id.clone()),
                call_id: ctx.and_then(|ctx| ctx.call_id.clone()),
            }));
        }
        tokio::time::timeout(self.timeout, client.shutdown())
            .await
            .map_err(|_| LspError::Timeout)??;
        Ok(ToolResult::success(content).with_detail(detail))
    }

    async fn invoke(
        &self,
        args: serde_json::Value,
        ctx: Option<&ToolExecutionContext>,
    ) -> Result<ToolResult, ToolError> {
        let args = serde_json::from_value(args).map_err(|_| ToolError::InvalidArgs {
            detail: "expected an LSP file path".into(),
        })?;
        let scope = ctx.map(|ctx| ctx.file_scope.clone()).unwrap_or_default();
        match self.run(args, &scope, ctx).await {
            Ok(result) => Ok(result),
            Err(LspError::Denied(error)) => Err(error),
            Err(error) => Ok(ToolResult::error(error.to_string())),
        }
    }
}

#[async_trait::async_trait]
impl Tool for LspDiagnostics {
    fn name(&self) -> &'static str {
        NAME
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{"path":{"type":"string","minLength":1}},"required":["path"],"additionalProperties":false})
    }
    fn permissions(&self) -> Permissions {
        Permissions {
            fs_read: true,
            fs_write: false,
            process_spawn: true,
            network: false,
        }
    }
    fn set_spawn_ledger(&self, ledger: SpawnLedger) {
        self.set_ledger(ledger);
    }
    async fn execute(&self, args: serde_json::Value) -> Result<ToolResult, ToolError> {
        self.invoke(args, None).await
    }
    async fn execute_with_context(
        &self,
        ctx: &ToolExecutionContext,
        args: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        self.invoke(args, Some(ctx)).await
    }
}

const MAX_BYTES: u64 = 1_048_576;

/// Opens the file to diagnose. Under a file boundary only the target the
/// executor approved for `path` is opened, without following a link, and a
/// failure is final: the path is never opened again. Without a boundary the
/// path is opened as given. Either way the type is judged on the descriptor.
///
/// This opens synchronously, on the thread that runs the tool; only the read
/// from the returned descriptor may move to a blocking task.
fn open_document_file(scope: &FileScope, path: &Path) -> Result<File, LspError> {
    match scope.referent(NAME, path).map_err(LspError::Denied)? {
        Some(selection) => {
            // The server sees the requested URI. On Windows a redirected
            // name must not become valid just because resolving the boundary
            // selected its real target. Still open only the pinned selection.
            #[cfg(windows)]
            if !sandbox::windows::local_relative_path(path, &selection.location())
                .is_some_and(|rest| rest.as_os_str().is_empty())
            {
                return Err(LspError::Path);
            }
            let opened = open_selected(selection)?;
            if opened.kind() != TargetKind::File {
                return Err(LspError::Path);
            }
            Ok(opened.into_file())
        }
        None => {
            let file = crate::file_scope::open_unrestricted(path)?;
            if !file.metadata()?.is_file() {
                return Err(LspError::Path);
            }
            Ok(file)
        }
    }
}

/// The UTF-8 text of an opened document, at most 1 MiB.
fn read_document_text(file: File) -> Result<String, LspError> {
    let mut text = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_BYTES {
        return Err(LspError::Protocol);
    }
    Ok(text)
}

async fn read_document(file: File) -> Result<String, LspError> {
    tokio::task::spawn_blocking(move || read_document_text(file))
        .await
        .map_err(|_| LspError::Worker)?
}

#[cfg(test)]
mod document_tests {
    use super::*;

    #[test]
    fn an_opened_document_is_read_after_its_name_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.rs");
        std::fs::write(&path, "fn opened() {}").unwrap();

        let file = open_document_file(&FileScope::Unrestricted, &path).unwrap();
        std::fs::remove_file(&path).unwrap();

        assert_eq!(read_document_text(file).unwrap(), "fn opened() {}");
    }

    #[test]
    fn the_size_limit_is_exact_and_bad_text_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.rs");
        let read = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            read_document_text(open_document_file(&FileScope::Unrestricted, &path).unwrap())
        };

        assert_eq!(read(&vec![b'a'; 1_048_576]).unwrap().len(), 1_048_576);
        assert!(matches!(
            read(&vec![b'a'; 1_048_577]),
            Err(LspError::Protocol)
        ));
        assert!(matches!(read(&[0xff, 0xfe]), Err(LspError::Io(_))));
    }

    #[test]
    fn only_a_regular_file_is_opened_and_a_fifo_does_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let rejected = |path: &std::path::Path| {
            assert!(matches!(
                open_document_file(&FileScope::Unrestricted, path),
                Err(LspError::Path)
            ));
        };
        rejected(dir.path());
        #[cfg(unix)]
        {
            let fifo = dir.path().join("pipe");
            crate::test_fifo::make(&fifo);
            rejected(&fifo);
        }
    }
}
