//! qBLC fast path: the defunctionalized Crégut KN machine of `classical::machine`
//! extended with a quantum store — primitive constants and opaque qubit
//! handles as new node species, a store hook at primitive application, and
//! copy-on-fork at `meas`. Lockstep-tested against `quantum::reference` (the executable
//! spec) for identical leaf sequences: fate (including the full store),
//! exact mass, and contraction count, over the whole small-size population.
//!
//! Sharing choices that make the lockstep meaningful:
//! - `Store` and all effect methods (H/T/CNOT/project, epoch discipline) are
//!   the reference evaluator's own — one implementation, so amplitudes compare bit-identically.
//! - Fates, budgets, and leaves are the pillar-root types shared with it; `Budget.beta` means the
//!   same thing (contractions: β + primitive firings). `Budget.trans` is
//!   engine-relative (machine transitions here, redex searches there) —
//!   Unknown is a resource outcome, not a fate, per the classical doctrine.
//!
//! Machine shape (vs `classical::machine`): flat u32 nodes, explicit frame stack, shared
//! append-only env arena. No readback emission — the census output is the
//! live store at Halt, never the normal form — so there are no LamEnd
//! frames and rigid values carry no level. Branch forks share the env arena
//! (append-only within a program run) and the node pool; only the frame
//! stack and store are cloned.
//!
//! The subtle invariant (this is where a naive port goes wrong): when a
//! primitive's argument turns out *neutral* (rigid head), neutrality
//! propagates through the whole contiguous run of pending Arg/Prim1/Cnot1/
//! Cnot2 frames at once — `h (cnot x M)` with x rigid leaves BOTH the cnot
//! and the h symbolic, and M becomes an ordinary normalization job. So a
//! rigid arrival converts the entire run (Arg→Norm, Cnot1→Norm on its held
//! second argument, Prim1/Cnot2→Skip) before readback. Species checks
//! happen only at *value* arrival (Lam / bare or undersaturated prim
//! meeting a Prim1/Cnot1/Cnot2 on top), which is exactly the reference's "Err
//! precedes effects, before the value's interior is normalized".

use crate::blc::wire;
use crate::quantum::{Budget, Capacity, Dw, ErrKind, Fate, Leaf, Prim, Store};

/// Term arena node. Children are indices into the pool. `Prim` and `Handle`
/// are closed constants — substitution-free by construction here, since the
/// machine never substitutes at all.
#[derive(Clone, Copy, Debug)]
pub enum Node {
    Var(u32),
    Lam(u32),
    App(u32, u32),
    Prim(Prim),
    /// (qubit id, epoch) — minted at runtime by `new`, never by the decoder.
    Handle(u32, u32),
}

/// Pre-interned fixed slots: Church booleans, Var(1), and all 8 `Prim`s.
const TRUE_NODE: u32 = 2;
const VAR1_NODE: u32 = 3;
const FALSE_NODE: u32 = 5;
const PRIM_BASE: u32 = 6;
const BASE_LEN: usize = 14;

