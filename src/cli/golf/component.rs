//! The βη component search, and descent by it.
//!
//! A port of the record's `beta_search.py` (at tag
//! `selfint-record-2026-11-25`), move for move:
//!
//! - **reduce** any β-redex (duplicating if it must), **η−**, **η+**;
//! - **abstract** one occurrence, or all non-nested occurrences, of a subterm
//!   whose free variables point above a node `N`: `N ~> (\v. N[S := v]) S`;
//! - **anti-unify** two subterms under `N` that share a skeleton `G`:
//!   `N ~> (\g. N[S1 := g A1.., S2 := g A2..]) (\x⃗. G)`.
//!
//! It explores the start term's connected component under single moves,
//! keeping every term at or below `|T0| + slack` bits, breadth first. Every
//! move preserves βη-equivalence, so every term found is the same algorithm.
//! The port is checked against the Python reference by reproducing its
//! component exactly: 115,182 terms from the 168 at slack 16.
//!
//! `--no-eta` drops both η directions, so every term found is β-convertible
//! to the start: the same normal form under every argument, which is what a
//! program whose output cannot be computed needs. `--descend` restarts the
//! search from the smallest term found whenever a layer finishes below the
//! current start, until a whole component under the ceiling has nothing
//! smaller.
//!
//! With `--contextual`, four moves that are sound only because some binders
//! are Church booleans (the stream's bits `bit0`/`bit1` and the cell's
//! selector `zx`) join the set. For a boolean `b` they are: `(b X Y) Z <~>
//! b (X Z) (Y Z)`, `\v. b X Y <~> b (\v. X) (\v. Y)`, `F (b X Y) <~> b (F X)
//! (F Y)`, and specialization (inside `X`, `b` is `true`; inside `Y`,
//! `false`). The component then holds terms that are equal to the 168 only on
//! boolean inputs, which is all the interpreter ever sees there. They are not
//! βη-equal to it, so any survivor needs battery.py.

use crate::args::{self, Args, R};
use rayon::prelude::*;
use std::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::rc::Rc;
use std::time::Instant;

#[derive(Default)]
struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(5).bitxor_mul(b as u64);
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = self.0.rotate_left(5).bitxor_mul(i as u64);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = self.0.rotate_left(5).bitxor_mul(i);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

trait FxMul {
    fn bitxor_mul(self, rhs: u64) -> u64;
}

impl FxMul for u64 {
    #[inline]
    fn bitxor_mul(self, rhs: u64) -> u64 {
        (self ^ rhs).wrapping_mul(0x517cc1b727220a95)
    }
}

type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

const USAGE: &str = "\
blam golf component — βη component search under a size ceiling

usage: blam golf component --bits TERM [--slack S] [--threads N]
                           [--no-au] [--no-eta] [--contextual]
                           [--descend] [--max-states N]

  --bits BITS     start term
  --slack S       ceiling = |T0| + S bits (default 16)
  --no-au         drop anti-unification moves
  --no-eta        drop η moves (both directions): β-convertible results
  --contextual    add the boolean commuting/specialization moves (bit0,
                  bit1, zx of the 168); survivors need battery.py
  --descend       restart from the smallest term whenever a layer ends
                  below the current start; the ceiling follows it down.
                  Prints every term on the way (`path BITS`), one move apart
  --max-states N  stop a component (or a descent round) after N states

Breadth-first over the component; reports its size histogram and every
term smaller than or tying the start. With --descend, reports each step
down and the final term.";

// ------------------------------------------------------------------ terms

#[derive(Debug, PartialEq, Eq, Hash)]
enum N {
    V(u32),
    /// The flag marks a boolean binder (`bit0`, `bit1`, `zx` of the 168);
    /// moves preserve it, and every λ a move creates is unflagged.
    L(bool, Rc<N>),
    A(Rc<N>, Rc<N>),
}
type P = Rc<N>;

fn v(i: u32) -> P {
    Rc::new(N::V(i))
}
fn l(b: P) -> P {
    Rc::new(N::L(false, b))
}
fn lt(tag: bool, b: P) -> P {
    Rc::new(N::L(tag, b))
}
fn a(f: P, x: P) -> P {
    Rc::new(N::A(f, x))
}

fn size(t: &N) -> u32 {
    match t {
        N::V(i) => i + 2,
        N::L(_, b) => 2 + size(b),
        N::A(f, x) => 2 + size(f) + size(x),
    }
}

fn shift(t: &P, d: i64, c: u32) -> P {
    match &**t {
        N::V(i) if *i >= c => v((*i as i64 + d) as u32),
        N::V(_) => t.clone(),
        N::L(g, b) => lt(*g, shift(b, d, c + 1)),
        N::A(f, x) => a(shift(f, d, c), shift(x, d, c)),
    }
}

/// Smallest free index as seen from `t`'s own position (u32::MAX if closed).
fn minfree(t: &N, c: u32) -> u32 {
    match t {
        N::V(i) if *i >= c => i - c,
        N::V(_) => u32::MAX,
        N::L(_, b) => minfree(b, c + 1),
        N::A(f, x) => minfree(f, c).min(minfree(x, c)),
    }
}

fn occurs(i: u32, t: &N) -> bool {
    match t {
        N::V(j) => *j == i,
        N::L(_, b) => occurs(i + 1, b),
        N::A(f, x) => occurs(i, f) || occurs(i, x),
    }
}

/// AIT.lhs `subst o x`: replace index `o` by `x` (adjusted), decrement above.
fn subst(o: u32, x: &P, t: &P) -> P {
    match &**t {
        N::V(i) if *i == o => shift(x, o as i64, 0),
        N::V(i) if *i > o => v(i - 1),
        N::V(_) => t.clone(),
        N::L(g, b) => lt(*g, subst(o + 1, x, b)),
        N::A(f, y) => a(subst(o, x, f), subst(o, x, y)),
    }
}

