//! Untrusted discovery — nothing here is a proof; only the checkers in
//! the parent module accept a kill.
//!
//! Discovery runs bounded concrete head traces, guesses `(A, W, C0)`
//! triples off recurring milestones, and assembles candidate v2/v3
//! certificates from them. Every policy choice here is heuristic and
//! every output is a *candidate*: garbage in yields no certificate,
//! never a wrong one.

use super::*;
use crate::blc::Term;
use crate::classical::escalation::mix;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::rc::Rc;

/// Fast deterministic hasher for `(ITerm, usize)` milestone keys: `ITerm`
/// writes its pre-mixed 64-bit structural hash, and `usize` folds in arity.
#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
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
    fn write_u64(&mut self, n: u64) {
        self.0 = self.0.rotate_left(7) ^ n;
    }
    #[inline]
    fn write_usize(&mut self, n: usize) {
        self.0 = self.0.rotate_left(7) ^ n as u64;
    }
}

type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<KeyHasher>>;

/// Which certificate class killed a term, with the trusted checker's own
/// report. Only a `verify*` return builds one of these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kill {
    V1(Ratchet, CertReport),
    Htr(HeadTowerRatchet, HtrReport),
    Selector(SelectorRatchet, SelReport),
    Pdr(PassengerDiagonalRatchet, PdrReport),
}

impl Kill {
    /// Class tag, as the sweep and the battery name it.
    pub fn class(&self) -> &'static str {
        match self {
            Kill::V1(..) => "v1",
            Kill::Htr(..) => "htr",
            Kill::Selector(..) => "selector",
            Kill::Pdr(..) => "pdr",
        }
    }
}

/// The four-rung sweep, and the only one: streaming discovery offers each
/// candidate triple to v1 `verify`, then the HeadTowerRatchet driver, then
/// the SelectorRatchet driver, then the PassengerDiagonalRatchet driver,
/// and the first acceptance wins. A rejection
/// retires only that milestone family, so later families still get their
/// shot — stopping at the first candidate would mask valid later ones.
///
/// Untrusted throughout: every returned `Kill` carries a report a trusted
/// checker produced, so a bad candidate can only fail to certify.
pub fn try_kill(t: &Term, b: &CertBudgets) -> Option<Kill> {
    try_kill_or_hnf(t, b).ok()
}

/// Pre-trace `A Z →ₕ⁺` once to its first `MetaHead` to route candidates
/// directly to the matching certificate rung instead of repeating the same
/// 4,096-step `OPEN` trace across v1, N×HTR erasers, Selector, and PDR.
/// Untrusted pre-filter: every accepted kill still passes its trusted verifier.
fn open_route(cand: &Ratchet, b: &CertBudgets) -> Option<OpenRoute> {
    let mut cur = ITerm::app(ITerm::from_term(&cand.a), ITerm::Meta(0));
    let mut steps = 0u32;
    loop {
        match head_step_i(&cur, b.nodes) {
            IStep::Did(next, _) => {
                steps += 1;
                if steps > b.lemma_steps {
                    return None;
                }
                cur = next;
            }
            IStep::MetaHead => {
                if steps == 0 {
                    return None;
                }
                break;
            }
            _ => return None,
        }
    }
    let w = ITerm::from_pterm(&cand.w);
    let z = ITerm::Meta(0);
    // V1: `(Z Z) W[Z]`
    if let ITerm::App(x) = &cur {
        if let ITerm::App(f) = &x.0 {
            if f.0 == z && f.1 == z && x.1 == w {
                return Some(OpenRoute::V1);
            }
        }
        // HTR / Selector: `Z W[Z]`
        if x.0 == z && x.1 == w {
            return Some(OpenRoute::HtrOrSel);
        }
        // PDR: `Z (Z P[Z]) W[Z]`
        if x.1 == w {
            if let ITerm::App(f) = &x.0 {
                if f.0 == z {
                    if let ITerm::App(p) = &f.1 {
                        if p.0 == z {
                            return Some(OpenRoute::Pdr(p.1.to_pterm()));
                        }
                    }
                }
            }
        }
    }
    None
}

