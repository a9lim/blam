//! oddmin reference side, stage 1a — trusted `oddmin_ref`.
//!
//! PROTOTYPE (`docs/quantum/oddmin.md` §§3–4). This module is the
//! trusted reference side: the interaction-NFA schema, the
//! structural canonicalizer with its laws, the interned mask
//! automaton, the external accept product, and the three reference
//! transfers `var_ref`/`lam_ref`/`app_ref` with the NF driver.
//! Deliberately naive — correctness over speed; nothing here may ever
//! trust search-side output.
//!
//! A summary is a finite colored interaction NFA (SPEC-ODDMIN §3):
//! nodes are anonymous control states, edges carry projected
//! distinguished-lineage effect letters or interface letters, and
//! PORTS (eval entry + apply/spine subgraph entries referenced by
//! head colors) are the roots canonicalization must preserve —
//! higher-order values live in the port structure, not in the trace
//! language.
//!
//! Interface protocol: `Call {target, arg}` demands a value
//! (`arg: None` forces an ambient thunk; `arg: Some(q)` applies the
//! target value to own-thunk port q — needed because only lam heads
//! with OWN ports can be dissolved at splice time; received lambdas
//! defer). `RetIn {pat, bind, rel}` observes the answer and binds it
//! alpha-stably; `RetOut {head, rel}` returns a value. Both
//! directions carry the full `CapRel` (the γ ruling): identity and H
//! both return a current handle but differ in `action`, which is
//! what invalidates caller aliases. `Kill` is the ABSENCE of a
//! continuation, not a letter.
//!
//! Acceptance is NEVER stored in a summary: the product with the
//! mask automaton (trusted `odd::step_h/step_t/step_meas` kernels)
//! computes it. `materialized_accept_any_root` is a DIAGNOSTIC —
//! effect-edge reachability from the entry and every port over the
//! effects a summary already carries. Under the collapsed ★ fan an
//! open summary does not materialize the effects an ambient
//! interaction could produce, so it is not an any-context upper
//! bound. Closed-program acceptance is `closed_accepts` — signature
//! application then NF descent, with the product run from the single
//! composed root (§4's EvalHead / Apply / NF-descent protocol).
//!
//! # Do not simplify
//!
//! Ten shapes here look redundant and are not. Each was measured or
//! adjudicated; the reason is repeated at its site.
//!
//! 1. **`Label::Eps` is a real edge.** ε-elimination by edge copying
//!    blows flattened summaries up quadratically (measured).
//! 2. **`Mode::Closed` is ONE specialization universe.** Staging the
//!    five signature applications multiplies the observation fan at
//!    every stage boundary — measured past 3M states on witness45.
//! 3. **`ret_in_branches` emits only `HeadPat::Any`.** An eagerly
//!    enumerated letter fan costs fan^depth on open app chains, and
//!    the information it splits on is consumed only at USE sites,
//!    which case-split anyway.
//! 4. **`Spec` keys carry the continuation.** Sharing a configuration
//!    across call sites bridges unrelated flows through common nodes
//!    — measured as false accepts on the precision gates.
//! 5. **`side_refs` is a MUST-BOUND forward dataflow.** The older
//!    "referenced minus bound-anywhere" rule was unsound; the meet may
//!    only RETAIN extra captures, never drop a required one.
//! 6. **`deliver_bools` keeps both selector branches.** Merging the
//!    measurement outcomes into one colorless head loses the
//!    selection the rest of the program branches on.
//! 7. **`quotient`'s initial partition is the root-role bitset.**
//!    Ports are semantic (the λx.x vs λx.HD;x defect class); bisimilar
//!    graphs with different port roles must stay distinct.
//! 8. **An `Abort` is ⊤, never rejection.** No lower-bound claim may
//!    read a growth-gate abort as non-acceptance.
//! 9. **`odd`'s canonical-universe fence is a typed `Malformed`.** An
//!    effect outside S/X/Z has no mask algebra here; it is reported,
//!    never approximated.
//! 10. **Environments are persistent interned snapshots** (im-rc-style
//!     history semantics): `stale_env` mints a NEW env on the path and
//!     deliberately does not rewrite snapshots already captured into
//!     materialized ports — declared looseness that only adds traces.

use super::odd::{step_h, step_meas, step_t};
use crate::classical::escalation::mix;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::OnceLock;

#[derive(Default)]
struct FastH(u64);
impl Hasher for FastH {
    #[inline]
    fn finish(&self) -> u64 {
        mix(self.0)
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(7) ^ u64::from(b);
        }
    }
    #[inline]
    fn write_u8(&mut self, n: u8) {
        self.0 = self.0.rotate_left(7) ^ u64::from(n);
    }
    #[inline]
    fn write_u16(&mut self, n: u16) {
        self.0 = self.0.rotate_left(9) ^ u64::from(n);
    }
    #[inline]
    fn write_u32(&mut self, n: u32) {
        self.0 = self.0.rotate_left(13) ^ u64::from(n);
    }
    #[inline]
    fn write_u64(&mut self, n: u64) {
        self.0 = self.0.rotate_left(13) ^ n;
    }
    #[inline]
    fn write_usize(&mut self, n: usize) {
        self.0 = self.0.rotate_left(13) ^ (n as u64);
    }
}
type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastH>>;
type FastSet<T> = HashSet<T, BuildHasherDefault<FastH>>;

pub type NodeId = u32;
/// Index into a summary's port table.
pub type PortId = u8;
/// Alpha-stable binder slot for received values. NOT renumbered by
/// `canon` (they are semantic identities within the summary; alpha
/// normalization is docket work); distinct copies of one original
/// binder may end distinct (overstates growth, never soundness).
pub type BindId = u16;

/// Capability half of the interface protocol (SPEC-ODDMIN §4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Cap {
    None,
    Cur,
}

/// Net effect of a seam on the distinguished lineage, relative to
/// the entry generation (the β ruling). One or many advances
/// invalidate alike; composite histories collapse to the net letter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CapAction {
    Keep,
    Create,
    Advance,
    Retire,
}

/// The complete capability relation carried by both interface
/// directions (the γ ruling).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CapRel {
    pub cap_in: Cap,
    pub action: CapAction,
    pub cap_out: Cap,
}

impl CapRel {
    pub const PURE: CapRel = CapRel {
        cap_in: Cap::None,
        action: CapAction::Keep,
        cap_out: Cap::None,
    };
}

/// Call ownership: `lam_ref` does ALL
/// binder rebasing (Free(1) → Formal(p), Free(i+1) → Free(i));
/// `app_ref` substitutes only Formal(p) and never shifts ambient
/// indices. `Received` targets a value bound by a `RetIn`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CallTarget {
    Free(u8),
    Formal(PortId),
    Received(BindId),
}

/// Distinguished-lineage role of a handle value. Staleness is
/// carried by the cap at seams, not by the head.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    DCur,
    Other,
}

/// The five frozen-signature primitives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Which {
    H,
    T,
    Meas,
    New,
    Cnot,
}

/// The strict unary primitives — the only species that reach the
/// H/T/Meas row. Naming them separately is what lets `Cont::PrimArg`
/// and the two rows below be total (the row used to carry `Which`
/// and end in `unreachable!()` arms for `New`/`Cnot`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum UnaryPrim {
    H,
    T,
    Meas,
}

/// Head colors: what a value IS. `Prim`'s `held` is the cnot
/// partial's first argument, kept unevaluated (call-by-name — qeval
/// forces both cnot arguments left-to-right only at completion).
/// `Neutral` is rigid-rooted; `spine: None` is a bare rigid formal,
/// `Some(p)` a spine subgraph normalized left-to-right at NF time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Head {
    Lam {
        apply: PortId,
    },
    Prim {
        which: Which,
        held: Option<PortId>,
    },
    Handle {
        role: Role,
    },
    Neutral {
        spine: Option<PortId>,
    },
    /// A value received through a ★ observation: behaves as whatever
    /// the binding resolves to; use sites case-split.
    Opaque {
        bind: BindId,
    },
    /// A pure-component value widened at the environment-depth cap:
    /// provably effect-free and lambda-shaped.
    /// Applying it yields it; primitives species-kill it.
    PureWiden,
}

/// Observable pattern of a received value (RetIn side). Patterns own
/// no ports; the received value's behavior is reached through the
/// binding.
///
/// The reference transfers emit ONLY `Any` (the ★ observation): an
/// eagerly enumerated letter fan multiplies per application depth
/// (measured fan^depth on open app chains), while the information it
/// split on is only consumed at USE sites — where the value dispatch
/// case-splits anyway. Specific patterns remain in the schema for
/// checker-side matching and future precision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HeadPat {
    Any,
    Lam,
    Prim { which: Which, partial: bool },
    Handle { role: Role },
    Neutral,
}

/// Edge labels: projected distinguished-lineage effects plus the
/// interface letters. Non-D effects are erased (no τ letter).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Label {
    NewD,
    HD,
    TD,
    MeasD,
    /// Any cnot firing: the stage-1a out-of-scope sink letter.
    OutOfScope,
    /// Internal sequencing (composition seams already consumed):
    /// epsilon for every consumer — the product, splice exploration,
    /// and reference analysis all pass through. Kept as a real edge
    /// because ε-elimination by edge copying blows up flattened
    /// summaries quadratically (measured).
    Eps,
    Call {
        target: CallTarget,
        arg: Option<PortId>,
    },
    RetIn {
        pat: HeadPat,
        bind: BindId,
        rel: CapRel,
    },
    RetOut {
        head: Head,
        rel: CapRel,
    },
}

/// A colored interaction NFA. `entry` is the evaluation root;
/// `ports` are the named subgraph roots (apply/spine targets).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Summary {
    pub node_count: u32,
    pub edges: Vec<(NodeId, Label, NodeId)>,
    pub entry: NodeId,
    pub ports: Vec<NodeId>,
}

impl Summary {
    /// Roots in canonical order: entry first, then ports by index.
    fn roots(&self) -> Vec<NodeId> {
        let mut r = Vec::with_capacity(1 + self.ports.len());
        r.push(self.entry);
        r.extend(&self.ports);
        r
    }

    /// Restrict to nodes reachable from the roots (edge-forward), using dense
    /// CSR adjacency and a dense remap array instead of B-trees.
    fn reachable(&self) -> Summary {
        let n = self.node_count as usize;
        let mut deg = vec![0usize; n + 1];
        for &(a, _, _) in &self.edges {
            deg[a as usize + 1] += 1;
        }
        for i in 1..=n {
            deg[i] += deg[i - 1];
        }
        let mut cur = deg[..n].to_vec();
        let mut adj = vec![0u32; self.edges.len()];
        for &(a, _, b) in &self.edges {
            let pos = cur[a as usize];
            adj[pos] = b;
            cur[a as usize] = pos + 1;
        }
        let mut seen = vec![false; n];
        let mut queue: Vec<NodeId> = Vec::with_capacity(n);
        let push_root = |r: NodeId, seen: &mut [bool], queue: &mut Vec<NodeId>| {
            if !seen[r as usize] {
                seen[r as usize] = true;
                queue.push(r);
            }
        };
        push_root(self.entry, &mut seen, &mut queue);
        for &p in &self.ports {
            push_root(p, &mut seen, &mut queue);
        }
        let mut head = 0usize;
        while head < queue.len() {
            let u = queue[head] as usize;
            head += 1;
            for &b in &adj[deg[u]..deg[u + 1]] {
                if !seen[b as usize] {
                    seen[b as usize] = true;
                    queue.push(b);
                }
            }
        }
        // Assign new IDs in ascending old-node order (matching BTreeSet order).
        let mut remap = vec![u32::MAX; n];
        let mut next = 0u32;
        for (old, &s) in seen.iter().enumerate() {
            if s {
                remap[old] = next;
                next += 1;
            }
        }
        let mut edges = Vec::with_capacity(self.edges.len());
        for &(a, l, b) in &self.edges {
            let ra = remap[a as usize];
            let rb = remap[b as usize];
            if ra != u32::MAX && rb != u32::MAX {
                edges.push((ra, l, rb));
            }
        }
        Summary {
            node_count: next,
            edges,
            entry: remap[self.entry as usize],
            ports: self.ports.iter().map(|&p| remap[p as usize]).collect(),
        }
    }

    /// Bisimulation quotient by partition refinement. Uses flat CSR outgoing
    /// adjacency and a single reused signature buffer per iteration (zero
    /// per-node heap allocations).
    fn quotient(&self) -> Summary {
        let g = self.reachable();
        let n = g.node_count as usize;
        assert!(g.ports.len() <= MAX_PORTS, "port table exceeds role bitset");
        let mut color: Vec<u64> = vec![0; n];
        color[g.entry as usize] |= 1u64;
        for (idx, &p) in g.ports.iter().enumerate() {
            color[p as usize] |= 1u64 << (idx + 1);
        }
        let mut uniq_colors: Vec<u64> = color.clone();
        uniq_colors.sort_unstable();
        uniq_colors.dedup();
        let mut class: Vec<u32> = color
            .iter()
            .map(|c| uniq_colors.binary_search(c).unwrap() as u32)
            .collect();

        // CSR outgoing edges of `g` by source node.
        let mut off = vec![0usize; n + 1];
        for &(a, _, _) in &g.edges {
            off[a as usize + 1] += 1;
        }
        for i in 1..=n {
            off[i] += off[i - 1];
        }
        let mut cur = off[..n].to_vec();
        let mut out_edges: Vec<(Label, NodeId)> = vec![(Label::Eps, 0); g.edges.len()];
        for &(a, l, b) in &g.edges {
            let pos = cur[a as usize];
            out_edges[pos] = (l, b);
            cur[a as usize] = pos + 1;
        }

        let mut sig_buf: Vec<(Label, u32)> = Vec::with_capacity(g.edges.len());
        let mut spans: Vec<(usize, usize)> = vec![(0, 0); n];
        let mut new_class: Vec<u32> = vec![0; n];
        loop {
            sig_buf.clear();
            for u in 0..n {
                let start = sig_buf.len();
                for &(l, b) in &out_edges[off[u]..off[u + 1]] {
                    sig_buf.push((l, class[b as usize]));
                }
                let slice = &mut sig_buf[start..];
                slice.sort_unstable();
                // Dedup in place at tail of sig_buf.
                let mut write = start;
                for read in start..sig_buf.len() {
                    if write == start || sig_buf[read] != sig_buf[write - 1] {
                        sig_buf[write] = sig_buf[read];
                        write += 1;
                    }
                }
                sig_buf.truncate(write);
                spans[u] = (start, write);
            }
            type SigKey<'a> = (u32, &'a [(Label, u32)]);
            let mut renum: FastMap<SigKey<'_>, u32> =
                FastMap::with_capacity_and_hasher(n, Default::default());
            let mut changed = false;
            for u in 0..n {
                let (s, e) = spans[u];
                let key = (class[u], &sig_buf[s..e]);
                let next = renum.len() as u32;
                let id = *renum.entry(key).or_insert(next);
                new_class[u] = id;
                if id != class[u] {
                    changed = true;
                }
            }
            if !changed {
                break;
            }
            std::mem::swap(&mut class, &mut new_class);
        }
        let class_count = class.iter().copied().max().map_or(0, |m| m + 1);
        let mut edges: Vec<(NodeId, Label, NodeId)> = g
            .edges
            .iter()
            .map(|&(a, l, b)| (class[a as usize], l, class[b as usize]))
            .collect();
        edges.sort_unstable();
        edges.dedup();
        Summary {
            node_count: class_count,
            edges,
            entry: class[g.entry as usize],
            ports: g.ports.iter().map(|&p| class[p as usize]).collect(),
        }
    }

    /// Canonical form: quotient, then deterministic BFS relabeling
    /// from the roots with edges visited in sorted label order, then
    /// sorted edge list.
    pub fn canon(&self) -> Summary {
        let g = self.quotient();
        let n = g.node_count as usize;
        // `g.edges` is already sorted & deduplicated by `(a, l, b)`, so each
        // source node's slice is contiguous and already in sorted `(l, b)` order.
        let mut off = vec![0usize; n + 1];
        for &(a, _, _) in &g.edges {
            off[a as usize + 1] += 1;
        }
        for i in 1..=n {
            off[i] += off[i - 1];
        }
        let mut order: Vec<NodeId> = vec![u32::MAX; n];
        let mut queue: Vec<NodeId> = Vec::with_capacity(n + g.ports.len() + 1);
        queue.push(g.entry);
        queue.extend(&g.ports);
        let mut next = 0u32;
        let mut head = 0usize;
        while head < queue.len() {
            let u = queue[head] as usize;
            head += 1;
            if order[u] != u32::MAX {
                continue;
            }
            order[u] = next;
            next += 1;
            for &(_, _, b) in &g.edges[off[u]..off[u + 1]] {
                if order[b as usize] == u32::MAX {
                    queue.push(b);
                }
            }
        }
        let mut edges: Vec<(NodeId, Label, NodeId)> = g
            .edges
            .iter()
            .map(|&(a, l, b)| (order[a as usize], l, order[b as usize]))
            .collect();
        edges.sort_unstable();
        edges.dedup();
        Summary {
            node_count: g.node_count,
            edges,
            entry: order[g.entry as usize],
            ports: g.ports.iter().map(|&p| order[p as usize]).collect(),
        }
    }
}