fn encode_shifted(t: &N, shift_down: u32, cutoff: u32, out: &mut Key, lams: &mut u32) {
    match t {
        N::V(i) => {
            let j = if *i >= cutoff { *i - shift_down } else { *i };
            out.push_ones_zero(j + 1);
        }
        N::L(g, b) => {
            if *g {
                assert!(*lams < 64, "boolean flags beyond the 64th λ");
                out.tags |= 1 << *lams;
            }
            *lams += 1;
            out.push_bits(0, 2);
            encode_shifted(b, shift_down, cutoff + 1, out, lams);
        }
        N::A(f, x) => {
            out.push_bits(1, 2);
            encode_shifted(f, shift_down, cutoff, out, lams);
            encode_shifted(x, shift_down, cutoff, out, lams);
        }
    }
}

fn decode(k: &Key) -> P {
    fn go(k: &Key, i: &mut usize, lams: &mut u32) -> P {
        if !k.get(*i) {
            let app = k.get(*i + 1);
            *i += 2;
            if app {
                let f = go(k, i, lams);
                let x = go(k, i, lams);
                a(f, x)
            } else {
                let tag = *lams < 64 && k.tags >> *lams & 1 == 1;
                *lams += 1;
                lt(tag, go(k, i, lams))
            }
        } else {
            let mut n = 0;
            while k.get(*i) {
                n += 1;
                *i += 1;
            }
            *i += 1;
            v(n - 1)
        }
    }
    let mut i = 0;
    go(k, &mut i, &mut 0)
}

/// A term's wire bits, packed MSB-first, plus its boolean-binder flags (bit
/// i = the i-th λ in preorder; only the first 64 λs can carry one): the
/// visited-set key. Inline for terms up to 256 bits (zero heap allocation).
#[derive(Clone, Default, Debug)]
pub struct Key {
    w: [u64; 4],
    /// Boxed to keep `Key` 56 bytes (8-byte niche) on the common `<= 256`-bit path.
    #[allow(clippy::box_collection)]
    extra: Option<Box<Vec<u64>>>,
    len: u32,
    tags: u64,
}

impl PartialEq for Key {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len
            && self.tags == other.tags
            && self.w == other.w
            && self.extra == other.extra
    }
}

impl Eq for Key {}

impl Hash for Key {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u32(self.len);
        state.write_u64(self.tags);
        state.write_u64(self.w[0]);
        state.write_u64(self.w[1]);
        state.write_u64(self.w[2]);
        state.write_u64(self.w[3]);
        if let Some(ref e) = self.extra {
            for &word in e.iter() {
                state.write_u64(word);
            }
        }
    }
}

impl Ord for Key {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        let na = (self.len as usize).div_ceil(64);
        let nb = (other.len as usize).div_ceil(64);
        let common = na.min(nb);
        let inline_common = common.min(4);
        for i in 0..inline_common {
            match self.w[i].cmp(&other.w[i]) {
                Ordering::Equal => {}
                ord => return ord,
            }
        }
        if common > 4 {
            let ea = self.extra.as_ref().unwrap();
            let eb = other.extra.as_ref().unwrap();
            for i in 0..(common - 4) {
                match ea[i].cmp(&eb[i]) {
                    Ordering::Equal => {}
                    ord => return ord,
                }
            }
        }
        na.cmp(&nb)
            .then_with(|| self.len.cmp(&other.len))
            .then_with(|| self.tags.cmp(&other.tags))
    }
}

impl PartialOrd for Key {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Key {
    #[inline]
    fn word_mut(&mut self, wi: usize) -> &mut u64 {
        if wi < 4 {
            &mut self.w[wi]
        } else {
            let idx = wi - 4;
            let extra = self.extra.get_or_insert_with(|| Box::new(Vec::new()));
            if idx >= extra.len() {
                extra.resize(idx + 1, 0);
            }
            &mut extra[idx]
        }
    }

    #[inline]
    fn push(&mut self, b: bool) {
        let i = self.len as usize;
        let wi = i >> 6;
        let slot = self.word_mut(wi);
        if b {
            *slot |= 1u64 << (63 - (i & 63));
        }
        self.len += 1;
    }

    #[inline]
    fn push_bits(&mut self, bits: u64, count: u32) {
        let pos = self.len as usize;
        let wi = pos >> 6;
        let off = (pos & 63) as u32;
        let avail = 64 - off;
        if count <= avail {
            *self.word_mut(wi) |= bits << (avail - count);
        } else {
            let lo = count - avail;
            *self.word_mut(wi) |= bits >> lo;
            *self.word_mut(wi + 1) |= bits << (64 - lo);
        }
        self.len += count;
    }

    #[inline]
    fn push_ones_zero(&mut self, mut ones: u32) {
        if ones < 63 {
            let mask = ((1u64 << ones) - 1) << 1;
            self.push_bits(mask, ones + 1);
            return;
        }
        while ones >= 64 {
            self.push_bits(u64::MAX, 64);
            ones -= 64;
        }
        if ones > 0 {
            self.push_bits((1u64 << ones) - 1, ones);
        }
        self.push_bits(0, 1);
    }

    #[inline]
    fn get(&self, i: usize) -> bool {
        let wi = i >> 6;
        let word = if wi < 4 {
            self.w[wi]
        } else {
            self.extra.as_ref().unwrap()[wi - 4]
        };
        (word >> (63 - (i & 63))) & 1 == 1
    }

    fn bits(&self) -> String {
        (0..self.len as usize)
            .map(|i| if self.get(i) { '1' } else { '0' })
            .collect()
    }

    fn of(t: &N) -> Key {
        let mut k = Key::default();
        encode_shifted(t, 0, 0, &mut k, &mut 0);
        k
    }

    fn of_shifted(t: &N, shift_down: u32) -> Key {
        let mut k = Key::default();
        encode_shifted(t, shift_down, 0, &mut k, &mut 0);
        k
    }

