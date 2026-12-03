//! Determine which clock a direct wait in a Tokio test uses. The generated
//! runtime and the source async body must both be recognisable; a test name,
//! an attribute's spelling, or a neighbouring call is not clock evidence.

use crate::{site, suppression};
use clippy_utils::{diagnostics::span_lint_hir_and_then, is_test_function};
use rustc_hir::{
    Body, Expr, ExprKind, FnDecl, HirId, Node, StmtKind,
    def::{DefKind, Res},
    def_id::{DefId, LocalDefId},
    find_attr,
    intravisit::{self, FnKind, Visitor},
};
use rustc_lint::{LateContext, LateLintPass};
use rustc_middle::{
    hir::nested_filter,
    ty::{TyCtxt, TypeckResults},
};
use rustc_session::{declare_lint, impl_lint_pass};
use rustc_span::{Span, sym};
use std::{collections::HashMap, ops::ControlFlow};

use clippy_utils::sym as clippy_sym;

declare_lint! {
    /// Finds directly awaited Tokio sleeps in Tokio tests with a real clock.
    /// Prefer an observable completion event, or paused virtual time when
    /// testing a timer. Helper futures and mixed/unknown clocks are not gated.
    pub EVORCH_TOKIO_REAL_TIME_SLEEP,
    Warn,
    "a Tokio sleep waits on the wall clock in a test"
}

declare_lint! {
    /// Finds a fixed, positive timeout around a known completion future when
    /// an expired wall-clock deadline directly fails the Tokio test.
    pub EVORCH_TOKIO_FIXED_COMPLETION_TIMEOUT,
    Warn,
    "a fixed Tokio timeout makes completion depend on the wall clock in a test"
}

#[derive(Default)]
pub struct TokioTestPolicy {
    helper_clocks: HashMap<LocalDefId, bool>,
    clocks: HashMap<HirId, Clock>,
}

impl_lint_pass!(TokioTestPolicy => [EVORCH_TOKIO_REAL_TIME_SLEEP, EVORCH_TOKIO_FIXED_COMPLETION_TIMEOUT]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Clock {
    Virtual,
    Real,
    Mixed,
    Unknown,
}

impl<'tcx> LateLintPass<'tcx> for TokioTestPolicy {
    fn check_fn(
        &mut self,
        cx: &LateContext<'tcx>,
        kind: FnKind<'tcx>,
        _: &'tcx FnDecl<'tcx>,
        wrapper: &'tcx Body<'tcx>,
        _: Span,
        def: LocalDefId,
    ) {
        if !matches!(kind, FnKind::ItemFn(..)) || !is_test_function(cx.tcx, def) {
            return;
        }
        let Some((body, starts_paused)) = test_body(cx.tcx, wrapper) else {
            return;
        };
        let ExprKind::Block(block, _) = body.value.kind else {
            return;
        };
        let mut scan = Scan::new(cx.tcx, body);
        let mut direct_pause = None;
        for (i, stmt) in block.stmts.iter().enumerate() {
            scan.statement = i;
            if let StmtKind::Semi(expr) = stmt.kind
                && scan.op(expr) == Some(Op::Pause)
            {
                direct_pause = Some(i);
            }
            scan.visit_stmt(stmt);
        }
        scan.statement = block.stmts.len();
        if let Some(tail) = block.expr {
            scan.visit_expr(tail);
        }
        if scan.sites.is_empty() {
            return;
        }

        // One hop is enough for e.g. the repo's ManualClock::pause() helper.
        // This is only evidence to abstain, never to infer a virtual clock.
        let has_clock_helper = scan.local_calls.iter().any(|&def| {
            *self.helper_clocks.entry(def).or_insert_with(|| {
                cx.tcx.hir_node_by_def_id(def).body_id().is_some_and(|id| {
                    let body = cx.tcx.hir_body(id);
                    let mut helper = Scan::new(cx.tcx, body);
                    helper.visit_body(body);
                    helper.pauses != 0 || helper.other_control || helper.advance
                })
            })
        });
        for (expr, statement, nested) in scan.sites {
            let clock = if nested {
                Clock::Unknown
            } else if scan.other_control
                || scan.pauses > usize::from(direct_pause.is_some())
                || (starts_paused && scan.pauses > 0)
                || (scan.advance && !starts_paused && direct_pause.is_none())
            {
                Clock::Mixed
            } else if has_clock_helper {
                Clock::Unknown
            } else if starts_paused || direct_pause.is_some_and(|i| i < statement) {
                Clock::Virtual
            } else if direct_pause.is_some() {
                Clock::Mixed
            } else {
                Clock::Real
            };
            self.clocks.insert(expr.hir_id, clock);
        }
    }

    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if self.clocks.remove(&expr.hir_id) != Some(Clock::Real) || expr.span.from_expansion() {
            return;
        }
        let Some(await_expr) = immediately_awaited(cx.tcx, expr) else {
            return;
        };
        let (lint, help) = match operation(cx.tcx, cx.typeck_results(), expr) {
            Some(Op::Sleep) => (
                EVORCH_TOKIO_REAL_TIME_SLEEP,
                "await an explicit completion event, or use paused virtual time to test a timer",
            ),
            Some(Op::Timeout)
                if !find_attr!(cx.tcx, expr.hir_id.owner.def_id, ShouldPanic { .. })
                    && fixed_completion(cx, expr, await_expr) =>
            {
                (
                    EVORCH_TOKIO_FIXED_COMPLETION_TIMEOUT,
                    "await the completion future directly; leave hang detection to the test runner",
                )
            }
            _ => return,
        };
        let (verdict, attribute) = suppression::verdict(cx, lint, expr.hir_id);
        match verdict {
            suppression::Verdict::Excepted => {}
            suppression::Verdict::Unjustified(why) => {
                suppression::report_unjustified(cx, expr.hir_id, expr.span, attribute, why);
            }
            suppression::Verdict::Report => {
                let notes = site::notes(cx, expr);
                span_lint_hir_and_then(cx, lint, expr.hir_id, expr.span, lint.desc, |diag| {
                    diag.help(help);
                    for note in notes {
                        diag.note(note);
                    }
                });
            }
        }
    }
}

