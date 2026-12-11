//! `evorch-web`: the workbench in a browser tab (ADR 0045).
//!
//! It is built for `wasm32-unknown-unknown` only. The page that starts it, the connection to the
//! core and the screens come with the steps that follow the build; for now this is the entry point
//! the wasm32 build compiles. A desktop build has nothing to run.

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> std::process::ExitCode {
    eprintln!("evorch-web runs in a browser; build it for wasm32-unknown-unknown");
    std::process::ExitCode::from(2)
}