    fn parse(s: &str) -> Key {
        let mut k = Key::default();
        for c in s.bytes() {
            k.push(c == b'1');
        }
        k
    }
}

// ------------------------------------------------------------------ positions

#[derive(Clone, Copy)]
struct Span {
    off: u32,
    len: u16,
}

impl Span {
    #[inline]
    fn slice(self, buf: &[u8]) -> &[u8] {
        let s = self.off as usize;
        &buf[s..s + self.len as usize]
    }
}

struct Pos {
    span: Span,
    node: P,
    depth: u32,
}

fn positions(t: &P, path: &mut Vec<u8>, path_buf: &mut Vec<u8>, depth: u32, out: &mut Vec<Pos>) {
    let off = path_buf.len() as u32;
    let len = path.len() as u16;
    path_buf.extend_from_slice(path);
    out.push(Pos {
        span: Span { off, len },
        node: t.clone(),
        depth,
    });
    match &**t {
        N::L(_, b) => {
            path.push(1);
            positions(b, path, path_buf, depth + 1, out);
            path.pop();
        }
        N::A(f, x) => {
            path.push(1);
            positions(f, path, path_buf, depth, out);
            path.pop();
            path.push(2);
            positions(x, path, path_buf, depth, out);
            path.pop();
        }
        N::V(_) => {}
    }
}

fn at(t: &P, p: &[u8]) -> P {
    let mut t = t.clone();
    for &i in p {
        t = match (&*t, i) {
            (N::L(_, b), 1) => b.clone(),
            (N::A(f, _), 1) => f.clone(),
            (N::A(_, x), 2) => x.clone(),
            _ => unreachable!("bad path"),
        };
    }
    t
}

fn put(t: &P, p: &[u8], new: P) -> P {
    let Some((&i, rest)) = p.split_first() else {
        return new;
    };
    match (&**t, i) {
        (N::L(g, b), 1) => lt(*g, put(b, rest, new)),
        (N::A(f, x), 1) => a(put(f, rest, new), x.clone()),
        (N::A(f, x), 2) => a(f.clone(), put(x, rest, new)),
        _ => unreachable!("bad path"),
    }
}

fn nested(p: &[u8], q: &[u8]) -> bool {
    p.starts_with(q) || q.starts_with(p)
}

// ------------------------------------------------------------------ moves

struct Mover {
    limit: u32,
    au: bool,
    eta: bool,
    /// Add the boolean moves; boolean binders are re-identified per term
    /// (see `contextual_moves`).
    contextual: bool,
}

#[derive(Default)]
struct MoveScratch {
    pos: Vec<Pos>,
    path_cur: Vec<u8>,
    path_buf: Vec<u8>,
    info: Info,
    liftable: FxMap<Key, usize>,
    order: Vec<Key>,
    occs: Vec<Vec<(Span, u32, usize)>>,
    holes: Vec<(usize, usize, u32)>,
}

impl Mover {
    fn neighbors(&self, t: &P, scratch: &mut MoveScratch, out: &mut Vec<Key>) {
        scratch.pos.clear();
        scratch.path_cur.clear();
        scratch.path_buf.clear();
        positions(
            t,
            &mut scratch.path_cur,
            &mut scratch.path_buf,
            0,
            &mut scratch.pos,
        );
        let pos = &scratch.pos;
        let path_buf = &scratch.path_buf;
        let mut emit = |n: P| {
            if size(&n) <= self.limit {
                out.push(Key::of(&n));
            }
        };
        // reductions and η−
        for entry in pos {
            let p = entry.span.slice(path_buf);
            let s = &entry.node;
            if let N::A(f, x) = &**s {
                if let N::L(_, b) = &**f {
                    emit(put(t, p, subst(0, x, b)));
                }
            }
            if !self.eta {
                continue;
            }
            if let N::L(_, b) = &**s {
                if let N::A(f, x) = &**b {
                    if **x == N::V(0) && !occurs(0, f) {
                        emit(put(t, p, shift(f, -1, 0)));
                    }
                }
            }
        }
        // Per-position facts for the arithmetic size pre-checks. `pos` is in
        // preorder, so a node's subtree is the contiguous run that follows it.
        scratch.info.fill(pos);
        let info = &scratch.info;
        let tsize = info.size[0];
        // η+
        if self.eta && tsize + 6 <= self.limit {
            for entry in pos {
                let p = entry.span.slice(path_buf);
                emit(put(t, p, l(a(shift(&entry.node, 1, 0), v(0)))));
            }
        }
        // abstractions
        for qi in 0..pos.len() {
            let q = pos[qi].span.slice(path_buf);
            let nn = &pos[qi].node;
            let dq = pos[qi].depth;
            let end = qi + info.nodes[qi] as usize;
            let cross_n = info.above(qi, 0);
            scratch.liftable.clear();
            scratch.order.clear();
            for si in qi + 1..end {
                let k = pos[si].depth - dq;
                if info.minfree[si] < k {
                    continue;
                }
                let key = Key::of_shifted(&pos[si].node, k);
                let rel = Span {
                    off: pos[si].span.off + q.len() as u32,
                    len: pos[si].span.len - q.len() as u16,
                };
                match scratch.liftable.entry(key) {
                    Entry::Occupied(e) => {
                        scratch.occs[*e.get()].push((rel, k, si));
                    }
                    Entry::Vacant(e) => {
                        let idx = scratch.order.len();
                        scratch.order.push(e.key().clone());
                        e.insert(idx);
                        if idx == scratch.occs.len() {
                            scratch.occs.push(Vec::new());
                        } else {
                            scratch.occs[idx].clear();
                        }
                        scratch.occs[idx].push((rel, k, si));
                    }
                }
            }
            for idx in 0..scratch.order.len() {
                let key = &scratch.order[idx];
                let occ = &scratch.occs[idx];
                let fvo = info.above(occ[0].2, 0);
                let lifted_size = key.len;
                let base_overhead = tsize - info.size[qi] + 4 + lifted_size;
                // Single-occurrence abstractions
                for &(rel, k, si) in occ {
                    let n_new = info.size[qi] + cross_n - info.size[si] - fvo + k + 2;
                    if base_overhead + n_new > self.limit {
                        continue;
                    }
                    let mut body = shift(nn, 1, 0);
                    body = put(&body, rel.slice(path_buf), v(k));
                    let n = put(t, q, a(l(body), decode(key)));
                    debug_assert_eq!(size(&n), base_overhead + n_new);
                    emit(n);
                }
                // All-occurrences abstraction (when >1 and pairwise non-nested)
                if occ.len() > 1
                    && !occ.iter().enumerate().any(|(ai, &(ax, _, _))| {
                        let ax_s = ax.slice(path_buf);
                        occ.iter()
                            .enumerate()
                            .any(|(bi, &(by, _, _))| ai != bi && nested(ax_s, by.slice(path_buf)))
                    })
                {
                    let mut n_new = info.size[qi] + cross_n;
                    for &(_, k, si) in occ {
                        n_new = n_new - info.size[si] - fvo + k + 2;
                    }
                    if base_overhead + n_new <= self.limit {
                        let mut body = shift(nn, 1, 0);
                        for &(rel, k, _) in occ {
                            body = put(&body, rel.slice(path_buf), v(k));
                        }
                        let n = put(t, q, a(l(body), decode(key)));
                        debug_assert_eq!(size(&n), base_overhead + n_new);
                        emit(n);
                    }
                }
            }
        }
        // anti-unifications
        if self.au {
            let holes = &mut scratch.holes;
            for qi in 0..pos.len() {
                let q = pos[qi].span.slice(path_buf);
                let nn = &pos[qi].node;
                let dq = pos[qi].depth;
                let end = qi + info.nodes[qi] as usize;
                let cross_n = info.above(qi, 0);
                for i in qi + 1..end {
                    if info.kind[i] == 0 {
                        continue;
                    }
                    let ki = info.kind[i];
                    let k1 = pos[i].depth - dq;
                    for j in i + info.nodes[i] as usize..end {
                        // j is not inside i (preorder: i's subtree is i..i+nodes)
                        if info.kind[j] != ki {
                            continue;
                        }
                        let k2 = pos[j].depth - dq;
                        holes.clear();
                        let mut sk = SkSize::default();
                        if !au_walk(info, i, j, 0, k1, k2, holes, &mut sk, true) {
                            continue;
                        }
                        let h = holes.len() as u32;
                        if h == 0 {
                            continue;
                        }
                        let g = sk.fixed + h * sk.leaves_h - sk.sum_j + 2 * h;
                        let mut sites = k1 + 2 + k2 + 2;
                        for &(u1, u2, d) in holes.iter() {
                            let h1 = info.size[u1] - d * info.above(u1, 0);
                            sites += 2 + h1 + info.above(u1, k1 + d);
                            let h2 = info.size[u2] - d * info.above(u2, 0);
                            sites += 2 + h2 + info.above(u2, k2 + d);
                        }
                        let n_new = info.size[qi] + cross_n
                            - info.size[i]
                            - info.above(i, k1)
                            - info.size[j]
                            - info.above(j, k2)
                            + sites;
                        if tsize - info.size[qi] + 4 + n_new + g > self.limit {
                            continue;
                        }
                        let p1 = pos[i].span.slice(path_buf);
                        let s1 = &pos[i].node;
                        let p2 = pos[j].span.slice(path_buf);
                        let s2 = &pos[j].node;
                        let Some((skel, hs)) = antiunify(s1, k1, s2, k2) else {
                            continue;
                        };
                        debug_assert_eq!(hs.len() as u32, h);
                        let mut gt = build_skeleton(&skel, h, 0);
                        for _ in 0..h {
                            gt = l(gt);
                        }
                        let mut body = shift(nn, 1, 0);
                        body = put(
                            &body,
                            &p1[q.len()..],
                            apps_shifted(k1, hs.iter().map(|h| &h.0)),
                        );
                        body = put(
                            &body,
                            &p2[q.len()..],
                            apps_shifted(k2, hs.iter().map(|h| &h.1)),
                        );
                        let n = put(t, q, a(l(body), gt));
                        debug_assert_eq!(size(&n), tsize - info.size[qi] + 4 + n_new + g);
                        emit(n);
                    }
                }
            }
        }
        if self.contextual {
            contextual_moves(t, pos, path_buf, &mut emit);
        }
    }
}

/// Per-position facts for a term's preorder positions.
#[derive(Default)]
struct Info {
    /// 0 = variable, 1 = λ, 2 = application
    kind: Vec<u8>,
    var: Vec<u32>,
    size: Vec<u32>,
    nodes: Vec<u32>,
    minfree: Vec<u32>,
    free_mask: Vec<u128>,
    /// Compact suffix-sum table: `suf[i * stride + m]` is the count of variable
    /// occurrences in position `i`'s subtree whose relative index is >= `m`.
    stride: usize,
    suf: Vec<u16>,
}

/// Histogram width: relative indices are below the term's binder depth, so
/// `run` refuses a start term nested deeper than this; moves under the
/// ceiling stay well inside it.
const HIST: usize = 128;

impl Info {
    fn fill(&mut self, pos: &[Pos]) {
        let n = pos.len();
        self.kind.resize(n, 0);
        self.var.resize(n, 0);
        self.size.resize(n, 0);
        self.nodes.resize(n, 1);
        self.minfree.resize(n, u32::MAX);
        self.free_mask.resize(n, 0);

        let mut max_var = 0u32;
        for (i, entry) in pos.iter().enumerate() {
            match &*entry.node {
                N::V(x) => {
                    self.kind[i] = 0;
                    self.var[i] = *x;
                    if *x > max_var {
                        max_var = *x;
                    }
                }
                N::L(..) => {
                    self.kind[i] = 1;
                }
                N::A(..) => {
                    self.kind[i] = 2;
                }
            }
        }
        let stride = (max_var as usize + 1).clamp(1, HIST);
        self.stride = stride;
        let needed = n * stride;
        if self.suf.len() < needed {
            self.suf.resize(needed, 0);
        }

        for i in (0..n).rev() {
            let row = i * stride;
            match self.kind[i] {
                0 => {
                    let x = self.var[i];
                    self.nodes[i] = 1;
                    self.size[i] = x + 2;
                    let clamped = (x as usize).min(HIST - 1);
                    self.free_mask[i] = 1u128 << clamped;
                    self.minfree[i] = clamped as u32;
                    let k = clamped.min(stride - 1);
                    self.suf[row..row + k + 1].fill(1);
                    self.suf[row + k + 1..row + stride].fill(0);
                }
                1 => {
                    let c = i + 1;
                    self.nodes[i] = 1 + self.nodes[c];
                    self.size[i] = 2 + self.size[c];
                    let mask = self.free_mask[c] >> 1;
                    self.free_mask[i] = mask;
                    self.minfree[i] = if mask == 0 {
                        u32::MAX
                    } else {
                        mask.trailing_zeros()
                    };
                    let crow = c * stride;
                    // Shift relative indices down by 1 (index 0 becomes bound).
                    self.suf.copy_within(crow + 1..crow + stride, row);
                    self.suf[row + stride - 1] = 0;
                }
                _ => {
                    let f = i + 1;
                    let x = f + self.nodes[f] as usize;
                    self.nodes[i] = 1 + self.nodes[f] + self.nodes[x];
                    self.size[i] = 2 + self.size[f] + self.size[x];
                    let mask = self.free_mask[f] | self.free_mask[x];
                    self.free_mask[i] = mask;
                    self.minfree[i] = if mask == 0 {
                        u32::MAX
                    } else {
                        mask.trailing_zeros()
                    };
                    let frow = f * stride;
                    let xrow = x * stride;
                    for m in 0..stride {
                        self.suf[row + m] = self.suf[frow + m] + self.suf[xrow + m];
                    }
                }
            }
        }
    }