/// The interned mask automaton: all masks reachable from FRESH under
/// the trusted kernels. Computed once; the accept product consults
/// only this and `step_meas`.
#[derive(Debug)]
pub struct MaskAutomaton {
    /// Reachable masks in first-visit order; index 0 is FRESH.
    pub masks: Vec<u8>,
    /// h-successor and t-successor by mask index.
    pub h: Vec<u8>,
    pub t: Vec<u8>,
}

impl MaskAutomaton {
    pub fn build() -> MaskAutomaton {
        const FRESH: u8 = 1 << 4; // ZE, as in `odd`
        let mut masks = vec![FRESH];
        let mut index: BTreeMap<u8, u8> = BTreeMap::new();
        index.insert(FRESH, 0);
        let (mut h, mut t) = (Vec::new(), Vec::new());
        let mut i = 0;
        while i < masks.len() {
            for (succ, out) in [(step_h(masks[i]), &mut h), (step_t(masks[i]), &mut t)] {
                let next = masks.len() as u8;
                let id = *index.entry(succ).or_insert_with(|| {
                    masks.push(succ);
                    next
                });
                debug_assert!(out.len() == i);
                out.push(id);
            }
            i += 1;
        }
        MaskAutomaton { masks, h, t }
    }
}

/// The process-wide interned automaton. It is a pure function of the
/// trusted kernels, so building one per closed query was pure waste.
pub fn mask_automaton() -> &'static MaskAutomaton {
    static MA: OnceLock<MaskAutomaton> = OnceLock::new();
    MA.get_or_init(MaskAutomaton::build)
}

/// Distinguished-lineage component of the accept product.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum DState {
    Absent,
    Live(u8),
    Retired,
}

/// Outcome of one product step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DStep {
    Go(DState),
    /// No successor: an unrealizable lineage guess or `OutOfScope`.
    Dead,
    /// A `MeasD` on odd-readable Z support — the accepting event.
    Accept,
}

/// THE mask-product transition — the soundness core of this lane, so
/// it exists exactly once and both walkers (`accept_product` over a
/// flattened summary, `accepts_closed` over the internal graph) call
/// it. `lab: None` is epsilon: `Label::Eps` and every interface
/// letter, whose semantic content acts at transfer time, not accept
/// time. `NewD` guesses the distinguished allocation (at most one),
/// `HD`/`TD` step the mask, `MeasD` accepts iff `step_meas` fires and
/// otherwise retires, `OutOfScope` is the stage-1a dead end.
fn d_step(ma: &MaskAutomaton, lab: Option<Label>, d: DState) -> DStep {
    match (lab, d) {
        (None, d) => DStep::Go(d),
        (Some(Label::NewD), DState::Absent) => DStep::Go(DState::Live(0)),
        (Some(Label::HD), DState::Live(m)) => DStep::Go(DState::Live(ma.h[m as usize])),
        (Some(Label::TD), DState::Live(m)) => DStep::Go(DState::Live(ma.t[m as usize])),
        (Some(Label::MeasD), DState::Live(m)) => {
            if step_meas(ma.masks[m as usize]) {
                DStep::Accept
            } else {
                DStep::Go(DState::Retired)
            }
        }
        // `OutOfScope`, plus absent-lineage effects: those belong to
        // non-D qubits in richer contexts, so within one summary they
        // are unrealizable guesses — drop them.
        (Some(_), _) => DStep::Dead,
    }
}

/// Product view of an edge label: interface letters and `Eps` are
/// silent, effect letters step the lineage.
fn product_letter(l: Label) -> Option<Label> {
    match l {
        Label::Eps | Label::Call { .. } | Label::RetIn { .. } | Label::RetOut { .. } => None,
        e => Some(e),
    }
}

#[inline(always)]
fn dstate_bit(d: DState) -> u32 {
    match d {
        DState::Absent => 1u32 << 0,
        DState::Live(m) => 1u32 << (1 + m as u32),
        DState::Retired => 1u32 << 31,
    }
}

/// Core of the accept product: reachability over (node, D-state)
/// from the given roots, stepping with `d_step`, using dense CSR adjacency
/// and a 32-bit state bitmask per node.
fn accept_product(s: &Summary, ma: &MaskAutomaton, roots: &[NodeId]) -> bool {
    debug_assert!(ma.masks.len() <= 30);
    let n = s.node_count as usize;
    let mut off = vec![0usize; n + 1];
    for &(a, _, _) in &s.edges {
        off[a as usize + 1] += 1;
    }
    for i in 1..=n {
        off[i] += off[i - 1];
    }
    let mut cur = off[..n].to_vec();
    let mut adj: Vec<(Option<Label>, NodeId)> = vec![(None, 0); s.edges.len()];
    for &(a, l, b) in &s.edges {
        let pos = cur[a as usize];
        adj[pos] = (product_letter(l), b);
        cur[a as usize] = pos + 1;
    }
    let mut seen: Vec<u32> = vec![0; n];
    let mut queue: Vec<(NodeId, DState)> = Vec::with_capacity(roots.len() * 2);
    for &r in roots {
        let bit = dstate_bit(DState::Absent);
        if seen[r as usize] & bit == 0 {
            seen[r as usize] |= bit;
            queue.push((r, DState::Absent));
        }
    }
    let mut head = 0usize;
    while head < queue.len() {
        let (u, d) = queue[head];
        head += 1;
        for &(l, b) in &adj[off[u as usize]..off[u as usize + 1]] {
            match d_step(ma, l, d) {
                DStep::Accept => return true,
                DStep::Go(d2) => {
                    let bit = dstate_bit(d2);
                    if seen[b as usize] & bit == 0 {
                        seen[b as usize] |= bit;
                        queue.push((b, d2));
                    }
                }
                DStep::Dead => {}
            }
        }
    }
    false
}

/// May a MATERIALIZED effect path of `s` (entry or any port) reach a
/// Galois-odd accepting measurement?
///
/// SCOPE (revised under the ★ observation fan): open summaries no
/// longer eagerly materialize the effects an ambient interaction
/// COULD produce — those appear at resolution time — so this query
/// is effect-edge reachability, NOT an any-context upper bound. A true
/// any-context formulation would need an opaque-ambient instantiation run;
/// the closed theorem
/// path (`closed_accepts`) does not depend on it.
pub fn materialized_accept_any_root(s: &Summary, ma: &MaskAutomaton) -> bool {
    accept_product(s, ma, &s.roots())
}

// ---------------------------------------------------------------------------
// Reference transfers (SPEC-ODDMIN §4).
// ---------------------------------------------------------------------------

/// The observation branches for a forced ambient thunk: a single ★
/// letter (see `HeadPat::Any`). The rel is a placeholder — ambient
/// seams do not stale aliases (sound looseness: unstaled aliases
/// only ADD paths), and real seams stale with the real net at
/// delivery time.
fn ret_in_branches() -> Vec<(HeadPat, CapRel)> {
    vec![(HeadPat::Any, CapRel::PURE)]
}

/// The head a variable returns after receiving a value matching
/// `pat` bound to `b`: the variable IS the received value.
///
/// The fan is collapsed (frozen shape 3), so `ret_in_branches` hands
/// this ★ and nothing else. Re-enabling specific patterns means
/// restoring the per-species mapping here — it must trip loudly
/// rather than quietly return a wrong head.
fn received_head(pat: HeadPat, b: BindId) -> Head {
    match pat {
        HeadPat::Any => Head::Opaque { bind: b },
        _ => unreachable!("collapsed observation fan emits only HeadPat::Any"),
    }
}

/// `var_ref(i)`: force `Free(i)`, then behave as the received value
/// per its RetIn branches. Weight i+1. Depth is the caller's
/// obligation (i ≤ depth); the summary itself only names the index.
pub fn var_ref(i: u8) -> Summary {
    let mut edges = Vec::new();
    // entry --Call{Free(i)}--> 1, then one RetIn branch per letter,
    // each returning the received value.
    edges.push((
        0,
        Label::Call {
            target: CallTarget::Free(i),
            arg: None,
        },
        1,
    ));
    let mut next = 2u32;
    for (bind, (pat, rel)) in ret_in_branches().into_iter().enumerate() {
        let bind = bind as BindId;
        let mid = next;
        let done = next + 1;
        next += 2;
        edges.push((1, Label::RetIn { pat, bind, rel }, mid));
        edges.push((
            mid,
            Label::RetOut {
                head: received_head(pat, bind),
                rel,
            },
            done,
        ));
    }
    Summary {
        node_count: next,
        edges,
        entry: 0,
        ports: vec![],
    }
    .canon()
}

/// `lam_ref(body)`: rebase binders (Free(1) → Formal(p), Free(i+1) →
/// Free(i); Formal/Received untouched),
/// then return `Lam {apply: Own(p)}` where port p is the body's
/// entry. Weight +2.
pub fn lam_ref(body: &Summary) -> Summary {
    let p = body.ports.len() as PortId;
    let shift = |n: NodeId| n + 1; // make room for a fresh entry node 0
    let mut edges: Vec<(NodeId, Label, NodeId)> = body
        .edges
        .iter()
        .map(|&(a, l, b)| {
            let l = match l {
                Label::Call {
                    target: CallTarget::Free(1),
                    arg,
                } => Label::Call {
                    target: CallTarget::Formal(p),
                    arg,
                },
                Label::Call {
                    target: CallTarget::Free(i),
                    arg,
                } => Label::Call {
                    target: CallTarget::Free(i - 1),
                    arg,
                },
                other => other,
            };
            (shift(a), l, shift(b))
        })
        .collect();
    // The lambda value itself: pure return of the new head.
    let done = body.node_count + 1;
    edges.push((
        0,
        Label::RetOut {
            head: Head::Lam { apply: p },
            rel: CapRel::PURE,
        },
        done,
    ));
    let mut ports: Vec<NodeId> = body.ports.iter().map(|&q| shift(q)).collect();
    ports.push(shift(body.entry));
    Summary {
        node_count: body.node_count + 2,
        edges,
        entry: 0,
        ports,
    }
    .canon()
}

/// Axiom summary for a bare primitive value (the signature
/// arguments): a pure return of the prim head.
pub fn prim_summary(which: Which) -> Summary {
    Summary {
        node_count: 2,
        edges: vec![(
            0,
            Label::RetOut {
                head: Head::Prim { which, held: None },
                rel: CapRel::PURE,
            },
            1,
        )],
        entry: 0,
        ports: vec![],
    }
}

/// Axiom summary for a rigid formal (NF descent): a pure bare
/// neutral.
pub fn rigid_summary() -> Summary {
    Summary {
        node_count: 2,
        edges: vec![(
            0,
            Label::RetOut {
                head: Head::Neutral { spine: None },
                rel: CapRel::PURE,
            },
            1,
        )],
        entry: 0,
        ports: vec![],
    }
}

// ---------------------------------------------------------------------------
// app_ref: the splice (SPEC-ODDMIN §4).
//
// The composition is a memoized reachability closure over SPECIALIZED
// STATES (subgraph port × source node × environment × frame-relative
// net action), with a global pending/returns relation implementing
// call-stack erasure PER CALLEE: returns of one entered (port, env)
// configuration reach every continuation registered for that same
// configuration — the declared wrong-return looseness — and nothing
// else. Environments, values, ports, and continuations are interned
// (hash-consed by id order, hence acyclic); revisiting a cycle hits
// the memo instead of minting fresh state. A Handle head carries its role
// and the value cap — {DCur, Cur} is a live distinguished handle,
// {DCur, None} is stale (forcing it kills the path), {Other, _} is
// legitimate non-D. Own HD/TD/MeasD edges and Advance/Retire seams
// stale every live captured alias on that path; captured-env
// snapshots inside already-materialized ports are NOT rewritten —
// declared prototype looseness (adds traces only).
// ---------------------------------------------------------------------------