#[inline(always)]
fn prim_to_u8(p: Prim) -> u8 {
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

#[inline(always)]
fn prim_from_u8(b: u8) -> Prim {
    match b {
        0 => Prim::New,
        1 => Prim::H,
        2 => Prim::T,
        3 => Prim::Cnot,
        4 => Prim::Meas,
        5 => Prim::S,
        6 => Prim::X,
        _ => Prim::Z,
    }
}

#[inline(always)]
fn prim_slot(p: Prim) -> u32 {
    PRIM_BASE + u32::from(prim_to_u8(p))
}

/// Compact 8-byte internal representation of a qBLC [`Pool`] node.
///
/// Layout (top 3 bits):
/// - `000`: `App(f: 30b, a: 30b)` (generic application)
/// - `001`: `AppLam(f: 30b, a: 30b)` (syntactic β-redex where `f` is a `Lam`)
/// - `010`: `Handle(q: 30b, e: 30b)`
/// - `100`: `Lam(b: 32b)`
/// - `110`: `Var(n: 32b)`
/// - `111`: `Prim(u8)`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PackedNode(u64);

const _: () = assert!(std::mem::size_of::<PackedNode>() == 8);

impl PackedNode {
    const TAG_APP: u64 = 0;
    const TAG_APP_LAM: u64 = 1;
    const TAG_HANDLE: u64 = 2;
    const TAG_LAM: u64 = 4;
    const TAG_VAR: u64 = 6;
    const TAG_PRIM: u64 = 7;
    const MASK30: u64 = (1u64 << 30) - 1;

    #[inline(always)]
    fn tag(self) -> u64 {
        self.0 >> 61
    }

    #[inline(always)]
    fn app(f: u32, a: u32) -> Self {
        debug_assert!(f < (1 << 30) && a < (1 << 30));
        Self((Self::TAG_APP << 61) | (u64::from(f) << 30) | u64::from(a))
    }

    #[inline(always)]
    fn app_lam(f: u32, a: u32) -> Self {
        debug_assert!(f < (1 << 30) && a < (1 << 30));
        Self((Self::TAG_APP_LAM << 61) | (u64::from(f) << 30) | u64::from(a))
    }

    #[inline(always)]
    fn handle(q: u32, e: u32) -> Self {
        debug_assert!(q < (1 << 30) && e < (1 << 30));
        Self((Self::TAG_HANDLE << 61) | (u64::from(q) << 30) | u64::from(e))
    }

    #[inline(always)]
    fn lam(b: u32) -> Self {
        Self((Self::TAG_LAM << 61) | u64::from(b))
    }

    #[inline(always)]
    fn var(n: u32) -> Self {
        Self((Self::TAG_VAR << 61) | u64::from(n))
    }

    #[inline(always)]
    fn prim(p: Prim) -> Self {
        Self((Self::TAG_PRIM << 61) | u64::from(prim_to_u8(p)))
    }

    #[inline(always)]
    fn is_lam(self) -> bool {
        self.tag() == Self::TAG_LAM
    }

    #[inline(always)]
    fn is_var(self) -> bool {
        self.tag() == Self::TAG_VAR
    }

    #[inline(always)]
    fn app_parts(self) -> (u32, u32) {
        (
            ((self.0 >> 30) & Self::MASK30) as u32,
            (self.0 & Self::MASK30) as u32,
        )
    }

    #[inline(always)]
    fn lam_body(self) -> u32 {
        self.0 as u32
    }

    #[inline(always)]
    fn var_idx(self) -> u32 {
        self.0 as u32
    }

    #[inline(always)]
    fn unpack(self) -> Node {
        match self.tag() {
            Self::TAG_APP | Self::TAG_APP_LAM => {
                let (f, a) = self.app_parts();
                Node::App(f, a)
            }
            Self::TAG_HANDLE => {
                let (q, e) = self.app_parts();
                Node::Handle(q, e)
            }
            Self::TAG_LAM => Node::Lam(self.0 as u32),
            Self::TAG_VAR => Node::Var(self.0 as u32),
            _ => Node::Prim(prim_from_u8(self.0 as u8)),
        }
    }
}

/// Flat term storage. Reset per program; runtime results (handles, cnot
/// pairs) are appended during evaluation, so the pool is append-only within
/// a run and forked branches share it.
#[derive(Debug)]
pub struct Pool {
    nodes: Vec<PackedNode>,
    dwork: Vec<wire::Pending<u32>>,
}

/// `Default` must go through `new`: a bare empty arena is missing the
/// interned Church booleans that `TRUE_NODE`/`FALSE_NODE` name, and
/// deriving `Default` silently hands one out.
impl Default for Pool {
    fn default() -> Pool {
        Pool::new()
    }
}

impl wire::Build for Pool {
    type Id = u32;
    #[inline]
    fn var(&mut self, n: u32) -> u32 {
        self.push(Node::Var(n))
    }
    #[inline]
    fn lam(&mut self, b: u32) -> u32 {
        self.push(Node::Lam(b))
    }
    #[inline]
    fn app(&mut self, f: u32, a: u32) -> u32 {
        self.push(Node::App(f, a))
    }
}

impl Pool {
    pub fn new() -> Pool {
        let mut p = Pool {
            nodes: Vec::with_capacity(64),
            dwork: Vec::new(),
        };
        p.clear();
        p
    }

    /// The node at `id`. Arena indices come from `push`/`decode_u64`, so
    /// an out-of-range id is a caller bug and panics.
    #[inline]
    pub fn node(&self, id: u32) -> Node {
        self.nodes[id as usize].unpack()
    }

    /// Empty the arena for the next program, keeping the fixed pre-interned
    /// Church booleans and primitive constants in slots `0..14`.
    pub fn clear(&mut self) {
        if self.nodes.len() >= BASE_LEN {
            self.nodes.truncate(BASE_LEN);
            return;
        }
        self.nodes.clear();
        self.nodes.push(PackedNode::var(2)); // 0
        self.nodes.push(PackedNode::lam(0)); // 1
        self.nodes.push(PackedNode::lam(1)); // 2 = TRUE  (λx.λy.x)
        self.nodes.push(PackedNode::var(1)); // 3 = Var(1)
        self.nodes.push(PackedNode::lam(3)); // 4
        self.nodes.push(PackedNode::lam(4)); // 5 = FALSE (λx.λy.y)
        self.nodes.push(PackedNode::prim(Prim::New)); // 6
        self.nodes.push(PackedNode::prim(Prim::H)); // 7
        self.nodes.push(PackedNode::prim(Prim::T)); // 8
        self.nodes.push(PackedNode::prim(Prim::Cnot)); // 9
        self.nodes.push(PackedNode::prim(Prim::Meas)); // 10
        self.nodes.push(PackedNode::prim(Prim::S)); // 11
        self.nodes.push(PackedNode::prim(Prim::X)); // 12
        self.nodes.push(PackedNode::prim(Prim::Z)); // 13
    }

    #[inline(always)]
    fn push_packed(&mut self, n: PackedNode) -> u32 {
        let id = self.nodes.len() as u32;
        self.nodes.push(n);
        id
    }

    #[inline]
    pub fn push(&mut self, n: Node) -> u32 {
        let pn = match n {
            Node::Var(v) => PackedNode::var(v),
            Node::Lam(b) => PackedNode::lam(b),
            Node::App(f, a) => {
                if self.nodes[f as usize].is_lam() {
                    PackedNode::app_lam(f, a)
                } else {
                    PackedNode::app(f, a)
                }
            }
            Node::Prim(p) => PackedNode::prim(p),
            Node::Handle(q, e) => PackedNode::handle(q, e),
        };
        self.push_packed(pn)
    }

    /// Decode one BLC term off a packed (bits, length) pair using a fast
    /// stack-allocated decoder writing directly into reserved spare capacity.
    #[inline]
    pub fn decode_u64(&mut self, enc: u64, len: u8) -> Option<u32> {
        if len == 0 || len > 64 {
            return None;
        }
        if self.nodes.len() > (1 << 30) - 32 {
            let mut bits = wire::Packed::new(enc, len);
            let mut work = std::mem::take(&mut self.dwork);
            let root = wire::decode(&mut bits, &mut work, self);
            self.dwork = work;
            return root;
        }
        const W_TAG: u32 = 1 << 30;
        const W_LAM: u32 = W_TAG;
        const W_APP0: u32 = W_TAG | 1;
        const LAM_BIT: u32 = 1 << 31;
        const IDX_MASK: u32 = (1 << 30) - 1;
        let mut work = [std::mem::MaybeUninit::<u32>::uninit(); 32];
        let mut sp = 0usize;
        let mut left = len as u32;
        let mut bits = if len == 64 { enc } else { enc << (64 - len) };
        self.nodes.reserve(32);
        let base = self.nodes.len();
        let spare = self.nodes.spare_capacity_mut();
        let mut out = 0usize;

        loop {
            if left == 0 {
                return None;
            }
            if (bits as i64) < 0 {
                let n = bits.leading_ones();
                if n >= left {
                    return None;
                }
                let consumed = n + 1;
                bits = if consumed == 64 { 0 } else { bits << consumed };
                left -= consumed;
                let mut done = (base + out) as u32;
                let mut done_is_lam = false;
                spare[out].write(PackedNode::var(n));
                out += 1;
                loop {
                    if sp == 0 {
                        // SAFETY: `spare[..out]` was initialized and `out <= 32 <= spare.len()`.
                        unsafe {
                            self.nodes.set_len(base + out);
                        }
                        return Some(done);
                    }
                    sp -= 1;
                    // SAFETY: `work[sp]` was written before `sp` was incremented.
                    let top = unsafe { work[sp].assume_init() };
                    if (top & W_TAG) != 0 {
                        if top == W_LAM {
                            let id = (base + out) as u32;
                            spare[out].write(PackedNode::lam(done));
                            out += 1;
                            done = id;
                            done_is_lam = true;
                        } else {
                            work[sp].write(if done_is_lam { done | LAM_BIT } else { done });
                            sp += 1;
                            break;
                        }
                    } else {
                        let is_lam = (top & LAM_BIT) != 0;
                        let f = top & IDX_MASK;
                        let pn = if is_lam {
                            PackedNode::app_lam(f, done)
                        } else {
                            PackedNode::app(f, done)
                        };
                        let id = (base + out) as u32;
                        spare[out].write(pn);
                        out += 1;
                        done = id;
                        done_is_lam = false;
                    }
                }
            } else {
                if left < 2 {
                    return None;
                }
                let is_app = (bits & (1u64 << 62)) != 0;
                bits <<= 2;
                left -= 2;
                work[sp].write(if is_app { W_APP0 } else { W_LAM });
                sp += 1;
            }
        }
    }

    /// Import a tree-side term (tests).
    pub fn from_term(&mut self, t: &crate::blc::Term) -> u32 {
        use crate::blc::Term;
        match t {
            Term::Var(n) => self.push(Node::Var(*n)),
            Term::Lam(b) => {
                let b = self.from_term(b);
                self.push(Node::Lam(b))
            }
            Term::App(f, a) => {
                let f = self.from_term(f);
                let a = self.from_term(a);
                self.push(Node::App(f, a))
            }
        }
    }

    /// Apply a program to its signature primitives in order (any length;
    /// the canonical universe is the frozen five). Reuses pre-interned `Prim`
    /// slots `6..14`.
    pub fn apply_signature(&mut self, root: u32, order: &[Prim]) -> u32 {
        let mut r = root;
        for &p in order {
            r = self.push_packed(PackedNode::app(r, prim_slot(p)));
        }
        r
    }

    /// Church numeral k̄ = λf.λx. f^k x (Object B's dimension argument).
    pub fn numeral(&mut self, k: u32) -> u32 {
        let f = self.push(Node::Var(2));
        let mut body = self.push(Node::Var(1));
        for _ in 0..k {
            body = self.push(Node::App(f, body));
        }
        let inner = self.push(Node::Lam(body));
        self.push(Node::Lam(inner))
    }
}

/// Compact 8-byte continuation frame (replacing 12-byte enum).
///
/// Encoding uses bits 63 and 31 (free because node/env indices are < 2^31):
/// - `(b63=0, b31=0)`: `Arg(term: 31b, env: 31b)`
/// - `(b63=0, b31=1)`: `Norm(term: 31b, env: 31b)`
/// - `(b63=1, b31=0)`: `Cnot1(term: 31b, env: 31b)`
/// - `(b63=1, b31=1)`:
///   - `u64::MAX`: `Skip`
///   - `b30=0`: `Prim1(p)` in low 8 bits
///   - `b30=1`: `Cnot2(q1: bits 29..0, e1: bits 62..32)`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Frame(u64);

const _: () = assert!(std::mem::size_of::<Frame>() == 8);

impl Frame {
    const B31: u64 = 1u64 << 31;
    const B63: u64 = 1u64 << 63;
    const B30: u64 = 1u64 << 30;
    const MASK31: u64 = (1u64 << 31) - 1;
    const MASK30: u64 = (1u64 << 30) - 1;
    const SKIP: Frame = Frame(u64::MAX);

    #[inline(always)]
    fn arg(t: u32, e: u32) -> Self {
        debug_assert!(t < (1 << 31) && e < (1 << 31));
        Frame((u64::from(e) << 32) | u64::from(t))
    }

    #[inline(always)]
    fn cnot1(t: u32, e: u32) -> Self {
        debug_assert!(t < (1 << 31) && e < (1 << 31));
        Frame(Self::B63 | (u64::from(e) << 32) | u64::from(t))
    }

    #[inline(always)]
    fn prim1(p: Prim) -> Self {
        Frame(Self::B63 | Self::B31 | u64::from(prim_to_u8(p)))
    }

    #[inline(always)]
    fn cnot2(q1: u32, e1: u32) -> Self {
        debug_assert!(q1 < (1 << 30) && e1 < (1 << 31));
        Frame(Self::B63 | Self::B31 | Self::B30 | (u64::from(e1) << 32) | u64::from(q1))
    }

    #[inline(always)]
    fn is_arg(self) -> bool {
        (self.0 & (Self::B63 | Self::B31)) == 0
    }

    #[inline(always)]
    fn is_norm(self) -> bool {
        (self.0 & (Self::B63 | Self::B31)) == Self::B31
    }

    #[inline(always)]
    fn is_wait(self) -> bool {
        // Prim1, Cnot1, or Cnot2 (all have B63 set, and != SKIP).
        (self.0 & Self::B63) != 0 && self != Self::SKIP
    }

    #[inline(always)]
    fn pair(self) -> (u32, u32) {
        (
            (self.0 & Self::MASK31) as u32,
            ((self.0 >> 32) & Self::MASK31) as u32,
        )
    }
}

/// Charge `hops` skipped transitions ([`Val::Hop`]) to a branch at
/// `trans ≤ cap`: the new count, or — when the uncompressed machine would
/// have died inside the skipped stretch — the count it dies at, `cap + 1`.
/// Compared against the remaining budget rather than summed, because the
/// qBLC transition budget is an unrestricted `u64` and a jump, unlike a
/// single step, can carry the sum past `u64::MAX` (a pool that shares
/// subtrees can reach a count near the cap in few cells — Codex's
/// counterexample).
fn hop_charge(trans: u64, hops: u64, cap: u64) -> Result<u64, u64> {
    debug_assert!(trans <= cap);
    if hops > cap - trans {
        Err(cap.saturating_add(1))
    } else {
        Ok(trans + hops)
    }
}

/// Marks a rigid binding in an env cell's first word (`(RIGID_TAG, 0)`).
const RIGID_TAG: u32 = 1 << 31;
/// Marks a compressed var→var chain in an env cell's second word:
/// `(final_cell, hops | HOP_TAG)`.
const HOP_TAG: u32 = 1 << 31;
/// Empty environment sentinel; bit 31 is clear so a closure's env word never
/// aliases [`HOP_TAG`].
const NIL: u32 = 0x7FFF_FFFF;

/// A suspended branch: everything not shared. The env arena and node pool
/// are shared (append-only within a program run).
#[derive(Debug)]
struct Branch {
    t: u32,
    env: u32,
    stack: Vec<Frame>,
    store: Store,
    contr: u64,
    trans: u64,
}

/// Unified 12-byte environment cell: closure `(term, env)`, rigid binder
/// `(RIGID_TAG, 0)`, or compressed hop `(fin, hops | HOP_TAG)`, alongside
/// its enclosing `parent` cell index.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct EnvCell {
    w0: u32,
    w1: u32,
    parent: u32,
}

