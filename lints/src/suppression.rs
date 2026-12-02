//! Exceptions to an evorch lint need a reason, in the smallest scope.
//!
//! `#[cfg_attr(dylint_lib = "evorch_lints", allow(<lint>, reason = "..."))]` on
//! the item or statement is the one way to except a site. A bare `allow`, an
//! `expect` without a reason, a blank reason, and an `allow` or `expect` on a whole
//! module or crate all leave the site reported, as `evorch_unjustified_suppression`.

use clippy_utils::diagnostics::span_lint_hir_and_then;
use rustc_hir::HirId;
use rustc_lint::{Lint, LateContext};
use rustc_middle::lint::LintLevelSource;
use rustc_session::declare_lint;
use rustc_span::Span;

declare_lint! {
    /// ### What it does
    ///
    /// Reports a suppression of an evorch lint that has no reason, a blank
    /// reason, or a scope wider than one item or statement.
    ///
    /// ### Why is this bad?
    ///
    /// The baseline freezes the existing sites; an exception for a new site is
    /// reviewed by its reason. Without one the exception is a free pass, and a
    /// module-wide allow lets every later site through.
    ///
    /// ### Example
    ///
    /// ```rust,ignore
    /// #[allow(evorch_std_thread_sleep)]
    /// fn waits() { std::thread::sleep(std::time::Duration::from_millis(1)); }
    /// ```
    ///
    /// Use instead:
    ///
    /// ```rust,ignore
    /// #[cfg_attr(dylint_lib = "evorch_lints", allow(evorch_std_thread_sleep, reason = "waits for a file no event announces"))]
    /// fn waits() { std::thread::sleep(std::time::Duration::from_millis(1)); }
    /// ```
    pub EVORCH_UNJUSTIFIED_SUPPRESSION,
    // Forbid, so that an inner `allow` of this very lint is an error too.
    Forbid,
    "suppression of an evorch lint without a reason or in a wide scope"
}

/// What to do with a site of `lint` found at `hir_id`.
pub enum Verdict {
    /// Report the site as `lint` (rustc applies the lint level, including a
    /// justified `expect`, which it then marks as fulfilled).
    Report,
    /// A justified `allow` in a narrow scope: the site is excepted.
    Excepted,
    /// Report `evorch_unjustified_suppression` as well, with this explanation.
    Unjustified(&'static str),
}

pub fn verdict(cx: &LateContext<'_>, lint: &'static Lint, hir_id: HirId) -> (Verdict, Option<Span>) {
    let spec = cx.tcx.lint_level_spec_at_node(lint, hir_id);
    if !(spec.is_allow() || spec.is_expect()) {
        return (Verdict::Report, None);
    }
    let LintLevelSource::Node { reason, span, .. } = spec.src else {
        // Set on the command line (`-A`): the caller's choice, not an attribute.
        return (Verdict::Excepted, None);
    };
    if reason.is_none_or(|reason| reason.as_str().trim().is_empty()) {
        return (Verdict::Unjustified("the exception has no reason"), Some(span));
    }
    if is_wide(cx, lint, hir_id) {
        return (
            Verdict::Unjustified("the exception covers a whole module or crate; put it on the item or statement"),
            Some(span),
        );
    }
    if spec.is_allow() { (Verdict::Excepted, Some(span)) } else { (Verdict::Report, Some(span)) }
}

/// Whether the level already holds at the module that contains `hir_id`, i.e.
/// the attribute sits on the module (or the crate) and not on a smaller item.
fn is_wide(cx: &LateContext<'_>, lint: &'static Lint, hir_id: HirId) -> bool {
    let module = cx.tcx.parent_module(hir_id);
    let module_id = cx.tcx.local_def_id_to_hir_id(module.to_local_def_id());
    let at_module = cx.tcx.lint_level_spec_at_node(lint, module_id);
    (at_module.is_allow() || at_module.is_expect()) && matches!(at_module.src, LintLevelSource::Node { .. })
}

/// Reports `evorch_unjustified_suppression` at the site, naming the attribute.
pub fn report_unjustified(cx: &LateContext<'_>, hir_id: HirId, site: Span, attribute: Option<Span>, why: &str) {
    span_lint_hir_and_then(
        cx,
        EVORCH_UNJUSTIFIED_SUPPRESSION,
        hir_id,
        site,
        format!("an evorch lint is suppressed here, but {why}"),
        |diag| {
            if let Some(attribute) = attribute {
                diag.span_note(attribute, "suppressed by this attribute");
            }
            diag.help(
                "write `#[cfg_attr(dylint_lib = \"evorch_lints\", allow(<lint>, reason = \"...\"))]` on the item or statement",
            );
        },
    );
}