enum OpenRoute {
    V1,
    HtrOrSel,
    Pdr(PTerm),
}

/// Like [`try_kill`], but on failure also returns the head normal form if the
/// discovery trace reached one within `b.steps` / `b.nodes` — saving callers
/// that descend into HNF spine arguments from re-running the exact same head
/// trace a second time.
pub fn try_kill_or_hnf(t: &Term, b: &CertBudgets) -> Result<Kill, Option<PTerm>> {
    let mut found: Option<Kill> = None;
    let hnf = discover_stream_inner(t, b.steps, b.nodes, &mut |cand: &Ratchet| {
        match open_route(cand, b) {
            Some(OpenRoute::V1) => {
                if let Ok(rep) = verify(t, cand, b) {
                    found = Some(Kill::V1(cand.clone(), rep));
                    return true;
                }
            }
            Some(OpenRoute::HtrOrSel) => {
                // v2: same discovered triple, HeadTowerRatchet obligations.
                if let Some((htr, rep)) = try_htr(t, cand, b) {
                    found = Some(Kill::Htr(htr, rep));
                    return true;
                }
                // v3: same triple, SelectorRatchet obligations.
                if let Some((sel, rep)) = try_selector(t, cand, b) {
                    found = Some(Kill::Selector(sel, rep));
                    return true;
                }
            }
            Some(OpenRoute::Pdr(p)) => {
                // v4: same triple, PassengerDiagonalRatchet obligations.
                if let Some((pdr, rep)) = try_pdr_with_p(t, cand, p, b) {
                    found = Some(Kill::Pdr(pdr, rep));
                    return true;
                }
            }
            None => {}
        }
        false
    })
    .1;
    match found {
        Some(kill) => Ok(kill),
        None => Err(hnf),
    }
}

/// Collect closed (Meta-free, variable-closed) subterms of `t` with at
/// most `max_nodes` nodes into `out` (discovery aid, unordered).
pub(crate) fn closed_subterms(t: &PTerm, max_nodes: u64, out: &mut Vec<PTerm>) {
    if !t.contains_meta() && t.max_free(0) == 0 && t.nodes() <= max_nodes {
        out.push(t.clone());
    }
    match t {
        PTerm::Lam(b) => closed_subterms(b, max_nodes, out),
        PTerm::App(f, a) => {
            closed_subterms(f, max_nodes, out);
            closed_subterms(a, max_nodes, out);
        }
        _ => {}
    }
}

/// Replace every occurrence of `needle` in `hay` by `Meta` (discovery
/// aid — untrusted; also used by the `blam cert diag` instrument).
#[cfg_attr(not(feature = "lab"), allow(dead_code))]
pub fn generalize(hay: &PTerm, needle: &PTerm) -> PTerm {
    if hay == needle {
        return PTerm::Meta(0);
    }
    match hay {
        PTerm::Var(n) => PTerm::Var(*n),
        PTerm::Meta(i) => PTerm::Meta(*i),
        PTerm::Lam(b) => plam(generalize(b, needle)),
        PTerm::App(f, a) => papp(generalize(f, needle), generalize(a, needle)),
    }
}

/// Untrusted certificate discovery: run a bounded concrete head trace,
/// look for a recurring abstraction head with strictly growing arguments,
/// and extract `(A, W, C0)` by expressing each milestone argument as a
/// context around its predecessor. The caller must `verify`.
///
/// Returns the FIRST consistent candidate. Callers that can reject a
/// candidate (checker says no) should prefer `discover_stream`, which
/// keeps scanning across families instead of stopping at the first.
pub fn discover(t: &Term, max_steps: u32, max_nodes: u64) -> Option<Ratchet> {
    discover_stream(t, max_steps, max_nodes, &mut |_| true)
}