/// Action returned by the outlined `#[cold]` quantum primitive/handle handlers.
enum StepAction {
    /// Continue evaluating node `t` in environment `env` (refresh `nodes` slice).
    Continue(u32, u32),
    /// Head is stuck/normal-form; convert spine (if `convert`) and enter readback.
    Readback { convert: bool },
    /// Branch terminated with `Option<Fate>` (`None` = Halt, `Some(f)` = error/cap/unknown).
    End(Option<Fate>),
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn compress_chain(
    nodes: &[PackedNode],
    envs: &mut [EnvCell],
    chain: &mut Vec<u32>,
    e: u32,
    n: u32,
    nw0: u32,
    nw1: u32,
    trans: u64,
    trans_cap: u64,
) -> Result<(u32, u32, u64), u64> {
    chain.clear();
    chain.push(e);
    hop_charge(trans, 1, trans_cap)?;
    let (mut c, mut cw0, mut cw1) = (n, nw0, nw1);
    let (fin, tail) = loop {
        chain.push(c);
        hop_charge(trans, chain.len() as u64, trans_cap)?;
        let j = nodes[cw0 as usize].var_idx();
        let mut next = cw1;
        if j > 1 {
            for _ in 1..j {
                next = envs[next as usize].parent;
            }
        }
        let nc = envs[next as usize];
        if nc.w1 & HOP_TAG != 0 {
            break (nc.w0, nc.w1 & !HOP_TAG);
        }
        if nc.w0 & RIGID_TAG == 0 && nodes[nc.w0 as usize].is_var() {
            (c, cw0, cw1) = (next, nc.w0, nc.w1);
            continue;
        }
        break (next, 0);
    };
    let m = chain.len() as u32;
    for (k, &ck) in chain.iter().enumerate() {
        let d = m - k as u32 + tail;
        debug_assert!(d & HOP_TAG == 0 && fin < ck);
        let cell = &mut envs[ck as usize];
        cell.w0 = fin;
        cell.w1 = d | HOP_TAG;
    }
    let hops = m + tail;
    let nt = hop_charge(trans, u64::from(hops), trans_cap)?;
    let fc = envs[fin as usize];
    Ok((fc.w0, fc.w1, nt))
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn step_prim(
    p: Prim,
    pool: &mut Pool,
    stack: &mut Vec<Frame>,
    store: &mut Store,
    mut store_dirty: bool,
    mut contr: u64,
    budget: &Budget,
) -> (StepAction, u64, bool) {
    let slen = stack.len();
    let act = if p == Prim::Cnot {
        if slen >= 2 && stack[slen - 1].is_arg() && stack[slen - 2].is_arg() {
            let a1 = stack.pop().unwrap().pair();
            let a2 = stack.pop().unwrap().pair();
            stack.push(Frame::cnot1(a2.0, a2.1));
            StepAction::Continue(a1.0, a1.1)
        } else {
            let nargs = usize::from(slen >= 1 && stack[slen - 1].is_arg());
            if slen > nargs && stack[slen - 1 - nargs].is_wait() {
                StepAction::End(Some(Fate::Err(ErrKind::Species)))
            } else {
                StepAction::Readback { convert: true }
            }
        }
    } else if slen >= 1 && stack[slen - 1].is_arg() {
        if p == Prim::New {
            stack.pop();
            if !store_dirty {
                store.reset();
                store_dirty = true;
            }
            match store.alloc(budget.max_qubits) {
                Ok(q) => {
                    let h = pool.push_packed(PackedNode::handle(q, 0));
                    contr += 1;
                    if contr >= budget.beta {
                        StepAction::End(Some(Fate::Unknown))
                    } else {
                        StepAction::Continue(h, NIL)
                    }
                }
                Err(c) => StepAction::End(Some(Fate::Capacity(c))),
            }
        } else {
            let (at, ae) = stack.pop().unwrap().pair();
            stack.push(Frame::prim1(p));
            StepAction::Continue(at, ae)
        }
    } else if slen >= 1 && stack[slen - 1].is_wait() {
        StepAction::End(Some(Fate::Err(ErrKind::Species)))
    } else {
        StepAction::Readback { convert: true }
    };
    (act, contr, store_dirty)
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn step_handle(
    q: u32,
    e: u32,
    pool: &mut Pool,
    stack: &mut Vec<Frame>,
    store: &mut Store,
    work: &mut Vec<Branch>,
    mut branches: usize,
    mut contr: u64,
    trans: u64,
    budget: &Budget,
) -> (StepAction, u64, usize) {
    let act = match stack.last().copied() {
        Some(fr) if fr.is_arg() => StepAction::End(Some(Fate::Err(ErrKind::HandleApplied))),
        Some(fr)
            if (fr.0 & (Frame::B63 | Frame::B31 | Frame::B30)) == (Frame::B63 | Frame::B31)
                && fr != Frame::SKIP =>
        {
            stack.pop();
            let p = prim_from_u8(fr.0 as u8);
            if p != Prim::Meas {
                match store.consume(q, e) {
                    Ok(()) => match store.apply_gate1(p, q) {
                        Ok(()) => {
                            let h = pool.push_packed(PackedNode::handle(q, e + 1));
                            contr += 1;
                            if contr >= budget.beta {
                                StepAction::End(Some(Fate::Unknown))
                            } else {
                                StepAction::Continue(h, NIL)
                            }
                        }
                        Err(c) => StepAction::End(Some(Fate::Capacity(c))),
                    },
                    Err(k) => StepAction::End(Some(Fate::Err(k))),
                }
            } else {
                match store.peek(q, e) {
                    Ok(()) => {
                        branches += 1;
                        if branches > budget.max_branches {
                            StepAction::End(Some(Fate::Capacity(Capacity::Branches)))
                        } else {
                            let s1 = store.split_measure(q);
                            work.push(Branch {
                                t: FALSE_NODE,
                                env: NIL,
                                stack: stack.clone(),
                                store: s1,
                                contr,
                                trans,
                            });
                            StepAction::Continue(TRUE_NODE, NIL)
                        }
                    }
                    Err(k) => StepAction::End(Some(Fate::Err(k))),
                }
            }
        }
        Some(fr) if (fr.0 & (Frame::B63 | Frame::B31)) == Frame::B63 => {
            stack.pop();
            let (a2t, a2e) = fr.pair();
            stack.push(Frame::cnot2(q, e));
            StepAction::Continue(a2t, a2e)
        }
        Some(fr) if fr != Frame::SKIP && (fr.0 & Frame::B63) != 0 => {
            stack.pop();
            let q1 = (fr.0 & Frame::MASK30) as u32;
            let e1 = ((fr.0 >> 32) & Frame::MASK31) as u32;
            if let Err(k) = store.peek(q1, e1) {
                StepAction::End(Some(Fate::Err(k)))
            } else if let Err(k) = store.peek(q, e) {
                StepAction::End(Some(Fate::Err(k)))
            } else if q1 == q {
                StepAction::End(Some(Fate::Err(ErrKind::SameQubit)))
            } else {
                store.consume(q1, e1).expect("peeked");
                store.consume(q, e).expect("peeked");
                store.apply_cnot(q1, q);
                let h1 = pool.push_packed(PackedNode::handle(q1, e1 + 1));
                let h2 = pool.push_packed(PackedNode::handle(q, e + 1));
                let a1 = pool.push_packed(PackedNode::app(VAR1_NODE, h1));
                let a2 = pool.push_packed(PackedNode::app(a1, h2));
                let lam = pool.push_packed(PackedNode::lam(a2));
                contr += 1;
                if contr >= budget.beta {
                    StepAction::End(Some(Fate::Unknown))
                } else {
                    StepAction::Continue(lam, NIL)
                }
            }
        }
        _ => StepAction::Readback { convert: false },
    };
    (act, contr, branches)
}

/// Three-way result of inspecting a left-to-right BLC bit prefix for immediate
/// head-spine errors under `p sig_0 ... sig_{k-1}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrefixVerdict {
    /// Every closed program starting with this prefix fails immediately with
    /// `(err, steps, max_trans)` on a single unit-mass leaf.
    Decided(ErrKind, u64, u64),
    /// The prefix is still on a decidable head spine and needs more bits.
    NeedMoreBits,
    /// The prefix cannot be decided by prefix rules (rigid head, unknown arg,
    /// live handle, or budget boundary); fall back to full evaluation.
    Unprunable,
}

/// Inspect a left-to-right LSB-aligned BLC bit prefix `(bits_lsb, prefix_len)`
/// for immediate head-spine errors when applied to `order` under `budget`.
///
/// Exact on fate, `steps` (contractions), and `max_trans` (transitions): every
/// `Decided` verdict is bit-identical to running `Machine::run_into_impl`.
pub fn check_prefix(
    bits_lsb: u64,
    prefix_len: u8,
    order: &[Prim],
    budget: &Budget,
) -> PrefixVerdict {
    const ENV_RIGID: u8 = 0xFE;
    const ENV_UNK: u8 = 0xFF;

    let k = order.len();
    if k > 32 || budget.beta == 0 || budget.trans <= k as u64 {
        return PrefixVerdict::Unprunable;
    }
    if prefix_len == 0 {
        return PrefixVerdict::NeedMoreBits;
    }
    let mut b = if prefix_len == 64 {
        bits_lsb
    } else {
        bits_lsb << (64 - prefix_len)
    };
    let mut rem = u32::from(prefix_len);
    let mut env = [0u8; 32];
    let mut env_len = 0usize;
    let mut sig_idx = 0usize;
    let mut local_apps = 0usize;
    let mut outer_unk = 0usize;
    let mut in_wait = false;
    let mut trans = k as u64;
    let mut contr = 0u64;

    loop {
        if rem == 0 {
            return PrefixVerdict::NeedMoreBits;
        }
        if (b as i64) >= 0 {
            if rem < 2 {
                return PrefixVerdict::NeedMoreBits;
            }
            let is_app = (b & (1u64 << 62)) != 0;
            b <<= 2;
            rem -= 2;
            trans += 1;
            if trans > budget.trans {
                return PrefixVerdict::Unprunable;
            }
            if is_app {
                local_apps += 1;
            } else if local_apps > 0 {
                local_apps -= 1;
                outer_unk += local_apps;
                local_apps = 0;
                contr += 1;
                if contr >= budget.beta || env_len >= 32 {
                    return PrefixVerdict::Unprunable;
                }
                env[env_len] = ENV_UNK;
                env_len += 1;
            } else if outer_unk > 0 {
                outer_unk -= 1;
                contr += 1;
                if contr >= budget.beta || env_len >= 32 {
                    return PrefixVerdict::Unprunable;
                }
                env[env_len] = ENV_UNK;
                env_len += 1;
            } else if in_wait {
                return PrefixVerdict::Decided(ErrKind::Species, contr, trans);
            } else if sig_idx < k {
                let p_idx = sig_idx as u8;
                sig_idx += 1;
                contr += 1;
                if contr >= budget.beta || env_len >= 32 {
                    return PrefixVerdict::Unprunable;
                }
                env[env_len] = p_idx;
                env_len += 1;
            } else {
                if env_len >= 32 {
                    return PrefixVerdict::Unprunable;
                }
                env[env_len] = ENV_RIGID;
                env_len += 1;
            }
        } else {
            let i = b.leading_ones() as usize;
            if i >= rem as usize {
                return PrefixVerdict::NeedMoreBits;
            }
            let shift = (i + 1) as u32;
            b = if shift >= 64 { 0 } else { b << shift };
            rem -= shift;
            trans += 1;
            if trans > budget.trans {
                return PrefixVerdict::Unprunable;
            }
            if i == 0 || i > env_len {
                return PrefixVerdict::Unprunable;
            }
            let binding = env[env_len - i];
            if binding >= k as u8 {
                return PrefixVerdict::Unprunable;
            }
            let p = order[binding as usize];
            trans += 1;
            if trans > budget.trans {
                return PrefixVerdict::Unprunable;
            }
            let args_above_wait = local_apps + outer_unk + if in_wait { 0 } else { k - sig_idx };
            if p == Prim::New {
                if args_above_wait >= 2 {
                    if budget.max_qubits < 1 {
                        return PrefixVerdict::Unprunable;
                    }
                    contr += 1;
                    if contr >= budget.beta {
                        return PrefixVerdict::Unprunable;
                    }
                    trans += 1;
                    if trans > budget.trans {
                        return PrefixVerdict::Unprunable;
                    }
                    return PrefixVerdict::Decided(ErrKind::HandleApplied, contr, trans);
                } else if args_above_wait == 0 && in_wait {
                    return PrefixVerdict::Decided(ErrKind::Species, contr, trans);
                } else {
                    return PrefixVerdict::Unprunable;
                }
            } else if p == Prim::Cnot {
                if args_above_wait >= 2 {
                    if local_apps >= 1 {
                        in_wait = true;
                        local_apps = 0;
                        outer_unk = 0;
                    } else if outer_unk == 0 && !in_wait {
                        // First arg is the next signature primitive on the stack.
                        trans += 1;
                        if trans > budget.trans {
                            return PrefixVerdict::Unprunable;
                        }
                        return PrefixVerdict::Decided(ErrKind::Species, contr, trans);
                    } else {
                        return PrefixVerdict::Unprunable;
                    }
                } else if in_wait {
                    return PrefixVerdict::Decided(ErrKind::Species, contr, trans);
                } else {
                    return PrefixVerdict::Unprunable;
                }
            } else if args_above_wait >= 1 {
                if local_apps >= 1 {
                    in_wait = true;
                    local_apps = 0;
                    outer_unk = 0;
                } else if outer_unk == 0 && !in_wait {
                    // First arg is the next signature primitive on the stack.
                    trans += 1;
                    if trans > budget.trans {
                        return PrefixVerdict::Unprunable;
                    }
                    return PrefixVerdict::Decided(ErrKind::Species, contr, trans);
                } else {
                    return PrefixVerdict::Unprunable;
                }
            } else if in_wait {
                return PrefixVerdict::Decided(ErrKind::Species, contr, trans);
            } else {
                return PrefixVerdict::Unprunable;
            }
        }
    }
}

/// The machine. Reused across programs; arenas reset per `run`.
#[derive(Debug)]
pub struct Machine {
    /// Unified 12-byte env cells: `(w0, w1, parent)` in one arena.
    envs: Vec<EnvCell>,
    stack: Vec<Frame>,
    work: Vec<Branch>,
    /// Scratch for the var→var chain being compressed ([`HOP_TAG`]).
    chain: Vec<u32>,
    /// Reusable store buffer for quantum branches (untouched on purely classical runs).
    store_buf: Store,
    /// Max transitions consumed by any branch path of the most recent run.
    pub max_trans: u64,
}

impl Default for Machine {
    fn default() -> Self {
        Self {
            envs: Vec::new(),
            stack: Vec::new(),
            work: Vec::new(),
            chain: Vec::new(),
            store_buf: Store::new(),
            max_trans: 0,
        }
    }
}

#[inline]
fn convert_run(stack: &mut [Frame]) {
    for f in stack.iter_mut().rev() {
        let bits = f.0;
        if (bits & (Frame::B63 | Frame::B31)) == 0 {
            // Arg(a, e) -> Norm(a, e)
            f.0 = bits | Frame::B31;
        } else if (bits & (Frame::B63 | Frame::B31)) == Frame::B63 {
            // Cnot1(a, e) -> Norm(a, e)
            f.0 = (bits & !Frame::B63) | Frame::B31;
        } else if *f == Frame::SKIP || f.is_norm() {
            break;
        } else {
            // Prim1 or Cnot2 -> Skip
            *f = Frame::SKIP;
        }
    }
}

impl Machine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn run_into(
        &mut self,
        pool: &mut Pool,
        root: u32,
        budget: &Budget,
        leaves: &mut Vec<Leaf>,
    ) {
        self.envs.clear();
        self.stack.clear();
        if budget.trans <= 4096 {
            self.run_into_impl::<false>(pool, root, NIL, 0, 0, budget, leaves);
        } else {
            self.run_into_impl::<true>(pool, root, NIL, 0, 0, budget, leaves);
        }
    }

    /// [`Machine::run_into`], with var→var hop compression ([`HOP_TAG`])
    /// switchable so the tests can hold the compressed machine to the
    /// uncompressed one transition for transition.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn run_into_impl<const HOPS: bool>(
        &mut self,
        pool: &mut Pool,
        root: u32,
        init_env: u32,
        init_contr: u64,
        init_trans: u64,
        budget: &Budget,
        leaves: &mut Vec<Leaf>,
    ) {
        budget.validate().expect("degenerate budget");
        debug_assert!(matches!(pool.node(TRUE_NODE), Node::Lam(_)));
        debug_assert!(matches!(pool.node(FALSE_NODE), Node::Lam(_)));
        let mut envs = std::mem::take(&mut self.envs);
        let mut stack = std::mem::take(&mut self.stack);
        let mut max_trans = 0u64;
        let mut branches = 1usize;

        let beta_cap = budget.beta;
        let trans_cap = budget.trans;
        let mut nodes = pool.nodes.as_slice();
        let mut pn = nodes[root as usize];
        let mut env = init_env;
        let mut store_dirty = false;
        let mut contr = init_contr;
        let mut trans = init_trans;

        loop {
            // ---- one branch to its leaf ----------------------------------
            // `end`: None = full normal form reached; Some(f) = branch died.
            let end: Option<Fate> = 'run: loop {
                trans += 1;
                if trans > trans_cap {
                    break 'run Some(Fate::Unknown);
                }
                let do_convert = match pn.tag() {
                    PackedNode::TAG_APP => {
                        let (f, a) = pn.app_parts();
                        stack.push(Frame::arg(a, env));
                        pn = nodes[f as usize];
                        continue 'run;
                    }
                    PackedNode::TAG_APP_LAM => {
                        let (f, a) = pn.app_parts();
                        trans += 1;
                        if trans > trans_cap {
                            break 'run Some(Fate::Unknown);
                        }
                        let next_env = envs.len() as u32;
                        debug_assert!(a & RIGID_TAG == 0 && env & HOP_TAG == 0);
                        envs.push(EnvCell {
                            w0: a,
                            w1: env,
                            parent: env,
                        });
                        env = next_env;
                        contr += 1;
                        if contr >= beta_cap {
                            break 'run Some(Fate::Unknown);
                        }
                        let b = nodes[f as usize].lam_body();
                        pn = nodes[b as usize];
                        continue 'run;
                    }
                    PackedNode::TAG_LAM => {
                        let b = pn.lam_body();
                        match stack.last().copied() {
                            Some(fr) if fr.is_arg() => {
                                stack.pop();
                                let (at, ae) = fr.pair();
                                let next_env = envs.len() as u32;
                                debug_assert!(at & RIGID_TAG == 0 && ae & HOP_TAG == 0);
                                envs.push(EnvCell {
                                    w0: at,
                                    w1: ae,
                                    parent: env,
                                });
                                env = next_env;
                                contr += 1;
                                if contr >= beta_cap {
                                    break 'run Some(Fate::Unknown);
                                }
                                pn = nodes[b as usize];
                                continue 'run;
                            }
                            Some(fr) if fr.is_wait() => {
                                break 'run Some(Fate::Err(ErrKind::Species));
                            }
                            _ => {
                                let next_env = envs.len() as u32;
                                envs.push(EnvCell {
                                    w0: RIGID_TAG,
                                    w1: 0,
                                    parent: env,
                                });
                                env = next_env;
                                pn = nodes[b as usize];
                                continue 'run;
                            }
                        }
                    }
                    PackedNode::TAG_VAR => {
                        let i = pn.var_idx();
                        let mut e = env;
                        if i > 1 {
                            for _ in 1..i {
                                e = envs[e as usize].parent;
                            }
                        }
                        let cell = envs[e as usize];
                        let (mut w0, mut w1) = (cell.w0, cell.w1);
                        if HOPS && (w1 & HOP_TAG != 0) {
                            let hops = w1 & !HOP_TAG;
                            match hop_charge(trans, u64::from(hops), trans_cap) {
                                Ok(nt) => trans = nt,
                                Err(dead) => {
                                    trans = dead;
                                    break 'run Some(Fate::Unknown);
                                }
                            }
                            let fc = envs[w0 as usize];
                            w0 = fc.w0;
                            w1 = fc.w1;
                            if w0 & RIGID_TAG == 0 {
                                pn = nodes[w0 as usize];
                                env = w1;
                                continue 'run;
                            }
                        } else if w0 & RIGID_TAG == 0 {
                            let next_pn = nodes[w0 as usize];
                            if HOPS && next_pn.is_var() {
                                // Fast inline 1-hop resolution (~100% of calls in
                                // divergers land on an already-compressed or non-var
                                // target) without taking `&mut trans` on the stack.
                                let j = next_pn.var_idx();
                                let mut n = w1;
                                if j > 1 {
                                    for _ in 1..j {
                                        n = envs[n as usize].parent;
                                    }
                                }
                                let nc = envs[n as usize];
                                if nc.w1 & HOP_TAG != 0 {
                                    let hops = (nc.w1 & !HOP_TAG) + 1;
                                    match hop_charge(trans, u64::from(hops), trans_cap) {
                                        Ok(nt) => trans = nt,
                                        Err(dead) => {
                                            trans = dead;
                                            break 'run Some(Fate::Unknown);
                                        }
                                    }
                                    let fin = nc.w0;
                                    envs[e as usize].w0 = fin;
                                    envs[e as usize].w1 = hops | HOP_TAG;
                                    let fc = envs[fin as usize];
                                    w0 = fc.w0;
                                    w1 = fc.w1;
                                    if w0 & RIGID_TAG == 0 {
                                        pn = nodes[w0 as usize];
                                        env = w1;
                                        continue 'run;
                                    }
                                } else if nc.w0 & RIGID_TAG != 0 || !nodes[nc.w0 as usize].is_var()
                                {
                                    match hop_charge(trans, 1, trans_cap) {
                                        Ok(nt) => trans = nt,
                                        Err(dead) => {
                                            trans = dead;
                                            break 'run Some(Fate::Unknown);
                                        }
                                    }
                                    envs[e as usize].w0 = n;
                                    envs[e as usize].w1 = 1 | HOP_TAG;
                                    w0 = nc.w0;
                                    w1 = nc.w1;
                                    if w0 & RIGID_TAG == 0 {
                                        pn = nodes[w0 as usize];
                                        env = w1;
                                        continue 'run;
                                    }
                                } else {
                                    match compress_chain(
                                        nodes,
                                        &mut envs,
                                        &mut self.chain,
                                        e,
                                        n,
                                        nc.w0,
                                        nc.w1,
                                        trans,
                                        trans_cap,
                                    ) {
                                        Ok((fw0, fw1, nt)) => {
                                            trans = nt;
                                            w0 = fw0;
                                            w1 = fw1;
                                            if w0 & RIGID_TAG == 0 {
                                                pn = nodes[w0 as usize];
                                                env = w1;
                                                continue 'run;
                                            }
                                        }
                                        Err(dead) => {
                                            trans = dead;
                                            break 'run Some(Fate::Unknown);
                                        }
                                    }
                                }
                            } else {
                                pn = next_pn;
                                env = w1;
                                continue 'run;
                            }
                        }
                        debug_assert_eq!(w1 & HOP_TAG, 0);
                        true
                    }
                    PackedNode::TAG_PRIM => {
                        let p = prim_from_u8(pn.0 as u8);
                        let (act, nc, nd) = step_prim(
                            p,
                            pool,
                            &mut stack,
                            &mut self.store_buf,
                            store_dirty,
                            contr,
                            budget,
                        );
                        contr = nc;
                        store_dirty = nd;
                        match act {
                            StepAction::Continue(nt, ne) => {
                                nodes = pool.nodes.as_slice();
                                pn = nodes[nt as usize];
                                env = ne;
                                continue 'run;
                            }
                            StepAction::Readback { convert } => {
                                nodes = pool.nodes.as_slice();
                                convert
                            }
                            StepAction::End(res) => break 'run res,
                        }
                    }
                    _ => {
                        let (q, e) = pn.app_parts();
                        let (act, nc, nb) = step_handle(
                            q,
                            e,
                            pool,
                            &mut stack,
                            &mut self.store_buf,
                            &mut self.work,
                            branches,
                            contr,
                            trans,
                            budget,
                        );
                        contr = nc;
                        branches = nb;
                        match act {
                            StepAction::Continue(nt, ne) => {
                                nodes = pool.nodes.as_slice();
                                pn = nodes[nt as usize];
                                env = ne;
                                continue 'run;
                            }
                            StepAction::Readback { convert } => {
                                nodes = pool.nodes.as_slice();
                                convert
                            }
                            StepAction::End(res) => break 'run res,
                        }
                    }
                };
                if do_convert {
                    convert_run(&mut stack);
                }
                loop {
                    trans += 1;
                    if trans > trans_cap {
                        break 'run Some(Fate::Unknown);
                    }
                    match stack.pop() {
                        None => break 'run None,
                        Some(f) => {
                            if f == Frame::SKIP {
                                continue;
                            }
                            let (nt, ne) = f.pair();
                            pn = nodes[nt as usize];
                            env = ne;
                            continue 'run;
                        }
                    }
                }
            };

            // ---- emit the leaf, pull the next branch ---------------------
            max_trans = max_trans.max(trans);
            if !store_dirty {
                leaves.push(Leaf {
                    fate: match end {
                        None => Fate::Halt(Store::new()),
                        Some(f) => f,
                    },
                    mass: Some(Dw::ONE),
                    steps: contr,
                });
            } else {
                let mass = self.store_buf.mass();
                match end {
                    None => match mass {
                        Some(_) => {
                            let s = std::mem::replace(&mut self.store_buf, Store::new());
                            leaves.push(Leaf {
                                fate: Fate::Halt(s),
                                mass,
                                steps: contr,
                            });
                        }
                        None => {
                            leaves.push(Leaf {
                                fate: Fate::Capacity(Capacity::Amplitude),
                                mass: None,
                                steps: contr,
                            });
                            self.store_buf.reset();
                        }
                    },
                    Some(f) => {
                        leaves.push(Leaf {
                            fate: f,
                            mass,
                            steps: contr,
                        });
                        self.store_buf.reset();
                    }
                }
            }
            match self.work.pop() {
                None => break,
                Some(b) => {
                    nodes = pool.nodes.as_slice();
                    pn = nodes[b.t as usize];
                    env = b.env;
                    stack = b.stack;
                    self.store_buf = b.store;
                    store_dirty = true;
                    contr = b.contr;
                    trans = b.trans;
                }
            }
        }

