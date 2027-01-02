//! Escalation engine: a faithful port of the `nf`/`normalForm` reducer in
//! Tromp's ref/AIT/BB/BB.lhs — normal-order reduction instrumented with the
//! syntactic divergence oracle (`oracle::no_nf`) at every application and
//! redex-history loop detection (his PHT), with its capacity accounting:
//! each recorded redex charges its own BLC bit-size against a budget.
//!
//! One deliberate deviation from BB.lhs: his `Maybe` conflates proven
//! divergence with budget exhaustion; we separate `Diverge` (oracle hit or
//! redex reoccurrence — proven) from `Unknown` (capacity exhausted).
//!
//! His `simplify` argument-preprocessing IS ported: it canonicalizes
//! arguments (inlining variable/affine arguments, collapsing applications
//! of identity, ⊥-ing arguments of erasing functions), which is what lets
//! the redex history catch loops whose redexes otherwise grow a fresh
//! wrapper each cycle — e.g. (λx. x x)(λx. x (I x)), where simplify
//! collapses I W' back to W' and the history key recurs exactly.
//! β-inlining inside simplify distorts step counts, which is why the
//! escalation engine never reports canonical counts (the census recovers
//! them with a KN re-run).
//!
//! History semantics preserved exactly: membership is checked against the
//! pre-insert set; the set (not the capacity) resets when switching from
//! strong to weak reduction (the BB.lhs:89 counterexample); the whole redex
//! is matched in the β case, its function part alone in the rigid case;
//! keys are `bot_free`'d (free variables collapsed to ⊥ — detection modulo
//! free variables).
//!
//! Only ~0.3% of closed terms ever reach this engine, so it favors
//! fidelity over speed — but the *representation* is optimized: every
//! Lam/App node caches `Meta { bits, hash, max-free, node counts, ⊥ }`
//! computed O(1) at construction, so bit-size accounting, history-set
//! hashing, closedness checks, and ⊥-detection are all O(1) instead of
//! per-call tree walks (walks that were exponential on Rc-shared
//! structures, which substitution creates via argument sharing).
//!
//! METER PARITY INVARIANT: traversal helpers (`shift`, `subst`,
//! `bot_free`, `simplify`, `simp_e`, `simp_i`) short-circuit on subtrees
//! the cached max-free index proves untouched, returning an Rc share —
//! but each skip charges the shared work meter *exactly* what the
//! pre-sharing engine's walk charged (one unit per Lam/App constructed,
//! computable O(1) from cached counts; `subst` also bills the per-binder
//! `shift` of its argument: nodes(t) + lams(t)·nodes(s)). Executed slow
//! paths charge identically by construction. The meter therefore reaches
//! every `work_exhausted` check site with the same value the unshared
//! walk produces, and all verdicts — including which resource dies first — are
//! bit-identical. (Sole theoretical exception: logical sizes past u64
//! saturate and charge i64::MAX, where an unshared walk would grind
//! unboundedly; no census term reaches that regime.)

use crate::classical::oracle::{no_nf_work, LView, NV};
use std::rc::Rc;

/// Term with ⊥, mirroring BB.lhs's `L`. 1-based de Bruijn. `Var`/`Bot`
/// are unboxed; `Lam`/`App` are Rc-shared nodes carrying cached metadata.
#[derive(Clone, Debug)]
pub enum LTerm {
    Var(u32),
    Lam(Rc<LamN>),
    App(Rc<AppN>),
    Bot,
}

/// A λ node. Fields are private: the body is reachable only through the
/// engine's own traversals and its bit emitter, so no caller can build an
/// `LTerm` whose cached (private) `Meta` disagrees with its shape.
#[derive(Debug)]
pub struct LamN {
    b: LTerm,
    m: Meta,
}

/// An application node; private for the same reason as [`LamN`].
#[derive(Debug)]
pub struct AppN {
    f: LTerm,
    a: LTerm,
    m: Meta,
}

/// Per-node cached facts, O(1)-composed from children at construction.
#[derive(Clone, Copy, Debug)]
struct Meta {
    /// BLC bit-size (⊥ counts 1, as in BB.lhs). Logical (sharing-blind).
    bits: u64,
    /// Structural hash; equal terms always hash equal.
    hash: u64,
    /// Largest free de Bruijn index (0 = closed).
    mf: u32,
    /// Lam-node count (logical).
    lams: u64,
    /// App-node count (logical).
    apps: u64,
    /// Contains ⊥ anywhere.
    bot: bool,
    /// Contains any syntactic β-redex `App(Lam _, _)` anywhere.
    has_redex: bool,
}

use LTerm::*;

impl LView for &LTerm {
    fn node(self) -> NV<Self> {
        match self {
            Var(n) => NV::Var(*n),
            Lam(x) => NV::Lam(&x.b),
            App(x) => NV::App(&x.f, &x.a),
            Bot => NV::Bot,
        }
    }
}

/// splitmix64 finalizer: the avalanche step behind [`LTerm`]'s
/// structural hash. Public because the `blam` census (a separate bin
/// crate) builds its memo `BuildHasher` out of it rather than growing a
/// second mixer with the same job. Not a stable-output guarantee:
/// nothing persists its results, so the constants may change.
pub fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}
const H_VAR: u64 = 0x517C_C1B7_2722_0A95;
const H_LAM: u64 = 0xA5A5_5A5A_C100_11EB;
const H_APP: u64 = 0x0DD1_CAFE_0DD1_CAFE;
const H_BOT: u64 = 0xB07B_07B0_7B07_B07B;

impl LTerm {
    /// BLC bit-size; ⊥ counts 1, as in BB.lhs. O(1).
    pub fn bit_size(&self) -> u64 {
        match self {
            Var(n) => *n as u64 + 1,
            Lam(x) => x.m.bits,
            App(x) => x.m.bits,
            Bot => 1,
        }
    }

    fn hash64(&self) -> u64 {
        match self {
            Var(n) => mix(H_VAR ^ *n as u64),
            Lam(x) => x.m.hash,
            App(x) => x.m.hash,
            Bot => H_BOT,
        }
    }

    /// Largest free de Bruijn index (0 = closed). O(1).
    fn mf(&self) -> u32 {
        match self {
            Var(n) => *n,
            Lam(x) => x.m.mf,
            App(x) => x.m.mf,
            Bot => 0,
        }
    }

    /// (lams, apps) — logical constructor counts. O(1).
    fn counts(&self) -> (u64, u64) {
        match self {
            Var(_) | Bot => (0, 0),
            Lam(x) => (x.m.lams, x.m.apps),
            App(x) => (x.m.lams, x.m.apps),
        }
    }

    /// Lam+App node count: exactly the work the unshared walk charges to
    /// rebuild this subtree. O(1).
    #[cfg(test)]
    #[allow(dead_code)]
    fn nodes_la(&self) -> u64 {
        let (l, a) = self.counts();
        l.saturating_add(a)
    }

    fn has_bot(&self) -> bool {
        match self {
            Var(_) => false,
            Lam(x) => x.m.bot,
            App(x) => x.m.bot,
            Bot => true,
        }
    }

    pub fn from_term(t: &crate::blc::term::Term) -> LTerm {
        use crate::blc::Term;
        match t {
            Term::Var(n) => Var(*n),
            Term::Lam(b) => lam(LTerm::from_term(b)),
            Term::App(f, a) => app(LTerm::from_term(f), LTerm::from_term(a)),
        }
    }

    /// Import the subterm at `id` from a KN [`Pool`](crate::classical::machine::Pool).
    /// The one converter for every ladder driver: census, solomonoff, and
    /// the slot search each carried a private copy of this walk.
    pub fn from_pool(pool: &crate::classical::machine::Pool, id: u32) -> LTerm {
        use crate::classical::machine::Node;
        match pool.node(id) {
            Node::Var(n) => Var(n),
            Node::Lam(b) => lam(LTerm::from_pool(pool, b)),
            Node::App(f, a) => app(LTerm::from_pool(pool, f), LTerm::from_pool(pool, a)),
        }
    }
}

