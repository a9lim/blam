//! Exact enumeration of let structures.
//!
//! Inline every let of a program (keeping its knots) to get its *core*: the
//! 168-bit self-interpreter's is 179 bits, with `x x` at both recursive call
//! sites.
//! A *cut* moves the subterm(s) at one or more core positions into a let
//! bound just above an ancestor node `N`:
//!
//! ```text
//! N  ~>  (\v. N[S := v p1 .. pm]) (\p1 .. pm. S)
//! ```
//!
//! Several identical binder-free positions may share one cut (that is how
//! `intL = x x` arises). Any name that `S` needs but that is not in scope at
//! `N` becomes a parameter, so a cut is λ-lifting and let-floating at once.
//! The 168 is the core plus two cuts: the `x x` share bound around `\cont`,
//! and Palmer's `next` float bound around `\list`.
//!
//! A configuration is any set of cuts. Cuts may nest: a cut's subterm can
//! contain another cut's uses or its let, and lets can sit inside moved
//! subterms. Rendering resolves every reference by climbing the rendered
//! tree. A reference that does not find its binder becomes a parameter of
//! the outermost moved subterm it climbed out of, and the cut's use sites then
//! need that name in turn. Parameters are ordered optimally: η-peelable
//! trailing parameters go innermost and are dropped, and the rest go
//! innermost-most-used. Lets sharing a node are tried in every order. So a
//! rendered size is the exact optimum for that configuration.
//!
//! What the enumeration covers: every configuration of at most `k` cuts over
//! all candidate cuts of the core. No size ceiling applies along the way,
//! which is the gap in the βη component search: a structure that only pays
//! once several individually-costly lets are all in place is found here
//! regardless of the intermediate sizes. Every rendering inlines back to the
//! core exactly (tested), so each one is β-convertible to the input: the
//! trailing parameters a definition drops are still applied at its uses.
//!
//! `--no-inline` takes the input itself as the core, for programs whose let
//! structure is too large to inline: cuts then add lets on top of the ones
//! the program already has.

use super::term::T;
use crate::args::{self, Args, R};
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Instant;

const USAGE: &str = "\
blam golf letopt — exact enumeration of let structures over a core

usage: blam golf letopt --bits TERM [--max-cuts K] [--report-le S]
                        [--no-inline] [--threads N]

  --bits BITS     the program's wire bits
  --max-cuts K    enumerate every configuration of 1..=K cuts (default 3)
  --report-le S   print every configuration rendering at <= S bits
                  (default: the input size)
  --threads N     worker threads (default: all)
  --no-inline     take the input itself as the core
  --around M      instead: fix the cuts that reproduce the input exactly and
                  enumerate every superset with 1..=M more cuts

Inlines every let except the knots to get the core, generates every
candidate cut, and renders each configuration at its exact optimum
(parameter order, η, and let order included).";

const NONE: u32 = u32::MAX;
/// How the lets that share a node nest: (node, slot), outermost first.
type LetOrder = Vec<(u32, u8)>;
/// Names at or above this are let variables: slot = name - LETBASE.
const LETBASE: u32 = 1 << 30;
const MAXK: usize = 8;
/// Groups of identical subterms larger than this share only as a whole,
/// minus one copy, or in pairs; smaller ones in every combination.
const MAXG: usize = 6;

#[derive(Clone, Copy, Debug)]
enum CN {
    Var(u32),
    Lam(u32, u32),
    App(u32, u32),
}

pub struct Core {
    node: Vec<CN>,
    parent: Vec<u32>,
    tin: Vec<u32>,
    tout: Vec<u32>,
    root: u32,
    /// Knot heads: `\x. x x` applied to a λ. They are never cut on their
    /// own, but may share a let with an identical closed subterm (the way
    /// Tromp's universal machine shares `dbl`).
    heads: Vec<u32>,
    /// Number of core binders (variable names are `0..next_name`).
    next_name: u32,
    /// Core node id of `CN::Lam(x, _)` for each core binder `x`.
    binder: Vec<u32>,
    /// Precomputed bit size of each subtree `n` excluding the outer-depth part
    /// of its free variable occurrences (`cur_depth - 1 - depth_of[x]`).
    base_size: Vec<u32>,
    /// Flat `(var_name, count)` free-variable lists per core node `n`.
    fv_data: Vec<(u32, u16)>,
    fv_off: Vec<u32>,
    fv_len: Vec<u16>,
}