        // Don't hold peak arenas forever (only check when a run actually grew huge).
        const KEEP: usize = 1 << 20;
        if max_trans > KEEP as u64 {
            if envs.capacity() > KEEP {
                envs = Vec::new();
            }
            if stack.capacity() > KEEP {
                stack = Vec::new();
            }
            if self.chain.capacity() > KEEP {
                self.chain = Vec::new();
            }
        }
        self.envs = envs;
        self.stack = stack;
        self.max_trans = max_trans;
    }

    pub fn run_into_with(
        &mut self,
        pool: &mut Pool,
        prog: &QProgram,
        budget: &Budget,
        leaves: &mut Vec<Leaf>,
    ) {
        self.run_into_with_checked(pool, prog, budget, leaves, true);
    }

    /// Like [`Machine::run_into_with`], with `try_prefix = false` when the caller
    /// already pruned prefix-decidable terms via [`check_prefix`].
    pub fn run_into_with_checked(
        &mut self,
        pool: &mut Pool,
        prog: &QProgram,
        budget: &Budget,
        leaves: &mut Vec<Leaf>,
        try_prefix: bool,
    ) {
        let k = prog.order.len();
        if prog.cond.is_none()
            && prog.len >= 4
            && budget.beta > k as u64
            && budget.trans > (2 * k) as u64
        {
            if try_prefix {
                if let PrefixVerdict::Decided(err, steps, max_trans) =
                    check_prefix(prog.enc, prog.len, prog.order, budget)
                {
                    budget.validate().expect("degenerate budget");
                    self.max_trans = max_trans;
                    leaves.push(Leaf {
                        fate: Fate::Err(err),
                        mass: Some(Dw::ONE),
                        steps,
                    });
                    return;
                }
            }
            let bits = if prog.len == 64 {
                prog.enc
            } else {
                prog.enc << (64 - prog.len)
            };
            let m = ((bits.leading_zeros() / 2) as usize)
                .min(k)
                .min(((prog.len - 1) / 2) as usize);
            let body_len = prog.len - (2 * m) as u8;

            pool.clear();
            let root = pool
                .decode_u64(prog.enc, body_len)
                .expect("QProgram guarantees a canonical encoding");
            self.envs.clear();
            self.stack.clear();
            for &p in prog.order[m..].iter().rev() {
                self.stack.push(Frame::arg(prim_slot(p), NIL));
            }
            let mut env = NIL;
            for &p in &prog.order[..m] {
                let next_env = self.envs.len() as u32;
                self.envs.push(EnvCell {
                    w0: prim_slot(p),
                    w1: NIL,
                    parent: env,
                });
                env = next_env;
            }
            if budget.trans <= 4096 {
                self.run_into_impl::<false>(
                    pool,
                    root,
                    env,
                    m as u64,
                    (k + m) as u64,
                    budget,
                    leaves,
                );
            } else {
                self.run_into_impl::<true>(
                    pool,
                    root,
                    env,
                    m as u64,
                    (k + m) as u64,
                    budget,
                    leaves,
                );
            }
            return;
        }
        pool.clear();
        let mut root = pool
            .decode_u64(prog.enc, prog.len)
            .expect("QProgram guarantees a canonical encoding");
        if let Some(ck) = prog.cond {
            let num = pool.numeral(ck);
            root = pool.push(Node::App(root, num));
        }
        let sig = pool.apply_signature(root, prog.order);
        self.run_into(pool, sig, budget, leaves);
    }
}

