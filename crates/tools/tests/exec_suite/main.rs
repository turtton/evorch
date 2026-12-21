//! Tools contracts for the executor, approvals, shell execution and sandbox composition.
//!
//! One integration-test binary for the former per-file targets below; each
//! test is now named `<old_file>::<test>`.

mod approval;
mod execution_mode;
mod executor;
mod origin;
mod prepared_calls;
#[cfg(unix)]
mod production_sandbox;
mod shell_cwd;
mod shell_escalation;
mod shell_extra_env;
mod tool_specs;
mod two_layer;
#[cfg(windows)]
mod windows;

fn shell_sandbox() -> std::sync::Arc<dyn sandbox::Sandbox> {
    #[cfg(unix)]
    return std::sync::Arc::new(sandbox::DirectSandbox::new_unchecked());
    #[cfg(windows)]
    std::sync::Arc::new(windows::PowerShell)
}

#[path = "../../../test-support/src/process_state.rs"]
mod process_state;

fn isolate_shell_state() {
    process_state::directory("evorch-executor-test-", |state| {
        tools::set_shell_job_handle_dir(state.join("handles")).unwrap();
    });
}