/// Composition abort: a growth gate fired inside one splice, or an
/// invariant the splice could not honor. Either way the DP driver
/// treats an aborted cell as ⊤ and reports it (frozen shape 8);
/// nothing downstream may interpret an abort as a verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Abort {
    StateCap,
    PortCap,
    /// Closed-mode invariant breach: a live closed path met an
    /// unresolved ambient observation.
    UnresolvedAmbient,
    /// Flatten-time invariant breach: an exposed port had no rooted
    /// interface state. Reported as ⊤ rather than rooted at node 0.
    UnrootedPort,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Side {
    F,
    A,
    /// Library axioms: 0 = K (λλ.2), 1 = KI (λλ.1), 2 = rigid.
    Lib(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Root {
    Entry,
    Port(PortId),
}

type CPortId = u32;
type EnvId = u32;
type ValId = u32;
type SpecId = u32;
type ContId = u32;

/// Composed-space port: a side subgraph with its captured
/// environment, an ambient-received behavior, or an extended neutral
/// spine (structure only — spine arguments are normalized eagerly at
/// extension time, mirroring qeval, and never re-walked).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum CPort {
    Sub { side: Side, root: Root, env: EnvId },
    Spine(Option<CPortId>, CPortId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum CHead {
    Lam {
        apply: CPortId,
    },
    Prim {
        which: Which,
        held: Option<CPortId>,
    },
    Handle {
        role: Role,
    },
    Neutral {
        spine: Option<CPortId>,
    },
    /// Ambient-received via ★: use sites case-split over the
    /// possible concrete heads.
    Opaque(BindId),
    /// Pure-component widening (see `Head::PureWiden`).
    PureWiden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Val {
    head: CHead,
    cap: Cap,
}

/// Frame-relative net action bits (monotone; frames start empty).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
struct Net {
    created: bool,
    advanced: bool,
    retired: bool,
}

impl Net {
    fn join(self, o: Net) -> Net {
        Net {
            created: self.created || o.created,
            advanced: self.advanced || o.advanced,
            retired: self.retired || o.retired,
        }
    }
    /// Net letter, per the β-ruling collapse: retirement dominates,
    /// then internal creation, then entry-generation advance.
    fn letter(self) -> CapAction {
        if self.retired {
            CapAction::Retire
        } else if self.created {
            CapAction::Create
        } else if self.advanced {
            CapAction::Advance
        } else {
            CapAction::Keep
        }
    }
    /// Does crossing this net stale pre-existing live aliases?
    fn stales(self) -> bool {
        self.advanced || self.retired
    }
    fn of_action(a: CapAction) -> Net {
        Net {
            created: a == CapAction::Create,
            advanced: a == CapAction::Advance,
            retired: a == CapAction::Retire,
        }
    }
}

/// Specialization environment: received-value bindings (may-sets)
/// and formal-thunk substitutions, both keyed side-locally.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
struct Env {
    vals: BTreeMap<(Side, BindId), BTreeSet<ValId>>,
    thunks: BTreeMap<(Side, PortId), CPortId>,
}

/// Defunctionalized continuations. `Match` resumes a caller at its
/// RetIn branch node; the rest are the primitive rows and the NF
/// driver protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Cont {
    /// Interface-only sentinel: frames explored for their symbolic
    /// interface (exposed ports), returning to no one.
    Iface,
    Match {
        cport: CPortId,
        ctx: ContId,
        node: NodeId,
        env: EnvId,
        net: Net,
    },
    Apply {
        arg: CPortId,
        ret_to: ContId,
    },
    PrimArg {
        which: UnaryPrim,
        ret_to: ContId,
    },
    CnotA1 {
        a2: CPortId,
        ret_to: ContId,
    },
    CnotA2 {
        first: ValId,
        ret_to: ContId,
    },
    /// NF descent: lambdas consume a rigid formal and recurse;
    /// unevaluated held arguments are normalized; everything else
    /// passes through.
    Descend {
        ret_to: ContId,
    },
    /// Ignore the incoming value, deliver `val` instead.
    Seq {
        val: ValId,
        ret_to: ContId,
    },
    /// Emit the composed summary's own RetOut.
    TopRet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Mode {
    Apply,
    /// Standalone NF descent — instruments only (`nf_descend`); the
    /// closed pipeline descends inside its own universe.
    #[cfg(test)]
    Descend,
    /// One-shot closed evaluation: the F side is applied to the five
    /// frozen-signature primitives in order, then NF-descended — all
    /// in a single specialization universe (frozen shape 2: staged
    /// composition multiplies observation fans and blows up).
    Closed,
}

/// Library slot layout: selectors, the rigid formal, then the frozen
/// signature values in application order. These constants OWN the
/// layout — `lib()` writes every slot from exactly one of them, and
/// the const assertion below keeps the count honest.
const LIB_BOOLS: [u8; 2] = [0, 1];
const LIB_RIGID: u8 = 2;
const LIB_PRIMS: [(u8, Which); 5] = [
    (3, Which::H),
    (4, Which::Meas),
    (5, Which::New),
    (6, Which::Cnot),
    (7, Which::T),
];
const LIB_SLOTS: usize = 8;
const _: () = assert!(LIB_BOOLS.len() + 1 + LIB_PRIMS.len() == LIB_SLOTS);

/// Per-node outgoing adjacency of one summary: `adj[node]` is that
/// node's out-edges, in edge-list order.
type Adj = Vec<Vec<(Label, NodeId)>>;

/// Index a summary's edges by source node. Sized defensively — a
/// hand-built summary may carry an endpoint past `node_count`.
fn adjacency(s: &Summary) -> Adj {
    let n = s
        .edges
        .iter()
        .map(|&(a, _, b)| a.max(b) as usize + 1)
        .max()
        .unwrap_or(0)
        .max(s.node_count as usize);
    let mut adj: Adj = vec![Vec::new(); n];
    for &(a, l, b) in &s.edges {
        adj[a as usize].push((l, b));
    }
    adj
}

/// The library axioms and their adjacency: process constants, so they
/// are built once instead of per `Composer::new` (one per splice).
struct Lib {
    sums: [Summary; LIB_SLOTS],
    adj: [Adj; LIB_SLOTS],
}

fn lib() -> &'static Lib {
    static LIB: OnceLock<Lib> = OnceLock::new();
    LIB.get_or_init(|| {
        let mut sums: [Summary; LIB_SLOTS] = std::array::from_fn(|_| rigid_summary());
        let [sel_first, sel_second] = LIB_BOOLS;
        sums[sel_first as usize] = lam_ref(&lam_ref(&var_ref(2))); // K  = λλ.2
        sums[sel_second as usize] = lam_ref(&lam_ref(&var_ref(1))); // KI = λλ.1
        sums[LIB_RIGID as usize] = rigid_summary();
        for (slot, which) in LIB_PRIMS {
            sums[slot as usize] = prim_summary(which);
        }
        let adj = std::array::from_fn(|i| adjacency(&sums[i]));
        Lib { sums, adj }
    })
}

/// A specialized state: exploring `node` of the subgraph behind
/// `cport`, under `env`, with frame-relative `net`, returning to
/// `ctx`. Continuation-specialized frames keep different call sites'
/// flows apart — shared configurations otherwise bridge them through
/// common nodes (measured as false accepts on the precision gates).
/// Recursive re-entry with a stable continuation memoizes; unbounded
/// continuation growth hits the state cap and aborts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Spec {
    cport: CPortId,
    node: NodeId,
    env: EnvId,
    net: Net,
    ctx: ContId,
}

struct Composer<'a> {
    f: &'a Summary,
    a: &'a Summary,
    lib: &'static Lib,
    // Per-side outgoing adjacency, built once: the four hot per-node
    // scans (explore, the Cont::Match dispatch, side_pure, side_refs)
    // all read it instead of filtering the whole edge list.
    f_adj: Adj,
    a_adj: Adj,
    mode: Mode,
    // Interners (id order = creation order, hence acyclic).
    cports: Vec<CPort>,
    cport_ids: FastMap<CPort, CPortId>,
    envs: Vec<Env>,
    env_ids: FastMap<Env, EnvId>,
    vals: Vec<Val>,
    val_ids: FastMap<Val, ValId>,
    conts: Vec<Cont>,
    cont_ids: FastMap<Cont, ContId>,
    specs: Vec<Spec>,
    spec_ids: FastMap<Spec, SpecId>,
    // Extra output nodes that are not Spec states (effect targets,
    // return terminals, symbolic branch nodes).
    extra_nodes: u32,
    // Output graph under construction. Nodes: spec states first
    // (ids), then extras (offset by specs.len() at flatten). Ports
    // stay composed-port ids until flatten assigns real PortIds to
    // the reachable interface only.
    out_edges: Vec<(ONode, PreLabel, ONode)>,
    eps: Vec<(ONode, ONode)>,
    // Call-stack-erased pending/returns relation, keyed by entered
    // configuration.
    pending: FastMap<(CPortId, ContId), Vec<Net>>,
    returns: FastMap<(CPortId, ContId), Vec<Return>>,
    delivered: FastSet<(ONode, ValId, Net, ContId)>,
    // Deterministic output bind minting: keyed by the symbolic site.
    bind_ids: FastMap<(ONode, HeadPat, CapRel), BindId>,
    // Free-reference analysis memo per subgraph root: (free received
    // binds, referenced formal ports). Environments captured into
    // ports are RESTRICTED to these — the closure-trimming that keeps
    // the specialization product and the port table finite in
    // practice.
    refs_memo: FastMap<(Side, NodeId), (BTreeSet<BindId>, BTreeSet<PortId>)>,
    cport_depth: Vec<u32>,
    env_depth: Vec<u32>,
    side_pure_memo: FastMap<(Side, NodeId), bool>,
    cport_pure_memo: FastMap<CPortId, bool>,
    unresolved_ambient: u64,
    // Worklists: unexplored spec states and pending deliveries (the
    // delivery engine is iterative — deep chains must not recurse).
    todo: VecDeque<SpecId>,
    dq: VecDeque<(ONode, ValId, Net, ContId)>,
    state_cap: usize,
    aborted: Option<Abort>,
}

/// A recorded frame return: site, value, frame-relative net.
type Return = (ONode, ValId, Net);

/// Output node: a spec state or an extra node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ONode {
    S(SpecId),
    X(u32),
}

/// Pre-flatten edge label: ports are composed-port ids; final
/// `PortId`s are assigned lazily at flatten time, only for ports the
/// reachable interface actually references.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PreLabel {
    Eff(Label),
    Call {
        target: CallTarget,
        arg: Option<CPortId>,
    },
    RetIn {
        pat: HeadPat,
        bind: BindId,
        rel: CapRel,
    },
    /// An unsubstituted formal call, target resolved to its composed
    /// port at explore time so flatten numbers it consistently with
    /// the head that owns it (a raw side-local index would dangle
    /// after port renumbering — caught by the closed-mode ambient
    /// assertion).
    CallF {
        fcport: CPortId,
        arg: Option<CPortId>,
    },
    /// The composed summary's own top-level return: always interface.
    RetOut {
        head: CHead,
        rel: CapRel,
    },
    /// A subgraph's symbolic return copy: interface ONLY if the
    /// subgraph (`frame`) ends up exposed as a port (dropped
    /// otherwise — internal seams were consumed by deliveries). The
    /// frame rides in the label because ε-closure copies edges onto
    /// foreign origin nodes.
    RetOutSym {
        frame: CPortId,
        head: CHead,
        rel: CapRel,
    },
}

