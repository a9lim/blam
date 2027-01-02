//! qBLC naive reference evaluator: the executable semantics of
//! `docs/quantum/architecture.md`.
//!
//! Small-step leftmost-outermost reduction over terms extended with primitive
//! constants and opaque qubit handles, a branch-local quantum store of
//! unnormalized `Z[ω]/√2^k` statevectors, and measurement branching with exact
//! weights (nothing is ever sampled). Deliberately favors obvious correctness
//! over speed, like `classical::reference`; the KN-store fast path is lockstep-tested
//! against this. Classical engines remain behaviorally isolated.
//!
//! Spec anchors, in order of the surprises they encode:
//! - `new M → #(q,0)` discards M *unevaluated* (species-blind, K-style);
//!   every other primitive takes its arguments strictly left-to-right to
//!   WHNF, stays neutral on rigid-variable heads, Errs on non-handle values
//!   *before* any effect, and consumes epochs atomically only when the full
//!   redex is assembled.
//! - A handle in operator position is Err, not a stuck normal form.
//! - Unnormalized branch vectors: a Halt leaf's sole mass is ‖v‖² = Tr vv†.
//! - Capacity (qubit count, denominator exponent, coefficient overflow,
//!   branch count) is a fate, never a panic or a wrong number.

use crate::blc::Term;
use crate::quantum::{Budget, Capacity, Effect, ErrKind, Fate, Leaf, Prim, Store};
use std::cell::Cell;
use std::rc::Rc;

/// Term extended with primitives and handles. Both extensions are closed
/// constants: shift and substitution pass through them untouched. Handles
/// have no syntactic intro form — only `new` mints them at runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QTerm {
    Var(u32),
    Lam(Rc<QTerm>),
    App(Rc<QTerm>, Rc<QTerm>),
    Prim(Prim),
    /// (qubit id, epoch)
    Handle(u32, u32),
}

pub fn qt_of_term(t: &Term) -> QTerm {
    match t {
        Term::Var(n) => QTerm::Var(*n),
        Term::Lam(b) => QTerm::Lam(Rc::new(qt_of_term(b))),
        Term::App(f, a) => QTerm::App(Rc::new(qt_of_term(f)), Rc::new(qt_of_term(a))),
    }
}

/// The trace event for a unary gate firing.
fn gate1_effect(p: Prim, q: u32, e: u32) -> Effect {
    match p {
        Prim::H => Effect::H(q, e),
        Prim::T => Effect::T(q, e),
        Prim::S => Effect::S(q, e),
        Prim::X => Effect::X(q, e),
        Prim::Z => Effect::Z(q, e),
        _ => unreachable!("gate1_effect on {:?}", p),
    }
}

/// How a primitive treats an argument subterm.
enum ArgView {
    /// A handle value — the species the primitive wants.
    Handle(u32, u32),
    /// A canonical non-handle value (λ, bare/undersaturated prim, pair):
    /// species Err, fired before any effect and before the value's interior
    /// is normalized ("Err precedes effects", `docs/quantum/architecture.md`).
    Value,
    /// Anything else: search inside for the next redex. If the interior is
    /// already fully normal (rigid/neutral head), the search returns None
    /// and the primitive application simply stays symbolic in the NF.
    Search,
}

struct Ctx<'a> {
    store: &'a mut Store,
    budget: &'a Budget,
    /// Effect path of the current branch; primitives append as they fire.
    /// `None` on the untraced path (`run`), which never materialises one —
    /// the trace was pure overhead there, a `Vec` push per primitive plus a
    /// full clone at every fork.
    trace: Option<&'a mut Vec<Effect>>,
}

impl Ctx<'_> {
    /// Record a fired effect. The event itself is only built when a trace
    /// is being kept.
    fn emit(&mut self, e: impl FnOnce() -> Effect) {
        if let Some(t) = self.trace.as_deref_mut() {
            t.push(e());
        }
    }
}

/// Run one program (already applied to its signature) to its truncated branch
/// tree. Exact, deterministic, never samples.
///
/// # Panics
///
/// On a degenerate budget — see [`Budget::validate`], which both engines
/// call and which spells out why zero is outside the contract rather
/// than a tighter one.
pub fn run(term: QTerm, budget: &Budget) -> Vec<Leaf> {
    run_impl::<false>(term, budget)
        .into_iter()
        .map(|(leaf, _)| leaf)
        .collect()
}

/// `run`, additionally returning each leaf's effect path (root to leaf,
/// `Meas` outcomes included). Two runs are effect-trace equivalent when the
/// leaf sequences pair up with identical paths, fates, and masses.
///
/// # Panics
///
/// On a degenerate budget — see [`Budget::validate`].
pub fn run_traced(term: QTerm, budget: &Budget) -> Vec<(Leaf, Vec<Effect>)> {
    run_impl::<true>(term, budget)
}