/// Tokio's test macro binds the original async block in a generated `let` and
/// drives it with a generated runtime. Read the typed builder rather than
/// trying to parse the consumed `#[tokio::test(...)]` attribute from source.
fn test_body<'tcx>(
    tcx: TyCtxt<'tcx>,
    wrapper: &'tcx Body<'tcx>,
) -> Option<(&'tcx Body<'tcx>, bool)> {
    let ExprKind::Block(block, _) = wrapper.value.kind else {
        return None;
    };
    let StmtKind::Let(local) = block.stmts.first()?.kind else {
        return None;
    };
    let init = local.init?;
    let ExprKind::Closure(closure) = init.kind else {
        return None;
    };
    let expansion = init.span.ctxt().outer_expn_data();
    let macro_def = expansion.macro_def_id?;
    if tcx.crate_name(macro_def.krate).as_str() != "tokio_macros"
        || !matches!(tcx.item_name(macro_def).as_str(), "test" | "test_rt")
    {
        return None;
    }
    let typeck = tcx.typeck_body(wrapper.id());
    let mut builders = 0;
    let mut block_ons = 0;
    let mut paused = None;
    clippy_utils::visitors::for_each_expr_without_closures(wrapper.value, |expr| {
        match operation(tcx, typeck, expr) {
            Some(Op::Builder) => builders += 1,
            Some(Op::BlockOn) => block_ons += 1,
            Some(Op::StartPaused) => {
                let ExprKind::MethodCall(_, _, [arg], _) = expr.kind else {
                    return ControlFlow::Break(());
                };
                let ExprKind::Lit(lit) = arg.kind else {
                    return ControlFlow::Break(());
                };
                paused = match lit.node {
                    rustc_ast::ast::LitKind::Bool(value) => Some(value),
                    _ => return ControlFlow::Break(()),
                };
            }
            _ => {}
        }
        ControlFlow::Continue(())
    })
    .is_none()
    .then_some(())?;
    (builders == 1 && block_ons == 1).then(|| (tcx.hir_body(closure.body), paused.unwrap_or(false)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Sleep,
    Timeout,
    Pause,
    Resume,
    Advance,
    Builder,
    BlockOn,
    Enter,
    StartPaused,
}

fn call_def_id(typeck: &TypeckResults<'_>, expr: &Expr<'_>) -> Option<DefId> {
    match expr.kind {
        ExprKind::Call(callee, _) if let ExprKind::Path(ref path) = callee.kind => {
            typeck.qpath_res(path, callee.hir_id).opt_def_id()
        }
        ExprKind::MethodCall(..) => typeck.type_dependent_def_id(expr.hir_id),
        _ => None,
    }
}

fn operation(tcx: TyCtxt<'_>, typeck: &TypeckResults<'_>, expr: &Expr<'_>) -> Option<Op> {
    operation_of(tcx, call_def_id(typeck, expr)?)
}

fn definition_path(tcx: TyCtxt<'_>, def: DefId) -> String {
    // AgentRuntime is local in runtime's unit tests and external in the
    // integration targets; neither case should depend on diagnostic spelling.
    rustc_middle::ty::print::with_resolve_crate_name!(
        rustc_middle::ty::print::with_no_visible_paths!(
            rustc_middle::ty::print::with_no_trimmed_paths!(tcx.def_path_str(def))
        )
    )
}

fn impl_type_path(tcx: TyCtxt<'_>, def: DefId) -> Option<String> {
    let imp = tcx.impl_of_assoc(def)?;
    let adt = tcx
        .type_of(imp)
        .instantiate_identity()
        .skip_normalization()
        .ty_adt_def()?;
    Some(definition_path(tcx, adt.did()))
}

fn operation_of(tcx: TyCtxt<'_>, def: DefId) -> Option<Op> {
    if tcx.crate_name(def.krate) != clippy_sym::tokio {
        return None;
    }
    match tcx.item_name(def).as_str() {
        "sleep" | "timeout" | "pause" | "resume" | "advance" => {
            match definition_path(tcx, def).as_str() {
                "tokio::time::sleep::sleep" => Some(Op::Sleep),
                "tokio::time::timeout::timeout" => Some(Op::Timeout),
                "tokio::time::clock::pause" => Some(Op::Pause),
                "tokio::time::clock::resume" => Some(Op::Resume),
                "tokio::time::clock::advance" => Some(Op::Advance),
                _ => None,
            }
        }
        name @ ("new_current_thread" | "new_multi_thread" | "start_paused" | "block_on"
        | "enter") => match (impl_type_path(tcx, def)?.as_str(), name) {
            ("tokio::runtime::builder::Builder", "new_current_thread" | "new_multi_thread") => {
                Some(Op::Builder)
            }
            ("tokio::runtime::builder::Builder", "start_paused") => Some(Op::StartPaused),
            (
                "tokio::runtime::runtime::Runtime"
                | "tokio::runtime::handle::Handle"
                | "tokio::runtime::local_runtime::LocalRuntime",
                "block_on",
            ) => Some(Op::BlockOn),
            (
                "tokio::runtime::runtime::Runtime"
                | "tokio::runtime::handle::Handle"
                | "tokio::runtime::local_runtime::LocalRuntime",
                "enter",
            ) => Some(Op::Enter),
            _ => None,
        },
        _ => None,
    }
}

fn immediately_awaited<'tcx>(tcx: TyCtxt<'tcx>, expr: &Expr<'_>) -> Option<&'tcx Expr<'tcx>> {
    let into_future = tcx.parent_hir_node(expr.hir_id);
    let Node::Expr(into_future) = into_future else {
        return None;
    };
    let Node::Expr(await_expr) = tcx.parent_hir_node(into_future.hir_id) else {
        return None;
    };
    clippy_utils::desugar_await(await_expr).filter(|inner| inner.hir_id == expr.hir_id)?;
    Some(await_expr)
}

/// A timer around a known completion future with a fixed, positive deadline,
/// where failing to complete in time *directly* panics the test.
fn fixed_completion(cx: &LateContext<'_>, call: &Expr<'_>, await_expr: &Expr<'_>) -> bool {
    let ExprKind::Call(_, [duration, future]) = call.kind else {
        return false;
    };
    let Node::Expr(parent) = cx.tcx.parent_hir_node(await_expr.hir_id) else {
        return false;
    };
    let ExprKind::MethodCall(segment, receiver, _, _) = parent.kind else {
        return false;
    };
    if receiver.hir_id != await_expr.hir_id
        || !matches!(segment.ident.name.as_str(), "expect" | "unwrap")
    {
        return false;
    }
    let cx_typeck = cx.typeck_results();
    let tcx = cx.tcx;
    if !cx_typeck
        .expr_ty(receiver)
        .ty_adt_def()
        .is_some_and(|adt| tcx.is_diagnostic_item(sym::Result, adt.did()))
    {
        return false;
    }
    let join_handle = cx_typeck.expr_ty(future).ty_adt_def().is_some_and(|adt| {
        definition_path(tcx, adt.did()) == "tokio::runtime::task::join::JoinHandle"
    });
    let run_wait = call_def_id(cx_typeck, future).is_some_and(|def| {
        tcx.item_name(def).as_str() == "wait"
            && impl_type_path(tcx, def).as_deref() == Some("runtime::runtime::AgentRuntime")
    });
    // Follow immutable local bindings, but not mutable bindings or arbitrary
    // expressions; their initializer does not prove a fixed deadline here.
    (join_handle || run_wait)
        && positive_duration(tcx, cx_typeck, clippy_utils::expr_or_init(cx, duration))
}

fn positive_duration<'tcx>(
    tcx: TyCtxt<'tcx>,
    typeck: &TypeckResults<'tcx>,
    expr: &Expr<'_>,
) -> bool {
    // A local constant has an accessible initializer. Do not evaluate an
    // arbitrary expression or assume that a constant is nonzero.
    let (typeck, expr) = if let ExprKind::Path(ref path) = expr.kind {
        let Res::Def(DefKind::Const { .. }, def) = typeck.qpath_res(path, expr.hir_id) else {
            return false;
        };
        let Some(body_id) = def
            .as_local()
            .and_then(|def| tcx.hir_node_by_def_id(def).body_id())
        else {
            return false;
        };
        (tcx.typeck_body(body_id), tcx.hir_body(body_id).value)
    } else {
        (typeck, expr)
    };
    let ExprKind::Call(_, [arg]) = expr.kind else {
        return false;
    };
    let ExprKind::Lit(lit) = arg.kind else {
        return false;
    };
    matches!(lit.node, rustc_ast::ast::LitKind::Int(value, _) if value.get() > 0)
        && call_def_id(typeck, expr).is_some_and(|def| {
            impl_type_path(tcx, def).as_deref() == Some("core::time::Duration")
                && matches!(
                    tcx.item_name(def).as_str(),
                    "from_secs" | "from_millis" | "from_micros" | "from_nanos"
                )
        })
}