/// Streaming discovery: every consistent candidate triple is offered to
/// `accept`; the scan stops at the first candidate `accept` takes (that
/// triple is returned) or when the trace budget ends. Each milestone
/// family proposes at most once — after a rejection the family is
/// retired (consecutive windows of one family yield near-identical
/// triples whose rejection cause persists; distinct families are the
/// completeness win). Family count is capped: spine ratchets push a
/// fresh arity almost every state (observed arity up to 8,228), and
/// each would otherwise hold a milestone window alive. All policy here is
/// untrusted — the
/// checkers alone decide soundness.
fn generalize_i(hay: &ITerm, needle: &ITerm) -> ITerm {
    if hay == needle {
        return ITerm::Meta(0);
    }
    if hay.nodes() <= needle.nodes() {
        return hay.clone();
    }
    match hay {
        ITerm::Var(n) => ITerm::Var(*n),
        ITerm::Meta(i) => ITerm::Meta(*i),
        ITerm::Lam(x) => ITerm::lam(generalize_i(&x.0, needle)),
        ITerm::App(x) => ITerm::app(generalize_i(&x.0, needle), generalize_i(&x.1, needle)),
    }
}

pub fn discover_stream(
    t: &Term,
    max_steps: u32,
    max_nodes: u64,
    accept: &mut impl FnMut(&Ratchet) -> bool,
) -> Option<Ratchet> {
    discover_stream_inner(t, max_steps, max_nodes, accept).0
}

/// Inline 3-slot milestone window (avoids a heap `Vec<ITerm>` per family).
struct Window {
    len: u8,
    items: [Option<ITerm>; 3],
}

impl Window {
    #[inline]
    fn new() -> Self {
        Self {
            len: 0,
            items: [None, None, None],
        }
    }

    #[inline]
    fn push(&mut self, x: ITerm) {
        if self.len < 3 {
            self.items[self.len as usize] = Some(x);
            self.len += 1;
        } else {
            self.items[0] = self.items[1].take();
            self.items[1] = self.items[2].take();
            self.items[2] = Some(x);
        }
    }
}

/// Core streaming discovery over meta-cached [`ITerm`]. Returns `(Some(cand), None)`
/// if accepted, `(None, Some(hnf))` if the trace reached head normal form
/// without acceptance, or `(None, None)` on budget/node exhaustion.
fn discover_stream_inner(
    t: &Term,
    max_steps: u32,
    max_nodes: u64,
    accept: &mut impl FnMut(&Ratchet) -> bool,
) -> (Option<Ratchet>, Option<PTerm>) {
    let mut state = HeadState::from_iterm(ITerm::from_term(t));
    const MAX_FAMILIES: usize = 4096;
    let mut milestones: FastMap<(ITerm, usize), Option<Window>> = FastMap::default();

    for _ in 0..max_steps {
        if let Some(x) = state.spine.last() {
            let h = &state.head;
            if matches!(h, ITerm::Lam(_)) && h.nodes() <= 4096 {
                let arity = state.spine.len();
                let key = (h.clone(), arity);
                let entry = if milestones.len() < MAX_FAMILIES {
                    Some(milestones.entry(key).or_insert_with(|| Some(Window::new())))
                } else {
                    milestones.get_mut(&key)
                };
                if let Some(entry) = entry {
                    if let Some(win) = entry {
                        win.push(x.clone());
                        if win.len == 3 {
                            let (x1, x2, x3) = (
                                win.items[0].as_ref().unwrap(),
                                win.items[1].as_ref().unwrap(),
                                win.items[2].as_ref().unwrap(),
                            );
                            if x1.nodes() < x2.nodes() && x2.nodes() < x3.nodes() {
                                let w = generalize_i(x2, x1);
                                if w != ITerm::Meta(0)
                                    && w.contains_meta()
                                    && eq_plugged_i(&w, x2, x3)
                                {
                                    if let (Some(a), Some(c0)) = (h.to_term(), x1.to_term()) {
                                        let cand = Ratchet {
                                            a,
                                            w: w.to_pterm(),
                                            c0,
                                        };
                                        if accept(&cand) {
                                            return (Some(cand), None);
                                        }
                                    }
                                    *entry = None;
                                }
                            }
                        }
                    }
                }
            }
        }
        if state.total_nodes() > max_nodes {
            return (None, None);
        }
        match state.step(max_nodes) {
            HeadStep::Did => {}
            HeadStep::Nf => return (None, Some(state.to_pterm())),
            HeadStep::MetaHead | HeadStep::TooBig => return (None, None),
        }
    }
    (None, None)
}

