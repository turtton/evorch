//! Event-driven shell and clock fixtures for the natural/forced wait matrix.
use super::*;
use mock_openai::server::ResponseGate;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(1);
const EFFECT: &str = "shell-effect.log";
const ENTERED: &str = "shell-entered.fifo";
const NEVER: &str = "shell-held.fifo";
pub(super) const CALL: &str = "original-shell";

pub(super) struct Release(pub(super) ResponseGate);
pub(super) fn gated_text(id: &str, text: &'static str) -> (ScriptedResponse, Release) {
    let (gate, _observed) = ResponseGate::new();
    let response = ScriptedResponse::text_stream(id, "mock-model", [text]).with_gate(gate.clone());
    (response, Release(gate))
}
impl Release {
    pub(super) fn release(&self) {
        self.0.release();
    }
}
impl Drop for Release {
    fn drop(&mut self) {
        self.release();
    }
}

pub(super) fn scripts(root: &Path) -> (ScriptedResponse, ScriptedResponse, Release) {
    for name in [ENTERED, NEVER] {
        assert!(
            OsCommand::new("mkfifo")
                .arg(root.join(name))
                .status()
                .unwrap()
                .success()
        );
    }
    let quote = |name: &str| {
        format!(
            "'{}'",
            root.join(name).to_str().unwrap().replace('\'', "'\\''")
        )
    };
    let args = json!({
        "command": format!("printf 'effect\n' >> {}; printf 'entered\n' > {}; read value < {}; printf 'shell finished normally\n'", quote(EFFECT), quote(ENTERED), quote(NEVER)),
        "cwd": root,
    });
    let shell = ScriptedResponse::tool_call(
        "shell-request",
        "mock-model",
        0,
        CALL,
        "shell",
        [args.to_string()],
    );
    let (after, release) = gated_text("boundary", "first successor turn");
    (shell, after, release)
}

pub(super) async fn shell_entered(root: &Path) {
    let path = root.join(ENTERED);
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut file = std::fs::File::open(path).unwrap();
        let mut line = [0; 8];
        file.read_exact(&mut line).unwrap();
        assert_eq!(&line, b"entered\n");
    })
    .await
    .unwrap();
}

pub(super) async fn release_shell(root: &Path) {
    let path = root.join(NEVER);
    tokio::task::spawn_blocking(move || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .write_all(b"continue\n")
            .unwrap();
    })
    .await
    .unwrap();
}

pub(super) fn pause_for_predecessor() -> std::sync::mpsc::Sender<()> {
    // Inhibit Tokio's idle clock advancement across actual storage/process I/O.
    let (release, hold) = std::sync::mpsc::channel::<()>();
    let (entered, observed) = std::sync::mpsc::channel();
    tokio::task::spawn_blocking(move || {
        entered.send(()).unwrap();
        let _ = hold.recv();
    });
    observed.recv().unwrap();
    tokio::time::pause();
    release
}

pub(super) fn policy() -> evorch_core::restart::PreparationPolicy {
    evorch_core::restart::PreparationPolicy {
        natural_wait: WAIT,
        interrupt_on_timeout: true,
    }
}

pub(super) async fn elapse_natural_wait(core: &evorch_core::restart::RestartCoordinator) {
    let mut changes = core.subscribe();
    while core.current_preparation_stage() != evorch_core::restart::PreparationStage::SafePoints {
        changes.changed().await.unwrap();
    }
    tokio::time::advance(WAIT + Duration::from_millis(1)).await;
}

pub(super) fn assert_effect_once(root: &Path) {
    assert_eq!(
        std::fs::read_to_string(root.join(EFFECT)).unwrap(),
        "effect\n"
    );
}