/// Why a packed (bits, length) pair is not a qBLC program.
///
/// Exhaustive on purpose (no `#[non_exhaustive]`): both rejections are
/// user-facing messages, and a third one SHOULD break the matches that
/// phrase them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadProgram {
    /// Length outside 1..=64 — the wire bits live in a `u64`.
    Length(u8),
    /// The low `len` bits are not exactly one BLC term: truncated, left
    /// over, or with bits set above `len`.
    NotCanonical { enc: u64, len: u8 },
}

impl std::fmt::Display for BadProgram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BadProgram::Length(n) => {
                write!(f, "{n} bits, but a packed program must be 1..=64")
            }
            BadProgram::NotCanonical { enc, len } => write!(
                f,
                "({enc:#x}, {len}) is not exactly one BLC term's encoding"
            ),
        }
    }
}

impl std::error::Error for BadProgram {}

/// Do the low `len` bits of `enc` encode exactly one BLC term, with
/// nothing left over and nothing set above them? Pure bit walk — no
/// arena, no allocation, so it is affordable per program in a sweep.
fn is_canonical(enc: u64, len: u8) -> bool {
    if len < 64 && enc >> len != 0 {
        return false;
    }
    let mut i = len; // bits still unread: positions i-1 .. 0
    let mut pending = 1u32; // subterms still owed
    while pending > 0 {
        if i < 2 {
            // A lambda/application opener needs two bits, and the
            // shortest variable (`10`) needs two as well.
            return false;
        }
        if (enc >> (i - 1)) & 1 == 0 {
            // `00` λ (still owes its body) or `01` app (owes one more).
            if (enc >> (i - 2)) & 1 == 1 {
                pending += 1;
            }
            i -= 2;
        } else {
            // `1ⁿ0`: the unread bits left-aligned (i ≥ 2 here), so the
            // run cannot count past the end of the word.
            let ones = (enc << (64 - u32::from(i))).leading_ones();
            if ones >= u32::from(i) {
                return false; // ran out before the terminating 0
            }
            i -= ones as u8 + 1;
            pending -= 1;
        }
    }
    i == 0
}

/// One qBLC program as the sweeps hand it over: packed wire bits, the
/// optional Object-B dimension, and the signature universe it runs under.
///
/// Fields are private and [`QProgram::new`] is the only constructor, so
/// holding one is proof that the bits decode — which is what lets
/// [`Machine::run_into_with`] decode without a fallible path.
#[derive(Clone, Copy, Debug)]
pub struct QProgram<'a> {
    /// Packed wire bits, MSB-first in the low `len` bits.
    enc: u64,
    len: u8,
    /// Object-B dimension, handed to the program as a Church numeral
    /// before the signature. `None` = the unconditioned M_Fock sweep.
    cond: Option<u32>,
    /// Signature order (the canonical universe is [`crate::quantum::sig::FROZEN`]).
    order: &'a [Prim],
}