/// Stream a closed, ⊥-free `LTerm` as BLC bits into a
/// [`Sink`](crate::classical::machine::Sink) — the inverse of
/// [`LTerm::from_pool`], and the one emitter for every consumer (the
/// redloop probe's re-decode, and solomonoff's packed normal-form key).
///
/// Panics on ⊥: every call site holds either a normal form or a closed
/// probe subject, both ⊥-free by construction.
#[cfg(test)]
pub(crate) fn emit_bits<S: crate::classical::machine::Sink>(t: &LTerm, sink: &mut S) {
    match t {
        Var(n) => sink.var(*n),
        Lam(x) => {
            sink.zero();
            sink.zero();
            emit_bits(&x.b, sink);
        }
        App(x) => {
            sink.zero();
            sink.one();
            emit_bits(&x.f, sink);
            emit_bits(&x.a, sink);
        }
        Bot => unreachable!("emit_bits on a term containing ⊥"),
    }
}

// Equality: ptr-share and cached hash/bits as fast paths, structural
// descent as ground truth (the caches are negative filters only, so a
// hash collision costs time, never correctness).
impl PartialEq for LTerm {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Var(a), Var(b)) => a == b,
            (Bot, Bot) => true,
            (Lam(x), Lam(y)) => {
                Rc::ptr_eq(x, y) || (x.m.hash == y.m.hash && x.m.bits == y.m.bits && x.b == y.b)
            }
            (App(x), App(y)) => {
                Rc::ptr_eq(x, y)
                    || (x.m.hash == y.m.hash && x.m.bits == y.m.bits && x.f == y.f && x.a == y.a)
            }
            _ => false,
        }
    }
}
impl Eq for LTerm {}

impl std::hash::Hash for LTerm {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash64());
    }
}

// =========================================================================
// Arena-backed internal escalation engine (zero Rc malloc/drop, stack-
// disciplined mutable Hist replacing im_rc::HashSet, and local &mut i64
// work meter instead of per-node TLS lookups).
// =========================================================================

/// Compact 4-byte handle for internal escalation terms.
///
/// Encoding:
/// - `u32::MAX` (`E_BOT`): `⊥`
/// - `u32::MAX - 1` (`E_EMPTY`): empty slot sentinel in [`FlatHist`]
/// - bit 31 set (`E_VAR_BIT | n`, `n < 0x7FFF_FFFE`): inline `Var(n)`
/// - bit 31 clear (`idx < 0x8000_0000`): index into [`Arena::nodes`]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EId(u32);

const E_BOT: EId = EId(u32::MAX);
const E_EMPTY: EId = EId(u32::MAX - 1);
const E_VAR_BIT: u32 = 1 << 31;

impl EId {
    #[inline(always)]
    fn var(n: u32) -> Self {
        debug_assert!(n < (E_VAR_BIT - 2));
        EId(E_VAR_BIT | n)
    }

    #[inline(always)]
    fn is_node(self) -> bool {
        self.0 < E_VAR_BIT
    }

    #[inline(always)]
    fn is_var(self) -> bool {
        self.0 >= E_VAR_BIT && self.0 < E_EMPTY.0
    }

    #[inline(always)]
    fn var_idx(self) -> u32 {
        self.0 & !E_VAR_BIT
    }
}

/// Compact 48-byte arena node: `b == E_EMPTY` encodes `Lam(a)`,
/// otherwise `App(a, b)`.
#[derive(Clone, Copy, Debug)]
struct ENode {
    a: EId,
    b: EId,
    m: Meta,
}

impl ENode {
    #[inline(always)]
    fn is_lam(&self) -> bool {
        self.b == E_EMPTY
    }
}

#[derive(Default)]
struct Arena {
    nodes: Vec<ENode>,
}

impl Arena {
    #[inline(always)]
    fn node(&self, id: EId) -> &ENode {
        &self.nodes[id.0 as usize]
    }

    #[inline(always)]
    fn bit_size(&self, id: EId) -> u64 {
        if id.is_node() {
            self.node(id).m.bits
        } else if id == E_BOT {
            1
        } else {
            id.var_idx() as u64 + 1
        }
    }

    #[inline(always)]
    fn hash64(&self, id: EId) -> u64 {
        if id.is_node() {
            self.node(id).m.hash
        } else if id == E_BOT {
            H_BOT
        } else {
            mix(H_VAR ^ id.var_idx() as u64)
        }
    }

    #[inline(always)]
    fn mf(&self, id: EId) -> u32 {
        if id.is_node() {
            self.node(id).m.mf
        } else if id == E_BOT {
            0
        } else {
            id.var_idx()
        }
    }

    #[inline(always)]
    fn counts(&self, id: EId) -> (u64, u64) {
        if id.is_node() {
            let m = &self.node(id).m;
            (m.lams, m.apps)
        } else {
            (0, 0)
        }
    }

    #[inline(always)]
    fn nodes_la(&self, id: EId) -> u64 {
        let (l, a) = self.counts(id);
        l.saturating_add(a)
    }

    #[inline(always)]
    fn has_bot(&self, id: EId) -> bool {
        if id.is_node() {
            self.node(id).m.bot
        } else {
            id == E_BOT
        }
    }

    #[inline(always)]
    fn has_redex(&self, id: EId) -> bool {
        if id.is_node() {
            self.node(id).m.has_redex
        } else {
            false
        }
    }

    /// Fetch `(Meta, is_lam)` for any `EId` in a single lookup.
    #[inline(always)]
    fn meta_of(&self, id: EId) -> (Meta, bool) {
        if id.is_node() {
            let n = self.node(id);
            (n.m, n.is_lam())
        } else if id == E_BOT {
            (
                Meta {
                    bits: 1,
                    hash: H_BOT,
                    mf: 0,
                    lams: 0,
                    apps: 0,
                    bot: true,
                    has_redex: false,
                },
                false,
            )
        } else {
            let v = id.var_idx();
            (
                Meta {
                    bits: v as u64 + 1,
                    hash: mix(H_VAR ^ v as u64),
                    mf: v,
                    lams: 0,
                    apps: 0,
                    bot: false,
                    has_redex: false,
                },
                false,
            )
        }
    }

    fn eq(&self, a: EId, b: EId) -> bool {
        if a == b {
            return true;
        }
        if !a.is_node() || !b.is_node() {
            return false;
        }
        let na = self.node(a);
        let nb = self.node(b);
        if na.m.hash != nb.m.hash || na.m.bits != nb.m.bits || na.is_lam() != nb.is_lam() {
            return false;
        }
        if na.is_lam() {
            self.eq(na.a, nb.a)
        } else {
            self.eq(na.a, nb.a) && self.eq(na.b, nb.b)
        }
    }

    #[inline(always)]
    fn push_lam(&mut self, t: EId) -> EId {
        let (tm, _) = self.meta_of(t);
        let m = Meta {
            bits: 2u64.saturating_add(tm.bits),
            hash: mix(tm.hash ^ H_LAM),
            mf: tm.mf.saturating_sub(1),
            lams: tm.lams.saturating_add(1),
            apps: tm.apps,
            bot: tm.bot,
            has_redex: tm.has_redex,
        };
        let id = EId(self.nodes.len() as u32);
        self.nodes.push(ENode {
            a: t,
            b: E_EMPTY,
            m,
        });
        id
    }

    #[inline(always)]
    fn push_app(&mut self, f: EId, a: EId) -> EId {
        let (fm, f_is_lam) = self.meta_of(f);
        let (am, _) = self.meta_of(a);
        let m = Meta {
            bits: 2u64.saturating_add(fm.bits).saturating_add(am.bits),
            hash: mix(fm.hash.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ am.hash ^ H_APP),
            mf: fm.mf.max(am.mf),
            lams: fm.lams.saturating_add(am.lams),
            apps: fm.apps.saturating_add(am.apps).saturating_add(1),
            bot: fm.bot || am.bot,
            has_redex: f_is_lam || fm.has_redex || am.has_redex,
        };
        let id = EId(self.nodes.len() as u32);
        self.nodes.push(ENode { a: f, b: a, m });
        id
    }

