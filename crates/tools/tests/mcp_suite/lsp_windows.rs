use super::{LspDiagnostics, fixture_with_control};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
};
use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};

#[path = "../support/windows_fixture.rs"]
mod windows_fixture;
use windows_fixture::Process;

pub(super) fn observed(mode: &str) -> (tempfile::TempDir, LspDiagnostics, NamedPipeServer) {
    let name = format!(r"\\.\pipe\evorch-lsp-test-{}", uuid::Uuid::new_v4());
    let pipe = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(&name)
        .unwrap();
    let (dir, tool, _) = fixture_with_control(mode, Some(name));
    (dir, tool, pipe)
}

pub(super) struct Witness {
    pub(super) pid: u32,
    process: Process,
}

impl Witness {
    pub(super) async fn capture(mut pipe: NamedPipeServer) -> Self {
        pipe.connect().await.unwrap();
        let pid = pipe.read_u32_le().await.unwrap();
        let process = Process::capture(&pipe, pid);
        assert_eq!(process.wait(0), WAIT_TIMEOUT);
        // Do not let a deliberately crashing fixture exit until we own
        // a handle to the same process that connected to this pipe.
        pipe.write_u8(1).await.unwrap();
        // A pipe server disconnect may discard buffered bytes. Wait for
        // the peer to acknowledge receipt before releasing our end.
        assert_eq!(pipe.read_u8().await.unwrap(), 2);
        Self { pid, process }
    }

    pub(super) fn assert_exited(self) {
        assert_eq!(self.process.wait(5000), WAIT_OBJECT_0);
    }
}
