//! oddmin prototype driver — the SPEC-ODDMIN §7 gated growth run.
//!
//! Builds the weighted summary DP bottom-up (bases are VARIABLES
//! ONLY — primitive axioms live exclusively in the closing
//! environment) and reports, per weight: unique
//! canonical summaries, node/edge totals, app-pair volume, ⊤ cells
//! (growth-gate aborts inside one splice), and closed-acceptance
//! results at depth 0. Stop rule: > 10⁶ summaries at any weight.
//!
//! Usage: `blam q oddmin [W]` (default 24; report printed per completed
//! weight so a stop loses nothing).

use crate::args::{self, Args, R};
use blam::classical::escalation::mix;
use blam::lab::oddmin::{app_ref, closed_accepts, lam_ref, var_ref, Summary};
use rayon::prelude::*;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::time::Instant;

#[derive(Default)]
struct MixH(u64);
impl Hasher for MixH {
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
    fn write_usize(&mut self, n: usize) {
        self.0 = self.0.rotate_left(13) ^ (n as u64);
    }
}
type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<MixH>>;

const USAGE: &str = "\
blam q oddmin [W] — gated growth run for the CNOT-free sqrt(2) lane

usage: blam q oddmin [W]

  W   maximum weight (default 24)

Stop rule: more than 10^6 summaries at any weight ends the run.";