    fn import_lterm(&mut self, t: &LTerm) -> EId {
        match t {
            Var(n) => EId::var(*n),
            Bot => E_BOT,
            Lam(x) => {
                let b = self.import_lterm(&x.b);
                self.push_lam(b)
            }
            App(x) => {
                let f = self.import_lterm(&x.f);
                let a = self.import_lterm(&x.a);
                self.push_app(f, a)
            }
        }
    }

    fn import_pool(&mut self, pool: &crate::classical::machine::Pool, id: u32) -> EId {
        use crate::classical::machine::Node;
        match pool.node(id) {
            Node::Var(n) => EId::var(n),
            Node::Lam(b) => {
                let b = self.import_pool(pool, b);
                self.push_lam(b)
            }
            Node::App(f, a) => {
                let f = self.import_pool(pool, f);
                let a = self.import_pool(pool, a);
                self.push_app(f, a)
            }
        }
    }

    fn export_lterm(&self, id: EId) -> LTerm {
        if id == E_BOT {
            return Bot;
        }
        if id.is_var() {
            return Var(id.var_idx());
        }
        let n = self.node(id);
        if n.is_lam() {
            Lam(Rc::new(LamN {
                b: self.export_lterm(n.a),
                m: n.m,
            }))
        } else {
            App(Rc::new(AppN {
                f: self.export_lterm(n.a),
                a: self.export_lterm(n.b),
                m: n.m,
            }))
        }
    }

    fn emit_to_pool_memo(
        &self,
        id: EId,
        pool: &mut crate::classical::machine::Pool,
        gen: u32,
        memo: &mut [(u32, EId, u32)],
    ) -> u32 {
        use crate::classical::machine::Node;
        if id.is_var() {
            return pool.push(Node::Var(id.var_idx()));
        }
        debug_assert!(id.is_node(), "emit_to_pool on ⊥");
        let slot = (id.0 as usize) & (memo.len() - 1);
        let (mg, me, mp) = memo[slot];
        if mg == gen && me == id {
            return mp;
        }
        let n = self.node(id);
        let pid = if n.is_lam() {
            let b = self.emit_to_pool_memo(n.a, pool, gen, memo);
            pool.push(Node::Lam(b))
        } else {
            let f = self.emit_to_pool_memo(n.a, pool, gen, memo);
            let a = self.emit_to_pool_memo(n.b, pool, gen, memo);
            pool.push(Node::App(f, a))
        };
        memo[slot] = (gen, id, pid);
        pid
    }
}

impl LView for (&Arena, EId) {
    #[inline(always)]
    fn node(self) -> NV<Self> {
        let (arena, id) = self;
        if id.is_node() {
            let n = arena.node(id);
            if n.is_lam() {
                NV::Lam((arena, n.a))
            } else {
                NV::App((arena, n.a), (arena, n.b))
            }
        } else if id == E_BOT {
            NV::Bot
        } else {
            NV::Var(id.var_idx())
        }
    }
}

/// Tombstone-free open-addressed hash set of [`EId`]s with O(1) backward-shift
/// undo, replacing `im_rc::HashSet` on the strictly stack-disciplined redex
/// history in `bb_nf`.
struct FlatHist {
    slots: Vec<(u64, EId)>,
    len: usize,
}

impl FlatHist {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            len: 0,
        }
    }

    #[inline(always)]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn clear(&mut self) {
        if self.len != 0 {
            self.slots.fill((0, E_EMPTY));
            self.len = 0;
        }
    }

    fn shrink_if_huge(&mut self) {
        if self.slots.capacity() > 4096 {
            self.slots = Vec::new();
            self.len = 0;
        } else {
            self.clear();
        }
    }

    fn grow(&mut self) {
        let new_cap = if self.slots.is_empty() {
            16
        } else {
            self.slots.len() * 2
        };
        let mask = new_cap - 1;
        let mut next = vec![(0u64, E_EMPTY); new_cap];
        for &(h, id) in &self.slots {
            if id != E_EMPTY {
                let mut i = (h as usize) & mask;
                while next[i].1 != E_EMPTY {
                    i = (i + 1) & mask;
                }
                next[i] = (h, id);
            }
        }
        self.slots = next;
    }

    #[inline]
    fn contains(&self, arena: &Arena, id: EId) -> bool {
        if self.len == 0 {
            return false;
        }
        let h = arena.hash64(id);
        let mask = self.slots.len() - 1;
        let mut i = (h as usize) & mask;
        loop {
            let (sh, sid) = self.slots[i];
            if sid == E_EMPTY {
                return false;
            }
            if sh == h && arena.eq(sid, id) {
                return true;
            }
            i = (i + 1) & mask;
        }
    }

    /// Returns `true` if `id` was newly inserted (so the caller must undo it).
    #[inline]
    fn insert(&mut self, arena: &Arena, id: EId) -> bool {
        if (self.len + 1) * 3 > self.slots.len() * 2 {
            self.grow();
        }
        let h = arena.hash64(id);
        let mask = self.slots.len() - 1;
        let mut i = (h as usize) & mask;
        loop {
            let (sh, sid) = self.slots[i];
            if sid == E_EMPTY {
                self.slots[i] = (h, id);
                self.len += 1;
                return true;
            }
            if sh == h && arena.eq(sid, id) {
                return false;
            }
            i = (i + 1) & mask;
        }
    }

    #[inline]
    fn remove(&mut self, arena: &Arena, id: EId) {
        let h = arena.hash64(id);
        let mask = self.slots.len() - 1;
        let mut i = (h as usize) & mask;
        loop {
            let (sh, sid) = self.slots[i];
            if sid == E_EMPTY {
                return;
            }
            if sh == h && arena.eq(sid, id) {
                break;
            }
            i = (i + 1) & mask;
        }
        self.len -= 1;
        let mut hole = i;
        loop {
            i = (i + 1) & mask;
            let (sh, sid) = self.slots[i];
            if sid == E_EMPTY {
                self.slots[hole] = (0, E_EMPTY);
                return;
            }
            let ideal = (sh as usize) & mask;
            if hole.wrapping_sub(ideal) & mask < i.wrapping_sub(ideal) & mask {
                self.slots[hole] = (sh, sid);
                hole = i;
            }
        }
    }
}

struct EscCtx {
    arena: Arena,
    hists: Vec<FlatHist>,
    work: i64,
}

impl EscCtx {
    fn new() -> Self {
        Self {
            arena: Arena::default(),
            hists: vec![FlatHist::new()],
            work: i64::MAX,
        }
    }

    fn reset(&mut self) {
        if self.arena.nodes.capacity() > (1 << 20) {
            self.arena.nodes = Vec::with_capacity(4096);
        } else {
            self.arena.nodes.clear();
        }
        for h in &mut self.hists {
            h.shrink_if_huge();
        }
        if self.hists.len() > 32 {
            self.hists.truncate(32);
        }
        self.work = i64::MAX;
    }

    #[inline(always)]
    fn charge(&mut self, n: u64) {
        self.work = self
            .work
            .saturating_sub(i64::try_from(n).unwrap_or(i64::MAX));
    }

    #[inline(always)]
    fn lam(&mut self, t: EId) -> EId {
        self.work -= 1;
        self.arena.push_lam(t)
    }

    #[inline(always)]
    fn lam_reuse(&mut self, orig: EId, old_b: EId, new_b: EId) -> EId {
        if new_b == old_b {
            self.work -= 1;
            orig
        } else {
            self.lam(new_b)
        }
    }

    #[inline(always)]
    fn app(&mut self, f: EId, a: EId) -> EId {
        self.work -= 1;
        self.arena.push_app(f, a)
    }

    #[inline(always)]
    fn app_reuse(&mut self, orig: EId, old_f: EId, old_a: EId, new_f: EId, new_a: EId) -> EId {
        if new_f == old_f && new_a == old_a {
            self.work -= 1;
            orig
        } else {
            self.app(new_f, new_a)
        }
    }
}