impl<'a> Composer<'a> {
    fn new(f: &'a Summary, a: &'a Summary, mode: Mode, state_cap: usize) -> Composer<'a> {
        Composer {
            f,
            a,
            lib: lib(),
            f_adj: adjacency(f),
            a_adj: adjacency(a),
            mode,
            cports: Vec::new(),
            cport_ids: FastMap::default(),
            envs: Vec::new(),
            env_ids: FastMap::default(),
            vals: Vec::new(),
            val_ids: FastMap::default(),
            conts: Vec::new(),
            cont_ids: FastMap::default(),
            specs: Vec::new(),
            spec_ids: FastMap::default(),
            extra_nodes: 0,
            out_edges: Vec::new(),
            eps: Vec::new(),
            pending: FastMap::default(),
            returns: FastMap::default(),
            delivered: FastSet::default(),
            bind_ids: FastMap::default(),
            refs_memo: FastMap::default(),
            cport_depth: Vec::new(),
            env_depth: Vec::new(),
            side_pure_memo: FastMap::default(),
            cport_pure_memo: FastMap::default(),
            unresolved_ambient: 0,
            todo: VecDeque::new(),
            dq: VecDeque::new(),
            state_cap,
            aborted: None,
        }
    }

    fn side_summary(&self, side: Side) -> &Summary {
        match side {
            Side::F => self.f,
            Side::A => self.a,
            Side::Lib(i) => &self.lib.sums[i as usize],
        }
    }

    fn side_adj(&self, side: Side) -> &Adj {
        match side {
            Side::F => &self.f_adj,
            Side::A => &self.a_adj,
            Side::Lib(i) => &self.lib.adj[i as usize],
        }
    }

    /// Out-degree of a side node, through the adjacency index.
    fn out_len(&self, side: Side, node: NodeId) -> usize {
        self.side_adj(side).get(node as usize).map_or(0, Vec::len)
    }

    /// One out-edge of a side node. Indexed rather than iterated so
    /// the caller can mutate the composer inside the loop without
    /// copying the row.
    fn out_edge(&self, side: Side, node: NodeId, i: usize) -> (Label, NodeId) {
        self.side_adj(side)[node as usize][i]
    }

    fn intern_cport(&mut self, p: CPort) -> CPortId {
        if let Some(&id) = self.cport_ids.get(&p) {
            return id;
        }
        let depth = match &p {
            CPort::Sub { env, .. } => 1 + self.env_depth[*env as usize],
            CPort::Spine(prev, arg) => prev
                .map(|c| self.cport_depth[c as usize])
                .unwrap_or(0)
                .max(self.cport_depth[*arg as usize]),
        };
        let id = self.cports.len() as CPortId;
        self.cports.push(p.clone());
        self.cport_depth.push(depth);
        self.cport_ids.insert(p, id);
        id
    }
    fn intern_env(&mut self, e: Env) -> EnvId {
        if let Some(&id) = self.env_ids.get(&e) {
            return id;
        }
        let mut depth = 0;
        for &cp in e.thunks.values() {
            depth = depth.max(self.cport_depth[cp as usize]);
        }
        for set in e.vals.values() {
            for &vid in set {
                let r = match self.vals[vid as usize].head {
                    CHead::Lam { apply } => Some(apply),
                    CHead::Prim { held, .. } => held,
                    CHead::Neutral { spine } => spine,
                    _ => None,
                };
                if let Some(cp) = r {
                    depth = depth.max(self.cport_depth[cp as usize]);
                }
            }
        }
        let id = self.envs.len() as EnvId;
        self.envs.push(e.clone());
        self.env_depth.push(depth);
        self.env_ids.insert(e, id);
        id
    }
    fn intern_val(&mut self, v: Val) -> ValId {
        if let Some(&id) = self.val_ids.get(&v) {
            return id;
        }
        let id = self.vals.len() as ValId;
        self.vals.push(v);
        self.val_ids.insert(v, id);
        id
    }
    fn intern_cont(&mut self, c: Cont) -> ContId {
        if let Some(&id) = self.cont_ids.get(&c) {
            return id;
        }
        let id = self.conts.len() as ContId;
        self.conts.push(c);
        self.cont_ids.insert(c, id);
        id
    }
    fn intern_spec(&mut self, s: Spec) -> SpecId {
        if let Some(&id) = self.spec_ids.get(&s) {
            return id;
        }
        if self.specs.len() >= self.state_cap {
            self.aborted.get_or_insert(Abort::StateCap);
            // Return a dead sentinel state that is never explored.
            return 0;
        }
        let id = self.specs.len() as SpecId;
        self.specs.push(s);
        self.spec_ids.insert(s, id);
        self.todo.push_back(id);
        id
    }
    /// The side a specialized frame lives on. Every `Spec` and every
    /// `Cont::Match` anchors in a `CPort::Sub` — `enter` and
    /// `ensure_port_spec` are the only minters of frame states and
    /// both match on `Sub` — so a non-Sub here is a broken invariant,
    /// not a shape to silently skip.
    fn frame_side(&self, cport: CPortId) -> Side {
        match &self.cports[cport as usize] {
            CPort::Sub { side, .. } => *side,
            _ => unreachable!("a frame's cport is always CPort::Sub"),
        }
    }

    fn fresh_extra(&mut self) -> ONode {
        let id = self.extra_nodes;
        self.extra_nodes += 1;
        ONode::X(id)
    }

    /// Stale every live distinguished alias in `env` if the crossed
    /// net advances or retires it: DCur+Cur → DCur+None.
    ///
    /// Val interning is injective, so "holds a live distinguished
    /// handle" is exactly "holds THE id of `Val {DCur, Cur}`" — one
    /// probe, and at most one clone on the rewriting path. (The old
    /// shape ran the whole staling twice and threw the first result
    /// away, at three env clones per call.)
    fn stale_env(&mut self, env: EnvId, net: Net) -> EnvId {
        if !net.stales() {
            return env;
        }
        let live = Val {
            head: CHead::Handle { role: Role::DCur },
            cap: Cap::Cur,
        };
        // Never minted ⇒ no environment can hold one.
        let Some(&live_id) = self.val_ids.get(&live) else {
            return env;
        };
        if !self.envs[env as usize]
            .vals
            .values()
            .any(|s| s.contains(&live_id))
        {
            return env;
        }
        let staled = self.intern_val(Val {
            head: live.head,
            cap: Cap::None,
        });
        let mut e = self.envs[env as usize].clone();
        for set in e.vals.values_mut() {
            if set.remove(&live_id) {
                set.insert(staled);
            }
        }
        self.intern_env(e)
    }

    /// Enter a subgraph configuration with a waiting continuation,
    /// connecting the causing node to the subgraph's root (the
    /// callee's effects lie ON the caller's path). Registration
    /// replays already-known returns (LFP closure).
    fn enter(&mut self, at: Option<ONode>, cport: CPortId, cont: ContId, inflight: Net) {
        // Ensure the frame's root state exists and is explored —
        // continuation-specialized, so distinct call sites never
        // share nodes.
        if let CPort::Sub { side, root, env } = self.cports[cport as usize].clone() {
            let s = self.side_summary(side);
            let node = match root {
                Root::Entry => s.entry,
                Root::Port(p) => s.ports[p as usize],
            };
            let rid = self.intern_spec(Spec {
                cport,
                node,
                env,
                net: Net::default(),
                ctx: cont,
            });
            if let Some(a) = at {
                self.eps.push((a, ONode::S(rid)));
            }
        }
        self.pending
            .entry((cport, cont))
            .or_default()
            .push(inflight);
        if self.aborted.is_none() {
            if let Some(known) = self.returns.get(&(cport, cont)) {
                for &(at, val, fnet) in known {
                    let net = inflight.join(fnet);
                    if self.delivered.insert((at, val, net, cont)) {
                        self.dq.push_back((at, val, net, cont));
                    }
                }
            }
        }
    }

    /// Record a return of a frame and deliver it to its continuation
    /// (per registered entry inflight).
    fn ret(&mut self, cport: CPortId, ctx: ContId, at: ONode, val: ValId, frame_net: Net) {
        self.returns
            .entry((cport, ctx))
            .or_default()
            .push((at, val, frame_net));
        if self.aborted.is_none() {
            if let Some(waiting) = self.pending.get(&(cport, ctx)) {
                for &inflight in waiting {
                    let net = inflight.join(frame_net);
                    if self.delivered.insert((at, val, net, ctx)) {
                        self.dq.push_back((at, val, net, ctx));
                    }
                }
            }
        }
    }

    /// Queue a delivery (deduplicated). The dispatch loop in `run`
    /// processes it — deep continuation chains must not recurse.
    fn deliver(&mut self, at: ONode, val: ValId, inflight: Net, cont: ContId) {
        if self.aborted.is_some() {
            return;
        }
        if !self.delivered.insert((at, val, inflight, cont)) {
            return;
        }
        self.dq.push_back((at, val, inflight, cont));
    }

    /// Dispatch one delivery.
    fn dispatch(&mut self, at: ONode, val: ValId, inflight: Net, cont: ContId) {
        match self.conts[cont as usize] {
            Cont::Match {
                cport,
                ctx,
                node,
                env,
                net,
            } => {
                let side = self.frame_side(cport);
                let v = self.vals[val as usize];
                for i in 0..self.out_len(side, node) {
                    let (l, m) = self.out_edge(side, node, i);
                    if let Label::RetIn { pat, bind, rel } = l {
                        // ★ branches accept every value; an opaque
                        // value satisfies every specific pattern. The
                        // boundary is only needed for a specific
                        // pattern, which the collapsed fan never
                        // emits — so it stays out of the hot path.
                        let ok = pat == HeadPat::Any || {
                            let (bpat, bcap) = boundary(v.head, v.cap);
                            bpat == HeadPat::Any
                                || (pat == bpat
                                    && rel.cap_out == bcap
                                    && rel.action == inflight.letter())
                        };
                        if !ok {
                            continue;
                        }
                        let env2 = self.stale_env(env, inflight);
                        let mut e = self.envs[env2 as usize].clone();
                        e.vals.entry((side, bind)).or_default().insert(val);
                        let env3 = self.intern_env(e);
                        let s2 = self.intern_spec(Spec {
                            cport,
                            node: m,
                            env: env3,
                            net: net.join(inflight),
                            ctx,
                        });
                        self.eps.push((at, ONode::S(s2)));
                    }
                }
            }
            Cont::Iface => {}
            Cont::Apply { arg, ret_to } => self.apply_val(at, val, inflight, arg, ret_to),
            Cont::PrimArg { which, ret_to } => self.prim_arg(at, val, inflight, which, ret_to),
            Cont::CnotA1 { a2, ret_to } => self.cnot_a1(at, val, inflight, a2, ret_to),
            Cont::CnotA2 { first, ret_to } => self.cnot_a2(at, val, inflight, first, ret_to),
            Cont::Descend { ret_to } => self.descend(at, val, inflight, cont, ret_to),
            Cont::Seq { val: v2, ret_to } => self.deliver(at, v2, inflight, ret_to),
            Cont::TopRet => self.top_ret(at, val, inflight),
        }
    }

    /// Does this continuation chain bottom out at the composed
    /// top-level (live) rather than the Iface sentinel (symbolic
    /// interface exploration)? Chains are finite by construction.
    fn cont_live(&self, c: ContId) -> bool {
        match self.conts[c as usize] {
            Cont::Iface => false,
            Cont::TopRet => true,
            Cont::Match { ctx, .. } => self.cont_live(ctx),
            Cont::Apply { ret_to, .. }
            | Cont::PrimArg { ret_to, .. }
            | Cont::CnotA1 { ret_to, .. }
            | Cont::CnotA2 { ret_to, .. }
            | Cont::Descend { ret_to }
            | Cont::Seq { ret_to, .. } => self.cont_live(ret_to),
        }
    }

    /// Enter a thunk whose returns should flow to `cont`, from `at`.
    fn enter_from(&mut self, at: ONode, thunk: CPortId, cont: ContId, inflight: Net) {
        match self.cports[thunk as usize].clone() {
            CPort::Sub { .. } => self.enter(Some(at), thunk, cont, inflight),
            CPort::Spine(..) => {}
        }
    }

    /// The application dispatch rows.
    fn apply_val(&mut self, at: ONode, fval: ValId, inflight: Net, arg: CPortId, ret_to: ContId) {
        let v = self.vals[fval as usize];
        match v.head {
            CHead::Lam { apply } => match self.cports[apply as usize].clone() {
                CPort::Sub { side, root, env } => {
                    // Substitute the formal: the entered lambda's own
                    // apply port index on its side.
                    let p = match root {
                        Root::Port(p) => p,
                        // Lam apply cports come only from `sub_cport`,
                        // which always roots at a Port.
                        Root::Entry => unreachable!("a lambda apply port is a Port root"),
                    };
                    let mut e = self.envs[env as usize].clone();
                    e.thunks.insert((side, p), arg);
                    let env2 = self.intern_env(e);
                    let broot = self.side_summary(side).ports[p as usize];
                    let env3 = self.restrict_env(side, broot, env2);
                    let entered = self.intern_cport(CPort::Sub {
                        side,
                        root: Root::Port(p),
                        env: env3,
                    });
                    // Narrow pure widening: a provably pure
                    // component whose capture chain exceeds the
                    // depth cap stops unfolding — it can produce no
                    // effect and only lambda-shaped values, both of
                    // which PureWiden over-approximates (including
                    // its possible divergence).
                    if self.env_depth[env3 as usize] > WIDEN_DEPTH && self.cport_pure(entered) {
                        let pv = self.intern_val(Val {
                            head: CHead::PureWiden,
                            cap: Cap::None,
                        });
                        self.deliver(at, pv, inflight, ret_to);
                        return;
                    }
                    self.enter(Some(at), entered, ret_to, inflight);
                }
                // Spine cports are built only for neutral heads.
                CPort::Spine(..) => unreachable!("a lambda apply port is never a spine"),
            },
            CHead::Prim { which, held: None } => match which {
                Which::New => {
                    // D branch: the allocation is the distinguished one.
                    let s1 = self.fresh_extra();
                    self.out_edges.push((at, PreLabel::Eff(Label::NewD), s1));
                    let dv = self.intern_val(Val {
                        head: CHead::Handle { role: Role::DCur },
                        cap: Cap::Cur,
                    });
                    let net2 = inflight.join(Net {
                        created: true,
                        ..Net::default()
                    });
                    self.deliver(s1, dv, net2, ret_to);
                    // non-D branch: τ relative to D.
                    let ov = self.intern_val(Val {
                        head: CHead::Handle { role: Role::Other },
                        cap: Cap::None,
                    });
                    self.deliver(at, ov, inflight, ret_to);
                    // The argument is never entered (strictness row).
                }
                Which::H => self.enter_unary(at, UnaryPrim::H, arg, inflight, ret_to),
                Which::T => self.enter_unary(at, UnaryPrim::T, arg, inflight, ret_to),
                Which::Meas => self.enter_unary(at, UnaryPrim::Meas, arg, inflight, ret_to),
                Which::Cnot => {
                    // Call-by-name partial: hold the argument.
                    let pv = self.intern_val(Val {
                        head: CHead::Prim {
                            which: Which::Cnot,
                            held: Some(arg),
                        },
                        cap: Cap::None,
                    });
                    self.deliver(at, pv, inflight, ret_to);
                }
            },
            CHead::Prim {
                which: Which::Cnot,
                held: Some(h1),
            } => {
                let c = self.intern_cont(Cont::CnotA1 { a2: arg, ret_to });
                self.enter_from(at, h1, c, inflight);
            }
            CHead::Prim { .. } => {}
            // Applying a handle: species error — Kill.
            CHead::Handle { .. } => {}
            CHead::Neutral { spine } => self.extend_spine(at, spine, arg, inflight, ret_to),
            CHead::PureWiden => {
                let pv = self.intern_val(Val {
                    head: CHead::PureWiden,
                    cap: Cap::None,
                });
                self.deliver(at, pv, inflight, ret_to);
            }
            CHead::Opaque(b) => self.defer_ambient_apply(at, b, inflight, arg, ret_to),
        }
    }

    /// Applying an unresolved ambient value: a symbolic deferred call
    /// plus the observation fan. In closed mode this must never
    /// happen on a LIVE path (interface-frame exploration under the
    /// Iface sentinel is symbolic and expected), so the breach is
    /// counted here — once, for every ambient-apply site.
    fn defer_ambient_apply(
        &mut self,
        at: ONode,
        bind: BindId,
        inflight: Net,
        arg: CPortId,
        ret_to: ContId,
    ) {
        if self.mode == Mode::Closed && self.cont_live(ret_to) {
            self.unresolved_ambient += 1;
        }
        self.ensure_port_spec(arg);
        let mid = self.fresh_extra();
        self.out_edges.push((
            at,
            PreLabel::Call {
                target: CallTarget::Received(bind),
                arg: Some(arg),
            },
            mid,
        ));
        for (pat, rel) in ret_in_branches() {
            let bout = self.mint_bind(mid, pat, rel);
            let s2 = self.fresh_extra();
            self.out_edges.push((
                mid,
                PreLabel::RetIn {
                    pat,
                    bind: bout,
                    rel,
                },
                s2,
            ));
            let oval = self.opaque_val(pat, bout);
            let net2 = inflight.join(Net::of_action(rel.action));
            self.deliver(s2, oval, net2, ret_to);
        }
    }

    /// Enter a strict unary primitive's argument with the row that
    /// consumes its value.
    fn enter_unary(
        &mut self,
        at: ONode,
        which: UnaryPrim,
        arg: CPortId,
        inflight: Net,
        ret_to: ContId,
    ) {
        let c = self.intern_cont(Cont::PrimArg { which, ret_to });
        self.enter_from(at, arg, c, inflight);
    }

    /// Extend a rigid neutral's spine by `arg`: qeval normalizes the
    /// argument eagerly (its effects fire now), then the stuck neutral
    /// returns with the extended spine. The stored spine is structure
    /// only and is never re-walked.
    fn extend_spine(
        &mut self,
        at: ONode,
        spine: Option<CPortId>,
        arg: CPortId,
        inflight: Net,
        ret_to: ContId,
    ) {
        let sp = self.intern_cport(CPort::Spine(spine, arg));
        let nv = self.intern_val(Val {
            head: CHead::Neutral { spine: Some(sp) },
            cap: Cap::None,
        });
        let seq = self.intern_cont(Cont::Seq { val: nv, ret_to });
        let desc = self.intern_cont(Cont::Descend { ret_to: seq });
        self.enter_from(at, arg, desc, inflight);
    }

    /// H/T/Meas strict-unary row on the forced argument value.
    fn prim_arg(&mut self, at: ONode, val: ValId, inflight: Net, which: UnaryPrim, ret_to: ContId) {
        let v = self.vals[val as usize];
        match v.head {
            // Species error before the body — Kill. PureWiden is
            // lambda-shaped, so it species-kills too.
            CHead::Lam { .. } | CHead::Prim { .. } | CHead::PureWiden => {}
            CHead::Handle { role: Role::DCur } => {
                if v.cap != Cap::Cur {
                    // Stale distinguished handle: no continuation.
                    return;
                }
                self.unary_on_dcur(at, which, inflight, ret_to);
            }
            CHead::Handle { role: Role::Other } => self.unary_on_other(at, which, inflight, ret_to),
            // Stuck neutral application; the spine was already
            // normalized when built.
            CHead::Neutral { spine } => {
                let nv = self.intern_val(Val {
                    head: CHead::Neutral { spine },
                    cap: Cap::None,
                });
                self.deliver(at, nv, inflight, ret_to);
            }
            // Ambient value forced by a strict unary primitive: the
            // use-site case split over every species the value could
            // be. Species mismatches are the absent branches (Kill).
            CHead::Opaque(_) => {
                self.unary_on_dcur(at, which, inflight, ret_to);
                self.unary_on_other(at, which, inflight, ret_to);
                // Neutral branch: stuck application.
                let nv = self.intern_val(Val {
                    head: CHead::Neutral { spine: None },
                    cap: Cap::None,
                });
                self.deliver(at, nv, inflight, ret_to);
            }
        }
    }

    /// The unary row on a LIVE distinguished handle: the projected
    /// letter lands on the path, and the lineage advances (H/T) or
    /// retires into the two measurement selectors.
    fn unary_on_dcur(&mut self, at: ONode, which: UnaryPrim, inflight: Net, ret_to: ContId) {
        let s1 = self.fresh_extra();
        match which {
            UnaryPrim::H | UnaryPrim::T => {
                let l = if which == UnaryPrim::H {
                    Label::HD
                } else {
                    Label::TD
                };
                self.out_edges.push((at, PreLabel::Eff(l), s1));
                let rv = self.intern_val(Val {
                    head: CHead::Handle { role: Role::DCur },
                    cap: Cap::Cur,
                });
                let net2 = inflight.join(Net {
                    advanced: true,
                    ..Net::default()
                });
                self.deliver(s1, rv, net2, ret_to);
            }
            UnaryPrim::Meas => {
                self.out_edges.push((at, PreLabel::Eff(Label::MeasD), s1));
                let net2 = inflight.join(Net {
                    retired: true,
                    ..Net::default()
                });
                self.deliver_bools(s1, net2, ret_to);
            }
        }
    }

    /// The unary row on a non-distinguished handle: the effect is
    /// erased (no letter, D-relative Keep).
    fn unary_on_other(&mut self, at: ONode, which: UnaryPrim, inflight: Net, ret_to: ContId) {
        match which {
            UnaryPrim::H | UnaryPrim::T => {
                let rv = self.intern_val(Val {
                    head: CHead::Handle { role: Role::Other },
                    cap: Cap::None,
                });
                self.deliver(at, rv, inflight, ret_to);
            }
            UnaryPrim::Meas => self.deliver_bools(at, inflight, ret_to),
        }
    }

    /// Measurement outcomes: BOTH selector summaries as may-branches
    /// (never merged into a colorless head). The library
    /// entries purely return their lambdas, so entering them with the
    /// caller's continuation delivers the two selector values.
    fn deliver_bools(&mut self, at: ONode, net: Net, ret_to: ContId) {
        for lib in LIB_BOOLS {
            let empty = self.intern_env(Env::default());
            let entry = self.intern_cport(CPort::Sub {
                side: Side::Lib(lib),
                root: Root::Entry,
                env: empty,
            });
            self.enter(Some(at), entry, ret_to, net);
        }
    }

    /// cnot first-argument row: neutral survives without an effect;
    /// stale and wrong-species paths have no continuation.
    fn cnot_a1(&mut self, at: ONode, val: ValId, inflight: Net, a2: CPortId, ret_to: ContId) {
        let v = self.vals[val as usize];
        match v.head {
            CHead::Lam { .. } | CHead::Prim { .. } | CHead::PureWiden => {}
            // Neutral control: normalize a2, return stuck neutral,
            // no OutOfScope.
            CHead::Neutral { spine } => self.extend_spine(at, spine, a2, inflight, ret_to),
            CHead::Handle { role } => {
                if role == Role::DCur && v.cap != Cap::Cur {
                    return; // stale — Kill
                }
                let c = self.intern_cont(Cont::CnotA2 { first: val, ret_to });
                self.enter_from(at, a2, c, inflight);
            }
            // Ambient first argument: case-split into handle control
            // (either role — cnot pairing decided at a2) and neutral
            // control.
            CHead::Opaque(_) => {
                for role in [Role::DCur, Role::Other] {
                    let hv = self.intern_val(Val {
                        head: CHead::Handle { role },
                        cap: if role == Role::DCur {
                            Cap::Cur
                        } else {
                            Cap::None
                        },
                    });
                    let c = self.intern_cont(Cont::CnotA2 { first: hv, ret_to });
                    self.enter_from(at, a2, c, inflight);
                }
                self.extend_spine(at, None, a2, inflight, ret_to);
            }
        }
    }

    /// cnot second-argument row: the pair analysis.
    fn cnot_a2(&mut self, at: ONode, val: ValId, inflight: Net, first: ValId, ret_to: ContId) {
        let v2 = self.vals[val as usize];
        let v1 = self.vals[first as usize];
        match v2.head {
            CHead::Lam { .. } | CHead::Prim { .. } | CHead::PureWiden => {}
            CHead::Neutral { spine } => {
                let nv = self.intern_val(Val {
                    head: CHead::Neutral { spine },
                    cap: Cap::None,
                });
                self.deliver(at, nv, inflight, ret_to);
            }
            CHead::Handle { .. } | CHead::Opaque(_) => {
                // A stale distinguished second argument kills; an
                // opaque one may be a handle of either role.
                if matches!(v2.head, CHead::Handle { role: Role::DCur }) && v2.cap != Cap::Cur {
                    return;
                }
                let r2s: &[Role] = match v2.head {
                    CHead::Handle { role: Role::DCur } => &[Role::DCur],
                    CHead::Handle { role: Role::Other } => &[Role::Other],
                    _ => &[Role::DCur, Role::Other],
                };
                let r1 = match v1.head {
                    CHead::Handle { role } => role,
                    _ => return,
                };
                // Same-qubit kills; a possibly-distinct current pair
                // fires the out-of-scope effect (sink, no successor).
                if r2s
                    .iter()
                    .any(|&r2| !(r1 == Role::DCur && r2 == Role::DCur))
                {
                    let sink = self.fresh_extra();
                    self.out_edges
                        .push((at, PreLabel::Eff(Label::OutOfScope), sink));
                }
            }
        }
    }

    /// NF descent. It never replaces EvalHead and runs only at the
    /// driver's normal-form surface.
    fn descend(&mut self, at: ONode, val: ValId, inflight: Net, self_cont: ContId, ret_to: ContId) {
        let v = self.vals[val as usize];
        match v.head {
            CHead::Lam { .. } => {
                // Apply to a zero-cost rigid formal and keep
                // descending (memoized self-continuation).
                let empty = self.intern_env(Env::default());
                let rigid = self.intern_cport(CPort::Sub {
                    side: Side::Lib(LIB_RIGID),
                    root: Root::Entry,
                    env: empty,
                });
                self.apply_val(at, val, inflight, rigid, self_cont);
            }
            CHead::Prim {
                which: Which::Cnot,
                held: Some(h1),
            } => {
                // A surviving partial normalizes its held argument
                // (call-by-name debt paid at the NF surface), then
                // stays a partial.
                let seq = self.intern_cont(Cont::Seq { val, ret_to });
                let desc = self.intern_cont(Cont::Descend { ret_to: seq });
                self.enter_from(at, h1, desc, inflight);
            }
            _ => self.deliver(at, val, inflight, ret_to),
        }
    }

    /// Emit the composed summary's own return.
    fn top_ret(&mut self, at: ONode, val: ValId, inflight: Net) {
        let v = self.vals[val as usize];
        let cap_out = match v.head {
            CHead::Handle { role: Role::DCur } => v.cap,
            _ => Cap::None,
        };
        let action = inflight.letter();
        // Canonical cap_in per action, mirroring ret_in_branches —
        // cap_in is never compared at match time.
        let cap_in = if matches!(action, CapAction::Advance | CapAction::Retire) {
            Cap::Cur
        } else {
            Cap::None
        };
        let t = self.fresh_extra();
        self.out_edges.push((
            at,
            PreLabel::RetOut {
                head: v.head,
                rel: CapRel {
                    cap_in,
                    action,
                    cap_out,
                },
            },
            t,
        ));
    }

    /// Ensure a referenced subgraph's root state exists (so the
    /// output can expose it as a port and future splices can enter
    /// it). Unentered ports get explored symbolically under the
    /// Iface sentinel context — exactly the unapplied-lambda
    /// interface, never bridging into live flows.
    fn ensure_port_spec(&mut self, cport: CPortId) {
        if let CPort::Sub { side, root, env } = self.cports[cport as usize].clone() {
            let s = self.side_summary(side);
            let node = match root {
                Root::Entry => s.entry,
                Root::Port(q) => s.ports[q as usize],
            };
            let iface = self.intern_cont(Cont::Iface);
            self.intern_spec(Spec {
                cport,
                node,
                env,
                net: Net::default(),
                ctx: iface,
            });
        }
    }

    fn mint_bind(&mut self, at: ONode, pat: HeadPat, rel: CapRel) -> BindId {
        let key = (at, pat, rel);
        if let Some(&b) = self.bind_ids.get(&key) {
            return b;
        }
        let b = self.bind_ids.len() as BindId;
        self.bind_ids.insert(key, b);
        b
    }

    /// The opaque value observed through a symbolic RetIn. Only ★
    /// under the collapsed fan (frozen shape 3). Specific species are
    /// deliberately outside the current abstraction.
    fn opaque_val(&mut self, pat: HeadPat, bout: BindId) -> ValId {
        match pat {
            HeadPat::Any => self.intern_val(Val {
                head: CHead::Opaque(bout),
                cap: Cap::None,
            }),
            _ => unreachable!("collapsed observation fan emits only HeadPat::Any"),
        }
    }

    /// Explore one specialized state: process its source node's
    /// outgoing edges.
    fn explore(&mut self, sid: SpecId) {
        let Spec {
            cport,
            node,
            env,
            net,
            ctx,
        } = self.specs[sid as usize];
        let side = self.frame_side(cport);
        let at = ONode::S(sid);
        for i in 0..self.out_len(side, node) {
            let (l, m) = self.out_edge(side, node, i);
            if self.aborted.is_some() {
                return;
            }
            match l {
                Label::NewD | Label::HD | Label::TD | Label::MeasD => {
                    let bits = match l {
                        Label::NewD => Net {
                            created: true,
                            ..Net::default()
                        },
                        Label::HD | Label::TD => Net {
                            advanced: true,
                            ..Net::default()
                        },
                        _ => Net {
                            retired: true,
                            ..Net::default()
                        },
                    };
                    let env2 = self.stale_env(env, bits);
                    let s2 = self.intern_spec(Spec {
                        cport,
                        node: m,
                        env: env2,
                        net: net.join(bits),
                        ctx,
                    });
                    self.out_edges.push((at, PreLabel::Eff(l), ONode::S(s2)));
                }
                Label::OutOfScope => {
                    let sink = self.fresh_extra();
                    self.out_edges
                        .push((at, PreLabel::Eff(Label::OutOfScope), sink));
                }
                Label::Eps => {
                    let s2 = self.intern_spec(Spec {
                        cport,
                        node: m,
                        env,
                        net,
                        ctx,
                    });
                    self.out_edges
                        .push((at, PreLabel::Eff(Label::Eps), ONode::S(s2)));
                }
                Label::RetIn { pat, bind, rel } => {
                    // Symbolic observation on an unresolved-call path.
                    let bout = self.mint_bind(at, pat, rel);
                    let oval = self.opaque_val(pat, bout);
                    let bits = Net::of_action(rel.action);
                    let env2 = self.stale_env(env, bits);
                    let mut e = self.envs[env2 as usize].clone();
                    e.vals.entry((side, bind)).or_default().insert(oval);
                    let env3 = self.intern_env(e);
                    let s2 = self.intern_spec(Spec {
                        cport,
                        node: m,
                        env: env3,
                        net: net.join(bits),
                        ctx,
                    });
                    self.out_edges.push((
                        at,
                        PreLabel::RetIn {
                            pat,
                            bind: bout,
                            rel,
                        },
                        ONode::S(s2),
                    ));
                }
                Label::RetOut { head, rel } => {
                    // Resolve and return; also keep a symbolic copy
                    // for future splicing IF this subgraph ends up
                    // exposed (one per resolved value, composed-head
                    // form; flatten decides exposure).
                    let vals = self.resolve_head(side, env, head, rel);
                    for val in vals {
                        self.ret(cport, ctx, at, val, net);
                        let t = self.fresh_extra();
                        let ch = self.vals[val as usize].head;
                        self.out_edges.push((
                            at,
                            PreLabel::RetOutSym {
                                frame: cport,
                                head: ch,
                                rel,
                            },
                            t,
                        ));
                    }
                    let _ = m;
                }
                Label::Call { target, arg } => {
                    self.call_edge(at, side, cport, ctx, env, net, target, arg, m);
                }
            }
        }
    }

    /// Is the side subgraph rooted at `root` provably pure: no
    /// effect edges, no Free calls, no Prim/Handle heads anywhere
    /// reachable (with port jumps)? Conservative: anything
    /// unrecognized is impure.
    fn side_pure(&mut self, side: Side, root: NodeId) -> bool {
        if let Some(&r) = self.side_pure_memo.get(&(side, root)) {
            return r;
        }
        let s = self.side_summary(side);
        let adj = self.side_adj(side);
        let mut seen: BTreeSet<NodeId> = BTreeSet::new();
        let mut q: VecDeque<NodeId> = VecDeque::from([root]);
        let mut pure = true;
        'scan: while let Some(n) = q.pop_front() {
            if !seen.insert(n) {
                continue;
            }
            for &(l, b) in adj.get(n as usize).into_iter().flatten() {
                match l {
                    Label::NewD | Label::HD | Label::TD | Label::MeasD | Label::OutOfScope => {
                        pure = false;
                        break 'scan;
                    }
                    Label::Eps | Label::RetIn { .. } => {}
                    Label::Call { target, arg } => {
                        if matches!(target, CallTarget::Free(_)) {
                            pure = false;
                            break 'scan;
                        }
                        if let Some(p) = arg {
                            if let Some(&pn) = s.ports.get(p as usize) {
                                q.push_back(pn);
                            }
                        }
                    }
                    Label::RetOut { head, .. } => match head {
                        Head::Prim { .. } | Head::Handle { .. } => {
                            pure = false;
                            break 'scan;
                        }
                        Head::PureWiden | Head::Opaque { .. } => {}
                        Head::Lam { apply: p } | Head::Neutral { spine: Some(p) } => {
                            if let Some(&pn) = s.ports.get(p as usize) {
                                q.push_back(pn);
                            }
                        }
                        _ => {}
                    },
                }
                q.push_back(b);
            }
        }
        self.side_pure_memo.insert((side, root), pure);
        pure
    }

    /// Is a composed port transitively pure (its subgraph and every
    /// captured import)? The precondition is no
    /// imported primitive, handle, ambient, or effect-capable
    /// origin.
    fn cport_pure(&mut self, cp: CPortId) -> bool {
        if let Some(&r) = self.cport_pure_memo.get(&cp) {
            return r;
        }
        // Seed false to break reference cycles conservatively.
        self.cport_pure_memo.insert(cp, false);
        let pure =
            match self.cports[cp as usize].clone() {
                CPort::Spine(prev, arg) => {
                    prev.map(|c| self.cport_pure(c)).unwrap_or(true) && self.cport_pure(arg)
                }
                CPort::Sub { side, root, env } => {
                    let s = self.side_summary(side);
                    let node = match root {
                        Root::Entry => s.entry,
                        Root::Port(q) => s.ports[q as usize],
                    };
                    if !self.side_pure(side, node) {
                        false
                    } else {
                        let e = self.envs[env as usize].clone();
                        let thunks_ok = e.thunks.values().all(|&t| self.cport_pure(t));
                        let vals_ok = e.vals.values().flatten().all(|&vid| {
                            match self.vals[vid as usize].head {
                                CHead::Lam { apply } => self.cport_pure(apply),
                                CHead::Neutral { spine } => {
                                    spine.map(|sp| self.cport_pure(sp)).unwrap_or(true)
                                }
                                CHead::PureWiden => true,
                                CHead::Prim { .. } | CHead::Handle { .. } | CHead::Opaque(_) => {
                                    false
                                }
                            }
                        });
                        thunks_ok && vals_ok
                    }
                }
            };
        self.cport_pure_memo.insert(cp, pure);
        pure
    }

    /// Free-reference analysis of the subgraph rooted at `root`:
    /// which received binds it can reference WITHOUT a definite
    /// local binding, and which formal ports it can reach, jumping
    /// through own-port head references.
    ///
    /// Freeness is decided by a MUST-BOUND forward dataflow:
    /// `must_bound[n]` is the intersection over incoming
    /// paths of binds definitely bound by a RetIn on the way; a
    /// reference at n to b not in `must_bound[n]` is free. The old
    /// "referenced minus bound-anywhere" rule was unsound. The meet
    /// may only RETAIN extra captures, never drop a required one.
    fn side_refs(&mut self, side: Side, root: NodeId) -> (BTreeSet<BindId>, BTreeSet<PortId>) {
        if let Some(r) = self.refs_memo.get(&(side, root)) {
            return r.clone();
        }
        let s = self.side_summary(side);
        let adj = self.side_adj(side);
        let mut mb: BTreeMap<NodeId, BTreeSet<BindId>> = BTreeMap::new();
        mb.insert(root, BTreeSet::new());
        let mut q: VecDeque<NodeId> = VecDeque::from([root]);
        fn meet(
            mb: &mut BTreeMap<NodeId, BTreeSet<BindId>>,
            q: &mut VecDeque<NodeId>,
            n: NodeId,
            incoming: &BTreeSet<BindId>,
        ) {
            match mb.get_mut(&n) {
                None => {
                    mb.insert(n, incoming.clone());
                    q.push_back(n);
                }
                Some(cur) => {
                    let met: BTreeSet<BindId> = cur.intersection(incoming).copied().collect();
                    if met != *cur {
                        *cur = met;
                        q.push_back(n);
                    }
                }
            }
        }
        let mut free: BTreeSet<BindId> = BTreeSet::new();
        let mut formals: BTreeSet<PortId> = BTreeSet::new();
        while let Some(n) = q.pop_front() {
            let here = mb.get(&n).cloned().unwrap_or_default();
            for &(l, b) in adj.get(n as usize).into_iter().flatten() {
                let reference = |bb: BindId, free: &mut BTreeSet<BindId>| {
                    if !here.contains(&bb) {
                        free.insert(bb);
                    }
                };
                let mut out = here.clone();
                match l {
                    Label::Call { target, arg } => {
                        match target {
                            CallTarget::Received(bb) => reference(bb, &mut free),
                            CallTarget::Formal(p) => {
                                formals.insert(p);
                            }
                            CallTarget::Free(_) => {}
                        }
                        if let Some(p) = arg {
                            if let Some(&pn) = s.ports.get(p as usize) {
                                meet(&mut mb, &mut q, pn, &here);
                            }
                        }
                    }
                    Label::RetIn { bind, .. } => {
                        out.insert(bind);
                    }
                    Label::RetOut { head, .. } => {
                        let pr = match head {
                            Head::Lam { apply } => Some(apply),
                            Head::Prim { held, .. } => held,
                            Head::Neutral { spine } => spine,
                            Head::Handle { .. } | Head::PureWiden => None,
                            Head::Opaque { bind } => {
                                reference(bind, &mut free);
                                None
                            }
                        };
                        if let Some(p) = pr {
                            if let Some(&pn) = s.ports.get(p as usize) {
                                meet(&mut mb, &mut q, pn, &here);
                            }
                        }
                    }
                    _ => {}
                }
                meet(&mut mb, &mut q, b, &out);
            }
        }
        let out = (free, formals);
        self.refs_memo.insert((side, root), out.clone());
        out
    }

    /// Restrict an environment to what the subgraph rooted at `root`
    /// on `side` can reference. Nested captures re-restrict at their
    /// own seams.
    fn restrict_env(&mut self, side: Side, root: NodeId, env: EnvId) -> EnvId {
        let (free, formals) = self.side_refs(side, root);
        let e = &self.envs[env as usize];
        let vals: BTreeMap<(Side, BindId), BTreeSet<ValId>> = e
            .vals
            .iter()
            .filter(|((s2, b), _)| *s2 == side && free.contains(b))
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        let thunks: BTreeMap<(Side, PortId), CPortId> = e
            .thunks
            .iter()
            .filter(|((s2, p), _)| *s2 == side && formals.contains(p))
            .map(|(k, v)| (*k, *v))
            .collect();
        self.intern_env(Env { vals, thunks })
    }

    /// Intern a side subgraph port with its captured environment
    /// (restricted to the subgraph's free references) and make sure
    /// its root state exists for the output interface.
    fn sub_cport(&mut self, side: Side, p: PortId, env: EnvId) -> CPortId {
        let root = self.side_summary(side).ports[p as usize];
        let renv = self.restrict_env(side, root, env);
        let cp = self.intern_cport(CPort::Sub {
            side,
            root: Root::Port(p),
            env: renv,
        });
        self.ensure_port_spec(cp);
        cp
    }

    /// Resolve a source-side RetOut head into composed values.
    fn resolve_head(&mut self, side: Side, env: EnvId, head: Head, rel: CapRel) -> Vec<ValId> {
        let cap = rel.cap_out;
        match head {
            Head::Lam { apply } => {
                let cp = self.sub_cport(side, apply, env);
                vec![self.intern_val(Val {
                    head: CHead::Lam { apply: cp },
                    cap: Cap::None,
                })]
            }
            Head::Prim { which, held } => match held {
                None => vec![self.intern_val(Val {
                    head: CHead::Prim { which, held: None },
                    cap: Cap::None,
                })],
                Some(p) => {
                    let cp = self.sub_cport(side, p, env);
                    vec![self.intern_val(Val {
                        head: CHead::Prim {
                            which,
                            held: Some(cp),
                        },
                        cap: Cap::None,
                    })]
                }
            },
            Head::Handle { role } => vec![self.intern_val(Val {
                head: CHead::Handle { role },
                cap: if role == Role::DCur { cap } else { Cap::None },
            })],
            Head::Neutral { spine } => {
                let sp = spine.map(|p| self.sub_cport(side, p, env));
                vec![self.intern_val(Val {
                    head: CHead::Neutral { spine: sp },
                    cap: Cap::None,
                })]
            }
            Head::PureWiden => vec![self.intern_val(Val {
                head: CHead::PureWiden,
                cap: Cap::None,
            })],
            // Behave as the bound value(s).
            Head::Opaque { bind } => self.envs[env as usize]
                .vals
                .get(&(side, bind))
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect(),
        }
    }

    /// A Call edge in a source subgraph.
    #[allow(clippy::too_many_arguments)]
    fn call_edge(
        &mut self,
        at: ONode,
        side: Side,
        cport: CPortId,
        ctx: ContId,
        env: EnvId,
        net: Net,
        target: CallTarget,
        arg: Option<PortId>,
        m: NodeId,
    ) {
        let cont = self.intern_cont(Cont::Match {
            cport,
            ctx,
            node: m,
            env,
            net,
        });
        match target {
            CallTarget::Free(i) => {
                // Ambient: symbolic passthrough, argument carried as
                // a composed port (with the captured environment).
                let arg2 = arg.map(|q| self.sub_cport(side, q, env));
                let s2 = self.intern_spec(Spec {
                    cport,
                    node: m,
                    env,
                    net,
                    ctx,
                });
                self.out_edges.push((
                    at,
                    PreLabel::Call {
                        target: CallTarget::Free(i),
                        arg: arg2,
                    },
                    ONode::S(s2),
                ));
            }
            CallTarget::Formal(p) => {
                let thunk = self.envs[env as usize].thunks.get(&(side, p)).copied();
                match thunk {
                    Some(t) => match arg {
                        None => self.enter_from(at, t, cont, Net::default()),
                        Some(q) => {
                            let argp = self.sub_cport(side, q, env);
                            let ap = self.intern_cont(Cont::Apply {
                                arg: argp,
                                ret_to: cont,
                            });
                            self.enter_from(at, t, ap, Net::default());
                        }
                    },
                    None => {
                        // Unsubstituted formal: symbolic passthrough,
                        // target as a composed port (see CallF).
                        let arg2 = arg.map(|q| self.sub_cport(side, q, env));
                        let fcport = self.sub_cport(side, p, env);
                        let s2 = self.intern_spec(Spec {
                            cport,
                            node: m,
                            env,
                            net,
                            ctx,
                        });
                        self.out_edges.push((
                            at,
                            PreLabel::CallF { fcport, arg: arg2 },
                            ONode::S(s2),
                        ));
                    }
                }
            }
            CallTarget::Received(b) => {
                let vals: Vec<ValId> = self.envs[env as usize]
                    .vals
                    .get(&(side, b))
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                for val in vals {
                    match arg {
                        // Dispatch the stored value; never replay its producer.
                        None => self.deliver(at, val, Net::default(), cont),
                        Some(q) => {
                            let argp = self.sub_cport(side, q, env);
                            self.apply_val(at, val, Net::default(), argp, cont);
                        }
                    }
                }
            }
        }
    }

    /// Run to closure, then flatten (ε-elimination), then canon.
    /// Build the root continuation chain and run the closure loop.
    /// Returns the root cport (the F-entry configuration).
    fn close(&mut self) -> (CPortId, ContId) {
        let empty = self.intern_env(Env::default());
        let root_cport = self.intern_cport(CPort::Sub {
            side: Side::F,
            root: Root::Entry,
            env: empty,
        });
        let top = self.intern_cont(Cont::TopRet);
        let acport = self.intern_cport(CPort::Sub {
            side: Side::A,
            root: Root::Entry,
            env: empty,
        });
        let first = match self.mode {
            Mode::Apply => self.intern_cont(Cont::Apply {
                arg: acport,
                ret_to: top,
            }),
            #[cfg(test)]
            Mode::Descend => self.intern_cont(Cont::Descend { ret_to: top }),
            Mode::Closed => {
                // One specialization universe: apply the five frozen
                // signature values in order, then NF-descend. Chain
                // built inside-out (t-apply innermost, h outermost).
                let mut c = self.intern_cont(Cont::Descend { ret_to: top });
                for &(slot, _) in LIB_PRIMS.iter().rev() {
                    let p = self.intern_cport(CPort::Sub {
                        side: Side::Lib(slot),
                        root: Root::Entry,
                        env: empty,
                    });
                    c = self.intern_cont(Cont::Apply { arg: p, ret_to: c });
                }
                c
            }
        };
        self.enter(None, root_cport, first, Net::default());
        while self.aborted.is_none() {
            if let Some(sid) = self.todo.pop_front() {
                self.explore(sid);
            } else if let Some((at, val, inflight, cont)) = self.dq.pop_front() {
                self.dispatch(at, val, inflight, cont);
            } else {
                break;
            }
        }
        (root_cport, first)
    }

    /// Closed-mode acceptance: run the mask product directly over the
    /// internal graph (out_edges + ε), from the root configuration.
    /// No flatten, no ports, no canon — the closed query needs none.
    fn accepts_closed(mut self) -> Result<bool, Abort> {
        let (root_cport, first) = self.close();
        if let Some(a) = self.aborted {
            return Err(a);
        }
        if self.unresolved_ambient > 0 {
            return Err(Abort::UnresolvedAmbient);
        }
        let empty = self.intern_env(Env::default());
        let root = self.root_spec(root_cport, first, empty);
        let ma = mask_automaton();
        debug_assert!(ma.masks.len() <= 30);
        let nspecs = self.specs.len();
        let total = nspecs + self.extra_nodes as usize;
        let idx = |o: ONode| -> usize {
            match o {
                ONode::S(id) => id as usize,
                ONode::X(x) => nspecs + x as usize,
            }
        };
        let mut off = vec![0usize; total + 1];
        for &(a, _, _) in &self.out_edges {
            off[idx(a) + 1] += 1;
        }
        for &(a, _) in &self.eps {
            off[idx(a) + 1] += 1;
        }
        for i in 1..=total {
            off[i] += off[i - 1];
        }
        let mut cur = off[..total].to_vec();
        let mut adj: Vec<(Option<Label>, u32)> = vec![(None, 0); off[total]];
        for &(a, l, b) in &self.out_edges {
            let lab = match l {
                PreLabel::Eff(Label::Eps) => None,
                PreLabel::Eff(e) => Some(e),
                _ => None,
            };
            let u = idx(a);
            let pos = cur[u];
            adj[pos] = (lab, idx(b) as u32);
            cur[u] = pos + 1;
        }
        for &(a, b) in &self.eps {
            let u = idx(a);
            let pos = cur[u];
            adj[pos] = (None, idx(b) as u32);
            cur[u] = pos + 1;
        }
        let mut seen: Vec<u32> = vec![0; total];
        let root_i = root as usize;
        seen[root_i] = dstate_bit(DState::Absent);
        let mut queue: Vec<(u32, DState)> = vec![(root, DState::Absent)];
        let mut head = 0usize;
        while head < queue.len() {
            let (u, d) = queue[head];
            head += 1;
            for &(l, b) in &adj[off[u as usize]..off[u as usize + 1]] {
                match d_step(ma, l, d) {
                    DStep::Accept => return Ok(true),
                    DStep::Go(d2) => {
                        let bit = dstate_bit(d2);
                        if seen[b as usize] & bit == 0 {
                            seen[b as usize] |= bit;
                            queue.push((b, d2));
                        }
                    }
                    DStep::Dead => {}
                }
            }
        }
        Ok(false)
    }

    /// The root configuration's spec id. `close()` interns it as the
    /// very first state, and callers check `aborted` first, so a miss
    /// is a broken invariant — never node 0 by default, which is a
    /// perfectly plausible wrong answer (node 0 IS the root).
    fn root_spec(&self, root_cport: CPortId, first: ContId, empty: EnvId) -> SpecId {
        *self
            .spec_ids
            .get(&Spec {
                cport: root_cport,
                node: self.f.entry,
                env: empty,
                net: Net::default(),
                ctx: first,
            })
            .expect("close() interns the root configuration")
    }

    fn run(mut self) -> Result<Summary, Abort> {
        let empty = self.intern_env(Env::default());
        let (root_cport, first) = self.close();
        if let Some(a) = self.aborted {
            return Err(a);
        }
        // Flatten: number nodes, ε-eliminate, then translate labels
        // with LAZY port assignment — only ports the reachable
        // interface references get real PortIds.
        let spec_n = self.specs.len() as u32;
        let node_of = |n: ONode| -> NodeId {
            match n {
                ONode::S(s) => s,
                ONode::X(x) => spec_n + x,
            }
        };
        let total = spec_n + self.extra_nodes;
        // ε edges become first-class Eps edges — elimination by edge
        // copying blows up flattened summaries quadratically.
        let mut pre: Vec<(NodeId, PreLabel, NodeId)> = self
            .out_edges
            .iter()
            .map(|&(a, l, b)| (node_of(a), l, node_of(b)))
            .collect();
        pre.extend(
            self.eps
                .iter()
                .map(|&(a, b)| (node_of(a), PreLabel::Eff(Label::Eps), node_of(b))),
        );
        let mut adj: Vec<Vec<(PreLabel, NodeId)>> = vec![Vec::new(); total as usize];
        for &(a, l, b) in &pre {
            adj[a as usize].push((l, b));
        }
        let entry = self.root_spec(root_cport, first, empty);
        // Reachability + lazy port assignment + deferred exposure of
        // symbolic subgraph returns.
        let cx = &self;
        let mut fs = Flat {
            port_of: FastMap::default(),
            port_roots: Vec::new(),
            deferred: FastMap::default(),
            live: vec![false; total as usize],
            edges: Vec::new(),
            work: VecDeque::from([FWork::Visit(entry)]),
            extra_inert: 0,
            total,
            abort: None,
        };
        while let Some(w) = fs.work.pop_front() {
            if fs.abort.is_some() {
                break;
            }
            match w {
                FWork::Visit(n) => {
                    let ni = n as usize;
                    if ni >= fs.live.len() {
                        fs.live.resize(ni + 1, false);
                    }
                    if fs.live[ni] {
                        continue;
                    }
                    fs.live[ni] = true;
                    if ni < adj.len() {
                        for &(l, b) in &adj[ni] {
                            match l {
                                PreLabel::Eff(e) => fs.edges.push((n, e, b)),
                                PreLabel::RetIn { pat, bind, rel } => {
                                    fs.edges.push((n, Label::RetIn { pat, bind, rel }, b))
                                }
                                PreLabel::Call { target, arg } => {
                                    let arg2 = arg.map(|cp| fs.assign(cx, cp));
                                    fs.edges.push((n, Label::Call { target, arg: arg2 }, b));
                                }
                                PreLabel::CallF { fcport, arg } => {
                                    let target = CallTarget::Formal(fs.assign(cx, fcport));
                                    let arg2 = arg.map(|cp| fs.assign(cx, cp));
                                    fs.edges.push((n, Label::Call { target, arg: arg2 }, b));
                                }
                                PreLabel::RetOut { head, rel } => {
                                    let h = fs.head(cx, head);
                                    fs.edges.push((n, Label::RetOut { head: h, rel }, b));
                                }
                                PreLabel::RetOutSym { frame, head, rel } => {
                                    // Interface only if this frame's
                                    // subgraph is an exposed port.
                                    if fs.port_of.contains_key(&frame) {
                                        let h = fs.head(cx, head);
                                        fs.edges.push((n, Label::RetOut { head: h, rel }, b));
                                    } else {
                                        fs.deferred
                                            .entry(frame)
                                            .or_default()
                                            .push((n, head, rel, b));
                                    }
                                }
                            }
                            fs.work.push_back(FWork::Visit(b));
                        }
                    }
                }
                FWork::Sym(n, head, rel, b) => {
                    let h = fs.head(cx, head);
                    fs.edges.push((n, Label::RetOut { head: h, rel }, b));
                    fs.work.push_back(FWork::Visit(b));
                }
            }
        }
        if let Some(a) = fs.abort {
            return Err(a);
        }
        Ok(Summary {
            node_count: total + fs.extra_inert,
            edges: fs.edges,
            entry,
            ports: fs.port_roots,
        }
        .canon())
    }
}

