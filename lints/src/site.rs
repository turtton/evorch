//! What identifies one diagnostic in the baseline (docs/dylint.md, "Baseline").
//!
//! The lint repeats the identity as two notes of the diagnostic, because a
//! rustc JSON diagnostic carries neither the item that owns the site nor a
//! normalised form of it:
//!
//! - `evorch-item: <def path of the owning item>`
//! - `evorch-site: <kind>: <normalised snippet>[ [in <structure>]]`
//!
//! The structure is the branches, match arms, loops and closures between the
//! owning item and the site (`if <condition>: then`, `arm <pattern>`, `for`,
//! `closure`), so a wait moved from one branch of a function to another is a
//! different site, though its text and item are the same.
//!
//! Neither contains a line number, an absolute path or any text of the
//! diagnostic message, so inserting lines or rewording a message keeps a site
//! the same site. `scripts/dylint-baseline.sh` reads exactly these two notes.

use clippy_utils::source::snippet_opt;
use rustc_hir::{Expr, ExprKind, HirId, LoopSource, MatchSource, Node};
use rustc_lint::LateContext;
use rustc_span::Span;

pub const ITEM_NOTE_PREFIX: &str = "evorch-item: ";
pub const SITE_NOTE_PREFIX: &str = "evorch-site: ";

/// The longest condition, pattern or loop head kept in a key.
const HEAD_LIMIT: usize = 80;

/// The two notes for the site `expr` (the call, or the path of a fn value).
pub fn notes<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) -> [String; 2] {
    let owner = cx.tcx.hir_get_parent_item(expr.hir_id).to_def_id();
    let site = site_expr(cx, expr);
    let snippet = snippet_opt(cx, site.span.source_callsite()).map_or_else(|| String::from("<no source>"), |text| normalise(&text));
    let mut site_note = format!("{SITE_NOTE_PREFIX}{}: {snippet}", context_kind(cx, site.hir_id));
    let structure = structure(cx, site.hir_id);
    if !structure.is_empty() {
        site_note.push_str(&format!(" [in {}]", structure.join(" > ")));
    }
    [format!("{ITEM_NOTE_PREFIX}{}", cx.tcx.def_path_str(owner)), site_note]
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

/// The branches, arms, loops and closures that enclose `id` within its item,
/// outermost first. Each names what selects it (a condition, a pattern, a loop
/// head), not where it is, so adding code elsewhere does not change it.
fn structure(cx: &LateContext<'_>, id: HirId) -> Vec<String> {
    let mut path = Vec::new();
    let mut child = id;
    for (parent_id, node) in cx.tcx.hir_parent_iter(id) {
        match node {
            Node::Item(_) | Node::ImplItem(_) | Node::TraitItem(_) | Node::ForeignItem(_) => break,
            Node::Arm(arm) => {
                // The arms of the desugarings of `for`, `?` and `.await` are not written by the user.
                if let Node::Expr(m) = cx.tcx.parent_hir_node(arm.hir_id)
                    && matches!(m.kind, ExprKind::Match(_, _, MatchSource::Normal))
                {
                    path.push(format!("arm {}", head(cx, arm.pat.span)));
                }
            }
            Node::Expr(e) => match e.kind {
                ExprKind::If(cond, then, otherwise) => {
                    let role = if child == then.hir_id {
                        "then"
                    } else if otherwise.is_some_and(|o| o.hir_id == child) {
                        "else"
                    } else {
                        "condition"
                    };
                    path.push(format!("if {}: {role}", head(cx, cond.span)));
                }
                ExprKind::Loop(_, _, source, _) => {
                    let name = match source {
                        LoopSource::Loop => "loop",
                        LoopSource::While => "while",
                        LoopSource::ForLoop => "for",
                    };
                    // The head is the source up to the body (`for x in xs`); a user's `loop` or an
                    // unreadable span falls back to the keyword.
                    let head = loop_head(cx, e.span);
                    path.push(if head.starts_with(name) { head } else { name.to_owned() });
                }
                ExprKind::Closure(_) => path.push(String::from("closure")),
                _ => {}
            },
            _ => {}
        }
        child = parent_id;
    }
    path.reverse();
    path
}

/// The source of `span`, normalised and cut to `HEAD_LIMIT` characters.
fn head(cx: &LateContext<'_>, span: Span) -> String {
    let text = snippet_opt(cx, span.source_callsite()).map_or_else(|| String::from("<no source>"), |text| normalise(&text));
    cut(&text)
}

/// The text of a loop up to its body (`for x in xs`, `while n > 0`), or empty.
fn loop_head(cx: &LateContext<'_>, span: Span) -> String {
    snippet_opt(cx, span.source_callsite())
        .and_then(|text| text.split_once('{').map(|(head, _)| cut(&normalise(head))))
        .unwrap_or_default()
}

fn cut(text: &str) -> String {
    if text.chars().count() <= HEAD_LIMIT {
        text.to_owned()
    } else {
        let mut cut: String = text.chars().take(HEAD_LIMIT).collect();
        cut.push('…');
        cut
    }
}

/// Collapses every run of whitespace to one space, so re-indenting or
/// re-wrapping a call does not change its identity.
fn normalise(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::{cut, normalise};

    #[test]
    fn collapses_whitespace_and_newlines() {
        assert_eq!(
            normalise("std::thread::sleep(\n        Duration::from_millis(5),\n    )"),
            "std::thread::sleep( Duration::from_millis(5), )"
        );
    }

    #[test]
    fn keeps_a_short_head_and_cuts_a_long_one() {
        assert_eq!(cut("n > 0"), "n > 0");
        assert_eq!(cut(&"x".repeat(200)).chars().count(), 81);
    }
}
