//! What identifies one diagnostic in the baseline (docs/dylint.md, "Baseline").
//!
//! The lint repeats the identity as two notes of the diagnostic, because a
//! rustc JSON diagnostic carries neither the item that owns the site nor a
//! normalised form of it:
//!
//! - `evorch-item: <def path of the owning item>`
//! - `evorch-site: <kind>: <normalised snippet>`
//!
//! Neither contains a line number, an absolute path or any text of the
//! diagnostic message, so inserting lines or rewording a message keeps a site
//! the same site. `scripts/dylint-baseline.sh` reads exactly these two notes.

use clippy_utils::source::snippet_opt;
use rustc_hir::{Expr, ExprKind, HirId, Node};
use rustc_lint::LateContext;

pub const ITEM_NOTE_PREFIX: &str = "evorch-item: ";
pub const SITE_NOTE_PREFIX: &str = "evorch-site: ";

/// The two notes for the site `expr` (the call, or the path of a fn value).
pub fn notes<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) -> [String; 2] {
    let owner = cx.tcx.hir_get_parent_item(expr.hir_id).to_def_id();
    let site = site_expr(cx, expr);
    let snippet = site
        .span
        .source_callsite();
    let snippet = snippet_opt(cx, snippet).map_or_else(|| String::from("<no source>"), |text| normalise(&text));
    [
        format!("{ITEM_NOTE_PREFIX}{}", cx.tcx.def_path_str(owner)),
        format!("{SITE_NOTE_PREFIX}{}: {snippet}", context_kind(cx, site.hir_id)),
    ]
}

/// The call whose callee is `expr`, if there is one; otherwise `expr` itself.
fn site_expr<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) -> &'tcx Expr<'tcx> {
    if let Node::Expr(parent) = cx.tcx.parent_hir_node(expr.hir_id)
        && let ExprKind::Call(callee, _) = parent.kind
        && callee.hir_id == expr.hir_id
    {
        return parent;
    }
    expr
}

/// How the site sits in its statement: the syntax around the expression that
/// a line number cannot express.
fn context_kind(cx: &LateContext<'_>, id: HirId) -> &'static str {
    match cx.tcx.parent_hir_node(id) {
        Node::Stmt(stmt) => match stmt.kind {
            rustc_hir::StmtKind::Semi(_) => "stmt",
            rustc_hir::StmtKind::Expr(_) => "tail",
            _ => "other",
        },
        Node::LetStmt(_) => "let",
        Node::Block(_) => "tail",
        Node::Expr(_) => "arg",
        _ => "other",
    }
}

/// Collapses every run of whitespace to one space, so re-indenting or
/// re-wrapping a call does not change its identity.
fn normalise(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::normalise;

    #[test]
    fn collapses_whitespace_and_newlines() {
        assert_eq!(
            normalise("std::thread::sleep(\n        Duration::from_millis(5),\n    )"),
            "std::thread::sleep( Duration::from_millis(5), )"
        );
    }
}