// ---------------------------------------------------------------------------
// Internal meta-cached reference term (`RNode`) used by `run_impl`.
//
// Preserves the public `QTerm` enum untouched while caching two O(1) facts on
// every node:
// - `max_free`: largest free de Bruijn index (0 = closed), letting `instantiate`
//   and `shifted` skip closed subtrees (like the 200-node Church-pair bitlist
//   `⌜p⌝` in `q selfint`) and share `Rc<RNode>`s in O(1) without calling
//   `has_free` or re-allocating `Rc`s.
// - `normal`: lazily latched to `true` once `search` proves the immutable
//   subtree has no redexes (store-independent, because any `Handle` in
//   operator or primitive-arg position returns `Fail`/`Rewritten`/`Fork`/`Full`,
//   never `Found::None`).
// ---------------------------------------------------------------------------

enum RKind {
    Var(u32),
    Lam(Rc<RNode>),
    App(Rc<RNode>, Rc<RNode>),
    Prim(Prim),
    Handle(u32, u32),
}

struct RNode {
    kind: RKind,
    max_free: u32,
    normal: Cell<bool>,
}

thread_local! {
    static INTERNED_VARS: [Rc<RNode>; 65] = std::array::from_fn(|n| {
        Rc::new(RNode {
            kind: RKind::Var(n as u32),
            max_free: n as u32,
            normal: Cell::new(true),
        })
    });
    static INTERNED_PRIMS: [Rc<RNode>; 8] = [
        Prim::New,
        Prim::H,
        Prim::T,
        Prim::Cnot,
        Prim::Meas,
        Prim::S,
        Prim::X,
        Prim::Z,
    ]
    .map(|p| {
        Rc::new(RNode {
            kind: RKind::Prim(p),
            max_free: 0,
            normal: Cell::new(true),
        })
    });
}

#[inline]
fn prim_idx(p: Prim) -> usize {
    match p {
        Prim::New => 0,
        Prim::H => 1,
        Prim::T => 2,
        Prim::Cnot => 3,
        Prim::Meas => 4,
        Prim::S => 5,
        Prim::X => 6,
        Prim::Z => 7,
    }
}

impl RNode {
    #[inline]
    fn var(n: u32) -> Rc<Self> {
        if (n as usize) < 65 {
            return INTERNED_VARS.with(|t| Rc::clone(&t[n as usize]));
        }
        Rc::new(Self {
            kind: RKind::Var(n),
            max_free: n,
            normal: Cell::new(true),
        })
    }

    #[inline]
    fn lam(b: Rc<Self>) -> Rc<Self> {
        let mf = b.max_free.saturating_sub(1);
        let norm = b.normal.get();
        Rc::new(Self {
            kind: RKind::Lam(b),
            max_free: mf,
            normal: Cell::new(norm),
        })
    }

    #[inline]
    fn app(f: Rc<Self>, a: Rc<Self>) -> Rc<Self> {
        let mf = f.max_free.max(a.max_free);
        Rc::new(Self {
            kind: RKind::App(f, a),
            max_free: mf,
            normal: Cell::new(false),
        })
    }

    #[inline]
    fn prim(p: Prim) -> Rc<Self> {
        INTERNED_PRIMS.with(|t| Rc::clone(&t[prim_idx(p)]))
    }

    #[inline]
    fn handle(q: u32, e: u32) -> Rc<Self> {
        Rc::new(Self {
            kind: RKind::Handle(q, e),
            max_free: 0,
            normal: Cell::new(true),
        })
    }

    fn from_qterm(t: &QTerm) -> Rc<Self> {
        match t {
            QTerm::Var(n) => Self::var(*n),
            QTerm::Lam(b) => Self::lam(Self::from_qterm(b)),
            QTerm::App(f, a) => Self::app(Self::from_qterm(f), Self::from_qterm(a)),
            QTerm::Prim(p) => Self::prim(*p),
            QTerm::Handle(q, e) => Self::handle(*q, *e),
        }
    }

    #[cfg(test)]
    fn to_qterm(&self) -> QTerm {
        match &self.kind {
            RKind::Var(n) => QTerm::Var(*n),
            RKind::Lam(b) => QTerm::Lam(Rc::new(b.to_qterm())),
            RKind::App(f, a) => QTerm::App(Rc::new(f.to_qterm()), Rc::new(a.to_qterm())),
            RKind::Prim(p) => QTerm::Prim(*p),
            RKind::Handle(q, e) => QTerm::Handle(*q, *e),
        }
    }