pub fn run(argv: &[String]) -> R<()> {
    if args::wants_help(argv) {
        println!("{USAGE}");
        return Ok(());
    }
    let mut p = Args::new("q oddmin", argv);
    while let Some(tok) = p.next() {
        match tok {
            _ if tok.starts_with('-') => return Err(p.unknown(tok)),
            _ => p.push(tok),
        }
    }
    p.at_most(1)?;
    let max_w: u32 = p.pos_num(0)?.unwrap_or(24);
    // cells[w] holds each unique canonical summary of weight w once, paired
    // with its minimum depth `d_min` (because cell(w, d) ⊆ cell(w, d+1) is
    // depth-monotone, `s ∈ cell(w, d)` iff `d_min <= d <= dmax(w)`).
    // Evaluating each `lam_ref` and `app_ref` pair ONCE at its minimum valid
    // depth `d0` instead of once per depth `d0..=d_hi` eliminates redundant
    // re-splicing while keeping every count and summary set bit-identical.
    let dmax = |w: u32| ((max_w - w) / 2) as usize;
    let mut cells: Vec<Vec<(Summary, u8)>> = vec![Vec::new(); max_w as usize + 1];
    let t0 = Instant::now();
    let mut top_cells = 0u64;
    for w in 2..=max_w {
        let tw = Instant::now();
        let d_hi = dmax(w);
        let mut by_summary: FastMap<Summary, u8> = FastMap::default();
        let insert = |map: &mut FastMap<Summary, u8>, s: Summary, d0: u8| {
            map.entry(s)
                .and_modify(|cur| *cur = (*cur).min(d0))
                .or_insert(d0);
        };

        // Variable bases (no primitive axioms — gate 15).
        if w >= 2 {
            let i = w - 1; // weight(Var i) = i + 1
            if i <= 63 && (i as usize) <= d_hi {
                insert(&mut by_summary, var_ref(i as u8), i as u8);
            }
        }

        // Lambda closures over the previous layer (parallel).
        if w >= 4 {
            let inner = &cells[(w - 2) as usize];
            let lam_out: Vec<(Summary, u8)> = inner
                .par_iter()
                .filter_map(|(s, d_s)| {
                    let d0 = d_s.saturating_sub(1);
                    if (d0 as usize) <= d_hi {
                        Some((lam_ref(s), d0))
                    } else {
                        None
                    }
                })
                .collect();
            for (s, d0) in lam_out {
                insert(&mut by_summary, s, d0);
            }
        }

        // Applications (depth-deduplicated & parallel).
        let mut app_pairs = 0u64;
        if w >= 6 {
            let mut work: Vec<(u32, u32, usize, usize, u8, u64)> = Vec::new();
            for w1 in 2..=(w - 4) {
                let w2 = w - 2 - w1;
                let fs = &cells[w1 as usize];
                let as_ = &cells[w2 as usize];
                for (fi, (_, df)) in fs.iter().enumerate() {
                    if (*df as usize) > d_hi {
                        continue;
                    }
                    for (ai, (_, da)) in as_.iter().enumerate() {
                        let d0 = (*df).max(*da);
                        if (d0 as usize) <= d_hi {
                            let mult = (d_hi - d0 as usize + 1) as u64;
                            work.push((w1, w2, fi, ai, d0, mult));
                        }
                    }
                }
            }
            let (pairs_sum, tops_sum, app_map) = work
                .par_iter()
                .fold(
                    || (0u64, 0u64, FastMap::<Summary, u8>::default()),
                    |(mut pairs, mut tops, mut map), &(w1, w2, fi, ai, d0, mult)| {
                        pairs += mult;
                        let f = &cells[w1 as usize][fi].0;
                        let a = &cells[w2 as usize][ai].0;
                        match app_ref(f, a) {
                            Ok(s) => {
                                map.entry(s)
                                    .and_modify(|cur| *cur = (*cur).min(d0))
                                    .or_insert(d0);
                            }
                            Err(_) => tops += mult,
                        }
                        (pairs, tops, map)
                    },
                )
                .reduce(
                    || (0u64, 0u64, FastMap::default()),
                    |(p1, t1, m1), (p2, t2, m2)| {
                        let (mut big, small) = if m1.len() >= m2.len() {
                            (m1, m2)
                        } else {
                            (m2, m1)
                        };
                        for (s, d0) in small {
                            big.entry(s)
                                .and_modify(|cur| *cur = (*cur).min(d0))
                                .or_insert(d0);
                        }
                        (p1 + p2, t1 + t2, big)
                    },
                );
            app_pairs = pairs_sum;
            top_cells += tops_sum;
            for (s, d0) in app_map {
                insert(&mut by_summary, s, d0);
            }
        }

        // Canonical sorted order (matching the original BTreeSet order).
        let mut uniq: Vec<(Summary, u8)> = by_summary.into_iter().collect();
        uniq.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let nodes: u64 = uniq.iter().map(|(s, _)| s.node_count as u64).sum();
        let edges: u64 = uniq.iter().map(|(s, _)| s.edges.len() as u64).sum();

        // Closed acceptance at depth 0: schedule largest node_count summaries
        // first (LPT via atomic counter) so 100k-state closed-top summaries
        // never strand at the end of a rayon split, while preserving sorted
        // output order.
        let closed: Vec<&Summary> = uniq
            .iter()
            .filter_map(|(s, d0)| (*d0 == 0).then_some(s))
            .collect();
        let mut closed_res: Vec<Option<Result<bool, blam::lab::oddmin::Abort>>> =
            (0..closed.len()).map(|_| None).collect();
        if !closed.is_empty() {
            let next = std::sync::atomic::AtomicUsize::new(0);
            let workers = rayon::current_num_threads().min(closed.len());
            let parts: Vec<Vec<(usize, Result<bool, blam::lab::oddmin::Abort>)>> = (0..workers)
                .into_par_iter()
                .map(|_| {
                    let mut out = Vec::new();
                    loop {
                        let k = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if k >= closed.len() {
                            break;
                        }
                        // Reverse index: `uniq` is sorted ascending by `node_count`.
                        let idx = closed.len() - 1 - k;
                        out.push((idx, closed_accepts(closed[idx])));
                    }
                    out
                })
                .collect();
            for part in parts {
                for (idx, res) in part {
                    closed_res[idx] = Some(res);
                }
            }
        }
        let mut accepts = Vec::new();
        let mut closed_top = 0u64;
        for (s, res) in closed.iter().zip(closed_res) {
            match res.expect("all closed indices evaluated") {
                Ok(true) => accepts.push(s.node_count),
                Ok(false) => {}
                Err(_) => closed_top += 1,
            }
        }
        println!(
            "w={w:2}  uniq {:6}  (closed {:5})  nodes {nodes:7}  edges {edges:8}  \
             app-pairs {app_pairs:9}  splice-top {top_cells:3}  closed-top {closed_top:2}  \
             accepts {:?}  [{:.2?} / {:.2?}]",
            uniq.len(),
            closed.len(),
            accepts,
            tw.elapsed(),
            t0.elapsed(),
        );
        if uniq.len() > 1_000_000 {
            println!("STOP RULE: >10^6 summaries at weight {w}");
            return Ok(());
        }
        cells[w as usize] = uniq;
    }
    Ok(())
}
