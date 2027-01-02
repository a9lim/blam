//! Ratchet divergence certificates for growing-context loops.
//!
//! Contract and soundness proof: `docs/classical/certificates/specification.md`.
//! A certificate is a
//! triple `(A, W, C0)`; four checks (OPEN / DESC / BASE / INIT) reduce
//! "T has no normal form" to bounded symbolic head reductions. `verify`
//! is the trusted core; `discover` is untrusted search — a bad candidate
//! can only fail to certify, never produce a wrong certificate.
//!
//! Everything here runs on plain trees. This is an adjudication-time
//! prover, not an enumeration-throughput path.

use crate::blc::Term;
use crate::classical::escalation::mix;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::str::FromStr;

#[cfg(test)]
mod battery;

// Discovery is compiled for the in-crate soundness battery and for the
// `lab` feature; the public routing exists only under `lab`.
#[cfg(any(test, feature = "lab"))]
mod search_impl;

/// Untrusted candidate discovery. Everything under `search` is a guess;
/// only this module's `verify*` functions accept a kill.
#[cfg(feature = "lab")]
#[cfg_attr(docsrs, doc(cfg(feature = "lab")))]
pub mod search {
    pub use super::search_impl::*;
}

/// Named budgets for discovery and the trusted checkers. `steps` bounds
/// both the discovery trace and the checkers' INIT search; `lemma_steps`
/// bounds each symbolic obligation; `nodes` caps every intermediate
/// pattern term. Ungated: a default-features user holding a certificate
/// needs the named triple as much as the lab sweep does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CertBudgets {
    pub steps: u32,
    pub nodes: u64,
    pub lemma_steps: u32,
}

impl CertBudgets {
    /// Sweep defaults: 1000/100k is measured kill-equivalent to 2000/200k
    /// over a full frontier sweep (byte-identical certificates) at ~4×
    /// less wall. Raise via flags for thorough runs; the fuel controls ran
    /// at 8000/800k.
    pub const SWEEP: CertBudgets = CertBudgets {
        steps: 1000,
        nodes: 100_000,
        lemma_steps: 4096,
    };

    /// The soundness battery's budgets — the doubled trace bound whose
    /// kill-equivalence to `SWEEP` was measured. The battery pays it
    /// because a missed candidate there is a missed chance to catch a
    /// checker bug.
    pub const THOROUGH: CertBudgets = CertBudgets {
        steps: 2000,
        nodes: 200_000,
        lemma_steps: 4096,
    };
}

impl Default for CertBudgets {
    fn default() -> Self {
        CertBudgets::SWEEP
    }
}

/// Pattern term: `Term` plus opaque *named* metavariables `Meta(id)`,
/// each standing for an arbitrary *closed* term. Closedness is what
/// makes `shift`/`subst` no-ops on `Meta` sound (`docs/classical/certificates/specification.md` §3, symbolic
/// step rules). Occurrences with the same id denote the same closed
/// term; different ids are independent (the specification's §5 SPREAD needs two).
/// v1 code uses only `Meta(0)` (displayed `Z`); the HeadTowerRatchet
/// checker also uses `Meta(1)` (displayed `Q`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PTerm {
    Var(u32),
    Lam(Rc<PTerm>),
    App(Rc<PTerm>, Rc<PTerm>),
    Meta(u32),
}

pub fn pvar(n: u32) -> PTerm {
    PTerm::Var(n)
}

pub fn plam(b: PTerm) -> PTerm {
    PTerm::Lam(Rc::new(b))
}

pub fn papp(f: PTerm, a: PTerm) -> PTerm {
    PTerm::App(Rc::new(f), Rc::new(a))
}

impl PTerm {
    pub fn from_term(t: &Term) -> PTerm {
        match t {
            Term::Var(n) => PTerm::Var(*n),
            Term::Lam(b) => plam(PTerm::from_term(b)),
            Term::App(f, a) => papp(PTerm::from_term(f), PTerm::from_term(a)),
        }
    }

    /// Back to a concrete `Term`; `None` if any `Meta` remains.
    pub fn to_term(&self) -> Option<Term> {
        match self {
            PTerm::Var(n) => Some(Term::Var(*n)),
            PTerm::Lam(b) => Some(Term::Lam(Rc::new(b.to_term()?))),
            PTerm::App(f, a) => Some(Term::App(Rc::new(f.to_term()?), Rc::new(a.to_term()?))),
            PTerm::Meta(_) => None,
        }
    }

    pub fn nodes(&self) -> u64 {
        match self {
            PTerm::Var(_) | PTerm::Meta(_) => 1,
            PTerm::Lam(b) => 1 + b.nodes(),
            PTerm::App(f, a) => 1 + f.nodes() + a.nodes(),
        }
    }

    pub fn contains_meta(&self) -> bool {
        match self {
            PTerm::Meta(_) => true,
            PTerm::Var(_) => false,
            PTerm::Lam(b) => b.contains_meta(),
            PTerm::App(f, a) => f.contains_meta() || a.contains_meta(),
        }
    }

    /// Largest de Bruijn index reaching above `depth` binders; `Meta`
    /// counts as closed. 0 for a pattern-closed term.
    pub fn max_free(&self, depth: u32) -> u32 {
        match self {
            PTerm::Var(n) => n.saturating_sub(depth),
            PTerm::Meta(_) => 0,
            PTerm::Lam(b) => b.max_free(depth + 1),
            PTerm::App(f, a) => f.max_free(depth).max(a.max_free(depth)),
        }
    }
}

impl fmt::Display for PTerm {
    /// De Bruijn notation with `Z` for the metavariable.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PTerm::Var(n) => write!(f, "{n}"),
            PTerm::Meta(0) => write!(f, "Z"),
            PTerm::Meta(1) => write!(f, "Q"),
            PTerm::Meta(i) => write!(f, "?{i}"),
            PTerm::Lam(b) => write!(f, "\\{b}"),
            PTerm::App(x, a) => {
                match **x {
                    PTerm::Lam(_) => write!(f, "({x})")?,
                    _ => write!(f, "{x}")?,
                }
                match **a {
                    PTerm::Var(_) | PTerm::Meta(_) => write!(f, " {a}"),
                    _ => write!(f, " ({a})"),
                }
            }
        }
    }
}

/// Parse errors from `PTerm::from_str` — the inverse of `Display`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PTermParseError(pub String);

impl fmt::Display for PTermParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PTermParseError {}

impl FromStr for PTerm {
    type Err = PTermParseError;

    /// The exact inverse of `Display` (round-trip test below), and the
    /// reader for the wrapper column of `data/certificates/ratchet_kills.tsv`:
    /// `\` is a lambda whose body extends to the end of its group, digits
    /// are 1-indexed de Bruijn, `Z`/`Q`/`?i` are metavariables,
    /// juxtaposition is left-associated application, parens group.
    fn from_str(s: &str) -> Result<PTerm, PTermParseError> {
        let c: Vec<char> = s.chars().collect();
        let (t, pos) = parse_expr(&c, 0)?;
        if pos != c.len() {
            return Err(PTermParseError(format!(
                "trailing `{}` in pattern `{s}`",
                c[pos]
            )));
        }
        Ok(t)
    }
}

fn parse_expr(c: &[char], mut pos: usize) -> Result<(PTerm, usize), PTermParseError> {
    let mut acc: Option<PTerm> = None;
    while pos < c.len() && c[pos] != ')' {
        if c[pos] == ' ' {
            pos += 1;
            continue;
        }
        let (atom, next) = parse_atom(c, pos)?;
        pos = next;
        acc = Some(match acc {
            None => atom,
            Some(f) => papp(f, atom),
        });
    }
    match acc {
        Some(t) => Ok((t, pos)),
        None => Err(PTermParseError("empty pattern expression".into())),
    }
}

fn parse_atom(c: &[char], pos: usize) -> Result<(PTerm, usize), PTermParseError> {
    match c[pos] {
        '(' => {
            let (t, next) = parse_expr(c, pos + 1)?;
            if c.get(next) != Some(&')') {
                return Err(PTermParseError("unclosed paren".into()));
            }
            Ok((t, next + 1))
        }
        // A lambda body extends to the end of the enclosing group, exactly
        // as `Display` emits it (parenthesized only where an application
        // would otherwise swallow the binder).
        '\\' => {
            let (b, next) = parse_expr(c, pos + 1)?;
            Ok((plam(b), next))
        }
        'Z' => Ok((PTerm::Meta(0), pos + 1)),
        'Q' => Ok((PTerm::Meta(1), pos + 1)),
        '?' => {
            let (n, next) = parse_num(c, pos + 1)?;
            Ok((PTerm::Meta(n), next))
        }
        d if d.is_ascii_digit() => {
            let (n, next) = parse_num(c, pos)?;
            Ok((PTerm::Var(n), next))
        }
        other => Err(PTermParseError(format!("unexpected `{other}` in pattern"))),
    }
}

fn parse_num(c: &[char], mut pos: usize) -> Result<(u32, usize), PTermParseError> {
    let start = pos;
    while pos < c.len() && c[pos].is_ascii_digit() {
        pos += 1;
    }
    let s: String = c[start..pos].iter().collect();
    s.parse()
        .map(|n| (n, pos))
        .map_err(|e| PTermParseError(format!("bad index `{s}`: {e}")))
}

/// Replace every `Meta` in `w` by the pattern-closed `z` (capture-free by
/// closedness — no shifting required).
pub fn plug(w: &PTerm, z: &PTerm) -> PTerm {
    match w {
        PTerm::Meta(_) => z.clone(),
        PTerm::Var(n) => PTerm::Var(*n),
        PTerm::Lam(b) => plam(plug(b, z)),
        PTerm::App(f, a) => papp(plug(f, z), plug(a, z)),
    }
}