    /// Occurrences in position i's subtree with relative index >= m.
    #[inline]
    fn above(&self, i: usize, m: u32) -> u32 {
        let mu = m as usize;
        if mu < self.stride {
            self.suf[i * self.stride + mu] as u32
        } else {
            0
        }
    }

    #[inline]
    fn children(&self, i: usize) -> (usize, usize) {
        (i + 1, i + 1 + self.nodes[i + 1] as usize)
    }
}

/// Size bookkeeping for a skeleton built with `h` holes:
/// size = fixed + h * leaves_h - sum_j (+ 2h for the hole binders).
#[derive(Default)]
struct SkSize {
    fixed: u32,
    leaves_h: u32,
    sum_j: u32,
}

/// Structural equality of two subterms (by position) modulo shifting each's
/// free part down by d1, d2.
fn eq_shifted(info: &Info, a: usize, da: u32, b: usize, db: u32, depth: u32) -> bool {
    if info.kind[a] != info.kind[b] {
        return false;
    }
    match info.kind[a] {
        0 => {
            let (x, y) = (info.var[a], info.var[b]);
            if x < depth || y < depth {
                x == y
            } else {
                x - da == y - db
            }
        }
        1 => eq_shifted(info, a + 1, da, b + 1, db, depth + 1),
        _ => {
            let (af, ax) = info.children(a);
            let (bf, bx) = info.children(b);
            eq_shifted(info, af, da, bf, db, depth) && eq_shifted(info, ax, da, bx, db, depth)
        }
    }
}

/// Allocation-free mirror of `antiunify`'s walk: same skeleton, same holes
/// (as positions), plus the skeleton's size bookkeeping.
#[allow(clippy::too_many_arguments)]
fn au_walk(
    info: &Info,
    u1: usize,
    u2: usize,
    d: u32,
    k1: u32,
    k2: u32,
    holes: &mut Vec<(usize, usize, u32)>,
    sk: &mut SkSize,
    root: bool,
) -> bool {
    fn hole(
        info: &Info,
        u1: usize,
        u2: usize,
        d: u32,
        holes: &mut Vec<(usize, usize, u32)>,
        sk: &mut SkSize,
        root: bool,
    ) -> bool {
        if root || info.minfree[u1] < d || info.minfree[u2] < d {
            return false;
        }
        let j = match holes.iter().position(|&(a1, a2, da)| {
            eq_shifted(info, a1, da, u1, d, 0) && eq_shifted(info, a2, da, u2, d, 0)
        }) {
            Some(j) => j,
            None => {
                holes.push((u1, u2, d));
                holes.len() - 1
            }
        };
        // H(j) -> V(d + h - 1 - j): size d + h - 1 - j + 2
        sk.fixed += d + 1;
        sk.leaves_h += 1;
        sk.sum_j += j as u32;
        true
    }
    match (info.kind[u1], info.kind[u2]) {
        (1, 1) => {
            sk.fixed += 2;
            au_walk(info, u1 + 1, u2 + 1, d + 1, k1, k2, holes, sk, false)
        }
        (2, 2) => {
            let mark = holes.len();
            let saved = (sk.fixed, sk.leaves_h, sk.sum_j);
            let (f1, x1) = info.children(u1);
            let (f2, x2) = info.children(u2);
            sk.fixed += 2;
            if au_walk(info, f1, f2, d, k1, k2, holes, sk, false)
                && au_walk(info, x1, x2, d, k1, k2, holes, sk, false)
            {
                return true;
            }
            holes.truncate(mark);
            (sk.fixed, sk.leaves_h, sk.sum_j) = saved;
            hole(info, u1, u2, d, holes, sk, root)
        }
        (0, 0) => {
            let (i1, i2) = (info.var[u1], info.var[u2]);
            if i1 < d && i1 == i2 {
                sk.fixed += i1 + 2;
                return true;
            }
            if i1 >= d + k1 && i2 >= d + k2 && i1 - d - k1 == i2 - d - k2 {
                // O(m) -> V(m + h + d)
                sk.fixed += i1 - d - k1 + d + 2;
                sk.leaves_h += 1;
                return true;
            }
            hole(info, u1, u2, d, holes, sk, root)
        }
        _ => hole(info, u1, u2, d, holes, sk, root),
    }
}

/// `V(k) A1' .. Ah'` where each hole is shifted up by one at cutoff `k`
/// (Python: `apps(("V", k), [shift(a, 1, k) for a in holes])`).
fn apps_shifted<'a>(k: u32, holes: impl Iterator<Item = &'a P>) -> P {
    let mut h = v(k);
    for x in holes {
        h = a(h, shift(x, 1, k));
    }
    h
}