/// Flatten-time work: node visits and deferred symbolic returns
/// whose subgraph just became exposed.
enum FWork {
    Visit(NodeId),
    Sym(NodeId, CHead, CapRel, NodeId),
}

/// Flatten state: lazy port table, exposure-deferred returns,
/// reachability, and the final edge list.
struct Flat {
    port_of: FastMap<CPortId, PortId>,
    port_roots: Vec<NodeId>,
    deferred: FastMap<CPortId, Vec<(NodeId, CHead, CapRel, NodeId)>>,
    live: Vec<bool>,
    edges: Vec<(NodeId, Label, NodeId)>,
    work: VecDeque<FWork>,
    extra_inert: u32,
    total: u32,
    abort: Option<Abort>,
}

impl Flat {
    /// Resolve a composed-port reference; assigning a new port roots
    /// its subgraph and releases its deferred symbolic returns.
    fn assign(&mut self, cx: &Composer, cp: CPortId) -> PortId {
        if let Some(&p) = self.port_of.get(&cp) {
            return p;
        }
        if self.port_roots.len() >= MAX_PORTS {
            self.abort.get_or_insert(Abort::PortCap);
            return 0;
        }
        let p = self.port_roots.len() as PortId;
        self.port_of.insert(cp, p);
        let root = match cx.cports[cp as usize].clone() {
            CPort::Sub { side, root, env } => {
                let s = cx.side_summary(side);
                let node = match root {
                    Root::Entry => s.entry,
                    Root::Port(q) => s.ports[q as usize],
                };
                let found = cx.cont_ids.get(&Cont::Iface).and_then(|&iface| {
                    cx.spec_ids.get(&Spec {
                        cport: cp,
                        node,
                        env,
                        net: Net::default(),
                        ctx: iface,
                    })
                });
                // `sub_cport`/`ensure_port_spec` root every port the
                // interface can reference. A miss would silently root
                // this port at node 0 (the composed entry) — a
                // plausible, wrong answer — so it becomes ⊤ instead.
                match found {
                    Some(&sid) => sid,
                    None => {
                        self.abort.get_or_insert(Abort::UnrootedPort);
                        0
                    }
                }
            }
            // Spine ports are structural markers: inert root.
            _ => {
                let n = self.total + self.extra_inert;
                self.extra_inert += 1;
                n
            }
        };
        self.port_roots.push(root);
        self.work.push_back(FWork::Visit(root));
        for (n, head, rel, b) in self.deferred.remove(&cp).unwrap_or_default() {
            self.work.push_back(FWork::Sym(n, head, rel, b));
        }
        p
    }

