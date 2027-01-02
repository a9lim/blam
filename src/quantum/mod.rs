//! The quantum pillar: qBLC — untyped BLC extended with primitive gates
//! and opaque qubit handles over an exact `Z[ω]/√2^k` store.
//!
//! `reference` is the executable semantics of
//! `docs/quantum/architecture.md`, `machine` the lockstep-verified fast
//! path, `scalar` the exact ring both run on, `sig` the frozen signature
//! order, and `certificate` the trusted skeleton checker of the quantum
//! escalation ladder.
//!
//! The per-program measurement step every driver shares — run plus the
//! mass-conservation battery — is measurement plumbing rather than
//! engine surface, and lives with the drivers in `src/cli/q/sweep.rs`.
//!
//! The types every layer shares — the primitive alphabet, the store,
//! fates, budgets, and leaves — live here at the pillar root so both
//! engines name one definition and stores compare bit-identically.

pub mod certificate;
pub mod machine;
pub mod reference;
pub mod scalar;
pub mod sig;

use scalar::Dw;

/// The primitive alphabet: the constants a qBLC program receives as its
/// signature arguments, and the only way a term reaches the store.
///
/// Three are special forms with their own reduction rules (`New` discards
/// its argument unevaluated, `Meas` forks the branch tree, `Cnot` is the
/// one binary primitive); the rest are unary store gates, dispatched
/// through [`Store`]'s single-qubit gate path. Every gate is exact in `ℤ[ω]/√2^k`, so
/// no primitive can introduce an inexact amplitude.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prim {
    /// Allocate a fresh qubit in |0⟩ and return its handle. Discards its
    /// argument *unevaluated* and species-blind (K-style).
    New,
    /// Measure a qubit in the computational basis: forks the branch into
    /// the two outcomes with exact weights, retires the qubit, and
    /// reduces to the outcome's Church boolean (0 → true).
    Meas,
    /// Controlled-NOT on (control, target). The one arity-2 primitive;
    /// reduces to the Church pair of both fresh handles. A permutation of
    /// amplitudes.
    Cnot,
    /// T = diag(1, ω), the non-Clifford phase gate — the source of every
    /// odd denominator exponent in the ring.
    T,
    /// Hadamard. The only primitive that raises `k`: its 1/√2 is what
    /// makes the ring's √2-denominators necessary.
    H,
    /// Phase gate S = T² = diag(1, i). Clifford; exact in `ℤ[ω]`.
    S,
    /// Pauli X (bit flip). Clifford; a permutation of amplitudes.
    X,
    /// Pauli Z = S² = diag(1, −1). Clifford.
    Z,
}

impl Prim {
    /// The canonical universe as an unordered five-gate SET — the seed
    /// the signature-order campaign permuted. S/X/Z exist for alternate
    /// signature universes (`blam q census --sig`); the canonical census
    /// and all frozen thresholds use only these five.
    ///
    /// This is NOT the signature order — that is `sig::FROZEN`, the single
    /// home for the ordering the pilot froze.
    pub const CANONICAL_SET: [Prim; 5] = [Prim::New, Prim::Meas, Prim::Cnot, Prim::T, Prim::H];

    pub(crate) fn arity(self) -> usize {
        match self {
            Prim::Cnot => 2,
            _ => 1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Prim::New => "new",
            Prim::Meas => "meas",
            Prim::Cnot => "cnot",
            Prim::T => "t",
            Prim::H => "h",
            Prim::S => "s",
            Prim::X => "x",
            Prim::Z => "z",
        }
    }

    /// Inverse of `name` (signature parsing).
    pub fn by_name(s: &str) -> Option<Prim> {
        Some(match s {
            "new" => Prim::New,
            "meas" => Prim::Meas,
            "cnot" => Prim::Cnot,
            "t" => Prim::T,
            "h" => Prim::H,
            "s" => Prim::S,
            "x" => Prim::X,
            "z" => Prim::Z,
            _ => return None,
        })
    }