#[derive(Clone, Debug, PartialEq)]
enum Sk {
    V(u32),
    O(u32),
    H(u32),
    L(bool, Box<Sk>),
    A(Box<Sk>, Box<Sk>),
}

/// Skeleton shared by `s1` (k1 binders below N) and `s2` (k2 below N), with
/// holes for their differences; each hole in its own site's context.
fn antiunify(s1: &P, k1: u32, s2: &P, k2: u32) -> Option<(Sk, Vec<(P, P)>)> {
    let mut holes: Vec<(P, P)> = Vec::new();
    fn hole(u1: &P, u2: &P, d: u32, holes: &mut Vec<(P, P)>) -> Option<Sk> {
        if minfree(u1, 0) < d || minfree(u2, 0) < d {
            return None;
        }
        let x = (shift(u1, -(d as i64), 0), shift(u2, -(d as i64), 0));
        if let Some(i) = holes.iter().position(|h| h.0 == x.0 && h.1 == x.1) {
            return Some(Sk::H(i as u32));
        }
        holes.push(x);
        Some(Sk::H(holes.len() as u32 - 1))
    }
    fn walk(u1: &P, u2: &P, d: u32, k1: u32, k2: u32, holes: &mut Vec<(P, P)>) -> Option<Sk> {
        match (&**u1, &**u2) {
            (N::L(g1, b1), N::L(g2, b2)) => Some(Sk::L(
                *g1 && *g2,
                Box::new(walk(b1, b2, d + 1, k1, k2, holes)?),
            )),
            (N::A(f1, x1), N::A(f2, x2)) => {
                let mark = holes.len();
                let f = walk(f1, f2, d, k1, k2, holes);
                let x = match f {
                    Some(_) => walk(x1, x2, d, k1, k2, holes),
                    None => None,
                };
                if let (Some(f), Some(x)) = (f, x) {
                    return Some(Sk::A(Box::new(f), Box::new(x)));
                }
                holes.truncate(mark);
                hole(u1, u2, d, holes)
            }
            (N::V(i1), N::V(i2)) => {
                if *i1 < d && i1 == i2 {
                    return Some(Sk::V(*i1));
                }
                if *i1 >= d + k1 && *i2 >= d + k2 && i1 - d - k1 == i2 - d - k2 {
                    return Some(Sk::O(i1 - d - k1));
                }
                hole(u1, u2, d, holes)
            }
            _ => hole(u1, u2, d, holes),
        }
    }
    let skel = walk(s1, s2, 0, k1, k2, &mut holes)?;
    if matches!(skel, Sk::H(_)) {
        return None;
    }
    Some((skel, holes))
}

