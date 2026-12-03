use crate::{site, suppression};
use clippy_utils::{diagnostics::span_lint_hir_and_then, is_in_test_function, paths::PathNS, res::MaybeQPath};
use rustc_hir::{Expr, ExprKind, HirId, attrs::CfgEntry, def_id::DefId, find_attr};
use rustc_lint::{LateContext, LateLintPass};
use rustc_session::{declare_lint, impl_lint_pass};
use rustc_middle::ty::TyCtxt;
use rustc_span::{Symbol, sym};

declare_lint! {
    /// ### What it does
    ///
    /// Reports a call of `std::thread::sleep` in test code: a `#[test]`
    /// function, anything in an item that only exists in a test build
    /// (`#[cfg(test)]`, `#[cfg(all(test, ...))]`), and every function of an
    /// integration test target (`[[test]]` of Cargo, whatever its path and
    /// harness). Product code that a `--test` build compiles again is not test
    /// code.
    ///
    /// ### Why is this bad?
    ///
    /// The test policy (`.agents/skills/test-policy`) forbids waiting for a
    /// fixed time: "long enough" fails when CI is loaded. A virtual clock does
    /// not help, since `std::thread::sleep` blocks the OS thread for real time
    /// even in a paused Tokio test.
    ///
    /// ### Example
    ///
    /// ```rust,ignore
    /// #[test]
    /// fn waits() {
    ///     std::thread::sleep(std::time::Duration::from_millis(50));
    /// }
    /// ```
    ///
    /// Use instead an event the code under test announces (a channel, a
    /// `Notify`, a lifecycle `wait`).
    pub EVORCH_STD_THREAD_SLEEP,
    Warn,
    "`std::thread::sleep` in test code"
}

#[derive(Default)]
pub struct StdThreadSleep {
    sleep: Option<Vec<DefId>>,
}

impl_lint_pass!(StdThreadSleep => [EVORCH_STD_THREAD_SLEEP]);

impl<'tcx> LateLintPass<'tcx> for StdThreadSleep {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        // The path of a call, or of a fn value (`.for_each(thread::sleep)`).
        if !matches!(expr.kind, ExprKind::Path(_)) || !self.is_sleep(cx, expr) {
            return;
        }
        if !in_test_code(cx, expr) {
            return;
        }
        let (verdict, attribute) = suppression::verdict(cx, EVORCH_STD_THREAD_SLEEP, expr.hir_id);
        match verdict {
            suppression::Verdict::Excepted => {}
            suppression::Verdict::Unjustified(why) => {
                suppression::report_unjustified(cx, expr.hir_id, expr.span, attribute, why);
            }
            suppression::Verdict::Report => {
                let notes = site::notes(cx, expr);
                span_lint_hir_and_then(
                    cx,
                    EVORCH_STD_THREAD_SLEEP,
                    expr.hir_id,
                    expr.span,
                    "`std::thread::sleep` in test code waits for a fixed time",
                    |diag| {
                        diag.help(
                            "wait for an event the code under test announces (a channel, `Notify`, a lifecycle `wait`)",
                        );
                        for note in notes {
                            diag.note(note);
                        }
                    },
                );
            }
        }
    }
}

impl StdThreadSleep {
    fn is_sleep(&mut self, cx: &LateContext<'_>, expr: &Expr<'_>) -> bool {
        let sleep = self.sleep.get_or_insert_with(|| {
            // Resolved from the standard library as this compilation sees it:
            // an alias (`use std::thread::sleep as nap`), `thread::sleep` and
            // the full path are all this DefId; a function of that name of the
            // user's own is not.
            let path = [Symbol::intern("std"), Symbol::intern("thread"), Symbol::intern("sleep")];
            clippy_utils::paths::lookup_path(cx.tcx, PathNS::Value, &path)
        });
        expr.res(cx).opt_def_id().is_some_and(|def_id| sleep.contains(&def_id))
    }
}

/// Whether `expr` is test code (see the lint's documentation).
fn in_test_code(cx: &LateContext<'_>, expr: &Expr<'_>) -> bool {
    is_in_test_function(cx.tcx, expr.hir_id) || is_in_test_only_item(cx.tcx, expr.hir_id) || is_integration_test_target()
}

/// An integration test target (`[[test]]` of Cargo, which `tests/*.rs` is by
/// default): every function of it is test code, helpers included.
///
/// rustc does not know the Cargo target, and neither the path (`[[test]]` may
/// point into `src/`) nor `--test` (a target with `harness = false` is built as
/// a binary) tells: Cargo sets `CARGO_TARGET_TMPDIR` for exactly the units of
/// the `test` and `bench` target kinds, and not for the unit-test build of a
/// library or binary, so a product function that `--test` compiles again stays
/// product code. (A `bench` target is treated like an integration test.)
fn is_integration_test_target() -> bool {
    std::env::var_os("CARGO_TARGET_TMPDIR").is_some()
}

/// Whether `id` or one of its parents carries a `cfg` that holds only in a
/// test build.
fn is_in_test_only_item(tcx: TyCtxt<'_>, id: HirId) -> bool {
    std::iter::once(id)
        .chain(tcx.hir_parent_id_iter(id))
        .any(|node| find_attr!(tcx, node, CfgTrace(cfgs) => cfgs).is_some_and(|cfgs| cfgs.iter().any(|(cfg, _)| requires_test(cfg))))
}

/// Whether the predicate cannot hold unless `test` is set: `test`, `all(..)`
/// with such an operand, `any(..)` of which every operand is such. A product
/// build also compiles `any(test, unix)`, and `not(test)` is its opposite.
fn requires_test(cfg: &CfgEntry) -> bool {
    match cfg {
        CfgEntry::NameValue { name, value: None, .. } => *name == sym::test,
        CfgEntry::All(operands, _) => operands.iter().any(requires_test),
        CfgEntry::Any(operands, _) => !operands.is_empty() && operands.iter().all(requires_test),
        _ => false,
    }
}