    /// Unary store gate (everything except the special forms new/meas/cnot).
    pub(crate) fn is_gate1(self) -> bool {
        matches!(self, Prim::H | Prim::T | Prim::S | Prim::X | Prim::Z)
    }
}

/// The wire spelling, so a `Prim` formats the same everywhere `--sig`
/// reads one back.
impl std::fmt::Display for Prim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// A `--sig` token that names no primitive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownPrim(pub String);

impl std::fmt::Display for UnknownPrim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown primitive `{}`", self.0)
    }
}

impl std::error::Error for UnknownPrim {}

/// Inverse of [`Prim::name`], as the standard parse. `blam q run --sig`
/// phrases its own error (with the CLI's usage hint), so this one only
/// has to name the offending token.
impl std::str::FromStr for Prim {
    type Err = UnknownPrim;

    fn from_str(s: &str) -> Result<Prim, UnknownPrim> {
        Prim::by_name(s).ok_or_else(|| UnknownPrim(s.to_string()))
    }
}

// ---------------------------------------------------------------------------
// The quantum store: branch-local, unnormalized.

/// Tensor position: bit p of a statevector index is the p-th *live* qubit
/// in allocation-rank order (LSB = earliest surviving allocation).
///
/// Methods are pub(crate): `qvm` (the fast path) reuses this exact effect
/// implementation, so both engines share one definition of H/T/CNOT/project
/// and stores compare bit-identically in the lockstep tests.
/// Static single-amplitude slice for an untouched 0-qubit store, so
/// [`Store::new`] allocates zero heap memory for pure programs.
static ONE_AMP: [Dw; 1] = [Dw::ONE];

/// Sentinel epoch value for a retired (measured) qubit in `Store::epochs`.
const RETIRED_EPOCH: u32 = u32::MAX;

#[derive(Clone, Debug)]
pub struct Store {
    /// Unnormalized amplitudes, length 2^live — or empty as a zero-allocation
    /// sentinel for the initial untouched 0-qubit `[Dw::ONE]` store.
    amps: Vec<Dw>,
    /// Per qubit id: current epoch while usable, `RETIRED_EPOCH` once measured.
    epochs: Vec<u32>,
    /// Live qubit ids in allocation-rank order; position = tensor bit.
    live: Vec<u32>,
    /// True while the state is guaranteed to be a single k=0 unit-norm basis
    /// amplitude (true initially and preserved by alloc/T/S/X/Z/CNOT; cleared
    /// by H and measure_project so `mass()` stays exact at i128/K_CAP edges).
    unit_mass: bool,
}

impl PartialEq for Store {
    fn eq(&self, other: &Self) -> bool {
        self.amps() == other.amps() && self.epochs == other.epochs && self.live == other.live
    }
}

impl Eq for Store {}

impl Store {
    #[inline]
    fn new() -> Store {
        Store {
            amps: Vec::new(),
            epochs: Vec::new(),
            live: Vec::new(),
            unit_mass: true,
        }
    }

    /// Reset this store to the initial empty 0-qubit state while keeping
    /// modest buffer capacities for reuse across non-Halt leaves.
    #[inline]
    pub(crate) fn reset(&mut self) {
        if self.amps.capacity() > 64 {
            self.amps = Vec::new();
        } else {
            self.amps.clear();
        }
        self.epochs.clear();
        self.live.clear();
        self.unit_mass = true;
    }

    #[inline]
    pub fn live_count(&self) -> usize {
        self.live.len()
    }

    /// The branch's unnormalized amplitudes, indexed by tensor bits — bit
    /// p of the index is the qubit at position p of [`Store::live`].
    ///
    /// Exactly as the ring operations left them: `Dw` compares
    /// structurally and these are the values the frozen census was
    /// generated from, so a caller that wants canonical form reduces its
    /// own copy rather than expecting one here.
    #[inline]
    pub fn amps(&self) -> &[Dw] {
        if self.amps.is_empty() {
            &ONE_AMP
        } else {
            &self.amps
        }
    }