fn build_skeleton(s: &Sk, h: u32, d: u32) -> P {
    match s {
        Sk::V(i) => v(*i),
        Sk::O(m) => v(m + h + d),
        Sk::H(j) => v(d + h - 1 - j),
        Sk::L(g, b) => lt(*g, build_skeleton(b, h, d + 1)),
        Sk::A(f, x) => a(build_skeleton(f, h, d), build_skeleton(x, h, d)),
    }
}

// ------------------------------------------------------------- contextual moves

/// Moves that hold only because a binder is a Church boolean. Boolean
/// binders are the flagged λs (`N::L(true, _)`): the 168's `bit0`, `bit1`
/// and `zx`, carried through every other move. For `b` such a binder:
///
/// ```text
/// (b X Y) Z  <~>  b (X Z) (Y Z)        F (b X Y)  <~>  b (F X) (F Y)
/// \v. b X Y  <~>  b (\v. X) (\v. Y)    b X Y  ~>  b X[b:=true] Y[b:=false]
/// ```
fn contextual_moves(t: &P, pos: &[Pos], path_buf: &[u8], emit: &mut impl FnMut(P)) {
    for entry in pos {
        let p = entry.span.slice(path_buf);
        let s = &entry.node;
        // (b X Y) Z  ->  b (X Z) (Y Z)
        if let N::A(f, z) = &**s {
            if let Some((b, x, y)) = selector(f) {
                if is_boolean_var(t, p, b) {
                    emit(put(
                        t,
                        p,
                        a(a(v(b), a(x.clone(), z.clone())), a(y.clone(), z.clone())),
                    ));
                }
            }
        }
        // F (b X Y)  ->  b (F X) (F Y)
        if let N::A(f, arg) = &**s {
            if let Some((b, x, y)) = selector(arg) {
                if is_boolean_var(t, p, b) {
                    emit(put(
                        t,
                        p,
                        a(a(v(b), a(f.clone(), x.clone())), a(f.clone(), y.clone())),
                    ));
                }
            }
        }
        // \v. b X Y  ->  b (\v. X) (\v. Y)   (b bound outside the λ)
        if let N::L(g, body) = &**s {
            if let Some((b, x, y)) = selector(body) {
                if b >= 1 && is_boolean_var(t, &[p, &[1]].concat(), b) {
                    emit(put(t, p, a(a(v(b - 1), lt(*g, x)), lt(*g, y))));
                }
            }
        }
        if let Some((b, x, y)) = selector(s) {
            if !is_boolean_var(t, p, b) {
                continue;
            }
            // b (X Z) (Y Z)  ->  (b X Y) Z ;  b (F X) (F Y)  ->  F (b X Y)
            if let (N::A(x1, z1), N::A(y1, z2)) = (&*x, &*y) {
                if z1 == z2 {
                    emit(put(t, p, a(a(a(v(b), x1.clone()), y1.clone()), z1.clone())));
                }
                if x1 == y1 {
                    emit(put(t, p, a(x1.clone(), a(a(v(b), z1.clone()), z2.clone()))));
                }
            }
            // b (\v. X) (\v. Y)  ->  \v. b X Y   (same flag on both)
            if let (N::L(g1, x1), N::L(g2, y1)) = (&*x, &*y) {
                if g1 == g2 {
                    emit(put(t, p, lt(*g1, a(a(v(b + 1), x1.clone()), y1.clone()))));
                }
            }
            // specialization
            if occurs(b, &x) || occurs(b, &y) {
                let tru = l(l(v(1)));
                let fal = l(l(v(0)));
                emit(put(
                    t,
                    p,
                    a(
                        a(v(b), replace_var(&x, b, &tru, 0)),
                        replace_var(&y, b, &fal, 0),
                    ),
                ));
            }
        }
    }
}

