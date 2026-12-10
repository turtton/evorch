//! ERR-01: keep the typed cause when constructing another error.

use clippy_utils::diagnostics::span_lint_hir_and_then;
use clippy_utils::macros::matching_root_macro_call;
use clippy_utils::sym;
use clippy_utils::ty::implements_trait;
use rustc_ast::attr::data_structures::CfgEntry;
use rustc_hir::def::{CtorOf, DefKind, Res};
use rustc_hir::{Expr, ExprKind, HirId, QPath, StmtKind, UnOp, find_attr};
use rustc_lint::{LateContext, LateLintPass};
use rustc_middle::lint::LintLevelSource;
use rustc_middle::ty::Ty;
use rustc_session::{declare_lint, impl_lint_pass};
use rustc_span::{Span, Symbol};

use crate::{site, suppression};

declare_lint! {
    pub EVORCH_ERROR_CAUSE_STRINGIFIED,
    Warn,
    "a typed error cause is reduced to a String field of another error (ERR-01)"
}

pub struct ErrorCause;
impl_lint_pass!(ErrorCause => [EVORCH_ERROR_CAUSE_STRINGIFIED]);

impl<'tcx> LateLintPass<'tcx> for ErrorCause {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if expr.span.from_expansion() {
            return;
        }
        let typeck = cx.typeck_results();
        let ty = typeck.expr_ty(expr);
        // Check a direct construction, not arbitrary calls returning an error.
        let (shape, fields): (_, Vec<_>) = match expr.kind {
            ExprKind::Call(callee, args)
                if matches!(callee.kind, ExprKind::Path(ref path) if matches!(
                    typeck.qpath_res(path, callee.hir_id), Res::Def(DefKind::Ctor(CtorOf::Variant, _), _)
                )) =>
            {
                ("tuple variant", args.iter().collect())
            }
            ExprKind::Struct(ref path, fields, _)
                if matches!(
                    typeck.qpath_res(path, expr.hir_id),
                    Res::Def(DefKind::Variant, _)
                ) =>
            {
                (
                    "named variant",
                    fields.iter().map(|field| field.expr).collect(),
                )
            }
            _ => return,
        };
        if !ty.ty_adt_def().is_some_and(|adt| adt.is_enum()) {
            return;
        }
        for field in &fields {
            if !typeck
                .expr_ty_adjusted(field)
                .ty_adt_def()
                .is_some_and(|adt| Some(adt.did()) == cx.tcx.lang_items().string())
            {
                continue;
            }
            let Some((conversion, origins)) = stringified(cx, field) else {
                continue;
            };
            if is_error(cx, ty)
                && origins.into_iter().any(|origin| {
                    is_error(cx, typeck.expr_ty(origin))
                        && !local(cx, origin).is_some_and(|binding| {
                            fields.iter().any(|other| local(cx, other) == Some(binding))
                        })
                })
            {
                report(cx, expr, shape, conversion);
                return;
            }
        }
    }
}

fn is_error<'tcx>(cx: &LateContext<'tcx>, ty: Ty<'tcx>) -> bool {
    let Some(error) = cx.tcx.get_diagnostic_item(sym::Error) else {
        return false;
    };
    // `Box<dyn Error>` need not itself implement Error; it holds an Error.
    let ty = ty.peel_refs();
    implements_trait(cx, ty, error, &[])
        || ty
            .boxed_ty()
            .is_some_and(|inner| implements_trait(cx, inner, error, &[]))
}

/// An identical local binding passed separately to the constructor is retained.
/// Do not mistake another cause of the same type for this one.
fn local(cx: &LateContext<'_>, mut expr: &Expr<'_>) -> Option<HirId> {
    loop {
        match expr.kind {
            ExprKind::AddrOf(_, _, inner) => expr = inner,
            ExprKind::Unary(UnOp::Deref, inner)
                if cx
                    .typeck_results()
                    .type_dependent_def_id(expr.hir_id)
                    .is_none() =>
            {
                expr = inner;
            }
            _ => break,
        }
    }
    let ExprKind::Path(QPath::Resolved(_, path)) = expr.kind else {
        return None;
    };
    let Res::Local(id) = path.res else {
        return None;
    };
    Some(id)
}