/// Peel a witnessed tower argument down to the true bottom: what discovery
/// hands back is some `Wᵏ[C0ₜᵣᵤₑ]` — v1 may use it as-is (BASE just runs
/// longer), but the v2/v3 assembly theorems need the bottom. Untrusted:
/// the verifiers re-derive the tower from whatever this returns.
pub fn peel_to_bottom(w: &PTerm, c0: &PTerm) -> PTerm {
    let mut bottom = c0.clone();
    while let Some(inner) = match_wrapper(w, &bottom) {
        bottom = inner;
    }
    bottom
}

/// `try_htr`'s eraser candidate pool: the identity first, then small
/// closed subterms of `A` and `W`, deduplicated in discovery order. Pure
/// heuristic — exported so the `blam cert diag` instrument replays the same pool
/// instead of keeping a copy that can drift.
pub fn htr_eraser_candidates(cert: &Ratchet) -> Vec<Term> {
    let mut cands: Vec<Term> = vec![Term::Lam(Rc::new(Term::Var(1)))];
    let mut pool = Vec::new();
    closed_subterms(&PTerm::from_term(&cert.a), 9, &mut pool);
    closed_subterms(&cert.w, 9, &mut pool);
    for p in pool {
        if let Some(ct) = p.to_term() {
            if !cands.contains(&ct) {
                cands.push(ct);
            }
        }
    }
    cands
}

/// Untrusted HeadTowerRatchet driver: reuse a discovered `(A, W, C0)`
/// triple, peel the observed base to the true tower bottom (a witnessed
/// milestone argument is `Wᵏ[C0ₜᵣᵤₑ]` — v1 may use it directly, the
/// assembly theorem needs the bottom), then try small closed candidate
/// erasers, the identity first. Garbage in ⇒ no certificate, never a
/// wrong one: `verify_htr` alone is trusted.
pub fn try_htr(t: &Term, cert: &Ratchet, b: &CertBudgets) -> Option<(HeadTowerRatchet, HtrReport)> {
    let c0 = peel_to_bottom(&cert.w, &PTerm::from_term(&cert.c0)).to_term()?;

    for i in htr_eraser_candidates(cert) {
        let htr = HeadTowerRatchet {
            a: cert.a.clone(),
            w: cert.w.clone(),
            c0: c0.clone(),
            i,
        };
        match verify_htr(t, &htr, b) {
            Ok(rep) => return Some((htr, rep)),
            // BASE, OPEN, and shape failures do not depend on `i`.
            Err(HtrFail::Base(_) | HtrFail::Open(_) | HtrFail::Shape(_)) => break,
            Err(_) => {}
        }
    }
    None
}