fn selector(s: &P) -> Option<(u32, P, P)> {
    if let N::A(f, y) = &**s {
        if let N::A(h, x) = &**f {
            if let N::V(b) = &**h {
                return Some((*b, x.clone(), y.clone()));
            }
        }
    }
    None
}

fn replace_var(t: &P, b: u32, with: &P, depth: u32) -> P {
    match &**t {
        N::V(i) if *i == b + depth => shift(with, depth as i64, 0),
        N::V(_) => t.clone(),
        N::L(g, x) => lt(*g, replace_var(x, b, with, depth + 1)),
        N::A(f, x) => a(
            replace_var(f, b, with, depth),
            replace_var(x, b, with, depth),
        ),
    }
}

/// Is index `b`, as seen at position `p`, bound by a flagged λ?
fn is_boolean_var(t: &P, p: &[u8], b: u32) -> bool {
    let mut flags: Vec<bool> = Vec::new();
    let mut cur = t.clone();
    for &step in p {
        if let N::L(g, _) = &*cur {
            flags.push(*g);
        }
        cur = at(&cur, &[step]);
    }
    (b as usize) < flags.len() && flags[flags.len() - 1 - b as usize]
}

/// Every occurrence of index `j` is the head of a two-argument application.
fn selector_only(t: &N, j: u32, uses: &mut u32) -> bool {
    match t {
        N::V(i) => *i != j,
        N::L(_, b) => selector_only(b, j + 1, uses),
        N::A(f, y) => {
            if let N::A(h, x) = &**f {
                if let N::V(i) = **h {
                    if i == j {
                        *uses += 1;
                        return selector_only(x, j, uses) && selector_only(y, j, uses);
                    }
                }
            }
            selector_only(f, j, uses) && selector_only(y, j, uses)
        }
    }
}

/// Flag the selector-only binders of the start term. In the 168 these are
/// exactly `bit0`, `bit1` and `zx` (asserted by a test).
fn flag_booleans(t: &P) -> P {
    match &**t {
        N::V(_) => t.clone(),
        N::L(_, b) => {
            let mut uses = 0;
            let flag = selector_only(b, 0, &mut uses) && uses > 0;
            lt(flag, flag_booleans(b))
        }
        N::A(f, x) => a(flag_booleans(f), flag_booleans(x)),
    }
}

// ------------------------------------------------------------------ search

/// Breadth-first exploration of `k0`'s component under `mover`. Returns every
/// term reached (index 0 = start) and each one's parent index. Stops early
/// after `max_states` states, or after a layer that reaches a term shorter
/// than `stop_below` bits.
fn explore(
    k0: Key,
    mover: &Mover,
    verbose: bool,
    max_states: usize,
    stop_below: u32,
) -> (Vec<Key>, Vec<u32>) {
    let mut id: FxMap<Key, u32> = FxMap::default();
    let mut all: Vec<Key> = vec![k0.clone()];
    let mut parent: Vec<u32> = vec![u32::MAX];
    id.insert(k0, 0);
    let mut frontier: Vec<u32> = vec![0];
    let t0 = Instant::now();
    let mut layer = 0;
    while !frontier.is_empty() && all.len() < max_states {
        layer += 1;
        let found: Vec<(u32, Vec<Key>)> = frontier
            .par_iter()
            .map_init(MoveScratch::default, |scratch, &i| {
                let t = decode(&all[i as usize]);
                let mut out = Vec::new();
                mover.neighbors(&t, scratch, &mut out);
                out.sort_unstable();
                out.dedup();
                (i, out)
            })
            .collect();
        let mut next = Vec::new();
        let mut shortest = u32::MAX;
        for (from, keys) in found {
            for k in keys {
                if let Entry::Vacant(e) = id.entry(k) {
                    let n = all.len() as u32;
                    let k_ref = e.key();
                    shortest = shortest.min(k_ref.len);
                    all.push(k_ref.clone());
                    e.insert(n);
                    parent.push(from);
                    next.push(n);
                }
            }
        }
        if verbose {
            println!(
                "  layer {layer}: +{} new, {} total, {:.1}s",
                next.len(),
                all.len(),
                t0.elapsed().as_secs_f64()
            );
        }
        if shortest < stop_below {
            break;
        }
        frontier = next;
    }
    (all, parent)
}

/// Deepest binder nesting in `t`.
fn depth(t: &N) -> u32 {
    match t {
        N::V(_) => 0,
        N::L(_, b) => 1 + depth(b),
        N::A(f, x) => depth(f).max(depth(x)),
    }
}

