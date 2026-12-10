//! What identifies one diagnostic in the baseline (docs/dev/dylint.md, "Baseline").
//!
//! The lint repeats the identity as two notes of the diagnostic, because a
//! rustc JSON diagnostic carries neither the item that owns the site nor a
//! normalised form of it:
//!
//! - `evorch-item: <def path of the owning item>`
//! - `evorch-site: <kind>: <normalised snippet>[ [in <structure>]]`
//!
//! The structure is the branches, match arms, loops and closures between the
//! owning item and the site, outermost first, each named by what selects it
//! (`if <condition>: then`, `arm <pattern>`, `for <head> (exits: ...)`,
//! `closure`). A loop also names the `break`s and `return`s that leave it and
//! the branches they sit in, so two loops with one head differ by how they end.
//! When several structures of one item have the same name, the second and later
//! ones carry `#2`, `#3`... in source order. So a wait moved from one branch,
//! loop or closure of a function to another is a different site, though its
//! text and item are the same.
//!
//! The invariant: structures that coexist in one item never share a key. What
//! the key does not see (docs/dev/dylint.md, "Baseline"): a wait moved within one
//! block, and a structure removed and rebuilt with the same name.
//!
//! Neither note contains a line number, an absolute path or any text of the
//! diagnostic message, so inserting lines or rewording a message keeps a site
//! the same site. `scripts/dylint-baseline.sh` reads exactly these two notes.

use clippy_utils::source::snippet_opt;
use rustc_hir::{
    Arm, Expr, ExprKind, HirId, LoopSource, MatchSource, Node,
    intravisit::{self, Visitor},
};
use rustc_lint::LateContext;
use rustc_middle::{hir::nested_filter, ty::TyCtxt};
use rustc_span::Span;
use std::collections::HashMap;

pub const ITEM_NOTE_PREFIX: &str = "evorch-item: ";
pub const SITE_NOTE_PREFIX: &str = "evorch-site: ";

/// The longest condition, pattern or loop head kept in a key.
const HEAD_LIMIT: usize = 80;

/// The two notes for the site `expr` (the call, or the path of a fn value).
pub fn notes<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) -> [String; 2] {
    let owner = cx.tcx.hir_get_parent_item(expr.hir_id);
    let site = site_expr(cx, expr);
    let snippet = snippet_opt(cx, site.span.source_callsite()).map_or_else(|| String::from("<no source>"), |text| normalise(&text));
    let mut site_note = format!("{SITE_NOTE_PREFIX}{}: {snippet}", context_kind(cx, site.hir_id));
    let structure = numbered_structure(cx, owner, site.hir_id);
    if !structure.is_empty() {
        site_note.push_str(&format!(" [in {}]", structure.join(" > ")));
    }
    [format!("{ITEM_NOTE_PREFIX}{}", cx.tcx.def_path_str(owner.to_def_id())), site_note]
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

/// The structures between the owning item and `id`, outermost first, each with
/// its ordinal among the structures of the item that have the same name.
fn numbered_structure(cx: &LateContext<'_>, owner: rustc_hir::OwnerId, id: HirId) -> Vec<String> {
    let chain = chain(cx, id, None);
    if chain.is_empty() {
        return Vec::new();
    }
    let all = structures_of_item(cx, owner);
    chain
        .into_iter()
        .map(|(structure_id, name)| {
            let position = all.iter().filter(|(_, other)| *other == name).position(|(other, _)| *other == structure_id);
            match position {
                Some(index) if index > 0 => format!("{name} #{}", index + 1),
                _ => name,
            }
        })
        .collect()
}

/// The structures that enclose `id` within its item and below `until` (a loop,
/// when its exits are looked for), outermost first: `(id of the structure, name)`.
/// Each names what selects it (a condition, a pattern, a loop head), not where
/// it is, so adding code elsewhere does not change it.
fn chain(cx: &LateContext<'_>, id: HirId, until: Option<HirId>) -> Vec<(HirId, String)> {
    let mut path = Vec::new();
    let mut child = id;
    for (parent_id, node) in cx.tcx.hir_parent_iter(id) {
        if until == Some(parent_id) {
            break;
        }
        match node {
            Node::Item(_) | Node::ImplItem(_) | Node::TraitItem(_) | Node::ForeignItem(_) => break,
            Node::Expr(e) => {
                if let Some(found) = structures_introduced(cx, e).into_iter().find(|(structure, _)| *structure == child || *structure == e.hir_id) {
                    path.push(found);
                }
            }
            _ => {}
        }
        child = parent_id;
    }
    path.reverse();
    path
}

/// The structures `e` introduces: the parts of an `if` (the condition, the
/// `then` and the `else`), the arms of a written `match`, a loop, a closure.
/// A part is identified by its own node (the arm, the branch expression).
fn structures_introduced<'tcx>(cx: &LateContext<'tcx>, e: &'tcx Expr<'tcx>) -> Vec<(HirId, String)> {
    match e.kind {
        ExprKind::If(cond, then, otherwise) => {
            let head = head(cx, cond.span);
            let mut parts = vec![(cond.hir_id, format!("if {head}: condition")), (then.hir_id, format!("if {head}: then"))];
            if let Some(otherwise) = otherwise {
                parts.push((otherwise.hir_id, format!("if {head}: else")));
            }
            parts
        }
        // The arms of the desugarings of `for`, `?` and `.await` are not written by the user.
        ExprKind::Match(_, arms, MatchSource::Normal) => arms.iter().map(|arm| (arm.hir_id, format!("arm {}", arm_head(cx, arm)))).collect(),
        ExprKind::Loop(_, _, source, _) => vec![(e.hir_id, loop_name(cx, e, source))],
        ExprKind::Closure(_) => vec![(e.hir_id, String::from("closure"))],
        _ => Vec::new(),
    }
}

