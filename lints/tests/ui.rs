//! UI tests: each file of `ui/` is compiled with the lint library loaded, and
//! the diagnostics must equal its `.stderr`. They test the lints themselves,
//! with no baseline (docs/dylint.md); `BLESS=1 cargo test` rewrites the
//! `.stderr` files after a deliberate change.

#[test]
fn ui() {
    dylint_testing::ui_test(env!("CARGO_PKG_NAME"), "ui");
}