    /// Live qubit ids in allocation-rank order: position i is the qubit
    /// occupying tensor bit i of [`Store::amps`]. Without this the
    /// amplitude vector is uninterpretable.
    #[inline]
    pub fn live(&self) -> &[u32] {
        &self.live
    }

    /// ‖v‖² — the branch's exact mass. None on coefficient overflow.
    #[inline]
    pub fn mass(&self) -> Option<Dw> {
        if self.unit_mass || self.amps.is_empty() {
            return Some(Dw::ONE);
        }
        if self.amps.len() == 1 && self.amps[0] == Dw::ONE {
            return Some(Dw::ONE);
        }
        let mut m = Dw::ZERO;
        for a in &self.amps {
            if !a.is_zero() {
                m = m.add(a.norm_sq()?)?;
            }
        }
        Some(m.reduce())
    }

    fn pos_of(&self, q: u32) -> Option<usize> {
        self.live.iter().position(|&x| x == q)
    }

    pub(crate) fn alloc(&mut self, max_qubits: usize) -> Result<u32, Capacity> {
        if self.live.len() >= max_qubits {
            return Err(Capacity::Qubits);
        }
        let q = self.epochs.len() as u32;
        self.epochs.push(0);
        self.live.push(q);
        // Append |0⟩ as the new highest tensor bit: old amplitudes keep
        // their indices, the bit-set half is zero.
        if self.amps.is_empty() {
            self.amps.reserve_exact(2);
            self.amps.push(Dw::ONE);
            self.amps.push(Dw::ZERO);
        } else {
            let old = self.amps.len();
            self.amps.resize(old * 2, Dw::ZERO);
        }
        Ok(q)
    }

    /// Check-and-bump an epoch (atomic consumption). Err = stale or retired.
    pub(crate) fn consume(&mut self, q: u32, e: u32) -> Result<(), ErrKind> {
        match self.epochs.get_mut(q as usize) {
            Some(cur) if *cur == RETIRED_EPOCH => Err(ErrKind::Retired),
            Some(cur) if *cur == e => {
                *cur += 1;
                Ok(())
            }
            Some(_) => Err(ErrKind::StaleEpoch),
            None => unreachable!("handle to unknown qubit"),
        }
    }

    pub(crate) fn peek(&self, q: u32, e: u32) -> Result<(), ErrKind> {
        match self.epochs.get(q as usize) {
            Some(&RETIRED_EPOCH) => Err(ErrKind::Retired),
            Some(&cur) if cur == e => Ok(()),
            Some(_) => Err(ErrKind::StaleEpoch),
            None => unreachable!("handle to unknown qubit"),
        }
    }

    pub(crate) fn apply_h(&mut self, q: u32) -> Result<(), Capacity> {
        self.unit_mass = false;
        let p = self.pos_of(q).expect("H on non-live qubit");
        let bit = 1usize << p;
        let stride = bit << 1;
        let len = self.amps.len();
        let mut base = 0;
        while base < len {
            for i in base..(base + bit) {
                let (v0, v1) = (self.amps[i], self.amps[i | bit]);
                if v0.is_zero() && v1.is_zero() {
                    continue;
                }
                let (s, dnew) = v0.add_sub(v1).ok_or(Capacity::Amplitude)?;
                self.amps[i] = s.div_sqrt2().ok_or(Capacity::Amplitude)?.reduce();
                self.amps[i | bit] = dnew.div_sqrt2().ok_or(Capacity::Amplitude)?.reduce();
            }
            base += stride;
        }
        Ok(())
    }

    pub(crate) fn apply_t(&mut self, q: u32) -> Result<(), Capacity> {
        let p = self.pos_of(q).expect("T on non-live qubit");
        let bit = 1usize << p;
        let stride = bit << 1;
        let len = self.amps.len();
        let mut base = bit;
        while base < len {
            for amp in &mut self.amps[base..(base + bit)] {
                if !amp.is_zero() {
                    *amp = amp.mul_omega().ok_or(Capacity::Amplitude)?;
                }
            }
            base += stride;
        }
        Ok(())
    }

