//! Test-binary entry shim (Linux and aarch64-darwin). libtest creates threads before invoking a
//! test; a mask installed inside a #[test] cannot represent production's entry policy.
//! This opt-in constructor runs before libtest and only in the selected child.
//! The parent and all ordinary tests keep their existing signal policy.
#[cfg(target_os = "linux")]
use core_instance::handoff::BlockedShutdownSignals;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use evorch_core::lifecycle::signals::BlockedShutdownSignals;
/// The inboxes a darwin test process can take in turn (each one three kqueues).
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const TEST_INBOXES: usize = 16;
static ENTRY_MASK: std::sync::OnceLock<std::sync::Arc<BlockedShutdownSignals>> =
    std::sync::OnceLock::new();
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
static BLOCK_AT_PROCESS_ENTRY: extern "C" fn() = {
    extern "C" fn entry() {
        let Some(child) = std::env::var_os("EVORCH_MASKED_TEST_CHILD") else {
            return;
        };
        // A signal already pending when the entry registers its observers (darwin only).
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if child == "pending-term" {
            // SAFETY: blocks SIGTERM on the only thread, then makes it pending there.
            unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGTERM);
                assert_eq!(
                    libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()),
                    0
                );
                assert_eq!(libc::kill(libc::getpid(), libc::SIGTERM), 0);
            }
        }
        #[cfg(target_os = "linux")]
        let _ = child;
        // A Linux inbox is a new signalfd each time; a darwin one has observers that only the
        // single-threaded entry can register, so the test entry registers several.
        #[cfg(target_os = "linux")]
        let mask = BlockedShutdownSignals::at_entry().expect("single-threaded test entry");
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let mask = BlockedShutdownSignals::at_entry_with_inboxes(TEST_INBOXES)
            .expect("single-threaded test entry");
        assert!(ENTRY_MASK.set(std::sync::Arc::new(mask)).is_ok());
    }
    entry
};
pub fn mask() -> &'static std::sync::Arc<BlockedShutdownSignals> {
    ENTRY_MASK.get().expect("opt-in child entry")
}
