//! Test-only predecessor wiring: the product successor has no test flag.
use super::*;
use mock_openai::server::ResponseGate;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(1);
const ENV: &str = "EVORCH_TEST_CACHE_FORCE";
const EFFECT: &str = "shell-effect.log";
const ENTERED: &str = "shell-entered.fifo";
const NEVER: &str = "shell-held.fifo";
pub(super) const CALL: &str = "original-shell";

pub(super) fn selected() -> bool {
    std::env::var_os(ENV).is_some_and(|v| v == "1")
}

pub(super) fn selected_background() -> bool {
    std::env::var_os("EVORCH_TEST_CACHE_BACKGROUND").is_some_and(|v| v == "1")
}

pub(super) fn configure(command: &mut OsCommand, forced: bool, background: bool) -> &mut OsCommand {
    command.env(ENV, if forced { "1" } else { "0" }).env(
        "EVORCH_TEST_CACHE_BACKGROUND",
        if background { "1" } else { "0" },
    )
}

pub(super) struct Release(ResponseGate);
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

pub(super) fn scripts(
    root: &Path,
    background: bool,
) -> (ScriptedResponse, ScriptedResponse, Release) {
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
    let mut args = json!({
        "command": format!("printf 'effect\n' >> {}; printf 'entered\n' > {}; read value < {}; printf 'shell finished normally\n'", quote(EFFECT), quote(ENTERED), quote(NEVER)),
        "cwd": root,
    });
    if background {
        args["yield_ms"] = json!(0);
    }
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

pub(super) fn assert_intent(
    host: &workbench_host::bootstrap::BootstrappedHost,
    intent: &runtime::quiesce::ResumeIntent,
) {
    assert!(
        intent.tool_intent.is_empty(),
        "joined interruption is not an unknown effect"
    );
    assert_eq!(
        intent.checkpoint.as_ref().unwrap().boundary,
        runtime::checkpoint::CheckpointBoundary::ToolsApplied
    );
    let record = host
        .runtime
        .run_context_view(intent.run_id)
        .unwrap()
        .unwrap();
    assert!(record.messages.iter().flat_map(|m| &m.content).any(|block| matches!(block, providers::ContentBlock::ToolResult { tool_call_id, is_error: true, .. } if tool_call_id == CALL)));
}

pub(super) fn assert_wire(original: &[Value], first: &[Value], next: &[Value], root: &Path) {
    assert_eq!(original.len(), 1, "one real result was already sent");
    assert_eq!(first.len(), original.len() + 1);
    assert_eq!(&first[..original.len()], original);
    assert_eq!(first, next);
    let result = first.last().unwrap();
    assert_eq!(result["tool_call_id"], CALL);
    let content = result["content"].as_str().unwrap();
    assert!(content.contains("Interrupted by restart"));
    assert!(content.contains("Side effects may already have occurred"));
    assert!(!content.contains("ToolExecutionOutcomeUnknown"));
    assert_effect_once(root);
}

pub(super) fn assert_background_wire(requests: &[Value], root: &Path) {
    let [_, _, before, after, next] = requests else {
        panic!("unexpected request count: {}", requests.len())
    };
    let collect = |request: &Value, notice: bool| {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| {
                if notice {
                    message["role"] == "user"
                        && message["content"].as_str().is_some_and(|text| {
                            text.contains(
                                "Shell job terminal result (original call: original-shell, job:",
                            ) && text.contains("Interrupted by restart")
                        })
                } else {
                    message["role"] == "tool" && message["tool_call_id"] == CALL
                }
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let original = collect(before, false);
    assert_eq!(original.len(), 1);
    assert!(original[0]["content"].as_str().unwrap().contains("running"));
    assert!(collect(before, true).is_empty());
    let notice = collect(after, true);
    assert_eq!(notice.len(), 1);
    assert_eq!(collect(next, true), notice);
    assert_eq!(collect(after, false), original);
    assert_eq!(collect(next, false), original);
    assert_effect_once(root);
}

pub(super) fn assert_effect_once(root: &Path) {
    assert_eq!(
        std::fs::read_to_string(root.join(EFFECT)).unwrap(),
        "effect\n"
    );
}
