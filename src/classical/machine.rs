//! The fast path: a defunctionalized Crégut KN machine (≡ NbE, per
//! Biernacka et al. APLAS 2020) that streams the normal form's BLC bits
//! straight into a sink during readback — the normal form is never
//! materialized unless the sink chooses to.
//!
//! Conventions: de Bruijn indices (1-based) in syntax, levels (1-based) in
//! values; index = depth − level + 1 at readback. Call-by-name, so β-step
//! counts match leftmost-outermost reduction exactly (García-Pérez &
//! Nogueira lockstep) — differential-tested against
//! `classical::reference::normalize`. Explicit stacks throughout; nothing
//! here recurses.

use crate::blc::{wire, Term};
use crate::classical::OutOfFuel;

/// Term arena node. Children are indices into the pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Node {
    Var(u32),
    Lam(u32),
    App(u32, u32),
}

/// Compact 8-byte internal representation of a [`Pool`] node.
///
/// Layout (top 2 bits = tag):
/// - `00`: `Var(n)` — low 32 bits hold `n: u32`.
/// - `01`: `Lam(b)` — low 32 bits hold `b: u32`.
/// - `10`: `App(f, a)` where `f` is not a `Lam` — bits 61..31 = `f`, bits 30..0 = `a`.
/// - `11`: `App(f, a)` where `f` is a `Lam` — bits 61..31 = `f`, bits 30..0 = `a`
///   (direct syntactic β-redex; lets the KN machine fuse `App`+`Lam`
///   without touching the continuation stack).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PackedNode(u64);

const _: () = assert!(std::mem::size_of::<PackedNode>() == 8);

impl PackedNode {
    const TAG_SHIFT: u32 = 62;
    const TAG_VAR: u64 = 0;
    const TAG_LAM: u64 = 1;
    const TAG_APP: u64 = 2;
    const TAG_APP_LAM: u64 = 3;
    const MASK31: u64 = (1u64 << 31) - 1;

    #[inline(always)]
    fn var(n: u32) -> Self {
        Self(u64::from(n))
    }

    #[inline(always)]
    fn lam(b: u32) -> Self {
        Self((Self::TAG_LAM << Self::TAG_SHIFT) | u64::from(b))
    }

    #[inline(always)]
    fn app(f: u32, a: u32) -> Self {
        debug_assert!(f < (1 << 31) && a < (1 << 31));
        Self((Self::TAG_APP << Self::TAG_SHIFT) | (u64::from(f) << 31) | u64::from(a))
    }

    #[inline(always)]
    fn app_lam(f: u32, a: u32) -> Self {
        debug_assert!(f < (1 << 31) && a < (1 << 31));
        Self((Self::TAG_APP_LAM << Self::TAG_SHIFT) | (u64::from(f) << 31) | u64::from(a))
    }

    #[inline(always)]
    fn tag(self) -> u64 {
        self.0 >> Self::TAG_SHIFT
    }

    #[inline(always)]
    fn is_var(self) -> bool {
        self.tag() == Self::TAG_VAR
    }

    #[inline(always)]
    fn is_lam(self) -> bool {
        self.tag() == Self::TAG_LAM
    }

    #[inline(always)]
    fn var_idx(self) -> u32 {
        self.0 as u32
    }

    #[inline(always)]
    fn lam_body(self) -> u32 {
        self.0 as u32
    }

    #[inline(always)]
    fn app_parts(self) -> (u32, u32) {
        (
            ((self.0 >> 31) & Self::MASK31) as u32,
            (self.0 & Self::MASK31) as u32,
        )
    }

    #[inline(always)]
    fn unpack(self) -> Node {
        match self.tag() {
            Self::TAG_VAR => Node::Var(self.var_idx()),
            Self::TAG_LAM => Node::Lam(self.lam_body()),
            _ => {
                let (f, a) = self.app_parts();
                Node::App(f, a)
            }
        }
    }
}

/// [`wire::Build`] into a [`Pool`], noting in passing whether any App
/// closed over a Lam function child — the pre-scan question, answered
/// at decode time (see [`Pool::has_redex`]) — and accumulating the
/// term's bit size for [`Pool::bit_size`].
struct RedexScan<'a> {
    pool: &'a mut Pool,
    redex: bool,
    bits: u64,
}

impl wire::Build for RedexScan<'_> {
    type Id = u32;
    #[inline]
    fn var(&mut self, n: u32) -> u32 {
        self.bits += n as u64 + 1;
        self.pool.push_packed(PackedNode::var(n))
    }
    #[inline]
    fn lam(&mut self, b: u32) -> u32 {
        self.bits += 2;
        self.pool.push_packed(PackedNode::lam(b))
    }
    #[inline]
    fn app(&mut self, f: u32, a: u32) -> u32 {
        self.bits += 2;
        let is_lam = self.pool.nodes[f as usize].is_lam();
        self.redex |= is_lam;
        let pn = if is_lam {
            PackedNode::app_lam(f, a)
        } else {
            PackedNode::app(f, a)
        };
        self.pool.push_packed(pn)
    }
}

/// Flat term storage, reused across terms via `clear`.
#[derive(Debug, Default)]
pub struct Pool {
    nodes: Vec<PackedNode>,
    /// `decode`'s build stack, owned by the pool so the hot loop
    /// allocates nothing per term (every closed term opens with `00` or
    /// `01`, so an inline stack malloc'd on every one of census n=36's
    /// 11.1M decodes). Deliberately NOT touched by `clear`: `clear`'s
    /// soundness argument is about `decoded`, and this buffer carries no
    /// term state.
    dwork: Vec<wire::Pending<u32>>,
    /// `(root, has_redex, bit_size)` for the most recent [`Pool::decode`].
    /// That decode already visits every node it builds, so it settles both
    /// the pre-scan and bit-size questions in passing; [`Pool::has_redex`]
    /// and [`Pool::bit_size`] read them back in O(1) with no allocation.
    /// `None` when no decode owns the current arena contents.
    decoded: Option<(u32, bool, u64)>,
}