    fn church_bool(outcome_zero: bool) -> Rc<Self> {
        Self::lam(Self::lam(Self::var(if outcome_zero { 2 } else { 1 })))
    }
}

fn r_shifted(t: &Rc<RNode>, d: i64, cutoff: u32) -> Option<Rc<RNode>> {
    if t.max_free < cutoff || d == 0 {
        return None;
    }
    match &t.kind {
        RKind::Var(n) => Some(RNode::var((*n as i64 + d) as u32)),
        RKind::Lam(b) => r_shifted(b, d, cutoff + 1).map(RNode::lam),
        RKind::App(f, a) => {
            let nf = r_shifted(f, d, cutoff);
            let na = r_shifted(a, d, cutoff);
            if nf.is_none() && na.is_none() {
                None
            } else {
                Some(RNode::app(
                    nf.unwrap_or_else(|| Rc::clone(f)),
                    na.unwrap_or_else(|| Rc::clone(a)),
                ))
            }
        }
        RKind::Prim(_) | RKind::Handle(_, _) => None,
    }
}

fn r_instantiate(body: &Rc<RNode>, arg: &Rc<RNode>, depth: u32) -> Option<Rc<RNode>> {
    if body.max_free <= depth {
        return None;
    }
    match &body.kind {
        RKind::Var(n) if *n == depth + 1 => {
            if depth == 0 || arg.max_free == 0 {
                Some(Rc::clone(arg))
            } else {
                Some(r_shifted(arg, depth as i64, 1).unwrap_or_else(|| Rc::clone(arg)))
            }
        }
        RKind::Var(n) => Some(RNode::var(n - 1)), // n > depth + 1 guaranteed by max_free > depth
        RKind::Lam(b) => r_instantiate(b, arg, depth + 1).map(RNode::lam),
        RKind::App(f, a) => {
            let nf = r_instantiate(f, arg, depth);
            let na = r_instantiate(a, arg, depth);
            if nf.is_none() && na.is_none() {
                None
            } else {
                Some(RNode::app(
                    nf.unwrap_or_else(|| Rc::clone(f)),
                    na.unwrap_or_else(|| Rc::clone(a)),
                ))
            }
        }
        RKind::Prim(_) | RKind::Handle(_, _) => None,
    }
}

#[cfg(test)]
fn beta(body: &QTerm, arg: &QTerm) -> QTerm {
    r_beta(&RNode::from_qterm(body), &RNode::from_qterm(arg)).to_qterm()
}

#[inline]
fn r_beta(body: &Rc<RNode>, arg: &Rc<RNode>) -> Rc<RNode> {
    r_instantiate(body, arg, 0).unwrap_or_else(|| Rc::clone(body))
}

enum RStep {
    Reduced(Rc<RNode>),
    Forked(Box<(Rc<RNode>, Store, Rc<RNode>, Store)>, u32, u32),
    Normal,
    Died(Fate),
}

enum RFound {
    Rewritten(Rc<RNode>),
    Fork(Rc<RNode>, Rc<RNode>, u32, u32),
    Fail(ErrKind),
    Full(Capacity),
    None,
}

fn r_arg_view(t: &Rc<RNode>) -> ArgView {
    match &t.kind {
        RKind::Handle(q, e) => ArgView::Handle(*q, *e),
        RKind::Lam(_) | RKind::Prim(_) => ArgView::Value,
        RKind::Var(_) => ArgView::Search,
        RKind::App(f, _) => {
            let mut head = f;
            let mut args = 1usize;
            loop {
                match &head.kind {
                    RKind::App(g, _) => {
                        head = g;
                        args += 1;
                    }
                    RKind::Var(_) => return ArgView::Search,
                    RKind::Prim(p) if args < p.arity() => return ArgView::Value,
                    _ => return ArgView::Search,
                }
            }
        }
    }
}

fn r_wrap_arg(res: RFound, rebuild: impl Fn(Rc<RNode>) -> Rc<RNode>) -> RFound {
    match res {
        RFound::Rewritten(n) => RFound::Rewritten(rebuild(n)),
        RFound::Fork(x0, x1, q, e) => RFound::Fork(rebuild(x0), rebuild(x1), q, e),
        other => other,
    }
}