    /// Translate a composed head, assigning referenced ports.
    fn head(&mut self, cx: &Composer, head: CHead) -> Head {
        match head {
            CHead::Lam { apply } => Head::Lam {
                apply: self.assign(cx, apply),
            },
            CHead::Prim { which, held } => Head::Prim {
                which,
                held: held.map(|h| self.assign(cx, h)),
            },
            CHead::Handle { role } => Head::Handle { role },
            CHead::Neutral { spine } => Head::Neutral {
                spine: spine.map(|s| self.assign(cx, s)),
            },
            CHead::Opaque(bind) => Head::Opaque { bind },
            CHead::PureWiden => Head::PureWiden,
        }
    }
}

/// Boundary pattern and cap of a composed value (for RetIn matching).
fn boundary(head: CHead, cap: Cap) -> (HeadPat, Cap) {
    match head {
        CHead::Lam { .. } => (HeadPat::Lam, Cap::None),
        CHead::Prim { which, held } => (
            HeadPat::Prim {
                which,
                partial: held.is_some(),
            },
            Cap::None,
        ),
        CHead::Handle { role } => (
            HeadPat::Handle { role },
            if role == Role::DCur { cap } else { Cap::None },
        ),
        CHead::Neutral { .. } => (HeadPat::Neutral, Cap::None),
        CHead::Opaque(_) => (HeadPat::Any, Cap::None),
        CHead::PureWiden => (HeadPat::Lam, Cap::None),
    }
}