impl Pool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.nodes.clear();
        // Indices are about to be reused, so the cached root no longer
        // names the term it was computed from. Dropping it here is what
        // makes the cache sound (see `has_redex`).
        self.decoded = None;
    }

    /// The node at `id`. Arena indices come from `push`/`decode*`, so an
    /// out-of-range id is a caller bug and panics.
    #[inline]
    pub fn node(&self, id: u32) -> Node {
        self.nodes[id as usize].unpack()
    }

    /// Number of nodes currently in the arena.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    #[inline(always)]
    fn push_packed(&mut self, n: PackedNode) -> u32 {
        let id = self.nodes.len() as u32;
        self.nodes.push(n);
        id
    }

    /// Append a node, returning its index. Public so callers can splice a
    /// decoded term into a larger context (slot search closes candidates
    /// under rigid binders this way) without a second decode pass.
    #[inline]
    pub fn push(&mut self, n: Node) -> u32 {
        let pn = match n {
            Node::Var(v) => PackedNode::var(v),
            Node::Lam(b) => PackedNode::lam(b),
            Node::App(f, a) => {
                assert!(
                    f < (1 << 31) && a < (1 << 31),
                    "term arena exceeds 2^31 nodes"
                );
                if (f as usize) < self.nodes.len() && self.nodes[f as usize].is_lam() {
                    PackedNode::app_lam(f, a)
                } else {
                    PackedNode::app(f, a)
                }
            }
        };
        self.push_packed(pn)
    }

    /// Decode one BLC term off a bit stream (the one wire-grammar
    /// decoder in [`wire`], building into this arena). Returns the
    /// root index.
    pub fn decode(&mut self, bits: &mut impl Iterator<Item = bool>) -> Option<u32> {
        self.decode_bits(bits)
    }

    fn decode_bits(&mut self, bits: &mut impl wire::Bits) -> Option<u32> {
        // The build stack is taken out for the duration and put back
        // whole, so an early EOF return cannot leak the buffer.
        let mut work = std::mem::take(&mut self.dwork);
        // The builder wrapper accumulates the pre-scan answer for free:
        // every App the decode builds is tested as it closes, on a child
        // index that is already hot. Equivalent to a full re-traversal
        // because the decoder visits exactly the nodes of the term it
        // returns.
        let mut b = RedexScan {
            pool: self,
            redex: false,
            bits: 0,
        };
        let r = wire::decode(bits, &mut work, &mut b);
        let redex = b.redex;
        let bit_size = b.bits;
        self.dwork = work;
        if let Some(root) = r {
            self.decoded = Some((root, redex, bit_size));
        }
        r
    }

    #[inline]
    pub fn decode_u64(&mut self, enc: u64, len: u8) -> Option<u32> {
        if len == 0 || len > 64 {
            return None;
        }
        if self.nodes.len() > (1 << 30) - 32 {
            return self.decode_bits(&mut wire::Packed::new(enc, len));
        }
        // Fast stack-allocated decoder specialized for packed u64 terms:
        // for len <= 64, total nodes <= 32 and stack depth <= 32 (every
        // node or pending push consumes >= 2 bits, so `out < 32` and `sp < 32`
        // hold identically at every write). Writes directly into reserved
        // spare capacity (single `set_len` at exit), peels leading `00`
        // lambdas without pushing them onto `work`, avoids zeroing the stack
        // array, and packs `f`'s `is_lam` bit into bit 31 of `work[sp]`.
        const W_TAG: u32 = 1 << 30;
        const W_LAM: u32 = W_TAG;
        const W_APP0: u32 = W_TAG | 1;
        const LAM_BIT: u32 = 1 << 31;
        const IDX_MASK: u32 = (1 << 30) - 1;
        let mut work = [std::mem::MaybeUninit::<u32>::uninit(); 32];
        let mut sp = 0usize;
        let mut left = len as u32;
        let mut bits = if len == 64 { enc } else { enc << (64 - len) };
        let start_left = left;
        let lead_lams = (bits.leading_zeros() >> 1).min(left >> 1);
        if lead_lams != 0 {
            let consumed = lead_lams * 2;
            if consumed >= left {
                return None;
            }
            bits <<= consumed;
            left -= consumed;
        }
        let mut redex = false;
        self.nodes.reserve(32);
        let base = self.nodes.len();
        let spare = self.nodes.spare_capacity_mut();
        let mut out = 0usize;

        loop {
            if left == 0 {
                return None;
            }
            if (bits as i64) < 0 {
                // Variable `1^n 0`: leading_ones gives n directly.
                let n = bits.leading_ones();
                if n >= left {
                    return None;
                }
                let consumed = n + 1;
                bits = if consumed == 64 { 0 } else { bits << consumed };
                left -= consumed;
                let mut done = (base + out) as u32;
                let mut done_is_lam = false;
                debug_assert!(out < 32);
                // SAFETY: every emitted node consumes >= 2 bits, and `start_left <= 64`,
                // so `out + lead_lams <= 32 <= spare.len()`.
                unsafe {
                    spare.get_unchecked_mut(out).write(PackedNode::var(n));
                }
                out += 1;
                loop {
                    if sp == 0 {
                        for _ in 0..lead_lams {
                            let id = (base + out) as u32;
                            debug_assert!(out < 32);
                            // SAFETY: same total-node bound `out < 32 <= spare.len()`.
                            unsafe {
                                spare.get_unchecked_mut(out).write(PackedNode::lam(done));
                            }
                            out += 1;
                            done = id;
                        }
                        // SAFETY: `spare[..out]` was initialized in order and `out <= 32 <= spare.len()`.
                        unsafe {
                            self.nodes.set_len(base + out);
                        }
                        self.decoded = Some((done, redex, (start_left - left) as u64));
                        return Some(done);
                    }
                    sp -= 1;
                    // SAFETY: `work[sp]` was written before `sp` was incremented, and `sp < 32`.
                    let top = unsafe { work.get_unchecked(sp).assume_init() };
                    if (top & W_TAG) != 0 {
                        if top == W_LAM {
                            let id = (base + out) as u32;
                            debug_assert!(out < 32);
                            // SAFETY: `out < 32 <= spare.len()`.
                            unsafe {
                                spare.get_unchecked_mut(out).write(PackedNode::lam(done));
                            }
                            out += 1;
                            done = id;
                            done_is_lam = true;
                        } else {
                            // W_APP0: stash function child index with `is_lam` in bit 31.
                            // SAFETY: `sp < 32` (just decremented from valid `<= 32`).
                            unsafe {
                                work.get_unchecked_mut(sp).write(if done_is_lam {
                                    done | LAM_BIT
                                } else {
                                    done
                                });
                            }
                            sp += 1;
                            break;
                        }
                    } else {
                        let is_lam = (top & LAM_BIT) != 0;
                        let f = top & IDX_MASK;
                        redex |= is_lam;
                        let pn = if is_lam {
                            PackedNode::app_lam(f, done)
                        } else {
                            PackedNode::app(f, done)
                        };
                        let id = (base + out) as u32;
                        debug_assert!(out < 32);
                        // SAFETY: `out < 32 <= spare.len()`.
                        unsafe {
                            spare.get_unchecked_mut(out).write(pn);
                        }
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
                debug_assert!(sp < 32);
                // SAFETY: `left >= 2` implies at most 62 bits consumed so far, hence `sp <= 31`.
                unsafe {
                    work.get_unchecked_mut(sp)
                        .write(if is_app { W_APP0 } else { W_LAM });
                }
                sp += 1;
            }
        }
    }

    /// Decode a '0'/'1' string (whitespace ignored) that must encode
    /// EXACTLY one term. `None` on a truncated stream, on any other
    /// character (a stray byte is malformed input, never silently a `0`),
    /// and on bits left over past the term — the code is prefix-free, so
    /// a complete prefix of a longer string is a *different* program and
    /// must not be silently substituted for it.
    ///
    /// Use [`Pool::decode`] where a prefix parse is what is wanted.
    pub fn decode_str(&mut self, s: &str) -> Option<u32> {
        let mut bad = false;
        let mut bits = s
            .chars()
            .filter(|c| !c.is_whitespace())
            .map_while(|c| match c {
                '0' => Some(false),
                '1' => Some(true),
                _ => {
                    bad = true;
                    None
                }
            });
        let root = self.decode(&mut bits);
        // Drains the iterator, which also releases its `&mut bad` borrow.
        let leftover = bits.count();
        if bad || leftover > 0 {
            return None;
        }
        root
    }

    /// Import a reference-side term. Iterative, so a term as deep as a
    /// long input list imports without touching the call stack.
    pub fn from_term(&mut self, t: &Term) -> u32 {
        enum W<'a> {
            T(&'a Term),
            Lam,
            App,
        }
        let mut work = vec![W::T(t)];
        let mut done: Vec<u32> = Vec::new();
        while let Some(w) = work.pop() {
            match w {
                W::T(Term::Var(n)) => done.push(self.push(Node::Var(*n))),
                W::T(Term::Lam(b)) => {
                    work.push(W::Lam);
                    work.push(W::T(b));
                }
                W::T(Term::App(f, a)) => {
                    work.push(W::App);
                    work.push(W::T(a));
                    work.push(W::T(f));
                }
                W::Lam => {
                    let b = done.pop().expect("a lambda's body precedes it");
                    done.push(self.push(Node::Lam(b)));
                }
                W::App => {
                    let a = done.pop().expect("an argument precedes its application");
                    let f = done.pop().expect("a function precedes its argument");
                    done.push(self.push(Node::App(f, a)));
                }
            }
        }
        done.pop().expect("one term in, one root out")
    }

    /// BLC bit-size of the subterm at `id`.
    /// O(1) when `id` is the arena's most recent [`Pool::decode`].
    pub fn bit_size(&self, id: u32) -> u64 {
        if let Some((r, _, bits)) = self.decoded {
            if r == id {
                return bits;
            }
        }
        let mut total = 0u64;
        let mut work = vec![id];
        while let Some(id) = work.pop() {
            match self.nodes[id as usize].unpack() {
                Node::Var(n) => total += n as u64 + 1,
                Node::Lam(b) => {
                    total += 2;
                    work.push(b);
                }
                Node::App(f, a) => {
                    total += 2;
                    work.push(f);
                    work.push(a);
                }
            }
        }
        total
    }

    /// Does any redex (App whose function child is a Lam) occur?
    /// If not, the term is its own normal form — the pre-scan fast path.
    ///
    /// O(1) when `root` is the arena's most recent [`Pool::decode`], which
    /// is every census and solomonoff term: that decode already answered
    /// the question. The cache is exact, not approximate — nodes are
    /// append-only between `clear`s and `clear` drops the cache, so a
    /// cached root's subterm cannot change under it. The census ran the
    /// old body 11.1M times at n=36, each time allocating a traversal
    /// `Vec` and re-walking a term `decode` had just walked.
    ///
    /// The root-scoped traversal below stays for every other caller —
    /// pools built by `push`/`from_term`, and splicing callers that hold
    /// several terms in one arena, where the answer is genuinely
    /// per-root and only the traversal can give it.
    pub fn has_redex(&self, root: u32) -> bool {
        if let Some((r, redex, _)) = self.decoded {
            if r == root {
                return redex;
            }
        }
        let mut work = vec![root];
        while let Some(id) = work.pop() {
            match self.nodes[id as usize].unpack() {
                Node::Var(_) => {}
                Node::Lam(b) => work.push(b),
                Node::App(f, a) => {
                    if self.nodes[f as usize].is_lam() {
                        return true;
                    }
                    work.push(f);
                    work.push(a);
                }
            }
        }
        false
    }
}

/// Receives the normal form as a BLC bit stream during readback.
///
/// CONTRACT: implementations MUST give `var` an O(1) (or explicitly
/// bounded) body — which is why it carries no default. The obvious
/// `1ⁿ0` loop is O(n) in the variable index, and n = depth − level + 1
/// is bounded only by the machine's transition cap, which does NOT
/// charge for emitted bits. An O(n) `var` on a deep spine burned 99.9%
/// of a profiled solomonoff tail.
pub trait Sink {
    /// Opt in to early termination. When `false` (the default) the machine
    /// never calls `aborted`, and monomorphization deletes the check — the
    /// census path is unchanged, instruction for instruction.
    const CAN_ABORT: bool = false;

    fn zero(&mut self);
    fn one(&mut self);
    /// Emit a λ binder (`00`). Defaulted to `zero(); zero()`; sinks that
    /// parse token-by-token or count bits can override for fewer calls.
    #[inline]
    fn lam(&mut self) {
        self.zero();
        self.zero();
    }
    /// Emit an application tag (`01`). Defaulted to `zero(); one()`.
    #[inline]
    fn app(&mut self) {
        self.zero();
        self.one();
    }
    /// Emit `n` consecutive application tags (`01` repeated `n` times).
    #[inline]
    fn apps(&mut self, n: usize) {
        for _ in 0..n {
            self.app();
        }
    }
    /// Emit variable `n` as `1ⁿ0`. Required, not defaulted: see the
    /// contract above.
    fn var(&mut self, n: u32);
    /// Polled once per machine transition when `CAN_ABORT`. Returning true
    /// stops the run with `OutOfFuel::Aborted`; the bits already delivered
    /// are still a genuine prefix of the normal form (readback is in order),
    /// which is what makes an early "this can't be the target" sound.
    fn aborted(&self) -> bool {
        false
    }

    /// Opt in to exact `Norm(t, env, depth)` readback memoization on large
    /// transition budgets (`trans_limit > 262_144`). Only counting or
    /// post-completion discarding sinks whose observable state reduces to an
    /// additive `u64` delta (and never abort) should opt in.
    const SUPPORTS_NORM_MEMO: bool = false;
    /// If `true`, once `memo_snap()` returns `Some`, the sink ignores emitted
    /// bits completely (delta is always 0), so cached `(t, env)` entries are
    /// valid across all binder depths.
    const NORM_MEMO_DEPTH_INDEPENDENT: bool = false;

    /// Snapshot the sink's additive counter before entering a `Norm` frame.
    /// Returning `None` disables memoization for this frame.
    #[inline]
    fn memo_snap(&self) -> Option<u64> {
        None
    }

    /// Replay a cached `delta` from a previously completed identical `Norm` frame.
    #[inline]
    fn memo_apply(&mut self, _delta: u64) {}

    /// The machine is about to wait on something outside itself (its
    /// input, in [`super::lazy::Lazy::normalize_input`]): a sink holding
    /// output should deliver it now. The default does nothing.
    fn idle(&self) {}
}

/// Counts bits only — the BBλ metric, no materialization.
#[derive(Debug, Default)]
pub struct SizeSink(pub u64);

impl Sink for SizeSink {
    const SUPPORTS_NORM_MEMO: bool = true;

    #[inline]
    fn memo_snap(&self) -> Option<u64> {
        Some(self.0)
    }

    #[inline]
    fn memo_apply(&mut self, delta: u64) {
        self.0 += delta;
    }

    #[inline]
    fn zero(&mut self) {
        self.0 += 1;
    }
    #[inline]
    fn one(&mut self) {
        self.0 += 1;
    }
    #[inline]
    fn lam(&mut self) {
        self.0 += 2;
    }
    #[inline]
    fn app(&mut self) {
        self.0 += 2;
    }
    #[inline]
    fn apps(&mut self, n: usize) {
        self.0 += 2 * n as u64;
    }
    #[inline]
    fn var(&mut self, n: u32) {
        self.0 += n as u64 + 1;
    }
}

/// Materializes the normal form's bit string (differential tests, m(x) keys).
#[derive(Debug, Default)]
pub struct StringSink(pub String);

impl Sink for StringSink {
    fn zero(&mut self) {
        self.0.push('0');
    }
    fn one(&mut self) {
        self.0.push('1');
    }
    fn var(&mut self, n: u32) {
        self.0.reserve(n as usize + 1);
        self.0.extend(std::iter::repeat_n('1', n as usize));
        self.0.push('0');
    }
}

/// Marks an env cell as a rigid level rather than a closure. Steals bit
/// 31 of the cell's FIRST word, which carries exactly two things: a Pool
/// node index (a closure push, fenced by the per-run pool-size assert in
/// `normalize_inner`) or the
/// binder `depth` (a level push, bounded through the transition clamp in
/// `normalize_inner`). Env-cell indices are untagged plain u32 in the
/// second word and in `parents`; the tag places no constraint on them —
/// their `as u32` truncation cliff at 2³² sits exactly where it always
/// did, behind the same transition clamp.
const LVL_TAG: u32 = 1 << 31;

/// One packed continuation word. Pool node ids are fenced below 2^31 before
/// evaluation, leaving the high bit of the term half free to distinguish a
/// normalization job from an application argument. `u64::MAX` is LamEnd.
/// This keeps each frame at 8 bytes instead of the enum layout's 12.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Frame(u64);

const _: () = assert!(std::mem::size_of::<Frame>() == 8);

impl Frame {
    const NORM_TAG: u32 = 1 << 31;
    const LAM_END: Frame = Frame(u64::MAX);

    #[inline]
    fn arg(term: u32, env: u32) -> Frame {
        debug_assert_eq!(term & Self::NORM_TAG, 0);
        Frame((u64::from(env) << 32) | u64::from(term))
    }

    #[inline]
    fn norm(term: u32, env: u32) -> Frame {
        debug_assert_eq!(term & Self::NORM_TAG, 0);
        Frame((u64::from(env) << 32) | u64::from(term | Self::NORM_TAG))
    }

    #[inline]
    fn as_arg(self) -> Option<(u32, u32)> {
        let term = self.0 as u32;
        // LAM_END = u64::MAX has bit 31 (NORM_TAG) set, so checking NORM_TAG
        // alone rejects both Norm frames and LAM_END in one test.
        (term & Self::NORM_TAG == 0).then_some((term, (self.0 >> 32) as u32))
    }

    #[inline]
    fn as_norm(self) -> Option<(u32, u32)> {
        let term = self.0 as u32;
        (self != Self::LAM_END && term & Self::NORM_TAG != 0)
            .then_some((term & !Self::NORM_TAG, (self.0 >> 32) as u32))
    }
}

/// The empty environment. Bit 31 is clear so that a closure's env word
/// never carries [`HOP_TAG`]; every real cell index sits below it (cells
/// are fewer than transitions, and transitions are clamped to
/// [`Machine::MAX_TRANS`] = 2³¹ − 1).
const NIL: u32 = 0x7FFF_FFFF;

/// Marks a compressed var→var chain in a closure cell's SECOND word. A
/// closure whose term is a bare `Var` is pure indirection: entering it
/// spends one transition re-reading another cell, and call-by-name builds
/// such chains hundreds of cells deep (82% of all rescue transitions on
/// the 36..37-bit frontier). Cells are immutable and every hop lands on
/// a strictly older cell, so the chain from a cell to its first non-`Var`
/// closure or rigid level — the cell it *resolves* to — is a pure
/// function of the cell. Once walked, each cell on the chain is
/// rewritten to `(final cell, hops | HOP_TAG)`: a later entry jumps
/// straight to the final cell and charges the hops it skipped, so the
/// transition count, every fuel death, and the readback are exactly the
/// uncompressed machine's (see `normalize_inner`).
///
/// The tag is free on closures because their env word is a cell index
/// or [`NIL`], both below 2³¹, and on levels because their second word
/// is 0. The hop count is below 2³¹ because each hop strictly decreases
/// the cell index.
const HOP_TAG: u32 = 1 << 31;

/// One 12-byte environment cell: closure `(term, env)`, rigid level
/// `(LVL_TAG | level, 0)`, or compressed hop `(fin, hops | HOP_TAG)`,
/// alongside its enclosing `parent` cell index in one unified arena.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct EnvCell {
    w0: u32,
    w1: u32,
    parent: u32,
}