/// Shift free indices *strictly above* `cutoff` by `d`. The cutoff
/// convention differs from `escalation`'s shift (which lifts at `>=`):
/// indices here are 1-based with `cutoff` counting binders already
/// crossed, so `Var(cutoff)` is bound and must not move. `None` when no
/// variable moves — the result is `t` itself — so an unchanged subtree
/// keeps its `Rc` instead of being rebuilt node by node.
fn shift_above(t: &PTerm, d: u32, cutoff: u32) -> Option<PTerm> {
    match t {
        PTerm::Var(n) if *n > cutoff => Some(PTerm::Var(n + d)),
        PTerm::Lam(b) => shift_above(b, d, cutoff + 1).map(plam),
        PTerm::App(f, a) => {
            let nf = shift_above(f, d, cutoff);
            let na = shift_above(a, d, cutoff);
            rebuild_app(f, a, nf, na)
        }
        _ => None,
    }
}

/// Substitute `s` for `Var(j)` and decrement free variables above `j`
/// (the one-pass β-substitution; matches the reference reducer in
/// `tools/certificates/loop32_trace.py`).
fn subst_dec(t: &PTerm, j: u32, s: &PTerm) -> PTerm {
    subst_dec_c(t, j, s, s.max_free(0) == 0)
}

fn rebuild_app(
    f: &Rc<PTerm>,
    a: &Rc<PTerm>,
    nf: Option<PTerm>,
    na: Option<PTerm>,
) -> Option<PTerm> {
    if nf.is_none() && na.is_none() {
        return None;
    }
    Some(PTerm::App(
        nf.map_or_else(|| f.clone(), Rc::new),
        na.map_or_else(|| a.clone(), Rc::new),
    ))
}

/// [`subst_dec`] with `s`'s closedness precomputed. An occurrence
/// `depth` binders below the substitution site receives `s` shifted by
/// `depth` — computed once per depth that actually holds an occurrence,
/// and never for a pattern-closed `s`, whose every `Var` sits at or
/// below the cutoff — and every subtree that mentions neither `Var(j)`
/// nor a variable above it keeps its `Rc`. Rebuilding every node and
/// re-shifting `s` at each `Lam` crossed cost O(#Lam(body) × |arg|) of
/// allocation per contraction on top of what `head_step`'s
/// pre-contraction bound budgets for: one frontier term took 24 s
/// of a 25-term sample, and the whole frontier sweep 1.8 core-hours,
/// against 49 CPU-seconds this way.
fn subst_dec_c(t: &PTerm, j: u32, s: &PTerm, s_closed: bool) -> PTerm {
    fn go(
        t: &PTerm,
        j: u32,
        j0: u32,
        s: &PTerm,
        s_closed: bool,
        cache: &mut Vec<Option<PTerm>>,
    ) -> Option<PTerm> {
        match t {
            PTerm::Var(n) => {
                if *n == j {
                    let depth = (j - j0) as usize;
                    if s_closed || depth == 0 {
                        Some(s.clone())
                    } else {
                        if cache.len() <= depth {
                            cache.resize(depth + 1, None);
                        }
                        Some(
                            cache[depth]
                                .get_or_insert_with(|| {
                                    shift_above(s, depth as u32, 0).unwrap_or_else(|| s.clone())
                                })
                                .clone(),
                        )
                    }
                } else if *n > j {
                    Some(PTerm::Var(n - 1))
                } else {
                    None
                }
            }
            PTerm::Meta(_) => None,
            PTerm::Lam(b) => go(b, j + 1, j0, s, s_closed, cache).map(plam),
            PTerm::App(f, a) => {
                let nf = go(f, j, j0, s, s_closed, cache);
                let na = go(a, j, j0, s, s_closed, cache);
                rebuild_app(f, a, nf, na)
            }
        }
    }
    go(t, j, j, s, s_closed, &mut Vec::new()).unwrap_or_else(|| t.clone())
}

fn contract(body: &PTerm, arg: &PTerm) -> PTerm {
    subst_dec(body, 1, arg)
}

/// Occurrences of `Var(j)` (adjusting under binders) — sizing input for
/// the pre-contraction allocation bound.
fn count_var(t: &PTerm, j: u32) -> u64 {
    match t {
        PTerm::Var(n) => (*n == j) as u64,
        PTerm::Meta(_) => 0,
        PTerm::Lam(b) => count_var(b, j + 1),
        PTerm::App(f, a) => count_var(f, j) + count_var(a, j),
    }
}

/// One symbolic head step. `Did` carries the exact node-count delta of
/// the contraction (result − redex, computable redex-locally), so
/// callers can track term size incrementally instead of re-walking the
/// whole tree every step; the walk was the dominant cost of long
/// discovery traces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Did(PTerm, i64),
    /// The spine head is `Meta`: the reduction would have to inspect the
    /// opaque closed term. The enclosing check must abort.
    MetaHead,
    /// Head normal form — no head redex exists.
    Nf,
    /// The contraction's result would exceed the node budget. Checked
    /// BEFORE allocating: a single β step can square the term size, so
    /// a between-steps cap alone is a memory bomb (ops ledger, twice).
    TooBig,
}