    pub(crate) fn apply_s(&mut self, q: u32) -> Result<(), Capacity> {
        let p = self.pos_of(q).expect("S on non-live qubit");
        let bit = 1usize << p;
        let stride = bit << 1;
        let len = self.amps.len();
        let mut base = bit;
        while base < len {
            for amp in &mut self.amps[base..(base + bit)] {
                if !amp.is_zero() {
                    *amp = amp.mul_i().ok_or(Capacity::Amplitude)?;
                }
            }
            base += stride;
        }
        Ok(())
    }

    pub(crate) fn apply_x(&mut self, q: u32) -> Result<(), Capacity> {
        let p = self.pos_of(q).expect("X on non-live qubit");
        let bit = 1usize << p;
        let stride = bit << 1;
        let len = self.amps.len();
        let mut base = 0;
        while base < len {
            for i in base..(base + bit) {
                self.amps.swap(i, i | bit);
            }
            base += stride;
        }
        Ok(())
    }

    pub(crate) fn apply_z(&mut self, q: u32) -> Result<(), Capacity> {
        let p = self.pos_of(q).expect("Z on non-live qubit");
        let bit = 1usize << p;
        let stride = bit << 1;
        let len = self.amps.len();
        let mut base = bit;
        while base < len {
            for amp in &mut self.amps[base..(base + bit)] {
                if !amp.is_zero() {
                    *amp = amp.neg().ok_or(Capacity::Amplitude)?;
                }
            }
            base += stride;
        }
        Ok(())
    }

    /// Dispatch a unary gate primitive (H/T/S/X/Z).
    pub(crate) fn apply_gate1(&mut self, p: Prim, q: u32) -> Result<(), Capacity> {
        match p {
            Prim::H => self.apply_h(q),
            Prim::T => self.apply_t(q),
            Prim::S => self.apply_s(q),
            Prim::X => self.apply_x(q),
            Prim::Z => self.apply_z(q),
            _ => unreachable!("apply_gate1 on {:?}", p),
        }
    }

    pub(crate) fn apply_cnot(&mut self, qc: u32, qt: u32) {
        let pc = self.pos_of(qc).expect("CNOT control non-live");
        let pt = self.pos_of(qt).expect("CNOT target non-live");
        let (bc, bt) = (1usize << pc, 1usize << pt);
        for i in 0..self.amps.len() {
            // For control=1, swap target pair once (visit the target-0 index).
            if i & bc != 0 && i & bt == 0 {
                self.amps.swap(i, i | bt);
            }
        }
    }

