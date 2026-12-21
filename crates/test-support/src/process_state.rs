//! Shared only by test binaries. Include directly in tools tests because
//! the test-support crate itself depends on tools.
use std::{path::Path, sync::OnceLock};

static STATE: OnceLock<tempfile::TempDir> = OnceLock::new();

pub(crate) fn directory(prefix: &str, initialize: impl FnOnce(&Path)) -> &'static Path {
    STATE
        .get_or_init(|| {
            let state = tempfile::Builder::new()
                .prefix(prefix)
                .tempdir()
                .expect("create isolated test state directory");
            // Statics are not dropped. Register cleanup before publishing
            // the directory and setting any process-wide allocator location.
            // SAFETY: remove_state never unwinds and uses only static storage
            // that is live throughout normal process teardown.
            assert_eq!(unsafe { libc::atexit(remove_state) }, 0);
            initialize(state.path());
            state
        })
        .path()
}

extern "C" fn remove_state() {
    if let Some(state) = STATE.get() {
        let _ = std::fs::remove_dir_all(state.path());
    }
}
