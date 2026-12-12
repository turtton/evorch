//! `evorch-web`: the workbench in a browser tab (ADR 0045).
//!
//! It is built for `wasm32-unknown-unknown` only, and `scripts/build-web-ui.sh` turns the result
//! into the page the core serves. A desktop build has nothing to run.

#[cfg(target_arch = "wasm32")]
fn main() {
    wasm_bindgen_futures::spawn_local(async {
        if let Err(error) = gui::core_client::connection::web::entry::run().await {
            web_sys::console::error_1(&error.into());
        }
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> std::process::ExitCode {
    eprintln!("evorch-web runs in a browser; build it for wasm32-unknown-unknown");
    std::process::ExitCode::from(2)
}