struct Scan<'tcx> {
    tcx: TyCtxt<'tcx>,
    typeck: &'tcx TypeckResults<'tcx>,
    statement: usize,
    nested: bool,
    sites: Vec<(&'tcx Expr<'tcx>, usize, bool)>,
    local_calls: Vec<LocalDefId>,
    pauses: usize,
    advance: bool,
    other_control: bool,
}

impl<'tcx> Scan<'tcx> {
    fn new(tcx: TyCtxt<'tcx>, body: &'tcx Body<'tcx>) -> Self {
        Self {
            tcx,
            typeck: tcx.typeck_body(body.id()),
            statement: 0,
            nested: false,
            sites: Vec::new(),
            local_calls: Vec::new(),
            pauses: 0,
            advance: false,
            other_control: false,
        }
    }

    fn op(&self, expr: &Expr<'_>) -> Option<Op> {
        operation(self.tcx, self.typeck, expr)
    }
}

impl<'tcx> Visitor<'tcx> for Scan<'tcx> {
    type NestedFilter = nested_filter::OnlyBodies;

    fn maybe_tcx(&mut self) -> TyCtxt<'tcx> {
        self.tcx
    }

    fn visit_nested_body(&mut self, id: rustc_hir::BodyId) {
        let old_typeck = self.typeck;
        self.typeck = self.tcx.typeck_body(id);
        let old_nested = self.nested;
        self.nested = true;
        self.visit_body(self.tcx.hir_body(id));
        self.nested = old_nested;
        self.typeck = old_typeck;
    }

    fn visit_expr(&mut self, expr: &'tcx Expr<'tcx>) {
        if let Some(def) = call_def_id(self.typeck, expr) {
            match operation_of(self.tcx, def) {
                Some(Op::Sleep | Op::Timeout) => {
                    self.sites.push((expr, self.statement, self.nested))
                }
                Some(Op::Pause) => self.pauses += 1,
                Some(Op::Advance) => self.advance = true,
                Some(Op::Resume | Op::Builder | Op::BlockOn | Op::Enter | Op::StartPaused) => {
                    self.other_control = true
                }
                None => self.local_calls.extend(def.as_local()),
            }
        } else if let ExprKind::Path(ref path) = expr.kind
            && let Res::Def(_, def) = self.typeck.qpath_res(path, expr.hir_id)
            && matches!(operation_of(self.tcx, def), Some(Op::Pause | Op::Resume | Op::Advance))
            // A fn value can be called indirectly. Don't count an ordinary callee twice.
            && !matches!(self.tcx.parent_hir_node(expr.hir_id), Node::Expr(parent)
                if matches!(parent.kind, ExprKind::Call(callee, _) if callee.hir_id == expr.hir_id))
        {
            self.other_control = true;
        }
        intravisit::walk_expr(self, expr);
    }
}