impl<'a> QProgram<'a> {
    /// A program from packed bits: `cond = None` is the unconditioned
    /// M_Fock sweep, `Some(k)` the Object-B `p k̄ ⟨sig⟩` form.
    ///
    /// Validates that `len` is 1..=64 and that the bits are a canonical
    /// encoding — exactly one term, nothing trailing.
    pub fn new(
        enc: u64,
        len: u8,
        cond: Option<u32>,
        order: &'a [Prim],
    ) -> Result<QProgram<'a>, BadProgram> {
        if len == 0 || len > 64 {
            return Err(BadProgram::Length(len));
        }
        if !is_canonical(enc, len) {
            return Err(BadProgram::NotCanonical { enc, len });
        }
        Ok(QProgram {
            enc,
            len,
            cond,
            order,
        })
    }

    /// Fast constructor for terms produced directly by `blc::enumerate`,
    /// which are canonical by construction (verified in debug builds).
    #[doc(hidden)]
    #[inline]
    pub fn from_enumerated(
        enc: u64,
        len: u8,
        cond: Option<u32>,
        order: &'a [Prim],
    ) -> QProgram<'a> {
        debug_assert!((1..=64).contains(&len) && is_canonical(enc, len));
        QProgram {
            enc,
            len,
            cond,
            order,
        }
    }

    /// The packed wire bits, MSB-first in the low [`QProgram::len_bits`] bits.
    pub fn enc(&self) -> u64 {
        self.enc
    }

    /// The program's size in bits (1..=64) — `len_bits`, not `len`,
    /// because a program is never empty and there is no `is_empty` to
    /// pair with.
    pub fn len_bits(&self) -> u8 {
        self.len
    }

    /// The Object-B dimension, if this is a G_K program.
    pub fn cond(&self) -> Option<u32> {
        self.cond
    }

    /// The signature universe the program runs under.
    pub fn order(&self) -> &'a [Prim] {
        self.order
    }
}

/// One program's run: its leaves plus the engine telemetry a single-run
/// caller reports. (Telemetry lives on the `Machine`, which the one-call
/// entry owns and drops, so it has to come back out here.)
#[derive(Debug)]
pub struct Run {
    pub leaves: Vec<Leaf>,
    /// Max transitions consumed by any branch path of this run.
    pub max_trans: u64,
}