/// Default per-splice specialized-state cap (growth gate).
pub const COMPOSE_STATE_CAP: usize = 100_000;

/// Port-table cap. `Summary::quotient` colors nodes by a u64 root-role
/// bitset whose bits are (entry, port 0, port 1, …), so entry + ports
/// must fit in 64: at most 63 ports. Flatten aborts on the 64th.
pub const MAX_PORTS: usize = 63;

/// Capture-chain depth beyond which a provably pure component stops
/// unfolding and widens to `PureWiden`.
pub const WIDEN_DEPTH: u32 = 6;

/// `app_ref(F, A)`: returns the canonical composed
/// summary, or the growth-gate abort. Weight accounting (w_f + w_a +
/// 2) is the caller's job.
pub fn app_ref(f: &Summary, a: &Summary) -> Result<Summary, Abort> {
    Composer::new(f, a, Mode::Apply, COMPOSE_STATE_CAP).run()
}

/// One NF-descent layer over a closed composed summary: lambdas at
/// the top consume rigid formals (recursively), surviving cnot
/// partials normalize their held arguments, everything else passes
/// through.
///
/// Instruments only, hence private and test-gated: the live path
/// descends inside `Mode::Closed`'s single specialization universe
/// (frozen shape 2), so nothing but the stage trace stages it.
#[cfg(test)]
fn nf_descend(m: &Summary) -> Result<Summary, Abort> {
    let dummy = rigid_summary();
    Composer::new(m, &dummy, Mode::Descend, COMPOSE_STATE_CAP).run()
}

/// Closed-program prefix acceptance: does some abstract
/// path of `M h meas new cnot t`, normalized, fire an odd-readable
/// distinguished measurement before any cnot? Sound for the lower
/// bound: a concrete cnot-free odd leaf implies an odd measurement
/// before any cnot, which implies abstract prefix acceptance. The
/// product runs from the single composed root only (never from
/// latent ports — the §4 protocol), in ONE specialization universe:
/// signature application + NF descent as a single continuation
/// chain. (Staged composition multiplies the observation fans at
/// every stage boundary — measured past 3M states on witness45.)
/// The mask automaton is the process-wide interned one.
pub fn closed_accepts(m: &Summary) -> Result<bool, Abort> {
    let dummy = rigid_summary();
    Composer::new(m, &dummy, Mode::Closed, COMPOSE_STATE_CAP).accepts_closed()
}