thread_local! {
    static ESC_CTX: std::cell::RefCell<EscCtx> = std::cell::RefCell::new(EscCtx::new());
}

struct EscGuard(Option<EscCtx>);

impl EscGuard {
    fn take(work: i64) -> Self {
        let mut ctx = ESC_CTX.with(|c| std::mem::replace(&mut *c.borrow_mut(), EscCtx::new()));
        ctx.arena.nodes.clear();
        for h in &mut ctx.hists {
            h.clear();
        }
        ctx.work = work;
        EscGuard(Some(ctx))
    }

    #[inline(always)]
    fn get_mut(&mut self) -> &mut EscCtx {
        self.0.as_mut().unwrap()
    }
}

impl Drop for EscGuard {
    fn drop(&mut self) {
        if let Some(mut ctx) = self.0.take() {
            ctx.reset();
            let _ = ESC_CTX.try_with(|c| {
                if let Ok(mut slot) = c.try_borrow_mut() {
                    *slot = ctx;
                }
            });
        }
    }
}

pub(crate) fn lam(t: LTerm) -> LTerm {
    let (l, a) = t.counts();
    let has_redex = match &t {
        Lam(x) => x.m.has_redex,
        App(x) => x.m.has_redex,
        _ => false,
    };
    let m = Meta {
        bits: 2u64.saturating_add(t.bit_size()),
        hash: mix(t.hash64() ^ H_LAM),
        mf: t.mf().saturating_sub(1),
        lams: l.saturating_add(1),
        apps: a,
        bot: t.has_bot(),
        has_redex,
    };
    Lam(Rc::new(LamN { b: t, m }))
}

pub(crate) fn app(f: LTerm, a: LTerm) -> LTerm {
    let (fl, fa) = f.counts();
    let (al, aa) = a.counts();
    let f_is_lam = matches!(f, Lam(_));
    let f_redex = match &f {
        Lam(x) => x.m.has_redex,
        App(x) => x.m.has_redex,
        _ => false,
    };
    let a_redex = match &a {
        Lam(x) => x.m.has_redex,
        App(x) => x.m.has_redex,
        _ => false,
    };
    let m = Meta {
        bits: 2u64
            .saturating_add(f.bit_size())
            .saturating_add(a.bit_size()),
        hash: mix(f.hash64().wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ a.hash64() ^ H_APP),
        mf: f.mf().max(a.mf()),
        lams: fl.saturating_add(al),
        apps: fa.saturating_add(aa).saturating_add(1),
        bot: f.has_bot() || a.has_bot(),
        has_redex: f_is_lam || f_redex || a_redex,
    };
    App(Rc::new(AppN { f, a, m }))
}

fn shift_uncharged(arena: &mut Arena, t: EId, d: i64, cutoff: u32) -> EId {
    if d == 0 || arena.mf(t) < cutoff {
        return t;
    }
    if t.is_node() {
        let n = *arena.node(t);
        if n.is_lam() {
            let b2 = shift_uncharged(arena, n.a, d, cutoff + 1);
            if b2 == n.a {
                t
            } else {
                arena.push_lam(b2)
            }
        } else {
            let f2 = shift_uncharged(arena, n.a, d, cutoff);
            let a2 = shift_uncharged(arena, n.b, d, cutoff);
            if f2 == n.a && a2 == n.b {
                t
            } else {
                arena.push_app(f2, a2)
            }
        }
    } else if t == E_BOT {
        E_BOT
    } else {
        EId::var((t.var_idx() as i64 + d) as u32)
    }
}

/// Single-pass fused β-contraction `shift(-1, 1, subst(body, 1, shift(+1, 1, arg)))`
/// with exact work-meter parity against the 3-pass specification.
fn beta_e(ctx: &mut EscCtx, body: EId, arg: EId) -> EId {
    let arg_la = ctx.arena.nodes_la(arg);
    // Pass 1 (`shift_e(arg, 1, 1)`): always charges `nodes_la(arg)`.
    ctx.charge(arg_la);
    // Deferred shifts of `arg` by `(j - 1)` above cutoff 1, materialized on demand.
    let mut cache = [E_EMPTY; 16];
    cache[0] = arg;
    let res = subst_beta_e(ctx, body, 1, arg, arg_la, &mut cache);
    // Pass 3 (`shift_e(sub, -1, 1)`): `nodes_la(sub) == nodes_la(res)`.
    ctx.charge(ctx.arena.nodes_la(res));
    res
}

fn subst_beta_e(
    ctx: &mut EscCtx,
    t: EId,
    j: u32,
    arg: EId,
    arg_la: u64,
    cache: &mut [EId; 16],
) -> EId {
    if ctx.arena.mf(t) < j {
        // Neither Var(j) nor any free var > j occurs in `t`: both Pass 2 and
        // Pass 3 leave `t` unchanged. Charge exact Pass 2 cost here (Pass 3
        // is charged once on the top-level result).
        let (l, a) = ctx.arena.counts(t);
        let charge_n = l.saturating_add(a).saturating_add(l.saturating_mul(arg_la));
        ctx.charge(charge_n);
        return t;
    }
    if t.is_node() {
        let n = *ctx.arena.node(t);
        if n.is_lam() {
            // Pass 2 shifted `s` under every Lam (always charging `arg_la`).
            ctx.charge(arg_la);
            let b2 = subst_beta_e(ctx, n.a, j + 1, arg, arg_la, cache);
            ctx.lam_reuse(t, n.a, b2)
        } else {
            let f2 = subst_beta_e(ctx, n.a, j, arg, arg_la, cache);
            let a2 = subst_beta_e(ctx, n.b, j, arg, arg_la, cache);
            ctx.app_reuse(t, n.a, n.b, f2, a2)
        }
    } else if t == E_BOT {
        E_BOT
    } else {
        let v = t.var_idx();
        if v == j {
            let d = (j - 1) as usize;
            if d < cache.len() {
                if cache[d] == E_EMPTY {
                    cache[d] = shift_uncharged(&mut ctx.arena, arg, d as i64, 1);
                }
                cache[d]
            } else {
                shift_uncharged(&mut ctx.arena, arg, d as i64, 1)
            }
        } else if v > j {
            EId::var(v - 1)
        } else {
            t
        }
    }
}

fn noccur_e(arena: &Arena, i: u32, t: EId) -> u32 {
    if arena.mf(t) < i {
        return 0; // allocation-free under the unshared walk too: no charge
    }
    if t.is_node() {
        let n = arena.node(t);
        if n.is_lam() {
            noccur_e(arena, i + 1, n.a)
        } else {
            noccur_e(arena, i, n.a) + noccur_e(arena, i, n.b)
        }
    } else if t == E_BOT {
        0
    } else {
        (t.var_idx() == i) as u32
    }
}

/// BB.lhs `simplify`: semantics-preserving argument canonicalization.
fn simplify_e(ctx: &mut EscCtx, t: EId) -> EId {
    if !ctx.arena.has_redex(t) {
        // Redex-free ⇒ simplify is the identity; the unshared walk charges one per Lam/App.
        ctx.charge(ctx.arena.nodes_la(t));
        return t;
    }
    if !t.is_node() {
        return t;
    }
    let n = *ctx.arena.node(t);
    if n.is_lam() {
        let b2 = simplify_e(ctx, n.a);
        ctx.lam_reuse(t, n.a, b2)
    } else {
        let (xf, xa) = (n.a, n.b);
        let a = simplify_e(ctx, xf);
        if a.is_node() {
            let an = *ctx.arena.node(a);
            if an.is_lam() {
                let an_b = an.a;
                // Variable argument: contract, no duplication possible.
                if xa.is_var() {
                    let b = beta_e(ctx, an_b, xa);
                    return simplify_e(ctx, b);
                }
                // Specialize the body against the argument, then contract
                // if the bound variable is used at most once.
                let body2 = simp_a_e(ctx, an_b, xa);
                if noccur_e(&ctx.arena, 1, body2) <= 1 {
                    let b = beta_e(ctx, body2, xa);
                    return simplify_e(ctx, b);
                }
            }
        }
        let a_arg = simplify_e(ctx, xa);
        ctx.app_reuse(t, xf, xa, a, a_arg)
    }
}

