//! UI tests: each file of `ui/` is compiled with the lint library loaded, and
//! the diagnostics must equal its `.stderr`. They test the lints themselves,
//! with no baseline (docs/dev/dylint.md); `BLESS=1 cargo test` rewrites the
//! `.stderr` files after a deliberate change.

#[test]
fn ui() {
    // Cargo sets this for the run of an integration test (this one), and the
    // lint takes it as "this compilation is an integration test target". A
    // fixture that wants it says so with `// rustc-env:CARGO_TARGET_TMPDIR=...`.
    // SAFETY: the only test of this target, and nothing else runs a thread here yet.
    unsafe { std::env::remove_var("CARGO_TARGET_TMPDIR") };
    dylint_testing::ui_test(env!("CARGO_PKG_NAME"), "ui");
}