/// Run one program to its leaves, owning the arenas.
///
/// The single-program entry (`blam q run`, one-off adjudications, tests).
/// Sweeps use [`Machine::run_into_with`] with a reused `Pool`/`Machine`
/// instead: this allocates a fresh pair per call by design.
///
/// # Panics
///
/// On a degenerate budget — see [`Budget::validate`].
pub fn run(prog: &QProgram, budget: &Budget) -> Run {
    let mut pool = Pool::new();
    let mut m = Machine::new();
    let mut leaves = Vec::new();
    m.run_into_with(&mut pool, prog, budget, &mut leaves);
    Run {
        leaves,
        max_trans: m.max_trans,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blc::enumerate::for_each_closed;
    use crate::blc::wire::enc_to_string;
    use crate::parse_all;
    use crate::quantum::reference as qeval;
    use crate::quantum::scalar::Dw;
    use crate::quantum::sig::FROZEN;
    use rayon::prelude::*;

    fn qeval_leaves(src: &str, order: &[Prim], budget: &Budget) -> Vec<Leaf> {
        let t = parse_all(src).unwrap();
        qeval::run(qeval::apply_signature(&t, order), budget)
    }

    /// Lockstep over every closed program of size 4..=max_n: identical leaf
    /// sequences (fate incl. full store, exact mass, contraction count).
    fn lockstep_population(max_n: u32, order: &[Prim], ref_budget: &Budget) {
        // Machine transition budget is engine-relative: generous, so only
        // the shared β/branch budgets bind.
        let fast_budget = Budget {
            trans: 1 << 26,
            ..*ref_budget
        };
        let mut programs: Vec<(u64, u8)> = Vec::new();
        for n in 4..=max_n {
            for_each_closed(n, &mut |enc, len| programs.push((enc, len)));
        }
        programs.par_iter().for_each_init(
            || (Pool::new(), Machine::new()),
            |(pool, m), &(enc, len)| {
                let src = enc_to_string(enc, len);
                let expect = qeval_leaves(&src, order, ref_budget);
                let mut got = Vec::new();
                m.run_into_with(
                    pool,
                    &QProgram::new(enc, len, None, order).expect("enumerator emits valid terms"),
                    &fast_budget,
                    &mut got,
                );
                assert_eq!(got, expect, "program {src}");
            },
        );
    }

    /// A jump is charged against the remaining budget, so a count near
    /// `u64::MAX` dies exactly where single steps would instead of
    /// wrapping past the cap.
    #[test]
    fn hop_charge_never_wraps_past_the_cap() {
        assert_eq!(hop_charge(5, 3, 10), Ok(8));
        assert_eq!(hop_charge(5, 5, 10), Ok(10));
        assert_eq!(hop_charge(5, 6, 10), Err(11));
        assert_eq!(hop_charge(u64::MAX - 1, 3, u64::MAX - 1), Err(u64::MAX));
        assert_eq!(hop_charge(u64::MAX - 4, 3, u64::MAX - 1), Ok(u64::MAX - 1));
        assert_eq!(hop_charge(u64::MAX - 1, 1, u64::MAX), Ok(u64::MAX));
        assert_eq!(hop_charge(u64::MAX, 1, u64::MAX), Err(u64::MAX));
        assert_eq!(
            hop_charge(0, u64::from(u32::MAX), u64::MAX),
            Ok(u64::from(u32::MAX))
        );
    }

    /// `is_canonical`'s one-instruction unary read agrees with the bit
    /// loop it replaced on every closed term to 22 bits (with every
    /// truncation and extension) and a dense low-word sweep.
    #[test]
    fn is_canonical_matches_the_bit_loop() {
        fn bit_loop(enc: u64, len: u8) -> bool {
            if len < 64 && enc >> len != 0 {
                return false;
            }
            let (mut i, mut pending) = (len, 1u32);
            while pending > 0 {
                if i < 2 {
                    return false;
                }
                if (enc >> (i - 1)) & 1 == 0 {
                    if (enc >> (i - 2)) & 1 == 1 {
                        pending += 1;
                    }
                    i -= 2;
                } else {
                    while i > 0 && (enc >> (i - 1)) & 1 == 1 {
                        i -= 1;
                    }
                    if i == 0 {
                        return false;
                    }
                    i -= 1;
                    pending -= 1;
                }
            }
            i == 0
        }
        for n in 4..=22 {
            for_each_closed(n, &mut |enc, len| {
                assert!(is_canonical(enc, len));
                for cut in 0..len {
                    let (e, l) = (enc >> (len - cut), cut);
                    assert_eq!(is_canonical(e, l), bit_loop(e, l));
                }
                for (e, l) in [
                    (enc << 1, len + 1),
                    (enc << 2 | 3, len + 2),
                    (enc | 1 << 40, len),
                ] {
                    assert_eq!(is_canonical(e, l), bit_loop(e, l), "{e:#x}/{l}");
                }
            });
        }
        for enc in 0..1u64 << 16 {
            for len in [1u8, 2, 9, 16, 17, 33, 63, 64] {
                assert_eq!(is_canonical(enc, len), bit_loop(enc, len));
                assert_eq!(is_canonical(!enc, len), bit_loop(!enc, len));
            }
        }
    }

    /// Run `prog` through the compressed and the uncompressed machine and
    /// demand identical leaves and `max_trans`.
    fn hops_agree(pool: &mut Pool, m: &mut Machine, prog: &QProgram, budget: &Budget) -> u64 {
        let mut run = |pool: &mut Pool, hops: bool| {
            pool.clear();
            let root = pool.decode_u64(prog.enc, prog.len).expect("canonical");
            let sig = pool.apply_signature(root, prog.order);
            let mut leaves = Vec::new();
            m.envs.clear();
            m.stack.clear();
            if hops {
                m.run_into_impl::<true>(pool, sig, NIL, 0, 0, budget, &mut leaves);
            } else {
                m.run_into_impl::<false>(pool, sig, NIL, 0, 0, budget, &mut leaves);
            }
            (leaves, m.max_trans)
        };
        let got = run(pool, true);
        let want = run(pool, false);
        assert_eq!(
            got, want,
            "program {:#x}/{} at {budget:?}",
            prog.enc, prog.len
        );
        got.1
    }

    /// Hop compression is invisible: every closed program to 22 bits,
    /// with the transition cap from starved to ample, gives the
    /// uncompressed machine's leaves and `max_trans`.
    #[test]
    fn hop_compression_matches_the_uncompressed_machine() {
        let mut programs: Vec<(u64, u8)> = Vec::new();
        for n in 4..=22 {
            for_each_closed(n, &mut |enc, len| programs.push((enc, len)));
        }
        programs.par_iter().for_each_init(
            || (Pool::new(), Machine::new()),
            |(pool, m), &(enc, len)| {
                let prog = QProgram::new(enc, len, None, &FROZEN).expect("valid");
                for trans in [1, 2, 7, 50, 777, 4099, 1 << 20, 1 << 26] {
                    let budget = Budget {
                        trans,
                        ..Budget::default()
                    };
                    hops_agree(pool, m, &prog, &budget);
                }
            },
        );
    }

    /// Branches share the env arena, so a chain one branch compresses is
    /// re-entered compressed by its sibling. `λh m n c t. (λx. (λy₁. …
    /// (λy_k. B) y_{k−1} …) x) I` binds an alias chain and B forks on a
    /// measurement, then forces the chain in both branches — once through
    /// a fresh selector cell (`meas (new I) y_k y_k`: the sibling meets
    /// the compressed suffix mid-walk) and once by looking `y_k` up
    /// directly (`meas (new I) (λq. y_k) (λq. y_k) I`: the sibling's first
    /// read is the compressed cell). Every transition cap through the
    /// whole run, both machines.
    #[test]
    fn hop_compression_is_exact_across_measurement_branches() {
        use crate::blc::{app, lam, var};
        let mut pool = Pool::new();
        let mut m = Machine::new();
        for (k, direct) in [1u32, 2, 5, 9]
            .into_iter()
            .flat_map(|k| [(k, false), (k, true)])
        {
            let d = 1 + k; // binders between the signature and the body
            let meas = var(4 + d);
            let new = var(3 + d);
            let coin = app(meas, app(new, lam(var(1))));
            let mut t = if direct {
                let f = || lam(var(2));
                app(app(app(coin, f()), f()), lam(var(1)))
            } else {
                app(app(coin, var(1)), var(1))
            };
            for _ in 0..k {
                t = app(lam(t), var(1));
            }
            t = app(lam(t), lam(var(1)));
            for _ in 0..5 {
                t = lam(t);
            }
            let run = |pool: &mut Pool, m: &mut Machine, budget: &Budget, hops: bool| {
                pool.clear();
                let root = pool.from_term(&t);
                let sig = pool.apply_signature(root, &FROZEN);
                let mut leaves = Vec::new();
                m.envs.clear();
                m.stack.clear();
                if hops {
                    m.run_into_impl::<true>(pool, sig, NIL, 0, 0, budget, &mut leaves);
                } else {
                    m.run_into_impl::<false>(pool, sig, NIL, 0, 0, budget, &mut leaves);
                }
                (leaves, m.max_trans)
            };
            let full = run(&mut pool, &mut m, &Budget::default(), false);
            assert_eq!(full.0.len(), 2, "k={k}: the measurement forks");
            assert!(
                full.0.iter().all(|l| matches!(l.fate, Fate::Halt(_))),
                "k={k}"
            );
            for trans in 1..=full.1 + 2 {
                let budget = Budget {
                    trans,
                    ..Budget::default()
                };
                assert_eq!(
                    run(&mut pool, &mut m, &budget, true),
                    run(&mut pool, &mut m, &budget, false),
                    "k={k} direct={direct} trans={trans}"
                );
            }
        }
    }

    /// The 18- and 20-bit census Unknowns are Ω-shaped alias builders:
    /// at β 4096 the k-th β forces a k-deep chain. Pin the canonical
    /// transition count, then sweep the cap through first walks, jumps,
    /// and chain ends.
    #[test]
    fn hop_compression_is_exact_at_every_cap_inside_alias_chains() {
        let mut pool = Pool::new();
        let mut m = Machine::new();
        for bits in ["010001101000011010", "00010001101000011010"] {
            let enc = u64::from_str_radix(bits, 2).unwrap();
            let prog = QProgram::new(enc, bits.len() as u8, None, &FROZEN).expect("valid");
            let census = Budget {
                trans: 1 << 26,
                ..Budget::default()
            };
            let full = hops_agree(&mut pool, &mut m, &prog, &census);
            assert!(full > 8_000_000, "{bits}: {full} transitions");
            for trans in (1..20_000).chain((20_000..2_000_000).step_by(9973)) {
                let budget = Budget {
                    trans,
                    ..Budget::default()
                };
                hops_agree(&mut pool, &mut m, &prog, &budget);
            }
            for beta in [2, 10, 100, 1000] {
                let budget = Budget { beta, ..census };
                hops_agree(&mut pool, &mut m, &prog, &budget);
            }
        }
    }

    #[test]
    fn lockstep_full_population_frozen_order() {
        lockstep_population(24, &FROZEN, &Budget::default());
    }

    #[test]
    fn lockstep_second_order() {
        // A different permutation exercises different prim adjacencies.
        let order = [Prim::New, Prim::Meas, Prim::Cnot, Prim::T, Prim::H];
        lockstep_population(20, &order, &Budget::default());
    }

    #[test]
    fn lockstep_extended_six_prim_universe() {
        // Alternate universe: the frozen five plus S — six binders'
        // worth of signature, exercising arbitrary-length application
        // and the extended gate dispatch on both engines.
        let order = [Prim::H, Prim::Meas, Prim::New, Prim::Cnot, Prim::T, Prim::S];
        lockstep_population(18, &order, &Budget::default());
    }

    #[test]
    fn lockstep_pauli_universe() {
        // Clifford-only alternate universe with X/Z in gate position.
        let order = [Prim::X, Prim::Meas, Prim::New, Prim::Z, Prim::S];
        lockstep_population(18, &order, &Budget::default());
    }

    #[test]
    fn sxz_gates_exact() {
        // Exact single-qubit actions through the machine:
        // S(H|0⟩) = (|0⟩ + i|1⟩)/√2; X|0⟩ = |1⟩; Z(H|0⟩) = (|0⟩ − |1⟩)/√2.
        let build = |gates: &[Prim]| {
            let mut pool = Pool::new();
            let nw = pool.push(Node::Prim(Prim::New));
            let dummy = pool.push(Node::Prim(Prim::T));
            let mut cur = pool.push(Node::App(nw, dummy));
            for &g in gates {
                let pn = pool.push(Node::Prim(g));
                cur = pool.push(Node::App(pn, cur));
            }
            let leaves = run_root(&mut pool, cur);
            assert_eq!(leaves.len(), 1);
            match &leaves[0].fate {
                Fate::Halt(store) => store.amps().to_vec(),
                other => panic!("unexpected fate {other:?}"),
            }
        };
        let h = Dw {
            a: 1,
            b: 0,
            c: 0,
            d: 0,
            k: 1,
        };
        let ih = Dw {
            a: 0,
            b: 0,
            c: 1,
            d: 0,
            k: 1,
        };
        let s_plus = build(&[Prim::H, Prim::S]);
        assert_eq!(s_plus[0].reduce(), h);
        assert_eq!(s_plus[1].reduce(), ih);
        let x0 = build(&[Prim::X]);
        assert_eq!(x0[0], Dw::ZERO);
        assert_eq!(x0[1].reduce(), Dw::ONE);
        let z_plus = build(&[Prim::H, Prim::Z]);
        assert_eq!(z_plus[0].reduce(), h);
        assert_eq!(z_plus[1].reduce(), h.neg().unwrap());
    }

    #[test]
    fn lockstep_beta_boundary() {
        // Tiny β budgets: the Unknown/Halt boundary must mirror exactly
        // (the reference performs the β-th contraction, then declares Unknown at the
        // next check — before any further effect).
        for beta in [1u64, 3, 8, 64] {
            let b = Budget {
                beta,
                ..Budget::default()
            };
            lockstep_population(18, &FROZEN, &b);
        }
        // β = 0 is the one point below the boundary where the mirror
        // CANNOT hold: the reference tests before selecting a redex, the
        // fast machine after the contraction it charged, so a program
        // needing no contraction would Halt on one and be Unknown on the
        // other. Both engines refuse the budget instead — one shared
        // `validate`, so the refusal cannot drift to one side.
        for bad in [
            Budget {
                beta: 0,
                ..Budget::default()
            },
            Budget {
                trans: 0,
                ..Budget::default()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?} accepted");
        }
        assert!(Budget::default().validate().is_ok());
    }

    #[test]
    fn church_numerals_agree_across_the_two_builders() {
        // `sig::church_numeral` (tree) and `Pool::numeral` (arena) build
        // Object B's dimension argument independently. A skeleton built
        // from one and a run from the other would adjudicate different
        // programs, so pin them structurally equal.
        fn same(pool: &Pool, a: u32, b: u32) -> bool {
            match (pool.node(a), pool.node(b)) {
                (Node::Var(x), Node::Var(y)) => x == y,
                (Node::Lam(x), Node::Lam(y)) => same(pool, x, y),
                (Node::App(f1, a1), Node::App(f2, a2)) => same(pool, f1, f2) && same(pool, a1, a2),
                _ => false,
            }
        }
        for k in 0..6u32 {
            let mut pool = Pool::new();
            let arena = pool.numeral(k);
            let tree = pool.from_term(&crate::quantum::sig::church_numeral(k));
            assert!(same(&pool, arena, tree), "k={k}");
        }
    }

    #[test]
    fn lockstep_branch_capacity() {
        for max_branches in [1usize, 2, 3] {
            let b = Budget {
                max_branches,
                ..Budget::default()
            };
            lockstep_population(20, &FROZEN, &b);
        }
    }

    #[test]
    fn lockstep_qubit_capacity() {
        for max_qubits in [1usize, 2] {
            let b = Budget {
                max_qubits,
                ..Budget::default()
            };
            lockstep_population(20, &FROZEN, &b);
        }
    }

    // ---- direct machine vectors (pool-built, independent of the reference) --

    fn run_root(pool: &mut Pool, root: u32) -> Vec<Leaf> {
        let mut m = Machine::new();
        let mut leaves = Vec::new();
        let budget = Budget {
            trans: 1 << 26,
            ..Budget::default()
        };
        m.run_into(pool, root, &budget, &mut leaves);
        leaves
    }

    #[test]
    fn neutral_propagates_through_prim_frames() {
        // λx. h (cnot x (λy.y)) — x rigid: the cnot AND the h stay symbolic,
        // the λy.y must NOT species-Err against the stale h frame, and the
        // whole term halts with no contractions and no store effects.
        let mut pool = Pool::new();
        let x = pool.push(Node::Var(1));
        let cn = pool.push(Node::Prim(Prim::Cnot));
        let cx = pool.push(Node::App(cn, x));
        let idv = pool.push(Node::Var(1));
        let idl = pool.push(Node::Lam(idv));
        let cxi = pool.push(Node::App(cx, idl));
        let h = pool.push(Node::Prim(Prim::H));
        let hb = pool.push(Node::App(h, cxi));
        let root = pool.push(Node::Lam(hb));
        let leaves = run_root(&mut pool, root);
        assert_eq!(leaves.len(), 1);
        assert!(matches!(leaves[0].fate, Fate::Halt(ref s) if s.live_count() == 0));
        assert_eq!(leaves[0].mass, Some(Dw::ONE));
        assert_eq!(leaves[0].steps, 0);
    }

    #[test]
    fn bell_state_exact_on_machine() {
        // λn.λm.λc.λt.λh. c (h (n n)) (n n) under order [new,meas,cnot,t,h].
        use crate::blc::term::{app, lam, var};
        let body = app(
            app(var(3), app(var(1), app(var(5), var(5)))),
            app(var(5), var(5)),
        );
        let p = lam(lam(lam(lam(lam(body)))));
        let mut pool = Pool::new();
        let root = pool.from_term(&p);
        let sig =
            pool.apply_signature(root, &[Prim::New, Prim::Meas, Prim::Cnot, Prim::T, Prim::H]);
        let leaves = run_root(&mut pool, sig);
        assert_eq!(leaves.len(), 1);
        match &leaves[0].fate {
            Fate::Halt(store) => {
                assert_eq!(store.live_count(), 2);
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

    #[test]
    fn stale_epoch_and_same_qubit_on_machine() {
        // cnot-pair sharing (the only way handle values duplicate), then a
        // selector that reuses a consumed epoch / passes coincident qubits.
        fn cnot_pair(pool: &mut Pool) -> u32 {
            let n1 = pool.push(Node::Prim(Prim::New));
            let h1 = pool.push(Node::Prim(Prim::H));
            let q1 = pool.push(Node::App(n1, h1));
            let n2 = pool.push(Node::Prim(Prim::New));
            let h2 = pool.push(Node::Prim(Prim::H));
            let q2 = pool.push(Node::App(n2, h2));
            let cn = pool.push(Node::Prim(Prim::Cnot));
            let c1 = pool.push(Node::App(cn, q1));
            pool.push(Node::App(c1, q2))
        }
        // pair (λa.λb. cnot a (t a)) → StaleEpoch
        let mut pool = Pool::new();
        let pair = cnot_pair(&mut pool);
        let a2 = pool.push(Node::Var(2));
        let cn = pool.push(Node::Prim(Prim::Cnot));
        let ca = pool.push(Node::App(cn, a2));
        let tp = pool.push(Node::Prim(Prim::T));
        let a2b = pool.push(Node::Var(2));
        let ta = pool.push(Node::App(tp, a2b));
        let body = pool.push(Node::App(ca, ta));
        let l1 = pool.push(Node::Lam(body));
        let sel = pool.push(Node::Lam(l1));
        let root = pool.push(Node::App(pair, sel));
        let leaves = run_root(&mut pool, root);
        assert_eq!(leaves.len(), 1);
        assert!(matches!(leaves[0].fate, Fate::Err(ErrKind::StaleEpoch)));

        // pair (λa.λb. cnot a a) → SameQubit
        let mut pool = Pool::new();
        let pair = cnot_pair(&mut pool);
        let a2 = pool.push(Node::Var(2));
        let cn = pool.push(Node::Prim(Prim::Cnot));
        let ca = pool.push(Node::App(cn, a2));
        let a2b = pool.push(Node::Var(2));
        let body = pool.push(Node::App(ca, a2b));
        let l1 = pool.push(Node::Lam(body));
        let sel = pool.push(Node::Lam(l1));
        let root = pool.push(Node::App(pair, sel));
        let leaves = run_root(&mut pool, root);
        assert_eq!(leaves.len(), 1);
        assert!(matches!(leaves[0].fate, Fate::Err(ErrKind::SameQubit)));
    }

    #[test]
    fn species_err_before_effect_on_machine() {
        // h (λx. new x): Err fires before the λ's interior runs — nothing
        // allocates, mass stays ONE.
        let mut pool = Pool::new();
        let nw = pool.push(Node::Prim(Prim::New));
        let x = pool.push(Node::Var(1));
        let nx = pool.push(Node::App(nw, x));
        let lam = pool.push(Node::Lam(nx));
        let h = pool.push(Node::Prim(Prim::H));
        let root = pool.push(Node::App(h, lam));
        let leaves = run_root(&mut pool, root);
        assert_eq!(leaves.len(), 1);
        assert!(matches!(leaves[0].fate, Fate::Err(ErrKind::Species)));
        assert_eq!(leaves[0].mass, Some(Dw::ONE));
    }

    #[test]
    fn first_nondyadic_witness_at_45() {
        // The measured leaf-mass threshold: sizes 42–44 are clean over
        // 2.87B programs (β=512 hunt); n=45 yields
        // exactly one witness program, λ⁵. meas (h (t (h (new t)))) —
        // the predicted h·t·h sandwich, found tight. Both branches halt
        // with masses (2±√2)/4: individually irrational, summing to 1,
        // so Ω_success itself stays dyadic through 45. Pinned through
        // BOTH engines.
        let bits = "000000000001111100111111001100111111001111010";
        let t = parse_all(bits).unwrap();
        let expect = qeval::run(qeval::apply_signature(&t, &FROZEN), &Budget::default());
        let mut pool = Pool::new();
        let root = pool.from_term(&t);
        let sig = pool.apply_signature(root, &FROZEN);
        let mut m = Machine::new();
        let mut got = Vec::new();
        let budget = Budget {
            trans: 1 << 26,
            ..Budget::default()
        };
        m.run_into(&mut pool, sig, &budget, &mut got);
        assert_eq!(got, expect);
        assert_eq!(got.len(), 2);
        let p0 = Dw {
            a: 2,
            b: 1,
            c: 0,
            d: -1,
            k: 4,
        }
        .reduce();
        let p1 = Dw {
            a: 2,
            b: -1,
            c: 0,
            d: 1,
            k: 4,
        }
        .reduce();
        let masses: Vec<Dw> = got.iter().map(|l| l.mass.unwrap().reduce()).collect();
        assert!(masses.contains(&p0) && masses.contains(&p1));
        assert!(got
            .iter()
            .all(|l| matches!(l.fate, Fate::Halt(ref s) if s.live_count() == 0)));
    }

    #[test]
    fn first_fate_divergent_nondyadic_witness_at_53() {
        // Counterexample to the swap-involution pairing claim: a Church boolean
        // fate-splits on ONE argument, because reduction continues under
        // binders. λ⁵. (meas (h (t (h (new t))))) (t t): outcome 0 gives
        // true (t t) → λy. t t, and t t fires Species Err under the binder
        // at mass (2+√2)/4; outcome 1 gives false (t t) → λy.y, halting at
        // mass (2−√2)/4. One continuation — no size-preserving swap mate —
        // so this is the minimal-family candidate for the first non-dyadic
        // Ω_success contribution (cancellation at n=53 would need a global
        // enumeration identity, no mechanism known). Pinned cross-engine.
        use crate::blc::term::{app, lam, var};
        let bits = "00000000000101111100111111001100111111001111010011010";
        let t = parse_all(bits).unwrap();
        assert_eq!(t.bit_size(), 53);
        // λh λm λn λc λt. (m (h (t (h (n t))))) (t t) under the frozen order.
        let sandwich = app(
            var(4),
            app(var(5), app(var(1), app(var(5), app(var(3), var(1))))),
        );
        let built = lam(lam(lam(lam(lam(app(sandwich, app(var(1), var(1))))))));
        assert_eq!(t, built);
        let expect = qeval::run(qeval::apply_signature(&t, &FROZEN), &Budget::default());
        let mut pool = Pool::new();
        let root = pool.from_term(&t);
        let sig = pool.apply_signature(root, &FROZEN);
        let mut m = Machine::new();
        let mut got = Vec::new();
        let budget = Budget {
            trans: 1 << 26,
            ..Budget::default()
        };
        m.run_into(&mut pool, sig, &budget, &mut got);
        assert_eq!(got, expect);
        assert_eq!(got.len(), 2);
        // Depth-first, outcome-0 first: Err(Species) then Halt.
        assert!(matches!(got[0].fate, Fate::Err(ErrKind::Species)));
        assert!(matches!(got[1].fate, Fate::Halt(ref s) if s.live_count() == 0));
        let w_plus = Dw {
            a: 2,
            b: 1,
            c: 0,
            d: -1,
            k: 4,
        }
        .reduce();
        let w_minus = Dw {
            a: 2,
            b: -1,
            c: 0,
            d: 1,
            k: 4,
        }
        .reduce();
        assert_eq!(got[0].mass.unwrap().reduce(), w_plus);
        assert_eq!(got[1].mass.unwrap().reduce(), w_minus);
    }

    #[test]
    fn ht_measure_weights_exact_on_machine() {
        // meas (h (t (h (new h)))): P(0) = (2+√2)/4, P(1) = (2−√2)/4.
        let mut pool = Pool::new();
        let nw = pool.push(Node::Prim(Prim::New));
        let harg = pool.push(Node::Prim(Prim::H));
        let mut cur = pool.push(Node::App(nw, harg));
        for p in [Prim::H, Prim::T, Prim::H, Prim::Meas] {
            let pn = pool.push(Node::Prim(p));
            cur = pool.push(Node::App(pn, cur));
        }
        let leaves = run_root(&mut pool, cur);
        assert_eq!(leaves.len(), 2);
        let total = leaves
            .iter()
            .fold(Dw::ZERO, |acc, l| acc.add(l.mass.unwrap()).unwrap());
        assert_eq!(total.reduce(), Dw::ONE);
        let p0 = Dw {
            a: 2,
            b: 1,
            c: 0,
            d: -1,
            k: 4,
        }
        .reduce();
        let p1 = Dw {
            a: 2,
            b: -1,
            c: 0,
            d: 1,
            k: 4,
        }
        .reduce();
        let masses: Vec<Dw> = leaves.iter().map(|l| l.mass.unwrap().reduce()).collect();
        assert!(masses.contains(&p0) && masses.contains(&p1));
    }

    /// `QProgram::new` is the only door, so the validation behind it is
    /// what stands between a malformed packed pair and the decoder's
    /// `expect` in `run_into_with`.
    #[test]
    fn qprogram_refuses_lengths_and_non_canonical_encodings() {
        use super::BadProgram;
        let of = |bits: &str| {
            let mut enc = 0u64;
            for c in bits.bytes() {
                enc = enc << 1 | u64::from(c == b'1');
            }
            QProgram::new(enc, bits.len() as u8, None, &FROZEN)
        };
        assert!(of("0010").is_ok());
        assert!(of("010001101000011010").is_ok(), "omega");
        // Truncated, over-long, and two-terms-in-one all fail.
        for bad in ["00", "0", "1", "00100010", "00101", "0100"] {
            assert!(matches!(
                of(bad),
                Err(BadProgram::NotCanonical { .. }) | Err(BadProgram::Length(_))
            ));
        }
        assert_eq!(
            QProgram::new(0, 0, None, &FROZEN).unwrap_err(),
            BadProgram::Length(0)
        );
        assert_eq!(
            QProgram::new(0b0010, 65, None, &FROZEN).unwrap_err(),
            BadProgram::Length(65)
        );
        // Bits set above `len` make the pair ambiguous, not merely wide.
        assert_eq!(
            QProgram::new(0b1_0010, 4, None, &FROZEN).unwrap_err(),
            BadProgram::NotCanonical {
                enc: 0b1_0010,
                len: 4
            }
        );
        // And the whole enumerated population passes, at every size the
        // census actually walks.
        for n in 4..=22 {
            for_each_closed(n, &mut |enc, len| {
                let p = QProgram::new(enc, len, None, &FROZEN).expect("closed term");
                assert_eq!((p.enc(), p.len_bits()), (enc, len));
            });
        }
    }
}
