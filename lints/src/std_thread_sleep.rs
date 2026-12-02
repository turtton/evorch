use crate::{site, suppression};
use clippy_utils::{
    diagnostics::span_lint_hir_and_then,
    is_in_cfg_test, is_in_test_function,
    paths::PathNS,
    res::MaybeQPath,
};
use rustc_hir::{Expr, ExprKind, def_id::DefId};
use rustc_lint::{LateContext, LateLintPass};
use rustc_session::{declare_lint, impl_lint_pass};
use rustc_span::Symbol;

declare_lint! {
    /// ### What it does
    ///
    /// Reports a call of `std::thread::sleep` in test code: a `#[test]`
    /// function, anything in a `#[cfg(test)]` item, and every function of an
    /// integration test target (`tests/*.rs`). Product code that a `--test`
    /// build compiles again is not test code.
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
    is_in_test_function(cx.tcx, expr.hir_id) || is_in_cfg_test(cx.tcx, expr.hir_id) || is_integration_target(cx)
}

/// An integration test target is the crate `cargo` builds from `tests/*.rs`
/// with `--test`: every function of it is test code, helpers included.
fn is_integration_target(cx: &LateContext<'_>) -> bool {
    use rustc_span::FileName;
    use std::path::Component;
    if !cx.tcx.sess.is_test_crate() {
        return false;
    }
    let crate_span = cx.tcx.hir_span(rustc_hir::CRATE_HIR_ID);
    let FileName::Real(real) = cx.tcx.sess.source_map().span_to_filename(crate_span) else {
        return false;
    };
    let Some(root) = real.local_path().map(std::path::Path::to_path_buf) else {
        return false;
    };
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR");
    let relative = manifest_dir
        .as_deref()
        .and_then(|dir| root.strip_prefix(dir).ok())
        .unwrap_or(&root);
    relative
        .components()
        .any(|component| matches!(component, Component::Normal(name) if name == "tests"))
}