fn r_unary_prim(p: Prim, f: &Rc<RNode>, a: &Rc<RNode>, cx: &mut Ctx) -> RFound {
    match r_arg_view(a) {
        ArgView::Search => {
            let f2 = Rc::clone(f);
            r_wrap_arg(r_search(a, cx), move |n| RNode::app(Rc::clone(&f2), n))
        }
        ArgView::Value => RFound::Fail(ErrKind::Species),
        ArgView::Handle(q, e) => match p {
            g if g.is_gate1() => match cx.store.consume(q, e) {
                Ok(()) => match cx.store.apply_gate1(g, q) {
                    Ok(()) => {
                        cx.emit(|| gate1_effect(g, q, e));
                        RFound::Rewritten(RNode::handle(q, e + 1))
                    }
                    Err(c) => RFound::Full(c),
                },
                Err(k) => RFound::Fail(k),
            },
            Prim::Meas => match cx.store.peek(q, e) {
                Ok(()) => RFound::Fork(RNode::church_bool(true), RNode::church_bool(false), q, e),
                Err(k) => RFound::Fail(k),
            },
            _ => unreachable!("r_unary_prim on {:?}", p),
        },
    }
}

fn r_cnot_prim(
    g: &Rc<RNode>,
    a1: &Rc<RNode>,
    a2: &Rc<RNode>,
    f: &Rc<RNode>,
    cx: &mut Ctx,
) -> RFound {
    let (q1, e1) = match r_arg_view(a1) {
        ArgView::Search => {
            let (g2, a2c) = (Rc::clone(g), Rc::clone(a2));
            let res = r_search(a1, cx);
            let wrapped = r_wrap_arg(res, move |n| {
                RNode::app(RNode::app(Rc::clone(&g2), n), Rc::clone(&a2c))
            });
            return match wrapped {
                RFound::None => {
                    let f2 = Rc::clone(f);
                    r_wrap_arg(r_search(a2, cx), move |n| RNode::app(Rc::clone(&f2), n))
                }
                other => other,
            };
        }
        ArgView::Value => return RFound::Fail(ErrKind::Species),
        ArgView::Handle(q, e) => (q, e),
    };
    let (q2v, e2v) = match r_arg_view(a2) {
        ArgView::Search => {
            let f2 = Rc::clone(f);
            return r_wrap_arg(r_search(a2, cx), move |n| RNode::app(Rc::clone(&f2), n));
        }
        ArgView::Value => return RFound::Fail(ErrKind::Species),
        ArgView::Handle(q, e) => (q, e),
    };
    if let Err(k) = cx.store.peek(q1, e1) {
        return RFound::Fail(k);
    }
    if let Err(k) = cx.store.peek(q2v, e2v) {
        return RFound::Fail(k);
    }
    if q1 == q2v {
        return RFound::Fail(ErrKind::SameQubit);
    }
    cx.store.consume(q1, e1).expect("peeked");
    cx.store.consume(q2v, e2v).expect("peeked");
    cx.store.apply_cnot(q1, q2v);
    cx.emit(|| Effect::Cnot(q1, e1, q2v, e2v));
    RFound::Rewritten(RNode::lam(RNode::app(
        RNode::app(RNode::var(1), RNode::handle(q1, e1 + 1)),
        RNode::handle(q2v, e2v + 1),
    )))
}

fn r_search(t: &Rc<RNode>, cx: &mut Ctx) -> RFound {
    if t.normal.get() {
        return RFound::None;
    }
    let res = match &t.kind {
        RKind::Var(_) | RKind::Prim(_) | RKind::Handle(_, _) => RFound::None,
        RKind::Lam(b) => match r_search(b, cx) {
            RFound::Rewritten(nb) => RFound::Rewritten(RNode::lam(nb)),
            RFound::Fork(b0, b1, q, e) => RFound::Fork(RNode::lam(b0), RNode::lam(b1), q, e),
            other => other,
        },
        RKind::App(f, a) => {
            match &f.kind {
                RKind::Lam(body) => return RFound::Rewritten(r_beta(body, a)),
                RKind::Handle(_, _) => return RFound::Fail(ErrKind::HandleApplied),
                RKind::Prim(Prim::New) => {
                    return match cx.store.alloc(cx.budget.max_qubits) {
                        Ok(q) => {
                            cx.emit(|| Effect::New(q));
                            RFound::Rewritten(RNode::handle(q, 0))
                        }
                        Err(c) => RFound::Full(c),
                    };
                }
                RKind::Prim(p) if p.arity() == 1 => {
                    return r_unary_prim(*p, f, a, cx);
                }
                _ => {}
            }
            if let RKind::App(g, a1) = &f.kind {
                if let RKind::Prim(Prim::Cnot) = &g.kind {
                    return r_cnot_prim(g, a1, a, f, cx);
                }
            }
            match r_search(f, cx) {
                RFound::Rewritten(nf) => RFound::Rewritten(RNode::app(nf, Rc::clone(a))),
                RFound::Fork(f0, f1, q, e) => RFound::Fork(
                    RNode::app(f0, Rc::clone(a)),
                    RNode::app(f1, Rc::clone(a)),
                    q,
                    e,
                ),
                RFound::None => match r_search(a, cx) {
                    RFound::Rewritten(na) => RFound::Rewritten(RNode::app(Rc::clone(f), na)),
                    RFound::Fork(a0, a1, q, e) => RFound::Fork(
                        RNode::app(Rc::clone(f), a0),
                        RNode::app(Rc::clone(f), a1),
                        q,
                        e,
                    ),
                    other => other,
                },
                other => other,
            }
        }
    };
    if matches!(res, RFound::None) {
        t.normal.set(true);
    }
    res
}

