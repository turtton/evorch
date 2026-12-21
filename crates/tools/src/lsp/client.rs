use std::sync::Arc;

use sandbox::{CommandSpec, Sandbox, SpawnLedger};
use sandbox::{SessionError, exec::ProcessSpec, owned::PipeChild};
use serde_json::json;
use tokio::{io::BufReader, process::ChildStdin, sync::mpsc, task::JoinSet, time::Instant};

use super::{
    LspError,
    protocol::{self, Batch, Message},
};

pub(super) struct Connection {
    session: PipeChild,
    stdin: Option<ChildStdin>,
    exited: bool,
    incoming: mpsc::Receiver<Result<Message, LspError>>,
    _tasks: JoinSet<()>,
}

impl Connection {
    /// Starts the server. With a ledger the server is registered in it, and a
    /// closed spawn fence refuses the start.
    pub async fn spawn(
        sandbox: Arc<dyn Sandbox>,
        command: CommandSpec,
        ledger: Option<SpawnLedger>,
        deadline: Instant,
    ) -> Result<Self, LspError> {
        // Preparing a Linux mount plan can touch the filesystem. This
        // blocking step cannot launch a child. Launch itself must win a
        // fresh admission, even if the fence changes during preparation.
        let owner = ledger.clone();
        let prepare = tokio::task::spawn_blocking(move || {
            let _admission =
                SpawnLedger::admit_optional(owner.as_ref()).map_err(std::io::Error::from)?;
            sandbox
                .prepare_process(ProcessSpec::LanguageServer(command))
                .map_err(SessionError::from)
        });
        let plan = tokio::time::timeout_at(deadline, prepare)
            .await
            .map_err(|_| LspError::Timeout)?
            .map_err(|_| LspError::Worker)??;
        // Dropping the caller closes this channel. Both guarded backends
        // retain ownership through an in-flight launch and its cleanup.
        let (_stop, cancel) = tokio::sync::watch::channel(false);
        let mut session = plan
            .spawn_until(ledger, &cancel, deadline)
            .await
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::TimedOut => LspError::Timeout,
                _ => LspError::Session(error.into()),
            })?;
        let (Some(stdin), Some(stdout), Some(mut stderr)) = (
            session.take_stdin(),
            session.take_stdout(),
            session.take_stderr(),
        ) else {
            session.kill_and_wait().await?;
            return Err(LspError::Closed);
        };
        let (sender, incoming) = mpsc::channel(32);
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let mut reader = BufReader::new(stdout);
            loop {
                let result = protocol::read(&mut reader).await;
                let failed = result.is_err();
                if sender.send(result).await.is_err() || failed {
                    break;
                }
            }
        });
        tasks.spawn(async move {
            // Server stderr is untrusted; drain without retaining or logging it.
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        });
        Ok(Self {
            session,
            stdin: Some(stdin),
            exited: false,
            incoming,
            _tasks: tasks,
        })
    }

    fn input(&mut self) -> Result<&mut ChildStdin, LspError> {
        self.stdin.as_mut().ok_or(LspError::Closed)
    }

    pub async fn abort(&mut self) -> Result<(), LspError> {
        self.stdin.take();
        if !self.exited {
            self.session.kill_and_wait().await?;
            self.exited = true;
        }
        Ok(())
    }

    async fn receive(&mut self) -> Result<Message, LspError> {
        let message = self.incoming.recv().await.ok_or(LspError::Closed)??;
        if message.method.is_some()
            && let Some(id) = &message.id
        {
            protocol::write(self.input()?, &json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"Method not supported"}})).await?;
        }
        Ok(message)
    }

    async fn response(&mut self, id: u8) -> Result<(), LspError> {
        loop {
            let message = self.receive().await?;
            if message.method.is_none() && message.id == Some(json!(id)) {
                return match message.error {
                    Some(_) => Err(LspError::Server),
                    None => Ok(()),
                };
            }
        }
    }

    /// Opens `text` as the document `uri` and waits for its diagnostics. The
    /// uri only names the document for the server; nothing here reads it.
    pub async fn open_document(
        &mut self,
        uri: &reqwest::Url,
        language: &str,
        text: String,
    ) -> Result<Batch, LspError> {
        protocol::write(self.input()?, &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"processId":null,"rootUri":null,"capabilities":{}}})).await?;
        self.response(1).await?;
        protocol::write(
            self.input()?,
            &json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
        )
        .await?;
        protocol::write(self.input()?, &json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":uri.as_str(),"languageId":language,"version":1,"text":text}}})).await?;
        loop {
            let message = self.receive().await?;
            if message.method.as_deref() == Some("textDocument/publishDiagnostics")
                && message.id.is_none()
            {
                let batch: Batch =
                    serde_json::from_value(message.params.ok_or(LspError::Protocol)?)
                        .map_err(|_| LspError::Protocol)?;
                if batch.uri == uri.as_str() {
                    return Ok(batch);
                }
            }
        }
    }

    pub async fn shutdown(&mut self) -> Result<(), LspError> {
        protocol::write(
            self.input()?,
            &json!({"jsonrpc":"2.0","id":2,"method":"shutdown","params":null}),
        )
        .await?;
        self.response(2).await?;
        protocol::write(self.input()?, &json!({"jsonrpc":"2.0","method":"exit"})).await?;
        self.stdin.take();
        let status = self.session.wait().await?;
        self.exited = true;
        if status.success() {
            Ok(())
        } else {
            Err(LspError::Server)
        }
    }
}