/// Refine `body` knowing its argument: erasing-λ arguments ⊥ their own
/// arguments; identity arguments collapse their applications.
fn simp_a_e(ctx: &mut EscCtx, body: EId, arg: EId) -> EId {
    if arg.is_node() {
        let an = *ctx.arena.node(arg);
        if an.is_lam() {
            let b = an.a;
            if noccur_e(&ctx.arena, 1, b) == 0 {
                return simp_e_e(ctx, 1, body);
            }
            if b == EId::var(1) {
                return simp_i_e(ctx, 1, body);
            }
        }
    }
    body
}

/// Var i will be bound to an erasing function: its arguments are dead.
fn simp_e_e(ctx: &mut EscCtx, i: u32, t: EId) -> EId {
    if ctx.arena.mf(t) < i {
        // Var i absent: the unshared walk rebuilds everything unchanged.
        ctx.charge(ctx.arena.nodes_la(t));
        return t;
    }
    if !t.is_node() {
        return t;
    }
    let n = *ctx.arena.node(t);
    if n.is_lam() {
        let b2 = simp_e_e(ctx, i + 1, n.a);
        ctx.lam_reuse(t, n.a, b2)
    } else if n.a == EId::var(i) {
        if n.b == E_BOT {
            ctx.work -= 1;
            t
        } else {
            ctx.app(EId::var(i), E_BOT)
        }
    } else {
        let f2 = simp_e_e(ctx, i, n.a);
        let a2 = simp_e_e(ctx, i, n.b);
        ctx.app_reuse(t, n.a, n.b, f2, a2)
    }
}

/// Var i will be bound to the identity: its applications collapse.
fn simp_i_e(ctx: &mut EscCtx, i: u32, t: EId) -> EId {
    if ctx.arena.mf(t) < i {
        ctx.charge(ctx.arena.nodes_la(t));
        return t;
    }
    if !t.is_node() {
        return t;
    }
    let n = *ctx.arena.node(t);
    if n.is_lam() {
        let b2 = simp_i_e(ctx, i + 1, n.a);
        ctx.lam_reuse(t, n.a, b2)
    } else if n.a == EId::var(i) {
        simp_i_e(ctx, i, n.b)
    } else {
        let f2 = simp_i_e(ctx, i, n.a);
        let a2 = simp_i_e(ctx, i, n.b);
        ctx.app_reuse(t, n.a, n.b, f2, a2)
    }
}

/// Replace variables free at depth `d` by ⊥ (BB.lhs `botFree`).
fn bot_free_e(ctx: &mut EscCtx, d: u32, t: EId) -> EId {
    if ctx.arena.mf(t) <= d {
        // No variable free above depth d: the unshared walk rebuilds unchanged.
        ctx.charge(ctx.arena.nodes_la(t));
        return t;
    }
    if t.is_node() {
        let n = *ctx.arena.node(t);
        if n.is_lam() {
            let b2 = bot_free_e(ctx, d + 1, n.a);
            ctx.lam_reuse(t, n.a, b2)
        } else {
            let f2 = bot_free_e(ctx, d, n.a);
            let a2 = bot_free_e(ctx, d, n.b);
            ctx.app_reuse(t, n.a, n.b, f2, a2)
        }
    } else if t == E_BOT || t.var_idx() > d {
        E_BOT
    } else {
        t
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoNf {
    /// Proven: oracle hit or redex reoccurrence.
    Diverge {
        /// The proof landed while reduction was still the root term's own
        /// head-reduction chain, via redex-history reoccurrence or redloop
        /// — both certify that head reduction itself never terminates,
        /// i.e. the root has NO WEAK HEAD NORMAL FORM. That fact (unlike
        /// plain no-nf) transfers through application: M no-whnf ⇒
        /// app(M, N) no-whnf ⇒ no nf, for every N. Oracle fires never set
        /// it: `no_nf` proves the current spine state has no nf, which
        /// leaves a whnf possible. Meaningful only when the input term was
        /// App-rooted (λ-rooted terms trivially have whnf, and the entry
        /// points peel them, so it stays false there).
        head_chain: bool,
    },
    /// Resource exhausted before a verdict — the reason says which.
    Unknown(Why),
}

/// Per-run engine settings, fixed for the duration of one `normal_form*`
/// call and threaded explicitly through the recursion — no environment
/// reads, no ambient state. Defaults are the census-measured values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineCfg {
    /// Work-meter units armed per capacity bit. 16 is generous for
    /// honest reductions and a hard wall for substitution/simplify
    /// blowups; `2` bounds live memory to ~4 GB/worker for big
    /// adjudications and has never lost a verdict. Diagnostic value:
    /// it separates meter-starved Unknowns from capacity-out Unknowns
    /// (Tromp's lazy graph reduction shares subst work our eager engine
    /// pays in full, so his capacity stretches further at equal cap).
    pub work_mult: i64,
    /// β budget for the redloop certificate's KN probes. Verified
    /// insensitive through 65,536 on the whole frontier;
    /// `REDLOOP_FUEL_REJECTS` says whether a given setting lost a proof.
    pub probe_fuel: u64,
}

impl Default for EngineCfg {
    fn default() -> EngineCfg {
        EngineCfg {
            work_mult: 16,
            probe_fuel: 4096,
        }
    }
}

/// The escalation capacity the census ladder is measured at. Tromp runs
/// 42M because his BB reducer is his only engine; ours only needs to
/// catch loops (small redexes) before handing big-growth halters to the
/// far faster KN rescue, and a tight cap keeps the naive-substitution
/// engine away from exploding terms.
pub const DEFAULT_CAP: i64 = 2_000_000;

/// What one `normal_form*` call carries down the recursion besides the
/// term itself: the tunables, plus whether the syntactic oracle runs.
///
/// The oracle preempts the history/redloop checks (it is first in the
/// short-circuit chain), which costs spine attribution: on Ω it fires
/// before the history reoccurrence that would have proven no-whnf.
/// `normal_form_spine*` turns it off so every Diverge is attributable;
/// `true` keeps the canonical engine bit-identical.
#[derive(Clone, Copy)]
struct Run {
    oracle: bool,
    probe_fuel: u64,
}

/// Which resource died. Capacity (redex-history bits) smells like a
/// missed loop; the work meter (subst/simplify blowup) smells like a
/// big-growth halter that the KN rescue can still win.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    Capacity,
    WorkMeter,
}

/// Exhaustive by choice, like the crate's other verdict enums: a new
/// resource SHOULD break this match rather than print a catch-all.
impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Why::Capacity => write!(f, "capacity"),
            Why::WorkMeter => write!(f, "work meter"),
        }
    }
}

/// Redloop certificate proofs on this process (global: a resumed run
/// counts only what it recomputed). See the private `redloop` fn's doc
/// for the theorem.
pub static REDLOOP_FIRES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Shape-matches abandoned solely because a probe ran out of fuel — a
/// zero over a full census certifies `probe_fuel` lost nothing there.
pub static REDLOOP_FUEL_REJECTS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
impl crate::classical::machine::Pool {
    #[allow(clippy::wrong_self_convention)]
    fn from_lterm(&mut self, t: &LTerm) -> u32 {
        use crate::classical::machine::Node;
        match t {
            Var(n) => self.push(Node::Var(*n)),
            Lam(x) => {
                let b = self.from_lterm(&x.b);
                self.push(Node::Lam(b))
            }
            App(x) => {
                let f = self.from_lterm(&x.f);
                let a = self.from_lterm(&x.a);
                self.push(Node::App(f, a))
            }
            Bot => unreachable!("from_lterm on a term containing ⊥"),
        }
    }
}