fn r_step(
    t: &Rc<RNode>,
    store: &mut Store,
    trace: Option<&mut Vec<Effect>>,
    budget: &Budget,
) -> RStep {
    let mut cx = Ctx {
        store,
        budget,
        trace,
    };
    match r_search(t, &mut cx) {
        RFound::Rewritten(nt) => RStep::Reduced(nt),
        RFound::Fork(t0, t1, q, e) => {
            let mut s0 = store.clone();
            let s1 = s0.split_measure(q);
            RStep::Forked(Box::new((t0, s0, t1, s1)), q, e)
        }
        RFound::None => RStep::Normal,
        RFound::Fail(k) => RStep::Died(Fate::Err(k)),
        RFound::Full(c) => RStep::Died(Fate::Capacity(c)),
    }
}

/// The one branch-tree driver, parameterised on whether effect paths are
/// kept. Under `TRACE = false` — the lockstep and census path — every
/// trace `Vec` stays empty and unallocated, and the per-fork clone the
/// traced form pays disappears with it.
fn run_impl<const TRACE: bool>(term: QTerm, budget: &Budget) -> Vec<(Leaf, Vec<Effect>)> {
    // Shared with the fast path: a degenerate budget is where the two
    // engines' β-check placement stops agreeing, so neither accepts one.
    budget.validate().expect("degenerate budget");
    let mut leaves = Vec::new();
    type WorkItem = (Rc<RNode>, Store, Vec<Effect>, u64, u64);
    let mut work: Vec<WorkItem> = vec![(RNode::from_qterm(&term), Store::new(), Vec::new(), 0, 0)];
    let mut branches = 1usize;
    while let Some((mut t, mut store, mut trace, mut nbeta, mut ntrans)) = work.pop() {
        loop {
            if ntrans >= budget.trans || nbeta >= budget.beta {
                let mass = store.mass();
                leaves.push((
                    Leaf {
                        fate: Fate::Unknown,
                        mass,
                        steps: nbeta,
                    },
                    trace,
                ));
                break;
            }
            ntrans += 1;
            let tr = if TRACE { Some(&mut trace) } else { None };
            match r_step(&t, &mut store, tr, budget) {
                RStep::Reduced(nt) => {
                    nbeta += 1; // β and primitive contractions share the count
                    t = nt;
                }
                RStep::Forked(fork, q, e) => {
                    let (t0, s0, t1, s1) = *fork;
                    branches += 1;
                    if branches > budget.max_branches {
                        let mass = store.mass();
                        leaves.push((
                            Leaf {
                                fate: Fate::Capacity(Capacity::Branches),
                                mass,
                                steps: nbeta,
                            },
                            trace,
                        ));
                        break;
                    }
                    let mut trace1 = Vec::new();
                    if TRACE {
                        trace1.clone_from(&trace);
                        trace1.push(Effect::Meas(q, e, true));
                        trace.push(Effect::Meas(q, e, false));
                    }
                    work.push((t1, s1, trace1, nbeta, ntrans));
                    t = t0;
                    store = s0;
                }
                RStep::Normal => {
                    let mass = store.mass();
                    match mass {
                        Some(_) => leaves.push((
                            Leaf {
                                fate: Fate::Halt(store),
                                mass,
                                steps: nbeta,
                            },
                            trace,
                        )),
                        None => leaves.push((
                            Leaf {
                                fate: Fate::Capacity(Capacity::Amplitude),
                                mass: None,
                                steps: nbeta,
                            },
                            trace,
                        )),
                    }
                    break;
                }
                RStep::Died(fate) => {
                    let mass = store.mass();
                    leaves.push((
                        Leaf {
                            fate,
                            mass,
                            steps: nbeta,
                        },
                        trace,
                    ));
                    break;
                }
            }
        }
    }
    leaves
}

