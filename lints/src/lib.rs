//! evorch's dylint lints (docs/dev/dylint.md).
//!
//! The library is built and run only by `scripts/check-dylint.sh` with the
//! nightly pinned in `rust-toolchain.toml`; nothing in the product workspace
//! depends on it.
#![feature(rustc_private)]
#![warn(unused_extern_crates)]

dylint_linting::dylint_library!();

extern crate rustc_ast;
extern crate rustc_hir;
extern crate rustc_lint;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;

mod driver_probe;
mod error_cause;
mod site;
mod std_thread_sleep;
mod suppression;
mod tokio_test_policy;

#[unsafe(no_mangle)]
pub fn register_lints(_sess: &rustc_session::Session, lint_store: &mut rustc_lint::LintStore) {
    lint_store.register_lints(&[
        driver_probe::EVORCH_DRIVER_PROBE,
        error_cause::EVORCH_ERROR_CAUSE_STRINGIFIED,
        std_thread_sleep::EVORCH_STD_THREAD_SLEEP,
        suppression::EVORCH_UNJUSTIFIED_SUPPRESSION,
        tokio_test_policy::EVORCH_TOKIO_FIXED_COMPLETION_TIMEOUT,
        tokio_test_policy::EVORCH_TOKIO_REAL_TIME_SLEEP,
    ]);
    lint_store.register_late_lint_pass(Box::new(|_| Box::new(driver_probe::DriverProbe)));
    lint_store.register_late_lint_pass(Box::new(|_| Box::new(error_cause::ErrorCause)));
    lint_store.register_late_lint_pass(Box::new(|_| Box::<std_thread_sleep::StdThreadSleep>::default()));
    lint_store.register_late_lint_pass(Box::new(|_| Box::<tokio_test_policy::TokioTestPolicy>::default()));
}