const NORM_MEMO_SLOTS: usize = 1 << 14; // 16,384 entries (~640 KiB, lazily allocated on rescue only)
const NORM_MEMO_MASK: usize = NORM_MEMO_SLOTS - 1;
const NORM_MEMO_MIN_TRANS: u64 = 16;

#[derive(Clone, Copy, Debug, Default)]
struct NormMemoEntry {
    gen: u32,
    t: u32,
    env: u32,
    depth: u32,
    dsteps: u64,
    dtrans: u64,
    dbits: u64,
}

#[derive(Clone, Copy, Debug)]
struct MemoFrame {
    height: usize,
    t: u32,
    env: u32,
    depth: u32,
    start_steps: u64,
    start_trans: u64,
    start_snap: u64,
}

#[inline]
fn norm_memo_idx(t: u32, env: u32, depth: u32) -> usize {
    let h = u64::from(t).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ u64::from(env).wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ u64::from(depth).wrapping_mul(0x94D0_49BB_1331_11EB);
    ((h ^ (h >> 32)) as usize) & NORM_MEMO_MASK
}

#[cold]
#[inline(never)]
fn push_env_grow(envs: &mut Vec<EnvCell>, cell: EnvCell) {
    let cap = envs.capacity();
    if cap >= (4 << 20) {
        envs.reserve_exact(4 << 20);
    }
    envs.push(cell);
}