/// Reusable byte-buffer bit sink for `redloop` probes (exact bit-stream
/// equality without per-probe `String` allocation).
#[derive(Default)]
struct BytesSink(Vec<u8>);

impl crate::classical::machine::Sink for BytesSink {
    #[inline]
    fn zero(&mut self) {
        self.0.push(b'0');
    }
    #[inline]
    fn one(&mut self) {
        self.0.push(b'1');
    }
    #[inline]
    fn lam(&mut self) {
        self.0.extend_from_slice(b"00");
    }
    #[inline]
    fn app(&mut self) {
        self.0.extend_from_slice(b"01");
    }
    #[inline]
    fn var(&mut self, n: u32) {
        let len = self.0.len();
        self.0.resize(len + n as usize, b'1');
        self.0.push(b'0');
    }
}

const EMIT_MEMO_SLOTS: usize = 4096;

struct ProbeBuf {
    pool: crate::classical::machine::Pool,
    vm: crate::classical::machine::Machine,
    buf_a: BytesSink,
    buf_q: BytesSink,
    emit_memo: Vec<(u32, EId, u32)>,
    emit_gen: u32,
}

impl ProbeBuf {
    fn new() -> Self {
        Self {
            pool: crate::classical::machine::Pool::new(),
            vm: crate::classical::machine::Machine::new(),
            buf_a: BytesSink::default(),
            buf_q: BytesSink::default(),
            emit_memo: vec![(0, E_EMPTY, 0); EMIT_MEMO_SLOTS],
            emit_gen: 0,
        }
    }

    fn next_gen(&mut self) -> u32 {
        let g = self.emit_gen.wrapping_add(1);
        if g == 0 {
            self.emit_memo.fill((0, E_EMPTY, 0));
            self.emit_gen = 1;
            1
        } else {
            self.emit_gen = g;
            g
        }
    }
}

thread_local! {
    static PROBE: std::cell::RefCell<ProbeBuf> = std::cell::RefCell::new(ProbeBuf::new());
}

/// Bounded pure normalization of two closed ⊥-free arena terms `a` and `probe`
/// on the KN machine, returning `true` iff both normalize within `fuel` and
/// produce identical BLC bit streams.
fn probe_eq(fuel: u64, arena: &Arena, a: EId, probe: EId) -> bool {
    PROBE.with(|cell| {
        let pb = &mut *cell.borrow_mut();
        pb.pool.clear();
        let ga = pb.next_gen();
        let ra = arena.emit_to_pool_memo(a, &mut pb.pool, ga, &mut pb.emit_memo);
        pb.buf_a.0.clear();
        if pb.vm.normalize(&pb.pool, ra, fuel, &mut pb.buf_a).is_err() {
            REDLOOP_FUEL_REJECTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return false;
        }
        pb.pool.clear();
        let gq = pb.next_gen();
        let rq = arena.emit_to_pool_memo(probe, &mut pb.pool, gq, &mut pb.emit_memo);
        pb.buf_q.0.clear();
        if pb.vm.normalize(&pb.pool, rq, fuel, &mut pb.buf_q).is_err() {
            REDLOOP_FUEL_REJECTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return false;
        }
        let eq = pb.buf_a.0 == pb.buf_q.0;
        if pb.buf_a.0.capacity() > 65_536 {
            pb.buf_a.0 = Vec::new();
        }
        if pb.buf_q.0.capacity() > 65_536 {
            pb.buf_q.0 = Vec::new();
        }
        eq
    })
}

/// Self-feedback divergence certificate (see module docs).
fn redloop_e(ctx: &mut EscCtx, run: &Run, t: EId) -> bool {
    ctx.work -= 1;
    if !t.is_node() {
        return false;
    }
    let tn = *ctx.arena.node(t);
    if tn.is_lam() {
        return false;
    }
    let (tf, ta) = (tn.a, tn.b);
    if !ctx.arena.eq(tf, ta) {
        return false;
    }
    let a = tf;
    if !a.is_node() {
        return false;
    }
    let an = *ctx.arena.node(a);
    if !an.is_lam() {
        return false;
    }
    let an_b = an.a;
    if ctx.arena.mf(a) != 0 || ctx.arena.has_bot(a) {
        return false;
    }
    // Left spine of B: find the demanded application `x q`.
    let mut s = an_b;
    let q = loop {
        if !s.is_node() {
            return false;
        }
        let sn = *ctx.arena.node(s);
        if sn.is_lam() {
            return false;
        }
        if sn.a == EId::var(1) {
            break sn.b;
        }
        s = sn.a;
    };
    // probe = q[A/x]; closed since free(q) ⊆ {x} and A is closed.
    let probe = beta_e(ctx, q, a);
    if ctx.arena.mf(probe) != 0 {
        return false;
    }
    if probe_eq(run.probe_fuel, &ctx.arena, a, probe) {
        REDLOOP_FIRES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    } else {
        false
    }
}

/// `spine`: this call is still the root term's own head-reduction
/// demand — carried through head descents and β-contracta, dropped on
/// argument descents and under lambdas (both mean the root reached a
/// whnf first).
#[allow(clippy::too_many_arguments)]
fn bb_nf_e(
    ctx: &mut EscCtx,
    run: &Run,
    weak: bool,
    f: u32,
    hist_idx: usize,
    cap: &mut i64,
    t: EId,
    spine: bool,
) -> Result<EId, NoNf> {
    if !t.is_node() {
        return Ok(t);
    }
    let tn = *ctx.arena.node(t);
    if !tn.is_lam() {
        let (tn_f, tn_a) = (tn.a, tn.b);
        if ctx.work < 0 {
            return Err(NoNf::Unknown(Why::WorkMeter));
        }
        let sub_hist = if weak {
            hist_idx
        } else {
            let next = hist_idx + 1;
            if ctx.hists.len() <= next {
                ctx.hists.push(FlatHist::new());
            }
            debug_assert!(ctx.hists[next].is_empty());
            next
        };
        let a = bb_nf_e(ctx, run, true, f, sub_hist, cap, tn_f, spine)?;
        let b = simplify_e(ctx, tn_a);
        let ab = ctx.app_reuse(t, tn_f, tn_a, a, b);
        let r = bot_free_e(ctx, 0, ab);
        let rn = *ctx.arena.node(r);
        debug_assert!(!rn.is_lam());
        let rn_f = rn.a;
        *cap -= ctx.arena.bit_size(r) as i64;
        if *cap < 0 {
            return Err(NoNf::Unknown(Why::Capacity));
        }
        if run.oracle && no_nf_work(f, (&ctx.arena, ab), &mut ctx.work) {
            return Err(NoNf::Diverge { head_chain: false });
        }
        if ctx.hists[hist_idx].contains(&ctx.arena, rn_f) || redloop_e(ctx, run, ab) {
            return Err(NoNf::Diverge { head_chain: spine });
        }
        if a.is_node() {
            let an = *ctx.arena.node(a);
            if an.is_lam() {
                if !ctx.hists[hist_idx].insert(&ctx.arena, r) {
                    return Err(NoNf::Diverge { head_chain: spine });
                }
                let contracted = beta_e(ctx, an.a, b);
                let res = bb_nf_e(ctx, run, weak, f, hist_idx, cap, contracted, spine);
                if res.is_ok() {
                    ctx.hists[hist_idx].remove(&ctx.arena, r);
                }
                return res;
            }
        }
        if weak {
            Ok(ab)
        } else {
            let inserted = ctx.hists[hist_idx].insert(&ctx.arena, r);
            let res = (|| {
                let a2 = bb_nf_e(ctx, run, false, f, hist_idx, cap, a, false)?;
                let b2 = bb_nf_e(ctx, run, false, f, hist_idx, cap, b, false)?;
                Ok(ctx.app_reuse(ab, a, b, a2, b2))
            })();
            if inserted && res.is_ok() {
                ctx.hists[hist_idx].remove(&ctx.arena, r);
            }
            res
        }
    } else if !weak {
        let b2 = bb_nf_e(ctx, run, weak, f + 1, hist_idx, cap, tn.a, false)?;
        Ok(ctx.lam_reuse(t, tn.a, b2))
    } else {
        Ok(t)
    }
}