/// Reference summary of a source term via the three transfers. The
/// weighted DP builds tables instead; this is the direct compositional
/// route for validation and spot queries. Primitive axioms are never
/// introduced here; they exist only in the closing environment.
pub fn term_summary(t: &crate::blc::Term) -> Result<Summary, Abort> {
    use crate::blc::Term;
    match t {
        Term::Var(i) => {
            assert!(*i < 256, "variable index too large for the domain");
            Ok(var_ref(*i as u8))
        }
        Term::Lam(b) => Ok(lam_ref(&term_summary(b)?)),
        Term::App(f, a) => app_ref(&term_summary(f)?, &term_summary(a)?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Chain machine: entry --labels...--> terminal, no ports.
    fn chain(labels: &[Label]) -> Summary {
        Summary {
            node_count: labels.len() as u32 + 1,
            edges: labels
                .iter()
                .enumerate()
                .map(|(i, &l)| (i as NodeId, l, i as NodeId + 1))
                .collect(),
            entry: 0,
            ports: vec![],
        }
    }

    #[test]
    fn mask_automaton_matches_kernels() {
        let ma = MaskAutomaton::build();
        // Closed under h/t by construction; FRESH is index 0.
        assert_eq!(ma.masks[0], 1 << 4);
        // 17 reachable masks, 8 odd-readable — cross-derived by an
        // independent BFS outside the crate.
        assert_eq!(ma.masks.len(), 17);
        assert_eq!(ma.masks.iter().filter(|&&m| step_meas(m)).count(), 8);
        assert_eq!(ma.masks.len(), ma.h.len());
        assert_eq!(ma.masks.len(), ma.t.len());
        for (i, &m) in ma.masks.iter().enumerate() {
            assert_eq!(ma.masks[ma.h[i] as usize], step_h(m));
            assert_eq!(ma.masks[ma.t[i] as usize], step_t(m));
        }
        // The sandwich prefix reaches an odd-readable mask; pure
        // Clifford prefixes never do (mirrors `odd`'s hand tests).
        let path = |ops: &str| {
            let mut s = 0u8;
            for c in ops.chars() {
                s = match c {
                    'h' => ma.h[s as usize],
                    't' => ma.t[s as usize],
                    _ => unreachable!(),
                };
            }
            step_meas(ma.masks[s as usize])
        };
        assert!(path("hth"));
        for ops in ["", "h", "t", "ht", "htt", "htth", "hthh", "tttt"] {
            assert!(!path(ops), "{ops} wrongly odd-readable");
        }
    }

    #[test]
    fn accept_product_matches_monitor_semantics() {
        let ma = MaskAutomaton::build();
        use Label::*;
        // The abstract sandwich accepts; Clifford chains do not.
        assert!(materialized_accept_any_root(
            &chain(&[NewD, HD, TD, HD, MeasD]),
            &ma
        ));
        assert!(!materialized_accept_any_root(
            &chain(&[NewD, HD, MeasD]),
            &ma
        ));
        assert!(!materialized_accept_any_root(
            &chain(&[NewD, TD, MeasD]),
            &ma
        ));
        // Interface letters are epsilon for the product.
        let call = Call {
            target: CallTarget::Free(1),
            arg: None,
        };
        assert!(materialized_accept_any_root(
            &chain(&[NewD, HD, call, TD, HD, MeasD]),
            &ma
        ));
        // OutOfScope is a stage-1a dead end even if odd would follow.
        assert!(!materialized_accept_any_root(
            &chain(&[NewD, HD, TD, OutOfScope, HD, MeasD]),
            &ma
        ));
        // Effects before allocation are unrealizable in-summary.
        assert!(!materialized_accept_any_root(
            &chain(&[HD, TD, HD, MeasD]),
            &ma
        ));
        // A second NewD on one lineage path is unrealizable.
        assert!(!materialized_accept_any_root(
            &chain(&[NewD, MeasD, NewD, HD, TD, HD, MeasD]),
            &ma
        ));
    }

    #[test]
    fn canon_laws() {
        use Label::*;
        let sandwich = chain(&[NewD, HD, TD, HD, MeasD]);
        // Idempotence.
        let c = sandwich.canon();
        assert_eq!(c, c.canon());
        // Congruence: a machine with a duplicated parallel branch is
        // bisimilar to the chain and must canonicalize byte-equal.
        let mut dup = sandwich.clone();
        let base = dup.node_count;
        dup.node_count += 4;
        dup.edges.extend([
            (0, NewD, base),
            (base, HD, base + 1),
            (base + 1, TD, base + 2),
            (base + 2, HD, base + 3),
            (base + 3, MeasD, 5),
        ]);
        assert_eq!(dup.canon(), sandwich.canon());
        // Unreachable garbage is dropped.
        let mut junk = sandwich.clone();
        junk.node_count += 2;
        junk.edges.push((base, OutOfScope, base + 1));
        assert_eq!(junk.canon(), sandwich.canon());
    }

    #[test]
    fn canon_preserves_port_structure() {
        use Label::*;
        // Two one-state machines whose entries return identically,
        // but one exposes a port (an apply target). They must NOT
        // canonicalize equal (the λx.x vs λx.HD;x defect class:
        // ports are semantic).
        let ret = RetOut {
            head: Head::Handle { role: Role::Other },
            rel: CapRel::PURE,
        };
        let plain = Summary {
            node_count: 2,
            edges: vec![(0, ret, 1)],
            entry: 0,
            ports: vec![],
        };
        let ported = Summary {
            node_count: 2,
            edges: vec![(0, ret, 1)],
            entry: 0,
            ports: vec![1],
        };
        assert_ne!(plain.canon(), ported.canon());
        // And machines differing only in WHICH head color they
        // return stay distinct.
        let lam0 = Summary {
            node_count: 2,
            edges: vec![(
                0,
                RetOut {
                    head: Head::Lam { apply: 0 },
                    rel: CapRel::PURE,
                },
                1,
            )],
            entry: 0,
            ports: vec![1],
        };
        let neut = Summary {
            node_count: 2,
            edges: vec![(
                0,
                RetOut {
                    head: Head::Neutral { spine: None },
                    rel: CapRel::PURE,
                },
                1,
            )],
            entry: 0,
            ports: vec![1],
        };
        assert_ne!(lam0.canon(), neut.canon());
    }

    #[test]
    fn var_lam_transfers_are_sane() {
        // var: one Call, one RetIn/RetOut pair per branch letter.
        let v = var_ref(1);
        assert_eq!(v, v.canon());
        let calls = v
            .edges
            .iter()
            .filter(|(_, l, _)| matches!(l, Label::Call { .. }))
            .count();
        assert_eq!(calls, 1);
        let ret_ins = v
            .edges
            .iter()
            .filter(|(_, l, _)| matches!(l, Label::RetIn { .. }))
            .count();
        assert_eq!(ret_ins, ret_in_branches().len());
        // λx.x: the body's Free(1) is rebased to Formal(p).
        let id = lam_ref(&var_ref(1));
        assert!(id.edges.iter().any(|(_, l, _)| matches!(
            l,
            Label::Call {
                target: CallTarget::Formal(_),
                ..
            }
        )));
        assert!(!id.edges.iter().any(|(_, l, _)| matches!(
            l,
            Label::Call {
                target: CallTarget::Free(_),
                ..
            }
        )));
        // λ.(2): an ambient reference survives rebased down.
        let k_ish = lam_ref(&var_ref(2));
        assert!(k_ish.edges.iter().any(|(_, l, _)| matches!(
            l,
            Label::Call {
                target: CallTarget::Free(1),
                ..
            }
        )));
        // Nested: λλ.2 — the outer lambda's formal, seen from the
        // inner body, is Free(1) after one rebase, then Formal at
        // the second.
        let k = lam_ref(&lam_ref(&var_ref(2)));
        assert!(!k.edges.iter().any(|(_, l, _)| matches!(
            l,
            Label::Call {
                target: CallTarget::Free(_),
                ..
            }
        )));
    }

    use crate::blc::{app, lam, var, Term};

    fn wire_term(src: &str) -> Term {
        crate::blc::wire::parse_all(src).expect("closed wire")
    }

    /// Nest λ⁵ signature binders around a body.
    fn sig5(body: Term) -> Term {
        lam(lam(lam(lam(lam(body)))))
    }

    /// Gate: the tightness anchor. witness45's sandwich must be
    /// abstractly accepted through the full apply pipeline, and the
    /// 28-bit cnot witness must NOT be (out of scope, not odd).
    #[test]
    fn gate_witness45_accepts_cnot28_does_not() {
        let w45 = wire_term("000000000001111100111111001100111111001111010");
        let s = term_summary(&w45).expect("compose");
        assert_eq!(closed_accepts(&s), Ok(true), "witness45 must accept");
        let c28 = wire_term("0000000001011001110100111010");
        let s = term_summary(&c28).expect("compose");
        assert_eq!(closed_accepts(&s), Ok(false), "cnot28 must not accept");
    }

    /// Gate 1: λx.x and λx.(f x) have distinct apply-port structure.
    #[test]
    fn gate_distinct_apply_ports() {
        let id = lam_ref(&var_ref(1));
        let effectful = lam_ref(&app_ref(&var_ref(2), &var_ref(1)).expect("compose"));
        assert_ne!(id.canon(), effectful.canon());
        for s in [&id, &effectful] {
            assert!(!s.ports.is_empty(), "lambda summaries expose apply ports");
        }
    }

    /// Gate 5: the nested-binder counterexamples. Selecting the
    /// second argument evaluates the sandwich thunk; selecting the
    /// first (K discards) must not — and under call-by-name the
    /// unused thunk is never entered.
    #[test]
    fn gate_nested_binders_select_correctly() {
        // Sandwich body at signature depth 5: meas(h(t(h(new t)))).
        let sandwich = || {
            app(
                var(4),
                app(var(5), app(var(1), app(var(5), app(var(3), var(1))))),
            )
        };
        let sel2 = lam(lam(var(1)));
        let sel1 = lam(lam(var(2)));
        // ((λλ.1) t) SANDWICH — selects the sandwich: accepts.
        let p = sig5(app(app(sel2.clone(), var(1)), sandwich()));
        let s = term_summary(&p).expect("compose");
        assert_eq!(closed_accepts(&s), Ok(true), "inner selection broken");
        // ((λλ.2) t) SANDWICH — K discards the sandwich: rejects.
        let p = sig5(app(app(sel1.clone(), var(1)), sandwich()));
        let s = term_summary(&p).expect("compose");
        assert_eq!(closed_accepts(&s), Ok(false), "outer selection broken");
        // ((λλ.2) SANDWICH) t — K keeps the sandwich: accepts.
        let p = sig5(app(app(sel1, sandwich()), var(1)));
        let s = term_summary(&p).expect("compose");
        assert_eq!(closed_accepts(&s), Ok(true), "kept-thunk selection broken");
        // ((λλ.1) SANDWICH) t — discards the sandwich: rejects.
        let p = sig5(app(app(sel2, sandwich()), var(1)));
        let s = term_summary(&p).expect("compose");
        assert_eq!(closed_accepts(&s), Ok(false), "discarded-thunk leaked");
    }

    /// Gates 6 + 9: a surviving lambda's body is explored under a
    /// rigid formal (NF descent), and an unapplied latent apply port
    /// is never independently accepted by the closed query — while
    /// the latent query deliberately accepts it.
    #[test]
    fn gate_rigid_descent_vs_latent_port() {
        let ma = MaskAutomaton::build();
        // λ⁵.λx. meas(h(t(h(new t)))) — sandwich under a surviving
        // binder, no x dependence: descent must fire it.
        let under = sig5(lam(app(
            var(5),
            app(var(6), app(var(2), app(var(6), app(var(4), var(2))))),
        )));
        let s = term_summary(&under).expect("compose");
        assert_eq!(closed_accepts(&s), Ok(true), "NF descent lost the body");
        // λ⁵.λx. meas(h(t(h x))) — the sandwich needs a HANDLE for x;
        // under the rigid formal it is stuck neutral: closed reject,
        // latent accept (the deliberately loose any-context query).
        let latent = sig5(lam(app(
            var(5),
            app(var(6), app(var(2), app(var(6), var(1)))),
        )));
        let s = term_summary(&latent).expect("compose");
        assert_eq!(
            closed_accepts(&s),
            Ok(false),
            "rigid formal treated as handle"
        );
        // Under the ★ fan, ambient effects are not materialized in
        // open summaries, so the latent query no longer accepts here.
        // The closed rejection above is the required invariant.
        assert!(
            !materialized_accept_any_root(&s, &ma),
            "no materialized effect path should exist in the open summary"
        );
    }

    /// Gate 7: species error before the body — h applied to a lambda
    /// dies without exploring the lambda's (odd) body.
    #[test]
    fn gate_species_error_before_body() {
        // λ⁵. h (λx. meas(h(t(h(new t)))))
        let p = sig5(app(
            var(5),
            lam(app(
                var(5),
                app(var(6), app(var(2), app(var(6), app(var(4), var(2))))),
            )),
        ));
        let s = term_summary(&p).expect("compose");
        assert_eq!(
            closed_accepts(&s),
            Ok(false),
            "body explored past species error"
        );
    }

    /// Gate 8: new discards its argument unevaluated — an odd
    /// sandwich inside the discarded thunk must not fire.
    #[test]
    fn gate_new_discards_argument() {
        // λ⁵. meas(new(SANDWICH)) — the discarded thunk is the only
        // odd source; measuring the fresh |0⟩ is even.
        let sandwich = app(
            var(4),
            app(var(5), app(var(1), app(var(5), app(var(3), var(1))))),
        );
        let p = sig5(app(var(4), app(var(3), sandwich)));
        let s = term_summary(&p).expect("compose");
        assert_eq!(closed_accepts(&s), Ok(false), "new evaluated its argument");
    }

    /// S1 differential on the small closed population: every program
    /// with a concrete cnot-free Galois-odd leaf must be abstractly
    /// accepted. Also counts abstract looseness (accepts with no
    /// concrete odd leaf) — reported, not asserted.
    #[test]
    fn small_population_agreement_vs_qeval() {
        use crate::blc::enumerate::for_each_closed;
        use crate::lab::odd::{replay, Verdict};
        use crate::quantum::reference as qeval;
        use crate::quantum::scalar::radical_parts;
        use crate::quantum::sig::FROZEN;
        use crate::quantum::Budget as QBudget;
        let budget = QBudget {
            beta: 128,
            trans: 1 << 14,
            ..QBudget::default()
        };
        let (mut programs, mut concrete_odd, mut abstract_odd, mut loose, mut aborts) =
            (0u64, 0u64, 0u64, 0u64, 0u64);
        for n in 4..=22 {
            for_each_closed(n, &mut |enc, len| {
                programs += 1;
                let mut bits = (0..len).rev().map(|i| enc >> i & 1 == 1);
                let p = crate::blc::wire::parse_prefix(&mut bits).expect("enumerated term parses");
                let leaves = qeval::run_traced(qeval::apply_signature(&p, &FROZEN), &budget);
                let mut odd = false;
                for (leaf, trace) in &leaves {
                    let Some(m) = leaf.mass else { continue };
                    let (_, (sa, _)) = radical_parts(m.reduce());
                    if sa != 0 && replay(trace) == Ok(Verdict::MayOdd) {
                        odd = true;
                    }
                }
                let s = match term_summary(&p) {
                    Ok(s) => s,
                    Err(_) => {
                        aborts += 1;
                        return;
                    }
                };
                match closed_accepts(&s) {
                    Ok(acc) => {
                        if odd {
                            concrete_odd += 1;
                            assert!(
                                acc,
                                "S1 violation: concrete odd leaf not abstractly accepted"
                            );
                        }
                        if acc {
                            abstract_odd += 1;
                            if !odd {
                                loose += 1;
                            }
                        }
                    }
                    Err(_) => {
                        // An abort is a ⊤ cell (conservative accept).
                        // S1 tolerates it ONLY on concretely non-odd
                        // programs; the known ⊤ family ≤22 is the
                        // Ω-style self-appliers, whose captured-env
                        // chains deepen without bound.
                        assert!(!odd, "S1 violation: concretely odd program aborted");
                        aborts += 1;
                    }
                }
            });
        }
        // ≤22 concretely has zero MayOdd (odd.rs battery), so the
        // assertion above is vacuous here unless the engine changes;
        // what this run really measures is looseness and stability.
        assert_eq!(
            concrete_odd, 0,
            "small population unexpectedly has odd leaves"
        );
        // Record the shape in the test log.
        eprintln!(
            "small-agreement: {programs} programs, abstract-accepts {abstract_odd} \
             (loose {loose}), top-cells {aborts}"
        );
    }
}

/// Hand-run instruments: growth traces, stage traces, and the abort
/// census. All `#[ignore]`d — they print, they do not assert, and
/// they are the only callers of `nf_descend`. Run one with
/// `cargo test --release --all-features -- --ignored <name> --nocapture`.
#[cfg(test)]
mod instruments {
    use super::*;
    use crate::blc::Term;

    fn stats(t: &Term, depth: usize) -> Result<Summary, Abort> {
        let s = match t {
            Term::Var(i) => var_ref(*i as u8),
            Term::Lam(b) => lam_ref(&stats(b, depth + 1)?),
            Term::App(f, a) => {
                let fs = stats(f, depth + 1)?;
                let as_ = stats(a, depth + 1)?;
                app_ref(&fs, &as_)?
            }
        };
        eprintln!(
            "{:indent$}{} -> nodes {} edges {} ports {}",
            "",
            match t {
                Term::Var(i) => format!("var {i}"),
                Term::Lam(_) => "lam".into(),
                Term::App(..) => "app".into(),
            },
            s.node_count,
            s.edges.len(),
            s.ports.len(),
            indent = depth * 2
        );
        Ok(s)
    }

    #[test]
    #[ignore]
    fn w45_growth_trace() {
        let w45 =
            crate::blc::wire::parse_all("000000000001111100111111001100111111001111010").unwrap();
        match stats(&w45, 0) {
            Ok(s) => eprintln!("FINAL: nodes {} ports {}", s.node_count, s.ports.len()),
            Err(e) => eprintln!("ABORT: {e:?}"),
        }
    }

    #[test]
    #[ignore]
    fn w45_stage_trace() {
        let ma = mask_automaton();
        let w45 =
            crate::blc::wire::parse_all("000000000001111100111111001100111111001111010").unwrap();
        let mut g = term_summary(&w45).unwrap();
        for which in [Which::H, Which::Meas, Which::New, Which::Cnot, Which::T] {
            g = app_ref(&g, &prim_summary(which)).unwrap();
            let effs: Vec<&str> = [
                (Label::NewD, "NewD"),
                (Label::HD, "HD"),
                (Label::TD, "TD"),
                (Label::MeasD, "MeasD"),
            ]
            .iter()
            .filter(|(l, _)| g.edges.iter().any(|(_, e, _)| e == l))
            .map(|&(_, n)| n)
            .collect();
            eprintln!(
                "after {which:?}: nodes {} edges {} ports {} effects {:?} accept {}",
                g.node_count,
                g.edges.len(),
                g.ports.len(),
                effs,
                accept_product(&g, ma, &[g.entry])
            );
        }
        for i in 0..3 {
            g = nf_descend(&g).unwrap();
            eprintln!(
                "descend {i}: nodes {} accept {}",
                g.node_count,
                accept_product(&g, ma, &[g.entry])
            );
        }
    }

    #[test]
    #[ignore]
    fn find_aborting_wires() {
        use crate::blc::enumerate::for_each_closed;
        let mut shown = 0;
        for n in 14..=22 {
            for_each_closed(n, &mut |enc, len| {
                if shown >= 14 {
                    return;
                }
                let mut bits = (0..len).rev().map(|i| enc >> i & 1 == 1);
                let p = crate::blc::wire::parse_prefix(&mut bits).expect("parses");
                let wire: String = (0..len)
                    .rev()
                    .map(|i| if enc >> i & 1 == 1 { '1' } else { '0' })
                    .collect();
                match term_summary(&p) {
                    Err(e) => {
                        eprintln!("build-abort {e:?} n={n} {wire}");
                        shown += 1;
                    }
                    Ok(s) => {
                        if let Err(e) = closed_accepts(&s) {
                            eprintln!("closed-abort {e:?} n={n} {wire}");
                            shown += 1;
                        }
                    }
                }
            });
        }
        eprintln!("done");
    }
}
