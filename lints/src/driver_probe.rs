//! A guard for the driver, not a rule: allow by default, enabled only by its UI
//! test.
//!
//! `clippy_utils::sym` names (`sym::Duration` ...) are numbered after rustc's
//! own symbols and only mean something if the driver pre-interned the same
//! list (`EXTRA_SYMBOLS` of dylint_driver, generated at the driver's build from
//! the rust-clippy revision of the nightly's date). A driver built without
//! them still loads and still checks, but every lint that compares with such a
//! symbol silently stops matching. This lint reports `std::time::Duration`
//! through `sym::Duration`, so a driver without the list fails the UI test.

use clippy_utils::{diagnostics::span_lint_hir, sym};
use rustc_hir::{Path, def::{DefKind, Res}};
use rustc_lint::{LateContext, LateLintPass};
use rustc_session::declare_lint_pass;
use rustc_session::declare_lint;

declare_lint! {
    /// ### What it does
    ///
    /// Reports a path that resolves to `std::time::Duration`, by comparing with
    /// `clippy_utils::sym::Duration`.
    ///
    /// ### Why is this bad?
    ///
    /// It is not: it exists to prove that the dylint driver carries the extra
    /// symbols of the rust-clippy revision. See the module documentation.
    pub EVORCH_DRIVER_PROBE,
    Allow,
    "probe: the dylint driver resolves clippy_utils::sym extra symbols"
}

declare_lint_pass!(DriverProbe => [EVORCH_DRIVER_PROBE]);

impl<'tcx> LateLintPass<'tcx> for DriverProbe {
    fn check_path(&mut self, cx: &LateContext<'tcx>, path: &Path<'tcx>, hir_id: rustc_hir::HirId) {
        if let Res::Def(DefKind::Struct, def_id) = path.res
            && cx.tcx.item_name(def_id) == sym::Duration
            && matches!(cx.tcx.crate_name(def_id.krate), rustc_span::sym::core | rustc_span::sym::std)
        {
            span_lint_hir(cx, EVORCH_DRIVER_PROBE, hir_id, path.span, "`Duration` matched by `clippy_utils::sym::Duration`");
        }
    }
}