impl Core {
    pub fn from_term(t: &T) -> Core {
        let mut c = Core {
            node: Vec::new(),
            parent: Vec::new(),
            tin: Vec::new(),
            tout: Vec::new(),
            root: 0,
            heads: Vec::new(),
            next_name: 0,
            binder: Vec::new(),
            base_size: Vec::new(),
            fv_data: Vec::new(),
            fv_off: Vec::new(),
            fv_len: Vec::new(),
        };
        let mut names: Vec<u32> = Vec::new();
        let mut next_name = 0u32;
        c.root = c.push_term(t, &mut names, &mut next_name);
        assert!(next_name < LETBASE, "core has too many binders");
        c.next_name = next_name;
        c.binder = vec![NONE; next_name as usize];
        for i in 0..c.node.len() {
            if let CN::Lam(v, _) = c.node[i] {
                c.binder[v as usize] = i as u32;
            }
            if let CN::App(f, x) = c.node[i] {
                if let (CN::Lam(v, b), CN::Lam(..)) = (c.node[f as usize], c.node[x as usize]) {
                    if let CN::App(p, q) = c.node[b as usize] {
                        if matches!((c.node[p as usize], c.node[q as usize]), (CN::Var(a), CN::Var(bb)) if a == v && bb == v)
                        {
                            c.heads.push(f);
                        }
                    }
                }
            }
        }
        c.parent = vec![NONE; c.node.len()];
        for i in 0..c.node.len() {
            match c.node[i] {
                CN::Lam(_, b) => c.parent[b as usize] = i as u32,
                CN::App(f, x) => {
                    c.parent[f as usize] = i as u32;
                    c.parent[x as usize] = i as u32;
                }
                CN::Var(_) => {}
            }
        }
        c.tin = vec![0; c.node.len()];
        c.tout = vec![0; c.node.len()];
        let mut clock = 0;
        c.euler(c.root, &mut clock);

        // Precompute `base_size` and `free_vars` bottom-up (`push_term` is post-order).
        let n_nodes = c.node.len();
        c.base_size = vec![0; n_nodes];
        c.fv_off = vec![0; n_nodes];
        c.fv_len = vec![0; n_nodes];
        let mut tmp: Vec<(u32, u16)> = Vec::new();
        for i in 0..n_nodes {
            tmp.clear();
            let base = match c.node[i] {
                CN::Var(x) => {
                    tmp.push((x, 1));
                    2
                }
                CN::Lam(x, b) => {
                    let bu = b as usize;
                    let mut sz = 2 + c.base_size[bu];
                    let off = c.fv_off[bu] as usize;
                    let len = c.fv_len[bu] as usize;
                    for &(y, cnt) in &c.fv_data[off..off + len] {
                        if y != x {
                            sz += u32::from(cnt);
                            tmp.push((y, cnt));
                        }
                    }
                    sz
                }
                CN::App(f, x) => {
                    let (fu, xu) = (f as usize, x as usize);
                    let sz = 2 + c.base_size[fu] + c.base_size[xu];
                    let foff = c.fv_off[fu] as usize;
                    let flen = c.fv_len[fu] as usize;
                    tmp.extend_from_slice(&c.fv_data[foff..foff + flen]);
                    let xoff = c.fv_off[xu] as usize;
                    let xlen = c.fv_len[xu] as usize;
                    for &(y, cnt) in &c.fv_data[xoff..xoff + xlen] {
                        if let Some(e) = tmp.iter_mut().find(|e| e.0 == y) {
                            e.1 += cnt;
                        } else {
                            tmp.push((y, cnt));
                        }
                    }
                    sz
                }
            };
            c.base_size[i] = base;
            c.fv_off[i] = c.fv_data.len() as u32;
            c.fv_len[i] = tmp.len() as u16;
            c.fv_data.extend_from_slice(&tmp);
        }
        c
    }

    #[inline]
    fn free_vars(&self, n: usize) -> &[(u32, u16)] {
        let off = self.fv_off[n] as usize;
        &self.fv_data[off..off + self.fv_len[n] as usize]
    }

    fn push_term(&mut self, t: &T, names: &mut Vec<u32>, next: &mut u32) -> u32 {
        let n = match t {
            T::V(i) => CN::Var(names[names.len() - 1 - *i as usize]),
            T::L(b) => {
                let x = *next;
                *next += 1;
                names.push(x);
                let bi = self.push_term(b, names, next);
                names.pop();
                CN::Lam(x, bi)
            }
            T::A(f, x) => {
                let fi = self.push_term(f, names, next);
                let xi = self.push_term(x, names, next);
                CN::App(fi, xi)
            }
        };
        self.node.push(n);
        (self.node.len() - 1) as u32
    }

    fn euler(&mut self, n: u32, clock: &mut u32) {
        self.tin[n as usize] = *clock;
        *clock += 1;
        match self.node[n as usize] {
            CN::Lam(_, b) => self.euler(b, clock),
            CN::App(f, x) => {
                self.euler(f, clock);
                self.euler(x, clock);
            }
            CN::Var(_) => {}
        }
        self.tout[n as usize] = *clock;
    }

    /// `x` lies in the subtree of `n` (inclusive).
    fn within(&self, x: u32, n: u32) -> bool {
        self.tin[n as usize] <= self.tin[x as usize]
            && self.tout[x as usize] <= self.tout[n as usize]
    }

    /// Structural key: binders inside the subterm by relative index, free
    /// names by name. Equal keys mean the subterms are the same term.
    fn key(&self, n: u32, local: &mut Vec<u32>, s: &mut String) {
        match self.node[n as usize] {
            CN::Var(x) => match local.iter().rposition(|&y| y == x) {
                Some(i) => s.push_str(&format!("b{} ", local.len() - 1 - i)),
                None => s.push_str(&format!("v{x} ")),
            },
            CN::Lam(x, b) => {
                s.push_str("L ");
                local.push(x);
                self.key(b, local, s);
                local.pop();
            }
            CN::App(f, x) => {
                s.push_str("A ");
                self.key(f, local, s);
                self.key(x, local, s);
            }
        }
    }

    fn ancestors(&self, n: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut p = self.parent[n as usize];
        while p != NONE {
            out.push(p);
            p = self.parent[p as usize];
        }
        out
    }