fn nf0_e(ctx: &mut EscCtx, run: &Run, cap: &mut i64, t: EId, root: bool) -> Result<EId, NoNf> {
    if t.is_node() {
        let tn = *ctx.arena.node(t);
        if tn.is_lam() {
            let b2 = nf0_e(ctx, run, cap, tn.a, false)?;
            return Ok(ctx.lam_reuse(t, tn.a, b2));
        }
    }
    bb_nf_e(ctx, run, false, 0, 0, cap, t, root)
}

/// BB.lhs `normalForm`: peel leading lambdas (they are never applied, so
/// the free threshold stays 0), then reduce with oracle + history.
fn run_nf(oracle: bool, cfg: EngineCfg, cap_bits: i64, t: &LTerm) -> Result<LTerm, NoNf> {
    let run = Run {
        oracle,
        probe_fuel: cfg.probe_fuel,
    };
    let mut cap = cap_bits;
    let mut guard = EscGuard::take(cap_bits.saturating_mul(cfg.work_mult));
    let ctx = guard.get_mut();
    let root = ctx.arena.import_lterm(t);
    let nf = nf0_e(ctx, &run, &mut cap, root, true)?;
    Ok(ctx.arena.export_lterm(nf))
}

/// Compact `Send` token stream for emitting an arena normal form into any
/// [`Sink`](crate::classical::machine::Sink) without holding `Rc` [`LTerm`]s.
#[derive(Clone, Copy, Debug)]
pub(crate) enum NfOp {
    Lam,
    App,
    Var(u32),
}

pub(crate) fn replay_nf_ops<S: crate::classical::machine::Sink>(ops: &[NfOp], sink: &mut S) {
    for &op in ops {
        match op {
            NfOp::Lam => sink.lam(),
            NfOp::App => sink.app(),
            NfOp::Var(n) => sink.var(n),
        }
    }
}

impl Arena {
    fn emit_ops(&self, id: EId, out: &mut Vec<NfOp>) {
        if id.is_var() {
            out.push(NfOp::Var(id.var_idx()));
            return;
        }
        debug_assert!(id.is_node(), "emit_ops on ⊥");
        let n = self.node(id);
        if n.is_lam() {
            out.push(NfOp::Lam);
            self.emit_ops(n.a, out);
        } else {
            out.push(NfOp::App);
            self.emit_ops(n.a, out);
            self.emit_ops(n.b, out);
        }
    }
}

/// Direct [`Pool`](crate::classical::machine::Pool) entry point for the
/// ladder: imports straight into the thread-local escalation arena without
/// constructing any `Rc` [`LTerm`] nodes, returning a `Send` token stream
/// on `Ok`.
pub(crate) fn normal_form_pool_ops(
    cfg: EngineCfg,
    cap_bits: i64,
    pool: &crate::classical::machine::Pool,
    root: u32,
) -> Result<Vec<NfOp>, NoNf> {
    let run = Run {
        oracle: true,
        probe_fuel: cfg.probe_fuel,
    };
    let mut cap = cap_bits;
    let mut guard = EscGuard::take(cap_bits.saturating_mul(cfg.work_mult));
    let ctx = guard.get_mut();
    let eid = ctx.arena.import_pool(pool, root);
    let nf = nf0_e(ctx, &run, &mut cap, eid, true)?;
    let mut ops = Vec::new();
    ctx.arena.emit_ops(nf, &mut ops);
    Ok(ops)
}

/// The escalation engine at an explicit configuration — the entry point
/// for every ladder driver. No environment reads, no ambient state: what
/// the run does is exactly `cfg` plus `cap_bits`.
pub fn normal_form(cfg: EngineCfg, cap_bits: i64, t: &LTerm) -> Result<LTerm, NoNf> {
    run_nf(true, cfg, cap_bits, t)
}

