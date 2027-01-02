//! The CEF initialisation probe of the distributed tree (scripts/dist/verify-tree.sh): the
//! shipped `evorch-renderer` answers `Hello` only once CEF has initialised, here with the
//! Chromium sandbox on, from the tree's own directory and without a loader path.
//!
//! ```text
//! EVORCH_SHIPPED_RENDERER_EXE=<root>/usr/lib/evorch-gui/evorch-renderer \
//!     <test binary> --ignored --exact shipped_renderer_answers_hello
//! ```
#![cfg(unix)]

use std::path::PathBuf;
use std::process::Command;

use renderer_ipc::{ClientConfig, CloseReason, RendererClient, RendererGeneration, stdio_channels};

#[test]
#[ignore = "needs a shipped evorch-renderer (EVORCH_SHIPPED_RENDERER_EXE)"]
fn shipped_renderer_answers_hello() {
    let renderer = PathBuf::from(
        std::env::var_os("EVORCH_SHIPPED_RENDERER_EXE").expect("EVORCH_SHIPPED_RENDERER_EXE"),
    );
    assert!(renderer.is_absolute(), "{}", renderer.display());
    let cache = std::env::temp_dir().join(format!("evorch-hello-{}", std::process::id()));
    std::fs::create_dir(&cache).expect("a new cache directory");

    let channels = stdio_channels().expect("the helper channels");
    let mut command = Command::new(&renderer);
    command
        .arg("--cache-dir")
        .arg(&cache)
        .stdin(channels.helper_stdin)
        .stdout(channels.helper_stdout)
        // The distribution's default: sandbox on, the CEF helper and libcef.so found beside it.
        .env_remove("EVORCH_CEF_NO_SANDBOX")
        .env_remove("EVORCH_CEF_HELPER")
        .env_remove("LD_LIBRARY_PATH");
    let mut child = command.spawn().expect("the renderer starts");
    // Closes this side's copies of the helper's ends, so a helper that exits is seen.
    drop(command);

    let config = ClientConfig::new(RendererGeneration(1));
    // A hung shutdown is cut off after the same bound the product gives the engine start.
    let bound = config.hello_timeout;
    let connected = RendererClient::connect(channels.control, channels.frames, config);
    let (client, info) = match connected {
        Ok(connected) => connected,
        Err(error) => {
            let _ = child.kill();
            panic!(
                "no Hello: {error}; the renderer ended with {:?}",
                child.wait()
            );
        }
    };
    assert!(
        info.helper.starts_with("evorch-renderer "),
        "{}",
        info.helper
    );

    let closed = client.shutdown(bound);
    assert_eq!(closed, CloseReason::ShutdownAcknowledged);
    let status = child.wait().expect("the renderer is reaped");
    assert!(status.success(), "{status}");
    let _ = std::fs::remove_dir_all(&cache);
}
