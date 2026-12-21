//! Control channel only. The MCP protocol always uses the real stdio transport.
use super::{Harness, event, within};
use std::{
    ffi::OsString,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    sync::Mutex,
};
use tokio::{
    io::BufReader,
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        Pipes::GetNamedPipeClientProcessId,
        Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    },
};

pub(super) type Stream = NamedPipeServer;

pub(super) struct Listener {
    name: PathBuf,
    leader: Mutex<Option<Stream>>,
    child: Mutex<Option<Stream>>,
}

fn bind(name: &Path, first: bool) -> Stream {
    ServerOptions::new()
        .first_pipe_instance(first)
        .reject_remote_clients(true)
        .create(name)
        .unwrap()
}

impl Listener {
    pub(super) fn new() -> (PathBuf, Self) {
        let name = PathBuf::from(format!(
            r"\\.\pipe\evorch-mcp-test-{}",
            uuid::Uuid::new_v4()
        ));
        let mut child = OsString::from(&name);
        child.push("-child");
        let listener = Self {
            leader: Mutex::new(Some(bind(&name, true))),
            child: Mutex::new(Some(bind(Path::new(&child), true))),
            name: name.clone(),
        };
        (name, listener)
    }

    pub(super) async fn accept(&self, descendant: bool) -> Stream {
        let slot = if descendant {
            &self.child
        } else {
            &self.leader
        };
        let pipe = slot.lock().unwrap().take().expect("prebound control pipe");
        within(pipe.connect()).await.unwrap();
        if !descendant {
            // The replacement may call CreateFile before the test awaits
            // another connection. Keep a spare instance under the same name.
            *slot.lock().unwrap() = Some(bind(&self.name, false));
        }
        pipe
    }
}

pub(super) fn same_cwd(expected: &Path, actual: &str) {
    use windows_security::{identity, installation::Directory};
    let id = |path: &Path| identity(Directory::pin(path).unwrap().handle()).unwrap();
    assert_eq!(id(expected), id(Path::new(actual)));
}

struct Process(OwnedHandle);
impl Process {
    fn capture(channel: &BufReader<Stream>, ready: &serde_json::Value) -> Self {
        let mut pid = 0;
        // SAFETY: the connected server is held open and the output is writable.
        let ok =
            unsafe { GetNamedPipeClientProcessId(channel.get_ref().as_raw_handle(), &mut pid) };
        assert_ne!(ok, 0);
        assert_eq!(ready["pid"], pid);
        // SAFETY: ask only for wait access to the fixture on our control pipe.
        let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        assert!(!raw.is_null());
        // SAFETY: OpenProcess returned a new handle and ownership transfers once.
        Self(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    fn wait(&self, millis: u32) -> u32 {
        // SAFETY: this handle has synchronization access and outlives the wait.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), millis) }
    }
}

/// The OS handles survive runtime teardown. Keep both control connections
/// open too so that closing a test pipe cannot cause a false positive.
pub(super) struct Witness {
    leader: Process,
    child: Process,
    _leader_pipe: BufReader<Stream>,
    _child_pipe: BufReader<Stream>,
}

impl Witness {
    pub(super) async fn observe(h: &Harness) -> Self {
        let mut leader_pipe = h.connection(false).await;
        let started = event(&mut leader_pipe, "started").await;
        let leader = Process::capture(&leader_pipe, &started);
        let mut child_pipe = h.connection(true).await;
        let ready = event(&mut child_pipe, "descendant_ready").await;
        let child = Process::capture(&child_pipe, &ready);
        let witness = Self {
            leader,
            child,
            _leader_pipe: leader_pipe,
            _child_pipe: child_pipe,
        };
        witness.assert_live();
        witness
    }

    pub(super) fn assert_live(&self) {
        for process in [&self.leader, &self.child] {
            assert_eq!(process.wait(0), WAIT_TIMEOUT);
        }
    }

    pub(super) fn assert_gone(self) {
        for process in [&self.leader, &self.child] {
            assert_eq!(process.wait(5000), WAIT_OBJECT_0);
        }
    }
}