/// The name of every structure of the item, in source order, with its node:
/// what the ordinals count.
fn structures_of_item(cx: &LateContext<'_>, owner: rustc_hir::OwnerId) -> Vec<(HirId, String)> {
    let Some(body) = cx.tcx.hir_node_by_def_id(owner.def_id).body_id().map(|id| cx.tcx.hir_body(id)) else {
        return Vec::new();
    };
    let mut collector = Collector { cx, pending: HashMap::new(), found: Vec::new() };
    collector.visit_body(body);
    collector.found
}

struct Collector<'a, 'tcx> {
    cx: &'a LateContext<'tcx>,
    /// Parts of an `if` or arms of a `match` seen, named, not yet reached.
    pending: HashMap<HirId, String>,
    found: Vec<(HirId, String)>,
}

impl<'tcx> Visitor<'tcx> for Collector<'_, 'tcx> {
    type NestedFilter = nested_filter::OnlyBodies;

    fn maybe_tcx(&mut self) -> TyCtxt<'tcx> {
        self.cx.tcx
    }

    fn visit_expr(&mut self, e: &'tcx Expr<'tcx>) {
        self.pending.extend(structures_introduced(self.cx, e));
        if let Some(name) = self.pending.remove(&e.hir_id) {
            self.found.push((e.hir_id, name));
        }
        intravisit::walk_expr(self, e);
    }

    fn visit_arm(&mut self, arm: &'tcx Arm<'tcx>) {
        if let Some(name) = self.pending.remove(&arm.hir_id) {
            self.found.push((arm.hir_id, name));
        }
        intravisit::walk_arm(self, arm);
    }
}

/// The name of a loop: its head as written (`for x in xs`, `while n > 0`,
/// `loop`) and the ways out of it that the user wrote, each with the branches it
/// sits in: `for _ in 0..n (exits: break in if done(): then)`.
fn loop_name<'tcx>(cx: &LateContext<'tcx>, e: &'tcx Expr<'tcx>, source: LoopSource) -> String {
    let keyword = match source {
        LoopSource::Loop => "loop",
        LoopSource::While => "while",
        LoopSource::ForLoop => "for",
    };
    let head = loop_head(cx, e.span);
    let mut name = if head.starts_with(keyword) || head.starts_with('\'') { head } else { keyword.to_owned() };
    let exits = loop_exits(cx, e);
    if !exits.is_empty() {
        name.push_str(&format!(" (exits: {})", exits.join("; ")));
    }
    name
}

/// The `break`s that leave the loop and the `return`s of its function (not of a
/// closure inside it), as written, in source order, with the branches in between.
/// The `break`s and `return`s that desugaring writes (`for`, `while`, `?`,
/// `.await`) are not the user's and are skipped: they do not begin with the word.
fn loop_exits<'tcx>(cx: &LateContext<'tcx>, loop_expr: &'tcx Expr<'tcx>) -> Vec<String> {
    let ExprKind::Loop(body, ..) = loop_expr.kind else { return Vec::new() };
    let mut finder = ExitFinder { cx, loop_id: loop_expr.hir_id, exits: Vec::new() };
    finder.visit_block(body);
    let mut named = Vec::new();
    for (exit_id, word) in finder.exits {
        let between: Vec<String> = chain(cx, exit_id, Some(loop_expr.hir_id)).into_iter().map(|(_, name)| name).collect();
        let exit = if between.is_empty() { word.to_owned() } else { format!("{word} in {}", between.join(" > ")) };
        if !named.contains(&exit) {
            named.push(exit);
        }
    }
    named
}

struct ExitFinder<'a, 'tcx> {
    cx: &'a LateContext<'tcx>,
    loop_id: HirId,
    exits: Vec<(HirId, &'static str)>,
}

impl<'tcx> Visitor<'tcx> for ExitFinder<'_, 'tcx> {
    fn visit_expr(&mut self, e: &'tcx Expr<'tcx>) {
        let word = match e.kind {
            ExprKind::Break(destination, _) if destination.target_id.is_ok_and(|target| target == self.loop_id) => Some("break"),
            ExprKind::Ret(_) => Some("return"),
            _ => None,
        };
        if let Some(word) = word
            && snippet_opt(self.cx, e.span.source_callsite()).is_some_and(|text| text.starts_with(word))
            && !e.span.from_expansion()
        {
            self.exits.push((e.hir_id, word));
        }
        intravisit::walk_expr(self, e);
    }
}

/// The source of `span`, normalised and cut to `HEAD_LIMIT` characters.
fn head(cx: &LateContext<'_>, span: Span) -> String {
    let text = snippet_opt(cx, span.source_callsite()).map_or_else(|| String::from("<no source>"), |text| normalise(&text));
    cut(&text)
}

/// A match arm up to its `=>`: the pattern and the guard.
fn arm_head(cx: &LateContext<'_>, arm: &Arm<'_>) -> String {
    snippet_opt(cx, arm.span.source_callsite())
        .and_then(|text| text.split_once("=>").map(|(head, _)| cut(&normalise(head))))
        .unwrap_or_else(|| head(cx, arm.pat.span))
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