/// Untrusted SelectorRatchet driver: reuse a discovered `(A, W, C0)`
/// triple — read `P` off the FAN trace's opaque-head endpoint
/// (`W[Z] Q →ₕ⁺ Q P[Z] Q`), peel the observed base to the tower
/// bottom, and hand everything to the trusted verifier. Garbage in ⇒
/// no certificate, never a wrong one.
pub fn try_selector(
    t: &Term,
    cand: &Ratchet,
    b: &CertBudgets,
) -> Option<(SelectorRatchet, SelReport)> {
    // FAN trace to the first opaque-head state.
    let mut cur = ITerm::app(ITerm::from_pterm(&cand.w), ITerm::Meta(1));
    let mut fuel = b.lemma_steps;
    loop {
        match head_step_i(&cur, b.nodes) {
            IStep::Did(next, _) => {
                cur = next;
                if fuel == 0 {
                    return None;
                }
                fuel -= 1;
            }
            IStep::MetaHead => break,
            _ => return None,
        }
    }
    // Endpoint must be Q P Q; extract P.
    let p = match &cur {
        ITerm::App(x) if x.1 == ITerm::Meta(1) => match &x.0 {
            ITerm::App(y) if y.0 == ITerm::Meta(1) => y.1.to_pterm(),
            _ => return None,
        },
        _ => return None,
    };
    // Peel the discovered base to the tower bottom.
    let c0 = peel_to_bottom(&cand.w, &PTerm::from_term(&cand.c0)).to_term()?;
    let cert = SelectorRatchet {
        a: cand.a.clone(),
        w: cand.w.clone(),
        p,
        c0,
    };
    verify_selector(t, &cert, b).ok().map(|rep| (cert, rep))
}

/// Untrusted PassengerDiagonalRatchet driver: reuse a discovered
/// `(A, W, C0)` triple — read `P` off the OPEN trace's opaque-head
/// endpoint (`A Z →ₕ⁺ Z (Z P[Z]) W[Z]`), peel the observed base to the
/// tower bottom, and hand everything to the trusted verifier. Garbage
/// in ⇒ no certificate, never a wrong one.
pub fn try_pdr(
    t: &Term,
    cand: &Ratchet,
    b: &CertBudgets,
) -> Option<(PassengerDiagonalRatchet, PdrReport)> {
    // OPEN trace to the first opaque-head state.
    let mut cur = ITerm::app(ITerm::from_term(&cand.a), ITerm::Meta(0));
    let mut fuel = b.lemma_steps;
    loop {
        match head_step_i(&cur, b.nodes) {
            IStep::Did(next, _) => {
                cur = next;
                if fuel == 0 {
                    return None;
                }
                fuel -= 1;
            }
            IStep::MetaHead => break,
            _ => return None,
        }
    }
    // Endpoint must be Z (Z P[Z]) W'; extract P (the verifier's OPEN
    // re-check pins W' to the certificate's own W, so no gate here).
    let p = match &cur {
        ITerm::App(x) => match &x.0 {
            ITerm::App(y) if y.0 == ITerm::Meta(0) => match &y.1 {
                ITerm::App(z) if z.0 == ITerm::Meta(0) => z.1.to_pterm(),
                _ => return None,
            },
            _ => return None,
        },
        _ => return None,
    };
    // Peel the discovered base to the tower bottom.
    try_pdr_with_p(t, cand, p, b)
}