#[inline(always)]
fn push_env(envs: &mut Vec<EnvCell>, cell: EnvCell) {
    let len = envs.len();
    if len < envs.capacity() {
        // SAFETY: `len < envs.capacity()` checked immediately above.
        unsafe {
            envs.as_mut_ptr().add(len).write(cell);
            envs.set_len(len + 1);
        }
    } else {
        push_env_grow(envs, cell);
    }
}

/// Bottom-up precomputation for closed redex-free subterms (`nodes[..n]`,
/// `n <= 64`). Entry `id` is `(dtrans, dbits)` with `dtrans > 0` iff node `id`
/// is a closed term containing no β-redex (`TAG_APP_LAM`); otherwise `(0, 0)`.
///
/// Exact KN transition & bit accounting for any closed redex-free term:
/// - `Var(v)` => 1 transition, `v + 1` bits
/// - `Lam(b)` => `dtrans(b) + 2` transitions (Lam entry + readback `LAM_END`), `dbits(b) + 2` bits
/// - `App(f, a)` => `dtrans(f) + dtrans(a) + 2` transitions (App entry + readback `Norm(a)`),
///   `dbits(f) + dbits(a) + 2` bits
fn precompute_closed_nf(nodes: &[PackedNode]) -> ([(u32, u32); 64], usize) {
    let n = nodes.len().min(64);
    let mut closed = [(0u32, 0u32); 64];
    let mut max_free = [u32::MAX; 64];
    let mut dt = [0u32; 64];
    let mut db = [0u32; 64];
    let mut ok = [false; 64];
    for id in 0..n {
        let pn = nodes[id];
        match pn.tag() {
            PackedNode::TAG_VAR => {
                let v = pn.var_idx();
                max_free[id] = v;
                dt[id] = 1;
                db[id] = v.saturating_add(1);
                ok[id] = true;
            }
            PackedNode::TAG_LAM => {
                let b = pn.lam_body() as usize;
                if b < id && ok[b] {
                    max_free[id] = max_free[b].saturating_sub(1);
                    dt[id] = dt[b].saturating_add(2);
                    db[id] = db[b].saturating_add(2);
                    ok[id] = dt[id] < u32::MAX && db[id] < u32::MAX;
                    if ok[id] && max_free[id] == 0 {
                        closed[id] = (dt[id], db[id]);
                    }
                }
            }
            PackedNode::TAG_APP => {
                let (f, a) = pn.app_parts();
                let (fu, au) = (f as usize, a as usize);
                if fu < id && au < id && ok[fu] && ok[au] {
                    max_free[id] = max_free[fu].max(max_free[au]);
                    dt[id] = dt[fu].saturating_add(dt[au]).saturating_add(2);
                    db[id] = db[fu].saturating_add(db[au]).saturating_add(2);
                    ok[id] = dt[id] < u32::MAX && db[id] < u32::MAX;
                    if ok[id] && max_free[id] == 0 {
                        closed[id] = (dt[id], db[id]);
                    }
                }
            }
            _ => {}
        }
    }
    (closed, n)
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn compress_chain_long(
    nodes: &[PackedNode],
    envs: &mut [EnvCell],
    chain: &mut Vec<u32>,
    e: u32,
    n: u32,
    nw0: u32,
    nw1: u32,
    trans: u64,
    trans_limit: u64,
) -> Option<(u32, u32, u64)> {
    chain.clear();
    chain.push(e);
    if trans + 1 > trans_limit {
        return None;
    }
    let (mut c, mut cw0, mut cw1) = (n, nw0, nw1);
    let (fin, tail) = loop {
        chain.push(c);
        if trans + chain.len() as u64 > trans_limit {
            return None;
        }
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
        if nc.w0 & LVL_TAG == 0 && nodes[nc.w0 as usize].is_var() {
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
    let new_trans = trans + u64::from(hops);
    if new_trans > trans_limit {
        return None;
    }
    let fc = envs[fin as usize];
    Some((fc.w0, fc.w1, new_trans))
}

/// The machine. Reused across terms; arenas reset per `normalize` call.
#[derive(Debug)]
pub struct Machine {
    /// Unified 12-byte env cells: `(w0, w1, parent)` in one arena so pushing
    /// allocates/checks capacity once and keeps `envs` in a single register
    /// triple.
    envs: Vec<EnvCell>,
    stack: Vec<Frame>,
    /// Scratch for the var→var chain being compressed (cells in walk
    /// order). Carries no state between transitions.
    chain: Vec<u32>,
    /// Lazily allocated generation-tagged direct-mapped cache for exact
    /// `Norm(t, env, depth)` readback subtrees on rescue runs.
    norm_memo: Vec<NormMemoEntry>,
    norm_memo_gen: u32,
    memo_stack: Vec<MemoFrame>,
    /// Arena retention ceiling (in cells/frames) after `normalize_capped`.
    /// Defaults to `1 << 20` (12 MiB for `envs`); rescue workers running
    /// many multi-million-cell runs can raise it via [`with_keep`] to avoid
    /// dropping and re-faulting large arenas on every term.
    keep: usize,
    /// Transitions consumed by the most recent `normalize*` call
    /// (telemetry: measures real transition/β ratios so budget caps can
    /// be set from data instead of the blanket 64× heuristic).
    ///
    /// LAST, not max: a classical run is one linear reduction, so the
    /// most recent call's own total is the figure — where the quantum
    /// `Machine::max_trans` maxes over a run's branch tree, because there
    /// the cap binds per branch, not per program.
    pub last_trans: u64,
    /// β-steps counted by the most recent `normalize*` call at exit. On
    /// `Ok` it equals the returned count; on `Err(Beta)` it is
    /// `limit + 1` — the fuel check fires after counting a contraction
    /// that is never performed — and on the other errors it is the βs
    /// fully performed. Either way a term that halts at all satisfies
    /// `t_β ≥ last_steps` after a failed run, which is the certified
    /// t-floor the speed-prior brackets charge unknowns at
    /// (`docs/classical/speed.md` §3).
    pub last_steps: u64,
}

impl Default for Machine {
    fn default() -> Self {
        Self::new()
    }
}

impl Machine {
    /// Default arena retention ceiling after a `normalize_capped` call.
    pub const DEFAULT_KEEP: usize = 1 << 20;

    /// The largest honourable transition cap: one env cell can be pushed
    /// per transition, and env-cell payloads keep `depth` and node
    /// indices below the private `LVL_TAG` bit, so `normalize_capped` clamps
    /// any larger request here and reports `OutOfFuel::Transitions` at
    /// the clamp. Callers that promise a budget (the ladder's
    /// `rescue × rescue_trans_mult`) must keep the product within this,
    /// or the promise silently shrinks — the CLI refuses such configs.
    pub const MAX_TRANS: u64 = LVL_TAG as u64 - 1;

    pub fn new() -> Self {
        Self::with_keep(Self::DEFAULT_KEEP)
    }

    /// Construct a machine with a custom post-run arena retention ceiling.
    /// Raising `keep` for rescue-heavy Phase B workers avoids dropping and
    /// re-faulting multi-hundred-MB arenas on every stuck rescue.
    pub fn with_keep(keep: usize) -> Self {
        Machine {
            envs: Vec::new(),
            stack: Vec::new(),
            chain: Vec::new(),
            norm_memo: Vec::new(),
            norm_memo_gen: 0,
            memo_stack: Vec::new(),
            keep: keep.max(1 << 16),
            last_trans: 0,
            last_steps: 0,
        }
    }

    /// Update the post-run arena retention ceiling on a reused machine.
    #[inline]
    pub fn set_keep(&mut self, keep: usize) {
        self.keep = keep.max(1 << 16);
    }

    /// Normalize `root`, streaming the normal form's bits into `sink`.
    /// Returns the β-step count, or `OutOfFuel` past `limit` steps.
    pub fn normalize<S: Sink>(
        &mut self,
        pool: &Pool,
        root: u32,
        limit: u64,
        sink: &mut S,
    ) -> Result<u64, OutOfFuel> {
        let trans_limit = limit.saturating_mul(64).max(1 << 22);
        self.normalize_capped(pool, root, limit, trans_limit, sink)
    }

    /// `normalize` with the transition cap as an explicit parameter, so a
    /// budget ladder can give a cheap rung a genuinely cheap cap (the
    /// default floor of 1<<22 otherwise makes small-β rungs cost as much
    /// as large ones on transition-bound terms). Caps above
    /// [`Machine::MAX_TRANS`] are clamped (an honest `Transitions`
    /// verdict lands at the clamp).
    ///
    /// # Panics
    ///
    /// If `pool` holds 2³¹ nodes or more (a ≥ 24 GiB arena): bit 31 of a
    /// node index is the machine's rigid-level tag, and the old unguarded
    /// index wrapped at 2³² — the fence is new, the cliff is not.
    pub fn normalize_capped<S: Sink>(
        &mut self,
        pool: &Pool,
        root: u32,
        limit: u64,
        trans_limit: u64,
        sink: &mut S,
    ) -> Result<u64, OutOfFuel> {
        if trans_limit <= 4096 {
            return self.normalize_small::<S>(pool, root, limit, trans_limit, sink);
        }
        let r = if S::SUPPORTS_NORM_MEMO && !S::CAN_ABORT && trans_limit > 262_144 {
            self.normalize_inner::<S, true>(pool, root, limit, trans_limit, sink)
        } else {
            self.normalize_inner::<S, false>(pool, root, limit, trans_limit, sink)
        };
        // A transition-capped run can leave multi-GB arenas behind (12 B
        // per env node × up to trans_limit); don't hold peaks above `self.keep`.
        // Replace oversized buffers with empty `Vec::new()` (not eager
        // `with_capacity(keep)`) so we never allocate unused multi-hundred-MB
        // arenas right before worker exit.
        let keep = self.keep;
        if self.envs.capacity() > keep {
            self.envs = Vec::new();
        }
        if self.stack.capacity() > keep {
            self.stack = Vec::new();
        }
        if self.chain.capacity() > keep {
            self.chain = Vec::new();
        }
        if self.memo_stack.capacity() > keep {
            self.memo_stack = Vec::new();
        }
        r
    }

    /// Zero-grow, zero-`mem::take` leaf path for cheap runs (`trans_limit <= 4096`).
    /// Every transition pushes at most one `EnvCell` and at most one `Frame`,
    /// so pre-reserving 4096 entries once eliminates all `RawVec::grow_one`
    /// calls and register spills from the hot loop.
    #[inline(never)]
    fn normalize_small<S: Sink>(
        &mut self,
        pool: &Pool,
        root: u32,
        limit: u64,
        trans_limit: u64,
        sink: &mut S,
    ) -> Result<u64, OutOfFuel> {
        assert!(
            pool.nodes.len() < LVL_TAG as usize,
            "term arena exceeds 2^31 nodes"
        );
        self.envs.clear();
        self.stack.clear();
        if self.envs.capacity() < 4096 {
            self.envs.reserve(4096);
        }
        if self.stack.capacity() < 4096 {
            self.stack.reserve(4096);
        }
        let envs_ptr = self.envs.as_mut_ptr();
        let stack_ptr = self.stack.as_mut_ptr();
        let mut envs_len = 0usize;
        let mut stack_len = 0usize;

        let nodes = pool.nodes.as_slice();
        let mut steps = 0u64;
        let mut depth = 0u32;
        let mut pn = nodes[root as usize];
        let mut env = NIL;
        let mut trans = 0u64;
        let (r, last_trans, last_steps) = 'run: loop {
            trans += 1;
            if trans > trans_limit {
                break 'run (Err(OutOfFuel::Transitions), trans, steps);
            }
            if S::CAN_ABORT && sink.aborted() {
                break 'run (Err(OutOfFuel::Aborted), trans, steps);
            }
            match pn.tag() {
                PackedNode::TAG_APP_LAM => {
                    let (f, a) = pn.app_parts();
                    if !S::CAN_ABORT {
                        trans += 1;
                        if trans > trans_limit {
                            break 'run (Err(OutOfFuel::Transitions), trans, steps);
                        }
                        steps += 1;
                        if steps > limit {
                            break 'run (Err(OutOfFuel::Beta), trans, steps);
                        }
                        debug_assert!(a & LVL_TAG == 0, "arena index reached the tag bit");
                        debug_assert!(envs_len < 4096);
                        let next_env = envs_len as u32;
                        // SAFETY: `envs_len < trans <= trans_limit <= 4096 <= self.envs.capacity()`.
                        unsafe {
                            envs_ptr.add(envs_len).write(EnvCell {
                                w0: a,
                                w1: env,
                                parent: env,
                            });
                        }
                        envs_len += 1;
                        env = next_env;
                        let body = nodes[f as usize].lam_body();
                        pn = nodes[body as usize];
                    } else {
                        debug_assert!(stack_len < 4096);
                        // SAFETY: `stack_len < trans <= trans_limit <= 4096 <= self.stack.capacity()`.
                        unsafe {
                            stack_ptr.add(stack_len).write(Frame::arg(a, env));
                        }
                        stack_len += 1;
                        pn = nodes[f as usize];
                    }
                }
                PackedNode::TAG_APP => {
                    let (f, a) = pn.app_parts();
                    debug_assert!(stack_len < 4096);
                    // SAFETY: `stack_len < trans <= trans_limit <= 4096 <= self.stack.capacity()`.
                    unsafe {
                        stack_ptr.add(stack_len).write(Frame::arg(a, env));
                    }
                    stack_len += 1;
                    pn = nodes[f as usize];
                }
                PackedNode::TAG_LAM => {
                    let b = pn.lam_body();
                    let top_arg = if stack_len > 0 {
                        // SAFETY: `stack_len > 0` and all entries `< stack_len` are initialized.
                        unsafe { (*stack_ptr.add(stack_len - 1)).as_arg() }
                    } else {
                        None
                    };
                    if let Some((at, ae)) = top_arg {
                        stack_len -= 1;
                        steps += 1;
                        if steps > limit {
                            break 'run (Err(OutOfFuel::Beta), trans, steps);
                        }
                        debug_assert!(at & LVL_TAG == 0, "arena index reached the tag bit");
                        debug_assert!(envs_len < 4096);
                        let next_env = envs_len as u32;
                        // SAFETY: `envs_len < trans <= trans_limit <= 4096 <= self.envs.capacity()`.
                        unsafe {
                            envs_ptr.add(envs_len).write(EnvCell {
                                w0: at,
                                w1: ae,
                                parent: env,
                            });
                        }
                        envs_len += 1;
                        env = next_env;
                        pn = nodes[b as usize];
                    } else {
                        sink.lam();
                        depth += 1;
                        debug_assert!(depth & LVL_TAG == 0, "level reached the tag bit");
                        debug_assert!(envs_len < 4096 && stack_len < 4096);
                        let next_env = envs_len as u32;
                        // SAFETY: both `envs_len` and `stack_len` are `< trans <= 4096 <= capacity`.
                        unsafe {
                            envs_ptr.add(envs_len).write(EnvCell {
                                w0: depth | LVL_TAG,
                                w1: 0,
                                parent: env,
                            });
                            stack_ptr.add(stack_len).write(Frame::LAM_END);
                        }
                        envs_len += 1;
                        stack_len += 1;
                        env = next_env;
                        pn = nodes[b as usize];
                    }
                }
                _ => {
                    let i = pn.var_idx();
                    let mut e = env;
                    if i > 1 {
                        for _ in 1..i {
                            // SAFETY: well-scoped closed term environment index `< envs_len`.
                            e = unsafe { (*envs_ptr.add(e as usize)).parent };
                        }
                    }
                    // SAFETY: well-scoped environment index `< envs_len`.
                    let cell = unsafe { *envs_ptr.add(e as usize) };
                    let (w0, w1) = (cell.w0, cell.w1);
                    if w0 & LVL_TAG == 0 {
                        pn = nodes[w0 as usize];
                        env = w1;
                        continue 'run;
                    }
                    let k = w0 & !LVL_TAG;
                    let mut run = 0usize;
                    let mut si = stack_len;
                    while si > 0 {
                        si -= 1;
                        // SAFETY: `si < stack_len` initialized.
                        let fref = unsafe { &mut *stack_ptr.add(si) };
                        let Some((term, fenv)) = fref.as_arg() else {
                            break;
                        };
                        *fref = Frame::norm(term, fenv);
                        run += 1;
                    }
                    if run != 0 {
                        sink.apps(run);
                    }
                    sink.var(depth - k + 1);
                    loop {
                        trans += 1;
                        if trans > trans_limit {
                            break 'run (Err(OutOfFuel::Transitions), trans, steps);
                        }
                        if stack_len == 0 {
                            break 'run (Ok(steps), trans, steps);
                        }
                        stack_len -= 1;
                        // SAFETY: `stack_len` was valid before decrement.
                        let frame = unsafe { *stack_ptr.add(stack_len) };
                        if frame == Frame::LAM_END {
                            depth -= 1;
                        } else {
                            let Some((nt, ne)) = frame.as_norm() else {
                                unreachable!()
                            };
                            pn = nodes[nt as usize];
                            env = ne;
                            continue 'run;
                        }
                    }
                }
            }
        };
        self.last_trans = last_trans;
        self.last_steps = last_steps;
        r
    }

    #[inline(never)]
    fn normalize_inner<S: Sink, const MEMO: bool>(
        &mut self,
        pool: &Pool,
        root: u32,
        limit: u64,
        trans_limit: u64,
        sink: &mut S,
    ) -> Result<u64, OutOfFuel> {
        assert!(
            pool.nodes.len() < LVL_TAG as usize,
            "term arena exceeds 2^31 nodes"
        );
        let trans_limit = trans_limit.min(Machine::MAX_TRANS);
        let mut envs = std::mem::take(&mut self.envs);
        let mut stack = std::mem::take(&mut self.stack);
        let mut chain = std::mem::take(&mut self.chain);
        envs.clear();
        stack.clear();

        let nodes = pool.nodes.as_slice();
        let (mut norm_memo, norm_memo_gen, mut memo_stack, closed_nf, closed_len) = if MEMO {
            let mut mm = std::mem::take(&mut self.norm_memo);
            if mm.len() != NORM_MEMO_SLOTS {
                mm.resize(NORM_MEMO_SLOTS, NormMemoEntry::default());
                self.norm_memo_gen = 0;
            }
            let gen = self.norm_memo_gen.wrapping_add(1);
            let gen = if gen == 0 {
                mm.fill(NormMemoEntry::default());
                1
            } else {
                gen
            };
            self.norm_memo_gen = gen;
            let mut ms = std::mem::take(&mut self.memo_stack);
            ms.clear();
            let (cnf, clen) = precompute_closed_nf(nodes);
            (mm, gen, ms, cnf, clen)
        } else {
            (Vec::new(), 0, Vec::new(), [(0u32, 0u32); 64], 0usize)
        };
        let mut top_memo_height = usize::MAX;

        let mut steps = 0u64;
        let mut depth = 0u32;
        let mut pn = nodes[root as usize];
        let mut env = NIL;
        let mut trans = 0u64;
        let (r, last_trans, last_steps) = 'run: loop {
            trans += 1;
            if trans > trans_limit {
                break 'run (Err(OutOfFuel::Transitions), trans, steps);
            }
            if S::CAN_ABORT && sink.aborted() {
                break 'run (Err(OutOfFuel::Aborted), trans, steps);
            }
            match pn.tag() {
                PackedNode::TAG_APP_LAM => {
                    let (f, a) = pn.app_parts();
                    if !S::CAN_ABORT {
                        trans += 1;
                        if trans > trans_limit {
                            break 'run (Err(OutOfFuel::Transitions), trans, steps);
                        }
                        steps += 1;
                        if steps > limit {
                            break 'run (Err(OutOfFuel::Beta), trans, steps);
                        }
                        debug_assert!(a & LVL_TAG == 0, "arena index reached the tag bit");
                        let next_env = envs.len() as u32;
                        push_env(
                            &mut envs,
                            EnvCell {
                                w0: a,
                                w1: env,
                                parent: env,
                            },
                        );
                        env = next_env;
                        let body = nodes[f as usize].lam_body();
                        pn = nodes[body as usize];
                    } else {
                        stack.push(Frame::arg(a, env));
                        pn = nodes[f as usize];
                    }
                }
                PackedNode::TAG_APP => {
                    let (f, a) = pn.app_parts();
                    stack.push(Frame::arg(a, env));
                    pn = nodes[f as usize];
                }
                PackedNode::TAG_LAM => {
                    let b = pn.lam_body();
                    if let Some((at, ae)) = stack.last().and_then(|frame| frame.as_arg()) {
                        stack.pop();
                        steps += 1;
                        if steps > limit {
                            break 'run (Err(OutOfFuel::Beta), trans, steps);
                        }
                        debug_assert!(at & LVL_TAG == 0, "arena index reached the tag bit");
                        let next_env = envs.len() as u32;
                        push_env(
                            &mut envs,
                            EnvCell {
                                w0: at,
                                w1: ae,
                                parent: env,
                            },
                        );
                        env = next_env;
                        pn = nodes[b as usize];
                    } else {
                        sink.lam();
                        depth += 1;
                        debug_assert!(depth & LVL_TAG == 0, "level reached the tag bit");
                        let next_env = envs.len() as u32;
                        push_env(
                            &mut envs,
                            EnvCell {
                                w0: depth | LVL_TAG,
                                w1: 0,
                                parent: env,
                            },
                        );
                        env = next_env;
                        stack.push(Frame::LAM_END);
                        pn = nodes[b as usize];
                    }
                }
                _ => {
                    let i = pn.var_idx();
                    let mut e = env;
                    if i > 1 {
                        for _ in 1..i {
                            e = envs[e as usize].parent;
                        }
                    }
                    let cell = envs[e as usize];
                    let (mut w0, mut w1) = (cell.w0, cell.w1);
                    if w1 & HOP_TAG != 0 {
                        let hops = w1 & !HOP_TAG;
                        trans += u64::from(hops);
                        if trans > trans_limit {
                            break 'run (Err(OutOfFuel::Transitions), trans_limit + 1, steps);
                        }
                        let fc = envs[w0 as usize];
                        w0 = fc.w0;
                        w1 = fc.w1;
                        if w0 & LVL_TAG == 0 {
                            pn = nodes[w0 as usize];
                            env = w1;
                            continue 'run;
                        }
                    } else if w0 & LVL_TAG == 0 {
                        let next_pn = nodes[w0 as usize];
                        if next_pn.is_var() {
                            // Fast inline 1-hop compression (handles ~100% of calls
                            // where the target is already HOP_TAG-compressed or non-var)
                            // without taking `&mut trans` on the stack.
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
                                trans += u64::from(hops);
                                if trans > trans_limit {
                                    break 'run (
                                        Err(OutOfFuel::Transitions),
                                        trans_limit + 1,
                                        steps,
                                    );
                                }
                                let fin = nc.w0;
                                envs[e as usize].w0 = fin;
                                envs[e as usize].w1 = hops | HOP_TAG;
                                let fc = envs[fin as usize];
                                w0 = fc.w0;
                                w1 = fc.w1;
                                if w0 & LVL_TAG == 0 {
                                    pn = nodes[w0 as usize];
                                    env = w1;
                                    continue 'run;
                                }
                            } else if nc.w0 & LVL_TAG != 0 || !nodes[nc.w0 as usize].is_var() {
                                trans += 1;
                                if trans > trans_limit {
                                    break 'run (
                                        Err(OutOfFuel::Transitions),
                                        trans_limit + 1,
                                        steps,
                                    );
                                }
                                envs[e as usize].w0 = n;
                                envs[e as usize].w1 = 1 | HOP_TAG;
                                w0 = nc.w0;
                                w1 = nc.w1;
                                if w0 & LVL_TAG == 0 {
                                    pn = nodes[w0 as usize];
                                    env = w1;
                                    continue 'run;
                                }
                            } else {
                                let Some((fw0, fw1, new_trans)) = compress_chain_long(
                                    nodes,
                                    &mut envs,
                                    &mut chain,
                                    e,
                                    n,
                                    nc.w0,
                                    nc.w1,
                                    trans,
                                    trans_limit,
                                ) else {
                                    break 'run (
                                        Err(OutOfFuel::Transitions),
                                        trans_limit + 1,
                                        steps,
                                    );
                                };
                                trans = new_trans;
                                w0 = fw0;
                                w1 = fw1;
                                if w0 & LVL_TAG == 0 {
                                    pn = nodes[w0 as usize];
                                    env = w1;
                                    continue 'run;
                                }
                            }
                        } else {
                            pn = next_pn;
                            env = w1;
                            continue 'run;
                        }
                    }
                    debug_assert!(
                        w0 & LVL_TAG != 0 && w1 & HOP_TAG == 0,
                        "rigid head must carry LVL_TAG and never HOP_TAG"
                    );
                    let k = w0 & !LVL_TAG;
                    let mut run = 0usize;
                    for frame in stack.iter_mut().rev() {
                        let Some((term, fenv)) = frame.as_arg() else {
                            break;
                        };
                        *frame = Frame::norm(term, fenv);
                        run += 1;
                    }
                    if run != 0 {
                        sink.apps(run);
                    }
                    sink.var(depth - k + 1);
                    // Readback: close any completed memoized Norm frames, then
                    // pull the next pending job.
                    loop {
                        if MEMO && top_memo_height == stack.len() {
                            while let Some(&mf) = memo_stack.last() {
                                if mf.height != stack.len() {
                                    break;
                                }
                                memo_stack.pop();
                                let dtrans = trans - mf.start_trans;
                                if dtrans >= NORM_MEMO_MIN_TRANS {
                                    let dsteps = steps - mf.start_steps;
                                    let dbits = sink
                                        .memo_snap()
                                        .map_or(0, |now| now.wrapping_sub(mf.start_snap));
                                    let idx = norm_memo_idx(mf.t, mf.env, mf.depth);
                                    let slot = &mut norm_memo[idx];
                                    if slot.gen != norm_memo_gen || dtrans >= slot.dtrans {
                                        *slot = NormMemoEntry {
                                            gen: norm_memo_gen,
                                            t: mf.t,
                                            env: mf.env,
                                            depth: mf.depth,
                                            dsteps,
                                            dtrans,
                                            dbits,
                                        };
                                    }
                                }
                            }
                            top_memo_height = memo_stack.last().map_or(usize::MAX, |m| m.height);
                        }
                        trans += 1;
                        if trans > trans_limit {
                            break 'run (Err(OutOfFuel::Transitions), trans, steps);
                        }
                        match stack.pop() {
                            None => {
                                break 'run (Ok(steps), trans, steps);
                            }
                            Some(Frame::LAM_END) => depth -= 1,
                            Some(frame) => {
                                let Some((nt, ne)) = frame.as_norm() else {
                                    unreachable!()
                                };
                                if MEMO {
                                    if let Some(snap) = sink.memo_snap() {
                                        let ntu = nt as usize;
                                        if ntu < closed_len {
                                            let (cdt, cdb) = closed_nf[ntu];
                                            if cdt != 0 {
                                                let ntr = trans + u64::from(cdt);
                                                if ntr <= trans_limit {
                                                    trans = ntr;
                                                    sink.memo_apply(u64::from(cdb));
                                                    continue;
                                                }
                                            }
                                        }
                                        let kd = if S::NORM_MEMO_DEPTH_INDEPENDENT {
                                            0
                                        } else {
                                            depth
                                        };
                                        let idx = norm_memo_idx(nt, ne, kd);
                                        let entry = norm_memo[idx];
                                        if entry.gen == norm_memo_gen
                                            && entry.t == nt
                                            && entry.env == ne
                                            && entry.depth == kd
                                        {
                                            if let (Some(ns), Some(ntr)) = (
                                                steps.checked_add(entry.dsteps),
                                                trans.checked_add(entry.dtrans),
                                            ) {
                                                if ns <= limit && ntr <= trans_limit {
                                                    steps = ns;
                                                    trans = ntr;
                                                    sink.memo_apply(entry.dbits);
                                                    continue;
                                                }
                                            }
                                        }
                                        let h = stack.len();
                                        memo_stack.push(MemoFrame {
                                            height: h,
                                            t: nt,
                                            env: ne,
                                            depth: kd,
                                            start_steps: steps,
                                            start_trans: trans,
                                            start_snap: snap,
                                        });
                                        top_memo_height = h;
                                    }
                                }
                                pn = nodes[nt as usize];
                                env = ne;
                                continue 'run;
                            }
                        }
                    }
                }
            }
        };
        self.envs = envs;
        self.stack = stack;
        self.chain = chain;
        if MEMO {
            self.norm_memo = norm_memo;
            self.memo_stack = memo_stack;
        }
        self.last_trans = last_trans;
        self.last_steps = last_steps;
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The machine as it was before [`HOP_TAG`] compression, transition
    /// for transition: the oracle for the compressed loop. Returns what
    /// `normalize_capped` returns plus `(last_trans, last_steps)`.
    fn uncompressed<S: Sink>(
        pool: &Pool,
        root: u32,
        limit: u64,
        trans_limit: u64,
        sink: &mut S,
    ) -> (Result<u64, OutOfFuel>, u64, u64) {
        let trans_limit = trans_limit.min(Machine::MAX_TRANS);
        let mut envs: Vec<(u32, u32)> = Vec::new();
        let mut parents: Vec<u32> = Vec::new();
        let mut stack: Vec<Frame> = Vec::new();
        let (mut steps, mut depth, mut t, mut env, mut trans) = (0u64, 0u32, root, NIL, 0u64);
        'eval: loop {
            trans += 1;
            if trans > trans_limit {
                return (Err(OutOfFuel::Transitions), trans, steps);
            }
            if S::CAN_ABORT && sink.aborted() {
                return (Err(OutOfFuel::Aborted), trans, steps);
            }
            match pool.nodes[t as usize].unpack() {
                Node::App(f, a) => {
                    stack.push(Frame::arg(a, env));
                    t = f;
                }
                Node::Lam(b) => {
                    if let Some((at, ae)) = stack.last().and_then(|f| f.as_arg()) {
                        stack.pop();
                        steps += 1;
                        if steps > limit {
                            return (Err(OutOfFuel::Beta), trans, steps);
                        }
                        envs.push((at, ae));
                        parents.push(env);
                        env = (envs.len() - 1) as u32;
                        t = b;
                    } else {
                        sink.zero();
                        sink.zero();
                        depth += 1;
                        envs.push((depth | LVL_TAG, 0));
                        parents.push(env);
                        env = (envs.len() - 1) as u32;
                        stack.push(Frame::LAM_END);
                        t = b;
                    }
                }
                Node::Var(i) => {
                    let mut e = env;
                    for _ in 1..i {
                        e = parents[e as usize];
                    }
                    let (w0, w1) = envs[e as usize];
                    if w0 & LVL_TAG == 0 {
                        t = w0;
                        env = w1;
                    } else {
                        let k = w0 & !LVL_TAG;
                        let mut run = 0usize;
                        for frame in stack.iter_mut().rev() {
                            let Some((term, env)) = frame.as_arg() else {
                                break;
                            };
                            *frame = Frame::norm(term, env);
                            run += 1;
                        }
                        for _ in 0..run {
                            sink.zero();
                            sink.one();
                        }
                        sink.var(depth - k + 1);
                        loop {
                            trans += 1;
                            if trans > trans_limit {
                                return (Err(OutOfFuel::Transitions), trans, steps);
                            }
                            match stack.pop() {
                                None => return (Ok(steps), trans, steps),
                                Some(Frame::LAM_END) => depth -= 1,
                                Some(frame) => {
                                    (t, env) = frame.as_norm().expect("norm frame");
                                    continue 'eval;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Run both machines on one (term, β cap, transition cap) and demand
    /// identical results, fuel counters, and emitted bits.
    fn agree(vm: &mut Machine, pool: &Pool, root: u32, limit: u64, cap: u64) {
        let mut a = StringSink::default();
        let got = vm.normalize_capped(pool, root, limit, cap, &mut a);
        let mut b = StringSink::default();
        let want = uncompressed(pool, root, limit, cap, &mut b);
        assert_eq!(
            (got, vm.last_trans, vm.last_steps),
            want,
            "result/last_trans/last_steps at β {limit}, transitions {cap}"
        );
        assert_eq!(a.0, b.0, "emitted bits at β {limit}, transitions {cap}");
    }

    /// Hop compression is invisible: every closed term to 24 bits, under
    /// β and transition caps from starved to ample, gives the old
    /// machine's verdict, β count, transition count, fuel-death counters,
    /// and normal-form bits.
    #[test]
    fn hop_compression_matches_the_uncompressed_machine_exhaustively() {
        let mut pool = Pool::new();
        let mut vm = Machine::new();
        let mut n_terms = 0u64;
        for n in 4..=24 {
            crate::blc::enumerate::for_each_closed(n, &mut |enc, len| {
                pool.clear();
                let root = pool.decode_u64(enc, len).expect("valid term");
                for (limit, cap) in [
                    (0, 1 << 20),
                    (3, 1 << 20),
                    (64, 4096),
                    (4096, 4096 * 64),
                    (1 << 20, 1),
                    (1 << 20, 7),
                    (1 << 20, 40),
                    (1 << 20, 300),
                ] {
                    agree(&mut vm, &pool, root, limit, cap);
                }
                n_terms += 1;
            });
        }
        assert_eq!(n_terms, 19048);
    }

    /// Deep var→var chains, with the transition cap swept so that it
    /// lands inside a first walk, inside a compressed jump, at its last
    /// hop, and just past it. The terms are 36..38-bit frontier
    /// programs whose rescue runs are >99% var→var transitions.
    #[test]
    fn hop_compression_is_exact_at_every_cap_inside_deep_chains() {
        let mut vm = Machine::new();
        for bits in [
            "010001101000011001100000011100110110",
            "010001101000011001100000011001111010",
            "010001101000011001100000011100111010",
            "000100010110110100000011100101101010",
        ] {
            let mut pool = Pool::new();
            let root = pool.decode_str(bits).expect("closed");
            for cap in 1..=6000 {
                agree(&mut vm, &pool, root, 1 << 20, cap);
            }
            for cap in (6000..400_000).step_by(997) {
                agree(&mut vm, &pool, root, 1 << 20, cap);
            }
            // And the β cap binding first, deep in.
            for limit in [10, 100, 1000, 5000] {
                agree(&mut vm, &pool, root, limit, 1 << 24);
            }
            // Exercise `MEMO = true` directly across transition & β caps.
            for cap in [262_145u64, 300_000, 500_000, 1 << 24] {
                let mut sm = SizeSink::default();
                let rm = vm.normalize_inner::<SizeSink, true>(&pool, root, 1 << 20, cap, &mut sm);
                let (tm, lm) = (vm.last_trans, vm.last_steps);
                let mut su = SizeSink::default();
                let (ru, tu, lu) = uncompressed(&pool, root, 1 << 20, cap, &mut su);
                assert_eq!(
                    (rm, tm, lm, sm.0),
                    (ru, tu, lu, su.0),
                    "norm_memo mismatch at cap={cap}"
                );
            }
        }
        // Verify closed redex-free `Norm` fast path (`closed_nf`) at every single cap.
        {
            let mut pool = Pool::new();
            let root = pool
                .decode_str("010001101000000110010111011001100010")
                .expect("closed");
            for cap in 1..=2000u64 {
                let mut sm = SizeSink::default();
                let rm = vm.normalize_inner::<SizeSink, true>(&pool, root, 1 << 20, cap, &mut sm);
                let (tm, lm) = (vm.last_trans, vm.last_steps);
                let mut su = SizeSink::default();
                let (ru, tu, lu) = uncompressed(&pool, root, 1 << 20, cap, &mut su);
                assert_eq!(
                    (rm, tm, lm, sm.0),
                    (ru, tu, lu, su.0),
                    "closed_nf mismatch at cap={cap}"
                );
            }
        }
    }

    /// An aborting sink still stops at the same transition: no hop can
    /// skip the poll that would have fired, because only emission flips
    /// `aborted`.
    #[test]
    fn hop_compression_preserves_abort_points() {
        #[derive(Default)]
        struct Budget(String, usize);
        impl Sink for Budget {
            const CAN_ABORT: bool = true;
            fn zero(&mut self) {
                self.0.push('0');
            }
            fn one(&mut self) {
                self.0.push('1');
            }
            fn var(&mut self, n: u32) {
                self.0.extend(std::iter::repeat_n('1', n as usize));
                self.0.push('0');
            }
            fn aborted(&self) -> bool {
                self.0.len() >= self.1
            }
        }
        let mut pool = Pool::new();
        let mut vm = Machine::new();
        for n in 12..=22 {
            crate::blc::enumerate::for_each_closed(n, &mut |enc, len| {
                pool.clear();
                let root = pool.decode_u64(enc, len).expect("valid term");
                for stop in [1, 5, 17] {
                    let mut a = Budget(String::new(), stop);
                    let got = vm.normalize_capped(&pool, root, 1 << 16, 1 << 20, &mut a);
                    let mut b = Budget(String::new(), stop);
                    let want = uncompressed(&pool, root, 1 << 16, 1 << 20, &mut b);
                    assert_eq!((got, vm.last_trans, vm.last_steps), want, "enc {enc:#x}");
                    assert_eq!(a.0, b.0);
                }
            });
        }
    }

    /// The pre-scan question answered the slow, obvious way, with no
    /// cache in the path — the oracle for everything below.
    fn traverse_has_redex(pool: &Pool, root: u32) -> bool {
        let mut work = vec![root];
        while let Some(id) = work.pop() {
            match pool.node(id) {
                Node::Var(_) => {}
                Node::Lam(b) => work.push(b),
                Node::App(f, a) => {
                    if matches!(pool.node(f), Node::Lam(_)) {
                        return true;
                    }
                    work.push(f);
                    work.push(a);
                }
            }
        }
        false
    }

    /// `has_redex`'s decode-time cache must agree with a full traversal
    /// on every closed term the census will hand it. A wrong answer here
    /// is a wrong halt count: `false` routes the term to `Rung::Prescan`
    /// as its own normal form.
    #[test]
    fn has_redex_cache_matches_traversal_exhaustively() {
        let mut pool = Pool::new();
        let mut n_terms = 0u64;
        for n in 4..=24 {
            crate::blc::enumerate::for_each_closed(n, &mut |enc, len| {
                pool.clear();
                let root = pool.decode_u64(enc, len).expect("valid term");
                assert_eq!(
                    pool.has_redex(root),
                    traverse_has_redex(&pool, root),
                    "size {n}, enc {enc:#x}"
                );
                n_terms += 1;
            });
        }
        assert_eq!(n_terms, 19048, "all closed terms 4..=24");
    }

    /// The speed-prior t-floors read `last_steps` at fuel death
    /// (`docs/classical/speed.md` §3). The three death shapes: a β death
    /// counts the contraction it could not fund (limit + 1); an
    /// eval-loop transitions death records the βs fully performed; a
    /// readback transitions death can record the already-final β count.
    /// In every case a completing run's count is ≥ the recorded floor.
    #[test]
    fn fuel_death_counters_are_certified_floors() {
        let mut pool = Pool::new();
        let mut vm = Machine::new();
        let mut sink = SizeSink::default();
        // (λ1)(λ1): one β then readback. Uncapped truth first.
        let root = pool.decode_str("0001001010").expect("closed");
        assert_eq!(vm.normalize(&pool, root, 1 << 20, &mut sink), Ok(1));
        // β death at limit 0: floor = 1 = the unfunded contraction, and
        // the completing count 1 meets it with equality.
        assert_eq!(
            vm.normalize_capped(&pool, root, 0, 1 << 20, &mut sink),
            Err(OutOfFuel::Beta)
        );
        assert_eq!(vm.last_steps, 1);
        // Readback transitions death: λ1 spends transition 1 on the Lam
        // walk, transition 2 on the rigid Var emit, and dies on the
        // readback loop's own counter (transition 3 > cap 2) — the
        // inner check, not the eval-loop one. β is already final (0),
        // so the floor holds with equality.
        let nf = pool.decode_str("0010").expect("closed");
        assert_eq!(
            vm.normalize_capped(&pool, nf, 1 << 20, 2, &mut sink),
            Err(OutOfFuel::Transitions)
        );
        assert_eq!(vm.last_steps, 0);
        // Mid-eval transitions death on a deep 32-bit halter: the
        // recorded prefix never exceeds the completing run's count.
        let deep = pool
            .decode_str("01000110100001100110011001100010")
            .expect("closed");
        let t = vm
            .normalize(&pool, deep, 1 << 22, &mut sink)
            .expect("halts");
        assert_eq!(t, 427);
        assert_eq!(
            vm.normalize_capped(&pool, deep, 1 << 22, 50, &mut sink),
            Err(OutOfFuel::Transitions)
        );
        assert!(
            vm.last_steps <= t,
            "floor {} > true count {t}",
            vm.last_steps
        );
    }

    /// Several terms in one arena — the slot-search shape. The cache
    /// names exactly one root, so every other root must still get its own
    /// per-root answer. This is the case a whole-arena scan gets wrong.
    #[test]
    fn has_redex_is_per_root_across_a_spliced_arena() {
        let mut pool = Pool::new();
        let id = pool.decode_str("0010").expect("\\1"); // λ1, redex-free
        assert!(!pool.has_redex(id));
        // Splice a redex on top, reusing `id` as both children: (λ1)(λ1).
        let app = pool.push(Node::App(id, id));
        assert!(pool.has_redex(app));
        assert_eq!(pool.has_redex(app), traverse_has_redex(&pool, app));
        // `id` is still redex-free even though the arena now holds one.
        assert!(!pool.has_redex(id));
    }

    /// A second decode into a live arena retargets the cache; the earlier
    /// root must fall back to the traversal rather than inherit the new
    /// term's answer.
    #[test]
    fn a_second_decode_does_not_poison_the_first_roots_answer() {
        let mut pool = Pool::new();
        let plain = pool.decode_str("0010").expect("\\1");
        let redexy = pool.decode_str("0100100010").expect("(\\1)(\\1)");
        assert!(pool.has_redex(redexy));
        assert!(!pool.has_redex(plain));
    }

    /// `clear` must drop the cache: indices are reused, so a stale
    /// (root, flag) pair would answer for a completely different term.
    /// Both terms here put their root at index 4.
    #[test]
    fn clear_invalidates_the_cache_even_when_the_root_index_repeats() {
        let mut pool = Pool::new();
        let before = pool.decode_str("0100100010").expect("(\\1)(\\1)");
        assert_eq!(before, 4);
        assert!(pool.has_redex(before));

        pool.clear();
        // Rebuild by hand, redex-free, landing the root on index 4 again:
        // ((1 1) 1) — every App has a non-Lam function child.
        let v0 = pool.push(Node::Var(1));
        let v1 = pool.push(Node::Var(1));
        let inner = pool.push(Node::App(v0, v1));
        let v3 = pool.push(Node::Var(1));
        let after = pool.push(Node::App(inner, v3));
        assert_eq!(after, before, "root index must collide for this to bite");
        assert!(!pool.has_redex(after));
        assert_eq!(pool.has_redex(after), traverse_has_redex(&pool, after));
    }

    /// `decode_str` is EXACT, matching its own contract and `parse_all`:
    /// stopping at a complete prefix and ignoring the rest would hand the
    /// engine a different program than the one the user named.
    #[test]
    fn decode_str_rejects_trailing_bits_short_streams_and_stray_bytes() {
        let mut pool = Pool::new();
        assert!(pool.decode_str("0010").is_some(), "exact term");
        assert!(
            pool.decode_str(" 00 10 ").is_some(),
            "whitespace is skipped"
        );
        for bad in [
            "00100010",  // λ1 followed by a second complete term
            "00101",     // λ1 plus a lone bit
            "0010 0010", // and with whitespace between them
            "00",        // truncated
            "",          // empty
            "0012",      // stray byte
            "abc",
        ] {
            pool.clear();
            assert!(pool.decode_str(bad).is_none(), "{bad:?} must not decode");
        }
        // Every closed term decodes, and none of them decodes with a
        // suffix bolted on: prefix-freeness is what makes that a
        // different program rather than the same one.
        for n in [4u32, 10, 16, 20] {
            crate::blc::enumerate::for_each_closed(n, &mut |enc, len| {
                let bits = crate::blc::wire::enc_to_string(enc, len);
                pool.clear();
                assert!(pool.decode_str(&bits).is_some(), "{bits}");
                for suffix in ["0", "1", "0010"] {
                    pool.clear();
                    assert!(
                        pool.decode_str(&format!("{bits}{suffix}")).is_none(),
                        "{bits} + {suffix}"
                    );
                }
            });
        }
    }
}