    /// Fused measurement fork: projects `self` onto `|0⟩` in place and returns
    /// the `|1⟩`-projected sibling store with a single amplitude allocation.
    pub(crate) fn split_measure(&mut self, q: u32) -> Store {
        self.unit_mass = false;
        let p = self.pos_of(q).expect("measure on non-live qubit");
        let bit = 1usize << p;
        let half = self.amps.len() / 2;
        let mut amps1 = Vec::with_capacity(half);
        let mut write0 = 0usize;
        let stride = bit << 1;
        let len = self.amps.len();
        let mut base = 0;
        while base < len {
            for i in base..(base + bit) {
                self.amps[write0] = self.amps[i];
                write0 += 1;
            }
            amps1.extend_from_slice(&self.amps[(base + bit)..(base + stride)]);
            base += stride;
        }
        self.amps.truncate(half);
        self.epochs[q as usize] = RETIRED_EPOCH;
        self.live.remove(p);
        Store {
            amps: amps1,
            epochs: self.epochs.clone(),
            live: self.live.clone(),
            unit_mass: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Fates and budgets.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrKind {
    /// Primitive met a canonical non-handle value.
    Species,
    /// Handle in operator position.
    HandleApplied,
    /// Epoch already consumed — a duplication was attempted.
    StaleEpoch,
    /// Qubit already measured.
    Retired,
    /// cnot with coincident arguments.
    SameQubit,
}

/// Which resource ran out. Every variant is a *resource* verdict —
/// "this budget did not reach an answer", never "the answer is X" — so a
/// Capacity leaf is excluded from the resolved aggregates rather than
/// counted against them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capacity {
    /// `new` on a branch already holding `Budget::max_qubits` live
    /// qubits. Raising the budget squares the statevector per qubit.
    Qubits,
    /// An exact amplitude left the ring's representable range: an i128
    /// coefficient overflowed, or the √2-denominator exponent passed
    /// `scalar::K_CAP`. The alternative was a wrapped number, so this is
    /// the fate the checked arithmetic exists to produce.
    Amplitude,
    /// The branch tree hit `Budget::max_branches`. Charged at the fork
    /// that would have exceeded it, so BOTH children are dropped and the
    /// pre-projection store is what the leaf's mass reads.
    Branches,
}

/// One store effect, as it fired. The per-leaf effect path (root to leaf,
/// `Meas` outcomes included) is the trace surface of
/// `docs/quantum/bisimulation.md`: two runs are effect-trace equivalent when their leaf
/// sequences carry identical paths — β-steps are erased by construction,
/// since only primitive firings append events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Allocation: the fresh qubit id.
    New(u32),
    /// H applied to (qubit, consumed epoch).
    H(u32, u32),
    /// T applied to (qubit, consumed epoch).
    T(u32, u32),
    /// cnot (control qubit, control epoch, target qubit, target epoch).
    Cnot(u32, u32, u32, u32),
    /// Measurement of (qubit, epoch) with this branch's outcome.
    Meas(u32, u32, bool),
    /// S applied to (qubit, consumed epoch). Alternate universes only.
    S(u32, u32),
    /// X applied to (qubit, consumed epoch). Alternate universes only.
    X(u32, u32),
    /// Z applied to (qubit, consumed epoch). Alternate universes only.
    Z(u32, u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fate {
    /// Full normal form reached; store is the leaf's live output.
    Halt(Store),
    /// β budget or transition budget exhausted on this branch.
    Unknown,
    /// Capacity charge fired (resource verdict, never a wrong number).
    Capacity(Capacity),
    /// Store-discipline violation; the branch's mass is excluded from
    /// Ω_success by construction.
    Err(ErrKind),
}

#[derive(Clone, Copy, Debug)]
pub struct Budget {
    /// β-steps per branch.
    pub beta: u64,
    /// Small-step transitions per branch (redex searches).
    pub trans: u64,
    /// Max simultaneous live qubits per branch.
    pub max_qubits: usize,
    /// Max total branches per program.
    pub max_branches: usize,
}

impl Budget {
    /// Reject degenerate budgets, in ONE place both engines call.
    ///
    /// Zero is not a tighter budget, it is outside the contract: the two
    /// engines place their β check differently on purpose (`reference`
    /// tests before selecting a redex, `machine` after the contraction it
    /// charged), and at β = 0 that difference becomes visible — a program
    /// whose normal form needs no contraction Halts on one engine and is
    /// Unknown on the other. `trans = 0` is the same story one step
    /// earlier. Both are caller bugs, so both engines refuse rather than
    /// silently un-lockstep.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.beta < 1 {
            return Err("Budget.beta must be at least 1");
        }
        if self.trans < 1 {
            return Err("Budget.trans must be at least 1");
        }
        Ok(())
    }
}

impl Default for Budget {
    fn default() -> Self {
        Budget {
            beta: 4096,
            trans: 1 << 16,
            max_qubits: 12,
            max_branches: 4096,
        }
    }
}

/// One leaf of the (truncated) branch tree, with its exact mass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leaf {
    pub fate: Fate,
    /// ‖v‖² at the leaf — mass of Halt leaves is the Ω_success contribution;
    /// mass of Err/Unknown/Capacity leaves feeds the bracket / Err column.
    /// None only if the mass itself overflowed (counted as Capacity).
    pub mass: Option<Dw>,
    /// Contractions (β + primitive firings) on this leaf's branch path —
    /// the lockstep surface the fast path must reproduce exactly.
    pub steps: u64,
}