fn stringified<'tcx>(
    cx: &LateContext<'tcx>,
    field: &'tcx Expr<'tcx>,
) -> Option<(&'static str, Vec<&'tcx Expr<'tcx>>)> {
    if matching_root_macro_call(cx, field.span, sym::format_macro).is_some() {
        // The standard macro wraps `alloc::fmt::format` in `must_use`.
        // The pinned rustc's format_args block first binds the borrowed
        // formatting arguments (including captures) as a tuple.
        let ExprKind::Call(_, [body]) = field.kind else {
            return None;
        };
        let ExprKind::Block(wrapper, _) = body.kind else {
            return None;
        };
        let ExprKind::Call(_, [args]) = wrapper.expr?.kind else {
            return None;
        };
        let ExprKind::Block(block, _) = args.kind else {
            return None;
        };
        let StmtKind::Let(args) = block.stmts.first()?.kind else {
            return None;
        };
        let ExprKind::Tup(args) = args.init?.kind else {
            return None;
        };
        let origins = args.iter().filter_map(|arg| {
            if let ExprKind::AddrOf(_, _, arg) = arg.kind {
                Some(arg)
            } else {
                None
            }
        });
        return Some(("format!", origins.collect()));
    }
    if field.span.from_expansion() {
        return None;
    }
    let typeck = cx.typeck_results();
    let (def, origin) = match field.kind {
        ExprKind::MethodCall(_, receiver, [], _) => {
            (typeck.type_dependent_def_id(field.hir_id)?, receiver)
        }
        ExprKind::Call(callee, [arg]) => {
            let ExprKind::Path(ref path) = callee.kind else {
                return None;
            };
            (typeck.qpath_res(path, callee.hir_id).opt_def_id()?, arg)
        }
        _ => return None,
    };
    let trait_id = cx.tcx.trait_of_assoc(def)?;
    cx.tcx
        .is_diagnostic_item(sym::ToString, trait_id)
        .then(|| ("ToString::to_string", vec![origin]))
}

fn report<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>, shape: &str, conversion: &str) {
    let lint = EVORCH_ERROR_CAUSE_STRINGIFIED;
    let (verdict, attribute) = suppression::verdict(cx, lint, expr.hir_id);
    let marker = has_boundary_marker(cx, expr.span);
    let reason = match verdict {
        suppression::Verdict::Unjustified(why) => Some(why),
        suppression::Verdict::Excepted => {
            match cx.tcx.lint_level_spec_at_node(lint, expr.hir_id).src {
                // The existing gate clears user-supplied lint flags; keep the
                // shared suppression convention for command-line overrides.
                LintLevelSource::CommandLine(..) => return,
                LintLevelSource::Node { name, span, .. }
                    if name.as_str() != "evorch_error_cause_stringified"
                        || !dylint_cfg_attr(cx, expr.hir_id, span) =>
                {
                    Some(
                        "ERR-04 requires a lint-specific reasoned `allow` inside `cfg_attr(dylint_lib = \"evorch_lints\", ...)`",
                    )
                }
                _ if marker => return,
                _ => Some(
                    "ERR-04 requires an `error-boundary: <ID> — <reason>` comment immediately before the constructor",
                ),
            }
        }
        suppression::Verdict::Report if attribute.is_some() || marker => {
            Some("ERR-04 requires both the boundary marker and a lint-specific reasoned `allow`")
        }
        suppression::Verdict::Report => None,
    };
    if let Some(why) = reason {
        suppression::report_unjustified(cx, expr.hir_id, expr.span, attribute, why);
        return;
    }
    span_lint_hir_and_then(
        cx,
        lint,
        expr.hir_id,
        expr.span,
        format!(
            "typed error cause reduced to a String field of an error {shape} via {conversion} (ERR-01)"
        ),
        |diag| {
            diag.help("retain the cause using `#[source]` or `#[from]` (docs/dev/error-handling.md)");
            for note in site::notes(cx, expr) {
                diag.note(note);
            }
        },
    );
}

fn dylint_cfg_attr(cx: &LateContext<'_>, id: HirId, allow: Span) -> bool {
    let lib_key = Symbol::intern("dylint_lib");
    let lib_name = Symbol::intern("evorch_lints");
    std::iter::once(id)
        .chain(cx.tcx.hir_parent_id_iter(id))
        .any(|node| {
            // The expanded allow's span sits within the compiler's recorded
            // cfg_attr span; a different, adjacent cfg_attr cannot authorize it.
            find_attr!(cx.tcx, node, CfgAttrTrace(cfgs) => cfgs).is_some_and(|cfgs| {
                cfgs.iter().any(|(cfg, span)| {
                    span.contains(allow)
                        && matches!(cfg, CfgEntry::NameValue { name, value: Some(value), .. }
                        if *name == lib_key && *value == lib_name)
                })
            })
        })
}

fn has_boundary_marker(cx: &LateContext<'_>, span: Span) -> bool {
    let source_map = cx.tcx.sess.source_map();
    let Ok(loc) = source_map.lookup_line(span.lo()) else {
        return false;
    };
    let Some(previous) = loc.line.checked_sub(1) else {
        return false;
    };
    let prefix = span
        .with_lo(loc.sf.line_bounds(loc.line).start)
        .with_hi(span.lo());
    loc.sf
        .get_line(previous)
        .is_some_and(|line| valid_marker(&line))
        && source_map
            .span_to_snippet(prefix)
            .is_ok_and(|text| text.trim().is_empty())
}

fn valid_marker(line: &str) -> bool {
    let Some((id, reason)) = line
        .trim_start()
        .strip_prefix("// error-boundary: ")
        .and_then(|marker| marker.split_once(" — "))
    else {
        return false;
    };
    matches!(id, "external-text" | "presentation" | "redacted" | "domain")
        && !reason.trim().is_empty()
}