/// Deterministic head step: contract the unique redex `(λ.M) N` in
/// position `((λ.M) N) t₂ … tₖ`, under leading lambdas. Only *concrete*
/// lambdas are ever contracted; the spine path traversed contains no
/// `Meta`, so the located redex is the head redex under every closed
/// instantiation of `Meta` (certificate specification §3).
///
/// `max_nodes` bounds the *redex-local result* of the contraction
/// (`|body| + occurrences × |arg|`), computed before allocating.
pub fn head_step(t: &PTerm, max_nodes: u64) -> Step {
    match t {
        PTerm::Var(_) => Step::Nf,
        PTerm::Meta(_) => Step::MetaHead,
        PTerm::Lam(b) => match head_step(b, max_nodes) {
            Step::Did(b2, d) => Step::Did(plam(b2), d),
            other => other,
        },
        PTerm::App(f, a) => match &**f {
            PTerm::Lam(b) => {
                let (bsz, asz, occ) = (b.nodes(), a.nodes(), count_var(b, 1));
                let bound = bsz + occ.saturating_mul(asz);
                if bound > max_nodes {
                    return Step::TooBig;
                }
                // redex = App + Lam + body + arg; result = body with each
                // of `occ` Var(1) nodes replaced by a copy of the arg.
                let delta = (occ * asz) as i64 - occ as i64 - asz as i64 - 2;
                Step::Did(contract(b, a), delta)
            }
            PTerm::Meta(_) => Step::MetaHead,
            _ => match head_step(f, max_nodes) {
                Step::Did(f2, d) => Step::Did(PTerm::App(Rc::new(f2), a.clone()), d),
                other => other,
            },
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckFail {
    /// `Meta` reached the spine head at this step.
    MetaHead(u32),
    /// Head normal form reached without hitting the target.
    ReachedNf(u32),
    /// A proper source state (the start, or any state before the end)
    /// was an abstraction or bare `Meta` — the lifting lemma (certificate spec
    /// §2) would not apply, so the chain cannot be composed inside a
    /// left spine. Step 0 marks the start state itself.
    BadIntermediate(u32),
    /// Step budget exhausted.
    Budget,
    /// A contraction would exceed the node budget.
    TooBig(u32),
    /// Malformed certificate data (openness, missing `Meta`, …).
    Shape(&'static str),
}

/// Exhaustive by choice, like the crate's other failure enums: a new
/// variant SHOULD break this match rather than print a catch-all.
impl fmt::Display for CheckFail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CheckFail::MetaHead(i) => write!(f, "Meta reached the spine head at step {i}"),
            CheckFail::ReachedNf(i) => write!(f, "head normal form at step {i}, target unmatched"),
            CheckFail::BadIntermediate(i) => write!(f, "abstraction/Meta source state at step {i}"),
            CheckFail::Budget => write!(f, "step budget exhausted"),
            CheckFail::TooBig(i) => write!(f, "node budget exceeded at step {i}"),
            CheckFail::Shape(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for CheckFail {}

/// Cached O(1) subtree metadata for [`ITerm`]: node count, largest free
/// variable (0 = pattern-closed), structural hash, and metavariable presence.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IMeta {
    nodes: u64,
    mf: u32,
    hash: u64,
    has_meta: bool,
}

const IH_VAR: u64 = 0x517C_C1B7_2722_0A95;
const IH_META: u64 = 0x6A09_E667_F3BC_C908;
const IH_LAM: u64 = 0xA5A5_5A5A_C100_11EB;
const IH_APP: u64 = 0x0DD1_CAFE_0DD1_CAFE;

/// Internal meta-cached pattern term used by the reduction/verification and
/// discovery loops. Public APIs convert at the boundary (`PTerm` stays an
/// open enum); internally `nodes()`, `mf()`, `contains_meta()`, `Hash`, and
/// `PartialEq` fast-path rejection are all O(1) even on heavily shared DAGs.
#[derive(Clone, Debug)]
pub(crate) enum ITerm {
    Var(u32),
    Meta(u32),
    Lam(Rc<(ITerm, IMeta)>),
    App(Rc<(ITerm, ITerm, IMeta)>),
}

impl ITerm {
    #[inline]
    pub(crate) fn nodes(&self) -> u64 {
        match self {
            ITerm::Var(_) | ITerm::Meta(_) => 1,
            ITerm::Lam(x) => x.1.nodes,
            ITerm::App(x) => x.2.nodes,
        }
    }

    #[inline]
    pub(crate) fn mf(&self) -> u32 {
        match self {
            ITerm::Var(n) => *n,
            ITerm::Meta(_) => 0,
            ITerm::Lam(x) => x.1.mf,
            ITerm::App(x) => x.2.mf,
        }
    }

    #[inline]
    pub(crate) fn contains_meta(&self) -> bool {
        match self {
            ITerm::Meta(_) => true,
            ITerm::Var(_) => false,
            ITerm::Lam(x) => x.1.has_meta,
            ITerm::App(x) => x.2.has_meta,
        }
    }

    #[inline]
    pub(crate) fn hash64(&self) -> u64 {
        match self {
            ITerm::Var(n) => mix(IH_VAR ^ u64::from(*n)),
            ITerm::Meta(i) => mix(IH_META ^ u64::from(*i)),
            ITerm::Lam(x) => x.1.hash,
            ITerm::App(x) => x.2.hash,
        }
    }

    #[inline]
    pub(crate) fn lam(b: ITerm) -> ITerm {
        let m = IMeta {
            nodes: 1u64.saturating_add(b.nodes()),
            mf: b.mf().saturating_sub(1),
            hash: mix(b.hash64() ^ IH_LAM),
            has_meta: b.contains_meta(),
        };
        ITerm::Lam(Rc::new((b, m)))
    }

    #[inline]
    pub(crate) fn app(f: ITerm, a: ITerm) -> ITerm {
        let m = IMeta {
            nodes: 1u64.saturating_add(f.nodes()).saturating_add(a.nodes()),
            mf: f.mf().max(a.mf()),
            hash: mix(f.hash64().wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ a.hash64() ^ IH_APP),
            has_meta: f.contains_meta() || a.contains_meta(),
        };
        ITerm::App(Rc::new((f, a, m)))
    }

    pub(crate) fn from_term(t: &Term) -> ITerm {
        match t {
            Term::Var(n) => ITerm::Var(*n),
            Term::Lam(b) => ITerm::lam(ITerm::from_term(b)),
            Term::App(f, a) => ITerm::app(ITerm::from_term(f), ITerm::from_term(a)),
        }
    }

    pub(crate) fn from_pterm(t: &PTerm) -> ITerm {
        match t {
            PTerm::Var(n) => ITerm::Var(*n),
            PTerm::Meta(i) => ITerm::Meta(*i),
            PTerm::Lam(b) => ITerm::lam(ITerm::from_pterm(b)),
            PTerm::App(f, a) => ITerm::app(ITerm::from_pterm(f), ITerm::from_pterm(a)),
        }
    }

    pub(crate) fn to_pterm(&self) -> PTerm {
        match self {
            ITerm::Var(n) => PTerm::Var(*n),
            ITerm::Meta(i) => PTerm::Meta(*i),
            ITerm::Lam(x) => plam(x.0.to_pterm()),
            ITerm::App(x) => papp(x.0.to_pterm(), x.1.to_pterm()),
        }
    }

    #[cfg(any(test, feature = "lab"))]
    pub(crate) fn to_term(&self) -> Option<Term> {
        if self.contains_meta() {
            return None;
        }
        match self {
            ITerm::Var(n) => Some(Term::Var(*n)),
            ITerm::Lam(x) => Some(Term::Lam(Rc::new(x.0.to_term()?))),
            ITerm::App(x) => Some(Term::App(Rc::new(x.0.to_term()?), Rc::new(x.1.to_term()?))),
            ITerm::Meta(_) => None,
        }
    }
}

impl PartialEq for ITerm {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (ITerm::Var(a), ITerm::Var(b)) => a == b,
            (ITerm::Meta(a), ITerm::Meta(b)) => a == b,
            (ITerm::Lam(x), ITerm::Lam(y)) => {
                Rc::ptr_eq(x, y) || (x.1.hash == y.1.hash && x.1.nodes == y.1.nodes && x.0 == y.0)
            }
            (ITerm::App(x), ITerm::App(y)) => {
                Rc::ptr_eq(x, y)
                    || (x.2.hash == y.2.hash && x.2.nodes == y.2.nodes && x.0 == y.0 && x.1 == y.1)
            }
            _ => false,
        }
    }
}

impl Eq for ITerm {}

impl Hash for ITerm {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash64());
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IStep {
    Did(ITerm, i64),
    MetaHead,
    Nf,
    TooBig,
}

#[inline]
fn iterm_ptr(t: &ITerm) -> usize {
    match t {
        ITerm::Lam(x) => Rc::as_ptr(x) as usize,
        ITerm::App(x) => Rc::as_ptr(x) as usize,
        _ => 0,
    }
}

#[derive(Default)]
struct PtrHasher(u64);

impl std::hash::Hasher for PtrHasher {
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
    fn write_usize(&mut self, n: usize) {
        self.0 = self.0.rotate_left(7) ^ (n as u64);
    }
    #[inline]
    fn write_u32(&mut self, n: u32) {
        self.0 = self.0.rotate_left(7) ^ u64::from(n);
    }
}

type PtrMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<PtrHasher>>;

struct HeadScratch {
    shift_memo: PtrMap<(usize, u32), Option<ITerm>>,
    subst_memo: PtrMap<(usize, u32), Option<ITerm>>,
    count_memo: PtrMap<(usize, u32), u64>,
    shift_cache: Vec<Option<ITerm>>,
}

impl HeadScratch {
    fn new() -> Self {
        Self {
            shift_memo: PtrMap::default(),
            subst_memo: PtrMap::default(),
            count_memo: PtrMap::default(),
            shift_cache: Vec::new(),
        }
    }
}

thread_local! {
    static HEAD_SCRATCH: std::cell::RefCell<HeadScratch> =
        std::cell::RefCell::new(HeadScratch::new());
}

fn shift_above_i_with(
    t: &ITerm,
    d: u32,
    cutoff: u32,
    memo: &mut PtrMap<(usize, u32), Option<ITerm>>,
) -> Option<ITerm> {
    fn go(
        t: &ITerm,
        d: u32,
        cutoff: u32,
        memo: &mut PtrMap<(usize, u32), Option<ITerm>>,
    ) -> Option<ITerm> {
        if t.mf() <= cutoff {
            return None;
        }
        let use_memo = t.nodes() > 32;
        if use_memo {
            let key = (iterm_ptr(t), cutoff);
            if let Some(hit) = memo.get(&key) {
                return hit.clone();
            }
        }
        let res = match t {
            ITerm::Var(n) => Some(ITerm::Var(n + d)),
            ITerm::Lam(x) => go(&x.0, d, cutoff + 1, memo).map(ITerm::lam),
            ITerm::App(x) => {
                let nf = go(&x.0, d, cutoff, memo);
                let na = go(&x.1, d, cutoff, memo);
                if nf.is_none() && na.is_none() {
                    None
                } else {
                    Some(ITerm::app(
                        nf.unwrap_or_else(|| x.0.clone()),
                        na.unwrap_or_else(|| x.1.clone()),
                    ))
                }
            }
            ITerm::Meta(_) => None,
        };
        if use_memo {
            memo.insert((iterm_ptr(t), cutoff), res.clone());
        }
        res
    }
    if t.mf() <= cutoff {
        return None;
    }
    if t.nodes() <= 32 {
        fn small(t: &ITerm, d: u32, cutoff: u32) -> Option<ITerm> {
            if t.mf() <= cutoff {
                return None;
            }
            match t {
                ITerm::Var(n) => Some(ITerm::Var(n + d)),
                ITerm::Lam(x) => small(&x.0, d, cutoff + 1).map(ITerm::lam),
                ITerm::App(x) => {
                    let nf = small(&x.0, d, cutoff);
                    let na = small(&x.1, d, cutoff);
                    if nf.is_none() && na.is_none() {
                        None
                    } else {
                        Some(ITerm::app(
                            nf.unwrap_or_else(|| x.0.clone()),
                            na.unwrap_or_else(|| x.1.clone()),
                        ))
                    }
                }
                ITerm::Meta(_) => None,
            }
        }
        return small(t, d, cutoff);
    }
    memo.clear();
    let res = go(t, d, cutoff, memo);
    memo.clear();
    if memo.capacity() > 16_384 {
        *memo = PtrMap::default();
    }
    res
}

fn subst_dec_i_with(t: &ITerm, j: u32, s: &ITerm, sc: &mut HeadScratch) -> ITerm {
    let s_closed = s.mf() == 0;
    if t.mf() < j {
        return t.clone();
    }
    if t.nodes() <= 32 && (s_closed || s.nodes() <= 32) {
        fn small(t: &ITerm, j: u32, j0: u32, s: &ITerm, s_closed: bool) -> Option<ITerm> {
            if t.mf() < j {
                return None;
            }
            match t {
                ITerm::Var(n) => {
                    if *n == j {
                        let depth = j - j0;
                        if s_closed || depth == 0 {
                            Some(s.clone())
                        } else {
                            let mut empty = PtrMap::default();
                            Some(
                                shift_above_i_with(s, depth, 0, &mut empty)
                                    .unwrap_or_else(|| s.clone()),
                            )
                        }
                    } else {
                        Some(ITerm::Var(n - 1))
                    }
                }
                ITerm::Meta(_) => None,
                ITerm::Lam(x) => small(&x.0, j + 1, j0, s, s_closed).map(ITerm::lam),
                ITerm::App(x) => {
                    let nf = small(&x.0, j, j0, s, s_closed);
                    let na = small(&x.1, j, j0, s, s_closed);
                    if nf.is_none() && na.is_none() {
                        None
                    } else {
                        Some(ITerm::app(
                            nf.unwrap_or_else(|| x.0.clone()),
                            na.unwrap_or_else(|| x.1.clone()),
                        ))
                    }
                }
            }
        }
        return small(t, j, j, s, s_closed).unwrap_or_else(|| t.clone());
    }
    fn go(
        t: &ITerm,
        j: u32,
        j0: u32,
        s: &ITerm,
        s_closed: bool,
        sc: &mut HeadScratch,
    ) -> Option<ITerm> {
        if t.mf() < j {
            return None;
        }
        let use_memo = t.nodes() > 32;
        if use_memo {
            let key = (iterm_ptr(t), j);
            if let Some(hit) = sc.subst_memo.get(&key) {
                return hit.clone();
            }
        }
        let res = match t {
            ITerm::Var(n) => {
                if *n == j {
                    let depth = (j - j0) as usize;
                    if s_closed || depth == 0 {
                        Some(s.clone())
                    } else {
                        if sc.shift_cache.len() <= depth {
                            sc.shift_cache.resize(depth + 1, None);
                        }
                        if sc.shift_cache[depth].is_none() {
                            let shifted =
                                shift_above_i_with(s, depth as u32, 0, &mut sc.shift_memo)
                                    .unwrap_or_else(|| s.clone());
                            sc.shift_cache[depth] = Some(shifted);
                        }
                        sc.shift_cache[depth].clone()
                    }
                } else {
                    Some(ITerm::Var(n - 1))
                }
            }
            ITerm::Meta(_) => None,
            ITerm::Lam(x) => go(&x.0, j + 1, j0, s, s_closed, sc).map(ITerm::lam),
            ITerm::App(x) => {
                let nf = go(&x.0, j, j0, s, s_closed, sc);
                let na = go(&x.1, j, j0, s, s_closed, sc);
                if nf.is_none() && na.is_none() {
                    None
                } else {
                    Some(ITerm::app(
                        nf.unwrap_or_else(|| x.0.clone()),
                        na.unwrap_or_else(|| x.1.clone()),
                    ))
                }
            }
        };
        if use_memo {
            sc.subst_memo.insert((iterm_ptr(t), j), res.clone());
        }
        res
    }
    sc.shift_cache.clear();
    sc.subst_memo.clear();
    let res = go(t, j, j, s, s_closed, sc).unwrap_or_else(|| t.clone());
    sc.shift_cache.clear();
    sc.subst_memo.clear();
    if sc.subst_memo.capacity() > 16_384 {
        sc.subst_memo = PtrMap::default();
    }
    res
}

/// Count occurrences of variable `j` in `t`, preserving DAG sharing via
/// pointer-keyed memoization and short-circuiting as soon as the count
/// exceeds `limit` (returning `None`).
fn count_var_capped_i_with(
    t: &ITerm,
    j: u32,
    limit: u64,
    memo: &mut PtrMap<(usize, u32), u64>,
) -> Option<u64> {
    fn go(t: &ITerm, j: u32, limit: u64, memo: &mut PtrMap<(usize, u32), u64>) -> Option<u64> {
        if t.mf() < j {
            return Some(0);
        }
        let use_memo = t.nodes() > 32;
        if use_memo {
            if let Some(&c) = memo.get(&(iterm_ptr(t), j)) {
                return (c <= limit).then_some(c);
            }
        }
        let c = match t {
            ITerm::Var(n) => (*n == j) as u64,
            ITerm::Meta(_) => 0,
            ITerm::Lam(x) => go(&x.0, j + 1, limit, memo)?,
            ITerm::App(x) => {
                let c1 = go(&x.0, j, limit, memo)?;
                let c2 = go(&x.1, j, limit - c1, memo)?;
                c1 + c2
            }
        };
        if c > limit {
            return None;
        }
        if use_memo {
            memo.insert((iterm_ptr(t), j), c);
        }
        Some(c)
    }
    if t.mf() < j {
        return Some(0);
    }
    if t.nodes() <= 32 {
        fn small(t: &ITerm, j: u32, limit: u64) -> Option<u64> {
            if t.mf() < j {
                return Some(0);
            }
            let c = match t {
                ITerm::Var(n) => (*n == j) as u64,
                ITerm::Meta(_) => 0,
                ITerm::Lam(x) => small(&x.0, j + 1, limit)?,
                ITerm::App(x) => {
                    let c1 = small(&x.0, j, limit)?;
                    let c2 = small(&x.1, j, limit - c1)?;
                    c1 + c2
                }
            };
            (c <= limit).then_some(c)
        }
        return small(t, j, limit);
    }
    memo.clear();
    let res = go(t, j, limit, memo);
    memo.clear();
    if memo.capacity() > 16_384 {
        *memo = PtrMap::default();
    }
    res
}

pub(crate) fn head_step_i(t: &ITerm, max_nodes: u64) -> IStep {
    match t {
        ITerm::Var(_) => IStep::Nf,
        ITerm::Meta(_) => IStep::MetaHead,
        ITerm::Lam(x) => match head_step_i(&x.0, max_nodes) {
            IStep::Did(b2, d) => IStep::Did(ITerm::lam(b2), d),
            other => other,
        },
        ITerm::App(x) => match &x.0 {
            ITerm::Lam(bx) => {
                let (bsz, asz) = (bx.0.nodes(), x.1.nodes());
                if bsz > max_nodes {
                    return IStep::TooBig;
                }
                let max_occ = (max_nodes - bsz) / asz.max(1);
                HEAD_SCRATCH.with(|cell| {
                    let mut sc = cell.borrow_mut();
                    let Some(occ) = count_var_capped_i_with(&bx.0, 1, max_occ, &mut sc.count_memo)
                    else {
                        return IStep::TooBig;
                    };
                    let bound = bsz + occ.saturating_mul(asz);
                    if bound > max_nodes {
                        return IStep::TooBig;
                    }
                    let delta = (occ * asz) as i64 - occ as i64 - asz as i64 - 2;
                    IStep::Did(subst_dec_i_with(&bx.0, 1, &x.1, &mut sc), delta)
                })
            }
            ITerm::Meta(_) => IStep::MetaHead,
            _ => match head_step_i(&x.0, max_nodes) {
                IStep::Did(f2, d) => IStep::Did(ITerm::app(f2, x.1.clone()), d),
                other => other,
            },
        },
    }
}

/// Explicit head-spine representation for `ITerm` head-reduction traces:
/// avoids O(arity) spine traversal and O(arity) `Rc` spine rebuilding on
/// every β-step.
#[cfg(any(test, feature = "lab"))]
pub(crate) struct HeadState {
    pub(crate) lams: u32,
    pub(crate) head: ITerm,
    /// Spine arguments, innermost (applied directly to `head`) at `spine.last()`.
    pub(crate) spine: Vec<ITerm>,
    /// Sum of `a.nodes()` over `spine`.
    pub(crate) spine_nodes: u64,
}

#[cfg(any(test, feature = "lab"))]
pub(crate) enum HeadStep {
    Did,
    Nf,
    MetaHead,
    TooBig,
}

#[cfg(any(test, feature = "lab"))]
impl HeadState {
    pub(crate) fn from_iterm(mut t: ITerm) -> Self {
        let mut s = Self {
            lams: 0,
            head: ITerm::Var(1),
            spine: Vec::new(),
            spine_nodes: 0,
        };
        s.unwind(&mut t);
        s.head = t;
        s
    }

    #[inline]
    fn unwind(&mut self, t: &mut ITerm) {
        loop {
            match t {
                ITerm::App(x) => {
                    let a = x.1.clone();
                    self.spine_nodes += a.nodes();
                    self.spine.push(a);
                    *t = x.0.clone();
                }
                ITerm::Lam(x) if self.spine.is_empty() => {
                    self.lams += 1;
                    *t = x.0.clone();
                }
                _ => break,
            }
        }
    }

    #[inline]
    pub(crate) fn total_nodes(&self) -> u64 {
        u64::from(self.lams) + self.head.nodes() + self.spine_nodes + self.spine.len() as u64
    }

    pub(crate) fn step(&mut self, max_nodes: u64) -> HeadStep {
        if self.spine.is_empty() {
            return match self.head {
                ITerm::Var(_) => HeadStep::Nf,
                ITerm::Meta(_) => HeadStep::MetaHead,
                ITerm::Lam(_) | ITerm::App(_) => unreachable!("unwound invariant"),
            };
        }
        match &self.head {
            ITerm::Lam(bx) => {
                let arg = self.spine.pop().expect("non-empty spine");
                self.spine_nodes -= arg.nodes();
                let (bsz, asz) = (bx.0.nodes(), arg.nodes());
                if bsz > max_nodes {
                    return HeadStep::TooBig;
                }
                let max_occ = (max_nodes - bsz) / asz.max(1);
                let next_opt = HEAD_SCRATCH.with(|cell| {
                    let mut sc = cell.borrow_mut();
                    let occ = count_var_capped_i_with(&bx.0, 1, max_occ, &mut sc.count_memo)?;
                    let bound = bsz + occ.saturating_mul(asz);
                    if bound > max_nodes {
                        return None;
                    }
                    Some(subst_dec_i_with(&bx.0, 1, &arg, &mut sc))
                });
                let Some(mut next) = next_opt else {
                    return HeadStep::TooBig;
                };
                self.unwind(&mut next);
                self.head = next;
                HeadStep::Did
            }
            ITerm::Meta(_) => HeadStep::MetaHead,
            ITerm::Var(_) => HeadStep::Nf,
            ITerm::App(_) => unreachable!("unwound invariant"),
        }
    }

    pub(crate) fn to_pterm(&self) -> PTerm {
        let mut cur = self.head.to_pterm();
        for a in self.spine.iter().rev() {
            cur = papp(cur, a.to_pterm());
        }
        for _ in 0..self.lams {
            cur = plam(cur);
        }
        cur
    }
}

pub(crate) fn strip_lams_i(mut t: &ITerm) -> (u32, &ITerm) {
    let mut k = 0;
    while let ITerm::Lam(x) = t {
        k += 1;
        t = &x.0;
    }
    (k, t)
}

/// Allocation-free check for `plug_i(w, z) == target`.
#[cfg(any(test, feature = "lab"))]
pub(crate) fn eq_plugged_i(w: &ITerm, z: &ITerm, target: &ITerm) -> bool {
    if !w.contains_meta() {
        return w == target;
    }
    match (w, target) {
        (ITerm::Meta(_), _) => z == target,
        (ITerm::Lam(wx), ITerm::Lam(tx)) => eq_plugged_i(&wx.0, z, &tx.0),
        (ITerm::App(wx), ITerm::App(tx)) => {
            eq_plugged_i(&wx.0, z, &tx.0) && eq_plugged_i(&wx.1, z, &tx.1)
        }
        _ => false,
    }
}

pub(crate) fn spine_i(t: &ITerm) -> Option<(&ITerm, Vec<&ITerm>)> {
    let (mut f, mut args) = match t {
        ITerm::App(x) => (&x.0, vec![&x.1]),
        _ => return None,
    };
    while let ITerm::App(x) = f {
        args.push(&x.1);
        f = &x.0;
    }
    args.reverse();
    Some((f, args))
}

fn match_wrapper_i(w: &ITerm, x: &ITerm) -> Option<ITerm> {
    fn go(w: &ITerm, x: &ITerm, out: &mut Option<ITerm>) -> bool {
        match (w, x) {
            (ITerm::Meta(_), _) => match out {
                Some(prev) => prev == x,
                None => {
                    *out = Some(x.clone());
                    true
                }
            },
            (ITerm::Var(a), ITerm::Var(b)) => a == b,
            (ITerm::Lam(wb), ITerm::Lam(xb)) => go(&wb.0, &xb.0, out),
            (ITerm::App(wf), ITerm::App(xf)) => go(&wf.0, &xf.0, out) && go(&wf.1, &xf.1, out),
            _ => false,
        }
    }
    let mut out = None;
    if go(w, x, &mut out) {
        out
    } else {
        None
    }
}

fn tower_index_i(w: &ITerm, c0: &ITerm, x: &ITerm) -> Option<u32> {
    let mut cur = x.clone();
    let mut n = 0u32;
    loop {
        if cur == *c0 {
            return Some(n);
        }
        let inner = match_wrapper_i(w, &cur)?;
        cur = inner;
        n += 1;
    }
}

/// Verify the pattern reduction `l →ₕ⁺ r` (exact syntactic match) with
/// every *proper source state* — `l` and every state before `r` — a
/// non-abstraction and non-`Meta`, within `max_steps`. Returns the
/// number of steps taken.
///
/// The source-state condition (not merely "intermediate states") is what
/// the lifting lemma needs: if a source state were an abstraction, the
/// head step in a left-spine context would consume that abstraction via
/// the outer redex instead of reducing beneath it. In v1 every check
/// starts from an application, so the distinction is latent; it is
/// enforced here so later lemma systems cannot fall through the gap.
pub fn check_reduces(
    l: &PTerm,
    r: &PTerm,
    max_steps: u32,
    max_nodes: u64,
) -> Result<u32, CheckFail> {
    if matches!(l, PTerm::Lam(_) | PTerm::Meta(_)) {
        return Err(CheckFail::BadIntermediate(0));
    }
    let mut cur = ITerm::from_pterm(l);
    let target = ITerm::from_pterm(r);
    for i in 1..=max_steps {
        cur = match head_step_i(&cur, max_nodes) {
            IStep::Did(next, _) => next,
            IStep::MetaHead => return Err(CheckFail::MetaHead(i)),
            IStep::Nf => return Err(CheckFail::ReachedNf(i)),
            IStep::TooBig => return Err(CheckFail::TooBig(i)),
        };
        if cur == target {
            return Ok(i);
        }
        // Instantiation-stability: `App` and `Var` stay non-abstractions
        // under every closed instantiation; `Lam` and `Meta` do not.
        if matches!(cur, ITerm::Lam(_) | ITerm::Meta(_)) {
            return Err(CheckFail::BadIntermediate(i));
        }
    }
    Err(CheckFail::Budget)
}

/// Strip leading lambdas: `(count, body)`. Head reduction is defined
/// under leading binders, so a state `λᵏ. (A · Wⁿ[C0])` with A, W, C0
/// all closed carries the ratchet exactly as the top-level state does:
/// infinite head reduction of the body is infinite head reduction of
/// the state. The frontier classifier measured 1,320/2,032 unknowns
/// presenting as bare abstractions — without stripping, discovery and
/// INIT are blind to all of them.
pub fn strip_lams(mut t: &PTerm) -> (u32, &PTerm) {
    let mut k = 0;
    while let PTerm::Lam(b) = t {
        k += 1;
        t = b;
    }
    (k, t)
}

/// A ratchet certificate (certificate specification §3): head `A`, wrapper `W[Z]`, base `C0`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ratchet {
    pub a: Term,
    pub w: PTerm,
    pub c0: Term,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertReport {
    pub open_steps: u32,
    pub desc_steps: u32,
    pub base_steps: u32,
    /// Concrete head steps from the target to the matched milestone.
    pub init_steps: u32,
    /// Tower height of the matched milestone argument.
    pub init_tower: u32,
    /// Trailing spine arguments carried past the tower (v1.2).
    pub init_trail: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CertFail {
    Open(CheckFail),
    Desc(CheckFail),
    Base(CheckFail),
    /// INIT never matched `A · Wⁿ[C0]` within its budgets.
    Init,
    Shape(&'static str),
}

impl fmt::Display for CertFail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CertFail::Open(c) => write!(f, "OPEN: {c}"),
            CertFail::Desc(c) => write!(f, "DESC: {c}"),
            CertFail::Base(c) => write!(f, "BASE: {c}"),
            CertFail::Init => write!(f, "INIT never matched within its budgets"),
            CertFail::Shape(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for CertFail {}

/// Match `x` against the wrapper pattern: if `x = W[y]` for a unique `y`
/// filling every `Meta` position consistently, return `y`.
pub fn match_wrapper(w: &PTerm, x: &PTerm) -> Option<PTerm> {
    fn go(w: &PTerm, x: &PTerm, out: &mut Option<PTerm>) -> bool {
        match (w, x) {
            (PTerm::Meta(_), _) => match out {
                Some(prev) => prev == x,
                None => {
                    *out = Some(x.clone());
                    true
                }
            },
            (PTerm::Var(a), PTerm::Var(b)) => a == b,
            (PTerm::Lam(wb), PTerm::Lam(xb)) => go(wb, xb, out),
            (PTerm::App(wf, wa), PTerm::App(xf, xa)) => go(wf, xf, out) && go(wa, xa, out),
            _ => false,
        }
    }
    let mut out = None;
    if go(w, x, &mut out) {
        out
    } else {
        None
    }
}

/// Split an application spine: `Some((head, args))` with `t = head a₁ … aₖ`
/// and k ≥ 1, or `None` if `t` is not an application. The head is returned
/// as the innermost function `Rc` so callers can key on it cheaply.
pub fn spine(t: &PTerm) -> Option<(&Rc<PTerm>, Vec<&Rc<PTerm>>)> {
    let (mut f, mut args) = match t {
        PTerm::App(f, a) => (f, vec![a]),
        _ => return None,
    };
    while let PTerm::App(g, a) = &**f {
        args.push(a);
        f = g;
    }
    args.reverse();
    Some((f, args))
}

/// `Some(n)` iff `x == Wⁿ[C0]`.
pub fn tower_index(w: &PTerm, c0: &PTerm, x: &PTerm) -> Option<u32> {
    let mut cur = x.clone();
    let mut n = 0u32;
    loop {
        if cur == *c0 {
            return Some(n);
        }
        {
            let inner = match_wrapper(w, &cur)?;
            cur = inner;
            n += 1;
        }
    }
}

/// The shape gates all three trusted verifiers share: `A` and `C0`
/// closed, `W` a pattern-closed wrapper whose holes are all `Meta(0)`,
/// and the target closed. Each verifier's extra data (HTR's eraser, the
/// selector's `P`) is gated beside its own obligations; a certificate
/// that fails both a shared gate and an extra one now reports the shared
/// reason, which is the only behavioural difference from checking them
/// inline.
fn check_common_shape(t: &Term, a: &Term, c0: &Term, w: &PTerm) -> Result<(), &'static str> {
    if !a.is_closed() {
        return Err("A not closed");
    }
    if !c0.is_closed() {
        return Err("C0 not closed");
    }
    if !w.contains_meta() {
        return Err("W has no Meta");
    }
    if w.max_free(0) != 0 {
        return Err("W not pattern-closed");
    }
    if !wrapper_holes_are_meta0(w) {
        return Err("W holes must all be Meta(0)");
    }
    if !t.is_closed() {
        return Err("target not closed");
    }
    Ok(())
}

/// The trusted verifier. Establishes that `t` has no normal form
/// (per the glue theorem in certificate specification §3) or fails.
pub fn verify(t: &Term, cert: &Ratchet, b: &CertBudgets) -> Result<CertReport, CertFail> {
    let (lemma_steps, init_steps, max_nodes) = (b.lemma_steps, b.steps, b.nodes);
    check_common_shape(t, &cert.a, &cert.c0, &cert.w).map_err(CertFail::Shape)?;

    let a = PTerm::from_term(&cert.a);
    let c0 = PTerm::from_term(&cert.c0);
    let w = cert.w.clone();

    // OPEN: A Z →ₕ⁺ (Z Z) W[Z]
    let open_l = papp(a.clone(), PTerm::Meta(0));
    let open_r = papp(papp(PTerm::Meta(0), PTerm::Meta(0)), w.clone());
    let open_steps =
        check_reduces(&open_l, &open_r, lemma_steps, max_nodes).map_err(CertFail::Open)?;

    // DESC: W[Z] W[Z] →ₕ⁺ Z Z
    let desc_l = papp(w.clone(), w.clone());
    let desc_r = papp(PTerm::Meta(0), PTerm::Meta(0));
    let desc_steps =
        check_reduces(&desc_l, &desc_r, lemma_steps, max_nodes).map_err(CertFail::Desc)?;

    // BASE: C0 C0 →ₕ⁺ A (fully concrete)
    let base_l = papp(c0.clone(), c0.clone());
    let base_steps = check_reduces(&base_l, &a, lemma_steps, max_nodes).map_err(CertFail::Base)?;

    // INIT: T →ₕ* λᵏ.(A Wⁿ[C0] y⃗) for some k, n and any concrete trailing
    // vector y⃗ (v1.2; j = 0 is the v1 shape). Matching under leading
    // binders is sound because A, W, C0 are all closed (checked above):
    // the body's infinite head reduction is the state's. Trailing args are
    // sound by iterated lifting: every state of the certified infinite
    // chain A Wⁿ →ₕ A Wⁿ⁺¹ →ₕ … is a non-abstraction — check_reduces
    // enforces it on every proper source, and in the assembled chain each
    // lemma endpoint occurs applied to the pending tower argument (BASE's
    // endpoint A appears only as A Wⁿ⁺¹[C0]), hence as an application. So
    // appending y⃗ maps the chain step-for-step onto an infinite head
    // reduction of the matched body; after the first lift every state is
    // syntactically an application, so further lifts are automatic. INIT
    // never compares trailing vectors across observed milestones: it
    // selects ONE state, and the lifted certified execution preserves that
    // exact vector, open or closed — y⃗ is never substituted into,
    // shifted, or inspected.
    let landing = init_landing(t, &a, &w, &c0, init_steps, max_nodes).ok_or(CertFail::Init)?;
    Ok(CertReport {
        open_steps,
        desc_steps,
        base_steps,
        init_steps: landing.steps,
        init_tower: landing.tower,
        init_trail: landing.trail.len() as u32,
    })
}

/// Where INIT landed: the state `λᵏ.(A Wⁿ[C0] y⃗)`, decomposed. Returned
/// whole so that consumers which need the landing itself — the Lean
/// emitter quantifies over `k`, `n` and `y⃗` — read it off the search
/// instead of replaying the head trace and re-deriving it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitLanding {
    /// Concrete head steps from the target to the matched milestone.
    pub steps: u32,
    /// Tower height `n` of the matched milestone argument.
    pub tower: u32,
    /// Leading binders `k` of the landing state.
    pub binders: u32,
    /// Trailing spine arguments `y⃗` carried past the tower (v1.2), in
    /// spine order. Entries may be open: lifting never substitutes into,
    /// shifts, or inspects them.
    pub trail: Vec<PTerm>,
}

/// The shared INIT loop (v1.2 shape, soundness note above): bounded
/// concrete head reduction from `t`, matching `λᵏ.(A Wⁿ[C0] y⃗)`.
/// Returns the landing on the first match.
pub fn init_landing(
    t: &Term,
    a: &PTerm,
    w: &PTerm,
    c0: &PTerm,
    init_steps: u32,
    max_nodes: u64,
) -> Option<InitLanding> {
    let mut cur = ITerm::from_term(t);
    let ai = ITerm::from_pterm(a);
    let wi = ITerm::from_pterm(w);
    let c0i = ITerm::from_pterm(c0);
    for i in 0..=init_steps {
        let (binders, body) = strip_lams_i(&cur);
        if let Some((h, args)) = spine_i(body) {
            if *h == ai {
                if let Some(n) = tower_index_i(&wi, &c0i, args[0]) {
                    return Some(InitLanding {
                        steps: i,
                        tower: n,
                        binders,
                        trail: args[1..].iter().map(|y| y.to_pterm()).collect(),
                    });
                }
            }
        }
        if cur.nodes() > max_nodes {
            break;
        }
        cur = match head_step_i(&cur, max_nodes) {
            IStep::Did(next, _) => next,
            // Concrete terms contain no Meta; Nf means head reduction
            // terminated — INIT can never match past this point.
            _ => break,
        };
    }
    None
}

/// `check_reduces` with →ₕ* semantics: zero steps succeed when `l == r`
/// syntactically. Needed by the HeadTowerRatchet's BASE, which is empty
/// exactly when `C0 = A` (the forcing family). With ≥1 step the source
/// conditions are identical to `check_reduces`.
pub fn check_reduces_star(
    l: &PTerm,
    r: &PTerm,
    max_steps: u32,
    max_nodes: u64,
) -> Result<u32, CheckFail> {
    if l == r {
        return Ok(0);
    }
    check_reduces(l, r, max_steps, max_nodes)
}

/// A `HeadTowerRatchet` certificate (certificate specification §5):
/// closed head `A`, wrapper pattern `W[Z]` (holes `Meta(0)`), closed
/// tower base `C0`, closed eraser `I`. Certifies loops whose tower
/// argument itself takes head position — the shape v1's opacity must
/// abort on (`A Z →ₕ⁺ Z W[Z]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadTowerRatchet {
    pub a: Term,
    pub w: PTerm,
    pub c0: Term,
    pub i: Term,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtrReport {
    /// Steps of BASE/OPEN/SPREAD/PEEL/BOUNCE/ERASE in that order
    /// (BASE may be 0; the rest are ≥1).
    pub obligation_steps: [u32; 6],
    pub init_steps: u32,
    pub init_tower: u32,
    pub init_trail: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HtrFail {
    Base(CheckFail),
    Open(CheckFail),
    Spread(CheckFail),
    Peel(CheckFail),
    Bounce(CheckFail),
    Erase(CheckFail),
    Init,
    Shape(&'static str),
}

impl fmt::Display for HtrFail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HtrFail::Base(c) => write!(f, "BASE: {c}"),
            HtrFail::Open(c) => write!(f, "OPEN: {c}"),
            HtrFail::Spread(c) => write!(f, "SPREAD: {c}"),
            HtrFail::Peel(c) => write!(f, "PEEL: {c}"),
            HtrFail::Bounce(c) => write!(f, "BOUNCE: {c}"),
            HtrFail::Erase(c) => write!(f, "ERASE: {c}"),
            HtrFail::Init => write!(f, "INIT never matched within its budgets"),
            HtrFail::Shape(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for HtrFail {}

/// The trusted HeadTowerRatchet verifier. Establishes that `t` has no
/// normal form, per the fixed assembly theorem (certificate specification §5): the six
/// obligations mechanically derive the rank step
/// `R(m,N): Xₘ₊₁ X_N →ₕ⁺ Xₘ X_N` (SPREAD; PEEL×N; BASE+BOUNCE; PEEL×m;
/// BASE+ERASE — each lemma lifted into its right-spine context, licensed
/// because every proper source state is a non-abstraction) and the cycle
/// `A Xₙ →ₕ⁺(OPEN) Xₙ Xₙ₊₁ →ₕ⁺ R(n−1,n+1)…R(0,n+1) →ₕ* (BASE) A Xₙ₊₁`,
/// hence an infinite head chain from the INIT-matched state, trailing
/// vector and leading binders carried exactly as in v1.2. The theorem is
/// proved once (on paper now, in Lean later); this function only replays
/// its six bounded symbolic obligations plus INIT.
pub fn verify_htr(
    t: &Term,
    cert: &HeadTowerRatchet,
    b: &CertBudgets,
) -> Result<HtrReport, HtrFail> {
    let (lemma_steps, init_steps, max_nodes) = (b.lemma_steps, b.steps, b.nodes);
    check_common_shape(t, &cert.a, &cert.c0, &cert.w).map_err(HtrFail::Shape)?;
    if !cert.i.is_closed() {
        return Err(HtrFail::Shape("I not closed"));
    }

    let a = PTerm::from_term(&cert.a);
    let c0 = PTerm::from_term(&cert.c0);
    let i = PTerm::from_term(&cert.i);
    let w = cert.w.clone();
    let z = || PTerm::Meta(0);
    let q = || PTerm::Meta(1);

    // The six obligations. `W[Z]` is literally `w` (its holes ARE Z);
    // no plugging happens anywhere — Z and Q stay opaque throughout.
    // BASE(Z):     C0 Z    →ₕ* A Z
    let base = check_reduces_star(
        &papp(c0.clone(), z()),
        &papp(a.clone(), z()),
        lemma_steps,
        max_nodes,
    )
    .map_err(HtrFail::Base)?;
    // OPEN(Z):     A Z     →ₕ⁺ Z W[Z]   (endpoint Z-headed: matched, never reduced)
    let open = check_reduces(
        &papp(a.clone(), z()),
        &papp(z(), w.clone()),
        lemma_steps,
        max_nodes,
    )
    .map_err(HtrFail::Open)?;
    // SPREAD(Z,Q): W[Z] Q  →ₕ⁺ Q I Z Q
    let spread = check_reduces(
        &papp(w.clone(), q()),
        &papp(papp(papp(q(), i.clone()), z()), q()),
        lemma_steps,
        max_nodes,
    )
    .map_err(HtrFail::Spread)?;
    // PEEL(Z):     W[Z] I  →ₕ⁺ Z I
    let peel = check_reduces(
        &papp(w.clone(), i.clone()),
        &papp(z(), i.clone()),
        lemma_steps,
        max_nodes,
    )
    .map_err(HtrFail::Peel)?;
    // BOUNCE(Z):   A I Z   →ₕ⁺ Z I I Z
    let bounce = check_reduces(
        &papp(papp(a.clone(), i.clone()), z()),
        &papp(papp(papp(z(), i.clone()), i.clone()), z()),
        lemma_steps,
        max_nodes,
    )
    .map_err(HtrFail::Bounce)?;
    // ERASE(Z):    A I I Z →ₕ⁺ Z   (endpoint bare Meta: matched, never reduced)
    let erase = check_reduces(
        &papp(papp(papp(a.clone(), i.clone()), i.clone()), z()),
        &z(),
        lemma_steps,
        max_nodes,
    )
    .map_err(HtrFail::Erase)?;

    // INIT: identical machinery to v1.2 — same tower, same lifting.
    let landing = init_landing(t, &a, &w, &c0, init_steps, max_nodes).ok_or(HtrFail::Init)?;
    Ok(HtrReport {
        obligation_steps: [base, open, spread, peel, bounce, erase],
        init_steps: landing.steps,
        init_tower: landing.tower,
        init_trail: landing.trail.len() as u32,
    })
}

/// True iff every metavariable in `t` is `Meta(0)` (and there is at
/// least none of any other id). The wrapper helpers `plug` /
/// `match_wrapper` collapse ALL hole ids into one — sound only for
/// single-id wrappers, so both trusted verifiers gate on this before
/// any multi-meta v3 code can meet the old helpers by accident.
fn wrapper_holes_are_meta0(t: &PTerm) -> bool {
    match t {
        PTerm::Meta(i) => *i == 0,
        PTerm::Var(_) => true,
        PTerm::Lam(b) => wrapper_holes_are_meta0(b),
        PTerm::App(f, a) => wrapper_holes_are_meta0(f) && wrapper_holes_are_meta0(a),
    }
}

/// Rename metavariable ids syntactically (`W[Z]` → `W[Q]`). Done
/// BEFORE any checking — the checkers themselves never plug or rename;
/// Z and Q stay opaque throughout.
pub fn rename_meta(t: &PTerm, from: u32, to: u32) -> PTerm {
    match t {
        PTerm::Meta(i) if *i == from => PTerm::Meta(to),
        PTerm::Meta(i) => PTerm::Meta(*i),
        PTerm::Var(n) => PTerm::Var(*n),
        PTerm::Lam(b) => plam(rename_meta(b, from, to)),
        PTerm::App(f, a) => papp(rename_meta(f, from, to), rename_meta(a, from, to)),
    }
}

/// A SelectorRatchet certificate (certificate specification §6), forced by the 35-bit exemplar
/// `01000110100001100001011000001111010`): the wrapper is a
/// *selector* — applied to a fresh argument it hands control to that
/// argument carrying a second unary pattern `P[Z]` (FAN), and one
/// wrapper layer applied to `P[Z]` reduces to the stored layer
/// (SELECT). The descent drops the tower index through the argument's
/// own contraction, with every metavariable opaque throughout — the
/// shape both v1 (OPEN endpoint mismatch) and HTR (SPREAD endpoint
/// mismatch) must reject.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectorRatchet {
    pub a: Term,
    pub w: PTerm,
    pub p: PTerm,
    pub c0: Term,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelReport {
    /// Steps of OPEN/FAN/SELECT/BASE in that order (BASE may be 0).
    pub obligation_steps: [u32; 4],
    pub init_steps: u32,
    pub init_tower: u32,
    pub init_trail: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelFail {
    Open(CheckFail),
    Fan(CheckFail),
    Select(CheckFail),
    Base(CheckFail),
    Init,
    Shape(&'static str),
}

impl fmt::Display for SelFail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SelFail::Open(c) => write!(f, "OPEN: {c}"),
            SelFail::Fan(c) => write!(f, "FAN: {c}"),
            SelFail::Select(c) => write!(f, "SELECT: {c}"),
            SelFail::Base(c) => write!(f, "BASE: {c}"),
            SelFail::Init => write!(f, "INIT never matched within its budgets"),
            SelFail::Shape(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for SelFail {}

/// The trusted SelectorRatchet verifier. Establishes that `t` has no
/// normal form per the glue theorem (certificate specification §6): with `Xₙ = Wⁿ[C0]`,
/// the rank step is FAN at (Z:=Xₘ₋₁, Q:=Xₙ₊₁) followed by SELECT at
/// (Q:=Xₙ, Z:=Xₘ₋₁) lifted through the trailing `Xₙ₊₁`
/// (`Xₘ Xₙ₊₁ →ₕ⁺ Xₙ₊₁ P[Xₘ₋₁] Xₙ₊₁ = W[Xₙ] P[Xₘ₋₁] Xₙ₊₁ →ₕ⁺
/// Xₘ₋₁ Xₙ₊₁`), and the cycle is OPEN, n rank steps, BASE at
/// Z:=Xₙ₊₁ — every proper source a non-abstraction, so the whole
/// chain lifts through trailing vectors and leading binders exactly
/// as v1.2's. INIT is v1's landing, unchanged.
pub fn verify_selector(
    t: &Term,
    cert: &SelectorRatchet,
    b: &CertBudgets,
) -> Result<SelReport, SelFail> {
    let (lemma_steps, init_steps, max_nodes) = (b.lemma_steps, b.steps, b.nodes);
    check_common_shape(t, &cert.a, &cert.c0, &cert.w).map_err(SelFail::Shape)?;
    if cert.p.max_free(0) != 0 {
        return Err(SelFail::Shape("P not pattern-closed"));
    }
    if !wrapper_holes_are_meta0(&cert.p) {
        return Err(SelFail::Shape("P holes must all be Meta(0)"));
    }

    let a = PTerm::from_term(&cert.a);
    let c0 = PTerm::from_term(&cert.c0);
    let w = cert.w.clone();
    let p = cert.p.clone();
    let z = || PTerm::Meta(0);
    let q = || PTerm::Meta(1);

    // OPEN(Z):     A Z       →ₕ⁺ Z W[Z]
    let open = check_reduces(
        &papp(a.clone(), z()),
        &papp(z(), w.clone()),
        lemma_steps,
        max_nodes,
    )
    .map_err(SelFail::Open)?;
    // FAN(Z,Q):    W[Z] Q    →ₕ⁺ Q P[Z] Q
    let fan = check_reduces(
        &papp(w.clone(), q()),
        &papp(papp(q(), p.clone()), q()),
        lemma_steps,
        max_nodes,
    )
    .map_err(SelFail::Fan)?;
    // SELECT(Z,Q): W[Q] P[Z] →ₕ⁺ Z   (W[Q] built by syntactic
    // renaming BEFORE the check; the meta0 gates above make the
    // renaming unambiguous)
    let select = check_reduces(
        &papp(rename_meta(&w, 0, 1), p.clone()),
        &z(),
        lemma_steps,
        max_nodes,
    )
    .map_err(SelFail::Select)?;
    // BASE(Z):     C0 Z      →ₕ* A Z
    let base = check_reduces_star(
        &papp(c0.clone(), z()),
        &papp(a.clone(), z()),
        lemma_steps,
        max_nodes,
    )
    .map_err(SelFail::Base)?;

    // INIT: identical machinery to v1.2 — same tower, same lifting.
    let landing = init_landing(t, &a, &w, &c0, init_steps, max_nodes).ok_or(SelFail::Init)?;
    Ok(SelReport {
        obligation_steps: [open, fan, select, base],
        init_steps: landing.steps,
        init_tower: landing.tower,
        init_trail: landing.trail.len() as u32,
    })
}

/// A PassengerDiagonalRatchet certificate (certificate specification
/// §8.1), forced by the 36-bit exemplar
/// `010001101000010110011000110000110110`: OPEN opens to
/// `Z (Z P[Z]) W[Z]` — an *interleaved spine argument* `Z P[Z]` that is
/// metavariable-bearing and consumed by the tower head, controlling the
/// descent. Folding passengers into the HeadTowerRatchet would hide a
/// theorem union inside one record; this is its own class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PassengerDiagonalRatchet {
    pub a: Term,
    pub w: PTerm,
    pub p: PTerm,
    pub c0: Term,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PdrReport {
    /// Steps of OPEN/UNWRAP/DROP/SEED in that order (all ≥ 1).
    pub obligation_steps: [u32; 4],
    pub init_steps: u32,
    pub init_tower: u32,
    pub init_trail: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PdrFail {
    Open(CheckFail),
    Unwrap(CheckFail),
    Drop(CheckFail),
    Seed(CheckFail),
    Init,
    Shape(&'static str),
}

impl fmt::Display for PdrFail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PdrFail::Open(c) => write!(f, "OPEN: {c}"),
            PdrFail::Unwrap(c) => write!(f, "UNWRAP: {c}"),
            PdrFail::Drop(c) => write!(f, "DROP: {c}"),
            PdrFail::Seed(c) => write!(f, "SEED: {c}"),
            PdrFail::Init => write!(f, "INIT never matched within its budgets"),
            PdrFail::Shape(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for PdrFail {}

/// The trusted PassengerDiagonalRatchet verifier. Establishes that `t`
/// has no normal form per the glue theorem (certificate specification
/// §8.1): with `Xₙ = Wⁿ[C0]`, `Pₙ = P[Xₙ]`, the rank step is UNWRAP at
/// the top, UNWRAP and DROP lifted through the trailing `Xₘ`, then
/// UNWRAP again (`Xₘ₊₁ (Xₘ₊₁ Pₘ₊₁) →ₕ⁺ Xₘ Xₘ`), diagonal descent is
/// UNWRAP twice per level, and the cycle is OPEN, the rank step and
/// descent lifted through the trailing `Xₙ₊₁`, then SEED at `Q := C0`
/// lifted the same way (`A Xₙ →ₕ⁺ A Xₙ₊₁`). The n = 0 cycle closes
/// directly by SEED at `Q := X₀ P₀`. Every proper source is a
/// non-abstraction, so the whole chain lifts through trailing vectors
/// and leading binders exactly as v1.2's; every instantiation is
/// closed, so the symbolic commuting square applies. INIT is v1's
/// landing, unchanged.
pub fn verify_pdr(
    t: &Term,
    cert: &PassengerDiagonalRatchet,
    b: &CertBudgets,
) -> Result<PdrReport, PdrFail> {
    let (lemma_steps, init_steps, max_nodes) = (b.lemma_steps, b.steps, b.nodes);
    check_common_shape(t, &cert.a, &cert.c0, &cert.w).map_err(PdrFail::Shape)?;
    if cert.p.max_free(0) != 0 {
        return Err(PdrFail::Shape("P not pattern-closed"));
    }
    if !wrapper_holes_are_meta0(&cert.p) {
        return Err(PdrFail::Shape("P holes must all be Meta(0)"));
    }

    let a = PTerm::from_term(&cert.a);
    let c0 = PTerm::from_term(&cert.c0);
    let w = cert.w.clone();
    let p = cert.p.clone();
    let z = || PTerm::Meta(0);
    let q = || PTerm::Meta(1);

    // OPEN(Z):      A Z    →ₕ⁺ Z (Z P[Z]) W[Z]
    let open = check_reduces(
        &papp(a.clone(), z()),
        &papp(papp(z(), papp(z(), p.clone())), w.clone()),
        lemma_steps,
        max_nodes,
    )
    .map_err(PdrFail::Open)?;
    // UNWRAP(Z,Q):  W[Z] Q →ₕ⁺ Q Z
    let unwrap = check_reduces(
        &papp(w.clone(), q()),
        &papp(q(), z()),
        lemma_steps,
        max_nodes,
    )
    .map_err(PdrFail::Unwrap)?;
    // DROP(Z,Q):    P[Z] Q →ₕ⁺ Z
    let drop = check_reduces(&papp(p.clone(), q()), &z(), lemma_steps, max_nodes)
        .map_err(PdrFail::Drop)?;
    // SEED(Q):      C0 Q   →ₕ⁺ A
    let seed =
        check_reduces(&papp(c0.clone(), q()), &a, lemma_steps, max_nodes).map_err(PdrFail::Seed)?;

    // INIT: identical machinery to v1.2 — same tower, same lifting.
    let landing = init_landing(t, &a, &w, &c0, init_steps, max_nodes).ok_or(PdrFail::Init)?;
    Ok(PdrReport {
        obligation_steps: [open, unwrap, drop, seed],
        init_steps: landing.steps,
        init_tower: landing.tower,
        init_trail: landing.trail.len() as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blc::wire::parse_all;

    pub(super) const LOOP32: &str = "01000110001100001011010000110110";

    pub(super) fn loop32_cert() -> Ratchet {
        // A = λx. x x (λy. y x); W[Z] = λy. y Z; C0 = λ_. A
        let a = parse_all("0001011010000110110").unwrap();
        let w = plam(papp(pvar(1), PTerm::Meta(0)));
        let c0 = Term::Lam(Rc::new(a.clone()));
        Ratchet { a, w, c0 }
    }

    #[test]
    fn loop32_manual_certificate_verifies() {
        let t = parse_all(LOOP32).unwrap();
        let b = CertBudgets {
            steps: 64,
            nodes: 1 << 20,
            lemma_steps: 64,
        };
        let rep = verify(&t, &loop32_cert(), &b).unwrap();
        // Measured in tools/certificates/loop32_trace.py: OPEN is one step,
        // DESC two, BASE one, and the first milestone is one step in.
        assert_eq!(rep.open_steps, 1);
        assert_eq!(rep.desc_steps, 2);
        assert_eq!(rep.base_steps, 1);
        assert_eq!(rep.init_steps, 1);
        assert_eq!(rep.init_tower, 0);
    }

    #[test]
    fn halting_lookalike_fails_verify() {
        // D (λx. x I) halts (the escalation engine has the twin test); a forged loop32
        // certificate against it must die in INIT, not certify.
        let t = parse_all("01000110100001100010").unwrap();
        assert!(t.is_closed());
        let b = CertBudgets {
            steps: 4096,
            nodes: 1 << 20,
            lemma_steps: 64,
        };
        assert!(matches!(
            verify(&t, &loop32_cert(), &b),
            Err(CertFail::Init)
        ));
    }

    #[test]
    fn intermediate_abstraction_is_rejected() {
        // (λ.1)(λ. (λ.1) 1) →ₕ λ. (λ.1) 1 →ₕ λ.1 — the one intermediate
        // is an abstraction, so the chain must NOT check even though the
        // end state is reachable.
        let i = plam(pvar(1));
        let inner = plam(papp(plam(pvar(1)), pvar(1)));
        let l = papp(i.clone(), inner);
        let r = plam(pvar(1));
        assert!(matches!(
            check_reduces(&l, &r, 16, 1 << 20),
            Err(CheckFail::BadIntermediate(_))
        ));
    }

    #[test]
    fn abstraction_start_state_is_rejected() {
        // The lifting lemma constrains every proper SOURCE state,
        // including the start. λ.(λ.1)1 →ₕ λ.1 is a real
        // head reduction, but it must not check — lifted under an
        // argument the composite's head step would consume the outer
        // abstraction instead.
        let l = plam(papp(plam(pvar(1)), pvar(1)));
        let r = plam(pvar(1));
        assert_eq!(
            check_reduces(&l, &r, 16, 1 << 20),
            Err(CheckFail::BadIntermediate(0))
        );
    }

    #[test]
    fn meta_head_aborts() {
        // Z Z has the metavariable at the spine head: symbolic reduction
        // must refuse to proceed rather than guess.
        let l = papp(PTerm::Meta(0), PTerm::Meta(0));
        let r = papp(PTerm::Meta(0), PTerm::Meta(0));
        assert!(matches!(
            check_reduces(&l, &r, 16, 1 << 20),
            Err(CheckFail::MetaHead(1))
        ));
    }

    #[test]
    fn contraction_bomb_is_refused_before_allocation() {
        // (λx. x x x x) BIG would quadruple BIG in ONE step; the guard
        // must refuse before building it (between-steps caps alone are
        // a memory bomb — measured at 38 GB on the first sweep).
        let quad = plam(papp(papp(papp(pvar(1), pvar(1)), pvar(1)), pvar(1)));
        // BIG: a chain of ~4000 nodes
        let mut big = pvar(1);
        for _ in 0..2000 {
            big = plam(big);
        }
        let l = papp(quad, big);
        assert_eq!(head_step(&l, 4000), Step::TooBig);
    }

    #[test]
    fn tower_matching_is_exact() {
        let cert = loop32_cert();
        let c0 = PTerm::from_term(&cert.c0);
        let t0 = c0.clone();
        let t1 = plug(&cert.w, &t0);
        let t2 = plug(&cert.w, &t1);
        assert_eq!(tower_index(&cert.w, &c0, &t0), Some(0));
        assert_eq!(tower_index(&cert.w, &c0, &t2), Some(2));
        // off-by-one wrapper (λy. y (y Z)) must not match the tower
        let bad = plam(papp(pvar(1), papp(pvar(1), PTerm::Meta(0))));
        assert_eq!(tower_index(&bad, &c0, &t2), None);
    }

    #[test]
    fn pterm_display_parse_round_trips() {
        // Every shape Display can emit: bare metas by all three spellings,
        // multi-digit indices (juxtaposition must not glue `1 2` into 12),
        // an abstraction in function position (parenthesized), an
        // application in argument position, nested wrappers.
        let cases = vec![
            PTerm::Meta(0),
            PTerm::Meta(1),
            PTerm::Meta(7),
            pvar(12),
            plam(papp(pvar(1), PTerm::Meta(0))),
            papp(pvar(1), pvar(2)),
            papp(plam(pvar(1)), PTerm::Meta(0)),
            papp(pvar(1), papp(pvar(2), pvar(3))),
            papp(papp(pvar(1), PTerm::Meta(1)), plam(papp(pvar(11), pvar(2)))),
            plam(plam(papp(
                papp(pvar(2), PTerm::Meta(0)),
                papp(pvar(1), pvar(1)),
            ))),
            loop32_cert().w,
        ];
        for p in cases {
            let s = p.to_string();
            assert_eq!(s.parse::<PTerm>(), Ok(p.clone()), "round trip of `{s}`");
        }
        // …and the errors are errors, not panics.
        assert!("".parse::<PTerm>().is_err());
        assert!("(\\1".parse::<PTerm>().is_err());
        assert!("1)".parse::<PTerm>().is_err());
        assert!("1 X".parse::<PTerm>().is_err());
    }

    #[test]
    fn symbolic_subst_treats_meta_as_closed() {
        // (λ.λ. 2 1) Z →ₕ λ. Z 1 — Z must not be shifted or renumbered
        // when it goes under the remaining binder.
        let l = papp(plam(plam(papp(pvar(2), pvar(1)))), PTerm::Meta(0));
        match head_step(&l, 1 << 20) {
            Step::Did(t, _) => assert_eq!(t, plam(papp(PTerm::Meta(0), pvar(1)))),
            other => panic!("expected step, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod subst_differential {
    use super::*;

    /// The rebuild-every-node shift the sharing one replaced.
    fn shift_rebuild(t: &PTerm, d: u32, cutoff: u32) -> PTerm {
        match t {
            PTerm::Var(n) if *n > cutoff => PTerm::Var(n + d),
            PTerm::Var(_) | PTerm::Meta(_) => t.clone(),
            PTerm::Lam(b) => plam(shift_rebuild(b, d, cutoff + 1)),
            PTerm::App(f, a) => papp(shift_rebuild(f, d, cutoff), shift_rebuild(a, d, cutoff)),
        }
    }

    /// The per-binder-shift substitution the sharing one replaced.
    fn old_subst(t: &PTerm, j: u32, s: &PTerm, s_closed: bool) -> PTerm {
        match t {
            PTerm::Var(n) => {
                if *n == j {
                    s.clone()
                } else if *n > j {
                    PTerm::Var(n - 1)
                } else {
                    t.clone()
                }
            }
            PTerm::Meta(i) => PTerm::Meta(*i),
            PTerm::Lam(b) if s_closed => plam(old_subst(b, j + 1, s, true)),
            PTerm::Lam(b) => plam(old_subst(b, j + 1, &shift_rebuild(s, 1, 0), false)),
            PTerm::App(f, a) => papp(old_subst(f, j, s, s_closed), old_subst(a, j, s, s_closed)),
        }
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn term(&mut self, depth: u32, fuel: u32) -> PTerm {
            let r = self.next() % 10;
            if fuel == 0 || r < 3 {
                if r == 0 {
                    return PTerm::Meta((self.next() % 2) as u32);
                }
                return PTerm::Var(1 + (self.next() % (depth as u64 + 3)) as u32);
            }
            if r < 6 {
                plam(self.term(depth + 1, fuel - 1))
            } else {
                papp(self.term(depth, fuel / 2), self.term(depth, fuel / 2))
            }
        }
    }

    /// 200,000 random (body, argument) pairs with metas, open arguments,
    /// and free variables above the binder.
    #[test]
    fn sharing_subst_equals_per_binder_shift_subst() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut n = 0u32;
        for _ in 0..200_000 {
            let body = rng.term(0, 24);
            let arg = rng.term(0, 12);
            let j = 1;
            let closed = arg.max_free(0) == 0;
            let want = old_subst(&body, j, &arg, closed);
            let got = subst_dec_c(&body, j, &arg, closed);
            assert_eq!(want, got, "body={body} arg={arg}");
            // exercise both closedness flags on closed args as well
            if closed {
                assert_eq!(
                    old_subst(&body, j, &arg, false),
                    subst_dec_c(&body, j, &arg, false)
                );
            }
            n += 1;
        }
        assert!(n > 0);
    }
}