    fn movable(&self, n: u32) -> bool {
        n != self.root
            && !self.heads.iter().any(|&h| self.within(n, h))
            && !matches!(self.node[n as usize], CN::Var(_))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cut {
    pub uses: Vec<u32>,
    pub at: u32,
}

/// Every single-position cut (each movable node to each strict ancestor)
/// and every shared cut of identical subterms (knot heads included).
pub fn candidates(core: &Core) -> Vec<Cut> {
    let mut out = Vec::new();
    for p in 0..core.node.len() as u32 {
        if !core.movable(p) {
            continue;
        }
        for n in core.ancestors(p) {
            out.push(Cut {
                uses: vec![p],
                at: n,
            });
        }
    }
    let mut groups: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for p in 0..core.node.len() as u32 {
        if core.movable(p) || core.heads.contains(&p) {
            let mut k = String::new();
            core.key(p, &mut Vec::new(), &mut k);
            groups.entry(k).or_default().push(p);
        }
    }
    for g in groups.values().filter(|g| g.len() >= 2) {
        let mut subsets: Vec<Vec<u32>> = Vec::new();
        if g.len() <= MAXG {
            for mask in 1u32..(1 << g.len()) {
                if mask.count_ones() >= 2 {
                    subsets.push(
                        (0..g.len())
                            .filter(|i| mask >> i & 1 == 1)
                            .map(|i| g[i])
                            .collect(),
                    );
                }
            }
        } else {
            subsets.push(g.clone());
            for i in 0..g.len() {
                subsets.push(
                    g.iter()
                        .enumerate()
                        .filter(|&(j, _)| j != i)
                        .map(|(_, &u)| u)
                        .collect(),
                );
                for j in i + 1..g.len() {
                    subsets.push(vec![g[i], g[j]]);
                }
            }
        }
        for uses in subsets {
            if uses
                .iter()
                .any(|&u| uses.iter().any(|&w| u != w && core.within(u, w)))
            {
                continue;
            }
            for n in core.ancestors(uses[0]) {
                if uses.iter().all(|&u| u != n && core.within(u, n)) {
                    out.push(Cut {
                        uses: uses.clone(),
                        at: n,
                    });
                }
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug)]
enum RN {
    Var(u32),
    Lam(u32, u32),
    App(u32, u32),
    Use(u8),
    Let(u8, u32),
    /// Cut-free core subtree collapsed into a single leaf for fast layout & measurement.
    Opaque(u32),
}

/// Per-thread scratch for rendering one configuration.
pub struct Renderer<'c> {
    core: &'c Core,
    cuts: &'c [Cut],
    sel: [usize; MAXK],
    sel_len: usize,
    /// (at-node, slot); slots at one node nest in this order, outermost first.
    lets: [(u32, u8); MAXK],
    lets_len: usize,
    /// O(1) lookup tables indexed by core node id, cleared after each `build`.
    use_slot: Vec<u8>,
    let_count: Vec<u8>,
    /// Generation-tagged mark of core nodes that contain an active `use` or `at`.
    touched: Vec<u32>,
    touched_gen: u32,
    built: u32,
    rn: Vec<RN>,
    rpar: Vec<(u32, bool)>,
    uses_of: [Vec<u32>; MAXK],
    /// Each slot's parameters with their reference counts, in first-need
    /// order (a handful per slot, so a list beats a map).
    params: [Vec<(u32, u16)>; MAXK],
    peeled: Vec<u32>,
    order: [Vec<u32>; MAXK],
    body: [u32; MAXK],
    arg: [u32; MAXK],
    bound: [usize; MAXK],
    work: Vec<(u32, u32, u16)>,
    /// O(1) name -> binder stack depth table used by `measure()`.
    depth_of: Vec<u32>,
    /// Binder stack used by `emit()`.
    stack: Vec<u32>,
}

#[derive(Debug)]
pub struct Invalid;

impl<'c> Renderer<'c> {
    pub fn new(core: &'c Core, cuts: &'c [Cut]) -> Self {
        let n_nodes = core.node.len();
        Renderer {
            core,
            cuts,
            sel: [0; MAXK],
            sel_len: 0,
            lets: [(0, 0); MAXK],
            lets_len: 0,
            use_slot: vec![u8::MAX; n_nodes],
            let_count: vec![0; n_nodes],
            touched: vec![0; n_nodes],
            touched_gen: 0,
            built: 0,
            rn: Vec::with_capacity(n_nodes + 2 * MAXK),
            rpar: Vec::with_capacity(n_nodes + 2 * MAXK),
            uses_of: std::array::from_fn(|_| Vec::new()),
            params: std::array::from_fn(|_| Vec::new()),
            peeled: Vec::new(),
            order: std::array::from_fn(|_| Vec::new()),
            body: [NONE; MAXK],
            arg: [NONE; MAXK],
            bound: [0; MAXK],
            work: Vec::with_capacity(n_nodes),
            depth_of: vec![0; core.next_name as usize + MAXK],
            stack: Vec::with_capacity(64),
        }
    }

    #[inline]
    fn cut(&self, s: u8) -> &'c Cut {
        &self.cuts[self.sel[s as usize]]
    }

    /// Structural validity that does not depend on rendering.
    fn precheck(&self) -> bool {
        let core = self.core;
        let k = self.sel_len;
        for s in 0..k {
            let c = self.cut(s as u8);
            for t in 0..k {
                let d = self.cut(t as u8);
                for (i, &u) in c.uses.iter().enumerate() {
                    for (j, &w) in d.uses.iter().enumerate() {
                        if (s, i) != (t, j) && u == w {
                            return false;
                        }
                        // Anything strictly inside a non-first copy of a
                        // shared cut is discarded with that copy.
                        if i > 0 && s != t && core.within(w, u) {
                            return false;
                        }
                    }
                    if i > 0 && core.within(d.at, u) {
                        return false;
                    }
                }
            }
        }
        true
    }

    #[inline]
    fn push(&mut self, r: RN) -> u32 {
        let id = self.rn.len() as u32;
        self.rn.push(r);
        self.rpar.push((NONE, false));
        id
    }

    fn build(&mut self, n: u32, arg_root: bool, in_arg_eta: bool, cur_arg_core: u32) -> u32 {
        let nu = n as usize;
        if !arg_root {
            let s = self.use_slot[nu];
            if s != u8::MAX {
                let id = self.push(RN::Use(s));
                self.uses_of[s as usize].push(id);
                self.work.push((LETBASE + s as u32, id, 1));
                return id;
            }
        }
        let is_touched = self.touched[nu] == self.touched_gen;
        let cn = self.core.node[nu];
        // Collapse any untouched non-Var subtree unless it lies on the trailing
        // `App(_, Var)` η-spine of a let argument.
        if !is_touched
            && !matches!(cn, CN::Var(_))
            && !(in_arg_eta
                && matches!(cn, CN::App(_, x) if matches!(self.core.node[x as usize], CN::Var(_))))
        {
            let id = self.push(RN::Opaque(n));
            if cur_arg_core != NONE {
                for &(x, cnt) in self.core.free_vars(nu) {
                    if !self.core.within(self.core.binder[x as usize], cur_arg_core) {
                        self.work.push((x, id, cnt));
                    }
                }
            }
            return id;
        }
        let mut r = match cn {
            CN::Var(x) => {
                let id = self.push(RN::Var(x));
                if cur_arg_core != NONE
                    && !self.core.within(self.core.binder[x as usize], cur_arg_core)
                {
                    self.work.push((x, id, 1));
                }
                id
            }
            CN::Lam(x, b) => {
                let rb = self.build(b, false, false, cur_arg_core);
                let id = self.push(RN::Lam(x, rb));
                self.rpar[rb as usize] = (id, false);
                id
            }
            CN::App(f, x) => {
                let keep_eta = in_arg_eta && matches!(self.core.node[x as usize], CN::Var(_));
                let rf = self.build(f, false, keep_eta, cur_arg_core);
                let rx = self.build(x, false, false, cur_arg_core);
                let id = self.push(RN::App(rf, rx));
                self.rpar[rf as usize] = (id, false);
                self.rpar[rx as usize] = (id, false);
                id
            }
        };
        if self.let_count[nu] != 0 {
            let mut here = [0u8; MAXK];
            let mut nh = 0usize;
            for &(at, s) in &self.lets[..self.lets_len] {
                if at == n {
                    here[nh] = s;
                    nh += 1;
                }
            }
            for &s in here[..nh].iter().rev() {
                let u0 = self.cut(s).uses[0];
                let arg = self.build(u0, true, true, u0);
                self.built |= 1 << s;
                let id = self.push(RN::Let(s, r));
                self.rpar[r as usize] = (id, false);
                self.rpar[arg as usize] = (id, true);
                self.arg[s as usize] = arg;
                r = id;
            }
        }
        r
    }

    /// Render the selected cuts with the given let order; returns the exact
    /// bit size.
    pub fn size(&mut self, sel: &[usize], let_order: &[(u32, u8)]) -> Result<u32, Invalid> {
        self.size_inner(sel, let_order, false)
    }

    fn size_checked(&mut self, sel: &[usize], let_order: &[(u32, u8)]) -> Result<u32, Invalid> {
        self.size_inner(sel, let_order, true)
    }

    fn size_inner(
        &mut self,
        sel: &[usize],
        let_order: &[(u32, u8)],
        skip_precheck: bool,
    ) -> Result<u32, Invalid> {
        let root = self.layout(sel, let_order, skip_precheck)?;
        Ok(self.measure(root, 0))
    }

    pub fn term(&mut self, sel: &[usize], let_order: &[(u32, u8)]) -> Result<T, Invalid> {
        let root = self.layout(sel, let_order, false)?;
        self.stack.clear();
        Ok(self.emit(root))
    }

    #[inline]
    fn mark_ancestors(&mut self, mut p: u32, gen: u32) {
        while p != NONE && self.touched[p as usize] != gen {
            self.touched[p as usize] = gen;
            p = self.core.parent[p as usize];
        }
    }

    fn layout(
        &mut self,
        sel: &[usize],
        let_order: &[(u32, u8)],
        skip_precheck: bool,
    ) -> Result<u32, Invalid> {
        let k = sel.len();
        assert!(k <= MAXK);
        self.sel[..k].copy_from_slice(sel);
        self.sel_len = k;
        if !skip_precheck && !self.precheck() {
            return Err(Invalid);
        }
        let ll = let_order.len();
        assert!(ll <= MAXK);
        self.lets[..ll].copy_from_slice(let_order);
        self.lets_len = ll;

        self.touched_gen = self.touched_gen.wrapping_add(1);
        if self.touched_gen == 0 {
            self.touched.fill(0);
            self.touched_gen = 1;
        }
        let gen = self.touched_gen;

        // Populate O(1) lookup arrays and ancestor marks for `build`.
        for s in 0..k {
            let c = &self.cuts[sel[s]];
            for &u in &c.uses {
                self.use_slot[u as usize] = s as u8;
                self.mark_ancestors(u, gen);
            }
            self.let_count[c.at as usize] += 1;
            self.mark_ancestors(c.at, gen);
            self.uses_of[s].clear();
            self.params[s].clear();
        }
        self.rn.clear();
        self.rpar.clear();
        self.work.clear();
        self.built = 0;
        let root = self.build(self.core.root, false, false, NONE);
        for s in 0..k {
            let c = &self.cuts[sel[s]];
            for &u in &c.uses {
                self.use_slot[u as usize] = u8::MAX;
            }
            self.let_count[c.at as usize] = 0;
        }

        if self.built.count_ones() as usize != k {
            return Err(Invalid);
        }

        while let Some((x, q, cnt)) = self.work.pop() {
            self.need(x, q, cnt)?;
        }
        // parameter order: η-peel trailing parameters, then least-used outermost
        for s in 0..k {
            self.peeled.clear();
            let mut node = self.arg[s];
            while let RN::App(f, x) = self.rn[node as usize] {
                match self.rn[x as usize] {
                    RN::Var(y) => {
                        if let Some(pos) =
                            self.params[s].iter().position(|&(p, c)| p == y && c == 1)
                        {
                            self.params[s].swap_remove(pos);
                            self.peeled.push(y);
                            node = f;
                        } else {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            self.params[s].sort_unstable_by_key(|&(y, c)| (c, y));
            self.order[s].clear();
            self.order[s].extend(self.params[s].iter().map(|&(y, _)| y));
            self.bound[s] = self.order[s].len();
            self.order[s].extend(self.peeled.iter().rev().copied());
            self.body[s] = node;
        }
        Ok(root)
    }

    /// Resolve `cnt` references to `x` at rendered node `q`.
    fn need(&mut self, x: u32, q: u32, cnt: u16) -> Result<(), Invalid> {
        let mut cur = q;
        let mut outer: Option<u8> = None;
        loop {
            let (p, via_arg) = self.rpar[cur as usize];
            if p == NONE {
                break;
            }
            match self.rn[p as usize] {
                RN::Lam(y, _) if y == x => return Ok(()),
                RN::Let(s, ..) => {
                    if !via_arg && x == LETBASE + s as u32 {
                        return Ok(());
                    }
                    if via_arg {
                        if let Some(e) = self.params[s as usize].iter_mut().find(|e| e.0 == x) {
                            e.1 += cnt;
                            return Ok(());
                        }
                        outer = Some(s);
                    }
                }
                _ => {}
            }
            cur = p;
        }
        let s = outer.ok_or(Invalid)? as usize;
        if let Some(e) = self.params[s].iter_mut().find(|e| e.0 == x) {
            e.1 += cnt;
        } else {
            self.params[s].push((x, cnt));
            for i in 0..self.uses_of[s].len() {
                let u = self.uses_of[s][i];
                self.work.push((x, u, 1));
            }
        }
        Ok(())
    }

    #[inline]
    fn name_slot(&self, x: u32) -> usize {
        if x < LETBASE {
            x as usize
        } else {
            self.core.next_name as usize + (x - LETBASE) as usize
        }
    }

    fn idx(&self, x: u32) -> u32 {
        let pos = self
            .stack
            .iter()
            .rposition(|&y| y == x)
            .expect("resolved name in scope");
        (self.stack.len() - 1 - pos) as u32
    }

    fn measure(&mut self, r: u32, depth: u32) -> u32 {
        match self.rn[r as usize] {
            RN::Var(x) => 2 + (depth - 1 - self.depth_of[self.name_slot(x)]),
            RN::Opaque(n) => {
                let nu = n as usize;
                let mut total = self.core.base_size[nu];
                for &(x, cnt) in self.core.free_vars(nu) {
                    total += u32::from(cnt) * (depth - 1 - self.depth_of[x as usize]);
                }
                total
            }
            RN::Lam(x, b) => {
                let slot = x as usize;
                let prev = self.depth_of[slot];
                self.depth_of[slot] = depth;
                let n = 2 + self.measure(b, depth + 1);
                self.depth_of[slot] = prev;
                n
            }
            RN::App(f, x) => 2 + self.measure(f, depth) + self.measure(x, depth),
            RN::Use(s) => {
                let mut n =
                    2 + (depth - 1 - self.depth_of[self.core.next_name as usize + s as usize]);
                let ord_len = self.order[s as usize].len();
                for i in 0..ord_len {
                    let y = self.order[s as usize][i];
                    n += 4 + (depth - 1 - self.depth_of[self.name_slot(y)]);
                }
                n
            }
            RN::Let(s, b) => {
                let su = s as usize;
                let lslot = self.core.next_name as usize + su;
                let prev_l = self.depth_of[lslot];
                self.depth_of[lslot] = depth;
                let mut n = 4 + self.measure(b, depth + 1);
                self.depth_of[lslot] = prev_l;
                let m = self.bound[su];
                if m == 0 {
                    n += self.measure(self.body[su], depth);
                } else {
                    let mut saved = [(0usize, 0u32); 32];
                    let mut heap_saved: Vec<(usize, u32)> = Vec::new();
                    for i in 0..m {
                        let slot = self.name_slot(self.order[su][i]);
                        let prev = self.depth_of[slot];
                        if i < 32 {
                            saved[i] = (slot, prev);
                        } else {
                            heap_saved.push((slot, prev));
                        }
                        self.depth_of[slot] = depth + i as u32;
                    }
                    n += 2 * m as u32 + self.measure(self.body[su], depth + m as u32);
                    for &(slot, prev) in heap_saved.iter().rev() {
                        self.depth_of[slot] = prev;
                    }
                    for &(slot, prev) in saved[..m.min(32)].iter().rev() {
                        self.depth_of[slot] = prev;
                    }
                }
                n
            }
        }
    }

    fn emit_core(&mut self, n: u32) -> T {
        use super::term::{a, l, v};
        match self.core.node[n as usize] {
            CN::Var(x) => v(self.idx(x)),
            CN::Lam(x, b) => {
                self.stack.push(x);
                let t = l(self.emit_core(b));
                self.stack.pop();
                t
            }
            CN::App(f, x) => {
                let f = self.emit_core(f);
                a(f, self.emit_core(x))
            }
        }
    }

    fn emit(&mut self, r: u32) -> T {
        use super::term::{a, l, v};
        match self.rn[r as usize] {
            RN::Var(x) => v(self.idx(x)),
            RN::Opaque(n) => self.emit_core(n),
            RN::Lam(x, b) => {
                self.stack.push(x);
                let t = l(self.emit(b));
                self.stack.pop();
                t
            }
            RN::App(f, x) => {
                let f = self.emit(f);
                a(f, self.emit(x))
            }
            RN::Use(s) => {
                let mut t = v(self.idx(LETBASE + s as u32));
                for i in 0..self.order[s as usize].len() {
                    t = a(t, v(self.idx(self.order[s as usize][i])));
                }
                t
            }
            RN::Let(s, b) => {
                let su = s as usize;
                self.stack.push(LETBASE + s as u32);
                let body = l(self.emit(b));
                self.stack.pop();
                let m = self.bound[su];
                for i in 0..m {
                    self.stack.push(self.order[su][i]);
                }
                let mut arg = self.emit(self.body[su]);
                for _ in 0..m {
                    self.stack.pop();
                    arg = l(arg);
                }
                a(body, arg)
            }
        }
    }
}

/// Visit every nesting order of the lets that share a node, in exact
/// lexicographic-by-node / swap-permutation order, without heap allocation.
fn for_each_let_order(cuts: &[Cut], sel: &[usize], f: &mut impl FnMut(&[(u32, u8)])) {
    let k = sel.len();
    debug_assert!(k <= MAXK);
    if k == 0 {
        f(&[]);
        return;
    }
    let mut buf = [(0u32, 0u8); MAXK];
    for s in 0..k {
        buf[s] = (cuts[sel[s]].at, s as u8);
    }
    // Stable insertion sort by `at` node so slots sharing a node stay in ascending `s` order.
    for i in 1..k {
        let key = buf[i];
        let mut j = i;
        while j > 0 && buf[j - 1].0 > key.0 {
            buf[j] = buf[j - 1];
            j -= 1;
        }
        buf[j] = key;
    }
    let mut runs = [(0usize, 0usize); MAXK];
    let mut nruns = 0usize;
    let mut i = 0;
    while i < k {
        let mut end = i + 1;
        while end < k && buf[end].0 == buf[i].0 {
            end += 1;
        }
        if end - i > 1 {
            runs[nruns] = (i, end);
            nruns += 1;
        }
        i = end;
    }
    if nruns == 0 {
        f(&buf[..k]);
        return;
    }
    fn perm_runs(
        buf: &mut [(u32, u8)],
        runs: &[(usize, usize)],
        r: usize,
        i: usize,
        f: &mut impl FnMut(&[(u32, u8)]),
    ) {
        if r == runs.len() {
            f(buf);
            return;
        }
        let (_, end) = runs[r];
        if i == end {
            let next_start = if r + 1 < runs.len() { runs[r + 1].0 } else { 0 };
            perm_runs(buf, runs, r + 1, next_start, f);
            return;
        }
        for j in i..end {
            buf.swap(i, j);
            perm_runs(buf, runs, r, i + 1, f);
            buf.swap(i, j);
        }
    }
    perm_runs(&mut buf[..k], &runs[..nruns], 0, runs[0].0, f);
}

#[cfg(test)]
fn let_orders(cuts: &[Cut], sel: &[usize]) -> Vec<Vec<(u32, u8)>> {
    let mut out = Vec::new();
    for_each_let_order(cuts, sel, &mut |order| out.push(order.to_vec()));
    out
}

/// Best size of one configuration over its let orders (stack-allocated order).
fn best_inline(
    r: &mut Renderer,
    cuts: &[Cut],
    sel: &[usize],
    skip_precheck: bool,
) -> Option<(u32, [(u32, u8); MAXK])> {
    let mut best_size = u32::MAX;
    let mut best_order = [(0u32, 0u8); MAXK];
    let k = sel.len();
    for_each_let_order(cuts, sel, &mut |order| {
        let res = if skip_precheck {
            r.size_checked(sel, order)
        } else {
            r.size(sel, order)
        };
        if let Ok(n) = res {
            if n < best_size {
                best_size = n;
                best_order[..k].copy_from_slice(order);
            }
        }
    });
    if best_size < u32::MAX {
        Some((best_size, best_order))
    } else {
        None
    }
}

/// Best size of one configuration over its let orders.
#[cfg(test)]
pub fn best(r: &mut Renderer, cuts: &[Cut], sel: &[usize]) -> Option<(u32, Vec<(u32, u8)>)> {
    best_inline(r, cuts, sel, false).map(|(s, ord)| (s, ord[..sel.len()].to_vec()))
}

/// Precomputed pairwise compatibility of candidate cuts under `Renderer::precheck`.
struct Compat {
    words_per_row: usize,
    bits: Vec<u64>,
    self_ok: Vec<bool>,
}

impl Compat {
    fn new(core: &Core, cuts: &[Cut]) -> Self {
        let n = cuts.len();
        let words_per_row = n.div_ceil(64).max(1);
        let mut bits = vec![0u64; n * words_per_row];
        let mut self_ok = vec![true; n];
        for i in 0..n {
            let c = &cuts[i];
            let mut ok = true;
            'self_chk: for (ui, &u) in c.uses.iter().enumerate() {
                for (uj, &w) in c.uses.iter().enumerate() {
                    if ui != uj && u == w {
                        ok = false;
                        break 'self_chk;
                    }
                }
                if ui > 0 && core.within(c.at, u) {
                    ok = false;
                    break 'self_chk;
                }
            }
            self_ok[i] = ok;
        }
        for i in 0..n {
            let c = &cuts[i];
            for j in i + 1..n {
                let d = &cuts[j];
                if pair_ok(core, c, d) {
                    bits[i * words_per_row + (j >> 6)] |= 1u64 << (j & 63);
                    bits[j * words_per_row + (i >> 6)] |= 1u64 << (i & 63);
                }
            }
        }
        Compat {
            words_per_row,
            bits,
            self_ok,
        }
    }

    #[inline]
    fn ok(&self, i: usize, j: usize) -> bool {
        (self.bits[i * self.words_per_row + (j >> 6)] >> (j & 63)) & 1 != 0
    }
}

fn pair_ok(core: &Core, c: &Cut, d: &Cut) -> bool {
    for (i, &u) in c.uses.iter().enumerate() {
        for &w in &d.uses {
            if u == w || (i > 0 && core.within(w, u)) {
                return false;
            }
        }
        if i > 0 && core.within(d.at, u) {
            return false;
        }
    }
    for (j, &w) in d.uses.iter().enumerate() {
        if j > 0 {
            for &u in &c.uses {
                if core.within(u, w) {
                    return false;
                }
            }
            if core.within(c.at, w) {
                return false;
            }
        }
    }
    true
}

#[inline]
fn binom(n: usize, r: usize) -> u64 {
    if r > n {
        return 0;
    }
    let r = r.min(n - r);
    let mut acc = 1u128;
    for i in 0..r {
        acc = acc * (n - i) as u128 / (i + 1) as u128;
    }
    acc as u64
}

#[derive(Default)]
struct Tally {
    valid: u64,
    invalid: u64,
    hist: BTreeMap<u32, u64>,
    hits: Vec<(u32, Vec<usize>, LetOrder)>,
}

#[derive(Default)]
struct WorkerTally {
    valid: u64,
    invalid: u64,
    hist: Vec<u64>,
    hits: Vec<(u32, Vec<usize>, LetOrder)>,
}

impl WorkerTally {
    #[inline]
    fn record_size(&mut self, s: u32) {
        let su = s as usize;
        if su >= self.hist.len() {
            self.hist.resize(su + 1, 0);
        }
        self.hist[su] += 1;
    }

    fn merge_into(self, g: &mut Tally) {
        g.valid += self.valid;
        g.invalid += self.invalid;
        for (s, c) in self.hist.into_iter().enumerate() {
            if c != 0 {
                *g.hist.entry(s as u32).or_default() += c;
            }
        }
        g.hits.extend(self.hits);
    }
}

fn sweep(core: &Core, cuts: &[Cut], compat: &Compat, k: usize, report_le: u32) -> Tally {
    let n = cuts.len();
    let total = Mutex::new(Tally::default());
    (0..n).into_par_iter().for_each_init(
        || (Renderer::new(core, cuts), Vec::with_capacity(MAXK)),
        |(r, sel), i0| {
            let mut t = WorkerTally::default();
            if !compat.self_ok[i0] {
                t.invalid += binom(n - 1 - i0, k - 1);
            } else {
                sel.clear();
                sel.push(i0);
                rec(r, cuts, compat, sel, k, n, report_le, &mut t);
            }
            let mut g = total.lock().unwrap();
            t.merge_into(&mut g);
        },
    );
    total.into_inner().unwrap()
}

#[allow(clippy::too_many_arguments)]
fn rec(
    r: &mut Renderer,
    cuts: &[Cut],
    compat: &Compat,
    sel: &mut Vec<usize>,
    k: usize,
    n: usize,
    report_le: u32,
    t: &mut WorkerTally,
) {
    if sel.len() == k {
        match best_inline(r, cuts, sel, true) {
            Some((s, order)) => {
                t.valid += 1;
                t.record_size(s);
                if s <= report_le {
                    t.hits.push((s, sel.clone(), order[..k].to_vec()));
                }
            }
            None => t.invalid += 1,
        }
        return;
    }
    let last = *sel.last().unwrap();
    let rem = k - 1 - sel.len();
    for i in last + 1..n {
        if !compat.self_ok[i] || sel.iter().any(|&p| !compat.ok(p, i)) {
            t.invalid += binom(n - 1 - i, rem);
            continue;
        }
        sel.push(i);
        rec(r, cuts, compat, sel, k, n, report_le, t);
        sel.pop();
    }
}

pub fn run(argv: &[String]) -> R<()> {
    if args::wants_help(argv) {
        println!("{USAGE}");
        return Ok(());
    }
    let mut bits: Option<String> = None;
    let mut max_cuts = 3usize;
    let mut report_le: Option<u32> = None;
    let mut threads = 0usize;
    let mut around: Option<usize> = None;
    let mut inline = true;
    let mut p = Args::new("golf letopt", argv);
    while let Some(tok) = p.next() {
        match tok {
            "--bits" => bits = Some(p.value(tok)?.to_string()),
            "--max-cuts" => max_cuts = p.num(tok)?,
            "--report-le" => report_le = Some(p.num(tok)?),
            "--threads" => threads = p.num(tok)?,
            "--around" => around = Some(p.num(tok)?),
            "--no-inline" => {
                p.flag(tok)?;
                inline = false
            }
            _ if tok.starts_with('-') => return Err(p.unknown(tok)),
            _ => p.push(tok),
        }
    }
    p.at_most(0)?;
    let bits = bits.ok_or("blam golf letopt: --bits is required")?;
    // Any TERM notation: wire bits, a program file, or λ-notation.
    let bits = crate::program::term_arg("golf letopt", &bits)?.to_bits();
    if let Some(m) = around {
        return run_around(&bits, m, report_le, threads);
    }
    if max_cuts == 0 || max_cuts > MAXK {
        return Err(format!("blam golf letopt: --max-cuts must be 1..={MAXK}"));
    }
    args::build_pool(threads)?;
    let input = T::parse(&bits).ok_or("blam golf letopt: --bits is not a closed BLC term")?;
    let core_t = if inline {
        core_of(&input)?
    } else {
        input.clone()
    };
    let core = Core::from_term(&core_t);
    let cuts = candidates(&core);
    let compat = Compat::new(&core, &cuts);
    let report_le = report_le.unwrap_or(input.size());
    println!(
        "input {} bits; core {} bits ({} nodes); {} candidate cuts ({} shared)",
        input.size(),
        core_t.size(),
        core.node.len(),
        cuts.len(),
        cuts.iter().filter(|c| c.uses.len() > 1).count()
    );
    let mut overall = core_t.size();
    let mut best_t = core_t.clone();
    if input.size() < overall {
        overall = input.size();
        best_t = input.clone();
    }
    for k in 1..=max_cuts {
        let t0 = Instant::now();
        let t = sweep(&core, &cuts, &compat, k, report_le);
        let min = t.hist.keys().next().copied();
        if let Some(m) = min {
            overall = overall.min(m);
        }
        let low: Vec<String> = t
            .hist
            .iter()
            .take(6)
            .map(|(s, c)| format!("{s}:{c}"))
            .collect();
        println!(
            "k={k}: {} valid, {} invalid, {:.1}s; smallest sizes {}",
            t.valid,
            t.invalid,
            t0.elapsed().as_secs_f64(),
            low.join(" ")
        );
        let mut hits = t.hits;
        hits.sort();
        let mut r = Renderer::new(&core, &cuts);
        for (i, (s, sel, order)) in hits.iter().take(40).enumerate() {
            let term = r.term(sel, order).expect("reported configurations render");
            assert_eq!(term.size(), *s);
            if i == 0 && *s < best_t.size() {
                best_t = term.clone();
            }
            let desc: Vec<String> = sel
                .iter()
                .map(|&c| format!("{:?}->{}", cuts[c].uses, cuts[c].at))
                .collect();
            println!(
                "  {s} [{}]\n      {}\n      {}",
                desc.join(" "),
                term.show(),
                term.bits()
            );
        }
        if hits.len() > 40 {
            println!("  ... {} more at <= {report_le}", hits.len() - 40);
        }
    }
    println!("smallest rendering over 0..={max_cuts} cuts: {overall} bits");
    println!("best {} {}", best_t.size(), best_t.bits());
    Ok(())
}

/// `input` with every let inlined, refused when inlining runs away: a let
/// used many times inside another can multiply the term, and a redex that
/// is a fixpoint without being a knot never stops unfolding.
fn core_of(input: &T) -> R<T> {
    let mut fuel = 5_000_000;
    let core = input
        .inline_bounded(&mut fuel)
        .ok_or("blam golf letopt: inlining the lets does not finish; try --no-inline")?;
    if core.size() > 4 * input.size().max(1000) {
        return Err(format!(
            "blam golf letopt: the core is {} bits against {} in; try --no-inline",
            core.size(),
            input.size()
        ));
    }
    Ok(core)
}

/// The cuts (at most 3) whose rendering is exactly `input`.
fn decompose(core: &Core, cuts: &[Cut], input: &T) -> Option<(Vec<usize>, LetOrder)> {
    let mut r = Renderer::new(core, cuts);
    let want = input.size();
    let n = cuts.len();
    let mut found = None;
    let check = |sel: &[usize], r: &mut Renderer| {
        let mut hit = None;
        for_each_let_order(cuts, sel, &mut |order| {
            if hit.is_some() {
                return;
            }
            if let Ok(s) = r.size(sel, order) {
                if s == want && r.term(sel, order).ok().as_ref() == Some(input) {
                    hit = Some((sel.to_vec(), order.to_vec()));
                }
            }
        });
        hit
    };
    'outer: for i in 0..n {
        if let Some(x) = check(&[i], &mut r) {
            found = Some(x);
            break;
        }
        for j in i + 1..n {
            if let Some(x) = check(&[i, j], &mut r) {
                found = Some(x);
                break 'outer;
            }
        }
    }
    found
}

/// Every superset of the input's own cuts with 1..=m more cuts.
fn run_around(bits: &str, m: usize, report_le: Option<u32>, threads: usize) -> R<()> {
    args::build_pool(threads)?;
    let input = T::parse(bits).ok_or("blam golf letopt: --bits is not a closed BLC term")?;
    let core = Core::from_term(&core_of(&input)?);
    let cuts = candidates(&core);
    let compat = Compat::new(&core, &cuts);
    let report_le = report_le.unwrap_or(input.size());
    let Some((base, _)) = decompose(&core, &cuts, &input) else {
        return Err("blam golf letopt: the input is not one or two cuts of its core".into());
    };
    println!("input {} bits = core + cuts {:?}", input.size(), base);
    if base.len() + m > MAXK {
        return Err(format!("blam golf letopt: at most {} cuts in total", MAXK));
    }
    let rest: Vec<usize> = (0..cuts.len()).filter(|c| !base.contains(c)).collect();
    let rest_compat_base: Vec<bool> = rest
        .iter()
        .map(|&c| compat.self_ok[c] && base.iter().all(|&b| compat.ok(b, c)))
        .collect();
    for extra in 1..=m {
        let t0 = Instant::now();
        let total = Mutex::new(Tally::default());
        (0..rest.len()).into_par_iter().for_each_init(
            || (Renderer::new(&core, &cuts), Vec::with_capacity(MAXK)),
            |(r, sel), i0| {
                let mut t = WorkerTally::default();
                if !rest_compat_base[i0] {
                    t.invalid += binom(rest.len() - 1 - i0, extra - 1);
                } else {
                    sel.clear();
                    sel.extend_from_slice(&base);
                    sel.push(rest[i0]);
                    around_rec(
                        r,
                        &cuts,
                        &compat,
                        &rest,
                        &rest_compat_base,
                        sel,
                        i0,
                        base.len() + extra,
                        report_le,
                        &mut t,
                    );
                }
                let mut g = total.lock().unwrap();
                t.merge_into(&mut g);
            },
        );
        let t = total.into_inner().unwrap();
        let low: Vec<String> = t
            .hist
            .iter()
            .take(6)
            .map(|(s, c)| format!("{s}:{c}"))
            .collect();
        println!(
            "+{extra}: {} valid, {} invalid, {:.1}s; smallest sizes {}",
            t.valid,
            t.invalid,
            t0.elapsed().as_secs_f64(),
            low.join(" ")
        );
        let mut hits = t.hits;
        hits.sort();
        let mut r = Renderer::new(&core, &cuts);
        for (s, sel, order) in hits.iter().take(20) {
            let term = r.term(sel, order).expect("reported configurations render");
            println!(
                "  {s} {:?}\n      {}\n      {}",
                sel,
                term.show(),
                term.bits()
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn around_rec(
    r: &mut Renderer,
    cuts: &[Cut],
    compat: &Compat,
    rest: &[usize],
    rest_compat_base: &[bool],
    sel: &mut Vec<usize>,
    last_idx: usize,
    target_k: usize,
    report_le: u32,
    t: &mut WorkerTally,
) {
    if sel.len() == target_k {
        match best_inline(r, cuts, sel, true) {
            Some((s, order)) => {
                t.valid += 1;
                t.record_size(s);
                if s <= report_le {
                    t.hits.push((s, sel.clone(), order[..target_k].to_vec()));
                }
            }
            None => t.invalid += 1,
        }
        return;
    }
    let rem = target_k - 1 - sel.len();
    for i in last_idx + 1..rest.len() {
        let c = rest[i];
        if !rest_compat_base[i] || sel.iter().any(|&p| !compat.ok(p, c)) {
            t.invalid += binom(rest.len() - 1 - i, rem);
            continue;
        }
        sel.push(c);
        around_rec(
            r,
            cuts,
            compat,
            rest,
            rest_compat_base,
            sel,
            i,
            target_k,
            report_le,
            t,
        );
        sel.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::q::selfint::INT168;

    fn setup() -> (T, Core, Vec<Cut>) {
        let core_t = T::parse(INT168).unwrap().inline_lets();
        let core = Core::from_term(&core_t);
        let cuts = candidates(&core);
        (core_t, core, cuts)
    }

    /// The 168 is the core plus the `x x` share around `\cont` and the
    /// `next` float around `\list`, reproduced bit for bit.
    #[test]
    fn the_168_is_two_cuts_of_its_core() {
        let (core_t, core, cuts) = setup();
        let mut r = Renderer::new(&core, &cuts);
        assert_eq!(r.term(&[], &[]).unwrap(), core_t);
        let mut found = false;
        for i in 0..cuts.len() {
            for j in i + 1..cuts.len() {
                if let Some((s, order)) = best(&mut r, &cuts, &[i, j]) {
                    if s == 168 {
                        let t = r.term(&[i, j], &order).unwrap();
                        if t.bits() == INT168 {
                            found = true;
                        }
                    }
                }
            }
        }
        assert!(found, "no two-cut rendering reproduces the 168");
    }

    /// Every rendering inlines back to the core exactly: each configuration
    /// is β-convertible to the input, and the size accounting matches the
    /// emitted term.
    #[test]
    fn renderings_inline_back_to_the_core() {
        let (core_t, core, cuts) = setup();
        let mut r = Renderer::new(&core, &cuts);
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut checked = 0;
        for _ in 0..20000 {
            let k = 1 + (rnd() % 4) as usize;
            let mut sel: Vec<usize> = (0..k)
                .map(|_| (rnd() % cuts.len() as u64) as usize)
                .collect();
            sel.sort();
            sel.dedup();
            for order in let_orders(&cuts, &sel) {
                let Ok(n) = r.size(&sel, &order) else {
                    continue;
                };
                let t = r.term(&sel, &order).unwrap();
                assert_eq!(t.size(), n, "size accounting for {sel:?}");
                let back = t
                    .inline_bounded(&mut 10_000_000)
                    .unwrap_or_else(|| panic!("{sel:?} {order:?} does not inline: {}", t.bits()));
                assert_eq!(back, core_t, "{sel:?} does not inline back to the core");
                checked += 1;
            }
        }
        assert!(checked > 5000, "only {checked} valid samples");
    }
}