fn try_pdr_with_p(
    t: &Term,
    cand: &Ratchet,
    p: PTerm,
    b: &CertBudgets,
) -> Option<(PassengerDiagonalRatchet, PdrReport)> {
    let c0 = peel_to_bottom(&cand.w, &PTerm::from_term(&cand.c0)).to_term()?;
    let cert = PassengerDiagonalRatchet {
        a: cand.a.clone(),
        w: cand.w.clone(),
        p,
        c0,
    };
    verify_pdr(t, &cert, b).ok().map(|rep| (cert, rep))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{loop32_cert, LOOP32};

    /// The unit tests' budgets: tight lemma bound, roomy INIT and nodes.
    const TB: CertBudgets = CertBudgets {
        steps: 4096,
        nodes: 1 << 20,
        lemma_steps: 64,
    };
    use super::*;
    use crate::blc::wire::parse_all;

    /// The 35-bit SelectorRatchet forcing exemplar:
    /// A = C0 = λx. x W[x], W[Z] = λq. q P[Z] q, P[Z] = λa.λb.Z.
    /// v1 rejects it (OPEN endpoint is `Z W[Z]`), HTR rejects it
    /// (SPREAD endpoint is `Q P[Z] Q`, not `Q I Z Q`); the selector
    /// obligations certify it with the measured counts
    /// OPEN 1 / FAN 1 / SELECT 3 / BASE 0 — milestone gaps 4n+1.
    const SEL35: &str = "01000110100001100001011000001111010";

    /// The 35-bit deep-family forcing term: v1 aborts, the HTR
    /// obligations certify it (see `forcing_term_certifies_via_htr`).
    const HTR35: &str = "01000110100001100001010110001011010";

    /// The 36-bit PassengerDiagonalRatchet forcing exemplar
    /// (certificate specification §8.1): OPEN opens to `Z (Z P[Z]) W[Z]`
    /// with W[Z] = λy. y Z and P[Z] = λ_. Z. v1 aborts at the
    /// interleaved spine argument; HTR and selector both reject; the
    /// passenger obligations certify with kO = kU = kD = kS = 1 —
    /// measured core-cycle gaps 2n+4 after the exceptional base cycle.
    const PDR36: &str = "010001101000010110011000110000110110";

    #[test]
    fn try_kill_routes_each_class_to_its_own_rung() {
        // One exemplar per rung, each rejected by the rungs before it, so
        // this pins the ladder ORDER as well as its verdicts.
        let cases = [
            (LOOP32, Some("v1")),
            (HTR35, Some("htr")),
            (SEL35, Some("selector")),
            (PDR36, Some("pdr")),
            // (λx. x x) (λx. x) halts — no rung may fire.
            ("01000110100010", None),
        ];
        for (bits, want) in cases {
            let t = parse_all(bits).unwrap();
            let got = try_kill(&t, &CertBudgets::SWEEP);
            assert_eq!(got.as_ref().map(Kill::class), want, "on {bits}");
        }
    }

    #[test]
    fn selector_exemplar_certifies() {
        let t = parse_all(SEL35).unwrap();
        let mut found = None;
        discover_stream(&t, 1000, 100_000, &mut |cand: &Ratchet| {
            assert!(
                verify(
                    &t,
                    cand,
                    &CertBudgets {
                        steps: 1000,
                        nodes: 100_000,
                        lemma_steps: 1000
                    }
                )
                .is_err(),
                "v1 must reject the selector exemplar"
            );
            let sb = CertBudgets {
                steps: 1000,
                nodes: 100_000,
                lemma_steps: 1000,
            };
            if let Some(pair) = try_selector(&t, cand, &sb) {
                found = Some(pair);
                return true;
            }
            false
        });
        let (cert, rep) = found.expect("selector certificate expected");
        assert_eq!(rep.obligation_steps, [1, 1, 3, 0]);
        assert_eq!(cert.a, cert.c0, "the forcing family has A = C0");
    }

    #[test]
    fn pdr_exemplar_certifies() {
        let t = parse_all(PDR36).unwrap();
        let b = CertBudgets {
            steps: 1000,
            nodes: 100_000,
            lemma_steps: 1000,
        };
        let mut found = None;
        discover_stream(&t, 1000, 100_000, &mut |cand: &Ratchet| {
            assert!(
                verify(&t, cand, &b).is_err(),
                "v1 must reject the passenger exemplar"
            );
            assert!(
                try_htr(&t, cand, &b).is_none(),
                "htr must reject the passenger exemplar"
            );
            assert!(
                try_selector(&t, cand, &b).is_none(),
                "selector must reject the passenger exemplar"
            );
            if let Some(pair) = try_pdr(&t, cand, &b) {
                found = Some(pair);
                return true;
            }
            false
        });
        let (cert, rep) = found.expect("pdr certificate expected");
        assert_eq!(rep.obligation_steps, [1, 1, 1, 1]);
        assert_eq!(rep.init_steps, 3);
        assert_eq!(rep.init_tower, 0);
        assert_eq!(rep.init_trail, 3);
        // P is read off the OPEN trace: the exemplar's passenger is the
        // one-step dropper λ_.Z.
        assert_eq!(cert.p, plam(PTerm::Meta(0)));
    }

    /// PDR soundness spot-check: the certificate data must not verify
    /// against a halter (the battery covers this exhaustively; this is
    /// the in-file canary).
    #[test]
    fn pdr_rejects_halter() {
        // (λx. x x) (λx. x) — halts.
        let t = parse_all("01000110100010").unwrap();
        let mut fired = false;
        discover_stream(&t, 1000, 100_000, &mut |cand: &Ratchet| {
            let b = CertBudgets {
                steps: 1000,
                nodes: 100_000,
                lemma_steps: 1000,
            };
            if try_pdr(&t, cand, &b).is_some() {
                fired = true;
                return true;
            }
            false
        });
        assert!(!fired);
    }

    /// Selector soundness spot-check: the certificate data must not
    /// verify against a HALTING self-application of the same shape
    /// family (the battery covers this exhaustively; this is the
    /// in-file canary).
    #[test]
    fn selector_rejects_halter() {
        // (λx. x x) (λx. x) — halts.
        let t = parse_all("01000110100010").unwrap();
        let mut fired = false;
        discover_stream(&t, 1000, 100_000, &mut |cand: &Ratchet| {
            let sb = CertBudgets {
                steps: 1000,
                nodes: 100_000,
                lemma_steps: 1000,
            };
            if try_selector(&t, cand, &sb).is_some() {
                fired = true;
                return true;
            }
            false
        });
        assert!(!fired);
    }

    #[test]
    fn loop32_discovers_and_verifies_end_to_end() {
        let t = parse_all(LOOP32).unwrap();
        let cert = discover(&t, 4096, 1 << 20).expect("discovery");
        assert_eq!(cert.a, loop32_cert().a);
        verify(&t, &cert, &TB).expect("verify");
    }

    #[test]
    fn under_binder_ratchet_certifies() {
        // λ_. loop32: the milestones live under a leading binder. The
        // classifier found 1,320 frontier terms presenting this way;
        // discovery and INIT must strip binders (and the closed-triple
        // gates keep it sound).
        let t = Term::Lam(Rc::new(parse_all(LOOP32).unwrap()));
        let cert = discover(&t, 4096, 1 << 20).expect("discovery under binder");
        assert_eq!(cert.a, loop32_cert().a);
        verify(&t, &cert, &TB).expect("verify under binder");
    }

    #[test]
    fn trailing_arg_ratchet_certifies() {
        // Frontier near-miss (n=36): milestones are A Wⁿ[C0] y with
        // loop32's exact engine and one fixed trailing spine argument
        // (which happens to be A itself). v1.1 was blind to the shape;
        // v1.2's spine matching certifies it, soundly by lifting.
        let t = parse_all("010001011000110100001011010000110110").unwrap();
        let cert = discover(&t, 4096, 1 << 20).expect("discovery with trailing arg");
        assert_eq!(cert.a, loop32_cert().a);
        let rep = verify(&t, &cert, &TB).expect("verify with trailing arg");
        assert_eq!(rep.init_trail, 1);
    }

    #[test]
    fn two_trailing_args_certify() {
        // Frontier near-miss (n=36): A Wⁿ[C0] y₁ y₂ — two trailing
        // spine arguments after a one-step prelude.
        let t = parse_all("010001100110001100001011010000110110").unwrap();
        let cert = discover(&t, 4096, 1 << 20).expect("discovery with two trailing args");
        assert_eq!(cert.a, loop32_cert().a);
        let rep = verify(&t, &cert, &TB).expect("verify with two trailing args");
        assert_eq!(rep.init_trail, 2);
    }

    #[test]
    fn forcing_term_certifies_via_htr() {
        // The 35-bit deep-family forcing term: wrapper perfectly
        // consistent, but OPEN ends Z W[Z] — the tower takes head
        // position, so v1's opacity must abort. The HeadTowerRatchet
        // certifies it with obligation lengths
        // (BASE 0 because C0 = A; then 1,1,3,3,7) and I = λ.1.
        let t = parse_all(HTR35).unwrap();
        let cert = discover(&t, 4096, 1 << 20).expect("discovery finds the triple");
        assert!(
            verify(&t, &cert, &TB).is_err(),
            "v1 must NOT certify the deep family"
        );
        let (htr, rep) = try_htr(&t, &cert, &TB).expect("htr certifies");
        assert_eq!(htr.i, parse_all("0010").unwrap()); // λ.1
        assert_eq!(htr.c0, htr.a); // C0 = A for this family
        assert_eq!(rep.obligation_steps, [0, 1, 1, 3, 3, 7]);
    }

    #[test]
    fn htr_rejects_wrong_eraser() {
        let t = parse_all(HTR35).unwrap();
        let cert = discover(&t, 4096, 1 << 20).unwrap();
        let bottom = peel_to_bottom(&cert.w, &PTerm::from_term(&cert.c0));
        let htr = HeadTowerRatchet {
            a: cert.a.clone(),
            w: cert.w.clone(),
            c0: bottom.to_term().unwrap(),
            i: cert.a.clone(), // wrong: the head is not an eraser
        };
        assert!(verify_htr(&t, &htr, &TB).is_err());
    }

    #[test]
    fn loop32_does_not_htr_certify() {
        // Complementarity: loop32's OPEN ends (Z Z) W[Z], not Z W[Z].
        // The v1 ratchet certifies it; the HeadTowerRatchet must not.
        let t = parse_all(LOOP32).unwrap();
        let cert = discover(&t, 4096, 1 << 20).unwrap();
        assert!(verify(&t, &cert, &TB).is_ok());
        assert!(try_htr(&t, &cert, &TB).is_none());
    }

    #[test]
    fn halting_lookalike_does_not_htr_certify() {
        // D(λx.xI) halts; neither discovery path may produce a cert.
        let t = parse_all("01000110100001100010").unwrap();
        if let Some(cert) = discover(&t, 4096, 1 << 20) {
            assert!(verify(&t, &cert, &TB).is_err());
            assert!(try_htr(&t, &cert, &TB).is_none());
        }
    }

    #[test]
    fn open_trailing_arg_certifies() {
        // λu. A C0 u — the trailing argument is OPEN in the stripped
        // body (it is the stripped binder's variable). Lifting never
        // substitutes into, shifts, or inspects y⃗, so openness is
        // harmless; this pins the exact claim the closed-trailing and
        // under-binder tests each cover only half of.
        let a = parse_all("0001011010000110110").unwrap();
        let c0 = parse_all("000001011010000110110").unwrap();
        let body = Term::App(
            Rc::new(Term::App(Rc::new(a.clone()), Rc::new(c0))),
            Rc::new(Term::Var(1)),
        );
        let t = Term::Lam(Rc::new(body));
        let cert = discover(&t, 4096, 1 << 20).expect("discovery with open trailing arg");
        assert_eq!(cert.a, a);
        let rep = verify(&t, &cert, &TB).expect("verify with open trailing arg");
        assert_eq!(rep.init_trail, 1);
    }

    #[test]
    fn omega_does_not_ratchet() {
        // (λx.x x)(λx.x x): exact recurrence, no growth — redloop's case,
        // not ours. Discovery must refuse (wrapper degenerates to bare Z).
        let t = parse_all("010001101000011010").unwrap();
        assert_eq!(discover(&t, 4096, 1 << 20), None);
    }
}