/// [`normal_form`] with the syntactic oracle disabled, for the sake of
/// no-whnf attribution: every Diverge comes from redex-history
/// reoccurrence or redloop, so `Diverge { head_chain: true }` certifies
/// the (App-rooted) input has no weak head normal form. This is the
/// adjudicator for generic-argument questions — "does `p x⃗` head-cycle
/// for rigid x⃗?" — where the oracle's cheaper no-nf verdict would
/// destroy the attribution (it fires first on exactly the Ω-shapes the
/// history proves on-spine). Slower per term than [`normal_form`];
/// use for targeted adjudication, never enumeration throughput.
pub fn normal_form_spine(cfg: EngineCfg, cap_bits: i64, t: &LTerm) -> Result<LTerm, NoNf> {
    run_nf(false, cfg, cap_bits, t)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The engine at its measured defaults — what every test means by
    /// "the escalation engine" unless it is exercising a knob.
    fn nf_default(cap_bits: i64, t: &LTerm) -> Result<LTerm, NoNf> {
        normal_form(EngineCfg::default(), cap_bits, t)
    }

    fn v(n: u32) -> LTerm {
        Var(n)
    }

    fn from_bits(s: &str) -> LTerm {
        LTerm::from_term(&crate::parse_all(s).unwrap())
    }

    #[test]
    fn meta_matches_walked_facts() {
        // Cached bits/mf/hash-eq agree with ground truth on every closed
        // term ≤ 20 bits — and a REBUILT copy (fresh Rcs, structural-only
        // path) is found in a hash set keyed by the original.
        use std::collections::HashSet;
        for n in [8u32, 14, 20] {
            let mut set = HashSet::new();
            crate::blc::enumerate::for_each_closed(n, &mut |enc, len| {
                let bits = crate::blc::wire::enc_to_string(enc, len);
                let t = from_bits(&bits);
                assert_eq!(t.bit_size(), n as u64, "{bits}");
                assert_eq!(t.mf(), 0, "{bits}");
                assert!(!t.has_bot(), "{bits}");
                set.insert(t);
            });
            crate::blc::enumerate::for_each_closed(n, &mut |enc, len| {
                let bits = crate::blc::wire::enc_to_string(enc, len);
                assert!(set.contains(&from_bits(&bits)), "{bits}");
            });
        }
    }

    #[test]
    fn pool_import_and_bit_emission_are_inverses() {
        // from_pool ∘ emit_bits is the identity on every closed term ≤ 20
        // bits — the two halves of the ladder's LTerm boundary, checked
        // against each other rather than against a third rendering.
        use crate::classical::machine::{Pool, StringSink};
        for n in [4u32, 10, 16, 20] {
            crate::blc::enumerate::for_each_closed(n, &mut |enc, len| {
                let bits = crate::blc::wire::enc_to_string(enc, len);
                let mut pool = Pool::new();
                let root = pool.decode_str(&bits).expect("closed term");
                let t = LTerm::from_pool(&pool, root);
                let mut out = StringSink::default();
                emit_bits(&t, &mut out);
                assert_eq!(out.0, bits);
                assert_eq!(t.bit_size(), len as u64, "{bits}");
            });
        }
    }

    #[test]
    fn from_lterm_equals_the_bit_string_round_trip_it_replaced() {
        // `probe_nf` used to reach the KN machine as
        // decode_str(emit_bits(t)); it now builds the arena directly.
        // Those must be the same arena, node for node, or redloop is
        // deciding on a different term than it used to. Checked on every
        // closed term at four sizes, and on the λ-wrapped and
        // self-applied shapes redloop actually probes.
        use crate::classical::machine::{Pool, StringSink};
        let same = |t: &LTerm| {
            let mut viastr = Pool::new();
            let mut bits = StringSink::default();
            emit_bits(t, &mut bits);
            let r1 = viastr.decode_str(&bits.0).expect("closed term");
            let mut direct = Pool::new();
            let r2 = direct.from_lterm(t);
            assert_eq!(r1, r2, "root index");
            assert_eq!(direct.len(), viastr.len(), "node count");
            for i in 0..direct.len() as u32 {
                assert_eq!(direct.node(i), viastr.node(i), "node {i} of {}", bits.0);
            }
        };
        for n in [4u32, 10, 16, 20] {
            crate::blc::enumerate::for_each_closed(n, &mut |enc, len| {
                let bits = crate::blc::wire::enc_to_string(enc, len);
                let mut pool = Pool::new();
                let root = pool.decode_str(&bits).expect("closed term");
                let t = LTerm::from_pool(&pool, root);
                same(&t);
                // The self-application A A is the exact shape redloop
                // hands to `probe_nf`.
                same(&app(t.clone(), t.clone()));
                same(&lam(t));
            });
        }
    }

    #[test]
    fn default_config_verdicts_are_pinned() {
        // The five reference behaviors the engine must keep at the
        // measured default settings, stated as data.
        enum Want {
            Halt,
            Div,
            Unknown,
        }
        // The `head_chain` payloads are part of the pin: an oracle fire
        // (Ω, the growing wrapper) proves no-nf but not no-whnf, so it
        // must NOT claim the head chain the census head memo feeds on; a
        // redloop fire on the root's own head chain does.
        let cases = [
            ("010001101000011010", Want::Div, false), // Ω (oracle fire)
            ("01000110100010", Want::Halt, false),    // (λx.x x) I
            ("010001101000011001001010", Want::Div, false), // growing wrapper (oracle)
            ("01000110001100001011010000110110", Want::Unknown, false), // loop32
            ("01000110100001100110000110001110", Want::Div, true), // redloop kill
        ];
        for (bits, want, want_spine) in cases {
            let t = from_bits(bits);
            let got = normal_form(EngineCfg::default(), 2_000_000, &t);
            match want {
                Want::Halt => assert!(got.is_ok(), "{bits}"),
                Want::Div => assert_eq!(
                    got,
                    Err(NoNf::Diverge {
                        head_chain: want_spine
                    }),
                    "{bits}"
                ),
                Want::Unknown => assert!(matches!(got, Err(NoNf::Unknown(_))), "{bits}"),
            }
        }
    }

    #[test]
    fn the_work_meter_is_disarmed_again_after_a_panicking_run() {
        // The RAII guard, not the success path, is what puts the ambient
        // meter back: a worker that panics inside the engine must not
        // poison every later term on its thread.
        let t = app(lam(app(Var(1), Var(1))), lam(app(Var(1), Var(1))));
        let _ = std::panic::catch_unwind(|| {
            let _ = nf_default(1_000, &t);
            panic!("simulated worker panic while the meter is armed");
        });
        assert!(
            !crate::classical::oracle::work_exhausted(),
            "meter left armed after an unwind"
        );
        // And a subsequent honest reduction still gets its full budget.
        let c2 = lam(lam(app(Var(2), app(Var(2), Var(1)))));
        let tower = app(app(c2.clone(), c2.clone()), c2);
        assert!(nf_default(10_000_000, &tower).is_ok());
    }

    #[test]
    fn redloop_proves_the_four_32bit_loops() {
        // The four D A loops BBold.lhs's redloop proves and current BB.lhs
        // cannot; hand loop analyses live in ref/AIT/BB/BB.txt.
        for bits in [
            "01000110100001100110000110001110", // (\1 1)(\1 (1 (\1 (\3))))
            "01000110100001011001100011000110", // (\1 1)(\1 (1 (\2)) (\2))
            "01000110100001011001100000111010", // (\1 1)(\1 (1 (\\3)) 1)
            "01000110100001011001011000101010", // (\1 1)(\1 (1 (\1) 1) 1)
        ] {
            assert_eq!(
                nf_default(2_000_000, &from_bits(bits)),
                Err(NoNf::Diverge { head_chain: true }),
                "{bits}"
            );
        }
    }

    #[test]
    fn self_feedback_proves_the_residual_pair() {
        // The 35b/36b terms that resisted everything else tonight: A A
        // and (A A) A for A = λx.x (T (K x)) — provable only via the
        // β-equivalence form (A itself is not syntactically normal; its
        // dormant T(Kx) reduces to x(Kx)).
        for bits in [
            "01000110100001100100010110101000110", // (\1 1)(\1 ((\1 1 1)(\2)))
            "010001100001100111000110000101101010", // (\1 (\1 (2 (\2))))(\1 1 1)
        ] {
            assert_eq!(
                nf_default(2_000_000, &from_bits(bits)),
                Err(NoNf::Diverge { head_chain: true }),
                "{bits}"
            );
        }
    }

    #[test]
    fn fifth_loop_stays_unknown() {
        // (\1 (\2))(\1 1 (\1 2)) — hand-excluded (`loop32`) even in
        // Tromp's tree; its outer function is not λx.x x, so redloop's
        // guard correctly refuses. Documents parity: nobody proves this
        // mechanically.
        let t = from_bits("01000110001100001011010000110110");
        assert!(matches!(nf_default(2_000_000, &t), Err(NoNf::Unknown(_))));
    }

    #[test]
    fn redloop_no_false_positive_on_halting_shape() {
        // D (λx. x I): spine matches x q with q = I, but the probe
        // nf(I[A/x]) = I ≠ A, so redloop stays silent — and the term
        // truly halts: D A → A A → A I → I I → I.
        let a = lam(app(v(1), lam(v(1))));
        let d = lam(app(v(1), v(1)));
        let t = app(d, a);
        assert_eq!(nf_default(2_000_000, &t), Ok(lam(v(1))));
    }

    #[test]
    fn halts_on_normalizers() {
        // (\x. x x)(\y. y) -> \y. y
        let t = app(lam(app(v(1), v(1))), lam(v(1)));
        assert_eq!(nf_default(100_000, &t), Ok(lam(v(1))));
    }

    #[test]
    fn omega_diverges() {
        let w = lam(app(v(1), v(1)));
        let t = app(w.clone(), w);
        assert_eq!(
            nf_default(100_000, &t),
            Err(NoNf::Diverge { head_chain: false })
        );
    }

    #[test]
    fn y_combinator_diverges() {
        // Y = \f.(\x. f (x x))(\x. f (x x)); Y alone has no nf.
        let inner = lam(app(v(2), app(v(1), v(1))));
        let y = lam(app(inner.clone(), inner));
        assert_eq!(
            nf_default(1_000_000, &y),
            Err(NoNf::Diverge { head_chain: false })
        );
    }

    #[test]
    fn history_reset_example() {
        // BB.lhs:89-102 — (\x. x x) (\x\y. y (x x (\_. y))) HALTS at
        // \y. y y: the W W redex recorded in strong mode reoccurs inside a
        // weak-mode spine argument where an erasing lambda discards it.
        // Without the history reset on the strong→weak switch this is a
        // false Diverge; with it, the true normal form comes out.
        let w = lam(lam(app(v(1), app(app(v(2), v(2)), lam(v(2))))));
        let t = app(lam(app(v(1), v(1))), w);
        assert_eq!(nf_default(10_000_000, &t), Ok(lam(app(v(1), v(1)))));
    }

    #[test]
    fn growing_wrapper_diverger_caught() {
        // (λx. x x)(λx. x (I x)) — census n=24's former Unknown: redexes
        // grow an I-wrapper per cycle, defeating raw history matching.
        // simplify collapses I W' → W', making the loop key recur.
        let wp = lam(app(v(1), app(lam(v(1)), v(1))));
        let t = app(lam(app(v(1), v(1))), wp);
        assert_eq!(
            nf_default(1_000_000, &t),
            Err(NoNf::Diverge { head_chain: false })
        );
    }

    #[test]
    fn church_tower_halts() {
        // C2 C2 C2 = C16: deep but convergent.
        let c2 = lam(lam(app(v(2), app(v(2), v(1)))));
        let t = app(app(c2.clone(), c2.clone()), c2);
        let nf = nf_default(10_000_000, &t).unwrap();
        assert_eq!(nf.bit_size(), 6 + 5 * 16);
    }
}