pub fn run(argv: &[String]) -> R<()> {
    if args::wants_help(argv) {
        println!("{USAGE}");
        return Ok(());
    }
    let mut bits: Option<String> = None;
    let mut slack = 16u32;
    let mut threads = 0usize;
    let mut au = true;
    let mut eta = true;
    let mut contextual = false;
    let mut descend = false;
    let mut max_states = usize::MAX;
    let mut p = Args::new("golf component", argv);
    while let Some(tok) = p.next() {
        match tok {
            "--bits" => bits = Some(p.value(tok)?.to_string()),
            "--slack" => slack = p.num(tok)?,
            "--threads" => threads = p.num(tok)?,
            "--max-states" => max_states = p.num(tok)?,
            "--no-au" => {
                p.flag(tok)?;
                au = false
            }
            "--no-eta" => {
                p.flag(tok)?;
                eta = false
            }
            "--contextual" => {
                p.flag(tok)?;
                contextual = true
            }
            "--descend" => {
                p.flag(tok)?;
                descend = true
            }
            _ if tok.starts_with('-') => return Err(p.unknown(tok)),
            _ => p.push(tok),
        }
    }
    p.at_most(0)?;
    let bits = bits.ok_or("blam golf component: --bits is required")?;
    // Any TERM notation: wire bits, a program file, or λ-notation.
    let bits = crate::program::term_arg("golf component", &bits)?.to_bits();
    if bits.is_empty() || !bits.bytes().all(|c| c == b'0' || c == b'1') {
        return Err("blam golf component: --bits must be ASCII 0/1".into());
    }
    if descend && contextual {
        return Err("blam golf component: --descend needs βη moves only, not --contextual".into());
    }
    args::build_pool(threads)?;
    let mut k0 = Key::parse(&bits);
    if contextual {
        k0 = Key::of(&flag_booleans(&decode(&k0)));
    }
    if depth(&decode(&k0)) + slack / 2 + 2 >= HIST as u32 {
        return Err(format!(
            "blam golf component: nesting too deep for the size pre-checks (HIST = {HIST})"
        ));
    }
    println!(
        "start {} bits, slack {slack}, au={au} eta={eta} contextual={contextual} descend={descend}, {} threads",
        k0.len,
        rayon::current_num_threads()
    );
    if descend {
        let mut cur = k0;
        let mut round = 0;
        loop {
            round += 1;
            let base = cur.len;
            let mover = Mover {
                limit: base + slack,
                au,
                eta,
                contextual: false,
            };
            let t0 = Instant::now();
            let (all, parent) = explore(cur.clone(), &mover, false, max_states, base);
            let bi = (0..all.len())
                .min_by_key(|&i| (all[i].len, all[i].clone()))
                .expect("start");
            let best = all[bi].clone();
            if best.len < base {
                // the move path, start excluded: each line one move from the last
                let mut chain = Vec::new();
                let mut j = bi as u32;
                while parent[j as usize] != u32::MAX {
                    chain.push(j);
                    j = parent[j as usize];
                }
                for &j in chain.iter().rev() {
                    println!("path {}", all[j as usize].bits());
                }
            }
            let capped = all.len() >= max_states;
            println!(
                "round {round}: from {base} bits, {} states{}, {:.1}s -> {} bits",
                all.len(),
                if capped { " (capped)" } else { "" },
                t0.elapsed().as_secs_f64(),
                best.len
            );
            if best.len >= base {
                println!("best {} {}", cur.len, cur.bits());
                return Ok(());
            }
            cur = best;
        }
    }
    let base = k0.len;
    let mover = Mover {
        limit: base + slack,
        au,
        eta,
        contextual,
    };
    let (all, parent) = explore(k0, &mover, true, max_states, 0);
    // Contextual states carry binder flags; report distinct wire bits.
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (i, k) in all.iter().enumerate() {
        seen.entry(k.bits()).or_insert(i);
    }
    let mut hist: std::collections::BTreeMap<u32, u64> = Default::default();
    for b in seen.keys() {
        *hist.entry(b.len() as u32).or_default() += 1;
    }
    let h: Vec<String> = hist
        .iter()
        .map(|(s, c)| format!("{}:{c}", *s as i64 - base as i64))
        .collect();
    println!(
        "component under the limit: {} states{}, {} distinct terms; size histogram (delta:count) {}",
        all.len(),
        if all.len() >= max_states { " (capped)" } else { "" },
        seen.len(),
        h.join(" ")
    );
    let start = all[0].bits();
    let mut low: Vec<usize> = seen
        .iter()
        .filter(|(b, _)| b.len() as u32 <= base && **b != start)
        .map(|(_, &i)| i)
        .collect();
    low.sort_by_key(|&i| (all[i].len, i));
    for &i in low.iter().take(20) {
        let mut depth = 0;
        let mut j = i as u32;
        while parent[j as usize] != u32::MAX {
            j = parent[j as usize];
            depth += 1;
        }
        println!(
            "  {} bits ({} moves from start)  {}",
            all[i].len,
            depth,
            all[i].bits()
        );
    }
    let below = low.iter().filter(|&&i| all[i].len < base).count();
    println!(
        "{} term(s) below {base}, {} tie(s)",
        below,
        low.len() - below
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::q::selfint::INT168;

    /// The Python reference's component sizes from the 168 (the record's
    /// βη component table, at tag `selfint-record-2026-11-25`).
    #[test]
    fn reproduces_the_python_components() {
        for (slack, want) in [(4, 10), (8, 227), (12, 2717)] {
            let m = Mover {
                limit: 168 + slack,
                au: true,
                eta: true,
                contextual: false,
            };
            let (all, _) = explore(Key::parse(INT168), &m, false, usize::MAX, 0);
            assert_eq!(all.len(), want, "slack {slack}");
        }
    }

    /// The selector-only binders of the 168 are exactly bit0, bit1 and zx.
    #[test]
    fn the_168_has_three_boolean_binders() {
        let k = Key::of(&flag_booleans(&decode(&Key::parse(INT168))));
        assert_eq!(k.tags.count_ones(), 3);
        // preorder λ numbering: x, x, intL, cont, next, list, bit0, list1,
        // bit1, exp, args, arg, zx, zy, exp2, args
        assert_eq!(k.tags, 1 << 6 | 1 << 8 | 1 << 12);
    }

    #[test]
    fn key_roundtrip() {
        let k = Key::parse(INT168);
        assert_eq!(k.bits(), INT168);
        assert_eq!(Key::of(&decode(&k)), k);
        assert_eq!(size(&decode(&k)), 168);
    }
}