/// Apply a program term to its signature — the primitives, in order.
/// The canonical universe is the frozen five; alternate universes pass
/// any length and any gate set.
pub fn apply_signature(p: &Term, order: &[Prim]) -> QTerm {
    let mut t = qt_of_term(p);
    for pr in order {
        t = QTerm::App(Rc::new(t), Rc::new(QTerm::Prim(*pr)));
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blc::wire::{enc_to_string, parse_all};
    use crate::quantum::scalar::Dw;

    fn sig_default() -> [Prim; 5] {
        [Prim::New, Prim::Meas, Prim::Cnot, Prim::T, Prim::H]
    }

    fn run_str(src: &str) -> Vec<Leaf> {
        // src is a BLC bit-string program, applied to the default signature.
        let t = parse_all(src).unwrap();
        run(apply_signature(&t, &sig_default()), &Budget::default())
    }

    #[test]
    fn identity_program_is_err() {
        // (λx.x) new meas cnot t h → new meas … → #q cnot … → handle applied.
        let leaves = run_str("0010");
        assert_eq!(leaves.len(), 1);
        assert!(matches!(leaves[0].fate, Fate::Err(ErrKind::HandleApplied)));
    }

    #[test]
    fn pure_terms_agree_with_reference_core() {
        // Differential test: on prim-free closed terms the small-step
        // evaluator must reach exactly the classical reference normalizer's normal form.
        use crate::blc::enumerate::for_each_closed;
        for n in 4..=16 {
            for_each_closed(n, &mut |enc, len| {
                let src = enc_to_string(enc, len);
                let t = parse_all(&src).unwrap();
                let Ok((nf, _)) = crate::classical::reference::normalize(&t, 4096) else {
                    return; // reference ran out of fuel; skip
                };
                let leaves = run(qt_of_term(&t), &Budget::default());
                assert_eq!(leaves.len(), 1, "{src}");
                match &leaves[0].fate {
                    Fate::Halt(store) => {
                        assert_eq!(store.live_count(), 0, "{src}");
                        let got = &leaves[0];
                        assert_eq!(got.mass, Some(Dw::ONE), "{src}");
                        // Compare normal forms structurally.
                        let qnf = match run_to_nf(qt_of_term(&t)) {
                            Some(x) => x,
                            None => panic!("no NF for {src}"),
                        };
                        assert_eq!(qnf, qt_of_term(&nf), "{src}");
                    }
                    Fate::Unknown => {} // budget mismatch vs reference; fine
                    other => panic!("{src}: unexpected fate {other:?}"),
                }
            });
        }
    }

    /// The three-pass kernel `beta` replaced, kept verbatim as its oracle.
    fn beta_three_pass(body: &QTerm, arg: &QTerm) -> QTerm {
        fn shift(t: &QTerm, d: i64, cutoff: u32) -> QTerm {
            match t {
                QTerm::Var(n) => {
                    if *n >= cutoff {
                        QTerm::Var((*n as i64 + d) as u32)
                    } else {
                        QTerm::Var(*n)
                    }
                }
                QTerm::Lam(b) => QTerm::Lam(Rc::new(shift(b, d, cutoff + 1))),
                QTerm::App(f, a) => {
                    QTerm::App(Rc::new(shift(f, d, cutoff)), Rc::new(shift(a, d, cutoff)))
                }
                leaf => leaf.clone(),
            }
        }
        fn subst(t: &QTerm, j: u32, s: &QTerm) -> QTerm {
            match t {
                QTerm::Var(n) => {
                    if *n == j {
                        s.clone()
                    } else {
                        QTerm::Var(*n)
                    }
                }
                QTerm::Lam(b) => QTerm::Lam(Rc::new(subst(b, j + 1, &shift(s, 1, 1)))),
                QTerm::App(f, a) => QTerm::App(Rc::new(subst(f, j, s)), Rc::new(subst(a, j, s))),
                leaf => leaf.clone(),
            }
        }
        shift(&subst(body, 1, &shift(arg, 1, 1)), -1, 1)
    }

    /// Every (λ-body, argument) pair over the subterms — open ones
    /// included, so arguments land at every depth with free variables —
    /// of all closed terms through 18 bits, plus primitive and handle
    /// leaves: the single-pass `beta` equals the three-pass kernel.
    #[test]
    fn beta_matches_three_pass_kernel() {
        use crate::blc::enumerate::for_each_closed;
        use std::collections::BTreeSet;
        fn collect(t: &QTerm, out: &mut BTreeSet<String>, all: &mut Vec<QTerm>) {
            if out.insert(format!("{t:?}")) {
                all.push(t.clone());
            }
            match t {
                QTerm::Lam(b) => collect(b, out, all),
                QTerm::App(f, a) => {
                    collect(f, out, all);
                    collect(a, out, all);
                }
                _ => {}
            }
        }
        let (mut seen, mut subterms) = (BTreeSet::new(), Vec::new());
        for n in 4..=18 {
            for_each_closed(n, &mut |enc, len| {
                let t = qt_of_term(&parse_all(&enc_to_string(enc, len)).unwrap());
                collect(&t, &mut seen, &mut subterms);
            });
        }
        let h = Rc::new(QTerm::Prim(Prim::H));
        for extra in [
            QTerm::Prim(Prim::Cnot),
            QTerm::Handle(3, 1),
            QTerm::App(h.clone(), Rc::new(QTerm::Var(2))),
            QTerm::Lam(Rc::new(QTerm::App(h, Rc::new(QTerm::Var(3))))),
        ] {
            collect(&extra, &mut seen, &mut subterms);
        }
        let bodies: Vec<&QTerm> = subterms
            .iter()
            .filter_map(|t| match t {
                QTerm::Lam(b) => Some(&**b),
                _ => None,
            })
            .collect();
        let mut checked = 0u64;
        for b in &bodies {
            for a in &subterms {
                assert_eq!(beta(b, a), beta_three_pass(b, a), "{b:?} ← {a:?}");
                checked += 1;
            }
        }
        assert!(checked > 100_000, "{checked}");
    }

    fn run_to_nf(t: QTerm) -> Option<QTerm> {
        let budget = Budget::default();
        let mut store = Store::new();
        let mut cur = RNode::from_qterm(&t);
        for _ in 0..budget.trans {
            match r_step(&cur, &mut store, None, &budget) {
                RStep::Reduced(nt) => cur = nt,
                RStep::Normal => return Some(cur.to_qterm()),
                _ => return None,
            }
        }
        None
    }

    #[test]
    fn coin_flip_two_leaves_mass_one() {
        // λn.λm.λc.λt.λh. m (h (n m)) — prepare |+⟩, measure.
        // Signature order [new, meas, cnot, t, h]: n=5, m=4, c=3, t=2, h=1.
        // Body: 4 (1 (5 4)) — the `new` argument (m) is discarded unevaluated.
        use crate::blc::term::{app, lam, var};
        let body = app(var(4), app(var(1), app(var(5), var(4))));
        let p = lam(lam(lam(lam(lam(body)))));
        let leaves = run(apply_signature(&p, &sig_default()), &Budget::default());
        assert_eq!(leaves.len(), 2);
        let mut total = Dw::ZERO;
        for l in &leaves {
            match &l.fate {
                Fate::Halt(store) => {
                    assert_eq!(store.live_count(), 0);
                    let m = l.mass.unwrap();
                    // Each branch mass is exactly 1/2.
                    assert_eq!(
                        m,
                        Dw {
                            a: 1,
                            b: 0,
                            c: 0,
                            d: 0,
                            k: 2
                        }
                    );
                    total = total.add(m).unwrap();
                }
                other => panic!("unexpected fate {other:?}"),
            }
        }
        assert_eq!(total.reduce(), Dw::ONE);
    }

    #[test]
    fn bell_state_exact() {
        // λn.λm.λc.λt.λh. c (h (n n)) (n n) — Bell pair, unmeasured, via the
        // cnot Church pair left in the normal form.
        use crate::blc::term::{app, lam, var};
        let body = app(
            app(var(3), app(var(1), app(var(5), var(5)))),
            app(var(5), var(5)),
        );
        let p = lam(lam(lam(lam(lam(body)))));
        let leaves = run(apply_signature(&p, &sig_default()), &Budget::default());
        assert_eq!(leaves.len(), 1);
        match &leaves[0].fate {
            Fate::Halt(store) => {
                assert_eq!(store.live_count(), 2);
                // (|00⟩ + |11⟩)/√2, allocation order: q0 is LSB.
                let h = Dw {
                    a: 1,
                    b: 0,
                    c: 0,
                    d: 0,
                    k: 1,
                };
                let amps = store.amps();
                assert_eq!(amps[0].reduce(), h);
                assert_eq!(amps[1], Dw::ZERO);
                assert_eq!(amps[2], Dw::ZERO);
                assert_eq!(amps[3].reduce(), h);
                assert_eq!(leaves[0].mass, Some(Dw::ONE));
            }
            other => panic!("unexpected fate {other:?}"),
        }
    }

    fn qapp(f: QTerm, a: QTerm) -> QTerm {
        QTerm::App(Rc::new(f), Rc::new(a))
    }

    fn fresh_qubit() -> QTerm {
        // new h — allocates, discarding the (unevaluated) h argument.
        qapp(QTerm::Prim(Prim::New), QTerm::Prim(Prim::H))
    }

    /// cnot on two fresh qubits, yielding the Church pair of handles.
    fn cnot_pair() -> QTerm {
        qapp(qapp(QTerm::Prim(Prim::Cnot), fresh_qubit()), fresh_qubit())
    }

    #[test]
    fn cbn_duplicates_recipes_not_states() {
        // (λx. cnot x (t x)) (new h): call-by-name substitutes the
        // *unevaluated* preparation, so `new` runs twice and the cnot gets
        // two independent qubits — recipe duplication is legal, per spec.
        let body = qapp(
            qapp(QTerm::Prim(Prim::Cnot), QTerm::Var(1)),
            qapp(QTerm::Prim(Prim::T), QTerm::Var(1)),
        );
        let t = qapp(QTerm::Lam(Rc::new(body)), fresh_qubit());
        let leaves = run(t, &Budget::default());
        assert_eq!(leaves.len(), 1);
        match &leaves[0].fate {
            Fate::Halt(store) => assert_eq!(store.live_count(), 2),
            other => panic!("unexpected fate {other:?}"),
        }
    }

    #[test]
    fn stale_epoch_is_err() {
        // Handle VALUES only ever get shared via the cnot Church pair.
        // pair (λa.λb. cnot a (t a)): `a` is a handle value used twice —
        // t bumps its epoch, then cnot's atomic consumption sees the stale
        // one. Duplication of state, caught by the store.
        let sel = QTerm::Lam(Rc::new(QTerm::Lam(Rc::new(qapp(
            qapp(QTerm::Prim(Prim::Cnot), QTerm::Var(2)),
            qapp(QTerm::Prim(Prim::T), QTerm::Var(2)),
        )))));
        let t = qapp(cnot_pair(), sel);
        let leaves = run(t, &Budget::default());
        assert_eq!(leaves.len(), 1);
        assert!(matches!(leaves[0].fate, Fate::Err(ErrKind::StaleEpoch)));
    }

    #[test]
    fn cnot_same_qubit_is_err() {
        // pair (λa.λb. cnot a a): the same handle value in both positions.
        let sel = QTerm::Lam(Rc::new(QTerm::Lam(Rc::new(qapp(
            qapp(QTerm::Prim(Prim::Cnot), QTerm::Var(2)),
            QTerm::Var(2),
        )))));
        let t = qapp(cnot_pair(), sel);
        let leaves = run(t, &Budget::default());
        assert_eq!(leaves.len(), 1);
        assert!(matches!(leaves[0].fate, Fate::Err(ErrKind::SameQubit)));
    }

    #[test]
    fn species_err_before_effect() {
        // h (λx. new x): argument is a Lam value — Err fires, nothing allocates.
        let t = QTerm::App(
            Rc::new(QTerm::Prim(Prim::H)),
            Rc::new(QTerm::Lam(Rc::new(QTerm::App(
                Rc::new(QTerm::Prim(Prim::New)),
                Rc::new(QTerm::Var(1)),
            )))),
        );
        let leaves = run(t, &Budget::default());
        assert_eq!(leaves.len(), 1);
        assert!(matches!(leaves[0].fate, Fate::Err(ErrKind::Species)));
        match &leaves[0].fate {
            Fate::Err(_) => assert_eq!(leaves[0].mass, Some(Dw::ONE)),
            _ => unreachable!(),
        }
    }

    #[test]
    fn ht_measure_weights_are_exact() {
        // T on |+⟩ then H then measure: P(0) = (2+√2)/4, P(1) = (2−√2)/4.
        // Program: meas (h (t (h (new _)))).
        let mk = |inner: QTerm, p: Prim| QTerm::App(Rc::new(QTerm::Prim(p)), Rc::new(inner));
        let q = mk(QTerm::Prim(Prim::H), Prim::New);
        let t = mk(mk(mk(mk(q, Prim::H), Prim::T), Prim::H), Prim::Meas);
        let leaves = run(t, &Budget::default());
        assert_eq!(leaves.len(), 2);
        let m0 = leaves.iter().find(|l| matches!(&l.fate, Fate::Halt(_)));
        assert!(m0.is_some());
        let total = leaves
            .iter()
            .fold(Dw::ZERO, |acc, l| acc.add(l.mass.unwrap()).unwrap());
        assert_eq!(total.reduce(), Dw::ONE);
        // Exact weights: (2 ± √2)/4 — never dyadic, exactly representable.
        let p0 = Dw {
            a: 2,
            b: 1,
            c: 0,
            d: -1,
            k: 4,
        };
        let p1 = Dw {
            a: 2,
            b: -1,
            c: 0,
            d: 1,
            k: 4,
        };
        let masses: Vec<Dw> = leaves.iter().map(|l| l.mass.unwrap().reduce()).collect();
        assert!(masses.contains(&p0.reduce()) && masses.contains(&p1.reduce()));
    }
}
